//! Command grammar and short help. Longer workflows live in skills/topics.
use crate::restricted;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use ting_skills::resources::{Action, Subscription};

#[derive(Parser)]
#[command(
    version,
    mut_subcommands = scope_help,
    about = "Coordinate work, exchange messages, and run commands offered by connected programs.\nWhat is possible in a ting depends on who is connected; run `ting commands` before concluding Ting cannot do something.",
    after_help = "Run `ting` in an interactive terminal to open the TUI (or `ting tui [TING]`).\nRun `ting commands` to see commands offered by connected services in a ting.\nSet TING_TOKEN and optionally TING_URL (default http://127.0.0.1:7744).\nRun ting skill start for a first exchange or ting <COMMAND> --help for syntax."
)]
pub struct Cli {
    /// JSON output for data commands
    #[arg(long, global = true, help_heading = "Global options")]
    pub json: bool,
    /// Override the detected identity or set a restricted grant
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
    #[arg(long, global = true, help_heading = "Global options", value_parser = ["claude","codex","opencode","spinor"])]
    pub harness: Option<String>,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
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
        /// Public tok- ID from ting token list
        id: String,
    },
    /// Disable all current user and restricted tokens and end their leases
    RevokeAll,
}

#[derive(Subcommand)]
pub enum IdentityAction {
    /// Permanently close this IAM in every ting and release its identity for reuse
    Close {
        /// Public final statement
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum Edit {
    Set(Profile),
}

#[derive(Args)]
pub struct Details {
    /// Optional installation-wide slug, e.g. release-review
    #[arg(long)]
    pub slug: Option<String>,
    /// Display title, up to 256 characters
    #[arg(long)]
    pub title: String,
    /// Purpose or scope
    #[arg(long, default_value = "", hide_default_value = true)]
    pub description: String,
    /// Short instructions shown on connect (up to 256 characters)
    #[arg(long, value_parser=parse_welcome, default_value="")]
    pub welcome: String,
}

#[derive(Args)]
pub struct Visibility {
    /// Only archived tings
    #[arg(long, conflicts_with = "all")]
    pub archived: bool,
    /// Both live and archived tings
    #[arg(long)]
    pub all: bool,
}

#[derive(Subcommand)]
pub enum List {
    /// Find actor IDs for direct messages
    Actors {
        /// Only members of this ting. Active in the last seven days by default
        #[arg(long = "in")]
        ting: Option<String>,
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
    /// Fetch events oldest first after a caller-managed ordinal
    #[command(
        after_help = "Use --json and pass next to --after on the following poll. This never moves the connector cursor."
    )]
    Poll {
        /// Filter by ting
        #[arg(long = "in")]
        ting: Option<String>,
        /// Last ordinal already processed. Start at zero for the full feed
        #[arg(long,default_value_t=0,value_parser=clap::value_parser!(i64).range(0..))]
        after: i64,
        /// Maximum events to return
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u16).range(1..=500))]
        limit: u16,
        /// Long poll for up to 30 seconds
        #[arg(long,value_name="SECONDS",default_value_t=0,value_parser=clap::value_parser!(u64).range(0..=30))]
        wait: u64,
    },
    #[command(flatten)]
    Change(ting_skills::resources::Subscription),
    /// List your active subscriptions across joined tings
    Subscriptions {
        /// Only this joined ting
        #[arg(long = "in")]
        ting: Option<String>,
        /// Select subscriptions covering a path or resource ID now
        #[arg(long, value_name = "RESOURCE")]
        matching: Option<String>,
        #[command(flatten)]
        page: Page,
    },
}

// Add the selector only on the host. Shared resource and subscription
// commands also run inside a shell where the enclosing ting is fixed.
fn scoped(cmd: clap::Command) -> clap::Command {
    let cmd = cmd.mut_subcommands(scoped);
    if cmd.is_subcommand_required_set() {
        return cmd;
    }
    cmd.arg(
        clap::Arg::new("host_ting")
            .long("in")
            .value_name("TING")
            .help("Override TING_IN or the sole joined ting"),
    )
}

