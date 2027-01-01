//! Derived backlog, with one immutable input per admitted run. The flag is the
//! only completion marker. Populate from the tree on enable, then maintain the
//! index under the same transaction as the ordinary event cursor.
use super::*;

pub(super) fn seed(db: &Connection, definition: i64) -> Result<()> {
    db.execute(
        "INSERT INTO processor_work SELECT *,NULL FROM outstanding WHERE definition=?",
        [definition],
    )?;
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
    let files = strings(
        db,
        "SELECT DISTINCT t.resource FROM event_targets t JOIN events e USING(seq)
         WHERE t.seq>? AND t.seq<=? AND e.type GLOB 'resource.*'",
        params![from, through],
    )?;
    for file in files {
        db.prepare_cached("DELETE FROM processor_work AS w WHERE file=? AND NOT EXISTS(
            SELECT 1 FROM outstanding o WHERE o.file=w.file AND o.definition=w.definition AND o.handler=w.handler)")?
            .execute([&file])?;
        db.prepare_cached("INSERT INTO processor_work SELECT *,NULL FROM outstanding WHERE file=?
            ON CONFLICT(definition,handler,file) DO UPDATE SET
            path=excluded.path,folder=excluded.folder,revision=excluded.revision,previous=excluded.previous,
            failed=CASE WHEN revision=excluded.revision AND previous IS excluded.previous THEN failed END")?
            .execute([&file])?;
    }
    // Archiving a directory leaves descendant paths intact.
    for path in strings(
        db,
        "SELECT t.path FROM event_targets t JOIN events e USING(seq)
         WHERE t.seq>? AND t.seq<=? AND e.type='resource.archived'",
        params![from, through],
    )? {
        db.execute(
            "DELETE FROM processor_work WHERE substr(path,1,length(?1))=?1",
            [child(&path, "")],
        )?;
    }
    Ok(())
}

pub(super) fn describe(db: &Connection, name: &str) -> Result<Vec<Value>> {
    Ok(db.prepare("SELECT h.handler,h.target,h.flag,h.concurrency,h.ordering,h.on_failure,count(w.file),count(w.failed)
        FROM definitions d JOIN handlers h ON h.definition=d.seq
        LEFT JOIN processor_work w USING(definition,handler)
        WHERE d.end_seq IS NULL AND d.name=? AND h.flag IS NOT NULL GROUP BY h.handler ORDER BY h.handler")?
      .query_map([name],|r|Ok(json!({"handler":r.get::<_,String>(0)?,"target":r.get::<_,String>(1)?,
        "flag":r.get::<_,String>(2)?,"concurrency":r.get::<_,String>(3)?,"order":r.get::<_,String>(4)?,
        "on_failure":r.get::<_,String>(5)?,"outstanding":r.get::<_,i64>(6)?,"failed":r.get::<_,i64>(7)?})))?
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

// Pick the least recently dispatched handler with an eligible file.
// Keep active work in the normal run queue. Suspended missions and pending
// recovery own their stream even when no execution thread is assigned.
pub(super) fn offer(db: &Connection, epoch: i64, at: i64) -> Result<bool> {
    let mut q=db.prepare_cached("WITH busy AS MATERIALIZED (
      SELECT a.definition,a.handler,i.file,i.flag,i.folder FROM runs a JOIN processor_inputs i ON a.id=i.run
      WHERE a.status IN ('pending','running','waiting','ready','calling'))
      SELECT w.definition,w.handler,w.file,w.path,w.folder,w.revision,w.previous,h.flag,d.resource,d.revision
      FROM definitions d JOIN handlers h ON h.definition=d.seq
      JOIN processor_work w ON w.rowid=(
        SELECT x.rowid FROM processor_work x
        WHERE x.definition=h.definition AND x.handler=h.handler AND x.failed IS NULL
          AND NOT EXISTS(SELECT 1 FROM busy b WHERE (b.file=x.file AND b.flag=h.flag)
            OR (b.definition=x.definition AND b.handler=x.handler AND
               (h.concurrency='one' OR (h.concurrency='folder' AND b.folder=x.folder))))
          AND (h.on_failure!='pause' OR NOT EXISTS(SELECT 1 FROM processor_work f
            WHERE f.definition=x.definition AND f.handler=x.handler AND f.failed IS NOT NULL AND
             (h.concurrency='one' OR (h.concurrency='folder' AND f.folder=x.folder))))
        ORDER BY x.priority,x.path LIMIT 1)
      WHERE d.enabled AND d.end_seq IS NULL AND h.flag IS NOT NULL
      ORDER BY (SELECT max(source) FROM runs WHERE definition=h.definition AND handler=h.handler),
        h.definition,h.handler LIMIT 1")?;
    let mut rows = q.query([])?;
    let Some(r) = rows.next()? else {
        return Ok(false);
    };
    let definition: i64 = r.get(0)?;
    let handler: String = r.get(1)?;
    let file: String = r.get(2)?;
    let path: String = r.get(3)?;
    let folder: String = r.get(4)?;
    let rev: i64 = r.get(5)?;
    let previous: Option<i64> = r.get(6)?;
    let flag: String = r.get(7)?;
    let resource: String = r.get(8)?;
    let revision: i64 = r.get(9)?;
    drop(rows);
    if let Err(err) = Tree::live(db, &file) {
        if err.0 != 409 {
            return Err(err);
        }
        db.execute("DELETE FROM processor_work WHERE file=?", [file])?;
        return Ok(true);
    }
    // Attribute cascades to the latest resource change, including changes
    // made by another processor. A historical import starts fresh roots.
    let cause: Option<(i64, i64)> = db
        .query_row(
            "SELECT a.root,a.depth FROM causes c JOIN runs a ON a.id=c.run
      WHERE c.seq=(SELECT t.seq FROM event_targets t JOIN events e USING(seq)
        WHERE t.resource=? AND t.seq>? AND e.type GLOB 'resource.*' ORDER BY t.seq DESC LIMIT 1)",
            params![file, definition],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    db.execute(
        "INSERT INTO events(id,type,actor_id,created_ms) VALUES(?,'automation.process','system',?)",
        params![id("evt-", 12), at],
    )?;
    let seq = db.last_insert_rowid();
    let (root, depth) = cause.unwrap_or((seq, 0));
    let run = id("run-", 16);
    let item = json!({"id":file,"path":path,"folder":folder,"flag":flag,"content_revision":rev,
        "previous_revision":previous,"new":previous.is_none(),"kind":if previous.is_none(){"new"}else{"changed"}});
    db.execute(
        "INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status)
        VALUES(?,?,?,?,?,?,?,?,?,'pending')",
        params![
            run,
            seq,
            definition,
            resource,
            revision,
            handler,
            epoch,
            root,
            depth + 1
        ],
    )?;
    db.execute(
        "INSERT INTO processor_inputs VALUES(?,?,?,?,?)",
        params![run, file, flag, folder, item.to_string()],
    )?;
    Ok(true)
}

// Only the final Monty step stages the acknowledgement. It passes through
// normal optimistic validation, write grants, publication and attribution.
pub(super) fn acknowledge(tree: &mut Tree, item: &Value) -> Result<()> {
    let file = item["id"].as_str().ok_or_else(unavailable)?;
    let flag = item["flag"].as_str().ok_or_else(unavailable)?;
    let path = match tree.resolve(file) {
        Ok(p) => p,
        Err(e) if e.0 == 404 => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut node = tree.node(&path)?;
    if node.meta["flags"][flag]["revision"] != item["previous_revision"] {
        return Ok(());
    }
    node.meta["flags"][flag] =
        json!({"actor":tree.actor,"at":tree.at,"revision":item["content_revision"]});
    if node.meta.to_string().len() > 8192 {
        return Err(invalid("Metadata exceeds 8 KiB"));
    }
    tree.stage(&path, Some(node))
}

pub(super) fn failed(db: &Connection, job: &Job) -> Result<()> {
    db.execute(
        "UPDATE processor_work SET failed=?1 WHERE definition=?2 AND handler=?3
        AND file=(SELECT file FROM processor_inputs WHERE run=?1) AND EXISTS(
        SELECT 1 FROM processor_inputs i WHERE run=?1
        AND json_extract(i.input,'$.content_revision')=processor_work.revision
        AND json_extract(i.input,'$.previous_revision') IS processor_work.previous)",
        params![job.id, job.definition, job.handler],
    )?;
    Ok(())
}
