//! Google Calendar -> Fern: incremental pull with a syncToken (sync rule 5).
//! Applying a pulled event never queues a push: Google already has it.

use crate::google::{api_url, Http};
use crate::outbox::{now, Failure};
use crate::{merge_item, setting, set_setting, Item, Merge};
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use url::Url;

const TARGET: &str = "google_calendar";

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

/// One Google event, reduced to what Fern stores.
#[derive(Debug, PartialEq)]
pub struct Change {
    pub gid: String,
    pub etag: Option<String>,
    pub updated: String,
    pub cancelled: bool,
    pub title: String,
    pub notes: Option<String>,
    pub start: Option<String>,
    pub end: Option<String>,
    pub all_day: bool,
}

const BKK: &str = "T00:00:00+07:00"; // Fern's default time zone for all-day dates

/// None for recurring events (shortcut: series and their instances are not imported yet).
pub fn parse_event(v: &Value) -> Option<Change> {
    if v.get("recurrence").is_some() || v.get("recurringEventId").is_some() {
        return None;
    }
    let gid = v["id"].as_str()?.to_string();
    let updated = v["updated"].as_str().and_then(|u| DateTime::parse_from_rfc3339(u).ok()).map_or_else(now, |d| d.with_timezone(&Utc).to_rfc3339_opts(SecondsFormat::Millis, true));
    let day = |s: &str, back: i64| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().map(|d| format!("{}{BKK}", d - Duration::days(back)));
    let all_day = v["start"]["date"].is_string();
    let (start, end) = if all_day {
        // Google's all-day end is exclusive; Fern stores the last day (matching what it sends).
        (v["start"]["date"].as_str().and_then(|s| day(s, 0)), v["end"]["date"].as_str().and_then(|s| day(s, 1)))
    } else {
        (v["start"]["dateTime"].as_str().map(String::from), v["end"]["dateTime"].as_str().map(String::from))
    };
    Some(Change {
        gid,
        etag: v["etag"].as_str().map(String::from),
        updated,
        cancelled: v["status"] == "cancelled",
        title: v["summary"].as_str().unwrap_or("(untitled)").to_string(),
        notes: v["description"].as_str().map(String::from),
        start,
        end,
        all_day,
    })
}

/// The same Google event must get the same item id on every device, or device sync would end up with
/// one copy per device. Events Fern wrote carry the item id (hex) as their Google id; any other event gets
/// a stable id derived from its calendar and Google id.
fn derive_id(cal: &str, gid: &str) -> String {
    match uuid::Uuid::parse_str(gid) {
        Ok(u) if gid.len() == 32 => u.to_string(),
        _ => uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, format!("google-calendar:{cal}:{gid}").as_bytes()).to_string(),
    }
}

fn item_for(conn: &Connection, cal: &str, gid: &str) -> rusqlite::Result<Option<String>> {
    if let Some(id) = conn
        .query_row("SELECT item_id FROM links WHERE target=?1 AND external_id=?2", [TARGET, gid], |r| r.get(0))
        .optional()?
    {
        return Ok(Some(id));
    }
    conn.query_row("SELECT id FROM items WHERE id=?1", [derive_id(cal, gid)], |r| r.get(0)).optional()
}

fn apply(conn: &Connection, cal: &str, c: &Change, last_sync: Option<&str>, stats: &mut Stats) -> Result<(), Failure> {
    let existing = item_for(conn, cal, &c.gid).map_err(db)?;
    let linked_etag: Option<String> = conn
        .query_row("SELECT etag FROM links WHERE target=?1 AND external_id=?2", [TARGET, &c.gid], |r| r.get(0))
        .optional()
        .map_err(db)?
        .flatten();
    if c.etag.is_some() && c.etag == linked_etag {
        return Ok(()); // the echo of our own push
    }
    let mut item = match existing.as_deref().map(|id| crate::get_any(conn, id)).transpose().map_err(db)?.flatten() {
        Some(local) => local,
        None if c.cancelled => return Ok(()), // deleted before we ever saw it
        None => {
            let mut i = Item::new("event", &c.title, "google");
            i.id = derive_id(cal, &c.gid);
            i
        }
    };
    (item.title, item.notes, item.start_at, item.end_at, item.all_day) = (c.title.clone(), c.notes.clone(), c.start.clone(), c.end.clone(), c.all_day);
    item.updated_at = c.updated.clone();
    item.deleted_at = c.cancelled.then(|| c.updated.clone());
    if c.cancelled {
        // keep what we know; only the tombstone matters
        item.title = crate::get_any(conn, &item.id).map_err(db)?.map_or(item.title, |l| l.title);
    }
    match merge_item(conn, &item, false, last_sync, "google").map_err(db)? {
        Merge::Added => stats.added += 1,
        Merge::Updated | Merge::Conflict if c.cancelled => stats.deleted += 1,
        Merge::Updated => stats.updated += 1,
        Merge::Conflict => {
            stats.updated += 1;
            stats.conflicts += 1;
        }
        Merge::Kept => {}
    }
    conn.execute(
        "INSERT INTO links (item_id,target,container_id,external_id,etag,last_synced_at) VALUES (?1,?2,?3,?4,?5,?6)
         ON CONFLICT(item_id,target) DO UPDATE SET container_id=?3, external_id=?4, etag=?5, last_synced_at=?6",
        params![item.id, TARGET, cal, c.gid, c.etag, now()],
    )
    .map_err(db)?;
    Ok(())
}

