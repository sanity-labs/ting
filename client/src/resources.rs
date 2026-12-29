use super::*;
use nuum_skills::resources::{Action, History, Subscription, qualifier, render};
use std::io::Write;

pub fn space(c: &Client, explicit: Option<&str>) -> Result<String> {
    if let Some(s) = explicit {
        return Ok(part(s)?.into());
    }
    if let Ok(s) = std::env::var("NUUM_SPACE") {
        return Ok(part(&s)?.into());
    }
    let status = c.call("GET", "status?view=joins", Value::Null)?;
    let spaces = status["joined"].as_array().context("Expected space list")?;
    ensure!(
        spaces.len() == 1,
        "Select one space with NUUM_SPACE or a qualified reference (uu12345:/path)"
    );
    Ok(part(text(&spaces[0]["id"]))?.into())
}
pub fn subscribe(c: &Client, op: Subscription) -> Result<Value> {
    let explicit = match &op {
        Subscription::Subscribe { target, .. } => qualifier(target),
        Subscription::Unsubscribe { id } => id.split_once('.').map(|p| p.0),
    };
    let uu = space(c, explicit)?;
    c.send(&format!("spaces/{uu}/subscriptions"), json!(op), &key())
}
pub fn action(c: &Client, mut op: Action, json: bool) -> Result<()> {
    if let Action::Workflow {
        query: nuum_skills::workflow::Workflow::Create { content, .. },
    } = &mut op
        && !io::stdin().is_terminal()
    {
        io::stdin()
            .take(65537)
            .read_to_string(content)
            .context("Expected UTF-8 workflow file")?;
        ensure!(
            content.len() <= 65536,
            "Workflow file exceeds 65536 bytes. Use nuum cp and then nuum workflow start."
        );
    }
    let explicit = match &op {
        Action::History {
            query: Some(History::Current { space }),
            ..
        } => space.as_deref(),
        _ => op.target().and_then(qualifier),
    };
    let uu = space(c, explicit)?;
    let v = c.send(&format!("spaces/{uu}/resources"), json!(op), &key())?;
    if json {
        println!("{v}")
    } else {
        print!("{}", render(&v))
    }
    Ok(())
}
pub fn exec(
    c: &Client,
    uu: Option<String>,
    script: Option<String>,
    read_only: bool,
    message: Option<String>,
    request: Option<String>,
    json: bool,
) -> Result<()> {
    let uu = space(c, uu.as_deref())?;
    let script = body_input(script)?.context("Supply a script or pipe it to nuum exec")?;
    let request = request.unwrap_or_else(key);
    let reply = c
        .send(
            &format!("spaces/{uu}/exec"),
            json!({"script":script,"read_only":read_only,"message":message}),
            part(&request)?,
        )
        .with_context(|| format!("Execution failed (request {request})"))?;
    if json {
        println!("{reply}")
    } else {
        io::stdout().write_all(text(&reply["stdout"]).as_bytes())?;
        io::stderr().write_all(text(&reply["stderr"]).as_bytes())?;
    }
    let status = reply["exit_code"].as_i64().context("Expected exit code")?;
    if status != 0 {
        io::stdout().flush()?;
        std::process::exit(status.clamp(1, 255) as i32)
    }
    Ok(())
}
pub fn endpoint(c: &Client, s: &str) -> Result<Option<(String, String)>> {
    if let Some(rest) = s.strip_prefix(":/") {
        return Ok(Some((space(c, None)?, format!("/{rest}"))));
    }
    if let Some(uu) = qualifier(s) {
        let path = &s[uu.len() + 1..];
        ensure!(path.starts_with('/'), "Use {uu}:/path");
        return Ok(Some((uu.into(), path.into())));
    }
    ensure!(
        !s.split('/').next().unwrap_or_default().contains(':'),
        "Invalid space. Prefix local names with ./"
    );
    Ok(None)
}
