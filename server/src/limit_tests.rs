use super::*;
use ring::signature::Ed25519KeyPair;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ADMIN_TOKEN: &str = "admin-test-secret";
const TOK_1_ID: &str = "tok-1111111111111111";
const TOK_2_ID: &str = "tok-2222222222222222";
const TOK_1: &str = "tok-1111111111111111.secret1";
const TOK_2: &str = "tok-2222222222222222.secret2";
const TING_ID: &str = "t-12345";

struct Harness {
    _dir: tempfile::TempDir,
    app: App,
    addr: SocketAddr,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.app.shutdown.begin();
        self.server.abort();
    }
}

struct Limits {
    transfers: tree::TransferLimits,
    nonces: identity::NonceLimits,
    live: live::LiveLimits,
    waits: api::WaitLimits,
    shells: usize,
    dispatch: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            transfers: Default::default(),
            nonces: Default::default(),
            live: Default::default(),
            waits: Default::default(),
            shells: 8,
            dispatch: 32,
        }
    }
}

async fn start(limits: Limits) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let mut reg = Connection::open_in_memory().unwrap();
    init_registry(&mut reg).unwrap();
    reg.execute(
        "INSERT INTO tokens VALUES(?1,?2,'team-1',0,0,NULL)",
        params![TOK_1_ID, hash("secret1").as_slice()],
    )
    .unwrap();
    reg.execute(
        "INSERT INTO tokens VALUES(?1,?2,'team-2',0,0,NULL)",
        params![TOK_2_ID, hash("secret2").as_slice()],
    )
    .unwrap();
    reg.execute_batch(
        "
        INSERT INTO tings(id,title,description,state) VALUES ('t-12345','Limits','','live');
        INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind) VALUES
            ('s1','iam-alice','default','identity','alice','Alice','','agent'),
            ('s2','iam-bobby','default','identity','bob','Bob','','agent'),
            ('s3','iam-carol','default','identity','carol','Carol','','agent'),
            ('s4','iam-david','default','identity','dave','Dave','','agent');
        INSERT INTO joined_tings VALUES
            ('iam-alice','t-12345','e1'),
            ('iam-bobby','t-12345','e2'),
            ('iam-carol','t-12345','e3'),
            ('iam-david','t-12345','e4');
        ",
    )
    .unwrap();
    let app = App {
        links: Default::default(),
        structures: Default::default(),
        models: Default::default(),
        nonces: Arc::new(Mutex::new(identity::Nonces::with_limits(limits.nonces))),
        feed_commits: router::Commits::install(&reg).unwrap(),
        registry: Arc::new(Mutex::new(reg)),
        admin: hash(ADMIN_TOKEN),
        retention: 86_400_000,
        workers: workers::Pool::new(dir.path().into(), Duration::from_secs(60)),
        routers: workers::Pool::actors(dir.path().into(), Duration::from_secs(60)),
        live: Default::default(),
        live_connections: live::Connections::with_limits(limits.live),
        waits: api::Waits::with_limits(limits.waits),
        transfers: tree::Transfers::with_limits(limits.transfers),
        automations: Default::default(),
        manual_scans: Arc::new(Semaphore::new(4)),
        shells: Arc::new(Semaphore::new(limits.shells)),
        dispatch: Arc::new(Semaphore::new(limits.dispatch)),
        shutdown: Default::default(),
    };
    app.workers.initialize(TING_ID, Some("iam-alice")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = http_router(app.clone(), 1024 * 1024);
    let shutdown = app.shutdown.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { shutdown.wait().await })
            .await;
    });
    Harness {
        _dir: dir,
        app,
        addr,
        server,
    }
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
        let len_str = std::str::from_utf8(&raw[..pos]).unwrap().trim();
        let len = usize::from_str_radix(len_str.split(';').next().unwrap(), 16).unwrap();
        raw = &raw[pos + 2..];
        if len == 0 {
            break;
        }
        out.extend_from_slice(&raw[..len]);
        raw = &raw[len + 2..];
    }
    out
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut wire = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        wire.push_str(&format!("{k}: {v}\r\n"));
    }
    wire.push_str("\r\n");
    stream.write_all(wire.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header boundary");
    let head = std::str::from_utf8(&resp[..split]).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body_bytes = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        decode_chunked(&resp[split + 4..])
    } else {
        resp[split + 4..].to_vec()
    };
    let json = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body_bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&body_bytes).into_owned()))
    };
    (status, json)
}

