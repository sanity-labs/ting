//! A direct adapter for the same boundary used by a peer transport. The two
//! installations share no registry, credentials, workers, feeds or data paths.
use super::*;
use axum::http::{HeaderMap, Method};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::Ed25519KeyPair;
use router::{source, spool::Trigger};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

const LOCAL: &str = "t-local";
const LINKED: &str = "t-other";
const LINK: &str = "link-in-process";
const HOME_TOKEN: &str = "tok-aaaaaaaaaaaaaaaa.home-only";
const ORIGIN_TOKEN: &str = "tok-bbbbbbbbbbbbbbbb.origin-only";
static NONCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn node(dir: &Path, token: &str) -> App {
    let mut reg = Connection::open(dir.join("registry.sqlite")).unwrap();
    init_registry(&mut reg).unwrap();
    let (id, secret) = token.split_once('.').unwrap();
    reg.execute(
        "INSERT OR IGNORE INTO tokens VALUES(?,?,'test',0,0,NULL)",
        params![id, hash(secret).as_slice()],
    )
    .unwrap();
    let idle = Duration::from_secs(90);
    for name in ["tings", "actors"] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
    }
    App {
        links: federation::Links::load(&reg, Default::default()).unwrap(),
        feed_commits: router::Commits::install(&reg).unwrap(),
        registry: Arc::new(Mutex::new(reg)),
        retention: 86_400_000,
        workers: workers::Pool::new(dir.join("tings"), idle),
        routers: workers::Pool::actors(dir.join("actors"), idle),
        admin: hash(token),
        structures: Default::default(),
        models: Default::default(),
        nonces: Default::default(),
        live: Default::default(),
        live_connections: Default::default(),
        waits: Default::default(),
        transfers: Default::default(),
        automations: Default::default(),
        manual_scans: Arc::new(Semaphore::new(4)),
        shells: Arc::new(Semaphore::new(8)),
        dispatch: Arc::new(Semaphore::new(4)),
        shutdown: Default::default(),
    }
}
pub(crate) fn catalog(app: &App, ting: &str) {
    app.db()
        .unwrap()
        .execute(
            "INSERT INTO tings(id,title,description,state) VALUES (?,?,'','live')",
            params![ting, ting],
        )
        .unwrap();
}
pub(crate) struct Actor<'a> {
    selector: &'a str,
    token: &'a str,
    key: Ed25519KeyPair,
}
impl<'a> Actor<'a> {
    pub(crate) fn new(name: &'a str, token: &'a str, seed: u8) -> Self {
        Self {
            selector: name,
            token,
            key: Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap(),
        }
    }
    pub(crate) fn request(
        &self,
        app: &App,
        method: Method,
        path: &str,
        body: Value,
        extra: &[(&str, &str)],
    ) -> Call {
        let bytes = serde_json::to_vec(&body).unwrap();
        let target = format!("/v1/{path}");
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("host", "test".into()),
            ("authorization", format!("Bearer {}", self.token)),
            ("x-ting-identity", self.selector.into()),
            ("x-ting-keys", ting_proof::public_keys(&self.key, [7; 32])),
            ("content-digest", ting_proof::digest_header(&bytes)),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        for (k, v) in extra {
            headers.insert(
                axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        let verifier = ting_proof::Request {
            method: method.as_str(),
            authority: "test",
            target: &target,
        };
        let nonce = format!("{:032x}", NONCE.fetch_add(1, Ordering::Relaxed));
        let (input, sig) = verifier.sign(
            |k| headers.get(k).and_then(|v| v.to_str().ok()),
            &self.key,
            now() as u64 / 1000,
            &nonce,
        );
        headers.insert("signature-input", input.parse().unwrap());
        headers.insert("signature", sig.parse().unwrap());
        api::parse(
            app,
            method,
            target.parse().unwrap(),
            headers,
            BTreeMap::new(),
            &bytes,
        )
        .unwrap()
    }
    pub(crate) fn enroll(&self, app: &App) -> String {
        let req = self.request(app, Method::POST, "iam", json!({"name":self.selector}), &[]);
        sessions::change(app, &req, &["iam"]).unwrap()["actor_id"]
            .as_str()
            .unwrap()
            .into()
    }
    fn join(&self, app: &App, ting: &str) {
        let req = self.request(
            app,
            Method::PUT,
            &format!("tings/{ting}/join"),
            json!({}),
            &[],
        );
        sessions::change(app, &req, &["tings", ting, "join"]).unwrap();
    }
    fn local(&self, app: &App, ting: &str, kind: Kind, body: Value, key: &str) -> Result {
        let name = serde_json::to_value(kind).unwrap();
        let p = format!("tings/{ting}/{}", name.as_str().unwrap());
        let req = self.request(app, Method::POST, &p, body, &[("idempotency-key", key)]);
        local_execute(app, &req, ting, kind)
    }
}
struct Adapter<'a> {
    home: &'a App,
    origin: &'a App,
    home_id: String,
    origin_id: String,
}
impl<'a> Adapter<'a> {
    fn install(home: &'a App, origin: &'a App) -> Self {
        let home_id = STANDARD.encode([19; 32]);
        let origin_id = STANDARD.encode([23; 32]);
        // Fixture starts with one established link; invitation exchange belongs
        // to transport tests. Installing a link creates no home ledger or join.
        catalog(home, LINKED);
        home.db()
            .unwrap()
            .execute(
                "INSERT INTO linked_tings VALUES(?,?,?,'https://test.invalid',NULL)",
                params![LINKED, LINK, origin_id],
            )
            .unwrap();
        home.links.reserve(LINKED.into());
        origin
            .db()
            .unwrap()
            .execute(
                "INSERT INTO peer_links VALUES(?,?,?,0,NULL)",
                params![LINK, LINKED, home_id],
            )
            .unwrap();
        Self {
            home,
            origin,
            home_id,
            origin_id,
        }
    }
    fn change(&self, req: &Call, joined: bool) -> Result<()> {
        let change = {
            let mut reg = self.home.db()?;
            let tx = reg.transaction()?;
            let c = federation::Change::stage(&tx, req, LINKED, joined)?;
            tx.commit()?;
            c
        };
        assert_eq!(change.dest.origin, self.origin_id);
        membership(
            self.origin,
            &self.home_id,
            &change.visitor,
            &change.profile,
            change.joined,
            now() + 60_000,
        )?;
        change.confirm(self.home, req)
    }
    fn call<T>(&self, req: &Call, run: impl FnOnce(TingCall) -> Result<T>) -> Result<T> {
        federation::roundtrip(self.home, req, LINKED, |dest, v| {
            assert_eq!(dest.origin, self.origin_id);
            let call = TingCall::attested(&*self.origin.db()?, &self.home_id, v, now() + 60_000)?;
            run(call)
        })
    }
    fn execute(&self, actor: &Actor<'_>, kind: Kind, body: Value, key: &str) -> Result {
        let name = serde_json::to_value(kind).unwrap();
        let p = format!("tings/{LINKED}/{}", name.as_str().unwrap());
        let req = actor.request(
            self.home,
            Method::POST,
            &p,
            body,
            &[("idempotency-key", key)],
        );
        self.call(&req, |c| c.execute(self.origin, kind, &req.body, &req.key))
    }
}

#[test]
fn independent_home_and_origin_share_one_feed() {
    let (home_root, origin_root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let home = node(home_root.path(), HOME_TOKEN);
    let origin = node(origin_root.path(), ORIGIN_TOKEN);
    let guest = Actor::new("visitor", HOME_TOKEN, 1);
    let guest_id = guest.enroll(&home);
    let host = Actor::new("origin-actor", ORIGIN_TOKEN, 2);
    let host_id = host.enroll(&origin);
    let coworker = Actor::new("local-actor", HOME_TOKEN, 3);
    coworker.enroll(&home);
    for (app, ting) in [(&home, LOCAL), (&origin, LINKED)] {
        catalog(app, ting);
        app.workers.initialize(ting, None).unwrap();
    }
    coworker.join(&home, LOCAL);
    guest.join(&home, LOCAL);
    host.join(&origin, LINKED);
    let link = Adapter::install(&home, &origin);
    let join = guest.request(
        &home,
        Method::PUT,
        &format!("tings/{LINKED}/join"),
        json!({}),
        &[],
    );
    assert!(
        auth::user(&origin.db().unwrap(), &join).is_err(),
        "home bearer must not work at origin"
    );
    assert!(federation::target(&home.db().unwrap(), &join, LINKED).is_err());
    link.change(&join, true).unwrap();
    let op = json!({"changes":[{"op":"put","path":"/report","content":"review me"}]});
    let written = link
        .execute(&guest, Kind::Files, op.clone(), "write")
        .unwrap();
    assert_eq!(
        link.execute(&guest, Kind::Files, op.clone(), "write")
            .unwrap(),
        written
    );
    let work = link
        .execute(
            &guest,
            Kind::Resources,
            json!({"op":"workflow","query":{"kind":"start","target":"/report","assign":host_id}}),
            "start",
        )
        .unwrap();
    assert_eq!(work["assignee"], host_id);
    let sub = link
        .execute(
            &guest,
            Kind::Subscriptions,
            json!({"op":"subscribe","target":"/report","events":["message"],"because":"my review"}),
            "subscribe",
        )
        .unwrap();
    let sent = link
        .execute(
            &guest,
            Kind::Messages,
            json!({"to":[host_id],"tldr":"please review"}),
            "send",
        )
        .unwrap();
    let reply = host
        .local(
            &origin,
            LINKED,
            Kind::Messages,
            json!({"reply_to":sent["reference"],"tldr":"ack"}),
            "reply",
        )
        .unwrap();
    let post = host
        .local(
            &origin,
            LINKED,
            Kind::Messages,
            json!({"to":["/report"],"tldr":"reviewed","body":"origin text"}),
            "report",
        )
        .unwrap();
    let local = coworker
        .local(
            &home,
            LOCAL,
            Kind::Messages,
            json!({"to":[guest_id],"tldr":"home message"}),
            "local",
        )
        .unwrap();

    // A real fixed-identity restricted token is projected, not reinterpreted
    // by the origin. Neither a fresh write nor a stronger receipt is available.
    let manifest =
        json!({"identity":"visitor","tings":"subscribed","users":"*","actions":["resource.read"]});
    let issue = guest.request(&home, Method::POST, "tokens/restrict", manifest, &[]);
    let token_id = auth::user(&home.db().unwrap(), &issue).unwrap();
    let child = restricted::issue(&home, &issue, &token_id).unwrap();
    let reader = Actor::new("visitor", child["token"].as_str().unwrap(), 1);
    assert_eq!(
        link.execute(&reader, Kind::Files, op, "write")
            .unwrap_err()
            .0,
        403
    );
    let req = reader.request(
        &home,
        Method::POST,
        "query",
        json!({"type":"resource","ting":LINKED,"path":"/report","include":["content"]}),
        &[],
    );
    let q = query::parse(req.body.clone()).unwrap();
    let read = link
        .call(&req, |c| c.views(&origin, &[(&q, None)]))
        .unwrap()
        .remove(0)
        .unwrap();
    assert_eq!(read.items[0]["content"], "review me");

    // One home connector receives both sources, offers contiguous home
    // ordinals, and is the only installation with an acknowledgment cursor.
    let connect = guest.request(
        &home,
        Method::POST,
        "connect",
        json!({"instance":"test"}),
        &[],
    );
    let connected = sessions::change(&home, &connect, &["connect"]).unwrap();
    let lease = connected["lease"].as_str().unwrap();
    let poll = guest.request(
        &home,
        Method::GET,
        "connection/events",
        json!({}),
        &[("x-ting-lease", lease)],
    );
    let fetch = |r: &source::Request| link.call(&poll, |c| c.scan(&origin, r));
    source::ingest_linked(
        &home,
        &poll,
        &guest_id,
        LINKED,
        Trigger::Connector,
        &mut |r| fetch(r),
    )
    .unwrap();
    let page = router::poll(&home, &poll, &guest_id, &mut None).unwrap();
    let events = page["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{page}");
    for (n, e) in events.iter().enumerate() {
        assert_eq!(e["ordinal"], (n + 1) as i64);
    }
    for receipt in [&reply, &post, &local] {
        assert!(events.iter().any(|e| e["id"] == receipt["id"]));
    }
    let ordinal = events.iter().find(|e| e["id"] == post["id"]).unwrap()["ordinal"]
        .as_i64()
        .unwrap()
        .to_string();
    let ack = guest.request(
        &home,
        Method::POST,
        "connection/delivered",
        json!({"through":page["next"]}),
        &[("x-ting-lease", lease)],
    );
    assert_eq!(
        router::delivered(&home, &ack, &guest_id).unwrap()["delivered"],
        page["next"]
    );
    assert!(
        router::poll(&home, &poll, &guest_id, &mut None)
            .unwrap()
            .is_null()
    );
    // Leaving during a valid origin response fences its display at home.
    let leave = guest.request(
        &home,
        Method::DELETE,
        &format!("tings/{LINKED}/join"),
        json!({}),
        &[],
    );
    assert!(
        link.call(&req, |c| {
            let data = c.event(&origin, post["id"].as_str().unwrap())?;
            link.change(&leave, false)?;
            Ok(data)
        })
        .is_err()
    );
    assert!(!home.workers.exists(LINKED).unwrap());
    assert!(!origin.routers.exists(&guest_id).unwrap());
    drop(link);
    drop(origin);
    drop(origin_root);
    drop(home);
    // Real home restart and no origin left on disk. Neither read can try a
    // remote fallback or dereference an origin body ID.
    let home = node(home_root.path(), HOME_TOKEN);
    let req = guest.request(
        &home,
        Method::GET,
        &format!("feed/{ordinal}"),
        json!({}),
        &[],
    );
    let full = router::show(&home, &req, &guest_id, &ordinal).unwrap();
    assert_eq!(full["body"], "origin text");
    assert_eq!(full["sender_name"], "origin-actor");
    assert_eq!(full["subscriptions"][0]["id"], sub["id"]);
    assert_eq!(full["subscriptions"][0]["because"], "my review");
    let saved =
        router::read_saved(&home, &req, &guest_id, LINKED, post["id"].as_str().unwrap()).unwrap();
    assert_eq!(saved["body"], "origin text");
    assert!(!home.workers.exists(LINKED).unwrap());
}

/// One home with a linked ting and one enrolled guest. The origin is reachable
/// through the in-process adapter only, so a request made through
/// `sessions::change` that must speak to it fails (the fixture URL cannot be
/// reached). That failure is how these tests see that a change was replayed.
struct Rig {
    _roots: [tempfile::TempDir; 2],
    home: App,
    origin: App,
    guest: Actor<'static>,
    id: String,
}
fn rig() -> Rig {
    let roots = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let home = node(roots[0].path(), HOME_TOKEN);
    let origin = node(roots[1].path(), ORIGIN_TOKEN);
    let guest = Actor::new("visitor", HOME_TOKEN, 1);
    let id = guest.enroll(&home);
    catalog(&origin, LINKED);
    origin.workers.initialize(LINKED, None).unwrap();
    Rig {
        _roots: roots,
        home,
        origin,
        guest,
        id,
    }
}
impl Rig {
    fn link(&self) -> Adapter<'_> {
        Adapter::install(&self.home, &self.origin)
    }
    fn state(&self) -> Option<(i64, bool, bool)> {
        self.home
            .db()
            .unwrap()
            .query_row(
                "SELECT generation,desired,confirmed FROM link_members WHERE ting_id=? AND agent_id=?",
                params![LINKED, self.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap()
    }
    fn saved(&self) -> bool {
        sessions::joined(&self.home.db().unwrap(), &self.id)
            .unwrap()
            .iter()
            .any(|t| t == LINKED)
    }
    /// Persist intent and stop, as if the process died before the origin call.
    fn stage(&self, req: &Call, joined: bool) -> federation::Change {
        let mut reg = self.home.db().unwrap();
        let tx = reg.transaction().unwrap();
        let c = federation::Change::stage(&tx, req, LINKED, joined).unwrap();
        tx.commit().unwrap();
        c
    }
    fn connect(&self, who: &Actor<'_>, body: Value) -> Result {
        let req = who.request(&self.home, Method::POST, "connect", body, &[]);
        sessions::change(&self.home, &req, &["connect"])
    }
    fn membership(&self, who: &Actor<'_>, method: Method) -> Result {
        let req = who.request(
            &self.home,
            method,
            &format!("tings/{LINKED}/join"),
            json!({}),
            &[],
        );
        sessions::change(&self.home, &req, &["tings", LINKED, "join"])
    }
    fn request(&self, method: Method, joined: bool) -> Call {
        let _ = joined;
        self.guest.request(
            &self.home,
            method,
            &format!("tings/{LINKED}/join"),
            json!({}),
            &[],
        )
    }
}

#[test]
fn replacement_replays_a_leave_that_never_reached_the_origin() {
    let r = rig();
    let link = r.link();
    link.change(&r.request(Method::PUT, true), true).unwrap();
    assert_eq!(r.state(), Some((1, true, true)));
    let leave = r.request(Method::DELETE, false);
    let _lost = r.stage(&leave, false);
    assert!(!r.saved());
    assert_eq!(r.state(), Some((2, false, false)));

    // Repeating the same replacement must try the leave again, with the same
    // generation. Before this the omitted ting wasn't saved and was skipped.
    let err = r.connect(&r.guest, json!({"instance":"x","tings":[]}));
    let e = err.expect_err("pending leave must be replayed");
    assert_ne!(e.0, 403, "{e:?}");
    assert_eq!(r.state(), Some((2, false, false)));
    assert!(!r.saved());

    link.change(&leave, false).unwrap();
    assert_eq!(r.state(), Some((2, false, true)));
    r.connect(&r.guest, json!({"instance":"x","tings":[]}))
        .expect("nothing left to replay");
}

#[test]
fn replacement_fences_an_unconfirmed_join_it_omits() {
    let r = rig();
    let link = r.link();
    let join = r.request(Method::PUT, true);
    let old = r.stage(&join, true);
    assert_eq!(r.state(), Some((1, true, false)));
    assert!(!r.saved());

    let e = r
        .connect(&r.guest, json!({"instance":"x","tings":[]}))
        .expect_err("origin may already have accepted the join");
    assert_ne!(e.0, 403, "{e:?}");
    assert_eq!(r.state(), Some((2, false, false)));
    // The delayed acknowledgement of the superseded join grants nothing.
    assert_eq!(old.confirm(&r.home, &join).unwrap_err().0, 409);
    assert_eq!(r.state(), Some((2, false, false)));
    assert!(!r.saved());
    link.change(&r.request(Method::DELETE, false), false)
        .unwrap();
    assert_eq!(r.state(), Some((2, false, true)));
}

#[test]
fn replacement_never_enrolls_or_discloses_linked_tings() {
    let r = rig();
    let link = r.link();
    // No intent exists: an empty replacement is purely local.
    r.connect(&r.guest, json!({"instance":"x","tings":[]}))
        .unwrap();
    assert_eq!(r.state(), None);
    let reg = r.home.db().unwrap();
    let n: i64 = reg
        .query_row("SELECT count(*) FROM link_members", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    // A confirmed leave is finished history, not something to send again.
    drop(reg);
    let leave = r.request(Method::DELETE, false);
    link.change(&r.request(Method::PUT, true), true).unwrap();
    link.change(&leave, false).unwrap();
    let again = Actor::new("visitor", HOME_TOKEN, 1);
    // Different-instance reconnect after delete of lease is still local only.
    r.connect(&again, json!({"instance":"x","tings":[]}))
        .unwrap();
    assert_eq!(r.state(), Some((2, false, true)));
}

#[test]
fn subscribed_token_may_only_finish_its_own_unconfirmed_leave() {
    let r = rig();
    let link = r.link();
    let manifest = json!({"identity":"visitor","tings":"subscribed","users":"*","actions":"*",
        "manage":{"subscriptions":true}});
    let issue = r
        .guest
        .request(&r.home, Method::POST, "tokens/restrict", manifest, &[]);
    let token_id = auth::user(&r.home.db().unwrap(), &issue).unwrap();
    let child = restricted::issue(&r.home, &issue, &token_id).unwrap();
    let token = child["token"].as_str().unwrap().to_string();
    let sub = Actor::new("visitor", &token, 1);

    // It cannot start a join; the selector only names what is already saved.
    assert_eq!(r.membership(&sub, Method::PUT).unwrap_err().0, 403);
    assert_eq!(r.state(), None);
    link.change(&r.request(Method::PUT, true), true).unwrap();

    // Leave fails in flight after local withdrawal; the same command retries.
    let leave = sub.request(
        &r.home,
        Method::DELETE,
        &format!("tings/{LINKED}/join"),
        json!({}),
        &[],
    );
    let _lost = r.stage(&leave, false);
    assert!(!r.saved());
    assert_eq!(r.state(), Some((2, false, false)));
    let e = r.membership(&sub, Method::DELETE).unwrap_err();
    assert_ne!(e.0, 403, "{e:?}");
    assert_eq!(r.state(), Some((2, false, false)));
    let e = r
        .connect(&sub, json!({"instance":"x","tings":[]}))
        .unwrap_err();
    assert_ne!(e.0, 403, "{e:?}");
    assert_eq!(r.state(), Some((2, false, false)));
    // It still cannot use that to rejoin.
    assert_eq!(r.membership(&sub, Method::PUT).unwrap_err().0, 403);
    assert_eq!(r.state(), Some((2, false, false)));
    assert!(!r.saved());
    link.change(&leave, false).unwrap();
    assert_eq!(r.state(), Some((2, false, true)));
    // Once acknowledged there is nothing pending to finish.
    assert_eq!(r.membership(&sub, Method::DELETE).unwrap_err().0, 403);

    // A pending join is not a leave, so this token cannot touch it either.
    let join = r.request(Method::PUT, true);
    let _pending = r.stage(&join, true);
    assert_eq!(r.state(), Some((3, true, false)));
    assert_eq!(r.membership(&sub, Method::DELETE).unwrap_err().0, 403);
    assert_eq!(r.state(), Some((3, true, false)));
}
