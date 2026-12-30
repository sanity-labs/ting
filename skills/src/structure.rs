//! Shared command grammar, discovery and validation output.
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Serialize, Deserialize, Subcommand)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Query {
    /// Explain a named type, its bindings and immediate children
    Type {
        /// Definition name without .yaml
        name: String,
        /// Print its JSON Schema
        #[arg(long)]
        #[serde(default)]
        schema: bool,
    },
    /// List templates grouped by type
    Templates {
        /// Limit the listing to this type
        name: Option<String>,
    },
    /// Inspect parameters, examples, defaults and starting files
    Template {
        /// TYPE/NAME
        name: String,
    },
    /// Check definitions, template examples and the entire tree
    Validate {},
    /// Instantiate a named type atomically. Supply template parameters as --name VALUE
    #[command(
        after_help = "Discover flags with ting structure template TYPE/NAME. Use --param KEY=VALUE for reserved flag names."
    )]
    Create {
        /// Named type
        name: String,
        /// New absolute path
        target: String,
        /// Template name, otherwise use the marked default
        #[arg(long)]
        template: Option<String>,
        /// Preview files and use labeled examples for missing required parameters
        #[arg(long)]
        #[serde(default)]
        dry_run: bool,
        /// Set a template parameter. Repeat for more
        #[arg(long = "param", value_name = "KEY=VALUE")]
        #[serde(default)]
        parameters: Vec<String>,
    },
}

// Translate dynamic template flags before Clap parses the fixed command.
// Keep host options and the in-shell parser's globals in their normal scope.
pub fn arguments(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut args = args.into_iter().peekable();
    let mut result = Vec::new();
    let mut words = 0;
    while let Some(arg) = args.next() {
        let s = arg.to_str().unwrap_or("");
        let key = s.split('=').next().unwrap();
        if matches!(
            key,
            "--identity" | "--harness" | "--session" | "--in" | "--param" | "--template"
        ) {
            let separate = !s.contains('=');
            result.push(arg);
            if separate {
                result.extend(args.next());
            }
            continue;
        }
        if words == 3
            && s.starts_with("--")
            && !matches!(s, "--dry-run" | "--json" | "--help" | "--")
        {
            let mut value = std::ffi::OsString::from("--param=");
            value.push(&s[2..]);
            if !s.contains('=')
                && let Some(next) = args.next_if(|s| !s.to_string_lossy().starts_with("--"))
            {
                value.push("=");
                value.push(next);
            }
            result.push(value);
            continue;
        }
        if !s.starts_with('-') && words < 3 {
            if (words == 1 && s != "structure") || (words == 2 && s != "create") {
                result.push(arg);
                result.extend(args);
                break;
            }
            words += 1;
        }
        result.push(arg);
    }
    hoist_host(result)
}

// structure and history reject their own options next to a subcommand, so a
// host --in written before the subcommand moves to the end of the line.
fn hoist_host(mut v: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    // (is --in, argument count) for a host option
    let width = |s: &str| {
        let n = if s.contains('=') { 1 } else { 2 };
        match s.split('=').next().unwrap() {
            "--in" => Some((true, n)),
            "--identity" | "--harness" | "--session" => Some((false, n)),
            _ => None,
        }
    };
    let word = |v: &[std::ffi::OsString], mut i: usize| {
        while i < v.len() {
            let s = v[i].to_str().unwrap_or("");
            match width(s) {
                Some((_, n)) => i += n,
                None if s.starts_with('-') => i += 1,
                None => return i,
            }
        }
        i
    };
    let command = word(&v, 1);
    if !matches!(
        v.get(command).and_then(|s| s.to_str()),
        Some("structure" | "history")
    ) {
        return v;
    }
    let mut i = command + 1;
    while i < v.len() {
        let s = v[i].to_str().unwrap_or("");
        match width(s) {
            Some((true, n)) => {
                let moved: Vec<_> = v.drain(i..(i + n).min(v.len())).collect();
                let at = v.iter().position(|a| a == "--").unwrap_or(v.len());
                v.splice(at..at, moved);
                break;
            }
            Some((_, n)) => i += n,
            None if s.starts_with('-') => i += 1,
            None => break,
        }
    }
    v
}

