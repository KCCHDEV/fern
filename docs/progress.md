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
