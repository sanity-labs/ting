use super::*;
use bashkit::{
    Bash, Builtin, BuiltinContext, ExecResult, ExecutionBudgetExceeded, ExecutionLimits,
    LimitExceeded, Python, PythonLimits, ShellFeatures,
};
use ting_skills::resources::render;
use vfs::Fs;

#[derive(Parser)]
#[command(name = "ting", about = "Work with resources in this ting")]
struct Inside {
    /// Emit JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    #[command(flatten)]
    Resource(Action),
    /// Manage subscriptions in this ting
    #[command(subcommand)]
    Feed(Subscription),
    /// Post to actors and resources in this transaction
    Send {
        /// Path, resource ID or IAM. Repeat for multiple recipients
        #[arg(long, required_unless_present = "reply", conflicts_with = "reply")]
        to: Vec<String>,
        /// Qualified reference of a message in this ting
        #[arg(long)]
        reply: Option<String>,
        /// Short summary
        #[arg(long)]
        tldr: String,
        /// Optional body, defaults to pipeline input
        #[arg(long)]
        body: Option<String>,
    },
    /// Read a built-in guide
    Skill {
        #[command(subcommand)]
        topic: Option<ting_skills::Topic>,
    },
}
#[async_trait::async_trait]
impl Builtin for Fs {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        let args = match Inside::try_parse_from(ting_skills::structure::arguments(
            std::iter::once("ting".into()).chain(ctx.args.iter().map(Into::into)),
        )) {
            Ok(a) => a,
            Err(e) => {
                return Ok(if e.use_stderr() {
                    ExecResult::err(e.to_string(), 2)
                } else {
                    ExecResult::ok(e.to_string())
                });
            }
        };
        let mut t = self
            .0
            .lock()
            .map_err(|_| std::io::Error::other("Execution aborted"))?;
        let result = match args.command {
            Command::Skill { topic } => {
                if !args.json
                    && let Some(topic) = topic
                {
                    return Ok(ExecResult::ok(topic.markdown()));
                }
                Ok(topic.map_or_else(ting_skills::index, ting_skills::Topic::document))
            }
            Command::Feed(op) => t.change(op),
            Command::Resource(mut op) => {
                if let Action::Workflow {
                    query: ting_skills::workflow::Workflow::Create { content, .. },
                } = &mut op
                {
                    *content = ctx.stdin.map(|s| s.to_string()).unwrap_or_default();
                }
                t.action(op)
            }
            Command::Send {
                to,
                reply,
                tldr,
                body,
            } => {
                let body =
                    body.or_else(|| ctx.stdin.map(|s| s.to_string()).filter(|s| !s.is_empty()));
                t.post(to, tldr, body, reply)
            }
        };
        Ok(match result {
            Ok(v) if args.json && v["structure"] == "schema" => {
                ExecResult::ok(format!("{}\n", v["document"]))
            }
            Ok(v) if args.json => ExecResult::ok(format!("{v}\n")),
            Ok(mut v) => {
                if let Err(e) = messages::with_names(&t.app, &mut v) {
                    return Ok(ExecResult::err(e.2, 1));
                }
                ting_skills::intelligible(&mut v);
                let mut result = ExecResult::ok(render(&v));
                result.stderr = ting_skills::structure::diagnostics(&v).into();
                result
            }
            Err(e) if e.1 == "structure" => {
                let mut v: Value = serde_json::from_str(&e.2).unwrap_or_default();
                v.as_object_mut().unwrap().remove("committed");
                ExecResult::err(
                    if args.json {
                        format!("{v}\n")
                    } else {
                        ting_skills::structure::diagnostics(&v)
                    },
                    1,
                )
            }
            Err(e) => ExecResult::err(format!("ting: {}\n", e.2), 1),
        })
    }
}

const MONTY_HELP: &str = "Usage: monty [-c CODE | FILE | -]
Run a Python subset in this ting. Omit FILE or use - to read code from stdin.
Use print() for output and pathlib for files. See ting skill monty for examples.
";

struct Monty(Python);

#[async_trait::async_trait]
impl Builtin for Monty {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        // Bashkit silently ignores extra arguments. Monty has no script argv.
        match ctx.args {
            [flag] if matches!(flag.as_str(), "-h" | "--help") => {
                return Ok(ExecResult::ok(MONTY_HELP));
            }
            [] if ctx.stdin.is_some() => {}
            [arg] if arg == "-" || arg == "--version" || arg == "-V" || !arg.starts_with('-') => {}
            [flag, _] if flag == "-c" => {}
            _ => return Ok(ExecResult::err(MONTY_HELP, 2)),
        }
        let mut result = self.0.execute(ctx).await?;
        if let Some(message) = result.stderr.strip_prefix("python3: ") {
            result.stderr = format!("monty: {message}").into();
        }
        Ok(result)
    }
}

struct PythonHint;

