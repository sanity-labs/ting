//! Workflow changes and messages share the ordered effect list of an execution.
use super::*;
use commit::Effect;
use ting_skills::workflow::{StartOptions, TASK, TYPES, Workflow};

#[derive(Clone, PartialEq)]
pub(super) struct Record {
    id: String,
    // Only new workflows may insert the first version of an ID.
    start_kind: Option<String>,
    resource: String,
    creator: String,
    created: i64,
    updated: i64,
    pub state: String,
    pub assignee: Option<String>,
    description: Option<String>,
}

const CURRENT: &str = "SELECT id,resource,creator,created_ms,updated_ms,state,assignee,description
                        FROM workflow_versions WHERE next_seq IS NULL";

impl Record {
    pub(super) fn id(&self) -> &str {
        &self.id
    }
    pub(super) fn start_target(&self) -> Option<(&str, &str)> {
        Some((&self.resource, self.start_kind.as_deref()?))
    }

    fn row(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: r.get(0)?,
            start_kind: None,
            resource: r.get(1)?,
            creator: r.get(2)?,
            created: r.get(3)?,
            updated: r.get(4)?,
            state: r.get(5)?,
            assignee: r.get(6)?,
            description: r.get(7)?,
        })
    }

    fn terminal(&self) -> bool {
        matches!(self.state.as_str(), "completed" | "cancelled")
    }

    fn validate(&self) -> Result<()> {
        validate_state(&self.state)?;
        if self.state == "in-progress" && self.assignee.is_none() {
            return Err(invalid("In-progress work needs an assignee"));
        }
        if let Some(s) = &self.description {
            check_text(s, 1024, "Description")?;
        }
        Ok(())
    }

    pub fn value(&self, t: &Tree, path: &str) -> Value {
        json!({"ting":t.ting,"id":self.id,"reference":format!("{}:{}",t.ting,self.id),
            "type":TASK,"resource":self.resource,"path":path,"description":self.description,
            "state":self.state,"assignee":self.assignee.as_ref().filter(|a|t.visible(a)),
            "creator":t.visible(&self.creator).then_some(&self.creator),
            "created_ms":self.created,"updated_ms":self.updated})
    }

    fn conflict(&self, t: &Tree, reason: &str) -> Error {
        let actor = match &self.assignee {
            None => "none",
            Some(a) if t.visible(a) => a,
            Some(_) => "hidden",
        };
        let mut text = format!(
            "{reason}. {} state={} assignee={actor}",
            self.id, self.state
        );
        // Say who changed it last and when, so the caller can judge the clash.
        let last: Option<(String, i64)> =
            t.db.prepare_cached(
                "SELECT e.actor_id,e.created_ms FROM workflow_versions w JOIN events e USING(seq)
                 WHERE w.id=? AND w.next_seq IS NULL",
            )
            .and_then(|mut q| q.query_row([&self.id], |r| Ok((r.get(0)?, r.get(1)?))))
            .ok();
        if let Some((by, ms)) = last {
            let by = if t.visible(&by) { by } else { "hidden".into() };
            text.push_str(&format!("; last changed by {by}"));
            if let Some(time) = chrono::DateTime::from_timestamp_millis(ms) {
                text.push_str(&format!(" at {}", time.format("%Y-%m-%dT%H:%MZ")));
            }
        }
        if let Some(d) = self.description.as_deref().filter(|d| !d.is_empty()) {
            let short: String = d.chars().take(80).collect();
            text.push_str(&format!(": \"{short}\""));
        }
        conflict(&text)
    }

    pub fn apply(&self, db: &Connection, actor: &str, at: i64) -> Result<()> {
        self.publish(db, actor, at, "")
    }

    fn publish(&self, db: &Connection, actor: &str, at: i64, reason: &str) -> Result<()> {
        let path = Tree::live(db, &self.resource)?;
        let previous: Option<(i64, Option<String>)> = db
            .prepare_cached(
                "SELECT seq,assignee FROM workflow_versions WHERE id=? AND next_seq IS NULL",
            )?
            .query_row([&self.id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if previous.is_some() == self.start_kind.is_some() {
            return Err(conflict("Workflow ID conflict. Retry"));
        }
        let kind = match self.state.as_str() {
            "completed" => "workflow.completed",
            "cancelled" => "workflow.cancelled",
            _ if previous.is_none() => "workflow.started",
            _ => "workflow.updated",
        };
        let detail = match &previous {
            Some((_, a)) if *a != self.assignee && self.assignee.is_none() => " unassigned",
            Some((_, a)) if *a != self.assignee && a.is_some() => " reassigned",
            Some((_, a)) if *a != self.assignee => " assigned",
            _ => "",
        };
        let summary = format!("{kind} {} {}{detail} {path}{reason}", self.id, self.state);
        db.execute(
            "INSERT INTO events(id,type,actor_id,created_ms,resource_id,tldr) VALUES(?,?,?,?,?,?)",
            params![id("evt-", 12), kind, actor, at, self.resource, summary],
        )?;
        let seq = db.last_insert_rowid();
        db.execute(
            "INSERT INTO event_targets VALUES(?,?,?)",
            params![seq, self.resource, path],
        )?;
        if let Some((prev, _)) = previous {
            db.execute(
                "UPDATE workflow_versions SET next_seq=? WHERE seq=?",
                params![seq, prev],
            )?;
        }
        db.execute("INSERT INTO workflow_versions(seq,id,resource,creator,created_ms,updated_ms,state,assignee,description)
            VALUES(?,?,?,?,?,?,?,?,?)",params![seq,self.id,self.resource,self.creator,self.created,self.updated,self.state,self.assignee,self.description])?;
        Ok(())
    }
}

fn canonical_state(state: &str) -> &str {
    if state == "in_progress" {
        "in-progress"
    } else {
        state
    }
}

fn validate_state(state: &str) -> Result<()> {
    if !matches!(state, "pending" | "in-progress" | "completed" | "cancelled") {
        return Err(invalid(
            "Expected pending, in-progress, completed or cancelled",
        ));
    }
    Ok(())
}

// File versions do not change when workflows change. Remember dependencies
// separately, including empty results and new entries in a board listing.
#[derive(Default)]
pub(super) struct Reads {
    head: Option<i64>,
    resources: Set<String>,
    listed: bool,
    activity: Map<String, i64>,
}
impl Reads {
    pub(super) fn observe(&mut self, db: &Connection, resource: Option<&str>) -> Result<()> {
        if self.head.is_none() {
            self.head = Some(db.query_row(
                "SELECT coalesce(max(seq),0) FROM workflow_versions",
                [],
                |r| r.get(0),
            )?);
        }
        if let Some(r) = resource {
            self.resources.insert(r.into());
        } else {
            self.listed = true;
        }
        Ok(())
    }
    // A message need not change the file or current workflow. Check these
    // dependencies independently so a new post invalidates a stale nudge.
    pub(super) fn activity(
        &mut self,
        db: &Connection,
        resource: &str,
        workflow: &str,
    ) -> Result<(i64, i64)> {
        let row = db
            .prepare_cached(
                "SELECT e.seq,e.created_ms FROM events e WHERE e.seq=max(
                coalesce((SELECT seq FROM workflow_versions WHERE id=?1 AND next_seq IS NULL),0),
                coalesce((SELECT t.seq FROM event_targets t JOIN events v ON v.seq=t.seq
                     WHERE t.resource=?2 AND (v.type='message' OR v.type LIKE 'resource.%')
                       AND NOT EXISTS(SELECT 1 FROM causes c WHERE c.seq=t.seq)
                     ORDER BY t.seq DESC LIMIT 1),0))",
            )?
            .query_row(params![workflow, resource], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?
            .unwrap_or_default();
        self.activity.insert(resource.to_owned(), row.0);
        Ok(row)
    }
    pub fn validate(&self, t: &Tree, db: &Connection) -> Result<()> {
        if !self.activity.is_empty() {
            let mut check = db.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM event_targets t JOIN events e ON e.seq=t.seq
                    WHERE t.resource=? AND t.seq>? AND e.type='message'
                      AND NOT EXISTS(SELECT 1 FROM causes c WHERE c.seq=t.seq))",
            )?;
            for (resource, seq) in &self.activity {
                if check.query_row(params![resource, seq], |r| r.get::<_, bool>(0))? {
                    return Err(conflict("Activity changed during execution"));
                }
            }
        }
        let Some(head) = self.head else { return Ok(()) };
        let mut q = db.prepare_cached(&format!("{CURRENT} AND seq>? ORDER BY seq DESC"))?;
        let changed = q.query_map([head], Record::row)?;
        for row in changed {
            let row = row?;
            if self.listed || self.resources.contains(&row.resource) {
                return Err(row.conflict(t, "Workflow changed during execution"));
            }
        }
        Ok(())
    }
}

