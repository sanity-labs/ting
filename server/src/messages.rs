use super::*;
use api::Call;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendInput {
    to: Option<Vec<String>>,
    channel: Option<String>,
    reply_to: Option<String>,
    tldr: String,
    body: Option<String>,
}

fn reserve(app: &App, req: &Call, uu: &str, a: &str, input: &SendInput) -> Result<String> {
    check_text(&req.key, 160, "Idempotency-Key")?;
    // Keep the existing request digest for DMs created before channels.
    let canonical = if let Some(ch) = &input.channel {
        json!([input.to, input.reply_to, input.tldr, input.body, ch])
    } else {
        json!([input.to, input.reply_to, input.tldr, input.body])
    };
    let digest = hash(&canonical.to_string());
    let db = app.db()?;
    auth::user(&db, &req.token)?;
    sessions::target(&db, uu, false)?;
    let existing = db
        .query_row(
            "SELECT id,digest FROM reservations WHERE nuum_id=? AND sender=? AND request_key=?",
            params![uu, a, req.key],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?;
    if let Some((mid, d)) = existing {
        if d != digest {
            return Err(conflict("Request key reused with different content"));
        }
        return Ok(mid);
    }
    sessions::target(&db, uu, true)?;
    loop {
        let mid = id("msg-", 12);
        if db.execute(
            "INSERT OR IGNORE INTO reservations VALUES(?,?,?,?,?)",
            params![mid, uu, a, req.key, digest.as_slice()],
        )? == 1
        {
            return Ok(mid);
        }
    }
}

fn direct_targets(db: &Connection, mid: &str) -> Result<Vec<String>> {
    strings(
        db,
        "SELECT agent_id FROM recipients WHERE message_id=? AND direct=1 ORDER BY agent_id",
        [mid],
    )
}
fn reference(uu: &str, mid: &str) -> String {
    format!("{uu}.{mid}")
}
fn parent(uu: &str, s: &str) -> Result<String> {
    let (nuum, msg) = s
        .split_once('.')
        .ok_or_else(|| invalid("Expected a qualified reference"))?;
    if nuum != uu || !valid(msg, "msg-", 12) {
        return Err(invalid("Invalid reply reference for this space"));
    }
    Ok(msg.into())
}
struct Address {
    thread: String,
    channel: Option<String>,
    direct: BTreeSet<String>,
}

// Only original participants may read or reply. A new channel join never
// grants access to old messages, even when it receives a later reply.
fn participant(
    db: &Connection,
    mid: &str,
    actor: &str,
) -> Result<(String, String, Option<String>)> {
    // The immediate parent decides who may reply. Only the root decides
    // the channel, even if the replier never received the root message.
    let sql = "SELECT m.sender,m.thread_id,root.channel_id
        FROM messages m JOIN messages root ON root.id=m.thread_id
        WHERE m.id=?1 AND (m.sender=?2 OR EXISTS(
            SELECT 1 FROM recipients WHERE message_id=?1 AND agent_id=?2))";
    Ok(db.query_row(sql, params![mid, actor], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?)
}

fn reply_address(db: &Connection, mid: &str, actor: &str) -> Result<Address> {
    let (sender, thread, channel) = participant(db, mid, actor)?;
    let mut direct: BTreeSet<_> = direct_targets(db, mid)?.into_iter().collect();
    direct.insert(sender);
    direct.remove(actor);
    Ok(Address {
        thread,
        channel,
        direct,
    })
}

// Keep channel distribution separate from direct delivery. Future interest
// matching belongs here and cannot suppress a directly addressed actor.
fn channel_audience(db: &Connection, space: &str, ch: &str) -> Result<Vec<String>> {
    if catalog::owner(db, ch, true)? != space {
        return Err(invalid("Channel belongs to another space"));
    }
    strings(
        db,
        "SELECT agent_id FROM channel_joins WHERE channel_id=?",
        [ch],
    )
}

fn recipients(
    reg: &Connection,
    space: &str,
    sender: &str,
    address: &Address,
) -> Result<BTreeSet<String>> {
    sessions::target(reg, space, true)?;
    if !sessions::active(reg, space, sender)? {
        return Err(invalid("Sender is not an active space member"));
    }
    let mut targets = BTreeSet::new();
    if let Some(ch) = &address.channel {
        targets.extend(channel_audience(reg, space, ch)?);
        targets.remove(sender);
    }
    for actor in &address.direct {
        if !targets.contains(actor) && !sessions::active(reg, space, actor)? {
            return Err(invalid(format!("{actor} is not an active space member")));
        }
        targets.insert(actor.clone());
    }
    Ok(targets)
}

pub fn send(app: &App, req: &Call, uu: &str, a: &str, channel: Option<&str>) -> Result {
    let mut input: SendInput = serde_json::from_value(req.body.clone())
        .map_err(|_| invalid("Expected to, channel or reply_to, a TLDR and optional body"))?;
    if let Some(ch) = channel {
        if input.channel.as_deref().is_some_and(|c| c != ch) {
            return Err(invalid("Channel does not match route"));
        }
        input.channel = Some(ch.to_owned());
    }
    check_text(&input.tldr, 1024, "TLDR")?;
    if let Some(to) = input.to.as_mut() {
        to.sort();
        to.dedup();
        if to.is_empty() || to.iter().any(|v| v == a || !valid(v, "iam-", 5)) {
            return Err(invalid("Invalid, empty or self recipient"));
        }
    }
    let parent = match (
        &input.reply_to,
        input.channel.is_some() || input.to.is_some(),
    ) {
        (Some(p), false) if req.body.get("to").is_none() && req.body.get("channel").is_none() => {
            Some(parent(uu, p)?)
        }
        (None, true) if req.body.get("reply_to").is_none() => None,
        _ => return Err(invalid("Choose to and/or channel, or reply_to by itself")),
    };
    let mid = reserve(app, req, uu, a, &input)?;
    let (state, token, n, a) = (app.clone(), req.token.clone(), uu.to_owned(), a.to_owned());
    app.workers.run(uu, move |db| {
        let tx = db.transaction()?;
        let lookup = "SELECT thread_id,channel_id FROM messages WHERE id=?";
        let existing = tx
            .query_row(lookup, [&mid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .optional()?;
        let response = |thread: &str, ch: &Option<String>| {
            json!({
                "id":mid,"reference":reference(&n,&mid),"thread_id":thread,
                "reply_to":input.reply_to,"channel":ch
            })
        };
        if let Some((thread, ch)) = existing {
            auth::user(&*state.db()?, &token)?;
            return Ok(response(&thread, &ch));
        }
        let address = match &parent {
            Some(p) => reply_address(&tx, p, &a)?,
            None => Address {
                thread: mid.clone(),
                channel: input.channel,
                direct: input.to.unwrap_or_default().into_iter().collect(),
            },
        };
        let to = {
            let reg = state.db()?;
            auth::user(&reg, &token)?;
            recipients(&reg, &n, &a, &address)?
        };
        let kind = if address.channel.is_some() {
            "channel"
        } else {
            "dm"
        };
        let ts = now();
        tx.execute(
            "INSERT INTO messages VALUES(?,?,?,?,?,?,?,?,?)",
            params![
                mid,
                a,
                ts,
                address.thread,
                parent,
                input.tldr,
                input.body,
                input.body.is_some(),
                address.channel
            ],
        )?;
        for agent in to {
            tx.execute(
                "INSERT INTO recipients VALUES(?,?,?)",
                params![mid, agent, address.direct.contains(&agent)],
            )?;
            let append = "INSERT INTO inbox_events(agent_id,seq,kind,source_ref,created_ms,summary)
                SELECT ?1,coalesce(max(seq),0)+1,?5,?2,?3,?4 FROM inbox_events WHERE agent_id=?1";
            tx.execute(
                append,
                params![agent, reference(&n, &mid), ts, input.tldr, kind],
            )?;
        }
        tx.commit()?;
        // The revision is transient. After a restart the first poll always
        // rescans the durable inbox, even if the process died here.
        state.db()?.execute(
            "INSERT INTO activity VALUES(?,1)
            ON CONFLICT(nuum_id) DO UPDATE SET revision=revision+1",
            [&n],
        )?;
        state.wake();
        Ok(response(&address.thread, &address.channel))
    })
}

// Recheck authorization on the worker, after the bounded queue, and again
// before returning data to a potentially revoked caller.
fn local<T: Send + 'static>(
    app: &App,
    req: &Call,
    uu: &str,
    live: bool,
    work: impl FnOnce(&mut Connection, &str) -> Result<T> + Send + 'static,
) -> Result<T> {
    {
        let db = app.db()?;
        sessions::target(&db, uu, live)?;
    }
    let (s, token, n) = (app.clone(), req.token.clone(), uu.to_owned());
    let data = app.workers.run(uu, move |db| {
        {
            let reg = s.db()?;
            auth::user(&reg, &token)?;
            sessions::target(&reg, &n, live)?;
        }
        work(db, &n)
    })?;
    let reg = app.db()?;
    auth::user(&reg, &req.token)?;
    sessions::target(&reg, uu, live)?;
    Ok(data)
}

fn envelope(db: &Connection, uu: &str, mid: &str) -> Result {
    let to = direct_targets(db, mid)?;
    let sql = "SELECT sender,created_ms,thread_id,parent,tldr,has_body,channel_id FROM messages WHERE id=?";
    Ok(db.query_row(sql, [mid], |r| {
        let parent: Option<String> = r.get(3)?;
        Ok(json!({
            "id":mid,"space":uu,"reference":reference(uu,mid),"to":to,
            "sender":r.get::<_,String>(0)?,"created_ms":r.get::<_,i64>(1)?,
            "thread_id":r.get::<_,String>(2)?,"reply_to":parent.map(|p|reference(uu,&p)),
            "tldr":r.get::<_,String>(4)?,"has_body":r.get::<_,bool>(5)?,
            "channel":r.get::<_,Option<String>>(6)?
        }))
    })?)
}
fn names(app: &App, rows: &mut [Value]) -> Result<()> {
    let db = app.db()?;
    let mut stmt = db.prepare_cached("SELECT display_name FROM agents WHERE agent_id=?")?;
    for v in rows {
        if let Some(sender) = v["sender"].as_str() {
            let name: String = stmt.query_row([sender], |r| r.get(0))?;
            v["sender_name"] = json!(name);
        }
    }
    Ok(())
}
pub fn read(app: &App, req: &Call, uu: &str, a: &str, mid: &str) -> Result {
    let (mid, a) = (mid.to_owned(), a.to_owned());
    let mut msg = local(app, req, uu, false, move |db, n| {
        participant(db, &mid, &a)?;
        let mut msg = envelope(db, n, &mid)?;
        msg["body"] = json!(
            db.query_row("SELECT body FROM messages WHERE id=?", [mid], |r| r
                .get::<_, Option<String>>(0))?
        );
        Ok(msg)
    })?;
    names(app, std::slice::from_mut(&mut msg))?;
    Ok(msg)
}

fn events(db: &Connection, uu: &str, mut rs: rusqlite::Rows<'_>) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    while let Some(r) = rs.next()? {
        let kind: String = r.get(1)?;
        let source: String = r.get(2)?;
        let mut event = if matches!(kind.as_str(), "dm" | "channel") {
            envelope(db, uu, &parent(uu, &source)?)?
        } else {
            json!({"space":uu,"reference":source})
        };
        event["kind"] = json!(kind);
        event["seq"] = json!(r.get::<_, i64>(0)?);
        event["created_ms"] = json!(r.get::<_, i64>(3)?);
        event["summary"] = json!(r.get::<_, String>(4)?);
        event["batch_id"] = json!(r.get::<_, Option<String>>(5)?);
        event["read_at_ms"] = json!(r.get::<_, Option<i64>>(6)?);
        out.push(event)
    }
    Ok(out)
}
// Inbox pages use a keyset, so inserts or acknowledgements between calls
// cannot move a previously returned event into the next page.
type Position = (i64, String, i64);
fn position(event: &Value) -> Position {
    (
        event["created_ms"].as_i64().unwrap_or_default(),
        event["space"].as_str().unwrap_or_default().to_owned(),
        event["seq"].as_i64().unwrap_or_default(),
    )
}

pub fn inbox(app: &App, req: &Call, a: &str, one: Option<&str>, channel: Option<&str>) -> Result {
    let nuums = if let Some(uu) = one {
        vec![uu.to_string()]
    } else {
        let reg = app.db()?;
        sessions::joined(&reg, a)?
    };
    let merged = one.is_none();
    let unread = req.param("unread") == Some("true");
    let limit = req.limit()?;
    let tag =
        |raw: &str| hex(&hash(&json!([a, nuums, merged, channel, unread, raw]).to_string())[..12]);
    let (time, nuum, seq): Position = match req.param("cursor") {
        None => (i64::MAX, String::new(), i64::MAX),
        Some(cursor) => {
            let err = || invalid("Stale or mismatched inbox cursor");
            let (raw, signature) = cursor.rsplit_once('.').ok_or_else(err)?;
            if tag(raw) != signature {
                return Err(err());
            }
            let (ms, tail) = raw.split_once('.').ok_or_else(err)?;
            let (id, seq) = tail.split_once('.').ok_or_else(err)?;
            (
                ms.parse().map_err(|_| err())?,
                id.into(),
                seq.parse().map_err(|_| err())?,
            )
        }
    };
    let mut rows = vec![];
    for uu in &nuums {
        let actor = a.to_owned();
        let cursor_nuum = nuum.clone();
        let channel = channel.map(str::to_owned);
        rows.extend(local(app, req, uu, false, move |db, n| {
            let columns = "SELECT seq,kind,source_ref,created_ms,summary,batch_id,read_at_ms
                FROM inbox_events WHERE agent_id=?1 AND (NOT ?2 OR read_at_ms IS NULL)";
            if let Some(ch)=channel {
                // Filter before pagination, and only among deliveries for this actor.
                let sql=format!("{columns} AND seq<?3 AND kind='channel'
                    AND EXISTS(SELECT 1 FROM messages WHERE id=substr(source_ref,instr(source_ref,'.')+1) AND channel_id=?4)
                    ORDER BY seq DESC LIMIT ?5");
                let mut q=db.prepare_cached(&sql)?;
                events(db,n,q.query(params![actor,unread,seq,ch,limit+1])?)
            }else if merged {
                let sql = format!(
                    "{columns} AND (created_ms,?3,seq)<(?4,?5,?6)
                                  ORDER BY created_ms DESC,seq DESC LIMIT ?7"
                );
                let mut q = db.prepare_cached(&sql)?;
                events(
                    db,
                    n,
                    q.query(params![actor, unread, n, time, cursor_nuum, seq, limit + 1])?,
                )
            } else {
                let sql = format!("{columns} AND seq<?3 ORDER BY seq DESC LIMIT ?4");
                let mut q = db.prepare_cached(&sql)?;
                events(db, n, q.query(params![actor, unread, seq, limit + 1])?)
            }
        })?);
        if merged {
            rows.sort_by_cached_key(|r| std::cmp::Reverse(position(r)));
            rows.truncate(limit + 1);
        }
    }
    let next = if rows.len() > limit {
        rows.truncate(limit);
        let (ms, n, seq) = position(&rows[limit - 1]);
        let raw = format!("{ms}.{n}.{seq}");
        Some(format!("{raw}.{}", tag(&raw)))
    } else {
        None
    };
    names(app, &mut rows)?;
    Ok(json!({"items":rows,"next":next}))
}

fn batch(app: &App, req: &Call, uu: &str, a: &str, after: i64) -> Result<Vec<Value>> {
    let agent = a.to_owned();
    let mut rows = local(app, req, uu, true, move |db, n| {
        let tx = db.transaction()?;
        let sql = "SELECT batch_id FROM inbox_events
                 WHERE agent_id=? AND read_at_ms IS NULL AND seq>? ORDER BY seq LIMIT 1";
        let first = tx
            .query_row(sql, params![agent, after], |r| {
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
            tx.execute(
                "UPDATE inbox_events SET batch_id=?1 WHERE agent_id=?2 AND seq IN
                (SELECT seq FROM inbox_events WHERE agent_id=?2 AND read_at_ms IS NULL AND seq>?3
                 AND batch_id IS NULL ORDER BY seq LIMIT 4)",
                params![b, agent, after],
            )?;
            b
        };
        let events = {
            let mut q=tx.prepare_cached("SELECT seq,kind,source_ref,created_ms,summary,batch_id,read_at_ms
                FROM inbox_events WHERE agent_id=? AND batch_id=? AND read_at_ms IS NULL ORDER BY seq")?;
            events(&tx, n, q.query(params![agent, bid])?)?
        };
        tx.commit()?;
        Ok(events)
    })?;
    names(app, &mut rows)?;
    Ok(rows)
}
fn package(rows: Vec<Value>) -> Value {
    if rows.is_empty() {
        return Value::Null;
    }
    json!({"space":rows[0]["space"],"batch_id":rows[0]["batch_id"],"events":rows})
}
pub fn pull(app: &App, req: &Call, a: &str, uu: &str) -> Result {
    Ok(package(batch(app, req, uu, a, 0)?))
}
pub fn ack(app: &App, req: &Call, a: &str, uu: &str, batch: &str) -> Result {
    let (a, b) = (a.to_owned(), batch.to_owned());
    local(app, req, uu, true, move |db, _| {
        let sql = "UPDATE inbox_events SET read_at_ms=coalesce(read_at_ms,?)
                 WHERE agent_id=? AND batch_id=?";
        let count = db.execute(sql, params![now(), a, b])?;
        if count == 0 {
            return Err(missing());
        }
        Ok(json!({"batch_id":b,"read":count}))
    })
}

pub fn poll(app: &App, req: &Call, a: &str) -> Result {
    // Round-robin across spaces. Each leave/rejoin changes epoch, even when
    // both operations complete between two long polls.
    let targets = {
        let db = app.db()?;
        let tid = auth::user(&db, &req.token)?;
        sessions::lease(&db, a, &tid, req)?;
        let mut q = db.prepare(
            "SELECT j.nuum_id,j.epoch,coalesce(o.seq,0),coalesce(v.revision,0) FROM joined_nuums j
            JOIN leases l USING(agent_id) LEFT JOIN offered o USING(agent_id,nuum_id,epoch)
            LEFT JOIN activity v USING(nuum_id)
            WHERE j.agent_id=? AND o.checked IS NOT coalesce(v.revision,0)
            ORDER BY j.nuum_id<=l.last_nuum,j.nuum_id",
        )?;
        q.query_map([a], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (uu, epoch, after, revision) in targets {
        let rows = match batch(app, req, &uu, a, after) {
            Err(e) if e.0 == 409 => continue,
            other => other?,
        };
        // Mark an empty scan against the revision observed *before* the
        // scan. Concurrent arrivals therefore always trigger another check.
        let seq = rows.last().and_then(|last| last["seq"].as_i64());
        let checked = seq.is_none().then_some(revision);
        let db = app.db()?;
        let tid = auth::user(&db, &req.token)?;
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
