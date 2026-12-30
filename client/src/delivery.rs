use super::*;
#[cfg(unix)]
use std::{env, io::BufRead, os::unix::net::UnixStream};
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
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
// With --bodies, fetch what the summary omits. A failed read is reported in the
// line itself, because the connector must keep streaming.
fn inline_body(client: &Client, event: &Value) -> Value {
    let mut event = event.clone();
    if event["has_body"] != true {
        return event;
    }
    let read = qualified(text(&event["reference"])).and_then(|(ting, mid)| {
        client.call("GET", &format!("tings/{ting}/events/{mid}"), Value::Null)
    });
    match read {
        Ok(full) => event["body"] = full["body"].clone(),
        Err(e) => event["body_error"] = json!(e.to_string()),
    }
    event
}
fn stream(client: &Client, page: &Value, bodies: bool) -> Result<()> {
    let rows = page["events"].as_array().context("Missing events")?;
    let mut out = io::stdout().lock();
    for event in rows {
        if bodies {
            writeln!(out, "{}", inline_body(client, event))?;
        } else {
            writeln!(out, "{event}")?;
        }
        out.flush()?;
    }
    Ok(())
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
    let (tx, rx) = std::sync::mpsc::channel();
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
        eprintln!(
            "Private OpenCode. Waiting for activity before exiting. Use ting status for orientation."
        );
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

fn deliver(client: &Client, route: &str, page: &Value, once: bool, bodies: bool) -> Result<()> {
    if route == "stdout" {
        return stream(client, page, bodies);
    }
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

fn retryable(e: &anyhow::Error) -> bool {
    e.downcast_ref::<http::HttpError>()
        .is_none_or(|e| e.code >= 500)
}

// A lost response must retry the same operation under this lease before
// reconnecting. Never hand off a second time just to retry confirmation.
fn exchange(client: &Client, method: &str, path: &str, body: Value) -> Result<Value> {
    for delay in [200, 500, 1000] {
        match client.call(method, path, body.clone()) {
            Err(e) if retryable(&e) => thread::sleep(Duration::from_millis(delay)),
            result => return result,
        }
    }
    client.call(method, path, body)
}

fn listen(client: &Client, route: &str, bodies: bool) -> Result<()> {
    let mut renewed = Instant::now();
    let native = route != "stdout";
    let once = route == "opencode" && private_opencode(&client.external)?;
    let mut initial = true;
    let mut delivered = None;
    loop {
        if STOP.load(Ordering::Relaxed) {
            if let Some(through) = delivered {
                client.call("POST", "connection/delivered", json!({"through":through}))?;
            }
            return Ok(());
        }
        if renewed.elapsed() >= Duration::from_secs(10) {
            client.call("POST", "connection/renew", json!({}))?;
            renewed = Instant::now();
        }
        let path = if native {
            let wait = if initial && !once { 0 } else { 1 };
            format!(
                "connection/events?view=brief&wait={wait}&once={once}&request={}",
                key()
            )
        } else {
            "connection/events?wait=1".to_owned()
        };
        initial = false;
        let page = match delivered.take() {
            Some(through) => client.call("POST", &path, json!({"through":through}))?,
            None if native => exchange(client, "GET", &path, Value::Null)?,
            None => client.call("GET", &path, Value::Null)?,
        };
        if page.is_null() {
            continue;
        }
        let through = if native {
            page["through"].as_i64()
        } else {
            Some(page["next"].as_i64().context("Missing feed ordinal")?)
        };
        ensure!(
            !once || through.is_some(),
            "Expected activity for one-shot delivery"
        );
        let mut delay = 0;
        loop {
            if STOP.load(Ordering::Relaxed) {
                return Ok(());
            }
            if delay > 0 {
                for _ in 0..delay {
                    thread::sleep(Duration::from_millis(100));
                    if STOP.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                }
                client.call("POST", "connection/renew", json!({}))?;
                renewed = Instant::now();
            }
            match deliver(client, route, &page, once, bodies) {
                Ok(()) => break,
                Err(e)
                    if route == "stdout"
                        || e.downcast_ref::<io::Error>().is_some_and(|err| {
                            err.kind() == io::ErrorKind::BrokenPipe && route == "opencode"
                        }) =>
                {
                    eprintln!("Output closed: {e}. Reconnect to resume delivery.");
                    return Ok(());
                }
                Err(e) => {
                    delay = (delay * 2).clamp(3, 100);
                    eprintln!(
                        "{route} delivery failed: {e}. Retrying in {} ms",
                        delay * 100
                    );
                }
            }
        }
        if native {
            if let Some(through) = through {
                exchange(
                    client,
                    "POST",
                    "connection/delivered",
                    json!({"through":through}),
                )?;
            }
            if once {
                return Ok(());
            }
        } else {
            delivered = through;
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
pub fn connect(
    mut client: Client,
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
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    body["instance"] = json!(key());
    body["route"] = json!(route);
    if !tings.is_empty() {
        body["tings"] = json!(tings)
    }
    let mut delay = 1;
    let mut started = false;
    while !STOP.load(Ordering::Relaxed) {
        let res = client.call(
            "POST",
            if route == "stdout" {
                "connect?view=orientation"
            } else {
                "connect"
            },
            body.clone(),
        );
        let failure = match res {
            Ok(mut state) => {
                client.lease = state
                    .as_object_mut()
                    .and_then(|m| m.remove("lease"))
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .context("Missing lease")?;
                if structured {
                    eprintln!("{state}")
                } else {
                    eprintln!("{}\nDelivery     {route}", status(&state))
                }
                // Reconnect from the server snapshot. Replaying original CLI
                // arguments would undo later joins, leaves or profile changes.
                body = json!({"instance":body["instance"],"route":route});
                delay = 1;
                started = true;
                match listen(&client, &route, bodies) {
                    Ok(()) => {
                        let _ = client.call("DELETE", "connection", Value::Null);
                        return Ok(());
                    }
                    Err(e) => e,
                }
            }
            Err(e) => e,
        };
        if !started
            || failure
                .downcast_ref::<http::HttpError>()
                .is_some_and(|e| e.code < 500 && e.kind != "stale_lease")
        {
            return Err(failure);
        }
        eprintln!("Connection interrupted: {failure}. Retrying in {delay}s");
        for _ in 0..delay * 10 {
            if STOP.load(Ordering::Relaxed) {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(100));
        }
        delay = (delay * 2).min(15);
    }
    Ok(())
}
