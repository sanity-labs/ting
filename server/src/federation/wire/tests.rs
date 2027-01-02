use super::*;
use crate::service::in_process::{catalog, node};
use frame::{BOOTSTRAP, Frame, PINNED, REPLY, pubid};
use serde_json::json;

const TOKEN: &str = "tok-aaaaaaaaaaaaaaaa.wire-test";
const TING: &str = "t-other";
fn test_key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
}

#[test]
fn only_origins_and_literal_loopback_can_be_endpoints() {
    for bad in [
        "http://localhost",
        "http://example.com",
        "http://192.0.2.1",
        "http://127.1",
        "http://2130706433",
        "http://0177.0.0.1",
        "https://a:b@h",
        "https://@h",
        "https://h?",
        "https://h/#",
        "https://h/a/../",
        "https://h/%2f",
        "https://h\\path",
        "ftp://h",
        "https:///",
        "https://h:100000",
        " https://h",
    ] {
        assert!(url(bad).is_err(), "accepted {bad}");
    }
    assert_eq!(url("http://[::1]:7654/").unwrap(), "http://[::1]:7654");
    assert_eq!(url("http://127.0.0.1/").unwrap(), "http://127.0.0.1");
    assert_eq!(
        url("https://TING.example:443/").unwrap(),
        "https://ting.example"
    );
}

