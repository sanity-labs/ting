PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE IF NOT EXISTS identity(id TEXT PRIMARY KEY) STRICT;
CREATE TABLE events(
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL,
 type TEXT NOT NULL, actor_id TEXT NOT NULL, created_ms INTEGER NOT NULL,
 resource_id TEXT, thread_id TEXT REFERENCES events(id),
 reply_to TEXT REFERENCES events(id), tldr TEXT,
 CHECK(type != 'message' OR (thread_id IS NOT NULL AND tldr IS NOT NULL))
) STRICT;
CREATE INDEX event_sender ON events(actor_id,seq);
CREATE INDEX message_positions ON events(seq) WHERE type='message';
CREATE INDEX event_threads ON events(thread_id) WHERE thread_id IS NOT NULL;
CREATE TABLE event_bodies(
 event_seq INTEGER PRIMARY KEY REFERENCES events(seq), body TEXT NOT NULL,
 body_id TEXT UNIQUE NOT NULL DEFAULT (lower(hex(randomblob(32))))
) STRICT;
-- The ledger is append-only. Keep positions for phrase matching, without
-- duplicating the original text or storing lengths for relevance ranking.
CREATE VIRTUAL TABLE event_text USING fts5(tldr,body,content='',columnsize=0);
CREATE TABLE event_recipients(
 event_seq INTEGER REFERENCES events(seq), actor_id TEXT NOT NULL,
 PRIMARY KEY(event_seq,actor_id)
) STRICT;
CREATE INDEX by_recipient ON event_recipients(actor_id,event_seq);
PRAGMA user_version=11;
