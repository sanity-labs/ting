use super::*;
use commit::Effect;

#[derive(Clone)]
pub(super) struct Record {
    id: String,
    pub target: String,
    because: Option<String>,
}

impl Record {
    fn row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            target: r.get(1)?,
            because: r.get(2)?,
        })
    }
    fn value(&self, ting: &str) -> Value {
        json!({"ting":ting,"reference":format!("{ting}.{}",self.id),
            "id":self.id,"target":self.target,"because":self.because})
    }
    pub(super) fn apply(&self, tx: &Connection, actor: &str, at: i64, start: bool) -> Result<()> {
        let kind = if start {
            "subscription.started"
        } else {
            "subscription.ended"
        };
        tx.execute(
            "INSERT INTO events(id,type,actor_id,created_ms,resource_id) VALUES(?,?,?,?,?)",
            params![id("evt-", 12), kind, actor, at, self.target],
        )?;
        let seq = tx.last_insert_rowid();
        let changed = if start {
            tx.execute(
                "INSERT INTO subscriptions(id,actor,target,glob,because,start_seq)
                VALUES(?1,?2,?3,ting_is_glob(?3),?4,?5)
                ON CONFLICT(actor,target) WHERE end_seq IS NULL DO NOTHING",
                params![self.id, actor, self.target, self.because, seq],
            )?
        } else {
            tx.execute(
                "UPDATE subscriptions SET end_seq=? WHERE id=? AND actor=? AND end_seq IS NULL",
                params![seq, self.id, actor],
            )?
        };
        if changed == 0 {
            return Err(conflict("Subscription changed during execution. Retry"));
        }
        Ok(())
    }
}

enum Selector<'a> {
    Target(&'a str),
    Id(&'a str),
}

impl Tree {
    // Look through earlier actions in the same exec before consulting the snapshot.
    fn active_subscription(&self, selector: Selector<'_>) -> Result<Option<Record>> {
        for op in self.actions.iter().rev() {
            if let Effect::Subscription(r, on) = op
                && match selector {
                    Selector::Target(t) => t == r.target,
                    Selector::Id(id) => id == r.id,
                }
            {
                return Ok(on.then(|| r.clone()));
            }
        }
        let (sql, key) = match selector {
            Selector::Target(target) => (
                "SELECT id,target,because FROM subscriptions WHERE actor=? AND target=? AND end_seq IS NULL",
                target,
            ),
            Selector::Id(id) => (
                "SELECT id,target,because FROM subscriptions WHERE actor=? AND id=? AND end_seq IS NULL",
                id,
            ),
        };
        Ok(self
            .db
            .prepare_cached(sql)?
            .query_row(params![self.actor, key], Record::row)
            .optional()?)
    }
    pub(super) fn change(&mut self, change: Subscription) -> Result {
        if self.readonly || !self.subscribe {
            return self.fail(
                "Changing subscriptions requires manage.subscriptions and writable execution",
            );
        }
        let (record, start) = match change {
            Subscription::Subscribe { target, because } => {
                if let Some(reason) = &because {
                    check_text(reason, 1024, "Reason")?;
                }
                let local = self.local(&target)?;
                let target = if local.starts_with('/') {
                    let path = clean(local)?;
                    if virtual_path(&path) {
                        return Err(invalid("Not a persistent resource"));
                    }
                    if path.contains(ops::META) {
                        ops::pattern(&path)?;
                    }
                    path
                } else {
                    let p = self.resolve(local)?;
                    self.node(&p)?;
                    local.to_owned()
                };
                if let Some(r) = self.active_subscription(Selector::Target(&target))? {
                    return Ok(r.value(&self.ting));
                }
                (
                    Record {
                        id: id("sub-", 12),
                        target,
                        because,
                    },
                    true,
                )
            }
            Subscription::Unsubscribe { id } => {
                let short = if let Some((ting, short)) = id.split_once('.') {
                    self.check_ting(ting)?;
                    short
                } else {
                    &id
                };
                if !valid(short, "sub-", 12) {
                    return Err(invalid(
                        "Expected a subscription ID from ting feed subscriptions",
                    ));
                }
                (
                    self.active_subscription(Selector::Id(short))?
                        .ok_or_else(missing)?,
                    false,
                )
            }
        };
        let mut out = record.value(&self.ting);
        if !start {
            out["unsubscribed"] = json!(true);
        }
        self.actions.push(Effect::Subscription(record, start));
        Ok(out)
    }
}

// Historical lookup only uses the IDs copied into this actor's feed.
pub fn explanation(db: &Connection, actor: &str, ting: &str, ids: &str) -> Result {
    let mut q = db.prepare_cached(
        "SELECT id,target,because FROM subscriptions
        WHERE actor=? AND id IN (SELECT value FROM json_each(?)) ORDER BY start_seq",
    )?;
    let rows = q.query_map(params![actor, ids], Record::row)?;
    let mut result = vec![];
    for row in rows {
        result.push(row?.value(ting));
    }
    let workflows = strings(
        db,
        "SELECT DISTINCT value FROM json_each(?) WHERE value GLOB 'wf-*' ORDER BY value",
        [ids],
    )?;
    if !workflows.is_empty() {
        result.push(json!({"id":"system","workflows":workflows,"because":format!("Assigned to {}",workflows.join(", "))}));
    }
    Ok(Value::Array(result))
}

pub fn list(app: &App, req: &Call, actor: &str) -> Result {
    policy::require(req.auth.policy.actions.allows("resource.read"))?;
    let matching = req.param("matching");
    let tings = sessions::feed_tings(app, req, actor, matching.and_then(qualifier))?;
    let mut items = vec![];
    for ting in tings {
        let tree = Tree::open(app, req, &ting, actor, true)?;
        let target = matching
            .map(|s| {
                let local = tree.local(s)?;
                if local.starts_with('/') {
                    return clean(local);
                }
                if !valid(local, "res-", 8) {
                    return Err(invalid("Expected an absolute path or resource ID"));
                }
                Ok(local.to_owned())
            })
            .transpose()?;
        {
            let mut q = tree.db.prepare_cached(
                "SELECT s.id,s.target,s.because,r.path,e.created_ms
                FROM subscriptions s JOIN events e ON e.seq=s.start_seq
                LEFT JOIN resources r ON r.id=s.target
                LEFT JOIN resources current ON current.id=?2
                WHERE s.actor=?1 AND s.end_seq IS NULL
                AND (?2 IS NULL OR r.path=coalesce(current.path,?2)
                    OR (s.target LIKE '/%' AND ting_match(s.target,coalesce(current.path,?2))))
                ORDER BY s.target",
            )?;
            let mut rows = q.query(params![actor, target])?;
            while let Some(row) = rows.next()? {
                let mut v = Record::row(row)?.value(&ting);
                v["path"] = json!(row.get::<_, Option<String>>(3)?);
                v["created_ms"] = json!(row.get::<_, i64>(4)?);
                items.push(v);
            }
        }
        tree.db.execute_batch("ROLLBACK")?;
        app.workers.recycle(ting.clone(), tree.db);
        access(&*app.db()?, req, &ting, actor)?;
    }
    req.page(actor, items)
}

pub(super) fn release(db: &Connection, a: &str, at: i64) -> Result<()> {
    let mut q = db
        .prepare("SELECT id,target,because FROM subscriptions WHERE actor=? AND end_seq IS NULL")?;
    let records = q
        .query_map([a], Record::row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for r in records {
        r.apply(db, a, at, false)?
    }
    Ok(())
}
