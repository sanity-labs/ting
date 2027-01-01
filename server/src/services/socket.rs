//! `GET /v1/service` WebSocket lifecycle: subprotocol negotiation, authentication,
//! generation ownership, single ordered writer, JSON-RPC `declare`, self-checks,
//! and protocol close codes.

use super::*;
use axum::{
    extract::{
        State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, Uri},
};
use std::collections::BTreeMap;
use ting_services::{
    CloseCode, CommandSpec, DeclareParams, DeclareResult, JsonParseError, LoginFrame,
    MAX_FRAME_BYTES, MAX_SAFE_INTEGER, RPC_INVALID_PARAMS, RPC_INVALID_REQUEST,
    RPC_METHOD_NOT_FOUND, RPC_PARSE_ERROR, RpcError, RpcIdTracker, RpcResponse, SUBPROTOCOL,
    parse_no_duplicate_keys,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch},
    time::{Instant, sleep_until, timeout},
};

const MAX_SCAN_DEPTH: usize = 128;

fn offers_subprotocol(headers: &HeaderMap, wanted: &str) -> bool {
    headers.get_all("sec-websocket-protocol").iter().any(|v| {
        v.to_str()
            .ok()
            .is_some_and(|s| s.split(',').any(|p| p.trim() == wanted))
    })
}

struct Admitted {
    req: Box<api::Call>,
    token_id: String,
    iam: String,
    admission: AdmissionGuard,
}

pub async fn upgrade(
    State(app): State<App>,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response> {
    if uri.query().is_some() {
        return Err(invalid("Use Authorization or a first login frame"));
    }
    if !offers_subprotocol(&headers, SUBPROTOCOL) {
        return Err(invalid(
            "Unsupported websocket subprotocol; require ting.service.1",
        ));
    }
    // Hold a shutdown guard from upgrade admission through pending login and
    // final close so `shutdown.drained()` waits for every upgraded service socket
    // to send `1001 going away`.
    let Some(shutdown_guard) = app.shutdown.guard() else {
        return Err(unavailable());
    };
    let (admitted, mut guard) = if headers.contains_key("authorization") {
        let req = api::parse(
            &app,
            Method::GET,
            uri.clone(),
            headers.clone(),
            BTreeMap::new(),
            &[],
        )?;
        let (token_id, iam, admission) = authenticate_service(&app, &req)?;
        let guard = app
            .live_connections
            .acquire(token_id.clone(), live::Client::Actor(iam.clone()))?;
        (
            Some(Admitted {
                req: Box::new(req),
                token_id,
                iam,
                admission,
            }),
            guard,
        )
    } else {
        (None, app.live_connections.acquire_pending()?)
    };
    Ok(ws
        .protocols([SUBPROTOCOL])
        .max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |mut socket| async move {
            run(&app, &mut socket, admitted, &mut guard, headers, uri).await;
            drop(guard);
            drop(shutdown_guard);
        }))
}

enum LoginOutcome {
    Admitted(Box<Admitted>),
    Shutdown,
    Disconnected,
    Refused {
        error: Error,
        close: Option<CloseCode>,
    },
}

/// Permanent login-frame refusals close with `4004 login_refused` so the service
/// stops reconnecting; temporary refusals (`429`, `5xx`) close without `4004` so
/// it retries with backoff.
fn login_refusal_close(err: &Error) -> Option<CloseCode> {
    if err.0 == 429 || err.0 >= 500 {
        None
    } else {
        Some(CloseCode::LoginRefused)
    }
}

