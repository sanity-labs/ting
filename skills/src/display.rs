//! Text shared by the CLI, native deliveries and Bashkit.
use serde_json::{Value, json};
use std::fmt::Write;
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn safe(v: &Value) -> String {
    crate::escape(text(v))
}
/// Relative time for human output.
pub fn ago(ms: i64, now: i64) -> String {
    let secs = (now - ms).max(0) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}
pub fn ago_value(v: &Value, now: i64) -> String {
    v.as_i64().map_or_else(|| "never".into(), |ms| ago(ms, now))
}
pub fn summary(v: &Value) -> String {
    let ting_id = text(&v["ting"]);
    let reference = text(&v["reference"]);
    let label = if let Some(destinations) = v["resources"].as_array() {
        destinations
            .iter()
            .map(|r| {
                let mut target = safe(&r["reference"]);
                if let Some(flags) = r["flags"].as_array().filter(|f| !f.is_empty()) {
                    target += &format!(
                        " [{}]",
                        flags
                            .iter()
                            .map(|f| safe(&f["name"]))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                target
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        "DM".into()
    };
    let mut s = format!(
        "Ting {label} · {} · from {}\nMessage  {}",
        safe(&v["ting"]),
        crate::actor(text(&v["sender"]), v["sender_name"].as_str()),
        safe(&v["reference"])
    );
    if let Some(n) = v["ordinal"].as_i64() {
        s += &format!("  (#{n})");
    }
    if let Some(to) = v["to"].as_array().filter(|t| {
        t.len() > 1
            || (!t.is_empty()
                && (v["resources"].is_array()
                    || (v["seq"].is_number() && !v["ordinal"].is_number())))
    }) {
        s += &format!(
            "\nTo       {}",
            to.iter().map(safe).collect::<Vec<_>>().join(", ")
        )
    }
    if let Some(parent) = v["reply_to"].as_str() {
        let root = format!("{ting_id}.{}", text(&v["thread_id"]));
        s += &format!("\nReply to {}", safe(&v["reply_to"]));
        if root != parent {
            s += &format!("\nThread   {}", safe(&json!(root)))
        }
    }
    if v["rule"] == "owner" {
        s += &format!("\nBecause  {}", safe(&v["because"]));
    }
    s += &format!("\nTLDR     {}", v["tldr"]);
    for field in ["command", "result"] {
        if let Some(data) = v.get(field) {
            s += &format!("\n{field:9}{data}");
        }
    }
    if v["has_body"] == true
        && v.get("body").is_none()
        && reference.split_once('.').is_some_and(|(a, b)| {
            [a, b].iter().all(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            })
        })
    {
        if let Some(n) = v["ordinal"].as_i64() {
            s += &format!("\nRead more  ting feed show {n}")
        } else {
            s += &format!("\nRead more  ting read {reference}")
        }
    }
    s
}

pub fn row(v: &Value, now: i64) -> Option<String> {
    let mut out = String::new();
    if v["id"] == "system" && (v["workflows"].is_array() || v["rule"].is_string()) {
        writeln!(out, "system  {}", safe(&v["because"])).unwrap();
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
        writeln!(out, "{line}").unwrap();
    } else if v["tldr"].is_string() || v["subscriptions"].is_array() {
        if v["tldr"].is_string() {
            if v["seq"].is_number() && !v["ordinal"].is_number() {
                writeln!(out, "#{}  {}", v["seq"], ago_value(&v["created_ms"], now)).unwrap();
            }
            writeln!(out, "{}", summary(v)).unwrap();
        }
        if let Some(subscriptions) = v["subscriptions"].as_array() {
            if v["ordinal"].is_number() {
                writeln!(
                    out,
                    "{}  created {} ms  routed {} ms",
                    safe(&v["type"]),
                    v["created_ms"],
                    v["routed_ms"]
                )
                .unwrap();
            }
            if v["direct"] == true {
                writeln!(out, "Direct delivery").unwrap();
            }
            for sub in subscriptions {
                out += &row(sub, now).unwrap_or_else(|| format!("{sub}\n"));
            }
        }
        if let Some(body) = v["body"].as_str() {
            writeln!(out, "\n{body}").unwrap()
        }
    } else if v["type"].is_string() && v["reference"].is_string() {
        writeln!(out, "{}  {}", safe(&v["reference"]), safe(&v["type"])).unwrap();
        if let Some(body) = v["body"].as_str() {
            writeln!(out, "\n{body}").unwrap()
        }
    } else if v["title"].is_string() {
        writeln!(
            out,
            "{}{}{}  {}  {}  {}",
            v["slug"].as_str().unwrap_or_else(|| text(&v["id"])),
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
        )
        .unwrap();
        if v["welcome"].as_str().is_some_and(|s| !s.is_empty()) {
            writeln!(out, "Welcome  {}", crate::escape(&v["welcome"].to_string())).unwrap();
        }
    } else if v["actor_id"].is_string() {
        let state = if v["closed_ms"].is_number() {
            "closed"
        } else if v["dismissed"] == true {
            "dismissed"
        } else if v["connected"] == true {
            "connected"
        } else if v["active"] == true {
            "offline"
        } else {
            "inactive"
        };
        writeln!(
            out,
            "{}  {}  {state}  {}  last active {}  last connected {}",
            crate::actor(text(&v["actor_id"]), v["name"].as_str()),
            text(&v["kind"]),
            safe(&v["description"]),
            ago_value(&v["last_activity_ms"], now),
            ago_value(&v["last_connected_ms"], now)
        )
        .unwrap();
        if let Some(slug) = v["slug"].as_str() {
            writeln!(out, "  Service  {slug}").unwrap();
        }
        if let Some(commands) = v["commands"].as_array().filter(|c| !c.is_empty()) {
            writeln!(
                out,
                "  Commands  {}",
                commands
                    .iter()
                    .map(|c| safe(&c["name"]))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .unwrap();
        }
        if v["close_reason"].is_string() {
            writeln!(out, "  {}", safe(&v["close_reason"])).unwrap();
        }
    } else {
        return None;
    }
    Some(out)
}
