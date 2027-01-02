//! Index uncovered inputs transactionally with the event cursor. Membership
//! and evidence are pinned before admission and outlive the derived backlog.
use super::*;

pub(super) fn seed(db: &Connection, definition: i64) -> Result<()> {
    db.execute(
        &include_str!("files.sql").replace("/*scope*/", "o.definition=?"),
        [definition],
    )?;
    db.execute(include_str!("posts.sql"), params![definition, 0, i64::MAX])?;
    Ok(())
}
pub(super) fn count(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached(
            "SELECT count(*) FROM definitions d JOIN handlers h ON h.definition=d.seq
       WHERE d.end_seq IS NULL AND d.enabled AND h.flag IS NOT NULL",
        )?
        .query_row([], |r| r.get(0))?)
}
pub(super) fn refresh(db: &Connection, from: i64, through: i64) -> Result<()> {
    // Keep the file equality visible to SQLite so a single edit uses the
    // resource primary key instead of scanning the tree for each handler.
    let mut files =
        db.prepare_cached(&include_str!("files.sql").replace("/*scope*/", "o.file=?"))?;
    for file in strings(
        db,
        "SELECT DISTINCT t.resource FROM event_targets t JOIN events e USING(seq)
        WHERE t.seq>? AND t.seq<=? AND e.type GLOB 'resource.*'",
        params![from, through],
    )? {
        db.prepare_cached("DELETE FROM processor_work AS w WHERE file=? AND NOT EXISTS(
            SELECT 1 FROM outstanding o JOIN policies p USING(definition,handler) JOIN definitions d ON d.seq=p.definition
            JOIN commits c ON c.seq=o.revision WHERE o.file=w.file AND o.definition=w.definition AND o.handler=w.handler
            AND (NOT p.exclude_self OR c.actor IS NOT json_extract(d.grants,'$.iam')))")?.execute([&file])?;
        files.execute([file])?;
    }
    for path in strings(
        db,
        "SELECT t.path FROM event_targets t JOIN events e USING(seq)
         WHERE t.seq>? AND t.seq<=? AND e.type='resource.archived'",
        params![from, through],
    )? {
        db.execute(
            "DELETE FROM processor_work WHERE instr(file,'.')=0 AND substr(path,1,length(?1))=?1",
            [child(&path, "")],
        )?;
    }
    let mut posts = db.prepare_cached(include_str!("posts.sql"))?;
    posts.execute(params![None::<i64>, from + 1, through])?;
    let mut flags=db.prepare_cached("SELECT message,resource||'.'||message,name,cleared FROM message_flags WHERE change_seq>? AND change_seq<=?")?;
    let mut rows = flags.query(params![from, through])?;
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(0)?;
        if r.get::<_, bool>(3)? {
            posts.execute(params![None::<i64>, seq, seq])?;
            continue;
        }
        db.prepare_cached("DELETE FROM processor_work AS w WHERE file=?1 AND EXISTS(
            SELECT 1 FROM handlers h WHERE h.definition=w.definition AND h.handler=w.handler AND h.flag=?2)")?
            .execute(params![r.get::<_,String>(1)?,r.get::<_,String>(2)?])?;
    }
    Ok(())
}

