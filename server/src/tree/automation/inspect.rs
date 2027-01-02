use super::*;
use ting_skills::automation::Automation::{self, *};
const DAY: i64 = 86_400_000;

pub(super) fn log(db: &Connection, id: &str, stream: &str, text: &str) -> Result<()> {
    db.prepare_cached("INSERT INTO automation_log(at,run,stream,text) VALUES(?,?,?,?)")?
        .execute(params![now(), id, stream, text])?;
    Ok(())
}
pub(super) fn details(db: &Connection, id: &str, data: &Value) -> Result<()> {
    let mut v = data.clone();
    let mut truncated = false;
    for stream in ["stdout", "stderr", "error"] {
        if let Some(s) = v[stream].as_str() {
            let mut remaining = 16 * 1024;
            let mut used = 0;
            for line in s.lines().take(128) {
                let end = line.floor_char_boundary(line.len().min(remaining).min(4096));
                log(db, id, stream, &line[..end])?;
                used += end + 1;
                remaining -= end;
                truncated |= end < line.len();
                if remaining == 0 {
                    break;
                }
            }
            truncated |= used < s.len();
            v[stream] = json!(&s[..s.floor_char_boundary(s.len().min(16 * 1024))]);
        }
    }
    for k in ["reads", "attempted", "committed"] {
        if v[k].to_string().len() > 16 * 1024 {
            v[k] = Value::Null;
            truncated = true
        }
    }
    v["truncated"] = json!(truncated);
    if truncated {
        log(db, id, "truncated", "Diagnostic limits reached")?
    }
    db.execute(
        "INSERT OR REPLACE INTO details VALUES(?,?,?)",
        params![id, now(), v.to_string()],
    )?;
    Ok(())
}
pub(super) fn prune(db: &Connection) -> Result<()> {
    let at = now();
    db.execute(
        "DELETE FROM operation_history WHERE at<? AND run NOT IN (SELECT run FROM continuations)",
        [at - DAY],
    )?;
    db.execute("DELETE FROM continuations WHERE EXISTS (SELECT 1 FROM runs WHERE id=continuations.run AND status IN ('skipped','interrupted','failed'))",[])?;
    db.execute("DELETE FROM details WHERE at<?", [at - DAY])?;
    db.execute("DELETE FROM details WHERE rowid <= (SELECT rowid FROM details ORDER BY rowid DESC LIMIT 1 OFFSET 256)",[])?;
    db.execute("DELETE FROM automation_log WHERE at<?", [at - DAY])?;
    db.execute("DELETE FROM automation_log WHERE position <= (SELECT max(position)-4096 FROM automation_log)",[])?;
    db.execute("UPDATE runs SET outcome=NULL,snapshot=NULL,ended=NULL,started=NULL WHERE started<? AND status NOT IN ('running','pending','waiting','ready','calling')",[at-7*DAY])?;
    Ok(())
}
fn value(s: Option<String>) -> Value {
    s.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
pub(super) fn status(db: &Connection) -> Result {
    let mut v=db.query_row("SELECT seq,running,actor,at,reason,incident,(SELECT cursor FROM automation_progress),
        (SELECT count(*) FROM definitions WHERE end_seq IS NULL AND enabled),(SELECT count(*) FROM definitions WHERE end_seq IS NULL AND NOT enabled)
        FROM engine ORDER BY seq DESC LIMIT 1",[],|r|Ok(json!({
            "state": if r.get::<_,bool>(1)?{"running"}else{"stopped"},
            "seq": r.get::<_,i64>(0)?,
            "actor": r.get::<_,String>(2)?,
            "at": r.get::<_,i64>(3)?,
            "reason": r.get::<_,String>(4)?,
            "incident": value(r.get(5)?),
            "cursor": r.get::<_,i64>(6)?,
            "enabled": r.get::<_,i64>(7)?,
            "disabled": r.get::<_,i64>(8)?
        })))?;
    v["head"] = json!(head(db)?);
    v["inference_retries"] = db.query_row("SELECT count(*),min(c.retry_at) FROM inference_retries c JOIN runs r ON c.run=r.id WHERE r.status='waiting'",[],|r| Ok(json!({"waiting":r.get::<_,i64>(0)?,"next_ms":r.get::<_,Option<i64>>(1)?})))?;
    v["next_schedule_ms"] = json!(timers::next(db)?);
    v["processing"] = db.query_row(
        "SELECT count(*),count(failed) FROM processor_work",
        [],
        |r| {
            Ok(json!({
                "outstanding":r.get::<_,i64>(0)?,"failed":r.get::<_,i64>(1)?
            }))
        },
    )?;
    v["backlog"] = db.query_row("SELECT count(*),min(e.created_ms) FROM runs r JOIN events e ON r.source=e.seq WHERE r.status='pending'",[],|r| Ok(json!({"pending":r.get::<_,i64>(0)?,"oldest_ms":r.get::<_,Option<i64>>(1)?})))?;
    v["invalid"] = json!(strings(
        db,
        "SELECT path||' '||reason FROM invalid_definitions ORDER BY path LIMIT 512",
        []
    )?);
    let mut query = db.prepare(
        "SELECT seq+1,coalesce((SELECT min(seq)-1 FROM engine e WHERE e.seq>s.seq),
            (SELECT max(seq) FROM events)),reason
         FROM engine s WHERE NOT running ORDER BY seq DESC LIMIT 20",
    )?;
    let mut rows = query.query([])?;
    let mut pauses = vec![];
    while let Some(row) = rows.next()? {
        let from: i64 = row.get(0)?;
        let to: i64 = row.get(1)?;
        if from <= to {
            pauses.push(json!({"from":from,"to":to,"reason":row.get::<_,String>(2)?}));
        }
    }
    v["pauses"] = json!(pauses);
    Ok(v)
}
pub(in crate::tree) fn interests(db: &Connection, path: &str, id: &str) -> Result<Vec<String>> {
    strings(
        db,
        "SELECT DISTINCT name FROM definitions d JOIN hooks h ON h.definition=d.seq
        WHERE end_seq IS NULL AND enabled AND ting_hook(h.target,?1,?2)
        UNION SELECT d.name FROM definitions d JOIN handlers h ON h.definition=d.seq
        JOIN policies p USING(definition,handler) JOIN resources r ON r.id=?1 WHERE d.end_seq IS NULL AND d.enabled AND h.flag IS NOT NULL
          AND (p.source='messages' OR r.content_rev IS NOT NULL) AND ?2 NOT GLOB '/.config/*' AND ting_hook(h.target,?1,?2)
        ORDER BY name",
        params![id, path],
    )
}
fn subscriptions(
    db: &Connection,
    name: Option<&str>,
    matching: Option<&str>,
) -> Result<Vec<Value>> {
    let (path, id) = match matching {
        None => (None, None),
        Some(p) if p.starts_with('/') => {
            let path = clean(p)?;
            let id = Tree::lookup(db, &path)?.map(|n| n.id);
            (Some(path), id)
        }
        Some(id) if valid(id, "res-", 8) => (
            Some(db.query_row("SELECT path FROM resources WHERE id=?", [id], |r| r.get(0))?),
            Some(id.into()),
        ),
        _ => return Err(invalid("Expected absolute path or resource ID")),
    };
    Ok(db.prepare("SELECT d.name,h.handler,h.target,h.filters,h.because,h.description,d.enabled,d.reason,d.revision,h.exclude_self,
        (SELECT concurrency FROM handlers WHERE definition=d.seq AND handler=h.handler),(SELECT group_by FROM policies WHERE definition=d.seq AND handler=h.handler) FROM definitions d JOIN hooks h ON d.seq=h.definition
        WHERE end_seq IS NULL AND (?1 IS NULL OR d.name=?1) AND (?2 IS NULL OR ting_hook(h.target,coalesce(?3,''),?2)) ORDER BY d.name,h.rowid")?
        .query_map(params![name,path,id],|r|Ok(json!({
            "name": r.get::<_,String>(0)?,
            "handler": r.get::<_,String>(1)?,
            "target": r.get::<_,String>(2)?,
            "events": filters(r.get(3)?),
            "because": r.get::<_,String>(4)?,
            "description": r.get::<_,String>(5)?,
            "enabled": r.get::<_,bool>(6)?,
            "reason": r.get::<_,String>(7)?,
            "exclude_self":r.get::<_,bool>(9)?,
            "concurrency":r.get::<_,Option<String>>(10)?.unwrap_or_else(||"group".into()),"group_by":r.get::<_,Option<String>>(11)?,
            "revision": r.get::<_,i64>(8)?
        })))?.collect::<rusqlite::Result<_>>()?)
}
pub(super) fn definition(db: &Connection, name: &str) -> Result {
    let mut v=db.query_row("SELECT resource,revision,description,enabled,reason,actor,at,grants,failed FROM definitions WHERE name=? AND end_seq IS NULL",[name],|r|{
        let doc:String=r.get(2)?;
        Ok(json!({
            "name": name,
            "resource": r.get::<_,String>(0)?,
            "revision": r.get::<_,i64>(1)?,
            "description": doc,
            "summary": summary(&doc),
            "enabled": r.get::<_,bool>(3)?,
            "reason": r.get::<_,String>(4)?,
            "actor": r.get::<_,String>(5)?,
            "at": r.get::<_,i64>(6)?,
            "actions": value(r.get(7)?)["actions"],
            "approval":value(r.get(7)?)["approval"],
            "failed": r.get::<_,bool>(8)?
        }))
    })?;
    if let Some((iam, identity, display)) = db
        .query_row(
            "SELECT agent_id,identity,display_name FROM automation_actors WHERE resource=?",
            [v["resource"].as_str()],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
    {
        v["iam"] = json!(iam);
        v["identity"] = json!(identity);
        v["display_name"] = json!(display);
    }
    v["subscriptions"] = json!(subscriptions(db, Some(name), None)?);
    v["schedules"] = json!(timers::describe(db, name)?);
    v["upgrade_review"]=json!(db.prepare("SELECT u.seq,u.handler,u.next_ms FROM upgrade_review u JOIN definitions d ON d.seq=u.seq JOIN definitions current ON current.seq=d.end_seq WHERE current.end_seq IS NULL AND current.name=?")?
        .query_map([name],|r|Ok(json!({"definition":r.get::<_,i64>(0)?,"handler":r.get::<_,Option<String>>(1)?,"next_ms":r.get::<_,Option<i64>>(2)?})))?.collect::<rusqlite::Result<Vec<_>>>()?);
    v["processors"] = json!(processors::describe(db, name)?);
    v["recent"] = json!(runs(db, Some(name), None, None, 5)?);
    Ok(v)
}
fn cutoff(since: Option<String>) -> Result<i64> {
    Ok(now()
        - since
            .as_deref()
            .map(router::duration)
            .transpose()?
            .unwrap_or(7 * DAY)
            .min(7 * DAY))
}
fn runs(
    db: &Connection,
    name: Option<&str>,
    id: Option<&str>,
    since: Option<String>,
    limit: i64,
) -> Result<Vec<Value>> {
    let cutoff = cutoff(since)?;
    let mut out=db.prepare("SELECT r.id,d.name,r.handler,r.status,r.source,e.id,e.type,r.attempt,r.started,r.ended,r.outcome,r.revision,r.snapshot,root.id,r.depth,r.resource,e.actor_id,json_extract(d.grants,'$.iam'),r.group_key
        FROM runs r JOIN definitions d ON d.seq=r.definition JOIN events e ON e.seq=r.source JOIN events root ON root.seq=r.root
        WHERE (?1 IS NULL OR d.name=?1) AND (?2 IS NULL OR r.id=?2) AND coalesce(r.started,r.ended,e.created_ms)>=?3 ORDER BY r.rowid DESC LIMIT ?4")?
        .query_map(params![name,id,cutoff,limit],|r|{
            let start=r.get::<_,Option<i64>>(8)?;
            let end=r.get::<_,Option<i64>>(9)?;
            let resource:String=r.get(15)?;
            Ok(json!({
            "id": r.get::<_,String>(0)?,
            "name": r.get::<_,String>(1)?,
            "handler": r.get::<_,String>(2)?,
            "status": r.get::<_,String>(3)?,
            "seq": r.get::<_,i64>(4)?,
            "event": r.get::<_,String>(5)?,
            "type": r.get::<_,String>(6)?,
            "attempt": r.get::<_,i64>(7)?,
            "started": start,
            "ended": end,
            "duration_ms": start.zip(end).map(|(a,b)|b-a),
            "outcome": r.get::<_,Option<String>>(10)?,
            "revision": r.get::<_,i64>(11)?,
            "snapshot": r.get::<_,Option<i64>>(12)?,
            "root": r.get::<_,String>(13)?,
            "depth": r.get::<_,i64>(14)?,
            "resource": resource,
            "group":r.get::<_,String>(18)?, "identity": r.get::<_,Option<String>>(17)?.unwrap_or_else(||format!("automation-{resource}")),
            "actor": r.get::<_,String>(16)?
        }))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
    for row in &mut out {
        if row["type"] == "automation.process" {
            row["input"] = processors::input(db, row["id"].as_str().unwrap())?.unwrap_or_default();
        }
        if row["type"] == "automation.schedule" {
            timers::enrich(db, row["seq"].as_i64().unwrap(), row)?;
        }
    }
    Ok(out)
}
fn detail(db: &Connection, id: &str) -> Result {
    Ok(value(
        db.query_row(
            "SELECT data FROM details WHERE run=? AND at>=?",
            params![id, now() - DAY],
            |r| r.get(0),
        )
        .optional()?,
    ))
}
fn trace(db: &Connection, id: &str) -> Result {
    let root: i64 = db.query_row(
        "SELECT root FROM runs WHERE id=?1
            UNION ALL SELECT coalesce(r.root,e.seq) FROM events e
            LEFT JOIN causes c ON e.seq=c.seq LEFT JOIN runs r ON r.id=c.run WHERE e.id=?1",
        [id],
        |r| r.get(0),
    )?;
    let event: String = db.query_row("SELECT id FROM events WHERE seq=?", [root], |r| r.get(0))?;
    let items=db.prepare("SELECT e.id,e.type,r.id,d.name,r.handler,r.depth,v.id,v.type,r.status FROM runs r JOIN definitions d ON d.seq=r.definition
        JOIN events e ON e.seq=r.source LEFT JOIN causes c ON c.run=r.id LEFT JOIN events v ON v.seq=c.seq WHERE r.root=?1 OR r.id IN (SELECT run FROM members WHERE cause=?1) ORDER BY r.source,r.rowid,v.seq LIMIT 8192")?
        .query_map([root],|r|Ok(json!({
            "cause": r.get::<_,String>(0)?,
            "type": r.get::<_,String>(1)?,
            "run": r.get::<_,String>(2)?,
            "name": r.get::<_,String>(3)?,
            "handler": r.get::<_,String>(4)?,
            "depth": r.get::<_,i64>(5)?,
            "effect": r.get::<_,Option<String>>(6)?,
            "effect_type": r.get::<_,Option<String>>(7)?,
            "status": r.get::<_,String>(8)?
        })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({"root":event,"items":items}))
}
pub(super) fn read(db: &Connection, op: Automation) -> Result {
    match op {
        Status => status(db),
        List => {
            let items=db.prepare("SELECT name,description,enabled,revision,reason,failed FROM definitions WHERE end_seq IS NULL ORDER BY name")?
            .query_map([],|r|Ok(json!({
                "name": r.get::<_,String>(0)?,
                "summary": summary(&r.get::<_,String>(1)?),
                "enabled": r.get::<_,bool>(2)?,
                "revision": r.get::<_,i64>(3)?,
                "reason": r.get::<_,String>(4)?,
                "failed": r.get::<_,bool>(5)?
            })))?.collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(json!({"items":items}))
        }
        Show {
            name,
            before,
            group: None,
        } if valid(&name, "run-", 16) => {
            let mut v = runs(db, None, Some(&name), None, 1)?
                .pop()
                .ok_or_else(missing)?;
            v["details"] = detail(db, &name)?;
            v["operations"] = calls::history(db, &name, before)?;
            v["expired"] = json!(v["details"].is_null() && v["ended"].is_number());
            Ok(v)
        }
        Show {
            name,
            before: None,
            group,
        } => {
            let mut v = definition(db, &name)?;
            if group.is_some() || v["processors"].as_array().is_some_and(|p| !p.is_empty()) {
                v["groups"] = processors::groups(db, &name, group.as_deref())?;
            }
            Ok(v)
        }
        Show { .. } => Err(invalid("Use --before with a run ID")),
        Runs { name, since } => Ok(json!({"items":runs(db,name.as_deref(),None,since,500)?})),
        Trace { id } => trace(db, &id),
        Subscriptions { matching } => {
            Ok(json!({"items":subscriptions(db,None,matching.as_deref())?}))
        }
        Explain { target } => {
            let mut subs = subscriptions(db, None, Some(&target))?;
            let processors=db.prepare("SELECT d.name,h.handler,d.revision,h.target,h.flag,h.concurrency,h.ordering,
                 d.enabled,w.failed,p.source,p.group_by FROM resources r JOIN handlers h JOIN policies p USING(definition,handler) JOIN definitions d ON d.seq=h.definition
                 LEFT JOIN processor_work w ON w.file=r.id AND w.definition=h.definition AND w.handler=h.handler
                 WHERE (r.path=?1 OR r.id=?1) AND (p.source='messages' OR r.content_rev IS NOT NULL) AND r.path NOT GLOB '/.config/*'
                 AND d.end_seq IS NULL AND h.flag IS NOT NULL AND ting_hook(h.target,r.id,r.path)")?
                .query_map([&target],|r|Ok(json!({
                   "name":r.get::<_,String>(0)?,"handler":r.get::<_,String>(1)?,"revision":r.get::<_,i64>(2)?,
                   "target":r.get::<_,String>(3)?,"flag":r.get::<_,String>(4)?,"concurrency":r.get::<_,String>(5)?,
                   "order":r.get::<_,String>(6)?,"enabled":r.get::<_,bool>(7)?,"failed_run":r.get::<_,Option<String>>(8)?,"source":r.get::<_,String>(9)?,"group_by":r.get::<_,String>(10)?
                })))?.collect::<rusqlite::Result<Vec<_>>>()?;
            subs.extend(processors);
            for s in &mut subs {
                let id: Option<String> = db
                    .prepare_cached(
                        "SELECT r.id FROM runs r JOIN definitions d ON r.definition=d.seq
                     WHERE d.name=? AND d.revision=? AND r.handler=? AND (?4 IS NULL OR EXISTS(
                        SELECT 1 FROM members m JOIN resources x ON x.id=m.item OR x.id=substr(m.item,1,instr(m.item,'.')-1)
                        WHERE m.run=r.id AND (x.id=?4 OR x.path=?4)))
                     ORDER BY r.rowid DESC LIMIT 1",
                    )?
                    .query_row(
                        params![
                            s["name"].as_str(),
                            s["revision"].as_i64(),
                            s["handler"].as_str(),
                            s["flag"].as_str().map(|_|&target)
                        ],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(id) = id {
                    s["last_run"] = json!(id);
                    s["last_output"] = detail(db, &id)?["stdout"].clone();
                }
            }
            Ok(json!({"engine":status(db)?,"items":subs}))
        }
        Logs {
            name,
            handler,
            run,
            since,
            tail,
            after,
            ..
        } => {
            if tail == 0 || tail > 500 || after.is_some_and(|a| a < 0) {
                return Err(invalid("Expected --tail 1–500 and nonnegative --after"));
            }
            let since = cutoff(since)?.max(now() - DAY);
            let high: i64 = db.query_row(
                "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name='automation_log'),0)",
                [],
                |r| r.get(0),
            )?;
            let first: i64 = db.query_row(
                "SELECT coalesce(min(position),?) FROM automation_log WHERE at>=?",
                params![high + 1, now() - DAY],
                |r| r.get(0),
            )?;
            if after.is_some_and(|a| a > high) {
                return Err(invalid("Log position exceeds the current tail"));
            }
            if after.is_some_and(|a| a < first - 1) {
                return Err(invalid(format!(
                    "Log position expired. Resume with --after {}",
                    first - 1
                )));
            }
            let order = if after.is_some() { "ASC" } else { "DESC" };
            let mut items=db.prepare(&format!("SELECT l.position,l.at,l.run,d.name,r.handler,l.stream,l.text
                FROM automation_log l JOIN runs r ON r.id=l.run JOIN definitions d ON d.seq=r.definition
                WHERE position>? AND l.at>=? AND (?3 IS NULL OR d.name=?3) AND (?4 IS NULL OR r.handler=?4) AND (?5 IS NULL OR l.run=?5) ORDER BY position {order} LIMIT ?6"))?
                .query_map(params![after.unwrap_or(0),since,name,handler,run,tail],|r|Ok(json!({
                    "position": r.get::<_,i64>(0)?,
                    "at": r.get::<_,i64>(1)?,
                    "run": r.get::<_,String>(2)?,
                    "name": r.get::<_,String>(3)?,
                    "handler": r.get::<_,String>(4)?,
                    "stream": r.get::<_,String>(5)?,
                    "text": r.get::<_,String>(6)?
                })))?.collect::<rusqlite::Result<Vec<_>>>()?;
            if after.is_none() {
                items.reverse()
            }
            let next = if after.is_some() && items.len() == tail as usize {
                items.last().unwrap()["position"].as_i64().unwrap()
            } else {
                high
            };
            Ok(json!({"items":items,"next":next}))
        }
        _ => Err(invalid("Expected inspection command")),
    }
}
