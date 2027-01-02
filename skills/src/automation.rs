use clap::Subcommand;
use serde::{Deserialize, Serialize};

#[derive(Clone, Subcommand, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Automation {
    /// Inspect the engine, reason, progress and paused ranges
    Status,
    /// Discover scripts and their current state
    List,
    /// Inspect an automation name or a run ID
    Show {
        /// Automation name or run ID
        name: String,
        /// Restrict processing to one group key
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        /// Page through older operation records using next_before
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<i64>,
    },
    /// List subscriptions, optionally matched against a path or ID
    Subscriptions {
        /// Absolute path or resource ID
        #[arg(long)]
        matching: Option<String>,
    },
    /// Explain current coverage and recent evaluations, even for missing paths
    Explain {
        /// Path or stable resource ID
        target: String,
    },
    /// Inspect recent executions
    Runs {
        /// Automation name without .py
        name: Option<String>,
        /// Maximum age such as 30m or 1h
        #[arg(long)]
        since: Option<String>,
    },
    /// Trace an event or a run through its effects
    Trace {
        /// Event ID or run ID
        id: String,
    },
    /// Read diagnostic records in sequence order
    Logs {
        /// Automation name without .py
        name: Option<String>,
        /// Handler function name
        #[arg(long)]
        handler: Option<String>,
        /// Run ID
        #[arg(long)]
        run: Option<String>,
        /// Maximum age such as 30m or 1h
        #[arg(long)]
        since: Option<String>,
        /// Maximum number of records per page
        #[arg(long, default_value_t = 50)]
        #[serde(default = "tail")]
        tail: u16,
        /// Resume after this log position
        #[arg(long)]
        after: Option<i64>,
        /// Keep reading new records
        #[arg(long)]
        #[serde(skip)]
        follow: bool,
    },
    /// Pause dispatch and prevent pending runs from committing
    Stop {
        /// Reason for the change
        #[arg(long)]
        because: Option<String>,
    },
    /// Resume on new events only
    Start {
        /// Reason for the change
        #[arg(long)]
        because: Option<String>,
    },
    /// Authorize this revision to read, write and send in this ting
    Enable {
        /// Automation name without .py
        name: String,
        /// Reason for the change
        #[arg(long)]
        because: Option<String>,
        /// Limit permissions, for example --allow resource.read
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "resource.write,message.send"
        )]
        #[serde(default)]
        allow: Vec<String>,
        /// Require this specific revision, as shown by automation list
        #[arg(long)]
        revision: Option<i64>,
        /// Require a matching review_id from automation show
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        review: Option<String>,
    },
    /// End an automation's authorization
    Disable {
        /// Automation name without .py
        name: String,
        /// Reason for the change
        #[arg(long)]
        because: Option<String>,
    },
    /// Preview a range of skipped events. Add --apply to submit them
    Replay {
        /// First ledger sequence, inclusive
        #[arg(long)]
        from: i64,
        /// Last ledger sequence, inclusive
        #[arg(long)]
        to: i64,
        /// Submit eligible work
        #[arg(long)]
        #[serde(default)]
        apply: bool,
    },
    /// Test a past event or simulate a scheduled run. Dry run unless --apply is given
    Test {
        /// Automation name without .py
        name: String,
        /// Event ledger sequence or ID (evt-… or msg-…)
        #[arg(long, required_unless_present = "at", conflicts_with = "at")]
        event: Option<String>,
        /// Simulate the clock at an RFC3339 instant, without committing
        #[arg(long, required_unless_present = "event", conflicts_with = "apply")]
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        /// Handler function name, when the automation has several
        #[arg(long)]
        handler: Option<String>,
        /// Group key for an event matching several groups
        #[arg(long, conflicts_with = "at")]
        #[serde(skip_serializing_if = "Option::is_none")]
        group: Option<String>,
        /// Commit the effects as a run with trigger "test"
        #[arg(long)]
        #[serde(default)]
        apply: bool,
    },
    /// Drain the outstanding batch backlog for one group, including a partial tail
    Flush {
        /// Automation name without .py
        name: String,
        /// Group key shown by automation show
        #[arg(long)]
        group: String,
    },
    /// Preview current matching resources. Add --apply to evaluate them
    Reconcile {
        /// Restrict processing to one group key
        #[arg(long)]
        #[serde(skip_serializing_if = "Option::is_none")]
        group: Option<String>,

        /// Automation name without .py
        name: Option<String>,
        /// Submit eligible work
        #[arg(long)]
        #[serde(default)]
        apply: bool,
    },
}
fn tail() -> u16 {
    50
}
