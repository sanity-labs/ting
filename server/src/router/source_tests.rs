use super::*;
use crate::router::spool::Trigger;
use std::path::Path;

const TING: &str = "t-12345";
const WHO: &str = "iam-abcde";

fn app(root: &Path) -> App {
    let mut reg = Connection::open_in_memory().unwrap();
    init_registry(&mut reg).unwrap();
    reg.execute(
        "INSERT INTO tokens VALUES('tok',?,'test',0,0,NULL)",
        [hash("secret").to_vec()],
    )
    .unwrap();
    reg.execute_batch(&format!(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind)
          VALUES ('s','{WHO}','default','manual','x','Guest','','agent'),
                 ('s2','iam-other','default','manual','y','Sender Name','','agent');
        INSERT INTO tings(id,title,description,state) VALUES ('{TING}','Ting','','live');"
    ))
    .unwrap();
    App {
        links: Default::default(),
        structures: Default::default(),
        models: Default::default(),
        retention: 86400000,
        nonces: Default::default(),
        feed_commits: router::Commits::install(&reg).unwrap(),
        registry: Arc::new(Mutex::new(reg)),
        workers: workers::Pool::new(root.into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(root.into(), Duration::from_secs(60)),
        admin: [0; 32],
        live: Default::default(),
        live_connections: Default::default(),
        waits: Default::default(),
        transfers: Default::default(),
        automations: Default::default(),
        manual_scans: Arc::new(Semaphore::new(4)),
        shells: Arc::new(Semaphore::new(8)),
        dispatch: Arc::new(Semaphore::new(1)),
        shutdown: Default::default(),
    }
}

fn call(app: &App) -> Call {
    let mut req = Call::test(app);
    req.token = "tok.secret".into();
    req.identity = "s".into();
    req
}

// Origin ledger: a DM with a body to WHO (also addressed to iam-third), a
// subscription and matching resource posts, and a DM for somebody else.
fn origin(root: &Path) -> App {
    let origin = app(root);
    origin.workers.initialize(TING, None).unwrap();
    origin
        .workers
        .run(TING, |log| {
            log.execute_batch(&format!(
                "INSERT INTO events(seq,id,type,actor_id,created_ms,tldr,thread_id) VALUES
                    (1,'msg-000000000001','message','iam-other',unixepoch()*1000,'hi','msg-000000000001');
                INSERT INTO event_bodies(event_seq,body,body_id) VALUES (1,'hello body','b1');
                INSERT INTO event_recipients(event_seq,actor_id) VALUES (1,'{WHO}'),(1,'iam-third');
                INSERT INTO events(seq,id,type,actor_id,resource_id,created_ms) VALUES
                    (2,'s1','subscription.started','{WHO}','res-abcdefgh',0);
                INSERT INTO subscriptions(id,actor,target,glob,because,start_seq,end_seq) VALUES
                    ('sub-aaaaaaaaaaaa','{WHO}','res-abcdefgh',0,'watch docs',2,NULL);
                INSERT INTO events(seq,id,type,actor_id,resource_id,created_ms,tldr,thread_id) VALUES
                    (3,'msg-000000000003','message','iam-other','res-abcdefgh',unixepoch()*1000,'post','msg-000000000003'),
                    (4,'msg-000000000004','message','iam-other',NULL,unixepoch()*1000,'other','msg-000000000004'),
                    (5,'msg-000000000005','message','iam-other','res-abcdefgh',unixepoch()*1000,'post2','msg-000000000005');
                INSERT INTO event_bodies(event_seq,body,body_id) VALUES (3,'resource body','b3');
                INSERT INTO event_targets VALUES (3,'res-abcdefgh','/docs/a'),(5,'res-abcdefgh','/docs/a');
                INSERT INTO event_recipients(event_seq,actor_id) VALUES (4,'iam-third');"
            ))?;
            Ok(())
        })
        .unwrap();
    origin
}

// Home: the same canonical ting is a link; no local ting database exists.
fn home(root: &Path) -> App {
    let home = app(root);
    home.db()
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO joined_tings VALUES ('{WHO}','{TING}','join');
            INSERT INTO linked_tings VALUES ('{TING}','lnk-1','origin-key','https://origin',NULL);
            INSERT INTO link_members VALUES ('{TING}','{WHO}',1,1,1);"
        ))
        .unwrap();
    home.links.reserve(TING.into());
    home
}

