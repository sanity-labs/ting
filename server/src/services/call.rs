//! Service call (`POST /v1/tings/{ting}/commands`) and lookup
//! (`GET /v1/tings/{ting}/services/{iam}/calls/{key}`).
//!
//! Strictly follows the 4-step protocol from `ting-services-v5.md` §5:
//! 1. **Resolve** inside admitted dispatch (`App.registry` -> `services::Registry.state`):
//!    general-token gate, slug resolution, strict raw-JSON parsing without collapsing
//!    duplicate keys, caller/ting/service membership & join epochs, generation pin, and
//!    (for invoke only) declaration revision pin, argument validation, and frame size check.
//! 2. **Reserve** a pending tier slot (caller 8, service 64, each distinct token 256,
//!    global 1024) via an RAII `PendingGuard` so saturated callers fail immediately with
//!    `429 busy` and waiting + pending calls stay bounded, then wait up to one shared
//!    `writer_wait_timeout` deadline for both the pinned generation's single ready writer
//!    slot and an `App.dispatch` permit (honouring shutdown, socket closure, and caller
//!    cancellation, and releasing both reservations on every failure exit).
//! 3. **Check and hand over in one step** inside the already-admitted blocking worker
//!    under `App.registry` -> `services::Registry.state` (zero `.await` while locked, and
//!    never timed out once spawned): re-run `auth::user` and `sessions::resolve` on both
//!    original admitted `api::Call`s (preserving `Arc<identity::Proof>`), re-verify both
//!    join epochs, live ting, generation pin, and (invoke only) revision pin, allocate
//!    monotone JSON-RPC ID, encode frame (`<= 128 KiB`), synchronously hand the frame to
//!    the already-reserved writer (zero queue of unsent calls after the checks), register
//!    the pending call, and attach its `rpc_id` to `PendingGuard`.
//!    **From this moment the call is sent; nothing afterward ever returns pre-send errors.**
//! 4. **Wait asynchronously** (no locks and no `App.dispatch` permit held) up to
//!    `call_timeout` (30 s), then re-enter admitted dispatch to repeat EVERY Step 3 check
//!    before releasing either a result (`200`) or a service error (`502 service_error`).
//!    Any timeout, disconnect, shutdown, invalid reply, or failed release check returns
//!    payload-free `504 outcome_unknown`.

use super::*;
use axum::{
    Json,
    body::Bytes,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use ting_services::{
    InvokeHttpRequest, InvokeParams, InvokeParseError, LookupParams, MAX_SAFE_INTEGER, RpcRequest,
    ServiceErrorEnvelope, WireError, is_valid_key,
};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep_until},
};

fn invalid_args(msg: impl Into<String>) -> Error {
    Error(422, "invalid_args", msg.into())
}

fn declaration_changed() -> Error {
    Error(
        409,
        "declaration_changed",
        "The command changed since you listed it. Run ting commands again.".into(),
    )
}

fn too_large() -> Error {
    Error(
        413,
        "too_large",
        "Encoded invoke frame exceeds 128 KiB limit".into(),
    )
}

fn outcome_unknown() -> Error {
    Error(
        504,
        "outcome_unknown",
        "The call may have reached the service, but no valid reply could be released. Use lookup to check its state.".into(),
    )
}

fn service_error_response(err: RpcError) -> Response {
    let envelope = ServiceErrorEnvelope::from_rpc_error(err);
    (StatusCode::BAD_GATEWAY, Json(envelope)).into_response()
}

enum CallOp {
    Invoke {
        command: String,
        revision: String,
        params: InvokeParams,
    },
    Lookup {
        params: LookupParams,
    },
}

struct ResolvedCall {
    caller_req: Arc<api::Call>,
    caller_token_id: String,
    caller_iam: String,
    caller_epoch: String,
    ting_id: String,
    service_iam: String,
    service_token_id: String,
    service_epoch: String,
    generation: u64,
    writer: WriterHandle,
    op: CallOp,
}

struct Handoff {
    rpc_id: u64,
    rx: oneshot::Receiver<PendingOutcome>,
    _guard: PendingGuard,
}

