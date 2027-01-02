use super::*;
use api::Call;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendInput {
    pub(crate) to: Option<Vec<String>>,
    pub(crate) reply_to: Option<String>,
    pub(crate) tldr: String,
    pub(crate) body: Option<String>,
    pub(crate) command: Option<ting_skills::actors::Invocation>,
    pub(crate) result: Option<serde_json::Map<String, Value>>,
}

fn direct_targets(db: &Connection, mid: &str) -> Result<Vec<String>> {
    strings(
        db,
        "SELECT actor_id FROM event_recipients WHERE rule IS NULL AND event_seq=(SELECT seq FROM events WHERE id=?) ORDER BY actor_id",
        [mid],
    )
}
fn reference(ting_id: &str, mid: &str) -> String {
    format!("{ting_id}.{mid}")
}
pub(crate) fn parent(ting_id: &str, s: &str) -> Result<String> {
    let (ting, msg) = s
        .split_once('.')
        .ok_or_else(|| invalid("Expected a qualified reference"))?;
    if ting != ting_id || !valid(msg, "msg-", 12) {
        return Err(invalid("Invalid reply reference for this ting"));
    }
    Ok(msg.into())
}
pub(crate) struct Address {
    pub(crate) thread: String,
    pub(crate) direct: BTreeSet<String>,
}

