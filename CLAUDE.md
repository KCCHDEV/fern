# Life System — project brief

A personal life-management system. The user types one line ("พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม."), AI parses it, and the item lands in the right place: Mac Calendar / Reminders, Google Calendar, Google Sheets, etc. It must run on **macOS and Windows** and integrate deeply with both **Apple system apps** and **Google services**.

The user is Thai. UI text: Thai first, English second. Code, comments and commit messages: English.

---

## Architecture

```
core/          Rust library + local service: SQLite, sync engine, Google + MS Graph clients, AI parser
app/           Tauri app (Rust + web UI): quick input, lists, settings — shared by macOS and Windows
mac-helper/    Swift (macOS only): EventKit, Contacts, WidgetKit widget, App Intents (Shortcuts/Siri)
docs/          Design notes, API contract between core and mac-helper
```

- `core` is the single source of truth. Everything goes through it.
- `mac-helper` is a thin bridge to Apple frameworks only. No business logic in Swift.
- Windows has no helper: its calendar (new Outlook) is cloud-backed, so Windows reaches calendars via Google API and Microsoft Graph from `core`.
- `core` <-> `mac-helper` talk over a local API (HTTP on 127.0.0.1 or a Unix socket, authenticated with a random token generated at first run). Define the contract in `docs/helper-api.md` before implementing either side.

## Non-negotiable sync rules

1. **SQLite is the source of truth.** Google Sheets is an output (log/dashboard), never a database.
2. **One write path per calendar.** macOS shows Google calendars inside EventKit too, so:
   - Google calendars → write only via Google Calendar API
   - iCloud / On My Mac calendars → write only via EventKit
   - Reading: EventKit may read all calendars for a unified view.
3. **Every item stores the external ID for every target** it was pushed to, so updates and deletes hit the same object (no duplicates).
4. **Outbox queue.** Writes to external services go through an `outbox` table with retries and backoff. The app must work offline and catch up later.
5. **Two-way.** Changes made directly in Calendar/Reminders/Google must flow back into `core`:
   - EventKit: listen to `EKEventStoreChanged`, diff, report to `core`
   - Google Calendar: incremental sync with `syncToken`
   - Conflict rule (v1): last-write-wins by `updated_at`, log every conflict.
6. **Cross-device sync (user decision, M2.6).** Devices of one user sync through that user's own Google Drive `appDataFolder` (scope `drive.appdata`), not through any Fern server or Firebase. Each device writes only its own `device-<id>.json` snapshot (items incl. tombstones, plus links) and merges the others' files by last-write-wins. Items applied from another device must **not** enter the outbox: the originating device pushes to Calendar/Sheets. Details in `docs/sync-design.md`.
7. **Public app.** Users never create a Google Cloud project or set env vars: one OAuth client is baked into the build, each user signs in with their own account, and their tokens and data stay on their devices and in their own Google account. Keep scopes minimal (`calendar.events`, `drive.file`, `drive.appdata`).
8. **Secrets** (OAuth refresh tokens, helper token) live in the OS keychain (`keyring` crate on Rust side). Never in the repo, never in SQLite, never in logs.

## Data model (draft — refine in M1)

```sql
items (
  id TEXT PRIMARY KEY,            -- UUIDv7
  type TEXT NOT NULL,             -- event | task | expense | habit | note
  title TEXT NOT NULL,
  notes TEXT,
  start_at TEXT, end_at TEXT,     -- RFC3339 with offset; default TZ Asia/Bangkok
  all_day INTEGER DEFAULT 0,
  due_at TEXT,
  amount REAL, currency TEXT,     -- for expense
  tags TEXT,                      -- JSON array
  origin TEXT NOT NULL,           -- where it was created: app | widget | shortcut | eventkit | google | ...
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT
);

links (
  item_id TEXT NOT NULL REFERENCES items(id),
  target TEXT NOT NULL,           -- google_calendar | google_tasks | google_sheets | eventkit_event | eventkit_reminder | ms_graph_event
  container_id TEXT,              -- calendar id / sheet id / list id
  external_id TEXT NOT NULL,
  etag TEXT,
  last_synced_at TEXT,
  PRIMARY KEY (item_id, target)
);

outbox (
  id INTEGER PRIMARY KEY,
  item_id TEXT NOT NULL,
  target TEXT NOT NULL,
  op TEXT NOT NULL,               -- create | update | delete
  payload TEXT NOT NULL,          -- JSON
  attempts INTEGER DEFAULT 0,
  next_attempt_at TEXT,
  last_error TEXT
);

sync_state (
  target TEXT NOT NULL,
  container_id TEXT NOT NULL,
  cursor TEXT,                    -- e.g. Google syncToken
  updated_at TEXT,
  PRIMARY KEY (target, container_id)
);
```