async fn recv_login(
    app: &App,
    ws: &mut WebSocket,
    guard: &mut live::Guard,
    mut headers: HeaderMap,
    uri: Uri,
) -> LoginOutcome {
    let timed_out = || LoginOutcome::Refused {
        error: Error(408, "login_timeout", "Login frame timed out".into()),
        close: None,
    };
    let deadline = Instant::now() + app.services.config.login_timeout;
    let text = loop {
        if app.shutdown.requested() {
            return LoginOutcome::Shutdown;
        }
        if Instant::now() >= deadline {
            return timed_out();
        }
        tokio::select! {
            biased;
            _ = app.shutdown.wait() => return LoginOutcome::Shutdown,
            _ = sleep_until(deadline) => {
                return timed_out();
            }
            msg = ws.recv() => match msg {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => {
                    if Instant::now() >= deadline {
                        return timed_out();
                    }
                    break text;
                }
                Some(Ok(Message::Binary(_))) => {
                    return LoginOutcome::Refused {
                        error: auth::denied(),
                        close: Some(CloseCode::LoginRefused),
                    };
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return LoginOutcome::Disconnected,
            },
        }
    };
    let login = match LoginFrame::parse_frame(&text) {
        Ok(login) => login,
        Err(_) => {
            return LoginOutcome::Refused {
                error: auth::denied(),
                close: Some(CloseCode::LoginRefused),
            };
        }
    };
    if let Err(error) = live::apply_login_headers(
        &mut headers,
        &login.token,
        login.identity.as_deref(),
        &login.proof,
    ) {
        let close = login_refusal_close(&error);
        return LoginOutcome::Refused { error, close };
    }
    let req = match api::parse(app, Method::GET, uri, headers, BTreeMap::new(), &[]) {
        Ok(req) => req,
        Err(error) => {
            let close = login_refusal_close(&error);
            return LoginOutcome::Refused { error, close };
        }
    };
    let (token_id, iam, admission) = match authenticate_service(app, &req) {
        Ok(v) => v,
        Err(error) => {
            let close = login_refusal_close(&error);
            return LoginOutcome::Refused { error, close };
        }
    };
    if let Err(error) = guard.authenticate(token_id.clone(), live::Client::Actor(iam.clone())) {
        let close = login_refusal_close(&error);
        return LoginOutcome::Refused { error, close };
    }
    LoginOutcome::Admitted(Box::new(Admitted {
        req: Box::new(req),
        token_id,
        iam,
        admission,
    }))
}

async fn register_revalidated(
    app: &App,
    req: Arc<api::Call>,
    token_id: String,
    mut admission: AdmissionGuard,
) -> std::result::Result<Registration, CloseCode> {
    #[cfg(test)]
    app.services
        .wait_before_register_hook(admission.seq())
        .await;

    let permit = tokio::select! {
        biased;
        _ = app.shutdown.wait() => return Err(CloseCode::GoingAway),
        p = app.dispatch.clone().acquire_owned() => p.map_err(|_| CloseCode::GoingAway)?,
    };
    let app_c = app.clone();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let db = app_c.db().map_err(|_| CloseCode::GoingAway)?;
        app_c
            .services
            .register_revalidated_locked(&db, token_id, req, &mut admission)
    })
    .await
    .map_err(|_| CloseCode::GoingAway)?
}

async fn send_close(ws: &mut WebSocket, code: Option<CloseCode>) {
    let frame = code.map(|c| CloseFrame {
        code: c.code(),
        reason: c.reason().into(),
    });
    // A provider can pipeline declare immediately after login. Dropping the
    // transport with unread frames can reset TCP and lose the terminal close
    // code. Discard those frames while waiting for the peer's close, bounded
    // by a single deadline even if it keeps writing.
    let _ = timeout(Duration::from_secs(1), async {
        if ws.send(Message::Close(frame)).await.is_ok() {
            while let Some(Ok(msg)) = ws.recv().await {
                if matches!(msg, Message::Close(_)) {
                    break;
                }
            }
        }
    })
    .await;
}

