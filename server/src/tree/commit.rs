use super::*;

pub(super) enum Origin<'a> {
    Request(&'a Call),
    Automation(&'a automation::Job),
}

pub(super) enum Effect {
    MessageFlag {
        resource: String,
        message: i64,
        name: String,
        clear: bool,
        expected: i64,
    },
    Subscription(subscriptions::Record, bool),
    Send {
        mid: String,
        once: Option<String>,
        data: Option<String>,
        direct: Set<String>,
        owners: Map<String, String>,
        resources: Set<String>,
        paths: Map<String, String>,
        tldr: String,
        body: Option<String>,
        thread: String,
        reply: Option<String>,
    },
    Restore(String),
    Stage {
        project: String,
        key: String,
        workflow: String,
    },
    Gate {
        project: String,
        key: String,
        previous: Option<String>,
        ready: bool,
        run: String,
    },
    Workflow(Box<workflow::Record>),
}

fn target(tx: &Connection, seq: i64, n: &Node, p: &str) -> Result<()> {
    tx.execute(
        "INSERT OR IGNORE INTO event_targets VALUES(?,?,?)",
        params![seq, n.id, p],
    )?;
    Ok(())
}
fn change(
    tx: &Connection,
    a: &str,
    at: i64,
    n: &Node,
    p: &str,
    kind: &str,
    old: Option<&str>,
) -> Result<()> {
    let summary = match old {
        Some(from) => format!("{kind} {from} → {p}"),
        None => format!("{kind} {p}"),
    };
    tx.execute(
        "INSERT INTO events(id,type,actor_id,created_ms,resource_id,tldr) VALUES(?,?,?,?,?,?)",
        params![id("evt-", 12), kind, a, at, n.id, summary],
    )?;
    let seq = tx.last_insert_rowid();
    target(tx, seq, n, p)?;
    if let Some(from) = old {
        target(tx, seq, n, from)?
    }
    Ok(())
}
fn index(tx: &Connection, n: &Node, p: &str) -> Result<()> {
    let fields = &n.meta["fields"];
    tx.execute(
        "INSERT INTO documents(rowid,name,title,description,content)
        SELECT r.rowid,?,?,?,v.content FROM resources r LEFT JOIN versions v
            ON r.id=v.id AND r.content_rev=v.revision WHERE r.id=?",
        params![
            name(p),
            fields["title"].as_str(),
            fields["description"].as_str(),
            n.id
        ],
    )?;
    Ok(())
}
fn expire(tx: &Connection, id: &str, at: i64) -> Result<()> {
    tx.execute(
        "UPDATE versions SET expires=? WHERE id=? AND expires IS NULL",
        params![at, id],
    )?;
    Ok(())
}

impl Tree {
    // Only the net change matters. Recovering old content explicitly always
    // creates a version, even if its bytes already match the current file.
    fn reduce(&mut self) -> Result<()> {
        for (p, mut new) in std::mem::take(&mut self.staged) {
            if virtual_path(&p) {
                continue;
            }
            let old = self.original(&p)?;
            if let (Some(o), Some(n)) = (&old, &new)
                && o.id == n.id
                && o.meta == n.meta
                && o.file.as_ref().map(|f| &f.digest) == n.file.as_ref().map(|f| &f.digest)
                && !self
                    .actions
                    .iter()
                    .any(|e| matches!(e, Effect::Restore(i) if *i==n.id))
            {
                continue;
            }
            if old.is_none() && new.is_none() {
                continue;
            }
            if let Some(file) = new.as_mut().and_then(|n| n.file.as_mut()) {
                file.install(&self.blob_dir())?;
            }
            self.staged.insert(p, new);
        }
        Ok(())
    }
    pub(super) fn validate(&self, tx: &Connection) -> Result<()> {
        self.workflow_reads.validate(self, tx)?;
        if let Some(head) = self.event_snapshot
            && head != Self::event_head(tx)?
        {
            return Err(conflict("Events changed during execution. Retry"));
        }
        if let Some(base) = self.subscription_snapshot.get()
            && base != Self::subscription_seq(tx)?
        {
            return Err(conflict("Subscriptions changed during execution"));
        }
        if self.paths.is_empty() && self.dirs.is_empty() && self.scopes.is_empty() {
            return Ok(());
        }
        // Validate both path bindings on a move, including the vacated name.
        let mut q = tx.prepare_cached(
            "SELECT path,resource,commit_seq AS revision,actor,created,seq FROM changes JOIN commits ON seq=commit_seq
             WHERE commit_seq>?1 AND path IS NOT NULL
             UNION ALL
             SELECT old_path,resource,NULL,actor,created,seq FROM changes JOIN commits ON seq=commit_seq
             WHERE commit_seq>?1 AND old_path IS NOT NULL AND old_path IS NOT path
             ORDER BY seq DESC, revision DESC LIMIT 32769")?;
        let mut rows = q.query([self.base])?;
        let mut conflicts = Map::new();
        let mut count = 0;
        while let Some(r) = rows.next()? {
            count += 1;
            if count > 32768 {
                return Err(conflict(
                    "Too many changes to validate. Retry the operation.",
                ));
            }
            let p: String = r.get(0)?;
            if self.paths.contains(&p)
                || self.dirs.contains(parent(&p))
                || self.scopes.iter().any(|scope| below(&p, scope))
            {
                let rev: Option<i64> = r.get(2)?;
                let actor: String = r.get(3)?;
                let details = json!({"path":p,"resource":r.get::<_,String>(1)?,"revision":rev,"expected":self.observed.get(&p).copied().flatten(),"time":r.get::<_,i64>(4)?,
                    "actor":(self.policy.users.allows(&actor)||actor==self.actor).then_some(actor)});
                conflicts.entry(p).or_insert(details);
            }
        }
        if !conflicts.is_empty() {
            return Err(Error(
                409,
                "edit_conflict",
                json!(conflicts.into_values().collect::<Vec<_>>()).to_string(),
            ));
        }
        Ok(())
    }
    fn publish(&self, tx: &Connection, at: i64, seq: i64) -> Result<()> {
        let expiry = at + self.app.retention;
        let a = &self.actor;
        let mut old = Map::new();
        let kept: Set<_> = self.staged.values().flatten().map(|n| &n.id).collect();
        // Remove old bindings first so swaps and directory moves are atomic.
        for p in self.staged.keys() {
            if let Some(n) = Self::lookup(tx, p)? {
                tx.execute(
                    "DELETE FROM documents WHERE rowid=(SELECT rowid FROM resources WHERE id=?)",
                    [&n.id],
                )?;
                tx.execute("DELETE FROM resources WHERE id=?", [&n.id])?;
                if !kept.contains(&n.id) {
                    let active = tx
                        .prepare_cached(
                            "SELECT id FROM workflow_versions
                         WHERE resource=? AND next_seq IS NULL AND NOT terminal",
                        )?
                        .query_row([&n.id], |r| r.get::<_, String>(0))
                        .optional()?;
                    if let Some(wf) = active {
                        return Err(conflict(&format!("Finish {wf} before removing {p}")));
                    }
                    tx.execute(
                        "INSERT INTO deleted VALUES(?,?,?,?,?,?)",
                        params![n.id, seq, at, p, n.meta.to_string(), n.created],
                    )?;
                    expire(tx, &n.id, expiry)?;
                    change(tx, a, at, &n, p, "resource.deleted", None)?;
                    tx.execute(
                        "INSERT INTO changes VALUES(?,?,?,NULL,?)",
                        params![seq, n.id, p, n.dir()],
                    )?;
                }
                old.insert(n.id.clone(), (p.as_str(), n));
            }
        }
        for (p, new) in &self.staged {
            let Some(n) = new else { continue };
            let before = old.get(&n.id);
            if let Some((_, prior)) = before
                && prior.meta["flags"] != n.meta["flags"]
            {
                let names = [&prior.meta, &n.meta]
                    .into_iter()
                    .filter_map(|m| m["flags"].as_object())
                    .flat_map(|m| m.keys())
                    .collect::<Set<_>>();
                for key in names {
                    let prev = &prior.meta["flags"][key];
                    let next = &n.meta["flags"][key];
                    if prev != next {
                        let rev = if next.is_null() {
                            &prev["revision"]
                        } else {
                            &next["revision"]
                        };
                        tx.prepare_cached("INSERT INTO flag_history VALUES(?,?,?,?,?,?,?)")?
                            .execute(params![
                                n.id,
                                rev.as_i64(),
                                key,
                                a,
                                at,
                                next.is_null(),
                                seq
                            ])?;
                    }
                }
            }
            let data = n.file.as_ref().and_then(FileData::inline);
            let restored = self
                .actions
                .iter()
                .any(|e| matches!(e,Effect::Restore(i) if *i==n.id));
            if restored {
                let removed = tx.execute(
                    "DELETE FROM deleted WHERE id=? AND revision=?",
                    params![n.id, n.rev],
                )?;
                if before.is_none() && removed != 1 {
                    return Err(conflict("Resource already restored"));
                }
            }
            let mut revision = None;
            if let Some(file) = &n.file {
                if let Some((_, old)) = before
                    && !restored
                    && old.file.as_ref().is_some_and(|f| f.digest == file.digest)
                {
                    revision = old.content_rev;
                } else {
                    expire(tx, &n.id, expiry)?;
                    tx.execute("INSERT INTO versions(id,revision,content,size,digest,binary) VALUES(?,?,?,?,?,?)",
                        params![n.id,seq,data,file.size,file.digest,file.binary])?;
                    revision = Some(seq);
                }
            }
            tx.execute(
                "INSERT INTO resources VALUES(?,?,?,?,?,?,?,?,?)",
                params![
                    n.id,
                    p,
                    if p == "/" { "" } else { parent(p) },
                    seq,
                    at,
                    a,
                    n.meta.to_string(),
                    revision,
                    if before.is_none() && !restored {
                        at
                    } else {
                        n.created
                    }
                ],
            )?;
            tx.execute(
                "INSERT INTO changes VALUES(?,?,?,?,?)",
                params![seq, n.id, before.map(|b| b.0), p, n.dir()],
            )?;
            index(tx, n, p)?;
            let moved = before.map(|b| b.0).filter(|old| *old != p);
            let kind = if n.meta["archived"] == true {
                "resource.archived"
            } else if restored {
                "resource.restored"
            } else if before.is_none() {
                "resource.created"
            } else if moved.is_some() {
                "resource.moved"
            } else {
                "resource.updated"
            };
            change(tx, a, at, n, p, kind, moved)?;
        }
        for (p, n) in &self.staged {
            if !n.as_ref().is_some_and(|v| v.meta["archived"] == true) {
                continue;
            }
            let active = tx
                .query_row(
                    "SELECT w.id FROM workflow_versions w JOIN resources r ON r.id=w.resource
                 WHERE w.next_seq IS NULL AND NOT w.terminal
                 AND (r.path=?1 OR substr(r.path,1,length(?2))=?2) LIMIT 1",
                    params![p, child(p, "")],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            if let Some(wf) = active {
                return Err(conflict(&format!("Finish {wf} before archiving {p}")));
            }
        }
        tx.execute("UPDATE versions SET content=NULL,retained=0 WHERE rowid IN (SELECT rowid FROM versions WHERE expires<=? AND retained=1 LIMIT 256)",[at])?;
        Ok(())
    }
    fn effects(&self, tx: &Connection, reg: &Connection, at: i64) -> Result<()> {
        for op in &self.actions {
            match op {
                Effect::MessageFlag {
                    resource,
                    message,
                    name,
                    clear,
                    expected,
                } => {
                    let path = Self::live(tx, resource)?;
                    let latest = messages::flag_position(tx, *message, resource, name)?;
                    if latest != *expected {
                        return Err(invalid(
                            "Message flag conflict. Flag changed during processing. Inspect the post before retrying",
                        ));
                    }
                    let seq = automation::event(
                        tx,
                        if *clear { "flag.cleared" } else { "flag.set" },
                        &self.actor,
                        resource,
                        &path,
                        &format!("{name} on message at sequence {message}"),
                    )?;
                    tx.execute(
                        "INSERT INTO message_flags VALUES(?,?,?,?,?)",
                        params![seq, resource, message, name, clear],
                    )?;
                }
                Effect::Restore(_) => {}
                Effect::Stage {
                    project,
                    key,
                    workflow,
                } => {
                    if tx.execute(
                        "INSERT OR IGNORE INTO stages VALUES(?,?,?)",
                        params![project, key, workflow],
                    )? != 1
                    {
                        return Err(conflict("Workflow stage already started"));
                    }
                }
                Effect::Gate {
                    project,
                    key,
                    previous,
                    ready,
                    run,
                } => {
                    let seen = tx
                        .query_row(
                            "SELECT run FROM gates WHERE project=? AND gate=?",
                            params![project, key],
                            |r| r.get::<_, String>(0),
                        )
                        .optional()?;
                    if &seen != previous {
                        return Err(conflict("Gate changed during execution"));
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO gates VALUES(?,?,?,?)",
                        params![project, key, ready, run],
                    )?;
                }
                Effect::Workflow(record) => record.apply(tx, &self.actor, at)?,
                Effect::Subscription(record, on) => {
                    if *on && !record.target.starts_with('/') {
                        Self::live(tx, &record.target)?;
                    }
                    record.apply(tx, &self.actor, at, *on)?;
                }
                Effect::Send {
                    mid,
                    once,
                    data,
                    direct,
                    owners,
                    resources,
                    paths,
                    tldr,
                    body,
                    thread,
                    reply,
                } => {
                    if let Some(key)=once && tx.execute("INSERT INTO sent_once(sender,key,message) VALUES(?,?,?) ON CONFLICT(sender,key) DO NOTHING", params![self.actor,key,mid])?==0 {
                        return Err(conflict("Message already sent for this key"));
                    }
                    tx.prepare_cached(
                        "INSERT INTO events(id,type,actor_id,created_ms,thread_id,reply_to,tldr,resource_id)
                         VALUES(?,'message',?,?,?,?,?,?)"
                    )?.execute(params![mid, self.actor, at, thread, reply, tldr, resources.first()])?;
                    let seq = tx.last_insert_rowid();
                    if let Some(data) = data {
                        tx.execute("INSERT INTO message_data VALUES(?,?)", params![seq, data])?;
                    }
                    for actor in direct {
                        // A joined member is reachable at once and the message waits
                        // in its feed. Non-members, including actors who left,
                        // and closed actors are refused.
                        self.require_member(reg, actor)?;
                        tx.prepare_cached(
                            "INSERT INTO event_recipients(event_seq,actor_id) VALUES(?,?)",
                        )?
                        .execute(params![seq, actor])?;
                    }
                    for (actor, via) in owners {
                        // An owner who left meanwhile is skipped, not an error.
                        // The rule keeps the target that qualified at send time.
                        // The receipt counted this owner, so a change of membership
                        // since then is a conflict the sender can retry.
                        if !self.current_member(reg, actor) {
                            return Err(Error(
                                409,
                                "conflict",
                                format!(
                                    "{actor} left before the message was published. Retry the send."
                                ),
                            ));
                        }
                        tx.prepare_cached(
                            "INSERT OR IGNORE INTO event_recipients(event_seq,actor_id,rule) VALUES(?,?,?)",
                        )?
                        .execute(params![seq, actor, format!("owner:{via}")])?;
                    }
                    for rid in resources {
                        // Validate existence, but publish at the path the sender
                        // addressed, which is also what the receipt matched.
                        let live = Self::live(tx, rid)?;
                        let p = paths.get(rid).cloned().unwrap_or(live);
                        tx.prepare_cached("INSERT INTO event_targets VALUES(?,?,?)")?
                            .execute(params![seq, rid, p])?;
                    }
                    if let Some(body) = body {
                        tx.prepare_cached("INSERT INTO event_bodies(event_seq,body) VALUES(?,?)")?
                            .execute(params![seq, body])?;
                    }
                }
            }
        }
        Ok(())
    }
    pub(super) fn live(tx: &Connection, rid: &str) -> Result<String> {
        let p: String = tx
            .query_row("SELECT path FROM resources WHERE id=?", [rid], |r| r.get(0))
            .map_err(|_| conflict("A staged target disappeared"))?;
        let mut ancestor = p.as_str();
        loop {
            if Self::lookup(tx, ancestor)?.is_some_and(|n| n.meta["archived"] == true) {
                return Err(conflict("Target archived"));
            }
            if ancestor == "/" {
                break;
            }
            ancestor = parent(ancestor);
        }
        Ok(p)
    }

    pub(super) fn receipt(&self, db: &Connection, req: &Call) -> Result<Option<Value>> {
        if req.key.is_empty() {
            return Ok(None);
        }
        let found = db
            .prepare_cached("SELECT digest,receipt FROM commits WHERE actor=? AND request=?")?
            .query_row(params![self.actor, req.key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?;
        if let Some((digest, result)) = found {
            if digest != self.digest(req) {
                return Err(conflict(
                    "Request key reused with different content or credentials",
                ));
            }
            return Ok(Some(
                serde_json::from_str(&result).map_err(|_| unavailable())?,
            ));
        }
        Ok(None)
    }
    fn digest(&self, req: &Call) -> String {
        if let Some(digest) = &req.digest {
            return digest.clone();
        }
        if req.method == "POST"
            && matches!(
                req.path.split('/').collect::<Vec<_>>().as_slice(),
                ["tings", _, "files"]
            )
        {
            return hex(&hash(
                &json!([
                    "files",
                    req.method,
                    req.path,
                    req.body,
                    hex(&hash(&req.token))
                ])
                .to_string(),
            ));
        }
        hex(&hash(
            &json!([req.path, req.body, hex(&hash(&req.token))]).to_string(),
        ))
    }
    pub(super) fn finish(&mut self, req: &Call, out: Value) -> Result {
        self.commit(Origin::Request(req), out)
    }
    pub(super) fn commit(&mut self, origin: Origin<'_>, mut out: Value) -> Result {
        if let Some(err) = &self.failed {
            return Err(invalid(err));
        }
        let (req, job) = match origin {
            Origin::Request(r) => (Some(r), None),
            Origin::Automation(j) => (None, Some(j)),
        };
        self.reduce()?;
        if let Some(job) = job {
            job.protect_prompts(&self.staged)?;
        }
        self.validate_model_roles()?;
        let definitions = self.definitions()?;
        // End the snapshot before taking the writer or reusing the reader.
        self.db.execute_batch("ROLLBACK")?;
        let transfer_commit = req.is_some_and(|r| {
            r.method == "POST"
                && matches!(
                    r.path.split('/').collect::<Vec<_>>().as_slice(),
                    ["tings", _, "transfers", _, "commit"]
                )
        });
        if let Some(req) = req
            && self.actions.is_empty()
            && self.staged.is_empty()
            && !transfer_commit
        {
            access(&*self.app.db()?, req, &self.ting, &self.actor)?;
            return Ok(out);
        }
        if self.readonly {
            return Err(invalid("Read-only execution"));
        }
        let key = req.filter(|r| !r.key.is_empty()).map(|r| &r.key);
        let digest = req.filter(|_| key.is_some()).map(|r| self.digest(r));
        let message = req.and_then(|r| r.body["message"].as_str());
        if let Some(m) = message {
            check_text(m, 1024, "Commit message")?;
        }
        let is_send = self
            .actions
            .iter()
            .any(|a| matches!(a, Effect::Send { .. }));
        let notify = job.is_some()
            || is_send
            || !self.staged.is_empty()
            || self
                .actions
                .iter()
                .any(|e| matches!(e, Effect::Workflow(_) | Effect::MessageFlag { .. }));
        self.app.workers.run(&self.ting, |db| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if let Some(req) = req
                && let Some(saved) = self.receipt(&tx, req)?
            {
                return Ok(saved);
            }
            if let Some(job) = job {
                job.check(&tx)?;
            }
            self.validate(&tx)?;
            self.enforce_structure(&tx, &mut out)?;
            let at = now();
            let cid = id("cmt-", 12);
            out["commit"] = json!(cid);
            tx.prepare_cached(
                "INSERT INTO commits(id,actor,created,message,request,digest,receipt)
                 VALUES(?,?,?,?,?,?,?)",
            )?
            .execute(params![
                cid,
                self.actor,
                at,
                message,
                key,
                digest,
                key.filter(|_| self.staged.is_empty())
                    .map(|_| out.to_string())
            ])?;
            let seq = tx.last_insert_rowid();
            let before = if notify {
                Some(
                    tx.prepare_cached("SELECT coalesce(max(seq),0) FROM events")?
                        .query_row([], |r| r.get::<_, i64>(0))?,
                )
            } else {
                None
            };
            if !self.staged.is_empty() {
                self.publish(&tx, at, seq)?;
                // Only the writer knows the final sequence. Never guess a
                // future version from the reader's snapshot.
                out["version"] = json!(seq);
                if out.get("revision").is_some() {
                    out["revision"] = json!(seq);
                    if out.get("updated_ms").is_some() {
                        out["updated_ms"] = json!(at);
                    }
                }
                if let Some(files) = out.get_mut("files").and_then(Value::as_array_mut) {
                    for file in files {
                        if file["path"]
                            .as_str()
                            .is_some_and(|p| self.staged.contains_key(p))
                        {
                            file["revision"] = json!(seq);
                        }
                    }
                }
                if key.is_some() {
                    tx.execute(
                        "UPDATE commits SET receipt=? WHERE seq=?",
                        params![out.to_string(), seq],
                    )?;
                }
            }
            let changed = definitions.install(&tx, &self.actor)?;
            if !self.staged.is_empty() {
                automation::approval::invalidate(&tx, Some(&self.staged))?;
                // A handler cannot replace an approved prompt, even outside /.config.
                if let Some(job) = job {
                    job.check(&tx)?;
                }
            }
            // Keep the shared registry unlocked during tree and index work.
            let reg = self.app.db()?;
            if let Some(req) = req {
                access(&reg, req, &self.ting, &self.actor)?;
            }
            for actor in &self.addressed {
                self.check_actor(&reg, actor)?;
            }
            self.effects(&tx, &reg, at)?;
            drop(reg);
            if let Some(job) = job {
                job.complete(
                    &tx,
                    before.unwrap(),
                    self.base,
                    &out,
                    self.boundary.as_ref(),
                )?;
            }
            let wake = match before {
                Some(seq) => automation::index_events(&tx, seq)?,
                None => vec![],
            };
            // Linearize addressing and publication with dismissal and permanent closure.
            let reg = self.app.db()?;
            match origin {
                Origin::Request(r) => {
                    auth::user(&reg, r)?;
                    identity::live(&reg, &self.actor)?;
                }
                Origin::Automation(job) => job.authorize(&reg, &self.ting)?,
            }
            for actor in &self.addressed {
                identity::live(&reg, actor)?
            }
            for action in &self.actions {
                if let Effect::Send { direct, .. } = action {
                    for a in direct {
                        identity::available(&reg, a)?
                    }
                }
            }
            tx.commit()?;
            if changed {
                automation::actor::project(&reg, db, &self.ting)?;
            }
            drop(reg);
            if changed {
                self.app.automations.arm(&self.ting);
            }
            if notify {
                self.app.automations.wake(&self.app, &self.ting);
                messages::published(
                    &self.app,
                    &self.ting,
                    (is_send && job.is_none()).then_some(self.actor.as_str()),
                    at,
                )?;
                for actor in wake {
                    self.app.waits.wake(&actor);
                }
            }
            self.app.live.ting(&self.ting);
            Ok(out)
        })
    }
}

// IDs and literal paths share an index. Only patterns need to match paths.
// Deduplicate after the range scans to avoid a full scan in actor order.
// Replay checks subscriptions at the event sequence.
pub(super) fn listeners(db: &Connection, after: i64) -> Result<Vec<String>> {
    // An actor's own events are never pushed back, so they do not wake it.
    // Other side effects (automations, workflows) are unaffected.
    strings(
        db,
        "SELECT DISTINCT actor_id FROM (
         SELECT r.actor_id FROM event_recipients r JOIN events e ON e.seq=r.event_seq
            WHERE r.event_seq>?1 AND e.actor_id!=r.actor_id
         UNION ALL SELECT actor FROM event_targets t JOIN responsibilities w
            ON t.resource=w.resource AND t.seq BETWEEN w.first_seq AND w.last_seq
            JOIN events e ON e.seq=t.seq WHERE t.seq>?1 AND e.actor_id!=w.actor
         UNION ALL SELECT actor FROM event_targets t CROSS JOIN subscriptions s
            JOIN events e ON e.seq=t.seq
            WHERE t.seq>?1 AND s.end_seq IS NULL AND s.glob=0 AND s.target IN (t.resource,t.path)
              AND e.actor_id!=s.actor
         UNION ALL SELECT actor FROM event_targets t CROSS JOIN subscriptions s
            JOIN events e ON e.seq=t.seq
            WHERE t.seq>?1 AND s.end_seq IS NULL AND s.glob=1 AND ting_match(s.target,t.path)
              AND e.actor_id!=s.actor)",
        [after],
    )
}
