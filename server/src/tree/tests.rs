use super::*;
use ting_skills::resources::{History, Range};

pub(super) const TING_ID: &str = "t-12345";
pub(super) const A: &str = "iam-abcde";
pub(super) fn setup() -> (tempfile::TempDir, App, Call) {
    let root = tempfile::tempdir().unwrap();
    let mut reg = Connection::open_in_memory().unwrap();
    init_registry(&mut reg).unwrap();
    reg.execute_batch(
        "
        INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES ('s','iam-abcde','default','identity','test','Alice','','agent');
        INSERT INTO tings(id,title,description,state) VALUES ('t-12345','Ting','','live');
        INSERT INTO joined_tings VALUES ('iam-abcde','t-12345','join');
    ",
    )
    .unwrap();
    reg.execute(
        "INSERT INTO tokens VALUES('key',?,'user',0,0,NULL)",
        [hash("test").as_slice()],
    )
    .unwrap();
    let app = App {
        links: Default::default(),
        structures: Default::default(),
        models: Default::default(),
        nonces: Default::default(),
        feed_commits: router::Commits::install(&reg).unwrap(),
        registry: Arc::new(Mutex::new(reg)),
        admin: [0; 32],
        retention: 86400000,
        workers: workers::Pool::new(root.path().into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(root.path().into(), Duration::from_secs(60)),
        live: Default::default(),
        live_connections: Default::default(),
        waits: Default::default(),
        transfers: Default::default(),
        automations: Default::default(),
        manual_scans: Arc::new(Semaphore::new(4)),
        shells: Arc::new(Semaphore::new(8)),
        dispatch: Arc::new(Semaphore::new(4)),
        shutdown: Default::default(),
    };
    app.workers.initialize(TING_ID, Some(A)).unwrap();
    let mut req = Call::test(&app);
    req.token = "key.test".into();
    req.identity = "test".into();
    (root, app, req)
}
pub(super) fn commit(t: &mut Tree, r: &Call) -> Result {
    t.finish(r, json!({}))
}

#[test]
fn snapshot_and_conflicting_message() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut initial = open();
    initial.put("/a", b"before").unwrap();
    initial.put("/b", b"before").unwrap();
    commit(&mut initial, &r).unwrap();
    let mut reader = open();
    let mut net_zero = open();
    let mut sender = open();
    for p in ["/a", "/b"] {
        sender.node(p).unwrap();
    }
    sender
        .post(vec!["/a".into()], "summary".into(), None, None)
        .unwrap();
    let mut writer = open();
    writer.put("/a", b"after").unwrap();
    writer.put("/b", b"after").unwrap();
    commit(&mut writer, &r).unwrap();
    let a = reader.node("/a").unwrap();
    assert_eq!(reader.content(&a).unwrap(), b"before");
    assert!(commit(&mut reader, &r).unwrap()["commit"].is_null());
    net_zero.put("/a", b"before").unwrap();
    assert!(commit(&mut net_zero, &r).unwrap()["commit"].is_null());
    let err = commit(&mut sender, &r).unwrap_err();
    assert_eq!(err.0, 409);
    assert!(err.2.contains("/a") && err.2.contains("/b"));
    assert!(
        strings(&open().db, "SELECT id FROM events WHERE type='message'", [])
            .unwrap()
            .is_empty()
    );
}
#[test]
fn independent_edits_and_phantoms() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let (mut left, mut right, mut search, mut listing, mut race) =
        (open(), open(), open(), open(), open());
    assert!(race.get("/x").unwrap().is_none());
    listing.children("/").unwrap();
    search
        .action(Action::Search(Box::new(Search {
            terms: vec!["hello".into()],
            ..Default::default()
        })))
        .unwrap();
    left.put("/x", b"hello").unwrap();
    right.put("/y", b"independent").unwrap();
    commit(&mut left, &r).unwrap();
    commit(&mut right, &r).unwrap();
    for stale in [&mut search, &mut listing, &mut race] {
        stale.put("/result", b"based on obsolete input").unwrap();
        assert_eq!(commit(stale, &r).unwrap_err().0, 409);
    }
    assert!(open().get("/result").unwrap().is_none());
}
#[test]
fn revoked_while_staged() {
    let (_dir, app, r) = setup();
    let mut t = Tree::open(&app, &r, TING_ID, A, false).unwrap();
    t.put("/secret", b"x").unwrap();
    app.db()
        .unwrap()
        .execute("UPDATE tokens SET revoked_ms=1", [])
        .unwrap();
    assert_eq!(commit(&mut t, &r).unwrap_err().0, 401);
    assert!(t.original("/secret").unwrap().is_none());
}