/// Handles both `POST /v1/tings/{ting}/commands` (invoke) and
/// `GET /v1/tings/{ting}/services/{iam}/calls/{key}` (lookup).
pub async fn handle(app: App, req: api::Call, raw_body: Bytes) -> Result<Response> {
    let is_lookup = req.method == "GET";
    let mut response = match handle_inner(app, req, raw_body).await {
        Ok(resp) => resp,
        Err(err) => err.into_response(),
    };
    if is_lookup {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
    }
    Ok(response)
}

async fn handle_inner(app: App, req: api::Call, raw_body: Bytes) -> Result<Response> {
    let mut no_shell = None;

    // -------------------------------------------------------------------------
    // Step 1: Resolve inside admitted dispatch (no locks or permits kept after).
    // -------------------------------------------------------------------------
    let app_s1 = app.clone();
    let (slugs, resolved) = api::run_admitted(&app.dispatch, &mut no_shell, move || {
        let mut slugs = slugs::Resolver::default();
        let mut req = req;
        let res = resolve_step1(&app_s1, &mut req, &mut slugs, &raw_body);
        (slugs, res)
    })
    .await?;
    let resolved = resolved?;

    #[cfg(test)]
    app.services.wait_before_handoff_hook().await;

    // -------------------------------------------------------------------------
    // Step 2: Reserve pending tier counts before waiting so waiting + pending
    // calls stay bounded by the same RAII guard (saturated callers get `busy`
    // immediately without queuing), then wait up to one shared deadline for the
    // pinned generation's single writer slot and an `App.dispatch` permit.
    // -------------------------------------------------------------------------
    if app.shutdown.requested() {
        return Err(unavailable());
    }
    let pending_guard = app.services.reserve_pending(
        &resolved.caller_iam,
        &resolved.service_iam,
        &resolved.caller_token_id,
        &resolved.service_token_id,
        resolved.generation,
    )?;

    let wait_deadline = Instant::now() + app.services.config.writer_wait_timeout;
    let reservation = resolved
        .writer
        .reserve_wait_until(
            wait_deadline,
            &app.shutdown,
            #[cfg(test)]
            &app.services,
        )
        .await?;

    let dispatch_permit = acquire_dispatch_until(
        &app.dispatch,
        &resolved.writer,
        wait_deadline,
        &app.shutdown,
        #[cfg(test)]
        &app.services,
    )
    .await?;

    // -------------------------------------------------------------------------
    // Step 3: Atomic re-check + synchronous writer handoff inside the already-
    // admitted blocking worker. Never wrap `spawn_blocking` in a timeout so a
    // detached blocking job can never send after returning a pre-send error.
    // Lock order: App.registry first, then services::Registry.state.
    // -------------------------------------------------------------------------
    let app_s3 = app.clone();
    let resolved = Arc::new(resolved);
    let resolved_s3 = resolved.clone();
    let handoff = tokio::task::spawn_blocking(move || {
        let _dispatch_permit = dispatch_permit;
        check_and_handoff_step3(&app_s3, &resolved_s3, reservation, pending_guard)
    })
    .await
    .map_err(|_| unavailable())??;

    // -------------------------------------------------------------------------
    // From here on, the frame was handed off to the reserved writer ("sent").
    // Never return pre-send errors (404/409/429/etc.) after this point.
    // Wait asynchronously with NO locks and NO dispatch permit held.
    // -------------------------------------------------------------------------
    let Handoff { rpc_id, rx, _guard } = handoff;

    let deadline = Instant::now() + app.services.config.call_timeout;
    let outcome = if app.shutdown.requested() {
        None
    } else {
        tokio::select! {
            biased;
            _ = app.shutdown.wait() => None,
            _ = sleep_until(deadline) => None,
            r = rx => r.ok(),
        }
    };

    let Some(outcome) = outcome else {
        return Err(outcome_unknown());
    };
    if matches!(outcome, PendingOutcome::InvalidReply) {
        return Err(outcome_unknown());
    }

    #[cfg(test)]
    app.services.wait_before_release_hook(rpc_id).await;
    let _ = rpc_id;

    // -------------------------------------------------------------------------
    // Step 4: Repeat EVERY Step 3 check inside admitted dispatch before
    // releasing either a CallResult/LookupResult (200) or ServiceError (502).
    // Any failure withholds the payload and returns payload-free 504.
    // -------------------------------------------------------------------------
    let app_s4 = app.clone();
    let resolved_s4 = resolved.clone();
    let release_ok = api::run_admitted(&app.dispatch, &mut no_shell, move || {
        revalidate_release_step4(&app_s4, &resolved_s4)
    })
    .await
    .unwrap_or(false);

    if !release_ok {
        return Err(outcome_unknown());
    }

    let mut response = match outcome {
        PendingOutcome::CallResult(res) => Json(res).into_response(),
        PendingOutcome::LookupResult(res) => Json(res).into_response(),
        PendingOutcome::ServiceError(err) => service_error_response(err),
        PendingOutcome::InvalidReply => return Err(outcome_unknown()),
    };
    if response.status().is_success() {
        slugs.headers(&mut response);
    }
    Ok(response)
}

