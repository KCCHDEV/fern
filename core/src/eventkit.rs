//! Client for the Mac helper (docs/helper-api.md): Apple Calendar and Reminders as outbox targets.

use crate::google::Http;
use crate::outbox::{snapshot, Entry, Failure, Link, Remote};
use crate::Item;
use chrono::{DateTime, Duration};
use serde_json::{json, Value};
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
                let body = Ok(json!({ "listId": self.list_id, "title": i.title, "notes": i.notes, "due": i.due_at, "completed": false }));
                self.crud("reminders", e, link, body)
            }
            t => Err(Failure::Permanent(format!("unknown target {t}"))),
        }
    }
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
