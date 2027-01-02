use super::*;
use commit::Effect;

#[derive(Clone)]
pub(super) struct Record {
    pub id: String,
    events: String,
    pub target: String,
    because: Option<String>,
}

impl Record {
    fn row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            target: r.get(1)?,
            because: r.get(2)?,
            events: r.get(3)?,
        })
    }
    fn value(&self, ting: &str) -> Value {
        json!({"ting":ting,"reference":format!("{ting}.{}",self.id),
            "id":self.id,"target":self.target,"events":self.events.split_terminator(',').collect::<Vec<_>>(),"because":self.because})
    }
    pub(super) fn apply(&self, tx: &Connection, actor: &str, at: i64, start: bool) -> Result<()> {
        let kind = if start {
            "subscription.started"
        } else {
            "subscription.ended"
        };
        tx.prepare_cached(
            "INSERT INTO events(id,type,actor_id,created_ms,resource_id) VALUES(?,?,?,?,?)",
        )?
        .execute(params![id("evt-", 12), kind, actor, at, self.target])?;
        let seq = tx.last_insert_rowid();
        let changed = if start {
            tx.prepare_cached(
                "INSERT INTO subscriptions(id,actor,target,glob,because,start_seq,filters)
                VALUES(?1,?2,?3,ting_is_glob(?3),?4,?5,?6)
                ON CONFLICT(actor,target,filters) WHERE end_seq IS NULL DO NOTHING",
            )?
            .execute(params![
                self.id,
                actor,
                self.target,
                self.because,
                seq,
                &self.events
            ])?
        } else {
            tx.prepare_cached(
                "UPDATE subscriptions SET end_seq=? WHERE id=? AND actor=? AND end_seq IS NULL",
            )?
            .execute(params![seq, self.id, actor])?
        };
        if changed == 0 {
            return Err(conflict("Subscription changed during execution. Retry"));
        }
        Ok(())
    }
}

enum Selector<'a> {
    Target(&'a str, &'a str),
    Id(&'a str),
}

