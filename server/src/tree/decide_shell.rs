//! Bridge one Bashkit pipeline to the configured Decision role. Only the host
//! owns provider endpoints and credentials. The caller selects a role.
use super::*;
use bashkit::{ExecResult, ExecutionEvent, HostCallRequest};
use decide::{Document, Files};
use futures_util::{StreamExt, TryStreamExt, stream};
use tokio::time::{Instant, timeout_at};
use vfs::Fs;

// Every inline, full-text-indexed file must fit the shell's byte limit.
const _: () = assert!(decide::MAX_BYTES == FILE);

struct Inputs<'a> {
    tree: &'a mut Tree,
    cwd: &'a Path,
}

fn input_error(e: Error) -> anyhow::Error {
    anyhow::anyhow!("{}", e.2)
}

impl Files for Inputs<'_> {
    fn resolve(&self, path: &str) -> anyhow::Result<String> {
        let full = self.cwd.join(path);
        clean(
            full.to_str()
                .ok_or_else(|| anyhow::anyhow!("Non-UTF8 path"))?,
        )
        .map_err(input_error)
    }

    fn expand(&mut self, pattern: &str) -> anyhow::Result<Vec<String>> {
        let scope = self.resolve(pattern)?;
        if !scope.contains(ops::META) {
            return Ok(vec![scope]);
        }
        let q = Search {
            scope: Some(scope),
            kind: vec!["file".into()],
            ..Default::default()
        };
        let hits = self
            .tree
            .action(Action::Search(Box::new(q)))
            .map_err(input_error)?;
        Ok(hits["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["path"].as_str().map(str::to_owned))
            .collect())
    }

    fn read(&mut self, path: &str) -> anyhow::Result<Document> {
        let t = &mut self.tree;
        let n = t.node(path).map_err(input_error)?;
        let size = t.text_size(&n, path).map_err(input_error)?;
        anyhow::ensure!(
            size <= decide::MAX_BYTES as u64,
            "{path}: exceeds {} bytes",
            decide::MAX_BYTES
        );
        let text = String::from_utf8(t.read_file(&n, path).map_err(input_error)?)?;
        let source = (!virtual_path(path))
            .then(|| json!({"id":n.id,"revision":n.rev,"content_revision":n.content_rev}));
        Ok(Document { text, source })
    }
}

fn plan(t: &mut Tree, command: decide::Command, call: &HostCallRequest) -> Result<decide::Plan> {
    if !t.actions.is_empty() || t.staged.keys().any(|p| !virtual_path(p)) || t.failed.is_some() {
        return Err(invalid("Run decide separately from writes and sends"));
    }
    let stdin = call
        .stdin()
        .map(|s| s.text())
        .transpose()
        .map_err(|_| invalid("Expected UTF-8 stdin"))?
        .unwrap_or_default();
    let mut inputs = Inputs {
        tree: t,
        cwd: call.cwd(),
    };
    command
        .prepare(&mut inputs, stdin)
        .map_err(|e| invalid(e.to_string()))
}

// Use the existing transport, including its strict response validation. Keep
// each instruction isolated: djev answers can change when asked together.
async fn ask(
    client: &reqwest::Client,
    route: &models::Route,
    body: &str,
    instruction: &str,
    recheck: &impl Fn() -> Result<()>,
) -> Result<f64> {
    let req = json!({"state":body,"questions":{"q1":{"type":"binary","instructions":instruction}}});
    // Retry only this score within the shared shell deadline. Neither
    // the pipeline nor successful answers in this group are repeated.
    let mut retries = 0;
    let value = loop {
        match automation::calls::decision::send(client, route, &req, retries).await {
            Ok(value) => break value,
            Err(failure) => {
                let Some(delay) = failure
                    .delay
                    .filter(|_| retries < models::inference::QUICK_RETRIES)
                else {
                    return Err(invalid(failure.error.2));
                };
                tokio::time::sleep(delay).await;
                recheck()?;
                retries += 1;
            }
        }
    };
    value["answers"]["q1"]["probability"]
        .as_f64()
        .ok_or_else(unavailable)
}

