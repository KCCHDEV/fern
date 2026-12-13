//! Fern core: single source of truth (SQLite, sync, Google/Graph clients, AI parser).

use serde::{Deserialize, Serialize};
pub use rusqlite;
use rusqlite::{params, Connection, Result, Row};
use std::path::Path;

pub mod devsync;
pub mod eventkit;
pub mod gcal;
pub mod google;
pub mod outbox;
pub mod parser;
pub mod sync;

/// `FERN_DB`, else the OS data dir (`.../fern/fern.sqlite`).
pub fn default_db_path() -> std::path::PathBuf {
    std::env::var_os("FERN_DB").map(Into::into).unwrap_or_else(|| {
        dirs::data_dir().unwrap_or_else(|| ".".into()).join("fern").join("fern.sqlite")
    })
}

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_settings.sql"),
    include_str!("../migrations/003_conflicts.sql"),
    include_str!("../migrations/004_done.sql"),
];

/// Small per-user key/value store (e.g. the id of the Sheet Fern created for this user).
pub fn setting(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
}

pub fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value=?2",
        [key, value],
    )?;
    Ok(())
}

pub fn open(path: &Path) -> Result<Connection> {
    let mut conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    migrate(&mut conn)?;
    Ok(conn)
}

pub fn open_in_memory() -> Result<Connection> {
    let mut conn = Connection::open_in_memory()?;
    migrate(&mut conn)?;
    Ok(conn)
}

/// Applies pending migrations; `user_version` records how many have run.
fn migrate(conn: &mut Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    let done: usize = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(done) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i + 1)?;
        tx.commit()?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// event | task | expense | habit | note (enforced by the schema)
    pub kind: String,
    pub title: String,
    pub notes: Option<String>,
    pub start_at: Option<String>,
    pub end_at: Option<String>,
    pub all_day: bool,
    pub due_at: Option<String>,
    pub amount: Option<f64>,
    pub currency: Option<String>,
    /// JSON array text
    pub tags: Option<String>,
    pub origin: String,
    /// When a task was completed (set by the user or by Apple Reminders).
    #[serde(default)]
    pub done_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

impl Item {
    pub fn new(kind: &str, title: &str, origin: &str) -> Item {
        let now = outbox::now();
        Item {
            id: uuid::Uuid::now_v7().to_string(),
            kind: kind.into(),
            title: title.into(),
            notes: None,
            start_at: None,
            end_at: None,
            all_day: false,
            due_at: None,
            amount: None,
            currency: None,
            tags: None,
            origin: origin.into(),
            done_at: None,
            created_at: now.clone(),
            updated_at: now,
            deleted_at: None,
        }
    }
}

const COLS: &str = "id, type, title, notes, start_at, end_at, all_day, due_at, amount, currency, \
                    tags, origin, created_at, updated_at, deleted_at, done_at";

fn from_row(r: &Row) -> Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        kind: r.get(1)?,
        title: r.get(2)?,
        notes: r.get(3)?,
        start_at: r.get(4)?,
        end_at: r.get(5)?,
        all_day: r.get(6)?,
        due_at: r.get(7)?,
        amount: r.get(8)?,
        currency: r.get(9)?,
        tags: r.get(10)?,
        origin: r.get(11)?,
        created_at: r.get(12)?,
        updated_at: r.get(13)?,
        deleted_at: r.get(14)?,
        done_at: r.get(15)?,
    })
}

/// Writes the item and queues its pushes in one transaction.
pub fn create(conn: &Connection, i: &Item) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        &format!("INSERT INTO items ({COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)"),
        params![
            i.id, i.kind, i.title, i.notes, i.start_at, i.end_at, i.all_day, i.due_at, i.amount,
            i.currency, i.tags, i.origin, i.created_at, i.updated_at, i.deleted_at, i.done_at
        ],
    )?;
    outbox::enqueue(&tx, i, "create")?;
    tx.commit()
}

/// Includes deleted items (tombstones): sync needs them.
pub fn get_any(conn: &Connection, id: &str) -> Result<Option<Item>> {
    let sql = format!("SELECT {COLS} FROM items WHERE id = ?1");
    conn.query_row(&sql, [id], from_row).map(Some).or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        e => Err(e),
    })
}

pub fn all_items(conn: &Connection) -> Result<Vec<Item>> {
    conn.prepare(&format!("SELECT {COLS} FROM items ORDER BY id"))?.query_map([], from_row)?.collect()
}

/// Stores an item that came from elsewhere (another device, Google, EventKit) exactly as it is:
/// keeps its `updated_at` and never queues a push.
pub fn upsert_remote(conn: &Connection, i: &Item) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO items ({COLS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16) \
             ON CONFLICT(id) DO UPDATE SET type=?2, title=?3, notes=?4, start_at=?5, end_at=?6, all_day=?7, \
             due_at=?8, amount=?9, currency=?10, tags=?11, origin=?12, created_at=?13, updated_at=?14, deleted_at=?15, done_at=?16"
        ),
        params![
            i.id, i.kind, i.title, i.notes, i.start_at, i.end_at, i.all_day, i.due_at, i.amount,
            i.currency, i.tags, i.origin, i.created_at, i.updated_at, i.deleted_at, i.done_at
        ],
    )?;
    // The remote version wins, so any local push still queued for it is stale.
    conn.execute("DELETE FROM outbox WHERE item_id=?1", [&i.id])?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Merge {
    Added,
    Updated,
    /// The remote version won over a local one that had also changed since the last sync (logged).
    Conflict,
    Kept,
}

