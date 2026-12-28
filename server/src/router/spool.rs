use super::*;

// The registry transaction records both the current subscription and its outbox
// entry. Only the space writer drains the outbox, before appending any message.
// A crash between commits can replay a control, so its id is stable.
pub fn flush(app: &App, db: &mut Connection, space: &str) -> Result<()> {
    let pending = {
        let reg = app.db()?;
        let mut q = reg.prepare_cached(
            "SELECT n,id,actor,channel,joined,catch_up_ms,created_ms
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
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let Some(last) = pending.last().map(|r| r.0) else {
        return Ok(());
    };
    let tx = db.transaction()?;
    for (_, id, actor, ch, joined, age, ts) in pending {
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
    }
    tx.commit()?;
    app.db()?.execute(
        "DELETE FROM pending_subscriptions WHERE space=? AND n<=?",
        params![space, last],
    )?;
    Ok(())
}

fn message(db: &Connection, space: &str, seq: i64, id: &str) -> Result {
    let mut v = messages::envelope(db, space, id)?;
    v["seq"] = json!(seq);
    v["summary"] = v["tldr"].clone();
    v["kind"] = json!(if v["channel"].is_null() {
        "dm"
    } else {
        "channel"
    });
    Ok(v)
}
fn append(db: &Connection, v: &Value, batch: Option<String>, read: Option<i64>) -> Result<()> {
    db.execute(
        "INSERT INTO inbox(space,source_seq,envelope,routed_ms,batch_id,read_at_ms)
            VALUES(?,?,?,?,?,?) ON CONFLICT(space,source_seq) DO NOTHING",
        params![
            v["space"].as_str(),
            v["seq"].as_i64(),
            v.to_string(),
            now(),
            batch,
            read
        ],
    )?;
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
                    let msg = message(db, &n, row.get(1)?, &row.get::<_, String>(2)?)?;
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
), eligible(seq) AS (
    SELECT event_seq FROM event_recipients
    WHERE actor_id=?1 AND event_seq>?2 AND event_seq<=?3
    UNION
    SELECT m.seq FROM membership s CROSS JOIN events m
    WHERE s.type='subscription.joined' AND s.stop>?2 AND s.seq<?3
        AND m.type='message' AND m.channel_id=s.channel_id
        AND m.seq>max(?2,s.seq) AND m.seq<min(?3+1,s.stop)
        AND m.actor_id!=?1 AND (s.catch_up_ms IS NULL OR m.created_ms>=?4-s.catch_up_ms)
)
SELECT seq, id FROM eligible JOIN events USING(seq) ORDER BY seq LIMIT 128";

pub(crate) fn route(app: &App, db: &mut Connection, who: &str, space: &str) -> Result<()> {
    let mut after = db
        .prepare_cached("SELECT seq FROM checkpoints WHERE space=?")?
        .query_row([space], |r| r.get::<_, i64>(0))
        .optional()?
        .unwrap_or(0);
    let mut high = None;
    let at = now();
    loop {
        let live: bool = app
            .db()?
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM joined_nuums JOIN leases USING(agent_id)
            WHERE agent_id=? AND nuum_id=? AND expires>?)",
            )?
            .query_row(params![who, space, now()], |r| r.get(0))?;
        if !live {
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
            let mut rows = q.query(params![who, after, end, at])?;
            while let Some(row) = rows.next()? {
                let seq = row.get(0)?;
                posts.push(message(log, space, seq, &row.get::<_, String>(1)?)?);
                if posts.len() == 128 {
                    end = seq;
                }
            }
            Ok(end)
        })?;
        if end == after {
            return Ok(());
        }
        let tx = db.transaction()?;
        for post in posts {
            append(&tx, &post, None, None)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            params![space, end],
        )?;
        tx.commit()?;
        after = end;
        if Some(end) == high {
            return Ok(());
        }
    }
}
