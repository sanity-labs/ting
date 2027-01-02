//! No shell interpolation of source, event fields or argument values.
use super::*;
use bashkit::MontyObject as Obj;
use commit::Effect;
use ting_skills::workflow::{StartOptions, Workflow};
use vfs::Fs;

pub(in crate::tree) fn object(v: &Value) -> Obj {
    match v {
        Value::Null => Obj::none(),
        Value::Bool(b) => Obj::bool(*b),
        Value::Number(n) => Obj::int(n.as_i64().unwrap_or_default()),
        Value::String(s) => Obj::string(s),
        Value::Array(a) => Obj::list(a.iter().map(object)),
        Value::Object(m) => Obj::named_tuple("Record", m.keys().cloned(), m.values().map(object)),
    }
}

pub(in crate::tree) fn binding(
    tree: &mut Tree,
    run: &str,
    func: &str,
    args: &[Obj],
) -> Result<Obj> {
    let string = |i: usize| {
        args.get(i)
            .and_then(|s| s.as_ref().as_str())
            .ok_or_else(|| invalid("Expected a string"))
    };
    let optional = |i: usize| {
        if args.get(i).is_some_and(|obj| obj.type_name() == "NoneType") {
            Ok(None)
        } else {
            string(i).map(Some)
        }
    };
    if tree.actions.len() >= ITEMS {
        return tree.fail("Too many actions");
    }
    match func {
        "_ting_actor" => reminders::actors(tree, Some(string(0)?)),
        "_ting_actors" => reminders::actors(tree, None),
        "_ting_workflow_update" => {
            reminders::update(tree, string(0)?, optional(1)?, optional(2)?, optional(3)?)
        }
        "_ting_workflows" => reminders::workflows(tree, string(0)?, optional(1)?, optional(2)?),
        "_ting_message" => {
            reminders::message(tree, string(0)?, string(1)?, string(2)?, optional(3)?)
        }
        "_ting_query" => queries::run(tree, string(0)?),
        "_ting_resource" => {
            let path = tree.resolve(string(0)?)?;
            let Some(n) = tree.get(&path)? else {
                return Ok(Obj::none());
            };
            let approved = n
                .content_rev
                .is_some_and(|r| n.meta["flags"]["approved"]["revision"] == r);
            let flags = n.meta["flags"]
                .as_object()
                .map(|f| {
                    f.keys()
                        .filter(|k| n.content_rev.is_some_and(|rev| f[*k]["revision"] == rev))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Ok(object(&json!({
                "path": path,
                "id": n.id,
                "owner": n.meta["owner"],
                "revision": n.rev,
                "content_revision": n.content_rev,
                "created_ms": n.created,
                "updated_ms": n.updated,
                "flags": flags,
                "superseded_flags": n.meta["flags"].as_object().map(|f| f.keys().filter(|k|!flags.contains(k)).collect::<Vec<_>>()).unwrap_or_default(),
                "approved": approved,
                "archived": n.meta["archived"]==true,
                "fields": n.meta["fields"]
            })))
        }
        "_ting_workflow" => reminders::workflow(tree, string(0)?),
        "_ting_reply" => {
            let body = string(2)?;
            let v = tree.post(
                vec![],
                string(1)?.into(),
                (!body.is_empty()).then(|| body.into()),
                Some(string(0)?.into()),
            )?;
            Ok(Obj::string(v["id"].as_str().unwrap()))
        }
        "_ting_send" => {
            let body = string(2)?;
            let v = tree.post(
                vec![string(0)?.into()],
                string(1)?.into(),
                (!body.is_empty()).then(|| body.into()),
                None,
            )?;
            Ok(Obj::string(v["id"].as_str().unwrap()))
        }
        "_ting_task" => {
            let project = string(0)?;
            let key = string(1)?;
            check_text(key, 128, "Stage key")?;
            if let Some(wf) = tree.actions.iter().find_map(|a| match a {
                Effect::Stage {
                    project: p,
                    key: k,
                    workflow,
                } if p == project && k == key => Some(workflow),
                _ => None,
            }) {
                return Ok(Obj::string(wf));
            }
            if let Some(wf) = tree
                .db
                .query_row(
                    "SELECT workflow FROM stages WHERE project=? AND stage=?",
                    params![project, key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(Obj::string(wf));
            }
            let v = tree.workflow(Workflow::Start {
                target: project.into(),
                options: StartOptions {
                    description: Some(string(2)?.into()),
                    ..Default::default()
                },
            })?;
            let wf = v["id"].as_str().unwrap();
            tree.actions.push(Effect::Stage {
                project: project.into(),
                key: key.into(),
                workflow: wf.into(),
            });
            Ok(Obj::string(wf))
        }
        "_ting_signal" => {
            policy::require(tree.send)?;
            let project = string(0)?;
            let key = string(1)?;
            check_text(key, 128, "Gate key")?;
            let ready = args
                .get(2)
                .and_then(|s| s.as_ref().as_bool())
                .ok_or_else(|| invalid("Expected boolean readiness"))?;
            let p = tree.resolve(project)?;
            let n = tree.node(&p)?;
            let gate = format!(
                "{}:{key}",
                tree.automation
                    .as_ref()
                    .map_or_else(|| tree.actor.clone(), |rid| format!("automation-{rid}"))
            );
            if tree
                .actions
                .iter()
                .any(|a| matches!(a,Effect::Gate{project:p,key:k,..} if p==project && k==&gate))
            {
                return Err(invalid("Evaluate a gate once per run"));
            }
            let old = tree
                .db
                .query_row(
                    "SELECT run,ready FROM gates WHERE project=? AND gate=?",
                    params![project, gate],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)),
                )
                .optional()?;
            if old.as_ref().is_some_and(|v| v.1) == ready {
                return Ok(Obj::bool(false));
            }
            if ready {
                let owner = n.meta["owner"].as_str().ok_or_else(missing)?;
                tree.post(vec![owner.into()], string(3)?.into(), None, None)?;
            }
            tree.actions.push(Effect::Gate {
                project: project.into(),
                key: gate,
                previous: old.map(|v| v.0),
                ready,
                run: run.into(),
            });
            Ok(Obj::bool(ready))
        }
        _ => Err(invalid("Unknown Ting binding")),
    }
}

fn input(t: &Tree, job: &Job) -> Result {
    let db = &t.db;
    let id: String = db.query_row("SELECT id FROM events WHERE seq=?", [job.source], |r| {
        r.get(0)
    })?;
    let mut event = messages::envelope(db, &t.ting, &id)?.value;
    event["actor"] = event["sender"].clone();
    event["seq"] = json!(job.source);
    event["body"] = json!(
        db.query_row(
            "SELECT body FROM event_bodies WHERE event_seq=?",
            [job.source],
            |r| r.get::<_, String>(0)
        )
        .optional()?
    );
    if event["type"] == "automation.schedule" {
        timers::enrich(db, job.source, &mut event)?;
    }
    let targets=db.prepare("SELECT resource,path FROM event_targets WHERE seq=?1 UNION ALL SELECT resource,path FROM reconcile_targets WHERE seq=?1")?
        .query_map([job.source],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let group: String = db
        .prepare_cached("SELECT group_by FROM policies WHERE definition=? AND handler=?")?
        .query_row(params![job.definition, job.handler], |r| r.get(0))?;
    let key = job.group.as_str();
    event["group"] = json!(key);
    let mut matches = vec![];
    let mut all = vec![];
    for (rid, path) in targets {
        let mut query=db.prepare_cached(
            "SELECT target,filters,because FROM hooks WHERE definition=? AND handler=?
                AND target!='me' AND ting_hook(target,?,?) AND (NOT exclude_self OR ?6!=?7) AND (?5='automation.reconcile' OR ting_accepts(filters,?5))"
        )?;
        let reasons = query
            .query_map(
                params![
                    job.definition,
                    job.handler,
                    rid,
                    path,
                    event["type"].as_str(),
                    event["actor"].as_str(),
                    t.actor
                ],
                |r| {
                    Ok(json!({
                        "target":r.get::<_,String>(0)?,
                        "events":filters(r.get(1)?),
                        "because":r.get::<_,String>(2)?
                    }))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        all.push(json!({"id":rid,"path":path}));
        if (group == "resource" && rid != key) || (group == "folder" && parent(&path) != key) {
            continue;
        }
        if !reasons.is_empty() {
            matches.push(json!({"id":rid,"path":path,"subscriptions":reasons}));
        }
    }
    if event["to"]
        .as_array()
        .is_some_and(|to| to.iter().any(|v| v == &t.actor))
    {
        let reasons=db.prepare_cached("SELECT filters,because FROM hooks WHERE definition=? AND handler=? AND target='me' AND ting_accepts(filters,?)")?
            .query_map(params![job.definition,job.handler,event["type"].as_str()],|r|Ok(json!({"target":"me","events":filters(r.get(0)?),"because":r.get::<_,String>(1)?})))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !reasons.is_empty() {
            matches.push(json!({"id":t.actor,"path":null,"subscriptions":reasons}));
        }
    }
    event["targets"] = json!(all);
    event["matches"] = json!(matches);
    if event.to_string().len() > 128 * 1024 {
        return Err(invalid("Automation input exceeds 128 KiB"));
    }
    Ok(event)
}
pub(super) fn execute(app: &App, ting: &str, job: &Job) -> Result<()> {
    let mut data = json!({});
    let mut base = 0;
    if job.test {
        data["trigger"] = json!("test");
    }
    if let Err(e) = handler(app, ting, job, false, &mut data, &mut base) {
        job.failure(app, ting, e, base, data)?;
    }
    Ok(())
}
// A dry run stops before the commit and reports what the handler staged.
pub(super) fn snapshot(app: &App, ting: &str, job: &Job) -> Result<Tree> {
    job.authorize(&*app.db()?, ting)?;
    let policy = policy::Policy {
        actions: serde_json::from_value(job.grants["actions"].clone())
            .map_err(|_| unavailable())?,
        users: policy::Selector::All,
        tings: policy::Selector::Ids(Set::from([ting.to_owned()])),
        ..Default::default()
    };
    let mut t = Tree::snapshot(app, ting, &job.iam(), false, policy)?;
    t.automation = Some(job.resource.clone());
    Ok(t)
}
pub(super) fn handler(
    app: &App,
    ting: &str,
    job: &Job,
    dry: bool,
    data: &mut Value,
    base: &mut i64,
) -> Result<()> {
    let mut t = snapshot(app, ting, job)?;
    *base = t.base;
    t.at = data["at_ms"].as_i64().unwrap_or(t.at);
    if !dry {
        job.check(&t.db)?;
    }
    let path = child(DIR, &format!("{}.py", job.name));
    let n = t.node(&path)?;
    let source = t.content(&n)?;
    let mut m = parse::parse(&path, text(&path, &source)?)?;
    let processor = m.processors.iter().any(|p| p.handler == job.handler);
    if !m.hooks.iter().any(|h| h.handler == job.handler)
        && !m.schedules.iter().any(|h| h.handler == job.handler)
        && !processor
    {
        return Err(invalid("Missing declared handler"));
    }
    if dry && data["at_ms"].is_i64() {
        if n.id != job.resource || data["revision"] != n.rev {
            return Err(conflict("Definition revision changed during preview"));
        }
    } else {
        data["input"] = if processor {
            processors::input(&t.db, &job.id)?.ok_or_else(unavailable)?
        } else {
            input(&t, job)?
        };
    }
    if dry
        && !data["at_ms"].is_i64()
        && data["input"]["matches"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        data["warnings"] = json!([format!(
            "{}.{} has no subscription matching this event, so a real run would not fire",
            job.name, job.handler
        )]);
    }
    m.source
        .push_str(&format!("\n{}(_ting_event())\n", job.handler));
    t.put("/tmp/handler.py", m.source.as_bytes())?;
    let resume = if dry {
        None
    } else {
        calls::resume(&t.db, job)?
    };
    let clock = t.at;
    let fs = Fs(Arc::new(Mutex::new(t)));

    let (result, pending) = monty::handler(&fs, &job.id, object(&data["input"]), clock, resume)?;

    let mut t = fs.0.lock().map_err(|_| unavailable())?;
    data["reads"] = json!(t.observed);
    data["attempted"] = json!({
        "paths": t.staged.keys().filter(|p|!virtual_path(p)).collect::<Vec<_>>(),
        "actions": t.actions.len()
    });
    data["stdout"] = json!(result.stdout.to_string());
    data["stderr"] = json!(result.stderr.to_string());
    if result.stdout_truncated || result.stderr_truncated {
        return Err(invalid("Output limit exceeded"));
    }
    if result.exit_code != 0 {
        return Err(invalid("Monty execution failed"));
    }
    if let Some(pending) = pending {
        if !dry {
            calls::suspend(&mut t, job, pending)?;
        } else {
            data["operation"] = pending.operation;
            data["checkpoint_bytes"] = json!(pending.checkpoint.len());
        }
    } else if !dry && processor {
        processors::acknowledge(&mut t, &job.id)?;
    }
    if dry {
        let mut effects = vec![];
        for (p, n) in &t.staged {
            if !virtual_path(p) {
                effects.push(json!({"kind":"write","path":p,"deleted":n.is_none()}));
            }
        }
        let actions: Vec<Value> = t.actions.iter().map(|a| describe(&t.db, a)).collect();
        effects.extend(actions);
        data["effects"] = json!(effects);
        return Ok(());
    }
    t.commit(commit::Origin::Automation(job), data.clone())?;
    Ok(())
}
// What a staged action would do, without committing it.
fn describe(db: &Connection, action: &Effect) -> Value {
    let path = |rid: &String| Tree::live(db, rid).unwrap_or_else(|_| rid.clone());
    match action {
        Effect::Send {
            direct,
            resources,
            tldr,
            body,
            ..
        } => {
            json!({"kind":"send","to":direct.iter().cloned().chain(resources.iter().map(path)).collect::<Vec<_>>(),"tldr":tldr,"body":body})
        }
        Effect::MessageFlag {
            resource,
            message,
            name,
            clear,
            ..
        } => {
            json!({"kind":"message_flag","resource":resource,"seq":message,"name":name,"clear":clear})
        }
        Effect::Workflow(_) => json!({"kind":"workflow"}),
        Effect::Subscription(r, on) => {
            json!({"kind":if *on {"subscribe"} else {"unsubscribe"},"target":r.target})
        }
        Effect::Restore(rid) => json!({"kind":"restore","target":path(rid)}),
        Effect::Stage { key, .. } => json!({"kind":"stage","key":key}),
        Effect::Gate { key, ready, .. } => json!({"kind":"signal","key":key,"ready":ready}),
    }
}
