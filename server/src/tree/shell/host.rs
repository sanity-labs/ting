//! Shared boundary for asynchronous shell builtins.
use super::*;
use bashkit::ExecutionEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::Instant;

pub(in crate::tree) struct AsyncShell {
    command: String,
    cancel: Arc<AtomicBool>,
}

impl AsyncShell {
    fn conflict(&self) -> String {
        format!(
            "{} is asynchronous and makes this entire exec read-only. Run edits, sends or subscription changes in a separate exec. No changes were committed.",
            self.command
        )
    }
}

pub(super) fn run(
    fs: &Fs,
    script: &str,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result<ExecResult> {
    let result = drive(fs, script, verify);
    if let Some(block) = &fs.0.lock().map_err(|_| unavailable())?.async_shell
        && block.cancel.load(Ordering::Acquire)
    {
        return Err(invalid(block.conflict()));
    }
    result
}

fn drive(fs: &Fs, script: &str, verify: impl Fn(&Tree, bool) -> Result<()>) -> Result<ExecResult> {
    let task = execute(fs, script, verify);
    let handle = tokio::runtime::Handle::current();
    // Bashkit spawns a driver. Handle::block_on alone cannot poll spawned
    // tasks on a current-thread runtime when its owner is outside block_on.
    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| unavailable())?
            .block_on(task);
    }
    handle.block_on(task)
}

async fn execute(
    fs: &Fs,
    script: &str,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result<ExecResult> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let bash = interpreter(fs);
    let cancel = bash.cancellation_token();
    let mut driver = bash.start_execution(script);
    // Each command rechecks access, but the crash marker belongs to the
    // enclosing exec. Help, empty globs and failed planning never dispatch.
    let started = std::cell::Cell::new(false);
    let verify = |tree: &Tree, dispatch: bool| verify(tree, dispatch && !started.replace(true));
    let mut scores_left = decide::MAX_CALLS;
    loop {
        let call = match driver.next_event().await.map_err(execution_error)? {
            ExecutionEvent::Complete(out) => return Ok(out),
            ExecutionEvent::HostCall(call) => call,
        };
        let name = call.command();
        // Help and argument errors do not dispatch an async operation.
        let command = match name {
            "decide" => decide::Command::try_parse_from(
                std::iter::once(name).chain(call.args().iter().map(String::as_str)),
            ),
            _ => return Err(invalid(format!("Unknown async command {name}"))),
        };
        let response = match command {
            Err(err) if !err.use_stderr() => ExecResult::ok(err.to_string()),
            Err(err) => ExecResult::err(err.to_string(), 2),
            Ok(command) => {
                let block = AsyncShell {
                    command: name.to_owned(),
                    cancel: cancel.clone(),
                };
                fs.0.lock()
                    .map_err(|_| unavailable())?
                    .require_read_only_shell(script, block)?;
                decide_shell::dispatch(fs, command, &call, &verify, deadline, &mut scores_left)
                    .await?
            }
        };
        driver
            .resume(call.id(), response)
            .map_err(|e| invalid(e.to_string()))?;
    }
}

// Catch literal writes anywhere in the block before sending evidence. A
// command may still compute its destination, so enforce this at runtime too.
fn declares_write(script: &str) -> Result<bool> {
    let plan = bashkit::analysis::analyze(script).map_err(execution_error)?;
    let changes_directory = plan.commands_named("cd").next().is_some();
    let shared = |path: &str| {
        if !path.starts_with('/') && (changes_directory || path.starts_with('-')) {
            return false;
        }
        !below(path, "/tmp") && !matches!(path, "/dev/null" | "/dev/stderr" | "/dev/stdout")
    };
    let redirects = plan
        .redirects
        .iter()
        .any(|r| r.mode.is_write() && r.path.as_deref().is_some_and(shared));
    Ok(redirects
        || plan.commands.iter().any(|cmd| {
            let mut args = cmd.args.iter().filter_map(|s| s.as_deref());
            match cmd.name.as_deref() {
                Some("ting") => match args.find(|s| *s != "--json") {
                    Some("feed") => matches!(
                        args.find(|s| *s != "--json"),
                        Some("subscribe" | "unsubscribe")
                    ),
                    Some("send" | "archive" | "restore" | "flag") => true,
                    Some("meta") => {
                        args.any(|a| matches!(a.split('=').next(), Some("--set" | "--owner")))
                    }
                    Some("workflow") => {
                        matches!(args.next(), Some("create" | "start" | "claim" | "update"))
                    }
                    Some("structure") => args.next() == Some("create"),
                    _ => false,
                },
                Some("mkdir" | "rm" | "rmdir" | "mv" | "touch" | "tee") => args.any(shared),
                Some("cp") => cmd
                    .args
                    .last()
                    .and_then(Option::as_deref)
                    .is_some_and(shared),
                _ => false,
            }
        }))
}

impl Tree {
    fn require_read_only_shell(&mut self, script: &str, block: AsyncShell) -> Result<()> {
        // Keep the original cause and cancellation token for the whole block.
        if self.async_shell.is_some() {
            return Ok(());
        }
        if !self.actions.is_empty()
            || self.staged.keys().any(|p| !virtual_path(p))
            || self.failed.is_some()
            || declares_write(script)?
        {
            return Err(invalid(block.conflict()));
        }
        self.readonly = true;
        self.async_shell = Some(block);
        Ok(())
    }

    // A nonzero command exit could be masked by "|| true" or another
    // command. Cancel Bashkit itself and preserve the actionable reason.
    pub(in crate::tree) fn check_shared_effect(&mut self) -> Result<()> {
        if let Some(block) = &self.async_shell {
            block.cancel.store(true, Ordering::Release);
            return self.fail(&block.conflict());
        }
        Ok(())
    }

    pub(in crate::tree) fn begin_async_shell(&mut self) -> Result<()> {
        // Input to a host call cannot refresh a custodian's stale edit guard.
        self.content_reads.clear();
        self.db.execute_batch("ROLLBACK")?;
        Ok(())
    }

    pub(in crate::tree) fn resume_async_shell(&self) -> Result<()> {
        self.db.execute_batch("BEGIN")?;
        let head: i64 =
            self.db
                .query_row("SELECT coalesce(max(commit_seq),0) FROM changes", [], |r| {
                    r.get(0)
                })?;
        if head != self.base {
            return Err(conflict(
                "Tree changed during async execution. Inspect the new revision.",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_reads_can_accompany_async_commands() {
        for read in [
            "ting feed",
            "ting feed show 1",
            "ting --json feed subscriptions",
        ] {
            assert!(!declares_write(read).unwrap());
        }
        for write in [
            "ting --json feed subscribe /",
            "ting feed --json unsubscribe /",
        ] {
            assert!(declares_write(write).unwrap());
        }
    }

    #[test]
    fn conflict_names_the_actual_async_command() {
        let block = AsyncShell {
            command: "lookup".into(),
            cancel: Arc::default(),
        };
        assert!(block.conflict().starts_with("lookup is asynchronous"));
        assert!(declares_write("lookup; echo bad >notes").unwrap());
        assert!(!declares_write("echo 'write > /file' | lookup > /tmp/result").unwrap());
    }
}
