-- Enable scans one definition. Thereafter only re-evaluate touched files.
INSERT INTO processor_work(definition,handler,file,path,folder,revision,previous,priority,failed,
 group_key,bytes,since,change_seq,cause)
SELECT o.definition,o.handler,o.file,o.path,o.folder,o.revision,o.previous,o.priority,hold.run,
 CASE p.group_by WHEN 'resource' THEN o.file WHEN 'folder' THEN o.folder ELSE 'all' END,
 v.size,
 max(coalesce((SELECT c.created FROM versions first JOIN commits c ON first.revision=c.seq
     WHERE first.id=o.file AND first.revision>coalesce(o.previous,0) ORDER BY first.revision LIMIT 1),r.created),
     CASE WHEN f.cleared THEN f.at ELSE 0 END),
 coalesce(f.change_seq,0),
 (SELECT t.seq FROM event_targets t JOIN events e USING(seq)
    WHERE t.resource=o.file AND e.type GLOB 'resource.*' ORDER BY t.seq DESC LIMIT 1)
FROM outstanding o JOIN policies p USING(definition,handler) JOIN handlers h USING(definition,handler)
 JOIN definitions d ON d.seq=o.definition JOIN resources r ON r.id=o.file
 JOIN versions v ON v.id=o.file AND v.revision=o.revision
 JOIN commits c ON c.seq=o.revision
 LEFT JOIN holds hold ON hold.item=o.file AND hold.flag=h.flag AND hold.revision=o.revision
 LEFT JOIN flag_history f ON f.rowid=(SELECT rowid FROM flag_history
    WHERE resource=o.file AND name=h.flag ORDER BY change_seq DESC LIMIT 1)
WHERE p.source='files' AND (NOT p.exclude_self OR c.actor IS NOT json_extract(d.grants,'$.iam'))
 AND /*scope*/
ON CONFLICT(definition,handler,file) DO UPDATE SET
 path=excluded.path,folder=excluded.folder,revision=excluded.revision,previous=excluded.previous,
 failed=excluded.failed,group_key=excluded.group_key,bytes=excluded.bytes,since=excluded.since,
 change_seq=excluded.change_seq,cause=excluded.cause,
 flush=CASE WHEN revision=excluded.revision AND change_seq=excluded.change_seq THEN flush ELSE 0 END,
 retry_of=CASE WHEN revision=excluded.revision AND change_seq=excluded.change_seq THEN retry_of END