#[tokio::test]
async fn failed_shell_rechecks_access_before_returning_output() {
    let (_dir, app, mut req) = setup();
    let tree = Tree::open(&app, &req, TING_ID, A, true).unwrap();
    req.body = json!({"script":"ting --json messages; exit 1"});
    app.db()
        .unwrap()
        .execute("UPDATE tokens SET revoked_ms=1", [])
        .unwrap();
    let result = tokio::task::spawn_blocking(move || shell::run(tree, &req))
        .await
        .unwrap();
    assert_eq!(result.unwrap_err().0, 401);
}

#[test]
fn expired_history_never_reuses_identity() {
    let (_dir, mut app, r) = setup();
    app.retention = 0;
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut t = open();
    t.put("/a", b"old").unwrap();
    commit(&mut t, &r).unwrap();
    let mut t = open();
    let id = t.node("/a").unwrap().id;
    t.stage("/a", None).unwrap();
    commit(&mut t, &r).unwrap();
    let mut t = open();
    t.put("/a", b"new").unwrap();
    commit(&mut t, &r).unwrap();
    let mut t = open();
    assert_ne!(id, t.node("/a").unwrap().id);
    assert!(
        t.action(Action::History {
            query: None,
            target: Some(id.clone()),
            revision: Some(1)
        })
        .is_err()
    );
    assert_eq!(
        t.action(Action::History {
            query: None,
            target: Some(id),
            revision: None
        })
        .unwrap()["deleted"],
        true
    );
}

#[test]
fn expiry_preserves_bounds_and_never_substitutes_newer_text() {
    let (_dir, mut app, r) = setup();
    app.retention = 0;
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut t = open();
    t.put("/a", b"original").unwrap();
    commit(&mut t, &r).unwrap();
    let mut t = open();
    t.put("/a", b"later").unwrap();
    commit(&mut t, &r).unwrap();
    let mut t = open();
    let range = Range {
        glob: "/**".into(),
        since: 1,
        until: None,
    };
    let items = t.review(History::Changed(range.clone())).unwrap();
    assert_eq!(items["items"][0]["change"], "M");
    assert_eq!(items["until"], 2);
    for q in [
        History::Diff(range),
        History::Show {
            target: "/a".into(),
            at: 1,
        },
    ] {
        assert!(t.review(q).unwrap_err().2.contains("expired"));
    }
    let fresh = Range {
        glob: "/**".into(),
        since: 0,
        until: None,
    };
    assert!(
        t.review(History::Diff(fresh)).unwrap()["diff"]
            .as_str()
            .unwrap()
            .contains("+later")
    );
}