async fn ws_open(addr: SocketAddr, headers: &[(&str, &str)]) -> (u16, Vec<u8>, TcpStream) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut wire = format!(
        "GET /v1/live HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
    );
    for (k, v) in headers {
        wire.push_str(&format!("{k}: {v}\r\n"));
    }
    wire.push_str("\r\n");
    stream.write_all(wire.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let split = loop {
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(n > 0, "unexpected EOF before WS headers");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = std::str::from_utf8(&buf[..split]).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let rest = buf[split + 4..].to_vec();
    (status, rest, stream)
}

async fn ws_send_text(stream: &mut TcpStream, text: &str) {
    let payload = text.as_bytes();
    let mut frame = vec![0x81];
    if payload.len() < 126 {
        frame.push(0x80 | payload.len() as u8);
    } else {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(&[0, 0, 0, 0]);
    frame.extend_from_slice(payload);
    stream.write_all(&frame).await.unwrap();
}

async fn ws_read_text(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Value> {
    loop {
        if buf.len() >= 2 {
            let opcode = buf[0] & 0x0f;
            let len_byte = buf[1] & 0x7f;
            let (header_len, payload_len) = if len_byte < 126 {
                (2usize, len_byte as usize)
            } else if len_byte == 126 && buf.len() >= 4 {
                (4, u16::from_be_bytes([buf[2], buf[3]]) as usize)
            } else {
                (usize::MAX, 0)
            };
            if header_len != usize::MAX && buf.len() >= header_len + payload_len {
                let payload = buf[header_len..header_len + payload_len].to_vec();
                buf.drain(..header_len + payload_len);
                if opcode == 0x8 {
                    return None;
                }
                if opcode == 0x1 {
                    return Some(serde_json::from_slice(&payload).unwrap());
                }
                continue;
            }
        }
        let mut chunk = [0u8; 1024];
        let n = stream.read(&mut chunk).await.unwrap();
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn wait_for(timeout: Duration, mut pred: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pred(), "condition not met within {timeout:?}");
}

fn signed_get_headers(
    addr: SocketAddr,
    target: &str,
    token: &str,
    identity: &str,
    key: &Ed25519KeyPair,
    created: u64,
    nonce: &str,
) -> Vec<(String, String)> {
    let keys = ting_proof::public_keys(key, [7; 32]);
    let auth = format!("Bearer {token}");
    let map = BTreeMap::from([
        ("authorization", auth),
        ("x-ting-identity", identity.to_owned()),
        ("x-ting-keys", keys),
        ("content-digest", ting_proof::digest_header(&[])),
    ]);
    let req = ting_proof::Request {
        method: "GET",
        authority: &addr.to_string(),
        target,
    };
    let (sig_input, sig) = req.sign(|k| map.get(k).map(String::as_str), key, created, nonce);
    let mut out: Vec<(String, String)> = map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    out.push(("signature-input".into(), sig_input));
    out.push(("signature".into(), sig));
    out
}

#[tokio::test]
async fn transfer_limits_isolate_clients_and_reclaim_released_and_expired_slots() {
    let h = start(Limits {
        transfers: tree::TransferLimits {
            per_actor: 2,
            per_token: 3,
            global: 4,
            idle: Duration::from_secs(60),
        },
        ..Default::default()
    })
    .await;

    // Seed a file to download.
    let (st, _) = http(
        h.addr,
        "PUT",
        &format!("/v1/tings/{TING_ID}/files/hello.txt"),
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "alice"),
        ],
        b"hello world",
    )
    .await;
    assert_eq!(st, 200);

    let open_transfer = |token: &'static str, identity: &'static str, src: &'static str| {
        let addr = h.addr;
        async move {
            let body = serde_json::to_vec(&json!({"source": src})).unwrap();
            http(
                addr,
                "POST",
                &format!("/v1/tings/{TING_ID}/transfers"),
                &[
                    ("Authorization", &format!("Bearer {token}")),
                    ("X-Ting-Identity", identity),
                    ("Content-Type", "application/json"),
                ],
                &body,
            )
            .await
        }
    };

    // Error path does not leak a transfer slot.
    let (st, _) = open_transfer(TOK_1, "alice", "/missing.txt").await;
    assert_eq!(st, 404);

    // Alice opens 2 transfers (her per-actor limit).
    let (st, t1) = open_transfer(TOK_1, "alice", "/hello.txt").await;
    assert_eq!(st, 200);
    let id1 = t1["id"].as_str().unwrap().to_owned();
    let (st, _) = open_transfer(TOK_1, "alice", "/hello.txt").await;
    assert_eq!(st, 200);

    // Alice's 3rd transfer hits per-actor limit -> 429 busy.
    let (st, err) = open_transfer(TOK_1, "alice", "/hello.txt").await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Bob on the same token still gets served (per-token = 3).
    let (st, _) = open_transfer(TOK_1, "bob", "/hello.txt").await;
    assert_eq!(st, 200);

    // Carol on the same token hits per-token limit (3).
    let (st, err) = open_transfer(TOK_1, "carol", "/hello.txt").await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Dave on a second token still gets served (global = 4).
    let (st, _) = open_transfer(TOK_2, "dave", "/hello.txt").await;
    assert_eq!(st, 200);

    // Dave's 2nd transfer hits global limit (4).
    let (st, err) = open_transfer(TOK_2, "dave", "/hello.txt").await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Releasing one of Alice's transfers immediately returns capacity.
    let (st, _) = http(
        h.addr,
        "DELETE",
        &format!("/v1/tings/{TING_ID}/transfers/{id1}"),
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "alice"),
        ],
        &[],
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = open_transfer(TOK_1, "alice", "/hello.txt").await;
    assert_eq!(st, 200);

    // Age the sessions, not the test. Slow CI must not expire slots during
    // the capacity assertions above. The next open still has to prune them.
    h.app.transfers.age_sessions();
    let (st, _) = open_transfer(TOK_1, "alice", "/hello.txt").await;
    assert_eq!(st, 200);
    let (st, _) = open_transfer(TOK_2, "dave", "/hello.txt").await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn nonce_limits_isolate_clients_reclaim_expired_and_preserve_replay_protection() {
    let h = start(Limits {
        nonces: identity::NonceLimits {
            per_key: 2,
            per_token: 3,
            global: 4,
        },
        ..Default::default()
    })
    .await;

    let k_alice = Ed25519KeyPair::from_seed_unchecked(&[1; 32]).unwrap();
    let k_bob = Ed25519KeyPair::from_seed_unchecked(&[2; 32]).unwrap();
    let k_dave = Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();

    // Bind keys directly in the registry so all three identities require proofs.
    {
        let db = h.app.db().unwrap();
        for (aid, key) in [
            ("iam-alice", &k_alice),
            ("iam-bobby", &k_bob),
            ("iam-david", &k_dave),
        ] {
            db.execute(
                "UPDATE agents SET keys=? WHERE agent_id=?",
                params![ting_proof::public_keys(key, [7; 32]), aid],
            )
            .unwrap();
        }
    }

    let now_s = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };

    let call = |token: &'static str,
                identity: &'static str,
                key: &Ed25519KeyPair,
                created: u64,
                nonce: &'static str| {
        let hdrs = signed_get_headers(h.addr, "/v1/status", token, identity, key, created, nonce);
        let addr = h.addr;
        async move {
            let refs: Vec<(&str, &str)> =
                hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            http(addr, "GET", "/v1/status", &refs, &[]).await
        }
    };

    // Use created = now - 58 so entries expire ~2s from now for the on-demand expiry check.
    let created = now_s() - 58;
    let n1 = "00000000000000000000000000000001";
    let n2 = "00000000000000000000000000000002";
    let n3 = "00000000000000000000000000000003";
    let n4 = "00000000000000000000000000000004";
    let n5 = "00000000000000000000000000000005";
    let n6 = "00000000000000000000000000000006";
    let n7 = "00000000000000000000000000000007";
    let n8 = "00000000000000000000000000000008";

    // Alice uses her 2-nonce per-key quota.
    assert_eq!(call(TOK_1, "alice", &k_alice, created, n1).await.0, 200);
    assert_eq!(call(TOK_1, "alice", &k_alice, created, n2).await.0, 200);

    // Replay of n1 is rejected with 403 identity_proof.
    let (st, err) = call(TOK_1, "alice", &k_alice, created, n1).await;
    assert_eq!((st, err["error"].as_str()), (403, Some("identity_proof")));

    // Alice's 3rd distinct nonce hits per-key quota -> 429 busy.
    let (st, err) = call(TOK_1, "alice", &k_alice, created, n3).await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Live entries were never evicted: n1 is still rejected as replay.
    let (st, err) = call(TOK_1, "alice", &k_alice, created, n1).await;
    assert_eq!((st, err["error"].as_str()), (403, Some("identity_proof")));

    // Bob (distinct key on same token) still gets served up to per-token (3).
    assert_eq!(call(TOK_1, "bob", &k_bob, created, n4).await.0, 200);
    let (st, err) = call(TOK_1, "bob", &k_bob, created, n5).await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Dave (second token) still gets served up to global (4), then hits 503 unavailable.
    assert_eq!(call(TOK_2, "dave", &k_dave, created, n6).await.0, 200);
    let (st, err) = call(TOK_2, "dave", &k_dave, created, n7).await;
    assert_eq!((st, err["error"].as_str()), (503, Some("unavailable")));

    // Wait for expires (= created + 60) to pass; no background sweeper is running.
    while now_s() <= created + 60 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // On-demand expiry reclaims expired nonces so Alice succeeds again.
    let fresh = now_s();
    assert_eq!(call(TOK_1, "alice", &k_alice, fresh, n8).await.0, 200);

    // A restricted token without wildcard identity cannot bypass per_key with throwaway keys.
    let restrict_body = serde_json::to_vec(&json!({
        "actions": ["resource.read"],
        "tings": "*"
    }))
    .unwrap();
    let (st, restricted) = http(
        h.addr,
        "POST",
        "/v1/tokens/restrict",
        &[
            ("Authorization", &format!("Bearer {TOK_2}")),
            ("Content-Type", "application/json"),
        ],
        &restrict_body,
    )
    .await;
    assert_eq!(st, 200);
    let rtok = restricted["token"].as_str().unwrap().to_owned();
    for (i, seed) in [10u8, 11u8, 12u8].into_iter().enumerate() {
        let key = Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap();
        let nonce = format!("0000000000000000000000000000010{i}");
        let mut map = BTreeMap::from([
            ("authorization", format!("Bearer {rtok}")),
            ("x-ting-keys", ting_proof::public_keys(&key, [7; 32])),
            ("content-digest", ting_proof::digest_header(&[])),
        ]);
        let req = ting_proof::Request {
            method: "GET",
            authority: &h.addr.to_string(),
            target: "/v1/skills",
        };
        let (si, sig) = req.sign(|k| map.get(k).map(String::as_str), &key, fresh, &nonce);
        map.insert("signature-input", si);
        map.insert("signature", sig);
        let refs: Vec<(&str, &str)> = map.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let (st, err) = http(h.addr, "GET", "/v1/skills", &refs, &[]).await;
        if i < 2 {
            assert_eq!(st, 200);
        } else {
            assert_eq!((st, err["error"].as_str()), (429, Some("busy")));
        }
    }
}