#[async_trait::async_trait]
impl Builtin for PythonHint {
    async fn execute(&self, _: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        Ok(ExecResult::err(
            "Python is unavailable here. Use monty for a sandboxed Python subset. Try monty --help.\n",
            127,
        ))
    }
}

fn allowed(name: &str) -> bool {
    matches!(
        name,
        "ls" | "tree"
            | "find"
            | "stat"
            | "cat"
            | "head"
            | "tail"
            | "wc"
            | "rg"
            | "grep"
            | "sed"
            | "jq"
            | "sort"
            | "uniq"
            | "cut"
            | "printf"
            | "echo"
            | "read"
            | "test"
            | "["
            | "true"
            | "false"
            | ":"
            | "cd"
            | "pwd"
            | "mkdir"
            | "cp"
            | "mv"
            | "rm"
            | "rmdir"
            | "touch"
            | "basename"
            | "dirname"
            | "tr"
            | "diff"
            | "tee"
            | "set"
            | "exit"
            | "export"
            | "unset"
            | "shift"
            | "break"
            | "continue"
            | "return"
            | "local"
            | "type"
            | "help"
            | "command"
            | "ting"
            | "monty"
            | "python"
            | "python3"
    )
}
pub(super) fn interpreter(fs: &Fs) -> Bash {
    let timeout = Duration::from_secs(5);
    let memory = 32 * 1024 * 1024;
    let python = PythonLimits::default()
        .max_duration(timeout)
        .max_memory(memory)
        .vfs_imports(false);
    let limits = ExecutionLimits::new()
        .timeout(timeout)
        .max_commands(2000)
        .max_total_loop_iterations(10000)
        .max_aggregate_input_bytes(READ_BUDGET as u64)
        .max_live_intermediate_bytes(memory as u64)
        .max_stdout_bytes(1024 * 1024)
        .max_stderr_bytes(128 * 1024);
    Bash::builder()
        .fs(Arc::new(fs.clone()))
        .cwd("/")
        .rootfs(false)
        .follow_symlinks(false)
        .limits(limits)
        .shell_features(ShellFeatures::none().file_redirects(true))
        .builtin_filter(allowed)
        // Opt in at build time without registering Bashkit's python aliases.
        .env("BASHKIT_ALLOW_INPROCESS_PYTHON", "1")
        .builtin("monty", Box::new(Monty(Python::with_limits(python))))
        .builtin("python", Box::new(PythonHint))
        .builtin("python3", Box::new(PythonHint))
        .builtin("ting", Box::new(fs.clone()))
        .build()
}

pub(super) fn run(tree: Tree, req: &Call) -> Result {
    let script = req.body["script"]
        .as_str()
        .ok_or_else(|| invalid("Expected script"))?;
    check_text(script, 128 * 1024, "Script")?;
    let fs = Fs(Arc::new(Mutex::new(tree)));
    let mut bash = interpreter(&fs);
    // Live output would turn a single redirect into repeated append_file
    // calls, each staging the entire growing file.
    let r = tokio::runtime::Handle::current()
        .block_on(bash.exec(script))
        .map_err(|e| match e {
            bashkit::Error::ResourceLimit(LimitExceeded::ExecutionBudget(
                ExecutionBudgetExceeded::InputBytes { .. },
            )) => invalid("Shell input exceeds 32 MiB. Narrow the inputs or use ting cp. No changes committed."),
            bashkit::Error::ResourceLimit(LimitExceeded::ExecutionBudget(
                ExecutionBudgetExceeded::LiveBytes { .. },
            )) => invalid("Shell working memory exceeds 32 MiB. Narrow the inputs or use ting cp. No changes committed."),
            _ => invalid(e.to_string()),
        })?;
    if r.stdout_truncated || r.stderr_truncated {
        return Err(invalid(
            "Output limit exceeded (1 MiB stdout, 128 KiB stderr). Narrow the command or use ting cp. No changes committed.",
        ));
    }
    let mut stderr = r.stderr.to_string();
    if let Some(reason) = &fs.0.lock().map_err(|_| unavailable())?.failed
        && !stderr.contains(reason)
    {
        stderr = format!("{reason} No changes committed.\n");
    }
    let mut tree = fs.0.lock().map_err(|_| unavailable())?;
    for warning in tree.warnings.borrow().iter() {
        stderr.push_str(&format!("Warning: {warning}\n"));
    }
    let mut out = json!({"stdout":r.stdout.to_string(),"stderr":stderr,"exit_code":r.exit_code});
    if r.exit_code != 0 {
        if !tree.actions.is_empty() || tree.staged.keys().any(|p| !virtual_path(p)) {
            out["committed"] = json!(false);
        }
        return Ok(out);
    }
    tree.finish(req, out.clone()).map_err(|mut e| {
        if e.1 == "structure" {
            let mut report: Value = serde_json::from_str(&e.2).unwrap_or_default();
            report["stdout"] = out["stdout"].clone();
            report["stderr"] = out["stderr"].clone();
            e.2 = report.to_string();
        }
        e
    })
}
