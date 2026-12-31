//! Read a group of application views at one committed ting position.
use super::*;
use query::{Include, Page, Query, Read, Stream};
use ting_skills::workflow::Workflow;

pub(crate) fn read(
    app: &App,
    req: &Call,
    ting: &str,
    a: &str,
    queries: &[Read<'_>],
) -> Result<Vec<Result<Page>>> {
    policy::require(req.auth.policy.actions.allows("resource.read"))?;
    let mut tree = Tree::open(app, req, ting, a, true)?;
    let head = tree
        .db
        .query_row("SELECT coalesce(max(seq),0) FROM events", [], |r| r.get(0))?;
    let mut bytes = 0;
    let pages = queries
        .iter()
        .map(|(q, after)| {
            if bytes >= 32 * 1024 * 1024 {
                return Err(invalid("Batch exceeds 32 MiB. Narrow the views"));
            }
            let p = tree.view(req, q, *after, head)?;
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
    access(&*app.db()?, req, ting, a)?;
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
    fn view(&mut self, req: &Call, q: &Query, after: Option<i64>, head: i64) -> Result<Page> {
        let limit = q.limit();
        let mut results = match q {
            Query::Messages(s) | Query::Events(s) => {
                return self.ledger(req, s, after, head, matches!(q, Query::Messages(_)));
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
                ops::pattern(&pattern)?;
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
                let paths=strings(&self.db,&format!(
                    "SELECT r.path FROM resources r WHERE {predicate} AND r.path>?3
                    AND (?4 IS NULL OR r.meta->>'owner'=?4)
                    AND (?5 IS NULL OR (r.content_rev IS NULL)=(?5='folder'))
                    AND ((?6 IS NULL AND ?7 IS NULL) OR EXISTS(
                        SELECT 1 FROM workflow_versions w WHERE w.resource=r.id AND w.next_seq IS NULL AND NOT w.terminal
                        AND (?6 IS NULL OR w.assignee=?6) AND (?7 IS NULL OR w.state=?7)))
                    ORDER BY r.path LIMIT ?8"),
                    params![if direct{parent(&pattern)}else{prefix},pattern,start,actor(owner)?,kind,actor(assigned_to)?,state,limit+1])?;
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
                json!(String::from_utf8(self.content(&n)?).map_err(|_| unavailable())?);
        }
        if include.contains(&Include::Children) && n.dir() {
            row["children"] = json!(
                self.db
                    .prepare_cached("SELECT count(*) FROM resources WHERE parent=?")?
                    .query_row([p], |r| r.get::<_, i64>(0))?
            );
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

    fn ledger(
        &self,
        req: &Call,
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
        let resolve_actor = |entry: &str| -> Result<String> {
            let id = if entry == "me" {
                if self.actor.is_empty() {
                    return Err(invalid("Select an identity to filter by me"));
                }
                self.actor.as_str()
            } else {
                entry
            };
            policy::require(self.visible(id))?;
            Ok(id.to_owned())
        };
        let placeholders = |n: usize| std::iter::repeat_n("?", n).collect::<Vec<_>>().join(",");
        let from_ids = if let Some(from) = &s.from {
            let mut ids = Vec::with_capacity(from.len());
            for entry in from {
                let id = resolve_actor(entry)?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            Some(ids)
        } else {
            None
        };
        let with_ids = if let Some(with) = &s.with {
            let mut ids = Vec::with_capacity(with.len());
            for entry in with {
                let id = resolve_actor(entry)?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            Some(ids)
        } else {
            None
        };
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
        sql.push_str(if messages_only || s.direct {
            " AND type='message'"
        } else {
            " AND type NOT IN ('subscription.started','subscription.ended')"
        });
        if s.direct {
            sql.push_str(" AND NOT EXISTS (SELECT 1 FROM event_targets t WHERE t.seq=events.seq)");
        }
        if let Some(ids) = self.senders() {
            sql.push_str(" AND actor_id IN (SELECT value FROM json_each(?))");
            args.push(ids.into());
        }
        if let Some(ids) = from_ids {
            if ids.len() == 1 {
                sql.push_str(" AND actor_id=?");
                args.push(ids.into_iter().next().unwrap().into());
            } else {
                sql.push_str(&format!(" AND actor_id IN ({})", placeholders(ids.len())));
                for id in ids {
                    args.push(id.into());
                }
            }
        }
        if let Some(ids) = with_ids {
            let ph = placeholders(ids.len());
            sql.push_str(&format!(
                " AND (actor_id IN ({ph}) OR seq IN (SELECT event_seq FROM event_recipients WHERE rule IS NULL AND actor_id IN ({ph}) AND event_seq>?1 AND event_seq<?2))"
            ));
            for id in &ids {
                args.push(id.clone().into());
            }
            for id in ids {
                args.push(id.into());
            }
        }
        if let Some(thread) = &s.thread {
            sql.push_str(" AND thread_id=?");
            args.push(thread.clone().into());
        }
        if let Some(n) = since {
            sql.push_str(" AND created_ms>=?");
            args.push(n.into());
        }
        if let Some(n) = until {
            sql.push_str(" AND created_ms<?");
            args.push(n.into());
        }
        enum SubtreeTarget {
            Path(String),
            MissingId(String),
        }
        let mut subtree_targets: Vec<SubtreeTarget> = Vec::new();
        if let Some(to_list) = &s.to {
            let mut has_root = false;
            let mut actors: Vec<String> = Vec::new();
            let mut subtree_paths: Vec<String> = Vec::new();
            let mut missing_ids: Vec<String> = Vec::new();
            let mut resource_ids: Vec<String> = Vec::new();
            let mut exact_paths: Vec<String> = Vec::new();
            let mut patterns: Vec<String> = Vec::new();
            for raw in to_list {
                if raw == "me" {
                    let id = resolve_actor(raw)?;
                    if !actors.contains(&id) {
                        actors.push(id);
                    }
                } else {
                    let to = self.local(raw)?;
                    if valid(to, "iam-", 5) {
                        let id = resolve_actor(to)?;
                        if !actors.contains(&id) {
                            actors.push(id);
                        }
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
                            Some("/") => has_root = true,
                            Some(p) => {
                                let p = p.to_string();
                                if !subtree_paths.contains(&p) {
                                    subtree_paths.push(p);
                                }
                            }
                            None => {
                                let id = to.to_string();
                                if !missing_ids.contains(&id) {
                                    missing_ids.push(id);
                                }
                            }
                        }
                    } else if valid(to, "res-", 8) {
                        let id = to.to_string();
                        if !resource_ids.contains(&id) {
                            resource_ids.push(id);
                        }
                    } else {
                        let p = clean(to)?;
                        if p.contains(ops::META) {
                            ops::pattern(&p)?;
                            if !patterns.contains(&p) {
                                patterns.push(p);
                            }
                        } else if !exact_paths.contains(&p) {
                            exact_paths.push(p);
                        }
                    }
                }
            }
            if !has_root {
                // Collapse nested subtree paths: shorter ancestors first; a
                // descendant's changes also count for its ancestor.
                subtree_paths.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
                let mut collapsed: Vec<String> = Vec::with_capacity(subtree_paths.len());
                for p in subtree_paths {
                    let covered = collapsed.iter().any(|anc| {
                        p == *anc
                            || p.strip_prefix(anc.as_str())
                                .is_some_and(|rest| rest.starts_with('/'))
                    });
                    if !covered {
                        collapsed.push(p);
                    }
                }

                let mut clauses: Vec<String> = Vec::new();
                for id in actors {
                    clauses.push(
                        "seq IN (SELECT event_seq FROM event_recipients WHERE rule IS NULL AND actor_id=? AND event_seq>?1 AND event_seq<?2)".into(),
                    );
                    args.push(id.into());
                }
                if after.is_some() {
                    if !collapsed.is_empty() {
                        let mut expr = String::from(
                            "seq IN (SELECT t.seq FROM event_targets t CROSS JOIN resources r ON r.id = t.resource WHERE (",
                        );
                        for (i, p) in collapsed.into_iter().enumerate() {
                            if i > 0 {
                                expr.push_str(" OR ");
                            }
                            expr.push_str("(r.path=? OR (r.path>=? AND r.path<?))");
                            let lo = format!("{p}/");
                            let hi = format!("{p}0");
                            subtree_targets.push(SubtreeTarget::Path(p.clone()));
                            args.push(p.into());
                            args.push(lo.into());
                            args.push(hi.into());
                        }
                        expr.push_str(") AND t.seq>?1 AND t.seq<?2)");
                        clauses.push(expr);
                    }
                } else {
                    for p in collapsed {
                        let lo = format!("{p}/");
                        let hi = format!("{p}0");
                        subtree_targets.push(SubtreeTarget::Path(p.clone()));
                        clauses.push(
                            "seq IN (SELECT t.seq FROM resources r CROSS JOIN event_targets t ON t.resource = r.id WHERE (r.path=? OR (r.path>=? AND r.path<?)) AND t.seq>?1 AND t.seq<?2)".into(),
                        );
                        args.push(p.into());
                        args.push(lo.into());
                        args.push(hi.into());
                    }
                }
                for id in missing_ids {
                    subtree_targets.push(SubtreeTarget::MissingId(id));
                    clauses.push("0".into());
                }
                for id in resource_ids {
                    clauses.push(
                        "seq IN (SELECT seq FROM event_targets WHERE resource=? AND seq>?1 AND seq<?2)".into(),
                    );
                    args.push(id.into());
                }
                for p in exact_paths {
                    clauses.push(
                        "seq IN (SELECT seq FROM event_targets WHERE path=? AND seq>?1 AND seq<?2)"
                            .into(),
                    );
                    args.push(p.into());
                }
                if !patterns.is_empty() {
                    let mut expr = String::from(
                        "EXISTS (SELECT 1 FROM event_targets t WHERE t.seq=events.seq AND (",
                    );
                    for (i, p) in patterns.into_iter().enumerate() {
                        if i > 0 {
                            expr.push_str(" OR ");
                        }
                        expr.push_str("ting_match(?,t.path)");
                        args.push(p.into());
                    }
                    expr.push_str("))");
                    clauses.push(expr);
                }
                if clauses.len() == 1 {
                    sql.push_str(" AND ");
                    sql.push_str(&clauses[0]);
                } else {
                    sql.push_str(" AND (");
                    sql.push_str(&clauses.join(" OR "));
                    sql.push(')');
                }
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
        messages::recipients(req, &self.actor, &mut items);
        {
            let reg = self.app.db()?;
            for v in &mut items {
                messages::attribute(&reg, v)?;
            }
        }
        let mut page = Page::stream(items, more, after, head, "seq")?;
        if !subtree_targets.is_empty() {
            let mut max_rev = 0;
            for target in &subtree_targets {
                let rev = match target {
                    SubtreeTarget::Path(p) => subtree_membership_rev(&self.db, p)?,
                    SubtreeTarget::MissingId(id) => deleted_resource_rev(&self.db, id)?,
                };
                max_rev = max_rev.max(rev);
            }
            page.membership_rev = Some(max_rev);
        }
        Ok(page)
    }
}

/// Commit sequence that deleted `id`, or 0 if it was never deleted.
fn deleted_resource_rev(db: &Connection, id: &str) -> Result<i64> {
    Ok(db
        .prepare_cached("SELECT revision FROM deleted WHERE id=?")?
        .query_row([id], |r| r.get(0))
        .optional()?
        .unwrap_or(0))
}

/// Latest commit sequence that moved, deleted, or restored a resource into,
/// out of, or within folder `p`. New messages, content edits, and newly
/// created files do not change this revision.
fn subtree_membership_rev(db: &Connection, p: &str) -> Result<i64> {
    if p == "/" {
        return Ok(0);
    }
    let lo = format!("{p}/");
    let hi = format!("{p}0");
    Ok(db
        .prepare_cached(
            "SELECT coalesce(max(commit_seq), 0) FROM (
                SELECT max(commit_seq) AS commit_seq FROM changes c
                WHERE (c.path=?1 OR (c.path>=?2 AND c.path<?3))
                  AND (
                    (c.old_path IS NOT NULL AND c.old_path!=c.path)
                    OR (c.old_path IS NULL AND EXISTS (
                      SELECT 1 FROM changes prev
                      WHERE prev.resource=c.resource AND prev.commit_seq<c.commit_seq
                    ))
                  )
                UNION ALL
                SELECT max(commit_seq) AS commit_seq FROM changes
                WHERE (old_path=?1 OR (old_path>=?2 AND old_path<?3))
                  AND (path IS NULL OR path!=old_path)
            )",
        )?
        .query_row(params![p, lo, hi], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::{A, TING_ID, setup};

    const B: &str = "iam-bbbbb";
    const C: &str = "iam-ccccc";

    fn add_actor(app: &App, id: &str, ext: &str, name: &str) {
        let reg = app.db().unwrap();
        reg.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES (?1,?2,'default','identity',?3,?4,'','agent')",
            params![format!("s-{id}"), id, ext, name],
        )
        .unwrap();
        reg.execute(
            "INSERT INTO joined_tings VALUES (?1,?2,'join')",
            params![id, TING_ID],
        )
        .unwrap();
    }

    fn post_msg(
        app: &App,
        base: &Call,
        sender: &str,
        ext: &str,
        to: Vec<&str>,
        tldr: &str,
    ) -> Value {
        let mut req = base.clone();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/messages");
        req.identity = ext.into();
        req.key = format!("k-{tldr}");
        req.body = json!({"to": to, "tldr": tldr});
        request(app, &req, TING_ID, sender, "messages").unwrap()
    }

    fn reply_msg(
        app: &App,
        base: &Call,
        sender: &str,
        ext: &str,
        reply_to: &str,
        tldr: &str,
    ) -> Value {
        let mut req = base.clone();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/messages");
        req.identity = ext.into();
        req.key = format!("k-{tldr}");
        req.body = json!({"reply_to": reply_to, "tldr": tldr});
        request(app, &req, TING_ID, sender, "messages").unwrap()
    }

    fn tldrs(v: &Value) -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["tldr"].as_str().unwrap().to_owned())
            .collect()
    }

    fn query_post(app: &App, base: &Call, ext: &str, body: Value) -> Result<Value> {
        let mut req = base.clone();
        req.identity = ext.into();
        let q = query::parse(body)?;
        query::once(app, &req, q)
    }

    fn query_get(app: &App, base: &Call, ext: &str, pairs: &[(&str, &str)]) -> Result<Value> {
        let mut req = base.clone();
        req.identity = ext.into();
        req.query_pairs = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        query::messages(app, &req, TING_ID)
    }

    #[test]
    fn message_filters_across_get_post_and_live_updates() {
        let (_dir, app, mut req) = setup();
        add_actor(&app, B, "bob", "Bob");
        add_actor(&app, C, "carol", "Carol");

        // Create /design/spec.md as B (so B is owner), and /ops/run.md + /temp.txt as A.
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.identity = "bob".into();
        req.body =
            json!({"changes": [{"op": "put", "path": "/design/spec.md", "content": "spec"}]});
        let created_b = request(&app, &req, TING_ID, B, "files").unwrap();
        let spec_id = created_b["files"][0]["id"].as_str().unwrap().to_owned();

        req.identity = "test".into();
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/ops/run.md", "content": "run"},
                {"op": "put", "path": "/temp.txt", "content": "bye"}
            ]
        });
        let created = request(&app, &req, TING_ID, A, "files").unwrap();
        let ops_id = created["files"][0]["id"].as_str().unwrap().to_owned();
        let temp_id = created["files"][1]["id"].as_str().unwrap().to_owned();

        // Post diverse messages:
        // 1. DM A -> B
        let m1 = post_msg(&app, &req, A, "test", vec![B], "dm-a-b");
        // 2. Reply B -> A (still direct)
        let _m2 = reply_msg(
            &app,
            &req,
            B,
            "bob",
            m1["reference"].as_str().unwrap(),
            "dm-b-a",
        );
        // 3. DM B -> C
        let _m3 = post_msg(&app, &req, B, "bob", vec![C], "dm-b-c");
        // 4. Message A -> /design/spec.md (B is owner, NOT named)
        let m4 = post_msg(&app, &req, A, "test", vec!["/design/spec.md"], "file-spec");
        // 5. Reply B -> m4 (inherits resource target, so NOT direct)
        let _m5 = reply_msg(
            &app,
            &req,
            B,
            "bob",
            m4["reference"].as_str().unwrap(),
            "reply-spec",
        );
        // 6. Message A -> B AND /ops/run.md (names B, but has resource -> NOT direct)
        let _m6 = post_msg(&app, &req, A, "test", vec![B, "/ops/run.md"], "both-b-ops");
        // 7. Message C -> /temp.txt, then delete /temp.txt (still NOT direct)
        let _m7 = post_msg(&app, &req, C, "carol", vec!["/temp.txt"], "file-temp");
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({"changes": [{"op": "delete", "path": "/temp.txt"}]});
        request(&app, &req, TING_ID, A, "files").unwrap();

        // Verify POST and GET return identical results for every filter!
        // 1. My direct messages (for A): dm-a-b, dm-b-a
        let p = query_post(
            &app,
            &req,
            "test",
            json!({"type": "messages", "ting": TING_ID, "direct": true, "with": "me"}),
        )
        .unwrap();
        let g = query_get(&app, &req, "test", &[("direct", "true"), ("with", "me")]).unwrap();
        assert_eq!(tldrs(&p), vec!["dm-a-b", "dm-b-a"]);
        assert_eq!(tldrs(&g), tldrs(&p));

        // 2. Everyone's direct messages
        let p = query_post(
            &app,
            &req,
            "test",
            json!({"type": "messages", "ting": TING_ID, "direct": true}),
        )
        .unwrap();
        let g = query_get(&app, &req, "test", &[("direct", "true")]).unwrap();
        assert_eq!(tldrs(&p), vec!["dm-a-b", "dm-b-a", "dm-b-c"]);
        assert_eq!(tldrs(&g), tldrs(&p));

        // 3. Direct messages on `events` matches ONLY messages (no resource.created etc.)
        let ev = query_post(
            &app,
            &req,
            "test",
            json!({"type": "events", "ting": TING_ID, "direct": true}),
        )
        .unwrap();
        assert_eq!(tldrs(&ev), vec!["dm-a-b", "dm-b-a", "dm-b-c"]);

        // 4. `direct: false` equals leaving it out
        let all = query_post(
            &app,
            &req,
            "test",
            json!({"type": "messages", "ting": TING_ID}),
        )
        .unwrap();
        let df = query_post(
            &app,
            &req,
            "test",
            json!({"type": "messages", "ting": TING_ID, "direct": false}),
        )
        .unwrap();
        assert_eq!(tldrs(&df), tldrs(&all));

        // 5. `to: "me"` for B excludes file-spec (where B is only owner), includes dm-a-b and both-b-ops
        let p = query_post(
            &app,
            &req,
            "bob",
            json!({"type": "messages", "ting": TING_ID, "to": "me"}),
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["dm-a-b", "both-b-ops"]);

        // 6. `with: "me"` for B excludes file-spec, includes dm-a-b, dm-b-a, dm-b-c, reply-spec, both-b-ops
        let p = query_post(
            &app,
            &req,
            "bob",
            json!({"type": "messages", "ting": TING_ID, "with": "me"}),
        )
        .unwrap();
        assert_eq!(
            tldrs(&p),
            vec!["dm-a-b", "dm-b-a", "dm-b-c", "reply-spec", "both-b-ops"]
        );

        // 7. Direct messages between B and A using list `from` and list `to`
        let p = query_post(
            &app,
            &req,
            "test",
            json!({
                "type": "messages", "ting": TING_ID, "direct": true,
                "from": ["me", B], "to": ["me", B]
            }),
        )
        .unwrap();
        let g = query_get(
            &app,
            &req,
            "test",
            &[
                ("direct", "true"),
                ("from", "me"),
                ("from", B),
                ("to", "me"),
                ("to", B),
            ],
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["dm-a-b", "dm-b-a"]);
        assert_eq!(tldrs(&g), tldrs(&p));

        // 8. `direct: true` with item + actor in `to`: item matches nothing, actor still matches
        let p = query_post(
            &app,
            &req,
            "test",
            json!({
                "type": "messages", "ting": TING_ID, "direct": true,
                "to": ["/design/spec.md", C]
            }),
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["dm-b-c"]);

        // 9. `direct: true` + `to: "/"` + `subtree: true` = every direct message
        let p = query_post(
            &app,
            &req,
            "test",
            json!({
                "type": "messages", "ting": TING_ID, "direct": true, "to": "/", "subtree": true
            }),
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["dm-a-b", "dm-b-a", "dm-b-c"]);

        // 10. Several folders with `subtree: true` via GET and POST
        let p = query_post(
            &app,
            &req,
            "test",
            json!({
                "type": "messages", "ting": TING_ID, "to": ["/design", "/ops"], "subtree": true
            }),
        )
        .unwrap();
        let g = query_get(
            &app,
            &req,
            "test",
            &[("to", "/design"), ("to", "/ops"), ("subtree", "true")],
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["file-spec", "reply-spec", "both-b-ops"]);
        assert_eq!(tldrs(&g), tldrs(&p));

        // 11. Deleted item's own messages still match by resource ID without subtree, not with subtree
        let p = query_post(
            &app,
            &req,
            "test",
            json!({
                "type": "messages", "ting": TING_ID, "to": temp_id
            }),
        )
        .unwrap();
        assert_eq!(tldrs(&p), vec!["file-temp"]);

        // 12. Live incremental catch-up (`after: Some(through)`) for each new filter!
        let live_queries = [
            json!({"type": "messages", "ting": TING_ID, "from": ["me", C]}),
            json!({"type": "messages", "ting": TING_ID, "to": [spec_id, ops_id], "subtree": true}),
            json!({"type": "messages", "ting": TING_ID, "with": ["me", C]}),
            json!({"type": "messages", "ting": TING_ID, "direct": true, "with": "me"}),
        ];
        let parsed: Vec<query::Query> = live_queries
            .iter()
            .map(|v| query::parse(v.clone()).unwrap())
            .collect();
        let mut req_a = req.clone();
        req_a.identity = "test".into();
        let initial_reads: Vec<query::Read<'_>> = parsed.iter().map(|q| (q, None)).collect();
        let initial_pages = query::batch(&app, &req_a, TING_ID, &initial_reads).unwrap();
        let throughs: Vec<Option<i64>> = initial_pages
            .iter()
            .map(|p| p.as_ref().unwrap().through)
            .collect();

        // Post two new messages: one DM C -> A, one message C -> /ops/run.md
        post_msg(&app, &req, C, "carol", vec![A], "new-dm-c-a");
        post_msg(&app, &req, C, "carol", vec!["/ops/run.md"], "new-ops-c");

        let delta_reads: Vec<query::Read<'_>> = parsed.iter().zip(throughs).collect();
        let delta_pages = query::batch(&app, &req_a, TING_ID, &delta_reads).unwrap();
        let delta_tldrs = |idx: usize| -> Vec<String> {
            delta_pages[idx]
                .as_ref()
                .unwrap()
                .items
                .iter()
                .map(|row| row["tldr"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(delta_tldrs(0), vec!["new-dm-c-a", "new-ops-c"]); // from: [me, C]
        assert_eq!(delta_tldrs(1), vec!["new-ops-c"]); // to: [spec_id, ops_id], subtree: true
        assert_eq!(delta_tldrs(2), vec!["new-dm-c-a", "new-ops-c"]); // with: [me, C]
        assert_eq!(delta_tldrs(3), vec!["new-dm-c-a"]); // direct: true, with: me
    }

    #[test]
    fn message_filter_validation_and_restricted_visibility() {
        let (_dir, app, mut req) = setup();
        add_actor(&app, B, "bob", "Bob");
        add_actor(&app, C, "carol", "Carol");

        // 422 on empty lists, >64 entries, wrong types, unknown fields, filters on feed/history
        let bad_65: Vec<&str> = vec![A; 65];
        for bad in [
            json!({"type": "messages", "ting": TING_ID, "from": []}),
            json!({"type": "messages", "ting": TING_ID, "to": []}),
            json!({"type": "messages", "ting": TING_ID, "with": []}),
            json!({"type": "messages", "ting": TING_ID, "from": bad_65}),
            json!({"type": "messages", "ting": TING_ID, "direct": "yes"}),
            json!({"type": "messages", "ting": TING_ID, "unknown": true}),
            json!({"type": "messages", "ting": TING_ID, "with": "not-an-actor"}),
            json!({"type": "feed", "direct": true}),
            json!({"type": "feed", "with": "me"}),
            json!({"type": "history", "ting": TING_ID, "direct": true}),
            json!({"type": "history", "ting": TING_ID, "subtree": true}),
        ] {
            assert_eq!(query::parse(bad.clone()).err().unwrap().0, 422, "{bad}");
        }

        // Duplicate non-list GET parameter -> 422
        assert_eq!(
            query_get(
                &app,
                &req,
                "test",
                &[("direct", "true"), ("direct", "false")]
            )
            .unwrap_err()
            .0,
            422
        );

        // `me` without an identity -> 422
        for body in [
            json!({"type": "messages", "ting": TING_ID, "from": "me"}),
            json!({"type": "messages", "ting": TING_ID, "to": ["me"]}),
            json!({"type": "messages", "ting": TING_ID, "with": "me"}),
        ] {
            assert_eq!(
                query_post(&app, &req, "", body.clone()).unwrap_err().0,
                422,
                "{body}"
            );
        }

        // Restricted token that can only see B (not C) -> 403 when C appears anywhere in from/to/with
        app.db()
            .unwrap()
            .execute(
                "INSERT INTO tokens VALUES('tok-0123456789abcdef',?,'user',0,0,NULL)",
                [hash("parent").as_slice()],
            )
            .unwrap();
        let mut issue_req = req.clone();
        issue_req.body = json!({
            "identity": "test",
            "tings": "*",
            "users": [B],
            "actions": ["resource.read"]
        });
        let restricted_tok =
            restricted::issue(&app, &issue_req, "tok-0123456789abcdef").unwrap()["token"]
                .as_str()
                .unwrap()
                .to_owned();
        req.token = restricted_tok.clone();
        req.auth = restricted::Grant::parse(&app, &restricted_tok, false).unwrap();

        for body in [
            json!({"type": "messages", "ting": TING_ID, "from": [B, C]}),
            json!({"type": "messages", "ting": TING_ID, "to": [B, C]}),
            json!({"type": "messages", "ting": TING_ID, "with": [B, C]}),
        ] {
            assert_eq!(
                query_post(&app, &req, "test", body.clone()).unwrap_err().0,
                403,
                "{body}"
            );
        }
        // Seeing B alone succeeds
        assert!(
            query_post(
                &app,
                &req,
                "test",
                json!({"type": "messages", "ting": TING_ID, "with": ["me", B]})
            )
            .is_ok()
        );

        // OneOrMany type error uses the custom expecting message.
        let err = query::parse(json!({"type": "messages", "ting": TING_ID, "from": [1]}))
            .err()
            .unwrap();
        assert_eq!(err.0, 422);
        assert!(
            err.2.contains("a string or a list of strings"),
            "unexpected error message: {}",
            err.2
        );
    }

    #[test]
    fn subtree_collapse_and_sibling_boundaries() {
        let (_dir, app, base) = setup();
        let mut req = base.clone();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.key = "k-setup".into();
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/w/a.md", "content": "a"},
                {"op": "put", "path": "/w/in/b.md", "content": "b"},
                {"op": "put", "path": "/w/in/del.md", "content": "d"},
                {"op": "put", "path": "/w.x/c.md", "content": "c"},
                {"op": "put", "path": "/w0/e.md", "content": "e"}
            ]
        });
        request(&app, &req, TING_ID, A, "files").unwrap();

        post_msg(&app, &base, A, "test", vec!["/w/a.md"], "m-w");
        post_msg(&app, &base, A, "test", vec!["/w/in/b.md"], "m-w-in");
        post_msg(&app, &base, A, "test", vec!["/w.x/c.md"], "m-wx");
        post_msg(&app, &base, A, "test", vec!["/w0/e.md"], "m-w0");

        // Delete /w/in/del.md so /w has a non-zero membership_rev.
        req.key = "k-del".into();
        req.body = json!({"changes": [{"op": "delete", "path": "/w/in/del.md"}]});
        request(&app, &req, TING_ID, A, "files").unwrap();

        let run = |to: Value, after: Option<i64>| -> query::Page {
            let q = query::parse(json!({
                "type": "messages",
                "ting": TING_ID,
                "to": to,
                "subtree": true
            }))
            .unwrap();
            query::batch(&app, &base, TING_ID, &[(&q, after)])
                .unwrap()
                .pop()
                .unwrap()
                .unwrap()
        };

        let single = run(json!("/w"), None);
        let collapsed = run(json!(["/w", "/w/in", "/w"]), None);
        let reversed = run(json!(["/w/in", "/w", "/w/in"]), None);
        let single_tldrs: Vec<_> = single
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        let collapsed_tldrs: Vec<_> = collapsed
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        let reversed_tldrs: Vec<_> = reversed
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        assert_eq!(single_tldrs, vec!["m-w", "m-w-in"]);
        assert_eq!(collapsed_tldrs, single_tldrs);
        assert_eq!(reversed_tldrs, single_tldrs);
        assert!(single.membership_rev.unwrap() > 0);
        assert_eq!(collapsed.membership_rev, single.membership_rev);
        assert_eq!(reversed.membership_rev, single.membership_rev);

        // /w must NOT absorb /w.x or /w0.
        let with_siblings = run(json!(["/w", "/w.x", "/w0"]), None);
        let sib_tldrs: Vec<_> = with_siblings
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        assert_eq!(sib_tldrs, vec!["m-w", "m-w-in", "m-wx", "m-w0"]);

        // Live delta (after = Some(through)) uses the event_targets-first plan and
        // matches the same collapsed and sibling sets.
        let through = single.through.unwrap();
        post_msg(&app, &base, A, "test", vec!["/w/in/b.md"], "m-w-in-2");
        post_msg(&app, &base, A, "test", vec!["/w.x/c.md"], "m-wx-2");
        post_msg(&app, &base, A, "test", vec!["/w0/e.md"], "m-w0-2");

        let delta_collapsed = run(json!(["/w", "/w/in", "/w"]), Some(through));
        let delta_collapsed_tldrs: Vec<_> = delta_collapsed
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        assert_eq!(delta_collapsed_tldrs, vec!["m-w-in-2"]);

        let delta_siblings = run(json!(["/w", "/w.x", "/w0"]), Some(through));
        let delta_sib_tldrs: Vec<_> = delta_siblings
            .items
            .iter()
            .map(|v| v["tldr"].as_str().unwrap())
            .collect();
        assert_eq!(delta_sib_tldrs, vec!["m-w-in-2", "m-wx-2", "m-w0-2"]);

        // Combined patterns in one EXISTS clause match identically with duplicates.
        let pat = query_post(
            &app,
            &base,
            "test",
            json!({"type": "messages", "ting": TING_ID, "to": ["/w/*.md", "/w0/*.md", "/w/*.md"]}),
        )
        .unwrap();
        assert_eq!(tldrs(&pat), vec!["m-w", "m-w0", "m-w0-2"]);
    }
}
