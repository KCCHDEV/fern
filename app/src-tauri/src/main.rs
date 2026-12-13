// Prevents an extra console window on Windows in release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use fern_core::{
    default_db_path, google, list, open,
    parser::{self, AiConfig, OpenAiHttp, Outcome},
    set_setting, setting, Item,
};
use serde_json::{json, Value};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, WindowEvent,
};
use std::time::{Duration, Instant};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

// Each command opens its own connection: SQLite handles concurrent readers/writers (WAL + busy timeout),
// and a long sync never blocks the list.
fn db() -> Result<fern_core::rusqlite::Connection, String> {
    let path = default_db_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    open(&path).map_err(|e| e.to_string())
}

/// Blocking work (network, SQLite) off the UI thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn parse_text(text: String) -> Result<Outcome, String> {
    blocking(move || {
        let conn = db()?;
        let now = parser::bangkok(chrono::Utc::now());
        Ok(match AiConfig::load(&conn) {
            Some(cfg) => parser::parse(&text, now, Some((&mut OpenAiHttp(cfg.key.clone()), &cfg))),
            None => parser::parse::<OpenAiHttp>(&text, now, None),
        })
    })
    .await
}

#[tauri::command]
async fn save_item(item: Item) -> Result<(), String> {
    blocking(move || fern_core::create(&db()?, &item).map_err(|e| e.to_string())).await
}

#[tauri::command]
async fn set_done(id: String, done: bool) -> Result<bool, String> {
    blocking(move || fern_core::set_done(&db()?, &id, done).map_err(|e| e.to_string())).await
}

#[tauri::command]
async fn list_items() -> Result<Vec<Item>, String> {
    blocking(|| list(&db()?).map_err(|e| e.to_string())).await
}

#[tauri::command]
async fn delete_item(id: String) -> Result<bool, String> {
    blocking(move || fern_core::delete(&db()?, &id).map_err(|e| e.to_string())).await
}

const SETTINGS: [&str; 6] = ["ai_endpoint", "ai_model", "event_target", "reminders_target", "eventkit_calendar_id", "eventkit_list_id"];

#[tauri::command]
async fn get_settings() -> Result<Value, String> {
    blocking(|| {
        let conn = db()?;
        let mut out = serde_json::Map::new();
        for k in SETTINGS {
            out.insert(k.into(), setting(&conn, k).map_err(|e| e.to_string())?.into());
        }
        out.insert("google_signed_in".into(), google::signed_in().into());
        let pending: i64 = conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0)).map_err(|e| e.to_string())?;
        out.insert("pending".into(), pending.into());
        Ok(Value::Object(out))
    })
    .await
}

/// `key` is the AI API key; an empty string leaves the stored one alone.
#[tauri::command]
async fn save_settings(values: serde_json::Map<String, Value>, key: String) -> Result<(), String> {
    blocking(move || {
        let conn = db()?;
        for (k, v) in &values {
            if SETTINGS.contains(&k.as_str()) {
                set_setting(&conn, k, v.as_str().unwrap_or("")).map_err(|e| e.to_string())?;
            }
        }
        if !key.trim().is_empty() {
            let (endpoint, model) = (setting(&conn, "ai_endpoint").ok().flatten(), setting(&conn, "ai_model").ok().flatten());
            AiConfig::save(&conn, &endpoint.unwrap_or_default(), &model.unwrap_or_default(), Some(key.trim()))?;
        }
        Ok(())
    })
    .await
}

#[tauri::command]
async fn sync_now() -> Result<fern_core::sync::Report, String> {
    blocking(|| fern_core::sync::run(&db()?)).await
}

#[tauri::command]
async fn google_login() -> Result<(), String> {
    blocking(|| google::Auth::new()?.login()).await
}

