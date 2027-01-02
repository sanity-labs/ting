//! The host and the ting builtin share the same domain grammar.
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub fn duration_ms(input: &str) -> Result<i64, &'static str> {
    let err = || "Expected a positive duration such as 30m, 2h or 7d";
    let (suffix, n) = input
        .chars()
        .next_back()
        .map(|c| (c, &input[..input.len() - c.len_utf8()]))
        .ok_or_else(err)?;
    let unit = match suffix {
        's' => 1000,
        'm' => 60000,
        'h' => 3600000,
        'd' => 86400000,
        _ => return Err(err()),
    };
    n.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
        .ok_or_else(err)
}

#[derive(Clone, Copy, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchSort {
    Created,
    Updated,
}

#[derive(Args, Serialize, Deserialize, Clone, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Search {
    /// Words or a quoted phrase, optionally followed by a scope
    #[arg(num_args=0..=2, value_name="TEXT_OR_SCOPE")]
    pub terms: Vec<String>,
    /// Print one matching file path per line, for pipelines
    #[arg(short = 'l', long)]
    #[serde(skip)]
    pub files_only: bool,
    /// Force text interpretation of an ID or path
    #[arg(long)]
    pub text: Option<String>,
    /// File, folder, stable ID or quoted glob such as '/docs/**/*.{md,txt}'
    #[arg(long)]
    pub scope: Option<String>,
    /// Filename extension
    #[arg(long)]
    pub ext: Vec<String>,
    /// File or folder
    #[arg(long,value_parser=["file","folder"])]
    pub kind: Vec<String>,
    /// Require this flag on the current file content. Repeat to require all
    #[arg(long, value_name = "NAME")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub with_flag: Vec<String>,
    /// Exclude files with this current flag. Repeat to exclude any listed flag
    #[arg(long, value_name = "NAME")]
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub without_flag: Vec<String>,
    /// Owner IAM, actor slug or me
    #[arg(long)]
    pub owner: Vec<String>,
    /// Assignee IAM, actor slug or me
    #[arg(long)]
    pub assigned_to: Vec<String>,
    /// Subscriber IAM, actor slug or me
    #[arg(long)]
    pub subscribed_by: Vec<String>,
    /// Active workflow state, pending or in-progress
    #[arg(long)]
    pub state: Vec<String>,
    /// Newest first by date. Defaults to relevance with text, updated otherwise
    #[arg(long, value_enum)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<SearchSort>,
    /// Reverse the result order (oldest first for dates)
    #[arg(short = 'r', long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reverse: bool,
    /// Created within a duration, e.g. 7d
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_since: Option<String>,
    /// Updated within a duration, e.g. 24h
    #[arg(long)]
    pub updated_since: Option<String>,
    /// Include hidden entries
    #[arg(short = 'a', long)]
    pub all: bool,
}
#[derive(Args, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Range {
    /// Absolute path or quoted glob, e.g. '/docs/**/*.md'
    pub glob: String,
    /// Exclude changes through this ting version (0 starts at creation)
    #[arg(long)]
    pub since: i64,
    /// Include changes through this version (default: current)
    #[arg(long)]
    pub until: Option<i64>,
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum History {
    /// Print the latest committed tree version as an integer
    Current {},
    /// List touched resources once, including moves, deletions and metadata
    Changed(Range),
    /// Compare versions with text hunks and blob summaries
    Diff(Range),
    /// Read the file occupying a path or ID at a ting version
    Show {
        /// Absolute path or stable resource ID
        target: String,
        /// Ting version, including changes at this version
        #[arg(long)]
        at: i64,
    },
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    /// Show this ting's structure, local commands and a compact tree of recent files
    Overview {},
    /// List custom commands or read one command's documentation
    Scripts {
        /// Command name for full documentation
        command: Option<String>,
    },
    /// Mark a file revision or a message posted to this resource
    Flag {
        /// Committed file path or resource ID
        target: String,
        /// Flag to set on this content revision
        #[arg(default_value = "approved")]
        name: String,
        /// Message ID or qualified reference, scoped to the target
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// Withdraw the flag
        #[arg(long)]
        #[serde(default)]
        clear: bool,
    },
    /// Discover types and templates, inspect a path, validate or create resources
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "See ting skill structure for usage, ting skill structure-rules for schemas and ting skill structure-templates for scaffolding."
    )]
    Structure {
        /// Absolute path or resource ID, optionally ting-qualified
        target: Option<String>,
        /// Print the matched file's JSON Schema
        #[arg(long, requires = "target")]
        #[serde(default)]
        schema: bool,
        #[command(subcommand)]
        query: Option<crate::structure::Query>,
    },
    /// Inspect resource metadata or update custom fields
    Meta {
        /// Absolute path or resource ID, optionally qualified with a ting slug or ID
        target: String,
        /// Set a custom text field, e.g. title=Guide. Repeat for more
        #[arg(long, value_name = "KEY=VALUE")]
        #[serde(default)]
        set: Vec<String>,
        /// Transfer responsibility to an actor
        #[arg(long)]
        owner: Option<String>,
    },
    /// Find files by text, metadata or date. See ting skill search
    Search(Box<Search>),
    /// Coordinate work on files and folders. See ting skill workflow
    Workflow {
        #[command(subcommand)]
        query: crate::workflow::Workflow,
    },
    /// Freeze a file or folder, or archive a ting on the host
    Archive {
        /// Resource path, resource ID or catalog ID
        target: String,
    },
    /// Review ting changes or list a file's content versions
    #[command(
        args_conflicts_with_subcommands = true,
        subcommand_negates_reqs = true,
        arg_required_else_help = true,
        after_help = "Use ting history /file.md for file revisions. See ting skill history for incremental reviews."
    )]
    History {
        #[command(subcommand)]
        query: Option<History>,
        /// File path or stable ID
        #[arg(required = true)]
        target: Option<String>,
        /// Return inline text or a blob download command for this revision
        #[arg(long, requires = "target")]
        revision: Option<i64>,
    },
    /// Recover a retained file as a new revision
    Restore {
        /// File path or stable ID, including a deleted ID
        target: String,
        /// Content revision to restore
        #[arg(long)]
        revision: i64,
        /// Free path when recovering a deleted resource
        #[arg(long)]
        dest: Option<String>,
    },
}
impl Action {
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Structure { query, target, .. } => match query {
                Some(crate::structure::Query::Create { target, .. }) => Some(target),
                _ => target.as_deref(),
            },
            Self::History { query, target, .. } => match query {
                Some(History::Show { target, .. }) => Some(target),
                Some(History::Changed(range) | History::Diff(range)) => Some(&range.glob),
                _ => target.as_deref(),
            },
            Self::Search(q) => q.scope.as_deref().or_else(|| {
                q.terms
                    .iter()
                    .find(|s| {
                        s.starts_with('/')
                            || s.starts_with(":/")
                            || s.starts_with("res-")
                            || qualifier(s).is_some()
                    })
                    .map(String::as_str)
            }),
            Self::Workflow { query } => query.target(),
            Self::Overview {} | Self::Scripts { .. } => None,
            Self::Flag { target, .. } => Some(target),
            Self::Meta { target, .. } | Self::Archive { target } | Self::Restore { target, .. } => {
                Some(target)
            }
        }
    }
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Subscription {
    /// Follow a location, quoted glob or stable resource ID
    Subscribe {
        /// Paths stay in place. IDs follow moves. Quote globs like '/docs/**/[ab]?.md'
        target: String,
        /// Event types or categories, e.g. resource,workflow.completed
        #[arg(long, value_delimiter = ',')]
        #[serde(default)]
        events: Vec<String>,
        /// Private reason for this subscription, up to 1024 characters
        #[arg(long)]
        because: Option<String>,
    },
    /// Stop future deliveries from one subscription
    Unsubscribe {
        /// Qualified subscription ID or short sub-… in the default ting
        id: String,
    },
}

