use super::*;
use crate::retry::{ExchangeError, OutageAction, OutageState, RetryConfig};
#[cfg(unix)]
use std::{env, io::BufRead, os::unix::net::UnixStream};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

static STOP: AtomicBool = AtomicBool::new(false);

pub fn summary(v: &Value) -> String {
    let ting_id = text(&v["ting"]);
    let reference = text(&v["reference"]);
    let label = if let Some(destinations) = v["resources"].as_array() {
        destinations
            .iter()
            .map(|r| safe(&r["reference"]))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "DM".into()
    };
    let mut s = format!(
        "Ting {label} · {} · from {}\nMessage  {}",
        safe(&v["ting"]),
        ting_skills::actor(text(&v["sender"]), v["sender_name"].as_str()),
        safe(&v["reference"])
    );
    if let Some(n) = v["ordinal"].as_i64() {
        s += &format!("  (#{n})");
    }
    if let Some(to) = v["to"].as_array().filter(|t| {
        t.len() > 1
            || (!t.is_empty()
                && (v["resources"].is_array()
                    || (v["seq"].is_number() && !v["ordinal"].is_number())))
    }) {
        s += &format!(
            "\nTo       {}",
            to.iter().map(safe).collect::<Vec<_>>().join(", ")
        )
    }
    if let Some(parent) = v["reply_to"].as_str() {
        let root = format!("{ting_id}.{}", text(&v["thread_id"]));
        s += &format!("\nReply to {}", safe(&v["reply_to"]));
        if root != parent {
            s += &format!("\nThread   {}", safe(&json!(root)))
        }
    }
    if v["rule"] == "owner" {
        s += &format!("\nBecause  {}", safe(&v["because"]));
    }
    s += &format!("\nTLDR     {}", v["tldr"]);
    if v["has_body"] == true && v.get("body").is_none() && qualified(reference).is_ok() {
        if let Some(n) = v["ordinal"].as_i64() {
            s += &format!("\nRead more  ting feed show {n}")
        } else {
            s += &format!("\nRead more  ting read {reference}")
        }
    }
    s
}

pub fn render(page: &Value) -> String {
    page["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(summary)
        .collect::<Vec<_>>()
        .join("\n\n")
}

// Read concurrently so verbose harnesses cannot block on a full pipe. Avoid
// inheriting Ting credentials or echoing potentially sensitive stderr.
fn run(program: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("TING_TOKEN")
        .env_remove("TING_ADMIN_TOKEN")
        .env_remove("TING_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Could not start {program}"))?;
    let pipe = child.stdout.take().context("Missing stdout")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let r = pipe.take(2 * 1024 * 1024).read_to_string(&mut s).map(|_| s);
        let _ = tx.send(r);
    });
    let Some(status) = child.wait_timeout(Duration::from_secs(5))? else {
        let _ = child.kill();
        let _ = child.wait();
        bail!("{program} timed out")
    };
    ensure!(status.success(), "{program} exited with {status}");
    Ok(rx.recv_timeout(Duration::from_secs(1))??)
}

fn batch_id(page: &Value) -> Result<&str> {
    let id = part(text(&page["id"]))?;
    ensure!(id.starts_with("msg_ting_"), "Invalid notice ID");
    Ok(id)
}

#[cfg(unix)]
fn inbox(path_key: &str, token: Option<String>) -> Result<UnixStream> {
    let path = env::var_os(path_key).with_context(|| format!("{path_key} unavailable"))?;
    let mut socket = UnixStream::connect(path)?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    if let Some(token) = token {
        writeln!(socket, "{}", json!({"type":"auth","token":token}))?;
    }
    Ok(socket)
}

#[cfg(unix)]
fn claude(message: &str) -> Result<()> {
    let token = env::var("CLAUDE_CODE_MESSAGING_TOKEN").context("Claude messaging is disabled")?;
    let mut socket = inbox("CLAUDE_CODE_MESSAGING_SOCKET", Some(token))?;
    writeln!(
        socket,
        "{}",
        json!({"type":"user","message":{"role":"user","content":message}})
    )?;
    Ok(())
}

