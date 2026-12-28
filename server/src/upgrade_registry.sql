PRAGMA foreign_keys=OFF;
BEGIN;
CREATE TABLE IF NOT EXISTS new_agents(
 session_id TEXT PRIMARY KEY, agent_id TEXT UNIQUE NOT NULL,
 scope_id TEXT NOT NULL DEFAULT 'default', harness TEXT NOT NULL, external_id TEXT NOT NULL,
 display_name TEXT NOT NULL, description TEXT NOT NULL,
 kind TEXT NOT NULL DEFAULT 'agent' CHECK(kind IN ('agent','human','system')), UNIQUE(scope_id,harness,external_id)
) STRICT;
INSERT INTO new_agents SELECT session_id,agent_id,scope_id,harness,external_id,display_name,description,kind FROM agents;
DROP TABLE agents;
ALTER TABLE new_agents RENAME TO agents;
CREATE TABLE IF NOT EXISTS new_participation(
 nuum_id TEXT REFERENCES nuums(id), agent_id TEXT REFERENCES agents(agent_id),
 last_connected_ms INTEGER, last_activity_ms INTEGER NOT NULL, PRIMARY KEY(nuum_id,agent_id)
) STRICT;
INSERT INTO new_participation SELECT nuum_id,agent_id,last_connected_ms,last_connected_ms FROM participation;
DROP TABLE participation;
ALTER TABLE new_participation RENAME TO participation;
CREATE TABLE IF NOT EXISTS channels(
 id TEXT PRIMARY KEY, space_id TEXT NOT NULL REFERENCES nuums(id),
 title TEXT NOT NULL, description TEXT NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('live','archived'))
) STRICT;
CREATE TABLE IF NOT EXISTS channel_joins(
 channel_id TEXT NOT NULL REFERENCES channels(id),
 agent_id TEXT NOT NULL REFERENCES agents(agent_id),
 PRIMARY KEY(channel_id,agent_id)
) STRICT;
ALTER TABLE channel_joins ADD COLUMN catch_up_ms INTEGER DEFAULT 604800000;
CREATE TABLE IF NOT EXISTS pending_subscriptions(
 n INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, space TEXT NOT NULL,
 actor TEXT NOT NULL, channel TEXT NOT NULL, joined INTEGER NOT NULL,
 catch_up_ms INTEGER, created_ms INTEGER NOT NULL
) STRICT;
INSERT INTO pending_subscriptions(id,space,actor,channel,joined,catch_up_ms,created_ms)
 SELECT 'evt-'||lower(hex(randomblob(12))),space_id,agent_id,channel_id,1,catch_up_ms,unixepoch()*1000
 FROM channel_joins JOIN channels ON id=channel_id;
CREATE TABLE IF NOT EXISTS legacy_spaces(space TEXT PRIMARY KEY) STRICT;
INSERT INTO legacy_spaces SELECT id FROM nuums WHERE state!='creating';
PRAGMA user_version=3;
COMMIT;
PRAGMA foreign_keys=ON;
