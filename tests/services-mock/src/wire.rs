//! The socket layer: a websocket client for `/v1/service` with subprotocol
//! `ting.service.1`.
//!
//! Order on a connection: the upgrade, a raw `Login` frame (no JSON-RPC
//! envelope, no ack), then `declare`. After that the mock answers `invoke` and
//! `lookup` through [`Service`]. Close 4000 (`replaced`) and permanent login
//! refusals end the run. Other closes are retried with backoff.

use std::collections::BTreeSet;
use std::net::TcpStream;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::Ed25519KeyPair;
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

use crate::error::RpcError;
use crate::service::{Reply, Service, declaration};

pub const SUBPROTOCOL: &str = "ting.service.1";
pub const PATH: &str = "/v1/service";
pub const CLOSE_REPLACED: u16 = 4000;
pub const CLOSE_PROTOCOL_ERROR: u16 = 4001;
/// A login that retrying cannot fix: bad keys, a refused identity proof.
pub const CLOSE_LOGIN_REFUSED: u16 = 4004;

/// What the service IAM logs in with.
pub struct Credentials {
    pub token: String,
    pub identity: String,
    pub key: Ed25519KeyPair,
    /// The second half of `x-ting-keys`: 32 opaque bytes.
    pub encryption: [u8; 32],
}

