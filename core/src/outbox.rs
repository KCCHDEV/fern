//! Outbox: every write to an external service is queued here and retried with backoff.
//! One lane per (item_id, target): only the oldest row of a lane runs, so an update can
//! never overtake its create.

use crate::{setting, Item};
use chrono::{Duration, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Result};

pub const MAX_ATTEMPTS: u32 = 8;

/// Fixed-format UTC, so SQL string comparison of `next_attempt_at` is correct.
pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Where an item is pushed. An item that already lives somewhere keeps being updated there (sync rule 3:
/// same object, no copies); settings only decide where a *new* item goes.
/// Settings, per device: `event_target` = google|eventkit, `reminders_target` = eventkit|off.
/// expense/habit -> Sheets (append-only log, create only).
fn targets(conn: &Connection, item: &Item, op: &str) -> Result<Vec<&'static str>> {
    const EVENT: [&str; 2] = ["google_calendar", "eventkit_event"];
    const TASK: [&str; 1] = ["eventkit_reminder"];
    let homes: &[&'static str] = match item.kind.as_str() {
        "event" => &EVENT,
        "task" => &TASK,
        _ => &[],
    };
    if op != "create" {
        let mut current = vec![];
        for t in homes {
            if link(conn, &item.id, t)?.is_some() {
                current.push(*t);
            }
        }
        if !current.is_empty() {
            return Ok(current);
        }
    }
    Ok(match (item.kind.as_str(), op) {
        ("event", _) if setting(conn, "event_target")?.as_deref() == Some("eventkit") => vec!["eventkit_event"],
        ("event", _) => vec!["google_calendar"],
        ("task", _) if setting(conn, "reminders_target")?.as_deref() == Some("eventkit") => vec!["eventkit_reminder"],
        ("expense" | "habit", "create") => vec!["google_sheets"],
        _ => vec![],
    })
}

pub struct Link {
    pub container_id: Option<String>,
    pub external_id: String,
    pub etag: Option<String>,
}

pub struct Entry {
    pub id: i64,
    pub item_id: String,
    pub target: String,
    pub op: String,
    pub payload: String,
    pub attempts: u32,
}

#[derive(Debug)]
pub enum Failure {
    /// Transient: retry with backoff.
    Retry(String),
    /// Will never succeed (bad request): stop retrying, keep the row and error visible.
    Permanent(String),
    /// Needs the user (e.g. `fern login`): stop the run without burning attempts.
    Auth(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let (Failure::Retry(m) | Failure::Permanent(m) | Failure::Auth(m)) = self;
        f.write_str(m)
    }
}

pub trait Remote {
    /// Rows for targets this remote cannot reach right now stay queued, untouched.
    fn supports(&self, _target: &str) -> bool {
        true
    }
    /// Returns the link to store (create/update) or None (delete).
    fn push(&mut self, e: &Entry, link: Option<&Link>) -> std::result::Result<Option<Link>, Failure>;
}

/// Call inside the same transaction as the item write, so a change is never lost.
pub fn enqueue(conn: &Connection, item: &Item, op: &str) -> Result<()> {
    for target in targets(conn, item, op)? {
        if op == "delete" {
            // Superseded: drop the lane's pending work; only tell the remote if it ever got the item.
            conn.execute("DELETE FROM outbox WHERE item_id=?1 AND target=?2", params![item.id, target])?;
            if link(conn, &item.id, target)?.is_none() {
                continue;
            }
        }
        // A create that failed for good would block the lane forever; a new edit gets a fresh start.
        conn.execute("DELETE FROM outbox WHERE item_id=?1 AND target=?2 AND attempts>=?3", params![item.id, target, MAX_ATTEMPTS])?;
        conn.execute(
            "INSERT INTO outbox (item_id, target, op, payload) VALUES (?1,?2,?3,?4)",
            params![item.id, target, op, serde_json::to_string(item).expect("item serializes")],
        )?;
    }
    Ok(())
}

pub fn link(conn: &Connection, item_id: &str, target: &str) -> Result<Option<Link>> {
    conn.query_row(
        "SELECT container_id, external_id, etag FROM links WHERE item_id=?1 AND target=?2",
        [item_id, target],
        |r| Ok(Link { container_id: r.get(0)?, external_id: r.get(1)?, etag: r.get(2)? }),
    )
    .optional()
}

/// Test helper: which item a Google event id is linked to.
#[cfg(test)]
pub fn link_item(conn: &Connection, gid: &str) -> String {
    conn.query_row("SELECT item_id FROM links WHERE external_id=?1", [gid], |r| r.get(0)).unwrap()
}

fn backoff_secs(attempts: u32) -> i64 {
    (30i64 << attempts.min(10)).min(3600)
}