pub(super) fn run(
    fs: &Fs,
    script: &str,
    verify: impl Fn(&Tree, bool) -> Result<()>,
) -> Result<ExecResult> {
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
    let mut driver = shell::interpreter(fs).start_execution(script);
    let mut used = false;
    loop {
        let call = match driver.next_event().await.map_err(shell::execution_error)? {
            ExecutionEvent::Complete(out) => return Ok(out),
            ExecutionEvent::HostCall(call) => call,
        };
        if used || call.command() != "decide" {
            return Err(invalid("Use one decide command per execution"));
        }
        used = true;
        let command = decide::Command::try_parse_from(
            std::iter::once("decide").chain(call.args().iter().map(String::as_str)),
        );
        let response = match command {
            Err(err) if !err.use_stderr() => ExecResult::ok(err.to_string()),
            Err(err) => ExecResult::err(err.to_string(), 2),
            Ok(command) => {
                let selection = {
                    let t = fs.0.lock().map_err(|_| unavailable())?;
                    models::resolve(&t.app, &t.db, &t.ting, &command.role, &["binary"])
                };
                match selection {
                    Ok(routes) => {
                        dispatch(fs, command, &call, &routes[0], &verify, deadline).await?
                    }
                    Err(e) => ExecResult::err(format!("decide: {}\n", e.2), 1),
                }
            }
        };
        driver
            .resume(call.id(), response)
            .map_err(|e| invalid(e.to_string()))?;
    }
}

async fn dispatch(
    fs: &Fs,
    command: decide::Command,
    call: &HostCallRequest,
    route: &models::Route,
    verify: &impl Fn(&Tree, bool) -> Result<()>,
    deadline: Instant,
) -> Result<ExecResult> {
    let role = command.role.clone();
    let (plan, approved) = {
        let mut t = fs.0.lock().map_err(|_| unavailable())?;
        let plan = plan(&mut t, command, call)?;
        let approved = models::destinations(&t.db, std::iter::once(&role))?;
        t.readonly = true;
        // Scoring is not evidence that the custodian read this revision.
        t.content_reads.clear();
        t.db.execute_batch("ROLLBACK")?;
        (plan, approved)
    };
    let client = automation::calls::decision::client()?;
    let mut values = vec![];
    let tasks: Vec<_> = plan.requests().collect();
    let check = |first| {
        let t = fs.0.lock().map_err(|_| unavailable())?;
        if Instant::now() >= deadline {
            return Err(invalid("Decision deadline reached. Narrow the input."));
        }
        verify(&t, first)?;
        policy::require(models::destinations(&t.db, std::iter::once(&role))? == approved)
    };
    let recheck = || check(false);
    for group in tasks.chunks(4) {
        check(values.is_empty())?;
        let answers = timeout_at(
            deadline,
            stream::iter(
                group
                    .iter()
                    .map(|&(body, q)| ask(&client, route, body, q, &recheck)),
            )
            .buffered(4)
            .try_collect::<Vec<_>>(),
        )
        .await
        .map_err(|_| {
            invalid("Decision timed out. Provider outcome unknown. Narrow the input.")
        })??;
        values.extend(answers);
    }
    {
        let t = fs.0.lock().map_err(|_| unavailable())?;
        t.db.execute_batch("BEGIN")?;
        verify(&t, false)?;
        let head: i64 =
            t.db.query_row("SELECT coalesce(max(commit_seq),0) FROM changes", [], |r| {
                r.get(0)
            })?;
        if head != t.base {
            return Err(conflict(
                "Tree changed while deciding. Inspect the new revision.",
            ));
        }
    }
    Ok(ExecResult::ok(
        plan.render(&values).map_err(|e| invalid(e.to_string()))?,
    ))
}