/// The login frame: the proof signs `GET /v1/service` for `authority`.
pub fn login_frame(c: &Credentials, authority: &str, created: u64, nonce: &str) -> String {
    let auth = format!("Bearer {}", c.token);
    let keys = ting_proof::public_keys(&c.key, c.encryption);
    let digest = ting_proof::digest_header(&[]);
    let req = ting_proof::Request {
        method: "GET",
        authority,
        target: PATH,
    };
    let get = |k: &str| match k {
        "authorization" => Some(auth.as_str()),
        "x-ting-identity" => Some(c.identity.as_str()),
        "x-ting-keys" => Some(keys.as_str()),
        "content-digest" => Some(digest.as_str()),
        _ => None,
    };
    let (signature_input, signature) = req.sign(get, &c.key, created, nonce);
    json!({
        "token": c.token,
        "identity": c.identity,
        "proof": {
            "x-ting-keys": keys,
            "content-digest": digest,
            "signature-input": signature_input,
            "signature": signature,
        }
    })
    .to_string()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn fresh_nonce() -> anyhow::Result<String> {
    let mut b = [0u8; 16];
    SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("no randomness"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// A revision or key: exactly 22 characters from `[A-Za-z0-9_-]`.
pub fn is_opaque_id(s: &str) -> bool {
    s.len() == 22
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The provider behind the socket: the [`Service`] plus the revisions it has
/// been given by `declare`. Calls are dispatched by revision; one it does not
/// have is refused with -32602 without acting.
pub struct Wire {
    pub service: Service,
    revisions: Mutex<BTreeSet<String>>,
    next_id: Mutex<u64>,
    pending_declare: Mutex<Option<u64>>,
    declared: AtomicBool,
    /// The last request ID seen from tingd on this connection.
    last_in: Mutex<u64>,
}

impl Wire {
    pub fn new(service: Service) -> Self {
        Self {
            service,
            revisions: Mutex::new(BTreeSet::new()),
            next_id: Mutex::new(1),
            pending_declare: Mutex::new(None),
            declared: AtomicBool::new(false),
            last_in: Mutex::new(0),
        }
    }

    /// A new connection starts with no revisions and no request history.
    pub fn new_connection(&self) {
        self.declared.store(false, Ordering::SeqCst);
        self.revisions.lock().unwrap().clear();
        *self.last_in.lock().unwrap() = 0;
        *self.pending_declare.lock().unwrap() = None;
    }

    /// Adds a revision the mock may serve (for tests that skip `declare`).
    pub fn add_revision(&self, revision: &str) {
        self.revisions.lock().unwrap().insert(revision.to_string());
    }

    pub fn has_revision(&self, revision: &str) -> bool {
        self.revisions.lock().unwrap().contains(revision)
    }

    /// The next `declare` request frame. Request IDs increase per direction
    /// and are never reused, so the counter lives as long as the process.
    pub fn declare_frame(&self) -> String {
        let mut n = self.next_id.lock().unwrap();
        let id = *n;
        *n += 1;
        *self.pending_declare.lock().unwrap() = Some(id);
        json!({"jsonrpc": "2.0", "id": id, "method": "declare", "params": declaration()})
            .to_string()
    }

    /// Handles one text frame from tingd.
    pub fn handle_text(&self, text: &str) -> Result<Reply, crate::service::ProtocolError> {
        if let Ok(v) = serde_json::from_str::<Value>(text)
            && v.get("method").is_none()
            && (v.get("result").is_some() || v.get("error").is_some())
            && v["id"].as_u64().is_some()
            && *self.pending_declare.lock().unwrap() == v["id"].as_u64()
        {
            self.service.trace_frame(text);
            *self.pending_declare.lock().unwrap() = None;
            if let Some(rev) = v["result"]["revision"].as_str().filter(|r| is_opaque_id(r)) {
                self.add_revision(rev);
                self.declared.store(true, Ordering::SeqCst);
            }
            return Ok(Reply::Nothing);
        }
        if let Ok(v) = serde_json::from_str::<Value>(text)
            && matches!(v["method"].as_str(), Some("invoke" | "lookup"))
            && let Some(id) = v["id"].as_u64()
        {
            let fresh = {
                let mut last = self.last_in.lock().unwrap();
                let fresh = id > *last;
                *last = (*last).max(id);
                fresh
            };
            let bad = if !fresh {
                Some("Request ID does not increase")
            } else if !v["params"]["key"].as_str().is_some_and(is_opaque_id) {
                Some("Key is not 22 characters of [A-Za-z0-9_-]")
            } else if v["method"] == "invoke"
                && !v["params"]["revision"]
                    .as_str()
                    .is_some_and(|r| self.has_revision(r))
            {
                Some("Revision is no longer available")
            } else {
                None
            };
            if let Some(m) = bad {
                self.service.trace_frame(text);
                let e = RpcError::invalid_params(m);
                let frame = json!({"jsonrpc": "2.0", "id": v["id"], "error": e.to_json()});
                return Ok(Reply::Send(frame.to_string()));
            }
        }
        self.service.handle_frame(text)
    }
}

/// How one connection ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Closed {
    /// Code 4000: another copy took over. Never reconnect automatically.
    Replaced,
    /// Code 4004: the login was refused for good. Never reconnect.
    LoginRefused(String),
    Code(u16, String),
    /// The socket dropped without a close frame.
    Dropped,
}

pub struct Config {
    /// `host:port` of tingd; no scheme, no path.
    pub authority: String,
    pub credentials: Credentials,
    pub backoff_start: Duration,
    pub backoff_max: Duration,
}

fn close_code(frame: &Option<CloseFrame>) -> (u16, String) {
    frame
        .as_ref()
        .map(|f| (u16::from(f.code), f.reason.to_string()))
        .unwrap_or((1005, String::new()))
}

fn connect(cfg: &Config) -> anyhow::Result<WebSocket<TcpStream>> {
    let stream = TcpStream::connect(&cfg.authority)
        .with_context(|| format!("connecting to {}", cfg.authority))?;
    let mut request = format!("ws://{}{PATH}", cfg.authority).into_client_request()?;
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", SUBPROTOCOL.parse()?);
    let (mut socket, response) =
        tungstenite::client(request, stream).map_err(|e| anyhow::anyhow!("upgrade: {e}"))?;
    let got = response
        .headers()
        .get("Sec-WebSocket-Protocol")
        .and_then(|v| v.to_str().ok());
    if got != Some(SUBPROTOCOL) {
        let _ = socket.close(None);
        bail!("the server did not select {SUBPROTOCOL}: {got:?}");
    }
    Ok(socket)
}

/// One connection: upgrade, login, declare, then serve until it closes.
pub fn run_once(cfg: &Config, wire: &Wire) -> anyhow::Result<Closed> {
    wire.new_connection();
    let mut socket = connect(cfg)?;
    let nonce = fresh_nonce()?;
    let login = login_frame(&cfg.credentials, &cfg.authority, now_unix(), &nonce);
    socket.send(Message::text(login))?;
    socket.send(Message::text(wire.declare_frame()))?;
    let mut held: Vec<String> = Vec::new();
    loop {
        let msg = match socket.read() {
            Ok(m) => m,
            Err(tungstenite::Error::Io(ref e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if !held.is_empty() && !wire.service.hold_replies() {
                    for frame in held.drain(..) {
                        socket.send(Message::text(frame))?;
                    }
                    let _ = socket.get_ref().set_read_timeout(None);
                }
                continue;
            }
            Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                return Ok(Closed::Dropped);
            }
            Err(tungstenite::Error::Io(_) | tungstenite::Error::Protocol(_)) => {
                return Ok(Closed::Dropped);
            }
            Err(e) => return Err(e.into()),
        };
        // A reset can lose the close frame even after the login error arrived.
        // Only a pre-RPC error has a string code. Temporary failures (including
        // login_timeout, busy and unavailable) still follow the backoff path.
        if !wire.declared.load(Ordering::SeqCst)
            && let Message::Text(t) = &msg
            && let Ok(v) = serde_json::from_str::<Value>(t)
            && v.get("jsonrpc").is_none()
            && let Some(code) = v["error"].as_str()
            && matches!(
                code,
                "identity_proof"
                    | "identity_closed"
                    | "unauthorized"
                    | "forbidden"
                    | "invalid_input"
                    | "no_identity"
                    | "not_found"
                    | "conflict"
            )
        {
            let _ = socket.close(None);
            return Ok(Closed::LoginRefused(code.to_owned()));
        }
        match msg {
            Message::Text(t) => match wire.handle_text(&t) {
                Ok(Reply::Send(frame)) => {
                    if wire.service.hold_replies() {
                        held.push(frame);
                        let _ = socket
                            .get_ref()
                            .set_read_timeout(Some(Duration::from_millis(50)));
                    } else {
                        if !held.is_empty() {
                            for h in held.drain(..) {
                                socket.send(Message::text(h))?;
                            }
                            let _ = socket.get_ref().set_read_timeout(None);
                        }
                        socket.send(Message::text(frame))?;
                    }
                }
                Ok(Reply::Drop | Reply::Nothing) => {}
                Err(_) => {
                    let _ = socket.close(Some(CloseFrame {
                        code: CloseCode::Library(CLOSE_PROTOCOL_ERROR),
                        reason: "protocol_error".into(),
                    }));
                    return Ok(Closed::Code(CLOSE_PROTOCOL_ERROR, "protocol_error".into()));
                }
            },
            Message::Close(frame) => {
                let (code, reason) = close_code(&frame);
                let _ = socket.flush();
                return Ok(if code == CLOSE_REPLACED {
                    Closed::Replaced
                } else if code == CLOSE_LOGIN_REFUSED {
                    Closed::LoginRefused(reason)
                } else {
                    Closed::Code(code, reason)
                });
            }
            Message::Binary(_) => {
                let _ = socket.close(Some(CloseFrame {
                    code: CloseCode::Library(CLOSE_PROTOCOL_ERROR),
                    reason: "protocol_error".into(),
                }));
                return Ok(Closed::Code(CLOSE_PROTOCOL_ERROR, "protocol_error".into()));
            }
            _ => {}
        }
    }
}

/// Runs until `replaced` or `login_refused` (both final) or until `stop` is set. Any other end, including a
/// failed connect, is retried with doubling backoff; a connection that got as
/// far as an accepted declaration resets the backoff.
pub fn run(cfg: &Config, wire: &Wire, stop: &AtomicBool) -> anyhow::Result<Closed> {
    let mut wait = cfg.backoff_start;
    while !stop.load(Ordering::SeqCst) {
        match run_once(cfg, wire) {
            Ok(end @ (Closed::Replaced | Closed::LoginRefused(_))) => return Ok(end),
            Ok(other) => {
                eprintln!("wire: closed ({other:?}); reconnecting in {wait:?}");
                // Only a connection that got its declaration accepted was
                // healthy; a refused or expired login keeps backing off.
                wait = if wire.declared.swap(false, Ordering::SeqCst) {
                    cfg.backoff_start
                } else {
                    (wait * 2).min(cfg.backoff_max)
                };
            }
            Err(e) => {
                eprintln!("wire: {e:#}; reconnecting in {wait:?}");
                wait = (wait * 2).min(cfg.backoff_max);
            }
        }
        std::thread::sleep(wait);
    }
    Ok(Closed::Dropped)
}
