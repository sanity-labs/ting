use super::*;
use crate::retry::{ExchangeError, OutageAction, OutageState, RetryConfig};
#[cfg(unix)]
use std::{env, io::BufRead, os::unix::net::UnixStream};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{
        Arc,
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

const HARNESS_STDOUT_CAP: u64 = 2 * 1024 * 1024;

// Avoid inheriting Ting credentials or echoing potentially sensitive stderr.
fn spawn_harness_child(program: &str, args: &[&str]) -> Result<std::process::Child> {
    Command::new(program)
        .args(args)
        .env_remove("TING_TOKEN")
        .env_remove("TING_ADMIN_TOKEN")
        .env_remove("TING_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Could not start {program}"))
}

// Read concurrently so verbose harnesses cannot block on a full pipe.
fn run(program: &str, args: &[&str]) -> Result<String> {
    let mut child = spawn_harness_child(program, args)?;
    let pipe = child.stdout.take().context("Missing stdout")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let r = pipe
            .take(HARNESS_STDOUT_CAP)
            .read_to_string(&mut s)
            .map(|_| s);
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
    ensure!(
        id.starts_with("msg_ting_") && id.len() > "msg_ting_".len(),
        "Invalid notice ID"
    );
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
fn write_all_bounded(
    socket: &mut UnixStream,
    mut data: &[u8],
    deadline: Instant,
    granularity: Duration,
) -> Result<()> {
    while !data.is_empty() {
        ensure!(!STOP.load(Ordering::SeqCst), "Cancelled");
        let rem = deadline.saturating_duration_since(Instant::now());
        ensure!(!rem.is_zero(), "Inbox write timed out");
        socket.set_write_timeout(Some(rem.min(granularity)))?;
        match socket.write(data) {
            Ok(0) => bail!("Inbox socket closed during write"),
            Ok(n) => data = &data[n..],
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_line_bounded(
    socket: &mut UnixStream,
    deadline: Instant,
    granularity: Duration,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while buf.len() < max_bytes {
        ensure!(!STOP.load(Ordering::SeqCst), "Cancelled");
        let rem = deadline.saturating_duration_since(Instant::now());
        ensure!(!rem.is_zero(), "Inbox read timed out");
        socket.set_read_timeout(Some(rem.min(granularity)))?;
        match socket.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        }
    }
    String::from_utf8(buf).context("Invalid UTF-8 in inbox receipt")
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
fn claude_bounded(message: &str, deadline: Instant, granularity: Duration) -> Result<()> {
    let token = env::var("CLAUDE_CODE_MESSAGING_TOKEN").context("Claude messaging is disabled")?;
    let path = env::var_os("CLAUDE_CODE_MESSAGING_SOCKET")
        .context("CLAUDE_CODE_MESSAGING_SOCKET unavailable")?;
    let mut socket = UnixStream::connect(path)?;
    let auth = format!("{}\n", json!({"type":"auth","token":token}));
    write_all_bounded(&mut socket, auth.as_bytes(), deadline, granularity)?;
    let msg = format!(
        "{}\n",
        json!({"type":"user","message":{"role":"user","content":message}})
    );
    write_all_bounded(&mut socket, msg.as_bytes(), deadline, granularity)
}

#[cfg(unix)]
fn spinor(page: &Value, notice: &str) -> Result<()> {
    let msg_id = batch_id(page)?;
    let token = env::var("SPINOR_MESSAGING_TOKEN").ok();
    let mut socket = inbox("SPINOR_MESSAGING_SOCKET", token)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message.send",
        "params": {"request_id": msg_id, "body": notice}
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

#[cfg(unix)]
fn spinor_bounded(
    page: &Value,
    notice: &str,
    deadline: Instant,
    granularity: Duration,
) -> Result<()> {
    let msg_id = batch_id(page)?;
    let token = env::var("SPINOR_MESSAGING_TOKEN").ok();
    let path =
        env::var_os("SPINOR_MESSAGING_SOCKET").context("SPINOR_MESSAGING_SOCKET unavailable")?;
    let mut socket = UnixStream::connect(path)?;
    if let Some(token) = token {
        let auth = format!("{}\n", json!({"type":"auth","token":token}));
        write_all_bounded(&mut socket, auth.as_bytes(), deadline, granularity)?;
    }
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message.send",
        "params": {"request_id": msg_id, "body": notice}
    });
    let payload = format!("{request}\n");
    write_all_bounded(&mut socket, payload.as_bytes(), deadline, granularity)?;

    let line = read_line_bounded(&mut socket, deadline, granularity, 64 * 1024)?;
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

fn run_bounded(
    program: &str,
    args: &[&str],
    deadline: Instant,
    granularity: Duration,
) -> Result<String> {
    ensure!(!STOP.load(Ordering::SeqCst), "{program} cancelled");
    ensure!(
        !deadline.saturating_duration_since(Instant::now()).is_zero(),
        "{program} timed out"
    );
    let mut child = spawn_harness_child(program, args)?;
    let out = child.stdout.take().context("Missing process output")?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut s = String::new();
        let r = out
            .take(HARNESS_STDOUT_CAP)
            .read_to_string(&mut s)
            .map(|_| s);
        let _ = tx.send(r);
    });
    let status = loop {
        if STOP.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} cancelled");
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} timed out");
        }
        if let Some(st) = child.wait_timeout(rem.min(granularity))? {
            break st;
        }
    };
    ensure!(status.success(), "{program} exited with {status}");
    let rem = deadline.saturating_duration_since(Instant::now());
    Ok(rx.recv_timeout(rem.min(Duration::from_secs(1)))??)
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