impl Tree {
    fn pending_work(&self) -> impl DoubleEndedIterator<Item = &Record> {
        self.actions.iter().filter_map(|e| match e {
            Effect::Workflow(r) => Some(r.as_ref()),
            _ => None,
        })
    }
    // Staged moves and new files are already covered by Tree::staged.
    pub(super) fn pending_work_paths(&self) -> Result<Vec<String>> {
        let ids: Set<_> = self.pending_work().map(|w| &w.resource).collect();
        if ids.is_empty() {
            return Ok(vec![]);
        }
        strings(
            &self.db,
            "SELECT path FROM resources WHERE id IN (SELECT value FROM json_each(?))",
            [json!(ids).to_string()],
        )
    }
    pub(super) fn active_work(&mut self, rid: &str) -> Result<Option<Record>> {
        self.workflow_reads.observe(&self.db, Some(rid))?;
        if let Some(r) = self.pending_work().rev().find(|r| r.resource == rid) {
            return Ok((!r.terminal()).then(|| r.clone()));
        }
        Ok(self
            .db
            .prepare_cached(&format!("{CURRENT} AND resource=? AND NOT terminal"))?
            .query_row([rid], Record::row)
            .optional()?)
    }
    fn work_by_id(&mut self, key: &str) -> Result<Record> {
        let key = self.local(key)?;
        if !valid(key, "wf-", 8) {
            return Err(invalid("Expected a workflow ID (wf-…)"));
        }
        let record = match self.pending_work().rev().find(|r| r.id == key) {
            Some(r) => r.clone(),
            None => self
                .db
                .prepare_cached(&format!("{CURRENT} AND id=?"))?
                .query_row([key], Record::row)?,
        };
        self.workflow_reads
            .observe(&self.db, Some(&record.resource))?;
        Ok(record)
    }
    fn work_path(&mut self, r: &Record) -> Result<String> {
        match self.resolve(&r.resource) {
            Ok(p) => {
                self.paths.insert(p.clone());
                Ok(p)
            }
            Err(e) if e.0 == 404 && r.terminal() => Ok(self.db.query_row(
                "SELECT path FROM deleted WHERE id=?",
                [&r.resource],
                |row| row.get(0),
            )?),
            Err(e) => Err(e),
        }
    }
    fn new_assignee(&mut self, s: &str) -> Result<Option<String>> {
        if s == "none" {
            return Ok(None);
        }
        Ok(Some(self.actor_ref(s)?))
    }
    fn stage_work(&mut self, r: Record, path: &str) -> Result {
        let result = r.value(self, path);
        self.actions.push(Effect::Workflow(Box::new(r)));
        Ok(result)
    }
    fn start_work(
        &mut self,
        target: &str,
        options: StartOptions,
        content: Option<String>,
    ) -> Result {
        let StartOptions {
            kind,
            description,
            assign,
            state,
            claim,
        } = options;
        let kind = kind.unwrap_or_else(|| TASK.into());
        if !TYPES.contains(&kind.as_str()) {
            return Err(invalid(format!(
                "Expected workflow type {}",
                TYPES.join(", ")
            )));
        }
        if claim && (assign.is_some() || state.is_some()) {
            return Err(invalid("claim conflicts with assign and state"));
        }
        let p = if content.is_some() {
            clean(self.local(target)?)?
        } else {
            self.resolve(target)?
        };
        if virtual_path(&p) {
            return Err(invalid("Workflow needs a stored resource"));
        }
        self.writable(&p)?;
        let resource = if let Some(data) = &content {
            if self.get(&p)?.is_some() {
                return Err(conflict("Path already exists. Use workflow start"));
            }
            text(&p, data.as_bytes())?;
            self.create(&p, false)?
        } else {
            let n = self.node(&p)?;
            if let Some(active) = self.active_work(&n.id)? {
                return Err(active.conflict(self, "Resource already has active work"));
            }
            n
        };
        let record = Record {
            id: id("wf-", 8),
            start_kind: Some(kind),
            resource: resource.id.clone(),
            creator: self.actor.clone(),
            created: self.at,
            updated: self.at,
            description: description.filter(|s| !s.is_empty()),
            assignee: if claim {
                Some(self.actor.clone())
            } else {
                self.new_assignee(assign.as_deref().unwrap_or("none"))?
            },
            state: if claim {
                "in-progress".into()
            } else {
                canonical_state(state.as_deref().unwrap_or("pending")).into()
            },
        };
        record.validate()?;
        if let Some(data) = content {
            self.stage(&p, Some(resource))?;
            self.put(&p, data.as_bytes())?;
        }
        self.stage_work(record, &p)
    }
    fn update_work(
        &mut self,
        key: &str,
        assign: Option<String>,
        state: Option<String>,
        description: Option<String>,
        claim: bool,
    ) -> Result {
        let old = self.work_by_id(key)?;
        if old.terminal() {
            return Err(old.conflict(self, "Workflow is terminal"));
        }
        let p = self.resolve(&old.resource)?;
        self.writable(&p)?;
        let mut new = old.clone();
        if claim {
            if old.state != "pending" || old.assignee.as_ref().is_some_and(|a| a != &self.actor) {
                return Err(old.conflict(self, "Cannot claim this workflow"));
            }
            new.assignee = Some(self.actor.clone());
            new.state = "in-progress".into();
        } else {
            if assign.is_none() && state.is_none() && description.is_none() {
                return Err(invalid("Supply --assign, --state or --description"));
            }
            if let Some(a) = assign {
                let next = if let Some((expected, next)) = a.split_once(':') {
                    let resolved = self.actor_name(&*self.app.db()?, expected)?;
                    let expected = match resolved.as_str() {
                        "none" => None,
                        "me" => Some(self.actor.as_str()),
                        s if valid(s, "iam-", 5) && self.visible(s) => Some(s),
                        _ => return Err(invalid("Expected none, me or a visible IAM")),
                    };
                    if expected != old.assignee.as_deref() {
                        return Err(old.conflict(self, "Assignment guard failed"));
                    }
                    next
                } else {
                    &a
                };
                new.assignee = self.new_assignee(next)?;
            }
            if let Some(s) = state {
                new.state = if let Some((expected, next)) = s.split_once(':') {
                    let expected = canonical_state(expected);
                    validate_state(expected)?;
                    if expected != old.state {
                        return Err(old.conflict(self, "State guard failed"));
                    }
                    canonical_state(next).into()
                } else {
                    canonical_state(&s).into()
                };
            }
            if let Some(s) = description {
                new.description = (!s.is_empty()).then_some(s)
            }
        }
        new.validate()?;
        if new == old {
            return Ok(old.value(self, &p));
        }
        new.start_kind = None;
        new.updated = self.at;
        self.stage_work(new, &p)
    }
    fn list_work(
        &mut self,
        glob: Option<String>,
        all: bool,
        state: Option<String>,
        assigned_to: Option<String>,
        unassigned: bool,
    ) -> Result {
        if (all && state.is_some()) || (unassigned && assigned_to.is_some()) {
            return Err(invalid("Conflicting workflow filters"));
        }
        let state = state.as_deref().map(canonical_state);
        if let Some(s) = state {
            validate_state(s)?;
        }
        let assigned_to = assigned_to
            .map(|v| self.actor_name(&*self.app.db()?, &v))
            .transpose()?;
        let who = match assigned_to.as_deref() {
            Some("me") => Some(self.actor.as_str()),
            Some(s) if !valid(s, "iam-", 5) => return Err(invalid("Expected me or an IAM")),
            other => other,
        };
        let pattern = glob
            .as_deref()
            .map(|p| ops::pattern(&clean(self.local(p)?)?))
            .transpose()?;
        self.workflow_reads.observe(&self.db, None)?;
        self.scopes.insert("/".into());
        // Stream current rows with their live or last known paths. A script's
        // staged workflows shadow the persisted rows, including terminal ones.
        let staged: Map<_, _> = self.pending_work().map(|w| (&w.id, w)).collect();
        let paths: Map<_, _> = self
            .staged
            .iter()
            .filter_map(|(p, n)| Some((&n.as_ref()?.id, p)))
            .collect();
        let mut items = vec![];
        let mut add = |r: &Record, stored: &str| -> Result<()> {
            let path = paths.get(&r.resource).map_or(stored, |p| p.as_str());
            if state.map_or(!all && r.terminal(), |s| s != r.state)
                || (unassigned && r.assignee.is_some())
                || who.is_some_and(|a| !self.visible(a) || r.assignee.as_deref() != Some(a))
                || pattern.as_ref().is_some_and(|g| !g.is_match(path))
            {
                return Ok(());
            }
            if items.len() >= ITEMS {
                return Err(invalid("Too many workflows. Narrow the selection"));
            }
            items.push(r.value(self, path));
            Ok(())
        };
        let active = if all || matches!(state, Some("completed" | "cancelled")) {
            ""
        } else {
            " AND NOT terminal"
        };
        let mut q = self.db.prepare_cached(&format!(
            "SELECT w.*,coalesce(r.path,d.path) FROM ({CURRENT}{active}) w
             LEFT JOIN resources r ON r.id=w.resource
             LEFT JOIN deleted d ON d.id=w.resource"
        ))?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let r = Record::row(row)?;
            if !staged.contains_key(&r.id) {
                add(&r, row.get_ref(8)?.as_str().map_err(|_| unavailable())?)?;
            }
        }
        for r in staged.into_values() {
            let path = if let Some(p) = paths.get(&r.resource) {
                p.to_string()
            } else {
                self.db
                    .prepare_cached("SELECT path FROM resources WHERE id=?")?
                    .query_row([&r.resource], |row| row.get(0))?
            };
            add(r, &path)?;
        }
        items.sort_by(|a, b| {
            a["path"]
                .as_str()
                .cmp(&b["path"].as_str())
                .then_with(|| b["created_ms"].as_i64().cmp(&a["created_ms"].as_i64()))
        });
        Ok(json!({"items":items}))
    }

    pub(super) fn workflow(&mut self, op: Workflow) -> Result {
        match op {
            Workflow::Create {
                target,
                content,
                options,
            } => self.start_work(&target, options, Some(content)),
            Workflow::Start { target, options } => self.start_work(&target, options, None),
            Workflow::Claim { id } => self.update_work(&id, None, None, None, true),
            Workflow::Update {
                id,
                assign,
                state,
                description,
            } => self.update_work(&id, assign, state, description, false),
            Workflow::Show { id } => {
                let r = self.work_by_id(&id)?;
                let p = self.work_path(&r)?;
                Ok(r.value(self, &p))
            }
            Workflow::List {
                glob,
                all,
                state,
                assigned_to,
                unassigned,
            } => self.list_work(glob, all, state, assigned_to, unassigned),
        }
    }
}

pub(super) fn release(db: &Connection, a: &str, at: i64) -> Result<()> {
    let mut q = db.prepare(&format!("{CURRENT} AND NOT terminal AND assignee=?"))?;
    let records = q
        .query_map([a], Record::row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for mut r in records {
        r.assignee = None;
        r.state = "pending".into();
        r.updated = at;
        r.publish(db, a, at, " (identity closed)")?;
    }
    Ok(())
}
