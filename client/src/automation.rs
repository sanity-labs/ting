use super::*;
use std::io::Write;
use ting_skills::automation::Automation;

pub fn run(c: &Client, ting: Option<String>, mut action: Automation, json: bool) -> Result<()> {
    let ting = resources::select(c, ting.as_deref())?;
    let endpoint = format!("tings/{ting}/automation");
    let replay = retry::automation_replay(&action);
    loop {
        let v = match replay {
            retry::ReplayClass::SafeRead => c.call_read("POST", &endpoint, json!(action))?,
            retry::ReplayClass::None => c.call("POST", &endpoint, json!(action))?,
            other => {
                let body = json!(action).to_string();
                let op_name = automation_op_name(&action);
                let validate_shape = |v: &Value| retry::require_automation_write_result(&action, v);
                let res = c.call_write(
                    "POST",
                    &endpoint,
                    Some(&body),
                    None,
                    other,
                    op_name,
                    "Check with ting automation status, list, or runs before applying again.",
                    retry::ResponseValidation::always(&validate_shape),
                );
                match res {
                    Ok(v) => v,
                    Err(e) => {
                        if matches!(action, Automation::Test { apply: true, .. })
                            && e.downcast_ref::<http::HttpError>()
                                .is_some_and(|h| h.code == 401 || h.code == 403)
                        {
                            let ting_clean = ting_skills::escape(&ting);
                            return Err(e.context(format!(
                                "Note: automation test --apply in {ting_clean} may already have run and committed handler effects before access was rechecked. After restoring access, inspect ting automation runs --in {ting_clean} and resources."
                            )));
                        }
                        return Err(e);
                    }
                }
            }
        };
        if let Automation::Logs {
            follow,
            after,
            since,
            ..
        } = &mut action
        {
            let lines = v["items"].as_array().context("Expected log records")?;
            for row in lines {
                if json {
                    println!("{row}")
                } else {
                    println!(
                        "{}  {}  {}.{}  {}  {}",
                        row["at"],
                        safe(&row["run"]),
                        safe(&row["name"]),
                        safe(&row["handler"]),
                        safe(&row["stream"]),
                        safe(&row["text"])
                    )
                }
            }
            io::stdout().flush()?;
            if !*follow {
                return Ok(());
            }
            *after = Some(v["next"].as_i64().context("Expected a log position")?);
            *since = None;
            if lines.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(250))
            }
        } else {
            if json {
                println!("{v}")
            } else if let Automation::Enable { .. } | Automation::Disable { .. } = &action {
                definition(&v)
            } else if let Automation::Test { .. } = &action {
                test(&v)
            } else if let Some(rows) = v["items"].as_array() {
                if v["engine"].is_object() {
                    state(&v["engine"])
                }
                for r in rows {
                    if r["run"].is_string() {
                        println!(
                            "{}  {}  → {}.{} ({}) → {}  {}",
                            safe(&r["cause"]),
                            safe(&r["type"]),
                            safe(&r["name"]),
                            safe(&r["handler"]),
                            safe(&r["run"]),
                            safe(&r["effect_type"]),
                            safe(&r["effect"])
                        );
                    } else if r["status"].is_string() {
                        println!(
                            "{}  {}.{}  {}  {}  {}  {}ms",
                            safe(&r["id"]),
                            safe(&r["name"]),
                            safe(&r["handler"]),
                            safe(&r["type"]),
                            safe(&r["status"]),
                            safe(&r["outcome"]),
                            r["duration_ms"]
                        );
                    } else if r["target"].is_string() {
                        println!(
                            "{}.{}  {}  {}  {}  {}  {}",
                            safe(&r["name"]),
                            safe(&r["handler"]),
                            safe(&r["target"]),
                            r["events"],
                            safe(&r["because"]),
                            safe(&r["reason"]),
                            safe(&r["last_output"])
                        );
                    } else {
                        println!(
                            "{}  rev {}  {}  {}",
                            safe(&r["name"]),
                            r["revision"],
                            if r["enabled"] == true {
                                "enabled"
                            } else {
                                "disabled"
                            },
                            safe(&r["summary"])
                        );
                    }
                }
            } else if v["state"].is_string() {
                state(&v)
            } else {
                println!("{}", serde_json::to_string_pretty(&v)?)
            }
            if let Automation::Test { .. } = &action
                && test_failed(&v)
            {
                bail!("Automation test failed");
            }
            return Ok(());
        }
    }
}
fn automation_op_name(action: &Automation) -> &'static str {
    match action {
        Automation::Stop { .. } => "automation stop",
        Automation::Start { .. } => "automation start",
        Automation::Enable { .. } => "automation enable",
        Automation::Disable { .. } => "automation disable",
        Automation::Test { .. } => "automation test --apply",
        Automation::Replay { .. } => "automation replay --apply",
        Automation::Flush { .. } => "automation flush",
        Automation::Reconcile { .. } => "automation reconcile --apply",
        _ => "automation action",
    }
}
/// A dry run whose handler raised, or an applied run that did not succeed.
fn test_failed(v: &Value) -> bool {
    v["error"].is_string()
        || (v["run"].is_string()
            && !matches!(
                v["status"].as_str(),
                Some("succeeded" | "waiting" | "calling" | "ready" | "running" | "pending")
            ))
}
fn state(v: &Value) {
    println!(
        "Engine  {}  {}  by {} at {}\n{} enabled, {} disabled  checkpoint {}/{}",
        safe(&v["state"]),
        safe(&v["reason"]),
        safe(&v["actor"]),
        v["at"],
        v["enabled"],
        v["disabled"],
        v["cursor"],
        v["head"]
    );
    if let Some(n) = v["backlog"]["pending"].as_i64()
        && n > 0
    {
        println!("Pending {n}  oldest {}", v["backlog"]["oldest_ms"]);
    }
    if let Some(time) = v["inference_retries"]["next_ms"]
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
    {
        println!(
            "Waiting for inference retry {}  next {}",
            v["inference_retries"]["waiting"],
            time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        );
    }
    if let Some(time) = v["next_schedule_ms"]
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
    {
        println!(
            "Next schedule {}",
            time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        );
    }
    if v["incident"].is_object() {
        println!(
            "Trace   ting automation trace {}",
            safe(&v["incident"]["root"])
        )
    }
    for p in v["pauses"].as_array().into_iter().flatten() {
        println!("Paused  {}–{}  {}", p["from"], p["to"], safe(&p["reason"]))
    }
}
fn definition(v: &Value) {
    let name = safe(&v["name"]);
    if v["enabled"] == true {
        let allows: Vec<_> = v["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| *a != "resource.read")
            .map(safe)
            .collect();
        let allows = if allows.is_empty() {
            "read only".to_owned()
        } else {
            format!("allows {}", allows.join(", "))
        };
        println!("Enabled {name} at revision {} ({allows}).", v["revision"])
    } else {
        println!("Disabled {name} at revision {}.", v["revision"])
    }
    if v["iam"].is_string() {
        println!(
            "Actor  {}  {}  {}",
            safe(&v["display_name"]),
            safe(&v["iam"]),
            safe(&v["identity"])
        );
    }
}
fn test(v: &Value) {
    let target = format!("{}.{}", safe(&v["name"]), safe(&v["handler"]));
    if v["committed"] == true || v["run"].is_string() {
        println!(
            "{} {target} to {} as run {}: {} ({}).",
            if v["status"] == "succeeded" {
                "Applied"
            } else if !test_failed(v) {
                "Submitted"
            } else {
                "Failed to apply"
            },
            safe(&v["event"]),
            safe(&v["run"]),
            safe(&v["status"]),
            safe(&v["outcome"])
        );
        return;
    }
    if v["at"].is_string() {
        println!(
            "Dry run of {target} at {} ({} {}, revision {}). Nothing was committed.",
            safe(&v["at"]),
            safe(&v["local"]),
            safe(&v["tz"]),
            v["revision"]
        );
    } else {
        println!(
            "Dry run of {target} on {} (sequence {}). Nothing was committed.",
            safe(&v["event"]),
            v["seq"]
        );
    }
    for (label, key) in [("Stdout", "stdout"), ("Stderr", "stderr")] {
        let text = v[key].as_str().unwrap_or_default();
        if !text.is_empty() {
            println!("{label}:");
            for line in text.lines() {
                println!("  {}", ting_skills::escape(line));
            }
        }
    }
    let effects = v["effects"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if effects.is_empty() {
        println!("Effects: none")
    }
    for e in effects {
        match e["kind"].as_str() {
            Some("send") => println!(
                "Would send {} to {}",
                safe(&e["tldr"]),
                e["to"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(safe)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some("write") => println!(
                "Would {} {}",
                if e["deleted"] == true {
                    "delete"
                } else {
                    "write"
                },
                safe(&e["path"])
            ),
            _ => println!("Would {}", safe(&e["kind"])),
        }
    }
    if let Some(kind) = v["operation"]["kind"].as_str() {
        println!(
            "Paused before {} using role {}. No model was contacted.",
            ting_skills::escape(kind),
            safe(&v["operation"]["role"])
        );
    }
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("Warning: {}", safe(w))
    }
    if v["error"].is_string() {
        println!("Error: {}", safe(&v["error"]));
        println!("The handler failed. Fix it and test again.");
        return;
    }
    if v["at"].is_null() {
        println!("Add --apply to commit this as a run.");
    }
}
