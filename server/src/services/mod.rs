//! Service sockets (`GET /v1/service`), command discovery, and invoke/lookup calls.
//!
//! Lock order across the server: `App.registry` first, then `services::Registry.state`.
//! Never acquire `App.registry` while holding `services::Registry.state`, and never
//! hold either lock or an `App.dispatch` permit across an `.await` or I/O.

pub mod call;
pub mod discovery;
pub mod socket;
#[cfg(test)]
mod tests;

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
#[cfg(test)]
use std::collections::VecDeque;
use std::collections::{BTreeMap, HashMap};
use ting_services::{
    CALL_TIMEOUT_SECS, CallResult, CloseCode, CommandSpec, FIRST_DECLARE_TIMEOUT_SECS,
    LOGIN_TIMEOUT_SECS, LookupResult, MAX_LIST_BYTES, MAX_LIST_COMMANDS, MAX_LIST_MEMBERS_SCANNED,
    PENDING_GLOBAL, PENDING_PER_CALLER, PENDING_PER_SERVICE, PENDING_PER_TOKEN, RpcError,
    SEND_TIMEOUT_SECS,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

const DEFAULT_SELF_CHECK_SECS: u64 = 15;
const DEFAULT_WRITER_WAIT_MS: u64 = 1_000;

/// Pending call/lookup tier limits across the daemon.
#[derive(Clone, Copy)]
pub struct PendingLimits {
    pub per_caller: usize,
    pub per_service: usize,
    pub per_token: usize,
    pub global: usize,
}

impl Default for PendingLimits {
    fn default() -> Self {
        Self {
            per_caller: PENDING_PER_CALLER,
            per_service: PENDING_PER_SERVICE,
            per_token: PENDING_PER_TOKEN,
            global: PENDING_GLOBAL,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ServiceConfig {
    pub login_timeout: Duration,
    pub first_declare_timeout: Duration,
    pub send_timeout: Duration,
    pub writer_wait_timeout: Duration,
    pub call_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub self_check_interval: Duration,
    pub max_list_commands: usize,
    pub max_list_bytes: usize,
    pub max_list_members: usize,
    pub pending_limits: PendingLimits,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            login_timeout: Duration::from_secs(LOGIN_TIMEOUT_SECS),
            first_declare_timeout: Duration::from_secs(FIRST_DECLARE_TIMEOUT_SECS),
            send_timeout: Duration::from_secs(SEND_TIMEOUT_SECS),
            writer_wait_timeout: Duration::from_millis(DEFAULT_WRITER_WAIT_MS),
            call_timeout: Duration::from_secs(CALL_TIMEOUT_SECS),
            heartbeat_interval: Duration::from_secs(10),
            self_check_interval: Duration::from_secs(DEFAULT_SELF_CHECK_SECS),
            max_list_commands: MAX_LIST_COMMANDS,
            max_list_bytes: MAX_LIST_BYTES,
            max_list_members: MAX_LIST_MEMBERS_SCANNED,
            pending_limits: PendingLimits::default(),
        }
    }
}

/// Active declaration owned by one service socket generation.
#[derive(Clone, Debug)]
pub struct Declaration {
    pub revision: String,
    pub commands: BTreeMap<String, CommandSpec>,
}

/// One outbound text frame holding the generation's single writer permit until
/// the WebSocket send completes.
pub(crate) struct OutboundFrame {
    pub text: String,
    pub _permit: OwnedSemaphorePermit,
}

/// Single ordered writer handle for a generation (1 frame in flight, no invoke queue).
#[derive(Clone)]
pub(crate) struct WriterHandle {
    slot: Arc<Semaphore>,
    tx: mpsc::Sender<OutboundFrame>,
}

pub(crate) fn busy_error() -> Error {
    Error(
        429,
        "busy",
        "Service or caller is busy. This attempt was not sent. Check any earlier attempt with lookup.".into(),
    )
}

pub(crate) struct WriterReservation {
    tx: mpsc::Sender<OutboundFrame>,
    permit: OwnedSemaphorePermit,
}

impl WriterHandle {
    #[cfg(test)]
    pub(crate) fn try_reserve(&self) -> Result<WriterReservation> {
        if self.tx.is_closed() {
            return Err(missing());
        }
        let permit = self
            .slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy_error())?;
        if self.tx.is_closed() {
            return Err(missing());
        }
        Ok(WriterReservation {
            tx: self.tx.clone(),
            permit,
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub(crate) async fn closed(&self) {
        self.tx.closed().await;
    }

    /// Waits until `deadline` for the single writer slot to become ready without
    /// holding any locks or dispatch permits. Honours server shutdown, socket
    /// closure, and caller cancellation (dropping this future cancels the wait
    /// and releases any acquired permit).
    pub(crate) async fn reserve_wait_until(
        &self,
        deadline: tokio::time::Instant,
        shutdown: &shutdown::Shutdown,
        #[cfg(test)] registry: &Registry,
    ) -> Result<WriterReservation> {
        if shutdown.requested() {
            return Err(unavailable());
        }
        if self.tx.is_closed() {
            return Err(missing());
        }
        if let Ok(permit) = self.slot.clone().try_acquire_owned() {
            if shutdown.requested() {
                return Err(unavailable());
            }
            if self.tx.is_closed() {
                return Err(missing());
            }
            return Ok(WriterReservation {
                tx: self.tx.clone(),
                permit,
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(busy_error());
        }
        #[cfg(test)]
        let acquire = TrackWait::new(
            self.slot.clone().acquire_owned(),
            registry.take_writer_wait_signal(),
        );
        #[cfg(not(test))]
        let acquire = self.slot.clone().acquire_owned();
        tokio::select! {
            biased;
            _ = shutdown.wait() => Err(unavailable()),
            _ = self.tx.closed() => Err(missing()),
            _ = tokio::time::sleep_until(deadline) => Err(busy_error()),
            permit = acquire => {
                let permit = permit.map_err(|_| missing())?;
                if shutdown.requested() {
                    return Err(unavailable());
                }
                if self.tx.is_closed() {
                    return Err(missing());
                }
                Ok(WriterReservation {
                    tx: self.tx.clone(),
                    permit,
                })
            }
        }
    }
}

impl WriterReservation {
    /// Synchronously hands off an already-encoded frame to the writer without waiting.
    pub(crate) fn handoff(self, text: String) -> std::result::Result<(), String> {
        self.tx
            .try_send(OutboundFrame {
                text,
                _permit: self.permit,
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(f) | mpsc::error::TrySendError::Closed(f) => f.text,
            })
    }
}

/// Distinguishes pending `invoke` calls (which require `CallResult` matching `command`)
/// from pending `lookup` calls (which require `LookupResult`).
pub(crate) enum PendingKind {
    Invoke { command: String },
    Lookup,
}

/// Outcome delivered from the service WebSocket reader to a waiting HTTP caller.
pub(crate) enum PendingOutcome {
    CallResult(CallResult),
    LookupResult(LookupResult),
    ServiceError(RpcError),
    InvalidReply,
}

/// One in-flight ting->service request registered on a specific generation.
pub(crate) struct PendingCall {
    pub kind: PendingKind,
    pub tx: oneshot::Sender<PendingOutcome>,
}

/// Process-wide pending call/lookup tier counts across all generations.
/// Protected by `services::Registry.state`.
#[derive(Default)]
pub(crate) struct PendingCounts {
    by_caller: HashMap<String, usize>,
    by_service: HashMap<String, usize>,
    by_token: HashMap<String, usize>,
    total: usize,
}

impl PendingCounts {
    pub(crate) fn can_admit(
        &self,
        limits: &PendingLimits,
        caller_iam: &str,
        service_iam: &str,
        caller_token_id: &str,
        service_token_id: &str,
    ) -> bool {
        if self.total >= limits.global {
            return false;
        }
        if self.by_caller.get(caller_iam).copied().unwrap_or(0) >= limits.per_caller {
            return false;
        }
        if self.by_service.get(service_iam).copied().unwrap_or(0) >= limits.per_service {
            return false;
        }
        if self.by_token.get(caller_token_id).copied().unwrap_or(0) >= limits.per_token {
            return false;
        }
        if service_token_id != caller_token_id
            && self.by_token.get(service_token_id).copied().unwrap_or(0) >= limits.per_token
        {
            return false;
        }
        true
    }

    pub(crate) fn increment(
        &mut self,
        caller_iam: &str,
        service_iam: &str,
        caller_token_id: &str,
        service_token_id: &str,
    ) {
        *self.by_caller.entry(caller_iam.to_owned()).or_default() += 1;
        *self.by_service.entry(service_iam.to_owned()).or_default() += 1;
        *self.by_token.entry(caller_token_id.to_owned()).or_default() += 1;
        if service_token_id != caller_token_id {
            *self
                .by_token
                .entry(service_token_id.to_owned())
                .or_default() += 1;
        }
        self.total += 1;
    }

    fn decrement(
        &mut self,
        caller_iam: &str,
        service_iam: &str,
        caller_token_id: &str,
        service_token_id: &str,
    ) {
        dec_count(&mut self.by_caller, caller_iam);
        dec_count(&mut self.by_service, service_iam);
        dec_count(&mut self.by_token, caller_token_id);
        if service_token_id != caller_token_id {
            dec_count(&mut self.by_token, service_token_id);
        }
        self.total = self.total.saturating_sub(1);
    }
}

fn dec_count(map: &mut HashMap<String, usize>, key: &str) {
    if let Some(n) = map.get_mut(key) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            map.remove(key);
        }
    }
}

/// RAII guard for one waiting or pending call/lookup. Removes the pending map entry
/// (once an `rpc_id` has been attached at Step 3 handoff) and releases every tier count
/// on drop, covering wait timeout, Step 3 rejection, normal completion, call timeout,
/// disconnect, shutdown, invalid reply, and client abort.
pub(crate) struct PendingGuard {
    registry: Registry,
    service_iam: String,
    generation: u64,
    rpc_id: Option<u64>,
    caller_iam: String,
    caller_token_id: String,
    service_token_id: String,
}

impl PendingGuard {
    pub(crate) fn attach_rpc_id(&mut self, rpc_id: u64) {
        self.rpc_id = Some(rpc_id);
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.registry.state.lock() {
            if let Some(rpc_id) = self.rpc_id
                && let Some(active) = s.active.get_mut(&self.service_iam)
                && active.generation == self.generation
            {
                active.pending.remove(&rpc_id);
            }
            s.pending_counts.decrement(
                &self.caller_iam,
                &self.service_iam,
                &self.caller_token_id,
                &self.service_token_id,
            );
        }
    }
}

pub(crate) struct ActiveGeneration {
    pub generation: u64,
    #[allow(dead_code)]
    pub admission_seq: u64,
    pub token_id: String,
    pub req: Arc<api::Call>,
    pub expires: Option<i64>,
    pub declaration: Option<Arc<Declaration>>,
    pub writer: WriterHandle,
    pub next_rpc_id: u64,
    pub pending: HashMap<u64, PendingCall>,
    evict: watch::Sender<Option<CloseCode>>,
}

#[derive(Default)]
pub(crate) struct RegistryState {
    next_gen: u64,
    next_admission: u64,
    highest_registered: BTreeMap<String, u64>,
    in_flight_admissions: BTreeMap<String, usize>,
    pub pending_counts: PendingCounts,
    pub active: BTreeMap<String, ActiveGeneration>,
}

fn maybe_prune_history(s: &mut RegistryState, iam: &str) {
    if !s.active.contains_key(iam) && !s.in_flight_admissions.contains_key(iam) {
        s.highest_registered.remove(iam);
    }
}

/// RAII token tracking one authenticated service socket between admission and
/// registry insertion so `highest_registered` is retained while any delayed
/// admission for that IAM is still in flight, and pruned once idle.
pub(crate) struct AdmissionGuard {
    registry: Registry,
    iam: String,
    seq: u64,
    settled: bool,
}

impl AdmissionGuard {
    pub(crate) fn iam(&self) -> &str {
        &self.iam
    }

    #[cfg(test)]
    pub(crate) fn seq(&self) -> u64 {
        self.seq
    }

    fn settle_locked(&mut self, s: &mut RegistryState) {
        if self.settled {
            return;
        }
        self.settled = true;
        if let Some(count) = s.in_flight_admissions.get_mut(&self.iam) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                s.in_flight_admissions.remove(&self.iam);
            }
        }
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if !self.settled {
            self.settled = true;
            if let Ok(mut s) = self.registry.state.lock() {
                if let Some(count) = s.in_flight_admissions.get_mut(&self.iam) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        s.in_flight_admissions.remove(&self.iam);
                    }
                }
                maybe_prune_history(&mut s, &self.iam);
            }
        }
    }
}

