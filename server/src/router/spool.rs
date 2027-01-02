use super::*;

fn message(db: &Connection, ting: &str, seq: i64, id: &str) -> Result<messages::Event> {
    let mut event = messages::published_envelope(db, ting, id)?;
    let v = &mut event.value;
    v["seq"] = json!(seq);
    v["summary"] = v["tldr"].clone();
    v["kind"] = json!(if v["resources"].is_array() {
        "resource"
    } else {
        "dm"
    });
    Ok(event)
}
// Say why an owner received a message nobody addressed to them. The rule row
// keeps the target that qualified at publication.
fn owner_rule(db: &Connection, seq: i64, owner: &str, v: &mut Value) -> Result<()> {
    let rule: Option<String> = db
        .prepare_cached("SELECT rule FROM event_recipients WHERE event_seq=?1 AND actor_id=?2")?
        .query_row(params![seq, owner], |r| r.get(0))
        .optional()?
        .flatten();
    let path = rule
        .as_deref()
        .and_then(|r| r.strip_prefix("owner:"))
        .filter(|p| !p.is_empty());
    v["rule"] = json!("owner");
    v["because"] = json!(match path {
        Some(p) => format!("you own {p} (system rule)"),
        None => "you own the target (system rule)".to_owned(),
    });
    Ok(())
}
fn append(db: &Connection, event: &messages::Event, ids: &str) -> Result<()> {
    let v = &event.value;
    db.prepare_cached(
        "INSERT INTO feed(ting,source_seq,envelope,routed_ms,body_id,subscription_ids)
        VALUES(?,?,?,?,?,?) ON CONFLICT(ting,source_seq) DO NOTHING",
    )?
    .execute(params![
        v["ting"].as_str(),
        v["seq"].as_i64(),
        v.to_string(),
        now(),
        event.body_id,
        ids
    ])?;
    Ok(())
}

// Subscription intervals use the original path at publication. Keep the indexed
// ID and path lookups separate from glob matching. UNION deduplicates overlaps.
const ROUTE: &str = "
WITH interests AS (
    SELECT id,target,glob,filters,max(?2,start_seq) AS lo,min(?3+1,coalesce(end_seq,?3+1)) AS hi
    FROM subscriptions WHERE actor=?1 AND ?5 AND (end_seq IS NULL OR end_seq>?2) AND start_seq<?3
), eligible(seq,subscription,filters) AS (
    SELECT event_seq,CASE WHEN rule LIKE 'owner%' THEN 'own' END,'' FROM event_recipients
    WHERE actor_id=?1 AND event_seq>?2 AND event_seq<=?3
    UNION
    SELECT t.seq,w.workflow,'' FROM responsibilities w CROSS JOIN event_targets t
    WHERE ?5 AND w.actor=?1 AND w.first_seq<=?3 AND w.last_seq>?2 AND t.resource=w.resource
      AND t.seq BETWEEN max(?2+1,w.first_seq) AND min(?3,w.last_seq)
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE t.resource=i.target AND t.seq>i.lo AND t.seq<i.hi
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE NOT i.glob AND t.path=i.target AND t.seq>i.lo AND t.seq<i.hi
    UNION
    SELECT t.seq,i.id,i.filters FROM interests i CROSS JOIN event_targets t
    WHERE i.glob AND t.seq>i.lo AND t.seq<i.hi AND ting_match(i.target,t.path)
)
-- Drive primary key lookups from the short candidate list, even without ANALYZE.
SELECT seq,id,json_group_array(subscription) FILTER (WHERE subscription IS NOT NULL)
FROM eligible CROSS JOIN events USING(seq)
WHERE (?5 OR resource_id IS NULL) AND (filters='' OR ting_accepts(filters,type))
    AND (subscription IS NULL OR subscription='own' OR (actor_id!=?1 AND (subscription GLOB 'wf-*' OR created_ms>=?4)))
GROUP BY seq ORDER BY seq LIMIT 128";

#[derive(Clone, Copy)]
pub(crate) enum Trigger {
    Connector,
    ManualPoll,
}