use std::{collections::BTreeMap, fmt::Write};
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn workflows(v: &Value) -> String {
    let kinds = rows(&v["workflows"]);
    if kinds.is_empty() {
        "No workflows.".into()
    } else {
        format!(
            "Workflows  {}",
            kinds.iter().map(text).collect::<Vec<_>>().join(", ")
        )
    }
}
fn label(t: &Value) -> String {
    format!(
        "{}{}",
        text(&t["name"]),
        if t["default"] == true {
            " (default)"
        } else {
            ""
        }
    )
}
fn list(out: &mut String, t: &Value) {
    for p in rows(&t["bindings"]) {
        writeln!(out, "  {}", text(p)).unwrap()
    }
    for template in rows(&t["templates"]) {
        writeln!(
            out,
            "  {:20} {}",
            label(template),
            text(&template["description"])
        )
        .unwrap();
    }
}
fn patterns(out: &mut String, t: &Value) {
    if let Some(map) = t["patterns"].as_object() {
        for (key, re) in map {
            writeln!(out, "    {key}  {}", text(re)).unwrap()
        }
    }
}
pub fn render(v: &Value) -> String {
    let mut out = String::new();
    match text(&v["structure"]) {
        "absent" => {
            return "No structure defined. Start with /.config/structure/root.yaml\n".into();
        }
        "validate" => return "Structure valid.\n".into(),
        "schema" => {
            return format!(
                "{}\n",
                serde_json::to_string_pretty(&v["document"]).unwrap()
            );
        }
        "catalog" => {
            for group in ["types", "unbound"] {
                if group == "unbound" && !rows(&v[group]).is_empty() {
                    out += "Unbound definitions\n"
                }
                for t in rows(&v[group]) {
                    let name = text(&t["name"]);
                    writeln!(out, "{name}  {} {}", text(&t["purpose"]), text(&t["usage"])).unwrap();
                    list(&mut out, t);
                    if rows(&t["templates"]).is_empty() {
                        writeln!(out, "  No templates. See ting structure type {name}").unwrap()
                    }
                    out.push('\n');
                }
            }
            if out.is_empty() {
                out += if v["templates_only"] == true {
                    "No templates.\n"
                } else {
                    "No named bindings.\n"
                }
            }
            out += "Inspect  ting structure /  ·  ting structure type TYPE  ·  ting structure template TYPE/NAME\n";
        }
        "detail" => {
            let state = match v["exists"].as_bool() {
                Some(true) => ", exists",
                Some(false) => ", not yet created",
                None => "",
            };
            let messages = if v["addressable"] == true {
                "Messages welcome here."
            } else {
                "No messages."
            };
            writeln!(
                out,
                "{} {} {}{state}. {messages} {}",
                text(&v["path"]),
                text(&v["type"]),
                text(&v["summary"]),
                workflows(v)
            )
            .unwrap();
            for k in ["purpose", "usage"] {
                if !text(&v[k]).is_empty() {
                    writeln!(out, "{}", text(&v[k])).unwrap()
                }
            }
            if v["matched"].is_string() {
                writeln!(
                    out,
                    "Matched  {} in {}",
                    text(&v["matched"]),
                    text(&v["declaration"])
                )
                .unwrap()
            }
            if let Some(values) = v["values"].as_object() {
                for (k, s) in values {
                    writeln!(out, "  {k} = {}", text(s)).unwrap()
                }
            }
            patterns(&mut out, v);
            if v["source"].is_string() {
                writeln!(out, "Rules    {}", text(&v["source"])).unwrap()
            }
            if v["schema"].is_string() {
                writeln!(out, "Schema   {}  (--schema)", text(&v["schema"])).unwrap()
            }
            for c in rows(&v["children"]) {
                writeln!(
                    out,
                    "{:<12} {:18} {} {} {}{}{}",
                    text(&c["presence"]),
                    text(&c["matched"]),
                    text(&c["type"]),
                    text(&c["summary"]),
                    text(&c["purpose"]),
                    if c["addressable"] == true {
                        "  Messages welcome."
                    } else if v["addressable"] == true {
                        "  Send to the folder."
                    } else {
                        ""
                    },
                    if !rows(&c["workflows"]).is_empty() || !rows(&v["workflows"]).is_empty() {
                        format!("  {}", workflows(c))
                    } else {
                        String::new()
                    }
                )
                .unwrap();
                patterns(&mut out, c);
            }
            if v["additional"] == true {
                out += "Additional entries allowed.\n"
            }
            list(&mut out, v);
        }
        "template" => {
            writeln!(
                out,
                "{}/{}\n{}",
                text(&v["type"]),
                label(v),
                text(&v["description"])
            )
            .unwrap();
            for required in [true, false] {
                let mut heading = true;
                if let Some(params) = v["parameters"].as_object() {
                    for (key, p) in params.iter().filter(|(_, p)| p["required"] == required) {
                        if heading {
                            out += if required {
                                "\nRequired\n"
                            } else {
                                "\nOptional\n"
                            };
                            heading = false;
                        }
                        let (how, val) = if required {
                            ("Example", &p["example"])
                        } else {
                            ("Default", &p["default"])
                        };
                        let choices = if let Some(options) = p["enum"].as_array() {
                            options
                                .iter()
                                .map(|v| {
                                    v.as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| v.to_string())
                                })
                                .collect::<Vec<_>>()
                                .join(" | ")
                        } else {
                            text(&p["type"]).into()
                        };
                        writeln!(
                            out,
                            "  --{key}  {choices}  {}  {how} {val}",
                            text(&p["description"])
                        )
                        .unwrap()
                    }
                }
            }
            writeln!(
                out,
                "\nCreates  {}",
                rows(&v["paths"])
                    .iter()
                    .map(text)
                    .collect::<Vec<_>>()
                    .join("  ")
            )
            .unwrap();
            if let Some(cmd) = v["preview"].as_str() {
                writeln!(out, "Preview  {cmd}").unwrap()
            } else {
                writeln!(
                    out,
                    "Choose a free path under a valid parent. See ting structure type {}",
                    text(&v["type"])
                )
                .unwrap()
            }
        }
        "create" => {
            if v["dry_run"] == true {
                out += "Preview\n";
                for k in rows(&v["examples"]).iter().map(text) {
                    writeln!(out, "Example --{k} {}", v["values"][k]).unwrap()
                }
                for entry in rows(&v["paths"]) {
                    writeln!(
                        out,
                        "{}{}",
                        text(&entry["path"]),
                        if entry["kind"] == "folder" {
                            "/"
                        } else if entry["binary"] == true {
                            " (binary)"
                        } else {
                            ""
                        }
                    )
                    .unwrap();
                    if let Some(s) = entry["content"].as_str() {
                        out += s;
                        if !s.ends_with('\n') {
                            out.push('\n')
                        }
                    }
                }
            } else {
                writeln!(
                    out,
                    "Created {} from {}",
                    text(&v["path"]),
                    text(&v["template"])
                )
                .unwrap()
            }
        }
        _ => return format!("{v}\n"),
    }
    out.lines()
        .map(|line| {
            format!(
                "{}\n",
                crate::escape(if v["structure"] == "create" {
                    line
                } else {
                    line.trim_end()
                })
            )
        })
        .collect()
}