// Access follows participation at the time of the parent message.
fn participant(db: &Connection, mid: &str, actor: &str) -> Result<(String, String)> {
    let sql = "SELECT m.actor_id,m.thread_id FROM events m
        WHERE m.id=?1 AND m.type='message' AND (m.actor_id=?2 OR EXISTS(
            SELECT 1 FROM event_recipients WHERE event_seq=m.seq AND actor_id=?2)
            OR EXISTS(SELECT 1 FROM event_targets t JOIN responsibilities w ON w.resource=t.resource
              WHERE t.seq=m.seq AND w.actor=?2 AND m.seq BETWEEN w.first_seq AND w.last_seq)
            OR EXISTS(SELECT 1 FROM event_targets t JOIN subscriptions s ON s.actor=?2
              AND ting_accepts(s.filters,m.type) AND s.start_seq<m.seq AND (s.end_seq IS NULL OR s.end_seq>m.seq)
              WHERE t.seq=m.seq AND (s.target=t.resource OR ting_match(s.target,t.path))))";
    Ok(db.query_row(sql, params![mid, actor], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?)
}

pub(crate) fn reply_address(
    db: &Connection,
    mid: &str,
    actor: &str,
    policy: &policy::Policy,
) -> Result<Address> {
    // Tree::open already required a live join. Send-only actors still need participation.
    let (sender, thread): (String, String) = if policy.actions.allows("resource.read") {
        db.query_row(
            "SELECT actor_id,thread_id FROM events WHERE id=? AND type='message'",
            [mid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
    } else {
        participant(db, mid, actor)?
    };
    policy::require(sender == actor || policy.users.allows(&sender))?;
    let mut direct: BTreeSet<_> = direct_targets(db, mid)?.into_iter().collect();
    // A system sender has no personal inbox. Keep resource threads usable.
    if valid(&sender, "iam-", 5) {
        direct.insert(sender);
    }
    direct.remove(actor);
    Ok(Address { thread, direct })
}

pub(crate) fn published(state: &App, ting: &str, sender: Option<&str>, ts: i64) -> Result<()> {
    let db = state.db()?;
    if let Some(sender) = sender {
        db.prepare_cached(
            "INSERT INTO participation(ting_id,agent_id,last_activity_ms) VALUES(?,?,?)
         ON CONFLICT(ting_id,agent_id) DO UPDATE SET last_activity_ms=excluded.last_activity_ms
         WHERE last_activity_ms < excluded.last_activity_ms",
        )?
        .execute(params![ting, sender, ts])?;
    }
    db.prepare_cached(
        "INSERT INTO activity VALUES(?,1)
         ON CONFLICT(ting_id) DO UPDATE SET revision=revision+1",
    )?
    .execute([ting])?;

    Ok(())
}

// A body reference stays separate from the JSON returned to clients.
pub struct Event {
    pub value: Value,
    pub body_id: Option<String>,
}

pub(crate) fn flag_position(
    db: &Connection,
    seq: i64,
    resource: &str,
    name: &str,
) -> rusqlite::Result<i64> {
    db.prepare_cached("SELECT coalesce(max(change_seq),0) FROM message_flags WHERE message=? AND resource=? AND name=?")?.query_row(params![seq,resource,name],|r|r.get(0))
}
pub(crate) fn flags(db: &Connection, seq: i64, resource: &str) -> rusqlite::Result<Vec<Value>> {
    db.prepare_cached("SELECT name,actor,at,change_seq FROM current_message_flags WHERE message=? AND resource=? ORDER BY name")?
        .query_map(params![seq,resource],|r|Ok(json!({"name":r.get::<_,String>(0)?,"actor":r.get::<_,String>(1)?,"at":r.get::<_,i64>(2)?,"seq":r.get::<_,i64>(3)?})))?.collect()
}

pub fn envelope(db: &Connection, ting_id: &str, mid: &str) -> Result<Event> {
    let mut event = published_envelope(db, ting_id, mid)?;
    attach_flags(db, &mut event.value)?;
    Ok(event)
}

// The personal feed stores the publication. Only authorized reads of the
// source can add live metadata, even when the body came from a feed copy.
pub(crate) fn attach_flags(db: &Connection, v: &mut Value) -> Result<()> {
    if v["type"] == "message" && v["resources"].is_array() {
        let seq = match v["seq"].as_i64() {
            Some(seq) => seq,
            None => db
                .prepare_cached("SELECT seq FROM events WHERE id=?")?
                .query_row([v["id"].as_str()], |r| r.get(0))?,
        };
        for t in v["resources"].as_array_mut().unwrap() {
            let list = flags(db, seq, t["id"].as_str().ok_or_else(unavailable)?)?;
            if !list.is_empty() {
                t["flags"] = json!(list);
            }
        }
    }
    Ok(())
}
pub(crate) fn published_envelope(db: &Connection, ting_id: &str, mid: &str) -> Result<Event> {
    let to = direct_targets(db, mid)?;
    let sql = "SELECT actor_id,created_ms,thread_id,reply_to,tldr,body_id,type,resource_id,events.seq,d.data
      FROM events LEFT JOIN event_bodies ON event_seq=events.seq LEFT JOIN message_data d ON events.seq=d.seq WHERE id=?";
    Ok(db.prepare_cached(sql)?.query_row([mid], |r| {
        let parent: Option<String> = r.get(3)?;
        let body_id: Option<String> = r.get(5)?;
        let mut value = json!({
            "id":mid,"type":r.get::<_,String>(6)?,"ting":ting_id,"reference":reference(ting_id,mid),"to":to,
            "sender":r.get::<_,String>(0)?,"created_ms":r.get::<_,i64>(1)?,
            "thread_id":r.get::<_,Option<String>>(2)?,"reply_to":parent.map(|p|reference(ting_id,&p)),
            "tldr":r.get::<_,Option<String>>(4)?,"has_body":body_id.is_some()
        });
        if let Some(data)=r.get::<_,Option<String>>(9)?{
            let fields:serde_json::Map<String,Value>=serde_json::from_str(&data).map_err(|e|rusqlite::Error::FromSqlConversionFailure(9,rusqlite::types::Type::Text,Box::new(e)))?;
            value.as_object_mut().unwrap().extend(fields);
        }
        if r.get_ref(7)?.as_str().is_ok() && value["tldr"].is_string(){
            let seq:i64=r.get(8)?;
            // A move records its destination before its source. Preserve that
            // order for stable subscriptions while sorting posts by resource.
            let targets=db.prepare_cached("SELECT resource,path FROM event_targets WHERE seq=? ORDER BY resource,rowid")?
            .query_map([seq],|t|Ok(json!({"id":t.get::<_,String>(0)?,"reference":format!("{ting_id}:{}",t.get::<_,String>(1)?)})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
            value["resources"]=json!(targets);
            if value["type"].as_str().is_some_and(|k| k.starts_with("workflow.")){
                value["workflow"]=db.prepare_cached("SELECT id,state,assignee,description FROM workflow_versions WHERE seq=?")?.query_row([seq],|r|Ok(json!({"id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"assignee":r.get::<_,Option<String>>(2)?,"description":r.get::<_,Option<String>>(3)?})))?;
            }
        }
        if let Some(cause)=db.prepare_cached("SELECT c.run,src.id,root.id FROM causes c
                JOIN runs run ON c.run=run.id JOIN events src ON src.seq=run.source
                JOIN events root ON root.seq=run.root WHERE c.seq=?")?
                .query_row([r.get::<_,i64>(8)?],|r|Ok(json!({"run":r.get::<_,String>(0)?,"event":r.get::<_,String>(1)?,"root":r.get::<_,String>(2)?}))).optional()?{
            value["cause"]=cause;
        }
        // Historical synthetic actors predate automation IAMs.
        if let Some(rid) = value["sender"].as_str().and_then(|a| a.strip_prefix("automation-"))
            && let Ok(Some(name)) = db
                .prepare_cached("SELECT name FROM definitions WHERE resource=? ORDER BY seq DESC LIMIT 1")
                .and_then(|mut q| q.query_row([rid], |r| r.get::<_, String>(0)).optional())
        {
            value["sender_name"] = json!(format!("{name} (automation)"));
        }
        Ok(Event { value, body_id })
    })?)
}

pub fn attribute(reg: &Connection, v: &mut Value) -> Result<()> {
    if let Some(id) = v["sender"].as_str()
        && (id.starts_with("automation-") || id == "system")
    {
        if v.get("sender_name").is_none() {
            v["sender_name"] = json!(id);
        }
        return Ok(());
    }
    let name: String = reg
        .prepare_cached("SELECT display_name FROM agents WHERE agent_id=?")?
        .query_row([v["sender"].as_str().ok_or_else(unavailable)?], |r| {
            r.get(0)
        })?;
    v["sender_name"] = json!(name);
    Ok(())
}

pub fn recipients(req: &Call, a: &str, rows: &mut [Value]) {
    filter_recipients(&req.auth.policy.users, a, rows);
}

pub(crate) fn filter_recipients(users: &policy::Selector, a: &str, rows: &mut [Value]) {
    if *users != policy::Selector::All {
        for row in rows {
            if let Some(to) = row["to"].as_array_mut() {
                to.retain(|v| v.as_str().is_some_and(|id| id == a || users.allows(id)));
            }
            if let Some(targets) = row["resources"].as_array_mut() {
                for t in targets {
                    if let Some(flags) = t.get_mut("flags").and_then(Value::as_array_mut) {
                        for f in flags {
                            if f["actor"]
                                .as_str()
                                .is_some_and(|id| id != a && !users.allows(id))
                            {
                                f["actor"] = Value::Null;
                            }
                        }
                    }
                }
            }
            // A workflow assignee is as visible as a recipient.
            if let Some(w) = row["workflow"].as_object_mut()
                && w.get("assignee")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id != a && !users.allows(id))
            {
                w.insert("assignee".into(), Value::Null);
            }
        }
    }
}

fn source(reg: &Connection, req: &Call, a: &str, ting_id: &str, v: &Value) -> Result<()> {
    let access = req.access(reg, Some(a))?;
    source_policy(&access, a, ting_id, v)
}

fn source_policy(access: &policy::Policy, a: &str, ting_id: &str, v: &Value) -> Result<()> {
    access.ting(ting_id)?;
    if v["resources"].is_array() {
        policy::require(access.actions.allows("resource.read"))?;
    }
    let sender = v["sender"].as_str().ok_or_else(unavailable)?;
    policy::require(sender == a || access.users.allows(sender))
}

/// Read only from the origin. Reading an IAM's saved copy is a distinct
/// home operation; visitors must never open an actor spool here.
pub(crate) fn source_event(
    db: &Connection,
    app: &App,
    ting: &str,
    a: &str,
    mid: &str,
    p: &policy::Policy,
    ledger: bool,
) -> Result {
    let mut event = envelope(db, ting, mid)?;
    if event.value["type"] == "message" {
        if !ledger {
            participant(db, mid, a)?;
        }
    } else if event.value["sender"] != a {
        return Err(missing());
    }
    source_policy(p, a, ting, &event.value)?;
    attribute(&*app.db()?, &mut event.value)?;
    event.value["body"] = body(db, event.body_id)?;
    filter_recipients(&p.users, a, std::slice::from_mut(&mut event.value));
    Ok(event.value)
}

pub fn read(app: &App, req: &Call, ting_id: &str, a: &str, mid: &str) -> Result {
    sessions::target(&*app.db()?, ting_id, false)?;
    let copy = router::copy(app, a, ting_id, mid)?;
    let from_feed = copy.is_some();
    let mut ledger_access = false;
    let mut msg = app.workers.run(ting_id, |db| {
        let mut event = match copy {
            Some(mut copy) => {
                if copy.value["resources"].is_array() {
                    let reg = app.db()?;
                    ledger_access = source(&reg, req, a, ting_id, &copy.value).is_ok()
                        && sessions::joined(&reg, a)?.iter().any(|s| s == ting_id);
                    drop(reg);
                    if ledger_access {
                        attach_flags(db, &mut copy.value)?;
                    }
                }
                copy
            }
            None => {
                let reg = app.db()?;
                auth::user(&reg, req)?;
                let p = req.access(&reg, Some(a))?;
                let ledger = p.actions.allows("resource.read")
                    && reg
                        .prepare_cached(
                            "SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=?",
                        )?
                        .exists(params![ting_id, a])?;
                drop(reg);
                let event = source_event(db, app, ting_id, a, mid, &p, ledger)?;
                ledger_access = ledger && event["type"] == "message";
                return Ok(event);
            }
        };
        event.value["body"] = body(db, event.body_id)?;
        Ok(event.value)
    })?;
    {
        let reg = app.db()?;
        auth::user(&reg, req)?;
        if ledger_access {
            policy::require(sessions::joined(&reg, a)?.iter().any(|s| s == ting_id))?;
        }
        if !from_feed || ledger_access {
            source(&reg, req, a, ting_id, &msg)?
        }
    }
    recipients(req, a, std::slice::from_mut(&mut msg));
    Ok(msg)
}

pub fn body(db: &Connection, id: Option<String>) -> Result {
    Ok(match id {
        Some(id) => json!(
            db.prepare_cached("SELECT body FROM event_bodies WHERE body_id=?")?
                .query_row([id], |r| r.get::<_, String>(0))?
        ),
        None => Value::Null,
    })
}

pub(crate) fn names<'a>(
    reg: &Connection,
    ids: impl Iterator<Item = &'a str>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let ids: BTreeSet<_> = ids.collect();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    let mut q=reg.prepare_cached("SELECT agent_id,display_name FROM agents WHERE agent_id IN (SELECT value FROM json_each(?))")?;
    Ok(
        q.query_map([json!(ids).to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?,
    )
}

// Called only on the already redacted public response, after receipt
// serialization. Normal JSON and raw connector pages need no enrichment.
pub fn with_names(app: &App, v: &mut Value) -> Result<()> {
    let mut ids = BTreeSet::new();
    ting_skills::ting_references(v, &mut |id| {
        ids.insert(id.to_owned());
        None
    });
    if !ids.is_empty() {
        let slugs = slugs::current(&*app.db()?, ids.iter().map(String::as_str))?;
        if !slugs.is_empty() {
            v["ting_slugs"] = json!(slugs);
        }
        ids.clear();
    }
    ting_skills::attributions(v, &mut |value| {
        if let Some(id) = value.as_str().filter(|s| valid(s, "iam-", 5)) {
            ids.insert(id.to_owned());
        }
    });
    if !ids.is_empty() {
        v["actor_names"] = json!(names(&*app.db()?, ids.iter().map(String::as_str))?);
    }
    Ok(())
}

/// An origin can describe actors in its ting, but cannot nominate arbitrary
/// IDs for a metadata lookup in the IAM home's directory. Keep the local
/// enrichment path unchanged. For foreign rows decorate only their actual
/// source with its home alias; attribution is already part of the envelope.
pub(crate) fn client_names(app: &App, req: &Call, v: &mut Value) -> Result<()> {
    if !app.links.any() {
        return with_names(app, v);
    }
    let pinned = req
        .path
        .strip_prefix("tings/")
        .and_then(|rest| rest.split('/').next())
        .filter(|t| app.links.is_linked(t));
    let foreign = |row: &Value| row["ting"].as_str().is_some_and(|t| app.links.is_linked(t));
    let rows = v
        .get("items")
        .or_else(|| v.get("events"))
        .and_then(Value::as_array);
    if pinned.is_none() && !foreign(v) && rows.is_none_or(|a| !a.iter().any(foreign)) {
        return with_names(app, v);
    }
    let mut sources = BTreeSet::new();
    let mut local = vec![];
    if let Some(t) = pinned {
        sources.insert(t.to_owned());
    } else if foreign(v) {
        sources.insert(v["ting"].as_str().unwrap().to_owned());
    } else if let Some(rows) = rows {
        for row in rows {
            if foreign(row) {
                sources.insert(row["ting"].as_str().unwrap().to_owned());
            } else {
                local.push(row);
            }
        }
    }
    let mut names = json!({"items":local});
    if !local.is_empty() {
        with_names(app, &mut names)?;
    }
    let Some(value) = v.as_object_mut() else {
        return Err(invalid("Invalid origin response"));
    };
    let mut slugs = slugs::current(&*app.db()?, sources.iter().map(String::as_str))?;
    if let Some(m) = names["ting_slugs"].as_object() {
        for (id, s) in m {
            if let Some(s) = s.as_str() {
                slugs.insert(id.clone(), s.into());
            }
        }
    }
    value.remove("actor_names");
    value.remove("ting_slugs");
    if !slugs.is_empty() {
        value.insert("ting_slugs".into(), json!(slugs));
    }
    if let Some(n) = names.get("actor_names") {
        value.insert("actor_names".into(), n.clone());
    }
    Ok(())
}
