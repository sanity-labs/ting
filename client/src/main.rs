mod cli;
mod copy;
mod delivery;
mod http;
mod resources;
mod restricted;

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use cli::*;
use http::Client;
use nuum_skills::{Audience, resources::Action};
use rand::{Rng, rngs::OsRng};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Read};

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
        json!({"title":self.title,"description":self.description,"welcome":self.welcome})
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
            Self::Spaces(v) => format!("spaces?filter={}", v.filter()),
            Self::Actors {
                space,
                connected,
                inactive,
                all,
            } => {
                let filter = if connected {
                    "connected"
                } else if inactive {
                    "inactive"
                } else if all || space.is_none() {
                    "all"
                } else {
                    "active"
                };
                let mut path = format!("actors?filter={filter}");
                if let Some(id) = space {
                    path += &format!("&space={}", part(&id)?)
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
    let (uu, msg) = s
        .split_once('.')
        .context("Expected uu12345.msg-123456789abc")?;
    Ok((part(uu)?, part(msg)?))
}
fn space_path(s: &str) -> Result<String> {
    ensure!(
        s.starts_with("uu") && s.len() == 7,
        "Expected a space ID (uu12345)"
    );
    Ok(format!("spaces/{}", part(s)?))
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
    nuum_skills::escape(text(v))
}
fn attribution(v: &Value) -> String {
    nuum_skills::actor(text(&v["actor_id"]), v["name"].as_str())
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
            s += &format!(
                "\nJoined       {}  {}",
                text(&item["id"]),
                safe(&item["title"])
            );
            if item["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
                s += &format!(
                    "\nWelcome      {}",
                    nuum_skills::escape(&item["welcome"].to_string())
                )
            }
            if let Some(value) = item.get("tasks") {
                match value.as_array() {
                    None => s += "\nTasks unavailable",
                    Some(rows) if rows.is_empty() => s += "\nNo tasks assigned",
                    Some(rows) => {
                        s += "\nTasks";
                        for row in rows {
                            s += &nuum_skills::task_line(row);
                        }
                    }
                }
            }
        }
    } else {
        s += "\nNo spaces joined · nuum list spaces"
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
    } else if let Some(events) = v["events"].as_array() {
        if !events.is_empty() {
            println!("{}", delivery::render(v))
        }
    } else if v["id"] == "system" && v["workflows"].is_array() {
        println!("system  {}", safe(&v["because"]));
    } else if v["target"].is_string() && v["id"].as_str().is_some_and(|id| id.starts_with("sub-")) {
        let mut line = format!("{}  {}", safe(&v["reference"]), safe(&v["target"]));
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
            text(&v["id"]),
            v["space"]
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
                nuum_skills::escape(&v["welcome"].to_string())
            )
        }
    } else if v["actor_id"].is_string() {
        let state = if v["connected"] == true {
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
        )
    } else {
        println!("{v}")
    }
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Skill { topic } => return Ok(Audience::Client.show(topic, cli.json)?),
        Cmd::Mcp { queries: false } => return Ok(nuum_skills::serve(Audience::Client)?),
        _ => {}
    }
    let admin = matches!(cli.cmd, Cmd::Token(_));
    let needs_identity = match &cli.cmd {
        Cmd::Resource(Action::Archive { target }) => {
            target.contains(':') || target.starts_with('/') || target.starts_with("res-")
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
    let identity = matches!(cli.cmd, Cmd::Iam(_));
    let mut out = match cli.cmd {
        Cmd::Exec {
            space,
            script,
            read_only,
            message,
            request_id,
        } => {
            return resources::exec(
                &client, space, script, read_only, message, request_id, cli.json,
            );
        }
        Cmd::Cp {
            source,
            dest,
            recursive,
            at,
        } => {
            let result = copy::run(&client, &source, &dest, recursive, at, cli.json)?;
            if dest == "-" {
                return Ok(());
            }
            Ok(result)
        }
        Cmd::Resource(Action::Archive { target }) if !needs_identity => {
            post(&format!("{}/archive", space_path(&target)?), json!({}))
        }
        Cmd::Resource(action) => return resources::action(&client, action, cli.json),
        Cmd::Skill { .. } => unreachable!(),
        Cmd::Mcp { queries: true } => {
            return Ok(nuum_skills::serve_queries(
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
        Cmd::Restricted(options) => return options.run(client, cli.identity),
        Cmd::Token(cmd) => match cmd {
            Token::Mint { label } => post("admin/tokens", json!({"label":label})),
            Token::List(_) => get("admin/tokens"),
            Token::Revoke { id } => delete(&format!("admin/tokens/{}", part(&id)?)),
            Token::RevokeAll => post("admin/tokens/revoke-all", json!({})),
        },
        Cmd::Create(Create::Space(details)) => post("spaces", details.body()),
        Cmd::List { kind, .. } => get(&kind
            .unwrap_or_else(|| List::Spaces(Visibility::default()))
            .path()?),
        Cmd::Update {
            id,
            title,
            description,
            welcome,
        } => {
            let mut body = json!({});
            if let Some(t) = title {
                body["title"] = json!(t)
            }
            if let Some(d) = description {
                body["description"] = json!(d)
            }
            if let Some(w) = welcome {
                body["welcome"] = json!(w)
            }
            client.call("PATCH", &space_path(&id)?, body)
        }
        Cmd::Connect {
            spaces,
            profile,
            deliver,
        } => return delivery::connect(client, spaces, profile.body(), deliver, cli.json),
        Cmd::Join { id, profile } => {
            client.call("PUT", &format!("{}/join", space_path(&id)?), profile.body())
        }
        Cmd::Leave { id } => delete(&format!("{}/join", space_path(&id)?)),
        Cmd::Status => get("status"),
        Cmd::Iam(p) => {
            let body = p.body();
            if body == json!({}) {
                get("status")
            } else {
                post("iam", body)
            }
        }
        Cmd::Profile(Edit::Set(p)) => client.call("PATCH", "me", p.body()),
        Cmd::Send {
            space: n,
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
                let (uu, _) = qualified(&r)?;
                b["reply_to"] = json!(r);
                space_path(uu)?
            } else {
                let named = to.iter().find_map(|s| nuum_skills::resources::qualifier(s));
                b["to"] = json!(to);
                match n {
                    Some(uu) => space_path(&uu)?,
                    None => space_path(&resources::space(&client, named)?)?,
                }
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
            space,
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
            let named = to.as_deref().and_then(nuum_skills::resources::qualifier);
            let uu = resources::space(&client, space.as_deref().or(named))?;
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
            let page = get(&format!("{}/messages?{}", space_path(&uu)?, q.finish()))?;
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
                space,
                after,
                limit,
                wait,
            } => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                query
                    .append_pair("after", &after.to_string())
                    .append_pair("limit", &limit.to_string())
                    .append_pair("wait", &wait.to_string());
                if let Some(space) = space {
                    query.append_pair("space", &space);
                }
                get(&format!("feed/poll?{}", query.finish()))
            }
            FeedAction::Change(op) => resources::subscribe(&client, op),
            FeedAction::Subscriptions {
                space, matching, ..
            } => {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if let Some(space) = space {
                    query.append_pair("space", &space);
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
            space,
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
                ("space", space),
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
                "For a feed ordinal use nuum feed show {reference}"
            );
            if !reference.contains('.') {
                get(&space_path(&reference)?)
            } else {
                let (uu, mid) = qualified(&reference)?;
                get(&format!("{}/events/{mid}", space_path(uu)?))
            }
        }
    }?;
    if out["joined"].is_array() {
        out["identity_source"] = json!(client.source);
        if !client.harness.is_empty() {
            out["harness"] = json!(client.harness)
        }
    }
    if cli.json {
        println!("{out}")
    } else {
        if let Some(identity) = out["identity"].as_str() {
            eprintln!("NUUM_IDENTITY={identity}")
        }
        if identity {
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
