pub(crate) mod spool;
use super::*;
use api::Call;
pub use spool::{flush, upgrade};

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
fn events(mut rows: rusqlite::Rows<'_>) -> Result<Vec<Value>> {
    let mut out = vec![];
    while let Some(r) = rows.next()? {
        let mut v: Value =
            serde_json::from_str(&r.get::<_, String>(1)?).map_err(|_| unavailable())?;
        v["ordinal"] = json!(r.get::<_, i64>(0)?);
        v["batch_id"] = json!(r.get::<_, Option<String>>(2)?);
        v["read_at_ms"] = json!(r.get::<_, Option<i64>>(3)?);
        v["routed_ms"] = json!(r.get::<_, i64>(4)?);
        out.push(v)
    }
    Ok(out)
}

pub fn copy(app: &App, a: &str, space: &str, id: &str) -> Result<Option<messages::Event>> {
    if !app.routers.exists(a)? {
        return Ok(None);
    }
    app.routers.run(a, |db| {
        let mut q = db.prepare_cached(
            "SELECT envelope,body_id FROM inbox WHERE space=? AND envelope->>'id'=?",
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
        .ok_or_else(|| invalid("Expected a positive inbox ordinal"))
}
pub fn lookup(app: &App, req: &Call, a: &str, key: &str) -> Result {
    let ord = ordinal(key)?;
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    let mut row = actor(app, req, a, move |db| {
        let mut q = db.prepare(&format!("SELECT {COLS} FROM inbox WHERE ordinal=?"))?;
        events(q.query([ord])?)?.pop().ok_or_else(missing)
    })?;
    messages::recipients(app, req, a, std::slice::from_mut(&mut row))?;
    Ok(row)
}
pub fn inbox(app: &App, req: &Call, a: &str, one: Option<&str>, channel: Option<&str>) -> Result {
    let channel = channel.or(req.param("channel"));
    let mut space = one.or(req.param("space")).map(str::to_owned);
    let live = {
        let db = app.db()?;
        if let Some(ch) = channel {
            let owner = catalog::owner(&db, ch, false)?;
            if space.as_ref().is_some_and(|n| n != &owner) {
                return Err(invalid("Channel belongs to another space"));
            }
            space = Some(owner);
        }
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
    let filters = json!([
        a, space, channel, from, thread, search, since, unread, after, before
    ]);
    let tag = |n: i64| hex(&hash(&json!([filters, n]).to_string())[..12]);
    if let Some(cursor) = req.param("cursor") {
        let (n, sig) = cursor
            .split_once('.')
            .ok_or_else(|| invalid("Invalid cursor"))?;
        before = ordinal(n)?;
        if sig != tag(before) {
            return Err(invalid("Stale or mismatched inbox cursor"));
        }
    }
    if live.is_empty() && !app.routers.exists(a)? {
        return Ok(json!({"items":[],"next":null}));
    }
    let mut rows = actor(app, req, a, move |db| {
        for n in live {
            if space.as_ref().is_none_or(|s| s == &n) {
                spool::route(app, db, a, &n, req)?
            }
        }
        let sql = format!(
            "SELECT {COLS} FROM inbox WHERE ordinal>?1 AND ordinal<?2
            AND (?3 IS NULL OR space=?3) AND (NOT ?4 OR read_at_ms IS NULL)
            AND (?5 IS NULL OR envelope->>'channel'=?5)
            AND (?6 IS NULL OR envelope->>'sender'=?6)
            AND (?7 IS NULL OR envelope->>'thread_id'=?7)
            AND (?8 IS NULL OR instr(lower(envelope->>'summary'),lower(?8))>0)
            AND (?9 IS NULL OR envelope->>'created_ms'>=?9)
            ORDER BY ordinal DESC LIMIT ?10"
        );
        let mut q = db.prepare_cached(&sql)?;
        events(q.query(params![
            after,
            before,
            space,
            unread,
            channel,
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
    messages::recipients(app, req, a, &mut rows)?;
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
                "UPDATE inbox SET read_at_ms=? WHERE ordinal<=? AND read_at_ms IS NULL",
                params![now(), n],
            )?
        } else {
            let mut count = 0;
            for n in ordinals {
                let sql = if read {
                    "UPDATE inbox SET read_at_ms=coalesce(read_at_ms,?1) WHERE ordinal=?2"
                } else {
                    "UPDATE inbox SET read_at_ms=?1,batch_id=NULL WHERE ordinal=?2"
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
pub fn ack(app: &App, req: &Call, a: &str, uu: &str, batch: &str) -> Result {
    if !app.routers.exists(a)? {
        return Err(missing());
    }
    let (n, b) = (uu.to_owned(), batch.to_owned());
    actor(app, req, a, move |db| {
        let count = db.execute(
            "UPDATE inbox SET read_at_ms=coalesce(read_at_ms,?) WHERE space=? AND batch_id=?",
            params![now(), n, b],
        )?;
        if count == 0 {
            return Err(missing());
        }
        Ok(json!({"batch_id":b,"read":count}))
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
        spool::route(app, db, a, uu, req)?;
        let tx = db.transaction()?;
        let first_sql = "SELECT batch_id FROM inbox WHERE space=?1 AND read_at_ms IS NULL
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
            let assign = "UPDATE inbox SET batch_id=?1 WHERE ordinal IN
                (SELECT ordinal FROM inbox WHERE space=?2 AND read_at_ms IS NULL AND ordinal>?3
                AND batch_id IS NULL AND (?4 IS NULL OR offered_to IS NOT ?4)
                ORDER BY ordinal LIMIT 4)";
            tx.execute(assign, params![b, uu, after, offer])?;
            b
        };
        let out = {
            let sql = format!(
                "SELECT {COLS} FROM inbox WHERE space=? AND batch_id=?
                AND read_at_ms IS NULL ORDER BY ordinal"
            );
            let mut q = tx.prepare_cached(&sql)?;
            events(q.query(params![uu, bid])?)?
        };
        if let Some(tag) = offer {
            tx.execute(
                "UPDATE inbox SET offered_to=? WHERE space=? AND batch_id=?",
                params![tag, uu, bid],
            )?;
        }
        tx.commit()?;
        Ok(out)
    })?;
    sessions::target(&*app.db()?, uu, true)?;
    messages::recipients(app, req, a, &mut rows)?;
    Ok(rows)
}
fn package(rows: Vec<Value>) -> Value {
    if rows.is_empty() {
        return Value::Null;
    }
    json!({"space":rows[0]["space"],"batch_id":rows[0]["batch_id"],"events":rows})
}
pub fn pull(app: &App, req: &Call, a: &str, uu: &str) -> Result {
    Ok(package(batch(app, req, uu, a, 0, None)?))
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
