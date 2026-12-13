//! Client for the Mac helper (docs/helper-api.md): Apple Calendar and Reminders as outbox targets.

use crate::google::Http;
use crate::outbox::{snapshot, Entry, Failure, Link, Remote};
use crate::{get_any, merge_item, outbox, setting, Item, Merge};
use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use chrono::{DateTime, Duration};
use serde_json::{json, Value};
use url::Url;
use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

pub struct HelperHttp {
    base: String,
    token: String,
}

impl Http for HelperHttp {
    fn request(&mut self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value), Failure> {
        let req = ureq::request(method, &format!("{}{path}", self.base))
            .timeout(std::time::Duration::from_secs(90)) // the changes long poll waits up to 60s
            .set("Authorization", &format!("Bearer {}", self.token));
        let res = match body {
            Some(b) => req.send_json(b),
            None => req.call(),
        };
        match res {
            Ok(r) => Ok((r.status(), r.into_json().unwrap_or(Value::Null))),
            Err(ureq::Error::Status(c, r)) => Ok((c, r.into_json().unwrap_or(Value::Null))),
            Err(e) => Err(Failure::Retry(format!("Mac helper: {e}"))),
        }
    }
}

/// The helper child process; killed when dropped.
pub struct HelperProc {
    child: Child,
    pub http: HelperHttp,
}

impl Drop for HelperProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `FERN_HELPER_BIN`, else `FernHelper` next to the running program.
pub fn find_binary() -> Option<PathBuf> {
    std::env::var_os("FERN_HELPER_BIN")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok()?.parent().map(|d| d.join("FernHelper")))
        .filter(|p| p.is_file())
}

pub fn spawn(bin: &Path) -> Result<HelperProc, String> {
    // A fresh random token per launch, only ever in these two processes' memory.
    let token = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    let mut child = Command::new(bin)
        .env("FERN_HELPER_TOKEN", &token)
        .stdin(Stdio::piped()) // closed when we exit, which tells the helper to quit too
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start the Mac helper: {e}"))?;
    let mut line = String::new();
    BufReader::new(child.stdout.take().ok_or("no helper stdout")?).read_line(&mut line).map_err(|e| e.to_string())?;
    let port = serde_json::from_str::<Value>(&line).ok().and_then(|v| v["port"].as_u64());
    match port {
        Some(p) => Ok(HelperProc { child, http: HelperHttp { base: format!("http://127.0.0.1:{p}"), token } }),
        None => {
            let _ = child.kill();
            Err("the Mac helper did not report a port".into())
        }
    }
}

pub struct EventKit<H: Http> {
    pub http: H,
    /// Which Apple calendar / Reminders list to write to; None = the system default.
    pub calendar_id: Option<String>,
    pub list_id: Option<String>,
}

fn classify(status: u16, body: &Value) -> Failure {
    let msg = format!("Mac helper HTTP {status}: {}", body["message"].as_str().unwrap_or(""));
    match status {
        403 => Failure::Auth("allow Calendar/Reminders access for Fern Helper (System Settings > Privacy & Security)".into()),
        500..=599 => Failure::Retry(msg),
        _ => Failure::Permanent(msg),
    }
}

fn event_body(i: &Item, calendar: &Option<String>) -> Result<Value, Failure> {
    let start = i.start_at.as_deref().ok_or_else(|| Failure::Permanent("event has no start time".into()))?;
    let t = DateTime::parse_from_rfc3339(start).map_err(|e| Failure::Permanent(format!("bad start: {e}")))?;
    let end = i.end_at.clone().unwrap_or_else(|| if i.all_day { start.into() } else { (t + Duration::hours(1)).to_rfc3339() });
    Ok(json!({ "calendarId": calendar, "title": i.title, "notes": i.notes, "start": start, "end": end, "allDay": i.all_day }))
}

