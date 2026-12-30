//! Synchronous network threads for the TUI:
//! 1. Live WebSocket thread (`/v1/live`, tungstenite + rustls, backoff reconnect).
//! 2. Request thread (status check, ting join, send message, older message pages).
//! 3. Lease thread (optional presence lease when an IAM is registered).

use std::collections::BTreeMap;
use std::io;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::{HeaderName, HeaderValue};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, Message, WebSocket};

use crate::http::{Client, HttpError};
use crate::tui::model::messages_query;
use crate::tui::text::sanitize_inline;

#[derive(Debug)]
pub enum NetCommand {
    /// Replace the active `/v1/live` view set at the given monotonic generation.
    SetViews {
        generation: u64,
        views: BTreeMap<String, Value>,
    },
    /// Check current identity status (`GET /v1/status`).
    CheckStatus,
    /// Start the presence lease thread (once an IAM is known).
    StartLease,
    /// Switch the live socket to anonymous mode (for read-only browsing when an
    /// identity has no registered IAM).
    UseAnonymousLive,
    /// Reload newly provisioned identity keys on the live socket and reconnect.
    ReloadIdentityLive,
    /// Register an unregistered identity as `human` (`POST /v1/iam`).
    RegisterIam { name: String, description: String },
    /// Join a ting (`PUT /v1/tings/<ting>/join` with `{}`).
    JoinTing { ting_id: String },
    /// Page every resource path in a ting (`path: "/**"`) for Quick Open Names.
    LoadAllNames { ting_id: String, generation: u64 },
    /// Run Ting's own `search` query unchanged (`POST /v1/query`).
    Search {
        ting_id: String,
        text: String,
        seq: u64,
    },
    /// Send a message (`POST /v1/tings/<ting>/messages`).
    SendMessage {
        ting_id: String,
        to: Vec<String>,
        tldr: String,
        body: Option<String>,
        idempotency_key: String,
        draft_key: String,
        sent_text: String,
    },
    /// Fetch an older page of messages (`POST /v1/query`).
    LoadOlderMessages {
        ting_id: String,
        view_id: String,
        to: Option<String>,
        subtree: bool,
        before: i64,
    },
    /// Stop all network threads cleanly (releasing any held lease).
    #[allow(dead_code)]
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum IdentityCheck {
    Anonymous,
    Registered { actor_id: String, name: String },
    Unregistered,
    Fatal(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseStatus {
    Held,
    Conflict,
    Fatal(String),
}

#[derive(Debug)]
pub enum NetEvent {
    StatusChecked(IdentityCheck),
    LiveConnected,
    LiveDisconnected {
        reason: String,
    },
    LiveFatal(String),
    LiveBatch {
        generation: Option<u64>,
        ting: Option<String>,
        changes: Vec<Value>,
        warnings: Vec<String>,
    },
    LiveTopError {
        message: String,
    },
    JoinedTing {
        ting_id: String,
        result: Result<(), String>,
    },
    SendResult {
        ting_id: String,
        draft_key: String,
        sent_text: String,
        result: Result<(), String>,
    },
    OlderMessages {
        ting_id: String,
        view_id: String,
        before: i64,
        result: Result<(Vec<Value>, bool), String>,
    },
    IamRegistered(Result<(String, String), String>),
    NamesPage {
        ting_id: String,
        generation: u64,
        items: Vec<Value>,
        done: bool,
        error: Option<String>,
    },
    SearchResult {
        seq: u64,
        result: Result<Vec<Value>, String>,
    },
    LeaseState(LeaseStatus),
    ServerWarning(String),
}

enum LiveMsg {
    SetViews {
        generation: u64,
        views: BTreeMap<String, Value>,
    },
    UseAnonymous,
    ReloadIdentity,
    Shutdown,
}

enum ReqMsg {
    CheckStatus,
    RegisterIam {
        name: String,
        description: String,
    },
    JoinTing {
        ting_id: String,
    },
    LoadAllNames {
        ting_id: String,
        generation: u64,
    },
    Search {
        ting_id: String,
        text: String,
        seq: u64,
    },
    SendMessage {
        ting_id: String,
        to: Vec<String>,
        tldr: String,
        body: Option<String>,
        idempotency_key: String,
        draft_key: String,
        sent_text: String,
    },
    LoadOlderMessages {
        ting_id: String,
        view_id: String,
        to: Option<String>,
        subtree: bool,
        before: i64,
    },
    UseAnonymous,
    Shutdown,
}

pub struct NetHandle {
    live_tx: Sender<LiveMsg>,
    req_tx: Sender<ReqMsg>,
    lease_client: Client,
    event_tx: Sender<NetEvent>,
    stop: Arc<AtomicBool>,
    lease_started: bool,
    threads: Vec<JoinHandle<()>>,
}

impl NetHandle {
    pub fn spawn(mut base_client: Client) -> (Self, Receiver<NetEvent>) {
        // Ensure rustls has ring installed as its crypto provider (consistent with ureq).
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        base_client.set_quiet(true);

        let (event_tx, event_rx) = mpsc::channel();
        let (live_tx, live_rx) = mpsc::channel();
        let (req_tx, req_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));

        let live_client = base_client.duplicate();
        let live_events = event_tx.clone();
        let live_stop = Arc::clone(&stop);
        let live_thread = thread::Builder::new()
            .name("ting-tui-live".into())
            .spawn(move || run_live(live_client, live_rx, live_events, live_stop))
            .expect("spawn live thread");

        let req_client = base_client.duplicate();
        let req_events = event_tx.clone();
        let req_stop = Arc::clone(&stop);
        let req_thread = thread::Builder::new()
            .name("ting-tui-req".into())
            .spawn(move || run_requests(req_client, req_rx, req_events, req_stop))
            .expect("spawn request thread");

        let handle = Self {
            live_tx,
            req_tx,
            lease_client: base_client,
            event_tx,
            stop,
            lease_started: false,
            threads: vec![live_thread, req_thread],
        };
        (handle, event_rx)
    }

    pub fn send(&mut self, cmd: NetCommand) {
        match cmd {
            NetCommand::SetViews { generation, views } => {
                let _ = self.live_tx.send(LiveMsg::SetViews { generation, views });
            }
            NetCommand::CheckStatus => {
                let _ = self.req_tx.send(ReqMsg::CheckStatus);
            }
            NetCommand::StartLease => {
                if !self.lease_started && self.lease_client.has_identity() {
                    self.lease_started = true;
                    let mut client = self.lease_client.duplicate();
                    let _ = client.reload_keys();
                    let tx = self.event_tx.clone();
                    let stop = Arc::clone(&self.stop);
                    if let Ok(t) = thread::Builder::new()
                        .name("ting-tui-lease".into())
                        .spawn(move || run_lease(client, tx, stop))
                    {
                        self.threads.push(t);
                    }
                }
            }
            NetCommand::UseAnonymousLive => {
                let _ = self.live_tx.send(LiveMsg::UseAnonymous);
                let _ = self.req_tx.send(ReqMsg::UseAnonymous);
            }
            NetCommand::ReloadIdentityLive => {
                let _ = self.live_tx.send(LiveMsg::ReloadIdentity);
            }
            NetCommand::RegisterIam { name, description } => {
                let _ = self.req_tx.send(ReqMsg::RegisterIam { name, description });
            }
            NetCommand::JoinTing { ting_id } => {
                let _ = self.req_tx.send(ReqMsg::JoinTing { ting_id });
            }
            NetCommand::LoadAllNames {
                ting_id,
                generation,
            } => {
                let _ = self.req_tx.send(ReqMsg::LoadAllNames {
                    ting_id,
                    generation,
                });
            }
            NetCommand::Search { ting_id, text, seq } => {
                let _ = self.req_tx.send(ReqMsg::Search { ting_id, text, seq });
            }
            NetCommand::SendMessage {
                ting_id,
                to,
                tldr,
                body,
                idempotency_key,
                draft_key,
                sent_text,
            } => {
                let _ = self.req_tx.send(ReqMsg::SendMessage {
                    ting_id,
                    to,
                    tldr,
                    body,
                    idempotency_key,
                    draft_key,
                    sent_text,
                });
            }
            NetCommand::LoadOlderMessages {
                ting_id,
                view_id,
                to,
                subtree,
                before,
            } => {
                let _ = self.req_tx.send(ReqMsg::LoadOlderMessages {
                    ting_id,
                    view_id,
                    to,
                    subtree,
                    before,
                });
            }
            NetCommand::Shutdown => {
                self.shutdown();
            }
        }
    }

    pub fn shutdown(&mut self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.live_tx.send(LiveMsg::Shutdown);
        let _ = self.req_tx.send(ReqMsg::Shutdown);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut pending = std::mem::take(&mut self.threads);
        while !pending.is_empty() && Instant::now() < deadline {
            let mut still_running = Vec::with_capacity(pending.len());
            for t in pending {
                if t.is_finished() {
                    let _ = t.join();
                } else {
                    still_running.push(t);
                }
            }
            pending = still_running;
            if !pending.is_empty() {
                thread::sleep(Duration::from_millis(20));
            }
        }
        // Any thread still blocked on a stalled socket after the 2 s grace
        // window is detached so quitting never hangs.
    }
}

impl Drop for NetHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ── Live WebSocket thread ────────────────────────────────────────────────────

const LIVE_PING_IDLE: Duration = Duration::from_secs(10);
const LIVE_PONG_TIMEOUT: Duration = Duration::from_secs(5);

fn run_live(
    mut client: Client,
    rx: Receiver<LiveMsg>,
    tx: Sender<NetEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut desired_views: Option<(u64, BTreeMap<String, Value>)> = None;
    let mut backoff_secs: u64 = 1;
    let mut fatal = false;

    // Wait briefly for the initial SetViews (or Shutdown / UseAnonymous) so we
    // don't open a socket with an empty set before App configures views.
    while desired_views.is_none() && !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(LiveMsg::SetViews { generation, views }) => {
                desired_views = Some((generation, views));
            }
            Ok(LiveMsg::UseAnonymous) => client = client.duplicate_anonymous(),
            Ok(LiveMsg::ReloadIdentity) => {
                let _ = client.reload_keys();
            }
            Ok(LiveMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }

    while !stop.load(Ordering::Relaxed) && !fatal {
        // Drain any queued view updates before connecting.
        while let Ok(msg) = rx.try_recv() {
            match msg {
                LiveMsg::SetViews { generation, views } => {
                    desired_views = Some((generation, views));
                }
                LiveMsg::UseAnonymous => client = client.duplicate_anonymous(),
                LiveMsg::ReloadIdentity => {
                    let _ = client.reload_keys();
                }
                LiveMsg::Shutdown => return,
            }
        }

        match connect_live(&client) {
            Ok(mut ws) => {
                backoff_secs = 1;
                let _ = tx.send(NetEvent::LiveConnected);
                if let Some((generation, views)) = &desired_views {
                    let frame = json!({ "generation": generation, "replace": views }).to_string();
                    if ws.send(Message::Text(frame.into())).is_err() {
                        let _ = tx.send(NetEvent::LiveDisconnected {
                            reason: "connection closed".into(),
                        });
                        sleep_or_control(&rx, &stop, &mut desired_views, &mut client, backoff_secs);
                        backoff_secs = (backoff_secs * 2).min(15);
                        continue;
                    }
                }

                let mut last_rx = Instant::now();
                let mut ping_sent_at: Option<Instant> = None;

                let disconnect_reason = loop {
                    if stop.load(Ordering::Relaxed) {
                        let _ = ws.close(None);
                        return;
                    }
                    // Check for outbound control updates. Send every queued
                    // SetViews in order so rapid A -> B -> A transitions are
                    // not coalesced away before the server sees B.
                    let mut reconnect_anon = false;
                    let mut send_err: Option<String> = None;
                    while let Ok(msg) = rx.try_recv() {
                        match msg {
                            LiveMsg::SetViews { generation, views } => {
                                let frame = json!({ "generation": generation, "replace": &views })
                                    .to_string();
                                desired_views = Some((generation, views));
                                if !reconnect_anon
                                    && send_err.is_none()
                                    && let Err(e) = ws.send(Message::Text(frame.into()))
                                {
                                    send_err = Some(sanitize_inline(&e.to_string()));
                                }
                            }
                            LiveMsg::UseAnonymous => {
                                client = client.duplicate_anonymous();
                                reconnect_anon = true;
                            }
                            LiveMsg::ReloadIdentity => {
                                let _ = client.reload_keys();
                                reconnect_anon = true;
                            }
                            LiveMsg::Shutdown => {
                                let _ = ws.close(None);
                                return;
                            }
                        }
                    }
                    if reconnect_anon {
                        let _ = ws.close(None);
                        break None;
                    }
                    if let Some(err) = send_err {
                        break Some(err);
                    }

                    match ws.read() {
                        Ok(Message::Text(text)) => {
                            last_rx = Instant::now();
                            ping_sent_at = None;
                            if handle_live_frame(&text, &tx) {
                                fatal = true;
                                let _ = ws.close(None);
                                break None;
                            }
                        }
                        Ok(Message::Ping(payload)) => {
                            last_rx = Instant::now();
                            ping_sent_at = None;
                            let _ = ws.send(Message::Pong(payload));
                        }
                        Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => {
                            last_rx = Instant::now();
                            ping_sent_at = None;
                        }
                        Ok(Message::Close(_)) => {
                            break Some("server closed socket".into());
                        }
                        Err(WsError::Io(ref e))
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            ) =>
                        {
                            if let Some(sent) = ping_sent_at {
                                if sent.elapsed() >= LIVE_PONG_TIMEOUT {
                                    let _ = ws.close(None);
                                    break Some("connection timed out".into());
                                }
                            } else if last_rx.elapsed() >= LIVE_PING_IDLE {
                                if let Err(e) = ws.send(Message::Ping(Vec::new().into())) {
                                    break Some(sanitize_inline(&e.to_string()));
                                }
                                ping_sent_at = Some(Instant::now());
                            }
                        }
                        Err(e) => {
                            break Some(sanitize_inline(&e.to_string()));
                        }
                    }
                };

                if fatal || stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(reason) = disconnect_reason {
                    let _ = tx.send(NetEvent::LiveDisconnected { reason });
                    if sleep_or_control(&rx, &stop, &mut desired_views, &mut client, backoff_secs) {
                        return;
                    }
                    backoff_secs = (backoff_secs * 2).min(15);
                }
            }
            Err(ConnectError::Fatal(msg)) => {
                let _ = tx.send(NetEvent::LiveFatal(msg));
                return;
            }
            Err(ConnectError::Transient(reason)) => {
                let _ = tx.send(NetEvent::LiveDisconnected { reason });
                if sleep_or_control(&rx, &stop, &mut desired_views, &mut client, backoff_secs) {
                    return;
                }
                backoff_secs = (backoff_secs * 2).min(15);
            }
        }
    }
}

enum ConnectError {
    Fatal(String),
    Transient(String),
}

fn connect_live(client: &Client) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, ConnectError> {
    let (ws_url, headers) = client
        .live_upgrade()
        .map_err(|e| ConnectError::Fatal(sanitize_inline(&format!("{e:#}"))))?;
    let mut request = ws_url
        .as_str()
        .into_client_request()
        .map_err(|e| ConnectError::Fatal(sanitize_inline(&e.to_string())))?;
    for (k, v) in headers {
        let name = HeaderName::from_bytes(k.as_bytes())
            .map_err(|e| ConnectError::Fatal(sanitize_inline(&e.to_string())))?;
        let val = HeaderValue::from_str(&v)
            .map_err(|e| ConnectError::Fatal(sanitize_inline(&e.to_string())))?;
        request.headers_mut().insert(name, val);
    }

    let url = url::Url::parse(&ws_url)
        .map_err(|e| ConnectError::Fatal(sanitize_inline(&e.to_string())))?;
    let host = url
        .host_str()
        .ok_or_else(|| ConnectError::Fatal("Missing host in TING_URL".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| ConnectError::Fatal("Missing port in TING_URL".into()))?;
    let addrs = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map_err(|e| ConnectError::Transient(sanitize_inline(&e.to_string())))?;
    let mut last_err = None;
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tcp = stream.ok_or_else(|| {
        ConnectError::Transient(sanitize_inline(
            &last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| format!("Cannot reach {}", client.base())),
        ))
    })?;
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

    let (mut ws, _resp) =
        tungstenite::client_tls_with_config(request, tcp, None, None).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(WsError::Http(resp)) => {
                let status = resp.status().as_u16();
                let body = resp
                    .body()
                    .as_deref()
                    .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                    .unwrap_or_default();
                let kind = body["error"].as_str().unwrap_or_default();
                let msg = sanitize_inline(body["message"].as_str().unwrap_or_default());
                let full = if msg.is_empty() {
                    format!("HTTP {status} {kind}").trim().to_owned()
                } else {
                    msg
                };
                if is_fatal_auth_or_identity(status, kind) {
                    ConnectError::Fatal(full)
                } else {
                    ConnectError::Transient(full)
                }
            }
            other => ConnectError::Transient(sanitize_inline(&other.to_string())),
        })?;

    set_ws_read_timeout(&mut ws, Duration::from_millis(50));
    Ok(ws)
}

