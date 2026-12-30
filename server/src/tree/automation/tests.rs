use super::*;
use crate::tree::tests::{A, TING_ID, commit, setup};

#[test]
fn reject_dynamic_monitors_and_rebinding() {
    for bad in [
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
