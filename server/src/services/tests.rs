use super::*;
use ring::signature::Ed25519KeyPair;
use std::collections::BTreeMap;
use std::path::PathBuf;
use ting_services::{
    CloseCode, HelpCommandResponse, ListCommandsResponse, MAX_FRAME_BYTES, SUBPROTOCOL,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::Instant,
};

const ADMIN_TOKEN: &str = "admin-services-test-token";
const TOK_1_ID: &str = "tok-0123456789abcdef";
const TOK_1: &str = "tok-0123456789abcdef.secret1";
const TOK_2_ID: &str = "tok-fedcba9876543210";
const TOK_2: &str = "tok-fedcba9876543210.secret2";

struct Harness {
    addr: SocketAddr,
    app: App,
    _dir: tempfile::TempDir,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[derive(Default)]
struct TestConfig {
    live: live::LiveLimits,
    service: ServiceConfig,
}

fn new_keypair() -> (Ed25519KeyPair, String) {
    let seed: [u8; 32] = OsRng.r#gen();
    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
    let keys = ting_proof::public_keys(&kp, [7u8; 32]);
    (kp, keys)
}

fn random_nonce() -> String {
    hex(&OsRng.r#gen::<[u8; 16]>())
}

async fn start_with(cfg: TestConfig) -> (Harness, Ed25519KeyPair, Ed25519KeyPair) {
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
    let (svc_kp, svc_keys) = new_keypair();
    let (caller_kp, caller_keys) = new_keypair();
    reg.execute_batch(
        "
        INSERT INTO tings(id,title,description,state,slug) VALUES
            ('t-12345','Primary','','live','primary'),
            ('t-23456','Other','','live','other'),
            ('t-34567','Archived','','archived','archived-ting');
        INSERT INTO ting_slugs(slug,ting_id,created_ms) VALUES
            ('primary','t-12345',1),
            ('other','t-23456',1),
            ('archived-ting','t-34567',1);
        ",
    )
    .unwrap();
    reg.execute(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
         VALUES ('s-svc','iam-k2p9x','default','identity','service:example-1','Service','','agent',?1)",
        [svc_keys],
    )
    .unwrap();
    reg.execute(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
         VALUES ('s-caller','iam-def23','default','identity','claude:caller-1','Caller','','agent',?1)",
        [caller_keys],
    )
    .unwrap();
    reg.execute(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
         VALUES ('s-legacy','iam-legac','default','identity','legacy:unkeyed','Legacy','','agent',NULL)",
        [],
    )
    .unwrap();
    reg.execute(
        "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys,closed_ms,reason)
         VALUES ('s-closed','iam-close','default','identity','service:closed-1','Closed','','agent',?1,1,'bye')",
        [ting_proof::public_keys(&svc_kp, [7u8; 32])],
    )
    .unwrap();
    reg.execute_batch(
        "
        INSERT INTO joined_tings VALUES
            ('iam-k2p9x','t-12345','e1'),
            ('iam-def23','t-12345','e2'),
            ('iam-def23','t-34567','e3');
        ",
    )
    .unwrap();

    let workers = workers::Pool::new(dir.path().into(), Duration::from_secs(60));
    workers.initialize("t-12345", None).unwrap();
    workers.initialize("t-23456", None).unwrap();
    let app = App {
        structures: Default::default(),
        models: Default::default(),
        nonces: Default::default(),
        registry: Arc::new(Mutex::new(reg)),
        admin: hash(ADMIN_TOKEN),
        retention: 86_400_000,
        workers,
        routers: workers::Pool::actors(dir.path().into(), Duration::from_secs(60)),
        live: Default::default(),
        live_connections: live::Connections::with_limits(cfg.live),
        services: Registry::with_config(cfg.service),
        waits: Default::default(),
        transfers: Default::default(),
        automations: Default::default(),
        shells: Arc::new(Semaphore::new(8)),
        dispatch: Arc::new(Semaphore::new(32)),
        shutdown: Default::default(),
    };
    let router = http_router(app.clone(), 32 * 1024 * 1024);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (
        Harness {
            addr,
            app,
            _dir: dir,
            server,
        },
        svc_kp,
        caller_kp,
    )
}

async fn start() -> (Harness, Ed25519KeyPair, Ed25519KeyPair) {
    start_with(TestConfig::default()).await
}

fn signed_headers(
    addr: SocketAddr,
    method: &str,
    target: &str,
    token: &str,
    identity: &str,
    key: &Ed25519KeyPair,
    body: &[u8],
) -> Vec<(String, String)> {
    let keys = ting_proof::public_keys(key, [7u8; 32]);
    let auth = format!("Bearer {token}");
    let created = now() as u64 / 1000;
    let nonce = random_nonce();
    let map = BTreeMap::from([
        ("authorization", auth),
        ("x-ting-identity", identity.to_owned()),
        ("x-ting-keys", keys),
        ("content-digest", ting_proof::digest_header(body)),
    ]);
    let req = ting_proof::Request {
        method,
        authority: &addr.to_string(),
        target,
    };
    let (input, sig) = req.sign(|k| map.get(k).map(String::as_str), key, created, &nonce);
    let mut headers: Vec<(String, String)> =
        map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    headers.push(("signature-input".into(), input));
    headers.push(("signature".into(), sig));
    headers
}

fn proof_map_for_login(
    addr: SocketAddr,
    token: &str,
    identity: &str,
    key: &Ed25519KeyPair,
) -> BTreeMap<String, String> {
    let headers = signed_headers(addr, "GET", "/v1/service", token, identity, key, b"");
    headers
        .into_iter()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "x-ting-keys" | "content-digest" | "signature-input" | "signature"
            )
        })
        .collect()
}

fn decode_chunked(mut bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = bytes.windows(2).position(|w| w == b"\r\n") {
        let len = usize::from_str_radix(
            std::str::from_utf8(&bytes[..pos])
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .trim(),
            16,
        )
        .unwrap();
        bytes = &bytes[pos + 2..];
        if len == 0 {
            break;
        }
        out.extend_from_slice(&bytes[..len]);
        bytes = &bytes[len + 2..];
    }
    out
}

async fn http_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> (u16, String, Vec<u8>, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = std::str::from_utf8(&resp[..split]).unwrap().to_owned();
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
    (status, head, body_bytes, json)
}

async fn issue_restricted_token(addr: SocketAddr, parent_token: &str, policy: Value) -> String {
    let body = policy.to_string();
    let headers = vec![("Authorization".into(), format!("Bearer {parent_token}"))];
    let (st, _, _, json) = http_raw(
        addr,
        "POST",
        "/v1/tokens/restrict",
        &headers,
        body.as_bytes(),
    )
    .await;
    assert_eq!(st, 200, "restrict failed: {json}");
    json["token"].as_str().unwrap().to_owned()
}

struct WsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
enum WsEvent {
    Ping(Vec<u8>),
    Text(String),
    Close(Option<(u16, String)>),
    Eof,
}

async fn ws_open_path(
    addr: SocketAddr,
    path: &str,
    headers: &[(String, String)],
) -> (u16, String, Vec<u8>, WsClient) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut wire = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n"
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
    let head = std::str::from_utf8(&buf[..split]).unwrap().to_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut rest = buf[split + 4..].to_vec();
    if status != 101 {
        let content_len = head.lines().find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        });
        if let Some(len) = content_len {
            while rest.len() < len {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                rest.extend_from_slice(&chunk[..n]);
            }
            rest.truncate(len);
        } else if head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
        {
            while !rest.windows(5).any(|w| w == b"0\r\n\r\n") {
                let mut chunk = [0u8; 1024];
                let n = stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                rest.extend_from_slice(&chunk[..n]);
            }
            rest = decode_chunked(&rest);
        }
    }
    let client = WsClient {
        stream,
        buf: if status == 101 {
            rest.clone()
        } else {
            Vec::new()
        },
    };
    (status, head, rest, client)
}

impl WsClient {
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mut frame = vec![0x80 | opcode];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload);
        self.stream.write_all(&frame).await.unwrap();
    }

    async fn send_text(&mut self, text: &str) {
        self.send_frame(0x1, text.as_bytes()).await;
    }

    async fn send_binary(&mut self, bytes: &[u8]) {
        self.send_frame(0x2, bytes).await;
    }

    async fn try_send_frame(&mut self, opcode: u8, payload: &[u8]) -> bool {
        let mut frame = vec![0x80 | opcode];
        if payload.len() < 126 {
            frame.push(0x80 | payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&[0, 0, 0, 0]);
        frame.extend_from_slice(payload);
        self.stream.write_all(&frame).await.is_ok()
    }

    async fn recv_event(&mut self) -> WsEvent {
        loop {
            match self.recv_raw_event().await {
                WsEvent::Ping(payload) => self.send_frame(0xA, &payload).await,
                event => return event,
            }
        }
    }

    async fn recv_raw_event(&mut self) -> WsEvent {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if self.buf.len() >= 2 {
                    let opcode = self.buf[0] & 0x0f;
                    let len_byte = self.buf[1] & 0x7f;
                    let (header_len, payload_len) = if len_byte < 126 {
                        (2usize, len_byte as usize)
                    } else if len_byte == 126 && self.buf.len() >= 4 {
                        (4, u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize)
                    } else if len_byte == 127 && self.buf.len() >= 10 {
                        (
                            10,
                            u64::from_be_bytes(self.buf[2..10].try_into().unwrap()) as usize,
                        )
                    } else {
                        (usize::MAX, 0)
                    };
                    if header_len != usize::MAX && self.buf.len() >= header_len + payload_len {
                        let payload = self.buf[header_len..header_len + payload_len].to_vec();
                        self.buf.drain(..header_len + payload_len);
                        match opcode {
                            0x1 => {
                                return WsEvent::Text(String::from_utf8(payload).unwrap());
                            }
                            0x8 => {
                                let parsed = if payload.len() >= 2 {
                                    let code = u16::from_be_bytes([payload[0], payload[1]]);
                                    let reason =
                                        String::from_utf8_lossy(&payload[2..]).into_owned();
                                    Some((code, reason))
                                } else {
                                    None
                                };
                                return WsEvent::Close(parsed);
                            }
                            0x9 => return WsEvent::Ping(payload),
                            _ => continue,
                        }
                    }
                }
                let mut chunk = [0u8; 4096];
                let n = self.stream.read(&mut chunk).await.unwrap();
                if n == 0 {
                    return WsEvent::Eof;
                }
                self.buf.extend_from_slice(&chunk[..n]);
            }
        })
        .await
        .expect("timed out waiting for WS frame")
    }

    async fn recv_close(&mut self) -> Option<(u16, String)> {
        match self.recv_event().await {
            WsEvent::Close(c) => c,
            WsEvent::Eof => None,
            other => panic!("expected WS close frame, got {other:?}"),
        }
    }

    async fn recv_json(&mut self) -> Value {
        match self.recv_event().await {
            WsEvent::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("expected text frame, got {other:?}"),
        }
    }
}

async fn open_signed_service(
    addr: SocketAddr,
    token: &str,
    identity: &str,
    key: &Ed25519KeyPair,
) -> WsClient {
    let mut headers = signed_headers(addr, "GET", "/v1/service", token, identity, key, b"");
    headers.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, head, body, ws) = ws_open_path(addr, "/v1/service", &headers).await;
    assert_eq!(
        st,
        101,
        "expected 101, got {st}: {}",
        String::from_utf8_lossy(&body)
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("sec-websocket-protocol: ting.service.1"),
        "missing negotiated subprotocol in headers:\n{head}"
    );
    ws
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

