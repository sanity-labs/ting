//! Put new commands here by default. Both dispatchers must handle each variant.
//! Keep host-only operations in the client's Cmd and exec-only ones in Builtin.
use crate::resources::{Action, Subscription};
use clap::{Args, Parser, Subcommand};

#[derive(Subcommand)]
pub enum Shared<
    SendOptions: Args = (),
    Scope: Args = (),
    ModelOptions: Args = (),
    GuideOptions: Args = (),
> {
    #[command(flatten)]
    Resource(Action),
    /// Inspect an actor, call a command or declare your own
    #[command(
        after_help = "ting commands declare < commands.json\nting commands github sync --help\nting commands github sync --since yesterday\nSee ting skill services for declarations and replies."
    )]
    Commands(crate::actors::Options),

    /// Find a guide for a task, read a topic or list guides
    #[command(
        args_conflicts_with_subcommands = true,
        mut_subcommands = |cmd| crate::Audience::Client.help(cmd),
        subcommand_value_name = "TOPIC",
        subcommand_help_heading = "Topics"
    )]
    Skill {
        /// Search all guides offline and read the best match
        #[arg(long, value_name="WORDS", value_parser=crate::find::query)]
        find: Option<String>,
        #[command(flatten)]
        rank: GuideOptions,
        #[command(subcommand)]
        topic: Option<crate::Topic>,
    },

    /// Browse ting correspondence including direct messages (ting skill messages)
    Messages {
        /// Message ID or qualified reference (t-12345.msg-123456789abc)
        #[arg(conflicts_with_all = ["from", "to", "thread", "search", "since", "until", "before", "after", "bodies"])]
        reference: Option<String>,
        #[command(flatten)]
        scope: Scope,
        /// Sender IAM or actor slug
        #[arg(long)]
        from: Option<String>,
        /// Recipient IAM, actor slug, resource ID, path or quoted glob
        #[arg(long)]
        to: Option<String>,
        /// Root message ID
        #[arg(long)]
        thread: Option<String>,
        /// Match all words or quoted phrases across TLDR and body
        #[arg(long)]
        search: Option<String>,
        /// Inclusive UTC date, RFC3339, epoch ms or age (2h)
        #[arg(long)]
        since: Option<String>,
        /// Exclusive end time in the same format
        #[arg(long)]
        until: Option<String>,
        /// Older than this ting sequence
        #[arg(long,value_parser=clap::value_parser!(i64).range(1..),conflicts_with="after")]
        before: Option<i64>,
        /// Scan forward from this exclusive sequence
        #[arg(long,value_parser=clap::value_parser!(i64).range(0..))]
        after: Option<i64>,
        /// Latest N unless scanning forward
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u16).range(1..=500))]
        limit: u16,
        /// Include full message bodies
        #[arg(long)]
        bodies: bool,
    },
    /// Fetch an event with its body or inspect a ting
    Read {
        /// Qualified event such as t-12345.msg-123456789abc or a ting slug or ID. For ordinals use feed show
        reference: String,
    },
    /// Run a one-off application query. See ting skill live
    Query {
        /// JSON query object, or - for stdin
        query: String,
    },
    /// Show the current actor and ting context
    Status,
    /// Explore providers, available models and role preferences. See ting skill models
    Models(crate::models::Options<ModelOptions>),
    /// Send a DM, post to a resource or reply in a thread
    #[command(
        group = clap::ArgGroup::new("recipient").required(true).args(["to", "reply"]),
        after_help = "ting send --to iam-7h2k9 --tldr 'Ready?'\nting send --to /reports --tldr 'Results' < report.md\nting send --reply t-12345.msg-123456789abc --tldr 'Done'\nValues may start with -. Pipe long or multi-line bodies on stdin.\nSee ting skill send for routing and retries."
    )]
    Send {
        // The host can select a ting and retry a send. In Bashkit both
        // options belong to the enclosing exec, so this expands to ().
        #[command(flatten)]
        options: SendOptions,
        /// Actor ID or slug, file, folder or resource ID. Repeat for multiple targets
        #[arg(long, value_name = "TARGET")]
        to: Vec<String>,
        /// Qualified message in this ting. Keeps the thread and its resources
        #[arg(long, visible_alias = "reply-to", value_name = "REFERENCE")]
        reply: Option<String>,
        /// Pushed summary. Aim for 512 characters, maximum 1024
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        tldr: String,
        /// Optional detail for read. Defaults to redirected UTF-8 stdin
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        body: Option<String>,
        /// Structured JSON object returned in a reply to a command
        #[arg(long, requires = "reply")]
        result: Option<String>,
    },
}

