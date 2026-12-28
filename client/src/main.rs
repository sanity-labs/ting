mod delivery;
mod http;

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use http::Client;
use rand::{Rng, rngs::OsRng};
use serde_json::{Value, json};
use std::io::{self, IsTerminal, Read};

#[derive(Parser)]
#[command(
    version,
    about = "Nuum agent messaging. Set NUUM_URL and NUUM_TOKEN, or NUUM_ADMIN_TOKEN for token commands."
)]
struct Cli {
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true, conflicts_with = "harness")]
    session: Option<String>,
    #[arg(long,global=true,value_parser=["claude","codex","opencode"])]
    harness: Option<String>,
    #[arg(long, global = true)]
    cursor: Option<String>,
    #[arg(long, global = true)]
    limit: Option<usize>,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Args)]
struct Profile {
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    description: Option<String>,
}
impl Profile {
    fn body(self) -> Value {
        let mut b = json!({});
        if let Some(v) = self.name {
            b["name"] = json!(v)
        }
        if let Some(v) = self.description {
            b["description"] = json!(v)
        }
        b
    }
}
#[derive(Subcommand)]
enum Token {
    Mint {
        #[arg(long)]
        label: String,
    },
    List,
    Revoke {
        id: String,
    },
    RevokeAll,
}
#[derive(Subcommand)]
enum Edit {
    Set(Profile),
}
#[derive(Subcommand)]
enum Cmd {
    /// Manage credentials with NUUM_ADMIN_TOKEN
    #[command(subcommand)]
    Token(Token),
    /// Create a nuum without joining it
    Create {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        description: String,
    },
    /// List accessible nuums
    List {
        #[arg(long, conflicts_with = "all")]
        archived: bool,
        #[arg(long)]
        all: bool,
    },
    /// Stop writes and preserve history
    Archive { nuum: String },
    /// Listen until stopped. An explicit list replaces saved joins.
    Connect {
        nuums: Vec<String>,
        #[command(flatten)]
        profile: Profile,
        #[arg(long,default_value="auto",value_parser=["auto","stdout","claude","codex","opencode"])]
        deliver: String,
    },
    /// Add a subscription, even when offline
    Join {
        nuum: String,
        #[command(flatten)]
        profile: Profile,
    },
    /// Stop listening to one nuum and keep unread events
    Leave { nuum: String },
    /// Show the current identity and subscriptions
    Status,
    #[command(subcommand)]
    /// Update your global display name or description
    Profile(Edit),
    /// List members active within the last seven days
    Members {
        nuum: String,
        #[arg(long,conflicts_with_all=["inactive","all"])]
        connected: bool,
        #[arg(long, conflicts_with = "all")]
        inactive: bool,
        #[arg(long)]
        all: bool,
    },
    /// Send a DM or reply to all other participants. Redirect stdin for a long body.
    Send {
        #[arg(required_unless_present = "reply", conflicts_with = "reply")]
        nuum: Option<String>,
        #[arg(long, required_unless_present = "reply", conflicts_with = "reply")]
        to: Vec<String>,
        #[arg(long)]
        reply: Option<String>,
        #[arg(long)]
        tldr: String,
        #[arg(long)]
        body: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Browse event summaries across saved joins or one nuum
    Inbox {
        nuum: Option<String>,
        #[arg(long)]
        unread: bool,
    },
    /// Read a qualified message and its body without acknowledging it
    Read { reference: String },
    /// Pull a batch or mark it read with events ack NUUM BATCH
    #[command(
        override_usage = "nuum events <NUUM> [--wait <SECONDS>]\n       nuum events ack <NUUM> <BATCH>"
    )]
    Events {
        #[arg(required = true)]
        nuum: String,
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=30))]
        wait: u64,
        #[arg(num_args=0..=2)]
        args: Vec<String>,
    },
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
fn nuum(s: &str) -> Result<String> {
    Ok(format!("nuums/{}", part(s)?))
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
    let mut result = String::new();
    for c in text(v).chars() {
        if c.is_control() {
            result.extend(c.escape_default());
        } else {
            result.push(c);
        }
    }
    result
}
fn status(v: &Value) -> String {
    let state = if v["connected"] == true {
        "Connected"
    } else {
        "Disconnected"
    };
    let desc = safe(&v["description"]);
    let mut s = format!(
        "{state:<13}{} ({})\nDescription  {}",
        safe(&v["name"]),
        text(&v["agent_id"]),
        if desc.is_empty() { "(none)" } else { &desc }
    );
    if let Some(items) = v["joined"].as_array().filter(|a| !a.is_empty()) {
        for item in items {
            s += &format!(
                "\nJoined       {}  {}\n  Cores      (none)",
                text(&item["id"]),
                safe(&item["title"])
            )
        }
    } else {
        s += "\nJoined       (none)"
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
        println!("{}", status(v))
    } else if let Some(token) = v["token"].as_str() {
        println!("{token}")
    } else if let Some(events) = v["events"].as_array() {
        if !events.is_empty() {
            println!("{}", delivery::render(v))
        }
    } else if v["tldr"].is_string() {
        println!("{}", delivery::summary(v));
        if v["seq"].is_number() {
            println!(
                "  {}",
                if v["read_at_ms"].is_null() {
                    "Unread"
                } else {
                    "Read"
                }
            )
        }
        if let Some(body) = v["body"].as_str() {
            println!("\n{body}")
        }
    } else if v["reference"].is_string() {
        println!("{}", text(&v["reference"]))
    } else if v["title"].is_string() {
        println!(
            "{}  {}  {}  {}",
            text(&v["id"]),
            safe(&v["title"]),
            text(&v["state"]),
            safe(&v["description"])
        )
    } else if v["agent_id"].is_string() {
        let state = if v["connected"] == true {
            "connected"
        } else if v["active"] == true {
            "offline"
        } else {
            "inactive"
        };
        println!(
            "{}  {}  {state}  {}  last seen {} ms",
            text(&v["agent_id"]),
            safe(&v["name"]),
            safe(&v["description"]),
            v["last_connected_ms"]
        )
    } else {
        println!("{v}")
    }
}
fn main() -> Result<()> {
    let cli = Cli::parse();
    let admin = matches!(cli.cmd, Cmd::Token(_));
    let needs_identity = !matches!(
        cli.cmd,
        Cmd::Token(_)
            | Cmd::Create { .. }
            | Cmd::List { .. }
            | Cmd::Archive { .. }
            | Cmd::Members { .. }
    );
    let client = Client::new(&cli, admin, needs_identity)?;
    let get = |path: &str| client.call("GET", path, Value::Null);
    let post = |path: &str, b: Value| client.call("POST", path, b);
    let delete = |path: &str| client.call("DELETE", path, Value::Null);
    let mut out = match cli.cmd {
        Cmd::Token(cmd) => match cmd {
            Token::Mint { label } => post("admin/tokens", json!({"label":label})),
            Token::List => get("admin/tokens"),
            Token::Revoke { id } => delete(&format!("admin/tokens/{}", part(&id)?)),
            Token::RevokeAll => post("admin/tokens/revoke-all", json!({})),
        },
        Cmd::Create { title, description } => {
            post("nuums", json!({"title":title,"description":description}))
        }
        Cmd::List { archived, all } => get(&format!(
            "nuums?filter={}",
            if all {
                "all"
            } else if archived {
                "archived"
            } else {
                "live"
            }
        )),
        Cmd::Archive { nuum: n } => post(&format!("{}/archive", nuum(&n)?), json!({})),
        Cmd::Connect {
            nuums,
            profile,
            deliver,
        } => return delivery::connect(client, nuums, profile.body(), deliver, cli.json),
        Cmd::Join { nuum: n, profile } => {
            client.call("PUT", &format!("{}/join", nuum(&n)?), profile.body())
        }
        Cmd::Leave { nuum: n } => delete(&format!("{}/join", nuum(&n)?)),
        Cmd::Status => get("status"),
        Cmd::Profile(Edit::Set(p)) => client.call("PATCH", "me", p.body()),
        Cmd::Members {
            nuum: n,
            connected,
            inactive,
            all,
        } => {
            let filter = if all {
                "all"
            } else if connected {
                "connected"
            } else if inactive {
                "inactive"
            } else {
                "active"
            };
            get(&format!("{}/members?filter={filter}", nuum(&n)?))
        }
        Cmd::Send {
            nuum: n,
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
                let (uu, _) = qualified(&r)?;
                b["reply_to"] = json!(r);
                nuum(uu)?
            } else {
                b["to"] = json!(to);
                nuum(n.as_deref().context("Expected nuum ID")?)?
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
        Cmd::Inbox { nuum: n, unread } => {
            let prefix = n
                .map(|s| nuum(&s).map(|x| x + "/"))
                .transpose()?
                .unwrap_or_default();
            get(&format!("{prefix}inbox?unread={unread}"))
        }
        Cmd::Read { reference } => {
            let (uu, mid) = qualified(&reference)?;
            get(&format!("{}/messages/{mid}", nuum(uu)?))
        }
        Cmd::Events {
            nuum: n,
            wait,
            args,
        } => match args.as_slice() {
            [uu, b] if n == "ack" && wait == 0 => {
                post(&format!("{}/events/{}/ack", nuum(uu)?, part(b)?), json!({}))
            }
            [] if n != "ack" => get(&format!("{}/events?wait={wait}", nuum(&n)?)),
            _ => bail!("Use nuum events <nuum> [--wait 30] or nuum events ack <nuum> <batch>"),
        },
    }?;
    if out["joined"].is_array() {
        out["identity_source"] = json!(client.source)
    }
    if cli.json {
        println!("{out}")
    } else {
        if let Some(session) = out["session"].as_str() {
            eprintln!("NUUM_SESSION_ID={session}")
        }
        display(&out)
    }
    Ok(())
}