fn sample_declare_json(id: u64) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "declare",
        "params": {
            "commands": [
                {
                    "name": "spawn",
                    "doc": "Start an agent with a brief.\n\nReplies at once; check progress with ting lookup.",
                    "params": [
                        {"name": "name", "type": "text", "required": true, "doc": "Agent name"},
                        {"name": "brief", "type": "text", "required": true, "doc": "First message"},
                        {"name": "role", "type": "enum", "values": ["worker", "reviewer"], "doc": "Agent role (default worker)"}
                    ]
                },
                {
                    "name": "status",
                    "doc": "Show whether an agent is running.",
                    "params": [
                        {"name": "name", "type": "text", "required": true, "doc": "Agent name"}
                    ]
                }
            ]
        }
    })
    .to_string()
}

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../tests/fixtures/services/v1")
        .join(name);
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Compares a JSON-RPC error response against a fixture on protocol shape,
/// `jsonrpc`, `id`, `error.code`, non-empty `error.message`, and `error.data.name`
/// (not brittle prose equality).
fn assert_rpc_error_shape(actual: &Value, expected: &Value) {
    assert_eq!(actual["jsonrpc"], expected["jsonrpc"]);
    assert_eq!(actual["id"], expected["id"]);
    assert_eq!(actual.get("result"), None);
    assert_eq!(actual["error"]["code"], expected["error"]["code"]);
    assert!(
        actual["error"]["message"]
            .as_str()
            .is_some_and(|m| !m.is_empty()),
        "expected non-empty error.message in {actual}"
    );
    assert_eq!(
        actual["error"].get("data").and_then(|d| d.get("name")),
        expected["error"].get("data").and_then(|d| d.get("name")),
    );
}

/// Compares a Ting HTTP/login error body against a fixture on error code and
/// non-empty message string (not brittle prose equality).
fn assert_http_error_shape(actual: &Value, expected: &Value) {
    assert_eq!(actual["error"], expected["error"]);
    assert!(
        actual["message"].as_str().is_some_and(|m| !m.is_empty()),
        "expected non-empty message in {actual}"
    );
}

#[tokio::test]
async fn ws_upgrade_auth_subprotocol_query_replay_legacy_restricted() {
    let (h, svc_kp, _caller_kp) = start().await;

    // 02: wrong subprotocol & missing subprotocol
    let f02 = fixture("02_ws_upgrade_wrong_subprotocol.json");
    let f02_body: Value =
        serde_json::from_str(f02["exchange"][1]["raw_body"].as_str().unwrap()).unwrap();
    let (st, _, body, _) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), "ting.service.2".into())],
    )
    .await;
    assert_eq!(st, 422);
    assert_http_error_shape(&serde_json::from_slice::<Value>(&body).unwrap(), &f02_body);

    let (st, _, _, _) = ws_open_path(h.addr, "/v1/service", &[]).await;
    assert_eq!(st, 422);

    // 03: query string rejected (including bare ?)
    let f03 = fixture("03_ws_upgrade_query_secret.json");
    let f03_body: Value =
        serde_json::from_str(f03["exchange"][1]["raw_body"].as_str().unwrap()).unwrap();
    let (st, _, body, _) = ws_open_path(
        h.addr,
        &format!("/v1/service?token={TOK_1}"),
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 422);
    assert_http_error_shape(&serde_json::from_slice::<Value>(&body).unwrap(), &f03_body);

    let (st, _, _, _) = ws_open_path(
        h.addr,
        "/v1/service?",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 422);

    // 04: restricted token refused with 403 forbidden before discovery/identity checks
    let f04 = fixture("04_ws_upgrade_restricted_token.json");
    let f04_body: Value =
        serde_json::from_str(f04["exchange"][1]["raw_body"].as_str().unwrap()).unwrap();
    let rtok = issue_restricted_token(
        h.addr,
        TOK_1,
        json!({"tings": "*", "actions": "*", "identity": "*"}),
    )
    .await;
    let mut r_headers = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        &rtok,
        "service:example-1",
        &svc_kp,
        b"",
    );
    r_headers.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, _, body, _) = ws_open_path(h.addr, "/v1/service", &r_headers).await;
    assert_eq!(st, 403);
    assert_http_error_shape(&serde_json::from_slice::<Value>(&body).unwrap(), &f04_body);

    // Restricted token without proof headers also returns 403 forbidden
    let (st, _, body, _) = ws_open_path(
        h.addr,
        "/v1/service",
        &[
            ("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()),
            ("Authorization".into(), format!("Bearer {rtok}")),
            ("X-Ting-Identity".into(), "nonexistent:id".into()),
        ],
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), f04_body);

    // Legacy / unkeyed IAM rejected both unsigned and with ad-hoc proof
    let (st, _, body, _) = ws_open_path(
        h.addr,
        "/v1/service",
        &[
            ("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()),
            ("Authorization".into(), format!("Bearer {TOK_1}")),
            ("X-Ting-Identity".into(), "legacy:unkeyed".into()),
        ],
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "identity_proof"
    );
    let mut legacy_signed = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        TOK_1,
        "legacy:unkeyed",
        &svc_kp,
        b"",
    );
    legacy_signed.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, _, body, _) = ws_open_path(h.addr, "/v1/service", &legacy_signed).await;
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "identity_proof"
    );

    // Unsigned keyed IAM rejected
    let (st, _, body, _) = ws_open_path(
        h.addr,
        "/v1/service",
        &[
            ("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()),
            ("Authorization".into(), format!("Bearer {TOK_1}")),
            ("X-Ting-Identity".into(), "service:example-1".into()),
        ],
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "identity_proof"
    );

    // Wrong keypair rejected
    let (other_kp, _) = new_keypair();
    let mut wrong_key = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        TOK_1,
        "service:example-1",
        &other_kp,
        b"",
    );
    wrong_key.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, _, body, _) = ws_open_path(h.addr, "/v1/service", &wrong_key).await;
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "identity_proof"
    );

    // Closed IAM rejected with 410 Gone
    let mut closed_hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        TOK_1,
        "service:closed-1",
        &svc_kp,
        b"",
    );
    closed_hdrs.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, _, _, _) = ws_open_path(h.addr, "/v1/service", &closed_hdrs).await;
    assert_eq!(st, 410);

    // 01: valid signed GET succeeds, and replaying the exact same signed GET fails
    let mut signed = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        TOK_1,
        "service:example-1",
        &svc_kp,
        b"",
    );
    signed.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, head, _, ws1) = ws_open_path(h.addr, "/v1/service", &signed).await;
    assert_eq!(st, 101);
    assert!(
        head.to_ascii_lowercase()
            .contains("sec-websocket-protocol: ting.service.1")
    );
    let (st, _, body, _) = ws_open_path(h.addr, "/v1/service", &signed).await;
    assert_eq!(st, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["error"],
        "identity_proof"
    );

    drop(ws1);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0) && h.app.services.active_count() == 0
    })
    .await;
}

