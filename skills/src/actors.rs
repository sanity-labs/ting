//! Shared declaration, validation and CLI for commands sent to an actor.
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::fmt::Write;

pub fn slug(s: &str) -> bool {
    crate::resources::is_slug(s)
        && !matches!(s, "me" | "none" | "declare" | "system")
        && !s.starts_with("iam-")
}

pub fn qualifier(s: &str) -> Option<&str> {
    crate::resources::qualifier(s).or_else(|| {
        let (ting, local) = s.split_once(':')?;
        (crate::resources::is_slug(ting) && slug(local)).then_some(ting)
    })
}

#[derive(Args)]
pub struct Options {
    /// Actor ID or slug. Use declare to replace your commands from JSON on stdin
    pub actor: Option<String>,
    /// Command name followed by its named options. Use COMMAND --help for details
    #[arg(trailing_var_arg = true, value_name = "COMMAND")]
    pub args: Vec<String>,
    /// Select the ting in which to send the command
    #[arg(long = "in")]
    pub ting: Option<String>,
    /// Retry an identical invocation with this key
    #[arg(long)]
    pub request_id: Option<String>,
    #[arg(skip)]
    pub help: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    pub commands: Vec<Command>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub name: String,
    pub doc: String,
    #[serde(default)]
    pub params: Vec<Parameter>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    name: String,
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default)]
    required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    doc: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    values: Vec<String>,
}

#[derive(Serialize, Deserialize, Copy, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Text,
    Flag,
    Number,
    Enum,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Invocation {
    pub name: String,
    #[serde(default)]
    pub args: Map<String, Value>,
}

impl Declaration {
    pub fn validate(&self) -> Result<(), String> {
        let valid = |s: &str| {
            s.len() <= 63
                && s.starts_with(|c: char| c.is_ascii_lowercase())
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        };
        let mut names = BTreeSet::new();
        for c in &self.commands {
            if !valid(&c.name) || !names.insert(&c.name) || c.doc.trim().is_empty() {
                return Err(format!(
                    "Invalid or repeated command {}. Supply a name and documentation.",
                    c.name
                ));
            }
            let mut params = BTreeSet::new();
            for p in &c.params {
                if !valid(&p.name)
                    || matches!(
                        p.name.as_str(),
                        "in" | "help" | "json" | "request-id" | "identity" | "harness" | "session"
                    )
                    || !params.insert(&p.name)
                    || (p.kind == Kind::Enum && p.values.is_empty())
                    || (p.kind != Kind::Enum && !p.values.is_empty())
                    || p.values.iter().any(|s| s.is_empty())
                    || p.values.iter().collect::<BTreeSet<_>>().len() != p.values.len()
                {
                    return Err(format!(
                        "Invalid, reserved or repeated option --{} on {}",
                        p.name, c.name
                    ));
                }
            }
        }
        Ok(())
    }
    pub fn find(&self, name: &str) -> Result<&Command, String> {
        self.commands
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| format!("Unknown command {name}"))
    }
}

