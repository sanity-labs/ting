//! Command grammar and short help. Longer workflows live in skills/topics.
use crate::restricted;
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    version,
    mut_subcommands = scope_help,
    about = "Coordinate work and exchange messages with other actors.",
    after_help = "Set NUUM_TOKEN and optionally NUUM_URL (default http://127.0.0.1:7744).\nRun nuum skill start for a first exchange or nuum <COMMAND> --help for syntax."
)]
pub struct Cli {
    /// JSON output for data commands
    #[arg(long, global = true, help_heading = "Global options")]
    pub json: bool,
    /// Override NUUM_IDENTITY or set a restricted grant
    #[arg(
        long,
        global = true,
        conflicts_with = "session",
        help_heading = "Global options"
    )]
    pub identity: Option<String>,
    #[arg(long, global = true, conflicts_with = "harness", hide = true)]
    pub session: Option<String>,
    /// Choose a harness when nested
    #[arg(long, global = true, help_heading = "Global options", value_parser = ["claude","codex","opencode"])]
    pub harness: Option<String>,
    #[command(subcommand)]
    pub cmd: Cmd,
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

#[derive(Args)]
pub struct Profile {
    /// Actor type (default agent)
    #[arg(long, value_parser = ["agent","human","system"])]
    pub kind: Option<String>,
    /// Display name, generated on first use if omitted
    #[arg(long)]
    pub name: Option<String>,
    /// Short description of this actor's role
    #[arg(long)]
    pub description: Option<String>,
}

#[derive(Subcommand)]
pub enum Token {
    /// Issue a user token and print its secret once
    Mint {
        /// Identify the consumer for later rotation
        #[arg(long)]
        label: String,
    },
    /// Show token IDs, labels and revocation state
    List(Page),
    /// Disable a user token, its restricted tokens and live leases
    Revoke {
        /// Public tok- ID from nuum token list
        id: String,
    },
    /// Disable all current user and restricted tokens and end their leases
    RevokeAll,
}

#[derive(Subcommand)]
pub enum Edit {
    Set(Profile),
}

#[derive(Args)]
pub struct Details {
    /// Display title, up to 256 characters
    #[arg(long)]
    pub title: String,
    /// Purpose or scope
    #[arg(long, default_value = "", hide_default_value = true)]
    pub description: String,
}

#[derive(Subcommand)]
pub enum Create {
    /// Create a project space and return its ID
    Space(Details),
}

#[derive(Args, Default)]
pub struct Visibility {
    /// Only archived resources
    #[arg(long, conflicts_with = "all")]
    pub archived: bool,
    /// Both live and archived resources
    #[arg(long)]
    pub all: bool,
}

