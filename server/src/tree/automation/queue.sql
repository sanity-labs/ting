-- Only the event interval and publication targets determine eligibility.
-- Do not replay an old input against replacement code.
INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,outcome,ended)
SELECT 'run-'||lower(hex(randomblob(8))), t.seq,d.seq,d.resource,d.revision,h.handler,
       e.seq,coalesce(parent.root,t.seq),coalesce(parent.depth,0)+1,
       CASE WHEN e.running AND e.seq=?3 AND d.end_seq IS NULL THEN 'pending' ELSE 'skipped' END,
       CASE WHEN NOT e.running OR e.seq!=?3 THEN 'Engine stopped' WHEN d.end_seq IS NOT NULL THEN 'Definition changed or disabled' END,
       CASE WHEN NOT e.running OR e.seq!=?3 OR d.end_seq IS NOT NULL THEN ?4 END
FROM event_targets t CROSS JOIN events v ON v.seq=t.seq
JOIN engine e ON e.seq=(SELECT max(seq) FROM engine WHERE seq<t.seq)
JOIN definitions d ON d.seq<t.seq AND (d.end_seq IS NULL OR t.seq<d.end_seq) AND d.enabled
JOIN hooks h ON h.definition=d.seq
LEFT JOIN causes c ON c.seq=t.seq LEFT JOIN runs parent ON parent.id=c.run
WHERE t.seq>?1 AND t.seq<=?2 AND v.type NOT IN ('automation.stopped','automation.started','automation.missed')
  AND ting_accepts(h.filters,v.type) AND ting_hook(h.target,t.resource,t.path)
GROUP BY t.seq,d.seq,h.handler
ON CONFLICT(source,resource,revision,handler) DO NOTHING
