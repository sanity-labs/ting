//! One built-in catalog for local help, HTTP and MCP. No runtime file access.
pub mod actors;
pub mod automation;
pub mod command;
pub mod display;
pub mod find;
mod mcp;
pub mod models;
pub use mcp::{Extension, serve, serve_extended, serve_queries, write_message};
use serde_json::{Value, json};
use std::io::{self, Write};

fn heading(markdown: &'static str) -> &'static str {
    markdown
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("# ")
}

// Register a topic once. The filename is also its CLI spelling and API key.
macro_rules! topics {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, clap::Subcommand)]
        pub enum Topic {
            $(
                #[command(name = $name, about = heading(include_str!(concat!("../topics/", $name, ".md"))))]
                $variant,
            )+
        }

        pub const TOPICS: &[Topic] = &[$(Topic::$variant),+];

        impl Topic {
            pub fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }
            pub fn markdown(self) -> &'static str {
                match self { $(Self::$variant => include_str!(concat!("../topics/", $name, ".md"))),+ }
            }
        }
    };
}

topics! {
    Start => "start",
    Services => "services",
    Resources => "resources",
    CopyFiles => "copy",
    Shell => "shell",
    Search => "search",
    Monty => "monty",
    MontyRead => "monty-read",
    MontyWorkflow => "monty-workflow",
    Automation => "automation",
    Triage => "triage",
    AutomationEvents => "automation-events",
    RollingMemory => "rolling-memory",
    Schedules => "schedules",
    AutomationRuns => "automation-runs",
    Decisions => "decisions",
    Custodians => "custodians",
    Models => "models",
    Providers => "providers",
    Structure => "structure",
    StructureRules => "structure-rules",
    StructureTemplates => "structure-templates",
    History => "history",
    Workflow => "workflow",
    Send => "send",
    Feed => "feed",
    Connect => "connect",
    Tings => "tings",
    Identity => "identity",
    Restricted => "restricted",
    Messages => "messages",
    Live => "live",
    Tui => "tui",
    Api => "api",
    Admin => "admin",
    Federation => "federation",
}

#[derive(Clone, Copy)]
pub enum Audience {
    Client,
    Shell,
    Server,
}

/// The first two paragraphs cover discovery and editing respectively.
pub fn shell_primer(read_only: bool) -> &'static str {
    let guide = Topic::Shell
        .markdown()
        .split_once("\n## ")
        .expect("shell primer")
        .0;
    if read_only {
        guide.split("\n\n").nth(1).expect("shell introduction")
    } else {
        guide
    }
}

impl Audience {
    pub fn intro(self) -> &'static str {
        match self {
            Self::Shell => shell_primer(false),
            Self::Client => include_str!("../root/ting.md"),
            Self::Server => include_str!("../root/tingd.md"),
        }
    }

    fn topics(self) -> &'static [Topic] {
        use Topic::*;
        match self {
            Self::Client => &[
                Start,
                Tings,
                Shell,
                Resources,
                CopyFiles,
                Search,
                Monty,
                MontyRead,
                MontyWorkflow,
                Automation,
                Triage,
                AutomationEvents,
                RollingMemory,
                Schedules,
                AutomationRuns,
                Decisions,
                Custodians,
                Models,
                Structure,
                StructureRules,
                StructureTemplates,
                Workflow,
                History,
                Send,
                Messages,
                Feed,
                Connect,
                Identity,
                Restricted,
                Services,
                Api,
                Live,
                Tui,
            ],
            Self::Shell => &[
                Shell, Search, Resources, Monty, Decisions, Structure, History, Workflow, Send,
                Messages, Feed, Services, Models, Automation, Custodians,
            ],
            Self::Server => &[
                Admin,
                Federation,
                Providers,
                Models,
                AutomationRuns,
                Services,
                Api,
                Live,
                Messages,
                Restricted,
            ],
        }
    }

    // Unlisted topics remain addressable by exact slug, including via help.
    pub fn help(self, command: clap::Command) -> clap::Command {
        let Some(topic) = Topic::find(command.get_name()) else {
            return command;
        };
        match self.topics().iter().position(|&item| item == topic) {
            Some(order) => command.hide(false).display_order(order),
            None => command.hide(true),
        }
    }

    fn index(self) -> Value {
        let mut index = catalog(self.topics());
        index["intro"] = json!(self.intro());
        index
    }

    pub fn show(self, topic: Option<Topic>, lookup: &find::Lookup, json: bool) -> io::Result<()> {
        io::stdout()
            .lock()
            .write_all(self.render(topic, lookup, json).as_bytes())
    }

    pub fn render(self, topic: Option<Topic>, lookup: &find::Lookup, json: bool) -> String {
        if let Some(query) = &lookup.find {
            return find::offline(query, json);
        }
        if json && lookup.list {
            format!("{}\n", index())
        } else if json {
            format!("{}\n", topic.map_or_else(|| self.index(), Topic::document))
        } else if let Some(topic) = topic {
            topic.markdown().to_owned()
        } else {
            use std::fmt::Write;
            let (topics, mut out) = if lookup.list {
                (TOPICS, String::new())
            } else {
                (self.topics(), format!("{}\n", self.intro()))
            };
            let width = topics.iter().map(|t| t.name().len()).max().unwrap_or(0);
            for topic in topics {
                writeln!(out, "  {:width$}  {}", topic.name(), topic.title()).unwrap();
            }
            out
        }
    }
}

