//! One built-in catalog for local help, HTTP and MCP. No runtime file access.
mod mcp;
pub use mcp::{serve, serve_queries};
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
    Resources => "resources",
    History => "history",
    Workflow => "workflow",
    Send => "send",
    Feed => "feed",
    Connect => "connect",
    Spaces => "spaces",
    Identity => "identity",
    Restricted => "restricted",
    Messages => "messages",
    Live => "live",
    Api => "api",
    Admin => "admin",
}

#[derive(Clone, Copy)]
pub enum Audience {
    Client,
    Server,
}

impl Audience {
    pub fn intro(self) -> &'static str {
        match self {
            Self::Client => include_str!("../root/nuum.md"),
            Self::Server => include_str!("../root/nuumd.md"),
        }
    }

    fn topics(self) -> &'static [Topic] {
        use Topic::*;
        match self {
            Self::Client => &[
                Start, Resources, Workflow, History, Send, Messages, Feed, Connect, Spaces,
                Identity, Restricted, Api, Live,
            ],
            Self::Server => &[Admin, Api, Live, Messages, Restricted],
        }
    }

    // Unlisted topics remain addressable by exact slug, including via help.
    pub fn help(self, command: clap::Command) -> clap::Command {
        let Some(topic) = Topic::find(command.get_name()) else {
            return command;
        };
        match self.topics().iter().position(|&item| item == topic) {
            Some(order) => command.display_order(order),
            None => command.hide(true),
        }
    }

    fn index(self) -> Value {
        let mut index = catalog(self.topics());
        index["intro"] = json!(self.intro());
        index
    }

    pub fn show(self, topic: Option<Topic>, json: bool) -> io::Result<()> {
        let mut out = io::stdout().lock();
        if json {
            writeln!(
                out,
                "{}",
                topic.map_or_else(|| self.index(), Topic::document)
            )
        } else if let Some(topic) = topic {
            out.write_all(topic.markdown().as_bytes())
        } else {
            writeln!(out, "{}", self.intro())?;
            for topic in self.topics() {
                writeln!(out, "  {:12} {}", topic.name(), topic.title())?;
            }
            Ok(())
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
        format!("nuum://skills/{}", self.name())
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

pub mod resources;
pub mod workflow;
