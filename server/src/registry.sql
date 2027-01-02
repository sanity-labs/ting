CREATE TABLE IF NOT EXISTS scope(generation INTEGER NOT NULL) STRICT;
INSERT INTO scope SELECT 0 WHERE NOT EXISTS (SELECT 1 FROM scope);
CREATE TABLE IF NOT EXISTS tokens(
 id TEXT PRIMARY KEY, verifier BLOB NOT NULL, label TEXT NOT NULL,
 generation INTEGER NOT NULL, created_ms INTEGER NOT NULL, revoked_ms INTEGER
) STRICT;
CREATE TABLE IF NOT EXISTS tings(
 id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('creating','live','archived')), welcome TEXT NOT NULL DEFAULT '',
 slug TEXT
) STRICT;
-- Permanent reservations. Only tings.slug decides which spelling is current.
CREATE TABLE IF NOT EXISTS ting_slugs(
 slug TEXT PRIMARY KEY, ting_id TEXT NOT NULL REFERENCES tings(id), created_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS agents(
 session_id TEXT NOT NULL, agent_id TEXT PRIMARY KEY,
 scope_id TEXT NOT NULL DEFAULT 'default', harness TEXT NOT NULL, external_id TEXT NOT NULL,
 display_name TEXT NOT NULL, description TEXT NOT NULL,
 identity TEXT GENERATED ALWAYS AS
   (CASE harness WHEN 'manual' THEN session_id WHEN 'identity' THEN external_id ELSE harness||':'||external_id END) VIRTUAL,
 kind TEXT NOT NULL DEFAULT 'agent' CHECK(kind IN ('agent','human','system')), keys TEXT, closed_ms INTEGER, reason TEXT,
 CHECK(closed_ms IS NULL OR keys IS NOT NULL)
) STRICT;
-- Closure releases the selector and its session alias together. An IAM never changes.
CREATE UNIQUE INDEX IF NOT EXISTS by_identity ON agents(scope_id,identity) WHERE closed_ms IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS by_session ON agents(scope_id,session_id) WHERE closed_ms IS NULL;
CREATE INDEX IF NOT EXISTS closed_bindings ON agents(scope_id,identity) WHERE closed_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS closed_sessions ON agents(scope_id,session_id) WHERE closed_ms IS NOT NULL;
CREATE TABLE IF NOT EXISTS dismissed_actors(
 agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id)
) STRICT;
CREATE TABLE IF NOT EXISTS joined_tings(
 agent_id TEXT REFERENCES agents(agent_id), ting_id TEXT REFERENCES tings(id),
 epoch TEXT NOT NULL, PRIMARY KEY(agent_id,ting_id)
) STRICT;
CREATE INDEX IF NOT EXISTS by_ting ON joined_tings(ting_id);
CREATE TABLE IF NOT EXISTS participation(
 ting_id TEXT REFERENCES tings(id), agent_id TEXT REFERENCES agents(agent_id),
 last_connected_ms INTEGER, last_activity_ms INTEGER NOT NULL, PRIMARY KEY(ting_id,agent_id)
) STRICT;
-- Leases and the cache of source revisions expire at restart.
CREATE TEMP TABLE leases(
 agent_id TEXT PRIMARY KEY, token_id TEXT NOT NULL, generation TEXT NOT NULL,
 instance TEXT NOT NULL, expires INTEGER NOT NULL, route TEXT NOT NULL,
 offered INTEGER NOT NULL DEFAULT 0, credential BLOB, brief TEXT
) STRICT;
CREATE TEMP TABLE activity(ting_id TEXT PRIMARY KEY, revision INTEGER NOT NULL) STRICT;
CREATE TEMP TABLE scanned(
 agent_id TEXT NOT NULL, ting_id TEXT NOT NULL, epoch TEXT NOT NULL, revision INTEGER NOT NULL,
 PRIMARY KEY(agent_id,ting_id)
) STRICT;
-- Remember even a former join until closure releases its outstanding work.
CREATE TABLE IF NOT EXISTS identity_tings(
 agent_id TEXT REFERENCES agents(agent_id), ting_id TEXT REFERENCES tings(id),
 PRIMARY KEY(agent_id,ting_id)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS remember_join AFTER INSERT ON joined_tings
WHEN EXISTS(SELECT 1 FROM agents WHERE agent_id=NEW.agent_id AND keys IS NOT NULL)
BEGIN
 INSERT OR IGNORE INTO identity_tings VALUES(NEW.agent_id,NEW.ting_id);
END;
CREATE TABLE IF NOT EXISTS automation_keys(
 ting_id TEXT REFERENCES tings(id), resource TEXT NOT NULL, agent_id TEXT UNIQUE NOT NULL REFERENCES agents(agent_id),
 seeds BLOB NOT NULL CHECK(length(seeds)=64), PRIMARY KEY(ting_id,resource)
) STRICT;
CREATE TABLE IF NOT EXISTS actor_commands(
 agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id), commands TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS actor_slugs(
 slug TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL REFERENCES agents(agent_id)
) STRICT;
CREATE TABLE IF NOT EXISTS join_all(
 agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id)
) STRICT;
-- Materialize membership on first publication, including crash recovery.
-- A later leave is preserved until an explicit join or join-all.
CREATE TRIGGER IF NOT EXISTS auto_join AFTER UPDATE OF state ON tings
WHEN OLD.state='creating' AND NEW.state='live'
BEGIN
 INSERT INTO joined_tings SELECT agent_id,NEW.id,lower(hex(randomblob(16))) FROM join_all;
END;
PRAGMA user_version=16;