fn instant(ts: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(ts).map(|d| d.with_timezone(&chrono::Utc)).unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

/// Last write wins by parsed `updated_at` (rule 5). Never queues a push; the remote side owns its change.
/// `remote_wins_tie` makes ties deterministic. Any other write path (device, Google, EventKit) uses this.
pub fn merge_item(conn: &Connection, remote: &Item, remote_wins_tie: bool, last_sync: Option<&str>, source: &str) -> Result<Merge> {
    let Some(local) = get_any(conn, &remote.id)? else {
        upsert_remote(conn, remote)?;
        return Ok(Merge::Added);
    };
    if local == *remote {
        return Ok(Merge::Kept);
    }
    let (r, l) = (instant(&remote.updated_at), instant(&local.updated_at));
    if r < l || (r == l && !remote_wins_tie) {
        return Ok(Merge::Kept);
    }
    let conflict = last_sync.is_some_and(|t| l > instant(t));
    if conflict {
        log_conflict(conn, source, &local, remote)?;
    }
    upsert_remote(conn, remote)?;
    Ok(if conflict { Merge::Conflict } else { Merge::Updated })
}

/// Rule 5: every conflict is logged.
pub fn log_conflict(conn: &Connection, source: &str, loser: &Item, winner: &Item) -> Result<()> {
    conn.execute(
        "INSERT INTO conflicts (item_id, at, source, loser, winner) VALUES (?1,?2,?3,?4,?5)",
        params![
            loser.id, outbox::now(), source,
            serde_json::to_string(loser).expect("item serializes"),
            serde_json::to_string(winner).expect("item serializes")
        ],
    )?;
    Ok(())
}

/// Deleted items are hidden: they stay in the table so sync can push the delete.
pub fn get(conn: &Connection, id: &str) -> Result<Option<Item>> {
    let sql = format!("SELECT {COLS} FROM items WHERE id = ?1 AND deleted_at IS NULL");
    conn.query_row(&sql, [id], from_row).map(Some).or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        e => Err(e),
    })
}

pub fn list(conn: &Connection) -> Result<Vec<Item>> {
    let sql = format!(
        "SELECT {COLS} FROM items WHERE deleted_at IS NULL \
         ORDER BY COALESCE(start_at, due_at, created_at)"
    );
    conn.prepare(&sql)?.query_map([], from_row)?.collect()
}

/// Returns false if the item does not exist or is deleted. Bumps `updated_at`.
pub fn update(conn: &Connection, i: &Item) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let n = tx.execute(
        "UPDATE items SET type=?1, title=?2, notes=?3, start_at=?4, end_at=?5, all_day=?6, \
         due_at=?7, amount=?8, currency=?9, tags=?10, done_at=?11, updated_at=?12 \
         WHERE id=?13 AND deleted_at IS NULL",
        params![
            i.kind, i.title, i.notes, i.start_at, i.end_at, i.all_day, i.due_at, i.amount,
            i.currency, i.tags, i.done_at, outbox::now(), i.id
        ],
    )?;
    if n > 0 {
        outbox::enqueue(&tx, i, "update")?;
    }
    tx.commit()?;
    Ok(n > 0)
}

/// Marks a task done (or open again) and queues the change for Apple Reminders.
pub fn set_done(conn: &Connection, id: &str, done: bool) -> Result<bool> {
    let Some(mut item) = get(conn, id)? else { return Ok(false) };
    item.done_at = done.then(outbox::now);
    update(conn, &item)
}

/// Soft delete. Returns false if the item does not exist or is already deleted.
pub fn delete(conn: &Connection, id: &str) -> Result<bool> {
    let tx = conn.unchecked_transaction()?;
    let Some(item) = get(&tx, id)? else { return Ok(false) };
    let now = outbox::now();
    tx.execute("UPDATE items SET deleted_at=?1, updated_at=?1 WHERE id=?2", params![now, id])?;
    outbox::enqueue(&tx, &item, "delete")?;
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud_round_trip() {
        let db = open_in_memory().unwrap();
        let mut item = Item::new("task", "ซื้อนม", "test");
        create(&db, &item).unwrap();
        assert_eq!(get(&db, &item.id).unwrap().unwrap(), item);

        item.title = "ซื้อนมสด".into();
        item.amount = Some(45.5);
        assert!(update(&db, &item).unwrap());
        let got = get(&db, &item.id).unwrap().unwrap();
        assert_eq!((got.title.as_str(), got.amount), ("ซื้อนมสด", Some(45.5)));

        assert!(delete(&db, &item.id).unwrap());
        assert!(get(&db, &item.id).unwrap().is_none());
        assert!(list(&db).unwrap().is_empty());
        assert!(!delete(&db, &item.id).unwrap());
        assert!(!update(&db, &item).unwrap());
    }

    #[test]
    fn list_orders_by_start_then_due_then_created() {
        let db = open_in_memory().unwrap();
        let mut late = Item::new("event", "late", "test");
        late.start_at = Some("2030-01-02T10:00:00+07:00".into());
        let mut early = Item::new("event", "early", "test");
        early.start_at = Some("2030-01-01T10:00:00+07:00".into());
        create(&db, &late).unwrap();
        create(&db, &early).unwrap();
        let titles: Vec<_> = list(&db).unwrap().into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["early", "late"]);
    }

    #[test]
    fn rejects_unknown_type() {
        let db = open_in_memory().unwrap();
        assert!(create(&db, &Item::new("bogus", "x", "test")).is_err());
    }

    #[test]
    fn migrations_are_idempotent() {
        let dir = std::env::temp_dir().join(format!("fern-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let item = Item::new("note", "keep", "test");
        create(&open(&path).unwrap(), &item).unwrap();
        assert_eq!(list(&open(&path).unwrap()).unwrap().len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