async fn send_text_timed(
    ws: &mut WebSocket,
    text: String,
    send_timeout: Duration,
) -> std::result::Result<(), ()> {
    timeout(send_timeout, ws.send(Message::Text(text.into())))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn send_text_or_interrupt(
    app: &App,
    ws: &mut WebSocket,
    text: String,
    evict_rx: &mut watch::Receiver<Option<CloseCode>>,
) -> std::result::Result<(), Option<CloseCode>> {
    if app.shutdown.requested() {
        return Err(Some(CloseCode::GoingAway));
    }
    if let Some(code) = *evict_rx.borrow() {
        return Err(Some(code));
    }
    let send_timeout = app.services.config.send_timeout;
    tokio::select! {
        biased;
        _ = app.shutdown.wait() => Err(Some(CloseCode::GoingAway)),
        _ = evict_rx.changed() => Err((*evict_rx.borrow()).or(Some(CloseCode::Replaced))),
        r = send_text_timed(ws, text, send_timeout) => r.map_err(|()| None),
    }
}

/// Acquires the single writer slot for the socket task with one pinned FIFO
/// acquisition kept alive across loop iterations so draining earlier outbound
/// frames never loses the socket's place in line to later waiters.
async fn acquire_writer_slot(
    app: &App,
    ws: &mut WebSocket,
    outbound_rx: &mut mpsc::Receiver<OutboundFrame>,
    slot: &Arc<Semaphore>,
    evict_rx: &mut watch::Receiver<Option<CloseCode>>,
) -> std::result::Result<OwnedSemaphorePermit, Option<CloseCode>> {
    #[cfg(test)]
    let acquire = TrackWait::new(
        slot.clone().acquire_owned(),
        app.services.take_socket_writer_wait_signal(),
    );
    #[cfg(not(test))]
    let acquire = slot.clone().acquire_owned();
    tokio::pin!(acquire);
    loop {
        if app.shutdown.requested() {
            return Err(Some(CloseCode::GoingAway));
        }
        if let Some(code) = *evict_rx.borrow() {
            return Err(Some(code));
        }
        tokio::select! {
            biased;
            _ = app.shutdown.wait() => return Err(Some(CloseCode::GoingAway)),
            _ = evict_rx.changed() => {
                if let Some(code) = *evict_rx.borrow() {
                    return Err(Some(code));
                }
            }
            p = &mut acquire => {
                return p.map_err(|_| None);
            }
            Some(OutboundFrame { text, _permit }) = outbound_rx.recv() => {
                send_text_or_interrupt(app, ws, text, evict_rx).await?;
                drop(_permit);
            }
        }
    }
}

async fn self_check_blocking(
    app: &App,
    req: &Arc<api::Call>,
    iam: &str,
    generation: u64,
) -> std::result::Result<(), Option<CloseCode>> {
    let permit = tokio::select! {
        biased;
        _ = app.shutdown.wait() => return Err(Some(CloseCode::GoingAway)),
        p = app.dispatch.clone().acquire_owned() => p.map_err(|_| None)?,
    };
    let app_c = app.clone();
    let req_c = req.clone();
    let iam_c = iam.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let db = app_c.db().map_err(|_| None)?;
        if !app_c.services.is_current(&iam_c, generation) {
            return Err(Some(CloseCode::Replaced));
        }
        let expires = app_c.services.generation_expiry(&iam_c, generation);
        check_service_auth(&db, &req_c, &iam_c, expires).map_err(Some)
    })
    .await
    .map_err(|_| None)?
}

fn next_check_instant(app: &App, iam: &str, generation: u64) -> Instant {
    let interval = app.services.config.self_check_interval;
    let now_inst = Instant::now();
    let base = now_inst + interval;
    if let Some(exp) = app.services.generation_expiry(iam, generation) {
        let delta_ms = exp.saturating_sub(now()).max(0) as u64;
        base.min(now_inst + Duration::from_millis(delta_ms))
    } else {
        base
    }
}

fn parse_strict_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
        .filter(|&id| id <= MAX_SAFE_INTEGER)
}