#[cfg(unix)]
fn spinor(page: &Value, notice: &str) -> Result<()> {
    let token = env::var("SPINOR_MESSAGING_TOKEN").ok();
    let mut socket = inbox("SPINOR_MESSAGING_SOCKET", token)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message.send",
        "params": {"request_id": batch_id(page)?, "body": notice}
    });
    writeln!(socket, "{request}")?;

    // Auth has no reply. Only a matching message.send receipt confirms delivery.
    let mut line = String::new();
    io::BufReader::new(socket.take(64 * 1024)).read_line(&mut line)?;
    ensure!(line.ends_with('\n'), "Incomplete Spinor receipt");
    let reply: Value = serde_json::from_str(&line)?;
    ensure!(
        reply["jsonrpc"] == "2.0"
            && reply["id"] == request["id"]
            && reply.get("error").is_none()
            && !text(&reply["result"]["message_id"]).trim().is_empty(),
        "Spinor did not acknowledge message.send"
    );
    Ok(())
}

fn private_opencode(sid: &str) -> Result<bool> {
    part(sid)?;
    let found = run("opencode", &["service", "status"]).and_then(|url| {
        ensure!(url.trim().starts_with("http"), "No shared OpenCode service");
        run("opencode", &["api", "GET", &format!("/api/session/{sid}")])
    });
    let Ok(reply) = found else {
        return Ok(true);
    };
    let current: Value = serde_json::from_str(&reply)?;
    ensure!(current["data"]["id"] == sid, "OpenCode session mismatch");
    Ok(false)
}

fn opencode(sid: &str, page: &Value, notice: &str) -> Result<()> {
    let base = format!("/api/session/{sid}");
    let msg = batch_id(page)?;
    let payload = json!({"id":msg,"text":notice,"description":"Ting updates","delivery":"queue","resume":true});
    let result = run(
        "opencode",
        &[
            "api",
            "POST",
            &format!("{base}/synthetic"),
            "--data",
            &payload.to_string(),
        ],
    )?;
    let response: Value = serde_json::from_str(&result)?;
    let data = &response["data"];
    ensure!(
        data["sessionID"] == sid && data["type"] == "synthetic" && data["id"] == msg,
        "Unexpected synthetic response"
    );
    Ok(())
}

fn deliver_native(client: &Client, route: &str, page: &Value, once: bool) -> Result<()> {
    let notice = page["text"].as_str().context("Missing prepared brief")?;
    match route {
        #[cfg(unix)]
        "claude" => claude(notice)?,
        #[cfg(unix)]
        "spinor" => spinor(page, notice)?,
        #[cfg(not(unix))]
        "claude" | "spinor" => bail!("{route} inbox requires Unix domain sockets"),
        "codex" => {
            run(
                "codex",
                &["queue", "--thread", &client.external, "--message", notice],
            )?;
        }
        "opencode" if once => {
            let mut out = io::stdout().lock();
            writeln!(out, "{notice}\nRun ting connect again to resume delivery.")?;
            out.flush()?;
        }
        "opencode" => opencode(&client.external, page, notice)?,
        _ => bail!("Unknown route"),
    }
    Ok(())
}

fn preflight(route: &str, harness: &str) -> Result<()> {
    if route != harness {
        if route == "spinor" {
            bail!(
                "--deliver spinor needs a Spinor session: SPINOR_SESSION_ID selects it (not detected; an older Spinor does not set it) and SPINOR_MESSAGING_SOCKET is the inbox. SPINOR_MESSAGING_TOKEN is optional. Use --deliver stdout elsewhere."
            )
        }
        let key = http::HARNESS_KEYS
            .iter()
            .find(|(h, _)| *h == route)
            .map_or("a harness session ID", |(_, key)| key);
        bail!(
            "--deliver {route} needs {key}, which is not set. Run inside {route} or use --deliver stdout."
        )
    }
    let missing: Vec<_> = http::delivery_keys(route)
        .iter()
        .filter(|key| http::env_value(key).is_none())
        .collect();
    ensure!(
        missing.is_empty(),
        "--deliver {route} needs {}, which {} not set.",
        missing
            .iter()
            .map(|k| k.to_string())
            .collect::<Vec<_>>()
            .join(" and "),
        if missing.len() == 1 { "is" } else { "are" }
    );
    Ok(())
}

struct WorkerReq {
    lease: String,
    method: &'static str,
    path: String,
    body: Option<String>,
    unpooled: bool,
    timeout: Duration,
    reply: mpsc::Sender<std::result::Result<Value, ExchangeError>>,
}

