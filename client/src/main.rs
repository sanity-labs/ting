mod automation;
mod channel;
mod cli;
mod copy;
mod delivery;
mod http;
mod keys;
mod models;
mod provenance;
mod resources;
mod restricted;
mod retry;
mod self_update;
mod services;
mod tui;
mod update_notice;

use anyhow::{Context, Result, bail, ensure};
use cli::*;
use http::Client;
use rand::{Rng, rngs::OsRng};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Read};
use ting_skills::{
    Audience,
    resources::{Action, qualifier},
};

impl Profile {
    fn body(self) -> Value {
        let mut b = json!({});
        if let Some(kind) = self.kind {
            b["kind"] = json!(kind)
        }
        if let Some(v) = self.name {
            b["name"] = json!(v)
        }
        if let Some(v) = self.description {
            b["description"] = json!(v)
        }
        b
    }
}
impl Details {
    fn body(self) -> Value {
        let mut body =
            json!({"title":self.title,"description":self.description,"welcome":self.welcome});
        if let Some(slug) = self.slug {
            body["slug"] = json!(slug);
        }
        body
    }
}
impl Visibility {
    fn filter(&self) -> &str {
        if self.all {
            "all"
        } else if self.archived {
            "archived"
        } else {
            "live"
        }
    }
}
impl List {
    fn path(self) -> Result<String> {
        Ok(match self {
            Self::Actors {
                ting,
                connected,
                inactive,
                all,
            } => {
                let filter = if connected {
                    "connected"
                } else if inactive {
                    "inactive"
                } else if all {
                    "all"
                } else {
                    "active"
                };
                let mut path = format!("actors?filter={filter}");
                if let Some(id) = ting {
                    path += &format!("&ting={}", checked_ting(&id)?)
                }
                path
            }
        })
    }
}

/// Relative time for human output.
fn ago(ms: i64, now: i64) -> String {
    let secs = (now - ms).max(0) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}
