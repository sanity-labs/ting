//! In-process Monty driver shared by shell scripts and automation handlers.
//! Bashkit's Python builtin waits inside an external call. Here we expose the
//! suspension to Ting so the caller can commit and release its snapshot.
mod io;
mod meter;

use super::*;
use ::monty::{Dump, MontyRepl, ReplProgress as Progress, Session, SessionRef, dump};
use bashkit::{Builtin, BuiltinContext, ExecResult, ExecutionBudget};
use meter::Meter;
use monty_types::{
    CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, MontyException, MontyObject as Obj,
    NameLookupResult, NamedValues, OsPolicy, PrintWriter, ResourceLimits, ResourceTracker,
    SleepMode,
};
use vfs::Fs;

const PRELUDE: &str = include_str!("automation/prelude.py");
// Explicit list shared by host name lookups and the built-in Python module.
// The host authorization checks run on every call regardless of how the
// function was obtained.
const BINDINGS: &[&str] = &[
    "_ting_event",
    "_ting_resource",
    "_ting_query",
    "_ting_send",
    "_ting_reply",
    "_ting_task",
    "_ting_signal",
    "_ting_workflow",
    "_ting_workflows",
    "_ting_actor",
    "_ting_actors",
    "_ting_workflow_update",
    "_ting_message",
    "_ting_async",
];
const MEMORY: usize = 32 << 20;
const TIME: Duration = Duration::from_secs(5);
const HELP: &str = "Usage: monty [-c CODE | FILE [ARG ...] | -]
Run a Python subset in this ting. Omit FILE or use - to read code from stdin.
Use print() for output and pathlib for files. See ting skill monty for examples.
";

pub(super) struct Resume {
    /// Only trusted, internally stored bytes returned by this driver.
    pub checkpoint: Vec<u8>,
    pub answer: std::result::Result<Value, String>,
}
pub(super) struct Pending {
    pub checkpoint: Vec<u8>,
    pub operation: Value,
}

struct Handler {
    run: String,
    event: Obj,
    at_ms: i64,
    resume: Mutex<Option<Resume>>,
    pending: Arc<Mutex<Option<Pending>>>,
}
struct Driver {
    fs: Fs,
    handler: Option<Handler>,
}

pub(super) fn manual(fs: Fs) -> Box<dyn Builtin> {
    Box::new(Driver { fs, handler: None })
}

pub(super) fn handler(
    fs: &Fs,
    run: &str,
    event: Obj,
    at_ms: i64,
    resume: Option<Resume>,
) -> Result<(ExecResult, Option<Pending>)> {
    let pending = Arc::new(Mutex::new(None));
    let handler = Handler {
        run: run.to_owned(),
        event,
        at_ms,
        resume: Mutex::new(resume),
        pending: pending.clone(),
    };
    let mut bash = shell::build(
        fs,
        Box::new(Driver {
            fs: fs.clone(),
            handler: Some(handler),
        }),
    );
    let result = tokio::runtime::Handle::current()
        .block_on(bash.exec("monty /tmp/handler.py"))
        .map_err(|e| invalid(e.to_string()))?;
    let operation = pending.lock().map_err(|_| unavailable())?.take();
    Ok((result, operation))
}

#[async_trait::async_trait]
impl Builtin for Driver {
    async fn execute(&self, ctx: BuiltinContext<'_>) -> bashkit::Result<ExecResult> {
        let mut inputs = NamedValues::new();
        let (code, name) = match ctx.args {
            [flag] if matches!(flag.as_str(), "-h" | "--help") => return Ok(ExecResult::ok(HELP)),
            [flag] if matches!(flag.as_str(), "-V" | "--version") => {
                return Ok(ExecResult::ok("Python 3.12.0 (monty)\n"));
            }
            [flag, source] if flag == "-c" && !source.is_empty() => (source.clone(), "<string>"),
            [file, ..] if !file.starts_with('-') => {
                let path = ctx.cwd.join(file);
                let bytes = match ctx.fs.read_file(&path).await {
                    Ok(bytes) => bytes,
                    Err(e) => return Ok(ExecResult::err(format!("monty: {file}: {e}\n"), 2)),
                };
                let Ok(code) = String::from_utf8(bytes) else {
                    return Ok(ExecResult::err("monty: expected UTF-8\n", 1));
                };
                if self.handler.is_none() {
                    inputs.push("argv", Obj::list(ctx.args.iter().map(Obj::string)));
                }
                (code, file.as_str())
            }
            [] if ctx.stdin.is_some() => (ctx.stdin.unwrap().to_string(), "<stdin>"),
            [arg] if arg == "-" => {
                let Some(input) = ctx.stdin.filter(|s| !s.is_empty()) else {
                    return Ok(ExecResult::err("monty: no input from stdin\n", 1));
                };
                (input.to_string(), "<stdin>")
            }
            _ => return Ok(ExecResult::err(HELP, 2)),
        };
        let mut printed = String::new();
        let result = self.evaluate(&ctx, name, &code, inputs, &mut printed).await;
        match result {
            Ok(()) => Ok(ExecResult::ok(printed)),
            Err(err) => {
                let mut result = ExecResult::with_code(printed, 1);
                result.stderr = format!("{err}\n").into();
                Ok(result)
            }
        }
    }
}

