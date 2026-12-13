//! Google OAuth (desktop loopback + PKCE) and API clients. Tokens live in the OS keychain only.

use crate::outbox::{snapshot, Entry, Failure, Link, Remote};
use crate::{set_setting, setting, Item};
use rusqlite::Connection;
use chrono::{DateTime, Duration as Span, NaiveDate};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    time::{Duration, Instant},
};
use url::Url;

// Least privilege, so Google's verification stays small and users see few permissions.
// drive.file: only files Fern itself created (its log Sheet), never the user's other files.
// drive.appdata: Fern's hidden app folder, used to sync the user's devices (docs/sync-design.md).
// Add Tasks etc. later with incremental consent instead of asking for it now.
const SCOPES: &str = "https://www.googleapis.com/auth/calendar.events \
                      https://www.googleapis.com/auth/drive.file \
                      https://www.googleapis.com/auth/drive.appdata";
// Public-app client, baked in at build time (Google treats a desktop client's secret as non-secret,
// but it stays out of the repo). Env vars at run time override it for development.
const BUILT_IN_CLIENT_ID: Option<&str> = option_env!("FERN_GOOGLE_CLIENT_ID");
const BUILT_IN_CLIENT_SECRET: Option<&str> = option_env!("FERN_GOOGLE_CLIENT_SECRET");
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const KEYCHAIN_SERVICE: &str = "fern";
const KEYCHAIN_USER: &str = "google-refresh-token";
const NEED_LOGIN: &str = "not signed in to Google: run `fern login`";

fn keychain_entry() -> keyring::Result<keyring::Entry> {
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_USER)
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn auth_url(client_id: &str, redirect: &str, state: &str, challenge: &str) -> String {
    let mut u = Url::parse(AUTH_URL).unwrap();
    u.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect)
        .append_pair("response_type", "code")
        .append_pair("scope", SCOPES)
        .append_pair("state", state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        // offline + consent: otherwise Google may not return a refresh token
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    u.into()
}

/// None: not the OAuth callback (e.g. a favicon request), keep waiting.
fn parse_callback(request_line: &str, state: &str) -> Option<Result<String, String>> {
    let path = request_line.split_whitespace().nth(1)?;
    let url = Url::parse(&format!("http://127.0.0.1{path}")).ok()?;
    let q = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    if let Some(err) = q("error") {
        return Some(Err(format!("Google refused: {err}")));
    }
    let code = q("code")?;
    if q("state").as_deref() != Some(state) {
        return Some(Err("state mismatch: possible forged callback".into()));
    }
    Some(Ok(code))
}

/// Waits for the browser to come back; gives up after `wait` so a closed tab cannot hang the app.
fn wait_for_code(listener: &TcpListener, state: &str, wait: Duration) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + wait;
    loop {
        let mut stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err("sign-in timed out: try again".into());
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        // A browser may open a connection and send nothing (preconnect): do not wait on it forever.
        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(5))).map_err(|e| e.to_string())?;
        let mut line = String::new();
        let _ = BufReader::new(&stream).read_line(&mut line);
        let result = parse_callback(&line, state);
        let (status, body) = match &result {
            Some(Ok(_)) => ("200 OK", "Fern is signed in to Google. You can close this tab."),
            Some(Err(_)) => ("400 Bad Request", "Sign-in failed. Return to Fern."),
            None => ("404 Not Found", ""),
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        if let Some(r) = result {
            return r;
        }
    }
}

/// Opens `url` in the default browser. Windows uses rundll32: `cmd /c start` breaks on the `&` in the URL.
fn open_browser(url: &str) {
    let _ = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).status()
    } else if cfg!(windows) {
        std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).status()
    } else {
        std::process::Command::new("xdg-open").arg(url).status()
    };
}

/// True when a refresh token is stored (a sign-in happened on this device).
pub fn signed_in() -> bool {
    keychain_entry().and_then(|e| e.get_password()).is_ok()
}

pub struct Auth {
    client_id: String,
    client_secret: Option<String>,
    access: Option<(String, Instant)>,
}

