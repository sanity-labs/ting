use super::*;
use std::sync::Barrier;
use std::thread;

#[test]
fn generated_ids_and_references() {
    for (prefix, n) in [("uu", 5), ("iam-", 5), ("msg-", 12)] {
        assert!(valid(&id(prefix, n), prefix, n));
    }
    for bad in ["uu../../tmp", "uu1234.", "uu1234A", "uu1234", "uu123456"] {
        assert!(!valid(bad, "uu", 5));
    }
    assert!(check_text(&"🌱".repeat(1024), 1024, "TLDR").is_ok());
    assert!(check_text(&"é".repeat(1025), 1024, "TLDR").is_err());
    assert!(check_text(" \n ", 1024, "TLDR").is_err());
}

#[test]
fn concurrent_cold_start_and_idle_retirement() {
    let root = tempfile::tempdir().unwrap();
    let pool = workers::Pool::new(root.path().into(), Duration::from_millis(25));
    let uu = "uu12345";
    pool.initialize(uu, None).unwrap();
    let gate = Arc::new(Barrier::new(9));
    let jobs: Vec<_> = (0..8)
        .map(|_| {
            let pool = pool.clone();
            let gate = gate.clone();
            thread::spawn(move || {
                gate.wait();
                pool.run(uu, |db| {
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
    assert!(!root.path().join("uu12345.sqlite-wal").exists());
    let count = pool
        .run(uu, |db| {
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
    assert!(pool.run("uu12345", |_| Ok(())).is_err());
    assert!(!root.path().join("uu12345.sqlite").exists());
    pool.initialize("uuabc12", None).unwrap();
    fs::rename(
        root.path().join("uuabc12.sqlite"),
        root.path().join("uu12345.sqlite"),
    )
    .unwrap();
    assert!(pool.run("uu12345", |_| Ok(())).is_err());
}

#[test]
fn roster_clock_is_per_nuum() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("registry.sql")).unwrap();
    db.execute_batch(
        "INSERT INTO agents VALUES ('handle','iam-abcde','default','manual','ext','Alice','','agent');
        INSERT INTO nuums(id,title,description,state) VALUES ('uu12345','One','','live'),('uuabc12','Two','','live');",
    )
    .unwrap();
    let t = now();
    db.execute(
        "INSERT INTO participation VALUES ('uu12345','iam-abcde',?1,?1),('uuabc12','iam-abcde',?2,?2)",
        params![t - sessions::WEEK, t],
    )
    .unwrap();
    assert!(!sessions::active(&db, "uu12345", "iam-abcde").unwrap());
    assert!(sessions::active(&db, "uuabc12", "iam-abcde").unwrap());
}

#[test]
fn indexed_catch_up_across_pages_and_subscription_changes() {
    let root = tempfile::tempdir().unwrap();
    let reg = Connection::open_in_memory().unwrap();
    reg.execute_batch(include_str!("registry.sql")).unwrap();
    reg.execute_batch("INSERT INTO agents VALUES ('s','iam-abcde','default','manual','x','a','','agent');
        INSERT INTO nuums(id,title,description,state) VALUES ('uu12345','Space','','live');
        INSERT INTO joined_nuums VALUES ('iam-abcde','uu12345','join');
        INSERT INTO leases VALUES ('iam-abcde','token','generation','instance',9223372036854775807,'stdout',0,NULL,NULL);").unwrap();
    let app = App {
        retention: 86400000,
        registry: Arc::new(Mutex::new(reg)),
        workers: workers::Pool::new(root.path().into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(root.path().into(), Duration::from_secs(60)),
        admin: [0; 32],
        live: Default::default(),
        waits: Default::default(),
        transfers: Default::default(),
        dispatch: Arc::new(Semaphore::new(1)),
    };
    let space = "uu12345";
    let who = "iam-abcde";
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO agents VALUES('s2','iam-other','default','manual','y','b','','agent')",
            [],
        )
        .unwrap();
    let req = api::Call::test(&app);
    app.workers.initialize(space, None).unwrap();
    app.workers
        .run(space, |log| {
            log.execute_batch(
                "
            INSERT INTO events(seq,id,type,actor_id,resource_id,created_ms) VALUES
                (1,'start','subscription.started','iam-abcde','res-abcdefgh',0),
                (135,'stop','subscription.ended','iam-abcde','res-abcdefgh',0),
                (9000,'again','subscription.started','iam-abcde','/docs/**',0);
            INSERT INTO subscriptions VALUES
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
            for _ in 0..2 {
                router::spool::route(
                    &app,
                    actor,
                    who,
                    space,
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