#[tokio::test]
async fn ws_login_frame_ok_invalid_and_timeout() {
    let (h, svc_kp, _) = start_with(TestConfig {
        service: ServiceConfig {
            login_timeout: Duration::from_millis(120),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;

    // 05: valid login frame then declare
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    let proof = proof_map_for_login(h.addr, TOK_1, "service:example-1", &svc_kp);
    let login = json!({
        "token": TOK_1,
        "identity": "service:example-1",
        "proof": proof,
    });
    ws.send_text(&login.to_string()).await;
    ws.send_text(&sample_declare_json(1)).await;
    let ack = ws.recv_json().await;
    assert_eq!(ack["jsonrpc"], "2.0");
    assert_eq!(ack["id"], 1);
    let rev = ack["result"]["revision"].as_str().unwrap();
    assert!(ting_services::is_valid_revision(rev));
    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0) && h.app.services.active_count() == 0
    })
    .await;

    assert!(!CloseCode::LoginRefused.should_reconnect());
    assert_eq!(CloseCode::from_code(4004), Some(CloseCode::LoginRefused));
    assert_eq!(CloseCode::LoginRefused.reason(), "login_refused");

    // 06: disallowed proof header in login frame -> unauthorized frame + close 4004 login_refused
    let f06 = fixture("06_ws_login_frame_invalid.json");
    let f06_in = f06["exchange"][0]["raw"].as_str().unwrap();
    let f06_out: Value = serde_json::from_str(f06["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    ws.send_text(f06_in).await;
    assert_http_error_shape(&ws.recv_json().await, &f06_out);
    assert_eq!(
        ws.recv_close().await,
        Some((4004, "login_refused".to_owned()))
    );
    drop(ws);

    // 61: wrong proof in login frame -> identity_proof frame + close 4004 login_refused
    let f61 = fixture("61_ws_login_frame_wrong_proof.json");
    let f61_out: Value = serde_json::from_str(f61["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    let (wrong_kp, _) = new_keypair();
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    let wrong_proof = proof_map_for_login(h.addr, TOK_1, "service:example-1", &wrong_kp);
    ws.send_text(
        &json!({"token": TOK_1, "identity": "service:example-1", "proof": wrong_proof}).to_string(),
    )
    .await;
    // The first declaration normally follows login without waiting for an ack.
    ws.send_text(&sample_declare_json(1)).await;
    assert_http_error_shape(&ws.recv_json().await, &f61_out);
    assert_eq!(
        ws.recv_close().await,
        Some((4004, "login_refused".to_owned()))
    );
    drop(ws);

    // Missing keys (legacy unkeyed IAM) in login frame -> identity_proof + close 4004 login_refused
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    ws.send_text(&json!({"token": TOK_1, "identity": "legacy:unkeyed", "proof": {}}).to_string())
        .await;
    assert_eq!(ws.recv_json().await["error"], "identity_proof");
    assert_eq!(
        ws.recv_close().await,
        Some((4004, "login_refused".to_owned()))
    );
    drop(ws);

    // Restricted token in login frame -> forbidden frame + close 4004 login_refused
    let rtok = issue_restricted_token(
        h.addr,
        TOK_1,
        json!({"tings": "*", "actions": "*", "identity": "*"}),
    )
    .await;
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    let rproof = proof_map_for_login(h.addr, &rtok, "service:example-1", &svc_kp);
    ws.send_text(
        &json!({"token": rtok, "identity": "service:example-1", "proof": rproof}).to_string(),
    )
    .await;
    assert_eq!(ws.recv_json().await["error"], "forbidden");
    assert_eq!(
        ws.recv_close().await,
        Some((4004, "login_refused".to_owned()))
    );
    drop(ws);

    // Temporary refusal #1: login timeout -> login_timeout frame + close WITHOUT 4004 (retry with backoff)
    let (st, _, _, mut ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    assert_eq!(ws.recv_json().await["error"], "login_timeout");
    assert_eq!(ws.recv_close().await, None);
    drop(ws);

    // Temporary refusal #2: busy connection limit on login frame -> busy frame + close WITHOUT 4004
    let (hb, svc_kp_b, _) = start_with(TestConfig {
        live: live::LiveLimits {
            per_client: 1,
            per_token: 1,
            global: 2,
            pending: 2,
        },
        ..Default::default()
    })
    .await;
    let mut active_ws = open_signed_service(hb.addr, TOK_1, "service:example-1", &svc_kp_b).await;
    active_ws.send_text(&sample_declare_json(1)).await;
    let _ = active_ws.recv_json().await;
    let (st, _, _, mut busy_ws) = ws_open_path(
        hb.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    let busy_proof = proof_map_for_login(hb.addr, TOK_1, "service:example-1", &svc_kp_b);
    busy_ws
        .send_text(
            &json!({"token": TOK_1, "identity": "service:example-1", "proof": busy_proof})
                .to_string(),
        )
        .await;
    assert_eq!(busy_ws.recv_json().await["error"], "busy");
    assert_eq!(busy_ws.recv_close().await, None);
    drop((busy_ws, active_ws));
    wait_for(Duration::from_secs(2), || {
        hb.app.live_connections.counts() == (0, 0) && hb.app.services.active_count() == 0
    })
    .await;

    // 4003 during an active session keeps its meaning; reconnecting with login frame then gets 4004
    let mut rev_ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    rev_ws.send_text(&sample_declare_json(1)).await;
    let _ = rev_ws.recv_json().await;
    let (st, _, _, _) = http_raw(
        h.addr,
        "DELETE",
        &format!("/v1/admin/tokens/{TOK_1_ID}"),
        &[("Authorization".into(), format!("Bearer {ADMIN_TOKEN}"))],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        rev_ws.recv_close().await,
        Some((4003, "revoked".to_owned()))
    );
    drop(rev_ws);

    let (st, _, _, mut reconn_ws) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    let reconn_proof = proof_map_for_login(h.addr, TOK_1, "service:example-1", &svc_kp);
    reconn_ws
        .send_text(
            &json!({"token": TOK_1, "identity": "service:example-1", "proof": reconn_proof})
                .to_string(),
        )
        .await;
    assert_eq!(reconn_ws.recv_json().await["error"], "unauthorized");
    assert_eq!(
        reconn_ws.recv_close().await,
        Some((4004, "login_refused".to_owned()))
    );
    drop(reconn_ws);

    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0) && h.app.services.active_count() == 0
    })
    .await;
}

#[tokio::test]
async fn declare_semantics_limits_errors_and_first_declare_timeout() {
    let (h, svc_kp, _) = start_with(TestConfig {
        service: ServiceConfig {
            first_declare_timeout: Duration::from_millis(150),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;

    // First-declare timeout closes with 4001 protocol_error
    let mut ws_timeout = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    assert_eq!(
        ws_timeout.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::ProtocolError.code(),
            CloseCode::ProtocolError.reason().into()
        )))
    );
    drop(ws_timeout);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // Valid declare (12), invalid enum (14), duplicate key (58), invalid envelope (37),
    // unknown method (38), invalid command name (39), reused id, empty declare (13),
    // 64/16 limits, 128 KiB cap, and parse error -> -32700 + 4001 (08/36).
    let (h, svc_kp, _) = start().await;
    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;

    // 12_ws_declare_ok
    let f12 = fixture("12_ws_declare_ok.json");
    ws.send_text(f12["exchange"][0]["raw"].as_str().unwrap())
        .await;
    let r1 = ws.recv_json().await;
    assert_eq!(r1["id"], 1);
    let rev1 = r1["result"]["revision"].as_str().unwrap().to_owned();
    assert!(ting_services::is_valid_revision(&rev1));

    // 14_ws_declare_invalid_enum -> -32602, preserves rev1
    let f14 = fixture("14_ws_declare_invalid_enum.json");
    let f14_out: Value = serde_json::from_str(f14["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    ws.send_text(f14["exchange"][0]["raw"].as_str().unwrap())
        .await;
    assert_rpc_error_shape(&ws.recv_json().await, &f14_out);
    assert_eq!(
        h.app
            .services
            .active_generation("iam-k2p9x")
            .unwrap()
            .1
            .as_deref(),
        Some(rev1.as_str())
    );

    // 38_rpc_error_32601_method_not_found
    let f38 = fixture("38_rpc_error_32601_method_not_found.json");
    let f38_out: Value = serde_json::from_str(f38["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    ws.send_text(f38["exchange"][0]["raw"].as_str().unwrap())
        .await;
    assert_rpc_error_shape(&ws.recv_json().await, &f38_out);

    // 39_rpc_error_32602_invalid_params
    let f39 = fixture("39_rpc_error_32602_invalid_params.json");
    let f39_out: Value = serde_json::from_str(f39["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    ws.send_text(f39["exchange"][0]["raw"].as_str().unwrap())
        .await;
    assert_rpc_error_shape(&ws.recv_json().await, &f39_out);

    // 58_ws_declare_duplicate_key
    let f58 = fixture("58_ws_declare_duplicate_key.json");
    let f58_out: Value = serde_json::from_str(f58["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    ws.send_text(f58["exchange"][0]["raw"].as_str().unwrap())
        .await;
    assert_rpc_error_shape(&ws.recv_json().await, &f58_out);

    // Duplicate top-level "id" key cannot be correlated: echoes id: null with -32600.
    ws.send_text(r#"{"jsonrpc":"2.0","id":6,"id":7,"method":"declare","params":{"commands":[]}}"#)
        .await;
    assert_rpc_error_shape(
        &ws.recv_json().await,
        &json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}}),
    );

    // Valid-syntax unsafe exponent (1e400) -> -32600 with unambiguous id (stays open).
    ws.send_text(r#"{"jsonrpc":"2.0","id":8,"method":"declare","params":{"n":1e400}}"#)
        .await;
    assert_rpc_error_shape(
        &ws.recv_json().await,
        &json!({"jsonrpc":"2.0","id":8,"error":{"code":-32600,"message":"Invalid Request"}}),
    );

    // 37_rpc_error_32600_invalid_request (using id 9 because id 1 was already used)
    ws.send_text(r#"{"jsonrpc":"1.0","id":9,"method":"declare","params":{"commands":[]}}"#)
        .await;
    assert_rpc_error_shape(
        &ws.recv_json().await,
        &json!({"jsonrpc":"2.0","id":9,"error":{"code":-32600,"message":"Invalid Request"}}),
    );

    // Reused ID (id: 1) rejected with -32600
    ws.send_text(r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[]}}"#)
        .await;
    assert_eq!(ws.recv_json().await["error"]["code"], -32600);

    // 64 commands with 16 params accepted
    let mut cmds_64 = Vec::new();
    for i in 0..64 {
        let params: Vec<Value> = (0..16)
            .map(|p| json!({"name": format!("p{p}"), "type": "text", "doc": "d"}))
            .collect();
        cmds_64.push(json!({"name": format!("cmd-{i}"), "doc": "d", "params": params}));
    }
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":10,"method":"declare","params":{"commands":cmds_64}})
            .to_string(),
    )
    .await;
    let r10 = ws.recv_json().await;
    assert_eq!(r10["id"], 10);
    let rev10 = r10["result"]["revision"].as_str().unwrap().to_owned();
    assert_ne!(rev10, rev1);

    // 65 commands rejected (-32602), rev10 preserved
    let mut cmds_65 = cmds_64.clone();
    cmds_65.push(json!({"name": "cmd-64", "doc": "d", "params": []}));
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":11,"method":"declare","params":{"commands":cmds_65}})
            .to_string(),
    )
    .await;
    assert_eq!(ws.recv_json().await["error"]["code"], -32602);
    assert_eq!(
        h.app
            .services
            .active_generation("iam-k2p9x")
            .unwrap()
            .1
            .as_deref(),
        Some(rev10.as_str())
    );

    // 17 params rejected (-32602)
    let params_17: Vec<Value> = (0..17)
        .map(|p| json!({"name": format!("p{p}"), "type": "text", "doc": "d"}))
        .collect();
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":12,"method":"declare","params":{"commands":[{"name":"too-many","doc":"d","params":params_17}]}})
            .to_string(),
    )
    .await;
    assert_eq!(ws.recv_json().await["error"]["code"], -32602);

    // 13_ws_declare_empty clears offered commands while staying connected
    ws.send_text(r#"{"jsonrpc":"2.0","id":13,"method":"declare","params":{"commands":[]}}"#)
        .await;
    let r13 = ws.recv_json().await;
    let rev13 = r13["result"]["revision"].as_str().unwrap().to_owned();
    assert_ne!(rev13, rev10);

    // 08 / 36: unparseable JSON sends -32700 (id null) AND closes with 4001 protocol_error
    let f08 = fixture("08_ws_close_4001_protocol_error.json");
    let f08_out: Value = serde_json::from_str(f08["exchange"][1]["raw"].as_str().unwrap()).unwrap();
    ws.send_text(f08["exchange"][0]["raw"].as_str().unwrap())
        .await;
    assert_rpc_error_shape(&ws.recv_json().await, &f08_out);
    assert_eq!(
        ws.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::ProtocolError.code(),
            CloseCode::ProtocolError.reason().into()
        )))
    );
    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // Mixed duplicate-key + syntax error must still send -32700 and close with 4001.
    let mut ws_mix = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws_mix
        .send_text(r#"{"jsonrpc":"2.0","id":1,"id":2, BROKEN"#)
        .await;
    assert_rpc_error_shape(&ws_mix.recv_json().await, &f08_out);
    assert_eq!(
        ws_mix.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::ProtocolError.code(),
            CloseCode::ProtocolError.reason().into()
        )))
    );
    drop(ws_mix);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // Frame > 128 KiB rejected and closes connection
    let mut ws2 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let big_doc = "x".repeat(MAX_FRAME_BYTES);
    let oversized = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "declare",
        "params": {"commands": [{"name": "big", "doc": big_doc, "params": []}]}
    })
    .to_string();
    assert!(oversized.len() > MAX_FRAME_BYTES);
    ws2.send_text(&oversized).await;
    assert!(matches!(
        ws2.recv_event().await,
        WsEvent::Close(_) | WsEvent::Eof
    ));
    drop(ws2);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // Binary frame closes with 4001 protocol_error
    let mut ws3 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws3.send_binary(b"\x01\x02\x03").await;
    assert_eq!(
        ws3.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::ProtocolError.code(),
            CloseCode::ProtocolError.reason().into()
        )))
    );
    drop(ws3);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;
}

#[tokio::test]
async fn generation_replacement_writer_ordering_and_close_codes() {
    let (h, svc_kp, _) = start_with(TestConfig {
        service: ServiceConfig {
            self_check_interval: Duration::from_millis(80),
            ..Default::default()
        },
        ..Default::default()
    })
    .await;

    // 07: second socket replaces first with 4000 replaced; delayed drop of old socket
    // does not remove the new generation or its declaration.
    let mut ws1 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws1.send_text(&sample_declare_json(1)).await;
    let rev1 = ws1.recv_json().await["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let gen1 = h.app.services.active_generation("iam-k2p9x").unwrap().0;

    let mut ws2 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    assert_eq!(
        ws1.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Replaced.code(),
            CloseCode::Replaced.reason().into()
        )))
    );
    ws2.send_text(&sample_declare_json(1)).await;
    let rev2 = ws2.recv_json().await["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev2, rev1);
    let gen2 = h.app.services.active_generation("iam-k2p9x").unwrap().0;
    assert!(gen2 > gen1);

    // Drop old socket late — gen2 and rev2 must remain intact!
    drop(ws1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.app.services.active_generation("iam-k2p9x"),
        Some((gen2, Some(rev2.clone())))
    );

    // Single ordered writer: an outbound frame handed off before declare ack flushes
    // strictly BEFORE the declare ack on the wire, and rev3 is not active until ack.
    let writer = h.app.services.writer_for_test("iam-k2p9x").unwrap();
    let reservation = writer.try_reserve().unwrap();
    // Second concurrent reservation is immediately refused with 429 busy (no queue).
    assert_eq!(writer.try_reserve().err().unwrap().0, 429);
    // Send declare while writer slot is held; declare cannot overtake the reserved frame.
    ws2.send_text(r#"{"jsonrpc":"2.0","id":2,"method":"declare","params":{"commands":[]}}"#)
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    // Still rev2 while reservation is held!
    assert_eq!(
        h.app
            .services
            .active_generation("iam-k2p9x")
            .unwrap()
            .1
            .as_deref(),
        Some(rev2.as_str())
    );
    let synthetic_invoke =
        json!({"jsonrpc":"2.0","id":99,"method":"invoke","params":{"revision":rev2}}).to_string();
    reservation.handoff(synthetic_invoke).unwrap();
    let first_wire = ws2.recv_json().await;
    let second_wire = ws2.recv_json().await;
    assert_eq!(first_wire["method"], "invoke");
    assert_eq!(first_wire["id"], 99);
    assert_eq!(second_wire["id"], 2);
    let rev3 = second_wire["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rev3, rev2);
    assert_eq!(
        h.app
            .services
            .active_generation("iam-k2p9x")
            .unwrap()
            .1
            .as_deref(),
        Some(rev3.as_str())
    );

    // 09: credential expiry -> 4002 expired
    h.app.services.set_expiry_for_test("iam-k2p9x", now() - 1);
    assert_eq!(
        ws2.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Expired.code(),
            CloseCode::Expired.reason().into()
        )))
    );
    drop(ws2);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // 10a: token revocation -> 4003 revoked
    let mut ws3 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws3.send_text(&sample_declare_json(1)).await;
    let _ = ws3.recv_json().await;
    let (st, _, _, _) = http_raw(
        h.addr,
        "DELETE",
        &format!("/v1/admin/tokens/{TOK_1_ID}"),
        &[("Authorization".into(), format!("Bearer {ADMIN_TOKEN}"))],
        b"",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        ws3.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Revoked.code(),
            CloseCode::Revoked.reason().into()
        )))
    );
    drop(ws3);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // 10b: IAM closure -> 4003 revoked (using TOK_2)
    let mut ws4 = open_signed_service(h.addr, TOK_2, "service:example-1", &svc_kp).await;
    ws4.send_text(&sample_declare_json(1)).await;
    let _ = ws4.recv_json().await;
    let close_body = json!({"reason": "retired"}).to_string();
    let close_hdrs = signed_headers(
        h.addr,
        "POST",
        "/v1/iam/close",
        TOK_2,
        "service:example-1",
        &svc_kp,
        close_body.as_bytes(),
    );
    let (st, _, _, _) = http_raw(
        h.addr,
        "POST",
        "/v1/iam/close",
        &close_hdrs,
        close_body.as_bytes(),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        ws4.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Revoked.code(),
            CloseCode::Revoked.reason().into()
        )))
    );
    drop(ws4);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // 11: server shutdown -> 1001 going away
    let (h2, svc_kp2, _) = start().await;
    let mut ws5 = open_signed_service(h2.addr, TOK_1, "service:example-1", &svc_kp2).await;
    ws5.send_text(&sample_declare_json(1)).await;
    let _ = ws5.recv_json().await;
    h2.app.shutdown.begin();
    assert_eq!(
        ws5.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::GoingAway.code(),
            CloseCode::GoingAway.reason().into()
        )))
    );
    drop(ws5);
    wait_for(Duration::from_secs(2), || {
        h2.app.live_connections.counts() == (0, 0) && h2.app.services.active_count() == 0
    })
    .await;
}

