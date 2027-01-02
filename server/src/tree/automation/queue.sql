-- Only the event interval and publication targets determine eligibility.
-- Do not replay an old input against replacement code.
INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,outcome,ended,group_key)
SELECT 'run-'||lower(hex(randomblob(8))), t.seq,d.seq,d.resource,d.revision,h.handler,
       e.seq,coalesce(parent.root,t.seq),coalesce(parent.depth,0)+1,
       CASE WHEN e.running AND e.seq=?3 AND d.end_seq IS NULL THEN 'pending' ELSE 'skipped' END,
       CASE WHEN NOT e.running OR e.seq!=?3 THEN 'Engine stopped' WHEN d.end_seq IS NOT NULL THEN 'Definition changed or disabled' END,
       CASE WHEN NOT e.running OR e.seq!=?3 OR d.end_seq IS NOT NULL THEN ?4 END,
       CASE p.group_by WHEN 'thread' THEN v.thread_id WHEN 'sender' THEN v.actor_id
        WHEN 'resource' THEN t.resource WHEN 'folder' THEN ting_parent(t.path) ELSE 'all' END AS lane
FROM (
    SELECT seq,resource,path,NULL AS recipient FROM event_targets WHERE seq>?1 AND seq<=?2
    UNION ALL
    SELECT event_seq,NULL,NULL,r.actor_id FROM event_recipients r JOIN automation_actors a ON a.agent_id=r.actor_id
    WHERE r.rule IS NULL AND event_seq>?1 AND event_seq<=?2
) t CROSS JOIN events v ON v.seq=t.seq
JOIN engine e ON e.seq=(SELECT max(seq) FROM engine WHERE seq<t.seq)
JOIN definitions d ON d.seq<t.seq AND (d.end_seq IS NULL OR t.seq<d.end_seq) AND d.enabled
JOIN hooks h ON h.definition=d.seq
LEFT JOIN policies p ON p.definition=d.seq AND p.handler=h.handler
LEFT JOIN causes c ON c.seq=t.seq LEFT JOIN runs parent ON parent.id=c.run
WHERE t.seq>?1 AND t.seq<=?2 AND v.type NOT IN ('automation.stopped','automation.started','automation.missed')
  AND (NOT h.exclude_self OR v.actor_id IS NOT json_extract(d.grants,'$.iam'))
  AND ting_accepts(h.filters,v.type) AND CASE WHEN t.recipient IS NULL
     THEN h.target!='me' AND ting_hook(h.target,t.resource,t.path)
     ELSE h.target='me' AND t.recipient=json_extract(d.grants,'$.iam') END
GROUP BY t.seq,d.seq,h.handler,lane
ON CONFLICT(source,resource,revision,handler,group_key) DO NOTHING