/// Best-effort single-attempt delivery for outage/recovery status notices with an
/// end-to-end wall-clock deadline covering connect, write, receipt, and STOP.
/// Never retries, never falls back, and never wedges the recovery loop.
fn deliver_outage_notice(
    client: &Client,
    route: &str,
    page: &Value,
    budget: Duration,
    granularity: Duration,
) {
    if STOP.load(Ordering::SeqCst) || budget.is_zero() {
        return;
    }
    let deadline = Instant::now() + budget;
    let route = route.to_owned();
    let external = client.external.clone();
    let page = page.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = (|| -> Result<()> {
            let notice = page["text"].as_str().context("Missing prepared brief")?;
            match route.as_str() {
                #[cfg(unix)]
                "claude" => claude_bounded(notice, deadline, granularity),
                #[cfg(unix)]
                "spinor" => spinor_bounded(&page, notice, deadline, granularity),
                #[cfg(not(unix))]
                "claude" | "spinor" => bail!("{route} inbox requires Unix domain sockets"),
                "codex" => run_bounded(
                    "codex",
                    &["queue", "--thread", &external, "--message", notice],
                    deadline,
                    granularity,
                )
                .map(|_| ()),
                "opencode" => {
                    let msg = batch_id(&page)?;
                    let payload = json!({"id":msg,"text":notice,"description":"Ting updates","delivery":"queue","resume":true});
                    let base = format!("/api/session/{external}");
                    let result = run_bounded(
                        "opencode",
                        &[
                            "api",
                            "POST",
                            &format!("{base}/synthetic"),
                            "--data",
                            &payload.to_string(),
                        ],
                        deadline,
                        granularity,
                    )?;
                    let response: Value = serde_json::from_str(&result)?;
                    let data = &response["data"];
                    ensure!(
                        data["sessionID"] == external
                            && data["type"] == "synthetic"
                            && data["id"] == msg,
                        "Unexpected synthetic response"
                    );
                    Ok(())
                }
                _ => bail!("Unknown route"),
            }
        })();
        let _ = tx.send(());
    });
    loop {
        if STOP.load(Ordering::SeqCst) {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return;
        }
        match rx.recv_timeout(rem.min(granularity)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
        }
    }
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
    timeout: Duration,
    reply: mpsc::Sender<std::result::Result<Value, ExchangeError>>,
}

/// Single-operation HTTP worker thread so STOP cancels waits promptly without
/// abandoning a thread that could initiate any later operation. Uses an unpooled
/// agent for every connector request so ureq can never resend a signed request
/// with a reused RFC 9421 nonce on a recycled keep-alive socket.
struct TransportWorker {
    stop: Arc<AtomicBool>,
    tx: Option<mpsc::Sender<WorkerReq>>,
    handle: Option<thread::JoinHandle<()>>,
    granularity: Duration,
}

enum CallOutcome {
    Done(std::result::Result<Value, ExchangeError>),
    Stopped,
}