#[tokio::test]
async fn shared_connection_limits_do_not_leak_and_preserve_live() {
    let (h, svc_kp, caller_kp) = start_with(TestConfig {
        live: live::LiveLimits {
            per_client: 2,
            per_token: 3,
            global: 4,
            pending: 2,
        },
        ..Default::default()
    })
    .await;

    // Open 1 /v1/live + 1 /v1/service for service:example-1 (per_client = 2)
    let live_hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/live",
        TOK_1,
        "service:example-1",
        &svc_kp,
        b"",
    );
    let (st, _, _, live1) = ws_open_path(h.addr, "/v1/live", &live_hdrs).await;
    assert_eq!(st, 101);

    let svc1 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    assert_eq!(h.app.live_connections.counts(), (2, 0));

    // 3rd connection for same client hits per_client = 2 -> 429 before upgrade
    let mut svc_over = signed_headers(
        h.addr,
        "GET",
        "/v1/service",
        TOK_1,
        "service:example-1",
        &svc_kp,
        b"",
    );
    svc_over.push(("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into()));
    let (st, _, _, _) = ws_open_path(h.addr, "/v1/service", &svc_over).await;
    assert_eq!(st, 429);

    // Caller takes the 3rd per_token slot on /v1/live
    let caller_live_hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/live",
        TOK_1,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, live2) = ws_open_path(h.addr, "/v1/live", &caller_live_hdrs).await;
    assert_eq!(st, 101);
    assert_eq!(h.app.live_connections.counts(), (3, 0));

    // Pending cap shared across /v1/live and /v1/service (global = 4 -> 1 slot left)
    let (st, _, _, p1) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    assert_eq!(h.app.live_connections.counts(), (4, 1));
    let (st, _, _, _) = ws_open_path(h.addr, "/v1/live", &[]).await;
    assert_eq!(st, 429);

    drop((live1, live2, svc1, p1));
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0) && h.app.services.active_count() == 0
    })
    .await;
}

#[tokio::test]
async fn discovery_list_help_visibility_restricted_and_slugs() {
    let (h, svc_kp, caller_kp) = start().await;

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws.send_text(&sample_declare_json(1)).await;
    let rev = ws.recv_json().await["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    // 17: GET /v1/tings/t-12345/commands
    let mut hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    // X-Ting-Names: true must NOT decorate ListCommandsResponse
    hdrs.push(("X-Ting-Names".into(), "true".into()));
    let (st, _, raw, val) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &hdrs, b"").await;
    assert_eq!(st, 200);
    let parsed: ListCommandsResponse = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed.next, None);
    assert_eq!(parsed.commands.len(), 2);
    assert_eq!(parsed.commands[0].name, "spawn");
    assert_eq!(parsed.commands[0].service, "iam-k2p9x");
    assert_eq!(
        parsed.commands[0].reference.to_string(),
        format!("t-12345/iam-k2p9x/spawn@{rev}")
    );
    assert_eq!(parsed.commands[0].summary, "Start an agent with a brief.");
    assert_eq!(parsed.commands[1].name, "status");
    assert_eq!(val.get("actor_names"), None);
    assert_eq!(val.get("ting_slugs"), None);

    // Listing by slug resolves to canonical t-12345 in ref
    let slug_hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/primary/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw, _) =
        http_raw(h.addr, "GET", "/v1/tings/primary/commands", &slug_hdrs, b"").await;
    assert_eq!(st, 200);
    let parsed_slug: ListCommandsResponse = serde_json::from_slice(&raw).unwrap();
    assert_eq!(parsed_slug.commands[0].reference.ting, "t-12345");

    // 19: GET /v1/tings/t-12345/commands/iam-k2p9x/spawn (also with X-Ting-Names: true)
    let mut help_hdrs = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands/iam-k2p9x/spawn",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    help_hdrs.push(("X-Ting-Names".into(), "true".into()));
    let (st, _, raw, val) = http_raw(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands/iam-k2p9x/spawn",
        &help_hdrs,
        b"",
    )
    .await;
    assert_eq!(st, 200);
    let help: HelpCommandResponse = serde_json::from_slice(&raw).unwrap();
    assert_eq!(help.name, "spawn");
    assert_eq!(
        help.doc,
        "Start an agent with a brief.\n\nReplies at once; check progress with ting lookup."
    );
    assert_eq!(help.params.len(), 3);
    assert_eq!(
        help.params[2].values.as_deref(),
        Some(&["worker".to_owned(), "reviewer".to_owned()][..])
    );
    assert_eq!(val.get("actor_names"), None);

    // 20: restricted tokens refused with 403 forbidden BEFORE slug resolution or discovery
    let f20 = fixture("20_http_list_restricted_forbidden.json");
    let f20_body: Value =
        serde_json::from_str(f20["exchange"][1]["raw_body"].as_str().unwrap()).unwrap();
    let rtok = issue_restricted_token(
        h.addr,
        TOK_2,
        json!({"tings": "*", "actions": "*", "identity": "*"}),
    )
    .await;
    for path in [
        "/v1/tings/t-12345/commands",
        "/v1/tings/nonexistent-slug/commands",
        "/v1/tings/t-99999/commands",
        "/v1/tings/t-12345/commands/iam-k2p9x/spawn",
        "/v1/tings/nonexistent-slug/commands/iam-00000/nope",
    ] {
        let rh = signed_headers(
            h.addr,
            "GET",
            path,
            &rtok,
            "claude:caller-1",
            &caller_kp,
            b"",
        );
        let (st, _, _, body) = http_raw(h.addr, "GET", path, &rh, b"").await;
        assert_eq!(st, 403, "path {path}");
        assert_http_error_shape(&body, &f20_body);
    }

    // Absent, archived, and unjoined tings all return indistinguishable 404 not_found
    let mut not_found_bodies = Vec::new();
    for path in [
        "/v1/tings/t-99999/commands",
        "/v1/tings/t-34567/commands",
        "/v1/tings/t-23456/commands",
        "/v1/tings/t-99999/commands/iam-k2p9x/spawn",
        "/v1/tings/t-34567/commands/iam-k2p9x/spawn",
        "/v1/tings/t-23456/commands/iam-k2p9x/spawn",
        "/v1/tings/t-12345/commands/iam-k2p9x/unknown",
        "/v1/tings/t-12345/commands/iam-00000/spawn",
    ] {
        let ch = signed_headers(
            h.addr,
            "GET",
            path,
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            b"",
        );
        let (st, _, _, body) = http_raw(h.addr, "GET", path, &ch, b"").await;
        assert_eq!(st, 404, "path {path}");
        not_found_bodies.push(body);
    }
    for b in &not_found_bodies[1..] {
        assert_eq!(b, &not_found_bodies[0]);
    }

    // Deprecated slugs on failed service authorization (unjoined or archived tings)
    // must NOT emit x-ting-warning headers, matching missing slugs.
    {
        let db = h.app.db().unwrap();
        db.execute(
            "INSERT INTO ting_slugs(slug,ting_id,created_ms) VALUES
             ('old-alpha','t-12345',0),
             ('old-unjoined','t-23456',0),
             ('old-archived','t-34567',0)",
            [],
        )
        .unwrap();
    }
    for path in [
        "/v1/tings/old-unjoined/commands",
        "/v1/tings/old-archived/commands",
        "/v1/tings/old-unjoined/commands/iam-k2p9x/spawn",
        "/v1/tings/old-archived/commands/iam-k2p9x/spawn",
    ] {
        let ch = signed_headers(
            h.addr,
            "GET",
            path,
            TOK_2,
            "claude:caller-1",
            &caller_kp,
            b"",
        );
        let (st, head, _, body) = http_raw(h.addr, "GET", path, &ch, b"").await;
        assert_eq!(st, 404, "path {path}");
        assert_eq!(body, not_found_bodies[0], "path {path}");
        assert!(
            !head.to_ascii_lowercase().contains("x-ting-warning"),
            "must not emit deprecation warning on 404 for {path}: {head}"
        );
    }
    // Deprecated slug on an authorized live joined ting still works and emits the warning.
    let ch_dep = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/old-alpha/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, head, _, _) =
        http_raw(h.addr, "GET", "/v1/tings/old-alpha/commands", &ch_dep, b"").await;
    assert_eq!(st, 200);
    assert!(head.to_ascii_lowercase().contains("x-ting-warning"));

    // UTF-8 summary truncation at <= 256 bytes
    let euros = "€".repeat(100); // 300 bytes -> 85 * 3 = 255 bytes
    ws.send_text(
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "declare",
            "params": {"commands": [{"name": "euro", "doc": format!("{euros}\n\nSecond paragraph."), "params": []}]}
        })
        .to_string(),
    )
    .await;
    let _ = ws.recv_json().await;
    let ch = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw, _) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &ch, b"").await;
    assert_eq!(st, 200);
    let list_euro: ListCommandsResponse = serde_json::from_slice(&raw).unwrap();
    assert_eq!(list_euro.commands[0].summary.len(), 255);
    assert_eq!(list_euro.commands[0].summary.chars().count(), 85);

    // Service leaving the ting immediately hides its commands from list & help
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-k2p9x' AND ting_id='t-12345'",
            [],
        )
        .unwrap();
    }
    let ch = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw, _) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &ch, b"").await;
    assert_eq!(st, 200);
    let after_leave: ListCommandsResponse = serde_json::from_slice(&raw).unwrap();
    assert!(after_leave.commands.is_empty());
    let hh = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands/iam-k2p9x/euro",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, _) = http_raw(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands/iam-k2p9x/euro",
        &hh,
        b"",
    )
    .await;
    assert_eq!(st, 404);

    // Rejoin service, then disconnect -> immediately hidden
    {
        let db = h.app.db().unwrap();
        db.execute(
            "INSERT INTO joined_tings VALUES('iam-k2p9x','t-12345','e9')",
            [],
        )
        .unwrap();
    }
    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;
    let ch = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw, _) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &ch, b"").await;
    assert_eq!(st, 200);
    assert!(
        serde_json::from_slice::<ListCommandsResponse>(&raw)
            .unwrap()
            .commands
            .is_empty()
    );
}

