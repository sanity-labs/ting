PRAGMA foreign_keys=ON;
PRAGMA journal_mode=WAL;
BEGIN;
CREATE TABLE IF NOT EXISTS scope(generation INTEGER NOT NULL) STRICT;
INSERT INTO scope SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM scope);
CREATE TABLE IF NOT EXISTS tokens(
 id TEXT PRIMARY KEY, verifier BLOB NOT NULL, label TEXT NOT NULL,
 generation INTEGER NOT NULL, created_ms INTEGER NOT NULL, revoked_ms INTEGER
) STRICT;
CREATE TABLE IF NOT EXISTS nuums(
 id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('creating','live','archived'))
) STRICT;
CREATE TABLE IF NOT EXISTS agents(
 session_id TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL,
 scope_id TEXT NOT NULL DEFAULT 'default', harness TEXT NOT NULL, external_id TEXT NOT NULL,
 display_name TEXT NOT NULL, description TEXT NOT NULL,
 identity TEXT GENERATED ALWAYS AS
   (CASE harness WHEN 'manual' THEN session_id WHEN 'identity' THEN external_id ELSE harness||':'||external_id END) VIRTUAL,
 kind TEXT NOT NULL DEFAULT 'agent' CHECK(kind IN ('agent','human','system')), UNIQUE(scope_id,harness,external_id)
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS by_identity ON agents(scope_id,identity);
CREATE TABLE IF NOT EXISTS joined_nuums(
 agent_id TEXT REFERENCES agents(agent_id), nuum_id TEXT REFERENCES nuums(id),
 epoch TEXT NOT NULL, PRIMARY KEY(agent_id,nuum_id)
) STRICT;
CREATE INDEX IF NOT EXISTS by_nuum ON joined_nuums(nuum_id);
CREATE TABLE IF NOT EXISTS participation(
 nuum_id TEXT REFERENCES nuums(id), agent_id TEXT REFERENCES agents(agent_id),
 last_connected_ms INTEGER, last_activity_ms INTEGER NOT NULL, PRIMARY KEY(nuum_id,agent_id)
) STRICT;
CREATE TABLE IF NOT EXISTS reservations(
 id TEXT PRIMARY KEY, nuum_id TEXT NOT NULL REFERENCES nuums(id),
 sender TEXT NOT NULL REFERENCES agents(agent_id), request_key TEXT NOT NULL,
 digest BLOB NOT NULL, UNIQUE(nuum_id,sender,request_key)
) STRICT;
-- Keep the global channel directory and subscriptions with the space catalog.
-- Subscription changes are drained in order by the space writer.
CREATE TABLE IF NOT EXISTS channels(
 id TEXT PRIMARY KEY, space_id TEXT NOT NULL REFERENCES nuums(id),
 title TEXT NOT NULL, description TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('live','archived'))
) STRICT;
CREATE INDEX IF NOT EXISTS channels_by_space ON channels(space_id,state);
CREATE TABLE IF NOT EXISTS channel_joins(
 channel_id TEXT NOT NULL REFERENCES channels(id),
 agent_id TEXT NOT NULL REFERENCES agents(agent_id),
 catch_up_ms INTEGER DEFAULT 604800000,
 PRIMARY KEY(channel_id,agent_id)
) STRICT;
CREATE INDEX IF NOT EXISTS channels_by_actor ON channel_joins(agent_id);
CREATE TABLE IF NOT EXISTS pending_subscriptions(
 n INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, space TEXT NOT NULL,
 actor TEXT NOT NULL, channel TEXT NOT NULL, joined INTEGER NOT NULL,
 catch_up_ms INTEGER, created_ms INTEGER NOT NULL, body TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS pending_space ON pending_subscriptions(space,n);
CREATE TABLE IF NOT EXISTS legacy_actors(actor TEXT PRIMARY KEY) STRICT;
CREATE TABLE IF NOT EXISTS legacy_spaces(space TEXT PRIMARY KEY) STRICT;
-- A restart invalidates all leases and transient delivery positions.
CREATE TEMP TABLE leases(
 agent_id TEXT PRIMARY KEY, token_id TEXT NOT NULL, generation TEXT NOT NULL,
 instance TEXT NOT NULL, expires INTEGER NOT NULL, route TEXT NOT NULL,
 last_nuum TEXT NOT NULL DEFAULT '', credential BLOB
) STRICT;
CREATE TEMP TABLE activity(nuum_id TEXT PRIMARY KEY, revision INTEGER NOT NULL) STRICT;
CREATE TEMP TABLE offered(
 agent_id TEXT NOT NULL, nuum_id TEXT NOT NULL, epoch TEXT NOT NULL, seq INTEGER NOT NULL, checked INTEGER,
 PRIMARY KEY(agent_id,nuum_id)
) STRICT;
PRAGMA user_version=4;
COMMIT;