fn resolve_step1(
    app: &App,
    req: &mut api::Call,
    slugs: &mut slugs::Resolver,
    raw_body: &[u8],
) -> Result<ResolvedCall> {
    if app.shutdown.requested() {
        return Err(unavailable());
    }
    // General token required before slug resolution or any discovery.
    gate_general_token(app, req)?;
    slugs.request(app, req)?;

    let segs: Vec<&str> = req.path.split('/').collect();
    match (req.method.as_str(), segs.as_slice()) {
        ("POST", ["tings", ting_id, "commands"]) => resolve_invoke(app, req, ting_id, raw_body),
        ("GET", ["tings", ting_id, "services", service_iam, "calls", key]) => {
            resolve_lookup(app, req, ting_id, service_iam, key, raw_body)
        }
        _ => Err(missing()),
    }
}

fn resolve_caller_in_ting(
    db: &Connection,
    req: &api::Call,
    ting_id: &str,
) -> Result<(String, String, String)> {
    if req.auth.expires.is_some_and(|t| now() >= t) {
        return Err(auth::denied());
    }
    let token_id = auth::user(db, req)?;
    policy::require(req.auth.parent.is_none())?;
    let caller_iam = sessions::resolve(db, req, false)?.0;
    identity::live(db, &caller_iam)?;
    let policy = req.access(db, Some(&caller_iam))?;
    if policy.ting(ting_id).is_err() {
        return Err(missing());
    }
    match sessions::target(db, ting_id, true) {
        Ok(()) => {}
        Err(Error(404 | 409, _, _)) => return Err(missing()),
        Err(e) => return Err(e),
    }
    let Some(caller_epoch) = join_epoch(db, &caller_iam, ting_id)? else {
        return Err(missing());
    };
    Ok((token_id, caller_iam, caller_epoch))
}

