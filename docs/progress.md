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
- OAuth: loopback + PKCE (S256) + state check; refresh token only in the OS keychain (`keychain_round_trip` is `#[ignore]`d, run it by hand).
- **Public app model**: users never create a Google Cloud project or set env vars. One Google OAuth client ("Desktop app") is baked into the build (`FERN_GOOGLE_CLIENT_ID` / `FERN_GOOGLE_CLIENT_SECRET` at build time; the env vars also override it at run time for development). Each user signs in with their own Google account; their tokens and data stay in their own keychain and SQLite. No Firebase/cloud backend: it would only be needed for cross-device sync or accounts, which this local-first design does not use.
- Scopes are minimal: `calendar.events` and `drive.file`. Fern creates its own "Fern" Sheet on first expense/habit and remembers its id in the `settings` table (migration 002); `drive.file` cannot see the user's other files. Tasks scope is left out until needed (incremental consent).
- **Before public release** (needs the project owner): publish the OAuth consent screen to "In production" and pass Google's verification (`calendar.events` is a sensitive scope: homepage, privacy policy, demo video). Until then Google shows an "unverified app" warning, caps users at 100 and expires refresh tokens after about 7 days. Calendar is always `primary` until M5 adds a picker.
- CLI: `fern login`, `fern sync`, and `fern add` flags `--start --end --all-day --amount` (temporary until the M3 parser).
- Tested offline against fake HTTP/remote. **Not yet run against real Google**: needs the project's OAuth client built in.
- Known issue from M1: `list()` sorts `start_at` (with `+07:00`) and `created_at` (UTC) as strings, so order can be wrong across offsets. Fix by normalising to UTC when M5 needs the list.

## M2.6 Cross-device sync
- `devsync`: each device writes only its own `fern-device-<id>.json` to the user's Drive appDataFolder (`drive.appdata` scope) and merges the others' by last-write-wins (parsed `updated_at`, tie -> larger device id). Conflicts go to the `conflicts` table. Applying a remote item never enqueues pushes and drops that item's stale outbox rows. Links are shared so any device can edit an event.
- `fern sync` order: pull other devices -> process outbox -> push own snapshot. Needs a re-login (`fern login`) because of the new scope.
- Fixes found in review: item timestamps now use one fixed UTC-millis format; Calendar update/delete on a device with no link use the deterministic event id (PUT, create on 404); a second device reuses the user's existing "Fern" Sheet; a permanently failed create no longer blocks later edits of the same item.
- Not done: tombstone pruning and delta files (snapshots grow), Sheet creation race between two brand-new devices, running against real Drive.

## M3 Parser
- `fern add "<text>"` parses Thai/English free text. Dates, times, durations and amounts are resolved by deterministic code against the current Asia/Bangkok time (fixed +07:00; no DST), because LLMs are unreliable at date maths. Covered by unit tests: พรุ่งนี้, มะรืน, อีก N วัน, วัน/ศุกร์หน้า, อาทิตย์หน้า vs วันอาทิตย์, เดือนหน้า, d/m (and พ.ศ.), บ่ายสาม(ครึ่ง), บ่ายโมง, สามทุ่ม, ตีสอง, เที่ยง(คืน), เช้า/เย็น N โมง, 15:30, 3pm, plus English equivalents.
- Without an AI endpoint it still works with simple rules (type: amount -> expense, date+time -> event, else task). With one (`fern config ai <endpoint> <model>`, any OpenAI-compatible server; key in the keychain) the LLM supplies type, title and tags; the rules' date/time win over the LLM's, which only fills gaps.
- Uncertain parses (low confidence, invalid AI output, event without date, expense without amount) are shown as a draft and need a "y" (or `--yes`).
- Choices to review: a bare weekday ("ศุกร์") means the coming one, and today counts; "ศุกร์หน้า" is that weekday in the next Mon-Sun week; a bare "สามโมง" is ambiguous and left to the AI/confirmation.
- Not tested against a real LLM (replies are faked).

## M4 mac-helper (EventKit)
- Contract first: `docs/helper-api.md`. Helper = SwiftPM executable, loopback HTTP + bearer token (random per launch, passed to the child via env, never stored), EventKit events and reminders CRUD, calendar list, and a change long-poll. Info.plist (usage strings) is embedded at link time; entitlements file for signing is `mac-helper/FernHelper.entitlements`. No business logic in Swift.
- Core: `eventkit.rs` (client + spawn + `EventKit` outbox remote), `outbox::Router` (google / eventkit), `Remote::supports` so rows for an unreachable target stay queued. Routing is per-device via `fern config set`: `event_target` (google default | eventkit), `reminders_target` (eventkit). EventKit link ids are device-local so they are excluded from device sync.
- Verified: helper builds, serves and rejects bad tokens (curl); `fern sync` spawns it, routes events/tasks to it, gets `403 access_denied` and keeps the rows queued without burning attempts.
- **Not verified (needs a human at the Mac):** the macOS permission prompt and real reads/writes in Calendar/Reminders. Swift unit tests exist (HTTP parser, dates) but only run in CI/with full Xcode.
- Not done: Contacts endpoint (documented as later), helper bundling/signing for release, writing to Google calendars via EventKit is intentionally blocked by rule 2 (core must choose Google for those). Recurring events: only that occurrence is edited. Reminder due dates keep 00:00.
- Change notifications: the helper exposes them (`/v1/changes`); core consumes them in M7.

