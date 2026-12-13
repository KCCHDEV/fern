//! One full sync pass, shared by the CLI and the app: other devices -> push queue -> own snapshot.

use crate::eventkit::{self, EventKit};
use crate::google::{self, Auth, Google};
use crate::outbox::{self, Remote, Router};
use crate::{devsync, gcal, setting};
use rusqlite::Connection;

#[derive(Debug, Default, serde::Serialize)]
pub struct Report {
    pub lines: Vec<String>,
    /// Needs the user (sign in, grant access); everything else already ran.
    pub error: Option<String>,
}

pub fn run(db: &Connection) -> Result<Report, String> {
    let mut rep = Report::default();
    // Google only when this device has signed in; an Apple-only user (or an expired Google login) must
    // not lose Apple sync.
    let mut google = match Auth::new() {
        Ok(a) if google::signed_in() => Some(Google::new(a, db)),
        Ok(_) => {
            rep.lines.push("google: not signed in".into());
            None
        }
        Err(e) => {
            rep.lines.push(format!("google: skipped ({e})"));
            None
        }
    };
    if let Some(g) = google.as_mut() {
        // Other devices' changes first, so stale local pushes are dropped before they go out.
        match devsync::pull(db, &mut g.http) {
            Ok(d) => rep.lines.push(format!("devices: {} new, {} updated, {} conflicts", d.added, d.updated, d.conflicts)),
            Err(outbox::Failure::Auth(m)) => {
                rep.error.get_or_insert(m);
                google = None; // expired login: skip Google for this run, keep going with Apple
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    if let Some(g) = google.as_mut() {
        match gcal::pull(db, &mut g.http, "primary") {
            Ok(c) => rep.lines.push(format!("google calendar: {} new, {} updated, {} deleted, {} conflicts", c.added, c.updated, c.deleted, c.conflicts)),
            Err(outbox::Failure::Auth(m)) => {
                rep.error.get_or_insert(m);
            }
            // a failed pull must not stop pushing; it is retried on the next sync
            Err(e) => rep.lines.push(format!("google calendar pull failed: {e}")),
        }
    }
    let mut helper = if cfg!(target_os = "macos") { eventkit::find_binary().map(|b| eventkit::spawn(&b)).transpose()? } else { None };
    if let Some(h) = helper.as_mut() {
        match eventkit::pull(db, &mut h.http) {
            Ok(c) => rep.lines.push(format!("apple: {} new, {} updated, {} deleted, {} conflicts", c.added, c.updated, c.deleted, c.conflicts)),
            // not allowed yet / helper hiccup: say so, but the push below still runs for what it can
            Err(e) => rep.lines.push(format!("apple pull skipped: {e}")),
        }
    }
    let mut apple = helper.as_mut().map(|h| EventKit {
        http: &mut h.http,
        calendar_id: setting(db, "eventkit_calendar_id").ok().flatten(),
        list_id: setting(db, "eventkit_list_id").ok().flatten(),
    });
    let mut remotes: Vec<(&'static str, &mut dyn Remote)> = vec![];
    if let Some(g) = google.as_mut() {
        remotes.push(("google", g));
    }
    if let Some(a) = apple.as_mut() {
        remotes.push(("eventkit", a));
    }
    let r = outbox::process(db, &mut Router(remotes)).map_err(|e| e.to_string())?;
    rep.lines.push(format!("pushed {}, will retry {}, failed {}", r.done, r.retried, r.failed));
    if let Some(m) = r.auth_error {
        rep.error.get_or_insert(m);
    }
    if let (Some(g), None) = (google.as_mut(), &rep.error) {
        devsync::push(db, &mut g.http).map_err(|e| e.to_string())?;
    }
    Ok(rep)
}