impl<H: Http> EventKit<H> {
    /// create / update / delete by the same rules for events and reminders.
    fn crud(&mut self, kind: &str, e: &Entry, link: Option<&Link>, body: Result<Value, Failure>) -> Result<Option<Link>, Failure> {
        let make = |id: &str| Link { container_id: None, external_id: id.into(), etag: None };
        match (e.op.as_str(), link) {
            ("delete", None) => Ok(None),
            ("delete", Some(l)) => match self.http.request("DELETE", &format!("/v1/{kind}/{}", l.external_id), None)? {
                (200..=299 | 404, _) => Ok(None), // already gone is fine
                (c, b) => Err(classify(c, &b)),
            },
            ("update", Some(l)) => match self.http.request("PUT", &format!("/v1/{kind}/{}", l.external_id), Some(&body?))? {
                (200..=299, _) => Ok(Some(make(&l.external_id))),
                (404, _) => Err(Failure::Permanent("it was deleted in the Apple app".into())),
                (c, b) => Err(classify(c, &b)),
            },
            // create, or an update whose create never got a link
            _ => match self.http.request("POST", &format!("/v1/{kind}"), Some(&body?))? {
                (200..=299, b) => Ok(Some(make(b["id"].as_str().ok_or_else(|| Failure::Retry("helper returned no id".into()))?))),
                (c, b) => Err(classify(c, &b)),
            },
        }
    }
}

impl<H: Http> Remote for EventKit<H> {
    fn supports(&self, target: &str) -> bool {
        target.starts_with("eventkit")
    }

    fn push(&mut self, e: &Entry, link: Option<&Link>) -> Result<Option<Link>, Failure> {
        let i = snapshot(e);
        match e.target.as_str() {
            "eventkit_event" => self.crud("events", e, link, event_body(&i, &self.calendar_id)),
            // shortcut: due dates keep a time of 00:00, so Reminders shows "12:00 AM" for date-only tasks.
            "eventkit_reminder" => {
                let body = Ok(json!({ "listId": self.list_id, "title": i.title, "notes": i.notes, "due": i.due_at, "completed": i.done_at.is_some() }));
                self.crud("reminders", e, link, body)
            }
            t => Err(Failure::Permanent(format!("unknown target {t}"))),
        }
    }
}

// ---------- Apple -> Fern (EventKit diff) ----------

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    pub added: u32,
    pub updated: u32,
    pub deleted: u32,
    pub conflicts: u32,
}

fn db(e: rusqlite::Error) -> Failure {
    Failure::Retry(format!("local database: {e}"))
}

fn instant(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc))
}

fn millis(s: &str) -> String {
    instant(s).unwrap_or_else(Utc::now).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn same_time(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => instant(x) == instant(y),
        (None, None) => true,
        _ => false,
    }
}

fn link_for(conn: &Connection, target: &str, id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT item_id FROM links WHERE target=?1 AND external_id=?2", [target, id], |r| r.get(0)).optional()
}

fn set_link(conn: &Connection, item: &str, target: &str, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO links (item_id,target,external_id,last_synced_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT(item_id,target) DO UPDATE SET external_id=?3, last_synced_at=?4",
        params![item, target, id, outbox::now()],
    )?;
    Ok(())
}

/// Applies one Apple object. `fresh` is the item rebuilt from Apple's data; content equal to what we
/// hold is skipped (it is the echo of our own write), otherwise last-write-wins on Apple's `modified`.
fn apply(conn: &Connection, target: &str, apple_id: &str, fresh: Item, modified: Option<&str>, last_sync: Option<&str>, st: &mut Stats) -> Result<(), Failure> {
    let known = link_for(conn, target, apple_id).map_err(db)?;
    let mut item = fresh;
    if let Some(local) = known.as_deref().map(|id| get_any(conn, id)).transpose().map_err(db)?.flatten() {
        let unchanged = local.deleted_at.is_none()
            && local.title == item.title
            && local.notes == item.notes
            && local.all_day == item.all_day
            && local.done_at.is_some() == item.done_at.is_some()
            && same_time(&local.start_at, &item.start_at)
            && same_time(&local.end_at, &item.end_at)
            && same_time(&local.due_at, &item.due_at);
        if unchanged {
            return Ok(());
        }
        // keep what Apple does not carry
        (item.id, item.kind, item.created_at, item.origin, item.amount, item.currency, item.tags) =
            (local.id, local.kind, local.created_at, local.origin, local.amount, local.currency, local.tags);
    } else {
        item.id = uuid::Uuid::now_v7().to_string();
    }
    item.updated_at = millis(modified.unwrap_or(""));
    match merge_item(conn, &item, false, last_sync, "eventkit").map_err(db)? {
        Merge::Added => st.added += 1,
        Merge::Updated => st.updated += 1,
        Merge::Conflict => {
            st.updated += 1;
            st.conflicts += 1;
        }
        Merge::Kept => {}
    }
    set_link(conn, &item.id, target, apple_id).map_err(db)?;
    Ok(())
}