#[tokio::test]
async fn discovery_pagination_50_commands_64kib_256_members_and_cursors() {
    let (h, svc_kp, caller_kp) = start().await;

    // Register a second caller in t-12345 to verify cursor binding to caller
    let (caller2_kp, caller2_keys) = new_keypair();
    {
        let db = h.app.db().unwrap();
        db.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
             VALUES ('s-c2','iam-call2','default','identity','claude:caller-2','Caller2','','agent',?1)",
            [caller2_keys],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings VALUES('iam-call2','t-12345','ec2')",
            [],
        )
        .unwrap();
        // Also join caller-1 to t-23456 so we can verify cross-ting cursor rejection
        db.execute(
            "INSERT INTO joined_tings VALUES('iam-def23','t-23456','ec3')",
            [],
        )
        .unwrap();
    }

    // 1. 50-command cap: declare 55 commands on iam-k2p9x
    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let cmds: Vec<Value> = (0..55)
        .map(|i| json!({"name": format!("c-{i:02}"), "doc": "Short summary.", "params": []}))
        .collect();
    ws.send_text(
        &json!({"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":cmds}}).to_string(),
    )
    .await;
    let _ = ws.recv_json().await;

    let ch1 = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw1, _) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &ch1, b"").await;
    assert_eq!(st, 200);
    assert!(raw1.len() <= 64 * 1024);
    let p1: ListCommandsResponse = serde_json::from_slice(&raw1).unwrap();
    assert_eq!(p1.commands.len(), 50);
    let cursor1 = p1.next.clone().expect("expected cursor after 50 commands");

    // Stale/tampered/cross-ting/cross-caller/cross-filter cursors all return 422
    for (path, identity, kp) in [
        (
            "/v1/tings/t-12345/commands?cursor=not-valid!!!",
            "claude:caller-1",
            &caller_kp,
        ),
        (
            &format!("/v1/tings/t-12345/commands?cursor={cursor1}x"),
            "claude:caller-1",
            &caller_kp,
        ),
        (
            &format!("/v1/tings/t-23456/commands?cursor={cursor1}"),
            "claude:caller-1",
            &caller_kp,
        ),
        (
            &format!("/v1/tings/t-12345/commands?cursor={cursor1}"),
            "claude:caller-2",
            &caller2_kp,
        ),
        (
            &format!("/v1/tings/t-12345/commands?cursor={cursor1}&extra=1"),
            "claude:caller-1",
            &caller_kp,
        ),
    ] {
        let h_bad = signed_headers(h.addr, "GET", path, TOK_2, identity, kp, b"");
        let (st, _, _, body) = http_raw(h.addr, "GET", path, &h_bad, b"").await;
        assert_eq!(st, 422, "expected 422 for {path}, got {body}");
    }

    // Page 2 delivers the remaining 5 commands in order with next: null
    let p2_path = format!("/v1/tings/t-12345/commands?cursor={cursor1}");
    let ch2 = signed_headers(
        h.addr,
        "GET",
        &p2_path,
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw2, _) = http_raw(h.addr, "GET", &p2_path, &ch2, b"").await;
    assert_eq!(st, 200);
    let p2: ListCommandsResponse = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(p2.commands.len(), 5);
    assert_eq!(p2.next, None);
    let mut all_names: Vec<String> = p1
        .commands
        .into_iter()
        .chain(p2.commands)
        .map(|c| c.name)
        .collect();
    all_names.dedup();
    assert_eq!(all_names.len(), 55);
    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;

    // 2. Byte-cap boundary including cursor field
    let (h_small, svc_kp_s, caller_kp_s) = start_with(TestConfig {
        service: ServiceConfig {
            max_list_bytes: 900,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;
    let mut ws_s = open_signed_service(h_small.addr, TOK_1, "service:example-1", &svc_kp_s).await;
    let cmds_big: Vec<Value> = (0..10)
        .map(|i| {
            json!({
                "name": format!("big-{i:02}"),
                "doc": "a".repeat(240),
                "params": []
            })
        })
        .collect();
    ws_s.send_text(
        &json!({"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":cmds_big}})
            .to_string(),
    )
    .await;
    let _ = ws_s.recv_json().await;

    let mut seen = Vec::new();
    let mut next: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let path = match &next {
            Some(c) => format!("/v1/tings/t-12345/commands?cursor={c}"),
            None => "/v1/tings/t-12345/commands".into(),
        };
        let hdrs = signed_headers(
            h_small.addr,
            "GET",
            &path,
            TOK_2,
            "claude:caller-1",
            &caller_kp_s,
            b"",
        );
        let (st, _, raw, _) = http_raw(h_small.addr, "GET", &path, &hdrs, b"").await;
        assert_eq!(st, 200);
        assert!(
            raw.len() <= 900,
            "page {pages} exceeded byte cap: {} > 900",
            raw.len()
        );
        let resp: ListCommandsResponse = serde_json::from_slice(&raw).unwrap();
        seen.extend(resp.commands.into_iter().map(|c| c.name));
        next = resp.next;
        if next.is_none() {
            break;
        }
        assert!(pages < 20, "pagination did not terminate");
    }
    assert!(pages >= 4, "expected byte-cap pagination across >=4 pages");
    assert_eq!(seen.len(), 10);
    drop(ws_s);

    // 3. 256-member probe bound including nonmembers & empty declarations:
    // Register 260 non-member/empty services before a real member `iam-zzzzz` in registry.
    let (h_mem, svc_kp_m, caller_kp_m) = start().await;
    let mut guards = Vec::new();
    {
        let mut db = h_mem.app.db().unwrap();
        let tx = db.transaction().unwrap();
        for i in 0..260u32 {
            let iam = format!("iam-a{i:04}");
            let ext = format!("svc:nonmem-{i}");
            let keys = ting_proof::public_keys(&svc_kp_m, [7u8; 32]);
            tx.execute(
                "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
                 VALUES (?1,?2,'default','identity',?3,'S','','agent',?4)",
                params![format!("s-nm-{i}"), iam, ext, keys],
            )
            .unwrap();
        }
        let keys_z = ting_proof::public_keys(&svc_kp_m, [7u8; 32]);
        tx.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
             VALUES ('s-z','iam-zzzzz','default','identity','svc:z','Z','','agent',?1)",
            [keys_z],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO joined_tings VALUES('iam-zzzzz','t-12345','ez')",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    for i in 0..260u32 {
        let iam = format!("iam-a{i:04}");
        let mut call = api::Call::test(&h_mem.app);
        call.token = TOK_1.into();
        call.identity = format!("svc:nonmem-{i}");
        let reg = h_mem
            .app
            .services
            .register_for_test(iam, TOK_1_ID.into(), Arc::new(call))
            .unwrap();
        guards.push(reg.guard);
    }

    // Real service `iam-zzzzz` connected over WebSocket with a declared command
    let mut ws_z = open_signed_service(h_mem.addr, TOK_1, "svc:z", &svc_kp_m).await;
    ws_z.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"tail","doc":"At the end.","params":[]}]}}"#,
    )
    .await;
    let _ = ws_z.recv_json().await;

    // Page 1 probes 256 nonmembers -> returns empty commands list + confidential opaque cursor!
    let ch1 = signed_headers(
        h_mem.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp_m,
        b"",
    );
    let (st, _, raw1, _) =
        http_raw(h_mem.addr, "GET", "/v1/tings/t-12345/commands", &ch1, b"").await;
    assert_eq!(st, 200);
    let page1: ListCommandsResponse = serde_json::from_slice(&raw1).unwrap();
    assert!(page1.commands.is_empty());
    let c1 = page1
        .next
        .expect("must continue even on empty page after 256 probes");

    // Continuation token must NOT expose any hidden nonmember IAM (neither raw nor base64-decoded),
    // and repeated calls must use fresh nonces producing distinct opaque tokens of equal length.
    let decoded_c1 = B64.decode(&c1).unwrap();
    assert!(
        !c1.contains("iam-a") && !String::from_utf8_lossy(&decoded_c1).contains("iam-a"),
        "cursor leaked hidden nonmember IAM"
    );
    assert!(
        !decoded_c1.windows(5).any(|w| w == b"iam-a"),
        "decoded cursor bytes leaked hidden nonmember IAM"
    );
    let ch1b = signed_headers(
        h_mem.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp_m,
        b"",
    );
    let (st, _, raw1b, _) =
        http_raw(h_mem.addr, "GET", "/v1/tings/t-12345/commands", &ch1b, b"").await;
    assert_eq!(st, 200);
    let page1b: ListCommandsResponse = serde_json::from_slice(&raw1b).unwrap();
    let c1b = page1b.next.unwrap();
    assert_ne!(c1, c1b, "cursor encryption must use a fresh nonce");
    assert_eq!(
        c1.len(),
        c1b.len(),
        "cursor length must be constant so hidden ID length never leaks"
    );

    // Page 2 probes remaining 4 nonmembers + iam-zzzzz -> returns `tail` with next: null!
    for cursor in [&c1, &c1b] {
        let p2_path = format!("/v1/tings/t-12345/commands?cursor={cursor}");
        let ch2 = signed_headers(
            h_mem.addr,
            "GET",
            &p2_path,
            TOK_2,
            "claude:caller-1",
            &caller_kp_m,
            b"",
        );
        let (st, _, raw2, _) = http_raw(h_mem.addr, "GET", &p2_path, &ch2, b"").await;
        assert_eq!(st, 200);
        let page2: ListCommandsResponse = serde_json::from_slice(&raw2).unwrap();
        assert_eq!(page2.commands.len(), 1);
        assert_eq!(page2.commands[0].service, "iam-zzzzz");
        assert_eq!(page2.commands[0].name, "tail");
        assert_eq!(page2.next, None);
    }

    drop(ws_z);
    drop(guards);

    // 4. Byte-boundary cursor when `last_finished_iam` is an inaccessible nonmember:
    // iam-a0001 (member, 1 big cmd) -> iam-b0002 (nonmember!) -> iam-c0003 (member, 1 big cmd)
    // With max_list_bytes = 600, page 1 emits iam-a0001's command, skips iam-b0002, and hits the
    // byte cap on iam-c0003 -> cursor seeks past iam-b0002 without exposing `iam-b0002`!
    let (h_bb, svc_kp_bb, caller_kp_bb) = start_with(TestConfig {
        service: ServiceConfig {
            max_list_bytes: 600,
            ..ServiceConfig::default()
        },
        live: live::LiveLimits::default(),
    })
    .await;
    {
        let mut db = h_bb.app.db().unwrap();
        let tx = db.transaction().unwrap();
        let keys = ting_proof::public_keys(&svc_kp_bb, [7u8; 32]);
        for (sid, iam, ext, joined) in [
            ("s-bb1", "iam-a0001", "svc:bb1", true),
            ("s-bb2", "iam-b0002", "svc:bb2", false),
            ("s-bb3", "iam-c0003", "svc:bb3", true),
        ] {
            tx.execute(
                "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
                 VALUES (?1,?2,'default','identity',?3,'S','','agent',?4)",
                params![sid, iam, ext, keys],
            )
            .unwrap();
            if joined {
                tx.execute("INSERT INTO joined_tings VALUES(?1,'t-12345','e')", [iam])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }
    let mut ws_bb1 = open_signed_service(h_bb.addr, TOK_1, "svc:bb1", &svc_kp_bb).await;
    let mut ws_bb2 = open_signed_service(h_bb.addr, TOK_1, "svc:bb2", &svc_kp_bb).await;
    let mut ws_bb3 = open_signed_service(h_bb.addr, TOK_1, "svc:bb3", &svc_kp_bb).await;
    let big_doc = "b".repeat(220);
    for (ws_i, name) in [
        (&mut ws_bb1, "first"),
        (&mut ws_bb2, "secret"),
        (&mut ws_bb3, "third"),
    ] {
        ws_i.send_text(
            &json!({"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":name,"doc":big_doc,"params":[]}]}}).to_string(),
        )
        .await;
        let _ = ws_i.recv_json().await;
    }
    let ch_bb1 = signed_headers(
        h_bb.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp_bb,
        b"",
    );
    let (st, _, raw_bb1, _) =
        http_raw(h_bb.addr, "GET", "/v1/tings/t-12345/commands", &ch_bb1, b"").await;
    assert_eq!(st, 200);
    assert!(raw_bb1.len() <= 600);
    let p_bb1: ListCommandsResponse = serde_json::from_slice(&raw_bb1).unwrap();
    assert_eq!(p_bb1.commands.len(), 1);
    assert_eq!(p_bb1.commands[0].name, "first");
    let c_bb = p_bb1.next.expect("must paginate past nonmember");
    let dec_bb = B64.decode(&c_bb).unwrap();
    assert!(
        !c_bb.contains("iam-b0002") && !dec_bb.windows(9).any(|w| w == b"iam-b0002"),
        "byte-boundary cursor leaked nonmember IAM iam-b0002"
    );
    let p_bb2_path = format!("/v1/tings/t-12345/commands?cursor={c_bb}");
    let ch_bb2 = signed_headers(
        h_bb.addr,
        "GET",
        &p_bb2_path,
        TOK_2,
        "claude:caller-1",
        &caller_kp_bb,
        b"",
    );
    let (st, _, raw_bb2, _) = http_raw(h_bb.addr, "GET", &p_bb2_path, &ch_bb2, b"").await;
    assert_eq!(st, 200);
    let p_bb2: ListCommandsResponse = serde_json::from_slice(&raw_bb2).unwrap();
    assert_eq!(p_bb2.commands.len(), 1);
    assert_eq!(p_bb2.commands[0].service, "iam-c0003");
    assert_eq!(p_bb2.commands[0].name, "third");
    assert_eq!(p_bb2.next, None);
    drop((ws_bb1, ws_bb2, ws_bb3));
}

