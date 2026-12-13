# Fern

Personal life-management system. Type one line (Thai or English), AI parses it, and the item lands in Calendar, Reminders or Google. Runs on macOS and Windows. See [CLAUDE.md](CLAUDE.md) for the architecture and sync rules.

```
core/        Rust library + CLI (`fern`): SQLite, sync, Google/Graph, AI parser
app/         Tauri app (static UI in app/ui)
mac-helper/  Swift package: EventKit/Contacts bridge (macOS only)
docs/        Design notes and progress
```

## Build

```bash
cargo build --workspace && cargo test --workspace   # core + app
cd mac-helper && swift build && swift test           # macOS only
cd app && npm install && npx tauri dev               # run the desktop app
```

Needs Rust, Node, and on macOS the Xcode Command Line Tools (full Xcode from M6).