impl Cli {
    pub fn parse_host() -> (Self, Option<String>) {
        let matches = Self::command()
            .get_matches_from(ting_skills::structure::arguments(std::env::args_os()));
        let mut leaf = &matches;
        while let Some((_, child)) = leaf.subcommand() {
            leaf = child;
        }
        let ting = leaf
            .try_get_one::<String>("host_ting")
            .ok()
            .flatten()
            .cloned();
        let cli = Self::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
        (cli, ting)
    }
}

// Clap propagates globals to every child. Customize help after propagation
// so offline and admin commands only advertise options they use.
fn scope_help(cmd: clap::Command) -> clap::Command {
    if Action::has_subcommand(cmd.get_name()) {
        return scoped(cmd);
    }
    cmd.defer(|cmd| {
        let hidden: &[&str] = match cmd.get_name() {
            "skill" | "token" => &["identity", "harness"],
            "mcp" | "self-update" => &["identity", "harness", "json"],
            "restricted" => &["harness", "json"],
            "tui" => &["json"],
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
    /// Ask a read-only agent to investigate this ting and return a report
    #[command(
        after_help = "Uses a tool-capable role in /.config/models.toml. See ting skill models. The prompt and tool results go to the configured model."
    )]
    Answer {
        /// Select a ting by slug or ID (defaults to TING_IN or your sole join)
        #[arg(long = "in")]
        ting: Option<String>,
        /// Prompt for the agent. Omit to read stdin
        #[arg(short, long)]
        prompt: Option<String>,
        /// Tool-capable model role
        #[arg(long, default_value = "answer")]
        role: String,
        /// Advisory time budget, e.g. 45s or 2m. Allows 15s to finish
        #[arg(long, default_value = "60s")]
        time: String,
    },
    /// Explore providers, available models and role preferences. See ting skill models
    Models(crate::models::Options),
    /// Inspect, operate and debug event-driven Monty handlers
    Automation {
        /// Select a ting by slug or ID
        #[arg(long = "in", global = true)]
        ting: Option<String>,
        #[command(subcommand)]
        action: ting_skills::automation::Automation,
    },
    /// Execute a virtual shell script atomically in a ting
    #[command(
        after_help = "Use a quoted heredoc or ting exec 'ls -la /'. See ting skill resources."
    )]
    Exec {
        /// Script text. Omit to read stdin
        script: Option<String>,
        /// Override TING_IN or the sole joined ting
        #[arg(long = "in")]
        ting: Option<String>,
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
    /// Copy between local paths, :/paths and t-12345:/paths
    #[command(
        after_help = "Examples\n  ting cp -r ./assets :/assets\n  ting cp --at 42 :/clip.mp4 ./clip.mp4\n  ting cp :/report.pdf - | pdftotext - -\n\nCopies preserve bytes. Overwriting a ting file keeps its ID. Use - for one file only."
    )]
    Cp {
        /// Select the ting for :/ paths
        #[arg(long = "in")]
        ting: Option<String>,
        /// Copy directories recursively
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Create missing parent folders of an uploaded destination, like mkdir -p
        #[arg(short = 'p', long)]
        parents: bool,
        /// Read the ting source at this historical version
        #[arg(long)]
        at: Option<i64>,
        /// Source path or - for stdin
        source: String,
        /// Destination path or - for stdout
        dest: String,
    },
    #[command(flatten)]
    Resource(ting_skills::resources::Action),

    /// List connected service commands in a ting, or inspect one command's help
    #[command(
        after_help = "Examples\n  ting commands\n  ting commands --in t-12345\n  ting commands translate\n  ting commands iam-k2p9x/translate\n\nRun a command with `ting run REF ARGS` using the full reference printed here.\nSee `ting skill services` for references, keys and recovery."
    )]
    Commands {
        /// Optional command name, SERVICE/NAME, or full reference to inspect
        name: Option<String>,
        /// Ting slug or ID (defaults to TING_IN or the sole joined ting)
        #[arg(long = "in")]
        ting: Option<String>,
    },
    /// Call a connected service command by its full reference
    #[command(
        after_help = "Examples\n  ting run t-12345/iam-k2p9x/translate@Vx3q9k7DfPz2Lm8RtY4wAb '{\"text\":\"Good morning\",\"language\":\"fr\"}'\n  ting run t-12345/iam-k2p9x/glossary@Vx3q9k7DfPz2Lm8RtY4wAb - < args.json\n\nAlways pass a full reference from `ting commands` (short names are never run).\nBefore sending, `ting run` prints a pasteable `ting lookup` command on its own\nstderr line. `--json` applies to results on stdout only; errors and the lookup\nline are plain text on stderr.\nA Ting refusal before dispatch (409, 422 or 429 busy) covers this attempt\nonly. A proxy 429 leaves the outcome unknown. Check the original lookup\nbefore repeating with the same caller, ting, service, command, arguments\nand --request-id. Never use a fresh key to recover an unknown outcome.\nFailed and stranded results exit nonzero. Accepted and started exit zero\nwhile work is pending. Only done confirms success. See `ting skill services`."
    )]
    Run {
        /// Full command reference TING/SERVICE-IAM/COMMAND@REVISION from `ting commands`
        #[arg(value_name = "REF")]
        reference: String,
        /// JSON object of named arguments, or - to read from stdin
        #[arg(value_name = "ARGS", allow_hyphen_values = true)]
        args: String,
        /// Reuse an exact 22-character key for an identical repeat call
        #[arg(long, value_name = "KEY", allow_hyphen_values = true)]
        request_id: Option<String>,
    },
    /// Check the status of an earlier `ting run` call without starting work
    #[command(
        after_help = "Example\n  ting lookup t-12345 iam-k2p9x Qm3vT8kLp2XcR7nW4yZa9B\n\nUse the exact command printed to stderr by `ting run`.\n`--json` applies to results on stdout only; errors are plain text on stderr.\nNever starts work. A refused repeat says nothing about an earlier call.\nThe state none is a snapshot. An earlier call may still arrive.\nFailed and stranded results exit nonzero. Check for done before assuming\nsuccess, even when the exit status is zero. See `ting skill services`."
    )]
    Lookup {
        /// Ting slug or ID (e.g. t-12345)
        ting: String,
        /// Service IAM ID (e.g. iam-k2p9x)
        service: String,
        /// 22-character call key printed by `ting run`
        #[arg(allow_hyphen_values = true)]
        key: String,
    },

    /// List or read built-in guides offline
    #[command(
        mut_subcommands = |cmd| ting_skills::Audience::Client.help(cmd),
        subcommand_value_name = "TOPIC",
        subcommand_help_heading = "Topics"
    )]
    Skill {
        #[command(subcommand)]
        topic: Option<ting_skills::Topic>,
    },
    /// Serve MCP guides and supported session channels over stdio
    Mcp {
        /// Also expose the authenticated ting_query read tool
        #[arg(long)]
        queries: bool,
    },
    /// Run a one-off application query. See ting skill live
    Query {
        /// JSON query object, or - for stdin
        query: String,
    },
    /// Watch a ting live, read its files and take part in conversations
    Tui {
        /// Ting slug or ID (defaults to TING_IN or the sole ting)
        ting: Option<String>,
    },
    /// Inspect or edit your actor profile without connecting
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "See ting skill identity for stable identities and harness selection."
    )]
    Iam {
        #[command(flatten)]
        profile: Profile,
        #[command(subcommand)]
        action: Option<IdentityAction>,
    },
    #[command(subcommand, hide = true)]
    Profile(Edit),
    /// Show the current actor, connection, welcomes, commands and active assignments
    Status,
    /// Resume delivery or replace saved tings with an explicit list
    #[command(
        after_help = "Native delivery starts with one brief, then batches live events for up to a minute. See ting skill connect."
    )]
    Connect {
        /// Ting slugs or IDs to replace visible joins. Omit to resume
        #[arg(value_name = "TING")]
        tings: Vec<String>,
        #[command(flatten)]
        profile: Profile,
        /// Route notifications to a harness or stream JSON lines
        #[arg(long, default_value = "auto", value_parser = ["auto","stdout","claude","codex","opencode","spinor"])]
        deliver: String,
        /// With --deliver stdout, include each message body in its JSON line
        #[arg(long)]
        bodies: bool,
    },
    /// Add a ting to saved joins without restarting
    Join {
        /// Ting slug or ID (t-12345). Use ting feed subscribe for files and folders
        id: String,
        #[command(flatten)]
        profile: Profile,
    },
    /// Pause new arrivals from a ting. Copies already in the feed stay eligible
    Leave {
        /// Ting slug or ID (t-12345). Delivered copies survive
        id: String,
    },
    /// List tings (default) or actors
    #[command(args_conflicts_with_subcommands = true, after_help = "See ting skill tings for membership and visibility.",
        mut_arg("cursor", |arg|arg.global(true)),mut_arg("limit",|arg|arg.global(true)))]
    List {
        #[command(flatten)]
        visibility: Visibility,
        #[command(flatten)]
        page: Page,
        #[command(subcommand)]
        kind: Option<List>,
    },
    /// Create a ting
    Create(Details),
    /// Change ting details or connection instructions
    #[command(group = clap::ArgGroup::new("changes").required(true).multiple(true).args(["slug","title","description","welcome"]))]
    Update {
        /// Ting slug or ID (t-12345)
        id: String,
        /// Set the local slug. Previous slugs stay reserved and warn on use
        #[arg(long)]
        slug: Option<String>,
        /// New display title
        #[arg(long)]
        title: Option<String>,
        /// New description, empty to clear
        #[arg(long)]
        description: Option<String>,
        /// New instructions (up to 256 characters), empty to clear
        #[arg(long,value_parser=parse_welcome)]
        welcome: Option<String>,
    },
    /// Browse ting correspondence including direct messages (ting skill messages)
    Messages {
        /// Read one message instead, like ting read. Qualified (t-12345.msg-123456789abc) or with --in
        #[arg(conflicts_with_all = ["from", "to", "thread", "search", "since", "until", "before", "after", "bodies"])]
        reference: Option<String>,
        /// Ting slug or ID (or TING_IN, or the only joined ting)
        #[arg(long = "in")]
        ting: Option<String>,
        /// Sender IAM
        #[arg(long)]
        from: Option<String>,
        /// Explicit IAM recipient, resource ID, path or quoted glob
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
    /// Send a DM, post to a resource or reply in a thread
    #[command(
        override_usage = "ting send [--in TING] --to TARGET... --tldr TEXT [--body TEXT]\n       ting send [--in TING] --reply REFERENCE --tldr TEXT [--body TEXT]",
        after_help = "ting send --in t-12345 --to iam-7h2k9 --tldr 'Ready?'\nting send --to /reports --tldr 'Results' < report.md\nting send --reply 42 --tldr 'Done'\nValues may start with -. Pipe long or multi-line bodies on stdin.\nSee ting skill send for routing and retries."
    )]
    Send {
        /// Ting slug or ID. Defaults to target ting, TING_IN or sole join
        #[arg(long = "in")]
        ting: Option<String>,
        /// Actor, file, folder or stable resource ID. Repeat for multiple targets
        #[arg(long, value_name = "TARGET", required_unless_present = "reply")]
        to: Vec<String>,
        /// Feed ordinal or qualified message. Keeps the thread and its resources
        #[arg(
            long,
            visible_alias = "reply-to",
            conflicts_with = "to",
            value_name = "REFERENCE"
        )]
        reply: Option<String>,
        /// Pushed summary. Aim for 512 characters, maximum 1024
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        tldr: String,
        /// Optional detail for read. Defaults to redirected UTF-8 stdin
        #[arg(long, value_name = "TEXT", allow_hyphen_values = true)]
        body: Option<String>,
        /// Reuse only to retry an identical send
        #[arg(long, value_name = "KEY")]
        request_id: Option<String>,
    },
    /// Search your deliveries across tings, newest first
    #[command(
        args_conflicts_with_subcommands = true,
        mut_subcommands = |cmd| if Subscription::has_subcommand(cmd.get_name()) { scoped(cmd) } else { cmd },
        after_help = "See ting skill feed for paging, polling and subscription examples."
    )]
    Feed {
        #[command(subcommand)]
        action: Option<FeedAction>,
        #[command(flatten)]
        page: Page,
        /// Only this ting
        #[arg(long = "in")]
        ting: Option<String>,
        /// Filter by sender
        #[arg(long, value_name = "IAM")]
        from: Option<String>,
        /// Explicit recipient, including resource posts (me or IAM)
        #[arg(long)]
        to: Option<String>,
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
        #[arg(long, value_name = "ORDINAL", value_parser = clap::value_parser!(i64).range(0..))]
        after: Option<i64>,
    },
    /// Fetch an event with its body or inspect a ting
    Read {
        /// Qualified event such as t-12345.msg-123456789abc or a ting slug or ID. For ordinals use feed show
        reference: String,
    },
    /// Issue a token with limited Ting permissions
    #[command(
        after_help = "Use --identity for a fixed actor or '*' for open selection. Omitted permissions grant nothing.\nSee ting skill restricted for examples."
    )]
    Restricted(Box<restricted::Options>),
    /// Manage user tokens with TING_ADMIN_TOKEN
    #[command(
        subcommand,
        after_help = "See ting skill admin for rotation and revocation."
    )]
    Token(Token),
    /// Check for or install the latest release of ting
    #[command(
        after_help = "Updates only copies installed by the release installer. Needs no TING_TOKEN and never contacts a Ting server."
    )]
    SelfUpdate {
        /// Check whether a newer release is available without installing it
        #[arg(long)]
        check: bool,
    },
}