#[tokio::test]
async fn delayed_registration_ordering_and_revocation_barrier() {
    // Case 1: Delayed older admission cannot evict a newer healthy connection;
    // the delayed older socket is rejected with explicit 4000 replaced.
    let (h, svc_kp, _) = start().await;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    h.app.services.hooks.lock().unwrap().before_register = Some((entered_tx, release_rx));

    // Socket A authenticates (admission_seq = 1) and pauses before registry insertion.
    let mut ws_a = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let seq_a = tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("socket A reached before_register hook")
        .unwrap();
    assert_eq!(seq_a, 1);
    assert_eq!(h.app.services.active_count(), 0);

    // Socket B authenticates later (admission_seq = 2), registers cleanly, and declares rev_b.
    let mut ws_b = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws_b.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"healthy","doc":"Still active.","params":[]}]}}"#,
    )
    .await;
    let ack_b = ws_b.recv_json().await;
    let rev_b = ack_b["result"]["revision"].as_str().unwrap().to_owned();
    let (gen_b, _) = h.app.services.active_generation("iam-k2p9x").unwrap();

    // Release delayed Socket A -> must receive 4000 replaced and leave Socket B untouched!
    let _ = release_tx.send(());
    assert_eq!(
        ws_a.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Replaced.code(),
            CloseCode::Replaced.reason().into()
        )))
    );
    drop(ws_a);
    assert_eq!(
        h.app.services.active_generation("iam-k2p9x"),
        Some((gen_b, Some(rev_b.clone())))
    );
    // Socket B still handles new declares cleanly.
    ws_b.send_text(r#"{"jsonrpc":"2.0","id":2,"method":"declare","params":{"commands":[]}}"#)
        .await;
    assert_eq!(ws_b.recv_json().await["id"], 2);
    drop(ws_b);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0 && h.app.live_connections.counts() == (0, 0)
    })
    .await;

    // Case 2: Token revoked between upgrade authentication and registry insertion ->
    // socket receives 4003 revoked, never enters registry, and cannot evict a healthy socket
    // authenticated on another general token!
    let (h2, svc_kp2, _) = start().await;
    // Healthy socket B connects on TOK_2 for iam-k2p9x (general token) and declares.
    let mut ws_healthy = open_signed_service(h2.addr, TOK_2, "service:example-1", &svc_kp2).await;
    ws_healthy
        .send_text(
            r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"keep","doc":"Keep.","params":[]}]}}"#,
        )
        .await;
    let rev_keep = ws_healthy.recv_json().await["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let (gen_keep, _) = h2.app.services.active_generation("iam-k2p9x").unwrap();

    // Socket C authenticates on TOK_1 (newer admission_seq!) and pauses before insertion.
    let (entered_tx2, entered_rx2) = tokio::sync::oneshot::channel();
    let (release_tx2, release_rx2) = tokio::sync::oneshot::channel();
    h2.app.services.hooks.lock().unwrap().before_register = Some((entered_tx2, release_rx2));
    let mut ws_c = open_signed_service(h2.addr, TOK_1, "service:example-1", &svc_kp2).await;
    let _seq_c = tokio::time::timeout(Duration::from_secs(2), entered_rx2)
        .await
        .expect("socket C reached before_register hook")
        .unwrap();

    // Revoke TOK_1 before Socket C inserts!
    {
        let db = h2.app.db().unwrap();
        db.execute("DELETE FROM tokens WHERE id=?", [TOK_1_ID])
            .unwrap();
    }
    let _ = release_tx2.send(());
    assert_eq!(
        ws_c.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Revoked.code(),
            CloseCode::Revoked.reason().into()
        )))
    );
    drop(ws_c);
    // Healthy socket B was NEVER displaced!
    assert_eq!(
        h2.app.services.active_generation("iam-k2p9x"),
        Some((gen_keep, Some(rev_keep)))
    );
    drop(ws_healthy);
    wait_for(Duration::from_secs(2), || {
        h2.app.services.active_count() == 0
            && h2.app.services.history_len() == 0
            && h2.app.live_connections.counts() == (0, 0)
    })
    .await;

    // Case 3: Newer socket connects AND disconnects cleanly while older admission is still
    // in flight: history MUST be retained until the delayed admission settles (rejecting it
    // with 4000 replaced), and then pruned to 0 once idle.
    let (h3, svc_kp3, _) = start().await;
    let (entered_tx3, entered_rx3) = tokio::sync::oneshot::channel();
    let (release_tx3, release_rx3) = tokio::sync::oneshot::channel();
    h3.app.services.hooks.lock().unwrap().before_register = Some((entered_tx3, release_rx3));
    let mut ws_old = open_signed_service(h3.addr, TOK_1, "service:example-1", &svc_kp3).await;
    let _seq_old = tokio::time::timeout(Duration::from_secs(2), entered_rx3)
        .await
        .expect("ws_old reached before_register hook")
        .unwrap();

    let mut ws_new = open_signed_service(h3.addr, TOK_1, "service:example-1", &svc_kp3).await;
    ws_new
        .send_text(r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[]}}"#)
        .await;
    assert_eq!(ws_new.recv_json().await["id"], 1);
    drop(ws_new);
    wait_for(Duration::from_secs(2), || {
        h3.app.services.active_count() == 0
    })
    .await;
    assert_eq!(
        h3.app.services.history_len(),
        1,
        "must retain highest_registered while delayed admission is still in flight"
    );

    let _ = release_tx3.send(());
    assert_eq!(
        ws_old.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Replaced.code(),
            CloseCode::Replaced.reason().into()
        )))
    );
    drop(ws_old);
    wait_for(Duration::from_secs(2), || {
        h3.app.services.active_count() == 0
            && h3.app.services.history_len() == 0
            && h3.app.live_connections.counts() == (0, 0)
    })
    .await;
}

#[tokio::test]
async fn replacement_during_declare_publication_sends_explicit_4000() {
    let (h, svc_kp, _) = start().await;
    let mut ws_a = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;

    // Pause Socket A mid-declare (after sending declare ack, before set_declaration).
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    h.app.services.hooks.lock().unwrap().before_publish_declare = Some((entered_tx, release_rx));

    ws_a.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"old","doc":"Old.","params":[]}]}}"#,
    )
    .await;
    let _ack_a = ws_a.recv_json().await;
    let gen_a = tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("socket A reached before_publish_declare hook")
        .unwrap();

    // While Socket A is paused mid-publication, Socket B connects, displaces A, and declares rev_b.
    let mut ws_b = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws_b.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"new","doc":"New.","params":[]}]}}"#,
    )
    .await;
    let rev_b = ws_b.recv_json().await["result"]["revision"]
        .as_str()
        .unwrap()
        .to_owned();
    let (gen_b, _) = h.app.services.active_generation("iam-k2p9x").unwrap();
    assert_ne!(gen_a, gen_b);

    // Release Socket A -> set_declaration returns false AND Socket A MUST send explicit
    // CloseCode::Replaced (4000, "replaced"), never an unreasoned close, and must not
    // overwrite Socket B's declaration.
    let _ = release_tx.send(());
    assert_eq!(
        ws_a.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Replaced.code(),
            CloseCode::Replaced.reason().into()
        )))
    );
    drop(ws_a);
    assert_eq!(
        h.app.services.active_generation("iam-k2p9x"),
        Some((gen_b, Some(rev_b)))
    );
    drop(ws_b);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0 && h.app.live_connections.counts() == (0, 0)
    })
    .await;
}

#[tokio::test]
async fn deadlines_unconditional_under_traffic_and_pending_shutdown() {
    // 1. Pending login deadline holds under continuous incoming Pong traffic and
    //    reclaims the pending connection slot promptly.
    let (h, svc_kp, _) = start_with(TestConfig {
        service: ServiceConfig {
            login_timeout: Duration::from_millis(150),
            first_declare_timeout: Duration::from_millis(150),
            self_check_interval: Duration::from_millis(100),
            ..ServiceConfig::default()
        },
        live: live::LiveLimits {
            per_client: 4,
            per_token: 4,
            global: 4,
            pending: 1,
        },
    })
    .await;

    let (st, _, _, mut ws_login) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    assert_eq!(h.app.live_connections.counts(), (1, 1));

    // Continuously flood unsolicited Pong frames (opcode 0xA) through the 150ms login deadline.
    let start_t = tokio::time::Instant::now();
    while start_t.elapsed() < Duration::from_millis(260) {
        if !ws_login.try_send_frame(0xA, b"keepalive").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Even sending a valid login frame after the deadline must not be admitted.
    let proof = proof_map_for_login(h.addr, TOK_1, "service:example-1", &svc_kp);
    let _ = ws_login
        .try_send_frame(
            0x1,
            json!({"token": TOK_1, "identity": "service:example-1", "proof": proof})
                .to_string()
                .as_bytes(),
        )
        .await;
    assert_eq!(ws_login.recv_json().await["error"], "login_timeout");
    assert!(matches!(
        ws_login.recv_event().await,
        WsEvent::Close(_) | WsEvent::Eof
    ));
    drop(ws_login);
    // Pending slot (limit 1) must be reclaimed immediately.
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0) && h.app.services.active_count() == 0
    })
    .await;
    let (st_reclaimed, _, _, ws_probe) = ws_open_path(
        h.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st_reclaimed, 101, "pending slot was not reclaimed");
    drop(ws_probe);
    wait_for(Duration::from_secs(2), || {
        h.app.live_connections.counts() == (0, 0)
    })
    .await;

    // 2. First-declare deadline holds under continuous incoming Pong traffic and
    //    closes with 4001 protocol_error + reclaims generation & slot.
    let mut ws_decl = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    let start_d = tokio::time::Instant::now();
    while start_d.elapsed() < Duration::from_millis(260) {
        if !ws_decl.try_send_frame(0xA, b"flood").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        ws_decl.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::ProtocolError.code(),
            CloseCode::ProtocolError.reason().into()
        )))
    );
    drop(ws_decl);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0 && h.app.live_connections.counts() == (0, 0)
    })
    .await;

    // 3. Periodic self-check deadline is NOT starved by continuous incoming Pong traffic
    //    or unrelated live broadcast events.
    let mut ws_rev = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws_rev
        .send_text(r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[]}}"#)
        .await;
    let _ = ws_rev.recv_json().await;
    {
        let db = h.app.db().unwrap();
        db.execute("DELETE FROM tokens WHERE id=?", [TOK_1_ID])
            .unwrap();
    }
    let start_r = tokio::time::Instant::now();
    while start_r.elapsed() < Duration::from_millis(260) {
        let _ = h.app.live.0.send(Some("unrelated:group".into()));
        if !ws_rev.try_send_frame(0xA, b"flood").await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        ws_rev.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::Revoked.code(),
            CloseCode::Revoked.reason().into()
        )))
    );
    drop(ws_rev);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0 && h.app.live_connections.counts() == (0, 0)
    })
    .await;

    // 4. Shutdown guard covers pending-login upgraded sockets so `shutdown.drained()`
    //    waits until pending sockets send `1001 going away` and exit.
    let (h_sd, _, _) = start_with(TestConfig {
        service: ServiceConfig {
            login_timeout: Duration::from_secs(30),
            ..ServiceConfig::default()
        },
        live: live::LiveLimits::default(),
    })
    .await;
    let (st, _, _, mut ws_pending) = ws_open_path(
        h_sd.addr,
        "/v1/service",
        &[("Sec-WebSocket-Protocol".into(), SUBPROTOCOL.into())],
    )
    .await;
    assert_eq!(st, 101);
    assert_eq!(h_sd.app.live_connections.counts(), (1, 1));
    h_sd.app.shutdown.begin();
    let drained = tokio::spawn({
        let sd = h_sd.app.shutdown.clone();
        async move { sd.drained().await }
    });
    assert_eq!(
        ws_pending.recv_event().await,
        WsEvent::Close(Some((
            CloseCode::GoingAway.code(),
            CloseCode::GoingAway.reason().into()
        )))
    );
    tokio::time::timeout(Duration::from_secs(2), drained)
        .await
        .expect("shutdown drained cleanly after pending socket closed")
        .unwrap();
    drop(ws_pending);
    wait_for(Duration::from_secs(2), || {
        h_sd.app.live_connections.counts() == (0, 0)
    })
    .await;
}

