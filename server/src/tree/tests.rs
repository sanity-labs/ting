use super::*;

const UU: &str = "uu12345";
const A: &str = "iam-abcde";
fn setup() -> (tempfile::TempDir, App, Call) {
    let root = tempfile::tempdir().unwrap();
    let reg = Connection::open_in_memory().unwrap();
    reg.execute_batch(include_str!("../registry.sql")).unwrap();
    reg.execute_batch(
        "
        INSERT INTO agents VALUES ('s','iam-abcde','default','identity','test','Alice','','agent');
        INSERT INTO nuums VALUES ('uu12345','Space','','live');
        INSERT INTO joined_nuums VALUES ('iam-abcde','uu12345','join');
    ",
    )
    .unwrap();
    reg.execute(
        "INSERT INTO tokens VALUES('key',?,'user',0,0,NULL)",
        [hash("test").as_slice()],
    )
    .unwrap();
    let app = App {
        registry: Arc::new(Mutex::new(reg)),
        admin: [0; 32],
        retention: 86400000,
        workers: workers::Pool::new(root.path().into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(root.path().into(), Duration::from_secs(60)),
        waits: Default::default(),
        dispatch: Arc::new(Semaphore::new(4)),
    };
    app.workers.initialize(UU, Some(A)).unwrap();
    let mut req = Call::test(&app);
    req.token = "key.test".into();
    req.identity = "test".into();
    (root, app, req)
}
fn commit(t: &mut Tree, r: &Call) -> Result {
    t.finish(r, json!({}))
}

#[test]
fn snapshot_and_conflicting_message() {
    let (_dir, app, r) = setup();
    let open = || Tree::open(&app, &r, UU, A, false).unwrap();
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
    let open = || Tree::open(&app, &r, UU, A, false).unwrap();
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
    let mut t = Tree::open(&app, &r, UU, A, false).unwrap();
    t.put("/secret", b"x").unwrap();
    app.db()
        .unwrap()
        .execute("UPDATE tokens SET revoked_ms=1", [])
        .unwrap();
    assert_eq!(commit(&mut t, &r).unwrap_err().0, 401);
    assert!(t.original("/secret").unwrap().is_none());
}

#[test]
fn expired_history_never_reuses_identity() {
    let (_dir, mut app, r) = setup();
    app.retention = 0;
    let open = || Tree::open(&app, &r, UU, A, false).unwrap();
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
            target: id.clone(),
            revision: Some(1)
        })
        .is_err()
    );
    assert_eq!(
        t.action(Action::History {
            target: id,
            revision: None
        })
        .unwrap()["deleted"],
        true
    );
}
