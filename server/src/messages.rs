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
        "SELECT actor_id FROM event_recipients WHERE event_seq=(SELECT seq FROM events WHERE id=?) AND direct=1 ORDER BY actor_id",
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
    let sql = "SELECT m.actor_id,m.thread_id,root.channel_id
        FROM events m JOIN events root ON root.id=m.thread_id
        WHERE m.id=?1 AND m.type='message' AND (m.actor_id=?2 OR EXISTS(
            SELECT 1 FROM event_recipients WHERE event_seq=m.seq AND actor_id=?2)
            OR (SELECT type FROM events WHERE actor_id=?2 AND channel_id=m.channel_id AND seq<m.seq
                AND type IN ('subscription.joined','subscription.left') ORDER BY seq DESC LIMIT 1)='subscription.joined')";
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

fn validate(reg: &Connection, space: &str, sender: &str, address: &Address) -> Result<()> {
    sessions::target(reg, space, true)?;
    let joined: bool = reg.query_row(
        "SELECT EXISTS(SELECT 1 FROM joined_nuums WHERE agent_id=? AND nuum_id=?)",
        params![sender, space],
        |r| r.get(0),
    )?;
    if !joined && !sessions::active(reg, space, sender)? {
        return Err(invalid("Join the space before sending"));
    }
    if let Some(ch) = &address.channel
        && catalog::owner(reg, ch, true)? != space
    {
        return Err(invalid("Channel belongs to another space"));
    }
    for actor in &address.direct {
        let subscribed: bool = reg.query_row(
            "SELECT EXISTS(SELECT 1 FROM channel_joins WHERE channel_id=? AND agent_id=?)",
            params![address.channel, actor],
            |r| r.get(0),
        )?;
        if !subscribed && !sessions::active(reg, space, actor)? {
            return Err(invalid(format!("{actor} is not an active space member")));
        }
    }
    Ok(())
}

// A retry after a crash between the space and registry commits can repair
// the roster. Always use the original event time, never the retry time.
fn published(state: &App, space: &str, sender: &str, ts: i64) -> Result<()> {
    let db = state.db()?;
    db.execute(
        "INSERT INTO participation(nuum_id,agent_id,last_activity_ms) VALUES(?,?,?)
         ON CONFLICT(nuum_id,agent_id) DO UPDATE SET last_activity_ms=excluded.last_activity_ms
         WHERE last_activity_ms < excluded.last_activity_ms",
        params![space, sender, ts],
    )?;
    db.execute(
        "INSERT INTO activity VALUES(?,1)
         ON CONFLICT(nuum_id) DO UPDATE SET revision=revision+1",
        [space],
    )?;
    state.wake();
    Ok(())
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
        router::flush(&state, db, &n)?;
        let tx = db.transaction()?;
        let lookup = "SELECT thread_id,channel_id,created_ms FROM events WHERE id=?";
        let existing = tx
            .query_row(lookup, [&mid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .optional()?;
        let response = |thread: &str, ch: &Option<String>| {
            json!({
                "id":mid,"reference":reference(&n,&mid),"thread_id":thread,
                "reply_to":input.reply_to,"channel":ch
            })
        };
        if let Some((thread, ch, ts)) = existing {
            auth::user(&*state.db()?, &token)?;
            published(&state, &n, &a, ts)?;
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
        {
            let reg = state.db()?;
            auth::user(&reg, &token)?;
            validate(&reg, &n, &a, &address)?;
        }
        let ts = now();
        let insert =
            "INSERT INTO events(id,type,actor_id,created_ms,thread_id,reply_to,tldr,channel_id)
            VALUES(?,'message',?,?,?,?,?,?)";
        tx.execute(
            insert,
            params![
                mid,
                a,
                ts,
                address.thread,
                parent,
                input.tldr,
                address.channel
            ],
        )?;
        let seq = tx.last_insert_rowid();
        if let Some(body) = input.body {
            tx.execute("INSERT INTO event_bodies VALUES(?,?)", params![seq, body])?;
        }
        for actor in &address.direct {
            tx.execute(
                "INSERT INTO event_recipients(event_seq,actor_id) VALUES(?,?)",
                params![seq, actor],
            )?;
        }
        tx.commit()?;
        published(&state, &n, &a, ts)?;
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

pub fn envelope(db: &Connection, uu: &str, mid: &str) -> Result {
    let to = direct_targets(db, mid)?;
    let sql = "SELECT actor_id,created_ms,thread_id,reply_to,tldr,EXISTS(SELECT 1 FROM event_bodies WHERE event_seq=seq),channel_id FROM events WHERE id=?";
    Ok(db.query_row(sql, [mid], |r| {
        let parent: Option<String> = r.get(3)?;
        Ok(json!({
            "id":mid,"type":"message","space":uu,"reference":reference(uu,mid),"to":to,
            "sender":r.get::<_,String>(0)?,"created_ms":r.get::<_,i64>(1)?,
            "thread_id":r.get::<_,String>(2)?,"reply_to":parent.map(|p|reference(uu,&p)),
            "tldr":r.get::<_,String>(4)?,"has_body":r.get::<_,bool>(5)?,
            "channel":r.get::<_,Option<String>>(6)?
        }))
    })?)
}
pub fn names(app: &App, rows: &mut [Value]) -> Result<()> {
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
            db.query_row(
                "SELECT body FROM event_bodies WHERE event_seq=(SELECT seq FROM events WHERE id=?)",
                [mid],
                |r| r.get::<_, String>(0)
            )
            .optional()?
        );
        Ok(msg)
    })?;
    names(app, std::slice::from_mut(&mut msg))?;
    Ok(msg)
}