fn parse_strict_safe_u64_token(tok: &str) -> Option<u64> {
    let b = tok.as_bytes();
    if b.is_empty() {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    if !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    tok.parse::<u64>().ok().filter(|&n| n <= MAX_SAFE_INTEGER)
}

/// Classification of a text frame that failed `parse_no_duplicate_keys` with
/// `DuplicateKey` or `UnsafeNumber`. Correlates an invalid response ONLY when
/// there is a single unambiguous top-level safe-integer `id` (`id_count == 1`),
/// never guessing when `id` is duplicated, missing, or non-integer.
enum InvalidFrameKind {
    SyntaxError,
    Response { id: Option<u64> },
    Request { id: Option<u64> },
}

struct SyntaxScanner<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SyntaxScanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn scan_string(&mut self) -> std::result::Result<&'a str, ()> {
        let start = self.pos;
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.pos += 1;
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    self.pos += 1;
                    let slice = &self.input[start..self.pos];
                    serde_json::from_str::<serde::de::IgnoredAny>(slice).map_err(|_| ())?;
                    return Ok(slice);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(&esc) = self.bytes.get(self.pos) else {
                        return Err(());
                    };
                    if !matches!(
                        esc,
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' | b'u'
                    ) {
                        return Err(());
                    }
                    self.pos += 1;
                }
                0x00..=0x1F => return Err(()),
                _ => self.pos += 1,
            }
        }
        Err(())
    }

    fn scan_number(&mut self) -> std::result::Result<(), ()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return Err(()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(());
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err(());
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn expect_literal(&mut self, lit: &[u8]) -> std::result::Result<(), ()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn scan_value(&mut self, depth: usize) -> std::result::Result<(), ()> {
        if depth > MAX_SCAN_DEPTH {
            return Err(());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.scan_object(depth + 1),
            Some(b'[') => self.scan_array(depth + 1),
            Some(b'"') => self.scan_string().map(|_| ()),
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.scan_number(),
            _ => Err(()),
        }
    }

    fn scan_array(&mut self, depth: usize) -> std::result::Result<(), ()> {
        self.pos += 1; // '['
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.scan_value(depth)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(()),
            }
        }
    }

    fn scan_object(&mut self, depth: usize) -> std::result::Result<(), ()> {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.skip_ws();
            let _ = self.scan_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(());
            }
            self.pos += 1;
            self.scan_value(depth)?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(()),
            }
        }
    }
}

/// Validates full RFC 8259 JSON syntax without collapsing duplicate keys and
/// inspects only unambiguous top-level keys for `-32600` error reporting.
fn inspect_invalid_json_frame(raw: &str) -> InvalidFrameKind {
    let mut sc = SyntaxScanner::new(raw);
    sc.skip_ws();
    if sc.peek() != Some(b'{') {
        if sc.scan_value(0).is_err() {
            return InvalidFrameKind::SyntaxError;
        }
        sc.skip_ws();
        return if sc.pos == sc.bytes.len() {
            InvalidFrameKind::Request { id: None }
        } else {
            InvalidFrameKind::SyntaxError
        };
    }

    sc.pos += 1; // '{'
    sc.skip_ws();
    let mut method_count: usize = 0;
    let mut result_or_error_count: usize = 0;
    let mut id_count: usize = 0;
    let mut id_value: Option<u64> = None;

    if sc.peek() == Some(b'}') {
        sc.pos += 1;
    } else {
        loop {
            sc.skip_ws();
            let Ok(key_slice) = sc.scan_string() else {
                return InvalidFrameKind::SyntaxError;
            };
            let Ok(key) = serde_json::from_str::<String>(key_slice) else {
                return InvalidFrameKind::SyntaxError;
            };
            sc.skip_ws();
            if sc.peek() != Some(b':') {
                return InvalidFrameKind::SyntaxError;
            }
            sc.pos += 1;
            sc.skip_ws();
            let val_start = sc.pos;
            if sc.scan_value(1).is_err() {
                return InvalidFrameKind::SyntaxError;
            }
            let val_end = sc.pos;
            match key.as_str() {
                "method" => method_count += 1,
                "result" | "error" => result_or_error_count += 1,
                "id" => {
                    id_count += 1;
                    id_value = parse_strict_safe_u64_token(&raw[val_start..val_end]);
                }
                _ => {}
            }
            sc.skip_ws();
            match sc.peek() {
                Some(b',') => sc.pos += 1,
                Some(b'}') => {
                    sc.pos += 1;
                    break;
                }
                _ => return InvalidFrameKind::SyntaxError,
            }
        }
    }

    sc.skip_ws();
    if sc.pos != sc.bytes.len() {
        return InvalidFrameKind::SyntaxError;
    }

    let unambiguous_id = if id_count == 1 { id_value } else { None };
    if method_count == 0 && result_or_error_count > 0 {
        InvalidFrameKind::Response { id: unambiguous_id }
    } else {
        InvalidFrameKind::Request { id: unambiguous_id }
    }
}

