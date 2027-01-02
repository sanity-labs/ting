//! Read a group of application views at one committed ting position.
use super::*;
use query::{Include, Page, Query, Read, Stream};
use ting_skills::workflow::Workflow;

pub(crate) fn batch(
    app: &App,
    caller: &TingCall,
    queries: &[Read<'_>],
) -> Result<Vec<Result<Page>>> {
    policy::require(caller.policy.actions.allows("resource.read"))?;
    policy::require(queries.iter().all(|(q, _)| q.group() == caller.ting))?;
    let mut tree = Tree::admitted(app, caller, true)?;
    let head = Tree::event_head(&tree.db)?;
    let mut bytes = 0;
    let pages = queries
        .iter()
        .map(|(q, after)| {
            if bytes >= 32 * 1024 * 1024 {
                return Err(invalid("Batch exceeds 32 MiB. Narrow the views"));
            }
            let p = tree.view(q, *after, head)?;
            for item in &p.items {
                bytes += item.to_string().len();
            }
            if bytes > 32 * 1024 * 1024 {
                return Err(invalid("Batch exceeds 32 MiB. Narrow the views"));
            }
            Ok(p)
        })
        .collect();
    tree.db.execute_batch("ROLLBACK")?;
    app.workers.recycle(tree.ting, tree.db);
    caller.check(&*app.db()?)?;
    Ok(pages)
}

fn time(s: &str, now: i64) -> Result<i64> {
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d
            .and_time(chrono::NaiveTime::MIN)
            .and_utc()
            .timestamp_millis());
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(d.timestamp_millis());
    }
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(ms);
    }
    router::duration(s)
        .map(|age| now.saturating_sub(age))
        .map_err(|_| invalid("Use UTC date, RFC3339, epoch milliseconds or duration (2h)"))
}

impl Tree {
    pub(super) fn event_head(db: &Connection) -> Result<i64> {
        Ok(db
            .prepare_cached("SELECT coalesce(max(seq),0) FROM events")?
            .query_row([], |r| r.get(0))?)
    }

