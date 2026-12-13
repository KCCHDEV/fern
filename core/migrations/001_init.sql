CREATE TABLE items (
  id TEXT PRIMARY KEY,
  type TEXT NOT NULL CHECK (type IN ('event','task','expense','habit','note')),
  title TEXT NOT NULL,
  notes TEXT,
  start_at TEXT, end_at TEXT,
  all_day INTEGER NOT NULL DEFAULT 0,
  due_at TEXT,
  amount REAL, currency TEXT,
  tags TEXT,
  origin TEXT NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT
);

CREATE TABLE links (
  item_id TEXT NOT NULL REFERENCES items(id),
  target TEXT NOT NULL,
  container_id TEXT,
  external_id TEXT NOT NULL,
  etag TEXT,
  last_synced_at TEXT,
  PRIMARY KEY (item_id, target)
);

CREATE TABLE outbox (
  id INTEGER PRIMARY KEY,
  item_id TEXT NOT NULL,
  target TEXT NOT NULL,
  op TEXT NOT NULL CHECK (op IN ('create','update','delete')),
  payload TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0,
  next_attempt_at TEXT,
  last_error TEXT
);

CREATE TABLE sync_state (
  target TEXT NOT NULL,
  container_id TEXT NOT NULL,
  cursor TEXT,
  updated_at TEXT,
  PRIMARY KEY (target, container_id)
);