#[tokio::test]
async fn live_broadcast_backlog_does_not_starve_declare_or_writer() {
    let (h, svc_kp, _) = start_with(TestConfig {
        service: ServiceConfig {
            first_declare_timeout: Duration::from_millis(400),
            self_check_interval: Duration::from_secs(15),
            ..ServiceConfig::default()
        },
        live: live::LiveLimits::default(),
    })
    .await;

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 1
    })
    .await;

    // Continuously flood `app.live` with both targeted group events and global `None`
    // registry wakes so `wake_rx` stays nonempty throughout.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flooder = tokio::spawn({
        let live_tx = h.app.live.0.clone();
        let stop = stop.clone();
        async move {
            for i in 0..200u32 {
                let _ = live_tx.send(if i % 4 == 0 {
                    None
                } else {
                    Some(format!("busy:group:{i}"))
                });
            }
            let mut n = 0u32;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for _ in 0..8 {
                    n = n.wrapping_add(1);
                    let _ = live_tx.send(if n % 4 == 0 {
                        None
                    } else {
                        Some(format!("busy:feed:{n}"))
                    });
                }
                tokio::task::yield_now().await;
            }
        }
    });

    // 1. On-time first declaration must succeed promptly amid sustained live backlog
    //    (not starved until 4001 protocol_error).
    ws.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"fast","doc":"Fast.","params":[]}]}}"#,
    )
    .await;
    let ack1 = ws.recv_json().await;
    assert_eq!(ack1["id"], 1);
    assert!(
        ack1["result"]["revision"]
            .as_str()
            .is_some_and(ting_services::is_valid_revision)
    );

    // 2. Outbound writer frame must flush promptly amid sustained live backlog.
    let writer = h
        .app
        .services
        .writer_for_test("iam-k2p9x")
        .expect("writer available");
    let res = writer.try_reserve().expect("writer slot free");
    let frame = json!({"jsonrpc":"2.0","id":1,"method":"invoke","params":{}}).to_string();
    res.handoff(frame.clone()).expect("handoff succeeds");
    assert_eq!(ws.recv_event().await, WsEvent::Text(frame));

    // 3. Subsequent re-declaration also completes promptly under the same backlog.
    ws.send_text(r#"{"jsonrpc":"2.0","id":2,"method":"declare","params":{"commands":[]}}"#)
        .await;
    let ack2 = ws.recv_json().await;
    assert_eq!(ack2["id"], 2);

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    flooder.await.unwrap();
    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
            && h.app.services.history_len() == 0
            && h.app.live_connections.counts() == (0, 0)
    })
    .await;
}

#[tokio::test]
async fn status_and_connect_brief_report_command_counts_for_general_tokens_only() {
    let (h, svc_kp, caller_kp) = start().await;

    // Join caller to the second live ting (`t-23456`, slug `other`), which has no services,
    // and remove the uninitialized archived ting join from the shared fixture.
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-34567'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-def23','t-23456','ep-other')",
            [],
        )
        .unwrap();
    }

    let get_status = |path: &str, token: &str| {
        let addr = h.addr;
        let hdrs = signed_headers(addr, "GET", path, token, "claude:caller-1", &caller_kp, b"");
        let path = path.to_owned();
        async move { http_raw(addr, "GET", &path, &hdrs, b"").await }
    };

    // 1. No services connected -> no commands field on either ting.
    let (st, _, _, val) = get_status("/v1/status", TOK_2).await;
    assert_eq!(st, 200);
    for t in val["joined"].as_array().unwrap() {
        assert!(t.get("commands").is_none(), "expected no commands: {t}");
    }

    // 2. Connect one service declaring 2 commands in t-12345 (slug: primary).
    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws.send_text(&sample_declare_json(1)).await;
    let _ = ws.recv_json().await;

    let (st, _, _, val) = get_status("/v1/status", TOK_2).await;
    assert_eq!(st, 200);
    let joined = val["joined"].as_array().unwrap();
    let primary = joined.iter().find(|t| t["id"] == "t-12345").unwrap();
    let other = joined.iter().find(|t| t["id"] == "t-23456").unwrap();
    assert_eq!(primary["commands"], json!({"count": 2, "services": 1}));
    assert!(other.get("commands").is_none(), "{other}");

    // 3. `?view=joins` skips counts.
    let (st, _, _, val) = get_status("/v1/status?view=joins", TOK_2).await;
    assert_eq!(st, 200);
    for t in val["joined"].as_array().unwrap() {
        assert!(t.get("commands").is_none(), "{t}");
    }

    // 4. Restricted token never sees service counts.
    let rtok = issue_restricted_token(
        h.addr,
        TOK_2,
        json!({"tings": "*", "actions": "*", "identity": "*"}),
    )
    .await;
    let (st, _, _, val) = get_status("/v1/status", &rtok).await;
    assert_eq!(st, 200);
    for t in val["joined"].as_array().unwrap() {
        assert!(t.get("commands").is_none(), "restricted saw commands: {t}");
    }

    // 5. Connect brief includes the one-line Commands summary for primary and not empty.
    let connect_body = br#"{"instance":"test-1","route":"claude"}"#;
    let hdrs = signed_headers(
        h.addr,
        "POST",
        "/v1/connect",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        connect_body,
    );
    let (st, _, _, conn) = http_raw(h.addr, "POST", "/v1/connect", &hdrs, connect_body).await;
    assert_eq!(st, 200);
    let lease = conn["lease"].as_str().unwrap().to_owned();
    let brief_target = "/v1/connection/events?view=brief&wait=0";
    let keys = ting_proof::public_keys(&caller_kp, [7u8; 32]);
    let map = BTreeMap::from([
        ("authorization", format!("Bearer {TOK_2}")),
        ("x-ting-identity", "claude:caller-1".to_owned()),
        ("x-ting-keys", keys),
        ("x-ting-lease", lease),
        ("content-digest", ting_proof::digest_header(b"")),
    ]);
    let req = ting_proof::Request {
        method: "GET",
        authority: &h.addr.to_string(),
        target: brief_target,
    };
    let (input, sig) = req.sign(
        |k| map.get(k).map(String::as_str),
        &caller_kp,
        now() as u64 / 1000,
        &random_nonce(),
    );
    let mut brief_hdrs: Vec<(String, String)> =
        map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    brief_hdrs.push(("signature-input".into(), input));
    brief_hdrs.push(("signature".into(), sig));
    let (st, _, _, brief) = http_raw(h.addr, "GET", brief_target, &brief_hdrs, b"").await;
    assert_eq!(st, 200, "brief response: {brief}");
    let text = brief["text"].as_str().unwrap();
    assert!(
        text.contains("Commands  2 from 1 service · ting commands --in primary"),
        "{text}"
    );
    assert!(!text.contains("ting commands --in other"), "{text}");

    drop(ws);
    wait_for(Duration::from_secs(2), || {
        h.app.services.active_count() == 0
    })
    .await;
}

fn signed_headers_extra(
    addr: SocketAddr,
    (method, target): (&str, &str),
    token: &str,
    identity: &str,
    kp: &Ed25519KeyPair,
    extra: &[(&str, &str)],
    body: &[u8],
) -> Vec<(String, String)> {
    let keys = ting_proof::public_keys(kp, [7u8; 32]);
    let mut map = BTreeMap::from([
        ("authorization", format!("Bearer {token}")),
        ("x-ting-identity", identity.to_owned()),
        ("x-ting-keys", keys),
        ("content-digest", ting_proof::digest_header(body)),
    ]);
    for &(k, v) in extra {
        map.insert(k, v.to_owned());
    }
    let req = ting_proof::Request {
        method,
        authority: &addr.to_string(),
        target,
    };
    let (input, sig) = req.sign(
        |k| map.get(k).map(String::as_str),
        kp,
        now() as u64 / 1000,
        &random_nonce(),
    );
    let mut hdrs: Vec<(String, String)> = map.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    hdrs.push(("signature-input".into(), input));
    hdrs.push(("signature".into(), sig));
    hdrs
}

fn signed_lease_headers(
    addr: SocketAddr,
    req: (&str, &str),
    token: &str,
    identity: &str,
    kp: &Ed25519KeyPair,
    lease: &str,
    body: &[u8],
) -> Vec<(String, String)> {
    signed_headers_extra(
        addr,
        req,
        token,
        identity,
        kp,
        &[("x-ting-lease", lease)],
        body,
    )
}

#[tokio::test]
async fn command_counts_cross_page_boundary_with_max_list_members_one() {
    let (h, svc_kp, caller_kp) = start_with(TestConfig {
        service: ServiceConfig {
            max_list_members: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await;

    // Add a service IAM (`iam-aaaaa`) that sorts ahead of `iam-k2p9x` and only serves `t-23456`,
    // so with `max_list_members = 1` the only match for `t-12345` (`iam-k2p9x`) is on page two.
    let (other_svc_kp, other_svc_keys) = new_keypair();
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-34567'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
             VALUES ('s-first','iam-aaaaa','default','identity','service:first','First','','agent',?1)",
            [other_svc_keys],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-aaaaa','t-23456','ep-a')",
            [],
        )
        .unwrap();
    }

    let mut ws_first = open_signed_service(h.addr, TOK_1, "service:first", &other_svc_kp).await;
    ws_first
        .send_text(
            r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"other-only","doc":"In other.","params":[]}]}}"#,
        )
        .await;
    let _ = ws_first.recv_json().await;

    let mut ws_second = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws_second.send_text(&sample_declare_json(1)).await;
    let _ = ws_second.recv_json().await;

    // Verify discovery pagination truly places the only `t-12345` match on page two.
    let ch1 = signed_headers(
        h.addr,
        "GET",
        "/v1/tings/t-12345/commands",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw1, _) = http_raw(h.addr, "GET", "/v1/tings/t-12345/commands", &ch1, b"").await;
    assert_eq!(st, 200);
    let page1: ListCommandsResponse = serde_json::from_slice(&raw1).unwrap();
    assert!(
        page1.commands.is_empty(),
        "expected empty page 1: {page1:?}"
    );
    let cursor = page1.next.expect("expected page 2 cursor");

    let p2_path = format!("/v1/tings/t-12345/commands?cursor={cursor}");
    let ch2 = signed_headers(
        h.addr,
        "GET",
        &p2_path,
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, raw2, _) = http_raw(h.addr, "GET", &p2_path, &ch2, b"").await;
    assert_eq!(st, 200);
    let page2: ListCommandsResponse = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(page2.commands.len(), 2);
    assert!(page2.next.is_none());

    // `ting status` must count across pages and match page 2's 2 commands from 1 service.
    let sh = signed_headers(
        h.addr,
        "GET",
        "/v1/status",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, val) = http_raw(h.addr, "GET", "/v1/status", &sh, b"").await;
    assert_eq!(st, 200);
    let primary = val["joined"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "t-12345")
        .unwrap();
    assert_eq!(primary["commands"], json!({"count": 2, "services": 1}));

    // Connect brief must also report the page-two service's commands.
    let connect_body = br#"{"instance":"page2-1","route":"claude"}"#;
    let hdrs = signed_headers(
        h.addr,
        "POST",
        "/v1/connect",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        connect_body,
    );
    let (st, _, _, conn) = http_raw(h.addr, "POST", "/v1/connect", &hdrs, connect_body).await;
    assert_eq!(st, 200);
    let lease = conn["lease"].as_str().unwrap();
    let brief_target = "/v1/connection/events?view=brief&wait=0";
    let bh = signed_lease_headers(
        h.addr,
        ("GET", brief_target),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        lease,
        b"",
    );
    let (st, _, _, brief) = http_raw(h.addr, "GET", brief_target, &bh, b"").await;
    assert_eq!(st, 200);
    let text = brief["text"].as_str().unwrap();
    assert!(
        text.contains("Commands  2 from 1 service · ting commands --in primary"),
        "{text}"
    );

    drop(ws_first);
    drop(ws_second);
}

