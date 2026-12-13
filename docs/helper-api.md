# Helper API (core <-> mac-helper)

`mac-helper` is a thin bridge to Apple frameworks (EventKit now; Contacts later). It holds **no business logic**: no routing, no diffing, no conflict rules. `core` is the only client.

## Transport and auth
- HTTP/1.1 JSON on `127.0.0.1` only, on a port the helper picks.
- `core` starts the helper as a child process with `FERN_HELPER_TOKEN=<random>` in its environment. The helper prints one line on stdout, `{"port":NNNNN}`, once it is listening.
- Every request needs `Authorization: Bearer <token>`; otherwise `401`. The token exists only in the two processes' memory (generated per launch, never written to disk, repo, SQLite or logs).
- Dates are RFC3339 strings with offset. All ids are opaque strings.

## Errors
`{"error": "<code>", "message": "<text>"}` with status: `400 bad_request`, `401 unauthorized`, `403 access_denied` (user has not granted Calendar/Reminders access), `404 not_found`, `500 failed`.

## Endpoints
| Method + path | Purpose |
|---|---|
| `GET /v1/status` | `{version, calendarAccess, remindersAccess}` each one of `granted`, `denied`, `notDetermined`, `restricted` |
| `POST /v1/access` | Triggers the macOS permission prompts; returns the same body as `/v1/status` |
| `GET /v1/calendars` | `[{id, title, source, sourceType, allowsModifications, kind}]`, `kind` is `event` or `reminder` |
| `GET /v1/events?from=&to=&calendar=` | Events in the range (default: now - 30 days .. now + 365 days), optionally one calendar |
| `POST /v1/events` | Body `{calendarId?, title, notes?, start, end, allDay}` -> `{id}` (`calendarId` omitted = default calendar) |
| `PUT /v1/events/{id}` | Same body, replaces title/notes/start/end/allDay |
| `DELETE /v1/events/{id}` | `404` if it is gone already |
| `GET /v1/reminders?list=&completed=` | `[{id, calendarId, title, notes, due, completed, modified}]` (`completed=1` to include completed) |
| `POST /v1/reminders` | Body `{listId?, title, notes?, due?, completed?}` -> `{id}` |
| `PUT /v1/reminders/{id}` / `DELETE /v1/reminders/{id}` | As events |
| `GET /v1/changes?cursor=N&timeout=25` | Long poll: returns `{cursor}` as soon as the store changed after `cursor` (EKEventStoreChanged), or after `timeout` seconds with the same cursor. `core` then re-reads and diffs. |

Event: `{id, externalId, calendarId, title, notes, start, end, allDay, modified}`. `id` is `eventIdentifier` (device-local), `externalId` is `calendarItemExternalIdentifier` (stable across devices for CalDAV).

## Rules the client (core) must follow
- **One write path per calendar (sync rule 2).** iCloud/On My Mac calendars are written through this API. Google calendars also show up in EventKit, but must be written only through the Google API; `source` / `sourceType` tell them apart (a CalDAV source whose title mentions Google/Gmail is Google). Reading them here is fine.
- Writes go through the outbox like every other target; the helper never queues anything.
- Recurring events: edits and deletes affect that occurrence only (`EKSpan.thisEvent`).

## Permissions
`Info.plist` is embedded in the helper binary with the usage strings (calendars, reminders, contacts). A signed release also needs the entitlements in `mac-helper/FernHelper.entitlements`.
