use super::*;
use std::io::Write;
use ting_skills::resources::{Action, Subscription, qualifier, render};

// Only mixed selectors and multi-request copies need the ID before dispatch.
pub fn canonical(c: &Client, name: &str) -> Result<String> {
    if ting_skills::resources::is_ting_id(name) {
        return Ok(name.into());
    }
    let row = c.call("GET", &ting_path(name)?, Value::Null)?;
    Ok(row["id"].as_str().context("Expected ting ID")?.into())
}

pub fn select<'a>(c: &Client, explicit: impl IntoIterator<Item = &'a str>) -> Result<String> {
    let mut ids = explicit.into_iter();
    if let Some(id) = ids.next() {
        let mut selected = checked_ting(id)?.to_owned();
        for other in ids.filter(|s| *s != id) {
            selected = canonical(c, &selected)?;
            ensure!(
                canonical(c, other)? == selected,
                "Conflicting ting selectors"
            );
        }
        return Ok(selected);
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
            "No tings joined. Use ting list and ting join <ID>, then select one with --in <TING> or TING_IN."
        ),
        _ => {
            let mut hint = String::from(
                "Select one ting with --in <TING>, TING_IN or a qualified reference (t-12345:/path). Joined tings",
            );
            for item in tings {
                hint.push_str(&format!("\n  {}  {}", handle(item), safe(&item["title"])));
            }
            bail!(hint)
        }
    }
}

pub fn subscribe(c: &Client, scope: Option<&str>, op: Subscription) -> Result<Value> {
    let explicit = match &op {
        Subscription::Subscribe { target, .. } => qualifier(target),
        Subscription::Unsubscribe { id } => id
            .split_once('.')
            .map(|p| p.0)
            .filter(|p| !p.starts_with('/')),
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
    let flag = match &op {
        Action::Flag {
            target,
            name,
            clear,
        } => Some((target.clone(), name.clone(), *clear)),
        _ => None,
    };
    let scripts = matches!(op, Action::Scripts { command: None });
    let is_meta = matches!(op, Action::Meta { .. });
    let workflow_list = matches!(
        op,
        Action::Workflow {
            query: ting_skills::workflow::Workflow::List { .. }
        }
    );
    let mut v = c.send(&format!("tings/{ting_id}/resources"), json!(op), &key())?;
    if is_meta {
        provenance::attach(c, &mut v)
    }
    if !json && let Some((target, name, clear)) = flag {
        let (target, name) = (ting_skills::escape(&target), ting_skills::escape(&name));
        let path = v["path"].as_str().map_or(target, ting_skills::escape);
        if clear {
            println!("Cleared flag {name} on {path}.")
        } else {
            println!(
                "Flagged {name} on {path} at content revision {}.",
                v["content_revision"]
            )
        }
        return Ok(());
    }
    if !json && scripts && v["items"].as_array().is_some_and(Vec::is_empty) {
        eprintln!("No custom commands. See skill resources.")
    }
    if !json && workflow_list && v["items"].as_array().is_some_and(Vec::is_empty) {
        eprintln!("No active workflows. See skill workflow.")
    }
    if json {
        println!(
            "{}",
            if v["structure"] == "schema" {
                &v["document"]
            } else {
                &v
            }
        )
    } else {
        eprint!("{}", ting_skills::structure::diagnostics(&v));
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
    let result = c.send(
        &format!("tings/{ting_id}/exec"),
        json!({"script":script,"read_only":read_only,"message":message}),
        part(&request)?,
    );
    if let Err(err) = &result
        && !read_only
        && let Some(e) = err.downcast_ref::<http::HttpError>()
        && matches!(
            e.kind.as_str(),
            "structure" | "edit_conflict" | "invalid_input" | "conflict"
        )
        && !text(&e.details["message"]).contains("Request key reused")
    {
        let mut report = e.details.clone();
        report["committed"] = json!(false);
        if report["findings"].is_null() {
            report["findings"] = json!([{"path":"","message":report["message"]}]);
        }
        recover(&mut report, &ting_id, &script, message.as_deref());
        reject(&report, json)
    }
    let mut reply = result.with_context(|| format!("Execution failed (request {request})"))?;
    if !read_only && reply["committed"] == false {
        recover(&mut reply, &ting_id, &script, message.as_deref());
    }
    if json {
        println!("{reply}")
    } else {
        io::stdout().write_all(text(&reply["stdout"]).as_bytes())?;
        io::stderr().write_all(text(&reply["stderr"]).as_bytes())?;
        eprint!("{}", ting_skills::structure::diagnostics(&reply));
        recovery_hint(&reply);
    }
    let status = reply["exit_code"].as_i64().context("Expected exit code")?;
    if status != 0 {
        io::stdout().flush()?;
        std::process::exit(status.clamp(1, 255) as i32)
    }
    Ok(())
}

fn recover(report: &mut Value, ting: &str, script: &str, message: Option<&str>) {
    let path = format!("/tmp/ting-exec-{}.sh", key());
    let save = || -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        if let Err(e) = file
            .write_all(script.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(())
    };
    match save() {
        Ok(()) => {
            let flag = message
                .map(|s| format!(" --message='{}'", s.replace('\'', "'\\''")))
                .unwrap_or_default();
            report["recovery"] =
                json!({"path":path,"command":format!("ting exec --in {ting}{flag} < {path}")});
        }
        Err(e) => report["recovery_error"] = json!(e.to_string()),
    }
}
pub fn reject(report: &Value, json: bool) -> ! {
    if json {
        eprintln!("{report}")
    } else {
        if !text(&report["stdout"]).is_empty() {
            eprintln!("Provisional shell output follows. Staged changes were rolled back.");
        }
        print!("{}", text(&report["stdout"]));
        let _ = io::stdout().flush();
        let stderr = text(&report["stderr"]);
        if !stderr.is_empty() {
            eprintln!("{}", stderr.trim_end())
        }
        eprint!("{}", ting_skills::structure::diagnostics(report));
        recovery_hint(report);
    }
    std::process::exit(1)
}

fn recovery_hint(report: &Value) {
    if let Some(path) = report["recovery"]["path"].as_str() {
        eprintln!(
            "\nOriginal exec script saved to {path}\nFix the script and rerun\n  {}",
            text(&report["recovery"]["command"])
        );
    }
    if let Some(error) = report["recovery_error"].as_str() {
        eprintln!("Could not save original exec script. {error}")
    }
}
