//! Google OAuth (desktop loopback + PKCE) and API clients. Tokens live in the OS keychain only.

use crate::outbox::Failure;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    time::{Duration, Instant},
};
use url::Url;

// One consent for everything we will use (Tasks is for a later milestone) so users sign in once.
const SCOPES: &str = "https://www.googleapis.com/auth/calendar.events \
                      https://www.googleapis.com/auth/spreadsheets \
                      https://www.googleapis.com/auth/tasks";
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

// shortcut: waits forever for the browser, Ctrl-C to abort; add a timeout if a GUI calls this.
fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, String> {
    loop {
        let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).map_err(|e| e.to_string())?;
        let result = parse_callback(&line, state);
        let (status, body) = match &result {
            Some(Ok(_)) => ("200 OK", "Fern is signed in to Google. You can close this tab."),
            Some(Err(_)) => ("400 Bad Request", "Sign-in failed. Return to the terminal."),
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

pub struct Auth {
    client_id: String,
    client_secret: Option<String>,
    access: Option<(String, Instant)>,
}

impl Auth {
    /// Client ID/secret come from the environment so they never enter the repo.
    pub fn from_env() -> Result<Auth, String> {
        let client_id = std::env::var("FERN_GOOGLE_CLIENT_ID")
            .map_err(|_| "set FERN_GOOGLE_CLIENT_ID (and FERN_GOOGLE_CLIENT_SECRET) first")?;
        Ok(Auth { client_id, client_secret: std::env::var("FERN_GOOGLE_CLIENT_SECRET").ok(), access: None })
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
        if cfg!(target_os = "macos") {
            let _ = std::process::Command::new("open").arg(&url).status();
        }
        let code = wait_for_code(&listener, &state)?;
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
        assert!(q["scope"].contains("calendar.events") && q["scope"].contains("spreadsheets"));
    }

    #[test]
    fn callback_checks_state_and_ignores_noise() {
        assert_eq!(parse_callback("GET /?code=abc&state=s HTTP/1.1", "s"), Some(Ok("abc".into())));
        assert!(matches!(parse_callback("GET /?code=abc&state=evil HTTP/1.1", "s"), Some(Err(_))));
        assert!(matches!(parse_callback("GET /?error=access_denied&state=s HTTP/1.1", "s"), Some(Err(_))));
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1", "s"), None);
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
