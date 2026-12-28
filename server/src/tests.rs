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
    pool.initialize(uu).unwrap();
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
                    Ok(thread::current().id())
                })
                .unwrap()
            })
        })
        .collect();
    gate.wait();
    let workers: Vec<_> = jobs.into_iter().map(|j| j.join().unwrap()).collect();
    assert!(workers.iter().all(|w| *w == workers[0]));
    for _ in 0..100 {
        if !root.path().join("uu12345.sqlite-wal").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let (worker, count) = pool
        .run(uu, |db| {
            let n: i64 = db.query_row("SELECT count(*) FROM seen", [], |r| r.get(0))?;
            Ok((thread::current().id(), n))
        })
        .unwrap();
    assert_ne!(workers[0], worker);
    assert_eq!(count, 8);
}

#[test]
fn missing_or_mismatched_database_is_never_silently_created() {
    let root = tempfile::tempdir().unwrap();
    let pool = workers::Pool::new(root.path().into(), Duration::from_millis(25));
    assert!(pool.run("uu12345", |_| Ok(())).is_err());
    assert!(!root.path().join("uu12345.sqlite").exists());
    pool.initialize("uuabc12").unwrap();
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
        INSERT INTO nuums VALUES ('uu12345','One','','live'),('uuabc12','Two','','live');",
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