struct RpcContext<'a> {
    app: &'a App,
    ws: &'a mut WebSocket,
    iam: &'a str,
    generation: u64,
    outbound_rx: &'a mut mpsc::Receiver<OutboundFrame>,
    slot: &'a Arc<Semaphore>,
    evict_rx: &'a mut watch::Receiver<Option<CloseCode>>,
    id_tracker: &'a mut RpcIdTracker,
    last_revision: &'a mut Option<String>,
    first_declare_deadline: &'a mut Option<Instant>,
}

impl RpcContext<'_> {
    async fn send_rpc_error(
        &mut self,
        id: Option<u64>,
        code: i64,
        message: impl Into<String>,
    ) -> std::result::Result<(), Option<CloseCode>> {
        let err = RpcError::standard(code, message);
        let Ok(encoded) = RpcResponse::encode_error(id, &err) else {
            return Err(Some(CloseCode::ProtocolError));
        };
        let _permit = acquire_writer_slot(
            self.app,
            self.ws,
            self.outbound_rx,
            self.slot,
            self.evict_rx,
        )
        .await?;
        send_text_or_interrupt(self.app, self.ws, encoded, self.evict_rx).await
    }
}

fn deliver_invalid_reply(ctx: &RpcContext<'_>, id: Option<u64>) {
    let Some(rpc_id) = id else {
        return;
    };
    if let Some(pending) = ctx
        .app
        .services
        .take_pending(ctx.iam, ctx.generation, rpc_id)
    {
        let _ = pending.tx.send(PendingOutcome::InvalidReply);
    }
}

fn handle_response_frame(ctx: &RpcContext<'_>, text: &str, obj: &serde_json::Map<String, Value>) {
    let Some(rpc_id) = parse_strict_u64(obj.get("id")) else {
        return;
    };
    let Some(pending) = ctx
        .app
        .services
        .take_pending(ctx.iam, ctx.generation, rpc_id)
    else {
        return;
    };
    let outcome = match RpcResponse::parse_frame(text) {
        Ok(RpcResponse::Error {
            id: Some(parsed_id),
            error,
        }) if parsed_id == rpc_id => PendingOutcome::ServiceError(error),
        Ok(RpcResponse::Result {
            id: parsed_id,
            result,
        }) if parsed_id == rpc_id => match pending.kind {
            PendingKind::Invoke { command } => serde_json::from_value::<CallResult>(result)
                .ok()
                .filter(|res| res.validate_for_command(&command).is_ok())
                .map_or(PendingOutcome::InvalidReply, PendingOutcome::CallResult),
            PendingKind::Lookup => serde_json::from_value::<LookupResult>(result)
                .ok()
                .filter(|res| res.validate().is_ok())
                .map_or(PendingOutcome::InvalidReply, PendingOutcome::LookupResult),
        },
        _ => PendingOutcome::InvalidReply,
    };
    let _ = pending.tx.send(outcome);
}