impl Auth {
    pub fn new() -> Result<Auth, String> {
        let pick = |name: &str, built_in: Option<&str>| std::env::var(name).ok().or(built_in.map(String::from));
        let client_id = pick("FERN_GOOGLE_CLIENT_ID", BUILT_IN_CLIENT_ID)
            .ok_or("this build has no Google client ID (set FERN_GOOGLE_CLIENT_ID when building)")?;
        Ok(Auth { client_id, client_secret: pick("FERN_GOOGLE_CLIENT_SECRET", BUILT_IN_CLIENT_SECRET), access: None })
    }

    fn token_request(&self, form: &[(&str, &str)]) -> Result<Value, Failure> {
        let mut form = form.to_vec();
        form.push(("client_id", &self.client_id));
        if let Some(s) = &self.client_secret {
            form.push(("client_secret", s));
        }
        match ureq::post(TOKEN_URL).send_form(&form) {
            Ok(r) => r.into_json().map_err(|e| Failure::Retry(e.to_string())),
            Err(ureq::Error::Status(code, r)) => {
                let body: Value = r.into_json().unwrap_or_default();
                let err = body["error"].as_str().unwrap_or("unknown");
                // invalid_grant: refresh token revoked or expired (7 days while the consent screen is in Testing)
                if err == "invalid_grant" || err == "invalid_client" {
                    Err(Failure::Auth(format!("Google rejected the stored login ({err}): run `fern login`")))
                } else if code >= 500 || code == 429 {
                    Err(Failure::Retry(format!("token endpoint HTTP {code}")))
                } else {
                    Err(Failure::Permanent(format!("token endpoint HTTP {code}: {err}")))
                }
            }
            Err(e) => Err(Failure::Retry(e.to_string())),
        }
    }

    /// Opens the consent page and stores the refresh token in the keychain.
    pub fn login(&mut self) -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let redirect = format!("http://127.0.0.1:{}", listener.local_addr().map_err(|e| e.to_string())?.port());
        let verifier = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let state = uuid::Uuid::new_v4().to_string();
        let url = auth_url(&self.client_id, &redirect, &state, &pkce_challenge(&verifier));
        println!("Open this URL to sign in:\n{url}");
        open_browser(&url);
        let code = wait_for_code(&listener, &state, Duration::from_secs(300))?;
        let resp = self
            .token_request(&[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("code_verifier", &verifier),
                ("redirect_uri", &redirect),
            ])
            .map_err(|f| match f {
                Failure::Retry(m) | Failure::Permanent(m) | Failure::Auth(m) => m,
            })?;
        let refresh = resp["refresh_token"].as_str().ok_or("Google returned no refresh token")?;
        keychain_entry().and_then(|e| e.set_password(refresh)).map_err(|e| format!("keychain: {e}"))?;
        self.remember(&resp);
        Ok(())
    }

    fn remember(&mut self, resp: &Value) {
        let ttl = resp["expires_in"].as_u64().unwrap_or(3600).saturating_sub(60);
        if let Some(t) = resp["access_token"].as_str() {
            self.access = Some((t.to_string(), Instant::now() + Duration::from_secs(ttl)));
        }
    }

    /// A valid access token, refreshing it when expired or when `force` is set (after a 401).
    pub fn token(&mut self, force: bool) -> Result<String, Failure> {
        if let (false, Some((t, exp))) = (force, &self.access) {
            if Instant::now() < *exp {
                return Ok(t.clone());
            }
        }
        let refresh = match keychain_entry().and_then(|e| e.get_password()) {
            Ok(r) => r,
            Err(keyring::Error::NoEntry) => return Err(Failure::Auth(NEED_LOGIN.into())),
            Err(e) => return Err(Failure::Retry(format!("keychain: {e}"))),
        };
        let resp = self.token_request(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])?;
        self.remember(&resp);
        resp["access_token"].as_str().map(String::from).ok_or_else(|| Failure::Retry("no access_token in response".into()))
    }
}