fn set_ws_read_timeout(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, timeout: Duration) {
    match ws.get_mut() {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(Some(timeout));
        }
        MaybeTlsStream::Rustls(tls) => {
            let _ = tls.get_mut().set_read_timeout(Some(timeout));
        }
        _ => {}
    }
}

/// Returns `true` if the frame carries a fatal auth/identity error (stop retrying).
fn handle_live_frame(text: &str, tx: &Sender<NetEvent>) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    if let Some(changes) = v["changes"].as_array() {
        let warnings = v["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(sanitize_inline))
            .collect();
        let _ = tx.send(NetEvent::LiveBatch {
            generation: v["generation"].as_u64(),
            ting: v["ting"].as_str().map(sanitize_inline),
            changes: changes.clone(),
            warnings,
        });
        return false;
    }
    if let Some(err) = v["error"].as_str() {
        let err_s = sanitize_inline(err);
        let msg = sanitize_inline(v["message"].as_str().unwrap_or(&err_s));
        if matches!(
            err,
            "unauthorized" | "identity_closed" | "identity_proof" | "forbidden"
        ) {
            let _ = tx.send(NetEvent::LiveFatal(msg));
            return true;
        }
        let _ = tx.send(NetEvent::LiveTopError { message: msg });
    }
    false
}