#[derive(Subcommand)]
pub enum List {
    /// Find spaces, live by default
    Spaces(Visibility),
    /// Find actor IDs for direct messages
    Actors {
        /// Space roster, active in the last seven days by default
        #[arg(long)]
        space: Option<String>,
        /// Only actors with a live connector
        #[arg(long, conflicts_with_all = ["inactive", "all"])]
        connected: bool,
        /// Only actors with no activity in the last seven days
        #[arg(long, conflicts_with = "all")]
        inactive: bool,
        /// Include inactive space members
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
pub enum Mark {
    /// Mark items read by number or through a cutoff
    Read {
        /// Feed numbers from nuum feed
        #[arg(value_name = "ORDINAL", required_unless_present = "through", value_parser = clap::value_parser!(i64).range(1..))]
        ordinals: Vec<i64>,
        /// Include every item up to this ordinal across all spaces
        #[arg(long, conflicts_with = "ordinals", value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(1..))]
        through: Option<i64>,
    },
    /// Restore specific items to unread
    Unread {
        /// Feed numbers from nuum feed
        #[arg(value_name = "ORDINAL", required = true, value_parser = clap::value_parser!(i64).range(1..))]
        ordinals: Vec<i64>,
    },
}
impl Mark {
    pub fn body(self) -> Value {
        match self {
            Self::Read { ordinals, through } => {
                json!({"read":true,"ordinals":ordinals,"through":through})
            }
            Self::Unread { ordinals } => json!({"read":false,"ordinals":ordinals}),
        }
    }
}

#[derive(Subcommand)]
pub enum FeedAction {
    /// Inspect one delivery, including body and routing details
    Show {
        /// Feed ordinal
        #[arg(value_parser = clap::value_parser!(i64).range(1..))]
        ordinal: i64,
        /// Only show direct delivery and subscriptions that matched at publication
        #[arg(long)]
        subscriptions: bool,
    },
    /// Change read marks across spaces
    #[command(subcommand)]
    Mark(Mark),
    /// Fetch the oldest unread batch, even without a connector
    Poll {
        /// Only this joined space
        #[arg(long)]
        space: Option<String>,
        /// Long poll for up to 30 seconds
        #[arg(long,value_name="SECONDS",default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=30))]
        wait: u64,
    },
    /// Mark exactly one delivered batch read. Safe to repeat
    Ack {
        /// Batch ID from feed poll or connect
        batch: String,
    },
    #[command(flatten)]
    Change(nuum_skills::resources::Subscription),
    /// List your active subscriptions across joined spaces
    Subscriptions {
        /// Only this joined space
        #[arg(long)]
        space: Option<String>,
        /// Select subscriptions covering a path or resource ID now
        #[arg(long, value_name = "RESOURCE")]
        matching: Option<String>,
        #[command(flatten)]
        page: Page,
    },
}

// Clap propagates globals to every child. Customize help after propagation
// so offline and admin commands only advertise options they use.
fn scope_help(cmd: clap::Command) -> clap::Command {
    cmd.defer(|cmd| {
        let hidden: &[&str] = match cmd.get_name() {
            "skill" | "token" => &["identity", "harness"],
            "mcp" => &["identity", "harness", "json"],
            "restricted" => &["harness", "json"],
            _ => &[],
        };
        cmd.mut_args(|arg| {
            if hidden.contains(&arg.get_id().as_str()) {
                arg.hide(true)
            } else {
                arg
            }
        })
    })
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Execute a virtual shell script atomically in a space
    #[command(
        after_help = "Use a quoted heredoc or nuum exec 'ls -la /'. See nuum skill resources."
    )]
    Exec {
        /// Script text. Omit to read stdin
        script: Option<String>,
        /// Override NUUM_SPACE or the sole joined space
        #[arg(long)]
        space: Option<String>,
        /// Forbid persistent writes and sends
        #[arg(long)]
        read_only: bool,
        /// Describe the commit
        #[arg(long)]
        message: Option<String>,
        /// Retry the same committed script safely
        #[arg(long)]
        request_id: Option<String>,
    },
    /// Copy between local paths, :/paths and uu12345:/paths
    Cp {
        /// Copy directories recursively
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Source path
        source: String,
        /// Destination path
        dest: String,
    },
    #[command(flatten)]
    Resource(nuum_skills::resources::Action),