fn runtime_error(error: impl ToString) -> ExtFunctionResult {
    MontyException::new(ExcType::RuntimeError, Some(error.to_string())).into()
}

// Most host objects are immutable records. IDs in answers and choices are
// data, not attribute names, so those collections must remain mappings.
fn response(field: &str, v: &Value) -> Obj {
    match v {
        Value::Object(m) if matches!(field, "answers" | "probabilities" | "legend") => {
            Obj::dict(m.iter().map(|(k, v)| (Obj::string(k), response("", v))))
        }
        Value::Object(m) => Obj::named_tuple(
            "Record",
            m.keys().cloned(),
            m.iter().map(|(k, v)| response(k, v)),
        ),
        Value::Array(a) => Obj::list(a.iter().map(|v| response("", v))),
        Value::Number(n) if n.is_f64() => Obj::float(n.as_f64().unwrap()),
        _ => automation::runtime::object(v),
    }
}

fn policy_at(at_ms: i64) -> OsPolicy {
    OsPolicy {
        datetime: DateTimeSource::Fixed {
            unix_seconds: at_ms.div_euclid(1000),
            microsecond: (at_ms.rem_euclid(1000) * 1000) as u32,
        },
        sleep: SleepMode::Zero,
        ..OsPolicy::default()
    }
}

impl Driver {
    fn local(&self, func: &str, args: &[Obj]) -> Result<Obj> {
        let mut tree = self.fs.0.lock().map_err(|_| unavailable())?;
        let run = if let Some(handler) = &self.handler {
            if func == "_ting_event" {
                return Ok(handler.event.clone());
            }
            &handler.run
        } else {
            // Admission applies to direct calls too, including manually
            // constructed Python names. Workflow gates require a real run.
            match func {
                "_ting_send"
                | "_ting_reply"
                | "_ting_message"
                | "_ting_actor"
                | "_ting_actors"
                | "_ting_workflow_update"
                | "_ting_workflows" => (),
                "_ting_resource" | "_ting_workflow" => {
                    policy::require(
                        tree.policy.users == policy::Selector::All
                            && tree.policy.actions.allows("resource.read"),
                    )?;
                }
                "_ting_query" => (),
                _ => return Err(invalid("This operation requires an automation")),
            }
            ""
        };
        automation::runtime::binding(&mut tree, run, func, args)
    }