## Routing (default, user-configurable later)

| type    | goes to |
|---------|---------|
| event   | chosen calendar (Google or iCloud, per rule 2) |
| task    | Apple Reminders (Mac) and/or Google Tasks |
| expense | Google Sheets row |
| habit   | Google Sheets row |
| note    | SQLite only (v1) |

## AI parser

- Input: free text (Thai/English). Output: JSON validated against a schema (`type`, `title`, `start_at`, `duration_min`, `amount`, `tags`, ...).
- Talk to any **OpenAI-compatible endpoint** (local LLM such as Ollama / llama.cpp server, or a cloud API) — endpoint and model are settings.
- Resolve relative dates ("พรุ่งนี้", "ศุกร์หน้า", "บ่ายสาม") against the current time in Asia/Bangkok. Add unit tests for these.
- If the parse is uncertain, return it as a draft for the user to confirm instead of writing.

## Integrations checklist

macOS (via `mac-helper`):
- [ ] Calendar (EventKit) read/write + change notifications
- [ ] Reminders (EventKit) read/write
- [ ] Contacts (read)
- [ ] WidgetKit widget (reads data the helper writes to its App Group container; does not call the network)
- [ ] App Intents so "Add to Life System" appears in Shortcuts / Siri
- [ ] Info.plist usage strings + entitlements for every permission
- Later / fragile: Notes and Mail via AppleScript

Google (from `core`, one OAuth consent with combined scopes):
- [ ] Calendar (write + incremental sync)
- [ ] Sheets (append rows)
- [ ] Tasks
- [ ] Drive / Docs / Gmail / People — later
- Note: Keep API is Workspace-only; skip for personal accounts.

Windows:
- [ ] Tauri app builds and runs
- [ ] Tray icon + small quick-input window (instead of a native Windows widget in v1)
- [ ] Microsoft Graph calendar — optional

## Milestones (do them in order; each ends with working, tested code and a short note in `docs/progress.md`)

- **M0** Scaffold: Cargo workspace (`core`, `app`), Swift package/Xcode project for `mac-helper`, `.gitignore`, CI (build + test on macOS and Windows), README.
- **M1** `core`: SQLite migrations, item CRUD, CLI (`life add "..."`, `life list`).
- **M2** Google OAuth (desktop loopback flow) + Calendar create/update/delete + Sheets append, all via the outbox.
- **M3** AI parser with tests for Thai relative dates.
- **M4** `mac-helper`: EventKit read/write, change notifications → `core`. Write `docs/helper-api.md` first.
- **M5** Tauri app: global hotkey quick input, today/upcoming list, settings (accounts, routing, AI endpoint).
- **M6** macOS widget (WidgetKit) + App Intents.
- **M7** Two-way sync: Google `syncToken`, EventKit diffing, conflict log.
- **M8** Windows polish: tray, installer; optional MS Graph.

## UI direction (avoid generic "AI-looking" UI)

- References: Fantastical, Notion Calendar, Things 3, Linear, Raycast. Follow Apple HIG on macOS and Fluent 2 on Windows.
- Dense and fast to scan; built around real data, not lorem ipsum.
- One accent color, used only for meaning (e.g. urgent/now). No purple-blue gradients, no glassmorphism everywhere, no emoji as icons, no floating shadowed card grids.
- Icons: SF Symbols on Mac, Lucide or Phosphor in the web UI. Thai font: IBM Plex Sans Thai or Anuphan.

## Working rules for the agent

- Work one milestone at a time; ask before changing the architecture or sync rules above.
- Write tests for sync logic and the parser; run them before every commit.
- Never commit secrets, tokens, `credentials.json`, or the SQLite file.
- Keep `mac-helper` minimal; if logic can live in Rust, put it in Rust.