fn resolve_invoke(
    app: &App,
    req: &api::Call,
    ting_id: &str,
    raw_body: &[u8],
) -> Result<ResolvedCall> {
    // Authenticate and authorize caller + live ting membership BEFORE input validation
    // so unauthenticated, restricted, legacy, or non-member callers cannot probe via 422.
    {
        let db = app.db()?;
        resolve_caller_in_ting(&db, req, ting_id)?;
    }

    if !is_valid_key(&req.key) {
        return Err(invalid("Invalid or missing Idempotency-Key"));
    }
    let invoke_req = InvokeHttpRequest::parse_for_ting(raw_body, ting_id).map_err(|e| match e {
        InvokeParseError::InvalidInput(msg) => invalid(msg),
        InvokeParseError::InvalidArgs(msg) => invalid_args(msg),
    })?;
    let service_iam = invoke_req.reference.service.clone();
    let command = invoke_req.reference.command.clone();
    let revision = invoke_req.reference.revision.clone();

    // Lock order: App.registry first, then services::Registry.state.
    let db = app.db()?;
    let (caller_token_id, caller_iam, caller_epoch) = resolve_caller_in_ting(&db, req, ting_id)?;
    let Some(service_epoch) = join_epoch(&db, &service_iam, ting_id)? else {
        return Err(missing());
    };

    let svc = app.services.state.lock().map_err(|_| unavailable())?;
    let active = svc.active.get(&service_iam).ok_or_else(missing)?;
    if check_service_auth(&db, &active.req, &service_iam, active.expires).is_err() {
        return Err(missing());
    }
    if active
        .req
        .access(&db, Some(&service_iam))
        .and_then(|p| p.ting(ting_id))
        .is_err()
    {
        return Err(missing());
    }
    let Some(decl) = active.declaration.as_ref() else {
        return Err(missing());
    };
    if decl.revision != revision {
        return Err(declaration_changed());
    }
    let Some(spec) = decl.commands.get(&command) else {
        return Err(missing());
    };
    spec.validate_args(&invoke_req.args)
        .map_err(|e| invalid_args(e.to_string()))?;

    let generation = active.generation;
    let service_token_id = active.token_id.clone();
    let writer = active.writer.clone();
    drop(svc);
    drop(db);

    let params = InvokeParams {
        ting: ting_id.to_owned(),
        caller: caller_iam.clone(),
        key: req.key.clone(),
        command: command.clone(),
        revision: revision.clone(),
        args: invoke_req.args,
    };
    // Preliminary encoded-frame size check (exact check repeats with real rpc_id in Step 3).
    if let Err(e) = (RpcRequest::Invoke {
        id: 0,
        params: params.clone(),
    })
    .to_frame()
    {
        return Err(match e {
            WireError::FrameTooLarge { .. } => too_large(),
            other => invalid_args(other.to_string()),
        });
    }

    Ok(ResolvedCall {
        caller_req: Arc::new(req.clone()),
        caller_token_id,
        caller_iam,
        caller_epoch,
        ting_id: ting_id.to_owned(),
        service_iam,
        service_token_id,
        service_epoch,
        generation,
        writer,
        op: CallOp::Invoke {
            command,
            revision,
            params,
        },
    })
}

fn resolve_lookup(
    app: &App,
    req: &api::Call,
    ting_id: &str,
    service_iam: &str,
    key: &str,
    raw_body: &[u8],
) -> Result<ResolvedCall> {
    // Lock order: App.registry first, then services::Registry.state.
    // Authenticate and authorize caller + live ting membership before input validation.
    let db = app.db()?;
    let (caller_token_id, caller_iam, caller_epoch) = resolve_caller_in_ting(&db, req, ting_id)?;
    if !raw_body.is_empty() {
        return Err(invalid("Lookup request must have an empty body"));
    }
    if !is_valid_key(key) {
        return Err(invalid("Invalid call lookup key"));
    }
    let Some(service_epoch) = join_epoch(&db, service_iam, ting_id)? else {
        return Err(missing());
    };

    let svc = app.services.state.lock().map_err(|_| unavailable())?;
    let active = svc.active.get(service_iam).ok_or_else(missing)?;
    if check_service_auth(&db, &active.req, service_iam, active.expires).is_err() {
        return Err(missing());
    }
    if active
        .req
        .access(&db, Some(service_iam))
        .and_then(|p| p.ting(ting_id))
        .is_err()
    {
        return Err(missing());
    }
    // Lookup deliberately does NOT check `active.declaration` or any revision pin.
    let generation = active.generation;
    let service_token_id = active.token_id.clone();
    let writer = active.writer.clone();
    drop(svc);
    drop(db);

    let params = LookupParams {
        ting: ting_id.to_owned(),
        caller: caller_iam.clone(),
        key: key.to_owned(),
    };

    Ok(ResolvedCall {
        caller_req: Arc::new(req.clone()),
        caller_token_id,
        caller_iam,
        caller_epoch,
        ting_id: ting_id.to_owned(),
        service_iam: service_iam.to_owned(),
        service_token_id,
        service_epoch,
        generation,
        writer,
        op: CallOp::Lookup { params },
    })
}

