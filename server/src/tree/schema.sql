CREATE TABLE IF NOT EXISTS resources(
 id TEXT PRIMARY KEY, path TEXT UNIQUE NOT NULL, parent TEXT NOT NULL,
 revision INTEGER NOT NULL, updated INTEGER NOT NULL, actor TEXT NOT NULL,
 meta TEXT NOT NULL, content TEXT CHECK(content IS NULL OR
 (length(CAST(content AS BLOB))<=65536 AND instr(content,char(0))=0))
) STRICT;
CREATE INDEX IF NOT EXISTS children ON resources(parent);
CREATE VIRTUAL TABLE IF NOT EXISTS documents USING fts5(name,title,description,content);
CREATE TABLE IF NOT EXISTS versions(
 id TEXT NOT NULL, revision INTEGER NOT NULL, actor TEXT NOT NULL, created INTEGER NOT NULL,
 content TEXT, expires INTEGER, PRIMARY KEY(id,revision)
) STRICT;
CREATE INDEX IF NOT EXISTS expiring ON versions(expires) WHERE expires IS NOT NULL AND content IS NOT NULL;
CREATE TABLE IF NOT EXISTS deleted(
 id TEXT PRIMARY KEY, revision INTEGER NOT NULL, deleted INTEGER NOT NULL, path TEXT NOT NULL, meta TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS commits(
 seq INTEGER PRIMARY KEY, id TEXT UNIQUE NOT NULL, actor TEXT NOT NULL, created INTEGER NOT NULL,
 message TEXT, request TEXT, digest TEXT, receipt TEXT, UNIQUE(actor,request)
) STRICT;
CREATE TABLE IF NOT EXISTS changes(
 commit_seq INTEGER NOT NULL, path TEXT NOT NULL, resource TEXT NOT NULL, revision INTEGER,
 PRIMARY KEY(commit_seq,path)
) STRICT;
CREATE TABLE IF NOT EXISTS event_targets(
 seq INTEGER NOT NULL, resource TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY(seq,resource,path)
) STRICT;
CREATE INDEX IF NOT EXISTS by_path ON event_targets(path,seq);
CREATE INDEX IF NOT EXISTS by_resource ON event_targets(resource,seq);
CREATE INDEX IF NOT EXISTS tracking ON events(actor_id,resource_id,seq) WHERE type IN ('resource.track','resource.untrack');

CREATE INDEX IF NOT EXISTS track_sequence ON events(seq) WHERE type IN ('resource.track','resource.untrack');
CREATE TABLE IF NOT EXISTS trackers(
 actor TEXT NOT NULL, target TEXT NOT NULL, glob INTEGER NOT NULL, PRIMARY KEY(actor,target)
) STRICT;
CREATE INDEX IF NOT EXISTS by_target ON trackers(glob,target,actor);
CREATE UNIQUE INDEX IF NOT EXISTS current_version ON versions(id) WHERE expires IS NULL;
