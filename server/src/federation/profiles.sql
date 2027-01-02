-- Origin-local operator dismissal. `dismissed_actors` stays the union of this
-- and a home-owned flag, so every existing dismissal read is unchanged. A
-- dismissed_actors row with no owner row (older data) is an operator dismissal.
CREATE TABLE IF NOT EXISTS local_dismissals(
 agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id)
) STRICT;
-- Home side: a monotonic fence for an IAM's projected profile and dismissal
-- (dismissed_actors is the home flag). Absent means generation 0, or 1 if a
-- dismissal predates this table.
CREATE TABLE IF NOT EXISTS profile_state(
 agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id), generation INTEGER NOT NULL
) STRICT;
-- Home side: a route that must still learn generation >= `generation`. Like
-- link_releases, removed only after the origin acknowledged it.
CREATE TABLE IF NOT EXISTS profile_pending(
 agent_id TEXT NOT NULL, ting_id TEXT NOT NULL, link_id TEXT NOT NULL, generation INTEGER NOT NULL,
 PRIMARY KEY(agent_id,ting_id,link_id)
) STRICT, WITHOUT ROWID;
-- Origin side: the last home state per (peer, IAM), kept even before the IAM
-- has joined so a delayed join cannot undo a dismissal. `profile` is only held
-- for an IAM that does not exist here yet. Never keyed by agent alone: another
-- installation must not affect an IAM that belongs to a different peer.
CREATE TABLE IF NOT EXISTS peer_profiles(
 peer TEXT NOT NULL, agent_id TEXT NOT NULL, keys TEXT NOT NULL,
 generation INTEGER NOT NULL, dismissed INTEGER NOT NULL CHECK(dismissed IN (0,1)), profile TEXT,
 PRIMARY KEY(peer,agent_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS peer_profiles_by_agent ON peer_profiles(agent_id) WHERE dismissed;