    pub(super) fn view(&mut self, q: &Query, after: Option<i64>, head: i64) -> Result<Page> {
        // These windows exclude pending effects. A script acting on a
        // missing reply or a count must still validate its observation.
        match q {
            Query::Messages(_) | Query::Events(_) => self.event_snapshot = Some(head),
            Query::Resource { include, .. } | Query::Resources { include, .. }
                if include.contains(&Include::Messages) =>
            {
                self.event_snapshot = Some(head)
            }
            Query::History(_) => {
                self.scopes.insert("/".into());
            }
            _ => {}
        }
        let limit = q.limit();
        let mut results = match q {
            Query::Messages(s) | Query::Events(s) => {
                return self.ledger(s, after, head, matches!(q, Query::Messages(_)));
            }
            Query::History(s) => return self.versions_window(s, after),
            Query::Resource {
                id, path, include, ..
            } => {
                let key = id.as_ref().or(path.as_ref()).ok_or_else(missing)?;
                let item = self.resolve(key).and_then(|p| self.detail(&p, include));
                let items = match item {
                    Ok(v) => vec![v],
                    Err(Error(404, ..)) => vec![],
                    Err(e) => return Err(e),
                };
                return Ok(Page::state(items, 1));
            }
            Query::Resources {
                path,
                include,
                start,
                kind,
                owner,
                assigned_to,
                state,
                ..
            } => {
                let pattern = clean(self.local(path)?)?;
                let matcher = ops::pattern(&pattern)?;
                let first = pattern.find(ops::META).unwrap_or(pattern.len());
                let prefix = &pattern[..first];
                let start = start.as_deref().unwrap_or("");
                let actor = |v: &Option<String>| -> Result<Option<String>> {
                    match v.as_deref() {
                        None => Ok(None),
                        Some("me") => Ok(Some(self.actor.clone())),
                        Some(id) if valid(id, "iam-", 5) && self.visible(id) => {
                            Ok(Some(id.to_string()))
                        }
                        _ => Err(invalid("Expected me or a visible actor ID")),
                    }
                };
                // Direct children have an index. Bound other glob scans by their literal prefix.
                let direct = &pattern[first..] == "*" && prefix.ends_with('/');
                let predicate = if direct {
                    "r.parent=?1"
                } else {
                    "r.path>=?1 AND substr(r.path,1,length(?1))=?1 AND ting_match(?2,r.path)"
                };
                let owner = actor(owner)?;
                let assigned = actor(assigned_to)?;
                let filter_work = assigned.is_some() || state.is_some();
                // Keep the indexed scan. Fetch one replacement for each path
                // that can disappear, then merge changes before paging.
                let mut changed: Set<_> = self
                    .staged
                    .keys()
                    .filter(|p| !virtual_path(p))
                    .cloned()
                    .collect();
                if filter_work {
                    self.workflow_reads.observe(&self.db, None)?;
                    changed.extend(self.pending_work_paths()?);
                }
                if direct {
                    self.dirs.insert(parent(&pattern).to_owned());
                } else {
                    self.scopes.insert(parent(prefix).to_owned());
                }
                let mut paths=strings(&self.db,&format!(
                    "SELECT r.path FROM resources r WHERE {predicate} AND r.path>?3
                    AND (?4 IS NULL OR r.meta->>'owner'=?4)
                    AND (?5 IS NULL OR (r.content_rev IS NULL)=(?5='folder'))
                    AND ((?6 IS NULL AND ?7 IS NULL) OR EXISTS(
                        SELECT 1 FROM workflow_versions w WHERE w.resource=r.id AND w.next_seq IS NULL AND NOT w.terminal
                        AND (?6 IS NULL OR w.assignee=?6) AND (?7 IS NULL OR w.state=?7)))
                    ORDER BY r.path LIMIT ?8"),
                    params![if direct{parent(&pattern)}else{prefix},pattern,start,owner,kind,assigned,state,limit+1+changed.len()])?;
                if !changed.is_empty() {
                    paths.retain(|p| !changed.contains(p));
                    for p in changed {
                        let matches = if direct {
                            p != "/" && parent(&p) == parent(&pattern)
                        } else {
                            matcher.is_match(&p)
                        };
                        if p.as_str() <= start || !matches {
                            continue;
                        }
                        let Some(n) = self.get(&p)? else { continue };
                        if owner.as_ref().is_some_and(|a| n.meta["owner"] != *a)
                            || kind.as_ref().is_some_and(|k| n.dir() != (k == "folder"))
                        {
                            continue;
                        }
                        if filter_work {
                            let Some(w) = self.active_work(&n.id)? else {
                                continue;
                            };
                            if (assigned.is_some() && w.assignee != assigned)
                                || state.as_ref().is_some_and(|s| w.state != *s)
                            {
                                continue;
                            }
                        }
                        paths.push(p);
                    }
                    paths.sort();
                }
                let mut items = vec![];
                let mut bytes = 0;
                for p in paths.iter().take(limit) {
                    let item = self.detail(p, include)?;
                    bytes += item.to_string().len();
                    if bytes > BUDGET {
                        return Err(invalid(
                            "Tree exceeds 8 MiB. Lower limit or request fewer fields",
                        ));
                    }
                    items.push(item);
                }
                return Ok(Page {
                    items,
                    more: paths.len() > limit,
                    through: None,
                    membership_rev: None,
                });
            }
            Query::Search { text, path, .. } => self.action(Action::Search(Box::new(Search {
                text: Some(text.clone()),
                scope: path.clone(),
                ..Default::default()
            })))?,
            Query::Workflows {
                path,
                state,
                assigned_to,
                unassigned,
                all,
                ..
            } => self.workflow(Workflow::List {
                glob: path.clone(),
                state: state.clone(),
                assigned_to: assigned_to.clone(),
                unassigned: *unassigned,
                all: *all,
            })?,
            _ => return Err(invalid("Expected ting query")),
        };
        Ok(Page::state(
            std::mem::take(results["items"].as_array_mut().ok_or_else(unavailable)?),
            limit,
        ))
    }

    fn senders(&self) -> Option<String> {
        if let policy::Selector::Ids(allowed) = &self.policy.users {
            let mut ids = allowed.clone();
            ids.insert(self.actor.clone());
            Some(json!(ids).to_string())
        } else {
            None
        }
    }

    fn detail(&mut self, p: &str, include: &[Include]) -> Result {
        if virtual_path(p) {
            return Err(invalid("Use actors for presence and profiles"));
        }
        let n = self.node(p)?;
        let mut row = self.describe(
            p,
            &n,
            include.contains(&Include::Workflow),
            include.contains(&Include::Subscribers),
        )?;
        if include.contains(&Include::Content) && n.file.as_ref().is_some_and(|f| !f.blob()) {
            row["content"] =
                json!(String::from_utf8(self.read_file(&n, p)?).map_err(|_| unavailable())?);
        }
        if include.contains(&Include::Children) && n.dir() {
            self.dirs.insert(p.to_owned());
            let mut count: i64 = self
                .db
                .prepare_cached("SELECT count(*) FROM resources WHERE parent=?")?
                .query_row([p], |r| r.get(0))?;
            for (path, node) in &self.staged {
                if parent(path) == p && !virtual_path(path) {
                    count += i64::from(node.is_some()) - i64::from(self.original(path)?.is_some());
                }
            }
            row["children"] = json!(count);
        }
        if include.contains(&Include::Messages) {
            let mut messages = self.db.prepare_cached("SELECT count(*),max(e.created_ms),max(e.seq) FROM event_targets t JOIN events e USING(seq)
                WHERE t.resource=?1 AND e.type='message' AND (?2 IS NULL OR e.actor_id IN (SELECT value FROM json_each(?2)))")?
                .query_row(params![n.id,self.senders()],|r|Ok(json!({"count":r.get::<_,i64>(0)?,"latest_ms":r.get::<_,Option<i64>>(1)?,"seq":r.get::<_,Option<i64>>(2)?})))?;
            if n.dir() {
                let total: i64 = if p == "/" {
                    self.db
                        .prepare_cached(
                            "SELECT count(*) FROM events e
                            WHERE e.type='message' AND (?1 IS NULL OR e.actor_id IN (SELECT value FROM json_each(?1)))",
                        )?
                        .query_row(params![self.senders()], |r| r.get(0))?
                } else {
                    let lo = format!("{p}/");
                    let hi = format!("{p}0");
                    self.db
                        .prepare_cached(
                            "SELECT count(DISTINCT t.seq)
                            FROM resources r
                            JOIN event_targets t ON t.resource = r.id
                            JOIN events e ON e.seq = t.seq
                            WHERE (r.path=?1 OR (r.path>=?2 AND r.path<?3))
                              AND e.type='message'
                              AND (?4 IS NULL OR e.actor_id IN (SELECT value FROM json_each(?4)))",
                        )?
                        .query_row(params![p, lo, hi, self.senders()], |r| r.get(0))?
                };
                messages["total"] = json!(total);
                messages["membership_rev"] = json!(subtree_membership_rev(&self.db, p)?);
            }
            row["messages"] = messages;
        }
        Ok(row)
    }

    fn versions_window(&self, s: &Stream, after: Option<i64>) -> Result<Page> {
        let order = if after.is_some() { "ASC" } else { "DESC" };
        let mut stmt = self.db.prepare_cached(&format!(
            "SELECT c.seq,c.id,c.actor,c.created,c.message,
            (SELECT count(*) FROM changes WHERE commit_seq=c.seq) AS n FROM commits c
            WHERE c.seq>? AND c.seq<? AND n>0 ORDER BY c.seq {order} LIMIT ?"
        ))?;
        let mut items=stmt.query_map(params![after.unwrap_or(0),s.before.unwrap_or(i64::MAX),s.limit+1],|r|{
            let a:String=r.get(2)?;
            Ok(json!({"version":r.get::<_,i64>(0)?,"id":r.get::<_,String>(1)?,"actor":self.visible(&a).then_some(a),
                "created_ms":r.get::<_,i64>(3)?,"message":r.get::<_,Option<String>>(4)?,"changes":r.get::<_,i64>(5)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        let more = items.len() > s.limit;
        items.truncate(s.limit);
        Page::stream(items, more, after, self.base, "version")
    }

    pub(super) fn ledger(
        &self,
        s: &Stream,
        after: Option<i64>,
        head: i64,
        messages_only: bool,
    ) -> Result<Page> {
        let since = s.since.as_deref().map(|v| time(v, self.at)).transpose()?;
        let until = s.until.as_deref().map(|v| time(v, self.at)).transpose()?;
        if since.zip(until).is_some_and(|(a, b)| a >= b) {
            return Err(invalid("since must precede until"));
        }
        if let Some(from) = &s.from {
            policy::require(self.visible(from))?;
        }
        use rusqlite::types::Value as Arg;
        let mut args = vec![
            Arg::Integer(after.unwrap_or(0)),
            Arg::Integer(s.before.unwrap_or(i64::MAX)),
        ];
        // Scan matching positions in page order, seeking directly past the
        // cursor even for common terms. Only fetch envelopes for visible hits.
        let (mut sql, position) = if let Some(text) = &s.search {
            args.push(ops::expression(text)?.into());
            (
                String::from(
                    "SELECT seq,id FROM event_text CROSS JOIN events ON seq=event_text.rowid
                 WHERE event_text.rowid>? AND event_text.rowid<? AND event_text MATCH ?",
                ),
                "event_text.rowid",
            )
        } else {
            (
                String::from("SELECT seq,id FROM events WHERE seq>? AND seq<?"),
                "seq",
            )
        };
        sql.push_str(if messages_only {
            " AND type='message'"
        } else {
            " AND type NOT IN ('subscription.started','subscription.ended')"
        });
        if let Some(ids) = self.senders() {
            sql.push_str(" AND actor_id IN (SELECT value FROM json_each(?))");
            args.push(ids.into());
        }
        for (value, clause) in [
            (&s.from, " AND actor_id=?"),
            (&s.thread, " AND thread_id=?"),
        ] {
            if let Some(value) = value {
                sql.push_str(clause);
                args.push(value.clone().into());
            }
        }
        if let Some(n) = since {
            sql.push_str(" AND created_ms>=?");
            args.push(n.into());
        }
        if let Some(n) = until {
            sql.push_str(" AND created_ms<?");
            args.push(n.into());
        }
        let mut subtree_path: Option<String> = None;
        let mut flag_resource = None;
        let mut flag_paths = None;
        if let Some(to) = s.to.as_deref() {
            let mut target = if let Some(ting) = ting_skills::actors::qualifier(to) {
                self.check_ting(ting)?;
                to[ting.len() + 1..].to_owned()
            } else {
                self.local(to)?.to_owned()
            };
            self.actor_selector(&mut target)?;
            let to = target.as_str();
            if valid(to, "iam-", 5) {
                policy::require(self.visible(to))?;
                sql.push_str(
                    " AND seq IN (SELECT event_seq FROM event_recipients WHERE rule IS NULL AND actor_id=? AND event_seq>?1 AND event_seq<?2)",
                );
                args.push(to.to_string().into());
            } else if s.subtree {
                let folder_path: Option<String> = if valid(to, "res-", 8) {
                    self.db
                        .prepare_cached("SELECT path FROM resources WHERE id=?")?
                        .query_row([to], |r| r.get(0))
                        .ok()
                } else {
                    Some(clean(to)?)
                };
                match folder_path.as_deref() {
                    Some("/") => {
                        // Root subtree matches every visible message in the ting
                        // (including direct messages and messages to deleted files).
                    }
                    Some(p) => {
                        subtree_path = Some(p.to_string());
                        let lo = format!("{p}/");
                        let hi = format!("{p}0");
                        sql.push_str(
                            " AND seq IN (
                                SELECT t.seq
                                FROM resources r
                                JOIN event_targets t ON t.resource = r.id
                                WHERE (r.path=? OR (r.path>=? AND r.path<?))
                                  AND t.seq>?1 AND t.seq<?2
                            )",
                        );
                        args.push(p.to_string().into());
                        args.push(lo.into());
                        args.push(hi.into());
                    }
                    None => {
                        // Resource ID no longer exists in the current tree.
                        sql.push_str(" AND 0");
                    }
                }
            } else if valid(to, "res-", 8) {
                flag_resource = Some(to.to_owned());
                sql.push_str(" AND seq IN (SELECT seq FROM event_targets WHERE resource=? AND seq>?1 AND seq<?2)");
                args.push(to.to_string().into());
            } else {
                let p = clean(to)?;
                flag_paths = Some(ops::pattern(&p)?);
                if p.contains(ops::META) {
                    sql.push_str(" AND EXISTS (SELECT 1 FROM event_targets t WHERE t.seq=events.seq AND ting_match(?,t.path))");
                } else {
                    sql.push_str(" AND seq IN (SELECT seq FROM event_targets WHERE path=? AND seq>?1 AND seq<?2)");
                }
                args.push(p.into());
            }
        }
        sql.push_str(" ORDER BY ");
        sql.push_str(position);
        sql.push_str(if after.is_some() {
            " LIMIT ?"
        } else {
            " DESC LIMIT ?"
        });
        args.push(((s.limit + 1) as i64).into());
        let mut stmt = self.db.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        let mut items = vec![];
        let mut more = false;
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            if items.len() == s.limit || bytes >= BUDGET {
                more = true;
                break;
            }
            let event = messages::envelope(
                &self.db,
                &self.ting,
                row.get_ref(1)?.as_str().map_err(|_| unavailable())?,
            )?;
            let mut v = event.value;
            v["seq"] = json!(row.get::<_, i64>(0)?);
            if s.subtree
                && let Some(res) = v["resources"].as_array_mut()
            {
                let mut cur_path = self
                    .db
                    .prepare_cached("SELECT path FROM resources WHERE id=?")?;
                for r in res.iter_mut() {
                    if let Some(rid) = r["id"].as_str()
                        && let Some(p) = cur_path
                            .query_row([rid], |row| row.get::<_, String>(0))
                            .optional()?
                    {
                        r["current_path"] = json!(p);
                    }
                }
            }
            if let Some(resources) = v["resources"].as_array_mut() {
                for t in resources {
                    if flag_resource.as_ref().is_some_and(|id| t["id"] != *id)
                        || flag_paths.as_ref().is_some_and(|glob| {
                            !glob.is_match(
                                t["reference"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .split_once(':')
                                    .map_or("", |p| p.1),
                            )
                        })
                        || subtree_path.as_ref().is_some_and(|p| {
                            !t["current_path"]
                                .as_str()
                                .is_some_and(|path| below(path, p))
                        })
                    {
                        t.as_object_mut().unwrap().remove("flags");
                    }
                }
            }
            if s.bodies {
                v["body"] = messages::body(&self.db, event.body_id)?;
            }
            let size = v.to_string().len();
            if !items.is_empty() && bytes + size > BUDGET {
                more = true;
                break;
            }
            bytes += size;
            items.push(v);
        }
        messages::filter_recipients(&self.policy.users, &self.actor, &mut items);
        {
            let reg = self.app.db()?;
            for v in &mut items {
                messages::attribute(&reg, v)?;
            }
        }
        let mut page = Page::stream(items, more, after, head, "seq")?;
        if let Some(ref p) = subtree_path {
            page.membership_rev = Some(subtree_membership_rev(&self.db, p)?);
        }
        Ok(page)
    }
}

/// Latest commit sequence that moved or deleted a resource into, out of, or
/// within folder `p`. New messages, content edits, and newly created files do
/// not change this revision.
fn subtree_membership_rev(db: &Connection, p: &str) -> Result<i64> {
    if p == "/" {
        return Ok(0);
    }
    let lo = format!("{p}/");
    let hi = format!("{p}0");
    Ok(db
        .prepare_cached(
            "SELECT coalesce(max(commit_seq), 0) FROM (
                SELECT max(commit_seq) AS commit_seq FROM changes
                WHERE (path=?1 OR (path>=?2 AND path<?3))
                  AND old_path IS NOT NULL AND old_path!=path
                UNION ALL
                SELECT max(commit_seq) AS commit_seq FROM changes
                WHERE (old_path=?1 OR (old_path>=?2 AND old_path<?3))
                  AND (path IS NULL OR path!=old_path)
            )",
        )?
        .query_row(params![p, lo, hi], |r| r.get(0))?)
}