#[test]
fn concurrent_reviews_and_replacements() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, TING_ID, A, false).unwrap();
    let mut seed = open();
    seed.put("/old", b"a").unwrap();
    seed.put("/new", b"b").unwrap();
    commit(&mut seed, &r).unwrap();
    let mut reader = open();
    let mut pinned = open();
    let mut latest = open();
    let mut watched = open();
    watched.node("/old").unwrap();
    let mut writer = open();
    let moved = writer.node("/old").unwrap();
    writer.stage("/old", None).unwrap();
    writer.stage("/new", Some(moved.clone())).unwrap();
    commit(&mut writer, &r).unwrap();
    let query = |until| {
        History::Changed(Range {
            glob: "/new".into(),
            since: 0,
            until,
        })
    };
    assert_eq!(reader.review(query(None)).unwrap()["until"], 1);
    commit(&mut reader, &r).unwrap();
    latest.review(query(None)).unwrap();
    for t in [&mut watched, &mut latest] {
        t.put("/report", b"stale").unwrap();
        assert_eq!(commit(t, &r).unwrap_err().0, 409);
    }
    pinned.review(query(Some(1))).unwrap();
    pinned.put("/report", b"pinned").unwrap();
    assert_eq!(commit(&mut pinned, &r).unwrap()["version"], 3);
    let mut t = open();
    let changes = t
        .review(History::Changed(Range {
            glob: "/new".into(),
            since: 1,
            until: Some(2),
        }))
        .unwrap();
    assert_eq!(changes["items"][0]["change"], "D");
    assert_eq!(changes["items"][1]["change"], "R");
    assert_eq!(changes["items"][1]["id"], moved.id);
    assert_eq!(
        t.review(History::Show {
            target: "/new".into(),
            at: 1
        })
        .unwrap()["content"],
        "b"
    );
    assert_eq!(
        t.review(History::Show {
            target: "/new".into(),
            at: 2
        })
        .unwrap()["content"],
        "a"
    );
}

#[test]
fn blob_collection_waits_for_readers_and_last_retained_copy() {
    let (_dir, mut app, req) = setup();
    app.retention = 0;
    let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
    let collect = || app.transfers.collect(&app.workers, TING_ID).unwrap();
    let raw = vec![b'a'; FILE + 1];
    let mut seed = open();
    seed.put("/a", &raw).unwrap();
    commit(&mut seed, &req).unwrap();
    drop(seed);
    let path = app.workers.dir.join(TING_ID).join("blobs");
    let count = || {
        fs::read_dir(&path)
            .unwrap()
            .map(|d| fs::read_dir(d.unwrap().path()).unwrap().count())
            .sum::<usize>()
    };
    let mut t = open();
    t.copy("/a", "/copy", false).unwrap();
    t.put("/a", b"inline").unwrap();
    commit(&mut t, &req).unwrap();
    drop(t);
    collect();
    assert_eq!(count(), 1);
    let mut reader = open();
    let old = reader.node("/copy").unwrap();
    let mut t = open();
    t.stage("/copy", None).unwrap();
    commit(&mut t, &req).unwrap();
    drop(t);
    collect();
    assert_eq!(reader.content(&old).unwrap(), raw);
    drop(reader);
    collect();
    assert_eq!(count(), 0);
}

#[test]
fn classification_across_chunks_and_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    for bytes in [
        vec![],
        vec![b'x'; FILE - 1],
        vec![b'x'; FILE],
        vec![b'x'; FILE + 1],
        "ø🙂".as_bytes().repeat(12000),
        vec![b'a', 0, b'b'],
        vec![0xf0, 0x90],
        vec![0xc2, 0xc2],
    ] {
        let mut spool = blob::Spool::default();
        for chunk in bytes.chunks(5) {
            spool.append(dir.path(), chunk).unwrap();
        }
        let f = spool.finish(dir.path()).unwrap();
        let expected = FileData::new(&bytes);
        assert_eq!(f.digest, expected.digest);
        assert_eq!(f.binary, expected.binary);
        assert_eq!(f.data.is_none(), expected.blob());
        assert_eq!(f.read(dir.path()).unwrap(), bytes);
    }
}

