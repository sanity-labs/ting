PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE identity(id TEXT PRIMARY KEY) STRICT;
CREATE TABLE checkpoints(space TEXT PRIMARY KEY, seq INTEGER NOT NULL) STRICT;
CREATE TABLE feed(
 ordinal INTEGER PRIMARY KEY AUTOINCREMENT, space TEXT NOT NULL, source_seq INTEGER NOT NULL,
 envelope TEXT NOT NULL, routed_ms INTEGER NOT NULL, batch_id TEXT, read_at_ms INTEGER, offered_to TEXT, body_id TEXT, subscription_ids TEXT NOT NULL,
 UNIQUE(space,source_seq)
) STRICT;
CREATE INDEX feed_unread ON feed(space,ordinal) WHERE read_at_ms IS NULL;
CREATE INDEX feed_batches ON feed(batch_id) WHERE batch_id IS NOT NULL;
CREATE INDEX feed_reference ON feed(space,envelope->>'id');
PRAGMA user_version=3;