fn parse_welcome(s: &str) -> Result<String, &'static str> {
    ting_skills::welcome(s)?;
    Ok(s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn implicit_ting_for_sends() {
        for target in ["iam-12345", "/docs", "t-12345:/readme"] {
            assert!(
                Cli::try_parse_from(["ting", "send", "--to", target, "--tldr", "Ready"]).is_ok()
            );
        }
    }
    #[test]
    fn send_accepts_in_with_reply_and_hyphen_values() {
        for args in [
            "send --in t-12345 --reply 1 --tldr ok",
            "send --in t-12345 --reply-to 1 --tldr ok",
            "send --to /a --tldr -x",
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("ting").chain(args.split(' ')));
            assert!(parsed.is_ok(), "{args}");
        }
        let cli = Cli::try_parse_from([
            "ting", "send", "--to", "/a", "--tldr", "x", "--body", "- item",
        ])
        .unwrap();
        let Some(Cmd::Send { body, .. }) = cli.cmd else {
            panic!()
        };
        assert_eq!(body.as_deref(), Some("- item"));
    }
    #[test]
    fn service_subcommands_parse_args_and_stdin() {
        for args in [
            "commands",
            "commands --in t-12345",
            "commands spawn --in t-12345",
            "commands iam-k2p9x/spawn --in t-12345",
            "commands t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb",
            "run t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb {}",
            "run t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb -",
            "run t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb {} --request-id Qm3vT8kLp2XcR7nW4yZa9B",
            "run t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb {} --request-id -m3vT8kLp2XcR7nW4yZa9B",
            "lookup t-12345 iam-k2p9x Qm3vT8kLp2XcR7nW4yZa9B",
            "lookup t-12345 iam-k2p9x -m3vT8kLp2XcR7nW4yZa9B",
            "lookup t-12345 iam-k2p9x -m3vT8kLp2XcR7nW4yZa9B --json",
        ] {
            let parsed = Cli::try_parse_from(std::iter::once("ting").chain(args.split(' ')));
            assert!(parsed.is_ok(), "{args}");
        }
        let cli = Cli::try_parse_from([
            "ting",
            "lookup",
            "t-12345",
            "iam-k2p9x",
            "-m3vT8kLp2XcR7nW4yZa9B",
        ])
        .unwrap();
        let Some(Cmd::Lookup { key, .. }) = cli.cmd else {
            panic!()
        };
        assert_eq!(key, "-m3vT8kLp2XcR7nW4yZa9B");

        let cli = Cli::try_parse_from([
            "ting",
            "run",
            "t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb",
            "{}",
            "--request-id",
            "-m3vT8kLp2XcR7nW4yZa9B",
        ])
        .unwrap();
        let Some(Cmd::Run { request_id, .. }) = cli.cmd else {
            panic!()
        };
        assert_eq!(request_id.as_deref(), Some("-m3vT8kLp2XcR7nW4yZa9B"));
    }
    #[test]
    fn host_selector_may_precede_structure_and_history_subcommands() {
        for args in [
            "structure --in t-12345 type feedback",
            "history --in t-12345 changed /a --since 1",
            "history --in t-12345 current",
            "structure type feedback --in t-12345",
            "history changed /a --since 1 --in t-12345",
            "history --in t-12345 /a",
        ] {
            let argv = ting_skills::structure::arguments(
                std::iter::once("ting")
                    .chain(args.split(' '))
                    .map(std::ffi::OsString::from),
            );
            let matches = <Cli as clap::CommandFactory>::command()
                .try_get_matches_from(argv)
                .unwrap_or_else(|e| panic!("{args}: {e}"));
            let mut leaf = &matches;
            while let Some((_, child)) = leaf.subcommand() {
                leaf = child;
            }
            assert_eq!(
                leaf.get_one::<String>("host_ting").map(String::as_str),
                Some("t-12345"),
                "{args}"
            );
        }
    }
    #[test]
    fn reject_invalid_combinations_before_connecting() {
        for args in [
            "history",
            "history --revision 42",
            "history --in t-12345",
            "history changed /a",
            "history show /a",
            "history diff /a --until 5",
            "history /a current",
            "workflow --in t-12345 list --in t-67890",
            "history --in t-12345 current --in t-67890",
            "feed ack batch_1",
            "feed mark read 1",
            "feed --unread",
            "feed poll --in t-12345 extra",
            "feed poll --wait 31",
            "feed poll --after -1",
            "feed poll --limit 501",
            "send --reply 1 --to iam-12345 --tldr bad",
            "send t-12345 --to iam-12345 --tldr bad",
            "send --channel ch-12345 --tldr old",
            "list channels",
            "create channel --title old",
            "restricted --manage-channels",
            "feed --channel ch-12345",
            "feed show 0",
            "feed show 1 --limit 2",
            "feed --before 1 poll",
            "feed unsubscribe",
            "feed show 1 --in t-12345",
            "list --archived actors",
            "list --all --archived",
            "create ting --title old",
            "list tings",
            "feed subscriptions --limit 0",
            "update t-12345",
            "feed --limit 501",
            "list actors --limit 0",
            "list actors --all --inactive",
            "status --limit 10",
            "restricted --manifest {} --manage-tings",
        ] {
            assert!(
                Cli::try_parse_from(std::iter::once("ting").chain(args.split_whitespace()))
                    .is_err(),
                "{args}"
            );
        }
    }
}