/// Linked items that vanished from Apple's answer were deleted there: tombstone them.
fn tombstone_missing(conn: &Connection, target: &str, seen: &[String], in_scope: impl Fn(&Item) -> bool, st: &mut Stats) -> Result<(), Failure> {
    let linked: Vec<(String, String)> = conn
        .prepare("SELECT item_id, external_id FROM links WHERE target=?1")
        .and_then(|mut s| s.query_map([target], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .map_err(db)?;
    for (item_id, apple_id) in linked {
        let Some(mut item) = get_any(conn, &item_id).map_err(db)? else { continue };
        if seen.contains(&apple_id) || item.deleted_at.is_some() || !in_scope(&item) {
            continue;
        }
        // Never older than what we hold (clocks differ between devices), or the delete would lose its own merge.
        let now = outbox::now().max(item.updated_at.clone());
        (item.deleted_at, item.updated_at) = (Some(now.clone()), now);
        merge_item(conn, &item, true, None, "eventkit").map_err(db)?;
        conn.execute("DELETE FROM outbox WHERE item_id=?1", [&item_id]).map_err(db)?;
        st.deleted += 1;
    }
    Ok(())
}

fn get<H: Http>(http: &mut H, path: &str) -> Result<Value, Failure> {
    match http.request("GET", path, None)? {
        (200..=299, b) => Ok(b),
        (c, b) => Err(classify(c, &b)),
    }
}

/// Pulls Apple Calendar events and Reminders into the database. Calendars that are Google accounts are
/// skipped: they come through the Google API (one write path / one read path per calendar).
pub fn pull<H: Http>(conn: &Connection, http: &mut H) -> Result<Stats, Failure> {
    let mut st = Stats::default();
    let last = setting(conn, "last_eventkit_pull").map_err(db)?;
    let (from, to) = (Utc::now() - Duration::days(30), Utc::now() + Duration::days(365));
    let cals = get(http, "/v1/calendars")?;
    let cals = cals.as_array().cloned().unwrap_or_default();
    // No calendars at all means no access (or nothing set up): never read that as "everything was deleted".
    if cals.is_empty() {
        return Ok(st);
    }
    let is_google = |c: &Value| {
        let src = c["source"].as_str().unwrap_or("").to_lowercase();
        src.contains("google") || src.contains("gmail")
    };

    let mut seen = vec![];
    for c in cals.iter().filter(|c| c["kind"] == "event" && !is_google(c)) {
        let id = c["id"].as_str().unwrap_or("");
        let q = Url::parse_with_params("http://x/v1/events", [("calendar", id), ("from", &from.to_rfc3339_opts(SecondsFormat::Secs, true)), ("to", &to.to_rfc3339_opts(SecondsFormat::Secs, true))]).unwrap();
        for e in get(http, &format!("/v1/events?{}", q.query().unwrap()))?.as_array().into_iter().flatten() {
            let Some(aid) = e["id"].as_str() else { continue };
            seen.push(aid.to_string());
            let mut i = Item::new("event", e["title"].as_str().unwrap_or("(untitled)"), "eventkit");
            (i.notes, i.start_at, i.end_at, i.all_day) = (text(&e["notes"]), text(&e["start"]), text(&e["end"]), e["allDay"].as_bool().unwrap_or(false));
            apply(conn, "eventkit_event", aid, i, e["modified"].as_str(), last.as_deref(), &mut st)?;
        }
    }
    let in_window = |i: &Item| i.start_at.as_deref().and_then(instant).is_some_and(|t| t >= from && t < to);
    tombstone_missing(conn, "eventkit_event", &seen, in_window, &mut st)?;

    let mut seen = vec![];
    // Reminders may be denied separately from Calendar; then skip them without touching local tasks.
    match http.request("GET", "/v1/reminders?completed=1", None)? {
        (200..=299, list) => {
            for r in list.as_array().into_iter().flatten() {
                let Some(aid) = r["id"].as_str() else { continue };
                seen.push(aid.to_string());
                let mut i = Item::new("task", r["title"].as_str().unwrap_or("(untitled)"), "eventkit");
                (i.notes, i.due_at) = (text(&r["notes"]), text(&r["due"]));
                if r["completed"].as_bool().unwrap_or(false) {
                    i.done_at = Some(millis(r["modified"].as_str().unwrap_or("")));
                }
                apply(conn, "eventkit_reminder", aid, i, r["modified"].as_str(), last.as_deref(), &mut st)?;
            }
            tombstone_missing(conn, "eventkit_reminder", &seen, |_| true, &mut st)?;
        }
        (403, _) => {}
        (c, b) => return Err(classify(c, &b)),
    }
    crate::set_setting(conn, "last_eventkit_pull", &outbox::now()).map_err(db)?;
    Ok(st)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fake {
        replies: VecDeque<(u16, Value)>,
        calls: Vec<(String, String, Option<Value>)>,
    }
    impl Http for Fake {
        fn request(&mut self, m: &str, u: &str, b: Option<&Value>) -> Result<(u16, Value), Failure> {
            self.calls.push((m.into(), u.into(), b.cloned()));
            Ok(self.replies.pop_front().unwrap_or((200, json!({}))))
        }
    }
    fn ek(replies: Vec<(u16, Value)>) -> EventKit<Fake> {
        EventKit { http: Fake { replies: replies.into(), calls: vec![] }, calendar_id: Some("CAL".into()), list_id: None }
    }
    fn entry(item: &Item, target: &str, op: &str) -> Entry {
        Entry { id: 1, item_id: item.id.clone(), target: target.into(), op: op.into(), payload: serde_json::to_string(item).unwrap(), attempts: 0 }
    }
    fn timed() -> Item {
        let mut i = Item::new("event", "meet", "t");
        i.start_at = Some("2030-05-01T15:00:00+07:00".into());
        i
    }
    fn link(id: &str) -> Link {
        Link { container_id: None, external_id: id.into(), etag: None }
    }

    #[test]
    fn creates_an_event_and_remembers_the_id() {
        let mut k = ek(vec![(200, json!({"id": "E1"}))]);
        let l = k.push(&entry(&timed(), "eventkit_event", "create"), None).ok().unwrap().unwrap();
        let (m, u, b) = &k.http.calls[0];
        assert_eq!((m.as_str(), u.as_str(), l.external_id.as_str()), ("POST", "/v1/events", "E1"));
        let b = b.as_ref().unwrap();
        assert_eq!((b["calendarId"].as_str(), b["end"].as_str()), (Some("CAL"), Some("2030-05-01T16:00:00+07:00")));
    }

    #[test]
    fn update_puts_by_id_and_delete_tolerates_404() {
        let it = timed();
        let mut k = ek(vec![]);
        k.push(&entry(&it, "eventkit_event", "update"), Some(&link("E1"))).ok().unwrap();
        assert_eq!((k.http.calls[0].0.as_str(), k.http.calls[0].1.as_str()), ("PUT", "/v1/events/E1"));
        let mut k = ek(vec![(404, json!({}))]);
        assert!(k.push(&entry(&it, "eventkit_event", "delete"), Some(&link("E1"))).ok().unwrap().is_none());
        let mut k = ek(vec![(404, json!({}))]);
        assert!(matches!(k.push(&entry(&it, "eventkit_event", "update"), Some(&link("E1"))), Err(Failure::Permanent(_))));
    }

    #[test]
    fn missing_permission_asks_the_user_instead_of_failing() {
        let mut k = ek(vec![(403, json!({"error": "access_denied"}))]);
        assert!(matches!(k.push(&entry(&timed(), "eventkit_event", "create"), None), Err(Failure::Auth(_))));
    }

    #[test]
    fn reminders_carry_the_due_date() {
        let mut t = Item::new("task", "milk", "t");
        t.due_at = Some("2030-05-02T00:00:00+07:00".into());
        let mut k = ek(vec![(200, json!({"id": "R1"}))]);
        k.push(&entry(&t, "eventkit_reminder", "create"), None).ok().unwrap();
        assert_eq!(k.http.calls[0].1, "/v1/reminders");
        assert_eq!(k.http.calls[0].2.as_ref().unwrap()["due"], "2030-05-02T00:00:00+07:00");
    }

    // ----- pull -----

    /// Answers by path like the real helper would.
    struct Mac {
        calendars: Value,
        events: Value,
        reminders: (u16, Value),
        requests: Vec<String>,
    }
    impl Http for Mac {
        fn request(&mut self, _: &str, p: &str, _: Option<&Value>) -> Result<(u16, Value), Failure> {
            self.requests.push(p.into());
            Ok(if p.starts_with("/v1/calendars") {
                (200, self.calendars.clone())
            } else if p.starts_with("/v1/events") {
                (200, self.events.clone())
            } else {
                self.reminders.clone()
            })
        }
    }
    fn mac(events: Value, reminders: Value) -> Mac {
        Mac {
            calendars: json!([
                {"id": "icloud", "title": "Home", "source": "iCloud", "kind": "event"},
                {"id": "goog", "title": "me@gmail.com", "source": "Google", "kind": "event"},
                {"id": "rem", "title": "Reminders", "source": "iCloud", "kind": "reminder"}
            ]),
            events,
            reminders: (200, reminders),
            requests: vec![],
        }
    }
    fn soon(days: i64) -> String {
        (Utc::now() + Duration::days(days)).to_rfc3339_opts(SecondsFormat::Secs, true)
    }
    fn aev(id: &str, title: &str, modified: &str) -> Value {
        json!({"id": id, "title": title, "notes": "", "start": soon(2), "end": soon(2), "allDay": false, "modified": modified})
    }
    fn rows(db: &Connection) -> i64 {
        db.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn apple_events_and_reminders_are_imported_without_queueing_pushes() {
        let db = crate::open_in_memory().unwrap();
        let rem = json!([{"id": "r1", "title": "milk", "notes": "", "due": soon(1), "completed": true, "modified": "2030-01-01T00:00:00Z"}]);
        let mut h = mac(json!([aev("e1", "dinner", "2030-01-01T00:00:00Z")]), rem);
        let st = pull(&db, &mut h).ok().unwrap();
        assert_eq!((st.added, rows(&db)), (2, 0));
        let items = crate::list(&db).unwrap();
        let task = items.iter().find(|i| i.kind == "task").unwrap();
        assert!(task.done_at.is_some() && task.origin == "eventkit");
        // the Google-backed calendar is read through the Google API only
        assert!(h.requests.iter().any(|r| r.contains("calendar=icloud")) && !h.requests.iter().any(|r| r.contains("calendar=goog")));
    }

    #[test]
    fn our_own_write_coming_back_is_not_a_change() {
        let db = crate::open_in_memory().unwrap();
        let mut h = mac(json!([aev("e1", "dinner", "2030-01-01T00:00:00Z")]), json!([]));
        pull(&db, &mut h).ok().unwrap();
        let again = pull(&db, &mut h).ok().unwrap();
        assert_eq!(again, Stats::default());
        assert_eq!(crate::list(&db).unwrap().len(), 1);
    }

    #[test]
    fn a_newer_apple_edit_wins_and_an_older_one_does_not() {
        let db = crate::open_in_memory().unwrap();
        pull(&db, &mut mac(json!([aev("e1", "dinner", "2030-01-01T00:00:00Z")]), json!([]))).ok().unwrap();
        let id = crate::list(&db).unwrap()[0].id.clone();
        pull(&db, &mut mac(json!([aev("e1", "dinner at 8", "2999-01-01T00:00:00Z")]), json!([]))).ok().unwrap();
        assert_eq!(crate::get(&db, &id).unwrap().unwrap().title, "dinner at 8");
        pull(&db, &mut mac(json!([aev("e1", "stale", "2000-01-01T00:00:00Z")]), json!([]))).ok().unwrap();
        assert_eq!(crate::get(&db, &id).unwrap().unwrap().title, "dinner at 8");
    }

    #[test]
    fn deleting_in_apple_deletes_here_but_only_inside_the_window() {
        let db = crate::open_in_memory().unwrap();
        pull(&db, &mut mac(json!([aev("e1", "dinner", "2030-01-01T00:00:00Z")]), json!([]))).ok().unwrap();
        let mut far = Item::new("event", "far future", "app");
        far.start_at = Some(soon(900));
        crate::create(&db, &far).unwrap();
        db.execute("INSERT INTO links (item_id,target,external_id) VALUES (?1,'eventkit_event','far')", [&far.id]).unwrap();
        let st = pull(&db, &mut mac(json!([]), json!([]))).ok().unwrap();
        assert_eq!(st.deleted, 1);
        assert_eq!(crate::list(&db).unwrap().iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["far future"]);
    }

    #[test]
    fn no_calendars_means_no_access_and_nothing_is_deleted() {
        let db = crate::open_in_memory().unwrap();
        pull(&db, &mut mac(json!([aev("e1", "dinner", "2030-01-01T00:00:00Z")]), json!([]))).ok().unwrap();
        let mut denied = mac(json!([]), json!([]));
        denied.calendars = json!([]);
        assert_eq!(pull(&db, &mut denied).ok().unwrap(), Stats::default());
        assert_eq!(crate::list(&db).unwrap().len(), 1);
    }

    #[test]
    fn reminders_denied_is_skipped_without_touching_tasks() {
        let db = crate::open_in_memory().unwrap();
        pull(&db, &mut mac(json!([]), json!([{"id": "r1", "title": "milk", "notes": "", "due": null, "completed": false, "modified": "2030-01-01T00:00:00Z"}]))).ok().unwrap();
        let mut h = mac(json!([]), json!([]));
        h.reminders = (403, json!({"error": "access_denied"}));
        assert_eq!(pull(&db, &mut h).ok().unwrap(), Stats::default());
        assert_eq!(crate::list(&db).unwrap().len(), 1);
    }

    #[test]
    fn completing_a_task_here_completes_the_reminder() {
        let db = crate::open_in_memory().unwrap();
        crate::set_setting(&db, "reminders_target", "eventkit").unwrap();
        let t = Item::new("task", "milk", "app");
        crate::create(&db, &t).unwrap();
        db.execute("INSERT INTO links (item_id,target,external_id) VALUES (?1,'eventkit_reminder','R1')", [&t.id]).unwrap();
        db.execute("DELETE FROM outbox", []).unwrap();
        assert!(crate::set_done(&db, &t.id, true).unwrap());
        let e = db.query_row("SELECT id, item_id, target, op, payload, attempts FROM outbox", [], |r| {
            Ok(Entry { id: r.get(0)?, item_id: r.get(1)?, target: r.get(2)?, op: r.get(3)?, payload: r.get(4)?, attempts: r.get(5)? })
        }).unwrap();
        let mut k = ek(vec![]);
        k.push(&e, Some(&link("R1"))).ok().unwrap();
        assert_eq!(k.http.calls[0].2.as_ref().unwrap()["completed"], true);
    }

    #[test]
    fn eventkit_links_are_not_shared_between_devices() {
        let db = crate::open_in_memory().unwrap();
        let it = timed();
        crate::create(&db, &it).unwrap();
        db.execute("INSERT INTO links (item_id,target,external_id) VALUES (?1,'eventkit_event','E1'),(?1,'google_calendar','G1')", [&it.id]).unwrap();
        let snap = crate::devsync::export(&db, "d").ok().unwrap();
        assert_eq!(snap.links.iter().map(|l| l.target.as_str()).collect::<Vec<_>>(), ["google_calendar"]);
    }
}
