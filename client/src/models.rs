use super::*;
use clap::{Args, Subcommand};

#[derive(Args)]
pub struct Options {
    /// Select a ting by slug or ID
    #[arg(long = "in", global = true)]
    ting: Option<String>,
    /// Limit the list to one provider
    #[arg(long)]
    provider: Option<String>,
    /// Fetch model metadata for --provider before listing
    #[arg(long, requires = "provider", conflicts_with = "cursor")]
    refresh: bool,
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
    action: Option<View>,
}
#[derive(Subcommand)]
enum View {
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

pub fn run(c: &Client, options: Options, json: bool) -> Result<()> {
    use View::*;
    let Options {
        ting,
        provider,
        refresh,
        supports,
        cursor,
        limit,
        action,
    } = options;
    ensure!(
        action.is_none() || provider.is_none(),
        "Use --provider with the default model list"
    );
    ensure!(
        supports.is_empty() || matches!(action, None | Some(Explain { .. })),
        "Use --supports with the default list or explain"
    );
    ensure!(
        (cursor.is_none() && limit.is_none())
            || !matches!(action, Some(Show { .. } | Explain { .. })),
        "Use --limit or --cursor on lists"
    );
    let ting = resources::select(c, ting.as_deref())?;
    let path = format!("tings/{ting}/models");
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some(name) = &provider {
        query.append_pair("provider", name);
        if refresh {
            c.call(
                "POST",
                &format!("{path}/refresh?{}", query.finish()),
                json!({}),
            )?;
            query = url::form_urlencoded::Serializer::new(String::new());
            query.append_pair("provider", name);
        }
    }
    if let Some(n) = limit {
        query.append_pair("limit", &n.to_string());
    }
    if let Some(s) = cursor {
        query.append_pair("cursor", &s);
    }
    if !supports.is_empty() {
        query.append_pair("supports", &supports.join(","));
    }
    let view = match &action {
        None => "models",
        Some(Providers) => "providers",
        Some(Roles) => "roles",
        Some(Show {
            provider_name,
            model,
        }) => {
            query
                .append_pair("provider", provider_name)
                .append_pair("model", model);
            "show"
        }
        Some(Explain { role }) => {
            query.append_pair("role", role);
            "explain"
        }
    };
    query.append_pair("view", view);
    let v = c.call_read("GET", &format!("{path}?{}", query.finish()), Value::Null)?;
    if json {
        println!("{v}");
        return Ok(());
    }
    match action {
        Some(Explain { .. }) => {
            println!(
                "{}  {}  (preview)",
                safe(&v["role"]),
                safe(&v["description"])
            );
            for (i, r) in rows(&v["routes"])?.iter().enumerate() {
                println!(
                    "{}  {}  {}  {}  {}",
                    i + 1,
                    safe(&r["provider"]),
                    safe(&r["model"]),
                    safe(&r["status"]),
                    safe(&r["reason"])
                );
            }
            println!("Source  /.config/models.toml, revision {}", v["revision"]);
        }
        Some(Show { .. }) => {
            model_line(&v);
            if let Some(n) = v["compact_after_tokens"].as_u64() {
                println!("Compaction  after {n} context tokens");
            }
            if let Some(n) = v["chat_timeout_seconds"].as_u64() {
                println!("Chat timeout  {n} seconds per request");
            }
            println!(
                "Source  {}  {}  {}",
                safe(&v["source"]),
                safe(&v["family"]),
                safe(&v["protocol"])
            );
            println!("Roles   {}", names(&v["roles"]));
            println!(
                "Listing  {}  {}",
                v["updated_ms"],
                safe(&v["listing_error"])
            );
            if v["reported"].is_object() {
                println!("Reported  {}", v["reported"])
            }
        }
        _ => {
            let list = rows(&v["items"])?;
            for item in list {
                match action {
                    Some(Providers) => println!(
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
                    ),
                    Some(Roles) => {
                        println!("{}  {}", safe(&item["name"]), safe(&item["description"]));
                        for r in rows(&item["routes"])? {
                            println!("  {}  {}", safe(&r["provider"]), safe(&r["model"]))
                        }
                    }
                    _ => model_line(item),
                }
            }
            if list.is_empty() {
                println!(
                    "{}",
                    match action {
                        Some(Providers) =>
                            "No providers configured for this ting. See tingd skill providers.",
                        Some(Roles) =>
                            "No roles defined. Configure /.config/models.toml. See ting skill models.",
                        _ => "No matching models. See ting models providers or ting skill models.",
                    }
                )
            }
            if v["next"].is_string() {
                println!("Continue with --cursor {}", safe(&v["next"]))
            }
            for w in v["warnings"].as_array().into_iter().flatten() {
                eprintln!(
                    "Warning: {}  {}{}",
                    safe(&w["provider"]),
                    safe(&w["message"]),
                    if w["stale"] == true {
                        " (cached listing is stale)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    Ok(())
}
fn rows(v: &Value) -> Result<&Vec<Value>> {
    v.as_array().context("Expected model catalogue rows")
}
fn names(v: &Value) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .map(safe)
        .collect::<Vec<_>>()
        .join(", ")
}
fn model_line(v: &Value) {
    let mut caps = names(&v["capabilities"]);
    if v["source"] == "discovered" {
        caps = ["tools", "image", "decision"]
            .into_iter()
            .filter(|name| v["reported"][*name] == true)
            .collect::<Vec<_>>()
            .join(", ");
    }
    println!(
        "{}  {}  {}  {}  context {}  output {}",
        safe(&v["provider"]),
        safe(&v["model"]),
        safe(&v["availability"]),
        if caps.is_empty() { "-" } else { &caps },
        limit(&v["context_length"]),
        limit(&v["max_output_tokens"])
    );
}
fn limit(v: &Value) -> String {
    v.as_u64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".into())
}
