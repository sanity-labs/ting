use clap::{Args, Subcommand};
use serde_json::Value;
use std::{collections::BTreeMap, fmt::Write};

#[derive(Args)]
pub struct Options<Host: Args = ()> {
    #[command(flatten)]
    pub host: Host,
    /// Limit the list to one provider
    #[arg(long)]
    provider: Option<String>,
    /// Require capabilities (tools, decision, binary, choice, score, box, image)
    #[arg(long, global = true, value_delimiter = ',')]
    supports: Vec<String>,
    /// Continue a list with its next cursor and the same filters
    #[arg(long, global = true)]
    cursor: Option<String>,
    /// Rows per page (default 100)
    #[arg(long,global=true,value_parser=clap::value_parser!(u16).range(1..=500))]
    limit: Option<u16>,
    #[command(subcommand)]
    pub action: Option<View>,
}
#[derive(Subcommand)]
pub enum View {
    /// Show connection readiness and listing status
    Providers,
    /// Inspect a provider and exact model ID (including any slashes)
    Show {
        /// Provider name in the server configuration
        provider_name: String,
        /// Exact provider model ID
        model: String,
    },
    /// List roles and their ordered routes
    Roles,
    /// Preview route selection without calling a provider
    Explain {
        /// Model role in this ting
        role: String,
    },
}

impl<Host: Args> Options<Host> {
    pub fn params(&self) -> Result<BTreeMap<String, String>, &'static str> {
        use View::*;
        let Self {
            provider,
            supports,
            cursor,
            limit,
            action,
            ..
        } = self;
        if action.is_some() && provider.is_some() {
            return Err("Use --provider with the default model list");
        }
        if !supports.is_empty() && !matches!(action, None | Some(Explain { .. })) {
            return Err("Use --supports with the default list or explain");
        }
        if (cursor.is_some() || limit.is_some())
            && matches!(action, Some(Show { .. } | Explain { .. }))
        {
            return Err("Use --limit or --cursor on lists");
        }
        let mut q = BTreeMap::new();
        if let Some(name) = provider {
            q.insert("provider".into(), name.clone());
        }
        if let Some(n) = limit {
            q.insert("limit".into(), n.to_string());
        }
        if let Some(c) = cursor {
            q.insert("cursor".into(), c.clone());
        }
        if !supports.is_empty() {
            q.insert("supports".into(), supports.join(","));
        }
        let view = match action {
            None => "models",
            Some(Providers) => "providers",
            Some(Roles) => "roles",
            Some(Show {
                provider_name,
                model,
            }) => {
                q.insert("provider".into(), provider_name.clone());
                q.insert("model".into(), model.clone());
                "show"
            }
            Some(Explain { role }) => {
                q.insert("role".into(), role.clone());
                "explain"
            }
        };
        q.insert("view".into(), view.into());
        Ok(q)
    }
}
fn safe(v: &Value) -> String {
    crate::escape(v.as_str().unwrap_or_default())
}

pub fn render(action: Option<&View>, v: &Value) -> Result<(String, String), &'static str> {
    use View::*;
    let mut out = String::new();
    let mut stderr = String::new();
    match action {
        Some(Explain { .. }) => {
            writeln!(
                out,
                "{}  {}  (preview)",
                safe(&v["role"]),
                safe(&v["description"])
            )
            .unwrap();
            for (i, r) in rows(&v["routes"])?.iter().enumerate() {
                writeln!(
                    out,
                    "{}  {}  {}  {}  {}",
                    i + 1,
                    safe(&r["provider"]),
                    safe(&r["model"]),
                    safe(&r["status"]),
                    safe(&r["reason"])
                )
                .unwrap();
            }
            writeln!(
                out,
                "Source  /.config/models.toml, revision {}",
                v["revision"]
            )
            .unwrap();
        }
        Some(Show { .. }) => {
            model_line(&mut out, v);
            if let Some(n) = v["compact_after_tokens"].as_u64() {
                writeln!(out, "Compaction  after {n} context tokens").unwrap();
            }
            if let Some(n) = v["chat_timeout_seconds"].as_u64() {
                writeln!(out, "Chat timeout  {n} seconds per request").unwrap();
            }
            writeln!(
                out,
                "Source  {}  {}  {}",
                safe(&v["source"]),
                safe(&v["family"]),
                safe(&v["protocol"])
            )
            .unwrap();
            writeln!(out, "Roles   {}", names(&v["roles"])).unwrap();
            writeln!(
                out,
                "Listing  {}  {}",
                v["updated_ms"],
                safe(&v["listing_error"])
            )
            .unwrap();
            if v["reported"].is_object() {
                writeln!(out, "Reported  {}", v["reported"]).unwrap()
            }
        }
        _ => {
            let list = rows(&v["items"])?;
            for item in list {
                match action {
                    Some(Providers) => writeln!(
                        out,
                        "{}  {}  {}  {}  {} declared  {}",
                        safe(&item["provider"]),
                        safe(&item["family"]),
                        if item["ready"] == true {
                            "configured"
                        } else {
                            "credential missing"
                        },
                        if item["listing"] == true {
                            "listing enabled"
                        } else {
                            "static"
                        },
                        item["declared"],
                        item["updated_ms"]
                    )
                    .unwrap(),
                    Some(Roles) => {
                        writeln!(
                            out,
                            "{}  {}",
                            safe(&item["name"]),
                            safe(&item["description"])
                        )
                        .unwrap();
                        for r in rows(&item["routes"])? {
                            writeln!(out, "  {}  {}", safe(&r["provider"]), safe(&r["model"]))
                                .unwrap()
                        }
                    }
                    _ => model_line(&mut out, item),
                }
            }
            if list.is_empty() {
                let hint = match action {
                    Some(Providers) => {
                        "No providers configured for this ting. See tingd skill providers."
                    }
                    Some(Roles) => {
                        "No roles defined. Configure /.config/models.toml. See ting skill models."
                    }
                    _ => "No matching models. See ting models providers or ting skill models.",
                };
                writeln!(out, "{hint}").unwrap();
            }
            if v["next"].is_string() {
                writeln!(out, "Continue with --cursor {}", safe(&v["next"])).unwrap()
            }
            for w in v["warnings"].as_array().into_iter().flatten() {
                writeln!(
                    stderr,
                    "Warning: {}  {}{}",
                    safe(&w["provider"]),
                    safe(&w["message"]),
                    if w["stale"] == true {
                        " (cached listing is stale)"
                    } else {
                        ""
                    }
                )
                .unwrap();
            }
        }
    }
    Ok((out, stderr))
}
fn rows(v: &Value) -> Result<&Vec<Value>, &'static str> {
    v.as_array().ok_or("Expected model catalogue rows")
}
fn names(v: &Value) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .map(safe)
        .collect::<Vec<_>>()
        .join(", ")
}
fn model_line(out: &mut String, v: &Value) {
    let mut caps = names(&v["capabilities"]);
    if v["source"] == "discovered" {
        caps = ["tools", "image", "decision"]
            .into_iter()
            .filter(|name| v["reported"][*name] == true)
            .collect::<Vec<_>>()
            .join(", ");
    }
    writeln!(
        out,
        "{}  {}  {}  {}  context {}  output {}",
        safe(&v["provider"]),
        safe(&v["model"]),
        safe(&v["availability"]),
        if caps.is_empty() { "-" } else { &caps },
        limit(&v["context_length"]),
        limit(&v["max_output_tokens"])
    )
    .unwrap();
}
fn limit(v: &Value) -> String {
    v.as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".into())
}
