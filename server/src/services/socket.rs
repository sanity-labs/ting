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

fn offers_subprotocol(headers: &HeaderMap, wanted: &str) -> bool {
    headers.get_all("sec-websocket-protocol").iter().any(|v| {
        v.to_str()
            .ok()
            .is_some_and(|s| s.split(',').any(|p| p.trim() == wanted))
    })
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
    let (admitted, mut guard) = if headers.contains_key("authorization") {
        let req = api::parse(
            &app,
            Method::GET,
            uri.clone(),
            headers.clone(),
            BTreeMap::new(),
            &[],
        )?;
        let (token_id, iam) = authenticate_service(&app, &req)?;
        let guard = app
            .live_connections
            .acquire(token_id.clone(), live::Client::Actor(iam.clone()))?;
        (Some((req, token_id, iam)), guard)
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
        }))
}

enum LoginOutcome {
    Admitted(Box<api::Call>, String, String),
    Shutdown,
}

async fn recv_login(
    app: &App,
    ws: &mut WebSocket,
    guard: &mut live::Guard,
    mut headers: HeaderMap,
    uri: Uri,
) -> Result<LoginOutcome> {
    let deadline = Instant::now() + app.services.config.login_timeout;
    let text = loop {
        tokio::select! {
            biased;
            _ = app.shutdown.wait() => return Ok(LoginOutcome::Shutdown),
            msg = ws.recv() => match msg {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => break text,
                _ => return Err(auth::denied()),
            },
            _ = sleep_until(deadline) => return Err(auth::denied()),
        }
    };
    let login = LoginFrame::parse_frame(&text).map_err(|_| auth::denied())?;
    live::apply_login_headers(
        &mut headers,
        &login.token,
        login.identity.as_deref(),
        &login.proof,
    )?;
    let req = api::parse(app, Method::GET, uri, headers, BTreeMap::new(), &[])?;
    let (token_id, iam) = authenticate_service(app, &req)?;
    guard.authenticate(token_id.clone(), live::Client::Actor(iam.clone()))?;
    Ok(LoginOutcome::Admitted(Box::new(req), token_id, iam))
}

async fn send_close(ws: &mut WebSocket, code: Option<CloseCode>) {
    let frame = code.map(|c| CloseFrame {
        code: c.code(),
        reason: c.reason().into(),
    });
    let _ = timeout(Duration::from_secs(1), ws.send(Message::Close(frame))).await;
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
    let send_timeout = app.services.config.send_timeout;
    tokio::select! {
        biased;
        r = send_text_timed(ws, text, send_timeout) => r.map_err(|()| None),
        _ = app.shutdown.wait() => Err(Some(CloseCode::GoingAway)),
        _ = evict_rx.changed() => Err(*evict_rx.borrow()),
    }
}

/// Acquires the single writer slot for the socket task, draining any earlier
/// already-handed-off outbound frame first so strict FIFO ordering holds.
async fn acquire_writer_slot(
    app: &App,
    ws: &mut WebSocket,
    outbound_rx: &mut mpsc::Receiver<OutboundFrame>,
    slot: &Arc<Semaphore>,
    evict_rx: &mut watch::Receiver<Option<CloseCode>>,
) -> std::result::Result<OwnedSemaphorePermit, Option<CloseCode>> {
    loop {
        if let Some(code) = *evict_rx.borrow() {
            return Err(Some(code));
        }
        if app.shutdown.requested() {
            return Err(Some(CloseCode::GoingAway));
        }
        tokio::select! {
            biased;
            _ = app.shutdown.wait() => return Err(Some(CloseCode::GoingAway)),
            _ = evict_rx.changed() => {
                if let Some(code) = *evict_rx.borrow() {
                    return Err(Some(code));
                }
            }
            Some(OutboundFrame { text, _permit }) = outbound_rx.recv() => {
                send_text_or_interrupt(app, ws, text, evict_rx).await?;
                drop(_permit);
            }
            p = slot.clone().acquire_owned() => {
                return p.map_err(|_| None);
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
    let permit = app
        .dispatch
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| None)?;
    let app_c = app.clone();
    let req_c = req.clone();
    let iam_c = iam.to_owned();
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let db = app_c.db().map_err(|_| None)?;
        let expires = app_c.services.generation_expiry(&iam_c, generation);
        check_service_auth(&db, &req_c, &iam_c, expires).map_err(Some)
    })
    .await
    .map_err(|_| None)?
}

fn next_check_instant(app: &App, iam: &str, generation: u64) -> Instant {
    let interval = app.services.config.self_check_interval;
    let base = Instant::now() + interval;
    if let Some(exp) = app.services.generation_expiry(iam, generation) {
        let delta_ms = exp.saturating_sub(now()).max(0) as u64;
        base.min(Instant::now() + Duration::from_millis(delta_ms))
    } else {
        base
    }
}

fn parse_strict_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
        .filter(|&id| id <= MAX_SAFE_INTEGER)
}