#[tokio::test]
async fn live_socket_limits_isolate_clients_and_release_on_disconnect_and_error() {
    let h = start(Limits {
        live: live::LiveLimits {
            per_client: 2,
            per_token: 3,
            global: 4,
            pending: 2,
        },
        ..Default::default()
    })
    .await;

    let tok1 = format!("Bearer {TOK_1}");
    let tok2 = format!("Bearer {TOK_2}");

    // Alice opens 2 live WebSockets (per-client limit = 2).
    let (st, _, a1) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
    )
    .await;
    assert_eq!(st, 101);
    let (st, _, a2) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
    )
    .await;
    assert_eq!(st, 101);

    // Alice's 3rd upgrade is rejected with 429 before upgrading.
    let (st, _, _) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
    )
    .await;
    assert_eq!(st, 429);

    // Bob on the same token still connects (per-token = 3).
    let (st, _, b1) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "bob")],
    )
    .await;
    assert_eq!(st, 101);
    let (st, _, _) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "carol")],
    )
    .await;
    assert_eq!(st, 429);

    // Dave on a second token still connects (global = 4).
    let (st, _, d1) = ws_open(
        h.addr,
        &[("Authorization", &tok2), ("X-Ting-Identity", "dave")],
    )
    .await;
    assert_eq!(st, 101);
    // Global cap blocks even pre-login upgrades.
    let (st, _, _) = ws_open(h.addr, &[]).await;
    assert_eq!(st, 429);

    // Dropping one of Alice's sockets releases her slot.
    drop(a1);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (3, 0)
    })
    .await;
    let (st, _, a3) = ws_open(
        h.addr,
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
    )
    .await;
    assert_eq!(st, 101);

    // Drop Bob and Dave so we can exercise pending pre-login upgrades and error-path release.
    drop((b1, d1));
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (2, 0)
    })
    .await;

    // Two pending upgrades succeed (pending = 2), 3rd is rejected with 429.
    let (st, mut p1_buf, mut p1) = ws_open(h.addr, &[]).await;
    assert_eq!(st, 101);
    let (st, mut p2_buf, mut p2) = ws_open(h.addr, &[]).await;
    assert_eq!(st, 101);
    let (st, _, _) = ws_open(h.addr, &[]).await;
    assert_eq!(st, 429);

    // Invalid login frame returns an error frame and releases the pending slot.
    ws_send_text(&mut p1, "not-json").await;
    let frame = ws_read_text(&mut p1, &mut p1_buf).await.unwrap();
    assert_eq!(frame["error"], "unauthorized");
    drop(p1);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (3, 1)
    })
    .await;

    // Valid login frame for Alice (already at per_client = 2) returns busy and releases pending.
    ws_send_text(
        &mut p2,
        &json!({"token": TOK_1, "identity": "alice"}).to_string(),
    )
    .await;
    let frame = ws_read_text(&mut p2, &mut p2_buf).await.unwrap();
    assert_eq!(frame["error"], "busy");
    drop(p2);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (2, 0)
    })
    .await;

    drop((a2, a3));
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0)
    })
    .await;
}