/// Sleep for `secs` seconds while still handling shutdown and view updates.
/// Returns `true` if shutdown was requested.
fn sleep_or_control(
    rx: &Receiver<LiveMsg>,
    stop: &AtomicBool,
    desired_views: &mut Option<(u64, BTreeMap<String, Value>)>,
    client: &mut Client,
    secs: u64,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !stop.load(Ordering::Relaxed) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok(LiveMsg::SetViews { generation, views }) => {
                *desired_views = Some((generation, views));
            }
            Ok(LiveMsg::UseAnonymous) => *client = client.duplicate_anonymous(),
            Ok(LiveMsg::ReloadIdentity) => {
                let _ = client.reload_keys();
            }
            Ok(LiveMsg::Shutdown) | Err(RecvTimeoutError::Disconnected) => return true,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    true
}

// ── Request thread ───────────────────────────────────────────────────────────

fn run_requests(
    mut client: Client,
    rx: Receiver<ReqMsg>,
    tx: Sender<NetEvent>,
    stop: Arc<AtomicBool>,
) {
    while let Ok(msg) = rx.recv() {
        // On shutdown, skip read/listing work but still flush queued sends
        // within the 2 s shutdown grace window so accepted drafts aren't lost.
        if stop.load(Ordering::Relaxed) && !matches!(msg, ReqMsg::SendMessage { .. }) {
            if matches!(msg, ReqMsg::Shutdown) {
                return;
            }
            continue;
        }
        match msg {
            ReqMsg::Shutdown => return,
            ReqMsg::UseAnonymous => {
                client = client.duplicate_anonymous();
            }
            ReqMsg::CheckStatus => {
                if !client.has_identity() {
                    let _ = tx.send(NetEvent::StatusChecked(IdentityCheck::Anonymous));
                    continue;
                }
                let res = client.call("GET", "status", Value::Null);
                flush_warnings(&client, &tx);
                let check = match res {
                    Ok(v) => {
                        let actor_id = sanitize_inline(v["actor_id"].as_str().unwrap_or_default());
                        let name = sanitize_inline(v["name"].as_str().unwrap_or(&actor_id));
                        IdentityCheck::Registered { actor_id, name }
                    }
                    Err(e) => {
                        if let Some(he) = e.downcast_ref::<HttpError>() {
                            if he.code == 404 && he.kind == "no_identity" {
                                IdentityCheck::Unregistered
                            } else if is_fatal_auth_or_identity(he.code, &he.kind) {
                                IdentityCheck::Fatal(format_http_error(he))
                            } else {
                                IdentityCheck::Error(format_http_error(he))
                            }
                        } else {
                            IdentityCheck::Error(sanitize_inline(&format!("{e:#}")))
                        }
                    }
                };
                let _ = tx.send(NetEvent::StatusChecked(check));
            }
            ReqMsg::RegisterIam { name, description } => {
                let out = match client.provision_keys() {
                    Err(e) => Err(format_anyhow_error(&e)),
                    Ok(()) => {
                        let mut body = json!({
                            "kind": "human",
                            "name": name,
                        });
                        if !description.trim().is_empty() {
                            body["description"] = json!(description);
                        }
                        let res = client.call("POST", "iam", body);
                        flush_warnings(&client, &tx);
                        match res {
                            Ok(v) => {
                                let actor_id =
                                    sanitize_inline(v["actor_id"].as_str().unwrap_or_default());
                                let returned_name =
                                    sanitize_inline(v["name"].as_str().unwrap_or(&name));
                                Ok((actor_id, returned_name))
                            }
                            Err(e) => Err(format_anyhow_error(&e)),
                        }
                    }
                };
                let _ = tx.send(NetEvent::IamRegistered(out));
            }
            ReqMsg::JoinTing { ting_id } => {
                let res = client.call("PUT", &format!("tings/{ting_id}/join"), json!({}));
                flush_warnings(&client, &tx);
                let out = res.map(|_| ()).map_err(|e| format_anyhow_error(&e));
                let _ = tx.send(NetEvent::JoinedTing {
                    ting_id,
                    result: out,
                });
            }
            ReqMsg::LoadAllNames {
                ting_id,
                generation,
            } => {
                const MAX_NAMES_PAGES: usize = 20;
                let mut start: Option<String> = None;
                for page in 0..MAX_NAMES_PAGES {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let mut q = json!({
                        "type": "resources",
                        "ting": ting_id,
                        "path": "/**",
                        "limit": 500
                    });
                    if let Some(ref s) = start {
                        q["start"] = json!(s);
                    }
                    let res = client.call("POST", "query", q);
                    flush_warnings(&client, &tx);
                    match res {
                        Ok(v) => {
                            let items = v["items"].as_array().cloned().unwrap_or_default();
                            let more = v["more"].as_bool().unwrap_or(false);
                            let last_path = items
                                .last()
                                .and_then(|item| item["path"].as_str())
                                .map(str::to_owned);
                            let capped = page + 1 == MAX_NAMES_PAGES && more;
                            let done = !more || last_path.is_none() || capped;
                            let _ = tx.send(NetEvent::NamesPage {
                                ting_id: ting_id.clone(),
                                generation,
                                items,
                                done,
                                error: capped.then(|| "Showing first 10,000 paths".to_owned()),
                            });
                            if done {
                                break;
                            }
                            start = last_path;
                        }
                        Err(e) => {
                            let _ = tx.send(NetEvent::NamesPage {
                                ting_id: ting_id.clone(),
                                generation,
                                items: vec![],
                                done: true,
                                error: Some(format_anyhow_error(&e)),
                            });
                            break;
                        }
                    }
                }
            }
            ReqMsg::Search { ting_id, text, seq } => {
                let q = json!({
                    "type": "search",
                    "ting": ting_id,
                    "text": text,
                    "limit": 20
                });
                let res = client.call("POST", "query", q);
                flush_warnings(&client, &tx);
                let out = match res {
                    Ok(v) => Ok(v["items"].as_array().cloned().unwrap_or_default()),
                    Err(e) => Err(format_anyhow_error(&e)),
                };
                let _ = tx.send(NetEvent::SearchResult { seq, result: out });
            }
            ReqMsg::SendMessage {
                ting_id,
                to,
                tldr,
                body,
                idempotency_key,
                draft_key,
                sent_text,
            } => {
                let mut payload = json!({
                    "to": to,
                    "tldr": tldr,
                });
                if let Some(b) = body {
                    payload["body"] = json!(b);
                }
                let res = client.send(
                    &format!("tings/{ting_id}/messages"),
                    payload,
                    &idempotency_key,
                );
                flush_warnings(&client, &tx);
                let out = res.map(|_| ()).map_err(|e| format_anyhow_error(&e));
                let _ = tx.send(NetEvent::SendResult {
                    ting_id,
                    draft_key,
                    sent_text,
                    result: out,
                });
            }
            ReqMsg::LoadOlderMessages {
                ting_id,
                view_id,
                to,
                subtree,
                before,
            } => {
                let q = messages_query(&ting_id, to.as_deref(), subtree, Some(before), 50);
                let res = client.call("POST", "query", q);
                flush_warnings(&client, &tx);
                let out = match res {
                    Ok(v) => {
                        let items = v["items"].as_array().cloned().unwrap_or_default();
                        let more = v["more"].as_bool().unwrap_or(false);
                        Ok((items, more))
                    }
                    Err(e) => Err(format_anyhow_error(&e)),
                };
                let _ = tx.send(NetEvent::OlderMessages {
                    ting_id,
                    view_id,
                    before,
                    result: out,
                });
            }
        }
    }
}