#[cfg(test)]
pub(crate) struct WaitSignals {
    pub waiting: oneshot::Sender<()>,
    pub left: oneshot::Sender<()>,
}

#[cfg(test)]
struct LeftLineSignal(Option<oneshot::Sender<()>>);

#[cfg(test)]
impl Drop for LeftLineSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

/// Test-only future wrapper that signals `waiting` strictly after `inner` has
/// been polled to `Poll::Pending` (registered in a semaphore queue) and signals
/// `left` strictly after `inner` has been dropped (removed from the queue).
#[cfg(test)]
pub(crate) struct TrackWait<F> {
    // Dropped first so the wrapped acquisition leaves its queue before `_left` fires.
    inner: std::pin::Pin<Box<F>>,
    on_waiting: Option<oneshot::Sender<()>>,
    _left: LeftLineSignal,
}

#[cfg(test)]
impl<F> TrackWait<F> {
    pub(crate) fn new(fut: F, signals: Option<WaitSignals>) -> Self {
        let (on_waiting, left) = match signals {
            Some(s) => (Some(s.waiting), Some(s.left)),
            None => (None, None),
        };
        Self {
            inner: Box::pin(fut),
            on_waiting,
            _left: LeftLineSignal(left),
        }
    }
}

#[cfg(test)]
impl<F: std::future::Future> std::future::Future for TrackWait<F> {
    type Output = F::Output;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let poll = self.inner.as_mut().poll(cx);
        if poll.is_pending()
            && let Some(tx) = self.on_waiting.take()
        {
            let _ = tx.send(());
        }
        poll
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestHooks {
    pub before_register: Option<(
        tokio::sync::oneshot::Sender<u64>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub before_publish_declare: Option<(
        tokio::sync::oneshot::Sender<u64>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub before_handoff: VecDeque<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub before_release: Option<(
        tokio::sync::oneshot::Sender<u64>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    pub writer_wait_signals: VecDeque<WaitSignals>,
    pub socket_writer_wait_signals: VecDeque<WaitSignals>,
    pub dispatch_wait_signals: VecDeque<WaitSignals>,
}

/// Process-local registry of connected service socket generations.
#[derive(Clone)]
pub struct Registry {
    pub(crate) state: Arc<Mutex<RegistryState>>,
    pub(crate) cursor_key: [u8; 32],
    pub(crate) config: ServiceConfig,
    #[cfg(test)]
    pub(crate) hooks: Arc<Mutex<TestHooks>>,
    #[cfg(test)]
    pub(crate) handoff_count: Arc<std::sync::atomic::AtomicU64>,
    #[cfg(test)]
    pub(crate) count_calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::with_config(ServiceConfig::default())
    }
}

impl Registry {
    pub fn with_config(config: ServiceConfig) -> Self {
        Self {
            state: Default::default(),
            cursor_key: OsRng.r#gen(),
            config,
            #[cfg(test)]
            hooks: Default::default(),
            #[cfg(test)]
            handoff_count: Default::default(),
            #[cfg(test)]
            count_calls: Default::default(),
        }
    }

    pub(crate) fn begin_admission(&self, iam: &str) -> Result<AdmissionGuard> {
        let mut s = self.state.lock().map_err(|_| unavailable())?;
        s.next_admission += 1;
        let seq = s.next_admission;
        *s.in_flight_admissions.entry(iam.to_owned()).or_insert(0) += 1;
        Ok(AdmissionGuard {
            registry: self.clone(),
            iam: iam.to_owned(),
            seq,
            settled: false,
        })
    }

    /// Revalidates `req` under an already-held `App.registry` lock (`db`), then
    /// acquires `services::Registry.state` to enforce admission ordering and
    /// atomically insert the new generation and signal eviction on any displaced
    /// generation while still holding the service-state lock.
    pub(crate) fn register_revalidated_locked(
        &self,
        db: &Connection,
        token_id: String,
        req: Arc<api::Call>,
        admission: &mut AdmissionGuard,
    ) -> std::result::Result<Registration, CloseCode> {
        check_service_auth(db, &req, admission.iam(), req.auth.expires)?;
        self.insert_ordered(token_id, req, admission)
    }

    fn insert_ordered(
        &self,
        token_id: String,
        req: Arc<api::Call>,
        admission: &mut AdmissionGuard,
    ) -> std::result::Result<Registration, CloseCode> {
        let slot = Arc::new(Semaphore::new(1));
        let (tx, rx) = mpsc::channel(1);
        let (evict_tx, evict_rx) = watch::channel(None);
        let writer = WriterHandle {
            slot: slot.clone(),
            tx,
        };
        let expires = req.auth.expires;
        let iam = admission.iam.clone();
        let admission_seq = admission.seq;
        let generation = {
            let mut s = self.state.lock().map_err(|_| CloseCode::GoingAway)?;
            admission.settle_locked(&mut s);
            if s.highest_registered.get(&iam).copied().unwrap_or(0) >= admission_seq {
                maybe_prune_history(&mut s, &iam);
                return Err(CloseCode::Replaced);
            }
            s.highest_registered.insert(iam.clone(), admission_seq);
            s.next_gen += 1;
            let generation = s.next_gen;
            let previous = s.active.insert(
                iam.clone(),
                ActiveGeneration {
                    generation,
                    admission_seq,
                    token_id,
                    req,
                    expires,
                    declaration: None,
                    writer,
                    next_rpc_id: 0,
                    pending: HashMap::new(),
                    evict: evict_tx,
                },
            );
            // Publish displacement under the service-state lock so no observer of the
            // updated map entry can ever see `is_current == false` / `set_declaration == false`
            // before `evict` holds `Some(CloseCode::Replaced)`.
            if let Some(old) = previous {
                let _ = old.evict.send_replace(Some(CloseCode::Replaced));
            }
            generation
        };
        Ok(Registration {
            guard: GenerationGuard {
                registry: self.clone(),
                iam,
                generation,
            },
            outbound_rx: rx,
            slot,
            evict_rx,
        })
    }

    #[cfg(test)]
    pub(crate) fn register_for_test(
        &self,
        iam: String,
        token_id: String,
        req: Arc<api::Call>,
    ) -> std::result::Result<Registration, CloseCode> {
        let mut admission = self
            .begin_admission(&iam)
            .map_err(|_| CloseCode::GoingAway)?;
        self.insert_ordered(token_id, req, &mut admission)
    }

    #[cfg(test)]
    pub(crate) fn history_len(&self) -> usize {
        self.state.lock().unwrap().highest_registered.len()
    }

    #[cfg(test)]
    pub(crate) async fn wait_before_register_hook(&self, admission_seq: u64) {
        let hook = self.hooks.lock().unwrap().before_register.take();
        if let Some((entered, release)) = hook {
            let _ = entered.send(admission_seq);
            let _ = release.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn wait_before_publish_declare_hook(&self, generation: u64) {
        let hook = self.hooks.lock().unwrap().before_publish_declare.take();
        if let Some((entered, release)) = hook {
            let _ = entered.send(generation);
            let _ = release.await;
        }
    }

    /// Reserves a pending tier slot (per caller, service, distinct token, global)
    /// for a pinned live generation before waiting for the writer or dispatch.
    /// Released automatically by `PendingGuard` on every exit path.
    pub(crate) fn reserve_pending(
        &self,
        caller_iam: &str,
        service_iam: &str,
        caller_token_id: &str,
        service_token_id: &str,
        generation: u64,
    ) -> Result<PendingGuard> {
        let mut s = self.state.lock().map_err(|_| unavailable())?;
        if !s
            .active
            .get(service_iam)
            .is_some_and(|g| g.generation == generation)
        {
            return Err(missing());
        }
        if !s.pending_counts.can_admit(
            &self.config.pending_limits,
            caller_iam,
            service_iam,
            caller_token_id,
            service_token_id,
        ) {
            return Err(busy_error());
        }
        s.pending_counts
            .increment(caller_iam, service_iam, caller_token_id, service_token_id);
        Ok(PendingGuard {
            registry: self.clone(),
            service_iam: service_iam.to_owned(),
            generation,
            rpc_id: None,
            caller_iam: caller_iam.to_owned(),
            caller_token_id: caller_token_id.to_owned(),
            service_token_id: service_token_id.to_owned(),
        })
    }

    #[cfg(test)]
    pub(crate) async fn wait_before_handoff_hook(&self) {
        let hook = self.hooks.lock().unwrap().before_handoff.pop_front();
        if let Some((entered, release)) = hook {
            let _ = entered.send(());
            let _ = release.await;
        }
    }

    #[cfg(test)]
    pub(crate) fn push_before_handoff_hook(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        self.hooks
            .lock()
            .unwrap()
            .before_handoff
            .push_back((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    #[cfg(test)]
    pub(crate) fn push_writer_wait_signal(&self) -> (oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (waiting_tx, waiting_rx) = oneshot::channel();
        let (left_tx, left_rx) = oneshot::channel();
        self.hooks
            .lock()
            .unwrap()
            .writer_wait_signals
            .push_back(WaitSignals {
                waiting: waiting_tx,
                left: left_tx,
            });
        (waiting_rx, left_rx)
    }

    #[cfg(test)]
    pub(crate) fn take_writer_wait_signal(&self) -> Option<WaitSignals> {
        self.hooks.lock().unwrap().writer_wait_signals.pop_front()
    }

    #[cfg(test)]
    pub(crate) fn push_socket_writer_wait_signal(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (waiting_tx, waiting_rx) = oneshot::channel();
        let (left_tx, left_rx) = oneshot::channel();
        self.hooks
            .lock()
            .unwrap()
            .socket_writer_wait_signals
            .push_back(WaitSignals {
                waiting: waiting_tx,
                left: left_tx,
            });
        (waiting_rx, left_rx)
    }

    #[cfg(test)]
    pub(crate) fn take_socket_writer_wait_signal(&self) -> Option<WaitSignals> {
        self.hooks
            .lock()
            .unwrap()
            .socket_writer_wait_signals
            .pop_front()
    }

    #[cfg(test)]
    pub(crate) fn push_dispatch_wait_signal(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (waiting_tx, waiting_rx) = oneshot::channel();
        let (left_tx, left_rx) = oneshot::channel();
        self.hooks
            .lock()
            .unwrap()
            .dispatch_wait_signals
            .push_back(WaitSignals {
                waiting: waiting_tx,
                left: left_tx,
            });
        (waiting_rx, left_rx)
    }

    #[cfg(test)]
    pub(crate) fn take_dispatch_wait_signal(&self) -> Option<WaitSignals> {
        self.hooks.lock().unwrap().dispatch_wait_signals.pop_front()
    }

    #[cfg(test)]
    pub(crate) async fn wait_before_release_hook(&self, rpc_id: u64) {
        let hook = self.hooks.lock().unwrap().before_release.take();
        if let Some((entered, release)) = hook {
            let _ = entered.send(rpc_id);
            let _ = release.await;
        }
    }

    /// Atomically removes and returns one pending call for `(iam, generation, rpc_id)`.
    /// Enforces strictly one completion winner per call; late or duplicate IDs return `None`.
    pub(crate) fn take_pending(
        &self,
        iam: &str,
        generation: u64,
        rpc_id: u64,
    ) -> Option<PendingCall> {
        let mut s = self.state.lock().ok()?;
        let active = s.active.get_mut(iam)?;
        if active.generation != generation {
            return None;
        }
        active.pending.remove(&rpc_id)
    }

    #[cfg(test)]
    pub(crate) fn pending_counts_for_test(&self) -> (usize, usize, usize, usize) {
        let s = self.state.lock().unwrap();
        (
            s.pending_counts.total,
            s.pending_counts.by_caller.len(),
            s.pending_counts.by_service.len(),
            s.pending_counts.by_token.len(),
        )
    }

    #[cfg(test)]
    pub(crate) fn active_pending_len(&self, iam: &str) -> usize {
        let s = self.state.lock().unwrap();
        s.active.get(iam).map_or(0, |g| g.pending.len())
    }

    /// Atomically replaces the declaration for `iam` only if `generation` is still active.
    /// Returns `true` if updated, `false` if this generation was already evicted or removed.
    pub(crate) fn set_declaration(
        &self,
        iam: &str,
        generation: u64,
        decl: Arc<Declaration>,
    ) -> Result<bool> {
        let mut s = self.state.lock().map_err(|_| unavailable())?;
        let Some(entry) = s.active.get_mut(iam) else {
            return Ok(false);
        };
        if entry.generation != generation {
            return Ok(false);
        }
        entry.declaration = Some(decl);
        Ok(true)
    }

    /// Reads the active expiry timestamp for a live generation, if any.
    pub(crate) fn generation_expiry(&self, iam: &str, generation: u64) -> Option<i64> {
        let s = self.state.lock().ok()?;
        let entry = s.active.get(iam)?;
        if entry.generation != generation {
            return None;
        }
        entry.expires.or(entry.req.auth.expires)
    }

    /// Checks whether `generation` is still the active generation for `iam`.
    pub(crate) fn is_current(&self, iam: &str, generation: u64) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|s| s.active.get(iam).map(|g| g.generation == generation))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn active_count(&self) -> usize {
        self.state.lock().unwrap().active.len()
    }

    #[cfg(test)]
    pub(crate) fn active_generation(&self, iam: &str) -> Option<(u64, Option<String>)> {
        let s = self.state.lock().unwrap();
        s.active.get(iam).map(|g| {
            (
                g.generation,
                g.declaration.as_ref().map(|d| d.revision.clone()),
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn writer_for_test(&self, iam: &str) -> Option<WriterHandle> {
        let s = self.state.lock().unwrap();
        s.active.get(iam).map(|g| g.writer.clone())
    }

    #[cfg(test)]
    pub(crate) fn set_expiry_for_test(&self, iam: &str, expires_ms: i64) {
        let mut s = self.state.lock().unwrap();
        if let Some(g) = s.active.get_mut(iam) {
            g.expires = Some(expires_ms);
        }
    }

    #[cfg(test)]
    pub(crate) fn record_handoff_for_test(&self) {
        self.handoff_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn handoff_count_for_test(&self) -> u64 {
        self.handoff_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn record_count_call_for_test(&self, ting_ids: &[&str]) {
        let ids = ting_ids.iter().map(|&id| id.to_owned()).collect();
        self.count_calls.lock().unwrap().push(ids);
    }

    #[cfg(test)]
    pub(crate) fn take_count_calls_for_test(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut *self.count_calls.lock().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn pending_token_count_for_test(&self, token_id: &str) -> usize {
        self.state
            .lock()
            .unwrap()
            .pending_counts
            .by_token
            .get(token_id)
            .copied()
            .unwrap_or(0)
    }
}

pub(crate) struct Registration {
    pub guard: GenerationGuard,
    pub outbound_rx: mpsc::Receiver<OutboundFrame>,
    pub slot: Arc<Semaphore>,
    pub evict_rx: watch::Receiver<Option<CloseCode>>,
}

/// RAII cleanup guard that removes only its own generation from `Registry`.
pub(crate) struct GenerationGuard {
    registry: Registry,
    iam: String,
    generation: u64,
}

impl GenerationGuard {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for GenerationGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.registry.state.lock() {
            if s.active
                .get(&self.iam)
                .is_some_and(|g| g.generation == self.generation)
            {
                s.active.remove(&self.iam);
            }
            maybe_prune_history(&mut s, &self.iam);
        }
    }
}

/// Returns `true` for async service call/lookup routes handled by `services::call`.
pub fn is_service_call_route(req: &api::Call) -> bool {
    let segs: Vec<&str> = req.path.split('/').collect();
    matches!(
        (req.method.as_str(), segs.as_slice()),
        ("POST", ["tings", _, "commands"]) | ("GET", ["tings", _, "services", _, "calls", _])
    )
}

/// Returns `true` for service HTTP routes that require a general token before
/// slug resolution or any discovery.
pub fn is_service_route(req: &api::Call) -> bool {
    let segs: Vec<&str> = req.path.split('/').collect();
    matches!(
        (req.method.as_str(), segs.as_slice()),
        ("GET", ["tings", _, "commands"])
            | ("GET", ["tings", _, "commands", _, _])
            | ("POST", ["tings", _, "commands"])
            | ("GET", ["tings", _, "services", _, "calls", _])
    )
}

/// Enforces that the request carries a valid, live general (unrestricted) token.
/// Called before slug resolution or any discovery so restricted tokens learn nothing.
pub fn gate_general_token(app: &App, req: &api::Call) -> Result<()> {
    let db = app.db()?;
    auth::user(&db, req)?;
    policy::require(req.auth.parent.is_none())?;
    Ok(())
}

/// Authenticates a service socket request (`GET /v1/service` upgrade or login frame):
/// - valid live general token (checked first before revealing anything)
/// - existing resolved IAM (`sessions::resolve(..., false)`, no anonymous access)
/// - live IAM (`identity::live`)
/// - stored keys present in `agents.keys` AND matching verified request proof
///
/// Allocates a strictly ordered admission sequence number while holding `App.registry`
/// so delayed upgrades cannot displace newer admitted connections.
pub(crate) fn authenticate_service(
    app: &App,
    req: &api::Call,
) -> Result<(String, String, AdmissionGuard)> {
    let db = app.db()?;
    let token_id = auth::user(&db, req)?;
    policy::require(req.auth.parent.is_none())?;
    let iam = sessions::resolve(&db, req, false)?.0;
    identity::live(&db, &iam)?;
    let Some(proof) = &req.proof else {
        return Err(identity::proof_error());
    };
    let saved: Option<String> = db
        .prepare_cached("SELECT keys FROM agents WHERE agent_id=?")?
        .query_row([&iam], |r| r.get(0))
        .optional()?
        .flatten();
    if saved.as_deref() != Some(proof.keys.as_str()) {
        return Err(identity::proof_error());
    }
    // Lock order: `App.registry` (`db`) is held, now briefly acquire `services::Registry.state`.
    let admission = app.services.begin_admission(&iam)?;
    Ok((token_id, iam, admission))
}

/// Re-validates a previously admitted service socket request under an already-held
/// registry lock (`db`), returning the appropriate `CloseCode` on expiry or revocation.
pub(crate) fn check_service_auth(
    db: &Connection,
    req: &api::Call,
    iam: &str,
    expires: Option<i64>,
) -> std::result::Result<(), CloseCode> {
    if expires.or(req.auth.expires).is_some_and(|t| now() >= t) {
        return Err(CloseCode::Expired);
    }
    if req.auth.parent.is_some() {
        return Err(CloseCode::Revoked);
    }
    if auth::user(db, req).is_err() {
        return Err(CloseCode::Revoked);
    }
    let Ok((resolved, _)) = sessions::resolve(db, req, false) else {
        return Err(CloseCode::Revoked);
    };
    if resolved != iam {
        return Err(CloseCode::Revoked);
    }
    if identity::live(db, iam).is_err() {
        return Err(CloseCode::Revoked);
    }
    let Some(proof) = &req.proof else {
        return Err(CloseCode::Revoked);
    };
    let saved: Option<String> = db
        .prepare_cached("SELECT keys FROM agents WHERE agent_id=?")
        .ok()
        .and_then(|mut s| s.query_row([iam], |r| r.get(0)).optional().ok())
        .flatten()
        .flatten();
    if saved.as_deref() != Some(proof.keys.as_str()) {
        return Err(CloseCode::Revoked);
    }
    Ok(())
}

/// Checks membership via the composite primary key `(agent_id, ting_id)` on `joined_tings`.
pub(crate) fn is_member(db: &Connection, agent_id: &str, ting_id: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?)")?
        .query_row(params![agent_id, ting_id], |r| r.get(0))?)
}

/// Reads the current join epoch for `(agent_id, ting_id)` from `joined_tings`.
/// Every join generates a fresh epoch, so leave + rejoin produces a distinct value.
pub(crate) fn join_epoch(db: &Connection, agent_id: &str, ting_id: &str) -> Result<Option<String>> {
    Ok(db
        .prepare_cached("SELECT epoch FROM joined_tings WHERE agent_id=? AND ting_id=?")?
        .query_row(params![agent_id, ting_id], |r| r.get(0))
        .optional()?)
}

/// Mints a fresh 128-bit random opaque revision (22 URL-safe unpadded base64 characters).
pub(crate) fn mint_revision(previous: Option<&str>) -> String {
    loop {
        let rev = B64.encode(OsRng.r#gen::<[u8; 16]>());
        debug_assert!(ting_services::is_valid_revision(&rev));
        if previous != Some(rev.as_str()) {
            return rev;
        }
    }
}