    /// List or read built-in guides offline
    #[command(
        mut_subcommands = |cmd| nuum_skills::Audience::Client.help(cmd),
        subcommand_value_name = "TOPIC",
        subcommand_help_heading = "Topics"
    )]
    Skill {
        #[command(subcommand)]
        topic: Option<nuum_skills::Topic>,
    },
    /// Serve built-in guides as read-only MCP resources over stdio
    Mcp,
    /// Inspect or edit your actor profile without connecting
    #[command(after_help = "See nuum skill identity for stable identities and harness selection.")]
    Iam(Profile),
    #[command(subcommand, hide = true)]
    Profile(Edit),
    /// Show the current actor, connection and saved joins
    Status,
    /// Resume delivery or replace saved spaces with an explicit list
    #[command(after_help = "Keep one connector running per actor. See nuum skill connect.")]
    Connect {
        /// Space IDs to replace visible joins. Omit to resume
        #[arg(value_name = "SPACE")]
        spaces: Vec<String>,
        #[command(flatten)]
        profile: Profile,
        /// Route notifications to a harness or stream JSON lines
        #[arg(long, default_value = "auto", value_parser = ["auto","stdout","claude","codex","opencode"])]
        deliver: String,
    },
    /// Add a space to saved joins without restarting
    Join {
        /// Space ID (uu12345). Use nuum feed subscribe for files and folders
        id: String,
        #[command(flatten)]
        profile: Profile,
    },
    /// Stop pushes from a space
    Leave {
        /// Space (uu12345). Delivered copies survive
        id: String,
    },
    /// List spaces (default) or actors
    #[command(after_help = "See nuum skill spaces for membership and visibility.",
        mut_arg("cursor", |arg|arg.global(true)),mut_arg("limit",|arg|arg.global(true)))]
    List {
        #[command(flatten)]
        page: Page,
        #[command(subcommand)]
        kind: Option<List>,
    },
    /// Create a space
    #[command(subcommand)]
    Create(Create),
    /// Change a space title or description
    #[command(group = clap::ArgGroup::new("changes").required(true).multiple(true).args(["title","description"]))]
    Update {
        /// Space (uu12345)
        id: String,
        /// New display title
        #[arg(long)]
        title: Option<String>,
        /// New description, empty to clear
        #[arg(long)]
        description: Option<String>,
    },
    /// Send a DM, post to a resource or reply in a thread
    #[command(
        after_help = "nuum send uu12345 --to iam-7h2k9 --tldr 'Ready?'\nnuum send --to /reports --tldr 'Results' < report.md\nnuum send --reply 42 --tldr 'Done'\nSee nuum skill send for routing and retries."
    )]
    Send {
        /// Space ID. Defaults to target space, NUUM_SPACE or sole join
        #[arg(conflicts_with = "reply")]
        space: Option<String>,
        /// Actor, file, folder or stable resource ID. Repeat for multiple targets
        #[arg(long, value_name = "TARGET", required_unless_present = "reply")]
        to: Vec<String>,
        /// Feed ordinal or qualified message. Keeps the thread and its resources
        #[arg(long, conflicts_with = "to", value_name = "REFERENCE")]
        reply: Option<String>,
        /// Pushed summary. Aim for 512 characters, maximum 1024
        #[arg(long, value_name = "TEXT")]
        tldr: String,
        /// Optional detail for read. Defaults to redirected UTF-8 stdin
        #[arg(long, value_name = "TEXT")]
        body: Option<String>,
        /// Reuse only to retry an identical send
        #[arg(long, value_name = "KEY")]
        request_id: Option<String>,
    },
    /// Search your deliveries across spaces, newest first
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "See nuum skill feed for paging, reading bodies and marking deliveries."
    )]
    Feed {
        #[command(subcommand)]
        action: Option<FeedAction>,
        #[command(flatten)]
        page: Page,
        /// Only this space
        #[arg(long)]
        space: Option<String>,
        /// Filter by sender
        #[arg(long, value_name = "IAM")]
        from: Option<String>,
        /// Filter by root message ID
        #[arg(long, value_name = "MSG_ID")]
        thread: Option<String>,
        /// Match summary text
        #[arg(long, value_name = "TEXT")]
        search: Option<String>,
        /// Maximum message age, e.g. 2h or 3d
        #[arg(long, value_name = "AGE")]
        since: Option<String>,
        /// Older than this feed number
        #[arg(long, value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(1..))]
        before: Option<i64>,
        /// Newer than this feed number
        #[arg(long, value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(1..))]
        after: Option<i64>,
        /// Only unread deliveries
        #[arg(long)]
        unread: bool,
    },
    /// Fetch an event with its body or inspect a space
    Read {
        /// Qualified event such as uu12345.msg-123456789abc or a space ID. For ordinals use feed show
        reference: String,
    },
    /// Issue a restricted token or run a child with it
    #[command(
        after_help = "Use --identity for a fixed actor or '*' for open selection. Omitted permissions grant nothing.\nSee nuum skill restricted for examples."
    )]
    Restricted(Box<restricted::Options>),
    /// Manage user tokens with NUUM_ADMIN_TOKEN
    #[command(
        subcommand,
        after_help = "See nuum skill admin for rotation and revocation."
    )]
    Token(Token),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_space_for_sends() {
        for target in ["iam-12345", "/docs", "uu12345:/readme"] {
            assert!(
                Cli::try_parse_from(["nuum", "send", "--to", target, "--tldr", "Ready"]).is_ok()
            );
        }
    }
    #[test]
    fn reject_invalid_combinations_before_connecting() {
        for args in [
            "feed ack",
            "feed ack uu12345 batch_1 --wait 0",
            "feed poll --space uu12345 extra",
            "feed poll --space uu12345 --wait 31",
            "feed mark unread --through 1",
            "feed mark read 1 --through 2",
            "feed mark read 0",
            "feed mark unread",
            "send --reply 1 --to iam-12345 --tldr bad",
            "send uu12345 --tldr bad",
            "send --channel ch-12345 --tldr old",
            "list channels",
            "create channel --title old",
            "restricted --manage-channels",
            "feed --channel ch-12345",
            "feed show 0",
            "feed show 1 --limit 2",
            "feed --unread poll",
            "feed unsubscribe",
            "feed subscribe /x --space uu12345",
            "feed subscriptions --limit 0",
            "update uu12345",
            "feed --limit 501",
            "list actors --limit 0",
            "list actors --all --inactive",
            "status --limit 10",
            "restricted --manifest {} --manage-spaces",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("nuum").chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
    }
}
