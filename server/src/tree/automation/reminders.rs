//! Local Monty operations for inspecting a board and sending a nudge.
//! Reuse the same workflow, audience and permission checks as the shell.
use super::*;
use bashkit::MontyObject as Obj;
use chrono::{Datelike, Timelike};
use commit::Effect;
use ting_skills::workflow::Workflow;

fn datetime(ms: i64) -> Result<Obj> {
    let at = cron::instant(ms)?;
    Ok(Obj::datetime(monty_types::MontyDateTime {
        year: at.year(),
        month: at.month() as u8,
        day: at.day() as u8,
        hour: at.hour() as u8,
        minute: at.minute() as u8,
        second: at.second() as u8,
        microsecond: at.timestamp_subsec_micros(),
        offset_seconds: Some(0),
        timezone_name: None,
    }))
}

pub(super) fn actor(tree: &Tree, id: &str) -> Result<Obj> {
    policy::require(tree.policy.actions.allows("resource.read"))?;
    let actor = if id == "me" { &tree.actor } else { id };
    if !tree.visible(actor) {
        return Ok(Obj::none());
    }
    let profile = tree.app.db()?.query_row(
        "SELECT display_name,description,kind,EXISTS(SELECT 1 FROM leases WHERE agent_id=?1 AND expires>?3)
        FROM agents a JOIN joined_tings j USING(agent_id)
        WHERE a.agent_id=?1 AND j.ting_id=?2 AND closed_ms IS NULL",
        params![actor,tree.ting,now()],|r|Ok(json!({
            "id":actor,"name":r.get::<_,String>(0)?,"description":r.get::<_,String>(1)?,
            "kind":r.get::<_,String>(2)?,"connected":r.get::<_,bool>(3)?
        }))).optional()?;
    Ok(profile
        .as_ref()
        .map(runtime::object)
        .unwrap_or_else(Obj::none))
}

fn staged_ids(tree: &Tree) -> Set<String> {
    tree.actions
        .iter()
        .filter_map(|a| match a {
            Effect::Workflow(w) => Some(w.id().to_owned()),
            _ => None,
        })
        .collect()
}

fn record(tree: &mut Tree, row: &Value, staged: &Set<String>) -> Result<Obj> {
    let resource = row["resource"].as_str().ok_or_else(unavailable)?;
    let id = row["id"].as_str().ok_or_else(unavailable)?;
    let (seq, ms) = if staged.contains(id) {
        (Obj::none(), tree.at)
    } else {
        let (seq, ms) = tree.workflow_reads.activity(&tree.db, resource, id)?;
        (Obj::int(seq), ms)
    };
    let fields = row.as_object().ok_or_else(unavailable)?;
    let names = fields
        .keys()
        .cloned()
        .chain(["active_seq".into(), "active_at".into()]);
    let values = fields
        .values()
        .map(runtime::object)
        .chain([seq, datetime(ms)?]);
    Ok(Obj::named_tuple("Work", names, values))
}

pub(super) fn workflow(tree: &mut Tree, reference: &str) -> Result<Obj> {
    policy::require(tree.policy.actions.allows("resource.read"))?;
    let lookup = (|| -> Result {
        if tree.local(reference)?.starts_with("wf-") {
            return tree.workflow(Workflow::Show {
                id: reference.to_owned(),
            });
        }
        let path = tree.resolve(reference)?;
        let resource = tree.node(&path)?.id;
        let work = tree.active_work(&resource)?.ok_or_else(missing)?;
        Ok(work.value(tree, &path))
    })();
    match lookup {
        Ok(row) => record(tree, &row, &staged_ids(tree)),
        Err(e) if e.0 == 404 => Ok(Obj::none()),
        Err(e) => Err(e),
    }
}

pub(super) fn workflows(
    tree: &mut Tree,
    glob: &str,
    state: Option<&str>,
    who: Option<&str>,
) -> Result<Obj> {
    policy::require(tree.policy.actions.allows("resource.read"))?;
    let list = tree.workflow(Workflow::List {
        glob: Some(glob.to_owned()),
        all: false,
        state: state.map(str::to_owned),
        assigned_to: who.map(str::to_owned),
        unassigned: false,
    })?;
    let rows = list["items"].as_array().ok_or_else(unavailable)?;
    let staged = staged_ids(tree);
    let records = rows
        .iter()
        .map(|row| record(tree, row, &staged))
        .collect::<Result<Vec<_>>>()?;
    Ok(Obj::list(records))
}

pub(super) fn message(
    tree: &mut Tree,
    to: &str,
    tldr: &str,
    body: &str,
    once: Option<&str>,
) -> Result<Obj> {
    policy::require(tree.send && !tree.readonly)?;
    if let Some(key) = once {
        check_text(key, 512, "Once key")?;
        if tree
            .actions
            .iter()
            .any(|a| matches!(a,Effect::Send{once:Some(sent),..} if sent==key))
            || tree
                .db
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM sent_once WHERE sender=? AND key=?)")?
                .query_row(params![tree.actor, key], |r| r.get::<_, bool>(0))?
        {
            return Ok(Obj::none());
        }
    }
    if valid(to, "iam-", 5) {
        tree.require_member(&*tree.app.db()?, to)?;
    }
    let sent = tree.post(
        vec![to.to_owned()],
        tldr.into(),
        (!body.is_empty()).then(|| body.into()),
        None,
    )?;
    let Some(Effect::Send { once: slot, .. }) = tree.actions.last_mut() else {
        return Err(unavailable());
    };
    *slot = once.map(str::to_owned);
    Ok(Obj::string(sent["id"].as_str().ok_or_else(unavailable)?))
}