    async fn evaluate(
        &self,
        ctx: &BuiltinContext<'_>,
        name: &str,
        code: &str,
        inputs: NamedValues,
        printed: &mut String,
    ) -> anyhow::Result<()> {
        let budget = ctx
            .execution_budget()
            .and_then(|b| b.try_with(Clone::clone).ok());
        if let Some(b) = &budget {
            b.consume_input(code.len())?;
            b.consume_work(code.len().div_ceil(64) as u64)?;
        }
        let timeout = ctx.remaining_deadline().unwrap_or(TIME).min(TIME);
        let deadline = std::time::Instant::now() + timeout;
        let limits = ResourceLimits::default()
            .max_feed_duration(timeout)
            .max_memory(MEMORY)
            .max_recursion_depth(200);
        let mut meter = Meter::new(budget.clone()).map_err(anyhow::Error::msg)?;
        let (at_ms, resume) = match &self.handler {
            Some(h) => (
                h.at_ms,
                h.resume
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Run interrupted"))?
                    .take(),
            ),
            None => (
                self.fs
                    .0
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Script interrupted"))?
                    .at,
                None,
            ),
        };
        macro_rules! output {
            () => {
                PrintWriter::CollectString(printed, Some(1024 * 1024))
            };
        }
        macro_rules! step {
            ($body:expr) => {
                meter.run(|| $body).map_err(|e| {
                    let clock = e.repl.tracker();
                    if e.error.exc_type() == ExcType::TimeoutError
                        && clock
                            .max_feed_duration()
                            .is_some_and(|d| clock.feed_elapsed() >= d)
                    {
                        anyhow::anyhow!("Monty execution timed out")
                    } else {
                        anyhow::anyhow!("{}", e.error)
                    }
                })?
            };
        }
        let mut progress = if let Some(resume) = resume {
            let restored = meter.run(|| Dump::load(&resume.checkpoint))?;
            let Session::Suspended(mut state) = restored.state else {
                anyhow::bail!("Invalid Monty checkpoint");
            };
            state.set_os_policy(policy_at(at_ms));
            state.tracker_mut().tighten_limits(&limits);
            state.tracker_mut().set_max_feed_duration(timeout);
            let Progress::FunctionCall(call) = *state else {
                anyhow::bail!("Expected a suspended Ting call");
            };
            anyhow::ensure!(
                call.function_name == "_ting_async",
                "Wrong suspension point"
            );
            let result = match resume.answer {
                Ok(v) => meter.run(|| ExtFunctionResult::Return(response("", &v))),
                Err(error) => runtime_error(error),
            };
            step!(call.resume(result, output!()))
        } else {
            let mut repl = meter.run(|| {
                MontyRepl::new(
                    name,
                    ResourceTracker::new(limits),
                    CompileOptions::default(),
                )
                .with_os_policy(policy_at(at_ms))
            });
            repl.set_cwd(&ctx.cwd.to_string_lossy());
            if self.handler.is_some() {
                let Progress::Complete { repl: ready, .. } = step!(repl.feed_start_module(
                    PRELUDE,
                    "<ting prelude>",
                    NamedValues::new(),
                    output!()
                )) else {
                    anyhow::bail!("Unexpected external call during Ting initialization");
                };
                repl = ready;
            }
            // File execution prints explicitly. Suppress the REPL's implicit
            // result and its potentially expensive export of the final value.
            let source = if code.trim_end().ends_with('\\') {
                code.to_owned()
            } else {
                format!("{code}\nNone\n")
            };
            step!(repl.feed_start_module(&source, name, inputs, output!()))
        };
        loop {
            anyhow::ensure!(meter.live <= MEMORY, "Monty memory limit exceeded");
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "Monty execution timed out"
            );
            if let Some(b) = &budget {
                b.check()?;
            }
            progress = match progress {
                Progress::Complete { .. } => return Ok(()),
                Progress::NameLookup(lookup) => {
                    let name = &lookup.name;
                    let result = if BINDINGS.contains(&name.as_str()) {
                        NameLookupResult::Value(Obj::function(name, None))
                    } else {
                        NameLookupResult::Undefined
                    };
                    step!(lookup.resume(result, output!()))
                }
                Progress::OsCall(call) => {
                    let read = io::Read::new(&meter, budget.clone());
                    let result =
                        io::answer(call.function_call.clone(), ctx, &mut meter, &read).await;
                    step!(call.resume(result, output!()))
                }
                Progress::FunctionCall(call) if call.function_name == "_ting_async" => {
                    let Some(h) = &self.handler else {
                        // A later command ("; true") must not publish effects from
                        // a composition we cannot checkpoint safely.
                        let reason = "Async operations require a durable invocation";
                        if let Ok(mut tree) = self.fs.0.lock() {
                            tree.failed.get_or_insert_with(|| reason.to_owned());
                        }
                        anyhow::bail!(reason);
                    };
                    let data = call
                        .args
                        .args()
                        .next()
                        .and_then(|s| s.as_str())
                        .filter(|s| s.len() <= 1024 * 1024)
                        .ok_or_else(|| anyhow::anyhow!("Expected operation JSON up to 1 MiB"))?;
                    let operation: Value = serde_json::from_str(data)?;
                    anyhow::ensure!(
                        matches!(operation["kind"].as_str(), Some("decision" | "custodian")),
                        "Unknown operation"
                    );
                    let state = Progress::FunctionCall(call);
                    let checkpoint =
                        meter.run(|| dump(name, None, &[], SessionRef::Suspended(&state)))?;
                    anyhow::ensure!(checkpoint.len() <= MEMORY, "Monty checkpoint exceeds limit");
                    *h.pending
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Run interrupted"))? = Some(Pending {
                        operation,
                        checkpoint,
                    });
                    return Ok(());
                }
                Progress::FunctionCall(call) => {
                    if let Some(b) = &budget {
                        b.consume_work(100)?;
                    }
                    anyhow::ensure!(call.args.args().len() <= 8, "Too many binding arguments");
                    let args: Vec<_> = call.args.args().map(|a| a.to_owned()).collect();
                    // Create the interpreter's copy within the metered window.
                    // Importing an unmetered host allocation would refund its
                    // bytes when Monty releases the value.
                    let host = self.local(&call.function_name, &args);
                    let result = meter.run(|| match &host {
                        Ok(v) => ExtFunctionResult::Return(v.clone()),
                        Err(err) => runtime_error(&err.2),
                    });
                    step!(call.resume(result, output!()))
                }
                Progress::ResolveFutures(_) => anyhow::bail!("Unresolved futures in Ting script"),
            };
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests;
