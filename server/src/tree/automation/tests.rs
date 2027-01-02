use super::*;
use crate::tree::tests::{A, TING_ID, commit, setup};

#[test]
fn reject_dynamic_monitors_and_rebinding() {
    for bad in [
        "@process('/docs/**',flag='done',concurrency='folder')\ndef h(i): pass",
        "@process('/docs/**',flag='done',batch=0)\ndef h(i): pass",
        "@process('/docs/**',flag='done',max_wait='2s')\ndef h(i): pass",
        "@process('/docs/**',flag='done',batch='64k')\ndef h(i): pass",
        "@process('/docs/**',flag='done',group_by='sender')\ndef h(i): pass",
        "@subscribe('/docs/**',events='resource',group_by='thread')\ndef h(i): pass",
        "@subscribe('/docs/**',group_by='resource')\n@subscribe('/docs/*')\ndef h(i): pass",
        "@process('/docs/**')\ndef h(i): pass",
        "@process('/docs/**', flag=dynamic)\ndef h(i): pass",
        "@process('/docs/**', flag='ok', order='random')\ndef h(i): pass",
        "@process('/docs/**', flag='ok', concurrency='many')\ndef h(i): pass",
        "@process('/.config/**', flag='ok')\ndef h(i): pass",
        "@process('/docs/**', flag='ok')\n@subscribe('/x')\ndef h(i): pass",
        "@subscribe('/x', concurrency='folder')\ndef h(e): pass",
        "@subscribe('/x', concurrency='one')\n@subscribe('/y', concurrency='any')\ndef h(e): pass",
        "@subscribe(path)\ndef h(e): pass",
        "@subscribe('/x', events=variable)\ndef h(e): pass",
        "@subscribe('/x', events=[])\ndef h(e): pass",
        "@subscribe('/x', because=str(7))\ndef h(e): pass",
        "@subscribe('/x', events='resource..created')\ndef h(e): pass",
        "if True:\n    @subscribe('/x')\n    def h(e): pass",
        "@subscribe('/x')\ndef h(e):\n    @subscribe('/y')\n    def nested(e): pass",
        "@subscribe('/x')\ndef h(e): pass\nh = 1",
        "@subscribe('/x')\ndef h(e): pass\ndef h(e): pass",
        "@subscribe('/x')\n@other\ndef h(e): pass",
        "@subscribe('/x')\ndef h(e=open('/x','w')): pass",
        "x = open('/effect', 'w')\n@subscribe('/x')\ndef h(e): pass",
        "@subscribe('/tmp/**')\ndef h(e): pass",
        "@subscribe('/x')\ndef h(e): pass\nfrom x import *",
    ] {
        let err = parse::parse("bad.py", bad).err().expect(bad);
        assert!(err.2.contains("bad.py:"), "{bad}: {}", err.2);
    }
}

#[test]
fn categories_are_dot_delimited() {
    for (filters, kind, expected) in [
        ("", "message", true),
        ("resource", "resource.moved", true),
        ("resource", "resources", false),
        (
            "message,workflow.completed",
            "workflow.completed.later",
            true,
        ),
        ("resource,workflow", "message", false),
        ("message", "message", true),
    ] {
        assert_eq!(subscriptions::accepts(filters, kind), expected);
    }
}