/// Re-validates both actors, live ting, both join epochs, generation pin, and
/// (for invoke only) revision pin under already-held `db` and `svc` locks.
fn revalidate_locked(
    db: &Connection,
    svc: &RegistryState,
    resolved: &ResolvedCall,
) -> std::result::Result<(), Error> {
    // 1. Caller token + identity + proof + access + live ting + join epoch.
    let caller_req = &resolved.caller_req;
    if caller_req.auth.expires.is_some_and(|t| now() >= t) {
        return Err(missing());
    }
    if caller_req.auth.parent.is_some() {
        return Err(missing());
    }
    let Ok(tid) = auth::user(db, caller_req) else {
        return Err(missing());
    };
    if tid != resolved.caller_token_id {
        return Err(missing());
    }
    let Ok((resolved_caller, _)) = sessions::resolve(db, caller_req, false) else {
        return Err(missing());
    };
    if resolved_caller != resolved.caller_iam {
        return Err(missing());
    }
    if identity::live(db, &resolved.caller_iam).is_err() {
        return Err(missing());
    }
    let Ok(caller_pol) = caller_req.access(db, Some(&resolved.caller_iam)) else {
        return Err(missing());
    };
    if caller_pol.ting(&resolved.ting_id).is_err() {
        return Err(missing());
    }
    if sessions::target(db, &resolved.ting_id, true).is_err() {
        return Err(missing());
    }
    if join_epoch(db, &resolved.caller_iam, &resolved.ting_id)?.as_deref()
        != Some(resolved.caller_epoch.as_str())
    {
        return Err(missing());
    }

    // 2. Service join epoch.
    if join_epoch(db, &resolved.service_iam, &resolved.ting_id)?.as_deref()
        != Some(resolved.service_epoch.as_str())
    {
        return Err(missing());
    }

    // 3. Service generation pin + service token + identity + keys + proof + access.
    let Some(active) = svc.active.get(&resolved.service_iam) else {
        return Err(missing());
    };
    if active.generation != resolved.generation {
        return Err(missing());
    }
    if active.token_id != resolved.service_token_id {
        return Err(missing());
    }
    if check_service_auth(db, &active.req, &resolved.service_iam, active.expires).is_err() {
        return Err(missing());
    }
    if active
        .req
        .access(db, Some(&resolved.service_iam))
        .and_then(|p| p.ting(&resolved.ting_id))
        .is_err()
    {
        return Err(missing());
    }

    // 4. Invoke only: pin declaration revision and command existence.
    //    Lookup deliberately skips declaration/revision checks.
    if let CallOp::Invoke {
        command, revision, ..
    } = &resolved.op
    {
        let Some(decl) = active.declaration.as_ref() else {
            return Err(missing());
        };
        if decl.revision != *revision {
            return Err(declaration_changed());
        }
        if !decl.commands.contains_key(command) {
            return Err(missing());
        }
    }

    Ok(())
}

/// Acquires an `App.dispatch` permit for Step 3 bounded by the same wait deadline,
/// shutdown, and pinned writer closure so an idle writer reservation is never held
/// indefinitely when dispatch is saturated.
async fn acquire_dispatch_until(
    dispatch: &Arc<Semaphore>,
    writer: &WriterHandle,
    deadline: Instant,
    shutdown: &shutdown::Shutdown,
    #[cfg(test)] registry: &Registry,
) -> Result<OwnedSemaphorePermit> {
    if shutdown.requested() {
        return Err(unavailable());
    }
    if writer.is_closed() {
        return Err(missing());
    }
    if let Ok(permit) = dispatch.clone().try_acquire_owned() {
        if shutdown.requested() {
            return Err(unavailable());
        }
        if writer.is_closed() {
            return Err(missing());
        }
        return Ok(permit);
    }
    if Instant::now() >= deadline {
        return Err(busy_error());
    }
    #[cfg(test)]
    let acquire = TrackWait::new(
        dispatch.clone().acquire_owned(),
        registry.take_dispatch_wait_signal(),
    );
    #[cfg(not(test))]
    let acquire = dispatch.clone().acquire_owned();
    tokio::select! {
        biased;
        _ = shutdown.wait() => Err(unavailable()),
        _ = writer.closed() => Err(missing()),
        _ = sleep_until(deadline) => Err(busy_error()),
        permit = acquire => {
            let permit = permit.map_err(|_| unavailable())?;
            if shutdown.requested() {
                return Err(unavailable());
            }
            if writer.is_closed() {
                return Err(missing());
            }
            Ok(permit)
        }
    }
}

