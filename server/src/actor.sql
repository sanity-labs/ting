PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE identity(id TEXT PRIMARY KEY, delivered INTEGER NOT NULL DEFAULT 0) STRICT;
CREATE TABLE checkpoints(space TEXT PRIMARY KEY, seq INTEGER NOT NULL) STRICT;
CREATE TABLE feed(
 ordinal INTEGER PRIMARY KEY AUTOINCREMENT, space TEXT NOT NULL, source_seq INTEGER NOT NULL,
 envelope TEXT NOT NULL, routed_ms INTEGER NOT NULL, body_id TEXT, subscription_ids TEXT NOT NULL,
 UNIQUE(space,source_seq)
) STRICT;
CREATE INDEX feed_space ON feed(space,ordinal);
CREATE INDEX feed_reference ON feed(space,envelope->>'id');
PRAGMA user_version=4;