/// One HTTP call to a Google API; a trait so tests can run without the network.
pub trait Http {
    /// Non-2xx responses are returned, not errors; Err is for transport/auth problems.
    fn request(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Value), Failure>;
}

impl<T: Http + ?Sized> Http for &mut T {
    fn request(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Value), Failure> {
        (**self).request(method, url, body)
    }
}

/// Real HTTP with bearer auth; refreshes the token once on 401.
pub struct Live(pub Auth);

impl Http for Live {
    fn request(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Value), Failure> {
        let mut force = false;
        loop {
            let req = ureq::request(method, url).set("Authorization", &format!("Bearer {}", self.0.token(force)?));
            let res = match body {
                Some(b) => req.send_json(b),
                None => req.call(),
            };
            match res {
                Ok(r) => return Ok((r.status(), r.into_json().unwrap_or(Value::Null))),
                Err(ureq::Error::Status(401, _)) if !force => force = true,
                Err(ureq::Error::Status(code, r)) => return Ok((code, r.into_json().unwrap_or(Value::Null))),
                Err(e) => return Err(Failure::Retry(e.to_string())),
            }
        }
    }
}

pub struct Google<'a, H: Http> {
    pub http: H,
    pub calendar_id: String,
    /// Holds this user's settings, e.g. the Sheet Fern created for them.
    pub db: &'a Connection,
}

impl<'a> Google<'a, Live> {
    pub fn new(auth: Auth, db: &'a Connection) -> Self {
        // shortcut: always the primary calendar until M5 adds a calendar picker.
        Google { http: Live(auth), calendar_id: "primary".into(), db }
    }
}

pub(crate) fn api_url(base: &str, segments: &[&str]) -> String {
    let mut u = Url::parse(base).unwrap();
    u.path_segments_mut().unwrap().extend(segments);
    u.into()
}

/// Maps an error response to retry / give up / ask the user.
fn classify(status: u16, body: &Value) -> Failure {
    let msg = body["error"]["message"].as_str().unwrap_or("no message");
    let msg = format!("HTTP {status}: {}", msg.chars().take(200).collect::<String>());
    let reason = body["error"]["errors"][0]["reason"].as_str().unwrap_or("");
    match status {
        401 => Failure::Auth("Google rejected the login: run `fern login`".into()),
        429 | 500..=599 => Failure::Retry(msg),
        403 if reason.contains("ateLimit") || reason.contains("uotaExceeded") => Failure::Retry(msg),
        _ => Failure::Permanent(msg),
    }
}

fn day(rfc3339: &str) -> Result<NaiveDate, Failure> {
    DateTime::parse_from_rfc3339(rfc3339)
        .map(|d| d.date_naive())
        .map_err(|e| Failure::Permanent(format!("bad date {rfc3339:?}: {e}")))
}

fn event_body(i: &Item) -> Result<Value, Failure> {
    let start = i.start_at.as_deref().ok_or_else(|| Failure::Permanent("event has no start time (use --start)".into()))?;
    let (s, e) = if i.all_day {
        // the end date of an all-day event is exclusive
        let last = day(i.end_at.as_deref().unwrap_or(start))?;
        (day(start)?.to_string(), (last + Span::days(1)).to_string())
    } else {
        let t = DateTime::parse_from_rfc3339(start).map_err(|e| Failure::Permanent(format!("bad start: {e}")))?;
        (start.to_string(), i.end_at.clone().unwrap_or_else(|| (t + Span::hours(1)).to_rfc3339()))
    };
    let k = if i.all_day { "date" } else { "dateTime" };
    Ok(serde_json::json!({
        "summary": i.title, "description": i.notes,
        "start": { k: s }, "end": { k: e },
    }))
}

