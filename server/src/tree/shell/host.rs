//! Shared boundary for asynchronous shell builtins.
use super::*;
use bashkit::ExecutionEvent;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::Instant;

pub(in crate::tree) struct AsyncShell {
    pub(in crate::tree) metrics: Value,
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

pub(super) const ACTIVE: Duration = Duration::from_secs(5);

pub(in crate::tree) enum Caller<'a> {
    Manual(Option<(Instant, tokio::sync::watch::Receiver<()>)>),
    Answer(Instant, &'a mut tokio::sync::oneshot::Receiver<()>),
    Custodian,
}

impl Caller<'_> {
    async fn disconnected(&mut self) {
        match self {
            Self::Answer(_, rx) => {
                let _ = rx.await;
            }
            Self::Manual(Some((_, rx))) => {
                let _ = rx.changed().await;
            }
            _ => std::future::pending().await,
        }
    }
}

pub(in crate::tree) struct Clock<'a> {
    start: Instant,
    parked: Duration,
    deadline: Instant,
    caller: Caller<'a>,
}

impl<'a> Clock<'a> {
    fn new(caller: Caller<'a>) -> Self {
        let start = Instant::now();
        let deadline = match &caller {
            Caller::Manual(Some((until, _))) | Caller::Answer(until, _) => *until,
            Caller::Manual(None) => start + Duration::from_secs(35),
            // Outer safety bound for 64 sequential scores including all quick
            // retries and backoffs. Individual HTTP attempts retain their timeout.
            Caller::Custodian => {
                start
                    + ACTIVE
                    + automation::calls::decision::REQUEST_TIMEOUT
                        * (1 + 2 * models::inference::QUICK_RETRIES)
                        * decide::MAX_CALLS as u32
            }
        };
        Self {
            start,
            parked: Duration::ZERO,
            deadline,
            caller,
        }
    }

    fn remaining(&self) -> Result<Duration> {
        ACTIVE.checked_sub(self.start.elapsed().saturating_sub(self.parked))
            .filter(|v| !v.is_zero()).ok_or_else(|| invalid("Active shell execution exceeded five seconds. Split the script. No changes committed."))
    }