fn feed(app: &App) -> Vec<(i64, i64)> {
    app.routers
        .run(WHO, |db| {
            Ok(db
                .prepare("SELECT ordinal,source_seq FROM feed ORDER BY ordinal")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
}

fn window(after: i64, rows: usize) -> Window {
    Window {
        after,
        mode: Mode::Full,
        high: None,
        budget: Budget {
            rows,
            ..Budget::MAX
        },
    }
}

#[test]
fn scan_advances_through_empty_and_truncated_pages() {
    let root = tempfile::tempdir().unwrap();
    let origin = app(root.path());
    origin.workers.initialize(TING, None).unwrap();
    origin
        .workers
        .run(TING, |log| {
            log.execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
                INSERT INTO events(seq,id,type,actor_id,created_ms,tldr,thread_id)
                    SELECT i,'m'||i,'message','iam-other',0,'t','m'||i FROM n;
                INSERT INTO event_recipients(event_seq,actor_id) VALUES
                    (4200,'{WHO}'),(4300,'{WHO}'),(4400,'{WHO}'),(4900,'{WHO}');"
            ))?;
            Ok(())
        })
        .unwrap();
    let pages = origin
        .workers
        .run(TING, |log| {
            let cutoff = now() - sessions::WEEK;
            // Empty page: the span bound still advances.
            let a = scan(log, WHO, TING, window(0, 128), cutoff)?;
            // A truncated page stops at its last match.
            let b = scan(
                log,
                WHO,
                TING,
                Window {
                    high: Some(a.high),
                    ..window(a.through, 2)
                },
                cutoff,
            )?;
            let c = scan(
                log,
                WHO,
                TING,
                Window {
                    high: Some(a.high),
                    ..window(b.through, 2)
                },
                cutoff,
            )?;
            // Nothing beyond the fixed upper bound.
            let d = scan(
                log,
                WHO,
                TING,
                Window {
                    high: Some(a.high),
                    ..window(a.high, 2)
                },
                cutoff,
            )?;
            Ok([a, b, c, d])
        })
        .unwrap();
    let seqs = |p: &DeliveryPage| p.copies.iter().map(|c| c.seq).collect::<Vec<_>>();
    assert_eq!((pages[0].high, pages[0].through), (5000, 4096));
    assert!(pages[0].copies.is_empty());
    assert_eq!(
        (seqs(&pages[1]), pages[1].through),
        (vec![4200, 4300], 4300)
    );
    assert_eq!(
        (seqs(&pages[2]), pages[2].through),
        (vec![4400, 4900], 4900)
    );
    assert_eq!((pages[3].through, pages[3].copies.len()), (5000, 0));
    assert!(matches!(
        pages[1].copies[0].details,
        Details::Local { body_id: None, .. }
    ));
}

#[test]
fn linked_pages_materialize_import_once_and_read_without_the_source() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    let users = policy::Selector::Ids([WHO.to_owned()].into());
    let mut fetch = |r: &Request| origin_scan(&origin, WHO, r, &users);
    origin
        .workers
        .run(TING, |log| {
            log.execute(
                "INSERT INTO resources(id,path,parent,revision,updated,actor,meta)
                VALUES('res-abcdefgh','/docs/a','/docs',1,0,'iam-other',json_object('owner',?))",
                [WHO],
            )?;
            Ok(())
        })
        .unwrap();
    let copies = ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap();
    assert_eq!(copies, 3);
    // Brief priority is frozen at the origin: posts on an owned resource.
    let urgent = home
        .routers
        .run(WHO, |db| {
            Ok(db
                .prepare("SELECT urgent FROM feed ORDER BY ordinal")?
                .query_map([], |r| r.get::<_, Option<bool>>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    assert_eq!(urgent, vec![Some(false), Some(true), Some(true)]);
    assert_eq!(feed(&home), vec![(1, 1), (2, 3), (3, 5)]);
    assert!(!h.path().join(format!("{TING}.sqlite")).exists());
    assert!(!o.path().join(format!("{WHO}.sqlite")).exists());

    // Shown from the copy alone (the home has no ledger to open): origin
    // attribution, body and private reasons.
    let shown = home
        .routers
        .run(WHO, |db| {
            Ok([1, 2].map(|n| {
                show_saved(&home, db, WHO, n, None, &policy::Selector::All, None).unwrap()
            }))
        })
        .unwrap();
    assert_eq!(shown[0]["body"], "hello body");
    assert_eq!(shown[0]["sender_name"], "Sender Name");
    assert_eq!(shown[0]["to"], json!([WHO]), "foreign recipients redacted");
    assert_eq!(shown[1]["body"], "resource body");
    assert_eq!(shown[1]["subscriptions"][0]["id"], "sub-aaaaaaaaaaaa");
    assert_eq!(shown[1]["subscriptions"][0]["because"], "watch docs");
    let by_ref = read_saved(&home, &req, WHO, TING, "msg-000000000001").unwrap();
    assert_eq!(by_ref["body"], "hello body");
    assert_eq!(
        read_saved(&home, &req, WHO, TING, "msg-000000000004")
            .unwrap_err()
            .0,
        404
    );
    assert_eq!(
        read_saved(&home, &req, WHO, TING, "msg-000000000005").unwrap()["body"],
        Value::Null
    );

    // A retry with nothing new is one more (empty) fetch and no ordinal.
    let mut fetch = |r: &Request| origin_scan(&origin, WHO, r, &users);
    ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap();
    assert_eq!(feed(&home).len(), 3);
}

#[test]
fn import_rechecks_checkpoint_epoch_link_and_deduplicates() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    let reg_expect = || {
        expect(&home.db().unwrap(), &req, WHO, TING, Trigger::ManualPoll)
            .unwrap()
            .unwrap()
    };
    let page = || {
        origin_scan(
            &origin,
            WHO,
            &Request {
                ting: TING.into(),
                window: window(0, 128),
            },
            &policy::Selector::All,
        )
        .unwrap()
    };
    let import = |ex: &Expect, p: DeliveryPage| {
        home.routers.run(WHO, |db| {
            import(&home, db, &req, WHO, Trigger::ManualPoll, ex, p)
        })
    };
    let ex = reg_expect();
    assert_eq!(ex.mode, Mode::Full);

    // Rejoin between fetch and import: nothing is written.
    let stale = ex.clone();
    home.db()
        .unwrap()
        .execute("UPDATE joined_tings SET epoch='rejoined'", [])
        .unwrap();
    assert_eq!(import(&stale, page()).unwrap(), None);
    assert!(feed(&home).is_empty());

    let ex = reg_expect();
    assert_eq!(import(&ex, page()).unwrap(), Some(5));
    let before = feed(&home);
    // Duplicate page after a lost response: checkpoint mismatch, no ordinal.
    assert_eq!(import(&ex, page()).unwrap_err().0, 409);
    // Even with the checkpoint lost, (ting, source_seq) deduplicates.
    home.routers
        .run(WHO, |db| Ok(db.execute("DELETE FROM checkpoints", [])?))
        .unwrap();
    assert_eq!(import(&ex, page()).unwrap(), Some(5));
    assert_eq!(feed(&home), before);

    // Pages the home did not ask for are rejected before writing.
    let mut wrong = page();
    wrong.after = 5;
    assert_eq!(import(&ex, wrong).unwrap_err().0, 502);
    let mut local = page();
    local.mode = Mode::Full;
    local.after = 5;
    local.through = 5;
    local.high = 5;
    local.copies.clear();
    assert_eq!(import(&ex, local).unwrap(), Some(5), "empty page at head");
    let mut dm = page();
    dm.mode = Mode::Dm;
    assert_eq!(validate(&dm, &ex, 0).unwrap_err().0, 502);
    let mut unordered = page();
    unordered.copies.swap(0, 1);
    assert_eq!(validate(&unordered, &ex, 0).unwrap_err().0, 502);
    let mut unmaterialized = page();
    unmaterialized.copies[0].details = Details::Local {
        body_id: Some("b1".into()),
        subscription_ids: "[]".into(),
    };
    assert_eq!(validate(&unmaterialized, &ex, 0).unwrap_err().0, 502);
    let mut beyond = page();
    beyond.through = beyond.high + 1;
    assert_eq!(validate(&beyond, &ex, 0).unwrap_err().0, 502);

    // A disabled link stops ingestion without a fetch.
    home.db()
        .unwrap()
        .execute("UPDATE linked_tings SET disabled_ms=1", [])
        .unwrap();
    let mut fetch = |_: &Request| -> Result<DeliveryPage> { panic!("fetched a disabled link") };
    assert_eq!(
        ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap(),
        0
    );
}

#[test]
fn byte_budget_truncates_without_skipping_and_failed_fetch_is_not_empty() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    let tiny = Request {
        ting: TING.into(),
        window: Window {
            budget: Budget {
                bytes: 1,
                ..Budget::MAX
            },
            ..window(0, 128)
        },
    };
    let p = origin_scan(&origin, WHO, &tiny, &policy::Selector::All).unwrap();
    assert_eq!((p.copies.len(), p.through), (1, 1));
    // Wire round trip keeps the page intact.
    let wire = serde_json::to_string(&p).unwrap();
    let back: DeliveryPage = serde_json::from_str(&wire).unwrap();
    assert_eq!(back.copies[0].envelope, p.copies[0].envelope);

    let mut pages = vec![];
    let mut fetch = |r: &Request| {
        let mut r = r.clone();
        r.window.budget.bytes = 1;
        let page = origin_scan(&origin, WHO, &r, &policy::Selector::All)?;
        pages.push((page.after, page.through));
        Ok(page)
    };
    ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap();
    assert_eq!(pages, vec![(0, 1), (1, 3), (3, 5)]);
    assert_eq!(feed(&home), vec![(1, 1), (2, 3), (3, 5)]);

    home.routers
        .run(WHO, |db| Ok(db.execute("DELETE FROM checkpoints", [])?))
        .unwrap();
    let mut down = |_: &Request| -> Result<DeliveryPage> { Err(unavailable()) };
    assert_eq!(
        ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut down)
            .unwrap_err()
            .0,
        503
    );
    let cp = home.routers.run(WHO, |db| checkpoint(db, TING)).unwrap();
    assert_eq!(cp, 0, "a failed fetch never advances");
}

#[test]
fn actor_feed_upgrade_keeps_rows_and_adds_copy_columns() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(format!("{WHO}.sqlite"));
    let db = Connection::open(&path).unwrap();
    db.execute_batch(&format!(
        "BEGIN;
        CREATE TABLE identity(id TEXT PRIMARY KEY, delivered INTEGER NOT NULL DEFAULT 0) STRICT;
        CREATE TABLE checkpoints(ting TEXT PRIMARY KEY, seq INTEGER NOT NULL) STRICT;
        CREATE TABLE feed(
         ordinal INTEGER PRIMARY KEY AUTOINCREMENT, ting TEXT NOT NULL, source_seq INTEGER NOT NULL,
         envelope TEXT NOT NULL, routed_ms INTEGER NOT NULL, body_id TEXT, subscription_ids TEXT NOT NULL,
         UNIQUE(ting,source_seq)) STRICT;
        INSERT INTO identity VALUES('{WHO}',7);
        INSERT INTO feed VALUES(9,'{TING}',3,'{{}}',1,'b','[]');
        PRAGMA user_version=4;
        COMMIT;"
    ))
    .unwrap();
    drop(db);
    let pool = workers::Pool::actors(root.path().into(), Duration::from_secs(60));
    let row = pool
        .run(WHO, |db| {
            Ok(db.query_row(
                "SELECT ordinal,body_id,body,reasons,(SELECT delivered FROM identity),
                (SELECT user_version FROM pragma_user_version) FROM feed",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )?)
        })
        .unwrap();
    assert_eq!(row, (9, "b".into(), None, None, 7, 4));
}

#[test]
fn linked_fetch_fences_regular_tokens_lease_generations_and_start() {
    let o = tempfile::tempdir().unwrap();
    let h = tempfile::tempdir().unwrap();
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    let scan = |r: &Request| origin_scan(&origin, WHO, r, &policy::Selector::All);
    // The ordinary feed listing doesn't send a lease header, but if it is
    // refreshing on behalf of an active connector, that lease must survive.
    home.db().unwrap().execute("INSERT INTO leases(agent_id,token_id,generation,instance,expires,route) VALUES(?,'tok','first','connector',?,'stdout')",params![WHO,now()+60000]).unwrap();
    let count = ingest_linked(&home, &req, WHO, TING, Trigger::Connector, &mut |r| {
        let page = scan(r)?;
        home.db()?
            .execute("UPDATE leases SET generation='replacement'", [])?;
        Ok(page)
    })
    .unwrap();
    assert_eq!(count, 0);
    assert!(feed(&home).is_empty());
    let mut stale = req.clone();
    stale.lease = "first".into();
    assert_eq!(
        ingest_linked(
            &home,
            &stale,
            WHO,
            TING,
            Trigger::Connector,
            &mut |_| panic!("fetched with stale lease")
        )
        .unwrap(),
        0
    );
    // Even if someone else advanced to the lying start in flight, this response
    // was for a different request. Do not import it or chase its upper bound.
    let err = ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut |r| {
        let mut different = r.clone();
        different.window.after += 1;
        home.routers.run(WHO, |db| {
            Ok(db.execute("INSERT INTO checkpoints VALUES(?,1)", [TING])?)
        })?;
        scan(&different)
    })
    .unwrap_err();
    assert_eq!(err.1, "bad_peer_page");
    assert!(feed(&home).is_empty());
    // An unrestricted bearer can also be revoked while the registry lock
    // is released. Its page and checkpoint are in one transaction or neither.
    let err = ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut |r| {
        let page = scan(r)?;
        home.db()?.execute("UPDATE tokens SET revoked_ms=1", [])?;
        Ok(page)
    })
    .unwrap_err();
    assert_eq!(err.0, 401);
    assert!(feed(&home).is_empty());
    assert_eq!(home.routers.run(WHO, |db| checkpoint(db, TING)).unwrap(), 1);
}

