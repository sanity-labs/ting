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

enum Entry {
    Joined(String, Option<i64>),
    Left(String),
    Post {
        seq: i64,
        id: String,
        channel: Option<String>,
        created: i64,
        direct: bool,
    },
}
struct Page {
    end: i64,
    high: i64,
    entries: Vec<Entry>,
}

// Bound each read of the space log. Unrelated direct messages never cross
// into the actor worker. The high water mark fixes a finite scan on busy spaces.
fn page(db: &Connection, actor: &str, after: i64, high: Option<i64>) -> Result<Page> {
    let high = match high {
        Some(h) => h,
        None => db.query_row("SELECT coalesce(max(seq),0) FROM events", [], |r| r.get(0))?,
    };
    let mut q = db.prepare_cached(
        "SELECT seq,id,type,actor_id,channel_id,catch_up_ms,created_ms,
        EXISTS(SELECT 1 FROM event_recipients WHERE event_seq=e.seq AND actor_id=?1)
        FROM events e WHERE seq>?2 AND seq<=?3 ORDER BY seq LIMIT 128",
    )?;
    let mut rows = q.query(params![actor, after, high])?;
    let mut entries = Vec::new();
    let mut end = after;
    while let Some(r) = rows.next()? {
        end = r.get(0)?;
        let own = r.get::<_, String>(3)? == actor;
        match r.get::<_, String>(2)?.as_str() {
            "subscription.joined" if own => entries.push(Entry::Joined(r.get(4)?, r.get(5)?)),
            "subscription.left" if own => entries.push(Entry::Left(r.get(4)?)),
            "message" if !own => {
                let direct: bool = r.get(7)?;
                let channel: Option<String> = r.get(4)?;
                if direct || channel.is_some() {
                    entries.push(Entry::Post {
                        seq: end,
                        id: r.get(1)?,
                        channel,
                        created: r.get(6)?,
                        direct,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(Page { end, high, entries })
}

pub(super) fn route(app: &App, db: &mut Connection, who: &str, space: &str) -> Result<()> {
    let mut after = db
        .query_row("SELECT seq FROM checkpoints WHERE space=?", [space], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
        .unwrap_or(0);
    let mut high = None;
    let at = now();
    loop {
        let live: bool = app.db()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM joined_nuums JOIN leases USING(agent_id)
            WHERE agent_id=? AND nuum_id=? AND expires>?)",
            params![who, space, now()],
            |r| r.get(0),
        )?;
        if !live {
            return Ok(());
        }
        let (n, a, state) = (space.to_owned(), who.to_owned(), app.clone());
        let p = app.workers.run(space, move |db| {
            flush(&state, db, &n)?;
            page(db, &a, after, high)
        })?;
        if p.end == after {
            return Ok(());
        }
        let tx = db.transaction()?;
        let mut accepted = vec![];
        for entry in p.entries {
            match entry {
                Entry::Joined(ch, age) => {
                    tx.execute(
                        "INSERT OR REPLACE INTO subscriptions VALUES(?,?)",
                        params![ch, age],
                    )?;
                }
                Entry::Left(ch) => {
                    tx.execute("DELETE FROM subscriptions WHERE channel=?", [ch])?;
                }
                Entry::Post {
                    seq,
                    id,
                    channel,
                    created,
                    direct,
                } => {
                    if !direct {
                        let Some(age) = tx
                            .query_row(
                                "SELECT catch_up_ms FROM subscriptions WHERE channel=?",
                                [channel],
                                |r| r.get::<_, Option<i64>>(0),
                            )
                            .optional()?
                        else {
                            continue;
                        };
                        if age.is_some_and(|ms| created < at - ms) {
                            continue;
                        }
                    }
                    accepted.push((seq, id));
                }
            }
        }
        // Materialize only accepted envelopes. The log is immutable. No
        // runtime space job waits for a router, so this lock order is safe.
        if !accepted.is_empty() {
            let n = space.to_owned();
            let posts = app.workers.run(space, move |db| {
                accepted
                    .into_iter()
                    .map(|(seq, id)| message(db, &n, seq, &id))
                    .collect::<Result<Vec<_>>>()
            })?;
            for post in posts {
                append(&tx, &post, None, None)?;
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO checkpoints VALUES(?,?)",
            params![space, p.end],
        )?;
        tx.commit()?;
        after = p.end;
        if after >= p.high {
            return Ok(());
        }
        high = Some(p.high);
    }
}
