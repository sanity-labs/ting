use super::*;
use commit::Effect;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ting_skills::resources::SearchSort;

// Only path arguments are patterns. A stable ID may resolve to a path
// containing metacharacters, which must still be treated literally.
pub(super) const META: [char; 6] = ['*', '?', '[', '{', '}', '\\'];

pub(super) fn pattern(key: &str) -> Result<GlobSet> {
    let glob = GlobBuilder::new(key)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|e| invalid(e.to_string()))?;
    GlobSetBuilder::new()
        .add(glob)
        .build()
        .map_err(|e| invalid(e.to_string()))
}
pub(super) fn expression(s: &str) -> Result<String> {
    if s.len() > 2048 || s.contains('\0') {
        return Err(invalid("Search accepts up to 2048 bytes without NUL"));
    }
    let mut terms = vec![];
    let parts: Vec<_> = s.split('"').collect();
    if parts.len() % 2 == 0 {
        return Err(invalid("Unclosed search phrase"));
    }
    for (i, part) in parts.iter().enumerate() {
        if i % 2 == 0 {
            terms.extend(part.split_whitespace())
        } else if !part.trim().is_empty() {
            terms.push(*part)
        }
    }
    if terms.is_empty() || terms.len() > 64 {
        return Err(invalid("Search needs 1–64 words or phrases"));
    }
    Ok(terms
        .into_iter()
        .map(|w| format!("\"{w}\""))
        .collect::<Vec<_>>()
        .join(" AND "))
}
fn matches(choices: &[String], value: Option<&str>, me: &str) -> bool {
    choices.is_empty()
        || choices.iter().any(|s| {
            value
                == Some(if s == "me" && !me.is_empty() {
                    me
                } else {
                    s.as_str()
                })
        })
}
impl Tree {
    /// A live actor with a current join. Unlike `check_actor`, recent activity
    /// after leaving does not qualify. Check dismissal only for a final DM.
    fn member(&self, reg: &Connection, a: &str, for_dm: bool) -> Result<bool> {
        let sql = "SELECT 1 FROM joined_tings j JOIN agents a USING(agent_id)
                   WHERE j.ting_id=?1 AND j.agent_id=?2 AND a.closed_ms IS NULL
                   AND (NOT ?3 OR NOT EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?2))";
        Ok(reg
            .prepare_cached(sql)?
            .exists(params![self.ting, a, for_dm])?)
    }
    pub(super) fn current_member(&self, reg: &Connection, a: &str) -> bool {
        self.policy.users.allows(a) && self.member(reg, a, false).unwrap_or(false)
    }
    pub(super) fn require_member(&self, reg: &Connection, a: &str) -> Result<()> {
        self.check_member(reg, a, false)
    }
    pub(super) fn require_recipient(&self, reg: &Connection, a: &str) -> Result<()> {
        self.check_member(reg, a, true)
    }
    fn check_member(&self, reg: &Connection, a: &str, for_dm: bool) -> Result<()> {
        if a == self.actor {
            return if for_dm {
                identity::available(reg, a)
            } else {
                Ok(())
            };
        }
        policy::require(self.policy.users.allows(a))?;
        if self.member(reg, a, for_dm)? {
            return Ok(());
        }
        // Preserve the local closure/dismissal errors. A guest must not be
        // able to inspect an unjoined IAM's closure reason.
        let joined = reg
            .prepare_cached("SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=?")?
            .exists(params![self.ting, a])?;
        if self.visiting() && !joined {
            return Err(missing());
        }
        identity::live(reg, a)?;
        if joined && for_dm {
            identity::available(reg, a)?;
        }
        Err(invalid(format!("{a} is not a member of this ting")))
    }
    pub(super) fn check_actor(&self, reg: &Connection, a: &str) -> Result<()> {
        if a == self.actor {
            return Ok(());
        }
        policy::require(self.policy.users.allows(a))?;
        if self.visiting() && !reg.prepare_cached("SELECT 1 FROM joined_tings WHERE ting_id=?1 AND agent_id=?2 UNION ALL SELECT 1 FROM participation WHERE ting_id=?1 AND agent_id=?2 LIMIT 1")?.exists(params![self.ting,a])? {return Err(missing());}
        identity::live(reg, a)?;
        if !reg
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE ting_id=? AND agent_id=?)",
            )?
            .query_row(params![self.ting, a], |r| r.get::<_, bool>(0))?
            && !sessions::active(reg, &self.ting, a)?
        {
            return Err(invalid("Actor is not a ting member"));
        }
        Ok(())
    }
    pub(super) fn actor_ref(&mut self, s: &str) -> Result<String> {
        let db = self.app.db()?;
        let resolved = self.actor_name(&db, s)?;
        let actor = if s == "me" { &self.actor } else { &resolved };
        self.check_actor(&db, actor)?;
        self.addressed.insert(actor.into());
        Ok(actor.into())
    }
    pub(super) fn subscription_seq(db: &Connection) -> Result<i64> {
        Ok(db.query_row("SELECT coalesce(max(seq),0) FROM events WHERE type IN ('subscription.started','subscription.ended')",[],|r|r.get(0))?)
    }
    fn matching_subscriptions(&self, p: &str, id: &str) -> Result<Map<(String, String), bool>> {
        if self.subscription_snapshot.get().is_none() {
            self.subscription_snapshot
                .set(Some(Self::subscription_seq(&self.db)?));
        }
        let mut current = Map::new();
        let mut q = self.db.prepare_cached(
            "SELECT actor,id FROM subscriptions WHERE end_seq IS NULL AND glob=0 AND target IN (?1,?2)
             UNION ALL SELECT actor,id FROM subscriptions WHERE end_seq IS NULL AND glob=1 AND ting_match(target,?2)",
        )?;
        let mut rows = q.query(params![id, p])?;
        while let Some(r) = rows.next()? {
            current.insert((r.get(0)?, r.get(1)?), true);
            if current.len() > ITEMS {
                return Err(invalid("Too many subscriptions"));
            }
        }
        for effect in &self.actions {
            let Effect::Subscription(sub, on) = effect else {
                continue;
            };
            let key = &sub.target;
            let matches = if key.contains(META) {
                pattern(key)?.is_match(p)
            } else {
                key == id || key == p
            };
            if matches {
                current.insert((self.actor.clone(), sub.id.clone()), *on);
            }
        }
        Ok(current)
    }
    fn subscribers(&self, p: &str, n: &Node) -> Result<Set<String>> {
        let mut actors = Set::new();
        for ((a, _), on) in self.matching_subscriptions(p, &n.id)? {
            if on && self.visible(&a) {
                actors.insert(a);
            }
        }
        Ok(actors)
    }
    fn metadata(&mut self, p: &str, n: &Node) -> Result {
        self.describe(p, n, true, true)
    }
    pub(super) fn describe(
        &mut self,
        p: &str,
        n: &Node,
        workflow: bool,
        subscribers: bool,
    ) -> Result {
        let mut v = n.meta.clone();
        for field in ["owner", "creator"] {
            if let Some(a) = v[field].as_str()
                && !self.visible(a)
            {
                v[field] = Value::Null;
            }
        }
        // Server-generated uploader attribution follows the same visibility
        // as the other actor fields.
        if let Some(text) = v["fields"]["provenance"].as_str()
            && let Ok(mut doc) = serde_json::from_str::<Value>(text)
            && let Some(by) = doc["by"].as_str()
            && !self.visible(by)
        {
            doc.as_object_mut().map(|o| o.remove("by"));
            v["fields"]["provenance"] = json!(doc.to_string());
        }
        if let Some(flags) = v.get_mut("flags").and_then(Value::as_object_mut) {
            for flag in flags.values_mut() {
                flag["status"] = json!(
                    if n.content_rev.is_some_and(|rev| flag["revision"] == rev) {
                        "current"
                    } else {
                        "superseded"
                    }
                );
                if flag["actor"].as_str().is_some_and(|id| !self.visible(id)) {
                    flag["actor"] = Value::Null;
                }
            }
        }
        if workflow {
            v["workflow"] = json!(self.active_work(&n.id)?.map(|r| r.value(self, p)));
        }
        if subscribers {
            v["subscribers"] = json!(self.subscribers(p, n)?);
            let automations = automation::interests(&self.db, p, &n.id)?;
            if !automations.is_empty() {
                v["automations"] = json!(automations)
            }
        }
        v["id"] = json!(n.id);
        v["path"] = json!(p);
        v["reference"] = json!(format!("{}:{p}", self.ting));
        v["revision"] = json!((!self.staged.contains_key(p)).then_some(n.rev));
        v["kind"] = json!(if n.dir() { "folder" } else { "file" });
        if let Some(f) = &n.file {
            f.describe(&mut v);
            v["content_revision"] = json!(n.content_rev);
        }
        v["created_ms"] = json!(n.created);
        v["updated_ms"] = json!(n.updated);
        Ok(v)
    }
    pub(super) fn version(&self, rid: &str, rev: i64) -> Result<FileData> {
        self.db
            .prepare_cached(
                "SELECT size,digest,binary,CAST(content AS BLOB) FROM versions
        WHERE id=? AND revision=? AND retained=1 AND (expires IS NULL OR expires>?)",
            )?
            .query_row(params![rid, rev, self.at], |r| {
                let mut f = FileData::row(r, 0)?;
                f.data = r.get::<_, Option<Vec<u8>>>(3)?.map(Into::into);
                Ok(f)
            })
            .optional()?
            .ok_or_else(|| invalid(format!("Unknown or expired file revision {rev} for {rid}")))
    }
    pub(super) fn version_value(&self, id: &str, rev: i64) -> Result {
        let f = self.version(id, rev)?;
        let mut v = json!({"id":id,"revision":rev,"ting":self.ting});
        f.describe(&mut v);
        if let Some(text) = f.inline() {
            v["content"] = json!(text)
        } else {
            let path: String = self.db.query_row(
                "SELECT path FROM changes WHERE resource=? AND commit_seq=?",
                params![id, rev],
                |r| r.get(0),
            )?;
            v["download"] = json!(format!(
                "ting cp --at {rev} '{}:{}' ./download",
                self.ting,
                path.replace('\'', "'\\''")
            ));
        }
        Ok(v)
    }
    fn history(
        &mut self,
        target: &str,
        rev: Option<i64>,
        restore: bool,
        dest: Option<String>,
    ) -> Result {
        let (path, mut n, deleted) = match self.resolve(target) {
            Ok(p) => {
                let n = self.node(&p)?;
                (p, n, false)
            }
            Err(e) if e.0 == 404 => {
                let rid = self.local(target)?;
                let (p, n) = self.db.query_row(
                    "SELECT id,revision,deleted,meta,NULL,path,created FROM deleted WHERE id=?",
                    [rid],
                    |r| Ok((r.get::<_, String>(5)?, Node::row(r)?)),
                )?;
                (
                    p,
                    Node {
                        file: Some(FileData::new(&[])),
                        ..n
                    },
                    true,
                )
            }
            Err(e) => return Err(e),
        };
        if n.dir() {
            return Err(invalid("Expected a file"));
        }
        if let Some(rev) = rev {
            if !restore {
                return self.version_value(&n.id, rev);
            }
            if dest.is_some() && !deleted {
                return Err(invalid("--dest requires a deleted resource"));
            }
            let path = if let Some(s) = dest {
                clean(self.local(&s)?)?
            } else {
                path
            };
            if virtual_path(&path) {
                return Err(invalid("Reserved path"));
            }
            if deleted {
                if self.get(&path)?.is_some() {
                    return Err(conflict("Path occupied. Supply a free --dest"));
                }
                self.create(&path, false)?;
                self.stage(&path, Some(n.clone()))?;
            }
            n.content_rev = None;
            self.stage(&path, Some(n.clone()))?;
            self.install_file(&path, self.version(&n.id, rev)?)?;
            self.actions.push(Effect::Restore(n.id.clone()));
            n = self.node(&path)?;
            return self.metadata(&path, &n);
        }
        let mut list = vec![];
        let mut q = self.db.prepare(
            "SELECT revision,c.actor,c.created,retained=1 AND (expires IS NULL OR expires>?),message,size,binary
             FROM versions v JOIN commits c ON c.seq=v.revision
             WHERE v.id=? ORDER BY revision DESC LIMIT 8193"
        )?;
        let mut rows = q.query(params![self.at, n.id])?;
        while let Some(r) = rows.next()? {
            let a: String = r.get(1)?;
            list.push(json!({
                "revision":r.get::<_,i64>(0)?,
                "author":self.visible(&a).then_some(a),
                "created_ms":r.get::<_,i64>(2)?,
                "available":r.get::<_,bool>(3)?,
                "size":r.get::<_,u64>(5)?,"format":if r.get::<_,bool>(6)?{"binary"}else{"text"},
                "message":r.get::<_,Option<String>>(4)?
            }));
        }
        if list.len() > ITEMS {
            return Err(invalid("History exceeds result limit"));
        }
        let mut flags = self.db.prepare_cached(
            "SELECT revision,name,actor,at,cleared FROM flag_history WHERE resource=? ORDER BY change_seq DESC LIMIT 8193")?;
        let mut rows = flags.query([&n.id])?;
        let mut history = Map::<i64, Vec<Value>>::new();
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let actor: String = row.get(2)?;
            history.entry(row.get(0)?).or_default().push(json!({
                "name":row.get::<_,String>(1)?,"actor":self.visible(&actor).then_some(actor),
                "at":row.get::<_,i64>(3)?,"cleared":row.get::<_,bool>(4)?
            }));
            count += 1;
        }
        for item in &mut list {
            if let Some(changes) = history.remove(&item["revision"].as_i64().unwrap()) {
                item["flag_history"] = json!(changes);
            }
        }
        Ok(json!({"id":n.id,"deleted":deleted,"items":list,"flag_history_truncated":count>ITEMS}))
    }
    pub(super) fn action(&mut self, op: Action) -> Result {
        let key = op.target().unwrap_or("/").to_string();
        if let Action::Search(q) = op {
            return self.search(*q, &key);
        }
        match op {
            Action::Overview {} => return self.overview(),
            Action::Scripts { command } => return self.scripts(command),
            Action::Structure {
                query,
                target,
                schema,
            } => return self.structure(query, target, schema),
            Action::Workflow { query } => return self.workflow(query),
            Action::History {
                query,
                target,
                revision,
            } => {
                return match (query, target, revision) {
                    (Some(query), None, None) => self.review(query),
                    (None, Some(target), rev) => self.history(&target, rev, false, None),
                    _ => Err(invalid("Supply a file or one history query")),
                };
            }
            Action::Restore {
                target,
                revision,
                dest,
            } => return self.history(&target, Some(revision), true, dest),
            _ => {}
        }
        let p = self.resolve(&key)?;
        if virtual_path(&p) {
            return Err(invalid("Expected a stored resource"));
        }
        let mut n = self.node(&p)?;
        let prev = n.meta.clone();
        match op {
            Action::Meta { owner, set, .. } => {
                if let Some(actor) = owner {
                    n.meta["owner"] = json!(self.actor_ref(&actor)?)
                }
                for field in set {
                    let (k, v) = field
                        .split_once('=')
                        .ok_or_else(|| invalid("Expected KEY=VALUE"))?;
                    check_text(k, 64, "Key")?;
                    n.meta["fields"][k] = json!(v)
                }
                if n.meta.to_string().len() > 8192 {
                    return Err(invalid("Metadata exceeds 8 KiB"));
                }
            }
            Action::Flag {
                name,
                clear,
                message: Some(reference),
                ..
            } => {
                check_text(&name, 64, "Flag name")?;
                self.writable(&p)?;
                let mid = if let Some((ting, id)) = reference.split_once('.') {
                    self.check_ting(ting)?;
                    id
                } else {
                    &reference
                };
                let (message, sender) = self
                    .db
                    .query_row(
                        "SELECT e.seq,e.actor_id FROM events e JOIN event_targets t USING(seq)
                    WHERE e.id=? AND e.type='message' AND t.resource=?",
                        params![mid, n.id],
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?
                    .ok_or_else(|| {
                        invalid("Expected a message posted to this resource in the selected ting")
                    })?;
                policy::require(self.visible(&sender))?;
                let expected = messages::flag_position(&self.db, message, &n.id, &name)?;
                self.actions.push(Effect::MessageFlag {
                    resource: n.id.clone(),
                    message,
                    name: name.clone(),
                    clear,
                    expected,
                });
                return Ok(
                    json!({"id":n.id,"path":p,"reference":format!("{}:{p}",self.ting),"message":mid,"name":name,"cleared":clear}),
                );
            }
            Action::Flag { name, clear, .. } => {
                check_text(&name, 64, "Flag name")?;
                let rev = n
                    .content_rev
                    .ok_or_else(|| invalid("Flag a committed file revision"))?;
                if clear {
                    if let Some(flags) = n.meta.get_mut("flags").and_then(Value::as_object_mut) {
                        flags.remove(&name);
                    }
                } else if n.meta["flags"][&name]["revision"] != rev {
                    n.meta["flags"][&name] =
                        json!({"actor":self.actor,"at":self.at,"revision":rev});
                }
                if n.meta.to_string().len() > 8192 {
                    return Err(invalid("Metadata exceeds 8 KiB"));
                }
            }
            Action::Archive { .. } => {
                if p == "/" {
                    return Err(invalid("Archive a ting by its ting ID"));
                }
                n.meta["archived"] = json!(true);
            }
            _ => unreachable!(),
        }
        if n.meta != prev {
            self.stage(&p, Some(n))?;
            n = self.node(&p)?;
        }
        self.metadata(&p, &n)
    }
    fn search(&mut self, mut q: Search, key: &str) -> Result {
        for actor in q
            .owner
            .iter_mut()
            .chain(&mut q.assigned_to)
            .chain(&mut q.subscribed_by)
        {
            self.actor_selector(actor)?;
        }
        for name in q.with_flag.iter().chain(&q.without_flag) {
            check_text(name, 64, "Flag name")?;
        }
        let required: Set<_> = q.with_flag.into_iter().collect();
        let excluded: Set<_> = q.without_flag.into_iter().collect();
        if let Some(name) = required.intersection(&excluded).next() {
            return Err(invalid(format!(
                "Cannot both require and exclude flag {name:?}"
            )));
        }
        if q.terms.len() > 2 {
            return Err(invalid("Expected [TEXT] [SCOPE]"));
        }
        let mut scope_used = q.scope.is_some();
        for term in q.terms {
            if term == key && !scope_used {
                scope_used = true;
                continue;
            }
            if q.text.replace(term).is_some() {
                return Err(invalid("Expected [TEXT] [SCOPE]"));
            }
        }
        let cutoff = |age: Option<String>| {
            age.as_deref()
                .map(router::duration)
                .transpose()
                .map(|age| age.map(|ms| self.at.saturating_sub(ms)))
        };
        let created_since = cutoff(q.created_since)?;
        let updated_since = cutoff(q.updated_since)?;
        let sort = q
            .sort
            .or_else(|| q.text.is_none().then_some(SearchSort::Updated));
        let scope = self.resolve(key)?;
        let first = if self.local(key)?.starts_with('/') {
            scope.find(META)
        } else {
            None
        };
        let (root, matcher) = if let Some(i) = first {
            (parent(&scope[..i]), Some(pattern(&scope)?))
        } else {
            self.node(&scope)?;
            (scope.as_str(), None)
        };
        self.scopes.insert(root.to_owned());
        let mut scores = Map::new();
        if let Some(query) = q.text {
            let expr = expression(&query)?;
            // Keep the persistent FTS fast path for ordinary reads. A staged
            // edit shadows the base row and is searched in a private FTS table.
            let sql = "SELECT r.path,bm25(documents,8,6,2,1),substr(snippet(documents,-1,'','','…',14),1,320) FROM documents JOIN resources r ON r.rowid=documents.rowid WHERE documents MATCH ?1 AND (r.path=?2 OR substr(r.path,1,length(?3))=?3) LIMIT 8193";
            let mut stmt = self.db.prepare(sql)?;
            let mut rows = stmt.query(params![expr, root, child(root, "")])?;
            while let Some(r) = rows.next()? {
                let p: String = r.get(0)?;
                if !self.staged.contains_key(&p) {
                    scores.insert(
                        p,
                        (
                            r.get::<_, f64>(1)?,
                            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                        ),
                    );
                }
            }
            drop(rows);
            drop(stmt);
            if !self.staged.is_empty() {
                self.db.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS temp.edits USING fts5(name,title,description,content,path UNINDEXED); DELETE FROM edits")?;
                for (p, n) in self.staged.clone() {
                    if let Some(n) = n
                        && !virtual_path(&p)
                    {
                        let fields = &n.meta["fields"];
                        let data = if n.file.as_ref().is_some_and(|f| !f.blob()) {
                            Some(String::from_utf8(self.content(&n)?).map_err(|_| unavailable())?)
                        } else {
                            None
                        };
                        self.db.execute(
                            "INSERT INTO edits VALUES(?,?,?,?,?)",
                            params![
                                name(&p),
                                fields["title"].as_str(),
                                fields["description"].as_str(),
                                data,
                                p
                            ],
                        )?;
                    }
                }
                let mut stmt=self.db.prepare("SELECT path,bm25(edits,8,6,2,1),substr(snippet(edits,-1,'','','…',14),1,320) FROM edits WHERE edits MATCH ?")?;
                let mut rows = stmt.query([expr])?;
                while let Some(r) = rows.next()? {
                    scores.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
                }
            }
        } else {
            let paths = strings(
                &self.db,
                "SELECT path FROM resources WHERE path=?1 OR substr(path,1,length(?2))=?2 LIMIT 8193",
                params![root, child(root, "")],
            )?;
            for p in paths.into_iter().chain(self.staged.keys().cloned()) {
                if below(&p, root) && !matches!(self.staged.get(&p), Some(None)) {
                    scores.insert(p, (0.0, String::new()));
                }
            }
        }
        if scores.len() > ITEMS {
            return Err(invalid("Too many matches. Narrow the search scope"));
        }
        let mut items = vec![];
        for (p, (score, excerpt)) in scores {
            if !below(&p, root)
                || virtual_path(&p)
                || matcher.as_ref().is_some_and(|m| !m.is_match(&p))
                || (!q.all && p[root.len()..].split('/').any(|c| c.starts_with('.')))
            {
                continue;
            }
            let n = self.node(&p)?;
            let kind = if n.dir() { "folder" } else { "file" };
            if created_since.is_some_and(|ms| n.created < ms)
                || updated_since.is_some_and(|ms| n.updated < ms)
                || !matches(&q.kind, Some(kind), "")
                || !matches(
                    &q.ext,
                    Path::new(&p).extension().and_then(|s| s.to_str()),
                    "",
                )
            {
                continue;
            }
            if !required.is_empty() || !excluded.is_empty() {
                let has_flag = |name: &String| {
                    n.content_rev
                        .is_some_and(|rev| n.meta["flags"][name]["revision"] == rev)
                };
                if n.dir() || !required.iter().all(has_flag) || excluded.iter().any(has_flag) {
                    continue;
                }
            }
            let mut allowed = q.owner.is_empty()
                || n.meta["owner"]
                    .as_str()
                    .is_some_and(|a| self.visible(a) && matches(&q.owner, Some(a), &self.actor));
            if !q.state.is_empty() || !q.assigned_to.is_empty() {
                let Some(work) = self.active_work(&n.id)? else {
                    continue;
                };
                allowed &= matches(&q.state, Some(&work.state), "")
                    && (q.assigned_to.is_empty()
                        || work.assignee.as_deref().is_some_and(|a| {
                            self.visible(a) && matches(&q.assigned_to, Some(a), &self.actor)
                        }));
            }
            if !allowed
                || (!q.subscribed_by.is_empty()
                    && !self
                        .subscribers(&p, &n)?
                        .iter()
                        .any(|a| matches(&q.subscribed_by, Some(a), &self.actor)))
            {
                continue;
            }
            let v = json!({
                "path":p, "id":n.id, "reference":format!("{}:{p}",self.ting), "kind":kind,
                "revision":(!self.staged.contains_key(&p)).then_some(n.rev),
                "created_ms":n.created, "updated_ms":n.updated, "excerpt":excerpt
            });
            let date = match sort {
                Some(SearchSort::Created) => Some(n.created),
                Some(SearchSort::Updated) => Some(n.updated),
                None => None,
            };
            items.push((date, score, p, v));
        }
        items.sort_by(|a, b| {
            let order = match (a.0, b.0) {
                (Some(a), Some(b)) => b.cmp(&a),
                _ => a.1.total_cmp(&b.1),
            };
            order.then_with(|| a.2.cmp(&b.2))
        });
        if q.reverse {
            items.reverse();
        }
        Ok(json!({"items":items.into_iter().map(|x|x.3).collect::<Vec<_>>()}))
    }
}
