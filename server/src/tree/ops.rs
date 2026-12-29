use super::*;
use commit::Effect;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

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
fn expression(s: &str) -> Result<String> {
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
    if terms.is_empty() || terms.len() > 64 || s.len() > 2048 {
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
    pub(super) fn check_actor(&self, reg: &Connection, a: &str) -> Result<()> {
        if a == self.actor {
            return Ok(());
        }
        policy::require(self.policy.users.allows(a))?;
        if !reg.query_row(
            "SELECT EXISTS(SELECT 1 FROM joined_nuums WHERE nuum_id=? AND agent_id=?)",
            params![self.space, a],
            |r| r.get::<_, bool>(0),
        )? && !sessions::active(reg, &self.space, a)?
        {
            return Err(invalid("Actor is not a space member"));
        }
        Ok(())
    }
    pub(super) fn actor_ref(&mut self, s: &str) -> Result<String> {
        let actor = if s == "me" { &self.actor } else { s };
        self.check_actor(&*self.app.db()?, actor)?;
        self.addressed.insert(actor.into());
        Ok(actor.into())
    }
    pub(super) fn track_seq(db: &Connection) -> Result<i64> {
        Ok(db.query_row("SELECT coalesce(max(seq),0) FROM events WHERE type IN ('resource.track','resource.untrack')",[],|r|r.get(0))?)
    }
    fn tracking(&self, p: &str, id: &str) -> Result<Map<(String, String), bool>> {
        if self.tracked_snapshot.get().is_none() {
            self.tracked_snapshot.set(Some(Self::track_seq(&self.db)?));
        }
        let mut current = Map::new();
        let mut q = self.db.prepare_cached(
            "SELECT actor,target FROM trackers WHERE glob=0 AND target IN (?1,?2)
             UNION ALL SELECT actor,target FROM trackers WHERE glob=1 AND nuum_match(target,?2)",
        )?;
        let mut rows = q.query(params![id, p])?;
        while let Some(r) = rows.next()? {
            current.insert((r.get(0)?, r.get(1)?), true);
            if current.len() > ITEMS {
                return Err(invalid("Too many subscriptions"));
            }
        }
        for effect in &self.actions {
            let Effect::Track(key, on) = effect else {
                continue;
            };
            let matches = if key.contains(META) {
                pattern(key)?.is_match(p)
            } else {
                key == id || key == p
            };
            if matches {
                current.insert((self.actor.clone(), key.clone()), *on);
            }
        }
        Ok(current)
    }
    fn trackers(&self, p: &str, n: &Node) -> Result<Set<String>> {
        let mut actors = Set::new();
        for ((a, _), on) in self.tracking(p, &n.id)? {
            if on && self.visible(&a) {
                actors.insert(a);
            }
        }
        Ok(actors)
    }
    fn metadata(&self, p: &str, n: &Node) -> Result {
        let mut v = n.meta.clone();
        for field in ["owner", "creator", "assignee"] {
            if let Some(a) = v[field].as_str()
                && !self.visible(a)
            {
                v[field] = Value::Null;
            }
        }
        v["trackers"] = json!(self.trackers(p, n)?);
        v["id"] = json!(n.id);
        v["path"] = json!(p);
        v["reference"] = json!(format!("{}:{p}", self.space));
        v["revision"] = json!(n.rev + i64::from(self.staged.contains_key(p)));
        v["kind"] = json!(if n.dir() { "folder" } else { "file" });
        v["updated_ms"] = json!(n.updated);
        Ok(v)
    }
    fn version(&self, rid: &str, rev: i64) -> Result<String> {
        self.db.query_row("SELECT content FROM versions WHERE id=? AND revision=? AND content IS NOT NULL AND (expires IS NULL OR expires>?)",params![rid,rev,self.at],|r|r.get(0)).optional()?.ok_or_else(||invalid("Unknown or expired text revision"))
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
                    "SELECT id,revision,deleted,meta,0,path FROM deleted WHERE id=?",
                    [rid],
                    |r| Ok((r.get::<_, String>(5)?, Node::row(r)?)),
                )?;
                (p, n, true)
            }
            Err(e) => return Err(e),
        };
        if n.dir() {
            return Err(invalid("Expected a file"));
        }
        if let Some(rev) = rev {
            let content = self.version(&n.id, rev)?;
            if !restore {
                return Ok(json!({"id":n.id,"revision":rev,"content":content}));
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
            self.put(&path, content.as_bytes())?;
            self.actions.push(Effect::Restore(n.id.clone()));
            n = self.node(&path)?;
            return self.metadata(&path, &n);
        }
        let mut list = vec![];
        let mut q=self.db.prepare("SELECT revision,actor,created,content IS NOT NULL AND (expires IS NULL OR expires>?) FROM versions WHERE id=? ORDER BY revision DESC LIMIT 8193")?;
        let mut rows = q.query(params![self.at, n.id])?;
        while let Some(r) = rows.next()? {
            let a: String = r.get(1)?;
            list.push(json!({"revision":r.get::<_,i64>(0)?,"author":self.visible(&a).then_some(a),"created_ms":r.get::<_,i64>(2)?,"available":r.get::<_,bool>(3)?}));
        }
        if list.len() > ITEMS {
            return Err(invalid("History exceeds result limit"));
        }
        Ok(json!({"id":n.id,"deleted":deleted,"items":list}))
    }
    pub(super) fn action(&mut self, op: Action) -> Result {
        let key = op.target().unwrap_or("/").to_string();
        if let Action::Search(q) = op {
            return self.search(*q, &key);
        }
        let on = matches!(op, Action::Track { .. });
        match op {
            Action::History { target, revision } => {
                return self.history(&target, revision, false, None);
            }
            Action::Restore {
                target,
                revision,
                dest,
            } => return self.history(&target, Some(revision), true, dest),
            Action::Track { .. } | Action::Untrack { .. } => {
                if self.readonly || !self.subscribe {
                    return self
                        .fail("Tracking requires subscription management and writable execution");
                }
                let local = self.local(&key)?;
                let target = if local.starts_with('/') {
                    // A location can be watched before it exists, or untracked
                    // after a move. Do not resolve it to today's occupant.
                    let path = clean(local)?;
                    if virtual_path(&path) {
                        return Err(invalid("Not a persistent resource"));
                    }
                    if path.contains(META) {
                        pattern(&path)?;
                    }
                    path
                } else {
                    if !valid(local, "res-", 8) {
                        return Err(invalid("Expected resource ID or absolute path"));
                    }
                    if on {
                        let path = self.resolve(local)?;
                        self.node(&path)?;
                    }
                    local.to_owned()
                };
                self.actions.push(Effect::Track(target.clone(), on));
                return Ok(json!({"target":target,"tracking":on}));
            }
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
            Action::Assign { actor, .. } => {
                n.meta["assignee"] = if actor == "-" {
                    Value::Null
                } else {
                    json!(self.actor_ref(&actor)?)
                };
                n.meta["state"] = json!("open")
            }
            Action::Archive { .. } => {
                if p == "/" {
                    return Err(invalid("Archive a space by its space ID"));
                }
                n.meta["archived"] = json!(true);
            }
            Action::Complete { .. } => n.meta["state"] = json!("complete"),
            _ => unreachable!(),
        }
        if n.meta != prev {
            self.stage(&p, Some(n.clone()))?;
        }
        self.metadata(&p, &n)
    }
    fn search(&mut self, mut q: Search, key: &str) -> Result {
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
        let cutoff = q
            .updated_since
            .map(|s| router::duration(&s))
            .transpose()?
            .map(|age| self.at.saturating_sub(age));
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
                        let data = if n.dir() {
                            None
                        } else {
                            Some(String::from_utf8_lossy(&self.content(&n)?).into_owned())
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
            for p in strings(&self.db,"SELECT path FROM resources WHERE path=?1 OR substr(path,1,length(?2))=?2 LIMIT 8193",params![root,child(root,"")])?.into_iter().chain(self.staged.keys().cloned()).collect::<Vec<_>>(){
                if let Some(n)=self.get(&p)?{scores.insert(p,(-(n.updated as f64),String::new()));}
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
            if cutoff.is_some_and(|ms| n.updated < ms)
                || !matches(&q.kind, Some(kind), "")
                || !matches(
                    &q.ext,
                    Path::new(&p).extension().and_then(|s| s.to_str()),
                    "",
                )
                || !matches(&q.state, n.meta["state"].as_str(), "")
            {
                continue;
            }
            let mut allowed = true;
            for (choices, field) in [(&q.owner, "owner"), (&q.assigned_to, "assignee")] {
                if !choices.is_empty() {
                    let value = n.meta[field].as_str();
                    allowed &= matches(choices, value, &self.actor)
                        && self.visible(value.unwrap_or_default());
                }
            }
            if !allowed
                || (!q.tracked_by.is_empty()
                    && !self
                        .trackers(&p, &n)?
                        .iter()
                        .any(|a| matches(&q.tracked_by, Some(a), &self.actor)))
            {
                continue;
            }
            let v = json!({"path":p,"id":n.id,"reference":format!("{}:{p}",self.space),"kind":kind,"revision":n.rev+i64::from(self.staged.contains_key(&p)),"excerpt":excerpt});
            items.push((score, p, v));
        }
        items.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        Ok(json!({"items":items.into_iter().map(|x|x.2).collect::<Vec<_>>()}))
    }
}