pub(super) fn describe(db: &Connection, name: &str) -> Result<Vec<Value>> {
    Ok(db.prepare("SELECT h.handler,h.target,h.flag,h.concurrency,h.ordering,h.on_failure,count(w.file),count(w.failed),
        p.source,p.group_by,p.batch_count,p.batch_bytes,p.max_wait,p.exclude_self
        FROM definitions d JOIN handlers h ON h.definition=d.seq JOIN policies p USING(definition,handler)
        LEFT JOIN processor_work w USING(definition,handler)
        WHERE d.end_seq IS NULL AND d.name=? AND h.flag IS NOT NULL GROUP BY h.handler ORDER BY h.handler")?
      .query_map([name],|r|Ok(json!({"handler":r.get::<_,String>(0)?,"target":r.get::<_,String>(1)?,
        "flag":r.get::<_,String>(2)?,"concurrency":r.get::<_,String>(3)?,"order":r.get::<_,String>(4)?,
        "on_failure":r.get::<_,String>(5)?,"outstanding":r.get::<_,i64>(6)?,"failed":r.get::<_,i64>(7)?,
        "source":r.get::<_,String>(8)?,"group_by":r.get::<_,String>(9)?,"batch_count":r.get::<_,Option<i64>>(10)?,
        "batch_bytes":r.get::<_,Option<i64>>(11)?,"max_wait_ms":r.get::<_,Option<i64>>(12)?,"exclude_self":r.get::<_,bool>(13)?})))?
      .collect::<rusqlite::Result<_>>()?)
}

pub(super) fn input(db: &Connection, run: &str) -> Result<Option<Value>> {
    let raw: Option<String> = db
        .prepare_cached("SELECT input FROM processor_inputs WHERE run=?")?
        .query_row([run], |r| r.get(0))
        .optional()?;
    raw.map(|s| serde_json::from_str(&s).map_err(|_| unavailable()))
        .transpose()
}

struct Group {
    definition: i64,
    handler: String,
    key: String,
    flag: String,
    resource: String,
    revision: i64,
    source: String,
    count: Option<i64>,
    bytes: Option<i64>,
    oldest: i64,
    flush: bool,
    reason: &'static str,
}

// Ignore accumulating groups when choosing a writer. Return the earliest
// future deadline to the same alarm that already drives schedules and retries.
fn ready(db: &Connection, at: i64, wake: &mut Option<i64>) -> Result<Option<Group>> {
    let mut stmt = db.prepare_cached(include_str!("groups.sql"))?;
    let mut rows = stmt.query([at])?;
    while let Some(r) = rows.next()? {
        let count: Option<i64> = r.get(7)?;
        let bytes: Option<i64> = r.get(8)?;
        let due: Option<i64> = r.get(10)?;
        let n: i64 = r.get(12)?;
        let size: i64 = r.get(13)?;
        let reason = if count.is_some_and(|c| n >= c) || bytes.is_some_and(|b| size >= b) {
            "full"
        } else if r.get::<_, bool>(11)? {
            "flush"
        } else if let Some(time) = due {
            if time > at {
                *wake = Some(wake.map_or(time, |w| w.min(time)));
                continue;
            }
            "timeout"
        } else {
            "drain"
        };
        return Ok(Some(Group {
            definition: r.get(0)?,
            handler: r.get(1)?,
            key: r.get(2)?,
            flag: r.get(3)?,
            resource: r.get(4)?,
            revision: r.get(5)?,
            source: r.get(6)?,
            count,
            bytes,
            oldest: r.get(9)?,
            flush: r.get(11)?,
            reason,
        }));
    }
    Ok(None)
}
struct Member {
    key: String,
    rev: i64,
    change: i64,
    cause: Option<i64>,
    retry: Option<String>,
    item: Value,
}
pub(super) fn offer(db: &Connection, epoch: i64, at: i64, wake: &mut Option<i64>) -> Result<bool> {
    let Some(g) = ready(db, at, wake)? else {
        return Ok(false);
    };
    let mut stmt=db.prepare_cached(&"SELECT file,path,folder,revision,previous,bytes,change_seq,cause,retry_of FROM processor_work w
        WHERE definition=?1 AND handler=?2 AND group_key=?3 AND failed IS NULL AND flush=?5
        AND NOT EXISTS(SELECT 1 FROM members m JOIN runs a ON m.run=a.id
          WHERE m.item=w.file AND m.flag=?4 AND a.status IN ('pending','running','waiting','ready','calling'))
        ORDER BY priority,/*path*/file".replace("/*path*/",if g.source=="files"{"path,"}else{""}))?;
    let mut rows = stmt.query(params![g.definition, g.handler, g.key, g.flag, g.flush])?;
    let batched = g.count.is_some() || g.bytes.is_some();
    let mut size = 0;
    let mut members = vec![];
    while let Some(r) = rows.next()? {
        let bytes: i64 = r.get(5)?;
        if !members.is_empty() && g.bytes.is_some_and(|limit| size + bytes > limit) {
            break;
        }
        let key: String = r.get(0)?;
        let path: String = r.get(1)?;
        let folder: String = r.get(2)?;
        let rev: i64 = r.get(3)?;
        let previous: Option<i64> = r.get(4)?;
        let change: i64 = r.get(6)?;
        let cause: Option<i64> = r.get(7)?;
        let retry: Option<String> = r.get(8)?;
        let mut item = if g.source == "messages" {
            let (rid, _) = key.split_once('.').ok_or_else(unavailable)?;
            db.prepare_cached("SELECT e.id,i.id||'.'||e.id,e.actor_id,e.thread_id,e.created_ms FROM events e CROSS JOIN identity i WHERE e.seq=?")?
                .query_row([rev],|r|Ok(json!({"id":r.get::<_,String>(0)?,"reference":r.get::<_,String>(1)?,
                 "sender":r.get::<_,String>(2)?,"thread_id":r.get::<_,String>(3)?,"created_ms":r.get::<_,i64>(4)?,
                 "seq":rev,"resource_id":rid,"flags":messages::flags(db,rev,rid)?})))?
        } else {
            if let Err(e) = Tree::live(db, &key) {
                if e.0 != 409 {
                    return Err(e);
                }
                db.execute("DELETE FROM processor_work WHERE file=?", [key])?;
                return Ok(true);
            }
            json!({"id":key,"content_revision":rev,"previous_revision":previous})
        };
        item.as_object_mut().unwrap().extend(json!({"path":path,"folder":folder,"flag":g.flag,"group":g.key,
            "size":bytes,"cause":cause,"retry_of":retry,"new":previous.is_none(),"kind":if previous.is_none(){"new"}else{"changed"}}).as_object().unwrap().clone());
        size += bytes;
        members.push(Member {
            key,
            rev,
            change,
            cause,
            retry,
            item,
        });
        if !batched
            || g.count == Some(members.len() as i64)
            || g.bytes.is_some_and(|limit| size >= limit)
        {
            break;
        }
    }
    drop(rows);
    let first = members.first().ok_or_else(unavailable)?;
    let run = id("run-", 16);
    db.execute(
        "INSERT INTO events(id,type,actor_id,created_ms) VALUES(?,'automation.process','system',?)",
        params![id("evt-", 12), at],
    )?;
    let seq = db.last_insert_rowid();
    // The deepest input controls cascading work. Keep every cause on the receipt.
    let (mut root, mut depth) = (seq, 0i64);
    for m in &members {
        if let Some(cause) = m.cause.filter(|s| *s > g.definition)
            && let Some((r, d)) = db
                .prepare_cached(
                    "SELECT a.root,a.depth FROM causes c JOIN runs a ON a.id=c.run WHERE c.seq=?",
                )?
                .query_row([cause], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
                .optional()?
            && d > depth
        {
            root = r;
            depth = d;
        }
    }
    db.execute("INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,group_key)
        VALUES(?,?,?,?,?,?,?,?,?,'pending',?)",params![run,seq,g.definition,g.resource,g.revision,g.handler,epoch,root,depth+1,g.key])?;
    let input = if batched {
        json!({"id":run,"group":g.key,"items":members.iter().map(|m|&m.item).collect::<Vec<_>>(),
        "count":members.len(),"size":size,"oldest_ms":g.oldest,"reason":g.reason})
    } else {
        first.item.clone()
    };
    db.execute(
        "INSERT INTO processor_inputs VALUES(?,?,?,?,?)",
        params![
            run,
            first.key,
            g.flag,
            first.item["folder"].as_str(),
            input.to_string()
        ],
    )?;
    for m in members {
        db.prepare_cached("INSERT INTO members VALUES(?,?,?,?,?,?,?)")?
            .execute(params![
                run, m.key, g.flag, m.rev, m.change, m.cause, m.retry
            ])?;
    }
    Ok(true)
}

// Stage the entire receipt on the final snapshot. A conflict is terminal:
// rerunning the same pinned input cannot resolve a changed flag.
pub(super) fn acknowledge(tree: &mut Tree, run: &str) -> Result<()> {
    let members = tree
        .db
        .prepare_cached("SELECT item,flag,revision,change_seq FROM members WHERE run=?")?
        .query_map([run], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if members.is_empty() {
        return Err(unavailable());
    }
    for (key, flag, revision, expected) in members {
        if let Some((id, _)) = key.split_once('.') {
            let path = tree.resolve(id)?;
            tree.writable(&path)?;
            tree.actions.push(commit::Effect::MessageFlag {
                resource: id.into(),
                message: revision,
                name: flag,
                clear: false,
                expected,
            });
        } else {
            let path = tree.resolve(&key)?;
            let mut node = tree.node(&path)?;
            let (latest, retained): (i64, bool) = tree
                .db
                .prepare_cached(
                    "SELECT
             (SELECT coalesce(max(change_seq),0) FROM flag_history WHERE resource=?1 AND name=?2),
             EXISTS(SELECT 1 FROM versions WHERE id=?1 AND revision=?3 AND retained)",
                )?
                .query_row(params![key, flag, revision], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if !retained {
                return Err(invalid(format!(
                    "Pinned input {key} revision {revision} is no longer available"
                )));
            }
            if latest != expected {
                return Err(invalid(format!(
                    "Flag conflict on {key} for {flag}. Inspect intervening changes before retrying"
                )));
            }
            node.meta["flags"][&flag] =
                json!({"actor":tree.actor,"at":tree.at,"revision":revision});
            if node.meta.to_string().len() > 8192 {
                return Err(invalid("Metadata exceeds 8 KiB"));
            }
            tree.stage(&path, Some(node))?;
        }
    }
    Ok(())
}

pub(super) fn failed(db: &Connection, job: &Job) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO holds SELECT item,flag,revision,run FROM members WHERE run=?",
        [&job.id],
    )?;
    db.execute(
        "UPDATE processor_work AS w SET failed=?1 WHERE EXISTS(SELECT 1 FROM members m
      JOIN handlers h ON h.definition=w.definition AND h.handler=w.handler
      WHERE m.run=?1 AND m.item=w.file AND m.flag=h.flag AND m.revision=w.revision)",
        [&job.id],
    )?;
    Ok(())
}

pub(super) fn groups(db: &Connection, name: &str, group: Option<&str>) -> Result {
    let mut q=db.prepare("WITH busy AS (
        SELECT r.definition,r.handler,r.group_key,m.item,m.run FROM members m JOIN runs r ON m.run=r.id
        WHERE r.status IN ('pending','running','waiting','ready','calling'))
        SELECT w.handler,w.group_key,count(*) FILTER(WHERE b.run IS NULL AND w.failed IS NULL),
        coalesce(sum(w.bytes) FILTER(WHERE b.run IS NULL AND w.failed IS NULL),0),
        min(w.since) FILTER(WHERE b.run IS NULL AND w.failed IS NULL),p.max_wait,
        group_concat(DISTINCT b.run),group_concat(DISTINCT w.failed),h.on_failure
        FROM processor_work w JOIN definitions d ON d.seq=w.definition JOIN policies p USING(definition,handler)
        JOIN handlers h USING(definition,handler) LEFT JOIN busy b ON b.definition=w.definition AND b.handler=w.handler AND b.item=w.file
        WHERE d.name=?1 AND (?2 IS NULL OR w.group_key=?2)
        GROUP BY w.handler,w.group_key ORDER BY w.handler,w.group_key")?;
    let groups=q.query_map(params![name,group],|r|{
        let ids=|pos|->rusqlite::Result<Vec<String>>{Ok(r.get::<_,Option<String>>(pos)?.map(|s|s.split(',').map(str::to_owned).collect()).unwrap_or_default())};
        let oldest:Option<i64>=r.get(4)?;
        let wait:Option<i64>=r.get(5)?;
        let failed=ids(7)?;
        Ok(json!({"handler":r.get::<_,String>(0)?,"group":r.get::<_,String>(1)?,"pending":r.get::<_,i64>(2)?,
            "bytes":r.get::<_,i64>(3)?,"oldest_ms":oldest,"age_ms":oldest.map(|at|now()-at),"deadline_ms":oldest.zip(wait).map(|(a,w)|a.saturating_add(w)),
            "active":ids(6)?,"failed":failed,"paused":!failed.is_empty() && r.get::<_,String>(8)?=="pause"}))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!(groups))
}

pub(super) fn flush(db: &Connection, name: &str, group: &str) -> Result {
    let cursor = db.query_row("SELECT cursor FROM automation_progress", [], |r| r.get(0))?;
    refresh(db, cursor, head(db)?)?;
    let n=db.execute("UPDATE processor_work AS w SET flush=1 WHERE group_key=? AND definition=(
       SELECT seq FROM definitions WHERE name=? AND enabled AND end_seq IS NULL) AND failed IS NULL
       AND NOT EXISTS(SELECT 1 FROM members m JOIN runs a ON a.id=m.run JOIN handlers h ON h.definition=w.definition AND h.handler=w.handler
         WHERE m.item=w.file AND m.flag=h.flag AND a.status IN ('pending','running','waiting','ready','calling'))",params![group,name])?;
    Ok(json!({"name":name,"group":group,"queued":n}))
}
