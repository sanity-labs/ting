use super::*;

// The registry transaction records both the current subscription and its outbox
// entry. Only the space writer drains the outbox, before appending any message.
// A crash between commits can replay a control, so its id is stable.
pub fn flush(app: &App, db: &mut Connection, space: &str) -> Result<()> {
    let pending = {
        let reg = app.db()?;
        let mut q = reg.prepare_cached(
            "SELECT n,id,actor,channel,joined,catch_up_ms,created_ms,body
            FROM pending_subscriptions WHERE space=? ORDER BY n",
        )?;
        q.query_map([space], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let Some(last) = pending.last().map(|r| r.0) else {
        return Ok(());
    };
    let tx = db.transaction()?;
    for (_, id, actor, ch, joined, age, ts, body) in pending {
        let kind = if joined {
            "subscription.joined"
        } else {
            "subscription.left"
        };
        tx.execute(
            "INSERT INTO events(id,type,actor_id,channel_id,resource_id,catch_up_ms,created_ms)
            VALUES(?1,?2,?3,?4,?4,?5,?6) ON CONFLICT(id) DO NOTHING",
            params![id, kind, actor, ch, age, ts],
        )?;
        if tx.changes() != 0
            && let Some(body) = body
        {
            tx.execute(
                "INSERT INTO event_bodies(event_seq,body) VALUES(?,?)",
                params![tx.last_insert_rowid(), body],
            )?;
        }
    }
    tx.commit()?;
    app.db()?.execute(
        "DELETE FROM pending_subscriptions WHERE space=? AND n<=?",
        params![space, last],
    )?;
    Ok(())
}

fn message(db: &Connection, space: &str, seq: i64, id: &str) -> Result<messages::Event> {
    let mut event = messages::envelope(db, space, id)?;
    let v = &mut event.value;
    v["seq"] = json!(seq);
    v["summary"] = v["tldr"].clone();
    v["kind"] = json!(if v["resources"].is_array() {
        "resource"
    } else if v["channel"].is_null() {
        "dm"
    } else {
        "channel"
    });
    Ok(event)
}
fn append(
    db: &Connection,
    event: &messages::Event,
    batch: Option<String>,
    read: Option<i64>,
) -> Result<()> {
    let v = &event.value;
    db.prepare_cached(
        "INSERT INTO inbox(space,source_seq,envelope,routed_ms,batch_id,read_at_ms,body_id)
        VALUES(?,?,?,?,?,?,?) ON CONFLICT(space,source_seq) DO NOTHING",
    )?
    .execute(params![
        v["space"].as_str(),
        v["seq"].as_i64(),
        v.to_string(),
        now(),
        batch,
        read,
        event.body_id
    ])?;
    Ok(())
}

// Before accepting requests, copy already routed v1/v2 rows, even in archived
// spaces. Repeating an interrupted import cannot assign a second ordinal.
pub fn upgrade(app: &App) -> Result<()> {
    let spaces = strings(
        &*app.db()?,
        "SELECT space FROM legacy_spaces ORDER BY space",
        [],
    )?;
    for space in spaces {
        let n = space.clone();
        let state = app.clone();
        app.workers.run(&space, move |db| {
            let exists = "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='legacy_inbox')";
            let old: bool = db.query_row(exists, [], |r| r.get(0))?;
            if old {
                let sql = "SELECT agent_id,e.seq,e.id,batch_id,read_at_ms FROM legacy_inbox i
                    JOIN events e ON e.id=substr(i.source_ref,instr(i.source_ref,'.')+1)
                    ORDER BY i.agent_id,i.seq";
                let mut q = db.prepare(sql)?;
                let mut rows = q.query([])?;
                while let Some(row) = rows.next()? {
                    let a: String = row.get(0)?;
                    let mut msg = message(db, &n, row.get(1)?, &row.get::<_, String>(2)?)?;
                    messages::attribute(&*state.db()?, &mut msg.value)?;
                    let batch = row.get(3)?;
                    let read = row.get(4)?;
                    state
                        .routers
                        .run(&a, move |actor| append(actor, &msg, batch, read))?;
                }
                drop(rows);
                drop(q);
                db.execute("DROP TABLE legacy_inbox", [])?;
            }
            flush(&state, db, &n)
        })?;
        app.db()?
            .execute("DELETE FROM legacy_spaces WHERE space=?", [space])?;
    }
    // Old envelopes had no sender snapshot. Freeze the best available
    // attribution at upgrade, retaining ordinals, batches and read marks.
    let actors = strings(&*app.db()?, "SELECT actor FROM legacy_actors", [])?;
    for actor in actors {
        if app.routers.exists(&actor)? {
            app.routers.run(&actor, |db| {
                let tx = db.transaction()?;
                {
                    let mut q = tx.prepare(
                        "SELECT ordinal,space,source_seq,envelope FROM inbox ORDER BY ordinal",
                    )?;
                    let mut rows = q.query([])?;
                    while let Some(row) = rows.next()? {
                        let space: String = row.get(1)?;
                        let seq: i64 = row.get(2)?;
                        let mut v: Value = serde_json::from_str(&row.get::<_, String>(3)?)
                            .map_err(|_| unavailable())?;
                        messages::attribute(&*app.db()?, &mut v)?;
                        let body: Option<String> = if v["has_body"] == true {
                            Some(app.workers.run(&space, |log| {
                                Ok(log
                                    .prepare_cached(
                                        "SELECT body_id FROM event_bodies WHERE event_seq=?",
                                    )?
                                    .query_row([seq], |r| r.get(0))?)
                            })?)
                        } else {
                            None
                        };
                        tx.execute(
                            "UPDATE inbox SET envelope=?,body_id=? WHERE ordinal=?",
                            params![v.to_string(), body, row.get::<_, i64>(0)?],
                        )?;
                    }
                }
                tx.commit()?;
                Ok(())
            })?;
        }
        app.db()?
            .execute("DELETE FROM legacy_actors WHERE actor=?", [actor])?;
    }
    Ok(())
}

// Read only explicit deliveries and the actor's own subscription intervals.
// The following control ends the interval even if it only changes the policy.
// UNION deduplicates posts addressed both directly and through the channel.
const ROUTE: &str = "
WITH membership AS (
    SELECT channel_id, seq, catch_up_ms, lead(seq,1,?3+1) OVER (
        PARTITION BY channel_id ORDER BY seq
    ) AS stop, type
    FROM events
    WHERE actor_id=?1 AND type IN ('subscription.joined','subscription.left')
), interests AS (
    SELECT resource_id,seq,lead(seq,1,?3+1) OVER (
        PARTITION BY resource_id ORDER BY seq
    ) AS stop,type
    FROM events
    WHERE actor_id=?1 AND type IN ('resource.track','resource.untrack')
), eligible(seq) AS (
    SELECT event_seq FROM event_recipients
    WHERE actor_id=?1 AND event_seq>?2 AND event_seq<=?3
    UNION
    SELECT m.seq FROM membership s CROSS JOIN events m
    WHERE s.type='subscription.joined' AND s.stop>?2 AND s.seq<?3
        AND m.type='message' AND m.channel_id=s.channel_id
        AND m.seq>max(?2,s.seq) AND m.seq<min(?3+1,s.stop)
        AND m.actor_id!=?1 AND (s.catch_up_ms IS NULL OR m.created_ms>=?4-s.catch_up_ms)
    UNION
    SELECT t.seq FROM interests i CROSS JOIN event_targets t JOIN events e ON e.seq=t.seq
    WHERE ?5 AND i.type='resource.track' AND i.stop>?2 AND i.seq<?3
        AND t.seq>max(?2,i.seq) AND t.seq<min(?3+1,i.stop)
        AND e.actor_id!=?1 AND e.created_ms>=?4-604800000
        AND (t.resource=i.resource_id OR (substr(i.resource_id,1,1)='/' AND nuum_match(i.resource_id,t.path)))
)
SELECT seq, id,channel_id,resource_id FROM eligible JOIN events USING(seq) ORDER BY seq LIMIT 128";

pub(crate) fn route(
    app: &App,
    db: &mut Connection,
    who: &str,
    space: &str,
    req: &Call,
) -> Result<()> {
    let policy = req.access(&*app.db()?, Some(who))?;
    if !policy.spaces.allows(space) {
        return Ok(());
    }
    // A finite channel set must never advance another set's checkpoint.
    // Old deliveries are deduplicated by (space,source_seq) on replay.
    let key = match &policy.channels {
        policy::Selector::Ids(ids) => format!("{}:{}", space, hex(&hash(&json!(ids).to_string()))),
        _ => space.to_owned(),
    };
    let resources = policy.actions.allows("resource.read");
    let key = if resources {
        key
    } else {
        format!("{key}:no-tree")
    };
    let mut after = db
        .prepare_cached("SELECT seq FROM checkpoints WHERE space=?")?
        .query_row([&key], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(0);
    let mut high = None;
    let at = now();
    loop {
        if !can_route(app, req, who, space, &policy)? {
            return Ok(());
        }
        let mut posts = Vec::new();
        let end = app.workers.run(space, |log| {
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
            // space. Release the space before writing the inbox.
            let mut end = last.min(after.saturating_add(4096));
            let mut q = log.prepare_cached(ROUTE)?;
            let mut rows = q.query(params![who, after, end, at, resources])?;
            let mut scanned = 0;
            while let Some(row) = rows.next()? {
                let seq = row.get(0)?;
                let channel: Option<String> = row.get(2)?;
                if (resources || matches!(row.get_ref(3)?, rusqlite::types::ValueRef::Null))
                    && channel.as_ref().is_none_or(|ch| policy.channels.allows(ch))
                {
                    posts.push(message(log, space, seq, &row.get::<_, String>(1)?)?);
                }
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
        if req.auth.parent.is_some() && !can_route(app, req, who, space, &policy)? {
            return Ok(());
        }
        if !posts.is_empty() {
            let reg = app.db()?;
            for post in &mut posts {
                messages::attribute(&reg, &mut post.value)?
            }
        }
        let tx = db.transaction()?;
        for post in posts {
            append(&tx, &post, None, None)?;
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

fn can_route(
    app: &App,
    req: &Call,
    who: &str,
    space: &str,
    access: &policy::Policy,
) -> Result<bool> {
    let reg = app.db()?;
    if req.auth.parent.is_some() {
        auth::user(&reg, req)?;
        let current = req.access(&reg, Some(who))?;
        if !current.spaces.allows(space) || current.channels != access.channels {
            return Ok(false);
        }
    }
    Ok(reg
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_nuums JOIN leases USING(agent_id)
            WHERE agent_id=? AND nuum_id=? AND expires>? AND credential IS ?)",
        )?
        .query_row(params![who, space, now(), req.auth.fingerprint], |r| {
            r.get(0)
        })?)
}