fn cursor(conn: &Connection, cal: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT cursor FROM sync_state WHERE target=?1 AND container_id=?2", [TARGET, cal], |r| r.get(0)).optional().map(Option::flatten)
}

fn save_cursor(conn: &Connection, cal: &str, token: Option<&str>) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sync_state (target,container_id,cursor,updated_at) VALUES (?1,?2,?3,?4)
         ON CONFLICT(target,container_id) DO UPDATE SET cursor=?3, updated_at=?4",
        params![TARGET, cal, token, now()],
    )?;
    Ok(())
}

/// Pulls changes since the stored syncToken (or the last 30 days on the first run).
pub fn pull<H: Http>(conn: &Connection, http: &mut H, cal: &str) -> Result<Stats, Failure> {
    let last_sync = setting(conn, "last_google_pull").map_err(db)?;
    let mut token = cursor(conn, cal).map_err(db)?;
    let mut stats = Stats::default();
    let mut restarted = false;
    'run: loop {
        let mut page: Option<String> = None;
        loop {
            let mut url = Url::parse(&api_url("https://www.googleapis.com/calendar/v3/calendars", &[cal, "events"])).unwrap();
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("showDeleted", "true").append_pair("maxResults", "250");
                match &token {
                    // a syncToken request must not carry the filters of the first request
                    Some(t) => q.append_pair("syncToken", t),
                    None => q.append_pair("timeMin", &(Utc::now() - Duration::days(30)).to_rfc3339_opts(SecondsFormat::Secs, true)),
                };
                if let Some(p) = &page {
                    q.append_pair("pageToken", p);
                }
            }
            let (status, body) = http.request("GET", url.as_str(), None)?;
            match status {
                200..=299 => {}
                // the token expired: forget it and start over once
                410 if token.is_some() && !restarted => {
                    token = None;
                    restarted = true;
                    save_cursor(conn, cal, None).map_err(db)?;
                    stats = Stats::default();
                    continue 'run;
                }
                401 => return Err(Failure::Auth("Google rejected the login: run `fern login`".into())),
                429 | 500..=599 => return Err(Failure::Retry(format!("Calendar HTTP {status}"))),
                _ => return Err(Failure::Permanent(format!("Calendar HTTP {status}: {}", body["error"]["message"].as_str().unwrap_or("")))),
            }
            let tx = conn.unchecked_transaction().map_err(db)?;
            for ev in body["items"].as_array().into_iter().flatten() {
                if let Some(c) = parse_event(ev) {
                    apply(&tx, cal, &c, last_sync.as_deref(), &mut stats)?;
                }
            }
            tx.commit().map_err(db)?;
            if let Some(next) = body["nextPageToken"].as_str() {
                page = Some(next.into());
                continue;
            }
            // Saved only after every page was applied, so a crash just repeats work (merging is idempotent).
            save_cursor(conn, cal, body["nextSyncToken"].as_str()).map_err(db)?;
            set_setting(conn, "last_google_pull", &now()).map_err(db)?;
            return Ok(stats);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create, get, get_any, list, open_in_memory, outbox, update};
    use serde_json::json;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Fake {
        replies: VecDeque<(u16, Value)>,
        urls: Vec<String>,
    }
    impl Http for Fake {
        fn request(&mut self, _: &str, u: &str, _: Option<&Value>) -> Result<(u16, Value), Failure> {
            self.urls.push(u.into());
            Ok(self.replies.pop_front().expect("unexpected request"))
        }
    }
    fn fake(replies: Vec<(u16, Value)>) -> Fake {
        Fake { replies: replies.into(), urls: vec![] }
    }
    fn page(items: Vec<Value>) -> (u16, Value) {
        (200, json!({ "items": items, "nextSyncToken": "T1" }))
    }
    fn ev(id: &str, title: &str, updated: &str) -> Value {
        json!({ "id": id, "etag": format!("\"{updated}\""), "updated": updated, "summary": title,
                "start": {"dateTime": "2030-05-01T15:00:00+07:00"}, "end": {"dateTime": "2030-05-01T16:00:00+07:00"} })
    }
    fn outbox_rows(db: &Connection) -> i64 {
        db.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_new_google_event_becomes_an_item_without_queueing_a_push() {
        let db = open_in_memory().unwrap();
        let mut h = fake(vec![page(vec![ev("g1", "dentist", "2030-04-01T00:00:00.000Z")])]);
        assert_eq!(pull(&db, &mut h, "primary").ok().unwrap(), Stats { added: 1, ..Default::default() });
        let items = list(&db).unwrap();
        assert_eq!((items[0].title.as_str(), items[0].origin.as_str(), items[0].kind.as_str()), ("dentist", "google", "event"));
        assert_eq!(items[0].start_at.as_deref(), Some("2030-05-01T15:00:00+07:00"));
        assert_eq!(outbox_rows(&db), 0);
        assert!(outbox::link(&db, &items[0].id, "google_calendar").unwrap().is_some());
        assert!(h.urls[0].contains("timeMin=")); // first run: bounded window, no token
    }

    #[test]
    fn the_sync_token_is_saved_and_used_next_time() {
        let db = open_in_memory().unwrap();
        pull(&db, &mut fake(vec![page(vec![])]), "primary").ok().unwrap();
        let mut h = fake(vec![page(vec![])]);
        pull(&db, &mut h, "primary").ok().unwrap();
        assert!(h.urls[0].contains("syncToken=T1") && !h.urls[0].contains("timeMin"));
    }

    #[test]
    fn an_expired_token_restarts_with_a_full_pull() {
        let db = open_in_memory().unwrap();
        pull(&db, &mut fake(vec![page(vec![])]), "primary").ok().unwrap();
        let mut h = fake(vec![(410, json!({})), page(vec![ev("g1", "after reset", "2030-04-01T00:00:00.000Z")])]);
        assert_eq!(pull(&db, &mut h, "primary").ok().unwrap().added, 1);
        assert!(h.urls[0].contains("syncToken") && h.urls[1].contains("timeMin"));
    }

    #[test]
    fn pages_are_followed() {
        let db = open_in_memory().unwrap();
        let first = (200, json!({ "items": [ev("g1", "a", "2030-04-01T00:00:00.000Z")], "nextPageToken": "P2" }));
        let mut h = fake(vec![first, page(vec![ev("g2", "b", "2030-04-01T00:00:00.000Z")])]);
        assert_eq!(pull(&db, &mut h, "primary").ok().unwrap().added, 2);
        assert!(h.urls[1].contains("pageToken=P2"));
    }

    #[test]
    fn our_own_event_is_recognised_and_its_echo_ignored() {
        let db = open_in_memory().unwrap();
        let it = Item::new("event", "mine", "app");
        create(&db, &it).unwrap();
        let gid = it.id.replace('-', "");
        db.execute("DELETE FROM outbox", []).unwrap();
        db.execute("INSERT INTO links (item_id,target,container_id,external_id,etag) VALUES (?1,'google_calendar','primary',?2,'\"E1\"')", params![it.id, gid]).unwrap();
        let mut echo = ev(&gid, "mine", "2030-04-01T00:00:00.000Z");
        echo["etag"] = json!("\"E1\"");
        let st = pull(&db, &mut fake(vec![page(vec![echo])]), "primary").ok().unwrap();
        assert_eq!(st, Stats::default());
        assert_eq!(list(&db).unwrap().len(), 1); // no duplicate item
    }

    #[test]
    fn an_edit_made_in_google_wins_when_newer_and_a_newer_local_edit_stays() {
        let db = open_in_memory().unwrap();
        let it = Item::new("event", "old", "app");
        create(&db, &it).unwrap();
        db.execute("DELETE FROM outbox", []).unwrap();
        let gid = it.id.replace('-', "");
        let newer = ev(&gid, "edited in Google", "2999-01-01T00:00:00.000Z");
        assert_eq!(pull(&db, &mut fake(vec![page(vec![newer])]), "primary").ok().unwrap().updated, 1);
        assert_eq!(get(&db, &it.id).unwrap().unwrap().title, "edited in Google");

        let mut local = get(&db, &it.id).unwrap().unwrap();
        local.title = "local".into();
        update(&db, &local).unwrap(); // queues a push and stamps "now"
        let older = ev(&gid, "stale Google", "2000-01-01T00:00:00.000Z");
        pull(&db, &mut fake(vec![page(vec![older])]), "primary").ok().unwrap();
        assert_eq!(get(&db, &it.id).unwrap().unwrap().title, "local");
        assert_eq!(outbox_rows(&db), 1); // still going out
    }

    #[test]
    fn two_devices_pulling_the_same_event_end_up_with_one_item_after_device_sync() {
        let (a, b) = (open_in_memory().unwrap(), open_in_memory().unwrap());
        for db in [&a, &b] {
            pull(db, &mut fake(vec![page(vec![ev("not-made-by-fern", "dentist", "2030-04-01T00:00:00.000Z")])]), "primary").ok().unwrap();
        }
        let (ia, ib) = (list(&a).unwrap(), list(&b).unwrap());
        assert_eq!(ia[0].id, ib[0].id);
        let snap = crate::devsync::export(&a, "device-a").ok().unwrap();
        crate::devsync::merge(&b, &snap, "device-b", None).ok().unwrap();
        assert_eq!(list(&b).unwrap().len(), 1);
    }

    #[test]
    fn an_event_that_arrived_by_device_sync_is_not_imported_again() {
        let (a, b) = (open_in_memory().unwrap(), open_in_memory().unwrap());
        pull(&a, &mut fake(vec![page(vec![ev("g9", "dentist", "2030-04-01T00:00:00.000Z")])]), "primary").ok().unwrap();
        let snap = crate::devsync::export(&a, "device-a").ok().unwrap();
        crate::devsync::merge(&b, &snap, "device-b", None).ok().unwrap(); // links travel too, but even without them:
        b.execute("DELETE FROM links", []).unwrap();
        pull(&b, &mut fake(vec![page(vec![ev("g9", "dentist", "2030-04-01T00:00:00.000Z")])]), "primary").ok().unwrap();
        assert_eq!(list(&b).unwrap().len(), 1);
    }

    #[test]
    fn a_conflict_is_logged_when_both_sides_changed_since_the_last_pull() {
        let db = open_in_memory().unwrap();
        pull(&db, &mut fake(vec![page(vec![])]), "primary").ok().unwrap(); // sets last_google_pull
        let it = Item::new("event", "base", "app");
        create(&db, &it).unwrap(); // changed locally after the last pull
        db.execute("UPDATE items SET updated_at='2000-01-01T00:00:00.000Z' WHERE id=?1", [&it.id]).unwrap();
        db.execute("UPDATE items SET updated_at=?2 WHERE id=?1", params![it.id, crate::outbox::now()]).unwrap();
        let theirs = ev(&it.id.replace('-', ""), "theirs", "2999-01-01T00:00:00.000Z");
        let st = pull(&db, &mut fake(vec![page(vec![theirs])]), "primary").ok().unwrap();
        assert_eq!(st.conflicts, 1);
        let n: i64 = db.query_row("SELECT COUNT(*) FROM conflicts WHERE source='google'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_cancelled_event_deletes_the_item() {
        let db = open_in_memory().unwrap();
        pull(&db, &mut fake(vec![page(vec![ev("g1", "gone soon", "2030-04-01T00:00:00.000Z")])]), "primary").ok().unwrap();
        let cancelled = json!({ "id": "g1", "status": "cancelled", "updated": "2030-04-02T00:00:00.000Z" });
        assert_eq!(pull(&db, &mut fake(vec![page(vec![cancelled.clone()])]), "primary").ok().unwrap().deleted, 1);
        assert!(list(&db).unwrap().is_empty());
        assert!(get_any(&db, &outbox::link_item(&db, "g1")).unwrap().unwrap().deleted_at.is_some());
        // a delete for something we never had is ignored
        let unknown = json!({ "id": "zzz", "status": "cancelled", "updated": "2030-04-02T00:00:00.000Z" });
        assert_eq!(pull(&db, &mut fake(vec![page(vec![unknown])]), "primary").ok().unwrap(), Stats::default());
    }

    #[test]
    fn all_day_dates_round_trip_with_the_exclusive_end() {
        let v = json!({ "id": "a", "summary": "trip", "start": {"date": "2030-05-01"}, "end": {"date": "2030-05-04"} });
        let c = parse_event(&v).unwrap();
        assert_eq!((c.all_day, c.start.as_deref(), c.end.as_deref()), (true, Some("2030-05-01T00:00:00+07:00"), Some("2030-05-03T00:00:00+07:00")));
    }

    #[test]
    fn recurring_events_are_skipped_for_now() {
        assert!(parse_event(&json!({ "id": "r", "recurrence": ["RRULE:FREQ=DAILY"], "summary": "x" })).is_none());
        assert!(parse_event(&json!({ "id": "r_2030", "recurringEventId": "r", "summary": "x" })).is_none());
    }

    #[test]
    fn auth_and_server_errors_are_classified() {
        let db = open_in_memory().unwrap();
        assert!(matches!(pull(&db, &mut fake(vec![(401, json!({}))]), "primary"), Err(Failure::Auth(_))));
        assert!(matches!(pull(&db, &mut fake(vec![(503, json!({}))]), "primary"), Err(Failure::Retry(_))));
    }
}
