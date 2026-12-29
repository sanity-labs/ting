use super::*;
use std::{
    env,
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
    if let Some(to) = v["to"]
        .as_array()
        .filter(|t| t.len() > 1 || (!t.is_empty() && v["resources"].is_array()))
    {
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
pub fn render(batch: &Value) -> String {
    let mut out = batch["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(summary)
        .collect::<Vec<_>>()
        .join("\n\n");
    let uu = text(&batch["space"]);
    let bid = text(&batch["batch_id"]);
    if part(uu).is_ok() && part(bid).is_ok() {
        out += &format!("\nMark read  nuum feed ack {bid}")
    }
    out
}
fn stream(batch: &Value) -> Result<()> {
    let rows = batch["events"].as_array().context("Missing events")?;
    let mut out = io::stdout().lock();
    for (i, row) in rows.iter().enumerate() {
        let mut event = row.clone();
        event["end_of_batch"] = json!(i + 1 == rows.len());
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

#[cfg(unix)]
fn claude(message: &str) -> Result<()> {
    let path =
        env::var_os("CLAUDE_CODE_MESSAGING_SOCKET").context("Claude inbox socket unavailable")?;
    let token = env::var("CLAUDE_CODE_MESSAGING_TOKEN").context("Claude messaging is disabled")?;
    let mut socket = std::os::unix::net::UnixStream::connect(path)?;
    socket.set_write_timeout(Some(Duration::from_secs(3)))?;
    writeln!(socket, "{}", json!({"type":"auth","token":token}))?;
    writeln!(
        socket,
        "{}",
        json!({"type":"user","message":{"role":"user","content":message}})
    )?;
    Ok(())
}
#[cfg(not(unix))]
fn claude(_: &str) -> Result<()> {
    bail!("Claude inbox requires Unix domain sockets")
}

fn opencode(sid: &str, batch: &Value, notice: &str, allow_fallback: bool) -> Result<bool> {
    part(sid)?;
    let base = format!("/api/session/{sid}");
    let found = run("opencode", &["service", "status"]).and_then(|url| {
        ensure!(url.trim().starts_with("http"), "No shared OpenCode service");
        run("opencode", &["api", "GET", &base])
    });
    let reply = match found {
        Ok(reply) => reply,
        Err(_) if allow_fallback => {
            println!("{notice}\nRun nuum connect again to resume delivery.");
            io::stdout().flush()?;
            return Ok(true);
        }
        Err(e) => return Err(e),
    };
    let current: Value = serde_json::from_str(&reply)?;
    ensure!(current["data"]["id"] == sid, "OpenCode session mismatch");
    let msg = format!("msg_nuum_{}", part(text(&batch["batch_id"]))?);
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
fn deliver(client: &Client, route: &str, batch: &Value, fallback: bool) -> Result<bool> {
    if route == "stdout" {
        stream(batch)?;
        return Ok(false);
    }
    let notice = render(batch);
    match route {
        "claude" => claude(&notice)?,
        "codex" => {
            run(
                "codex",
                &["queue", "--thread", &client.external, "--message", &notice],
            )?;
        }
        "opencode" => return opencode(&client.external, batch, &notice, fallback),
        _ => bail!("Unknown route"),
    }
    Ok(false)
}
fn listen(client: &Client, route: &str) -> Result<()> {
    let mut renewed = Instant::now();
    while !STOP.load(Ordering::Relaxed) {
        if renewed.elapsed() >= Duration::from_secs(10) {
            client.call("POST", "connection/renew", json!({}))?;
            renewed = Instant::now();
        }
        let batch = client.call("GET", "connection/events?wait=1", Value::Null)?;
        if batch.is_null() {
            continue;
        }
        for attempt in 0..3 {
            if STOP.load(Ordering::Relaxed) {
                return Ok(());
            }
            if attempt > 0 {
                thread::sleep(Duration::from_millis(300 * attempt));
                let state = client.call("POST", "connection/renew", json!({}))?;
                renewed = Instant::now();
                if !state["joined"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|r| r["id"] == batch["space"]))
                {
                    break;
                }
            }
            match deliver(client, route, &batch, attempt == 0) {
                Ok(true) => return Ok(()),
                Ok(false) => break,
                Err(e) => {
                    eprintln!(
                        "{route} delivery failed: {e}. Batch remains unread. Use nuum feed poll --space {}",
                        safe(&batch["space"])
                    );
                    if route == "stdout" {
                        return Ok(());
                    }
                }
            }
        }
    }
    Ok(())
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
                match listen(&client, &route) {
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
