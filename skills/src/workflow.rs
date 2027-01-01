//! One grammar for the host CLI, the ting builtin and the resource API.
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

pub const TASK: &str = "task";
pub const TYPES: [&str; 1] = [TASK];

#[derive(Args, Serialize, Deserialize, Clone, Default)]
#[serde(default)]
pub struct StartOptions {
    /// Workflow type
    #[arg(long = "type", default_value = TASK, value_parser = TYPES)]
    #[serde(rename = "type")]
    pub kind: Option<String>,
    /// Short instructions for this work
    #[arg(long)]
    pub description: Option<String>,
    /// Reserve for me, an IAM or an actor slug without changing state
    #[arg(long)]
    pub assign: Option<String>,
    /// Initial state (default pending)
    #[arg(long, value_parser = ["pending","in-progress","in_progress","completed","cancelled"])]
    pub state: Option<String>,
    /// Assign to me and enter in-progress
    #[arg(long, conflicts_with_all = ["assign", "state"])]
    pub claim: bool,
}

#[derive(Subcommand, Serialize, Deserialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Workflow {
    /// Create a new text file (up to 64 KiB) from stdin and start work atomically
    Create {
        /// Unused absolute file path in an existing directory
        target: String,
        #[arg(skip)]
        #[serde(default)]
        content: String,
        #[command(flatten)]
        #[serde(flatten)]
        options: StartOptions,
    },
    /// Start work on an existing file or directory with no active workflow
    Start {
        /// Absolute path or resource ID
        target: String,
        #[command(flatten)]
        #[serde(flatten)]
        options: StartOptions,
    },
    /// Change active work atomically. All expected values must match
    #[command(
        after_help = "Example: ting workflow update wf-abc123xy --assign me:me --state in-progress:completed"
    )]
    Update {
        /// Workflow ID
        id: String,
        /// me, none, an IAM or an actor slug. Guard with expected:new, e.g. none:me
        #[arg(long)]
        assign: Option<String>,
        /// pending, in-progress, completed or cancelled. Accepts expected:new
        #[arg(long)]
        state: Option<String>,
        /// Replace instructions. Pass an empty string to clear
        #[arg(long)]
        description: Option<String>,
    },
    /// Take pending work reserved for you or currently unassigned
    Claim {
        /// Workflow ID
        id: String,
    },
    /// Inspect a workflow, including finished work
    Show {
        /// Workflow ID
        id: String,
    },
    /// List active work, optionally filtered by path and assignment
    List {
        /// Absolute path or quoted glob such as '/tasks/**'
        glob: Option<String>,
        /// Include completed and cancelled work
        #[arg(long, conflicts_with = "state")]
        #[serde(default)]
        all: bool,
        /// Select a single state, including a terminal one
        #[arg(long, value_parser = ["pending","in-progress","in_progress","completed","cancelled"])]
        state: Option<String>,
        /// Only show work assigned to me, an IAM or an actor slug
        #[arg(long, conflicts_with = "unassigned")]
        assigned_to: Option<String>,
        /// Only show work without an assignee
        #[arg(long)]
        #[serde(default)]
        unassigned: bool,
    },
}
impl Workflow {
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Create { target, .. } | Self::Start { target, .. } => Some(target),
            Self::Claim { id } | Self::Show { id } | Self::Update { id, .. } => Some(id),
            Self::List { glob, .. } => glob.as_deref(),
        }
    }
}