#[tokio::test]
async fn long_poll_wait_limits_isolate_clients_and_release_on_disconnect_and_expiry() {
    let h = start(Limits {
        waits: api::WaitLimits {
            per_actor: 2,
            per_token: 3,
            global: 4,
        },
        ..Default::default()
    })
    .await;

    // Verify feed/poll returns empty (null) right away when wait=0 so wait>0 sleeps.
    let (st, v) = http(
        h.addr,
        "GET",
        "/v1/feed/poll?wait=0&after=999",
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "alice"),
        ],
        &[],
    )
    .await;
    assert_eq!((st, v), (200, Value::Null));

    let open_poll = |token: &'static str, identity: &'static str, wait_s: u64| {
        let addr = h.addr;
        async move {
            let mut stream = TcpStream::connect(addr).await.unwrap();
            let req = format!(
                "GET /v1/feed/poll?wait={wait_s}&after=999 HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nX-Ting-Identity: {identity}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            stream
        }
    };

    // Alice opens 2 long-poll waits (her per-actor limit).
    let a1 = open_poll(TOK_1, "alice", 5).await;
    let a2 = open_poll(TOK_1, "alice", 5).await;
    wait_for(Duration::from_secs(2), || h.app.waits.active() == 2).await;

    // Alice's 3rd wait fails immediately with 429 busy.
    let (st, err) = http(
        h.addr,
        "GET",
        "/v1/feed/poll?wait=5",
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "alice"),
        ],
        &[],
    )
    .await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Bob on same token still gets a wait slot (per-token = 3).
    let b1 = open_poll(TOK_1, "bob", 5).await;
    wait_for(Duration::from_secs(2), || h.app.waits.active() == 3).await;
    let (st, err) = http(
        h.addr,
        "GET",
        "/v1/feed/poll?wait=5",
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "carol"),
        ],
        &[],
    )
    .await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Dave on second token still gets a wait slot (global = 4).
    let d1 = open_poll(TOK_2, "dave", 5).await;
    wait_for(Duration::from_secs(2), || h.app.waits.active() == 4).await;
    let (st, err) = http(
        h.addr,
        "GET",
        "/v1/feed/poll?wait=5",
        &[
            ("Authorization", &format!("Bearer {TOK_2}")),
            ("X-Ting-Identity", "dave"),
        ],
        &[],
    )
    .await;
    assert_eq!((st, err["error"].as_str()), (429, Some("busy")));

    // Disconnecting Alice's first poll returns capacity; a 1s poll succeeds and expires cleanly.
    drop(a1);
    wait_for(Duration::from_secs(2), || h.app.waits.active() == 3).await;
    let (st, body) = http(
        h.addr,
        "GET",
        "/v1/feed/poll?wait=1",
        &[
            ("Authorization", &format!("Bearer {TOK_1}")),
            ("X-Ting-Identity", "alice"),
        ],
        &[],
    )
    .await;
    assert_eq!((st, body), (200, Value::Null));

    drop((a2, b1, d1));
    wait_for(Duration::from_secs(2), || h.app.waits.active() == 0).await;
}