#[derive(Parser)]
#[command(name = "ting", about = "Work with resources in this ting",
    mut_subcommand("skill", |skill| skill.after_help("For model ranking use decide --skills -q QUESTION. This sends the question and guides to the Decision provider.").mut_subcommands(|cmd| crate::Audience::Shell.help(cmd))))]
pub struct Inside {
    /// JSON output for data commands
    #[arg(long, global = true, help_heading = "Global options")]
    pub json: bool,
    #[command(subcommand)]
    pub command: Builtin,
}

#[derive(Subcommand)]
pub enum Builtin {
    #[command(flatten)]
    Shared(Shared),
    /// Search saved deliveries and manage subscriptions in this ting
    #[command(args_conflicts_with_subcommands = true)]
    Feed(Feed),
    /// Find actors in this ting
    #[command(mut_arg("cursor", |arg|arg.global(true)),mut_arg("limit",|arg|arg.global(true)))]
    List {
        #[command(flatten)]
        page: Page,
        #[command(subcommand)]
        kind: List,
    },
}

#[derive(Args)]
pub struct Page {
    /// Continue with the previous page's next value and the same filters
    #[arg(long)]
    pub cursor: Option<String>,
    /// Rows per page, 1 to 500 (default 100)
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=500))]
    pub limit: Option<u16>,
}

#[derive(Subcommand)]
pub enum List<Scope: Args = ()> {
    /// Find actor IDs for direct messages
    Actors {
        #[command(flatten)]
        scope: Scope,
        /// Only actors with a live connector
        #[arg(long, conflicts_with_all = ["inactive", "all"])]
        connected: bool,
        /// Only actors with no activity in the last seven days
        #[arg(long, conflicts_with = "all")]
        inactive: bool,
        /// Include inactive and closed actors
        #[arg(long)]
        all: bool,
    },
}

impl<Scope: Args> List<Scope> {
    pub fn actor_filter(&self) -> &'static str {
        match self {
            Self::Actors {
                connected: true, ..
            } => "connected",
            Self::Actors { inactive: true, .. } => "inactive",
            Self::Actors { all: true, .. } => "all",
            Self::Actors { .. } => "active",
        }
    }
}

#[derive(Subcommand)]
pub enum FeedAction<Scope: Args = (), Extra: Subcommand = ()> {
    /// Inspect one delivery, including body and routing details
    Show {
        /// Feed ordinal
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        ordinal: i64,
        /// Only show direct delivery and subscriptions that matched at publication
        #[arg(long)]
        subscriptions: bool,
    },
    #[command(flatten)]
    Extra(Extra),
    #[command(flatten)]
    Change(Subscription),
    /// List your active subscriptions
    Subscriptions {
        #[command(flatten)]
        scope: Scope,
        /// Select subscriptions covering a path or resource ID now
        #[arg(long, value_name = "RESOURCE")]
        matching: Option<String>,
        #[command(flatten)]
        page: Page,
    },
}

#[derive(Args)]
pub struct Feed<Scope: Args = (), Extra: Subcommand = ()> {
    #[command(subcommand)]
    pub action: Option<FeedAction<Scope, Extra>>,
    #[command(flatten)]
    pub page: Page,
    #[command(flatten)]
    pub scope: Scope,
    /// Filter by sender IAM or actor slug
    #[arg(long, value_name = "IAM")]
    pub from: Option<String>,
    /// Explicit recipient, including resource posts (me, IAM or actor slug)
    #[arg(long)]
    pub to: Option<String>,
    /// Filter by root message ID
    #[arg(long, value_name = "MSG_ID")]
    pub thread: Option<String>,
    /// Match summary text
    #[arg(long, value_name = "TEXT")]
    pub search: Option<String>,
    /// Maximum message age, e.g. 2h or 3d
    #[arg(long, value_name = "AGE")]
    pub since: Option<String>,
    /// Older than this feed number
    #[arg(long, value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(1..))]
    pub before: Option<i64>,
    /// Newer than this feed number
    #[arg(long, value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(0..))]
    pub after: Option<i64>,
}

impl<Scope: Args, Extra: Subcommand> Feed<Scope, Extra> {
    pub fn filters(self) -> impl Iterator<Item = (&'static str, String)> {
        [
            ("from", self.from),
            ("to", self.to),
            ("thread", self.thread),
            ("search", self.search),
            ("since", self.since),
            ("before", self.before.map(|n| n.to_string())),
            ("after", self.after.map(|n| n.to_string())),
        ]
        .into_iter()
        .filter_map(|(key, value)| value.map(|v| (key, v)))
    }
}