#[test]
fn linked_refresh_claims_are_throttled_fair_and_cheap_without_links() {
    let (h, l) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let home = home(h.path());
    let local = app(l.path());
    // No links: no SQL and no split.
    let mine = vec![TING.to_owned()];
    assert_eq!(linked::split(&local, mine.clone()), (mine.clone(), vec![]));
    assert!(!linked_feed(&local, &local.db().unwrap(), WHO).unwrap());
    assert_eq!(linked::split(&home, mine.clone()), (vec![], mine.clone()));
    assert!(linked_feed(&home, &home.db().unwrap(), WHO).unwrap());

    // One claim per interval; forced manual polls and a rejoin still go.
    assert!(linked::claim(&home, WHO, TING, false).unwrap());
    assert!(!linked::claim(&home, WHO, TING, false).unwrap());
    assert!(linked::claim(&home, WHO, TING, true).unwrap());
    home.db()
        .unwrap()
        .execute("UPDATE joined_tings SET epoch='again'", [])
        .unwrap();
    assert!(linked::claim(&home, WHO, TING, false).unwrap());
    assert!(
        !linked::claim(&home, WHO, "t-99999", true).unwrap(),
        "not joined"
    );

    // Least recently claimed first: a slow source claimed last goes last.
    let reg = home.db().unwrap();
    reg.execute_batch(&format!(
        "INSERT OR REPLACE INTO scanned VALUES('{WHO}','t-aaaaa','e',30),('{WHO}','t-bbbbb','e',10);"
    ))
    .unwrap();
    drop(reg);
    let order = |v: &[&str]| {
        linked::fair(
            &home,
            WHO,
            &v.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        order(&["t-aaaaa", "t-bbbbb", "t-ccccc"]),
        ["t-ccccc", "t-bbbbb", "t-aaaaa"]
    );
    home.db()
        .unwrap()
        .execute("UPDATE scanned SET revision=40 WHERE ting_id='t-bbbbb'", [])
        .unwrap();
    assert_eq!(order(&["t-aaaaa", "t-bbbbb"]), ["t-aaaaa", "t-bbbbb"]);

    // Once linked, disabling the link stops the live-view timer.
    home.db()
        .unwrap()
        .execute("UPDATE linked_tings SET disabled_ms=1", [])
        .unwrap();
    assert!(!linked_feed(&home, &home.db().unwrap(), WHO).unwrap());
}

#[test]
fn saved_pack_labels_and_status_never_open_a_linked_source() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    let users = policy::Selector::All;
    let mut fetch = |r: &Request| origin_scan(&origin, WHO, r, &users);
    ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap();
    // Saved reasons carry the selector target used for brief headings.
    let target: String = home
        .routers
        .run(WHO, |db| {
            Ok(db.query_row(
                "SELECT r.value->>'target' FROM feed f,json_each(f.reasons) r
                WHERE f.ting=? AND r.value->>'id'='sub-aaaaaaaaaaaa' LIMIT 1",
                [TING],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(target, "res-abcdefgh");
    assert!(!h.path().join(format!("{TING}.sqlite")).exists());
}

// Linked workflow assignments reach the brief's Tasks from imported copies
// alone: the source stays closed, every change is counted once, and an origin's
// actor is never named from the home registry.
#[test]
fn linked_brief_lists_assigned_work_from_copies_once() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    // The home knows a different IAM under the origin's ID.
    home.db()
        .unwrap()
        .execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind)
            VALUES ('s3','iam-third','default','manual','z','Home Impostor','','agent')",
            [],
        )
        .unwrap();
    origin
        .workers
        .run(TING, |log| {
            log.execute_batch(&format!(
                "INSERT INTO events(seq,id,type,actor_id,created_ms,resource_id,tldr) VALUES
                    (6,'evt-000000000006','workflow.started','iam-other',0,'res-task0001','started wf-one00000'),
                    (7,'evt-000000000007','workflow.updated','iam-other',0,'res-task0001','updated wf-one00000'),
                    (8,'evt-000000000008','workflow.started','iam-other',0,'res-task0002','started wf-two00000'),
                    (9,'evt-000000000009','workflow.updated','iam-other',0,'res-task0002','reassigned wf-two00000'),
                    (10,'evt-000000000010','workflow.completed','iam-other',0,'res-task0003','completed wf-three000');
                INSERT INTO event_targets VALUES
                    (6,'res-task0001','/t1.md'),(7,'res-task0001','/t1.md'),
                    (8,'res-task0002','/t2.md'),(9,'res-task0002','/t2.md'),
                    (10,'res-task0003','/t3.md');
                INSERT INTO workflow_versions(seq,next_seq,id,resource,creator,created_ms,updated_ms,state,assignee,description) VALUES
                    (6,7,'wf-one00000','res-task0001','iam-other',0,0,'pending','{WHO}','first'),
                    (7,NULL,'wf-one00000','res-task0001','iam-other',0,0,'in-progress','{WHO}','first'),
                    (8,9,'wf-two00000','res-task0002','iam-other',0,0,'pending','{WHO}','second'),
                    (9,NULL,'wf-two00000','res-task0002','iam-other',0,0,'pending','iam-third','second'),
                    (10,NULL,'wf-three000','res-task0003','iam-other',0,0,'completed','{WHO}','third');"
            ))?;
            Ok(())
        })
        .unwrap();
    let users = policy::Selector::All;
    let mut fetch = |r: &Request| origin_scan(&origin, WHO, r, &users);
    ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut fetch).unwrap();
    let through = *feed(&home).last().map(|(o, _)| o).unwrap();
    let after_posts = feed(&home).iter().filter(|(_, s)| *s < 6).count() as i64;
    let (first, later) = home
        .routers
        .run(WHO, |db| {
            let first = brief::render_for_test(&home, db, &req, WHO, true, 0, through)?;
            let later = brief::render_for_test(&home, db, &req, WHO, false, after_posts, through)?;
            Ok((first, later))
        })
        .unwrap();
    for text in [&first, &later] {
        assert!(!text.contains("Tasks unavailable"), "{text}");
        assert!(text.contains("wf-one00000"), "{text}");
        assert!(
            text.contains("wf-two00000") && text.contains("Reassigned"),
            "{text}"
        );
        assert!(
            text.contains("wf-three000") && text.contains("Completed"),
            "{text}"
        );
        assert!(
            text.contains("iam-third") && !text.contains("Home Impostor"),
            "{text}"
        );
        // Counted in Tasks only, never again as subscription activity.
        assert!(!text.contains("workflow update"), "{text}");
        assert_eq!(text.matches("wf-one00000").count(), 1, "{text}");
    }
    // The assigned wf-one00000 stays in a full view even when nothing touched it.
    let quiet = home
        .routers
        .run(WHO, |db| {
            brief::render_for_test(&home, db, &req, WHO, true, through, through)
        })
        .unwrap();
    assert!(
        quiet.contains("wf-one00000") && !quiet.contains("wf-three000"),
        "{quiet}"
    );
    assert!(!h.path().join(format!("{TING}.sqlite")).exists());
}

