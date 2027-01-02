use super::*;
use std::collections::BTreeSet;
use ting_skills::{actor, escape};

// Intersect the last personal event for each workflow with its version
// at that event. Later changes by a successor must not rewrite a handoff.
fn tasks(
    app: &App,
    req: &Call,
    a: &str,
    ting_id: &str,
    history: &str,
    full: bool,
    bounded: bool,
) -> Result<Vec<Value>> {
    policy::require(req.auth.policy.actions.allows("resource.read"))?;
    // Live task state of a linked ting needs its origin: unavailable, not empty.
    if app.links.is_linked(ting_id) {
        return Err(unavailable());
    }
    let rows = rows(
        app,
        ting_id,
        a,
        &req.auth.policy.users,
        history,
        full,
        bounded,
    )?;
    let reg = app.db()?;
    policy::require(
        reg.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?)",
        )?
        .query_row(params![a, ting_id], |r| r.get(0))?,
    )?;
    finish(&reg, rows, bounded, true)
}

/// Assigned work of a linked ting from the copies already imported into the
/// actor's feed. Nothing here touches the network or the origin: a copy is
/// routed only while the actor is responsible, plus the change that ends it,
/// so the newest copy of a workflow says whether it is still the actor's. The
/// rules match `rows`: the same touched set, ranking and per-state totals.
fn linked_tasks(
    w: &Window,
    ting_id: &str,
    history: &str,
    full: bool,
    bounded: bool,
) -> Result<Vec<Value>> {
    policy::require(w.req.auth.policy.actions.allows("resource.read"))?;
    const COPIES: &str = "
        WITH copies AS MATERIALIZED (
          SELECT source_seq AS seq,envelope->>'$.workflow.id' AS id,envelope->>'$.workflow.state' AS state,
            envelope->>'$.workflow.assignee' AS assignee,envelope->>'$.workflow.description' AS description,
            coalesce(substr(envelope->>'$.resources[0].reference',length(ting)+2),'') AS path,
            envelope->>'$.workflow.state' IN ('completed','cancelled') AS terminal
          FROM feed WHERE ting=?5 AND envelope->>'type' GLOB 'workflow.*'
            AND EXISTS(SELECT 1 FROM json_each(subscription_ids) WHERE value=envelope->>'$.workflow.id')
        ), latest AS (
          SELECT * FROM (SELECT *,row_number() OVER (PARTITION BY id ORDER BY seq DESC) AS n FROM copies) WHERE n=1
        ), touched AS (
          SELECT c.* FROM json_each(?1) j JOIN copies c ON c.seq=j.value
        ), work AS (
          SELECT id,state,path,description,NULL AS successor,seq FROM latest
          WHERE assignee=?2 AND NOT terminal AND (?3 OR id IN (SELECT id FROM touched))
          UNION ALL
          SELECT t.id,CASE WHEN t.terminal THEN t.state ELSE 'reassigned' END,
                 t.path,NULL,CASE WHEN NOT t.terminal THEN t.assignee END,t.seq
          FROM touched t WHERE (t.terminal OR t.assignee IS NOT ?2)
            AND NOT EXISTS(SELECT 1 FROM latest l WHERE l.id=t.id AND l.assignee=?2 AND NOT l.terminal)
        ), ranked AS (
          SELECT *,row_number() OVER (PARTITION BY state ORDER BY seq DESC) AS rank,
            count(*) OVER (PARTITION BY state) AS total FROM work
        )
        SELECT id,state,path,description,successor,total FROM ranked WHERE rank<=?4
        ORDER BY CASE state WHEN 'in-progress' THEN 0 WHEN 'pending' THEN 1 ELSE 2 END,seq DESC";
    let limit = if bounded { 256 } else { i64::MAX };
    let users = &w.req.auth.policy.users;
    let mut stmt = w.db.prepare_cached(COPIES)?;
    let rows = stmt
        .query_map(params![history, w.actor, full, limit, ting_id], |r| {
            let next: Option<String> = r.get(4)?;
            Ok(json!({"id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"path":r.get::<_,String>(2)?,
                "description":r.get::<_,Option<String>>(3)?,
                "successor":next.filter(|id|users.allows(id)),
                "total":r.get::<_,usize>(5)?}))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let reg = w.app.db()?;
    policy::require(
        reg.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?)",
        )?
        .query_row(params![w.actor, ting_id], |r| r.get(0))?,
    )?;
    finish(&reg, rows, bounded, false)
}

/// Origin half for a visiting member: the same rows for the admitted actor
/// and forwarded user selector, rechecked before they leave.
pub(crate) fn origin_tasks(
    app: &App,
    call: &service::TingCall,
    history: &str,
    full: bool,
    bounded: bool,
) -> Result<Vec<Value>> {
    policy::require(call.policy.actions.allows("resource.read"))?;
    let seqs: Vec<i64> = serde_json::from_str(history).map_err(|_| invalid("Invalid history"))?;
    policy::require(seqs.len() <= 4096)?;
    call.check(&*app.db()?)?;
    let rows = rows(
        app,
        &call.ting,
        &call.actor,
        &call.policy.users,
        history,
        full,
        bounded,
    )?;
    let reg = app.db()?;
    call.check(&reg)?;
    finish(&reg, rows, bounded, true)
}