#[test]
fn ssh_policy_is_exact_and_can_disable_saved_destinations() {
    let check = |entries: &[&str], dest: &str| {
        let peers =
            SshPeers::parse(&entries.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        peers
            .check(crate::ssh_target::Target::parse(dest).unwrap())
            .is_ok()
    };
    assert_eq!(url("ssh://HOME/").unwrap(), "ssh://HOME");
    assert!(check(&[], "ssh://host"));
    assert!(!check(&["none"], "ssh://host"));
    assert!(check(&["ssh://other", "ssh://host/"], "ssh://host"));
    for dest in ["ssh://u@host", "ssh://host:22", "ssh://HOST"] {
        assert!(!check(&["ssh://host"], dest));
    }
    assert!(SshPeers::parse(&["none".into(), "ssh://host".into()]).is_err());
    assert!(SshPeers::parse(&["https://host".into()]).is_err());
}

#[test]
fn verifies_exact_signed_bytes_domain_expiry_and_size() {
    let k = test_key(1);
    let until = now() + 10_000;
    let request = json!({"kind":"operation","op":{"kind":"scan","cursor":42}});
    let raw = frame::sign(
        &k,
        PINNED,
        &[2; 32],
        until,
        &[3; 32],
        &request,
        REQUEST_LIMIT,
    )
    .unwrap();
    assert_eq!(
        frame::verify(&raw, REQUEST_LIMIT).unwrap().payload,
        serde_json::to_vec(&request).unwrap()
    );
    for pos in 0..raw.len() {
        let mut changed = raw.clone();
        changed[pos] ^= 1;
        assert!(frame::verify(&changed, REQUEST_LIMIT).is_err());
    }
    for deadline in [now() - 1, i64::MAX, i64::MIN, now() + 40_000] {
        let raw = frame::sign(
            &k,
            PINNED,
            &[2; 32],
            deadline,
            &[3; 32],
            &request,
            REQUEST_LIMIT,
        )
        .unwrap();
        assert!(frame::verify(&raw, REQUEST_LIMIT).is_err());
    }
    assert!(frame::verify(&raw, raw.len() - 1).is_err());
    assert!(
        frame::sign(
            &k,
            PINNED,
            &[2; 32],
            until,
            &[3; 32],
            &request,
            raw.len() - 1
        )
        .is_err()
    );
}

#[test]
fn replies_require_this_request_recipient_and_pin() {
    let origin = test_key(5);
    let home = pubid(&test_key(1));
    let pin = pubid(&origin);
    let until = now() + 10_000;
    let binding = Sha256::digest(b"request bytes").into();
    let reply = Reply::Ok(json!({"ok":true}));
    let raw = frame::sign(&origin, REPLY, &home, until, &binding, &reply, REPLY_LIMIT).unwrap();
    for expected in [Some(&pin), None] {
        let (peer, value) = answer(&raw, &home, expected, until, &binding).unwrap();
        assert_eq!(peer, STANDARD.encode(pin));
        assert_eq!(value.outcome().unwrap(), json!({"ok":true}));
    }
    assert!(answer(&raw, &[8; 32], Some(&pin), until, &binding).is_err());
    assert!(answer(&raw, &home, Some(&[9; 32]), until, &binding).is_err());
    assert!(answer(&raw, &home, Some(&pin), until + 1, &binding).is_err());
    assert!(answer(&raw, &home, Some(&pin), until, &[9; 32]).is_err());
    let reflected =
        frame::sign(&origin, PINNED, &home, until, &binding, &reply, REPLY_LIMIT).unwrap();
    assert!(answer(&reflected, &home, Some(&pin), until, &binding).is_err());
}

#[test]
fn receive_is_keyless_until_opt_in_and_replay_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let app = node(dir.path(), TOKEN);
    let home = test_key(9);
    let invite = "ab".repeat(32);
    let request = json!({"kind":"redeem","invite":invite});
    let until = now() + 30_000;
    let raw = frame::sign(
        &home,
        BOOTSTRAP,
        &[0; 32],
        until,
        &[7; 32],
        &request,
        REQUEST_LIMIT,
    )
    .unwrap();
    assert_eq!(serve(&app, &raw).unwrap_err().0, 401);
    assert!(
        !app.db()
            .unwrap()
            .prepare("SELECT 1 FROM installation")
            .unwrap()
            .exists([])
            .unwrap()
    );
    assert_eq!(
        app.db()
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        16
    );
    catalog(&app, TING);
    let db = app.db().unwrap();
    let pin = frame::pin(&public(&db).unwrap()).unwrap();
    assert_eq!(
        db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        17
    );
    drop(db);
    let finish = |raw: &[u8], app: &App| {
        let reply = serve(app, raw)?;
        answer(
            &reply,
            &pubid(&home),
            Some(&pin),
            until,
            &Sha256::digest(raw).into(),
        )
        .and_then(|(_, reply)| reply.outcome())
    };
    // Invalid invite is authenticated but consumes no nonce and grants nothing.
    assert_eq!(finish(&raw, &app).unwrap_err().0, 401);
    assert!(
        !app.db()
            .unwrap()
            .prepare("SELECT 1 FROM peer_nonces")
            .unwrap()
            .exists([])
            .unwrap()
    );
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO invitations(verifier,ting_id,expires_ms) VALUES(?,?,?)",
            params![hash(&invite), TING, until],
        )
        .unwrap();
    let offer = finish(&raw, &app).unwrap();
    assert_eq!(offer["id"], TING);
    drop(app);
    let restarted = node(dir.path(), TOKEN);
    assert_eq!(
        public(&restarted.db().unwrap()).unwrap(),
        STANDARD.encode(pin)
    );
    assert_eq!(finish(&raw, &restarted).unwrap_err().0, 409);
    let unpinned = frame::sign(
        &home,
        BOOTSTRAP,
        &[0; 32],
        until,
        &[8; 32],
        &json!({"kind":"revoke","link":offer["link"]}),
        REQUEST_LIMIT,
    )
    .unwrap();
    assert_eq!(finish(&unpinned, &restarted).unwrap_err().0, 401);
    let wrong = frame::sign(
        &home,
        PINNED,
        &[1; 32],
        until,
        &[8; 32],
        &json!({"kind":"revoke","link":offer["link"]}),
        REQUEST_LIMIT,
    )
    .unwrap();
    assert_eq!(serve(&restarted, &wrong).unwrap_err().0, 401);
}

