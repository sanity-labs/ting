use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use clap::Args;
use std::{ffi::OsString, process::Command, time::SystemTime};

pub fn identity_hint(token: &str) -> Option<String> {
    let bytes = B64.decode(token.strip_prefix("nuum_")?).ok()?;
    let envelope: Value = serde_json::from_slice(&bytes).ok()?;
    let manifest: Value = serde_json::from_str(envelope["c"][0]["i"].as_str()?).ok()?;
    Some(text(&manifest["identity"]).to_owned())
}

#[derive(Args)]
pub struct Options {
    /// JSON object or - for stdin. With no grant flags read JSON from stdin
    #[arg(long, value_name = "JSON", conflicts_with_all = [
        "identity", "name", "description", "space", "channel", "users", "action",
        "manage_spaces", "manage_channels", "manage_subscriptions", "expires"
    ])]
    manifest: Option<String>,
    /// Fixed display name or * for free choice
    #[arg(long)]
    name: Option<String>,
    /// Fixed description or * for free choice
    #[arg(long)]
    description: Option<String>,
    /// Space ID (repeatable), * or subscribed
    #[arg(long, alias = "spaces")]
    space: Vec<String>,
    /// Channel ID (repeatable), * or subscribed
    #[arg(long, alias = "channels")]
    channel: Vec<String>,
    /// Addressable IAM (repeatable), * or channel
    #[arg(long)]
    users: Vec<String>,
    /// Allowed action, resource.read, resource.write, message.send or *
    #[arg(long, alias = "actions")]
    action: Vec<String>,
    /// List, create, edit and archive space metadata
    #[arg(long)]
    manage_spaces: bool,
    /// Manage channels in visible spaces
    #[arg(long)]
    manage_channels: bool,
    /// Change this actor's saved joins
    #[arg(long)]
    manage_subscriptions: bool,
    /// UTC timestamp or duration such as 30m, 24h or 7d
    #[arg(long)]
    expires: Option<String>,
    /// Execute with the new token instead of printing it
    #[arg(last = true, num_args = 1.., value_name = "COMMAND")]
    command: Vec<OsString>,
}

fn deadline(s: String) -> Result<String> {
    if s.contains('T') || s.contains('t') {
        return Ok(s);
    }
    let (unit, digits) = s
        .chars()
        .next_back()
        .map(|c| (c, &s[..s.len() - c.len_utf8()]))
        .context("Missing expiry")?;
    let seconds = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => bail!("Expected a UTC deadline or duration"),
    };
    let delta = digits
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(seconds))
        .and_then(chrono::TimeDelta::try_seconds)
        .context("Invalid duration")?;
    let time = chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .checked_add_signed(delta)
        .context("Invalid expiry")?;
    Ok(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}
impl Options {
    pub fn run(self, client: Client, identity: Option<String>) -> Result<()> {
        let mut manifest = json!({});
        for (field, value) in [
            ("identity", identity),
            ("name", self.name),
            ("description", self.description),
            ("expires", self.expires.map(deadline).transpose()?),
        ] {
            if let Some(v) = value {
                manifest[field] = json!(v)
            }
        }
        for (field, items) in [
            ("spaces", self.space),
            ("channels", self.channel),
            ("users", self.users),
            ("actions", self.action),
        ] {
            if items.is_empty() {
                continue;
            }
            manifest[field] = match items.as_slice() {
                [selector] if matches!(selector.as_str(), "*" | "channel" | "subscribed") => {
                    json!(selector)
                }
                _ => json!(items),
            };
        }
        for (field, enabled) in [
            ("spaces", self.manage_spaces),
            ("channels", self.manage_channels),
            ("subscriptions", self.manage_subscriptions),
        ] {
            if enabled {
                manifest["manage"][field] = json!(true)
            }
        }
        let result = if manifest == json!({}) {
            let raw = match self.manifest.as_deref() {
                Some("-") | None => {
                    ensure!(
                        !io::stdin().is_terminal(),
                        "Provide --manifest JSON, flags or piped JSON"
                    );
                    let mut raw = String::new();
                    io::stdin().read_to_string(&mut raw)?;
                    raw
                }
                Some(s) => s.to_owned(),
            };
            manifest = serde_json::from_str(&raw).context("Invalid JSON manifest")?;
            ensure!(manifest.is_object(), "Expected a manifest object");
            // Keep the original JSON so duplicate keys reach strict server validation.
            client.restrict(&raw)?
        } else {
            ensure!(
                self.manifest.is_none(),
                "Choose a manifest or restriction flags"
            );
            client.restrict(&manifest.to_string())?
        };
        let token = result["token"]
            .as_str()
            .context("Missing restricted credential")?;
        let Some((program, args)) = self.command.split_first() else {
            println!("{token}");
            return Ok(());
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .env("NUUM_TOKEN", token)
            .env_remove("NUUM_ADMIN_TOKEN")
            .env_remove("NUUM_SESSION_ID")
            .env_remove("NUUM_IDENTITY");
        if let Some(s) = manifest["identity"].as_str().filter(|s| *s != "*") {
            command.env("NUUM_IDENTITY", s);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(command.exec()).context("Cannot execute child command")
        }
        #[cfg(not(unix))]
        std::process::exit(command.status()?.code().unwrap_or(1))
    }
}