#[derive(Debug, Default, PartialEq)]
pub struct Report {
    pub done: u32,
    pub retried: u32,
    pub failed: u32,
    pub auth_error: Option<String>,
}

pub fn process(conn: &Connection, remote: &mut dyn Remote) -> Result<Report> {
    let mut report = Report::default();
    // A target that needs the user (sign-in, permission) is skipped for this run; the others carry on.
    let mut blocked: Vec<String> = vec![];
    loop {
        let due: Vec<Entry> =
            due_entries(conn)?.into_iter().filter(|e| remote.supports(&e.target) && !blocked.contains(&e.target)).collect();
        if due.is_empty() {
            return Ok(report);
        }
        for e in due {
            if blocked.contains(&e.target) {
                continue; // an earlier row of this batch just hit a login problem
            }
            let existing = link(conn, &e.item_id, &e.target)?;
            match remote.push(&e, existing.as_ref()) {
                Ok(new_link) => {
                    let tx = conn.unchecked_transaction()?;
                    match new_link {
                        Some(l) => {
                            tx.execute(
                                "INSERT INTO links (item_id,target,container_id,external_id,etag,last_synced_at)
                                 VALUES (?1,?2,?3,?4,?5,?6)
                                 ON CONFLICT(item_id,target) DO UPDATE SET container_id=?3, external_id=?4, etag=?5, last_synced_at=?6",
                                params![e.item_id, e.target, l.container_id, l.external_id, l.etag, now()],
                            )?;
                        }
                        None => {
                            tx.execute("DELETE FROM links WHERE item_id=?1 AND target=?2", params![e.item_id, e.target])?;
                        }
                    }
                    tx.execute("DELETE FROM outbox WHERE id=?1", [e.id])?;
                    tx.commit()?;
                    report.done += 1;
                }
                Err(Failure::Auth(msg)) => {
                    conn.execute("UPDATE outbox SET last_error=?1 WHERE id=?2", params![msg, e.id])?;
                    report.auth_error.get_or_insert(msg);
                    blocked.push(e.target.clone());
                }
                Err(Failure::Permanent(msg)) => {
                    conn.execute("UPDATE outbox SET attempts=?1, last_error=?2 WHERE id=?3", params![MAX_ATTEMPTS, msg, e.id])?;
                    report.failed += 1;
                }
                Err(Failure::Retry(msg)) => {
                    let attempts = e.attempts + 1;
                    let next = (Utc::now() + Duration::seconds(backoff_secs(attempts))).to_rfc3339_opts(SecondsFormat::Millis, true);
                    conn.execute(
                        "UPDATE outbox SET attempts=?1, next_attempt_at=?2, last_error=?3 WHERE id=?4",
                        params![attempts, next, msg, e.id],
                    )?;
                    if attempts >= MAX_ATTEMPTS { report.failed += 1 } else { report.retried += 1 }
                }
            }
        }
    }
}

fn due_entries(conn: &Connection) -> Result<Vec<Entry>> {
    conn.prepare(
        "SELECT id, item_id, target, op, payload, attempts FROM outbox o
         WHERE id = (SELECT MIN(id) FROM outbox WHERE item_id=o.item_id AND target=o.target)
           AND attempts < ?1 AND (next_attempt_at IS NULL OR next_attempt_at <= ?2)
         ORDER BY id",
    )?
    .query_map(params![MAX_ATTEMPTS, now()], |r| {
        Ok(Entry { id: r.get(0)?, item_id: r.get(1)?, target: r.get(2)?, op: r.get(3)?, payload: r.get(4)?, attempts: r.get(5)? })
    })?
    .collect()
}

/// Sends each row to the remote that owns its target (by prefix: "google", "eventkit").
pub struct Router<'a>(pub Vec<(&'static str, &'a mut dyn Remote)>);

impl Remote for Router<'_> {
    fn supports(&self, target: &str) -> bool {
        self.0.iter().any(|(p, r)| target.starts_with(p) && r.supports(target))
    }
    fn push(&mut self, e: &Entry, link: Option<&Link>) -> std::result::Result<Option<Link>, Failure> {
        for (prefix, r) in self.0.iter_mut() {
            if e.target.starts_with(*prefix) {
                return r.push(e, link);
            }
        }
        Err(Failure::Permanent(format!("no remote for {}", e.target)))
    }
}

