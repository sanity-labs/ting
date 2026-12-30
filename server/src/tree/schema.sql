CREATE TABLE IF NOT EXISTS resources(
 id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL, parent TEXT NOT NULL,
 revision INTEGER NOT NULL, updated INTEGER NOT NULL, actor TEXT NOT NULL,
 meta TEXT NOT NULL, content_rev INTEGER, FOREIGN KEY(id,content_rev) REFERENCES versions(id,revision)
) STRICT;
CREATE INDEX IF NOT EXISTS children ON resources(parent);
CREATE VIRTUAL TABLE IF NOT EXISTS documents USING fts5(name,title,description,content);
CREATE TABLE IF NOT EXISTS versions(
 id TEXT NOT NULL, revision INTEGER NOT NULL REFERENCES commits(seq),
 content TEXT, expires INTEGER, size INTEGER NOT NULL CHECK(size>=0),
 digest TEXT NOT NULL, binary INTEGER NOT NULL, retained INTEGER NOT NULL DEFAULT 1,
 CHECK((content IS NOT NULL)=(retained=1 AND binary=0 AND size<=65536)),
 CHECK(content IS NULL OR (binary=0 AND size<=65536 AND size=length(CAST(content AS BLOB)))),
 PRIMARY KEY(id,revision)
) STRICT;
CREATE INDEX IF NOT EXISTS expiring ON versions(expires) WHERE expires IS NOT NULL AND retained=1;
CREATE INDEX blob_refs ON versions(digest) WHERE retained=1 AND content IS NULL;
CREATE TABLE IF NOT EXISTS deleted(
 id TEXT PRIMARY KEY, revision INTEGER NOT NULL, deleted INTEGER NOT NULL, path TEXT NOT NULL, meta TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS commits(
 seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, actor TEXT NOT NULL, created INTEGER NOT NULL,
 message TEXT, request TEXT, digest TEXT, receipt TEXT, UNIQUE(actor,request)
) STRICT;
CREATE TABLE IF NOT EXISTS changes(
 commit_seq INTEGER NOT NULL REFERENCES commits(seq), resource TEXT NOT NULL,
 old_path TEXT, path TEXT, directory INTEGER NOT NULL,
 CHECK(old_path IS NOT NULL OR path IS NOT NULL),
 PRIMARY KEY(commit_seq,resource)
) STRICT;
CREATE INDEX IF NOT EXISTS resource_history ON changes(resource,commit_seq);
CREATE UNIQUE INDEX IF NOT EXISTS path_history ON changes(path,commit_seq) WHERE path IS NOT NULL;
CREATE INDEX IF NOT EXISTS old_path_history ON changes(old_path,commit_seq) WHERE old_path IS NOT NULL;
CREATE TABLE IF NOT EXISTS event_targets(
 seq INTEGER NOT NULL, resource TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY(seq,resource,path)
) STRICT;
CREATE INDEX IF NOT EXISTS by_path ON event_targets(path,seq);
CREATE INDEX IF NOT EXISTS by_resource ON event_targets(resource,seq);
CREATE INDEX IF NOT EXISTS subscription_sequence ON events(seq)
 WHERE type IN ('subscription.started','subscription.ended');
CREATE TABLE IF NOT EXISTS subscriptions(
 id TEXT PRIMARY KEY, actor TEXT NOT NULL, target TEXT NOT NULL, glob INTEGER NOT NULL,
 because TEXT, start_seq INTEGER NOT NULL REFERENCES events(seq), end_seq INTEGER REFERENCES events(seq),
 CHECK(end_seq IS NULL OR end_seq > start_seq)
) STRICT;
CREATE UNIQUE INDEX IF NOT EXISTS active_subscription ON subscriptions(actor,target) WHERE end_seq IS NULL;
CREATE INDEX IF NOT EXISTS by_target ON subscriptions(glob,target,actor) WHERE end_seq IS NULL;
CREATE INDEX IF NOT EXISTS by_actor ON subscriptions(actor,end_seq,start_seq);
CREATE UNIQUE INDEX IF NOT EXISTS current_version ON versions(id) WHERE expires IS NULL;

-- One row per workflow event. The open row holds the current state.
-- Each assigned row also describes an inclusive range of routing eligibility.
CREATE TABLE workflow_versions(
 seq INTEGER PRIMARY KEY REFERENCES events(seq),
 next_seq INTEGER REFERENCES events(seq),
 id TEXT NOT NULL, resource TEXT NOT NULL, creator TEXT NOT NULL,
 created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('pending','in-progress','completed','cancelled')),
 assignee TEXT, description TEXT,
 terminal INTEGER GENERATED ALWAYS AS (state IN ('completed','cancelled')) STORED,
 CHECK(state!='in-progress' OR assignee IS NOT NULL),
 CHECK(next_seq IS NULL OR (next_seq>seq AND NOT terminal))
) STRICT;
CREATE UNIQUE INDEX current_workflow ON workflow_versions(id) WHERE next_seq IS NULL;
CREATE UNIQUE INDEX active_workflow ON workflow_versions(resource) WHERE next_seq IS NULL AND NOT terminal;
CREATE INDEX assigned_work ON workflow_versions(assignee,seq) WHERE assignee IS NOT NULL;
CREATE INDEX work_by_resource ON workflow_versions(resource,seq) WHERE assignee IS NOT NULL;
CREATE VIEW responsibilities AS
 SELECT resource,assignee AS actor,id AS workflow,seq AS first_seq,
        CASE WHEN terminal THEN seq ELSE coalesce(next_seq,9223372036854775807) END AS last_seq
 FROM workflow_versions WHERE assignee IS NOT NULL;
