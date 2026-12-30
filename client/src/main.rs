mod automation;
mod cli;
mod copy;
mod delivery;
mod http;
mod keys;
mod resources;
mod restricted;
mod tui;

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
                } else if all || ting.is_none() {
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
    let state = if v["connected"] == true {
        "Connected"
    } else {
        "Disconnected"
    };
    let desc = safe(&v["description"]);
    let mut s = format!(
        "{state:<13}{}\nDescription  {}",
        attribution(v),
        if desc.is_empty() { "(none)" } else { &desc }
    );
    if let Some(items) = v["joined"].as_array().filter(|a| !a.is_empty()) {
        for item in items {
            s += &format!("\nJoined       {}  {}", handle(item), safe(&item["title"]));
            if item["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
                s += &format!(
                    "\nWelcome      {}",
                    ting_skills::escape(&item["welcome"].to_string())
                )
            }
            if let Some(value) = item.get("tasks") {
                match value.as_array() {
                    None => s += "\nTasks unavailable",
                    Some(rows) if rows.is_empty() => s += "\nNo tasks assigned",
                    Some(rows) => {
                        s += "\nTasks";
                        for row in rows {
                            s += &ting_skills::task_line(row);
                        }
                    }
                }
            }
        }
    } else {
        s += "\nNo tings joined · ting list"
    }
    s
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
    } else if v["id"] == "system" && v["workflows"].is_array() {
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
                println!("#{}  {} ms", v["seq"], v["created_ms"]);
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
        println!("{}", text(&v["reference"]))
    } else if v["title"].is_string() {
        println!(
            "{}{}  {}  {}  {}",
            handle(v),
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
            v["last_activity_ms"]
                .as_i64()
                .map(|n| format!("{n} ms"))
                .unwrap_or_else(|| "never".into()),
            v["last_connected_ms"]
                .as_i64()
                .map(|n| format!("{n} ms"))
                .unwrap_or_else(|| "never".to_owned())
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
    let result = run(cli, host_ting);
    if let Err(e) = &result
        && let Some(err) = e.downcast_ref::<http::HttpError>()
        && err.kind == "structure"
    {
        resources::reject(&err.details, json);
    }
    result
}

fn run(cli: Cli, host_ting: Option<String>) -> Result<()> {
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
        Cmd::Mcp { queries: false } => return Ok(ting_skills::serve(Audience::Client)?),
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
    let client = Client::new(&cli, admin, needs_identity)?;
    let get = |path: &str| client.call("GET", path, Value::Null);
    let post = |path: &str, b: Value| client.call("POST", path, b);
    let delete = |path: &str| client.call("DELETE", path, Value::Null);
    let resolve = |key: String| -> Result<String> {
        if let Ok(n) = key.parse::<u64>() {
            let row = get(&format!("feed/{n}?view=reference"))?;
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
    let mut out = match cmd {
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
            at,
        } => {
            let result = copy::run(
                &client,
                ting.as_deref(),
                &source,
                &dest,
                recursive,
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
            post(&format!("{}/archive", ting_path(&target)?), json!({}))
        }
        Cmd::Resource(action) => {
            return resources::action(&client, host_ting.as_deref(), action, cli.json);
        }
        Cmd::Skill { .. } => unreachable!(),
        Cmd::Mcp { queries: true } => {
            return Ok(ting_skills::serve_queries(
                Audience::Client,
                Some(&|q| post("query", q).map_err(|e| format!("{e:#}"))),
            )?);
        }
        Cmd::Mcp { queries: false } => unreachable!(),
        Cmd::Query { query } => {
            let body = if query == "-" {
                serde_json::from_reader(io::stdin().lock())?
            } else {
                serde_json::from_str(&query)?
            };
            println!("{}", post("query", body)?);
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
            Token::Mint { label } => post("admin/tokens", json!({"label":label})),
            Token::List(_) => get("admin/tokens"),
            Token::Revoke { id } => delete(&format!("admin/tokens/{}", part(&id)?)),
            Token::RevokeAll => post("admin/tokens/revoke-all", json!({})),
        },
        Cmd::Create(details) => post("tings", details.body()),
        Cmd::List {
            kind, visibility, ..
        } => match kind {
            Some(kind) => get(&kind.path()?),
            None => get(&format!("tings?filter={}", visibility.filter())),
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
            client.call("PATCH", &ting_path(&id)?, body)
        }
        Cmd::Connect {
            tings,
            profile,
            deliver,
        } => return delivery::connect(client, tings, profile.body(), deliver, cli.json),
        Cmd::Join { id, profile } => {
            client.call("PUT", &format!("{}/join", ting_path(&id)?), profile.body())
        }
        Cmd::Leave { id } => delete(&format!("{}/join", ting_path(&id)?)),
        Cmd::Status => get("status"),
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
            let body = p.body();
            if body == json!({}) {
                get("status")
            } else {
                post("iam", body)
            }
        }
        Cmd::Profile(Edit::Set(p)) => client.call("PATCH", "me", p.body()),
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
            let target = if let Some(r) = reply {
                let r = resolve(r)?;
                let (ting_id, _) = qualified(&r)?;
                b["reply_to"] = json!(r);
                ting_path(ting_id)?
            } else {
                let refs = to.iter().filter_map(|s| qualifier(s));
                let id = resources::select(&client, ting.as_deref().into_iter().chain(refs))?;
                b["to"] = json!(to);
                ting_path(&id)?
            };
            if let Some(body) = body_input(body)? {
                b["body"] = json!(body)
            }
            let key = request_id.unwrap_or_else(key);
            part(&key)?;
            client
                .send(&format!("{target}/messages"), b, &key)
                .with_context(|| {
                    format!("Send failed. Retry the same message with --request-id {key}")
                })
        }
        Cmd::Messages {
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
        } => {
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
    }
    if !cli.json {
        eprint!("{}", ting_skills::structure::diagnostics(&out));
    }
    if cli.json {
        println!("{out}")
    } else {
        if let Some(identity) = out["identity"].as_str() {
            eprintln!("TING_IDENTITY={identity}")
        }
        if identity {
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
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/cli.rs"]
mod cli_tests;