pub fn diagnostics(v: &Value) -> String {
    let mut out = String::new();
    if v["committed"] == false {
        out += "Nothing committed. No messages sent.\n"
    }
    for recommended in [false, true] {
        let mut groups = BTreeMap::<&str, BTreeMap<String, Vec<&str>>>::new();
        for f in rows(&v["findings"])
            .iter()
            .filter(|f| (f["severity"] == "recommended") == recommended)
        {
            let p = text(&f["path"]);
            let (parent, name) = p
                .rsplit_once('/')
                .map_or(("", p), |(dir, n)| (&p[..dir.len() + 1], n));
            let mut msg = text(&f["message"]).to_string();
            if let Some(s) = f["suggestion"]
                .as_str()
                .filter(|_| f["code"] != "missing" && f["code"] != "schema")
            {
                msg += &format!(". {s}")
            }
            groups
                .entry(parent)
                .or_default()
                .entry(msg)
                .or_default()
                .push(name);
        }
        if recommended && !groups.is_empty() {
            out += "Recommended\n"
        }
        for (parent, entries) in groups {
            if (entries.len() > 1 || entries.values().any(|names| names.len() > 1))
                && !parent.is_empty()
            {
                writeln!(out, "{}", crate::escape(parent)).unwrap()
            }
            for (msg, names) in &entries {
                let prefix = if entries.len() > 1 || names.len() > 1 {
                    "  "
                } else {
                    parent
                };
                writeln!(
                    out,
                    "{}{}  {}",
                    crate::escape(prefix),
                    crate::escape(&names.join(", ")),
                    crate::escape(msg)
                )
                .unwrap()
            }
        }
    }
    out
}
