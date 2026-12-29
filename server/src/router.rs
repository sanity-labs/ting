pub(crate) mod spool;
use super::*;
use api::Call;

pub fn duration(input: &str) -> Result<i64> {
    let err = || invalid("Expected a positive duration such as 30m, 2h or 7d");
    let (suffix, n) = input
        .chars()
        .next_back()
        .map(|c| (c, &input[..input.len() - c.len_utf8()]))
        .ok_or_else(err)?;
    let unit = match suffix {
        's' => 1000,
        'm' => 60000,
        'h' => 3600000,
        'd' => 86400000,
        _ => return Err(err()),
    };
    n.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(err)
}

fn actor<T>(
    app: &App,
    req: &Call,
    a: &str,
    job: impl FnOnce(&mut Connection) -> Result<T>,
) -> Result<T> {
    let result = app.routers.run(a, move |db| {
        auth::user(&*app.db()?, req)?;
        job(db)
    })?;
    auth::user(&*app.db()?, req)?;
    Ok(result)
}

const COLS: &str = "ordinal,envelope,batch_id,read_at_ms,routed_ms";
fn delivery(r: &rusqlite::Row) -> Result {
    let mut v: Value = serde_json::from_str(&r.get::<_, String>(1)?).map_err(|_| unavailable())?;
    v["ordinal"] = json!(r.get::<_, i64>(0)?);
    v["batch_id"] = json!(r.get::<_, Option<String>>(2)?);
    v["read_at_ms"] = json!(r.get::<_, Option<i64>>(3)?);
    v["routed_ms"] = json!(r.get::<_, i64>(4)?);
    Ok(v)
}
fn events(mut rows: rusqlite::Rows<'_>) -> Result<Vec<Value>> {
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        out.push(delivery(r)?)
    }
    Ok(out)
}

pub fn copy(app: &App, a: &str, space: &str, id: &str) -> Result<Option<messages::Event>> {
    if !app.routers.exists(a)? {
        return Ok(None);
    }
    app.routers.run(a, |db| {
        let mut q = db.prepare_cached(
            "SELECT envelope,body_id FROM feed WHERE space=? AND envelope->>'id'=?",
        )?;
        let mut rows = q.query(params![space, id])?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let value = serde_json::from_str(&row.get::<_, String>(0)?).map_err(|_| unavailable())?;
        Ok(Some(messages::Event {
            value,
            body_id: row.get(1)?,
        }))
    })
}

