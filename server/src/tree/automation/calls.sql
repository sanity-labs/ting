BEGIN IMMEDIATE;
-- The waiting continuation and in-flight state are protected runner data,
-- inaccessible to scripts. Only one operation can be outstanding in a run.
CREATE TABLE continuations(
 run TEXT PRIMARY KEY REFERENCES runs(id), call TEXT UNIQUE NOT NULL,
 checkpoint BLOB NOT NULL, request TEXT NOT NULL, context TEXT NOT NULL,
 response TEXT, inflight INTEGER NOT NULL DEFAULT 0, turn INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE TABLE operation_history(
 seq INTEGER PRIMARY KEY, run TEXT NOT NULL REFERENCES runs(id),
 call TEXT NOT NULL, at INTEGER NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL
) STRICT;
CREATE INDEX operation_by_run ON operation_history(run,seq);
CREATE INDEX operation_retention ON operation_history(at);
CREATE INDEX active_operations ON runs(status,resource) WHERE status IN ('waiting','calling','ready');
PRAGMA user_version=15;
COMMIT;