#[tokio::test]
async fn command_counts_omit_stale_joined_ting_after_leave() {
    let (h, svc_kp, _caller_kp) = start().await;

    // Join both caller and service to `t-23456` as well, and drop the uninitialized archived ting.
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-34567'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES
                ('iam-def23','t-23456','ep-c-other'),
                ('iam-k2p9x','t-23456','ep-s-other')",
            [],
        )
        .unwrap();
    }

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws.send_text(&sample_declare_json(1)).await;
    let _ = ws.recv_json().await;

    let mut call = api::Call::test(&h.app);
    call.token = TOK_2.into();
    call.identity = "claude:caller-1".into();

    // Take the initial snapshot while `iam-def23` is still joined to both `t-12345` and `t-23456`,
    // then simulate a concurrent leave from `t-12345` before `router::brief::status` runs.
    let mut out = {
        let db = h.app.db().unwrap();
        let policy = call.access(&db, Some("iam-def23")).unwrap();
        let snap = sessions::snapshot(&db, "iam-def23", policy.as_ref()).unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-12345'",
            [],
        )
        .unwrap();
        snap
    };

    router::brief::status(&h.app, &call, "iam-def23", &mut out).unwrap();

    let joined = out["joined"].as_array().unwrap();
    let primary = joined.iter().find(|t| t["id"] == "t-12345").unwrap();
    let other = joined.iter().find(|t| t["id"] == "t-23456").unwrap();
    assert!(
        primary["tasks"].is_null(),
        "stale ting tasks must be unavailable: {primary}"
    );
    assert!(
        primary.get("commands").is_none(),
        "stale joined ting must not reveal command counts: {primary}"
    );
    assert_eq!(
        other["commands"],
        json!({"count": 2, "services": 1}),
        "current joined ting must keep its count: {other}"
    );

    // Direct call to `counts_for_tings` also refuses the stale ID under the same registry guard.
    {
        let db = h.app.db().unwrap();
        let counts =
            discovery::counts_for_tings(&h.app, &db, &call, "iam-def23", &["t-12345", "t-23456"]);
        assert!(!counts.contains_key("t-12345"), "{counts:?}");
        assert_eq!(counts.get("t-23456"), Some(&(2, 1)));
    }

    drop(ws);
}

#[tokio::test]
async fn command_counts_omit_without_blocking_when_services_state_busy() {
    let (h, svc_kp, caller_kp) = start().await;
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-34567'",
            [],
        )
        .unwrap();
    }

    // Create the lease BEFORE connecting the service socket so `POST /v1/connect`'s
    // registry wake cannot fire the service socket's self-check while `services.state` is held.
    let connect_body = br#"{"instance":"busy-1","route":"claude"}"#;
    let ch = signed_headers(
        h.addr,
        "POST",
        "/v1/connect",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        connect_body,
    );
    let (st, _, _, conn) = http_raw(h.addr, "POST", "/v1/connect", &ch, connect_body).await;
    assert_eq!(st, 200);
    let lease = conn["lease"].as_str().unwrap().to_owned();

    let mut ws = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws.send_text(&sample_declare_json(1)).await;
    let _ = ws.recv_json().await;

    // Hold `services.state` on a separate OS thread so `status` and connect brief must not block.
    let (locked_tx, locked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let state = h.app.services.state.clone();
    let holder = std::thread::spawn(move || {
        let _guard = state.lock().unwrap();
        let _ = locked_tx.send(());
        let _ = release_rx.recv();
    });
    locked_rx.await.unwrap();

    let sh = signed_headers(
        h.addr,
        "GET",
        "/v1/status",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, val) = tokio::time::timeout(
        Duration::from_secs(2),
        http_raw(h.addr, "GET", "/v1/status", &sh, b""),
    )
    .await
    .expect("GET /v1/status must not block when services.state is busy");
    assert_eq!(st, 200);
    let primary = val["joined"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "t-12345")
        .unwrap();
    assert!(
        primary.get("commands").is_none(),
        "busy state should omit counts: {primary}"
    );

    let brief_target = "/v1/connection/events?view=brief&wait=0";
    let bh = signed_lease_headers(
        h.addr,
        ("GET", brief_target),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease,
        b"",
    );
    let (st, _, _, brief) = tokio::time::timeout(
        Duration::from_secs(2),
        http_raw(h.addr, "GET", brief_target, &bh, b""),
    )
    .await
    .expect("connect brief must not block when services.state is busy");
    assert_eq!(st, 200);
    let text = brief["text"].as_str().unwrap();
    assert!(!text.contains("Commands  "), "{text}");

    // Release the lock and verify counts immediately return on the next status call.
    let _ = release_tx.send(());
    holder.join().unwrap();

    let sh2 = signed_headers(
        h.addr,
        "GET",
        "/v1/status",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, val) = http_raw(h.addr, "GET", "/v1/status", &sh2, b"").await;
    assert_eq!(st, 200);
    let primary = val["joined"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == "t-12345")
        .unwrap();
    assert_eq!(primary["commands"], json!({"count": 2, "services": 1}));

    drop(ws);
}

#[tokio::test]
async fn reoffered_and_ordinary_briefs_skip_counting_and_new_join_counts_only_new() {
    let (h, svc_kp, caller_kp) = start().await;
    let (other_svc_kp, other_svc_keys) = new_keypair();
    {
        let db = h.app.db().unwrap();
        db.execute(
            "DELETE FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-34567'",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys)
             VALUES ('s-other','iam-bbbbb','default','identity','service:other','Other','','agent',?1)",
            [other_svc_keys],
        )
        .unwrap();
        db.execute(
            "INSERT INTO joined_tings(agent_id,ting_id,epoch) VALUES('iam-bbbbb','t-23456','ep-b')",
            [],
        )
        .unwrap();
    }

    let mut ws1 = open_signed_service(h.addr, TOK_1, "service:example-1", &svc_kp).await;
    ws1.send_text(&sample_declare_json(1)).await;
    let _ = ws1.recv_json().await;

    let mut ws2 = open_signed_service(h.addr, TOK_1, "service:other", &other_svc_kp).await;
    ws2.send_text(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[{"name":"ping","doc":"Ping.","params":[]}]}}"#,
    )
    .await;
    let _ = ws2.recv_json().await;

    // Send a direct message to `iam-def23` in `t-12345` so ordinal 1 exists for re-offer.
    let msg_body = br#"{"to":["iam-def23"],"tldr":"hello reoffer"}"#;
    let mh = signed_headers_extra(
        h.addr,
        ("POST", "/v1/tings/t-12345/messages"),
        TOK_1,
        "service:example-1",
        &svc_kp,
        &[("idempotency-key", "reoffer-msg-1")],
        msg_body,
    );
    let (st, _, _, msg_resp) =
        http_raw(h.addr, "POST", "/v1/tings/t-12345/messages", &mh, msg_body).await;
    assert_eq!(st, 200, "send msg 1: {msg_resp}");

    // 1. Re-offered brief via `brief_resume` with `through: 1` skips counting completely.
    let connect_reoffer = br#"{"instance":"reoffer-1","route":"claude","brief_resume":{"v":1,"joined":{"t-12345":"e2"},"once":false,"through":1}}"#;
    let ch = signed_headers(
        h.addr,
        "POST",
        "/v1/connect",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        connect_reoffer,
    );
    let (st, _, _, conn) = http_raw(h.addr, "POST", "/v1/connect", &ch, connect_reoffer).await;
    assert_eq!(st, 200, "connect reoffer: {conn}");
    let lease = conn["lease"].as_str().unwrap().to_owned();

    h.app.services.take_count_calls_for_test();
    let brief_target = "/v1/connection/events?view=brief&wait=0";
    let bh = signed_lease_headers(
        h.addr,
        ("GET", brief_target),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease,
        b"",
    );
    let (st, _, _, brief) = http_raw(h.addr, "GET", brief_target, &bh, b"").await;
    assert_eq!(st, 200, "reoffered brief: {brief}");
    assert_eq!(brief["reoffered"], json!(true), "{brief}");
    assert_eq!(brief["through"], json!(1), "{brief}");
    let text = brief["text"].as_str().unwrap();
    assert!(!text.contains("Commands  "), "{text}");
    assert!(
        h.app.services.take_count_calls_for_test().is_empty(),
        "re-offered brief must skip counts_for_tings"
    );

    // Confirm ordinal 1 so the lease can emit the next brief.
    let ack_body = br#"{"through":1}"#;
    let ah = signed_lease_headers(
        h.addr,
        ("POST", "/v1/connection/delivered"),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease,
        ack_body,
    );
    let (st, _, _, ack) = http_raw(h.addr, "POST", "/v1/connection/delivered", &ah, ack_body).await;
    assert_eq!(st, 200, "ack: {ack}");

    // 2. Joining `t-23456` on an already-connected lease counts ONLY `t-23456`, not `t-12345`.
    let jh = signed_headers(
        h.addr,
        "PUT",
        "/v1/tings/t-23456/join",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        b"",
    );
    let (st, _, _, _) = http_raw(h.addr, "PUT", "/v1/tings/t-23456/join", &jh, b"").await;
    assert_eq!(st, 200);

    h.app.services.take_count_calls_for_test();
    let bh2 = signed_lease_headers(
        h.addr,
        ("GET", brief_target),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease,
        b"",
    );
    let (st, _, _, join_brief) = http_raw(h.addr, "GET", brief_target, &bh2, b"").await;
    assert_eq!(st, 200, "join brief: {join_brief}");
    let join_text = join_brief["text"].as_str().unwrap();
    assert!(
        join_text.contains("Commands  1 from 1 service · ting commands --in other"),
        "{join_text}"
    );
    assert!(
        !join_text.contains("ting commands --in primary"),
        "{join_text}"
    );
    assert_eq!(
        h.app.services.take_count_calls_for_test(),
        vec![vec!["t-23456".to_owned()]]
    );

    // 3. Ordinary subsequent brief (`!first && new.is_empty()`) also skips counting completely.
    let ep_other: String = h
        .app
        .db()
        .unwrap()
        .query_row(
            "SELECT epoch FROM joined_tings WHERE agent_id='iam-def23' AND ting_id='t-23456'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let msg_body2 = br#"{"to":["iam-def23"],"tldr":"ordinary brief ping"}"#;
    let mh2 = signed_headers_extra(
        h.addr,
        ("POST", "/v1/tings/t-12345/messages"),
        TOK_1,
        "service:example-1",
        &svc_kp,
        &[("idempotency-key", "reoffer-msg-2")],
        msg_body2,
    );
    let (st, _, _, msg_resp2) = http_raw(
        h.addr,
        "POST",
        "/v1/tings/t-12345/messages",
        &mh2,
        msg_body2,
    )
    .await;
    assert_eq!(st, 200, "send msg 2: {msg_resp2}");

    let dh = signed_lease_headers(
        h.addr,
        ("DELETE", "/v1/connection"),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease,
        b"",
    );
    let (st, _, _, _) = http_raw(h.addr, "DELETE", "/v1/connection", &dh, b"").await;
    assert_eq!(st, 200);

    let connect_ordinary = serde_json::to_vec(&json!({
        "instance": "ordinary-1",
        "route": "claude",
        "brief_resume": {
            "v": 1,
            "joined": {"t-12345": "e2", "t-23456": ep_other},
            "once": false
        }
    }))
    .unwrap();
    let ch2 = signed_headers(
        h.addr,
        "POST",
        "/v1/connect",
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &connect_ordinary,
    );
    let (st, _, _, conn2) = http_raw(h.addr, "POST", "/v1/connect", &ch2, &connect_ordinary).await;
    assert_eq!(st, 200, "connect ordinary: {conn2}");
    let lease2 = conn2["lease"].as_str().unwrap().to_owned();

    h.app.services.take_count_calls_for_test();
    let bh3 = signed_lease_headers(
        h.addr,
        ("GET", brief_target),
        TOK_2,
        "claude:caller-1",
        &caller_kp,
        &lease2,
        b"",
    );
    let (st, _, _, ord_brief) = http_raw(h.addr, "GET", brief_target, &bh3, b"").await;
    assert_eq!(st, 200, "ordinary brief: {ord_brief}");
    assert!(ord_brief.get("reoffered").is_none(), "{ord_brief}");
    assert_eq!(ord_brief["through"], json!(2), "{ord_brief}");
    let ord_text = ord_brief["text"].as_str().unwrap();
    assert!(ord_text.contains("ordinary brief ping"), "{ord_text}");
    assert!(!ord_text.contains("Commands  "), "{ord_text}");
    assert!(
        h.app.services.take_count_calls_for_test().is_empty(),
        "ordinary brief must skip counts_for_tings"
    );

    drop(ws1);
    drop(ws2);
}

include!("call_tests.rs");
