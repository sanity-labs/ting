use super::*;
use std::sync::Barrier;
use std::thread;

#[test]
fn generated_ids_and_references() {
    for (prefix, n) in [("t-", 5), ("iam-", 5), ("msg-", 12)] {
        assert!(valid(&id(prefix, n), prefix, n));
    }
    for bad in ["t-../../tmp", "t-1234.", "t-1234A", "t-1234", "t-123456"] {
        assert!(!valid(bad, "t-", 5));
    }
    assert!(check_text(&"🌱".repeat(1024), 1024, "TLDR").is_ok());
    assert!(check_text(&"é".repeat(1025), 1024, "TLDR").is_err());
    assert!(check_text(" \n ", 1024, "TLDR").is_err());
}

#[test]
fn concurrent_cold_start_and_idle_retirement() {
    let root = tempfile::tempdir().unwrap();
    let pool = workers::Pool::new(root.path().into(), Duration::from_millis(25));
    let ting_id = "t-12345";
    pool.initialize(ting_id, None).unwrap();
    let gate = Arc::new(Barrier::new(9));
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            let pool = pool.clone();
            let gate = gate.clone();
            thread::spawn(move || {
                gate.wait();
                pool.run(ting_id, |db| {
                    db.execute_batch(
                        "CREATE TABLE IF NOT EXISTS seen (n INTEGER); INSERT INTO seen VALUES(1);",
                    )?;
                    Ok(())
                })
                .unwrap()
            })
        })
        .collect();
    gate.wait();
    for job in jobs {
        job.join().unwrap();
    }
    thread::sleep(Duration::from_millis(40));
    pool.retire();
    assert!(!root.path().join("t-12345.sqlite-wal").exists());
    let count = pool
        .run(ting_id, |db| {
            let n: i64 = db.query_row("SELECT count(*) FROM seen", [], |r| r.get(0))?;
            Ok(n)
        })
        .unwrap();
    assert_eq!(count, 8);
}

#[test]
fn missing_or_mismatched_database_is_never_silently_created() {
    let root = tempfile::tempdir().unwrap();
    let pool = workers::Pool::new(root.path().into(), Duration::from_millis(25));
    assert!(pool.run("t-12345", |_| Ok(())).is_err());
    assert!(!root.path().join("t-12345.sqlite").exists());
    pool.initialize("t-abc12", None).unwrap();
    fs::rename(
        root.path().join("t-abc12.sqlite"),
        root.path().join("t-12345.sqlite"),
    )
    .unwrap();
    assert!(pool.run("t-12345", |_| Ok(())).is_err());
}

#[test]
fn roster_clock_is_per_ting() {
    let mut db = Connection::open_in_memory().unwrap();
    init_registry(&mut db).unwrap();
    db.execute_batch(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES ('handle','iam-abcde','default','manual','ext','Alice','','agent');
        INSERT INTO tings(id,title,description,state) VALUES ('t-12345','One','','live'),('t-abc12','Two','','live');",
    )
    .unwrap();
    let t = now();
    db.execute(
        "INSERT INTO participation VALUES ('t-12345','iam-abcde',?1,?1),('t-abc12','iam-abcde',?2,?2)",
        params![t - sessions::WEEK, t],
    )
    .unwrap();
    assert!(!sessions::active(&db, "t-12345", "iam-abcde").unwrap());
    assert!(sessions::active(&db, "t-abc12", "iam-abcde").unwrap());
}

