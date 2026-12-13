# Progress

## M0 Scaffold
- Cargo workspace: `core` (crate `fern-core`, binary `fern`) and `app/src-tauri` (Tauri v2, static UI in `app/ui`, no bundler).
- `mac-helper` is a SwiftPM package (macOS 13+). No Xcode project yet: only Command Line Tools are installed here, so WidgetKit and App Intents (M6) need full Xcode.
- CI: build + test on macOS and Windows for Rust; `swift build/test` on macOS.
- Naming: the brief says "Life System" / `life` CLI; the repo is Fern, so the CLI is `fern`. Rename in CLAUDE.md is pending the user's call.
- `swift test` needs XCTest, which ships only with full Xcode. Locally (Command Line Tools only) `swift build` works but tests do not run; CI on macOS runs them.

## M1 Core: SQLite + CLI
- `core/migrations/001_init.sql`: items, links, outbox, sync_state exactly as drafted in CLAUDE.md. Migrations run in order, tracked by `PRAGMA user_version`.
- `fern_core`: `create / get / list / update / delete` for items. Delete is soft (`deleted_at`) so sync can still push it. `type` is enforced by a CHECK constraint.
- CLI: `fern add [--type ...] <title>` (default type `task`, no AI parsing until M3) and `fern list`. DB at `FERN_DB`, else the OS data dir (`.../fern/fern.sqlite`).
- Not done yet: `links`/`outbox` have no Rust API (M2), and `tags` is raw JSON text.

## M2 Google OAuth + Calendar + Sheets (via outbox)
- Item `create/update/delete` write the item and queue the push in one transaction. Routing: event -> Google Calendar, expense/habit -> Sheets (append-only, create only). Tasks and notes are not pushed yet.
- Outbox: one lane per (item, target), so an update never overtakes its create. Backoff 30s doubling, capped at 1h, 8 attempts. 4xx (except 401/429, and 403 rate limits) are permanent and stay in the table with `last_error`. Auth problems (`fern login` needed, missing sheet id) stop the run without burning attempts. Deleting an item that was never synced drops its queued rows.
- Calendar create uses the item id (hex) as the event id, so a retry that hits 409 counts as success and still stores the link.
- Sheets: rows are appended with `RAW` (no formula injection) to the first tab; the item id is the last column. Shortcut: a retry after "appended but link not saved" can duplicate a row.
- OAuth: loopback + PKCE (S256) + state check; refresh token only in the OS keychain (`keychain_round_trip` is `#[ignore]`d, run it by hand). One consent covers Calendar events, Sheets and Tasks. Client ID/secret come from `FERN_GOOGLE_CLIENT_ID` / `FERN_GOOGLE_CLIENT_SECRET`; sheet from `FERN_GOOGLE_SHEET_ID`; calendar from `FERN_GOOGLE_CALENDAR_ID` (default `primary`).
- CLI: `fern login`, `fern sync`, and `fern add` flags `--start --end --all-day --amount` (temporary until the M3 parser).
- Tested offline against fake HTTP/remote. **Not yet run against real Google**: needs the user's client ID. While the consent screen is in Testing, Google expires refresh tokens after about 7 days (`fern login` again).
- Known issue from M1: `list()` sorts `start_at` (with `+07:00`) and `created_at` (UTC) as strings, so order can be wrong across offsets. Fix by normalising to UTC when M5 needs the list.