#[tauri::command]
async fn problems() -> Result<Vec<Value>, String> {
    blocking(|| {
        let conn = db()?;
        let mut stmt = conn
            .prepare("SELECT target, op, attempts, last_error FROM outbox WHERE last_error IS NOT NULL ORDER BY id LIMIT 20")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| Ok(json!({ "target": r.get::<_, String>(0)?, "op": r.get::<_, String>(1)?, "attempts": r.get::<_, u32>(2)?, "error": r.get::<_, String>(3)? })))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<_, _>>().map_err(|e| e.to_string())
    })
    .await
}

fn show(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// The tray is the always-there entry point (and the only way to really quit, since closing hides).
fn tray(app: &tauri::App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "เปิด Fern", true, None::<&str>)?;
    let sync = MenuItem::with_id(app, "sync", "ซิงก์ตอนนี้", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "ออก", true, None::<&str>)?;
    let mut tray = TrayIconBuilder::new()
        .tooltip("Fern")
        .menu(&Menu::with_items(app, &[&open, &sync, &quit])?)
        .show_menu_on_left_click(false) // left click toggles the window, right click opens the menu
        .on_menu_event(|app, e| match e.id.as_ref() {
            "open" => show(app),
            "sync" => {
                let app = app.clone();
                std::thread::spawn(move || {
                    let _ = db().and_then(|c| fern_core::sync::run(&c));
                    let _ = app.emit("synced", ());
                });
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|t, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                toggle(t.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

fn toggle(app: &AppHandle) {
    let Some(w) = app.get_webview_window("main") else { return };
    if w.is_visible().unwrap_or(false) && w.is_focused().unwrap_or(false) {
        let _ = w.hide();
    } else {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Keeps things current without the user pressing "sync": every few minutes, and as soon as Calendar or
/// Reminders change on this Mac (the helper long-polls EKEventStoreChanged).
// shortcut: each pass starts its own short-lived helper (see fern_core::sync); share one when this gets chatty.
fn background_sync(app: AppHandle) {
    const EVERY: Duration = Duration::from_secs(300);
    const MIN_GAP: Duration = Duration::from_secs(15);
    let mut helper = if cfg!(target_os = "macos") { fern_core::eventkit::find_binary().and_then(|b| fern_core::eventkit::spawn(&b).ok()) } else { None };
    let (mut cursor, mut last) = (0u64, Instant::now() - EVERY);
    loop {
        let mut changed = false;
        if let Some(h) = helper.as_mut() {
            use fern_core::google::Http;
            match h.http.request("GET", &format!("/v1/changes?cursor={cursor}&timeout=25"), None) {
                Ok((200, v)) => {
                    let now = v["cursor"].as_u64().unwrap_or(cursor);
                    changed = now != cursor;
                    cursor = now;
                }
                _ => std::thread::sleep(Duration::from_secs(25)), // helper died or is not allowed: fall back to the timer
            }
        } else {
            std::thread::sleep(Duration::from_secs(25));
        }
        if (changed || last.elapsed() >= EVERY) && last.elapsed() >= MIN_GAP {
            last = Instant::now();
            if db().and_then(|c| fern_core::sync::run(&c)).is_ok() {
                let _ = app.emit("synced", ());
            }
        }
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _, event| {
                    if event.state() == ShortcutState::Pressed {
                        toggle(app);
                    }
                })
                .build(),
        )
        .setup(|app| {
            // A taken shortcut must not stop the app: it still works from the window.
            if let Err(e) = app.global_shortcut().register("CommandOrControl+Shift+Space") {
                eprintln!("global shortcut unavailable: {e}");
            }
            tray(app)?;
            let handle = app.handle().clone();
            std::thread::spawn(move || background_sync(handle));
            Ok(())
        })
        // Closing hides the window so the shortcut and the tray keep working; quit from the tray.
        .on_window_event(|w, e| {
            if let WindowEvent::CloseRequested { api, .. } = e {
                api.prevent_close();
                let _ = w.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            parse_text, save_item, list_items, set_done, delete_item, get_settings, save_settings, sync_now, google_login, problems
        ])
        .run(tauri::generate_context!())
        .expect("error while running Fern");
}