    // Only park around network activity, after planning, releasing the
    // transaction and checking the caller. No queue behind a held shell slot.
    pub(in crate::tree) async fn wait<T>(
        &mut self,
        app: &App,
        check: impl Fn() -> Result<()>,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.remaining()?;
        let _slot = if matches!(self.caller, Caller::Manual(_)) {
            Some(app.manual_scans.try_acquire().map_err(|_| {
                invalid("Decision capacity busy. Try again later or use local search.")
            })?)
        } else {
            None
        };
        if Instant::now() >= self.deadline {
            return Err(invalid(
                "Caller deadline reached before Decision dispatch. Use a smaller scan.",
            ));
        }
        let start = Instant::now();
        let mut tick =
            tokio::time::interval_at(start + Duration::from_secs(1), Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(work);
        let result = loop {
            tokio::select! {
                biased;
                _ = app.shutdown.wait() => break Err(unavailable()),
                _ = self.caller.disconnected() => break Err(unavailable()),
                _ = tokio::time::sleep_until(self.deadline) => break Err(invalid(
                    "Decision reached the caller's deadline. Missing scores are unknown. Split the scan or report partial findings."
                )),
                _ = tick.tick() => if let Err(e) = check() { break Err(e) },
                result = &mut work => break result,
            }
        };
        self.parked += start.elapsed();
        result
    }
}

pub(super) fn run(
    fs: &Fs,
    script: &str,
    caller: Caller<'_>,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result<ExecResult> {
    let mut clock = Clock::new(caller);
    // Guests have a fixed proof deadline; a caller cannot extend it by
    // keeping an interpreter busy. Never pause a guest for a provider call.
    if let Some(until) =
        fs.0.lock()
            .map_err(|_| unavailable())?
            .authority
            .as_ref()
            .and_then(Authority::peer_deadline)
    {
        clock.deadline = clock
            .deadline
            .min(Instant::now() + Duration::from_millis((until - now()).max(0) as u64));
    }
    let scores = decide_shell::Scores::default();
    let result = drive(fs, script, &mut clock, &scores, verify);
    if let Some(block) = &mut fs.0.lock().map_err(|_| unavailable())?.async_shell {
        block.metrics = json!({
            "active_ms":clock.start.elapsed().saturating_sub(clock.parked).as_millis(),
            "wait_ms":clock.parked.as_millis(),
            "planned":scores.planned.get(), "attempts":scores.attempts.get(),
            "received":scores.received.get()
        });
        if block.cancel.load(Ordering::Acquire) && clock.remaining().is_ok() {
            return Err(invalid(block.conflict()));
        }
    }
    if result.is_ok() {
        clock.remaining()?;
    }
    result
}

fn drive(
    fs: &Fs,
    script: &str,
    clock: &mut Clock<'_>,
    scores: &decide_shell::Scores,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result<ExecResult> {
    // Bashkit counts wall time even when suspended. Give it a finite outer
    // guard and drive its spawned interpreter on a private current-thread
    // runtime. While the server polls a provider this runtime is completely
    // parked, including sibling stages of a pipeline.
    let server = tokio::runtime::Handle::current();
    let local = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| unavailable())?;
    let bash = with_timeout(
        fs,
        monty::manual(fs.clone()),
        clock.deadline.saturating_duration_since(clock.start) + ACTIVE,
    );
    let cancel = bash.cancellation_token();
    let mut driver = bash.start_execution(script);
    // Each command rechecks access, but the crash marker belongs to the
    // enclosing exec. Help, empty globs and failed planning never dispatch.
    let started = std::cell::Cell::new(false);
    let verify = |tree: &Tree, dispatch: bool| verify(tree, dispatch && !started.replace(true));
    loop {
        // Wake a parked interpreter and interrupt CPU-bound builtins through
        // Bashkit's cooperative cancellation even if they do not yield.
        let remaining = clock.remaining()?;
        let until = (Instant::now() + remaining).min(clock.deadline);
        let token = cancel.clone();
        let watchdog = server.spawn(async move {
            tokio::time::sleep_until(until).await;
            token.store(true, Ordering::Release);
        });
        let event =
            local.block_on(async { tokio::time::timeout_at(until, driver.next_event()).await });
        watchdog.abort();
        clock.remaining()?;
        let call = match event
            .map_err(|_| invalid("Active shell execution timed out"))?
            .map_err(execution_error)?
        {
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
                    metrics: Value::Null,
                    command: name.to_owned(),
                    cancel: cancel.clone(),
                };
                fs.0.lock()
                    .map_err(|_| unavailable())?
                    .require_read_only_shell(script, block)?;
                server.block_on(decide_shell::dispatch(
                    fs, command, &call, &verify, clock, scores,
                ))?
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
        policy::require(!self.visiting())?; // No outbound provider calls on behalf of a peer.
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
    fn suspended_waits_preserve_the_active_budget() {
        let mut clock = Clock::new(Caller::Custodian);
        for _ in 0..2 {
            clock.start -= Duration::from_secs(122);
            clock.parked += Duration::from_secs(120);
        }
        assert!(clock.remaining().unwrap() <= Duration::from_secs(1));
        clock.start -= Duration::from_secs(1);
        assert!(clock.remaining().is_err());
    }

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
            metrics: Value::Null,
            command: "lookup".into(),
            cancel: Arc::default(),
        };
        assert!(block.conflict().starts_with("lookup is asynchronous"));
        assert!(declares_write("lookup; echo bad >notes").unwrap());
        assert!(!declares_write("echo 'write > /file' | lookup > /tmp/result").unwrap());
    }
}