impl TransportWorker {
    fn new(client: &Client, granularity: Duration, stop: Arc<AtomicBool>) -> Self {
        let cancelled = stop.clone();
        let mut unpooled = client.duplicate_unpooled();
        let (tx, rx) = mpsc::channel::<WorkerReq>();
        let handle = thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                if cancelled.load(Ordering::SeqCst) {
                    continue;
                }
                unpooled.lease = req.lease;
                let res = unpooled.exchange_json_with_timeout(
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
            stop,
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
        timeout: Duration,
    ) -> CallOutcome {
        if self.stop.load(Ordering::SeqCst) {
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
                timeout,
                reply: reply_tx,
            })
            .is_err()
        {
            return CallOutcome::Stopped;
        }
        loop {
            if self.stop.load(Ordering::SeqCst) {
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
/// Returns `true` if STOP was observed. Uses elapsed math to avoid `Instant` overflow.
fn sleep_interruptible(stop: &AtomicBool, duration: Duration, granularity: Duration) -> bool {
    if duration.is_zero() {
        return stop.load(Ordering::SeqCst);
    }
    let start = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        let elapsed = start.elapsed();
        if elapsed >= duration {
            return false;
        }
        thread::sleep((duration - elapsed).min(granularity));
    }
    true
}

/// Run a single cleanup HTTP call with an actual wall-clock wait bound covering
/// DNS lookup, dial, and response reading. Returns `true` only if the operation
/// finished successfully within `budget`, `false` on timeout or transport error
/// so cleanup never queues a second call after a stalled/failing first call.
fn run_bounded_cleanup_op(
    client: &Client,
    method: &'static str,
    path: &'static str,
    body: Option<String>,
    budget: Duration,
) -> bool {
    let clean = client.duplicate_unpooled_with_connect_timeout(budget);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let ok = clean
            .exchange_json_with_timeout(method, path, body.as_deref(), None, budget)
            .is_ok();
        let _ = tx.send(ok);
    });
    matches!(rx.recv_timeout(budget), Ok(true))
}

/// Best-effort bounded cleanup on STOP or clean exit: confirm any known
/// successful handoff on the current lease, then release the lease. Never
/// queues a second operation after the first times out.
fn cleanup(client: &Client, lease_live: bool, pending_ack: Option<i64>, timeout: Duration) {
    if !lease_live || client.lease.is_empty() {
        return;
    }
    if let Some(through) = pending_ack
        && !run_bounded_cleanup_op(
            client,
            "POST",
            "connection/delivered",
            Some(json!({"through": through}).to_string()),
            timeout,
        )
    {
        return;
    }
    let _ = run_bounded_cleanup_op(client, "DELETE", "connection", None, timeout);
}

#[derive(Debug)]
struct ValidatedNativePage {
    raw: Value,
    through: Option<i64>,
    reoffered: bool,
    brief_resume: Option<Value>,
}

struct ValidatedRawPage {
    rows: Vec<Value>,
    offered_bound: i64,
}

fn validate_connect_response(
    state: &mut Value,
    path: &str,
    expected_actor: Option<&str>,
) -> std::result::Result<(String, String), ExchangeError> {
    let Some(obj) = state.as_object_mut() else {
        return Err(ExchangeError::invalid_shape(
            "POST",
            path,
            "Expected JSON object from connect",
        ));
    };
    let lease = match obj
        .remove("lease")
        .and_then(|v| v.as_str().map(str::to_owned))
    {
        Some(l) if !l.is_empty() => l,
        _ => return Err(ExchangeError::invalid_shape("POST", path, "Missing lease")),
    };
    let actor_id = match obj.get("actor_id").and_then(Value::as_str) {
        Some(a) if !a.is_empty() => a.to_owned(),
        _ => {
            return Err(ExchangeError::invalid_shape(
                "POST",
                path,
                "Missing actor_id",
            ));
        }
    };
    if let Some(expected) = expected_actor
        && expected != actor_id
    {
        return Err(ExchangeError::invalid_shape(
            "POST",
            path,
            "Connected actor changed",
        ));
    }
    Ok((lease, actor_id))
}

fn validate_renew_response(
    val: &Value,
    expected_actor: Option<&str>,
) -> std::result::Result<(), ExchangeError> {
    let Some(obj) = val.as_object() else {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/renew",
            "Expected JSON object from renew",
        ));
    };
    let Some(actor) = obj.get("actor_id").and_then(Value::as_str) else {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/renew",
            "Missing actor_id in renew response",
        ));
    };
    if let Some(expected) = expected_actor
        && actor != expected
    {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/renew",
            "Renew actor mismatch",
        ));
    }
    if obj.get("connected").and_then(Value::as_bool) != Some(true) {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/renew",
            "Renew response did not confirm connected state",
        ));
    }
    Ok(())
}

fn validate_delivered_response(
    val: &Value,
    requested: i64,
) -> std::result::Result<i64, ExchangeError> {
    let Some(delivered) = val
        .as_object()
        .and_then(|m| m.get("delivered"))
        .and_then(Value::as_i64)
    else {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/delivered",
            "Missing integer delivered cursor in acknowledgement response",
        ));
    };
    if delivered < requested {
        return Err(ExchangeError::invalid_shape(
            "POST",
            "connection/delivered",
            format!("Acknowledgement returned delivered={delivered}, below requested {requested}"),
        ));
    }
    Ok(delivered)
}

fn validate_native_page(
    val: Value,
    path: &str,
    once: bool,
) -> std::result::Result<Option<ValidatedNativePage>, ExchangeError> {
    if val.is_null() {
        return Ok(None);
    }
    let Some(obj) = val.as_object() else {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Expected null or prepared brief object",
        ));
    };
    if batch_id(&val).is_err() {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Invalid or missing brief id",
        ));
    }
    if obj
        .get("text")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Missing non-empty brief text",
        ));
    }
    let through = match obj.get("through") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_i64() {
            Some(n) if n > 0 => Some(n),
            _ => {
                return Err(ExchangeError::invalid_shape(
                    "GET",
                    path,
                    "Expected positive integer through ordinal",
                ));
            }
        },
    };
    let reoffered = match obj.get("reoffered") {
        None => false,
        Some(v) => match v.as_bool() {
            Some(b) => b,
            None => {
                return Err(ExchangeError::invalid_shape(
                    "GET",
                    path,
                    "Expected boolean reoffered marker",
                ));
            }
        },
    };
    if reoffered && through.is_none() {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Re-offered brief must include a positive through ordinal",
        ));
    }
    let brief_resume = match obj.get("brief_resume") {
        None | Some(Value::Null) => None,
        Some(v) if v.is_object() => Some(v.clone()),
        Some(_) => {
            return Err(ExchangeError::invalid_shape(
                "GET",
                path,
                "Expected object for brief_resume",
            ));
        }
    };
    if once && through.is_none() {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Expected activity with through ordinal for one-shot delivery",
        ));
    }
    Ok(Some(ValidatedNativePage {
        raw: val,
        through,
        reoffered,
        brief_resume,
    }))
}