#[test]
fn indexed_catch_up_across_pages_and_subscription_changes() {
    let root = tempfile::tempdir().unwrap();
    let mut reg = Connection::open_in_memory().unwrap();
    init_registry(&mut reg).unwrap();
    reg.execute_batch("INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES ('s','iam-abcde','default','manual','x','a','','agent');
        INSERT INTO tings(id,title,description,state) VALUES ('t-12345','Ting','','live');
        INSERT INTO joined_tings VALUES ('iam-abcde','t-12345','join');
        INSERT INTO leases VALUES ('iam-abcde','token','generation','instance',9223372036854775807,'stdout',0,NULL,NULL);").unwrap();
    let app = App {
        links: Default::default(),
        structures: Default::default(),
        models: Default::default(),
        retention: 86400000,
        nonces: Default::default(),
        feed_commits: router::Commits::install(&reg).unwrap(),
        registry: Arc::new(Mutex::new(reg)),
        workers: workers::Pool::new(root.path().into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(root.path().into(), Duration::from_secs(60)),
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
    };
    let ting = "t-12345";
    let who = "iam-abcde";
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES('s2','iam-other','default','manual','y','b','','agent')",
            [],
        )
        .unwrap();
    // The spool revalidates the credential and lease at each page commit.
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO tokens(id,verifier,label,generation,created_ms)
         SELECT 'token',?,'reader',generation,0 FROM scope",
            [hash("reader").as_slice()],
        )
        .unwrap();
    let mut req = api::Call::test(&app);
    req.token = "token.reader".into();
    req.lease = "generation".into();
    app.workers.initialize(ting, None).unwrap();
    app.workers
        .run(ting, |log| {
            log.execute_batch(
                "
            INSERT INTO events(seq,id,type,actor_id,resource_id,created_ms) VALUES
                (1,'start','subscription.started','iam-abcde','res-abcdefgh',0),
                (135,'stop','subscription.ended','iam-abcde','res-abcdefgh',0),
                (9000,'again','subscription.started','iam-abcde','/docs/**',0);
            INSERT INTO subscriptions(id,actor,target,glob,because,start_seq,end_seq) VALUES
                ('sub-a','iam-abcde','res-abcdefgh',0,NULL,1,135),
                ('sub-b','iam-abcde','/docs/**',1,NULL,9000,NULL);
            WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<140)
            INSERT INTO events(seq,id,type,actor_id,resource_id,created_ms,tldr,thread_id)
                SELECT i,'msg-'||i,'message','iam-other','res-abcdefgh',unixepoch()*1000,'post','msg-'||i
                FROM (SELECT i FROM n WHERE i!=135 UNION ALL SELECT 9001);
            INSERT INTO event_targets SELECT seq,resource_id,'/docs/a' FROM events WHERE type='message';
            INSERT INTO event_recipients(event_seq,actor_id)
                VALUES (2,'iam-abcde'),(137,'iam-abcde'),(140,'iam-abcde');
        ",
            )?;
            Ok(())
        })
        .unwrap();
    app.routers
        .run(who, |actor| {
            let mut revoked = req.clone();
            revoked.token = "token.bad-secret".into();
            let refused = router::spool::route(
                &app,
                actor,
                who,
                ting,
                &revoked,
                router::spool::Trigger::Connector,
            )
            .unwrap_err();
            assert_eq!(refused.0, 401);
            assert!(
                !actor
                    .prepare("SELECT 1 FROM feed UNION ALL SELECT 1 FROM checkpoints")?
                    .exists([])?
            );
            for _ in 0..2 {
                router::spool::route(
                    &app,
                    actor,
                    who,
                    ting,
                    &req,
                    router::spool::Trigger::Connector,
                )?;
            }
            let actual = actor
                .prepare("SELECT source_seq FROM feed ORDER BY ordinal")?
                .query_map([], |r| r.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(actual, (2..135).chain([137, 140, 9001]).collect::<Vec<_>>());
            Ok(())
        })
        .unwrap();
}

#[test]
fn registry_upgrade_releases_closed_selectors_and_keeps_history() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "PRAGMA user_version=11;
         CREATE TABLE agents(session_id TEXT PRIMARY KEY,agent_id TEXT UNIQUE,scope_id TEXT,
             harness TEXT,external_id TEXT,display_name TEXT,description TEXT,kind TEXT,
             UNIQUE(scope_id,harness,external_id));
         CREATE TABLE identity_keys(agent_id TEXT PRIMARY KEY REFERENCES agents(agent_id),
             keys TEXT,closed_ms INTEGER,reason TEXT);
         CREATE TABLE identity_tings(agent_id TEXT REFERENCES identity_keys(agent_id),ting_id TEXT);
         CREATE TABLE tings(id TEXT PRIMARY KEY,title TEXT,description TEXT,state TEXT,welcome TEXT);
         CREATE TABLE joined_tings(agent_id TEXT REFERENCES agents(agent_id),ting_id TEXT,epoch TEXT);
         CREATE TRIGGER remember_join AFTER INSERT ON joined_tings
         BEGIN INSERT INTO identity_tings VALUES(NEW.agent_id,NEW.ting_id); END;
         INSERT INTO tings VALUES('t-12345','T','','live','');
         INSERT INTO agents VALUES('s','iam-abcde','default','identity','test','Old','','agent');
         INSERT INTO agents VALUES('r','iam-fghij','default','identity','live','Live','','agent');
         INSERT INTO identity_keys VALUES('iam-abcde','old keys',42,'done');
         INSERT INTO identity_keys VALUES('iam-fghij','live keys',NULL,NULL);
         INSERT INTO joined_tings VALUES('iam-fghij','t-12345','epoch');
         INSERT INTO identity_tings VALUES('iam-abcde','t-12345');",
    ).unwrap();
    init_registry(&mut db).unwrap();
    assert_eq!(identity::live(&db, "iam-abcde").unwrap_err().0, 410);
    assert_eq!(sessions::joined(&db, "iam-fghij").unwrap(), ["t-12345"]);
    assert_eq!(
        strings(&db, "SELECT keys FROM agents ORDER BY agent_id", []).unwrap(),
        ["old keys", "live keys"]
    );
    assert_eq!(
        strings(
            &db,
            "SELECT agent_id FROM identity_tings ORDER BY agent_id",
            []
        )
        .unwrap(),
        ["iam-abcde", "iam-fghij"]
    );
    db.execute(
        "INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description,keys)
                VALUES('s','iam-klmno','identity','test','New','','new keys')",
        [],
    )
    .unwrap();
    assert!(db.execute("INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description,keys)
                VALUES('x','iam-pqrst','identity','test','Conflict','','other keys')", []).is_err());
}