/// The item as it was when queued.
pub fn snapshot(e: &Entry) -> Item {
    serde_json::from_str(&e.payload).expect("outbox payload is an Item")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create, delete, open_in_memory, update};
    use std::collections::VecDeque;

    /// Scripted remote: pops one outcome per push, records "op:title".
    #[derive(Default)]
    struct Fake {
        script: VecDeque<std::result::Result<(), Failure>>,
        calls: Vec<String>,
    }
    impl Remote for Fake {
        fn push(&mut self, e: &Entry, _: Option<&Link>) -> std::result::Result<Option<Link>, Failure> {
            self.calls.push(format!("{}:{}", e.op, snapshot(e).title));
            match self.script.pop_front().unwrap_or(Ok(())) {
                Ok(()) if e.op == "delete" => Ok(None),
                Ok(()) => Ok(Some(Link { container_id: Some("cal".into()), external_id: "ext1".into(), etag: None })),
                Err(f) => Err(f),
            }
        }
    }

    fn event(title: &str) -> Item {
        Item::new("event", title, "test")
    }
    fn count(db: &Connection) -> i64 {
        db.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap()
    }
    fn expire(db: &Connection) {
        db.execute("UPDATE outbox SET next_attempt_at=NULL", []).unwrap();
    }

    #[test]
    fn routes_by_type_and_stores_link() {
        let db = open_in_memory().unwrap();
        create(&db, &Item::new("note", "n", "t")).unwrap();
        create(&db, &Item::new("task", "t", "t")).unwrap();
        assert_eq!(count(&db), 0);
        create(&db, &Item::new("expense", "e", "t")).unwrap();
        let ev = event("meet");
        create(&db, &ev).unwrap();
        assert_eq!(count(&db), 2);

        let mut fake = Fake::default();
        let r = process(&db, &mut fake).unwrap();
        assert_eq!((r.done, count(&db)), (2, 0));
        assert_eq!(link(&db, &ev.id, "google_calendar").unwrap().unwrap().external_id, "ext1");
    }

    #[test]
    fn update_waits_for_a_failed_create() {
        let db = open_in_memory().unwrap();
        let mut ev = event("v1");
        create(&db, &ev).unwrap();
        ev.title = "v2".into();
        update(&db, &ev).unwrap();

        let mut fake = Fake::default();
        fake.script.push_back(Err(Failure::Retry("boom".into())));
        let r = process(&db, &mut fake).unwrap();
        assert_eq!((r.done, r.retried), (0, 1));
        assert_eq!(fake.calls, ["create:v1"]); // update did not overtake

        expire(&db);
        process(&db, &mut fake).unwrap();
        assert_eq!(fake.calls, ["create:v1", "create:v1", "update:v2"]);
        assert_eq!(count(&db), 0);
    }

    #[test]
    fn retry_backs_off_then_gives_up() {
        let db = open_in_memory().unwrap();
        create(&db, &event("x")).unwrap();
        let mut fake = Fake::default();
        for _ in 0..MAX_ATTEMPTS {
            fake.script.push_back(Err(Failure::Retry("down".into())));
            process(&db, &mut fake).unwrap();
            let r = process(&db, &mut fake).unwrap(); // still backing off: nothing due
            assert_eq!(r, Report::default());
            expire(&db);
        }
        let (attempts, err): (u32, String) =
            db.query_row("SELECT attempts, last_error FROM outbox", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((attempts, err.as_str()), (MAX_ATTEMPTS, "down"));
        assert_eq!(process(&db, &mut fake).unwrap(), Report::default()); // exhausted rows are skipped
    }

    #[test]
    fn permanent_failure_stops_retrying() {
        let db = open_in_memory().unwrap();
        create(&db, &event("bad")).unwrap();
        let mut fake = Fake::default();
        fake.script.push_back(Err(Failure::Permanent("400".into())));
        assert_eq!(process(&db, &mut fake).unwrap().failed, 1);
        assert_eq!(process(&db, &mut fake).unwrap(), Report::default());
        assert_eq!(count(&db), 1);
    }

    #[test]
    fn one_target_needing_a_login_does_not_stop_the_others() {
        struct Split;
        impl Remote for Split {
            fn push(&mut self, e: &Entry, _: Option<&Link>) -> std::result::Result<Option<Link>, Failure> {
                if e.target == "google_calendar" {
                    Err(Failure::Auth("sign in".into()))
                } else {
                    Ok(Some(Link { container_id: None, external_id: "x".into(), etag: None }))
                }
            }
        }
        let db = open_in_memory().unwrap();
        create(&db, &event("to google")).unwrap();
        create(&db, &event("to google too")).unwrap();
        crate::set_setting(&db, "reminders_target", "eventkit").unwrap();
        create(&db, &Item::new("task", "to apple", "t")).unwrap();
        let r = process(&db, &mut Split).unwrap();
        assert_eq!((r.done, r.auth_error.as_deref()), (1, Some("sign in")));
        assert_eq!(count(&db), 2); // both Google rows wait, attempts untouched
        let attempts: u32 = db.query_row("SELECT MAX(attempts) FROM outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(attempts, 0);
    }

    #[test]
    fn a_new_edit_unblocks_a_lane_whose_create_failed_for_good() {
        let db = open_in_memory().unwrap();
        let mut ev = event("no time yet");
        create(&db, &ev).unwrap();
        let mut fake = Fake::default();
        fake.script.push_back(Err(Failure::Permanent("needs start".into())));
        process(&db, &mut fake).unwrap();
        ev.title = "now with time".into();
        update(&db, &ev).unwrap();
        assert_eq!(process(&db, &mut fake).unwrap().done, 1);
        assert_eq!(fake.calls.last().unwrap(), "update:now with time");
    }

    #[test]
    fn auth_failure_aborts_without_burning_attempts() {
        let db = open_in_memory().unwrap();
        create(&db, &event("a")).unwrap();
        create(&db, &event("b")).unwrap();
        let mut fake = Fake::default();
        fake.script.push_back(Err(Failure::Auth("run fern login".into())));
        let r = process(&db, &mut fake).unwrap();
        assert_eq!(r.auth_error.as_deref(), Some("run fern login"));
        assert_eq!(fake.calls.len(), 1);
        let attempts: u32 = db.query_row("SELECT MAX(attempts) FROM outbox", [], |r| r.get(0)).unwrap();
        assert_eq!(attempts, 0);
    }

    #[test]
    fn delete_before_sync_drops_everything() {
        let db = open_in_memory().unwrap();
        let ev = event("gone");
        create(&db, &ev).unwrap();
        delete(&db, &ev.id).unwrap();
        assert_eq!(count(&db), 0);
    }

    #[test]
    fn delete_after_sync_removes_remote_and_link() {
        let db = open_in_memory().unwrap();
        let ev = event("gone");
        create(&db, &ev).unwrap();
        let mut fake = Fake::default();
        process(&db, &mut fake).unwrap();
        delete(&db, &ev.id).unwrap();
        process(&db, &mut fake).unwrap();
        assert_eq!(fake.calls, ["create:gone", "delete:gone"]);
        assert!(link(&db, &ev.id, "google_calendar").unwrap().is_none());
    }

    #[test]
    fn settings_choose_the_targets_and_unreachable_ones_wait() {
        let db = open_in_memory().unwrap();
        crate::set_setting(&db, "event_target", "eventkit").unwrap();
        crate::set_setting(&db, "reminders_target", "eventkit").unwrap();
        create(&db, &event("meet")).unwrap();
        create(&db, &Item::new("task", "milk", "t")).unwrap();
        let targets: Vec<String> =
            db.prepare("SELECT target FROM outbox ORDER BY id").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert_eq!(targets, ["eventkit_event", "eventkit_reminder"]);

        struct OnlyGoogle;
        impl Remote for OnlyGoogle {
            fn supports(&self, t: &str) -> bool {
                t.starts_with("google")
            }
            fn push(&mut self, _: &Entry, _: Option<&Link>) -> std::result::Result<Option<Link>, Failure> {
                panic!("must not be called")
            }
        }
        let mut g = OnlyGoogle;
        let r = process(&db, &mut Router(vec![("google", &mut g)])).unwrap();
        assert_eq!((r, count(&db)), (Report::default(), 2)); // still queued for when the helper is there
    }

    #[test]
    fn an_item_keeps_being_updated_where_it_already_lives() {
        let db = open_in_memory().unwrap();
        crate::set_setting(&db, "event_target", "eventkit").unwrap();
        // imported from Google (linked there) while this Mac is set to write new events to Apple Calendar
        let mut from_google = event("dentist");
        from_google.origin = "google".into();
        crate::upsert_remote(&db, &from_google).unwrap();
        db.execute("INSERT INTO links (item_id,target,external_id) VALUES (?1,'google_calendar','g1')", [&from_google.id]).unwrap();
        from_google.title = "dentist 2".into();
        update(&db, &from_google).unwrap();
        // created here (new events go to Apple), then the setting flips back to Google
        let mine = event("lunch");
        create(&db, &mine).unwrap();
        db.execute("DELETE FROM outbox WHERE item_id=?1", [&mine.id]).unwrap();
        db.execute("INSERT INTO links (item_id,target,external_id) VALUES (?1,'eventkit_event','a1')", [&mine.id]).unwrap();
        crate::set_setting(&db, "event_target", "google").unwrap();
        let mut edited = mine.clone();
        edited.title = "lunch 2".into();
        update(&db, &edited).unwrap();
        delete(&db, &mine.id).unwrap();
        let rows: Vec<(String, String)> = db
            .prepare("SELECT target, op FROM outbox ORDER BY id").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        assert_eq!(rows, [("google_calendar".into(), "update".into()), ("eventkit_event".into(), "delete".into())]);
    }

    #[test]
    fn failed_item_write_queues_nothing() {
        let db = open_in_memory().unwrap();
        let mut bad = event("x");
        bad.kind = "bogus".into();
        assert!(create(&db, &bad).is_err());
        assert_eq!(count(&db), 0);
    }
}