#[tokio::test]
async fn automation_test_uses_shell_limit_and_does_not_stall_other_requests() {
    let h = start(Limits {
        shells: 2,
        dispatch: 6,
        ..Default::default()
    })
    .await;

    let tok1 = format!("Bearer {TOK_1}");
    let tok2 = format!("Bearer {TOK_2}");
    let admin = format!("Bearer {ADMIN_TOKEN}");

    // Install a slow automation script and trigger file.
    let script = concat!(
        "\"\"\"Slow handler for concurrency regression test.\"\"\"\n",
        "from ting import subscribe\n\n",
        "@subscribe(\"/trigger.txt\", events=\"resource\")\n",
        "def on_change(event):\n",
        "    n = 0\n",
        "    for i in range(60000):\n",
        "        n += i\n",
    );
    let (st, _) = http(
        h.addr,
        "PUT",
        &format!("/v1/tings/{TING_ID}/files/.config/scripts/automations/slow.py"),
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
        script.as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = http(
        h.addr,
        "PUT",
        &format!("/v1/tings/{TING_ID}/files/trigger.txt"),
        &[("Authorization", &tok1), ("X-Ting-Identity", "alice")],
        b"go\n",
    )
    .await;
    assert_eq!(st, 200);

    let enable = serde_json::to_vec(&json!({
        "op": "enable",
        "name": "slow",
        "because": "test",
        "allow": ["resource.read"]
    }))
    .unwrap();
    let (st, _) = http(
        h.addr,
        "POST",
        &format!("/v1/tings/{TING_ID}/automation"),
        &[
            ("Authorization", &tok1),
            ("X-Ting-Identity", "alice"),
            ("Content-Type", "application/json"),
        ],
        &enable,
    )
    .await;
    assert_eq!(st, 200);

    let status_req = serde_json::to_vec(&json!({"op": "status"})).unwrap();
    let (st, auto_status) = http(
        h.addr,
        "POST",
        &format!("/v1/tings/{TING_ID}/automation"),
        &[
            ("Authorization", &tok1),
            ("X-Ting-Identity", "alice"),
            ("Content-Type", "application/json"),
        ],
        &status_req,
    )
    .await;
    assert_eq!(st, 200);
    let event_seq = auto_status["head"].as_i64().unwrap().to_string();

    // Launch 6 concurrent automation test runs (equal to dispatch=6, 3x shells=2).
    let test_body = serde_json::to_vec(&json!({
        "op": "test",
        "name": "slow",
        "event": event_seq,
    }))
    .unwrap();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let addr = h.addr;
        let tok = tok1.clone();
        let body = test_body.clone();
        tasks.push(tokio::spawn(async move {
            http(
                addr,
                "POST",
                &format!("/v1/tings/{TING_ID}/automation"),
                &[
                    ("Authorization", &tok),
                    ("X-Ting-Identity", "alice"),
                    ("Content-Type", "application/json"),
                ],
                &body,
            )
            .await
        }));
    }

    // Wait until the shell semaphore is saturated by automation test runs.
    wait_for(Duration::from_secs(2), || {
        h.app.shells.available_permits() == 0
    })
    .await;

    // At most `shells` (2) of the 6 dispatch permits are held by automation test runs.
    assert!(
        h.app.dispatch.available_permits() >= 4,
        "automation test consumed too many dispatch permits: {} left",
        h.app.dispatch.available_permits()
    );

    // Status, file and admin requests all complete promptly while tests are running.
    let started = Instant::now();
    let dave_headers = [
        ("Authorization", tok2.as_str()),
        ("X-Ting-Identity", "dave"),
    ];
    let dave_json_headers = [
        ("Authorization", tok2.as_str()),
        ("X-Ting-Identity", "dave"),
        ("Content-Type", "application/json"),
    ];
    let admin_headers = [("Authorization", admin.as_str())];
    let file_path = format!("/v1/tings/{TING_ID}/files/trigger.txt");
    let auto_path = format!("/v1/tings/{TING_ID}/automation");
    let ((st_status, _), (st_file, _), (st_admin, _), (st_auto_status, _)) = tokio::join!(
        http(h.addr, "GET", "/v1/status", &dave_headers, &[]),
        http(h.addr, "GET", &file_path, &dave_headers, &[]),
        http(h.addr, "GET", "/v1/admin/tokens", &admin_headers, &[]),
        http(h.addr, "POST", &auto_path, &dave_json_headers, &status_req),
    );
    assert_eq!(
        (st_status, st_file, st_admin, st_auto_status),
        (200, 200, 200, 200)
    );
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "other requests stalled for {:?}",
        started.elapsed()
    );

    for task in tasks {
        let (st, _) = task.await.unwrap();
        assert_eq!(st, 200);
    }
    assert_eq!(h.app.shells.available_permits(), 2);
}
