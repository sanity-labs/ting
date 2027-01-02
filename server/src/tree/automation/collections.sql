-- Called under BEGIN IMMEDIATE with FK enforcement temporarily disabled for
-- the runs table replacement. Preserve receipt order and all edges.
CREATE TABLE grouped_runs(
 id TEXT PRIMARY KEY, source INTEGER NOT NULL REFERENCES events(seq), definition INTEGER NOT NULL,
 resource TEXT NOT NULL, revision INTEGER NOT NULL, handler TEXT NOT NULL, epoch INTEGER NOT NULL,
 root INTEGER NOT NULL, depth INTEGER NOT NULL, status TEXT NOT NULL, attempt INTEGER NOT NULL DEFAULT 0,
 started INTEGER, ended INTEGER, outcome TEXT, snapshot INTEGER,
 group_key TEXT NOT NULL DEFAULT 'all', UNIQUE(source,resource,revision,handler,group_key)
) STRICT;
INSERT INTO grouped_runs SELECT runs.*, 'all' FROM runs ORDER BY rowid;
DROP TABLE runs;
ALTER TABLE grouped_runs RENAME TO runs;
CREATE INDEX pending_runs ON runs(source) WHERE status='pending';
CREATE INDEX run_root ON runs(root);
CREATE INDEX run_time ON runs(started);
CREATE INDEX run_history ON runs(resource,started);
CREATE INDEX active_operations ON runs(status,resource) WHERE status IN ('waiting','calling','ready');
CREATE INDEX busy_runs ON runs(resource,handler,group_key) WHERE status IN ('running','waiting','ready','calling');
CREATE INDEX active_run_inputs ON runs(status,id) WHERE status IN ('pending','running','waiting','ready','calling');
CREATE INDEX by_handler ON runs(definition,handler,group_key,source);

CREATE TABLE policies(
 definition INTEGER NOT NULL REFERENCES definitions(seq), handler TEXT NOT NULL,
 group_by TEXT NOT NULL, source TEXT, batch_count INTEGER, batch_bytes INTEGER,
 max_wait INTEGER, exclude_self INTEGER NOT NULL DEFAULT 0,
 PRIMARY KEY(definition,handler)
) STRICT;
CREATE TABLE message_flags(
 change_seq INTEGER PRIMARY KEY REFERENCES events(seq), resource TEXT NOT NULL,
 message INTEGER NOT NULL REFERENCES events(seq), name TEXT NOT NULL, cleared INTEGER NOT NULL
) STRICT;
CREATE INDEX by_post ON message_flags(message,resource,name,change_seq);
CREATE VIEW current_message_flags AS
 SELECT f.*,e.actor_id AS actor,e.created_ms AS at
 FROM message_flags f JOIN events e ON e.seq=f.change_seq
 WHERE NOT f.cleared AND NOT EXISTS(SELECT 1 FROM message_flags n
  WHERE n.message=f.message AND n.resource=f.resource AND n.name=f.name AND n.change_seq>f.change_seq);

-- Immutable membership survives pruning of run details. File keys are stable
-- resource IDs. Message keys pair that ID with a publication ledger position.
CREATE TABLE members(
 run TEXT NOT NULL REFERENCES runs(id), item TEXT NOT NULL, flag TEXT NOT NULL,
 revision INTEGER NOT NULL, change_seq INTEGER NOT NULL, cause INTEGER, retry_of TEXT,
 PRIMARY KEY(run,item)
) STRICT;
CREATE INDEX membership ON members(item,flag);
INSERT INTO members SELECT run,file,flag,json_extract(input,'$.content_revision'),0,NULL,NULL FROM processor_inputs;
UPDATE runs SET status='interrupted',ended=unixepoch()*1000,outcome='Schema 19 upgrade. Inspect committed effects before retrying.'
 WHERE status IN ('pending','running','waiting','ready','calling');

-- Separate operator holds from the derived index. Re-authorizing a script
-- must not silently retry an interrupted or failed mission.
CREATE TABLE holds(
 item TEXT NOT NULL, flag TEXT NOT NULL, revision INTEGER NOT NULL, run TEXT NOT NULL REFERENCES runs(id),
 PRIMARY KEY(item,flag)
) STRICT;
INSERT OR REPLACE INTO holds SELECT m.item,m.flag,m.revision,m.run FROM members m JOIN runs r ON r.id=m.run
 WHERE r.status='interrupted' OR EXISTS(SELECT 1 FROM processor_work w WHERE w.failed=m.run) ORDER BY r.rowid;
