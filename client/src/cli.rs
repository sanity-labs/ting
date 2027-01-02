//! Command grammar and short help. Longer workflows live in skills/topics.
use crate::restricted;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
pub use ting_skills::command::{Feed, FeedAction, List, Page, Shared};
use ting_skills::resources::{Action, Subscription};

#[derive(Parser)]
#[command(
    version,
    mut_subcommands = scope_help,
    about = "Coordinate work and exchange messages with other actors.",
    after_help = "Run `ting` in an interactive terminal to open the TUI (or `ting tui [TING]`).\nSet TING_TOKEN and optionally TING_URL (default http://127.0.0.1:7744).\nUse ting skill --find WORDS for a task, ting skill start to join or ting <COMMAND> --help for syntax."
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

#[derive(Args)]
pub struct GuideQuestion {
    /// Rank all embedded guides with the ting's Decision model (sends the question and guides)
    #[arg(short='q', long, conflicts_with_all=["find", "list"], value_parser=ting_skills::find::query)]
    pub question: Option<String>,
    /// Select a ting for model ranking
    #[arg(long = "in", requires = "question")]
    pub ting: Option<String>,
}

#[derive(Args)]
pub struct Scope {
    /// Select a ting by slug or ID
    #[arg(long = "in")]
    pub ting: Option<String>,
}

#[derive(Subcommand)]
pub enum HostFeed {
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
    if cmd.get_name() == "send" {
        return cmd.mut_arg("reply", |arg| {
            arg.help("Feed ordinal or qualified message. Keeps the thread and its resources")
        });
    }
    cmd.defer(|cmd| {
        let hidden: &[&str] = match cmd.get_name() {
            "token" => &["identity", "harness"],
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

#[derive(Args)]
pub struct HostSend {
    /// Ting slug or ID. Defaults to target ting, TING_IN or sole join
    #[arg(long = "in")]
    pub ting: Option<String>,
    /// Reuse only to retry an identical send
    #[arg(long, value_name = "KEY")]
    pub request_id: Option<String>,
}

#[derive(Subcommand)]
pub enum Publication {
    /// Give your actor a unique slug throughout this deployment
    Publish {
        /// Unique actor slug, such as github
        slug: String,
    },
    /// Release your slug without changing your commands
    Unpublish {
        /// Your published slug
        slug: String,
    },
}

#[derive(Subcommand)]
pub enum Cmd {
    /// List published actors or manage your service alias
    #[command(args_conflicts_with_subcommands = true)]
    Services {
        #[command(subcommand)]
        action: Option<Publication>,
        /// Only actors joined to this ting
        #[arg(long = "in")]
        ting: Option<String>,
        #[command(flatten)]
        page: Page,
    },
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
    Shared(Shared<HostSend, Scope, crate::models::HostOptions, GuideQuestion>),

    /// Serve MCP guides and supported session channels over stdio
    Mcp {
        /// Also expose the authenticated ting_query read tool
        #[arg(long)]
        queries: bool,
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
        /// Stream only command messages as JSON lines. Advances the entire feed
        #[arg(long)]
        commands: bool,
        /// With --deliver stdout, include each message body in its JSON line
        #[arg(long)]
        bodies: bool,
    },
    /// Add a ting to saved joins without restarting
    Join {
        /// Ting slug or ID (t-12345). Use ting feed subscribe for files and folders
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        /// Join all visible live tings, including future tings
        #[arg(long)]
        all: bool,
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
        kind: Option<List<Scope>>,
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
    /// Create a single-use invitation so another installation can link a ting
    #[command(
        after_help = "Prints the secret once. Send it and your URL privately.\n  invite=$(ting invite engineering)\nThe other side runs ting link URL --invite - --as NAME. See ting skill tings."
    )]
    Invite {
        /// Ting slug or ID (t-12345) on this installation
        ting: String,
    },
    /// Add a ting from another installation to this catalog
    #[command(
        after_help = "Example\n  printf %s \"$invite\" | ting link https://ting.example.org --invite - --as acme\n  ting join acme\nFor SSH: ting link ssh://production --invite -\nThe home daemon needs passwordless SSH access. See tingd skill federation.\nNeeds no identity. Use --invite - so the secret stays out of argv."
    )]
    Link {
        /// Origin URL, e.g. https://ting.example.org or ssh://[user@]host[:port]
        url: String,
        /// Invitation from ting invite, or - to read it from stdin
        #[arg(long, value_name = "SECRET")]
        invite: String,
        /// Local slug (default: the slug the origin offers)
        #[arg(long = "as", value_name = "SLUG")]
        slug: Option<String>,
    },
    /// List links granted on a ting you own
    Links {
        /// Ting slug or ID (t-12345)
        #[arg(long = "in")]
        ting: String,
    },
    /// Withdraw a link granted on a ting you own
    RevokeLink {
        /// Link ID from ting links --in TING
        link_id: String,
    },
    /// Remove a linked ting from this catalog without archiving its origin
    Unlink {
        /// Linked ting slug or ID (t-12345)
        ting: String,
    },
    /// Search your deliveries across tings, newest first
    #[command(
        args_conflicts_with_subcommands = true,
        mut_subcommands = |cmd| if Subscription::has_subcommand(cmd.get_name()) { scoped(cmd) } else { cmd },
        after_help = "See ting skill feed for paging, polling and subscription examples."
    )]
    Feed(Feed<Scope, HostFeed>),
    /// Issue a restricted token or run a child with it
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

    // Every new command is shared unless its environment is explicit here.
    #[test]
    fn command_availability() {
        use std::collections::BTreeSet;
        use ting_skills::command::Inside;

        fn names(cmd: &clap::Command) -> BTreeSet<&str> {
            cmd.get_subcommands().map(|c| c.get_name()).collect()
        }

        let host = Cli::command();
        let shell = Inside::command();
        shell.clone().debug_assert();
        let host_only = [
            "answer",
            "automation",
            "connect",
            "cp",
            "create",
            "exec",
            "iam",
            "invite",
            "join",
            "leave",
            "link",
            "links",
            "mcp",
            "profile",
            "restricted",
            "revoke-link",
            "self-update",
            "services",
            "token",
            "tui",
            "unlink",
            "update",
        ];
        let mut shared = names(&host);
        for name in host_only {
            assert!(shared.remove(name), "stale host-only command: {name}");
        }
        assert_eq!(shared, names(&shell));

        assert_eq!(
            names(host.find_subcommand("list").unwrap()),
            names(shell.find_subcommand("list").unwrap())
        );
        let mut feed = names(host.find_subcommand("feed").unwrap());
        assert!(feed.remove("poll"));
        assert_eq!(
            names(host.find_subcommand("models").unwrap()),
            names(shell.find_subcommand("models").unwrap())
        );
        assert_eq!(feed, names(shell.find_subcommand("feed").unwrap()));
    }

    #[test]
    fn exec_owns_the_ting_identity_and_retry_key() {
        use ting_skills::command::Inside;

        for flag in [
            "--in",
            "--identity",
            "--session",
            "--harness",
            "--request-id",
        ] {
            let argv = ["ting", "send", "--to", "/", "--tldr", "x", flag, "codex"];
            assert!(Cli::try_parse_from(argv).is_ok(), "{flag}");
            assert!(Inside::try_parse_from(argv).is_err(), "{flag}");
        }
    }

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
        let Some(Cmd::Shared(Shared::Send { body, .. })) = cli.cmd else {
            panic!()
        };
        assert_eq!(body.as_deref(), Some("- item"));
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