pub fn is_ting_id(s: &str) -> bool {
    s.strip_prefix("t-").is_some_and(|suffix| {
        suffix.len() == 5
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

pub fn is_slug(s: &str) -> bool {
    // "subscribed" selects a dynamic set in `ting restricted --ting`.
    s != "subscribed" && s.len() <= 63
        && s.bytes().any(|b| b.is_ascii_lowercase())
        && s.split('-').all(|word| !word.is_empty()
            && word.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
        && !is_ting_id(s)
        // A bare resource ID selects a resource in `ting archive`.
        && !s.strip_prefix("res-").is_some_and(|id| id.len() == 8 && !id.contains('-'))
}

pub fn qualifier(s: &str) -> Option<&str> {
    let (ting, local) = s.split_once(':')?;
    // Leave ordinary search terms such as "key:value" alone.
    (is_ting_id(ting)
        || (is_slug(ting)
            && !local.starts_with("//")
            && (local.starts_with('/')
                || local.starts_with("res-")
                || local.starts_with("wf-")
                || local.starts_with("iam-"))))
    .then_some(ting)
}

fn workflow_line(r: &Value) -> String {
    let value = |k: &str| r[k].as_str().unwrap_or("-");
    let detail = r["description"]
        .as_str()
        .map(|s| format!("  {}", s.escape_debug()))
        .unwrap_or_default();
    format!(
        "{}  {}  {}  {}{detail}\n",
        value("reference"),
        value("state"),
        value("assignee"),
        value("path")
    )
}

fn is_meta(v: &Value) -> bool {
    v["path"].is_string()
        && v["revision"].is_number()
        && v["fields"].is_object()
        && matches!(v["kind"].as_str(), Some("file" | "folder"))
}
/// `by NAME (iam-...) from HOST, git: REMOTE PATH@SHA (dirty), branch B`
fn upload_line(p: &Value) -> String {
    let text = |v: &Value| crate::escape(v.as_str().unwrap_or_default());
    let mut s = match (p["by_name"].as_str(), p["by"].as_str()) {
        (Some(name), Some(id)) => format!("by {} ", crate::escape(&format!("{name} ({id})"))),
        (None, Some(id)) => format!("by {} ", crate::escape(id)),
        _ => String::new(),
    };
    s += &format!("from {}", text(&p["host"]));
    if let Some(git) = p["git"].as_object().filter(|g| !g.is_empty()) {
        let get = |k: &str| git.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        s += ", git: ";
        if let Some(remote) = get("remote") {
            s += &format!("{} ", crate::escape(remote))
        }
        s += &crate::escape(get("path").unwrap_or_default());
        if let Some(sha) = get("sha") {
            s += &format!(
                "@{}",
                crate::escape(&sha.chars().take(8).collect::<String>())
            )
        }
        if git.get("dirty").and_then(Value::as_bool) == Some(true) {
            s += " (dirty)"
        }
        if let Some(branch) = get("branch") {
            s += &format!(", branch {}", crate::escape(branch))
        }
    }
    if p["changed_since"] == true {
        s += " (content changed since upload)"
    }
    s
}
fn meta(v: &Value) -> String {
    let s = |k: &str| crate::escape(v[k].as_str().unwrap_or_default());
    let mut out = format!(
        "{}  {}  {}  rev {} (content {})",
        s("path"),
        s("id"),
        s("kind"),
        v["revision"],
        v["content_revision"]
    );
    if let Some(size) = v["size"].as_u64() {
        out += &format!("  {size} bytes")
    }
    if let Some(reference) = v["reference"].as_str() {
        out += &format!("\nReference    {}", crate::escape(reference))
    }
    out += &format!(
        "\nOwner        {}\nCreator      {}",
        s("owner"),
        s("creator")
    );
    for (label, key) in [("Created", "created_ms"), ("Updated", "updated_ms")] {
        if let Some(time) = v[key]
            .as_i64()
            .and_then(chrono::DateTime::from_timestamp_millis)
        {
            out += &format!(
                "\n{label:13}{}",
                time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            );
        }
    }
    out += "\nWorkflow     ";
    match v["workflow"].as_object() {
        Some(w) => {
            let f = |k: &str| crate::escape(w.get(k).and_then(Value::as_str).unwrap_or_default());
            let row = format!("{}  {}  {}", f("id"), f("state"), f("assignee"));
            out += row.trim_end()
        }
        None => out += "none",
    }
    if let Some(flags) = v["flags"].as_object().filter(|f| !f.is_empty()) {
        for (name, flag) in flags {
            out += &format!(
                "\nFlags        {}  rev {}  by {}{}",
                crate::escape(name),
                flag["revision"],
                crate::escape(flag["actor"].as_str().unwrap_or_default()),
                if flag["status"] == "superseded" {
                    "  [superseded]"
                } else {
                    ""
                }
            )
        }
    } else {
        out += "\nFlags        none"
    }
    if v["provenance"].is_object() {
        out += &format!("\nUploaded     {}", upload_line(&v["provenance"]));
    }
    let fields: Vec<_> = v["fields"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| !(k.as_str() == "provenance" && v["provenance"].is_object()))
        .map(|(k, val)| {
            format!(
                "{}={}",
                crate::escape(k),
                crate::escape(val.as_str().unwrap_or(&val.to_string()))
            )
        })
        .collect();
    out += &format!(
        "\nFields       {}",
        if fields.is_empty() {
            "none".into()
        } else {
            fields.join(" ")
        }
    );
    let subscribers: Vec<_> = v["subscribers"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|x| crate::escape(&x.as_str().map_or_else(|| x.to_string(), str::to_owned)))
        .collect();
    out += &format!(
        "\nSubscribers  {}\n",
        if subscribers.is_empty() {
            "(none)".into()
        } else {
            subscribers.join(", ")
        }
    );
    out
}

// The shell consumes the action during dispatch. Retain only what rendering needs.
pub enum Format {
    Json,
    Paths,
    Flag {
        target: String,
        name: String,
        clear: bool,
    },
    List(&'static str),
    Text,
}

impl Action {
    pub fn format(&self, json: bool) -> Format {
        if json {
            return Format::Json;
        }
        match self {
            Self::Search(q) if q.files_only => Format::Paths,
            Self::Flag {
                target,
                name,
                clear,
                ..
            } => Format::Flag {
                target: target.clone(),
                name: name.clone(),
                clear: *clear,
            },
            Self::Scripts { command: None } => {
                Format::List("No custom commands. See skill resources.\n")
            }
            Self::Workflow {
                query: crate::workflow::Workflow::List { .. },
            } => Format::List("No active workflows. See skill workflow.\n"),
            _ => Format::Text,
        }
    }
}

impl Format {
    /// Return stdout and stderr separately so pipelines see only data.
    pub fn render(&self, v: &Value) -> (String, String) {
        let mut stderr = String::new();
        let stdout = match self {
            Self::Json if v["structure"] == "schema" => format!("{}\n", v["document"]),
            Self::Json => format!("{v}\n"),
            Self::Paths => file_paths(v),
            Self::Flag {
                name,
                target,
                clear,
            } => {
                let name = crate::escape(name);
                let path = crate::escape(v["path"].as_str().unwrap_or(target));
                if let Some(mid) = v["message"].as_str() {
                    let action = if *clear { "Cleared" } else { "Set" };
                    return (
                        format!("{action} {name} on {} in {path}.\n", crate::escape(mid)),
                        stderr,
                    );
                }
                if *clear {
                    format!("Cleared flag {name} on {path}.\n")
                } else {
                    format!(
                        "Flagged {name} on {path} at content revision {}.\n",
                        v["content_revision"]
                    )
                }
            }
            Self::List(_) | Self::Text => {
                if let Self::List(hint) = self
                    && v["items"].as_array().is_some_and(Vec::is_empty)
                {
                    stderr.push_str(hint);
                }
                stderr += &crate::structure::diagnostics(v);
                render(v)
            }
        };
        (stdout, stderr)
    }
}

pub fn file_paths(v: &Value) -> String {
    v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["kind"] == "file")
        .filter_map(|r| r["path"].as_str())
        .map(|path| format!("{path}\n"))
        .collect()
}

pub fn render(v: &Value) -> String {
    if v["directories"].is_array() {
        return crate::overview::render(v);
    }
    if is_meta(v) {
        return meta(v);
    }
    if v["command"].is_string() {
        return format!("{}\n", v["description"].as_str().unwrap_or(""));
    }
    if v["structure"].is_string() {
        return crate::structure::render(v);
    }
    if v["type"] == "task" {
        return workflow_line(v);
    }
    if let Some(version) = v["current"].as_i64() {
        return format!("{version}\n");
    }
    if let Some(diff) = v["diff"].as_str() {
        return diff.into();
    }
    if let Some(text) = v["content"].as_str() {
        return text.into();
    }
    if let Some(cmd) = v["download"].as_str() {
        return format!(
            "{} bytes ({})  {cmd}\n",
            v["size"],
            v["format"].as_str().unwrap_or("file")
        );
    }
    if let Some(items) = v["items"].as_array() {
        return items
            .iter()
            .map(|r| {
                if let Some(c) = r["command"].as_str() {
                    format!(
                        "{}  {}\n",
                        c.escape_debug(),
                        r["summary"].as_str().unwrap_or("").escape_debug()
                    )
                } else if r["type"] == "task" {
                    workflow_line(r)
                } else if let Some(change) = r["change"].as_str() {
                    let path = r["path"].as_str().unwrap_or_default();
                    let from = r["from"]
                        .as_str()
                        .map(|old| format!("{old} → "))
                        .unwrap_or_default();
                    format!("{change}  {}  {from}{path}\n", r["revision"])
                } else if let Some(available) = r["available"].as_bool() {
                    let author = r["author"].as_str().unwrap_or("-");
                    let message = r["message"].as_str().unwrap_or("");
                    let expired = if available { "" } else { "  [expired]" };
                    let mut line = format!("{}  {author}  {message}{expired}\n", r["revision"]);
                    for f in r["flag_history"].as_array().into_iter().flatten() {
                        line += &format!(
                            "    {} {} by {} at {}\n",
                            if f["cleared"] == true {
                                "cleared"
                            } else {
                                "flagged"
                            },
                            crate::escape(f["name"].as_str().unwrap_or_default()),
                            crate::escape(f["actor"].as_str().unwrap_or("-")),
                            f["at"]
                        );
                    }
                    line
                } else if let Some(path) = r["reference"].as_str() {
                    format!("{}  {}\n", path, r["excerpt"].as_str().unwrap_or_default())
                } else {
                    format!("{r}\n")
                }
            })
            .collect();
    }
    format!("{v}\n")
}

/// Files appear in stream order. Only a lone piped file may omit its length.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    #[serde(default)]
    pub dir: bool,
    pub size: Option<u64>,
    pub digest: Option<String>,
    /// Where an upload came from. The server adds the uploader and digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn meta_renders_as_text() {
        let v = json!({"path":"/a.md","id":"res-abc","kind":"file","revision":3,"content_revision":1,
            "size":3,"owner":"Kite (iam-1)","reference":"demo:/a.md","creator":"Kite (iam-1)","workflow":null,
            "flags":{"approved":{"actor":"iam-1","revision":1,"at":5}},
            "fields":{"title":"X"},"subscribers":[]});
        let text = render(&v);
        assert!(!text.starts_with('{'));
        assert!(text.starts_with("/a.md  res-abc  file  rev 3 (content 1)  3 bytes\n"));
        for line in [
            "Reference    demo:/a.md",
            "Owner        Kite (iam-1)",
            "Workflow     none",
            "Flags        approved  rev 1  by iam-1",
            "Fields       title=X",
            "Subscribers  (none)",
        ] {
            assert!(text.contains(line), "{line}\n{text}");
        }
        let mut v = v;
        v["fields"]["provenance"] = json!("{}");
        v["provenance"] = json!({"host":"h1","by":"iam-1","by_name":"Kite","changed_since":false,
            "git":{"remote":"https://e.com/o/r.git","path":"d/a.md","sha":"0123456789abcdef","dirty":true,"branch":"main"}});
        let text = render(&v);
        assert!(text.contains("Uploaded     by Kite (iam-1) from h1, git: https://e.com/o/r.git d/a.md@01234567 (dirty), branch main\n"), "{text}");
        assert!(text.contains("Fields       title=X\n"), "{text}");
        v["provenance"]["git"]["sha"] = json!("ééééééééééé");
        assert!(render(&v).contains("@éééééééé"));
        v["provenance"] = json!({"host":"h1","by":null,"git":null,"changed_since":true});
        assert!(render(&v).contains("Uploaded     from h1 (content changed since upload)"));
    }
}