## M5 Tauri app
- One window (`app/ui`, plain HTML/CSS/JS, no bundler): input line on top, list grouped overdue / today / tomorrow / dates / undated, delete per row, a draft card for uncertain parses (edit type/title, then save), and a settings dialog (Google sign-in + sync + stuck-queue errors, AI endpoint/model/key, Apple targets on Mac). Global shortcut `Cmd/Ctrl+Shift+Space` toggles the window; closing the window hides it.
- Backend commands call `fern-core` directly (`parse_text`, `save_item`, `list_items`, `delete_item`, `get/save_settings`, `sync_now`, `google_login`, `problems`); `fern sync` and the app share `fern_core::sync::run`. Each command opens its own SQLite connection (WAL + 5s busy timeout).
- Item text is rendered with `textContent` only (items can arrive from other devices).
- Verified: the app starts and stays up; the UI was exercised in a browser with a mocked backend (add, draft, delete, settings, grouping, an HTML-looking title stays text). **Not verified:** the real window/hotkey interaction, Google login from the app, dark mode (not built), fonts (system fallbacks until IBM Plex Sans Thai / Anuphan are bundled).
- Not done: editing an existing item, past events/expenses history view, calendar/list pickers (Apple targets use the system defaults; ids can be set with `fern config set`).

## M7a Google -> Fern (incremental)
- `gcal::pull`: Google Calendar `syncToken` sync (first run: last 30 days; a `410` drops the token and restarts once; the token is saved only after all pages were applied). Pulled events never queue a push; our own pushes are recognised by id (the item id is the event id) and by the stored etag, so echoes do nothing.
- All merging goes through `merge_item` (last-write-wins on parsed `updated_at`, conflicts logged to `conflicts`), shared with device sync. A cancelled event tombstones the local item; unknown cancellations are ignored.
- Limits: recurring events (series and instances) are skipped for now; only the `primary` calendar; all-day dates assume Asia/Bangkok. Tested with a fake HTTP layer only, not against real Google.

## M7b Apple -> Fern (EventKit diff) and background sync
- `eventkit::pull`: reads non-Google calendars (events, -30d..+365d) and Reminders through the helper, imports new objects, applies edits by last-write-wins on Apple's `modified`, skips content identical to what we hold (echo of our own write), and tombstones linked items that vanished (events only inside the window; nothing is deleted when no calendars/access are reported; a denied Reminders read is skipped). Google-backed calendars are left to the Google pull, so nothing is read twice.
- Tasks gained `done_at` (migration 004): completing a task here completes the reminder, and a completed reminder completes the task. The UI has a circle to complete a task.
- The app syncs in the background every 5 minutes and right after Calendar/Reminders change on the Mac (helper long-poll of EKEventStoreChanged, 15s minimum gap), then refreshes the list. The helper quits when its parent's pipe closes, so no orphan processes.
- Verified: unit tests with a fake helper; the helper exits on stdin EOF; the app starts, spawns the helper and leaves none behind. **Not verified:** a real Calendar/Reminders round trip (needs the permission prompt accepted by a human).
- Known limits: recurring Apple events are treated as separate occurrences; reminders in different lists share the default list when pushed; each background pass starts a short-lived second helper; Google Tasks is not implemented (Apple Reminders only).

## M8 Tray, Windows and release
- Tauri tray icon (left click toggles the window, menu: open / sync now / quit). Closing the window hides it; the tray is the way to quit. On Windows the same window and global shortcut act as the quick-input window (no native widget in v1).
- `release.yml`: on a `v*` tag, builds installers on macOS and Windows with `tauri-action` (draft release), injecting `FERN_GOOGLE_CLIENT_ID/_SECRET` from repository secrets. On macOS it builds the Swift helper and bundles it as a sidecar (`app/src-tauri/tauri.helper.conf.json`, applied only for release builds so normal builds do not need the binary).
- **Not verified:** CI and the release workflow have never run (nothing is pushed yet); Windows has never been built or run (no Windows machine here); the tray was only checked to start without errors.
- **Needs the project owner:** Apple Developer ID signing + notarization for the Mac app and helper (entitlements file is ready), Windows code signing, Google OAuth verification, and the two repository secrets.
- M6 (WidgetKit widget + App Intents) is **not started**: it needs full Xcode, which is not installed on this machine.

## Review fixes (after M8)
- Google-imported events now get the same item id on every device (a Fern-made event: its own id; any other: a UUID v5 of calendar + Google id), so device sync cannot duplicate them.
- A Google login problem (or no Google sign-in at all) no longer stops Apple sync, and an auth failure blocks only its own target in an outbox run.
- Known limit: two Macs sharing iCloud each import the same Apple events with different ids (EventKit has a stable `externalId`, not used yet), so device sync can show duplicates of Apple-origin items.
- Updates/deletes now follow the item's existing link (rule 2/3); settings only choose where new items go.
- Google sign-in: Windows opens the browser via rundll32; waiting for the browser gives up after 5 minutes.
- Tauri capability `core:default` added (needed for the `synced` event listener) and the app's Info.plist carries the Calendar/Reminders usage strings in case macOS attributes the helper's permission request to the parent app. **Both untested in the real window**; only the shipped `.app` shows which process the prompt names.

## UI redesign
- App UI restyled after `docs/design.md`: warm paper canvas, machined-frame composer, tactile dark/light keys, two-tone live headline ("วันนี้มี N อย่าง" / next item), mono day labels, raised rows, example chips, pixel-fern empty state, toast status, dark mode (follows the system), reduced-motion respected.
- Checked in a browser pane with a mocked `__TAURI__` (light and dark, 520x720, settings dialog, add flow, item text stays inert). **Not checked in the real Tauri window.** Fonts are system fallbacks (Thai: Sukhumvit Set/Thonburi); bundling IBM Plex Sans Thai would need a font file added to the repo.