async fn handle_text_frame(
    ctx: &mut RpcContext<'_>,
    text: &str,
) -> std::result::Result<(), Option<CloseCode>> {
    if text.len() > MAX_FRAME_BYTES {
        return Err(Some(CloseCode::ProtocolError));
    }
    let val = match parse_no_duplicate_keys(text) {
        Ok(v) => v,
        Err(JsonParseError::Syntax(_)) => {
            let _ = ctx
                .send_rpc_error(None, RPC_PARSE_ERROR, "Parse error")
                .await;
            return Err(Some(CloseCode::ProtocolError));
        }
        Err(JsonParseError::DuplicateKey { key, .. }) => {
            match inspect_invalid_json_frame(text) {
                InvalidFrameKind::SyntaxError => {
                    let _ = ctx
                        .send_rpc_error(None, RPC_PARSE_ERROR, "Parse error")
                        .await;
                    return Err(Some(CloseCode::ProtocolError));
                }
                InvalidFrameKind::Response { id } => {
                    deliver_invalid_reply(ctx, id);
                }
                InvalidFrameKind::Request { id } => {
                    if let Some(n) = id {
                        let _ = ctx.id_tracker.observe(n);
                    }
                    ctx.send_rpc_error(
                        id,
                        RPC_INVALID_REQUEST,
                        format!("Duplicate JSON key '{key}'"),
                    )
                    .await?;
                }
            }
            return Ok(());
        }
        Err(JsonParseError::UnsafeNumber { token, .. }) => {
            match inspect_invalid_json_frame(text) {
                InvalidFrameKind::SyntaxError => {
                    let _ = ctx
                        .send_rpc_error(None, RPC_PARSE_ERROR, "Parse error")
                        .await;
                    return Err(Some(CloseCode::ProtocolError));
                }
                InvalidFrameKind::Response { id } => {
                    deliver_invalid_reply(ctx, id);
                }
                InvalidFrameKind::Request { id } => {
                    if let Some(n) = id {
                        let _ = ctx.id_tracker.observe(n);
                    }
                    ctx.send_rpc_error(
                        id,
                        RPC_INVALID_REQUEST,
                        format!(
                            "JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
                        ),
                    )
                    .await?;
                }
            }
            return Ok(());
        }
    };

    let Some(obj) = val.as_object() else {
        ctx.send_rpc_error(None, RPC_INVALID_REQUEST, "Invalid Request")
            .await?;
        return Ok(());
    };

    // JSON-RPC response from service -> ting: correlate by unambiguous integer ID.
    // Unknown or late/duplicate replies are silently dropped; invalid replies resolve
    // only their correlated pending call as `outcome_unknown`.
    if !obj.contains_key("method") && (obj.contains_key("result") || obj.contains_key("error")) {
        handle_response_frame(ctx, text, obj);
        return Ok(());
    }

    let Some(id) = parse_strict_u64(obj.get("id")) else {
        ctx.send_rpc_error(None, RPC_INVALID_REQUEST, "Invalid Request")
            .await?;
        return Ok(());
    };

    let valid_envelope = obj
        .keys()
        .all(|k| matches!(k.as_str(), "jsonrpc" | "id" | "method" | "params"))
        && obj.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && obj.get("method").and_then(Value::as_str).is_some();

    if !valid_envelope {
        let _ = ctx.id_tracker.observe(id);
        ctx.send_rpc_error(Some(id), RPC_INVALID_REQUEST, "Invalid Request")
            .await?;
        return Ok(());
    }

    if let Err(e) = ctx.id_tracker.observe(id) {
        ctx.send_rpc_error(Some(id), RPC_INVALID_REQUEST, e.to_string())
            .await?;
        return Ok(());
    }

    let method = obj["method"].as_str().unwrap();
    if method != "declare" {
        ctx.send_rpc_error(Some(id), RPC_METHOD_NOT_FOUND, "Method not found")
            .await?;
        return Ok(());
    }

    let Some(params_val) = obj.get("params") else {
        ctx.send_rpc_error(
            Some(id),
            RPC_INVALID_PARAMS,
            "JSON-RPC request missing 'params'",
        )
        .await?;
        return Ok(());
    };
    if !params_val.is_object() {
        ctx.send_rpc_error(
            Some(id),
            RPC_INVALID_PARAMS,
            "JSON-RPC 'params' must be a JSON object",
        )
        .await?;
        return Ok(());
    }

    let params: DeclareParams = match serde_json::from_value(params_val.clone()) {
        Ok(p) => p,
        Err(e) => {
            ctx.send_rpc_error(Some(id), RPC_INVALID_PARAMS, e.to_string())
                .await?;
            return Ok(());
        }
    };
    if let Err(e) = params.validate() {
        ctx.send_rpc_error(Some(id), RPC_INVALID_PARAMS, e.to_string())
            .await?;
        return Ok(());
    }

    let mut commands = BTreeMap::<String, CommandSpec>::new();
    for cmd in params.commands {
        commands.insert(cmd.name.clone(), cmd);
    }
    let revision = mint_revision(ctx.last_revision.as_deref());
    let Ok(ack) = RpcResponse::encode_result(
        id,
        &DeclareResult {
            revision: revision.clone(),
        },
    ) else {
        return Err(Some(CloseCode::ProtocolError));
    };

    // Hold the single writer permit across sending the declare ack AND publishing
    // the new declaration, so:
    // - any earlier invoke for the old revision flushes strictly before this ack;
    // - no invoke for the new revision can precede this ack;
    // - no invoke for the old revision can follow this ack.
    let permit =
        acquire_writer_slot(ctx.app, ctx.ws, ctx.outbound_rx, ctx.slot, ctx.evict_rx).await?;
    if !ctx.app.services.is_current(ctx.iam, ctx.generation) {
        return Err((*ctx.evict_rx.borrow()).or(Some(CloseCode::Replaced)));
    }
    send_text_or_interrupt(ctx.app, ctx.ws, ack, ctx.evict_rx).await?;

    #[cfg(test)]
    ctx.app
        .services
        .wait_before_publish_declare_hook(ctx.generation)
        .await;

    let decl = Arc::new(Declaration {
        revision: revision.clone(),
        commands,
    });
    match ctx
        .app
        .services
        .set_declaration(ctx.iam, ctx.generation, decl)
    {
        Ok(true) => {
            *ctx.last_revision = Some(revision);
            *ctx.first_declare_deadline = None;
            drop(permit);
            Ok(())
        }
        Ok(false) => Err((*ctx.evict_rx.borrow()).or(Some(CloseCode::Replaced))),
        Err(_) => Err(None),
    }
}

