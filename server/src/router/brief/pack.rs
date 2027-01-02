//! The two delivery modes differ only in their orientation and task inputs.
//! Summaries are selected newest first, then rendered in feed order per group.
use super::*;
use std::collections::BTreeSet;
use std::fmt::Write;
use ting_skills::{actor, escape};

const NORMAL: usize = 8192;
const EXPANDED: usize = 32768;

#[derive(Default)]
struct Group {
    label: String,
    target: String,
    messages: usize,
    other: usize,
    workflows: usize,
    files: usize,
    shown: Vec<String>,
    paths: Vec<String>,
}
type Key = (String, String);
#[derive(Default)]
struct Notice {
    header: String,
    slugs: BTreeMap<String, String>,
    total_direct: usize,
    direct: Vec<String>,
    total_groups: usize,
    groups: BTreeMap<Key, Group>,
    lookup: String,
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

impl Notice {
    fn text(&self, hide: bool) -> String {
        let mut out = self.header.clone();
        if self.total_direct > 0 {
            out.push_str("\n\nAddressed to you");
            for line in self.direct.iter().rev() {
                out.push_str(line)
            }
            let n = self.total_direct - self.direct.len();
            if n > 0 {
                write!(out, "\n  +{n} omitted · ting feed --to me {}", self.lookup).unwrap();
            }
        }
        if self.total_groups > 0 {
            out.push_str("\n\nSubscriptions");
            let visible = if hide { 0 } else { self.groups.len() };
            for ((ting_id, id), g) in self.groups.iter().take(visible) {
                let ting_id = self.slugs.get(ting_id).unwrap_or(ting_id);
                write!(out, "\n  {ting_id}.{id}  {}", g.label).unwrap();
                if g.messages > 0 {
                    write!(out, " · {} message{}", g.messages, plural(g.messages)).unwrap();
                    if g.other > 0 {
                        write!(out, " · {} shown elsewhere", g.other).unwrap();
                    }
                    let n = g.messages - g.shown.len() - g.other;
                    if n > 0 {
                        write!(out, " · {n} omitted").unwrap();
                    }
                }
                if g.workflows > 0 {
                    write!(
                        out,
                        " · {} workflow update{}",
                        g.workflows,
                        plural(g.workflows)
                    )
                    .unwrap();
                }
                if g.files > 0 {
                    write!(out, " · {} file{} changed", g.files, plural(g.files)).unwrap();
                    if !g.paths.is_empty() && g.paths.len() < g.files {
                        write!(out, " · {} omitted", g.files - g.paths.len()).unwrap();
                    }
                }
                for line in g.shown.iter().rev().chain(&g.paths) {
                    out.push_str(line)
                }
            }
            let left = self.total_groups - visible;
            if left > 0 {
                write!(out, "\n  +{left} subscription{} omitted", plural(left)).unwrap();
            }
        }
        write!(out, "\n\nAll events  ting feed {}", self.lookup).unwrap();
        out
    }
}

// Collapse multiple assignment matches to a single system match per row.
// Personal workflow changes are already accounted for in Tasks.
fn groups(w: &Window) -> Result<(usize, BTreeMap<Key, Group>)> {
    let mut stmt = w.db.prepare_cached(
        "
        WITH matches AS (
          SELECT DISTINCT ting,ordinal,CASE WHEN s.value GLOB 'wf-*' THEN 'system' ELSE s.value END sub,
              envelope->>'type' kind
          FROM feed f,json_each(f.subscription_ids) s
          WHERE ordinal>?1 AND ordinal<=?2 AND (
            envelope->>'type' NOT GLOB 'workflow.*' OR ting NOT IN (SELECT key FROM json_each(?4)) OR
            NOT EXISTS(SELECT 1 FROM json_each(f.subscription_ids) WHERE value GLOB 'wf-*'))
        )
        SELECT ting,sub,sum(kind='message'),sum(kind GLOB 'workflow.*'),count(*) OVER ()
        FROM matches GROUP BY ting,sub ORDER BY max(ordinal) DESC,ting,sub LIMIT ?3")?;
    let mut groups = BTreeMap::new();
    let mut total = 0;
    // A heading needs at least a ting and a subscription ID.
    let mut rows = stmt.query(params![
        w.after,
        w.through,
        NORMAL / 16,
        json!(w.joined).to_string()
    ])?;
    let mut tings = BTreeMap::<String, Vec<String>>::new();
    while let Some(row) = rows.next()? {
        let ting_id: String = row.get(0)?;
        let sub: String = row.get(1)?;
        total = row.get(4)?;
        let mut g = Group {
            messages: row.get(2)?,
            workflows: row.get(3)?,
            ..Default::default()
        };
        if sub == "system" {
            g.label = "Assigned resources".into()
        } else if sub == "own" {
            g.label = "Owned resources (system rule)".into()
        } else {
            tings.entry(ting_id.clone()).or_default().push(sub.clone());
        }
        groups.insert((ting_id, sub), g);
    }
    for (ting_id, ids) in tings {
        // Linked copies carry their reasons; never open the source here.
        if w.app.links.is_linked(&ting_id) {
            let mut stmt = w.db.prepare_cached(
                "SELECT r.value->>'id',min(r.value->>'target') FROM feed f,json_each(f.reasons) r
                WHERE f.ting=?1 AND f.reasons IS NOT NULL
                  AND r.value->>'id' IN (SELECT value FROM json_each(?2)) GROUP BY 1",
            )?;
            let mut rows = stmt.query(params![ting_id, json!(ids).to_string()])?;
            while let Some(row) = rows.next()? {
                if let Some(g) = groups.get_mut(&(ting_id.clone(), row.get(0)?))
                    && let Some(target) = row.get::<_, Option<String>>(1)?
                {
                    g.label = escape(&target);
                    g.target = target;
                }
            }
            continue;
        }
        const SELECTORS: &str = "SELECT id,target FROM subscriptions
            WHERE actor=? AND id IN (SELECT value FROM json_each(?))";
        w.app.workers.run(&ting_id, |db| {
            let mut stmt = db.prepare_cached(SELECTORS)?;
            let mut rows = stmt.query(params![w.actor, json!(ids).to_string()])?;
            while let Some(row) = rows.next()? {
                let g = groups
                    .get_mut(&(ting_id.clone(), row.get(0)?))
                    .ok_or_else(unavailable)?;
                g.target = row.get(1)?;
                g.label = escape(&g.target);
            }
            Ok(())
        })?;
    }
    Ok((total, groups))
}

fn paths(w: &Window, groups: &mut BTreeMap<Key, Group>) -> Result<Vec<(Key, String)>> {
    if groups.is_empty() {
        return Ok(vec![]);
    }
    // Use saved references even after a move, deletion or leave. For a move
    // only show paths matched by the selector. Never expose a later live path.
    let targets: BTreeMap<_, _> = groups
        .iter()
        .map(|((ting_id, id), g)| (format!("{ting_id}_{id}"), &g.target))
        .collect();
    let mut stmt = w.db.prepare_cached(
        "
      WITH refs AS (
        SELECT f.ting,CASE WHEN s.value GLOB 'wf-*' THEN 'system' ELSE s.value END sub,
          f.ordinal, f.envelope->>'type' kind,r.value->>'id' rid,
          substr(r.value->>'reference',length(f.ting)+2) path,r.key position
        FROM feed f,json_each(f.subscription_ids) s,json_each(f.envelope,'$.resources') r
        WHERE f.ordinal>?1 AND f.ordinal<=?2
          AND (f.envelope->>'type' GLOB 'resource.*' OR ?4)
      ), selected AS (
        SELECT *,json_extract(?3,'$.'||ting||'_'||sub) target FROM refs
      ), latest AS (
        SELECT ting,sub,path,max(ordinal) ord,position,kind GLOB 'resource.*' file
        FROM selected WHERE target IS NOT NULL AND (target=rid OR sub='system' OR ting_match(target,path))
        GROUP BY ting,sub,path,kind GLOB 'resource.*'
      ), ranked AS (
        SELECT *,count(*) OVER win n,row_number() OVER (PARTITION BY ting,sub,file ORDER BY ord DESC,position,path) rank
        FROM latest WINDOW win AS (PARTITION BY ting,sub,file)
      )
      SELECT ting,sub,path,n,file FROM ranked WHERE rank<=10 ORDER BY ord DESC,ting,sub,position,path")?;
    let mut rows = stmt.query(params![
        w.after,
        w.through,
        json!(targets).to_string(),
        targets.values().any(|t| t.starts_with("res-"))
    ])?;
    let mut files = vec![];
    while let Some(row) = rows.next()? {
        let key = (row.get(0)?, row.get(1)?);
        let g = groups.get_mut(&key).ok_or_else(unavailable)?;
        let path = escape(&row.get::<_, String>(2)?);
        if g.target.starts_with("res-") && g.label == g.target {
            g.label += &format!(" → {path}");
        }
        if row.get::<_, bool>(4)? {
            g.files = row.get(3)?;
            files.push((key, format!("\n    {path}")));
        }
    }
    Ok(files)
}

fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or_default()
}
// `names` is None for a copy from another installation: the home registry may
// hold a different IAM under the same ID, so only IDs are shown for its recipients.
fn message(v: &Value, me: &str, names: Option<&BTreeMap<String, String>>) -> String {
    let from = actor(field(v, "sender"), v["sender_name"].as_str());
    let ting_id = field(v, "ting");
    let dest = v["resources"]
        .as_array()
        .map(|rs| {
            rs.iter()
                .map(|r| escape(field(r, "reference")))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_else(|| format!("{ting_id} DM"));
    let ordinal = &v["ordinal"];
    let mut s = format!(
        "\n    #{ordinal}  {from} → {dest} · {}",
        field(v, "reference")
    );
    for id in v["to"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| *id != me)
    {
        write!(
            s,
            " · also {}",
            actor(id, names.and_then(|n| n.get(id)).map(String::as_str))
        )
        .unwrap();
    }
    if let Some(parent) = v["reply_to"].as_str() {
        write!(s, " · reply to {parent}").unwrap();
        let root = format!("{ting_id}.{}", field(v, "thread_id"));
        if parent != root {
            write!(s, " · thread {root}").unwrap();
        }
    }
    if v["command"].is_object() {
        write!(s, " · command arguments · ting feed show {ordinal}").unwrap();
    } else if v["result"].is_object() {
        write!(s, " · command result · ting feed show {ordinal}").unwrap();
    }
    if v["has_body"] == true {
        write!(s, " · body available · ting feed show {ordinal}").unwrap();
    }
    write!(s, "\n      {}", escape(&v["tldr"].to_string())).unwrap();
    s
}

fn select(w: &Window, n: &mut Notice, direct: bool) -> Result<()> {
    let mut stmt = w.db.prepare_cached(
        "
        SELECT ordinal,envelope,routed_ms,subscription_ids FROM feed
        WHERE ordinal>?1 AND ordinal<=?2 AND envelope->>'type'='message'
        AND EXISTS(SELECT 1 FROM json_each(envelope,'$.to') WHERE value=?3)=?4
        ORDER BY ordinal DESC",
    )?;
    let mut rows = stmt.query(params![w.after, w.through, w.actor, direct])?;
    loop {
        let mut batch = vec![];
        let mut matches = vec![];
        let mut size = 0;
        while size < EXPANDED {
            let Some(row) = rows.next()? else { break };
            size += row.get_ref(1)?.as_str().map_err(|_| unavailable())?.len();
            let v = delivery(row)?;
            let ids: Vec<String> =
                serde_json::from_str(&row.get::<_, String>(3)?).map_err(|_| unavailable())?;
            let keys: BTreeSet<_> = ids
                .into_iter()
                .map(|id| {
                    (
                        field(&v, "ting").to_owned(),
                        if id.starts_with("wf-") {
                            "system".into()
                        } else {
                            id
                        },
                    )
                })
                .collect();
            matches.push(keys);
            batch.push(v);
        }
        if batch.is_empty() {
            break;
        }
        messages::recipients(w.req, w.actor, &mut batch);
        // Resolve names in the home registry for local rows only.
        let names = messages::names(
            &*w.app.db()?,
            batch
                .iter()
                .filter(|r| !w.app.links.is_linked(field(r, "ting")))
                .flat_map(|r| r["to"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .filter(|s| *s != w.actor),
        )?;
        n.slugs.extend(slugs::current(
            &*w.app.db()?,
            batch.iter().map(|v| field(v, "ting")),
        )?);
        for (v, keys) in batch.iter_mut().zip(matches) {
            ting_skills::ting_references(v, &mut |id| n.slugs.get(id).cloned());
            let line = message(
                v,
                w.actor,
                (!w.app.links.is_linked(field(v, "ting"))).then_some(&names),
            );
            let mut selected = None;
            if direct {
                n.direct.push(line);
            } else if let Some(key) = keys.iter().find(|key| n.groups.contains_key(*key)) {
                n.groups.get_mut(key).unwrap().shown.push(line);
                selected = Some(key);
            } else {
                continue;
            }
            let limit = if direct { EXPANDED } else { NORMAL };
            for key in &keys {
                if Some(key) != selected
                    && let Some(g) = n.groups.get_mut(key)
                {
                    g.other += 1;
                }
            }
            if n.text(direct).len() > limit {
                for key in &keys {
                    if Some(key) != selected
                        && let Some(g) = n.groups.get_mut(key)
                    {
                        g.other -= 1;
                    }
                }
                if let Some(key) = selected {
                    n.groups.get_mut(key).unwrap().shown.pop();
                } else {
                    n.direct.pop();
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

pub(super) fn render(w: &Window, first: bool, new: &[String]) -> Result<String> {
    let mut header = tasks::orientation(w, first, new, NORMAL - 512)?;
    if w.after == w.through {
        if first {
            header.push_str("\nFeed caught up")
        }
        return Ok(header);
    }
    let (count, total_direct): (usize, usize) = w.db.query_row(
        "
        SELECT count(*),count(*) FILTER(WHERE envelope->>'type'='message' AND
        EXISTS(SELECT 1 FROM json_each(envelope,'$.to') WHERE value=?3))
        FROM feed WHERE ordinal>?1 AND ordinal<=?2",
        params![w.after, w.through, w.actor],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let label = if first { "Catch-up" } else { "Ting" };
    header = format!(
        "{}{}{} · {} → {} · {count} event{}",
        header.trim(),
        if header.is_empty() { "" } else { "\n\n" },
        label,
        w.after,
        w.through,
        plural(count)
    );
    let (total_groups, mut groups) = groups(w)?;
    let files = paths(w, &mut groups)?;
    let mut n = Notice {
        slugs: slugs::current(&*w.app.db()?, groups.keys().map(|(id, _)| id.as_str()))?,
        header,
        total_direct,
        total_groups,
        groups,
        lookup: format!(
            "--after {} --before {} --limit 50",
            w.after,
            w.through as u64 + 1
        ),
        ..Default::default()
    };
    // Keep overlap accounting even when a direct burst consumes all ting
    // for headings. Include only the minimum overflow footer during selection.
    if total_direct > 0 {
        select(w, &mut n, true)?;
    }
    let groups = std::mem::take(&mut n.groups);
    for (key, g) in groups {
        n.groups.insert(key.clone(), g);
        if n.text(false).len() > NORMAL {
            n.groups.remove(&key);
        }
    }
    if !n.groups.is_empty() {
        select(w, &mut n, false)?;
        for (key, line) in files {
            if let Some(g) = n.groups.get_mut(&key) {
                g.paths.push(line);
                if n.text(false).len() > NORMAL {
                    n.groups.get_mut(&key).unwrap().paths.pop();
                }
            }
        }
    }
    Ok(n.text(false))
}
