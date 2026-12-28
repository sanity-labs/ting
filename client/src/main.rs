mod delivery;
mod http;
mod restricted;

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
    /// Acting identity, or the identity grant for restricted
    #[arg(long, global = true, conflicts_with = "session")]
    identity: Option<String>,
    #[arg(long, global = true, conflicts_with = "harness", hide = true)]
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
    /// Actor type for this identity
    #[arg(long,value_parser=["agent","human","system"])]
    kind: Option<String>,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    description: Option<String>,
}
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
#[derive(Args)]
struct Details {
    #[arg(long)]
    title: String,
    #[arg(long, default_value = "")]
    description: String,
}
impl Details {
    fn body(self) -> Value {
        json!({"title":self.title,"description":self.description})
    }
}
#[derive(Subcommand)]
enum Create {
    Space(Details),
    Channel {
        /// Defaults to the identity's only joined space
        #[arg(long)]
        space: Option<String>,
        #[command(flatten)]
        details: Details,
    },
}
#[derive(Args, Default)]
struct Visibility {
    #[arg(long, conflicts_with = "all")]
    archived: bool,
    #[arg(long)]
    all: bool,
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
#[derive(Subcommand)]
enum List {
    Spaces(Visibility),
    Channels {
        #[arg(long)]
        space: Option<String>,
        #[command(flatten)]
        visibility: Visibility,
    },
    /// Show all actors, active space members or channel subscribers
    Actors {
        #[arg(long, conflicts_with = "channel")]
        space: Option<String>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long,conflicts_with_all=["inactive","all"])]
        connected: bool,
        #[arg(long, conflicts_with = "all")]
        inactive: bool,
        #[arg(long)]
        all: bool,
    },
}
impl List {
    fn path(self) -> Result<String> {
        Ok(match self {
            Self::Spaces(v) => format!("spaces?filter={}", v.filter()),
            Self::Channels { space, visibility } => {
                let mut path = format!("channels?filter={}", visibility.filter());
                if let Some(id) = space {
                    path += &format!("&space={}", part(&id)?)
                }
                path
            }
            Self::Actors {
                space,
                channel,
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
                if let Some(id) = channel {
                    path += &format!("&channel={}", part(&id)?)
                }
                path
            }
        })
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Manage credentials with NUUM_ADMIN_TOKEN
    #[command(subcommand)]
    Token(Token),
    /// Issue a restricted credential or run a child with it
    Restricted(Box<restricted::Options>),
    /// Create a space or a channel
    #[command(subcommand)]
    Create(Create),
    /// List spaces, channels or actors
    List {
        #[command(subcommand)]
        kind: Option<List>,
    },
    /// Change a space or channel title or description
    Update {
        id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        description: Option<String>,
    },
    /// Archive a space or channel and preserve existing messages
    Archive { id: String },
    /// Listen until stopped. An explicit list replaces saved joins.
    Connect {
        spaces: Vec<String>,
        #[command(flatten)]
        profile: Profile,
        #[arg(long,default_value="auto",value_parser=["auto","stdout","claude","codex","opencode"])]
        deliver: String,
    },
    /// Join a space or channel, even when offline
    Join {
        id: String,
        /// Channel backlog window for indirect messages (default 7d, or all)
        #[arg(long)]
        catch_up: Option<String>,
        /// Optional text on the channel subscription event
        #[arg(long)]
        body: Option<String>,
        #[command(flatten)]
        profile: Profile,
    },
    /// Leave a space or channel and keep unread events
    Leave {
        id: String,
        /// Optional text on the channel subscription event
        #[arg(long)]
        body: Option<String>,
    },
    /// Show the current identity and subscriptions
    Status,
    /// Inspect your identity or set its name, description or kind without connecting
    Iam(Profile),
    #[command(subcommand, hide = true)]
    Profile(Edit),
    /// Send to actors, a channel, or both. Redirect stdin for a long body.
    Send {
        #[arg(required_unless_present_any=["reply","channel"],conflicts_with="reply")]
        space: Option<String>,
        #[arg(long, conflicts_with = "reply")]
        channel: Option<String>,
        #[arg(long,required_unless_present_any=["reply","channel"],conflicts_with="reply")]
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
    /// Browse deliveries in descending inbox order
    Inbox {
        #[arg(hide=true,conflicts_with_all=["space","channel"])]
        id: Option<String>,
        #[arg(long)]
        space: Option<String>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        thread: Option<String>,
        /// Search TLDR text
        #[arg(long)]
        search: Option<String>,
        /// Limit by message age, e.g. 2h or 3d
        #[arg(long)]
        since: Option<String>,
        #[arg(long)]
        before: Option<u64>,
        #[arg(long)]
        after: Option<u64>,
        #[arg(long)]
        unread: bool,
    },
    /// Mark inbox ordinals read or unread
    Mark {
        #[arg(value_parser=["read","unread"])]
        state: String,
        #[arg(required_unless_present = "through")]
        ordinals: Vec<u64>,
        #[arg(long, conflicts_with = "ordinals")]
        through: Option<u64>,
    },
    /// Read a space, channel, inbox ordinal or qualified message
    Read { reference: String },
    /// Pull a batch or mark it read with events ack SPACE BATCH
    #[command(
        override_usage = "nuum events <SPACE> [--wait <SECONDS>]\n       nuum events ack <SPACE> <BATCH>"
    )]
    Events {
        #[arg(required = true)]
        space: String,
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
fn space_path(s: &str) -> Result<String> {
    Ok(format!("spaces/{}", part(s)?))
}
fn resource(id: &str) -> Result<String> {
    if id.starts_with("ch-") {
        Ok(format!("channels/{}", part(id)?))
    } else if id.starts_with("uu") {
        space_path(id)
    } else {
        bail!("Expected a space ID (uu12345) or channel ID (ch-12345)")
    }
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
        text(&v["actor_id"]),
        if desc.is_empty() { "(none)" } else { &desc }
    );
    if let Some(items) = v["joined"].as_array().filter(|a| !a.is_empty()) {
        for item in items {
            s += &format!(
                "\nJoined       {}  {}\n  Cores      (none)",
                text(&item["id"]),
                safe(&item["title"])
            );
            if let Some(channels) = item["channels"].as_array() {
                for ch in channels {
                    s += &format!("\n  Channel    {}  {}", safe(&ch["id"]), safe(&ch["title"]))
                }
            }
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
    } else if v["tldr"].is_string() {
        println!("{}", delivery::summary(v));
        if v.get("read_at_ms").is_some() {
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
        )
    } else if v["actor_id"].is_string() {
        let state = if v["connected"] == true {
            "connected"
        } else if v["active"] == true {
            "offline"
        } else {
            "inactive"
        };
        println!(
            "{}  {}  {}  {state}  {}  last active {}  last connected {}",
            text(&v["actor_id"]),
            text(&v["kind"]),
            safe(&v["name"]),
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
    let admin = matches!(cli.cmd, Cmd::Token(_));
    let needs_identity = match &cli.cmd {
        Cmd::Create(Create::Channel { space, .. }) => space.is_none(),
        Cmd::Read { reference } => reference.contains('.') || reference.parse::<u64>().is_ok(),
        Cmd::Token(_)
        | Cmd::Restricted(_)
        | Cmd::Create(_)
        | Cmd::List { .. }
        | Cmd::Archive { .. }
        | Cmd::Update { .. } => false,
        _ => true,
    };
    let client = Client::new(&cli, admin, needs_identity)?;
    let get = |path: &str| client.call("GET", path, Value::Null);
    let post = |path: &str, b: Value| client.call("POST", path, b);
    let delete = |path: &str| client.call("DELETE", path, Value::Null);
    let resolve = |key: String| -> Result<String> {
        if let Ok(n) = key.parse::<u64>() {
            let row = get(&format!("inbox/{n}"))?;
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
        Cmd::Restricted(options) => return options.run(client, cli.identity),
        Cmd::Token(cmd) => match cmd {
            Token::Mint { label } => post("admin/tokens", json!({"label":label})),
            Token::List => get("admin/tokens"),
            Token::Revoke { id } => delete(&format!("admin/tokens/{}", part(&id)?)),
            Token::RevokeAll => post("admin/tokens/revoke-all", json!({})),
        },
        Cmd::Create(Create::Space(details)) => post("spaces", details.body()),
        Cmd::Create(Create::Channel { space, details }) => {
            let mut body = details.body();
            if let Some(id) = space {
                body["space"] = json!(id)
            }
            post("channels", body)
        }
        Cmd::List { kind } => get(&kind
            .unwrap_or_else(|| List::Spaces(Visibility::default()))
            .path()?),
        Cmd::Archive { id } => post(&format!("{}/archive", resource(&id)?), json!({})),
        Cmd::Update {
            id,
            title,
            description,
        } => {
            let mut body = json!({});
            if let Some(t) = title {
                body["title"] = json!(t)
            }
            if let Some(d) = description {
                body["description"] = json!(d)
            }
            client.call("PATCH", &resource(&id)?, body)
        }
        Cmd::Connect {
            spaces,
            profile,
            deliver,
        } => return delivery::connect(client, spaces, profile.body(), deliver, cli.json),
        Cmd::Join {
            id: n,
            profile,
            catch_up,
            body: note,
        } => {
            let mut body = profile.body();
            if let Some(note) = note {
                body["body"] = json!(note)
            }
            if let Some(age) = catch_up {
                ensure!(n.starts_with("ch-"), "--catch-up requires a channel");
                body["catch_up"] = json!(age);
            }
            client.call("PUT", &format!("{}/join", resource(&n)?), body)
        }
        Cmd::Leave { id: n, body } => client.call(
            "DELETE",
            &format!("{}/join", resource(&n)?),
            body.map_or(Value::Null, |v| json!({"body":v})),
        ),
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
            channel,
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
                if !to.is_empty() {
                    b["to"] = json!(to)
                }
                if let Some(ch) = &channel {
                    ensure!(ch.starts_with("ch-"), "Expected channel ID ch-12345");
                    b["channel"] = json!(ch)
                }
                match n {
                    Some(uu) => space_path(&uu)?,
                    None => resource(channel.as_deref().context("Expected space or channel")?)?,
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
        Cmd::Inbox {
            id,
            space,
            channel,
            from,
            thread,
            search,
            since,
            before,
            after,
            unread,
        } => {
            let prefix = id
                .map(|s| resource(&s).map(|x| x + "/"))
                .transpose()?
                .unwrap_or_default();
            let mut query = url::form_urlencoded::Serializer::new(String::new());
            for (k, v) in [
                ("space", space),
                ("channel", channel),
                ("from", from),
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
            get(&format!("{prefix}inbox?unread={unread}&{}", query.finish()))
        }
        Cmd::Mark {
            state,
            ordinals,
            through,
        } => post(
            "inbox/mark",
            json!({"read":state=="read","ordinals":ordinals,"through":through}),
        ),
        Cmd::Read { reference } => {
            let reference = resolve(reference)?;
            if !reference.contains('.') {
                get(&resource(&reference)?)
            } else {
                let (uu, mid) = qualified(&reference)?;
                get(&format!("{}/events/{mid}", space_path(uu)?))
            }
        }
        Cmd::Events {
            space: n,
            wait,
            args,
        } => match args.as_slice() {
            [uu, b] if n == "ack" && wait == 0 => post(
                &format!("{}/events/{}/ack", space_path(uu)?, part(b)?),
                json!({}),
            ),
            [] if n != "ack" => get(&format!("{}/events?wait={wait}", space_path(&n)?)),
            _ => bail!("Use nuum events <space> [--wait 30] or nuum events ack <space> <batch>"),
        },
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
                "{} ({}, {})\n{}",
                safe(&out["name"]),
                text(&out["actor_id"]),
                text(&out["kind"]),
                safe(&out["description"])
            );
        } else {
            display(&out)
        }
    }
    Ok(())
}