fn catalog(topics: &[Topic]) -> Value {
    let items = topics
        .iter()
        .copied()
        .map(Topic::summary)
        .collect::<Vec<_>>();
    json!({"items":items})
}

pub fn index() -> Value {
    catalog(TOPICS)
}

impl Topic {
    pub fn find(name: &str) -> Option<Self> {
        TOPICS.iter().copied().find(|topic| topic.name() == name)
    }
    fn title(self) -> &'static str {
        heading(self.markdown())
    }
    fn uri(self) -> String {
        format!("ting://skills/{}", self.name())
    }
    fn summary(self) -> Value {
        json!({"topic":self.name(), "title":self.title(), "uri":self.uri()})
    }
    pub fn document(self) -> Value {
        let mut doc = self.summary();
        doc["markdown"] = json!(self.markdown());
        doc
    }
}

pub mod overview;
pub mod resources;
pub mod structure;
pub mod workflow;

pub fn welcome(s: &str) -> Result<(), &'static str> {
    if s.chars().count() > 256 {
        Err("Welcome must be 256 characters or fewer")
    } else {
        Ok(())
    }
}

pub fn escape(s: &str) -> String {
    let mut result = String::new();
    for c in s.chars() {
        if c.is_control() || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}') {
            result.extend(c.escape_default())
        } else {
            result.push(c)
        }
    }
    result
}

pub fn actor(id: &str, name: Option<&str>) -> String {
    match name.filter(|s| !s.is_empty()) {
        Some(name) => format!("{} ({})", escape(name), escape(id)),
        None => escape(id),
    }
}

pub fn task_line(row: &Value) -> String {
    let state = match row["state"].as_str().unwrap_or_default() {
        "in-progress" => "In progress",
        "pending" => "Pending",
        "reassigned" => "Reassigned",
        "completed" => "Completed",
        "cancelled" => "Cancelled",
        _ => "Task",
    };
    let mut line = format!(
        "\n  {state:<12}  {}  {}",
        row["id"].as_str().unwrap_or_default(),
        escape(row["path"].as_str().unwrap_or_default())
    );
    if let Some(s) = row["description"]
        .as_str()
        .filter(|s| s.chars().count() <= 128)
    {
        line.push_str(&format!("  {}", escape(&json!(s).to_string())));
    }
    line
}

// Visit only typed, visible references. Never substitute actor IDs in user
// text, arbitrary metadata fields, or the sender snapshot on a saved copy.
pub fn attributions(v: &mut Value, visit: &mut impl FnMut(&mut Value)) {
    for field in ["assignee", "author", "owner", "creator"] {
        if let Some(id) = v.get_mut(field).filter(|id| id.is_string()) {
            visit(id);
        }
    }
    for field in ["subscribers", "to"] {
        if let Some(ids) = v.get_mut(field).and_then(Value::as_array_mut) {
            for id in ids {
                visit(id);
            }
        }
    }
    if let Some(work) = v.get_mut("workflow") {
        attributions(work, visit);
    }
    for field in ["items", "events"] {
        if let Some(rows) = v.get_mut(field).and_then(Value::as_array_mut) {
            for row in rows {
                attributions(row, visit);
            }
        }
    }
}