impl<H: Http> Google<'_, H> {
    fn calendar(&mut self, e: &Entry, link: Option<&Link>) -> Result<Option<Link>, Failure> {
        let item = snapshot(e);
        let cal = self.calendar_id.clone();
        // The item id is the event id, so a device without a link can still reach the same event
        // and a retry after "created but link not saved" gets 409 instead of a duplicate.
        let id = uuid::Uuid::parse_str(&item.id).map_err(|e| Failure::Permanent(e.to_string()))?.simple().to_string();
        let ext = link.map_or(id.clone(), |l| l.external_id.clone());
        let make = |id: &str, etag: Option<String>| Link { container_id: Some(cal.clone()), external_id: id.into(), etag };
        let base = "https://www.googleapis.com/calendar/v3/calendars";
        let event_url = api_url(base, &[&cal, "events", &ext]);
        match e.op.as_str() {
            "delete" => match self.http.request("DELETE", &event_url, None)? {
                (200..=299 | 404 | 410, _) => Ok(None), // already gone is fine
                (c, b) => Err(classify(c, &b)),
            },
            "update" => match self.http.request("PUT", &event_url, Some(&event_body(&item)?))? {
                (200..=299, b) => Ok(Some(make(&ext, b["etag"].as_str().map(String::from)))),
                (404 | 410, _) if link.is_some() => Err(Failure::Permanent("event was deleted on Google".into())),
                (404 | 410, _) => self.create_event(&item, &id, &cal), // never reached Google yet
                (c, b) => Err(classify(c, &b)),
            },
            _ => self.create_event(&item, &id, &cal),
        }
    }

    fn create_event(&mut self, item: &Item, id: &str, cal: &str) -> Result<Option<Link>, Failure> {
        let mut body = event_body(item)?;
        body["id"] = id.into();
        let url = api_url("https://www.googleapis.com/calendar/v3/calendars", &[cal, "events"]);
        let link = |etag| Link { container_id: Some(cal.into()), external_id: id.into(), etag };
        match self.http.request("POST", &url, Some(&body))? {
            (200..=299, b) => Ok(Some(link(b["etag"].as_str().map(String::from)))),
            (409, _) => Ok(Some(link(None))),
            (c, b) => Err(classify(c, &b)),
        }
    }

    /// The user's own log Sheet: created on first use (drive.file lets Fern touch only its own file).
    fn sheet_id(&mut self) -> Result<String, Failure> {
        let db_err = |e: rusqlite::Error| Failure::Retry(format!("local database: {e}"));
        if let Some(id) = setting(self.db, "google_sheet_id").map_err(db_err)? {
            return Ok(id);
        }
        // Another device of this user may have created it already: reuse the oldest one.
        let mut q = Url::parse("https://www.googleapis.com/drive/v3/files").unwrap();
        q.query_pairs_mut()
            .append_pair("q", "name='Fern' and mimeType='application/vnd.google-apps.spreadsheet' and trashed=false")
            .append_pair("orderBy", "createdTime")
            .append_pair("pageSize", "1")
            .append_pair("fields", "files(id)");
        if let (200..=299, b) = self.http.request("GET", q.as_str(), None)? {
            if let Some(id) = b["files"][0]["id"].as_str() {
                set_setting(self.db, "google_sheet_id", id).map_err(db_err)?;
                return Ok(id.into());
            }
        }
        let body = serde_json::json!({ "properties": { "title": "Fern" } });
        let id = match self.http.request("POST", "https://sheets.googleapis.com/v4/spreadsheets", Some(&body))? {
            (200..=299, b) => b["spreadsheetId"].as_str().map(String::from).ok_or_else(|| Failure::Retry("no spreadsheetId".into()))?,
            (c, b) => return Err(classify(c, &b)),
        };
        // shortcut: two devices creating at the very same moment, or a crash before saving the id, can leave a spare Sheet.
        set_setting(self.db, "google_sheet_id", &id).map_err(db_err)?;
        let header = ["When", "Type", "Title", "Amount", "Currency", "Tags", "Notes", "Item id"].map(String::from);
        let _ = self.append(&id, &header); // cosmetic: rows still work without a header
        Ok(id)
    }

    fn append(&mut self, sheet: &str, row: &[String]) -> Result<(u16, Value), Failure> {
        // no sheet name in the range = first tab (tab names are localized)
        let mut url = Url::parse(&api_url("https://sheets.googleapis.com/v4/spreadsheets", &[sheet, "values", "A:H:append"])).unwrap();
        // RAW: a title like "=1+1" stays text instead of becoming a formula
        url.query_pairs_mut().append_pair("valueInputOption", "RAW").append_pair("insertDataOption", "INSERT_ROWS");
        self.http.request("POST", url.as_str(), Some(&serde_json::json!({ "values": [row] })))
    }

    // shortcut: a retry after "appended but link not saved" can add a duplicate row (Sheets has no
    // idempotency key); the item id is in the last column so duplicates are easy to spot and remove.
    fn sheet(&mut self, e: &Entry) -> Result<Option<Link>, Failure> {
        let sheet = self.sheet_id()?;
        let i = snapshot(e);
        let when = i.start_at.clone().or(i.due_at.clone()).unwrap_or_else(|| i.created_at.clone());
        let row = [
            when,
            i.kind.clone(),
            i.title.clone(),
            i.amount.map(|a| a.to_string()).unwrap_or_default(),
            i.currency.clone().unwrap_or_default(),
            i.tags.clone().unwrap_or_default(),
            i.notes.clone().unwrap_or_default(),
            i.id.clone(),
        ];
        match self.append(&sheet, &row)? {
            (200..=299, b) => Ok(Some(Link {
                container_id: Some(sheet),
                external_id: b["updates"]["updatedRange"].as_str().unwrap_or("appended").into(),
                etag: None,
            })),
            (c, b) => Err(classify(c, &b)),
        }
    }
}