#[test]
fn malformed_references_and_reasons_cannot_enter_a_saved_feed() {
    let (o, h) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let origin = origin(o.path());
    let home = home(h.path());
    let req = call(&home);
    for what in [
        "reference",
        "event",
        "reply",
        "resource",
        "json",
        "ids",
        "reason",
        "target",
        "missing",
    ] {
        let bad = ingest_linked(&home, &req, WHO, TING, Trigger::ManualPoll, &mut |r| {
            let mut page = origin_scan(&origin, WHO, r, &policy::Selector::All)?;
            let c = &mut page.copies[1];
            let Details::Materialized {
                reasons,
                subscription_ids,
                ..
            } = &mut c.details
            else {
                unreachable!()
            };
            match what {
                "reference" => c.envelope["reference"] = json!("t-other.msg-000000000003"),
                "event" => c.envelope["id"] = json!("foreign"),
                "reply" => c.envelope["reply_to"] = json!("t-other.msg-000000000001"),
                "resource" => c.envelope["resources"][0]["reference"] = json!("t-other:/docs/a"),
                "json" => *subscription_ids = "[".into(),
                "ids" => *subscription_ids = "[123]".into(),
                "reason" => *reasons = json!(["not an object"]),
                "target" => reasons[0]["reference"] = json!("t-other.sub-aaaaaaaaaaaa"),
                _ => *reasons = json!([]),
            };
            Ok(page)
        })
        .unwrap_err();
        assert_eq!(bad.1, "bad_peer_page", "{what}");
        assert!(feed(&home).is_empty());
        assert_eq!(home.routers.run(WHO, |db| checkpoint(db, TING)).unwrap(), 0);
    }
}