#[tokio::test]
async fn segmented_reads_pin_versions_and_share_the_read_budget() {
    use bashkit::FileSystem;
    let (_dir, app, req) = setup();
    let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
    let mut seed = open();
    seed.put("/log", &vec![b'a'; FILE + 1]).unwrap();
    seed.put("/inline", b"abc").unwrap();
    commit(&mut seed, &req).unwrap();
    let fs = vfs::Fs(Arc::new(Mutex::new(open())));
    let log = Path::new("/log");
    let mut old = fs.open_read(log).await.unwrap().unwrap();
    assert!(old.is_text());
    assert_eq!(old.size(), FILE as u64 + 1);
    fs.rename(log, Path::new("/saved")).await.unwrap();
    fs.write_file(log, b"new").await.unwrap();
    let mut new = fs.open_read(log).await.unwrap().unwrap();
    fs.write_file(log, b"later").await.unwrap();
    assert_eq!(fs.0.lock().unwrap().reads, 0);
    let mut buf = [0; 3];
    assert_eq!(old.read_at(FILE as u64, &mut buf).await.unwrap(), 1);
    assert_eq!(buf[0], b'a');
    assert_eq!(new.read_at(0, &mut buf).await.unwrap(), 3);
    assert_eq!(&buf, b"new");
    assert_eq!(fs.read_file(Path::new("/inline")).await.unwrap(), b"abc");
    assert_eq!(fs.0.lock().unwrap().reads, 7);

    fs.0.lock().unwrap().reads = 32 * 1024 * 1024 - 2;
    assert_eq!(new.read_at(0, &mut buf).await.unwrap(), 2);
    assert_eq!(new.read_at(3, &mut buf).await.unwrap(), 0);
    assert_eq!(new.read_at(0, &mut []).await.unwrap(), 0);
    assert!(old.read_at(0, &mut buf).await.is_err());
    let err = commit(&mut fs.0.lock().unwrap(), &req).unwrap_err();
    assert!(err.2.contains("read budget"));
    assert!(open().get("/saved").unwrap().is_none());
}

#[tokio::test]
async fn shell_reads_only_requested_blocks_and_observes_the_source() {
    let (_dir, app, req) = setup();
    let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
    let mut seed = open();
    let mut data = b"first\n".to_vec();
    data.extend(b"line\n".repeat(40000));
    data.extend(b"last");
    seed.put("/log", &data).unwrap();
    commit(&mut seed, &req).unwrap();

    let fs = vfs::Fs(Arc::new(Mutex::new(open())));
    let mut bash = shell::interpreter(&fs);
    let r = bash.exec("tail -c 1 /log").await.unwrap();
    assert_eq!(r.stdout.as_bytes(), b"t");
    assert_eq!(fs.0.lock().unwrap().reads, 1);
    let r = bash
        .exec("rg -q first /log && tail -n 1 < /log")
        .await
        .unwrap();
    assert_eq!(r.stdout.as_bytes(), b"last");
    assert_eq!(fs.0.lock().unwrap().reads, 1 + 2 * 65536);

    let mut writer = open();
    writer.put("/log", b"new").unwrap();
    commit(&mut writer, &req).unwrap();
    assert_eq!(bash.exec("echo stale >/report").await.unwrap().exit_code, 0);
    assert_eq!(commit(&mut fs.0.lock().unwrap(), &req).unwrap_err().0, 409);
    assert!(open().get("/report").unwrap().is_none());
}

#[tokio::test]
async fn segmented_storage_failures_prevent_commit() {
    use bashkit::FileSystem;
    let (_dir, app, req) = setup();
    let open = || Tree::open(&app, &req, TING_ID, A, false).unwrap();
    let mut seed = open();
    seed.put("/log", &vec![b'a'; FILE + 1]).unwrap();
    commit(&mut seed, &req).unwrap();
    let digest = open().node("/log").unwrap().file.unwrap().digest;
    let blob = seed
        .blob_dir()
        .join("blobs")
        .join(&digest[..2])
        .join(digest);
    let fs = vfs::Fs(Arc::new(Mutex::new(open())));
    let log = Path::new("/log");
    let mut reader = fs.open_read(log).await.unwrap().unwrap();
    fs.write_file(Path::new("/report"), b"partial")
        .await
        .unwrap();
    fs::write(&blob, b"short").unwrap();
    assert!(reader.read_at(0, &mut [0; 20]).await.is_err());
    assert!(commit(&mut fs.0.lock().unwrap(), &req).is_err());
    assert!(open().get("/report").unwrap().is_none());

    let fs = vfs::Fs(Arc::new(Mutex::new(open())));
    assert!(fs.open_read(log).await.is_err());
    assert!(fs.0.lock().unwrap().failed.is_some());
}
