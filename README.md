# Fern

Personal life-management system. Type one line in Thai or English ("พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม."), Fern works out what it is and puts it in the right place: Apple Calendar/Reminders, Google Calendar, a Google Sheet log. Runs on macOS and Windows; your devices sync through your own Google Drive.

No Fern server and no account: each person signs in with their own Google account, and their data stays in their own SQLite file, keychain and Google Drive. See [CLAUDE.md](CLAUDE.md) for the architecture and sync rules, [docs/progress.md](docs/progress.md) for what is built and what is not.

```
core/        Rust library + CLI (`fern`): SQLite, outbox, sync, Google, parser
app/         Tauri desktop app (static UI in app/ui, tray, global shortcut Cmd/Ctrl+Shift+Space)
mac-helper/  Swift package: EventKit bridge (macOS only), contract in docs/helper-api.md
docs/        Design notes, helper API, sync design, progress
```

## Build and run

```bash
cargo build --workspace && cargo test --workspace   # core + app
cd mac-helper && swift build && swift test           # macOS only (swift test needs full Xcode)
cd app && npm install && npx tauri dev               # the desktop app
```

Needs Rust, Node, and on macOS the Xcode Command Line Tools (full Xcode for `swift test` and the widget).

## Google sign-in (for builds you distribute)

The public app ships with one Google OAuth client baked in at build time. Create a "Desktop app" OAuth client in Google Cloud (enable the Calendar and Drive APIs; scopes `calendar.events`, `drive.file`, `drive.appdata`), then build with:

```bash
FERN_GOOGLE_CLIENT_ID=... FERN_GOOGLE_CLIENT_SECRET=... cargo build --release
```

The release workflow does this from repository secrets of the same names. Until Google verifies the app, sign-in shows an "unverified app" warning, is limited to 100 users and refresh tokens expire after about 7 days.

## CLI

```bash
fern add "พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม."   # parsed; uncertain ones ask first
fern list
fern login                                       # Google, in your browser
fern sync                                        # other devices, Google, Apple
fern config ai http://localhost:11434/v1 qwen2.5 # optional LLM (OpenAI-compatible)
fern config set event_target eventkit            # events to Apple Calendar instead of Google
```