/// Single-operation HTTP worker thread so STOP cancels waits promptly without
/// abandoning a thread that could initiate any later operation.
struct TransportWorker {
    tx: Option<mpsc::Sender<WorkerReq>>,
    handle: Option<thread::JoinHandle<()>>,
    granularity: Duration,
}

enum CallOutcome {
    Done(std::result::Result<Value, ExchangeError>),
    Stopped,
}

impl TransportWorker {
    fn new(client: &Client, granularity: Duration) -> Self {
        let mut pooled = client.duplicate();
        let mut unpooled = client.duplicate_unpooled();
        let (tx, rx) = mpsc::channel::<WorkerReq>();
        let handle = thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                let target = if req.unpooled {
                    &mut unpooled
                } else {
                    &mut pooled
                };
                target.lease = req.lease;
                let res = target.exchange_json_with_timeout(
                    req.method,
                    &req.path,
                    req.body.as_deref(),
                    None,
                    req.timeout,
                );
                let _ = req.reply.send(res);
            }
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
            granularity,
        }
    }

    fn call(
        &self,
        lease: &str,
        method: &'static str,
        path: String,
        body: Option<String>,
        unpooled: bool,
        timeout: Duration,
    ) -> CallOutcome {
        if STOP.load(Ordering::SeqCst) {
            return CallOutcome::Stopped;
        }
        let Some(tx) = &self.tx else {
            return CallOutcome::Stopped;
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx
            .send(WorkerReq {
                lease: lease.to_owned(),
                method,
                path,
                body,
                unpooled,
                timeout,
                reply: reply_tx,
            })
            .is_err()
        {
            return CallOutcome::Stopped;
        }
        loop {
            if STOP.load(Ordering::SeqCst) {
                return CallOutcome::Stopped;
            }
            match reply_rx.recv_timeout(self.granularity) {
                Ok(result) => return CallOutcome::Done(result),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => return CallOutcome::Stopped,
            }
        }
    }

    /// Cleanly shut down the worker when no request is in flight.
    fn shutdown(mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Sleep up to `duration`, waking at `granularity` intervals to check STOP.
/// Returns `true` if STOP was observed.
fn sleep_interruptible(duration: Duration, granularity: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !STOP.load(Ordering::SeqCst) {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep((deadline - now).min(granularity));
    }
    true
}

/// Best-effort bounded cleanup on STOP or clean exit: confirm any known
/// successful handoff on the current lease, then release the lease.
fn cleanup(client: &Client, lease_live: bool, pending_ack: Option<i64>, timeout: Duration) {
    if !lease_live || client.lease.is_empty() {
        return;
    }
    let clean = client.duplicate_unpooled();
    if let Some(through) = pending_ack {
        let _ = clean.exchange_json_with_timeout(
            "POST",
            "connection/delivered",
            Some(&json!({"through": through}).to_string()),
            None,
            timeout,
        );
    }
    let _ = clean.exchange_json_with_timeout("DELETE", "connection", None, None, timeout);
}

enum StepResult<T> {
    Ok(T),
    StaleLease,
    Stopped,
    OutputClosed,
    Fatal(anyhow::Error),
}

struct Connector {
    client: Client,
    worker: TransportWorker,
    config: RetryConfig,
    origin: Instant,
    route: String,
    native: bool,
    once: bool,
    bodies: bool,
    structured: bool,
    instance: String,
    initial_body: Value,
    has_replacement: bool,
    started: bool,
    actor_id: Option<String>,
    lease_live: bool,
    last_renewed: Instant,
    // Native continuation & ack state:
    brief_resume: Option<Value>,
    handed_off_through: Option<i64>,
    pending_native_ack: Option<i64>,
    native_oriented: bool,
    pending_request: Option<String>,
    // Raw stdout state:
    flushed_through: i64,
    pending_raw_ack: Option<i64>,
    // Outage & flap state:
    outage: OutageState,
    stale_since_poll: bool,
}

impl Connector {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn emit_notice(&self, action: OutageAction) {
        if STOP.load(Ordering::SeqCst) {
            return;
        }
        let Some(text) = action.notice_text() else {
            return;
        };
        eprintln!("{text}");
        // Persistent native routes get one bounded best-effort inbox notice.
        // Stdout and private OpenCode (once=true) receive stderr only.
        if self.native && !self.once {
            let page = json!({
                "id": format!("msg_ting_{}", key()),
                "text": text,
            });
            let _ = deliver_native(&self.client, &self.route, &page, false);
        }
    }

    fn renew_due_in(&self) -> Option<Duration> {
        if !self.lease_live {
            return None;
        }
        Some(
            self.config
                .renew_interval
                .saturating_sub(self.last_renewed.elapsed()),
        )
    }

    fn record_failure_and_sleep(
        &mut self,
        attempt_started: Duration,
        err: &ExchangeError,
        allow_startup_bare_404_abort: bool,
    ) -> std::result::Result<bool, anyhow::Error> {
        let now = self.now();
        let action = self
            .outage
            .on_failure(attempt_started, now, err.is_bare_404());
        if allow_startup_bare_404_abort && self.outage.should_abort_startup_bare_404(now) {
            self.client.emit_warnings(err.warnings());
            bail!("Cannot connect to Ting: {err}");
        }
        self.emit_notice(action);
        let delay = self
            .outage
            .next_delay_random(now, err.retry_after(), self.renew_due_in());
        Ok(sleep_interruptible(delay, self.config.sleep_granularity))
    }

    fn invalidate_lease(&mut self, attempt_started: Duration) -> bool {
        self.lease_live = false;
        self.client.lease.clear();
        self.pending_native_ack = None;
        self.pending_raw_ack = None;
        self.pending_request = None;
        if self.stale_since_poll {
            let now = self.now();
            let action = self.outage.on_failure(attempt_started, now, false);
            self.emit_notice(action);
            let delay = self.outage.next_delay_random(now, None, None);
            return sleep_interruptible(delay, self.config.sleep_granularity);
        }
        self.stale_since_poll = true;
        false
    }

    fn maybe_renew(&mut self) -> StepResult<()> {
        if !self.lease_live || self.last_renewed.elapsed() < self.config.renew_interval {
            return StepResult::Ok(());
        }
        loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                "POST",
                "connection/renew".to_owned(),
                Some("{}".to_owned()),
                false,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(_) => {
                    self.last_renewed = Instant::now();
                    let action = self.outage.on_renew_success(self.now());
                    self.emit_notice(action);
                    return StepResult::Ok(());
                }
                Err(e) if e.is_stale_lease() => {
                    if self.invalidate_lease(attempt_started) {
                        return StepResult::Stopped;
                    }
                    return StepResult::StaleLease;
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, false) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
            }
        }
    }

    /// Obtain the initial lease or reacquire a stale lease without replaying
    /// initial profile/join mutations or reprinting startup status.
    fn acquire_lease(&mut self) -> StepResult<()> {
        self.client.lease.clear();
        self.lease_live = false;
        let path = if !self.started && self.route == "stdout" {
            "connect?view=orientation"
        } else {
            "connect"
        };
        loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            let body = if !self.started {
                self.initial_body.clone()
            } else {
                let mut b = json!({"instance": self.instance, "route": self.route});
                if self.native
                    && let Some(resume) = &self.brief_resume
                {
                    b["brief_resume"] = resume.clone();
                }
                b
            };
            let unpooled = !self.started && self.has_replacement;
            let attempt_started = self.now();
            let res = match self.worker.call(
                "",
                "POST",
                path.to_owned(),
                Some(body.to_string()),
                unpooled,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(mut state) => {
                    let lease = match state
                        .as_object_mut()
                        .and_then(|m| m.remove("lease"))
                        .and_then(|v| v.as_str().map(str::to_owned))
                    {
                        Some(l) if !l.is_empty() => l,
                        _ => return StepResult::Fatal(anyhow::anyhow!("Missing lease")),
                    };
                    let new_actor = match state["actor_id"].as_str() {
                        Some(a) if !a.is_empty() => a.to_owned(),
                        _ => return StepResult::Fatal(anyhow::anyhow!("Missing actor_id")),
                    };
                    if let Some(expected) = &self.actor_id {
                        if expected != &new_actor {
                            return StepResult::Fatal(anyhow::anyhow!(
                                "Connected actor changed from {expected} to {new_actor}"
                            ));
                        }
                    } else {
                        self.actor_id = Some(new_actor);
                    }
                    self.client.lease = lease;
                    self.lease_live = true;
                    self.last_renewed = Instant::now();
                    if !self.started {
                        if self.structured {
                            eprintln!("{state}");
                        } else {
                            eprintln!("{}\nDelivery     {}", status(&state), self.route);
                        }
                        if self.once {
                            eprintln!(
                                "Private OpenCode. Waiting for activity before exiting. Use ting status for orientation."
                            );
                        }
                        self.started = true;
                    }
                    return StepResult::Ok(());
                }
                Err(e) if !self.started && self.has_replacement => {
                    if e.is_proven_pre_send_transient() {
                        match self.record_failure_and_sleep(attempt_started, &e, false) {
                            Ok(true) => return StepResult::Stopped,
                            Ok(false) => continue,
                            Err(err) => return StepResult::Fatal(err),
                        }
                    }
                    self.client.emit_warnings(e.warnings());
                    if e.is_transient() {
                        return StepResult::Fatal(anyhow::anyhow!(
                            "Outcome unknown: {e}. Check joined tings with ting status, then run ting connect without a ting list if they are already right."
                        ));
                    }
                    return StepResult::Fatal(e.into_anyhow());
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, !self.started) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
            }
        }
    }

    fn confirm_native_ack(&mut self, through: i64) -> StepResult<()> {
        let body = json!({"through": through}).to_string();
        loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            match self.maybe_renew() {
                StepResult::Ok(()) => {}
                other => return other,
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                "POST",
                "connection/delivered".to_owned(),
                Some(body.clone()),
                false,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(_) => {
                    self.pending_native_ack = None;
                    self.handed_off_through = None;
                    return StepResult::Ok(());
                }
                Err(e) if e.is_stale_lease() => {
                    // Keep `handed_off_through` intact so the next lease reconciles.
                    if self.invalidate_lease(attempt_started) {
                        return StepResult::Stopped;
                    }
                    return StepResult::StaleLease;
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, false) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
            }
        }
    }

    fn deliver_native_with_retry(&mut self, page: &Value) -> StepResult<()> {
        let mut delay_tenths = 0u64;
        loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            if delay_tenths > 0 {
                if sleep_interruptible(
                    Duration::from_millis(delay_tenths * 100),
                    self.config.sleep_granularity,
                ) {
                    return StepResult::Stopped;
                }
                // Verify the lease is still valid before retrying delivery on an invalidated offer.
                let attempt_started = self.now();
                let res = match self.worker.call(
                    &self.client.lease,
                    "POST",
                    "connection/renew".to_owned(),
                    Some("{}".to_owned()),
                    false,
                    self.config.request_timeout,
                ) {
                    CallOutcome::Stopped => return StepResult::Stopped,
                    CallOutcome::Done(r) => r,
                };
                match res {
                    Ok(_) => {
                        self.last_renewed = Instant::now();
                        let action = self.outage.on_renew_success(self.now());
                        self.emit_notice(action);
                    }
                    Err(e) if e.is_stale_lease() => {
                        if self.invalidate_lease(attempt_started) {
                            return StepResult::Stopped;
                        }
                        return StepResult::StaleLease;
                    }
                    Err(e) if e.is_transient() => {
                        match self.record_failure_and_sleep(attempt_started, &e, false) {
                            Ok(true) => return StepResult::Stopped,
                            Ok(false) => continue,
                            Err(err) => return StepResult::Fatal(err),
                        }
                    }
                    Err(e) => {
                        self.client.emit_warnings(e.warnings());
                        return StepResult::Fatal(e.into_anyhow());
                    }
                }
            }
            match deliver_native(&self.client, &self.route, page, self.once) {
                Ok(()) => return StepResult::Ok(()),
                Err(e)
                    if e.downcast_ref::<io::Error>().is_some_and(|err| {
                        err.kind() == io::ErrorKind::BrokenPipe && self.route == "opencode"
                    }) =>
                {
                    eprintln!("Output closed: {e}. Reconnect to resume delivery.");
                    return StepResult::OutputClosed;
                }
                Err(e) => {
                    delay_tenths = (delay_tenths * 2).clamp(3, 100);
                    eprintln!(
                        "{} delivery failed: {e}. Retrying in {} ms",
                        self.route,
                        delay_tenths * 100
                    );
                }
            }
        }
    }

    fn poll_native_once(&mut self) -> StepResult<bool> {
        if let Some(through) = self.pending_native_ack {
            match self.confirm_native_ack(through) {
                StepResult::Ok(()) => {
                    if self.once {
                        return StepResult::Ok(true);
                    }
                }
                StepResult::StaleLease => return StepResult::StaleLease,
                StepResult::Stopped => return StepResult::Stopped,
                StepResult::OutputClosed => return StepResult::OutputClosed,
                StepResult::Fatal(e) => return StepResult::Fatal(e),
            }
        }

        let reconciling_once = self.once && self.handed_off_through.is_some();
        let wait = if reconciling_once || (!self.native_oriented && !self.once) {
            0
        } else {
            1
        };
        let req_key = self.pending_request.get_or_insert_with(key).clone();
        let path = format!(
            "connection/events?view=brief&wait={wait}&once={}&request={req_key}",
            self.once
        );

        let page = loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            match self.maybe_renew() {
                StepResult::Ok(()) => {}
                StepResult::StaleLease => return StepResult::StaleLease,
                StepResult::Stopped => return StepResult::Stopped,
                StepResult::OutputClosed => return StepResult::OutputClosed,
                StepResult::Fatal(e) => return StepResult::Fatal(e),
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                "GET",
                path.clone(),
                None,
                false,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(v) => {
                    self.pending_request = None;
                    self.stale_since_poll = false;
                    break v;
                }
                Err(e) if e.is_stale_lease() => {
                    if self.invalidate_lease(attempt_started) {
                        return StepResult::Stopped;
                    }
                    return StepResult::StaleLease;
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, false) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
            }
        };

        if page.is_null() {
            if reconciling_once {
                // Durable cursor already reached the previously printed bound.
                self.handed_off_through = None;
                return StepResult::Ok(true);
            }
            self.handed_off_through = None;
            let action = self.outage.on_events_success(self.now());
            self.emit_notice(action);
            return StepResult::Ok(false);
        }

        let through = page["through"].as_i64();
        let reoffered = page["reoffered"].as_bool().unwrap_or(false);

        // Skip the second harness call ONLY for a server-marked exact re-offer
        // matching the bound this process already handed off for this actor.
        if reoffered
            && let Some(bound) = through
            && Some(bound) == self.handed_off_through
        {
            if page.get("brief_resume").is_some_and(Value::is_object) {
                self.brief_resume = Some(page["brief_resume"].clone());
            }
            self.pending_native_ack = Some(bound);
            return match self.confirm_native_ack(bound) {
                StepResult::Ok(()) => {
                    if !self.once {
                        let action = self.outage.on_events_success(self.now());
                        self.emit_notice(action);
                    }
                    StepResult::Ok(self.once)
                }
                StepResult::StaleLease => StepResult::StaleLease,
                StepResult::Stopped => StepResult::Stopped,
                StepResult::OutputClosed => StepResult::OutputClosed,
                StepResult::Fatal(e) => StepResult::Fatal(e),
            };
        }

        // If private OpenCode already printed its one batch and the server did not
        // re-offer that bound, durable delivery already advanced past it. Exit
        // cleanly without printing again or confirming the newer offer.
        if reconciling_once {
            self.handed_off_through = None;
            return StepResult::Ok(true);
        }

        // Any prior handoff has now been superseded/confirmed on the server.
        self.handed_off_through = None;

        if self.once && through.is_none() {
            return StepResult::Fatal(anyhow::anyhow!("Expected activity for one-shot delivery"));
        }

        match self.deliver_native_with_retry(&page) {
            StepResult::Ok(()) => {}
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        }

        // Record continuation and handoff proof ONLY after successful harness handoff.
        self.native_oriented = true;
        if page.get("brief_resume").is_some_and(Value::is_object) {
            self.brief_resume = Some(page["brief_resume"].clone());
        }
        if let Some(bound) = through {
            self.handed_off_through = Some(bound);
            self.pending_native_ack = Some(bound);
            return match self.confirm_native_ack(bound) {
                StepResult::Ok(()) => {
                    if !self.once {
                        let action = self.outage.on_events_success(self.now());
                        self.emit_notice(action);
                    }
                    StepResult::Ok(self.once)
                }
                StepResult::StaleLease => StepResult::StaleLease,
                StepResult::Stopped => StepResult::Stopped,
                StepResult::OutputClosed => StepResult::OutputClosed,
                StepResult::Fatal(e) => StepResult::Fatal(e),
            };
        }
        let action = self.outage.on_events_success(self.now());
        self.emit_notice(action);
        StepResult::Ok(false)
    }

    fn fetch_inline_body(&mut self, event: &Value) -> StepResult<Value> {
        let mut row = event.clone();
        if row["has_body"] != true {
            return StepResult::Ok(row);
        }
        let (ting, mid) = match qualified(text(&row["reference"])) {
            Ok(pair) => pair,
            Err(e) => {
                row["body_error"] = json!(e.to_string());
                return StepResult::Ok(row);
            }
        };
        let path = format!("tings/{ting}/events/{mid}");
        loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            match self.maybe_renew() {
                StepResult::Ok(()) => {}
                StepResult::StaleLease => return StepResult::StaleLease,
                StepResult::Stopped => return StepResult::Stopped,
                StepResult::OutputClosed => return StepResult::OutputClosed,
                StepResult::Fatal(e) => return StepResult::Fatal(e),
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                "GET",
                path.clone(),
                None,
                false,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(full) => {
                    row["body"] = full["body"].clone();
                    return StepResult::Ok(row);
                }
                Err(e) if e.is_stale_lease() => {
                    if self.invalidate_lease(attempt_started) {
                        return StepResult::Stopped;
                    }
                    return StepResult::StaleLease;
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, false) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) if e.is_fatal_auth() => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    row["body_error"] = json!(e.to_string());
                    return StepResult::Ok(row);
                }
            }
        }
    }

    fn poll_raw_once(&mut self) -> StepResult<()> {
        let ack = self.pending_raw_ack;
        let (method, body) = match ack {
            Some(through) => ("POST", Some(json!({"through": through}).to_string())),
            None => ("GET", None),
        };
        let page = loop {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            match self.maybe_renew() {
                StepResult::Ok(()) => {}
                other => return other,
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                method,
                "connection/events?wait=1".to_owned(),
                body.clone(),
                false,
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(v) => {
                    self.pending_raw_ack = None;
                    self.stale_since_poll = false;
                    break v;
                }
                Err(e) if e.is_stale_lease() => {
                    if self.invalidate_lease(attempt_started) {
                        return StepResult::Stopped;
                    }
                    return StepResult::StaleLease;
                }
                Err(e) if e.is_transient() => {
                    match self.record_failure_and_sleep(attempt_started, &e, false) {
                        Ok(true) => return StepResult::Stopped,
                        Ok(false) => continue,
                        Err(err) => return StepResult::Fatal(err),
                    }
                }
                Err(e) => {
                    self.client.emit_warnings(e.warnings());
                    return StepResult::Fatal(e.into_anyhow());
                }
            }
        };

        if page.is_null() {
            let action = self.outage.on_events_success(self.now());
            self.emit_notice(action);
            return StepResult::Ok(());
        }
        let offered_bound = match page["next"].as_i64() {
            Some(n) => n,
            None => return StepResult::Fatal(anyhow::anyhow!("Missing feed ordinal")),
        };
        let rows = match page["events"].as_array() {
            Some(r) => r,
            None => return StepResult::Fatal(anyhow::anyhow!("Missing events")),
        };

        for event in rows {
            if STOP.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            let ord = match event["ordinal"].as_i64() {
                Some(n) => n,
                None => return StepResult::Fatal(anyhow::anyhow!("Missing event ordinal")),
            };
            if ord <= self.flushed_through {
                continue;
            }
            let row = if self.bodies {
                match self.fetch_inline_body(event) {
                    StepResult::Ok(r) => r,
                    StepResult::StaleLease => return StepResult::StaleLease,
                    StepResult::Stopped => return StepResult::Stopped,
                    StepResult::OutputClosed => return StepResult::OutputClosed,
                    StepResult::Fatal(e) => return StepResult::Fatal(e),
                }
            } else {
                event.clone()
            };
            let write_res = {
                let mut out = io::stdout().lock();
                writeln!(out, "{row}").and_then(|()| out.flush())
            };
            match write_res {
                Ok(()) => {
                    self.flushed_through = self.flushed_through.max(ord);
                    self.pending_raw_ack = Some(ord);
                }
                Err(e) => {
                    eprintln!("Output closed: {e}. Reconnect to resume delivery.");
                    return StepResult::OutputClosed;
                }
            }
        }
        // Every row in this page is flushed (or already flushed earlier in this process);
        // acknowledge through the exact bound offered on this generation.
        self.pending_raw_ack = Some(offered_bound);
        let action = self.outage.on_events_success(self.now());
        self.emit_notice(action);
        StepResult::Ok(())
    }

    fn current_cleanup_ack(&self) -> Option<i64> {
        if self.native {
            self.pending_native_ack
        } else {
            self.pending_raw_ack
        }
    }

    fn run(mut self) -> Result<()> {
        let result = loop {
            if STOP.load(Ordering::SeqCst) {
                break Ok(());
            }
            if !self.lease_live {
                match self.acquire_lease() {
                    StepResult::Ok(()) => {}
                    StepResult::StaleLease => continue,
                    StepResult::Stopped | StepResult::OutputClosed => break Ok(()),
                    StepResult::Fatal(e) => break Err(e),
                }
            }
            if self.native {
                match self.poll_native_once() {
                    StepResult::Ok(true) => break Ok(()),
                    StepResult::Ok(false) | StepResult::StaleLease => continue,
                    StepResult::Stopped | StepResult::OutputClosed => break Ok(()),
                    StepResult::Fatal(e) => break Err(e),
                }
            } else {
                match self.poll_raw_once() {
                    StepResult::Ok(()) | StepResult::StaleLease => continue,
                    StepResult::Stopped | StepResult::OutputClosed => break Ok(()),
                    StepResult::Fatal(e) => break Err(e),
                }
            }
        };

        let pending_ack = self.current_cleanup_ack();
        let cleanup_ok = result.is_ok();
        let stopped = STOP.load(Ordering::SeqCst);
        if cleanup_ok {
            cleanup(
                &self.client,
                self.lease_live,
                pending_ack,
                self.config.cleanup_timeout,
            );
        }
        // Only join the worker thread on clean non-signal exit; on STOP an
        // in-flight socket may still be draining until its short timeout, and
        // the process is about to exit without starting any new request.
        if !stopped {
            self.worker.shutdown();
        }
        result
    }
}

