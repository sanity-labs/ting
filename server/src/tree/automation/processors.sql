BEGIN IMMEDIATE;
-- Keep the last assertion on the resource. Older assertions and withdrawals
-- are visible on the corresponding content revision in file history.
CREATE TABLE IF NOT EXISTS flag_history(
 resource TEXT NOT NULL, revision INTEGER NOT NULL, name TEXT NOT NULL,
 actor TEXT NOT NULL, at INTEGER NOT NULL, cleared INTEGER NOT NULL,
 change_seq INTEGER NOT NULL, PRIMARY KEY(resource,change_seq,name)
) STRICT;
INSERT OR IGNORE INTO flag_history
 SELECT r.id,json_extract(f.value,'$.revision'),f.key,json_extract(f.value,'$.actor'),
        json_extract(f.value,'$.at'),0,r.revision
 FROM (SELECT id,meta,revision FROM resources UNION ALL SELECT id,meta,revision FROM deleted) r,
 json_each(r.meta,'$.flags') f;

-- Handlers without an explicit policy use the legacy file-wide lock.
DROP INDEX IF EXISTS one_running;
CREATE INDEX IF NOT EXISTS busy_runs ON runs(resource,handler)
 WHERE status IN ('running','waiting','ready','calling');
CREATE TABLE IF NOT EXISTS handlers(
 definition INTEGER NOT NULL REFERENCES definitions(seq), handler TEXT NOT NULL,
 concurrency TEXT NOT NULL, target TEXT, flag TEXT, ordering TEXT, on_failure TEXT,
 PRIMARY KEY(definition,handler)
) STRICT;

-- Derived backlog. Only outstanding files are indexed. A retry or completion
-- of an older input must never remove a newer item.
CREATE TABLE IF NOT EXISTS processor_work(
 definition INTEGER NOT NULL, handler TEXT NOT NULL, file TEXT NOT NULL,
 path TEXT NOT NULL, folder TEXT NOT NULL, revision INTEGER NOT NULL,
 previous INTEGER, priority INTEGER NOT NULL, failed TEXT,
 PRIMARY KEY(definition,handler,file),
 FOREIGN KEY(definition,handler) REFERENCES handlers(definition,handler)
) STRICT;
CREATE INDEX IF NOT EXISTS active_run_inputs ON runs(status,id)
 WHERE status IN ('pending','running','waiting','ready','calling');
CREATE INDEX IF NOT EXISTS by_handler ON runs(definition,handler,source);
CREATE INDEX IF NOT EXISTS failed_work ON processor_work(definition,handler,folder) WHERE failed IS NOT NULL;
CREATE TRIGGER IF NOT EXISTS retire_work AFTER UPDATE OF end_seq,enabled ON definitions
 WHEN NEW.end_seq IS NOT NULL OR NOT NEW.enabled
 BEGIN DELETE FROM processor_work WHERE definition=NEW.seq; END;
CREATE TABLE IF NOT EXISTS processor_inputs(
 run TEXT PRIMARY KEY REFERENCES runs(id), file TEXT NOT NULL, flag TEXT NOT NULL,
 folder TEXT NOT NULL, input TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS failed_run ON processor_work(failed) WHERE failed IS NOT NULL;
CREATE INDEX IF NOT EXISTS work_file ON processor_work(file);
CREATE INDEX IF NOT EXISTS ready_files ON processor_work(definition,handler,priority,path) WHERE failed IS NULL;
CREATE VIEW IF NOT EXISTS outstanding AS
 SELECT h.definition,h.handler,r.id AS file,r.path,r.parent AS folder,r.content_rev AS revision,
   json_extract(f.value,'$.revision') AS previous,
   CASE h.ordering WHEN 'createdDate' THEN r.created ELSE 0 END AS priority
 FROM handlers h JOIN definitions d ON d.seq=h.definition JOIN resources r
 LEFT JOIN json_each(r.meta,'$.flags') f ON f.key=h.flag
 WHERE d.end_seq IS NULL AND d.enabled AND h.flag IS NOT NULL AND r.content_rev IS NOT NULL
   AND r.path NOT GLOB '/.config/*' AND r.path!='/.config'
   AND json_extract(r.meta,'$.archived') IS NOT 1
   AND ting_hook(h.target,r.id,r.path)
   AND json_extract(f.value,'$.revision') IS NOT r.content_rev;
PRAGMA user_version=18;
COMMIT;
