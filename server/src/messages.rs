use super::*;
use api::Call;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendInput {
    pub(crate) to: Option<Vec<String>>,
    pub(crate) channel: Option<String>,
    pub(crate) reply_to: Option<String>,
    pub(crate) tldr: String,
    pub(crate) body: Option<String>,
}

fn digest(input: &SendInput) -> [u8; 32] {
    // Keep the existing request digest for DMs created before channels.
    let canonical = if let Some(ch) = &input.channel {
        json!([input.to, input.reply_to, input.tldr, input.body, ch])
    } else {
        json!([input.to, input.reply_to, input.tldr, input.body])
    };
    hash(&canonical.to_string())
}

fn reserve(db: &Connection, req: &Call, uu: &str, a: &str, digest: [u8; 32]) -> Result<String> {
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
    sessions::target(db, uu, true)?;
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
pub(crate) fn parent(uu: &str, s: &str) -> Result<String> {
    let (nuum, msg) = s
        .split_once('.')
        .ok_or_else(|| invalid("Expected a qualified reference"))?;
    if nuum != uu || !valid(msg, "msg-", 12) {
        return Err(invalid("Invalid reply reference for this space"));
    }
    Ok(msg.into())
}
pub(crate) struct Address {
    pub(crate) thread: String,
    pub(crate) channel: Option<String>,
    pub(crate) direct: BTreeSet<String>,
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
                AND type IN ('subscription.joined','subscription.left') ORDER BY seq DESC LIMIT 1)='subscription.joined'
            OR EXISTS(SELECT 1 FROM event_targets t JOIN events s ON s.actor_id=?2
              AND s.type IN ('resource.track','resource.untrack') AND s.seq<m.seq
              WHERE t.seq=m.seq AND s.type='resource.track'
              AND (s.resource_id=t.resource OR (substr(s.resource_id,1,1)='/' AND nuum_match(s.resource_id,t.path)))
              AND NOT EXISTS(SELECT 1 FROM events x WHERE x.actor_id=?2 AND x.resource_id=s.resource_id
                  AND x.type='resource.untrack' AND x.seq>s.seq AND x.seq<m.seq)))";
    Ok(db.query_row(sql, params![mid, actor], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?)
}

pub(crate) fn reply_address(db: &Connection, mid: &str, actor: &str) -> Result<Address> {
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
pub(crate) fn published(state: &App, space: &str, sender: &str, ts: i64) -> Result<()> {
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

    Ok(())
}

fn authorize(reg: &Connection, req: &Call, uu: &str, a: &str, address: &Address) -> Result<()> {
    auth::user(reg, req)?;
    let policy = req.access(reg, Some(a))?;
    policy.resource(uu, address.channel.as_deref())?;
    for user in &address.direct {
        policy::require(policy.user(reg, Some(uu), user)?)?;
    }
    Ok(())
}

pub fn send(app: &App, req: &Call, uu: &str, a: &str, channel: Option<&str>) -> Result {
    policy::require(req.auth.policy.actions.allows("message.send"))?;
    let mut input: SendInput = serde_json::from_value(req.body.clone())
        .map_err(|_| invalid("Expected to, channel or reply_to, a TLDR and optional body"))?;
    if channel.is_none()
        && input
            .to
            .as_ref()
            .is_some_and(|list| list.iter().any(|v| !v.starts_with("iam-")))
    {
        check_text(&req.key, 160, "Idempotency-Key")?;
        return tree::request(app, req, uu, a, "messages");
    }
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
    check_text(&req.key, 160, "Idempotency-Key")?;
    {
        let reg = app.db()?;
        req.access(&reg, Some(a))?
            .resource(uu, input.channel.as_deref())?;
        sessions::target(&reg, uu, false)?;
    }
    if let Some(p) = &parent
        && app.workers.run(uu, |db| {
            Ok(db
                .query_row(
                    "SELECT resource_id IS NOT NULL FROM events WHERE id=? AND type='message'",
                    [p],
                    |r| r.get::<_, bool>(0),
                )
                .optional()?
                .unwrap_or(false))
        })?
    {
        return tree::request(app, req, uu, a, "messages");
    }
    let digest = digest(&input);
    app.workers.run(uu, move |db| {
        router::flush(app, db, uu)?;
        let tx = db.transaction()?;
        let mut address = match &parent {
            Some(p) => reply_address(&tx, p, a)?,
            None => Address {
                thread: String::new(),
                channel: input.channel,
                direct: input.to.unwrap_or_default().into_iter().collect(),
            },
        };
        // Authorize the final expanded address before claiming the request key.
        let mid = {
            let reg = app.db()?;
            authorize(&reg, req, uu, a, &address)?;
            reserve(&reg, req, uu, a, digest)?
        };
        if parent.is_none() {
            address.thread = mid.clone();
        }
        let response = |thread: &str, ch: &Option<String>| {
            json!({
                "id":mid,"reference":reference(uu,&mid),"thread_id":thread,
                "reply_to":input.reply_to,"channel":ch
            })
        };
        if let Some(ts) = tx
            .query_row("SELECT created_ms FROM events WHERE id=?", [&mid], |r| {
                r.get(0)
            })
            .optional()?
        {
            published(app, uu, a, ts)?;
            return Ok(response(&address.thread, &address.channel));
        }
        validate(&*app.db()?, uu, a, &address)?;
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
            tx.execute(
                "INSERT INTO event_bodies(event_seq,body) VALUES(?,?)",
                params![seq, body],
            )?;
        }
        for actor in &address.direct {
            tx.execute(
                "INSERT INTO event_recipients(event_seq,actor_id) VALUES(?,?)",
                params![seq, actor],
            )?;
        }
        tx.commit()?;
        published(app, uu, a, ts)?;
        for target in address.direct.iter().chain(address.channel.iter()) {
            app.waits.wake(target);
        }
        Ok(response(&address.thread, &address.channel))
    })
}

