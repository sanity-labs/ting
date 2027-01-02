use super::*;
use ting_skills::automation::Automation::*;

fn describe_review(db: &Connection, v: &mut Value) -> Result<()> {
    if v["enabled"].is_boolean()
        && let Some(name) = v["name"].as_str().map(str::to_owned)
    {
        match approval::collect(db, &name) {
            Ok(deps) => {
                v["review_id"] = json!(approval::review_id(db, &name, &deps)?);
                v["destinations"] = deps["roles"].clone();
                v["dependencies"] = deps;
            }
            Err(error) => v["review_error"] = json!(error.2),
        }
    }
    Ok(())
}

pub(crate) fn request(app: &App, req: &Call, ting: &str, actor: &str) -> Result {
    let op = serde_json::from_value(req.body.clone()).map_err(|e| invalid(format!("{e}")))?;
    let grant = access(&*app.db()?, req, ting, actor)?;
    policy::require(grant.actions.allows("resource.read"))?;
    if matches!(
        op,
        Status
            | List
            | Show { .. }
            | Subscriptions { .. }
            | Explain { .. }
            | Runs { .. }
            | Trace { .. }
            | Logs { .. }
    ) {
        // Arbitrary output can include identities, messages and file content.
        if matches!(
            op,
            Logs { .. } | Show { .. } | Trace { .. } | Runs { .. } | Explain { .. }
        ) {
            policy::require(grant.users == policy::Selector::All)?;
        }
        let db = app.workers.reader(ting)?;
        db.execute_batch("BEGIN")?;
        let mut v = inspect::read(&db, op)?;
        describe_review(&db, &mut v)?;
        if let Some(actor) = v["actor"].as_str()
            && !grant.users.allows(actor)
        {
            v["actor"] = Value::Null;
        }
        db.execute_batch("ROLLBACK")?;
        app.workers.recycle(ting.into(), db);
        access(&*app.db()?, req, ting, actor)?;
        return Ok(v);
    }
    policy::require(req.auth.parent.is_none())?;
    if let Test {
        name,
        event,
        at,
        handler,
        group,
        apply,
    } = &op
    {
        // Handler output can include identities, messages and file content.
        policy::require(grant.users == policy::Selector::All)?;
        let v = match (event, at, apply) {
            (Some(event), None, _) => worker::test(
                app,
                ting,
                name,
                event,
                handler.as_deref(),
                group.as_deref(),
                *apply,
            )?,
            (None, Some(at), false) if group.is_none() => {
                worker::test_at(app, req, ting, actor, name, at, handler.as_deref())?
            }
            _ => {
                return Err(invalid(
                    "Choose --event or --at. A simulated time cannot use --apply",
                ));
            }
        };
        access(&*app.db()?, req, ting, actor)?;
        return Ok(v);
    }
    let plan = if let Reconcile { name, group, .. } = &op {
        let db = app.workers.reader(ting)?;
        db.execute_batch("BEGIN")?;
        let plan = worker::plan(&db, name.as_deref(), group.as_deref())?;
        db.execute_batch("ROLLBACK")?;
        app.workers.recycle(ting.into(), db);
        Some(plan)
    } else {
        None
    };
    app.workers.run(ting, |db| {
        let tx = db.transaction()?;
        let before = head(&tx)?;
        let token = auth::user(&*app.db()?, req)?;
        let mut result = match op {
            Stop { because } => transition(&tx, actor, false, because, None)?,
            Start { because } => transition(&tx, actor, true, because, None)?,
            Enable {
                name,
                because,
                allow,
                revision,
                review,
            } => {
                if allow.iter().any(|x| {
                    !matches!(
                        x.as_str(),
                        "resource.write" | "message.send" | "resource.read"
                    )
                }) {
                    return Err(invalid("Expected resource.write or message.send"));
                }
                let mut actions = allow.into_iter().collect::<Set<_>>();
                actions.insert("resource.read".into());
                let membership: String = app.db()?.query_row(
                    "SELECT epoch FROM joined_tings WHERE agent_id=? AND ting_id=?",
                    params![actor, ting],
                    |r| r.get(0),
                )?;
                let approval=approval::collect(&tx,&name)?;
                if let Some(expected)=review && approval::review_id(&tx,&name,&approval)? != expected {
                    return Err(conflict("Definition or dependencies changed. Review the automation again."));
                }
                let iam = super::actor::bind(app, &tx, ting, &name, revision)?;
                let grants =
                    json!({"approval":approval,"iam":iam,"token":token,"actions":actions,"membership":membership});
                switch(&tx, actor, &name, Some(grants), because, revision)?
            }
            Disable { name, because } => switch(&tx, actor, &name, None, because, None)?,
            Replay { from, to, apply } => worker::replay(&tx, from, to, apply)?,
            Flush {name,group} => processors::flush(&tx,&name,&group)?,
            Reconcile { apply, .. } => worker::reconcile(&tx, actor, plan.unwrap(), apply)?,
            _ => unreachable!(),
        };
        describe_review(&tx, &mut result)?;
        let listeners = index_events(&tx, before)?;
        let reg = app.db()?;
        access(&reg, req, ting, actor)?;
        identity::live(&reg, actor)?;
        tx.commit()?;
        super::actor::project(&reg, db, ting)?;
        drop(reg);
        app.automations.arm(ting);
        publish(app, ting, listeners)?;
        Ok(result)
    })
}
pub(super) fn transition(
    db: &Connection,
    actor: &str,
    on: bool,
    because: Option<String>,
    incident: Option<Value>,
) -> Result {
    let (_, running) = engine(db)?;
    if running == on {
        return inspect::status(db);
    }
    let reason = because.unwrap_or_else(|| {
        if on {
            "Started by operator"
        } else {
            "Stopped by operator"
        }
        .into()
    });
    check_text(&reason, 1024, "Reason")?;
    let resource = Tree::lookup(db, DIR)?.map_or_else(|| "automation-engine".into(), |n| n.id);
    let seq = event(
        db,
        if on {
            "automation.started"
        } else {
            "automation.stopped"
        },
        actor,
        &resource,
        DIR,
        &reason,
    )?;
    db.execute(
        "INSERT INTO engine VALUES(?,?,?,?,?,?)",
        params![
            seq,
            on,
            actor,
            now(),
            reason,
            incident.map(|v| v.to_string())
        ],
    )?;
    if !on {
        db.execute("UPDATE runs SET status='skipped',ended=?,outcome='Engine stopped' WHERE status IN ('pending','waiting','ready','calling')",[now()])?;
        db.execute("UPDATE runs SET status='interrupted',ended=?,outcome='Engine stopped during async work' WHERE status IN ('running','skipped') AND id IN (SELECT run FROM continuations)",[now()])?;
        inspect::prune(db)?;
    }
    inspect::status(db)
}
pub(super) fn switch(
    db: &Connection,
    actor: &str,
    name: &str,
    grants: Option<Value>,
    because: Option<String>,
    revision: Option<i64>,
) -> Result {
    let (prev, rid, rev, enabled): (i64, String, i64, bool) = db.query_row(
        "SELECT seq,resource,revision,enabled FROM definitions WHERE name=? AND end_seq IS NULL",
        [name],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    let on = grants.is_some();
    if revision.is_some_and(|r| r != rev) {
        return Err(conflict("Definition revision changed"));
    }
    if on {
        if let Some(reason) = db
            .query_row(
                "SELECT reason FROM invalid_definitions WHERE path=?",
                [child(DIR, &format!("{name}.py"))],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            return Err(invalid(reason));
        }
        if db
            .prepare_cached("SELECT 1 FROM handlers WHERE definition=? AND flag IS NOT NULL")?
            .exists([prev])?
            && !grants.as_ref().is_some_and(|v| {
                v["actions"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s == "resource.write"))
            })
        {
            return Err(invalid(
                "Processors require resource.write to set their flag",
            ));
        }
        Tree::live(db, &rid)?;
    } else if !enabled {
        return inspect::definition(db, name);
    }
    let reason = because.unwrap_or_else(|| {
        if on {
            "Revision authorized"
        } else {
            "Disabled by operator"
        }
        .into()
    });
    check_text(&reason, 1024, "Reason")?;
    let seq = event(
        db,
        if on {
            "automation.enabled"
        } else {
            "automation.disabled"
        },
        actor,
        &rid,
        &child(DIR, &format!("{name}.py")),
        &reason,
    )?;
    db.execute(
        "UPDATE definitions SET end_seq=? WHERE seq=?",
        params![seq, prev],
    )?;
    db.execute("INSERT INTO definitions(seq,resource,revision,name,description,enabled,actor,at,reason,grants)
        SELECT ?,resource,revision,name,description,?,?,?,?,? FROM definitions WHERE seq=?",
        params![seq,on,actor,now(),reason,grants.unwrap_or(json!({})).to_string(),prev])?;
    db.execute("INSERT INTO hooks SELECT ?,handler,description,target,filters,because,exclude_self FROM hooks WHERE definition=?",params![seq,prev])?;
    db.execute("INSERT INTO handlers SELECT ?,handler,concurrency,target,flag,ordering,on_failure FROM handlers WHERE definition=?",params![seq,prev])?;
    db.execute("INSERT INTO policies SELECT ?,handler,group_by,source,batch_count,batch_bytes,max_wait,exclude_self FROM policies WHERE definition=?",params![seq,prev])?;
    if on {
        processors::seed(db, seq)?;
    }
    timers::switch(db, prev, seq, on, now())?;
    inspect::definition(db, name)
}

pub(crate) fn release(db: &Connection, actor: &str) -> Result<()> {
    for name in strings(
        db,
        "SELECT name FROM definitions WHERE end_seq IS NULL AND enabled AND actor=?",
        [actor],
    )? {
        switch(
            db,
            "system",
            &name,
            None,
            Some("Authorizing identity permanently closed".into()),
            None,
        )?;
    }
    Ok(())
}