#[test]
fn replay_budget_rejects_without_evicting_and_gc_fences_clock_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let app = node(dir.path(), TOKEN);
    let db = app.db().unwrap();
    let mut f = Frame {
        tag: PINNED,
        sender: [1; 32],
        recipient: [2; 32],
        binding: [0; 32],
        until: 4000,
        payload: b"{}",
    };
    for i in 0u16..1024 {
        f.binding[..2].copy_from_slice(&i.to_be_bytes());
        admission::nonce(&db, &f, 3000).unwrap();
    }
    f.binding = [3; 32];
    assert_eq!(admission::nonce(&db, &f, 3001).unwrap_err().0, 429);
    f.sender = [8; 32];
    f.until = 5000;
    admission::nonce(&db, &f, 4001).unwrap();
    assert_eq!(
        db.query_row("SELECT count(*) FROM peer_nonces", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    f.sender = [1; 32];
    f.binding = [0; 32];
    f.until = 4000;
    assert_eq!(admission::nonce(&db, &f, 3000).unwrap_err().0, 401);
}

#[tokio::test]
async fn inbound_and_outbound_admission_fail_fast_without_local_permits() {
    use axum::body::Body;
    let dir = tempfile::tempdir().unwrap();
    let app = node(dir.path(), TOKEN);
    let incoming = app
        .links
        .wire
        .0
        .incoming
        .clone()
        .try_acquire_many_owned(4)
        .unwrap();
    assert_eq!(
        receive(AxumState(app.clone()), Request::new(Body::empty()))
            .await
            .unwrap_err()
            .0,
        429
    );
    drop(incoming);
    let outbound = app.links.wire.0.outgoing.try_acquire_many(4).unwrap();
    let peer = STANDARD.encode(pubid(&test_key(9)));
    let call = |kind| {
        rpc(
            &app,
            "http://127.0.0.1:1",
            Some(&peer),
            json!({"kind":"operation","op":{"kind":kind}}),
        )
    };
    assert_eq!(call("exec").unwrap_err().0, 429);
    drop(outbound);
    let _feeds = app.links.wire.0.feeds.try_acquire_many(2).unwrap();
    assert_eq!(call("scan").unwrap_err().0, 429);
    // Foreground got past the feed limiter: no local installation key yet.
    assert_eq!(call("exec").unwrap_err().0, 401);
    assert_eq!(app.dispatch.available_permits(), 4);
    assert_eq!(app.shells.available_permits(), 8);
    assert_eq!(
        receive(
            AxumState(app.clone()),
            Request::new(Body::from(vec![0; REQUEST_LIMIT + 1]))
        )
        .await
        .unwrap_err()
        .0,
        413
    );
}

#[tokio::test]
async fn peer_http_neither_follows_redirects_nor_accepts_oversize_chunked_replies() {
    use axum::{
        Router,
        body::{Body, Bytes},
        response::Redirect,
        routing::post,
    };
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicUsize, Ordering},
    };
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new()
        .route("/redirect", post(|| async { Redirect::temporary("/next") }))
        .route(
            "/next",
            post(move || async move {
                seen.fetch_add(1, Ordering::Relaxed);
                "unexpected"
            }),
        )
        .route(
            "/large",
            post(|| async {
                let piece = Bytes::from(vec![0; 64 << 10]);
                // No declared length; never eagerly allocate the whole oversized body.
                Body::from_stream(tokio_stream::iter(
                    (0..=((REPLY_LIMIT / piece.len()) + 1))
                        .map(move |_| Ok::<_, Infallible>(piece.clone())),
                ))
            }),
        );
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let limits = Limits::default();
    for path in ["redirect", "large"] {
        assert_eq!(
            exchange(
                &limits,
                format!("{base}/{path}"),
                vec![],
                Duration::from_secs(3),
                None
            )
            .await
            .unwrap_err()
            .0,
            502
        );
    }
    assert_eq!(count.load(Ordering::Relaxed), 0);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_redemption_and_pinned_call_use_the_same_fixed_endpoint() {
    let origin_dir = tempfile::tempdir().unwrap();
    let home_dir = tempfile::tempdir().unwrap();
    let origin = node(origin_dir.path(), TOKEN);
    let home = node(home_dir.path(), TOKEN);
    catalog(&origin, TING);
    let pin = public(&origin.db().unwrap()).unwrap();
    let mut req = crate::api::Call::test(&origin);
    req.token = TOKEN.into();
    let invite =
        super::super::links::issue(&origin.db().unwrap(), &req, TING).unwrap()["invite"].clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let router = crate::http_router(origin, 32 << 20);
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    tokio::task::spawn_blocking(move || {
        let bootstrap = json!({"kind":"redeem","invite":invite});
        let unpinned = rpc(&home, &endpoint, None, json!({"kind":"operation"}));
        assert_eq!(unpinned.unwrap_err().0, 401);
        let (peer, offer) = rpc(&home, &endpoint, None, bootstrap).unwrap();
        assert_eq!(peer, pin);
        assert_eq!(offer["id"], TING);
        let op = json!({"kind":"revoke","link":offer["link"]});
        assert!(
            rpc(
                &home,
                &endpoint,
                Some(&STANDARD.encode([2; 32])),
                op.clone()
            )
            .is_err()
        );
        let (_, receipt) = rpc(&home, &endpoint, Some(&pin), op).unwrap();
        assert_eq!(receipt["id"], offer["link"]);
    })
    .await
    .unwrap();
    task.abort();
}