// A body reference stays separate from the JSON returned to clients.
pub struct Event {
    pub value: Value,
    pub body_id: Option<String>,
}

pub fn envelope(db: &Connection, uu: &str, mid: &str) -> Result<Event> {
    let to = direct_targets(db, mid)?;
    let sql =
        "SELECT actor_id,created_ms,thread_id,reply_to,tldr,body_id,channel_id,type,resource_id,seq
      FROM events LEFT JOIN event_bodies ON event_seq=seq WHERE id=?";
    Ok(db.prepare_cached(sql)?.query_row([mid], |r| {
        let parent: Option<String> = r.get(3)?;
        let body_id: Option<String> = r.get(5)?;
        let mut value = json!({
            "id":mid,"type":r.get::<_,String>(7)?,"space":uu,"reference":reference(uu,mid),"to":to,
            "sender":r.get::<_,String>(0)?,"created_ms":r.get::<_,i64>(1)?,
            "thread_id":r.get::<_,Option<String>>(2)?,"reply_to":parent.map(|p|reference(uu,&p)),
            "tldr":r.get::<_,Option<String>>(4)?,"has_body":body_id.is_some(),
            "channel":r.get::<_,Option<String>>(6)?
        });
        if r.get_ref(8)?.as_str().is_ok() && value["tldr"].is_string(){
            let seq:i64=r.get(9)?;
            let targets=db.prepare_cached("SELECT resource,path FROM event_targets WHERE seq=? ORDER BY resource,path")?
            .query_map([seq],|t|Ok(json!({"id":t.get::<_,String>(0)?,"reference":format!("{uu}:{}",t.get::<_,String>(1)?)})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
            value["resources"]=json!(targets);
        }
        Ok(Event { value, body_id })
    })?)
}

pub fn attribute(reg: &Connection, v: &mut Value) -> Result<()> {
    let name: String = reg
        .prepare_cached("SELECT display_name FROM agents WHERE agent_id=?")?
        .query_row([v["sender"].as_str().ok_or_else(unavailable)?], |r| {
            r.get(0)
        })?;
    v["sender_name"] = json!(name);
    Ok(())
}

pub fn recipients(app: &App, req: &Call, a: &str, rows: &mut [Value]) -> Result<()> {
    if req.auth.policy.users == policy::Selector::All {
        return Ok(());
    }
    let db = app.db()?;
    let access = req.access(&db, Some(a))?;
    for row in rows {
        let mut visible = vec![];
        if let Some(to) = row["to"].as_array() {
            for item in to {
                let user = item.as_str().ok_or_else(unavailable)?;
                if user == a || access.user(&db, row["space"].as_str(), user)? {
                    visible.push(item.clone());
                }
            }
            row["to"] = json!(visible);
        }
    }
    Ok(())
}

fn source(reg: &Connection, req: &Call, a: &str, uu: &str, v: &Value) -> Result<()> {
    let access = req.access(reg, Some(a))?;
    access.resource(uu, v["channel"].as_str())?;
    if v["resources"].is_array() {
        policy::require(access.actions.allows("resource.read"))?;
    }
    let sender = v["sender"].as_str().ok_or_else(unavailable)?;
    policy::require(sender == a || access.user(reg, Some(uu), sender)?)
}

pub fn read(app: &App, req: &Call, uu: &str, a: &str, mid: &str) -> Result {
    sessions::target(&*app.db()?, uu, false)?;
    let copy = router::copy(app, a, uu, mid)?;
    let from_inbox = copy.is_some();
    let mut msg = app.workers.run(uu, |db| {
        let mut event = match copy {
            Some(copy) => copy,
            None => {
                let mut event = envelope(db, uu, mid)?;
                if event.value["type"] == "message" {
                    participant(db, mid, a)?;
                } else if event.value["sender"] != a {
                    return Err(missing());
                }
                let reg = app.db()?;
                auth::user(&reg, req)?;
                source(&reg, req, a, uu, &event.value)?;
                attribute(&reg, &mut event.value)?;
                event
            }
        };
        event.value["body"] = match event.body_id {
            Some(id) => json!(
                db.prepare_cached("SELECT body FROM event_bodies WHERE body_id=?")?
                    .query_row([id], |r| r.get::<_, String>(0))?
            ),
            None => Value::Null,
        };
        Ok(event.value)
    })?;
    {
        let reg = app.db()?;
        auth::user(&reg, req)?;
        if !from_inbox {
            source(&reg, req, a, uu, &msg)?
        }
    }
    recipients(app, req, a, std::slice::from_mut(&mut msg))?;
    Ok(msg)
}
