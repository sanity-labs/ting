BEGIN IMMEDIATE;
ALTER TABLE subscriptions ADD COLUMN filters TEXT NOT NULL DEFAULT '';
DROP INDEX active_subscription;
CREATE UNIQUE INDEX active_subscription ON subscriptions(actor,target,filters) WHERE end_seq IS NULL;

-- Control positions are ledger positions. Zero denotes the original running interval.
CREATE TABLE engine(
 seq INTEGER PRIMARY KEY, running INTEGER NOT NULL, actor TEXT NOT NULL,
 at INTEGER NOT NULL, reason TEXT NOT NULL, incident TEXT
) STRICT;
INSERT INTO engine VALUES(0,1,'system',unixepoch()*1000,'Initial state',NULL);
CREATE TABLE automation_progress(cursor INTEGER NOT NULL) STRICT;
INSERT INTO automation_progress SELECT coalesce(max(seq),0) FROM events;

-- An interval pins both the authorized revision and the grants. Edits close it.
CREATE TABLE definitions(
 seq INTEGER PRIMARY KEY, end_seq INTEGER, resource TEXT NOT NULL, revision INTEGER NOT NULL,
 name TEXT NOT NULL, description TEXT NOT NULL, enabled INTEGER NOT NULL,
 actor TEXT NOT NULL, at INTEGER NOT NULL, reason TEXT NOT NULL, grants TEXT NOT NULL,
 failed INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE UNIQUE INDEX current_definition ON definitions(name) WHERE end_seq IS NULL;
CREATE INDEX coverage_end ON definitions(end_seq) WHERE enabled;
CREATE UNIQUE INDEX definition_id ON definitions(resource) WHERE end_seq IS NULL;
CREATE TABLE invalid_definitions(path TEXT PRIMARY KEY, reason TEXT NOT NULL) STRICT;
CREATE TABLE hooks(
 definition INTEGER NOT NULL REFERENCES definitions(seq), handler TEXT NOT NULL, description TEXT NOT NULL,
 target TEXT NOT NULL, filters TEXT NOT NULL, because TEXT NOT NULL
) STRICT;
CREATE INDEX by_definition ON hooks(definition);

-- Jobs double as durable receipts. Large details have a separate lifetime.
CREATE TABLE runs(
 id TEXT PRIMARY KEY, source INTEGER NOT NULL REFERENCES events(seq), definition INTEGER NOT NULL,
 resource TEXT NOT NULL, revision INTEGER NOT NULL, handler TEXT NOT NULL, epoch INTEGER NOT NULL,
 root INTEGER NOT NULL, depth INTEGER NOT NULL, status TEXT NOT NULL, attempt INTEGER NOT NULL DEFAULT 0,
 started INTEGER, ended INTEGER, outcome TEXT, snapshot INTEGER,
 UNIQUE(source,resource,revision,handler)
) STRICT;
CREATE INDEX pending_runs ON runs(source) WHERE status='pending';
CREATE UNIQUE INDEX one_running ON runs(resource) WHERE status='running';
CREATE INDEX run_root ON runs(root);
CREATE INDEX run_time ON runs(started);
CREATE INDEX run_history ON runs(resource,started);
CREATE TABLE causes(seq INTEGER PRIMARY KEY REFERENCES events(seq), run TEXT NOT NULL REFERENCES runs(id)) STRICT;
CREATE INDEX caused_by ON causes(run);
CREATE TABLE attempts(run TEXT NOT NULL, at INTEGER NOT NULL) STRICT;
CREATE INDEX recent_attempts ON attempts(at);
CREATE TABLE details(run TEXT PRIMARY KEY, at INTEGER NOT NULL, data TEXT NOT NULL) STRICT;
CREATE INDEX detail_expiry ON details(at);
CREATE TABLE automation_log(
 position INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, run TEXT NOT NULL,
 stream TEXT NOT NULL, text TEXT NOT NULL
) STRICT;
CREATE INDEX log_expiry ON automation_log(at);
CREATE INDEX log_run ON automation_log(run,position);
CREATE TABLE reconcile_targets(seq INTEGER PRIMARY KEY, resource TEXT NOT NULL, path TEXT NOT NULL) STRICT;
CREATE TABLE stages(
 project TEXT NOT NULL, stage TEXT NOT NULL, workflow TEXT NOT NULL,
 PRIMARY KEY(project,stage)
) STRICT;
CREATE TABLE gates(
 project TEXT NOT NULL, gate TEXT NOT NULL, ready INTEGER NOT NULL, run TEXT NOT NULL,
 PRIMARY KEY(project,gate)
) STRICT;
PRAGMA user_version=12;
COMMIT;