async fn run(
    app: &App,
    ws: &mut WebSocket,
    admitted: Option<Admitted>,
    guard: &mut live::Guard,
    headers: HeaderMap,
    uri: Uri,
) {
    let Admitted {
        req,
        token_id,
        iam,
        admission,
    } = match admitted {
        Some(v) => v,
        None => match recv_login(app, ws, guard, headers, uri).await {
            LoginOutcome::Admitted(v) => *v,
            LoginOutcome::Disconnected => return,
            LoginOutcome::Shutdown => {
                send_close(ws, Some(CloseCode::GoingAway)).await;
                return;
            }
            LoginOutcome::Refused { error, close } => {
                let body = json!({"error": error.1, "message": error.2}).to_string();
                let _ = send_text_timed(ws, body, Duration::from_secs(1)).await;
                send_close(ws, close).await;
                return;
            }
        },
    };

    if app.shutdown.requested() {
        drop(admission);
        send_close(ws, Some(CloseCode::GoingAway)).await;
        return;
    }

    let req = Arc::new(*req);
    let Registration {
        guard: gen_guard,
        mut outbound_rx,
        slot,
        mut evict_rx,
    } = match register_revalidated(app, req.clone(), token_id, admission).await {
        Ok(r) => r,
        Err(code) => {
            send_close(ws, Some(code)).await;
            return;
        }
    };
    let generation = gen_guard.generation();
    let mut wake_rx = app.live.0.subscribe();
    let mut id_tracker = RpcIdTracker::new();
    let mut last_revision: Option<String> = None;
    let mut first_declare_deadline =
        Some(Instant::now() + app.services.config.first_declare_timeout);
    let mut next_self_check = next_check_instant(app, &iam, generation);

    // Only the socket task writes to the WebSocket. Control frames do not
    // consume the ordered application writer slot or change RPC ordering.
    let heartbeat = app.services.config.heartbeat_interval;
    let mut probe_at = Instant::now() + heartbeat;
    let mut outstanding_ping = None;

    let close_code: Option<CloseCode> = loop {
        if let Some(code) = *evict_rx.borrow() {
            break Some(code);
        }
        if app.shutdown.requested() {
            break Some(CloseCode::GoingAway);
        }
        let now_inst = Instant::now();
        if let Some(deadline) = first_declare_deadline
            && now_inst >= deadline
        {
            break Some(CloseCode::ProtocolError);
        }
        if first_declare_deadline.is_none() && now_inst >= probe_at {
            if outstanding_ping.is_some() {
                break Some(CloseCode::GoingAway);
            }
            let nonce = OsRng.r#gen::<[u8; 8]>();
            let ping = Message::Ping(nonce.to_vec().into());
            tokio::select! {
                biased;
                _ = app.shutdown.wait() => break Some(CloseCode::GoingAway),
                _ = evict_rx.changed() => break *evict_rx.borrow(),
                sent = timeout(heartbeat, ws.send(ping)) => {
                    if !matches!(sent, Ok(Ok(()))) {
                        break None;
                    }
                }
            }
            outstanding_ping = Some(nonce);
            probe_at = Instant::now() + heartbeat;
            continue;
        }
        if now_inst >= next_self_check {
            if let Err(code) = self_check_blocking(app, &req, &iam, generation).await {
                break code;
            }
            next_self_check = next_check_instant(app, &iam, generation);
            continue;
        }
        let first_deadline =
            first_declare_deadline.unwrap_or_else(|| now_inst + Duration::from_secs(86_400));

        tokio::select! {
            biased;
            _ = app.shutdown.wait() => break Some(CloseCode::GoingAway),
            _ = evict_rx.changed() => {
                if let Some(code) = *evict_rx.borrow() {
                    break Some(code);
                }
            }
            _ = sleep_until(first_deadline), if first_declare_deadline.is_some() => {
                break Some(CloseCode::ProtocolError);
            }
            _ = sleep_until(probe_at), if first_declare_deadline.is_none() => continue,
            _ = sleep_until(next_self_check) => {
                if let Err(code) = self_check_blocking(app, &req, &iam, generation).await {
                    break code;
                }
                next_self_check = next_check_instant(app, &iam, generation);
            }
            // Poll inbound frames before outbound calls so continuous call traffic
            // cannot starve reading replies or declarations; `acquire_writer_slot`
            // still drains any in-flight outbound frame before sending an ack/error.
            msg = ws.recv() => match msg {
                Some(Ok(Message::Ping(_))) => continue,
                Some(Ok(Message::Pong(payload))) => {
                    if outstanding_ping.is_some_and(|nonce| payload.as_ref() == nonce) {
                        outstanding_ping = None;
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if let Some(deadline) = first_declare_deadline
                        && Instant::now() >= deadline
                    {
                        break Some(CloseCode::ProtocolError);
                    }
                    let mut ctx = RpcContext {
                        app,
                        ws,
                        iam: &iam,
                        generation,
                        outbound_rx: &mut outbound_rx,
                        slot: &slot,
                        evict_rx: &mut evict_rx,
                        id_tracker: &mut id_tracker,
                        last_revision: &mut last_revision,
                        first_declare_deadline: &mut first_declare_deadline,
                    };
                    if let Err(code) = handle_text_frame(&mut ctx, &text).await {
                        break code;
                    }
                }
                Some(Ok(Message::Binary(_))) => break Some(CloseCode::ProtocolError),
                _ => break None,
            },
            Some(OutboundFrame { text, _permit }) = outbound_rx.recv() => {
                if let Err(code) = send_text_or_interrupt(app, ws, text, &mut evict_rx).await {
                    break code;
                }
                drop(_permit);
            }
            // Live broadcasts stay strictly below timers, outbound writer frames, and
            // incoming service traffic so busy live feeds can never starve declarations
            // or invokes; coalesce any queued wakes into at most one self-check.
            ev = wake_rx.recv() => {
                let mut needs_check =
                    matches!(ev, Ok(None) | Err(broadcast::error::RecvError::Lagged(_)));
                for _ in 0..512 {
                    match wake_rx.try_recv() {
                        Ok(None) | Err(broadcast::error::TryRecvError::Lagged(_)) => {
                            needs_check = true;
                        }
                        Ok(Some(_)) => {}
                        Err(
                            broadcast::error::TryRecvError::Empty
                            | broadcast::error::TryRecvError::Closed,
                        ) => break,
                    }
                }
                if needs_check {
                    if let Err(code) = self_check_blocking(app, &req, &iam, generation).await {
                        break code;
                    }
                    next_self_check = next_check_instant(app, &iam, generation);
                }
            }
        }
    };

    // Remove the generation before waiting on the WebSocket close handshake so
    // the service's declaration disappears immediately.
    drop(outbound_rx);
    drop(gen_guard);
    send_close(ws, close_code).await;
}
