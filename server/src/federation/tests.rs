//! Protocol lifecycle tests without a loopback transport. `receive` is the
//! boundary after proof verification; supply the verified peer separately.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use service::{Projection, in_process};

const TING: &str = "t-other";
const TOKEN: &str = "tok-aaaaaaaaaaaaaaaa.test-user";

fn origin() -> (tempfile::TempDir, App, Call) {
    let dir = tempfile::tempdir().unwrap();
    let app = in_process::node(dir.path(), TOKEN);
    in_process::catalog(&app, TING);
    app.workers.initialize(TING, None).unwrap();
    let mut call = Call::test(&app);
    call.token = TOKEN.into();
    (dir, app, call)
}
fn invite(app: &App, req: &Call) -> String {
    links::issue(&app.db().unwrap(), req, TING).unwrap()["invite"]
        .as_str()
        .unwrap()
        .to_owned()
}
fn offer(app: &App, peer: &str, secret: &str) -> Result {
    receive(
        app,
        peer,
        now() + 60_000,
        json!({"kind":"redeem","invite":secret}),
    )
}

#[test]
fn redemption_is_recoverable_only_by_the_original_home() {
    let (_dir, app, req) = origin();
    let peer = STANDARD.encode([1u8; 32]);
    let other = STANDARD.encode([2u8; 32]);
    let token = invite(&app, &req);
    let granted = offer(&app, &peer, &token).unwrap();
    assert_eq!(granted["id"], TING);
    assert_eq!(offer(&app, &peer, &token).unwrap(), granted);
    assert_eq!(offer(&app, &other, &token).unwrap_err().0, 401);
    let link = granted["link"].as_str().unwrap();
    assert!(links::revoke(&app, Revoker::Home(&other), link).is_err());
    let original = links::revoke(&app, Revoker::Operator(&req), link).unwrap();
    assert_eq!(
        links::revoke(&app, Revoker::Home(&peer), link).unwrap(),
        original
    );
    assert_eq!(offer(&app, &peer, &token).unwrap_err().0, 401);
    let fresh = invite(&app, &req);
    assert_ne!(offer(&app, &peer, &fresh).unwrap()["link"], link);
    let expired = invite(&app, &req);
    app.db()
        .unwrap()
        .execute("UPDATE invitations SET expires_ms=0", [])
        .unwrap();
    assert_eq!(offer(&app, &other, &expired).unwrap_err().0, 401);
}

#[test]
fn closure_fences_delayed_first_join_without_claiming_a_local_actor() {
    let (_dir, app, req) = origin();
    let peer = STANDARD.encode([1u8; 32]);
    let grant = offer(&app, &peer, &invite(&app, &req)).unwrap();
    let visitor = Visitor {
        link: grant["link"].as_str().unwrap().into(),
        ting: TING.into(),
        actor: "iam-guest".into(),
        keys: format!(
            "{} {}",
            STANDARD.encode([2u8; 32]),
            STANDARD.encode([3u8; 32])
        ),
        generation: 1,
        grant: Projection {
            read: true,
            write: true,
            send: true,
            subscriptions: true,
            users: policy::Selector::All,
            expires_ms: None,
            credential_tag: "scope".into(),
        },
    };
    let profile = GuestProfile {
        name: "Guest".into(),
        description: String::new(),
        kind: "agent".into(),
        commands: None,
        state: None,
    };
    let close = Closure {
        link: visitor.link.clone(),
        ting: visitor.ting.clone(),
        actor: visitor.actor.clone(),
        keys: visitor.keys.clone(),
        reason: None,
    };
    let until = now() + 60_000;
    assert!(
        close
            .release(&app, &STANDARD.encode([4u8; 32]), until)
            .is_err()
    );
    assert!(!membership_closed(&app.db().unwrap(), &peer, &visitor).unwrap());
    close.release(&app, &peer, until).unwrap();
    close.release(&app, &peer, until).unwrap();
    assert!(service::membership(&app, &peer, &visitor, &profile, true, until).is_err());
    let db = app.db().unwrap();
    assert!(
        !db.prepare("SELECT 1 FROM agents WHERE agent_id=?")
            .unwrap()
            .exists([&visitor.actor])
            .unwrap()
    );
    db.execute("INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES('s',?,'default','identity','test','Alice','','agent')",[&visitor.actor]).unwrap();
    drop(db);
    close.release(&app, &peer, until).unwrap();
    identity::live(&app.db().unwrap(), &visitor.actor).unwrap();
}