// ── Lease thread ─────────────────────────────────────────────────────────────

fn run_lease(mut client: Client, tx: Sender<NetEvent>, stop: Arc<AtomicBool>) {
    let instance = random_key();
    let connect_body = json!({
        "instance": instance,
        "route": "stdout",
    });
    let mut backoff = 2u64;

    while !stop.load(Ordering::Relaxed) {
        client.lease.clear();
        let res = client.call("POST", "connect", connect_body.clone());
        flush_warnings(&client, &tx);
        match res {
            Ok(state) => {
                let Some(lease) = state["lease"].as_str().map(str::to_owned) else {
                    if sleep_stop(&stop, Duration::from_secs(backoff)) {
                        return;
                    }
                    backoff = (backoff * 2).min(30);
                    continue;
                };
                client.lease = lease;
                backoff = 2;
                let _ = tx.send(NetEvent::LeaseState(LeaseStatus::Held));

                // Renew every 15s (well within 45s lease TTL). Never poll events.
                let mut renewed = Instant::now();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        let _ = client.call("DELETE", "connection", Value::Null);
                        return;
                    }
                    if renewed.elapsed() >= Duration::from_secs(15) {
                        let r = client.call("POST", "connection/renew", json!({}));
                        flush_warnings(&client, &tx);
                        match r {
                            Ok(_) => renewed = Instant::now(),
                            Err(e) => {
                                if let Some(he) = e.downcast_ref::<HttpError>()
                                    && is_fatal_auth_or_identity(he.code, &he.kind)
                                {
                                    let _ = tx.send(NetEvent::LeaseState(LeaseStatus::Fatal(
                                        format_http_error(he),
                                    )));
                                    return;
                                }
                                // Stale lease or transient error: break to re-acquire.
                                break;
                            }
                        }
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
            Err(e) => {
                if let Some(he) = e.downcast_ref::<HttpError>() {
                    if he.code == 409 {
                        let _ = tx.send(NetEvent::LeaseState(LeaseStatus::Conflict));
                        if sleep_stop(&stop, Duration::from_secs(30)) {
                            return;
                        }
                        continue;
                    }
                    if is_fatal_auth_or_identity(he.code, &he.kind) {
                        let _ = tx.send(NetEvent::LeaseState(LeaseStatus::Fatal(
                            format_http_error(he),
                        )));
                        return;
                    }
                }
                if sleep_stop(&stop, Duration::from_secs(backoff)) {
                    return;
                }
                backoff = (backoff * 2).min(30);
            }
        }
    }
}

fn sleep_stop(stop: &AtomicBool, dur: Duration) -> bool {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return false;
        };
        thread::sleep(left.min(Duration::from_millis(100)));
    }
    true
}