CREATE INDEX held_run ON holds(run);
-- Close each approval interval at its own ledger position. This preserves
-- eligibility of yet-to-be-indexed events as skipped receipts under the
-- old revision. No unreviewed code or checkpoint becomes runnable.
CREATE TABLE upgrade_review AS SELECT d.seq,d.name,s.handler,s.next_ms
 FROM definitions d LEFT JOIN schedules s ON s.definition=d.seq
 WHERE d.end_seq IS NULL AND d.enabled;
CREATE TEMP TABLE boundaries AS SELECT DISTINCT seq, 'evt-'||lower(hex(randomblob(6))) AS event_id
 FROM definitions WHERE end_seq IS NULL AND enabled;
INSERT INTO events(id,type,actor_id,created_ms,resource_id,tldr)
 SELECT b.event_id,'automation.disabled','system',unixepoch()*1000,d.resource,'Schema 19 requires review'
 FROM boundaries b JOIN definitions d ON b.seq=d.seq;
UPDATE definitions SET end_seq=(
 SELECT e.seq FROM boundaries b JOIN events e ON e.id=b.event_id WHERE b.seq=definitions.seq)
 WHERE end_seq IS NULL AND enabled;
INSERT INTO definitions(seq,resource,revision,name,description,enabled,actor,at,reason,grants,failed)
 SELECT d.end_seq,d.resource,d.revision,d.name,d.description,0,'system',unixepoch()*1000,
 'Schema 19. Review handler grouping and enable again.','{}',d.failed
 FROM definitions d JOIN boundaries b ON d.seq=b.seq;
DROP TABLE boundaries;
ALTER TABLE processor_work ADD COLUMN group_key TEXT NOT NULL DEFAULT 'all';
ALTER TABLE processor_work ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE processor_work ADD COLUMN since INTEGER NOT NULL DEFAULT 0;
ALTER TABLE processor_work ADD COLUMN change_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE processor_work ADD COLUMN cause INTEGER;
ALTER TABLE processor_work ADD COLUMN flush INTEGER NOT NULL DEFAULT 0;
ALTER TABLE processor_work ADD COLUMN retry_of TEXT;
CREATE INDEX batch_order ON processor_work(definition,handler,group_key,flush,priority,path,file);
CREATE INDEX post_order ON processor_work(definition,handler,group_key,flush,priority,file);
CREATE INDEX member_cause ON members(cause);
CREATE INDEX flag_position ON flag_history(resource,name,change_seq);
CREATE INDEX group_failure ON processor_work(definition,handler,group_key) WHERE failed IS NOT NULL;

-- An interrupted continuation may already have published work. Capture its
-- hold even when a stop or disable interrupts it outside Job::failure.
CREATE TRIGGER hold_interrupted AFTER UPDATE OF status ON runs
 WHEN NEW.status='interrupted' AND OLD.status!='interrupted'
 BEGIN
  INSERT OR REPLACE INTO holds SELECT item,flag,revision,run FROM members WHERE run=NEW.id;
  UPDATE processor_work SET failed=NEW.id WHERE file IN (SELECT item FROM members WHERE run=NEW.id)
   AND EXISTS(SELECT 1 FROM members m JOIN handlers h
    ON h.definition=processor_work.definition AND h.handler=processor_work.handler
    WHERE m.run=NEW.id AND m.item=processor_work.file AND m.flag=h.flag AND m.revision=processor_work.revision);
 END;
CREATE TRIGGER release_file_hold AFTER INSERT ON flag_history WHEN NOT NEW.cleared
 BEGIN DELETE FROM holds WHERE item=NEW.resource AND flag=NEW.name; END;
CREATE TRIGGER release_post_hold AFTER INSERT ON message_flags WHEN NOT NEW.cleared
 BEGIN DELETE FROM holds WHERE item=NEW.resource||'.'||NEW.message AND flag=NEW.name; END;