fn ordinal(s: &str) -> Result<i64> {
    s.parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("Expected a positive feed ordinal"))
}
pub fn show(app: &App, req: &Call, a: &str, key: &str) -> Result {
    let ord = ordinal(key)?;
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    let view = req.param("view");
    if !matches!(view, None | Some("subscriptions" | "reference")) {
        return Err(invalid("Unknown feed view"));
    }
    actor(app, req, a, |db| {
        let mut q = db.prepare_cached(&format!(
            "SELECT {COLS},space,body_id,subscription_ids FROM feed WHERE ordinal=?"
        ))?;
        let mut rows = q.query([ord])?;
        let row = rows.next()?.ok_or_else(missing)?;
        let mut v = delivery(row)?;
        if view == Some("reference") {
            return Ok(json!({"reference":v["reference"]}));
        }
        let space: String = row.get(5)?;
        let ids: String = row.get(7)?;
        let direct = v["to"]
            .as_array()
            .is_some_and(|to| to.iter().any(|id| id == a));
        let body: Option<String> = if view == Some("subscriptions") {
            v = json!({});
            None
        } else {
            messages::recipients(req, a, std::slice::from_mut(&mut v));
            v["body"] = Value::Null;
            row.get(6)?
        };
        v["direct"] = json!(direct);
        v["subscriptions"] = json!([]);
        if ids != "[]" || body.is_some() {
            app.workers.run(&space, |source| {
                if ids != "[]" {
                    v["subscriptions"] = tree::explanation(source, a, &space, &ids)?;
                }
                if body.is_some() {
                    v["body"] = messages::body(source, body)?;
                }
                Ok(())
            })?;
        }
        Ok(v)
    })
}
pub fn feed(app: &App, req: &Call, a: &str) -> Result {
    let space = req.param("space").map(str::to_owned);
    let live = {
        let db = app.db()?;
        if let Some(n) = &space {
            sessions::target(&db, n, false)?
        }
        if sessions::connected(&db, a)? {
            sessions::joined(&db, a)?
        } else {
            vec![]
        }
    };
    let unread = req.param("unread") == Some("true");
    let from = req.param("from");
    let thread = req.param("thread");
    let search = req.param("search");
    let since = req.param("since").map(duration).transpose()?;
    let limit = req.limit()?;
    let after = req.param("after").map(ordinal).transpose()?.unwrap_or(0);
    let mut before = req
        .param("before")
        .map(ordinal)
        .transpose()?
        .unwrap_or(i64::MAX);
    let filters = json!([a, space, from, thread, search, since, unread, after, before]);
    let tag = |n: i64| hex(&hash(&json!([filters, n]).to_string())[..12]);
    if let Some(cursor) = req.param("cursor") {
        let (n, sig) = cursor
            .split_once('.')
            .ok_or_else(|| invalid("Invalid cursor"))?;
        before = ordinal(n)?;
        if sig != tag(before) {
            return Err(invalid("Stale or mismatched feed cursor"));
        }
    }
    if live.is_empty() && !app.routers.exists(a)? {
        return Ok(json!({"items":[],"next":null}));
    }
    let mut rows = actor(app, req, a, move |db| {
        for n in live {
            if space.as_ref().is_none_or(|s| s == &n) {
                spool::route(app, db, a, &n, req, spool::Trigger::Connector)?
            }
        }
        let sql = format!(
            "SELECT {COLS} FROM feed WHERE ordinal>?1 AND ordinal<?2
            AND (?3 IS NULL OR space=?3) AND (NOT ?4 OR read_at_ms IS NULL)
            AND (?5 IS NULL OR envelope->>'sender'=?5)
            AND (?6 IS NULL OR envelope->>'thread_id'=?6)
            AND (?7 IS NULL OR instr(lower(envelope->>'summary'),lower(?7))>0)
            AND (?8 IS NULL OR envelope->>'created_ms'>=?8)
            ORDER BY ordinal DESC LIMIT ?9"
        );
        let mut q = db.prepare_cached(&sql)?;
        events(q.query(params![
            after,
            before,
            space,
            unread,
            from,
            thread,
            search,
            since.map(|ms| now() - ms),
            limit + 1
        ])?)
    })?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        let n = rows[limit - 1]["ordinal"]
            .as_i64()
            .ok_or_else(unavailable)?;
        Some(format!("{n}.{}", tag(n)))
    } else {
        None
    };
    messages::recipients(req, a, &mut rows);
    Ok(json!({"items":rows,"next":next}))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Mark {
    read: bool,
    #[serde(default)]
    ordinals: Vec<i64>,
    through: Option<i64>,
}
pub fn mark(app: &App, req: &Call, a: &str) -> Result {
    let Mark {
        read,
        ordinals,
        through,
    } = serde_json::from_value(req.body.clone()).map_err(|_| invalid("Invalid mark request"))?;
    if through.is_some() != ordinals.is_empty()
        || through.is_some_and(|n| !read || n <= 0)
        || ordinals.iter().any(|n| *n <= 0)
    {
        return Err(invalid("Specify ordinals or mark read --through N"));
    }
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    actor(app, req, a, move |db| {
        let tx = db.transaction()?;
        let count = if let Some(n) = through {
            tx.execute(
                "UPDATE feed SET read_at_ms=? WHERE ordinal<=? AND read_at_ms IS NULL",
                params![now(), n],
            )?
        } else {
            let mut count = 0;
            for n in ordinals {
                let sql = if read {
                    "UPDATE feed SET read_at_ms=coalesce(read_at_ms,?1) WHERE ordinal=?2"
                } else {
                    "UPDATE feed SET read_at_ms=?1,batch_id=NULL WHERE ordinal=?2"
                };
                if tx.execute(sql, params![read.then(now), n])? == 0 {
                    return Err(missing());
                }
                count += 1;
            }
            count
        };
        tx.commit()?;
        Ok(json!({"marked":count,"read":read}))
    })
}
pub fn ack(app: &App, req: &Call, a: &str, batch: &str) -> Result {
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    actor(app, req, a, |db| {
        let count = db.execute(
            "UPDATE feed SET read_at_ms=coalesce(read_at_ms,?) WHERE batch_id=?",
            params![now(), batch],
        )?;
        if count == 0 {
            return Err(missing());
        }
        Ok(json!({"batch_id":batch,"read":count}))
    })
}