#[test]
fn abandoned_background_round_claims_only_its_actual_attempt() {
    let h = tempfile::tempdir().unwrap();
    let app = home(h.path());
    let tings = [TING, "t-aaaaa", "t-bbbbb"].map(str::to_owned);
    for ting in &tings[1..] {
        let reg = app.db().unwrap();
        reg.execute(
            "INSERT INTO tings(id,title,description,state) VALUES(?,'Test','','live')",
            [ting],
        )
        .unwrap();
        reg.execute(
            "INSERT INTO joined_tings VALUES(?,?,'joined')",
            params![WHO, ting],
        )
        .unwrap();
    }
    for want in &tings {
        let mut sources = linked::fair(&app, WHO, &tings).into_iter();
        assert_eq!(
            linked::next_attempt(&app, WHO, &mut sources).as_ref(),
            Some(want)
        );
        // Simulate consuming the whole deadline on this source. Advance the
        // remaining claims' age as if all were due on the next poll, so we
        // actually exercise chronological ordering, not just the throttle.
        app.db()
            .unwrap()
            .execute(
                "UPDATE scanned SET revision=revision-?",
                [linked::RECHECK_MS + 1],
            )
            .unwrap();
    }
    let g = app.links.wire.refresh(WHO).unwrap();
    assert!(app.links.wire.refresh(WHO).is_none());
    let other = app.links.wire.refresh("iam-other").unwrap();
    assert!(app.links.wire.refresh("iam-third").is_none());
    drop((g, other));
    assert!(app.links.wire.refresh(WHO).is_some());
}