fn validate_raw_page(
    val: Value,
    method: &str,
    path: &str,
) -> std::result::Result<Option<ValidatedRawPage>, ExchangeError> {
    if val.is_null() {
        return Ok(None);
    }
    let Some(obj) = val.as_object() else {
        return Err(ExchangeError::invalid_shape(
            method,
            path,
            "Expected null or raw events page object",
        ));
    };
    let Some(rows) = obj.get("events").and_then(Value::as_array) else {
        return Err(ExchangeError::invalid_shape(
            method,
            path,
            "Missing events array in raw page",
        ));
    };
    if rows.is_empty() {
        return Err(ExchangeError::invalid_shape(
            method,
            path,
            "Raw page returned empty events array",
        ));
    }
    let Some(offered_bound) = obj.get("next").and_then(Value::as_i64).filter(|&n| n > 0) else {
        return Err(ExchangeError::invalid_shape(
            method,
            path,
            "Missing positive next ordinal in raw page",
        ));
    };
    let mut prev = 0i64;
    for row in rows {
        let Some(ord) = row
            .as_object()
            .and_then(|m| m.get("ordinal"))
            .and_then(Value::as_i64)
        else {
            return Err(ExchangeError::invalid_shape(
                method,
                path,
                "Missing integer event ordinal in raw page",
            ));
        };
        if ord <= prev {
            return Err(ExchangeError::invalid_shape(
                method,
                path,
                format!("Non-ascending or non-positive event ordinal {ord}"),
            ));
        }
        prev = ord;
    }
    if offered_bound != prev {
        return Err(ExchangeError::invalid_shape(
            method,
            path,
            format!("Raw page next={offered_bound} does not match last ordinal {prev}"),
        ));
    }
    Ok(Some(ValidatedRawPage {
        rows: rows.clone(),
        offered_bound,
    }))
}

fn validate_inline_body(
    val: Value,
    path: &str,
    expected_mid: &str,
) -> std::result::Result<Value, ExchangeError> {
    let Some(obj) = val.as_object() else {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Expected event JSON object when fetching body",
        ));
    };
    if obj.get("id").and_then(Value::as_str) != Some(expected_mid) {
        return Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Fetched event id did not match requested reference",
        ));
    }
    match obj.get("body") {
        Some(v @ (Value::String(_) | Value::Null)) => Ok(v.clone()),
        _ => Err(ExchangeError::invalid_shape(
            "GET",
            path,
            "Missing string or null body field in event response",
        )),
    }
}

enum StepResult<T> {
    Ok(T),
    StaleLease,
    Stopped,
    OutputClosed,
    Fatal(anyhow::Error),
}

pub trait Handoff {
    fn deliver(&mut self, client: &Client, page: &Value, first: bool) -> Result<()>;
    fn notice(&self, page: &Value);
}

struct Connector {
    channel: Option<Box<dyn Handoff>>,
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
    stale_flap_armed: bool,
    lease_saw_valid_poll: bool,
    lease_saw_valid_renew: bool,
}

