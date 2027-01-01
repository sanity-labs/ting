//! Bashkit's static help includes disabled commands and misses host builtins.
//! Use the configured registry for discovery, including interpreter specials.
use super::*;
use std::sync::OnceLock;

#[derive(Default, Clone)]
pub(super) struct Help(Arc<OnceLock<Vec<String>>>);

#[derive(clap::Parser)]
#[command(
    name = "help",
    about = "List shell tools or describe one. See ting skill shell for examples."
)]
struct Options {
    #[arg(short = 's')]
    short: bool,
    #[arg(long)]
    list: bool,
    #[arg(long, conflicts_with = "command")]
    search: Option<String>,
    #[arg(long)]
    json: bool,
    command: Option<String>,
}

impl Help {
    pub(super) fn install(self, bash: Bash) -> Bash {
        let mut names = bash.builtin_names();
        names.retain(|n| !blocked(n) && !matches!(n.as_str(), "python" | "python3"));
        self.0.set(names).unwrap();
        bash
    }
}

#[async_trait::async_trait]
impl Builtin for Help {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        let opts = match Options::try_parse_from(
            std::iter::once("help").chain(ctx.args.iter().map(String::as_str)),
        ) {
            Ok(o) => o,
            Err(e) if !e.use_stderr() => return Ok(ExecResult::ok(e.to_string())),
            Err(e) => return Ok(ExecResult::err(e.to_string(), 2)),
        };
        let term = opts.search.as_deref().unwrap_or_default().to_lowercase();
        let mut text = String::new();
        let mut items = vec![];
        for name in self.0.get().expect("registered shell") {
            let (usage, description) = describe(name);
            if opts.command.as_ref().is_some_and(|cmd| cmd != name)
                || !(name.contains(&term) || description.to_lowercase().contains(&term))
            {
                continue;
            }
            if opts.json {
                items.push(json!({"name":name,"description":description,"usage":usage}));
            } else if opts.command.is_some() {
                text.push_str(&format!("{name}: {description}\n"));
                if !opts.short {
                    text.push_str(&format!("Usage: {usage}\n"));
                }
            } else if opts.short {
                text.push_str(&format!("{name}\n"));
            } else {
                text.push_str(&format!("  {name:12} {description}\n"));
            }
        }
        if let Some(cmd) = opts.command {
            if let Some(item) = items.first() {
                return Ok(ExecResult::ok(format!("{item}\n")));
            }
            if text.is_empty() {
                return Ok(ExecResult::err(
                    format!("help: {cmd} unavailable. Try help --list.\n"),
                    1,
                ));
            }
        }
        if opts.json {
            text = format!("{}\n", json!(items));
        }
        Ok(ExecResult::ok(text))
    }
}

fn describe(name: &str) -> (&str, &str) {
    match name {
        "awk" => (
            "awk [-v NAME=VALUE] PROGRAM [FILE...]",
            "Process records and fields",
        ),
        "sed" => ("sed [-n] SCRIPT [FILE...]", "Select and edit lines"),
        "grep" => ("grep [OPTIONS] PATTERN [FILE...]", "Find matching lines"),
        "rg" => ("rg [OPTIONS] PATTERN [PATH...]", "Search text recursively"),
        "jq" => ("jq FILTER [FILE...]", "Query JSON"),
        "ting" => ("ting --help", "Work with this ting. See ting skill shell"),
        "decide" => (
            "decide --help",
            "Score evidence with a model in a read-only call",
        ),
        "monty" => ("monty --help", "Run a sandboxed Python subset"),
        "help" => (
            "help [-s] [--list] [--search TERM] [--json] [NAME]",
            "Discover shell commands",
        ),
        "which" => ("which NAME...", "Locate commands"),
        "xargs" => (
            "xargs [OPTIONS] COMMAND [ARG...]",
            "Build commands from input",
        ),
        "find" => ("find [PATH] [EXPRESSION]", "Find files"),
        "ls" => ("ls [OPTIONS] [PATH...]", "List files"),
        "tree" => ("tree [PATH]", "Show a directory tree"),
        "stat" => ("stat PATH...", "Show file metadata"),
        "cat" => ("cat [FILE...]", "Print files"),
        "head" => ("head [-n N] [FILE...]", "Print first lines"),
        "tail" => ("tail [-n N] [FILE...]", "Print last lines"),
        "wc" => ("wc [-lwc] [FILE...]", "Count lines, words or bytes"),
        "cut" => ("cut -d SEP -f FIELDS [FILE...]", "Select fields"),
        "sort" => ("sort [OPTIONS] [FILE...]", "Sort lines"),
        "uniq" => ("uniq [FILE]", "Filter adjacent duplicate lines"),
        "tr" => ("tr SET1 SET2", "Translate characters"),
        "diff" => ("diff FILE FILE", "Show differences"),
        "cmp" => ("cmp FILE FILE", "Compare files"),
        "comm" => ("comm FILE FILE", "Compare sorted lines"),
        "join" => ("join FILE FILE", "Join sorted files on a field"),
        "paste" => ("paste FILE...", "Merge corresponding lines"),
        "column" => ("column -t [FILE]", "Align columns"),
        "fold" => ("fold -w N [FILE]", "Wrap lines"),
        "nl" => ("nl [FILE]", "Number lines"),
        "od" => ("od [FILE]", "Display bytes"),
        "base64" => ("base64 [-d] [FILE]", "Encode or decode base64"),
        "date" => ("date [+FORMAT]", "Format the shell clock"),
        "seq" => ("seq [FIRST] LAST", "Generate numbers"),
        "expr" => ("expr EXPRESSION", "Evaluate an expression"),
        "rev" => ("rev [FILE]", "Reverse characters on each line"),
        "tac" => ("tac [FILE]", "Reverse line order"),
        "tee" => ("tee [-a] FILE...", "Copy input to files and stdout"),
        "mkdir" => ("mkdir [-p] PATH...", "Create directories"),
        "rmdir" => ("rmdir PATH...", "Remove empty directories"),
        "rm" => ("rm [OPTIONS] PATH...", "Remove files"),
        "cp" => ("cp [OPTIONS] SOURCE DEST", "Copy files"),
        "mv" => ("mv SOURCE DEST", "Move files"),
        "touch" => ("touch PATH...", "Create files or update timestamps"),
        "pwd" => ("pwd", "Print current directory"),
        "cd" => ("cd PATH", "Change directory"),
        "basename" => ("basename PATH", "Print final path component"),
        "dirname" => ("dirname PATH", "Print parent directory"),
        "command" => ("command -v NAME", "Check command availability"),
        "printf" => ("printf FORMAT [ARG...]", "Print formatted text"),
        "echo" => ("echo [ARG...]", "Print text"),
        "read" => ("read [-r] NAME...", "Read a line into variables"),
        "test" | "[" => ("test EXPRESSION", "Evaluate a condition"),
        "set" => ("set [OPTIONS]", "Configure shell options"),
        _ => (name, "Shell builtin"),
    }
}
