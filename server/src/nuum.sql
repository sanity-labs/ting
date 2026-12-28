PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE identity(id TEXT PRIMARY KEY) STRICT;
CREATE TABLE messages(
 id TEXT PRIMARY KEY, sender TEXT NOT NULL, created_ms INTEGER NOT NULL,
 thread_id TEXT NOT NULL REFERENCES messages(id), parent TEXT REFERENCES messages(id),
 tldr TEXT NOT NULL, body TEXT, has_body INTEGER NOT NULL, channel_id TEXT
) STRICT;
CREATE INDEX thread_messages ON messages(thread_id);
CREATE TABLE recipients(
 message_id TEXT REFERENCES messages(id), agent_id TEXT NOT NULL,
 direct INTEGER NOT NULL DEFAULT 1 CHECK(direct IN (0,1)),
 PRIMARY KEY(message_id,agent_id)
) STRICT;
CREATE TABLE inbox_events(
 agent_id TEXT NOT NULL, seq INTEGER NOT NULL, kind TEXT NOT NULL,
 source_ref TEXT NOT NULL, created_ms INTEGER NOT NULL, summary TEXT NOT NULL,
 batch_id TEXT, read_at_ms INTEGER,
 PRIMARY KEY(agent_id,seq), UNIQUE(agent_id,kind,source_ref)
) STRICT;
CREATE INDEX inbox_time ON inbox_events(agent_id,created_ms DESC,seq DESC);
CREATE INDEX inbox_unread ON inbox_events(agent_id,seq) WHERE read_at_ms IS NULL;
CREATE INDEX inbox_batches ON inbox_events(agent_id,batch_id);
PRAGMA user_version=2;