pub fn connect(
    client: Client,
    tings: Vec<String>,
    mut body: Value,
    deliver: String,
    bodies: bool,
    structured: bool,
) -> Result<()> {
    let route = match deliver.as_str() {
        "auto" if client.harness.is_empty() => {
            eprintln!(
                "No harness session detected; streaming JSON lines to stdout. See skill connect."
            );
            "stdout".to_string()
        }
        "auto" => client.harness.clone(),
        _ => deliver,
    };
    if route != "stdout" {
        preflight(&route, &client.harness)?
    }
    ensure!(
        !bodies || route == "stdout",
        "--bodies applies to --deliver stdout only. Native deliveries stay summary-only. Read a body with ting read REF or ting feed show N"
    );
    ctrlc::set_handler(|| STOP.store(true, Ordering::SeqCst))?;
    let native = route != "stdout";
    let once = route == "opencode" && private_opencode(&client.external)?;
    let instance = key();
    let has_replacement = !tings.is_empty();
    body["instance"] = json!(instance);
    body["route"] = json!(route);
    if has_replacement {
        body["tings"] = json!(tings);
    }

    let config = RetryConfig::for_connector();
    let worker = TransportWorker::new(&client, config.sleep_granularity);
    let connector = Connector {
        client,
        worker,
        config,
        origin: Instant::now(),
        route,
        native,
        once,
        bodies,
        structured,
        instance,
        initial_body: body,
        has_replacement,
        started: false,
        actor_id: None,
        lease_live: false,
        last_renewed: Instant::now(),
        brief_resume: None,
        handed_off_through: None,
        pending_native_ack: None,
        native_oriented: false,
        pending_request: None,
        flushed_through: 0,
        pending_raw_ack: None,
        outage: OutageState::new(config),
        stale_since_poll: false,
    };
    connector.run()
}
