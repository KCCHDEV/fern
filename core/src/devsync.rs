//! Cross-device sync through the user's own Google Drive appDataFolder (see docs/sync-design.md).
//! Each device writes only its own snapshot file and merges the others' by last-write-wins.

use crate::google::Http;
use crate::outbox::{now, Failure};
use crate::{all_items, get_any, log_conflict, set_setting, setting, upsert_remote, Item};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

const FILE_PREFIX: &str = "fern-device-";
const FILES: &str = "https://www.googleapis.com/drive/v3/files";

#[derive(Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub device: String,
    pub written_at: String,
    pub items: Vec<Item>,
    pub links: Vec<LinkRow>,
}

#[derive(Serialize, Deserialize)]
pub struct LinkRow {
    pub item_id: String,
    pub target: String,
    pub container_id: Option<String>,
    pub external_id: String,
    pub etag: Option<String>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    pub added: u32,
    pub updated: u32,
    pub conflicts: u32,
    pub skipped_files: u32,
}

fn db(e: rusqlite::Error) -> Failure {
    Failure::Retry(format!("local database: {e}"))
}

pub fn device_id(conn: &Connection) -> Result<String, Failure> {
    if let Some(id) = setting(conn, "device_id").map_err(db)? {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    set_setting(conn, "device_id", &id).map_err(db)?;
    Ok(id)
}

pub fn export(conn: &Connection, device: &str) -> Result<Snapshot, Failure> {
    let links = conn
        // EventKit ids belong to one Mac, so they are not shared
        .prepare("SELECT item_id, target, container_id, external_id, etag FROM links WHERE target NOT LIKE 'eventkit%'")
        .and_then(|mut s| {
            s.query_map([], |r| {
                Ok(LinkRow { item_id: r.get(0)?, target: r.get(1)?, container_id: r.get(2)?, external_id: r.get(3)?, etag: r.get(4)? })
            })?
            .collect::<Result<Vec<_>, _>>()
        })
        .map_err(db)?;
    // shortcut: full snapshot with tombstones; move to a delta log or prune when files get large.
    Ok(Snapshot { version: 1, device: device.into(), written_at: now(), items: all_items(conn).map_err(db)?, links })
}

fn when(ts: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(ts).map(|d| d.with_timezone(&Utc)).unwrap_or(DateTime::UNIX_EPOCH)
}

/// Merges another device's snapshot. Never queues pushes: that device pushes its own changes.
pub fn merge(conn: &Connection, snap: &Snapshot, my_device: &str, last_sync: Option<&str>) -> Result<Stats, Failure> {
    let mut stats = Stats::default();
    let tx = conn.unchecked_transaction().map_err(db)?;
    for remote in &snap.items {
        let Some(local) = get_any(&tx, &remote.id).map_err(db)? else {
            upsert_remote(&tx, remote).map_err(db)?;
            stats.added += 1;
            continue;
        };
        if local == *remote {
            continue;
        }
        // Equal timestamps: the larger device id wins, so every device picks the same winner.
        let remote_wins = (when(&remote.updated_at), snap.device.as_str()) > (when(&local.updated_at), my_device);
        if remote_wins {
            if last_sync.is_some_and(|t| when(&local.updated_at) > when(t)) {
                log_conflict(&tx, "device", &local, remote).map_err(db)?;
                stats.conflicts += 1;
            }
            upsert_remote(&tx, remote).map_err(db)?;
            stats.updated += 1;
        }
    }
    for l in &snap.links {
        tx.execute(
            "INSERT OR IGNORE INTO links (item_id, target, container_id, external_id, etag, last_synced_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![l.item_id, l.target, l.container_id, l.external_id, l.etag, now()],
        )
        .map_err(db)?;
    }
    tx.commit().map_err(db)?;
    Ok(stats)
}

fn ok(status: u16, body: Value) -> Result<Value, Failure> {
    match status {
        200..=299 => Ok(body),
        401 => Err(Failure::Auth("Google rejected the login: run `fern login`".into())),
        429 | 500..=599 => Err(Failure::Retry(format!("Drive HTTP {status}"))),
        _ => Err(Failure::Permanent(format!("Drive HTTP {status}: {}", body["error"]["message"].as_str().unwrap_or(""))))
    }
}

/// Downloads and merges every other device's snapshot.
pub fn pull<H: Http>(conn: &Connection, http: &mut H) -> Result<Stats, Failure> {
    let me = device_id(conn)?;
    let last = setting(conn, "last_device_sync").map_err(db)?;
    let mut url = Url::parse(FILES).unwrap();
    url.query_pairs_mut().append_pair("spaces", "appDataFolder").append_pair("fields", "files(id,name)").append_pair("pageSize", "100");
    let (s, list) = http.request("GET", url.as_str(), None)?;
    let list = ok(s, list)?;
    let own = format!("{FILE_PREFIX}{me}.json");
    let mut total = Stats::default();
    for f in list["files"].as_array().into_iter().flatten() {
        let (Some(id), Some(name)) = (f["id"].as_str(), f["name"].as_str()) else { continue };
        if !name.starts_with(FILE_PREFIX) || name == own {
            continue;
        }
        let (s, body) = http.request("GET", &format!("{FILES}/{id}?alt=media"), None)?;
        // A broken or newer-format file from another device must not block this one.
        match serde_json::from_value::<Snapshot>(ok(s, body)?) {
            Ok(snap) if snap.version == 1 => {
                let st = merge(conn, &snap, &me, last.as_deref())?;
                total.added += st.added;
                total.updated += st.updated;
                total.conflicts += st.conflicts;
            }
            _ => total.skipped_files += 1,
        }
    }
    Ok(total)
}

/// Uploads this device's snapshot (creating its file the first time).
pub fn push<H: Http>(conn: &Connection, http: &mut H) -> Result<(), Failure> {
    let me = device_id(conn)?;
    let file_id = match setting(conn, "drive_file_id").map_err(db)? {
        Some(id) => id,
        None => {
            let meta = json!({ "name": format!("{FILE_PREFIX}{me}.json"), "parents": ["appDataFolder"] });
            let (s, b) = http.request("POST", FILES, Some(&meta))?;
            let id = ok(s, b)?["id"].as_str().map(String::from).ok_or_else(|| Failure::Retry("Drive returned no file id".into()))?;
            set_setting(conn, "drive_file_id", &id).map_err(db)?;
            id
        }
    };
    let snap = serde_json::to_value(export(conn, &me)?).expect("snapshot serializes");
    let (s, b) = http.request("PATCH", &format!("https://www.googleapis.com/upload/drive/v3/files/{file_id}?uploadType=media"), Some(&snap))?;
    ok(s, b)?;
    set_setting(conn, "last_device_sync", &now()).map_err(db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create, delete, get, list, open_in_memory, outbox, update};
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    /// In-memory stand-in for the appDataFolder, shared by every simulated device.
    #[derive(Clone, Default)]
    struct Drive(Rc<RefCell<HashMap<String, (String, Value)>>>);
    impl Http for Drive {
        fn request(&mut self, m: &str, u: &str, b: Option<&Value>) -> Result<(u16, Value), Failure> {
            let mut files = self.0.borrow_mut();
            let id = u.split("/files/").nth(1).map(|r| r.split(['?', '/']).next().unwrap().to_string());
            Ok(match (m, id) {
                ("GET", None) => {
                    let all: Vec<_> = files.iter().map(|(id, (n, _))| json!({"id": id, "name": n})).collect();
                    (200, json!({ "files": all }))
                }
                ("GET", Some(id)) => (200, files[&id].1.clone()),
                ("POST", None) => {
                    let id = format!("f{}", files.len());
                    files.insert(id.clone(), (b.unwrap()["name"].as_str().unwrap().into(), Value::Null));
                    (200, json!({ "id": id }))
                }
                ("PATCH", Some(id)) => {
                    files.get_mut(&id).unwrap().1 = b.unwrap().clone();
                    (200, json!({}))
                }
                _ => (400, json!({})),
            })
        }
    }

    fn sync(db: &Connection, drive: &mut Drive) -> Stats {
        let st = pull(db, drive).ok().unwrap();
        push(db, drive).ok().unwrap();
        st
    }
    fn outbox_rows(db: &Connection) -> i64 {
        db.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap()
    }
    fn set_edit(db: &Connection, id: &str, title: &str, ts: &str) {
        db.execute("UPDATE items SET title=?1, updated_at=?2 WHERE id=?3", params![title, ts, id]).unwrap();
    }
    fn two_devices() -> (Connection, Connection, Drive) {
        (open_in_memory().unwrap(), open_in_memory().unwrap(), Drive::default())
    }

    #[test]
    fn item_reaches_other_device_without_queueing_pushes() {
        let (a, b, mut drive) = two_devices();
        let item = Item::new("expense", "coffee", "app");
        create(&a, &item).unwrap();
        assert_eq!(outbox_rows(&a), 1);
        sync(&a, &mut drive);
        let st = sync(&b, &mut drive);
        assert_eq!(st.added, 1);
        assert_eq!(get(&b, &item.id).unwrap().unwrap(), item);
        assert_eq!(outbox_rows(&b), 0); // B must not append a second Sheet row
    }

    #[test]
    fn links_travel_so_the_other_device_can_edit_the_same_event() {
        let (a, b, mut drive) = two_devices();
        let item = Item::new("event", "meet", "app");
        create(&a, &item).unwrap();
        a.execute("DELETE FROM outbox", []).unwrap();
        a.execute("INSERT INTO links (item_id,target,container_id,external_id) VALUES (?1,'google_calendar','primary','ext')", [&item.id]).unwrap();
        sync(&a, &mut drive);
        sync(&b, &mut drive);
        assert_eq!(outbox::link(&b, &item.id, "google_calendar").unwrap().unwrap().external_id, "ext");
        let mut edited = get(&b, &item.id).unwrap().unwrap();
        edited.title = "meet 2".into();
        update(&b, &edited).unwrap();
        assert_eq!(outbox_rows(&b), 1); // B pushes its own edit
    }

    #[test]
    fn concurrent_edits_converge_on_the_newer_one_and_log_the_conflict() {
        let (a, b, mut drive) = two_devices();
        let item = Item::new("note", "base", "app");
        create(&a, &item).unwrap();
        sync(&a, &mut drive);
        sync(&b, &mut drive);
        set_edit(&a, &item.id, "from A", "2999-01-01T00:00:02.000Z");
        set_edit(&b, &item.id, "from B", "2999-01-01T00:00:01.000Z");
        sync(&a, &mut drive);
        let st = sync(&b, &mut drive);
        sync(&a, &mut drive);
        assert_eq!(st.conflicts, 1);
        for d in [&a, &b] {
            assert_eq!(get(d, &item.id).unwrap().unwrap().title, "from A");
        }
        let logged: i64 = b.query_row("SELECT COUNT(*) FROM conflicts", [], |r| r.get(0)).unwrap();
        assert_eq!(logged, 1);
    }

    #[test]
    fn equal_timestamps_still_pick_one_winner() {
        let (a, b, mut drive) = two_devices();
        let item = Item::new("note", "base", "app");
        create(&a, &item).unwrap();
        sync(&a, &mut drive);
        sync(&b, &mut drive);
        set_edit(&a, &item.id, "A", "2999-01-01T00:00:00.000Z");
        set_edit(&b, &item.id, "B", "2999-01-01T00:00:00.000Z");
        for _ in 0..2 {
            sync(&a, &mut drive);
            sync(&b, &mut drive);
        }
        assert_eq!(get(&a, &item.id).unwrap().unwrap().title, get(&b, &item.id).unwrap().unwrap().title);
    }

    #[test]
    fn delete_propagates_and_drops_stale_local_pushes() {
        let (a, b, mut drive) = two_devices();
        let item = Item::new("event", "gone", "app");
        create(&a, &item).unwrap();
        sync(&a, &mut drive);
        sync(&b, &mut drive);
        let mut stale = get(&b, &item.id).unwrap().unwrap();
        stale.title = "late edit".into();
        update(&b, &stale).unwrap();
        set_edit(&b, &item.id, "late edit", "2000-01-01T00:00:00.000Z"); // older than A's delete
        delete(&a, &item.id).unwrap();
        sync(&a, &mut drive);
        sync(&b, &mut drive);
        assert!(get(&b, &item.id).unwrap().is_none());
        assert!(list(&b).unwrap().is_empty());
        assert_eq!(outbox_rows(&b), 0); // B's pending edit was superseded
    }

    #[test]
    fn broken_file_from_another_device_is_skipped() {
        let (a, _b, mut drive) = two_devices();
        drive.0.borrow_mut().insert("x".into(), (format!("{FILE_PREFIX}zzz.json"), json!({"nope": 1})));
        assert_eq!(pull(&a, &mut drive).ok().unwrap().skipped_files, 1);
    }
}
