-- One aggregate per *available* group. A waiting run owns its lane and
-- every (item,flag) it claimed, even if a new definition uses a different key.
WITH busy AS MATERIALIZED (
 SELECT a.resource,a.handler,a.group_key,m.item,m.flag FROM runs a JOIN members m ON a.id=m.run
 WHERE a.status IN ('pending','running','waiting','ready','calling'))
SELECT w.definition,w.handler,w.group_key,h.flag,d.resource,d.revision,p.source,
 p.batch_count,p.batch_bytes,min(w.since),min(w.since)+p.max_wait AS due,
 max(w.flush),count(*),sum(w.bytes)
FROM processor_work w JOIN handlers h USING(definition,handler) JOIN policies p USING(definition,handler)
 JOIN definitions d ON d.seq=h.definition
WHERE w.failed IS NULL AND d.enabled AND d.end_seq IS NULL
 AND NOT EXISTS(SELECT 1 FROM busy b WHERE (b.item=w.file AND b.flag=h.flag)
   OR (b.resource=d.resource AND b.handler=w.handler AND
      (h.concurrency='one' OR (h.concurrency='group' AND b.group_key=w.group_key))))
 AND (h.on_failure!='pause' OR NOT EXISTS(SELECT 1 FROM processor_work f
   WHERE f.definition=w.definition AND f.handler=w.handler AND f.failed IS NOT NULL AND f.group_key=w.group_key))
GROUP BY w.definition,w.handler,w.group_key,w.flush
ORDER BY w.flush DESC, coalesce(due<=?1,0) DESC, CASE WHEN due<=?1 THEN due END,
 (SELECT max(source) FROM runs WHERE definition=w.definition AND handler=w.handler AND group_key=w.group_key),
 w.definition,w.handler,w.group_key