impl<H: Http> Remote for Google<'_, H> {
    fn push(&mut self, e: &Entry, link: Option<&Link>) -> Result<Option<Link>, Failure> {
        match e.target.as_str() {
            "google_calendar" => self.calendar(e, link),
            "google_sheets" => self.sheet(e),
            t => Err(Failure::Permanent(format!("unknown target {t}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_vector() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn auth_url_carries_pkce_state_and_offline() {
        let u = Url::parse(&auth_url("cid", "http://127.0.0.1:9", "st", "ch")).unwrap();
        let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!((q["state"].as_str(), q["access_type"].as_str()), ("st", "offline"));
        assert!(q["scope"].contains("calendar.events") && q["scope"].contains("drive.file"));
        assert!(!q["scope"].contains("auth/spreadsheets")); // no access to the user's other Sheets
    }

    #[test]
    fn callback_checks_state_and_ignores_noise() {
        assert_eq!(parse_callback("GET /?code=abc&state=s HTTP/1.1", "s"), Some(Ok("abc".into())));
        assert!(matches!(parse_callback("GET /?code=abc&state=evil HTTP/1.1", "s"), Some(Err(_))));
        assert!(matches!(parse_callback("GET /?error=access_denied&state=s HTTP/1.1", "s"), Some(Err(_))));
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1", "s"), None);
    }

    use std::collections::VecDeque;

    #[derive(Default)]
    struct FakeHttp {
        replies: VecDeque<(u16, Value)>,
        calls: Vec<(String, String, Option<Value>)>,
    }
    impl Http for FakeHttp {
        fn request(&mut self, m: &str, u: &str, b: Option<&Value>) -> Result<(u16, Value), Failure> {
            self.calls.push((m.into(), u.into(), b.cloned()));
            Ok(self.replies.pop_front().unwrap_or((200, serde_json::json!({}))))
        }
    }
    fn g(replies: Vec<(u16, Value)>) -> Google<'static, FakeHttp> {
        let db: &'static Connection = Box::leak(Box::new(crate::open_in_memory().unwrap())); // test-only
        set_setting(db, "google_sheet_id", "SHEET").unwrap();
        Google { http: FakeHttp { replies: replies.into(), calls: vec![] }, calendar_id: "me@x.com".into(), db }
    }
    fn entry(item: &Item, target: &str, op: &str) -> Entry {
        Entry { id: 1, item_id: item.id.clone(), target: target.into(), op: op.into(), payload: serde_json::to_string(item).unwrap(), attempts: 0 }
    }
    fn timed(title: &str) -> Item {
        let mut i = Item::new("event", title, "t");
        i.start_at = Some("2030-05-01T15:00:00+07:00".into());
        i
    }
    fn fail(r: Result<Option<Link>, Failure>) -> Failure {
        r.err().expect("expected a failure")
    }

    #[test]
    fn calendar_create_uses_item_id_as_event_id() {
        let it = timed("meet");
        let mut g = g(vec![(200, serde_json::json!({"etag": "E1"}))]);
        let l = g.push(&entry(&it, "google_calendar", "create"), None).ok().unwrap().unwrap();
        let (m, url, body) = &g.http.calls[0];
        assert_eq!(m, "POST");
        assert_eq!(url, "https://www.googleapis.com/calendar/v3/calendars/me@x.com/events");
        let body = body.as_ref().unwrap();
        assert_eq!(body["id"], it.id.replace('-', ""));
        assert_eq!(body["end"]["dateTime"], "2030-05-01T16:00:00+07:00"); // default 1h
        assert_eq!((l.external_id, l.etag.as_deref()), (it.id.replace('-', ""), Some("E1")));
    }

    #[test]
    fn calendar_create_409_means_it_already_exists() {
        let it = timed("meet");
        let l = g(vec![(409, serde_json::json!({}))]).push(&entry(&it, "google_calendar", "create"), None).ok().unwrap();
        assert_eq!(l.unwrap().external_id, it.id.replace('-', ""));
    }

    #[test]
    fn calendar_update_puts_and_delete_tolerates_404() {
        let it = timed("meet");
        let link = Link { container_id: None, external_id: "ext".into(), etag: None };
        let mut g1 = g(vec![]);
        g1.push(&entry(&it, "google_calendar", "update"), Some(&link)).ok().unwrap();
        assert_eq!((g1.http.calls[0].0.as_str(), g1.http.calls[0].1.ends_with("/events/ext")), ("PUT", true));
        let mut g2 = g(vec![(404, serde_json::json!({}))]);
        assert!(g2.push(&entry(&it, "google_calendar", "delete"), Some(&link)).ok().unwrap().is_none());
        assert_eq!(g2.http.calls[0].0, "DELETE");
    }

    #[test]
    fn all_day_end_is_exclusive() {
        let mut it = timed("trip");
        it.all_day = true;
        it.end_at = Some("2030-05-03T00:00:00+07:00".into());
        let b = event_body(&it).unwrap();
        assert_eq!((b["start"]["date"].as_str(), b["end"]["date"].as_str()), (Some("2030-05-01"), Some("2030-05-04")));
    }

    #[test]
    fn event_without_start_is_permanent() {
        let it = Item::new("event", "when?", "t");
        assert!(matches!(fail(g(vec![]).push(&entry(&it, "google_calendar", "create"), None)), Failure::Permanent(_)));
    }

    #[test]
    fn errors_are_classified() {
        let none = serde_json::json!({});
        assert!(matches!(classify(503, &none), Failure::Retry(_)));
        assert!(matches!(classify(429, &none), Failure::Retry(_)));
        assert!(matches!(classify(400, &none), Failure::Permanent(_)));
        assert!(matches!(classify(401, &none), Failure::Auth(_)));
        let rate = serde_json::json!({"error": {"errors": [{"reason": "rateLimitExceeded"}]}});
        assert!(matches!(classify(403, &rate), Failure::Retry(_)));
        assert!(matches!(classify(403, &none), Failure::Permanent(_)));
    }

    #[test]
    fn sheet_row_is_raw_and_has_item_id() {
        let mut it = Item::new("expense", "=HYPERLINK(1)", "t");
        it.amount = Some(45.5);
        let mut g = g(vec![(200, serde_json::json!({"updates": {"updatedRange": "Tab!A7:H7"}}))]);
        let l = g.push(&entry(&it, "google_sheets", "create"), None).ok().unwrap().unwrap();
        let (_, url, body) = &g.http.calls[0];
        assert!(url.contains("/spreadsheets/SHEET/values/A:H:append") && url.contains("valueInputOption=RAW"));
        let row = &body.as_ref().unwrap()["values"][0];
        assert_eq!((row[2].as_str(), row[3].as_str(), row[7].as_str()), (Some("=HYPERLINK(1)"), Some("45.5"), Some(it.id.as_str())));
        assert_eq!(l.external_id, "Tab!A7:H7");
    }

    #[test]
    fn first_sheet_write_creates_the_users_own_sheet_once() {
        let it = Item::new("expense", "x", "t");
        let created = serde_json::json!({"spreadsheetId": "NEW"});
        let mut gg = g(vec![(200, serde_json::json!({"files": []})), (200, created)]);
        gg.db.execute("DELETE FROM settings", []).unwrap();
        gg.push(&entry(&it, "google_sheets", "create"), None).ok().unwrap();
        let urls: Vec<_> = gg.http.calls.iter().map(|c| c.1.as_str()).collect();
        assert!(urls[0].contains("drive/v3/files")); // looked for an existing Sheet first
        assert_eq!(urls[1], "https://sheets.googleapis.com/v4/spreadsheets");
        assert!(urls[2].contains("/spreadsheets/NEW/values/") && urls[3].contains("/spreadsheets/NEW/values/")); // header, row
        assert_eq!(setting(gg.db, "google_sheet_id").unwrap().as_deref(), Some("NEW"));
        gg.push(&entry(&it, "google_sheets", "create"), None).ok().unwrap();
        assert_eq!(gg.http.calls.len(), 5); // second row reuses the saved sheet: no new create
    }

    #[test]
    fn second_device_reuses_the_existing_sheet() {
        let it = Item::new("expense", "x", "t");
        let mut gg = g(vec![(200, serde_json::json!({"files": [{"id": "OLD"}]}))]);
        gg.db.execute("DELETE FROM settings", []).unwrap();
        gg.push(&entry(&it, "google_sheets", "create"), None).ok().unwrap();
        assert_eq!(setting(gg.db, "google_sheet_id").unwrap().as_deref(), Some("OLD"));
        assert!(gg.http.calls.iter().all(|c| c.1 != "https://sheets.googleapis.com/v4/spreadsheets")); // no create
    }

    #[test]
    fn editing_an_event_from_another_device_puts_by_id_and_creates_only_on_404() {
        let it = timed("meet");
        let mut gg = g(vec![]);
        gg.push(&entry(&it, "google_calendar", "update"), None).ok().unwrap();
        assert!(gg.http.calls[0].1.ends_with(&format!("/events/{}", it.id.replace('-', ""))));
        assert_eq!(gg.http.calls.len(), 1);
        let mut gg = g(vec![(404, serde_json::json!({}))]);
        gg.push(&entry(&it, "google_calendar", "update"), None).ok().unwrap();
        assert_eq!((gg.http.calls[0].0.as_str(), gg.http.calls[1].0.as_str()), ("PUT", "POST"));
    }

    #[test]
    fn sign_in_gives_up_instead_of_hanging() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let t = Instant::now();
        assert!(wait_for_code(&l, "s", Duration::from_millis(250)).unwrap_err().contains("timed out"));
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn the_callback_is_accepted_after_noise() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let client = std::thread::spawn(move || {
            use std::io::Read;
            for path in ["/favicon.ico", "/?code=abc&state=s"] {
                let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(c, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
                let mut sink = String::new();
                let _ = c.read_to_string(&mut sink);
            }
        });
        assert_eq!(wait_for_code(&l, "s", Duration::from_secs(5)), Ok("abc".into()));
        client.join().unwrap();
    }

    /// Touches the real OS keychain, so it never runs in CI: `cargo test -- --ignored keychain`.
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let e = keyring::Entry::new("fern-test", "round-trip").unwrap();
        e.set_password("secret").unwrap();
        assert_eq!(keyring::Entry::new("fern-test", "round-trip").unwrap().get_password().unwrap(), "secret");
        e.delete_credential().unwrap();
    }
}
