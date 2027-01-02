-- The same daemon can be the origin for one ting and the IAM home for
-- another. Never look up a recipient's outbound link as an inbound grant.
CREATE TABLE IF NOT EXISTS installation(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), seed BLOB NOT NULL CHECK(length(seed)=32)
) STRICT;
CREATE TABLE IF NOT EXISTS peer_links(
 id TEXT PRIMARY KEY, ting_id TEXT NOT NULL REFERENCES tings(id), peer TEXT NOT NULL,
 created_ms INTEGER NOT NULL, revoked_ms INTEGER
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS one_peer_link ON peer_links(ting_id,peer) WHERE revoked_ms IS NULL;
CREATE TABLE IF NOT EXISTS invitations(
 verifier BLOB PRIMARY KEY, ting_id TEXT NOT NULL REFERENCES tings(id), expires_ms INTEGER NOT NULL,
 link_id TEXT REFERENCES peer_links(id)
) STRICT;
CREATE TABLE IF NOT EXISTS peer_members(
 link_id TEXT NOT NULL REFERENCES peer_links(id), agent_id TEXT NOT NULL REFERENCES agents(agent_id),
 generation INTEGER NOT NULL, joined INTEGER NOT NULL CHECK(joined IN (0,1)),
 PRIMARY KEY(link_id,agent_id)
) STRICT, WITHOUT ROWID;
-- Keep the origin pinned even after unlink: this ID can have saved feed
-- entries, qualified references and permanent slug reservations at home.
CREATE TABLE IF NOT EXISTS linked_tings(
 ting_id TEXT PRIMARY KEY REFERENCES tings(id), link_id TEXT NOT NULL, origin TEXT NOT NULL,
 url TEXT NOT NULL, disabled_ms INTEGER
) STRICT;
CREATE TABLE IF NOT EXISTS link_members(
 ting_id TEXT NOT NULL REFERENCES linked_tings(ting_id), agent_id TEXT NOT NULL REFERENCES agents(agent_id),
 generation INTEGER NOT NULL, desired INTEGER NOT NULL CHECK(desired IN (0,1)),
 confirmed INTEGER NOT NULL CHECK(confirmed IN (0,1)), PRIMARY KEY(ting_id,agent_id)
) STRICT, WITHOUT ROWID;
-- A home can close an IAM while its first join is still in flight. Keep a
-- scoped fence even if the close arrives first; never reserve a global IAM
-- or let this peer affect a different installation's actor with the same ID.
CREATE TABLE IF NOT EXISTS peer_closures(
 link_id TEXT NOT NULL REFERENCES peer_links(id), agent_id TEXT NOT NULL,
 PRIMARY KEY(link_id,agent_id)
) STRICT, WITHOUT ROWID;
-- A permanent IAM closure must reach every grant on which the IAM may
-- have joined. A disabled/replaced mount must not retarget or drop that work.
CREATE TABLE IF NOT EXISTS link_releases(
 agent_id TEXT NOT NULL REFERENCES agents(agent_id),
 ting_id TEXT NOT NULL REFERENCES linked_tings(ting_id),
 link_id TEXT NOT NULL, origin TEXT NOT NULL, url TEXT NOT NULL,
 PRIMARY KEY(agent_id,ting_id,link_id)
) STRICT, WITHOUT ROWID;