fn rows(
    app: &App,
    ting_id: &str,
    a: &str,
    users: &policy::Selector,
    history: &str,
    full: bool,
    bounded: bool,
) -> Result<Vec<Value>> {
    const TASKS: &str = "
        WITH touched AS (
          SELECT w.* FROM json_each(?1) j JOIN workflow_versions w ON w.seq=j.value
        ), work AS (
          SELECT w.id,w.state,r.path,w.description,NULL AS successor,w.seq
          FROM workflow_versions w JOIN resources r ON r.id=w.resource
          WHERE w.assignee=?2 AND w.next_seq IS NULL AND NOT w.terminal
            AND (?3 OR w.id IN (SELECT id FROM touched))
          UNION ALL
          SELECT t.id,CASE WHEN t.terminal THEN t.state ELSE 'reassigned' END,
                 e.path,NULL,CASE WHEN NOT t.terminal THEN t.assignee END,t.seq
          FROM touched t JOIN event_targets e ON e.seq=t.seq
          WHERE (t.terminal OR t.assignee IS NOT ?2)
            AND NOT EXISTS(SELECT 1 FROM workflow_versions w WHERE w.id=t.id
              AND w.next_seq IS NULL AND NOT w.terminal AND w.assignee=?2)
        ), ranked AS (
          SELECT *,row_number() OVER (PARTITION BY state ORDER BY seq DESC) AS rank,
            count(*) OVER (PARTITION BY state) AS total FROM work
        )
        SELECT id,state,path,description,successor,total FROM ranked WHERE rank<=?4
        ORDER BY CASE state WHEN 'in-progress' THEN 0 WHEN 'pending' THEN 1 ELSE 2 END,seq DESC";
    let limit = if bounded { 256 } else { i64::MAX };
    app.workers.run(ting_id,|db|{
        let mut stmt=db.prepare_cached(TASKS)?;
        Ok(stmt.query_map(params![history,a,full,limit],|r|{
            let next:Option<String>=r.get(4)?;
            Ok(json!({"id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"path":r.get::<_,String>(2)?,
                "description":r.get::<_,Option<String>>(3)?,
                "successor":next.filter(|id|users.allows(id)),
                "total":r.get::<_,usize>(5)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?)
    })
}

// `local` is false for imported copies: the home registry does not name an
// origin's actors, so a successor shows as its ID.
fn finish(
    reg: &Connection,
    mut rows: Vec<Value>,
    bounded: bool,
    local: bool,
) -> Result<Vec<Value>> {
    let names = if local {
        messages::names(reg, rows.iter().filter_map(|r| r["successor"].as_str()))?
    } else {
        Default::default()
    };
    for row in &mut rows {
        if !bounded {
            row.as_object_mut().unwrap().remove("total");
            row.as_object_mut().unwrap().remove("successor");
        } else if let Some(next) = row["successor"].as_str() {
            row["successor_name"] = json!(names.get(next));
        }
    }
    Ok(rows)
}

/// Join epochs of the tings in this snapshot, read under one registry guard.
fn epochs(reg: &Connection, a: &str, ids: &BTreeSet<String>) -> Result<BTreeMap<String, String>> {
    let mut q = reg.prepare_cached("SELECT ting_id,epoch FROM joined_tings WHERE agent_id=?")?;
    let all = q.query_map([a], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in all {
        let (id, epoch) = row?;
        if ids.contains(&id) {
            out.insert(id, epoch);
        }
    }
    Ok(out)
}

pub(crate) fn status(app: &App, req: &Call, a: &str, v: &mut Value) -> Result<()> {
    // Only a snapshot with a linked ting waits on another installation.
    let joined = v["joined"].as_array_mut().ok_or_else(unavailable)?;
    let before = if app.links.any()
        && joined
            .iter()
            .any(|t| t["id"].as_str().is_some_and(|id| app.links.is_linked(id)))
    {
        let ids: BTreeSet<String> = joined
            .iter()
            .filter_map(|t| t["id"].as_str().map(str::to_owned))
            .collect();
        Some((epochs(&*app.db()?, a, &ids)?, ids))
    } else {
        None
    };
    for ting in joined {
        let ting_id = ting["id"].as_str().ok_or_else(unavailable)?;
        // A linked ting's live task state comes from its origin, bounded by
        // the transport. Unreachable is null, never an empty list.
        ting["tasks"] = if app.links.is_linked(ting_id) {
            let op = json!({"kind":"brief","tasks":{"history":"[]","full":true,"bounded":false}});
            federation::call(app, req, ting_id, op)
                .ok()
                .filter(Value::is_array)
                .unwrap_or(Value::Null)
        } else {
            json!(tasks(app, req, a, ting_id, "[]", true, false).ok())
        };
    }
    let reg = app.db()?;
    auth::user(&reg, req)?;
    if let Some((before, ids)) = before {
        // Each call was checked alone. A slow origin can outlive the token, the
        // IAM, its lease or a join, so check the whole snapshot again before
        // any origin's answer leaves.
        let (actor, _) = sessions::resolve(&reg, req, false)?;
        policy::require(actor == a)?;
        identity::live(&reg, a)?;
        req.access(&reg, Some(a))?;
        if before.len() != ids.len() || epochs(&reg, a, &ids)? != before {
            return Err(conflict("Membership changed during request"));
        }
    }
    Ok(())
}

fn list(rows: &[Value], available: usize, full: bool) -> String {
    if rows.is_empty() {
        return if full {
            "\nNo tasks assigned".into()
        } else {
            String::new()
        };
    }
    let mut out = String::from("\nTasks");
    let mut counts = BTreeMap::new();
    for row in rows {
        counts.insert(
            row["state"].as_str().unwrap(),
            row["total"].as_u64().unwrap(),
        );
    }
    if full && !counts.contains_key("pending") && !counts.contains_key("in-progress") {
        out.push_str(" · No active tasks");
    }
    for row in rows {
        let state = row["state"].as_str().unwrap();
        let mut line = ting_skills::task_line(row);
        if let Some(id) = row["successor"].as_str() {
            line.push_str(&format!(" → {}", actor(id, row["successor_name"].as_str())));
        }
        if out.len() + line.len() + 160 <= available {
            out.push_str(&line);
            *counts.get_mut(state).unwrap() -= 1;
        }
    }
    let mut more = false;
    for (state, n) in counts {
        if n > 0 {
            out.push_str(&format!("\n  +{n} {state}"));
            more = true;
        }
    }
    if more {
        out.push_str("\nCurrent work  ting status");
    }
    out
}

pub(super) fn orientation(
    w: &Window,
    first: bool,
    new: &[String],
    budget: usize,
) -> Result<String> {
    let v = {
        let reg = w.app.db()?;
        sessions::snapshot(&reg, w.actor, w.req.access(&reg, Some(w.actor))?.as_ref())?
    };
    let mut out = String::new();
    if first {
        let profile = actor(w.actor, v["name"].as_str());
        out = format!("Ting connected · {profile}");
        if let Some(desc) = v["description"].as_str().filter(|s| !s.is_empty()) {
            let desc = escape(&json!(desc).to_string());
            if desc.len() < 1024 {
                out.push_str(&format!(" · {desc}"))
            }
        }
        if w.joined.is_empty() {
            out.push_str("\nNo tings joined · ting list");
        }
    } else if !new.is_empty() {
        out.push_str("Ting joined");
    }
    let mut omitted = 0;
    for ting in v["joined"].as_array().ok_or_else(unavailable)? {
        let ting_id = ting["id"].as_str().ok_or_else(unavailable)?;
        if !w.joined.contains_key(ting_id) {
            continue;
        }
        let full = first || new.iter().any(|id| id == ting_id);
        const HISTORY:&str="SELECT json_group_array(seq) FROM (
          SELECT max(source_seq) seq FROM feed WHERE ting=?1 AND ordinal>?2 AND ordinal<=?3
            AND envelope->>'type' GLOB 'workflow.*'
            AND EXISTS(SELECT 1 FROM json_each(subscription_ids) WHERE value=json_extract(envelope,'$.workflow.id'))
          GROUP BY json_extract(envelope,'$.workflow.id'))";
        let history: String =
            w.db.prepare_cached(HISTORY)?
                .query_row(params![ting_id, w.after, w.through], |r| r.get(0))?;
        if !full && history == "[]" {
            continue;
        }
        let mut section = format!(
            "\n{}  {}",
            ting["slug"].as_str().unwrap_or(ting_id),
            escape(ting["title"].as_str().unwrap_or_default())
        );
        if full && ting["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
            section.push_str(&format!(
                "\nWelcome  {}",
                escape(&ting["welcome"].to_string())
            ));
        }
        let available = budget.saturating_sub(out.len() + section.len() + 90);
        if available < 180 {
            omitted += 1;
            continue;
        }
        let rows = if w.app.links.is_linked(ting_id) {
            linked_tasks(w, ting_id, &history, full, true)
        } else {
            tasks(w.app, w.req, w.actor, ting_id, &history, full, true)
        };
        match rows {
            Ok(rows) => section.push_str(&list(&rows, available, full)),
            Err(_) => section.push_str("\nTasks unavailable"),
        }
        if section.len() + out.len() + 90 <= budget {
            out.push_str(&section)
        } else {
            omitted += 1
        }
    }
    if omitted > 0 {
        out.push_str(&format!("\n+{omitted} tings · ting status"))
    }
    Ok(out)
}