/// Fallback inspection of a syntactically valid JSON frame that failed duplicate-key
/// or unsafe-number validation. Returns `None` if the frame looks like a JSON-RPC
/// response (which must never trigger an error reply), or `Some(opt_id)` for a request.
fn fallback_request_id(raw: &str, duplicate_key: Option<&str>) -> Option<Option<u64>> {
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
        return Some(None);
    };
    if !obj.contains_key("method") && (obj.contains_key("result") || obj.contains_key("error")) {
        return None;
    }
    if duplicate_key == Some("id") {
        return Some(None);
    }
    Some(parse_strict_u64(obj.get("id")))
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
            if let Some(id) = fallback_request_id(text, Some(&key)) {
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
            return Ok(());
        }
        Err(JsonParseError::UnsafeNumber { token, .. }) => {
            if let Some(id) = fallback_request_id(text, None) {
                if let Some(n) = id {
                    let _ = ctx.id_tracker.observe(n);
                }
                ctx.send_rpc_error(
                    id,
                    RPC_INVALID_REQUEST,
                    format!("JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"),
                )
                .await?;
            }
            return Ok(());
        }
    };

    let Some(obj) = val.as_object() else {
        ctx.send_rpc_error(None, RPC_INVALID_REQUEST, "Invalid Request")
            .await?;
        return Ok(());
    };

    // JSON-RPC response from service -> ting: unknown/late replies are dropped.
    if !obj.contains_key("method") && (obj.contains_key("result") || obj.contains_key("error")) {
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
        return Err(*ctx.evict_rx.borrow());
    }
    send_text_or_interrupt(ctx.app, ctx.ws, ack, ctx.evict_rx).await?;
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
        Ok(false) => Err(*ctx.evict_rx.borrow()),
        Err(_) => Err(None),
    }
}

async fn run(
    app: &App,
    ws: &mut WebSocket,
    admitted: Option<(api::Call, String, String)>,
    guard: &mut live::Guard,
    headers: HeaderMap,
    uri: Uri,
) {
    let (req, token_id, iam) = match admitted {
        Some(v) => v,
        None => match recv_login(app, ws, guard, headers, uri).await {
            Ok(LoginOutcome::Admitted(req, token_id, iam)) => (*req, token_id, iam),
            Ok(LoginOutcome::Shutdown) => {
                send_close(ws, Some(CloseCode::GoingAway)).await;
                return;
            }
            Err(e) => {
                let body = json!({"error": e.1, "message": e.2}).to_string();
                let _ = send_text_timed(ws, body, Duration::from_secs(1)).await;
                send_close(ws, None).await;
                return;
            }
        },
    };

    let Some(_shutdown_guard) = app.shutdown.guard() else {
        send_close(ws, Some(CloseCode::GoingAway)).await;
        return;
    };

    let req = Arc::new(req);
    let Ok(Registration {
        guard: gen_guard,
        mut outbound_rx,
        slot,
        mut evict_rx,
    }) = app.services.register(iam.clone(), token_id, req.clone())
    else {
        send_close(ws, None).await;
        return;
    };
    let generation = gen_guard.generation();
    let mut wake_rx = app.live.0.subscribe();
    let mut id_tracker = RpcIdTracker::new();
    let mut last_revision: Option<String> = None;
    let mut first_declare_deadline =
        Some(Instant::now() + app.services.config.first_declare_timeout);
    let mut next_self_check = next_check_instant(app, &iam, generation);

    let close_code: Option<CloseCode> = loop {
        if let Some(code) = *evict_rx.borrow() {
            break Some(code);
        }
        let first_deadline =
            first_declare_deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400));

        tokio::select! {
            biased;
            _ = app.shutdown.wait() => break Some(CloseCode::GoingAway),
            _ = evict_rx.changed() => {
                if let Some(code) = *evict_rx.borrow() {
                    break Some(code);
                }
            }
            Some(OutboundFrame { text, _permit }) = outbound_rx.recv() => {
                if let Err(code) = send_text_or_interrupt(app, ws, text, &mut evict_rx).await {
                    break code;
                }
                drop(_permit);
            }
            msg = ws.recv() => match msg {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Text(text))) => {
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
            _ = sleep_until(first_deadline), if first_declare_deadline.is_some() => {
                break Some(CloseCode::ProtocolError);
            }
            ev = wake_rx.recv() => {
                if matches!(ev, Ok(None) | Err(broadcast::error::RecvError::Lagged(_))) {
                    if let Err(code) = self_check_blocking(app, &req, &iam, generation).await {
                        break code;
                    }
                    next_self_check = next_check_instant(app, &iam, generation);
                }
            }
            _ = sleep_until(next_self_check) => {
                if let Err(code) = self_check_blocking(app, &req, &iam, generation).await {
                    break code;
                }
                next_self_check = next_check_instant(app, &iam, generation);
            }
        }
    };

    // Remove the generation before waiting on the WebSocket close handshake so
    // the service's declaration disappears immediately.
    drop(outbound_rx);
    drop(gen_guard);
    send_close(ws, close_code).await;
}