/// Step 3 atomically under `App.registry` -> `services::Registry.state`:
/// re-validate both actors, encode frame with exact monotone JSON-RPC ID,
/// hand off synchronously to the already-reserved ready writer, and register
/// the pending entry. `pending_guard` is a parameter so local `svc` always
/// drops before `pending_guard` on any early error return (no lock re-entry).
fn check_and_handoff_step3(
    app: &App,
    resolved: &ResolvedCall,
    reservation: WriterReservation,
    mut pending_guard: PendingGuard,
) -> Result<Handoff> {
    if app.shutdown.requested() {
        return Err(unavailable());
    }

    // Lock order: App.registry first, then services::Registry.state.
    let db = app.db()?;
    let mut svc = app.services.state.lock().map_err(|_| unavailable())?;

    revalidate_locked(&db, &svc, resolved)?;

    let active = svc.active.get(&resolved.service_iam).ok_or_else(missing)?;

    // Compute strictly monotone per-generation ting->service JSON-RPC ID and encode
    // before mutating any state so a 413 frame-size failure leaves state untouched.
    let rpc_id = active
        .next_rpc_id
        .checked_add(1)
        .filter(|&id| id <= MAX_SAFE_INTEGER)
        .ok_or_else(unavailable)?;
    let (frame, pending_kind) = match &resolved.op {
        CallOp::Invoke {
            command, params, ..
        } => {
            let encoded = (RpcRequest::Invoke {
                id: rpc_id,
                params: params.clone(),
            })
            .to_frame()
            .map_err(|e| match e {
                WireError::FrameTooLarge { .. } => too_large(),
                other => invalid_args(other.to_string()),
            })?;
            (
                encoded,
                PendingKind::Invoke {
                    command: command.clone(),
                },
            )
        }
        CallOp::Lookup { params } => {
            let encoded = (RpcRequest::Lookup {
                id: rpc_id,
                params: params.clone(),
            })
            .to_frame()
            .map_err(|e| match e {
                WireError::FrameTooLarge { .. } => too_large(),
                other => invalid(other.to_string()),
            })?;
            (encoded, PendingKind::Lookup)
        }
    };

    // Synchronous non-blocking handoff while still holding `svc` so no incoming reply
    // can overtake `active.pending.insert`. If `handoff` fails, nothing was sent.
    let (tx, rx) = oneshot::channel();
    if reservation.handoff(frame).is_err() {
        return Err(missing());
    }
    #[cfg(test)]
    app.services.record_handoff_for_test();

    let active = svc
        .active
        .get_mut(&resolved.service_iam)
        .expect("active generation remained locked");
    active.next_rpc_id = rpc_id;
    active.pending.insert(
        rpc_id,
        PendingCall {
            kind: pending_kind,
            tx,
        },
    );
    pending_guard.attach_rpc_id(rpc_id);

    Ok(Handoff {
        rpc_id,
        rx,
        _guard: pending_guard,
    })
}

/// Step 4 release revalidation under `App.registry` -> `services::Registry.state`.
/// Returns `true` iff every Step 3 condition still holds; otherwise caller withholds
/// any payload and returns payload-free `504 outcome_unknown`.
fn revalidate_release_step4(app: &App, resolved: &ResolvedCall) -> bool {
    if app.shutdown.requested() {
        return false;
    }
    let Ok(db) = app.db() else {
        return false;
    };
    let Ok(svc) = app.services.state.lock() else {
        return false;
    };
    revalidate_locked(&db, &svc, resolved).is_ok()
}