impl Connector {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn emit_notice(&self, action: OutageAction) {
        if self.worker.stop.load(Ordering::SeqCst) {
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
            if let Some(channel) = &self.channel {
                channel.notice(&page);
                return;
            }
            deliver_outage_notice(
                &self.client,
                &self.route,
                &page,
                self.config.notice_timeout,
                self.config.sleep_granularity,
            );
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

    fn maybe_disarm_stale_flap(&mut self) {
        if self.lease_saw_valid_poll
            && self.lease_saw_valid_renew
            && self.handed_off_through.is_none()
            && self.pending_native_ack.is_none()
            && self.pending_raw_ack.is_none()
        {
            self.stale_flap_armed = false;
        }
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
        if allow_startup_bare_404_abort && self.outage.should_abort_startup_bare_404() {
            self.client.emit_warnings(err.warnings());
            bail!("Cannot connect to Ting: {err}");
        }
        self.emit_notice(action);
        let delay = self
            .outage
            .next_delay_random(now, err.retry_after(), self.renew_due_in());
        Ok(sleep_interruptible(
            &self.worker.stop,
            delay,
            self.config.sleep_granularity,
        ))
    }

    fn invalidate_lease(&mut self, attempt_started: Duration) -> bool {
        self.lease_live = false;
        self.client.lease.clear();
        self.pending_native_ack = None;
        self.pending_raw_ack = None;
        self.pending_request = None;
        self.lease_saw_valid_poll = false;
        self.lease_saw_valid_renew = false;
        // Always cancel active recovery probation on invalidation while keeping
        // the episode's start time and announcement state intact.
        self.outage.on_lease_invalidated();
        if self.stale_flap_armed {
            let now = self.now();
            let action = self.outage.on_failure(attempt_started, now, false);
            self.emit_notice(action);
            let delay = self.outage.next_delay_random(now, None, None);
            return sleep_interruptible(&self.worker.stop, delay, self.config.sleep_granularity);
        }
        self.stale_flap_armed = true;
        false
    }

    /// Execute one lease-bound HTTP operation with STOP checking, optional
    /// pre-attempt renewal, transient backoff retry, and stale-lease handling.
    /// Returns `Ok(Ok(val))` for a 2xx JSON payload or `Ok(Err(err))` for a
    /// non-transient, non-stale error so callers can apply endpoint-specific
    /// shape validation or per-row error policy.
    fn lease_exchange(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&str>,
        renew_first: bool,
    ) -> StepResult<std::result::Result<Value, ExchangeError>> {
        loop {
            if self.worker.stop.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            if renew_first {
                match self.maybe_renew() {
                    StepResult::Ok(()) => {}
                    StepResult::StaleLease => return StepResult::StaleLease,
                    StepResult::Stopped => return StepResult::Stopped,
                    StepResult::OutputClosed => return StepResult::OutputClosed,
                    StepResult::Fatal(e) => return StepResult::Fatal(e),
                }
            }
            let attempt_started = self.now();
            let res = match self.worker.call(
                &self.client.lease,
                method,
                path.to_owned(),
                body.map(str::to_owned),
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            match res {
                Ok(v) => return StepResult::Ok(Ok(v)),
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
                Err(e) => return StepResult::Ok(Err(e)),
            }
        }
    }

    fn renew_now(&mut self) -> StepResult<()> {
        let val = match self.lease_exchange("POST", "connection/renew", Some("{}"), false) {
            StepResult::Ok(Ok(v)) => v,
            StepResult::Ok(Err(e)) => {
                self.client.emit_warnings(e.warnings());
                return StepResult::Fatal(e.into_anyhow());
            }
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        };
        if let Err(e) = validate_renew_response(&val, self.actor_id.as_deref()) {
            return StepResult::Fatal(e.into_anyhow());
        }
        self.last_renewed = Instant::now();
        self.lease_saw_valid_renew = true;
        self.maybe_disarm_stale_flap();
        let action = self.outage.on_renew_success(self.now());
        self.emit_notice(action);
        StepResult::Ok(())
    }

    fn maybe_renew(&mut self) -> StepResult<()> {
        if !self.lease_live || self.last_renewed.elapsed() < self.config.renew_interval {
            return StepResult::Ok(());
        }
        self.renew_now()
    }

    /// Obtain the initial lease or reacquire a stale lease without replaying
    /// initial profile/join mutations or reprinting startup status.
    fn acquire_lease(&mut self) -> StepResult<()> {
        self.client.lease.clear();
        self.lease_live = false;
        self.lease_saw_valid_poll = false;
        self.lease_saw_valid_renew = false;
        let path = if !self.started && self.route == "stdout" {
            "connect?view=orientation"
        } else {
            "connect"
        };
        loop {
            if self.worker.stop.load(Ordering::SeqCst) {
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
            let attempt_started = self.now();
            let res = match self.worker.call(
                "",
                "POST",
                path.to_owned(),
                Some(body.to_string()),
                self.config.request_timeout,
            ) {
                CallOutcome::Stopped => return StepResult::Stopped,
                CallOutcome::Done(r) => r,
            };
            let validated = match res {
                Ok(mut state) => {
                    match validate_connect_response(&mut state, path, self.actor_id.as_deref()) {
                        Ok((lease, actor_id)) => Ok((state, lease, actor_id)),
                        Err(e) => Err(e),
                    }
                }
                Err(e) => Err(e),
            };
            match validated {
                Ok((state, lease, new_actor)) => {
                    if self.actor_id.is_none() {
                        self.actor_id = Some(new_actor);
                    }
                    self.client.lease = lease;
                    self.lease_live = true;
                    self.last_renewed = Instant::now();
                    if !self.started {
                        if self.channel.is_some() {
                            self.started = true;
                            return StepResult::Ok(());
                        }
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
                // A replacement process can arrive before the old lease
                // expires. Leave any live connector in control until release.
                Err(ExchangeError::Http(h))
                    if self.channel.is_some()
                        && h.code == 409
                        && h.recognized
                        && h.msg.starts_with("Already connected") =>
                {
                    if sleep_interruptible(
                        &self.worker.stop,
                        Duration::from_secs(3),
                        self.config.sleep_granularity,
                    ) {
                        return StepResult::Stopped;
                    }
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
                    // `POST /v1/connect?view=orientation` commits join replacement before
                    // collecting task orientation (which re-checks auth), so a typed 401
                    // can arrive after the destructive replacement already persisted.
                    if path == "connect?view=orientation"
                        && matches!(&e, ExchangeError::Http(h) if h.code == 401)
                    {
                        return StepResult::Fatal(anyhow::anyhow!(
                            "Outcome unknown: {e}. The ting replacement may already have committed before orientation finished. After restoring credentials, check joined tings with ting status, then run ting connect without a ting list if they are already right."
                        ));
                    }
                    if e.may_have_acted() {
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
        let val = match self.lease_exchange("POST", "connection/delivered", Some(&body), true) {
            StepResult::Ok(Ok(v)) => v,
            StepResult::Ok(Err(e)) => {
                self.client.emit_warnings(e.warnings());
                return StepResult::Fatal(e.into_anyhow());
            }
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        };
        if let Err(e) = validate_delivered_response(&val, through) {
            // Do NOT clear `handed_off_through` or `pending_native_ack` on invalid confirmation.
            return StepResult::Fatal(e.into_anyhow());
        }
        self.pending_native_ack = None;
        self.handed_off_through = None;
        self.lease_saw_valid_poll = true;
        self.maybe_disarm_stale_flap();
        StepResult::Ok(())
    }

    fn deliver_native_with_retry(&mut self, page: &Value) -> StepResult<()> {
        let mut delay_tenths = 0u64;
        loop {
            if self.worker.stop.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            if delay_tenths > 0 {
                if sleep_interruptible(
                    &self.worker.stop,
                    Duration::from_millis(delay_tenths * 100),
                    self.config.sleep_granularity,
                ) {
                    return StepResult::Stopped;
                }
                // Verify the lease is still valid before retrying delivery on an invalidated offer.
                match self.renew_now() {
                    StepResult::Ok(()) => {}
                    other => return other,
                }
            }
            let result = match &mut self.channel {
                Some(channel) => channel.deliver(&self.client, page, !self.native_oriented),
                None => deliver_native(&self.client, &self.route, page, self.once),
            };
            match result {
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

        let raw_page = match self.lease_exchange("GET", &path, None, true) {
            StepResult::Ok(Ok(v)) => {
                self.pending_request = None;
                v
            }
            StepResult::Ok(Err(e)) => {
                self.client.emit_warnings(e.warnings());
                return StepResult::Fatal(e.into_anyhow());
            }
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        };

        let validated = match validate_native_page(raw_page, &path, self.once) {
            Ok(Some(p)) => p,
            Ok(None) => {
                if reconciling_once {
                    // Durable cursor already reached the previously printed bound.
                    self.handed_off_through = None;
                    return StepResult::Ok(true);
                }
                self.handed_off_through = None;
                self.lease_saw_valid_poll = true;
                self.maybe_disarm_stale_flap();
                let action = self.outage.on_events_success(self.now());
                self.emit_notice(action);
                return StepResult::Ok(false);
            }
            Err(e) => return StepResult::Fatal(e.into_anyhow()),
        };

        // Skip the second harness call ONLY for a server-marked exact re-offer
        // matching the bound this process already handed off for this actor.
        if validated.reoffered
            && let Some(bound) = validated.through
            && Some(bound) == self.handed_off_through
        {
            self.brief_resume = validated.brief_resume;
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

        match self.deliver_native_with_retry(&validated.raw) {
            StepResult::Ok(()) => {}
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        }

        // Record continuation and handoff proof ONLY after successful harness handoff.
        // Replace with None when a legacy server omits brief_resume.
        self.native_oriented = true;
        self.brief_resume = validated.brief_resume;
        if let Some(bound) = validated.through {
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
        self.lease_saw_valid_poll = true;
        self.maybe_disarm_stale_flap();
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
        let res = match self.lease_exchange("GET", &path, None, true) {
            StepResult::Ok(r) => r,
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        };
        match res {
            Ok(full) => match validate_inline_body(full, &path, mid) {
                Ok(body) => {
                    row["body"] = body;
                    StepResult::Ok(row)
                }
                Err(e) => StepResult::Fatal(e.into_anyhow()),
            },
            // Only recognized per-row unavailability (non-auth 403/404) becomes body_error;
            // fatal auth, closed identity, malformed JSON, and protocol faults abort.
            Err(e)
                if !e.is_fatal_auth()
                    && matches!(
                        &e,
                        ExchangeError::Http(h) if h.recognized && matches!(h.code, 403 | 404)
                    ) =>
            {
                self.client.emit_warnings(e.warnings());
                row["body_error"] = json!(e.to_string());
                StepResult::Ok(row)
            }
            Err(e) => {
                self.client.emit_warnings(e.warnings());
                StepResult::Fatal(e.into_anyhow())
            }
        }
    }

    fn poll_raw_once(&mut self) -> StepResult<()> {
        let ack = self.pending_raw_ack;
        let (method, body) = match ack {
            Some(through) => ("POST", Some(json!({"through": through}).to_string())),
            None => ("GET", None),
        };
        let path = "connection/events?wait=1";
        let raw_page = match self.lease_exchange(method, path, body.as_deref(), true) {
            StepResult::Ok(Ok(v)) => v,
            StepResult::Ok(Err(e)) => {
                self.client.emit_warnings(e.warnings());
                return StepResult::Fatal(e.into_anyhow());
            }
            StepResult::StaleLease => return StepResult::StaleLease,
            StepResult::Stopped => return StepResult::Stopped,
            StepResult::OutputClosed => return StepResult::OutputClosed,
            StepResult::Fatal(e) => return StepResult::Fatal(e),
        };

        let validated = match validate_raw_page(raw_page, method, path) {
            Ok(opt) => opt,
            Err(e) => return StepResult::Fatal(e.into_anyhow()),
        };

        // Only clear the previous raw ack after validating the server's response.
        self.pending_raw_ack = None;

        let Some(page) = validated else {
            self.lease_saw_valid_poll = true;
            self.maybe_disarm_stale_flap();
            let action = self.outage.on_events_success(self.now());
            self.emit_notice(action);
            return StepResult::Ok(());
        };

        if ack.is_some() {
            self.lease_saw_valid_poll = true;
            self.maybe_disarm_stale_flap();
        }

        let mut flushed_new = false;
        for event in &page.rows {
            if self.worker.stop.load(Ordering::SeqCst) {
                return StepResult::Stopped;
            }
            let ord = event["ordinal"].as_i64().unwrap();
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
                    flushed_new = true;
                }
                Err(e) => {
                    eprintln!("Output closed: {e}. Reconnect to resume delivery.");
                    return StepResult::OutputClosed;
                }
            }
        }
        // Every row in this page is flushed (or already flushed earlier in this process);
        // acknowledge through the exact bound offered on this generation.
        self.pending_raw_ack = Some(page.offered_bound);
        if ack.is_some() || flushed_new {
            let action = self.outage.on_events_success(self.now());
            self.emit_notice(action);
        }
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
            if self.worker.stop.load(Ordering::SeqCst) {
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
        let stopped = self.worker.stop.load(Ordering::SeqCst);
        if cleanup_ok || self.channel.is_some() {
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
    body: Value,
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
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    ctrlc::set_handler(move || {
        stop.store(true, Ordering::SeqCst);
        STOP.store(true, Ordering::SeqCst)
    })?;
    run_connector(
        client,
        ConnectorOptions {
            tings,
            body,
            route,
            bodies,
            structured,
            cancel,
            channel: None,
        },
    )
}

struct ConnectorOptions {
    tings: Vec<String>,
    body: Value,
    route: String,
    bodies: bool,
    structured: bool,
    cancel: Arc<AtomicBool>,
    channel: Option<Box<dyn Handoff>>,
}

pub fn connect_channel(
    client: Client,
    cancel: Arc<AtomicBool>,
    channel: Box<dyn Handoff>,
) -> Result<()> {
    let route = client.harness.clone();
    run_connector(
        client,
        ConnectorOptions {
            tings: Vec::new(),
            body: json!({}),
            route,
            bodies: false,
            structured: false,
            cancel,
            channel: Some(channel),
        },
    )
}

fn run_connector(client: Client, options: ConnectorOptions) -> Result<()> {
    let ConnectorOptions {
        tings,
        mut body,
        route,
        bodies,
        structured,
        cancel,
        channel,
    } = options;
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
    let worker = TransportWorker::new(&client, config.sleep_granularity, cancel);
    let connector = Connector {
        channel,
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
        stale_flap_armed: false,
        lease_saw_valid_poll: false,
        lease_saw_valid_renew: false,
    };
    connector.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validators_reject_malformed_success_shapes() {
        // Connect response
        let mut missing_lease = json!({"actor_id": "iam-abcde"});
        let err = validate_connect_response(&mut missing_lease, "connect", None).unwrap_err();
        assert!(!err.is_transient());
        assert!(err.may_have_acted());
        assert!(err.to_string().contains("POST /v1/connect"));

        let mut wrong_actor = json!({"lease": "l1", "actor_id": "secret-actor-leak"});
        let wrong_actor_err =
            validate_connect_response(&mut wrong_actor, "connect", Some("iam-abcde")).unwrap_err();
        assert!(!wrong_actor_err.to_string().contains("secret-actor-leak"));

        let mut good_connect = json!({"lease": "l1", "actor_id": "iam-abcde"});
        assert_eq!(
            validate_connect_response(&mut good_connect, "connect", Some("iam-abcde")).unwrap(),
            ("l1".to_owned(), "iam-abcde".to_owned())
        );
        assert!(good_connect.get("lease").is_none());

        // Renew response
        assert!(validate_renew_response(&Value::Null, Some("iam-abcde")).is_err());
        let bad_renew_actor = validate_renew_response(
            &json!({"actor_id": "secret-renew-leak", "connected": true}),
            Some("iam-abcde"),
        )
        .unwrap_err();
        assert!(!bad_renew_actor.to_string().contains("secret-renew-leak"));
        assert!(
            validate_renew_response(
                &json!({"actor_id": "iam-abcde", "connected": false}),
                Some("iam-abcde")
            )
            .is_err()
        );
        assert!(
            validate_renew_response(
                &json!({"actor_id": "iam-abcde", "connected": true}),
                Some("iam-abcde")
            )
            .is_ok()
        );

        // Delivered response
        assert!(validate_delivered_response(&Value::Null, 5).is_err());
        assert!(validate_delivered_response(&json!({}), 5).is_err());
        assert!(validate_delivered_response(&json!({"delivered": 4}), 5).is_err());
        assert_eq!(
            validate_delivered_response(&json!({"delivered": 5}), 5).unwrap(),
            5
        );
        assert_eq!(
            validate_delivered_response(&json!({"delivered": 7}), 5).unwrap(),
            7
        );

        // Native brief page
        assert!(
            validate_native_page(Value::Null, "connection/events?view=brief", false)
                .unwrap()
                .is_none()
        );
        for bad in [
            json!({}),
            json!({"id": "msg_ting_abc123"}),
            json!({"id": "", "text": "hi"}),
            json!({"id": "invalid_secret_id", "text": "hi"}),
            json!({"id": "msg_1", "text": "hi"}),
            json!({"id": "msg_ting_", "text": "hi"}),
            json!({"id": "msg_ting_bad/id!", "text": "hi"}),
            json!({"id": "msg_ting_abc123", "text": "hi", "through": 0}),
            json!({"id": "msg_ting_abc123", "text": "hi", "through": -2}),
            json!({"id": "msg_ting_abc123", "text": "hi", "reoffered": true}),
            json!({"id": "msg_ting_abc123", "text": "hi", "reoffered": "yes", "through": 1}),
            json!({"id": "msg_ting_abc123", "text": "hi", "brief_resume": "bad"}),
        ] {
            let err = validate_native_page(bad.clone(), "connection/events?view=brief", false)
                .unwrap_err();
            assert!(
                !err.to_string().contains("invalid_secret_id")
                    && !err.to_string().contains("msg_ting_bad/id!"),
                "validator must not echo untrusted brief id: {err}"
            );
        }
        // once=true requires positive through
        assert!(
            validate_native_page(
                json!({"id": "msg_ting_abc123", "text": "hi"}),
                "connection/events?view=brief",
                true
            )
            .is_err()
        );
        // Legacy omitted brief_resume is allowed (with realistic msg_ting_ ID)
        let legacy = validate_native_page(
            json!({"id": "msg_ting_legacy0123456789abcd", "text": "hi", "through": 3}),
            "connection/events?view=brief",
            false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(legacy.through, Some(3));
        assert!(legacy.brief_resume.is_none());

        // Raw events page
        assert!(
            validate_raw_page(Value::Null, "GET", "connection/events?wait=1")
                .unwrap()
                .is_none()
        );
        for bad in [
            json!({}),
            json!({"events": [], "next": 5}),
            json!({"events": [{"ordinal": 0}], "next": 0}),
            json!({"events": [{"ordinal": 2}, {"ordinal": 2}], "next": 2}),
            json!({"events": [{"ordinal": 2}, {"ordinal": 1}], "next": 1}),
            json!({"events": [{"ordinal": 1}], "next": 2}),
        ] {
            assert!(
                validate_raw_page(bad.clone(), "GET", "connection/events?wait=1").is_err(),
                "expected invalid raw page for {bad}"
            );
        }
        let good_raw = validate_raw_page(
            json!({"events": [{"ordinal": 1}, {"ordinal": 2}], "next": 2}),
            "GET",
            "connection/events?wait=1",
        )
        .unwrap()
        .unwrap();
        assert_eq!(good_raw.offered_bound, 2);
        assert_eq!(good_raw.rows.len(), 2);

        // Inline body response
        assert!(validate_inline_body(Value::Null, "tings/t-1/events/m-1", "m-1").is_err());
        assert!(
            validate_inline_body(
                json!({"id": "m-2", "body": "x"}),
                "tings/t-1/events/m-1",
                "m-1"
            )
            .is_err()
        );
        assert!(
            validate_inline_body(
                json!({"id": "m-1", "body": 123}),
                "tings/t-1/events/m-1",
                "m-1"
            )
            .is_err()
        );
        assert_eq!(
            validate_inline_body(
                json!({"id": "m-1", "body": "hello"}),
                "tings/t-1/events/m-1",
                "m-1"
            )
            .unwrap(),
            json!("hello")
        );
    }
}
