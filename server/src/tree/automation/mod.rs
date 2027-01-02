use super::*;
pub(super) mod actor;
pub(super) mod approval;
pub(super) mod calls;
mod cron;
mod parse;
mod processors;
mod queries;
mod timers;
const DIR: &str = "/.config/scripts/automations";
fn summary(doc: &str) -> &str {
    doc.split("\n\n").next().unwrap_or("").trim()
}
mod control;
mod inspect;
mod reminders;
pub(super) mod runtime;
mod worker;
pub(crate) use control::{release, request};
pub(super) use inspect::interests;
use parse::Module;
pub(super) use worker::Job;
pub(crate) use worker::Scheduler;

fn head(db: &Connection) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT coalesce(max(seq),0) FROM events")?
        .query_row([], |r| r.get(0))?)
}
fn engine(db: &Connection) -> Result<(i64, bool)> {
    Ok(db.query_row(
        "SELECT seq,running FROM engine ORDER BY seq DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}
pub(super) fn event(
    db: &Connection,
    kind: &str,
    actor: &str,
    resource: &str,
    path: &str,
    reason: &str,
) -> Result<i64> {
    db.execute(
        "INSERT INTO events(id,type,actor_id,created_ms,resource_id,tldr) VALUES(?,?,?,?,?,?)",
        params![id("evt-", 12), kind, actor, now(), resource, reason],
    )?;
    let seq = db.last_insert_rowid();
    db.execute(
        "INSERT INTO event_targets VALUES(?,?,?)",
        params![seq, resource, path],
    )?;
    Ok(seq)
}
pub(super) fn index_events(db: &Connection, before: i64) -> Result<Vec<String>> {
    db.prepare_cached(
        "INSERT INTO event_text(rowid,tldr,body)
        SELECT seq,tldr,body FROM events LEFT JOIN event_bodies ON event_seq=seq
        WHERE seq>? AND (tldr IS NOT NULL OR body IS NOT NULL) ORDER BY seq",
    )?
    .execute([before])?;
    commit::listeners(db, before)
}
fn publish(app: &App, ting: &str, listeners: Vec<String>) -> Result<()> {
    messages::published(app, ting, None, now())?;
    for actor in listeners {
        app.waits.wake(&actor)
    }
    app.live.ting(ting);
    app.automations.wake(app, ting);
    Ok(())
}

pub(super) struct Changes(Map<String, Option<Module>>);
impl Tree {
    // Parse on the request's snapshot, before acquiring the writer.
    pub(super) fn definitions(&self) -> Result<Changes> {
        let mut files = Map::new();
        for (p, n) in &self.staged {
            if parent(p) != DIR || !p.ends_with(".py") {
                continue;
            }
            let module = if let Some(n) = n
                && !n.dir()
                && n.meta["archived"] != true
            {
                if name(p) == ".py"
                    || n.file
                        .as_ref()
                        .is_none_or(|f| f.binary || f.size > FILE as u64)
                {
                    return Err(invalid(format!(
                        "{p}: expected named automation up to 64 KiB"
                    )));
                }
                let data = self.file(n)?.read(&self.blob_dir())?;
                Some(parse::parse(p, text(p, &data)?)?)
            } else {
                None
            };
            files.insert(p.clone(), module);
        }
        Ok(Changes(files))
    }
}
impl Changes {
    pub(super) fn install(&self, db: &Connection, actor: &str) -> Result<bool> {
        if self.0.is_empty() {
            return Ok(false);
        }
        let last = head(db)?;
        // A first installation has no earlier interval to replay.
        db.execute(
            "UPDATE automation_progress SET cursor=? WHERE NOT EXISTS(SELECT 1 FROM definitions)",
            [last],
        )?;
        // Close all old names before inserting new ones to support moves/swaps.
        for path in self.0.keys() {
            db.execute("DELETE FROM invalid_definitions WHERE path=?", [path])?;
            let name = name(path).strip_suffix(".py").unwrap();
            let was: Option<(String, bool)> = db
                .query_row(
                    "SELECT resource,enabled FROM definitions WHERE name=? AND end_seq IS NULL",
                    [name],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((rid, on)) = was {
                db.execute(
                    "UPDATE definitions SET end_seq=? WHERE name=? AND end_seq IS NULL",
                    params![last, name],
                )?;
                if on {
                    event(
                        db,
                        "automation.disabled",
                        actor,
                        &rid,
                        path,
                        "Definition changed or removed",
                    )?;
                }
            }
        }
        for (path, module) in &self.0 {
            let Some(m) = module else { continue };
            let n = Tree::lookup(db, path)?.ok_or_else(missing)?;
            let seq:i64=db.query_row("SELECT max(t.seq) FROM event_targets t JOIN events e USING(seq) WHERE t.resource=? AND e.type LIKE 'resource.%'",[&n.id],|r|r.get(0))?;
            install(db, &n, path, m, seq, actor)?;
        }
        let hooks:i64=db.query_row("SELECT (SELECT count(*) FROM definitions d JOIN hooks h ON h.definition=d.seq WHERE end_seq IS NULL) + (SELECT count(*) FROM definitions d JOIN schedules s ON s.definition=d.seq WHERE end_seq IS NULL) + (SELECT count(*) FROM definitions d JOIN handlers h ON d.seq=h.definition WHERE end_seq IS NULL AND h.flag IS NOT NULL)",[],|r|r.get(0))?;
        if hooks > 512 {
            return Err(invalid("At most 512 automation subscriptions per ting"));
        }
        Ok(true)
    }
}
fn install(db: &Connection, n: &Node, path: &str, m: &Module, seq: i64, actor: &str) -> Result<()> {
    let name = name(path).strip_suffix(".py").unwrap();
    db.execute("INSERT INTO definitions(seq,resource,revision,name,description,enabled,actor,at,reason,grants)
        VALUES(?,?,?,?,?,0,?,?,'New revision requires enable','{}')",params![seq,n.id,n.rev,name,m.doc,actor,now()])?;
    hooks(db, seq, m)
}
fn hooks(db: &Connection, seq: i64, m: &Module) -> Result<()> {
    for (handler, (mode, group)) in &m.concurrency {
        db.execute(
            "INSERT OR REPLACE INTO policies(definition,handler,group_by) VALUES(?,?,?)",
            params![seq, handler, group],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO handlers(definition,handler,concurrency) VALUES(?,?,?)",
            params![seq, handler, mode],
        )?;
    }
    for p in &m.processors {
        db.execute(
            "INSERT OR REPLACE INTO policies VALUES(?,?,?,?,?,?,?,?)",
            params![
                seq,
                p.handler,
                p.group,
                p.source,
                p.count,
                p.bytes,
                p.wait,
                p.exclude_self
            ],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO handlers VALUES(?,?,?,?,?,?,?)",
            params![
                seq,
                p.handler,
                p.concurrency,
                p.target,
                p.flag,
                p.order,
                p.on_failure
            ],
        )?;
    }
    for s in &m.schedules {
        s.install(db, seq)?;
    }
    for h in &m.hooks {
        db.execute(
            "INSERT INTO hooks VALUES(?,?,?,?,?,?,?)",
            params![
                seq,
                h.handler,
                h.description,
                h.target,
                h.filters,
                h.because,
                h.exclude_self
            ],
        )?;
    }
    Ok(())
}
fn filters(s: String) -> Vec<String> {
    s.split_terminator(',').map(String::from).collect()
}

// Rebuild derived monitors from source without changing the activation,
// checkpoint or run receipts. Legacy files have no unattended authority.
fn rebuild(db: &Connection) -> Result<()> {
    let paths = strings(
        db,
        "SELECT path FROM resources WHERE parent=? AND content_rev IS NOT NULL AND path GLOB '*.py' ORDER BY path",
        [DIR],
    )?;
    db.execute("DELETE FROM invalid_definitions", [])?;
    for path in paths {
        let n = Tree::lookup(db, &path)?.ok_or_else(missing)?;
        if n.meta["archived"] == true {
            continue;
        }
        let existing: Option<i64> = db
            .query_row(
                "SELECT seq FROM definitions WHERE resource=? AND end_seq IS NULL",
                [&n.id],
                |r| r.get(0),
            )
            .optional()?;
        let file = Tree::file_at(db, &n)?;
        let module = file
            .inline()
            .ok_or_else(|| invalid("Expected an inline text file up to 64 KiB"))
            .and_then(|source| parse::parse(&path, source));
        match module {
            Ok(m) if let Some(seq) = existing => {
                db.execute("DELETE FROM hooks WHERE definition=?", [seq])?;
                hooks(db, seq, &m)?;
            }
            Ok(m) => {
                let seq=db.query_row("SELECT max(t.seq) FROM event_targets t JOIN events e USING(seq) WHERE t.resource=? AND e.type LIKE 'resource.%'",[&n.id],|r|r.get(0))?;
                install(db, &n, &path, &m, seq, "system")?;
            }
            Err(e) => {
                db.execute(
                    "INSERT INTO invalid_definitions VALUES(?,?)",
                    params![path, e.2],
                )?;
                if let Some(seq) = existing {
                    db.execute(
                        "UPDATE definitions SET enabled=0,reason='Invalid definition' WHERE seq=?",
                        [seq],
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
