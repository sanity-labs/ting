use super::*;
use std::io::Write;
use ting_skills::resources::{Action, Subscription, qualifier, render};

pub fn select<'a>(c: &Client, explicit: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let mut ids = explicit.into_iter();
    if let Some(id) = ids.next() {
        ensure!(ids.all(|other| other == id), "Conflicting ting selectors");
        return Ok(checked_ting(id)?.into());
    }
    if let Ok(id) = std::env::var("TING_IN") {
        checked_ting(&id)?;
        return Ok(id);
    }
    let status = c.call("GET", "status?view=joins", Value::Null)?;
    let tings = status["joined"].as_array().context("Expected ting list")?;
    match tings.as_slice() {
        [only] => Ok(checked_ting(text(&only["id"]))?.into()),
        [] => bail!(
            "No tings joined. Use ting list and ting join <ID>, then select one with --in <ID> or TING_IN."
        ),
        _ => {
            let mut hint = String::from(
                "Select one ting with --in <ID>, TING_IN or a qualified reference (t-12345:/path). Joined tings",
            );
            for item in tings {
                hint.push_str(&format!(
                    "\n  {}  {}",
                    safe(&item["id"]),
                    safe(&item["title"])
                ));
            }
            bail!(hint)
        }
    }
}

pub fn subscribe(c: &Client, scope: Option<&str>, op: Subscription) -> Result<Value> {
    let explicit = match &op {
        Subscription::Subscribe { target, .. } => qualifier(target),
        Subscription::Unsubscribe { id } => id.split_once('.').map(|p| p.0),
    };
    let ting_id = select(c, scope.into_iter().chain(explicit))?;
    c.send(&format!("tings/{ting_id}/subscriptions"), json!(op), &key())
}
pub fn action(c: &Client, scope: Option<&str>, mut op: Action, json: bool) -> Result<()> {
    let target = op.target().and_then(qualifier);
    let dest = match &op {
        Action::Restore { dest, .. } => dest.as_deref().and_then(qualifier),
        _ => None,
    };
    let ting_id = select(c, scope.into_iter().chain(target).chain(dest))?;
    if let Action::Workflow {
        query: ting_skills::workflow::Workflow::Create { content, .. },
    } = &mut op
        && !io::stdin().is_terminal()
    {
        io::stdin()
            .take(65537)
            .read_to_string(content)
            .context("Expected UTF-8 workflow file")?;
        ensure!(
            content.len() <= 65536,
            "Workflow file exceeds 65536 bytes. Use ting cp and then ting workflow start."
        );
    }
    let v = c.send(&format!("tings/{ting_id}/resources"), json!(op), &key())?;
    if json {
        println!("{v}")
    } else {
        print!("{}", render(&v))
    }
    Ok(())
}
pub fn exec(
    c: &Client,
    ting_id: Option<String>,
    script: Option<String>,
    read_only: bool,
    message: Option<String>,
    request: Option<String>,
    json: bool,
) -> Result<()> {
    let ting_id = select(c, ting_id.as_deref())?;
    let script = body_input(script)?.context("Supply a script or pipe it to ting exec")?;
    let request = request.unwrap_or_else(key);
    let reply = c
        .send(
            &format!("tings/{ting_id}/exec"),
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