impl Command {
    pub fn check(&self, args: &Map<String, Value>) -> Result<(), String> {
        for k in args.keys() {
            if !self.params.iter().any(|p| &p.name == k) {
                return Err(format!("Unknown option --{k}"));
            }
        }
        for p in &self.params {
            let Some(v) = args.get(&p.name) else {
                if p.required {
                    return Err(format!("Missing --{}", p.name));
                }
                continue;
            };
            if !match p.kind {
                Kind::Text => v.is_string(),
                Kind::Flag => v.is_boolean(),
                Kind::Number => v.is_number(),
                Kind::Enum => p.values.iter().any(|s| v == s),
            } {
                return Err(format!("Invalid --{} (expected {})", p.name, p.label()));
            }
        }
        Ok(())
    }
    pub fn help(&self, actor: &str, host: bool) -> String {
        let mut out = format!(
            "ting commands {actor} {} [OPTIONS]\n\n{}\n",
            self.name,
            crate::escape(&self.doc)
        );
        for p in &self.params {
            let flag = format!("--{} {}", p.name, p.label());
            let _ = writeln!(
                out,
                "  {flag:24} {}{}",
                crate::escape(&p.doc),
                if p.required { " (required)" } else { "" }
            );
        }
        if host {
            out.push_str("  --in TING                 Ting to send the command in\n");
            out.push_str("  --request-id KEY          Retry an identical invocation\n");
        }
        out
    }
    pub fn parse(&self, opt: &mut Options, json_mode: &mut bool) -> Result<Invocation, String> {
        let mut args = Map::new();
        let mut words = opt.args.iter().skip(1);
        while let Some(word) = words.next() {
            match word.as_str() {
                "--help" | "-h" => {
                    opt.help = true;
                    continue;
                }
                "--json" => {
                    *json_mode = true;
                    continue;
                }
                _ => {}
            }
            let option = word
                .strip_prefix("--")
                .ok_or_else(|| format!("Expected an option, got {word}"))?;
            let (name, inline) = option
                .split_once('=')
                .map_or((option, None), |(n, v)| (n, Some(v)));
            let mut value = || {
                inline
                    .or_else(|| {
                        words
                            .next()
                            .map(String::as_str)
                            .filter(|v| !v.starts_with("--") && *v != "-h")
                    })
                    .ok_or_else(|| format!("Missing value for --{name}"))
            };
            if matches!(name, "in" | "request-id") {
                let slot = if name == "in" {
                    &mut opt.ting
                } else {
                    &mut opt.request_id
                };
                if slot.replace(value()?.to_owned()).is_some() {
                    return Err(format!("Repeated --{name}"));
                }
                continue;
            }
            let p = self
                .params
                .iter()
                .find(|p| p.name == name)
                .ok_or_else(|| format!("Unknown option --{name}"))?;
            let v = match p.kind {
                Kind::Flag if inline.is_none() => json!(true),
                Kind::Flag | Kind::Number => serde_json::from_str(value()?)
                    .map_err(|_| format!("Expected {} for --{name}", p.label()))?,
                _ => json!(value()?),
            };
            if args.insert(name.to_owned(), v).is_some() {
                return Err(format!("Repeated --{name}"));
            }
        }
        if !opt.help {
            self.check(&args)?
        }
        Ok(Invocation {
            name: self.name.clone(),
            args,
        })
    }
}
impl Parameter {
    fn label(&self) -> String {
        match self.kind {
            Kind::Text => "TEXT".into(),
            Kind::Flag => "".into(),
            Kind::Number => "NUMBER".into(),
            Kind::Enum => crate::escape(&self.values.join("|")),
        }
    }
}

pub fn describe(actor: &Value) -> String {
    let text = |v: &Value| crate::escape(v.as_str().unwrap_or_default());
    let mut out = format!("{} ({})\n", text(&actor["name"]), text(&actor["id"]));
    if actor["dismissed"] == true {
        out.push_str("Dismissed. Direct messages and commands are unavailable until recall.\n");
    }
    if let Some(slug) = actor["slug"].as_str() {
        let _ = writeln!(out, "Published as {}", crate::escape(slug));
    }
    if let Some(description) = actor["description"].as_str().filter(|s| !s.is_empty()) {
        let _ = writeln!(out, "{}", crate::escape(description));
    }
    if let Some(items) = actor["commands"].as_array().filter(|c| !c.is_empty()) {
        out.push_str("\nCommands\n");
        for c in items {
            let summary = c["doc"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            let _ = writeln!(out, "  {:18} {}", text(&c["name"]), crate::escape(summary));
        }
        let _ = writeln!(
            out,
            "\nUse ting commands {} <command> --help for options.",
            actor["slug"]
                .as_str()
                .or(actor["id"].as_str())
                .unwrap_or_default()
        );
    } else {
        out.push_str("No commands declared.\n")
    }
    out
}
