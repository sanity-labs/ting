use super::*;
use bashkit::hooks::HookAction;
use bashkit::{
    Bash, Builtin, BuiltinContext, ExecResult, ExecutionBudgetExceeded, ExecutionLimits,
    LimitExceeded, ShellFeatures,
};
mod command;
mod help;
mod host;
pub(super) use host::{AsyncShell, Caller, Clock};
use ting_skills::command::{Builtin as Command, Inside, Shared};
use ting_skills::resources::Format;
use vfs::Fs;

pub(super) const MAX_STDOUT: usize = 1024 * 1024;
pub(super) const COMMAND_DIR: &str = "/.config/scripts/bin";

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
        let json = args.json;
        Ok(match t.command(args, ctx.stdin.map(|s| &**s)) {
            Ok((stdout, stderr)) => {
                let mut result = ExecResult::ok(stdout);
                result.stderr = stderr.into();
                result
            }
            Err(e) if e.1 == "structure" => {
                let mut v: Value = serde_json::from_str(&e.2).unwrap_or_default();
                v.as_object_mut().unwrap().remove("committed");
                ExecResult::err(
                    if json {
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

fn blocked(name: &str) -> bool {
    matches!(name, "bash" | "sh" | "exec" | "source" | ".")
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
            | "awk"
            | "seq"
            | "expr"
            | "date"
            | "fold"
            | "rev"
            | "nl"
            | "od"
            | "base64"
            | "tac"
            | "paste"
            | "join"
            | "column"
            | "comm"
            | "cmp"
            | "which"
            | "xargs"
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
            | "decide"
            | "monty"
            | "python"
            | "python3"
    )
}
#[cfg(test)]
pub(super) fn interpreter(fs: &Fs) -> Bash {
    build(fs, monty::manual(fs.clone()))
}
pub(super) fn build(fs: &Fs, command: Box<dyn Builtin>) -> Bash {
    with_timeout(fs, command, host::ACTIVE)
}
fn with_timeout(fs: &Fs, command: Box<dyn Builtin>, timeout: Duration) -> Bash {
    let memory = 32 * 1024 * 1024;
    let limits = ExecutionLimits::new()
        .timeout(timeout)
        .max_commands(2000)
        .max_total_loop_iterations(10000)
        .max_aggregate_input_bytes(READ_BUDGET as u64)
        .max_live_intermediate_bytes(memory as u64)
        .max_stdout_bytes(MAX_STDOUT)
        .max_stderr_bytes(128 * 1024);
    let help = help::Help::default();
    let bash = Bash::builder()
        .fs(Arc::new(fs.clone()))
        .cwd("/")
        .rootfs(false)
        .follow_symlinks(false)
        .limits(limits)
        .env("PATH", COMMAND_DIR)
        .shell_features(
            ShellFeatures::none()
                .file_redirects(true)
                .script_execution(true),
        )
        // Bashkit couples PATH lookup to these interpreter-only commands.
        // They bypass builtin_filter, so keep the previous restrictions here.
        .before_tool(Box::new(|event| match event.name.as_str() {
            name if blocked(name) => HookAction::Cancel(event.name),
            _ => HookAction::Continue(event),
        }))
        .builtin_filter(allowed)
        // Opt in at build time without registering Bashkit's python aliases.
        .env("BASHKIT_ALLOW_INPROCESS_PYTHON", "1")
        .builtin("help", Box::new(help.clone()))
        .builtin("monty", command)
        .builtin("python", Box::new(PythonHint))
        .builtin("python3", Box::new(PythonHint))
        .builtin("ting", Box::new(fs.clone()))
        .host_call_builtin("decide")
        .build();
    help.install(bash)
}

pub(super) fn execution_error(e: bashkit::Error) -> Error {
    match e {
        bashkit::Error::ResourceLimit(LimitExceeded::ExecutionBudget(
            ExecutionBudgetExceeded::InputBytes { .. },
        )) => invalid(
            "Shell input exceeds 32 MiB. Narrow the inputs or use ting cp. No changes committed.",
        ),
        bashkit::Error::ResourceLimit(LimitExceeded::ExecutionBudget(
            ExecutionBudgetExceeded::LiveBytes { .. },
        )) => invalid(
            "Shell working memory exceeds 32 MiB. Narrow the inputs or use ting cp. No changes committed.",
        ),
        _ => invalid(e.to_string()),
    }
}

// The caller owns publication and any associated receipt.
pub(super) fn execute(
    fs: &Fs,
    script: &str,
    caller: Caller<'_>,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result {
    check_text(script, 128 * 1024, "Script")?;
    let agent = !matches!(caller, Caller::Manual(_));
    let r = host::run(fs, script, caller, verify)?;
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
    let tree = fs.0.lock().map_err(|_| unavailable())?;
    for warning in tree.warnings.borrow().iter() {
        stderr.push_str(&format!("Warning: {warning}\n"));
    }
    let mut out = json!({"stdout":r.stdout.to_string(),"stderr":stderr,"exit_code":r.exit_code});
    if agent
        && tree
            .staged
            .iter()
            .any(|(path, node)| below(path, "/tmp") && node.is_some())
    {
        out["scratch"] = json!(
            "/tmp was cleared when this call ended. Create and use temporary files in the same exec."
        );
    }
    Ok(out)
}

#[cfg(test)]
pub(super) fn run(tree: Tree, req: &Call) -> Result {
    execute_operation(tree, &Work::local(req))
}

pub(super) fn execute_operation(mut tree: Tree, req: &Work<'_>) -> Result {
    tree.personal_feed = !tree.visiting();
    let script = req.body["script"]
        .as_str()
        .ok_or_else(|| invalid("Expected script"))?;
    let fs = Fs(Arc::new(Mutex::new(tree)));
    let mut out = execute(&fs, script, Caller::Manual(req.wait.clone()), |t, _| {
        t.recheck(&*t.app.db()?)?;
        Ok(())
    })?;
    let mut tree = fs.0.lock().map_err(|_| unavailable())?;
    if out["exit_code"] != 0 {
        // Failed scripts still return their output and bypass finish().
        tree.recheck(&*tree.app.db()?)?;
        if !tree.actions.is_empty() || tree.staged.keys().any(|p| !virtual_path(p)) {
            out["committed"] = json!(false);
        }
        return Ok(out);
    }
    match tree.commit(commit::Origin::Request(req), out.clone()) {
        Err(mut e) if e.1 == "structure" => {
            tree.recheck(&*tree.app.db()?)?;
            let mut report: Value = serde_json::from_str(&e.2).unwrap_or_default();
            report["stdout"] = out["stdout"].clone();
            report["stderr"] = out["stderr"].clone();
            e.2 = report.to_string();
            Err(e)
        }
        result => result,
    }
}
