-- Match publication paths, never recipient/delivery copies. A clear is
-- another cause of work, but the ordering key remains the publication.
INSERT INTO processor_work(definition,handler,file,path,folder,revision,previous,priority,failed,
 group_key,bytes,since,change_seq,cause)
SELECT h.definition,h.handler,t.resource||'.'||e.seq,t.path,ting_parent(t.path),e.seq,NULL,e.seq,hold.run,
 CASE p.group_by WHEN 'resource' THEN t.resource WHEN 'folder' THEN ting_parent(t.path)
   WHEN 'thread' THEN e.thread_id WHEN 'sender' THEN e.actor_id ELSE 'all' END,
 octet_length(e.tldr)+coalesce(octet_length(b.body),0)+coalesce(octet_length(m.data),0),
 coalesce(clear.created_ms,e.created_ms),coalesce(f.change_seq,0),coalesce(f.change_seq,e.seq)
FROM policies p JOIN handlers h USING(definition,handler) JOIN definitions d ON d.seq=h.definition
 JOIN events e ON e.type='message' JOIN event_targets t ON t.seq=e.seq
 LEFT JOIN event_bodies b ON e.seq=b.event_seq LEFT JOIN message_data m ON m.seq=e.seq
 LEFT JOIN message_flags f ON f.change_seq=(SELECT max(change_seq) FROM message_flags
   WHERE message=e.seq AND resource=t.resource AND name=h.flag)
 LEFT JOIN events clear ON clear.seq=f.change_seq
 LEFT JOIN holds hold ON hold.item=t.resource||'.'||e.seq AND hold.flag=h.flag
WHERE p.source='messages' AND d.enabled AND d.end_seq IS NULL AND (f.cleared OR f.change_seq IS NULL)
 AND (NOT p.exclude_self OR e.actor_id IS NOT json_extract(d.grants,'$.iam'))
 AND (?1 IS NULL OR h.definition=?1) AND e.seq BETWEEN ?2 AND ?3
 AND t.path NOT GLOB '/.config/*' AND t.path!='/.config' AND ting_hook(h.target,t.resource,t.path)
ON CONFLICT(definition,handler,file) DO UPDATE SET since=excluded.since,change_seq=excluded.change_seq,
 cause=excluded.cause,failed=excluded.failed,
 flush=CASE WHEN change_seq=excluded.change_seq THEN flush ELSE 0 END,
 retry_of=CASE WHEN change_seq=excluded.change_seq THEN retry_of END
