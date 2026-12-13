# Cross-device sync

Goal: one user, several devices (Mac + Windows), same items, no Fern server.

**Transport:** the user's own Google Drive `appDataFolder` (scope `drive.appdata`, hidden app folder). Chosen over Firebase: no backend, billing or security rules to run, no Rust SDK needed, and it reuses the Google login the user already does. Data never leaves the user's account.

**Files:** each device writes only `fern-device-<device_id>.json` and only reads the others', so devices never write the same file. Content: `{version, device, written_at, items[], links[]}`, with deleted items kept as tombstones (`deleted_at`).
shortcut: full snapshots, never pruned. Move to a delta log or prune old tombstones when files get large.

**`fern sync` order:** list folder -> download other devices' files -> merge -> process outbox -> upload own file.

**Merge (per item id):** last write wins by parsed `updated_at`; ties go to the lexicographically larger device id so every device picks the same winner. If the local item changed since the last sync and loses, the loser is stored in `conflicts` (rule 5). Links are shared (insert if missing).

**Applying a remote item never enqueues.** The device that made the change pushes it to Calendar/Sheets; a winning remote change also drops that item's pending outbox rows (they are stale). Otherwise changes would ping-pong and rows/events would be duplicated.

**Idempotent targets:** Calendar events use the item id as event id, so a device without a link can still update/delete them (PUT/DELETE by id, create on 404). The log Sheet is created once per user: before creating, look for an existing app-created "Fern" Sheet.
