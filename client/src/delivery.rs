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
    let uu = text(&v["space"]);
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
        "Nuum {label} · {} · from {} ({})\nMessage  {}",
        safe(&v["space"]),
        safe(&v["sender_name"]),
        safe(&v["sender"]),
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
        let root = format!("{uu}.{}", text(&v["thread_id"]));
        s += &format!("\nReply to {}", safe(&v["reply_to"]));
        if root != parent {
            s += &format!("\nThread   {}", safe(&json!(root)))
        }
    }
    s += &format!("\nTLDR     {}", v["tldr"]);
    if v["has_body"] == true && v.get("body").is_none() && qualified(reference).is_ok() {
        if let Some(n) = v["ordinal"].as_i64() {
            s += &format!("\nRead more  nuum feed show {n}")
        } else {
            s += &format!("\nRead more  nuum read {reference}")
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
fn stream(page: &Value) -> Result<()> {
    let rows = page["events"].as_array().context("Missing events")?;
    let mut out = io::stdout().lock();
    for event in rows {
        writeln!(out, "{event}")?;
        out.flush()?;
    }
    Ok(())
}

// Read concurrently so verbose harnesses cannot block on a full pipe. Avoid
// inheriting Nuum credentials or echoing potentially sensitive stderr.
fn run(program: &str, args: &[&str]) -> Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .env_remove("NUUM_TOKEN")
        .env_remove("NUUM_ADMIN_TOKEN")
        .env_remove("NUUM_SESSION_ID")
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

// Reuse the same transport ID when retrying a feed range after an uncertain handoff.
fn batch_id(actor: &str, page: &Value) -> Result<String> {
    let first = part(text(&page["events"][0]["id"]))?;
    let last = page["next"].as_i64().context("Missing feed ordinal")?;
    Ok(format!("msg_nuum_{actor}_{first}_{last}"))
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
fn spinor(actor: &str, page: &Value, notice: &str) -> Result<()> {
    let token = env::var("SPINOR_MESSAGING_TOKEN").ok();
    let mut socket = inbox("SPINOR_MESSAGING_SOCKET", token)?;
    socket.set_read_timeout(Some(Duration::from_secs(3)))?;
    let request = json!({
        "jsonrpc": "2.0", "id": 1, "method": "message.send",
        "params": {"request_id": batch_id(actor, page)?, "body": notice}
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

fn opencode(
    sid: &str,
    actor: &str,
    page: &Value,
    notice: &str,
    allow_fallback: bool,
) -> Result<bool> {
    part(sid)?;
    let base = format!("/api/session/{sid}");
    let found = run("opencode", &["service", "status"]).and_then(|url| {
        ensure!(url.trim().starts_with("http"), "No shared OpenCode service");
        run("opencode", &["api", "GET", &base])
    });
    let reply = match found {
        Ok(reply) => reply,
        Err(_) if allow_fallback => {
            let mut out = io::stdout().lock();
            writeln!(out, "{notice}\nRun nuum connect again to resume delivery.")?;
            out.flush()?;
            return Ok(true);
        }
        Err(e) => return Err(e),
    };
    let current: Value = serde_json::from_str(&reply)?;
    ensure!(current["data"]["id"] == sid, "OpenCode session mismatch");
    let msg = batch_id(actor, page)?;
    let payload = json!({"id":msg,"text":notice,"description":"Nuum updates","delivery":"queue","resume":true});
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
    Ok(false)
}
fn deliver(
    client: &Client,
    route: &str,
    actor: &str,
    page: &Value,
    fallback: bool,
) -> Result<bool> {
    if route == "stdout" {
        stream(page)?;
        return Ok(false);
    }
    let notice = render(page);
    match route {
        #[cfg(unix)]
        "claude" => claude(&notice)?,
        #[cfg(unix)]
        "spinor" => spinor(actor, page, &notice)?,
        #[cfg(not(unix))]
        "claude" | "spinor" => bail!("{route} inbox requires Unix domain sockets"),
        "codex" => {
            run(
                "codex",
                &["queue", "--thread", &client.external, "--message", &notice],
            )?;
        }
        "opencode" => return opencode(&client.external, actor, page, &notice, fallback),
        _ => bail!("Unknown route"),
    }
    Ok(false)
}
fn listen(client: &Client, route: &str, actor: &str) -> Result<()> {
    let mut renewed = Instant::now();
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
        let path = "connection/events?wait=1";
        let page = match delivered.take() {
            Some(through) => client.call("POST", path, json!({"through":through}))?,
            None => client.call("GET", path, Value::Null)?,
        };
        if page.is_null() {
            continue;
        }
        let through = page["next"].as_i64().context("Missing feed ordinal")?;
        let mut delay = 0;
        let once = loop {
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
            match deliver(client, route, actor, &page, delay == 0) {
                Ok(once) => break once,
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
        };
        if once {
            client.call("POST", "connection/delivered", json!({"through":through}))?;
            return Ok(());
        }
        delivered = Some(through);
    }
}
pub fn connect(
    mut client: Client,
    spaces: Vec<String>,
    mut body: Value,
    deliver: String,
    structured: bool,
) -> Result<()> {
    let route = match deliver.as_str() {
        "auto" if client.harness.is_empty() => "stdout".to_string(),
        "auto" => client.harness.clone(),
        _ => deliver,
    };
    ensure!(
        route == "stdout" || route == client.harness,
        "Native delivery requires a matching harness session"
    );
    ctrlc::set_handler(|| STOP.store(true, Ordering::Relaxed))?;
    body["instance"] = json!(key());
    body["route"] = json!(route);
    if !spaces.is_empty() {
        body["spaces"] = json!(spaces)
    }
    let mut delay = 1;
    let mut started = false;
    while !STOP.load(Ordering::Relaxed) {
        let res = client.call("POST", "connect", body.clone());
        let failure = match res {
            Ok(mut state) => {
                client.lease = state
                    .as_object_mut()
                    .and_then(|m| m.remove("lease"))
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .context("Missing lease")?;
                if let Some(identity) = state.as_object_mut().and_then(|m| m.remove("identity")) {
                    state.as_object_mut().unwrap().remove("session");
                    client.identity = text(&identity).to_owned();
                    eprintln!("NUUM_IDENTITY={}", client.identity);
                }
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
                match listen(&client, &route, part(text(&state["actor_id"]))?) {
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