#[test]
fn rebuilding_monitors_preserves_positions() {
    let (_dir, app, req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(&child(DIR, "a.py"), b"@subscribe('/x')\ndef h(e): pass")
        .unwrap();
    commit(&mut t, &req).unwrap();
    app.workers
        .run(TING_ID, |db| {
            let old = inspect::definition(db, "a")?;
            let pos = inspect::status(db)?;
            db.execute("DELETE FROM hooks", [])?;
            rebuild(db)?;
            assert_eq!(inspect::definition(db, "a")?, old);
            assert_eq!(inspect::status(db)?, pos);
            Ok(())
        })
        .unwrap()
}

#[test]
fn upgrade_preserves_unfiltered_subscriptions() {
    let dir = tempfile::tempdir().unwrap();
    let pool = workers::Pool::new(dir.path().into(), Duration::from_secs(60));
    let db = Connection::open(pool.path(TING_ID).unwrap()).unwrap();
    db.execute_batch(include_str!("../../ting.sql")).unwrap();
    db.execute_batch(include_str!("../schema.sql")).unwrap();
    db.execute("INSERT INTO identity VALUES(?)", [TING_ID])
        .unwrap();
    db.execute_batch("INSERT INTO events(id,type,actor_id,created_ms) VALUES('evt-1','subscription.started','iam-abcde',0);
        INSERT INTO subscriptions VALUES('sub-1','iam-abcde','/note',0,NULL,1,NULL);COMMIT;").unwrap();
    drop(db);
    pool.run(TING_ID, |db| {
        let filter: String = db.query_row(
            "SELECT filters FROM subscriptions WHERE id='sub-1'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(filter, "");
        assert_eq!(inspect::status(db)?["cursor"], 1);
        Ok(())
    })
    .unwrap();
}

#[test]
fn cumulative_limits_stop_once_and_keep_grants() {
    for (limit, n) in [("fan-out", 128), ("execution rate", 600)] {
        let (_dir, app, req) = setup();
        let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        t.mkdir(DIR, true).unwrap();
        t.put(&child(DIR, "check.py"), b"@subscribe('/x')\ndef h(e): pass")
            .unwrap();
        commit(&mut t, &req).unwrap();
        let mut req = req;
        req.body = json!({"op":"enable","name":"check"});
        request(&app, &req, TING_ID, A).unwrap();
        app.workers.run(TING_ID,|db|{
            let root=event(db,"resource.created",A,"res-abcdefgh","/x","new")?;
            db.execute("WITH RECURSIVE many(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM many WHERE n<?1)
              INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,attempt)
              SELECT 'old-'||n,?2,d.seq,d.resource,d.revision,'previous'||n,0,?2,1,'succeeded',1 FROM many,definitions d WHERE d.enabled",params![n,root])?;
            if limit=="execution rate" {
                // Rate, unlike fan-out, spans independent source events.
                db.execute("INSERT INTO events(id,type,actor_id,created_ms) SELECT id,'resource.created','system',? FROM runs",[now()])?;
                db.execute("UPDATE runs SET root=(SELECT seq FROM events WHERE events.id=runs.id)",[])?;
                db.execute("INSERT INTO attempts SELECT id,? FROM runs",[now()])?;
            }
            Ok(())
        }).unwrap();
        for _ in 0..2 {
            worker::claim(&app, TING_ID).unwrap();
        }
        app.workers
            .run(TING_ID, |db| {
                let state = inspect::status(db)?;
                assert_eq!(state["state"], "stopped");
                assert_eq!(state["incident"]["limit"], limit);
                assert_eq!(state["enabled"], 1);
                assert_eq!(
                    strings(
                        db,
                        "SELECT id FROM events WHERE type='automation.stopped'",
                        []
                    )?
                    .len(),
                    1
                );
                Ok(())
            })
            .unwrap()
    }
}

#[test]
fn schedule_is_static_and_stacks_with_subscriptions() {
    for decorator in [
        "@schedule(expr)",
        "@schedule('* * * * *', tz=zone)",
        "@schedule('* * * * *', tz='no/such_zone')",
        "@schedule('* * * * *', missed='everything')",
        "@schedule('* * * * *')\n@schedule('0 * * * *')",
        "@schedule('* * * * *', because=compute())",
        "@schedule('0 0 31 2 *')",
    ] {
        let err = parse::parse("bad.py", &format!("{decorator}\ndef run(event): pass"))
            .err()
            .expect(decorator);
        assert!(err.2.contains("bad.py:"), "{err:?}");
    }
    let m = parse::parse(
        "ok.py",
        "@subscribe('/f')\n@schedule('0 8-16 * * 1-5')\ndef check(event): pass",
    )
    .unwrap();
    assert_eq!(m.hooks.len(), 1);
    assert_eq!(m.schedules.len(), 1);
}

fn scheduled(policy: &str, enable: bool) -> (tempfile::TempDir, App, Call) {
    let (root, app, mut req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(&child(DIR,"hourly.py"),format!("from ting import schedule\n@schedule('0 * * * *', tz='Europe/Oslo', missed='{policy}')\ndef check(event):\n    print(event.type, event.scheduled_at, event.missed_count, event.matches)\n    with open('/report', 'w') as f:\n        f.write(event.scheduled_local)").as_bytes()).unwrap();
    commit(&mut t, &req).unwrap();
    if enable {
        req.body = json!({"op":"enable","name":"hourly","allow":["resource.write"]});
        request(&app, &req, TING_ID, A).unwrap();
    }
    (root, app, req)
}

#[test]
fn scheduled_downtime_restarts_and_pauses() {
    for policy in ["latest", "skip", "each"] {
        let (_root, app, _) = scheduled(policy, true);
        app.workers
            .run(TING_ID, |db| {
                let t = timers::next(db)?.unwrap();
                let hour = 3600000;
                let at = t + 2 * hour + 10;
                // Crash before commit leaves neither side of the advance.
                let tx = db.transaction()?;
                timers::advance(&tx, 0, at, at)?;
                tx.rollback()?;
                assert_eq!(timers::next(db)?, Some(t));
                assert_eq!(
                    db.query_row("SELECT count(*) FROM occurrences", [], |r| r
                        .get::<_, i64>(0))?,
                    0
                );
                let n = if policy == "each" { 3 } else { 1 };
                for i in 0..n {
                    timers::advance(db, 0, at, at)?;
                    let v = inspect::definition(db, "hourly")?;
                    let top = &v["recent"][0];
                    assert_eq!(
                        top["status"],
                        if policy == "skip" {
                            "skipped"
                        } else {
                            "pending"
                        }
                    );
                    assert_eq!(
                        top["missed_count"],
                        match policy {
                            "latest" => 2,
                            "each" => 0,
                            _ => 3,
                        }
                    );
                    assert_eq!(
                        top["scheduled_ms"],
                        if policy == "each" {
                            t + i * hour
                        } else {
                            t + 2 * hour
                        }
                    );
                    if policy != "skip" {
                        // Another claim cannot duplicate or replace pending input.
                        assert_eq!(timers::next(db)?, None);
                        timers::advance(db, 0, at + hour, at)?;
                        db.execute(
                            "UPDATE runs SET status='succeeded' WHERE status='pending'",
                            [],
                        )?;
                    }
                    rebuild(db)?;
                }
                assert_eq!(timers::next(db)?, Some(t + 3 * hour));
                timers::advance(db, 0, t, at)?;
                assert_eq!(
                    db.query_row("SELECT count(*) FROM occurrences", [], |r| r
                        .get::<_, i64>(0))?,
                    n
                );

                control::transition(db, A, false, None, None)?;
                let started = control::transition(db, A, true, None, None)?;
                let epoch = started["seq"].as_i64().unwrap();
                db.execute(
                    "UPDATE engine SET at=? WHERE seq=?",
                    params![t + 5 * hour, epoch],
                )?;
                timers::advance(db, epoch, t + 5 * hour, at)?;
                let history = inspect::definition(db, "hourly")?;
                assert_eq!(history["recent"][0]["status"], "skipped");
                assert_eq!(history["recent"][0]["missed_count"], 3);
                assert_eq!(timers::next(db)?, Some(t + 6 * hour));
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn clock_preview_without_enabling_or_publishing() {
    let (_root, app, mut req) = scheduled("latest", false);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _entry = rt.enter();
    let at = "2027-01-02T02:00:00Z";
    req.body = json!({"op":"test","name":"hourly","at":at});
    let v = request(&app, &req, TING_ID, A).unwrap();
    assert_eq!(v["committed"], false);
    assert_eq!(v["matches"], true);
    assert_eq!(
        v["stdout"],
        format!("automation.schedule {at} 0 []\n"),
        "{v}"
    );
    assert_eq!(v["effects"][0]["path"], "/report");
    req.body["apply"] = json!(true);
    assert!(request(&app, &req, TING_ID, A).is_err());
    app.workers
        .run(TING_ID, |db| {
            assert!(Tree::lookup(db, "/report")?.is_none());
            assert_eq!(timers::next(db)?, None);
            assert_eq!(
                db.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))?,
                0
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn scheduler_wakes_in_a_quiet_ting() {
    let (_root, app, _) = scheduled("latest", true);
    let due = now() + 250;
    app.workers
        .run(TING_ID, |db| {
            db.execute(
                "UPDATE schedules SET next_ms=? WHERE next_ms IS NOT NULL",
                [due],
            )?;
            Ok(())
        })
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _entry = rt.enter();
    app.automations.start(&app, vec![TING_ID.into()]).unwrap();
    for _ in 0..200 {
        if app
            .workers
            .run(TING_ID, |db| Ok(Tree::lookup(db, "/report")?.is_some()))
            .unwrap()
        {
            app.shutdown.begin();
            rt.block_on(app.shutdown.drained());
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let v = app
        .workers
        .run(TING_ID, |db| inspect::definition(db, "hourly"))
        .unwrap();
    panic!("Scheduled run did not complete: {v}");
}

fn board() -> (tempfile::TempDir, App, Call) {
    use ting_skills::workflow::{StartOptions, Workflow};
    let (root, app, req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir("/issues", true).unwrap();
    t.workflow(Workflow::Create {
        target: "/issues/issue".into(),
        content: "work".into(),
        options: StartOptions {
            claim: true,
            ..Default::default()
        },
    })
    .unwrap();
    commit(&mut t, &req).unwrap();
    (root, app, req)
}

#[test]
fn reminder_preview_observes_work_and_stages_one_message() {
    let (_root, app, mut req) = board();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(&child(DIR,"nudge.py"),br#"from ting import actor, workflow, schedule, message
from datetime import datetime, timedelta, timezone

@schedule("0 9 * * *")
def nudge(event):
    page = workflow.list("/issues/**", state="in-progress")
    print(len(page.items), page.complete)
    for work in page.items:
        assert workflow.get(work.resource).active_seq == work.active_seq
        assert workflow.get(work.path).id == work.id
        assert workflow.get(work.id).path == work.path
        assert workflow.get("/missing") is None
        assert workflow.get("wf-none0000") is None
        person = actor.get(work.assignee)
        print(person.name, work.path, work.active_seq > 0, work.active_at > datetime(2000, 1, 1, tzinfo=timezone.utc))
        key = f"quiet:{work.id}:{work.active_seq}"
        message.send(person.id, "Any updates?", once=key)
        print(message.send(person.id, "Again?", once=key))
"#).unwrap();
    commit(&mut t, &req).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _entry = rt.enter();
    req.body = json!({"op":"test","name":"nudge","at":"2027-01-02T09:00:00Z"});
    let v = request(&app, &req, TING_ID, A).unwrap();
    assert_eq!(
        v["stdout"], "1 True\nAlice /issues/issue True True\nNone\n",
        "{v}"
    );
    assert_eq!(v["effects"].as_array().unwrap().len(), 1);
    assert_eq!(v["effects"][0]["to"][0], A);
}

#[test]
fn once_is_atomic_and_current_activity_prevents_a_stale_nudge() {
    let (_root, app, req) = board();
    let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
    let mut first = open();
    let mut concurrent = open();
    let send = |tree: &mut Tree| {
        reminders::message(tree, "/issues/issue", "ping", "", Some("key"))
            .unwrap()
            .type_name()
            .to_owned()
    };
    assert_eq!(send(&mut first), "str");
    assert_eq!(send(&mut first), "NoneType");
    assert_eq!(send(&mut concurrent), "str");
    commit(&mut first, &req).unwrap();
    assert_eq!(commit(&mut concurrent, &req).unwrap_err().0, 409);
    assert_eq!(send(&mut open()), "NoneType");
    assert_eq!(
        open()
            .db
            .query_row(
                "SELECT count(*) FROM events WHERE type='message'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );

    let mut nudge = open();
    reminders::workflows(&mut nudge, "/issues/**", Some("in-progress"), None).unwrap();
    reminders::message(&mut nudge, "/issues/issue", "ping", "", Some("second")).unwrap();
    let mut other = open();
    other
        .post(vec!["/issues/issue".into()], "updated".into(), None, None)
        .unwrap();
    commit(&mut other, &req).unwrap();
    assert_eq!(commit(&mut nudge, &req).unwrap_err().0, 409);
    assert_eq!(
        open()
            .db
            .query_row("SELECT count(*) FROM sent_once", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn members_are_filtered_and_workflow_edits_are_staged() {
    let (_root, app, mut req) = board();
    app.db().unwrap().execute_batch("
        INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind)
            VALUES ('bob','iam-bbbbb','default','identity','b','Bob','','agent');
        INSERT INTO joined_tings VALUES ('iam-bbbbb','t-12345','join-bob');
    ").unwrap();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(&child(DIR,"assign.py"),br#"from ting import actor, workflow, schedule

@schedule("0 9 * * *")
def assign(event):
    page = actor.list(limit=1)
    assert not page.complete
    members = []
    while True:
        members.append(page.items[0].name)
        if page.complete:
            break
        page = page.next()
    assert "Bob" in members and "Alice" in members
    current = workflow.get("/issues/issue")
    changed = workflow.update(current.id, state="in-progress:pending", assignee="none", description="Investigate")
    assert changed.active_seq is None
    assert current.assignee and changed.assignee is None
    assert workflow.get(current.id).description == "Investigate"
    print(workflow.list(state="pending").items[0].state)
"#).unwrap();
    commit(&mut t, &req).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _entry = rt.enter();
    req.body = json!({"op":"test","name":"assign","at":"2027-01-02T09:00:00Z"});
    let v = request(&app, &req, TING_ID, A).unwrap();
    assert_eq!(v["stdout"], "pending\n", "{v}");
    assert_eq!(v["effects"][0]["kind"], "workflow");

    let mut restricted = Tree::open(&app, &req, TING_ID, A, true).unwrap();
    restricted.policy.users = policy::Selector::Ids(Set::new());
    let visible = reminders::actors(&restricted, None).unwrap();
    assert_eq!(visible.as_ref().items().unwrap().len(), 1);
    assert_eq!(
        reminders::actors(&restricted, Some("iam-bbbbb"))
            .unwrap()
            .type_name(),
        "NoneType"
    );
    let id: String = restricted
        .db
        .query_row(
            "SELECT id FROM workflow_versions WHERE state='in-progress'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(reminders::update(&mut restricted, &id, Some("completed"), None, None).is_err());
    assert!(restricted.actions.is_empty());
}

#[test]
fn schedule_preview_uses_bound_actor_and_message_history() {
    let (_root, app, mut req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(
        &child(DIR, "agent.py"),
        br#"from ting import schedule, actor, message

@schedule("0 9 * * *")
def notify(event):
    me = actor.get()
    print(me.id if me else "unbound")
    message.send("iam-abcde", "Report ready", once="a")
"#,
    )
    .unwrap();
    commit(&mut t, &req).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _entry = rt.enter();
    let preview = json!({"op":"test","name":"agent","at":"2027-01-04T09:00:00Z"});
    req.body = preview.clone();
    let v = request(&app, &req, TING_ID, A).unwrap();
    assert_eq!(v["stdout"], "unbound\n", "{v}");
    assert!(v["identity"].is_null());
    assert_eq!(v["effects"][0]["kind"], "send");
    req.body["at"] = json!("2027-01-04T09:00:00.000001Z");
    assert!(request(&app, &req, TING_ID, A).is_err());

    req.body = json!({"op":"enable","name":"agent","allow":["message.send"]});
    request(&app, &req, TING_ID, A).unwrap();
    let iam: String = app
        .workers
        .run(TING_ID, |db| {
            let iam: String =
                db.query_row("SELECT agent_id FROM automation_actors", [], |r| r.get(0))?;
            db.execute(
                "INSERT INTO sent_once VALUES(?,'a','msg-placeholder')",
                [&iam],
            )?;
            Ok(iam)
        })
        .unwrap();
    req.body = json!({"op":"test","name":"agent","event":"1"});
    assert!(
        request(&app, &req, TING_ID, A)
            .unwrap_err()
            .2
            .contains("--at")
    );
    for enabled in [true, false] {
        if !enabled {
            req.body = json!({"op":"disable","name":"agent"});
            request(&app, &req, TING_ID, A).unwrap();
        }
        req.body = preview.clone();
        let v = request(&app, &req, TING_ID, A).unwrap();
        assert_eq!(v["identity"], iam, "{v}");
        assert_eq!(v["stdout"], format!("{iam}\n"), "{v}");
        assert_eq!(v["effects"], json!([]));
    }
}

#[test]
fn direct_hooks_ignore_implicit_owner_delivery() {
    let (_dir, app, mut req) = setup();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.mkdir(DIR, true).unwrap();
    t.put(
        &child(DIR, "inbox.py"),
        b"@subscribe('me', events='message')\ndef answer(event): pass",
    )
    .unwrap();
    t.put("/note", b"owned").unwrap();
    commit(&mut t, &req).unwrap();
    req.body = json!({"op":"enable","name":"inbox"});
    let v = request(&app, &req, TING_ID, A).unwrap();
    let iam = v["iam"].as_str().unwrap();
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.action(Action::Meta {
        target: "/note".into(),
        owner: Some(iam.into()),
        set: vec![],
    })
    .unwrap();
    t.post(vec!["/note".into()], "resource".into(), None, None)
        .unwrap();
    t.post(vec![iam.into()], "direct".into(), None, None)
        .unwrap();
    commit(&mut t, &req).unwrap();
    assert!(matches!(
        worker::claim(&app, TING_ID).unwrap(),
        worker::Step::Run(_)
    ));
    app.workers
        .run(TING_ID, |db| {
            assert!(
                db.prepare(
                    "SELECT 1 FROM event_recipients WHERE actor_id=? AND rule='owner:/note'"
                )?
                .exists([iam])?
            );
            assert_eq!(
                strings(db, "SELECT tldr FROM runs JOIN events ON source=seq", [])?,
                vec!["direct"]
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_due_timer_cannot_append_events_after_archival() {
    let (_dir, app, req) = scheduled("latest", true);
    let due = now() - 3_600_000;
    let before = app
        .workers
        .run(TING_ID, |db| {
            db.execute(
                "UPDATE schedules SET next_ms=? WHERE next_ms IS NOT NULL",
                [due],
            )?;
            assert_eq!(timers::next(db)?, Some(due));
            head(db)
        })
        .unwrap();
    crate::catalog::archive(&app, &req, TING_ID).unwrap();
    assert!(matches!(
        worker::claim(&app, TING_ID).unwrap(),
        worker::Step::Idle
    ));
    app.workers
        .run(TING_ID, |db| {
            assert_eq!(head(db)?, before);
            assert_eq!(timers::next(db)?, Some(due));
            assert!(!db.prepare("SELECT 1 FROM runs")?.exists([])?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn event_work_defers_the_clock_until_the_missed_policy_can_be_applied() {
    for policy in ["skip", "each", "latest"] {
        let (_root, app, _) = scheduled(policy, true);
        app.workers.run(TING_ID, |db| {
            let due = timers::next(db)?.unwrap();
            let source = event(db, "resource.created", A, "res-abcdefgh", "/x", "new")?;
            db.execute(
                "INSERT INTO runs(id,source,definition,resource,revision,handler,epoch,root,depth,status,started)
                 SELECT 'run-event',?1,seq,resource,revision,'on_event',0,?1,1,'running',?2
                 FROM definitions WHERE enabled AND end_seq IS NULL",
                params![source, due - 1000],
            )?;
            // A different handler in the same file no longer blocks this clock.
            assert_eq!(timers::next(db)?, Some(due));
            db.execute("UPDATE runs SET handler='check' WHERE id='run-event'", [])?;
            for status in ["running", "waiting", "calling", "ready", "pending"] {
                db.execute("UPDATE runs SET status=? WHERE id='run-event'", [status])?;
                assert_eq!(timers::next(db)?, None, "{status}");
                timers::advance(db, 0, due, 0)?;
                assert!(!db.prepare("SELECT 1 FROM occurrences")?.exists([])?);
            }

            // Even a completion only one second after the deadline counts
            // as busy for skip. For latest and each, miss a second hour.
            let at = due + 1000 + if policy == "skip" { 0 } else { 3_600_000 };
            db.execute(
                "UPDATE runs SET status='succeeded',ended=? WHERE id='run-event'", [at],
            )?;
            assert_eq!(timers::next(db)?, Some(due));
            timers::advance(db, 0, at, 0)?;
            let top = &inspect::definition(db, "hourly")?["recent"][0];
            let (status, instant, missed) = match policy {
                "skip" => ("skipped", due, 1),
                "latest" => ("pending", due + 3_600_000, 1),
                _ => ("pending", due, 0),
            };
            assert_eq!(top["status"], status);
            assert_eq!(top["scheduled_ms"], instant);
            assert_eq!(top["missed_count"], missed);
            Ok(())
        }).unwrap();
    }
}

#[test]
fn recording_downtime_does_not_skip_a_tick_after_restart() {
    let (_root, app, _) = scheduled("skip", true);
    app.workers
        .run(TING_ID, |db| {
            let due = timers::next(db)?.unwrap();
            let next = due + 3_600_000;
            let startup = next - 1000;
            let at = next + 1000;
            timers::advance(db, 0, at, startup)?;
            assert_eq!(
                inspect::definition(db, "hourly")?["recent"][0]["status"],
                "skipped"
            );
            assert_eq!(timers::next(db)?, Some(next));
            timers::advance(db, 0, at, startup)?;
            let top = &inspect::definition(db, "hourly")?["recent"][0];
            assert_eq!(top["scheduled_ms"], next);
            assert_eq!(top["status"], "pending");
            Ok(())
        })
        .unwrap();
}

#[test]
fn archived_parent_does_not_block_a_missed_receipt() {
    let (_root, app, req) = scheduled("skip", true);
    let mut t = Tree::open(&app, &req, TING_ID, A, false).unwrap();
    t.action(Action::Archive { target: DIR.into() }).unwrap();
    commit(&mut t, &req).unwrap();
    app.workers.run(TING_ID, |db| {
        let due = timers::next(db)?.unwrap();
        timers::advance(db, 0, due + 1000, due + 1000)?;
        assert_eq!(timers::next(db)?, Some(due + 3_600_000));
        let path: String = db.query_row(
            "SELECT t.path FROM event_targets t JOIN events e USING(seq) WHERE e.type='automation.missed'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(path, child(DIR, "hourly.py"));
        Ok(())
    }).unwrap();
}
