CREATE TABLE conflicts (
  id INTEGER PRIMARY KEY,
  item_id TEXT NOT NULL,
  at TEXT NOT NULL,
  source TEXT NOT NULL,   -- device | google | eventkit
  loser TEXT NOT NULL,    -- JSON of the version that lost
  winner TEXT NOT NULL    -- JSON of the version that won
);