fn batch(
    app: &App,
    req: &Call,
    uu: &str,
    a: &str,
    after: i64,
    offer: Option<String>,
) -> Result<Vec<Value>> {
    {
        let reg = app.db()?;
        sessions::target(&reg, uu, true)?;
        if !sessions::connected(&reg, a)? && !app.routers.exists(a)? {
            return Ok(vec![]);
        }
    }
    let mut rows = actor(app, req, a, move |db| {
        spool::route(app, db, a, uu, req, spool::Trigger::Connector)?;
        take_batch(db, uu, after, offer)
    })?;
    sessions::target(&*app.db()?, uu, true)?;
    messages::recipients(req, a, &mut rows);
    Ok(rows)
}
fn take_batch(
    db: &mut Connection,
    uu: &str,
    after: i64,
    offer: Option<String>,
) -> Result<Vec<Value>> {
    let tx = db.transaction()?;
    let first_sql = "SELECT batch_id FROM feed WHERE space=?1 AND read_at_ms IS NULL
            AND ordinal>?2 AND (?3 IS NULL OR offered_to IS NOT ?3) ORDER BY ordinal LIMIT 1";
    let first = tx
        .query_row(first_sql, params![uu, after, offer], |r| {
            r.get::<_, Option<String>>(0)
        })
        .optional()?;
    let Some(existing) = first else {
        return Ok(vec![]);
    };
    let bid = if let Some(b) = existing {
        b
    } else {
        let b = id("batch_", 24);
        let assign = "UPDATE feed SET batch_id=?1 WHERE ordinal IN
                (SELECT ordinal FROM feed WHERE space=?2 AND read_at_ms IS NULL AND ordinal>?3
                AND batch_id IS NULL AND (?4 IS NULL OR offered_to IS NOT ?4)
                ORDER BY ordinal LIMIT 4)";
        tx.execute(assign, params![b, uu, after, offer])?;
        b
    };
    let out = {
        let sql = format!(
            "SELECT {COLS} FROM feed WHERE space=? AND batch_id=?
                AND read_at_ms IS NULL ORDER BY ordinal"
        );
        let mut q = tx.prepare_cached(&sql)?;
        events(q.query(params![uu, bid])?)?
    };
    if let Some(tag) = offer {
        tx.execute(
            "UPDATE feed SET offered_to=? WHERE space=? AND batch_id=?",
            params![tag, uu, bid],
        )?;
    }
    tx.commit()?;
    Ok(out)
}
fn package(rows: Vec<Value>) -> Value {
    if rows.is_empty() {
        return Value::Null;
    }
    json!({"space":rows[0]["space"],"batch_id":rows[0]["batch_id"],"events":rows})
}
pub fn manual_poll(app: &App, req: &Call, a: &str) -> Result {
    let spaces = sessions::feed_spaces(app, req, a, None)?;
    if spaces.is_empty() {
        return Ok(Value::Null);
    }
    let mut rows = actor(app, req, a, |db| {
        for space in &spaces {
            spool::route(app, db, a, space, req, spool::Trigger::ManualPoll)?;
        }
        // Batches remain space-local so a scoped poll or connector can resume one.
        let first: Option<String> = db
            .query_row(
                "SELECT space FROM feed WHERE read_at_ms IS NULL
            AND space IN (SELECT value FROM json_each(?)) ORDER BY ordinal LIMIT 1",
                [json!(spaces).to_string()],
                |r| r.get(0),
            )
            .optional()?;
        match first {
            Some(space) => take_batch(db, &space, 0, None),
            None => Ok(vec![]),
        }
    })?;
    messages::recipients(req, a, &mut rows);
    Ok(package(rows))
}
pub fn poll(app: &App, req: &Call, a: &str) -> Result {
    // Round-robin across spaces. Each leave/rejoin changes epoch, even when
    // both operations complete between two long polls.
    let targets = {
        let db = app.db()?;
        let tid = auth::user(&db, req)?;
        sessions::lease(&db, a, &tid, req)?;
        let mut q = db.prepare_cached(
            "SELECT j.nuum_id,j.epoch,coalesce(o.seq,0),coalesce(v.revision,0) FROM joined_nuums j
            JOIN leases l USING(agent_id) LEFT JOIN offered o USING(agent_id,nuum_id,epoch)
            LEFT JOIN activity v USING(nuum_id)
            WHERE j.agent_id=? AND o.checked IS NOT coalesce(v.revision,0)
            ORDER BY j.nuum_id<=l.last_nuum,j.nuum_id",
        )?;
        let policy = req.access(&db, Some(a))?;
        let mut targets = q
            .query_map([a], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        targets.retain(|(space, ..)| policy.spaces.allows(space));
        targets
    };
    for (uu, epoch, after, revision) in targets {
        let tag = hex(&hash(&format!("{}:{}", req.lease, epoch)));
        let rows = match batch(app, req, &uu, a, after, Some(tag)) {
            Err(e) if e.0 == 409 => continue,
            other => other?,
        };
        // Mark an empty scan against the revision observed *before* the
        // scan. Concurrent arrivals therefore always trigger another check.
        // Marking an item unread can split a batch. Advance only to the
        // first ordinal and skip the rest by lease/join tag on the next scan.
        let seq = rows.first().and_then(|last| last["ordinal"].as_i64());
        let checked = seq.is_none().then_some(revision);
        let db = app.db()?;
        let tid = auth::user(&db, req)?;
        sessions::lease(&db, a, &tid, req)?;
        let changed = db.execute(
            "INSERT OR REPLACE INTO offered SELECT agent_id,nuum_id,epoch,?,? FROM joined_nuums
            WHERE agent_id=? AND nuum_id=? AND epoch=?",
            params![seq.unwrap_or(after), checked, a, uu, epoch],
        )?;
        if changed == 0 || rows.is_empty() {
            continue;
        }
        db.execute(
            "UPDATE leases SET last_nuum=? WHERE agent_id=?",
            params![uu, a],
        )?;
        return Ok(package(rows));
    }
    Ok(Value::Null)
}