pub(crate) fn route(
    app: &App,
    db: &mut Connection,
    who: &str,
    ting: &str,
    req: &Call,
    trigger: Trigger,
) -> Result<()> {
    let policy = req.access(&*app.db()?, Some(who))?;
    if !policy.tings.allows(ting) {
        return Ok(());
    }
    // A DM-only lease must not advance the resource checkpoint.
    let resources = policy.actions.allows("resource.read");
    let key = if resources {
        ting.to_owned()
    } else {
        format!("{ting}:dm")
    };
    let mut after = db
        .prepare_cached("SELECT seq FROM checkpoints WHERE ting=?")?
        .query_row([&key], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(0);
    let mut high = None;
    let cutoff = now() - sessions::WEEK;
    loop {
        if !can_route(app, req, who, ting, trigger)? {
            return Ok(());
        }
        let mut posts = Vec::new();
        let end = app.workers.run(ting, |log| {
            let last = match high {
                Some(n) => n,
                None => log
                    .prepare_cached("SELECT coalesce(max(seq),0) FROM events")?
                    .query_row([], |r| r.get::<_, i64>(0))?,
            };
            high = Some(last);
            if last <= after {
                return Ok(after);
            }
            // Bound both the candidate range and the data copied out of the
            // ting. Release the ting before writing the feed.
            let mut end = last.min(after.saturating_add(4096));
            let mut q = log.prepare_cached(ROUTE)?;
            let mut rows = q.query(params![who, after, end, cutoff, resources])?;
            let mut scanned = 0;
            while let Some(row) = rows.next()? {
                let seq = row.get(0)?;
                let mut event = message(log, ting, seq, &row.get::<_, String>(1)?)?;
                let mut ids = row.get::<_, String>(2)?;
                if ids.contains("\"own\"") {
                    // An owner copy that no subscription or assignment also
                    // matched is attributed to the owner rule. Otherwise the
                    // other reason wins and the copy is delivered once.
                    let mut all: Vec<String> = serde_json::from_str(&ids).unwrap_or_default();
                    all.retain(|id| id != "own");
                    // Only a matching subscription outranks the owner rule;
                    // workflow responsibility does not remove the explanation.
                    if all.iter().all(|id| id.starts_with("wf-")) {
                        owner_rule(log, seq, who, &mut event.value)?;
                        all.push("own".into());
                    }
                    ids = json!(all).to_string();
                }
                posts.push((event, ids));
                scanned += 1;
                if scanned == 128 {
                    end = seq;
                }
            }
            Ok(end)
        })?;
        if end == after {
            return Ok(());
        }
        if req.auth.parent.is_some() && !can_route(app, req, who, ting, trigger)? {
            return Ok(());
        }
        if !posts.is_empty() {
            let reg = app.db()?;
            for (post, _) in &mut posts {
                messages::attribute(&reg, &mut post.value)?
            }
        }
        let tx = db.transaction()?;
        for (post, ids) in posts {
            append(&tx, &post, &ids)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            params![key, end],
        )?;
        tx.commit()?;
        after = end;
        if Some(end) == high {
            return Ok(());
        }
    }
}

fn can_route(app: &App, req: &Call, who: &str, ting: &str, trigger: Trigger) -> Result<bool> {
    let reg = app.db()?;
    if req.auth.parent.is_some() {
        auth::user(&reg, req)?;
        let current = req.access(&reg, Some(who))?;
        if !current.tings.allows(ting) {
            return Ok(false);
        }
    }
    if matches!(trigger, Trigger::ManualPoll) {
        return Ok(reg.query_row(
            "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?)",
            params![who, ting],
            |r| r.get(0),
        )?);
    }
    Ok(reg
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_tings JOIN leases USING(agent_id)
            WHERE agent_id=? AND ting_id=? AND expires>? AND credential IS ?)",
        )?
        .query_row(params![who, ting, now(), req.auth.fingerprint], |r| {
            r.get(0)
        })?)
}
