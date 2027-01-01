use super::*;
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
    let mut rows=app.workers.run(ting_id,|db|{
        let mut stmt=db.prepare_cached(TASKS)?;
        Ok(stmt.query_map(params![history,a,full,limit],|r|{
            let next:Option<String>=r.get(4)?;
            Ok(json!({"id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"path":r.get::<_,String>(2)?,
                "description":r.get::<_,Option<String>>(3)?,
                "successor":next.filter(|id|req.auth.policy.users.allows(id)),
                "total":r.get::<_,usize>(5)?}))
        })?.collect::<rusqlite::Result<Vec<_>>>()?)
    })?;
    let reg = app.db()?;
    policy::require(
        reg.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?)",
        )?
        .query_row(params![a, ting_id], |r| r.get(0))?,
    )?;
    let names = messages::names(&reg, rows.iter().filter_map(|r| r["successor"].as_str()))?;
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

pub(crate) fn status(app: &App, req: &Call, a: &str, v: &mut Value) -> Result<()> {
    for ting in v["joined"].as_array_mut().ok_or_else(unavailable)? {
        let ting_id = ting["id"].as_str().ok_or_else(unavailable)?;
        ting["tasks"] = json!(tasks(app, req, a, ting_id, "[]", true, false).ok());
    }
    let db = app.db()?;
    auth::user(&db, req)?;
    let ids: Vec<String> = v["joined"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["id"].as_str().map(str::to_owned))
        .collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let counts = services::discovery::counts_for_tings(app, &db, req, &id_refs);
    drop(db);
    if !counts.is_empty()
        && let Some(joined) = v["joined"].as_array_mut()
    {
        for ting in joined {
            if let Some(id) = ting["id"].as_str()
                && let Some(&(count, svcs)) = counts.get(id)
                && count > 0
                && svcs > 0
            {
                ting["commands"] = json!({"count": count, "services": svcs});
            }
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
    let (v, cmd_counts) = {
        let reg = w.app.db()?;
        let v = sessions::snapshot(&reg, w.actor, w.req.access(&reg, Some(w.actor))?.as_ref())?;
        let ids: Vec<String> = v["joined"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["id"].as_str())
            .filter(|id| w.joined.contains_key(*id))
            .map(str::to_owned)
            .collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let counts = services::discovery::counts_for_tings(w.app, &reg, w.req, &id_refs);
        (v, counts)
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
        if full
            && let Some(&(count, svcs)) = cmd_counts.get(ting_id)
            && count > 0
            && svcs > 0
        {
            let slug = ting["slug"].as_str().unwrap_or(ting_id);
            section.push_str(&format!(
                "\nCommands  {count} from {svcs} service{} · ting commands --in {slug}",
                if svcs == 1 { "" } else { "s" }
            ));
        }
        let available = budget.saturating_sub(out.len() + section.len() + 90);
        if available < 180 {
            omitted += 1;
            continue;
        }
        match tasks(w.app, w.req, w.actor, ting_id, &history, full, true) {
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