fn flush_warnings(client: &Client, tx: &Sender<NetEvent>) {
    for w in client.drain_warnings() {
        let _ = tx.send(NetEvent::ServerWarning(sanitize_inline(&w)));
    }
}

fn is_fatal_auth_or_identity(code: u16, kind: &str) -> bool {
    code == 401
        || code == 410
        || matches!(kind, "unauthorized" | "identity_closed" | "identity_proof")
}

pub fn format_http_error(he: &HttpError) -> String {
    if he.kind == "structure" {
        let diag = ting_skills::structure::diagnostics(&he.details);
        let first = diag
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && *l != "Nothing committed. No messages sent.")
            .collect::<Vec<_>>()
            .join(" · ");
        if !first.is_empty() {
            return sanitize_inline(&first);
        }
    }
    let msg = sanitize_inline(&he.msg);
    if !msg.is_empty() {
        msg
    } else if !he.kind.is_empty() {
        format!("HTTP {} {}", he.code, sanitize_inline(&he.kind))
    } else {
        format!("HTTP {}", he.code)
    }
}

fn format_anyhow_error(e: &anyhow::Error) -> String {
    if let Some(he) = e.downcast_ref::<HttpError>() {
        format_http_error(he)
    } else {
        sanitize_inline(&format!("{e:#}"))
    }
}

pub fn random_key() -> String {
    use rand::{Rng, rngs::OsRng};
    format!("{:032x}", OsRng.r#gen::<u128>())
}
