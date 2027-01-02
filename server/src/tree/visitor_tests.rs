use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use service::{GuestProfile, Projection, Visitor};
use tests::{A, TING_ID, setup};

const GUEST: &str = "iam-guest";
fn link(app: &App) -> (String, Visitor, GuestProfile) {
    let home = STANDARD.encode([1; 32]);
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO peer_links VALUES('link',?,?,0,NULL)",
            params![TING_ID, home],
        )
        .unwrap();
    (
        home,
        Visitor {
            link: "link".into(),
            ting: TING_ID.into(),
            actor: GUEST.into(),
            keys: format!("{} {}", STANDARD.encode([2; 32]), STANDARD.encode([3; 32])),
            generation: 1,
            grant: Projection {
                read: true,
                write: true,
                send: true,
                subscriptions: true,
                users: policy::Selector::All,
                expires_ms: None,
                credential_tag: "stable-test-tag".into(),
            },
        },
        GuestProfile {
            name: "Visitor".into(),
            description: "".into(),
            kind: "agent".into(),
            commands: None,
            state: None,
        },
    )
}

#[test]
fn origin_binding_rechecks_receipts_and_fences_staged_writes() {
    let (_root, app, _) = setup();
    let (home, mut v, p) = link(&app);
    let deadline = now() + 60_000;
    let join = |v: &Visitor, on: bool| service::membership(&app, &home, v, &p, on, deadline);
    let admit = |v: &Visitor| TingCall::attested(&app.db().unwrap(), &home, v, deadline);
    assert!(admit(&v).is_err());
    let mut collision = v.clone();
    collision.actor = A.into();
    assert_eq!(join(&collision, true).unwrap_err().0, 409);
    join(&v, true).unwrap();
    join(&v, true).unwrap();
    let call = admit(&v).unwrap();
    let mut wrong = v.clone();
    wrong.keys = format!("{} {}", STANDARD.encode([4; 32]), STANDARD.encode([3; 32]));
    assert_eq!(join(&wrong, true).unwrap_err().0, 409);
    assert!(admit(&wrong).is_err());
    let files = json!({"changes":[{"op":"put","path":"/peer","content":"hello"}]});
    let original = call.execute(&app, Kind::Files, &files, "key").unwrap();
    assert_eq!(
        call.execute(&app, Kind::Files, &files, "key").unwrap(),
        original
    );
    let mut reader = v.clone();
    reader.grant.write = false;
    assert!(
        admit(&reader)
            .unwrap()
            .execute(&app, Kind::Files, &files, "key")
            .is_err()
    );
    let query = query::parse(
        json!({"type":"resource","ting":TING_ID,"path":"/peer","include":["content"]}),
    )
    .unwrap();
    let page = call
        .views(&app, &[(&query, None)])
        .unwrap()
        .remove(0)
        .unwrap();
    assert_eq!(page.items[0]["content"], "hello");
    let alt = query::parse(json!({"type":"messages","ting":"t-other"})).unwrap();
    assert!(call.views(&app, &[(&alt, None)]).is_err());
    let mut staged = Tree::admitted(&app, &call, false).unwrap();
    staged.put("/late", b"no").unwrap();
    let body = json!({});
    let op = Work {
        body: &body,
        key: "",
        digest: None,
        transfer_commit: false,
        wait: None,
    };
    let old = v.clone();
    v.generation += 1;
    join(&v, false).unwrap();
    assert!(
        staged
            .commit(commit::Origin::Request(&op), json!({}))
            .is_err()
    );
    assert!(join(&old, true).is_err());
    assert!(call.execute(&app, Kind::Files, &files, "key").is_err());
    assert!(!app.routers.exists(GUEST).unwrap());
    assert!(
        !app.workers
            .run(TING_ID, |db| Ok(db
                .prepare("SELECT 1 FROM resources WHERE path='/late'")?
                .exists([])?))
            .unwrap()
    );
    v.generation += 1;
    join(&v, true).unwrap();
    assert!(admit(&old).is_err());
    let new = admit(&v).unwrap();
    app.db()
        .unwrap()
        .execute("UPDATE peer_links SET revoked_ms=1", [])
        .unwrap();
    assert!(new.check(&app.db().unwrap()).is_err());
}

#[tokio::test]
async fn visitor_exec_keeps_origin_actor_and_private_feed_scoped() {
    let (_root, app, _) = setup();
    let (home, v, p) = link(&app);
    let deadline = now() + 60_000;
    service::membership(&app, &home, &v, &p, true, deadline).unwrap();
    app.db().unwrap().execute_batch("INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description) VALUES ('outside','iam-away1','identity','private','Outside Name','private profile')").unwrap();
    let call = TingCall::attested(&app.db().unwrap(), &home, &v, deadline).unwrap();
    tokio::task::spawn_blocking(move || {
        let run = |script: &str| {
            call.execute(&app, Kind::Exec, &json!({"script":script}), "")
                .unwrap()
        };
        let names = run("ls /.actors");
        assert!(names["stdout"].as_str().unwrap().contains(GUEST));
        assert!(!names["stdout"].as_str().unwrap().contains("away1"));
        assert_ne!(run("cat /.actors/iam-away1")["exit_code"], 0);
        assert_ne!(run("ting feed")["exit_code"], 0);
        assert!(!app.routers.exists(GUEST).unwrap());
    })
    .await
    .unwrap();
}

#[test]
fn local_permission_and_input_errors_precede_join_error() {
    let (_root, app, mut req) = setup();
    app.db()
        .unwrap()
        .execute("DELETE FROM joined_tings", [])
        .unwrap();
    req.body = json!({"read_only":"bad"});
    req.auth.policy.actions = Default::default();
    let err = service::local_execute(&app, &req, TING_ID, Kind::Exec).unwrap_err();
    assert_eq!(err.0, 403);
    assert!(!err.2.contains("join"));
    req.auth.policy.actions = policy::Selector::All;
    assert!(
        service::local_execute(&app, &req, TING_ID, Kind::Exec)
            .unwrap_err()
            .2
            .contains("boolean")
    );
    req.body = json!({});
    assert!(
        service::local_execute(&app, &req, TING_ID, Kind::Messages)
            .unwrap_err()
            .2
            .contains("Idempotency-Key")
    );
    let err = service::local_execute(&app, &req, TING_ID, Kind::Exec).unwrap_err();
    assert_eq!(err.0, 403);
    assert!(err.2.contains("Run ting join"));
}
