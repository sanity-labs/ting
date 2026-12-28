PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE IF NOT EXISTS identity(id TEXT PRIMARY KEY) STRICT;
CREATE TABLE events(
 seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL,
 type TEXT NOT NULL, actor_id TEXT NOT NULL, created_ms INTEGER NOT NULL,
 resource_id TEXT, channel_id TEXT, thread_id TEXT REFERENCES events(id),
 reply_to TEXT REFERENCES events(id), tldr TEXT, catch_up_ms INTEGER,
 CHECK(type != 'message' OR (thread_id IS NOT NULL AND tldr IS NOT NULL))
) STRICT;
CREATE INDEX subscription_history ON events(actor_id,channel_id,seq)
 WHERE type IN ('subscription.joined','subscription.left');
CREATE INDEX event_threads ON events(thread_id) WHERE thread_id IS NOT NULL;
CREATE TABLE event_bodies(
 event_seq INTEGER PRIMARY KEY REFERENCES events(seq), body TEXT NOT NULL,
 body_id TEXT UNIQUE NOT NULL DEFAULT (lower(hex(randomblob(32))))
) STRICT;
-- Only legacy imports have frozen channel recipients (direct=0).
CREATE TABLE event_recipients(
 event_seq INTEGER REFERENCES events(seq), actor_id TEXT NOT NULL,
 direct INTEGER NOT NULL DEFAULT 1 CHECK(direct IN (0,1)),
 PRIMARY KEY(event_seq,actor_id)
) STRICT;
PRAGMA user_version=4;