impl Tree {
    // Subscription intervals are published at commit. For an in-script
    // listing apply starts and stops in order and resolve IDs after moves.
    pub(super) fn shell_subscriptions(&mut self, params: &api::Params) -> Result {
        self.subscription_snapshot
            .set(Some(Self::subscription_seq(&self.db)?));
        let matching = params
            .param("matching")
            .map(|s| self.resolve(s))
            .transpose()?;
        let mut live = Map::new();
        {
            let mut stmt = self.db.prepare_cached(
                "SELECT s.id,s.target,s.because,s.filters,e.created_ms FROM subscriptions s
                 JOIN events e ON e.seq=s.start_seq WHERE s.actor=? AND s.end_seq IS NULL LIMIT 8193")?;
            let mut rows = stmt.query([&self.actor])?;
            while let Some(row) = rows.next()? {
                let record = Record::row(row)?;
                live.insert(record.id.clone(), (record, Some(row.get::<_, i64>(4)?)));
            }
        }
        if live.len() > ITEMS {
            return Err(invalid("Too many subscriptions for a shell listing"));
        }
        for action in &self.actions {
            if let Effect::Subscription(r, on) = action {
                if *on {
                    live.insert(r.id.clone(), (r.clone(), None));
                } else {
                    live.remove(&r.id);
                }
            }
        }
        let mut items = vec![];
        for (r, at) in live.into_values() {
            let path = if r.target.starts_with('/') {
                None
            } else {
                match self.resolve(&r.target) {
                    Ok(p) => Some(p),
                    Err(Error(404, ..)) => None,
                    Err(e) => return Err(e),
                }
            };
            if let Some(target) = &matching {
                let matches = if r.target.starts_with('/') {
                    self.db.query_row(
                        "SELECT ting_match(?,?)",
                        params![r.target, target],
                        |row| row.get::<_, bool>(0),
                    )?
                } else {
                    path.as_ref() == Some(target)
                };
                if !matches {
                    continue;
                }
            }
            let mut v = r.value(&self.ting);
            v["path"] = json!(path);
            v["created_ms"] = json!(at);
            items.push(v);
        }
        items.sort_by(|a, b| a["target"].as_str().cmp(&b["target"].as_str()));
        params.page(&self.actor, items)
    }
    // Look through earlier actions in the same exec before consulting the snapshot.
    fn active_subscription(&self, selector: Selector<'_>) -> Result<Option<Record>> {
        for op in self.actions.iter().rev() {
            if let Effect::Subscription(r, on) = op
                && match selector {
                    Selector::Target(t, f) => t == r.target && f == r.events,
                    Selector::Id(id) => id == r.id,
                }
            {
                return Ok(on.then(|| r.clone()));
            }
        }
        let record=match selector{
            Selector::Target(target,filters)=>self.db.prepare_cached(
                "SELECT id,target,because,filters FROM subscriptions WHERE actor=? AND target=? AND filters=? AND end_seq IS NULL"
            )?.query_row(params![self.actor,target,filters],Record::row),
            Selector::Id(id)=>self.db.prepare_cached(
                "SELECT id,target,because,filters FROM subscriptions WHERE actor=? AND id=? AND end_seq IS NULL"
            )?.query_row(params![self.actor,id],Record::row),
        };
        Ok(record.optional()?)
    }
    // An owner has no subscription to remove. Say so when they name their resource.
    fn owner_rule_error(&mut self, name: &str) -> Result<()> {
        let Some(local) = self.local(name).ok() else {
            return Ok(());
        };
        let Some(target) = target_selector(local).ok() else {
            return Ok(());
        };
        let path = if target.starts_with('/') {
            Some(target.clone())
        } else {
            self.resolve(local).ok()
        };
        let owned = match path {
            Some(p) => self
                .get(&p)?
                .is_some_and(|n| n.meta["owner"].as_str() == Some(self.actor.as_str())),
            None => false,
        };
        let subscribed: bool = self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE actor=? AND target=? AND end_seq IS NULL)",
            )?
            .query_row(params![self.actor, target], |r| r.get(0))?;
        if owned && !subscribed {
            return Err(invalid(
                "Owner delivery is a system rule; transfer ownership to stop it. See skill connect.",
            ));
        }
        Ok(())
    }
    pub(super) fn change(&mut self, change: Subscription) -> Result {
        self.check_shared_effect()?;
        if self.readonly || !self.subscribe {
            return self.fail(
                "Changing subscriptions requires manage.subscriptions and writable execution",
            );
        }
        let (record, start) = match change {
            Subscription::Subscribe {
                target,
                because,
                events,
            } => {
                let events = normalize(events)?;
                if let Some(reason) = &because {
                    check_text(reason, 1024, "Reason")?;
                }
                let local = self.local(&target)?;
                let target = target_selector(local)?;
                if !target.starts_with('/') {
                    let p = self.resolve(local)?;
                    self.node(&p)?;
                }
                if let Some(r) = self.active_subscription(Selector::Target(&target, &events))? {
                    return Ok(r.value(&self.ting));
                }
                (
                    Record {
                        id: id("sub-", 12),
                        target,
                        events,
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
                    self.owner_rule_error(short)?;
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
        "SELECT id,target,because,filters FROM subscriptions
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
    // A combined result can outlive the first membership while waiting for
    // another origin. Pin epochs only when doing I/O, check them again as
    // one home decision before returning any private subscription text.
    let epochs = |db: &Connection| -> Result<Vec<String>> {
        auth::user(db, req)?;
        policy::require(sessions::resolve(db, req, false)?.0 == actor)?;
        let mut statement =
            db.prepare_cached("SELECT epoch FROM joined_tings WHERE ting_id=? AND agent_id=?")?;
        tings
            .iter()
            .map(|t| Ok(statement.query_row(params![t, actor], |r| r.get(0))?))
            .collect()
    };
    let baseline = if tings.iter().any(|t| app.links.is_linked(t)) {
        Some(epochs(&*app.db()?)?)
    } else {
        None
    };
    let mut items = vec![];
    for ting in &tings {
        if app.links.is_linked(ting) {
            items.extend(federation::operations::subscriptions(
                app, req, ting, matching,
            )?);
            continue;
        }
        let caller = TingCall::local(&*app.db()?, req, ting, actor)?;
        items.extend(source_subscriptions(app, &caller, matching)?);
    }
    if let Some(previous) = baseline
        && previous != epochs(&*app.db()?)?
    {
        return Err(conflict("Membership changed during listing"));
    }
    req.page(actor, items)
}
pub(crate) fn source_subscriptions(
    app: &App,
    caller: &TingCall,
    matching: Option<&str>,
) -> Result<Vec<Value>> {
    policy::require(caller.policy.actions.allows("resource.read"))?;
    let (actor, ting) = (&caller.actor, &caller.ting);
    let tree = Tree::admitted(app, caller, true)?;
    let mut items = Vec::new();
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
            "SELECT s.id,s.target,s.because,s.filters,r.path,e.created_ms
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
            if caller.authority.visiting() && items.len() >= 8192 {
                return Err(invalid(
                    "Too many subscriptions for a linked listing. Narrow the match",
                ));
            }
            let mut v = Record::row(row)?.value(ting);
            v["path"] = json!(row.get::<_, Option<String>>(4)?);
            v["created_ms"] = json!(row.get::<_, i64>(5)?);
            items.push(v);
        }
    }
    tree.db.execute_batch("ROLLBACK")?;
    app.workers.recycle(ting.clone(), tree.db);
    caller.check(&*app.db()?)?;
    Ok(items)
}

pub(super) fn normalize(events: Vec<String>) -> Result<String> {
    if events.len() > 32
        || events.iter().any(|e| {
            e.len() > 96
                || e.split('.').any(|s| {
                    s.is_empty()
                        || !s.bytes().all(|b| {
                            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'
                        })
                })
        })
    {
        return Err(invalid(
            "Expected up to 32 event categories or types such as resource or workflow.completed",
        ));
    }
    Ok(events
        .into_iter()
        .collect::<Set<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(","))
}
pub(super) fn accepts(filters: &str, kind: &str) -> bool {
    filters.is_empty()
        || filters
            .split(',')
            .any(|f| kind == f || kind.strip_prefix(f).is_some_and(|s| s.starts_with('.')))
}

pub(super) fn target_selector(local: &str) -> Result<String> {
    if valid(local, "res-", 8) {
        return Ok(local.into());
    }
    let path = clean(local)?;
    if virtual_path(&path) {
        return Err(invalid("Not a persistent resource"));
    }
    if path.contains(ops::META) {
        ops::pattern(&path)?;
    }
    Ok(path)
}

pub(super) fn release(db: &Connection, a: &str, at: i64) -> Result<()> {
    let mut q = db.prepare(
        "SELECT id,target,because,filters FROM subscriptions WHERE actor=? AND end_seq IS NULL",
    )?;
    let records = q
        .query_map([a], Record::row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for r in records {
        r.apply(db, a, at, false)?
    }
    Ok(())
}
