PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE identity(id TEXT PRIMARY KEY) STRICT;
CREATE TABLE checkpoints(space TEXT PRIMARY KEY, seq INTEGER NOT NULL) STRICT;
CREATE TABLE inbox(
 ordinal INTEGER PRIMARY KEY AUTOINCREMENT, space TEXT NOT NULL, source_seq INTEGER NOT NULL,
 envelope TEXT NOT NULL, routed_ms INTEGER NOT NULL, batch_id TEXT, read_at_ms INTEGER, offered_to TEXT, body_id TEXT,
 UNIQUE(space,source_seq)
) STRICT;
CREATE INDEX inbox_unread ON inbox(space,ordinal) WHERE read_at_ms IS NULL;
CREATE INDEX inbox_batches ON inbox(space,batch_id);
CREATE INDEX inbox_reference ON inbox(space,envelope->>'id');
PRAGMA user_version=2;