fn ago_value(v: &Value, now: i64) -> String {
    v.as_i64().map_or_else(|| "never".into(), |ms| ago(ms, now))
}
fn key() -> String {
    format!("{:032x}", OsRng.r#gen::<u128>())
}
fn part(s: &str) -> Result<&str> {
    ensure!(
        !s.is_empty()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)),
        "Invalid ID"
    );
    Ok(s)
}
fn qualified(s: &str) -> Result<(&str, &str)> {
    let (ting_id, msg) = s
        .split_once('.')
        .context("Expected t-12345.msg-123456789abc")?;
    Ok((part(ting_id)?, part(msg)?))
}
fn checked_ting(s: &str) -> Result<&str> {
    ensure!(
        ting_skills::resources::is_ting_id(s) || ting_skills::resources::is_slug(s),
        "Expected a ting slug or ID (t-12345)"
    );
    Ok(s)
}
fn ting_path(s: &str) -> Result<String> {
    Ok(format!("tings/{}", checked_ting(s)?))
}
fn body_input(body: Option<String>) -> Result<Option<String>> {
    if body.is_some() || io::stdin().is_terminal() {
        return Ok(body);
    }
    let mut text = String::new();
    io::stdin()
        .read_to_string(&mut text)
        .context("Cannot read UTF-8 message body")?;
    Ok((!text.is_empty()).then_some(text))
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn safe(v: &Value) -> String {
    ting_skills::escape(text(v))
}
fn handle(v: &Value) -> &str {
    v["slug"].as_str().unwrap_or_else(|| text(&v["id"]))
}
fn attribution(v: &Value) -> String {
    ting_skills::actor(text(&v["actor_id"]), v["name"].as_str())
}
fn status(v: &Value) -> String {
    let (identity, tings) = status_parts(v);
    format!("{identity}{tings}")
}
/// Joined tings first, then who we are: the order `ting status` reports.
fn status_report(v: &Value) -> String {
    let (identity, tings) = status_parts(v);
    format!("{}\n{identity}", tings.trim_start_matches('\n'))
}
fn status_parts(v: &Value) -> (String, String) {
    // The state is the live connector, not membership of a ting.
    let connector = if v["connected"] == true {
        "running"
    } else {
        "none. Messages wait in your feed. See skill connect."
    };
    let desc = safe(&v["description"]);
    let mut s = format!(
        "{}\nConnector    {connector}\nDescription  {}",
        attribution(v),
        if desc.is_empty() { "(none)" } else { &desc }
    );
    if let Some(d) = v["harness_detection"].as_object() {
        let list = |k: &str| {
            d[k].as_array()
                .map(|a| a.iter().map(safe).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        let (checked, present) = (list("checked"), list("present"));
        let source = safe(&v["identity_source"]);
        s += &match v["harness"].as_str() {
            Some(h) => format!("\nIdentity     {h} session ({source})"),
            None => format!("\nIdentity     {source}"),
        };
        s += &if present.is_empty() {
            format!(
                "\nHarness      none detected (checked {})",
                checked.join(", ")
            )
        } else {
            format!("\nHarness      {}", present.join(", "))
        };
        for note in list("notes") {
            s += &format!("\n             {note}")
        }
        let missing = list("delivery_missing");
        if !missing.is_empty() {
            s += &format!(
                "\nNative delivery unavailable: {} not set",
                missing.join(", ")
            )
        }
    }
    let mut t = String::new();
    if let Some(items) = v["joined"].as_array().filter(|a| !a.is_empty()) {
        for item in items {
            t += &format!("\nJoined       {}  {}", handle(item), safe(&item["title"]));
            if item["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
                t += &format!(
                    "\nWelcome      {}",
                    ting_skills::escape(&item["welcome"].to_string())
                )
            }
            if let Some(cmds) = item.get("commands").and_then(Value::as_object)
                && let (Some(count), Some(services)) = (
                    cmds.get("count").and_then(Value::as_u64).filter(|&n| n > 0),
                    cmds.get("services")
                        .and_then(Value::as_u64)
                        .filter(|&n| n > 0),
                )
            {
                let s = if services == 1 { "" } else { "s" };
                t += &format!(
                    "\nCommands     {count} from {services} service{s} · ting commands --in {}",
                    ting_skills::escape(handle(item))
                );
            }
            if let Some(value) = item.get("tasks") {
                match value.as_array() {
                    None => t += "\nTasks unavailable",
                    Some(rows) if rows.is_empty() => t += "\nNo tasks assigned",
                    Some(rows) => {
                        t += "\nTasks";
                        for row in rows {
                            t += &ting_skills::task_line(row);
                        }
                    }
                }
            }
        }
    } else {
        t += "\nNo tings joined · ting list"
    }
    (s, t)
}
fn display(v: &Value) {
    if v.is_null() {
        return;
    }
    if let Some(items) = v["items"].as_array() {
        for item in items {
            display(item)
        }
        if let Some(next) = v["next"].as_str() {
            eprintln!("More with --cursor {next}")
        }
    } else if v["joined"].is_array() {
        println!("{}", status(v));
        if let Some(event) = v["event"].as_str() {
            println!("Event        {event}")
        }
    } else if let Some(token) = v["token"].as_str() {
        println!("{token}")
    } else if let Some(events) = v["events"].as_array()
        && !v["target"].is_string()
    {
        if !events.is_empty() {
            println!("{}", delivery::render(v))
        }
    } else if v["id"] == "system" && (v["workflows"].is_array() || v["rule"].is_string()) {
        println!("system  {}", safe(&v["because"]));
    } else if v["target"].is_string() && v["id"].as_str().is_some_and(|id| id.starts_with("sub-")) {
        let mut line = format!("{}  {}", safe(&v["reference"]), safe(&v["target"]));
        if let Some(filters) = v["events"].as_array().filter(|v| !v.is_empty()) {
            line += &format!(
                "  --events {}",
                filters.iter().map(safe).collect::<Vec<_>>().join(",")
            );
        }
        if v["path"].is_string() {
            line += &format!("  → {}", safe(&v["path"]));
        }
        if v["because"].is_string() {
            line += &format!("  because {}", safe(&v["because"]));
        }
        if v["unsubscribed"] == true {
            line += "  (unsubscribed)";
        }
        println!("{line}");
    } else if v["tldr"].is_string() || v["subscriptions"].is_array() {
        if v["tldr"].is_string() {
            if v["seq"].is_number() && !v["ordinal"].is_number() {
                println!(
                    "#{}  {}",
                    v["seq"],
                    ago_value(&v["created_ms"], keys::now_ms())
                );
            }
            println!("{}", delivery::summary(v));
        }
        if let Some(subscriptions) = v["subscriptions"].as_array() {
            if v["ordinal"].is_number() {
                println!(
                    "{}  created {} ms  routed {} ms",
                    safe(&v["type"]),
                    v["created_ms"],
                    v["routed_ms"]
                );
            }
            if v["direct"] == true {
                println!("Direct delivery");
            }
            for sub in subscriptions {
                display(sub);
            }
        }
        if let Some(body) = v["body"].as_str() {
            println!("\n{body}")
        }
    } else if v["type"].is_string() && v["reference"].is_string() {
        println!("{}  {}", safe(&v["reference"]), safe(&v["type"]));
        if let Some(body) = v["body"].as_str() {
            println!("\n{body}")
        }
    } else if v["reference"].is_string() {
        println!("{}", text(&v["reference"]));
        // A send receipt says who will be notified. stderr keeps stdout scriptable.
        if let Some(n) = v["notified"]["count"].as_u64() {
            match v["notified"]["actors"].as_array() {
                Some(actors) if !actors.is_empty() => eprintln!(
                    "Notified {}",
                    actors
                        .iter()
                        .map(|a| ting_skills::actor(text(&a["id"]), a["name"].as_str()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                _ if n == 0 => eprintln!("Notified nobody"),
                _ => eprintln!("Notified {n} actors"),
            }
        }
    } else if let Some(destination) = v["destination"].as_str() {
        println!("Saved to {}", ting_skills::escape(destination))
    } else if v["title"].is_string() {
        println!(
            "{}{}{}  {}  {}  {}",
            handle(v),
            v["id"]
                .as_str()
                .filter(|id| v["slug"].is_string() && id.starts_with("t-"))
                .map(|id| format!("  {id}"))
                .unwrap_or_default(),
            v["ting"]
                .as_str()
                .map(|s| format!("  {s}"))
                .unwrap_or_default(),
            safe(&v["title"]),
            text(&v["state"]),
            safe(&v["description"])
        );
        if v["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
            println!(
                "Welcome  {}",
                ting_skills::escape(&v["welcome"].to_string())
            )
        }
    } else if v["state"] == "archived" && v["slug"].is_string() {
        println!("{}  archived", handle(v));
    } else if v["actor_id"].is_string() {
        let state = if v["closed_ms"].is_number() {
            "closed"
        } else if v["connected"] == true {
            "connected"
        } else if v["active"] == true {
            "offline"
        } else {
            "inactive"
        };
        println!(
            "{}  {}  {state}  {}  last active {}  last connected {}",
            attribution(v),
            text(&v["kind"]),
            safe(&v["description"]),
            ago_value(&v["last_activity_ms"], keys::now_ms()),
            ago_value(&v["last_connected_ms"], keys::now_ms())
        );
        if v["close_reason"].is_string() {
            println!("  {}", safe(&v["close_reason"]));
        }
    } else {
        println!("{v}")
    }
}
fn main() -> Result<()> {
    let (cli, host_ting) = Cli::parse_host();
    let json = cli.json;
    let notify_updates = update_notice::is_eligible(&cli);
    let detection = http::Detection::current(&cli);
    let result = run(cli, host_ting, &detection);
    if let Err(e) = &result
        && let Some(err) = e.downcast_ref::<http::HttpError>()
    {
        if err.kind == "structure" {
            resources::reject(&err.details, json);
        } else if err.kind == "no_identity" {
            eprintln!("{}", detection.explain());
            std::process::exit(1)
        }
    }
    if result.is_ok() && notify_updates {
        let _ = io::Write::flush(&mut io::stdout());
        update_notice::maybe_notify();
    }
    result
}

/// `ting status` when the identity could not even be selected locally.
fn status_without_actor(cli: &Cli, detection: &http::Detection, why: anyhow::Error) -> Result<()> {
    let mut probe = Client::endpoint_only(cli).map_err(|_| anyhow::anyhow!("{why:#}"))?;
    probe.enable_one_shot(std::sync::Arc::new(std::sync::Mutex::new(
        retry::OneShotBudget::new(retry::OneShotConfig::for_cli()),
    )));
    probe.probe()?;
    let reason = format!("{why:#}");
    if cli.json {
        println!(
            "{}",
            json!({"server":{"url":probe.base(),"reachable":true},"token":{"valid":true},
                "joined":null,"identity":null,
                "identity_error":{"kind":"selection","message":reason},
                "harness_detection":detection.json()})
        );
    } else {
        println!(
            "Server       {} reachable\nToken        accepted\nTings        unknown without an identity\nIdentity     unavailable",
            probe.base()
        );
        eprintln!("{reason}");
    }
    Ok(())
}

fn run(cli: Cli, host_ting: Option<String>, detection: &http::Detection) -> Result<()> {
    let Some(ref cmd_ref) = cli.cmd else {
        if !cli.json
            && io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && !http::in_agent_session()
        {
            let client = Client::new(&cli, false, true).map_err(|e| {
                if e.to_string().contains("TING_TOKEN") {
                    anyhow::anyhow!("{e}\nRun `ting --help` for commands and options.")
                } else {
                    e
                }
            })?;
            let target = host_ting.or_else(|| {
                std::env::var("TING_IN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
            return tui::run(client, target);
        }
        let mut command = <Cli as clap::CommandFactory>::command();
        let _ = command.write_help(&mut io::stderr());
        eprintln!();
        std::process::exit(2);
    };
    match cmd_ref {
        Cmd::Skill { topic } => return Ok(Audience::Client.show(*topic, cli.json)?),
        Cmd::Mcp { queries } => return channel::serve(&cli, *queries),
        Cmd::SelfUpdate { check } => return self_update::run(*check),
        _ => {}
    }
    let admin = matches!(cmd_ref, Cmd::Token(_));
    let needs_identity = match cmd_ref {
        Cmd::Resource(Action::Archive { target }) => {
            target.contains(':')
                || target.starts_with('/')
                || (target.starts_with("res-") && !ting_skills::resources::is_slug(target))
        }
        Cmd::Read { reference } => reference.contains('.'),
        Cmd::Token(_)
        | Cmd::Restricted(_)
        | Cmd::Create(_)
        | Cmd::List { .. }
        | Cmd::Update { .. } => false,
        _ => true,
    };
    let mut client = match Client::new(&cli, admin, needs_identity) {
        Ok(c) => c,
        // Selecting an identity failed, but the server and token can still be reported.
        Err(e) if matches!(cli.cmd, Some(Cmd::Status)) => {
            return status_without_actor(&cli, detection, e);
        }
        Err(e) => return Err(e),
    };
    let enable_one_shot = !matches!(
        cmd_ref,
        Cmd::Connect { .. }
            | Cmd::Tui { .. }
            | Cmd::Mcp { .. }
            | Cmd::SelfUpdate { .. }
            | Cmd::Skill { .. }
            | Cmd::Automation {
                action: ting_skills::automation::Automation::Logs { follow: true, .. },
                ..
            }
    );
    if enable_one_shot {
        client.enable_one_shot(std::sync::Arc::new(std::sync::Mutex::new(
            retry::OneShotBudget::new(retry::OneShotConfig::for_cli()),
        )));
    }
    let get = |path: &str| client.call_read("GET", path, Value::Null);
    let resolve = |key: String| -> Result<String> {
        if let Ok(n) = key.parse::<u64>() {
            let row = get(&format!("feed/{n}?view=reference")).map_err(|e| {
                let missing = e
                    .downcast_ref::<http::HttpError>()
                    .is_some_and(|h| h.kind == "not_found");
                if !missing {
                    return e;
                }
                // An unselected or unregistered identity has no feed. Say that
                // instead of claiming the item does not exist.
                match get("status") {
                    Err(identity) => identity,
                    Ok(_) => anyhow::anyhow!("Feed item {n} does not exist. See ting feed."),
                }
            })?;
            Ok(row["reference"]
                .as_str()
                .context("Expected message reference")?
                .to_owned())
        } else {
            Ok(key)
        }
    };
    let cmd = cli.cmd.expect("subcommand checked above");
    let identity = matches!(cmd, Cmd::Iam { action: None, .. });
    // Stderr hints for text mode: shown when the result is empty, and always.
    let is_status = matches!(cmd, Cmd::Status);
    let mut empty_hint = "";
    let mut footer = "";
    let mut renamed_from: Option<String> = None;
    let mut out = match cmd {
        Cmd::Answer {
            ting,
            prompt,
            role,
            time,
        } => {
            let ms = ting_skills::resources::duration_ms(&time).map_err(anyhow::Error::msg)?;
            let prompt = body_input(prompt)?
                .filter(|s| !s.trim().is_empty())
                .context("Supply a prompt with -p or on stdin")?;
            let ting = resources::select(&client, ting.as_deref())?;
            let body = json!({"prompt":prompt, "role":role, "time":time}).to_string();
            // One signed exchange. Replaying an ambiguous request could bill twice.
            let result = client
                .exchange_json_with_timeout(
                    "POST",
                    &format!("tings/{ting}/answer"),
                    Some(&body),
                    None,
                    std::time::Duration::from_millis(ms as u64 + 30_000),
                )
                .map_err(retry::ExchangeError::into_anyhow)?;
            if cli.json {
                println!("{result}");
            } else {
                println!(
                    "{}",
                    result["answer"].as_str().context("Expected an answer")?
                );
            }
            return Ok(());
        }
        Cmd::Models(options) => return models::run(&client, options, cli.json),
        Cmd::Automation { ting, action } => {
            return automation::run(&client, ting, action, cli.json);
        }
        Cmd::Exec {
            ting,
            script,
            read_only,
            message,
            request_id,
        } => {
            return resources::exec(
                &client, ting, script, read_only, message, request_id, cli.json,
            );
        }
        Cmd::Cp {
            ting,
            source,
            dest,
            recursive,
            parents,
            at,
        } => {
            let result = copy::run(
                &client,
                ting.as_deref(),
                &source,
                &dest,
                recursive,
                parents,
                at,
                cli.json,
            )?;
            if dest == "-" {
                return Ok(());
            }
            Ok(result)
        }
        Cmd::Resource(Action::Archive { target }) if !needs_identity => {
            ensure!(
                host_ting.is_none(),
                "Use --in only when archiving a resource"
            );
            client.call_write(
                "POST",
                &format!("{}/archive", ting_path(&target)?),
                Some("{}"),
                None,
                retry::ReplayClass::RepeatableWrite,
                "archive ting",
                "Check with ting list --archived.",
                retry::ResponseValidation::always(&retry::require_archive_ting_receipt),
            )
        }
        Cmd::Resource(action) => {
            return resources::action(&client, host_ting.as_deref(), action, cli.json);
        }
        Cmd::Commands { name, ting } => {
            return services::commands(&client, name.as_deref(), ting.as_deref(), cli.json);
        }
        Cmd::Run {
            reference,
            args,
            request_id,
        } => {
            return services::run(&client, &reference, &args, request_id.as_deref(), cli.json);
        }
        Cmd::Lookup { ting, service, key } => {
            return services::lookup(&client, &ting, &service, &key, cli.json);
        }
        Cmd::Skill { .. } => unreachable!(),
        Cmd::Mcp { .. } | Cmd::SelfUpdate { .. } => unreachable!(),
        Cmd::Query { query } => {
            let body = if query == "-" {
                serde_json::from_reader(io::stdin().lock())?
            } else {
                serde_json::from_str(&query)?
            };
            println!("{}", client.call_read("POST", "query", body)?);
            return Ok(());
        }
        Cmd::Tui { ting } => {
            let target = ting.or(host_ting).or_else(|| {
                std::env::var("TING_IN")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
            return tui::run(client, target);
        }
        Cmd::Restricted(options) => return options.run(client, cli.identity),
        Cmd::Token(cmd) => match cmd {
            Token::Mint { label } => {
                let body = json!({"label": label}).to_string();
                client.call_write(
                    "POST",
                    "admin/tokens",
                    Some(&body),
                    None,
                    retry::ReplayClass::ProvenPreSendOnly,
                    "mint token",
                    "Check with ting token list before minting again.",
                    retry::ResponseValidation::always(&retry::require_mint_token_receipt),
                )
            }
            Token::List(_) => get("admin/tokens"),
            Token::Revoke { id } => client.call_write(
                "DELETE",
                &format!("admin/tokens/{}", part(&id)?),
                None,
                None,
                retry::ReplayClass::RepeatableWrite,
                "revoke token",
                "Check with ting token list.",
                retry::ResponseValidation::always(&retry::require_revoke_token_receipt),
            ),
            Token::RevokeAll => client.call_write(
                "POST",
                "admin/tokens/revoke-all",
                Some("{}"),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "revoke all tokens",
                "Check with ting token list before revoking again.",
                retry::ResponseValidation::always(&retry::require_revoke_all_receipt),
            ),
        },
        Cmd::Create(details) => {
            let body = details.body().to_string();
            let out = client.call_write(
                "POST",
                "tings",
                Some(&body),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "create ting",
                "Check with ting list before creating again.",
                retry::ResponseValidation::always(&retry::require_ting_record),
            )?;
            if !cli.json {
                let (id, slug) = (safe(&out["id"]), safe(&out["slug"]));
                let handle = if slug.is_empty() { &id } else { &slug };
                let named = if slug.is_empty() {
                    String::new()
                } else {
                    format!(" (slug {slug})")
                };
                eprintln!("Created ting {id}{named}. Join it with ting join {handle}.")
            }
            Ok(out)
        }
        Cmd::List {
            kind, visibility, ..
        } => match kind {
            Some(kind) => {
                empty_hint = "No actors match. --all includes inactive ones.";
                if matches!(
                    kind,
                    List::Actors {
                        connected: false,
                        inactive: false,
                        all: false,
                        ..
                    }
                ) {
                    footer = "Showing active actors. --all shows the rest."
                }
                get(&kind.path()?)
            }
            None => {
                empty_hint = "No tings. Create one with ting create --title TITLE.";
                get(&format!("tings?filter={}", visibility.filter()))
            }
        },
        Cmd::Update {
            id,
            slug,
            title,
            description,
            welcome,
        } => {
            let mut body = json!({});
            if let Some(s) = slug {
                body["slug"] = json!(s)
            }
            if let Some(t) = title {
                body["title"] = json!(t)
            }
            if let Some(d) = description {
                body["description"] = json!(d)
            }
            if let Some(w) = welcome {
                body["welcome"] = json!(w)
            }
            let body = body.to_string();
            client.call_write(
                "PATCH",
                &ting_path(&id)?,
                Some(&body),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "update ting",
                &format!("Check with ting read {}.", ting_skills::escape(&id)),
                retry::ResponseValidation::always(&retry::require_ting_record),
            )
        }
        Cmd::Connect {
            tings,
            profile,
            deliver,
            bodies,
        } => return delivery::connect(client, tings, profile.body(), deliver, bodies, cli.json),
        Cmd::Join { id, profile } => {
            let body = profile.body().to_string();
            let out = client.call_write(
                "PUT",
                &format!("{}/join", ting_path(&id)?),
                Some(&body),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "join ting",
                "Check with ting status.",
                retry::ResponseValidation::always(&retry::require_actor_snapshot),
            )?;
            if !cli.json
                && let Some(item) = out["joined"].as_array().and_then(|rows| {
                    rows.iter()
                        .find(|r| r["id"] == id.as_str() || r["slug"] == id.as_str())
                })
            {
                println!("Joined {} ({}).", handle(item), safe(&item["id"]))
            }
            Ok(out)
        }
        Cmd::Leave { id } => client.call_write(
            "DELETE",
            &format!("{}/join", ting_path(&id)?),
            None,
            None,
            retry::ReplayClass::ProvenPreSendOnly,
            "leave ting",
            "Check with ting status.",
            retry::ResponseValidation::always(&retry::require_actor_snapshot),
        ),
        Cmd::Status => {
            // (a) the server and (b) the token first, independent of any actor.
            if let Err(e) = client.probe() {
                let rejected = e
                    .downcast_ref::<http::HttpError>()
                    .is_some_and(|h| h.code == 401);
                if rejected {
                    if cli.json {
                        println!(
                            "{}",
                            json!({"server":{"url":client.base(),"reachable":true},
                                "token":{"valid":false}})
                        )
                    } else {
                        println!(
                            "Server       {} reachable\nToken        rejected",
                            client.base()
                        )
                    }
                }
                return Err(e);
            }
            match client.call_read_validated(
                "GET",
                "status",
                Value::Null,
                &retry::require_actor_snapshot,
            ) {
                Err(e) => {
                    let h = e.downcast_ref::<http::HttpError>();
                    let Some(h) = h.filter(|h| {
                        retry::is_status_identity_error(h, client.has_legacy_session())
                    }) else {
                        return Err(e);
                    };
                    let none = h.kind == "no_identity";
                    let guidance = detection.explain();
                    let guidance = guidance.strip_prefix("Error: ").unwrap_or(&guidance);
                    let why = if none {
                        guidance.to_owned()
                    } else {
                        format!("Identity unavailable: {h}")
                    };
                    if cli.json {
                        println!(
                            "{}",
                            json!({"server":{"url":client.base(),"reachable":true},
                                "token":{"valid":true},"joined":null,"identity":null,
                                "no_identity":none.then_some(guidance),
                                "identity_error":(!none).then(|| json!({"code":h.code,"kind":h.kind,"message":h.msg})),
                                "harness_detection":detection.json()})
                        );
                    } else {
                        println!(
                            "Server       {} reachable\nToken        accepted\nTings        unknown without an identity\nIdentity     {}",
                            client.base(),
                            if none { "none yet" } else { "unavailable" }
                        );
                        eprintln!("{why}");
                    }
                    return Ok(());
                }
                ok => ok,
            }
        }
        Cmd::Iam {
            action: Some(IdentityAction::Close { reason }),
            ..
        } => {
            let mut body = json!({});
            if let Some(reason) = reason {
                body["reason"] = json!(reason)
            }
            let receipt = client.close_iam(body)?;
            if cli.json {
                println!("{receipt}")
            } else {
                println!("Permanently closed {}", text(&receipt["actor_id"]))
            }
            return Ok(());
        }
        Cmd::Iam {
            profile: p,
            action: None,
        } => {
            let has_name = p.name.is_some();
            let body = p.body();
            if body == json!({}) {
                client.call_read_validated(
                    "GET",
                    "status",
                    Value::Null,
                    &retry::require_actor_snapshot,
                )
            } else {
                if !cli.json && !client.manual && has_name {
                    renamed_from = client
                        .call_read_validated(
                            "GET",
                            "status?view=joins",
                            Value::Null,
                            &retry::require_actor_snapshot,
                        )
                        .ok()
                        .and_then(|v| v["name"].as_str().map(str::to_owned));
                }
                let body_str = body.to_string();
                client.call_write(
                    "POST",
                    "iam",
                    Some(&body_str),
                    None,
                    retry::ReplayClass::ProvenPreSendOnly,
                    "register or update identity",
                    "Check with ting status.",
                    retry::ResponseValidation::always(&retry::require_actor_snapshot),
                )
            }
        }
        Cmd::Profile(Edit::Set(p)) => {
            if !cli.json && !client.manual && p.name.is_some() {
                renamed_from = client
                    .call_read_validated(
                        "GET",
                        "status?view=joins",
                        Value::Null,
                        &retry::require_actor_snapshot,
                    )
                    .ok()
                    .and_then(|v| v["name"].as_str().map(str::to_owned));
            }
            let body_str = p.body().to_string();
            client.call_write(
                "PATCH",
                "me",
                Some(&body_str),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "update profile",
                "Check with ting status.",
                retry::ResponseValidation::always(&retry::require_actor_snapshot),
            )
        }
        Cmd::Send {
            ting,
            to,
            reply,
            tldr,
            body,
            request_id,
        } => {
            let len = tldr.chars().count();
            ensure!(
                !tldr.trim().is_empty() && len <= 1024,
                "TLDR must be nonblank and at most 1024 characters"
            );
            if len > 512 {
                eprintln!("TLDR exceeds the recommended 512 characters")
            }
            let mut b = json!({"tldr":tldr});
            let (resolved_ting, target) = if let Some(r) = reply {
                let r = resolve(r)?;
                let (ting_id, _) = qualified(&r)?;
                if let Some(chosen) = &ting {
                    ensure!(
                        chosen == ting_id
                            || resources::canonical(&client, checked_ting(chosen)?)?
                                == resources::canonical(&client, ting_id)?,
                        "--in {chosen} does not match the ting of the reply ({ting_id})"
                    );
                }
                b["reply_to"] = json!(r);
                (ting_id.to_owned(), ting_path(ting_id)?)
            } else {
                let refs = to.iter().filter_map(|s| qualifier(s));
                let id = resources::select(&client, ting.as_deref().into_iter().chain(refs))
                    .map_err(|e| {
                        if e.to_string().starts_with("No tings joined")
                            && to.iter().any(|t| t.starts_with("iam-"))
                        {
                            anyhow::anyhow!(
                                "Direct messages need a shared ting. Run ting join <TING> and pass --in <TING>. See skill tings."
                            )
                        } else {
                            e
                        }
                    })?;
                b["to"] = json!(to);
                (id.clone(), ting_path(&id)?)
            };
            let retry = request_id.is_some();
            let key = request_id.unwrap_or_else(key);
            let scope = client.draft_scope();
            part(&key)?;
            let mut text = body_input(body)?;
            let existing_draft = if retry {
                keys::load_draft(&scope, &key)
            } else {
                None
            };
            if let Some(draft) = &existing_draft
                && let Some(orig_ting) = &draft.ting
            {
                let same_ting = orig_ting == &resolved_ting
                    || match (
                        resources::canonical(&client, orig_ting),
                        resources::canonical(&client, &resolved_ting),
                    ) {
                        (Ok(a), Ok(b)) => a == b,
                        _ => false,
                    };
                if !same_ting && (draft.ambiguous || text.is_none()) {
                    let orig_clean = ting_skills::escape(orig_ting);
                    let cur_clean = ting_skills::escape(&resolved_ting);
                    if draft.ambiguous {
                        bail!(
                            "Refusing to reuse --request-id {key} in {cur_clean}: the previous ambiguous send targeted {orig_clean}. Rerun with --in {orig_clean} --request-id {key} (with the same actor, credentials, arguments and input) to retry safely, or use a fresh --request-id for a new message."
                        );
                    }
                    bail!(
                        "Saved draft for --request-id {key} belongs to {orig_clean}, not {cur_clean}. Rerun with --in {orig_clean} --request-id {key} to reuse the saved body, or use a fresh --request-id for a different ting."
                    );
                }
            }
            // A retry with the same request ID reuses the body kept from the failed attempt.
            if text.is_none()
                && let Some(draft) = &existing_draft
            {
                text = draft.body.clone();
            }
            if let Some(body) = &text {
                b["body"] = json!(body)
            }
            let prior_ambiguous = existing_draft.as_ref().is_some_and(|d| d.ambiguous);
            let mut saved = false;
            let body_json = b.to_string();
            let sent = client.execute_json_with_policy(
                "POST",
                &format!("{target}/messages"),
                Some(&body_json),
                Some(&key),
                retry::ReplayClass::KeyedWrite,
                None,
                retry::ResponseValidation::always(&retry::require_send_receipt),
            );
            match &sent {
                Ok(_) => keys::remove_draft(&scope, &key),
                Err(fail) => {
                    let skip = !fail.may_have_committed
                        && matches!(
                            &fail.error,
                            retry::ExchangeError::Http(h)
                                if h.recognized && (h.kind == "no_identity" || h.kind == "structure")
                        );
                    if prior_ambiguous {
                        // Preserve the original ambiguous draft untouched until a valid receipt
                        // confirms the send, even if this manual retry failed or passed a
                        // different body.
                        saved = existing_draft.as_ref().is_some_and(|d| d.body.is_some());
                    } else if !skip && (text.is_some() || fail.may_have_committed) {
                        let ok = keys::save_draft(
                            &scope,
                            &key,
                            text.as_deref(),
                            Some(&resolved_ting),
                            fail.may_have_committed,
                        );
                        saved = ok && text.is_some();
                    }
                }
            }
            sent.map_err(|fail| {
                let had_body = if prior_ambiguous {
                    existing_draft.as_ref().is_some_and(|d| d.body.is_some())
                } else {
                    text.is_some()
                };
                let kept = if saved {
                    " The body is kept and reused if you omit --body and stdin."
                } else if had_body {
                    " The body could not be saved. Supply it again with --body or stdin."
                } else {
                    ""
                };
                // Sticky uncertainty: any earlier ambiguous attempt (in this invocation
                // or recorded in the saved draft for this key) means a later refusal or
                // pre-send error never proves the earlier send failed.
                if fail.may_have_committed || prior_ambiguous {
                    let pinned = existing_draft
                        .as_ref()
                        .and_then(|d| d.ting.as_deref())
                        .unwrap_or(&resolved_ting);
                    let resolved = ting_skills::escape(pinned);
                    return anyhow::anyhow!(
                        "Outcome unknown: {}. The message may have been sent. Rerun the same command with --in {resolved} --request-id {key} (with the same actor, credentials, arguments and input) to retry safely.{kept}",
                        fail.error
                    );
                }
                match &fail.error {
                    // Identity and structure errors keep their own rendering when definitely unsent.
                    retry::ExchangeError::Http(h)
                        if h.recognized && (h.kind == "no_identity" || h.kind == "structure") =>
                    {
                        fail.error.into_anyhow()
                    }
                    retry::ExchangeError::Http(h) if fail.error.is_recognized_refusal() => {
                        let hint = if h.msg.contains("is not a member of this ting") {
                            " Find tings you share with ting list actors --in <TING>."
                        } else {
                            ""
                        };
                        let rendered = h.to_string();
                        anyhow::anyhow!(
                            "Not sent ({}).{hint} Fix the command and rerun with --request-id {key}.{kept}",
                            rendered.trim_end_matches('.')
                        )
                    }
                    // Proven pre-send transport/local failure: request bytes never reached the server.
                    _ => {
                        let rendered = fail.error.to_string();
                        anyhow::anyhow!(
                            "Not sent ({}). Fix the problem and rerun with --request-id {key}.{kept}",
                            rendered.trim_end_matches('.')
                        )
                    }
                }
            })
        }
        Cmd::Messages {
            reference,
            ting,
            from,
            to,
            thread,
            search,
            since,
            until,
            before,
            after,
            limit,
            bodies,
        } => 'messages: {
            if let Some(reference) = reference {
                ensure!(
                    reference.parse::<u64>().is_err(),
                    "For a feed ordinal use ting feed show {reference}"
                );
                let full = if reference.contains('.') {
                    reference
                } else {
                    format!(
                        "{}.{reference}",
                        resources::select(&client, ting.as_deref())?
                    )
                };
                let (ting_id, mid) = qualified(&full)?;
                if let Some(chosen) = &ting {
                    ensure!(
                        chosen == ting_id
                            || resources::canonical(&client, checked_ting(chosen)?)?
                                == resources::canonical(&client, ting_id)?,
                        "--in {chosen} does not match the ting of the reference ({ting_id})"
                    );
                }
                break 'messages get(&format!("{}/events/{mid}", ting_path(ting_id)?));
            }
            let named = to.as_deref().and_then(qualifier);
            let ting_id = resources::select(&client, ting.as_deref().into_iter().chain(named))?;
            let mut q = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in [
                ("from", from),
                ("to", to),
                ("thread", thread),
                ("search", search),
                ("since", since),
                ("until", until),
                ("before", before.map(|n| n.to_string())),
                ("after", after.map(|n| n.to_string())),
            ] {
                if let Some(v) = v {
                    q.append_pair(k, &v);
                }
            }
            q.append_pair("limit", &limit.to_string())
                .append_pair("bodies", &bodies.to_string());
            let page = get(&format!("{}/messages?{}", ting_path(&ting_id)?, q.finish()))?;
            if !cli.json && page["more"] == true {
                if after.is_some() {
                    eprintln!("More with --after {}", page["through"]);
                } else {
                    eprintln!("More with --before {}", page["items"][0]["seq"]);
                }
            }
            empty_hint = "No messages match.";
            Ok(page)
        }
        Cmd::Feed {
            action: Some(op), ..
        } => match op {
            FeedAction::Show {
                ordinal,
                subscriptions,
            } => {
                let view = if subscriptions {
                    "?view=subscriptions"
                } else {
                    ""
                };
                get(&format!("feed/{ordinal}{view}"))
            }
            FeedAction::Poll {
                ting,
                after,
                limit,
                wait,
            } => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                query
                    .append_pair("after", &after.to_string())
                    .append_pair("limit", &limit.to_string())
                    .append_pair("wait", &wait.to_string());
                if let Some(ting) = ting {
                    query.append_pair("ting", &ting);
                }
                get(&format!("feed/poll?{}", query.finish()))
            }
            FeedAction::Change(op) => resources::subscribe(&client, host_ting.as_deref(), op),
            FeedAction::Subscriptions { ting, matching, .. } => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(ting) = ting {
                    query.append_pair("ting", &ting);
                }
                if let Some(target) = matching {
                    query.append_pair("matching", &target);
                }
                get(&format!("feed/subscriptions?{}", query.finish()))
            }
        },
        Cmd::Feed {
            action: None,
            page: _,
            ting,
            from,
            to,
            thread,
            search,
            since,
            before,
            after,
        } => {
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in [
                ("ting", ting),
                ("from", from),
                ("to", to),
                ("thread", thread),
                ("search", search),
                ("since", since),
                ("before", before.map(|n| n.to_string())),
                ("after", after.map(|n| n.to_string())),
            ] {
                if let Some(s) = v {
                    query.append_pair(k, &s);
                }
            }
            empty_hint = "No deliveries yet. See skill connect.";
            get(&format!("feed?{}", query.finish()))
        }
        Cmd::Read { reference } => {
            ensure!(
                reference.parse::<u64>().is_err(),
                "For a feed ordinal use ting feed show {reference}"
            );
            if !reference.contains('.') {
                get(&ting_path(&reference)?)
            } else {
                let (ting_id, mid) = qualified(&reference)?;
                get(&format!("{}/events/{mid}", ting_path(ting_id)?))
            }
        }
    }?;
    if out["joined"].is_array() {
        out["identity_source"] = json!(client.source);
        if !client.harness.is_empty() {
            out["harness"] = json!(client.harness)
        }
        if is_status {
            out["harness_detection"] = detection.json();
            out["server"] = json!({"url":client.base(),"reachable":true});
            out["token"] = json!({"valid":true});
        }
    }
    if !cli.json {
        if let Some(old) = renamed_from.as_deref() {
            let new_name = text(&out["name"]);
            if !old.is_empty() && !new_name.is_empty() && old != new_name {
                eprintln!(
                    "Renamed {} to {} ({})",
                    safe(&json!(old)),
                    safe(&out["name"]),
                    text(&out["actor_id"])
                );
            }
        }
        eprint!("{}", ting_skills::structure::diagnostics(&out));
    }
    if cli.json {
        println!("{out}")
    } else {
        if is_status && out["server"].is_object() {
            println!(
                "Server       {} reachable\nToken        accepted\n{}",
                client.base(),
                status_report(&out)
            );
        } else if identity {
            if out["protected"] == false {
                eprintln!("Legacy identity. No signing key is registered.");
            }
            println!(
                "{}  {}\n{}",
                attribution(&out),
                text(&out["kind"]),
                safe(&out["description"])
            );
        } else {
            display(&out)
        }
    }
    if !cli.json {
        let empty = out.as_array().is_some_and(Vec::is_empty)
            || ["items", "events"]
                .iter()
                .any(|k| out[*k].as_array().is_some_and(Vec::is_empty));
        for hint in [(empty, empty_hint), (true, footer)] {
            if hint.0 && !hint.1.is_empty() {
                eprintln!("{}", hint.1)
            }
        }
    }
    if !cli.json
        && let Some(identity) = out["identity"].as_str()
    {
        client.identity_notice(identity)
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/cli.rs"]
mod cli_tests;

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn status_report_shows_commands_only_when_present_and_nonzero() {
        let base = json!({
            "actor_id": "iam-abcde",
            "name": "Ada",
            "description": "",
            "connected": false,
            "joined": [
                {
                    "id": "t-12345",
                    "slug": "review",
                    "title": "Release review",
                    "welcome": "",
                    "tasks": []
                }
            ]
        });

        // Older server / no services: omits Commands line.
        let plain = status_report(&base);
        assert!(!plain.contains("Commands"), "{plain}");

        // Zero counts also omit Commands line.
        let mut zero = base.clone();
        zero["joined"][0]["commands"] = json!({"count": 0, "services": 0});
        assert!(!status_report(&zero).contains("Commands"));

        // Singular service.
        let mut one = base.clone();
        one["joined"][0]["commands"] = json!({"count": 2, "services": 1});
        let report_one = status_report(&one);
        assert!(
            report_one.contains("Commands     2 from 1 service · ting commands --in review"),
            "{report_one}"
        );

        // Plural services and fallback to ting ID when no slug.
        let mut two = base;
        two["joined"][0]["slug"] = Value::Null;
        two["joined"][0]["commands"] = json!({"count": 3, "services": 2});
        let report_two = status_report(&two);
        assert!(
            report_two.contains("Commands     3 from 2 services · ting commands --in t-12345"),
            "{report_two}"
        );
    }
}