pub fn intelligible(v: &mut Value) {
    if let Some(slugs) = v.as_object_mut().and_then(|o| o.remove("ting_slugs")) {
        ting_references(v, &mut |id| slugs[id].as_str().map(str::to_owned));
    }
    let Some(names) = v.as_object_mut().and_then(|o| o.remove("actor_names")) else {
        return;
    };
    attributions(v, &mut |value| {
        if let Some(id) = value.as_str()
            && let Some(name) = names[id].as_str()
        {
            *value = Value::String(actor(id, Some(name)));
        }
    });
}

// Only typed references may be rendered with local slugs. In particular,
// file contents, custom metadata, TLDRs and quoted paths must stay verbatim.
pub fn ting_references(v: &mut Value, visit: &mut impl FnMut(&str) -> Option<String>) {
    for key in ["ting", "reference", "reply_to", "download"] {
        let Some(Value::String(s)) = v.get_mut(key) else {
            continue;
        };
        let start = if key == "download" {
            let Some(pos) = s.find('\'') else { continue };
            pos + 1
        } else {
            0
        };
        let id = s[start..].split([':', '.']).next().unwrap();
        if resources::is_ting_id(id)
            && let Some(slug) = visit(id)
        {
            s.replace_range(start..start + id.len(), &slug);
        }
    }
    if let Some(work) = v.get_mut("workflow") {
        ting_references(work, visit);
    }
    for key in ["items", "events", "subscriptions", "resources"] {
        if let Some(Value::Array(rows)) = v.get_mut(key) {
            for row in rows {
                ting_references(row, visit);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_qualified_selectors_choose_a_ting() {
        use resources::qualifier;
        for local in ["/file", "res-abc12345", "wf-abc12345", "iam-abc12"] {
            assert_eq!(qualifier(&format!("release-3:{local}")), Some("release-3"));
        }
        for text in [
            ":/file",
            "key:value",
            "https://example.org",
            "/a:/b",
            "t-12345.msg-abc",
        ] {
            assert_eq!(qualifier(text), None);
        }
    }

    #[test]
    fn render_typed_references_only() {
        let mut page = json!({
            "ting_slugs":{"t-12345":"work"},
            "items":[{
                "ting":"t-12345", "reference":"t-12345.msg-abc",
                "reply_to":"t-12345.msg-def",
                "resources":[{"reference":"t-12345:/t-12345:/file"}],
                "subscriptions":[{"reference":"t-12345.sub-123"}],
                "workflow":{"reference":"t-12345:wf-123"},
                "fields":{"reference":"t-12345:/file"},
                "body":"t-12345:/file", "tldr":"t-12345"
            },{"reference":"t-99999:/file"},
            {"download":"ting cp --at 5 't-12345:/t-12345:/file' ./download"}]
        });
        intelligible(&mut page);
        let row = &page["items"][0];
        assert_eq!(row["ting"], "work");
        assert_eq!(row["reference"], "work.msg-abc");
        assert_eq!(row["reply_to"], "work.msg-def");
        assert_eq!(row["resources"][0]["reference"], "work:/t-12345:/file");
        assert_eq!(row["subscriptions"][0]["reference"], "work.sub-123");
        assert_eq!(row["workflow"]["reference"], "work:wf-123");
        assert_eq!(row["fields"]["reference"], "t-12345:/file");
        assert_eq!(row["body"], "t-12345:/file");
        assert_eq!(row["tldr"], "t-12345");
        assert_eq!(page["items"][1]["reference"], "t-99999:/file");
        assert_eq!(
            page["items"][2]["download"],
            "ting cp --at 5 'work:/t-12345:/file' ./download"
        );
    }
}
