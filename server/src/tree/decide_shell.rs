//! Bridge one Bashkit pipeline to the configured Decision role. Only the host
//! owns provider endpoints and credentials. The caller selects a role.
use super::*;
use bashkit::{ExecResult, HostCallRequest};
use decide::{Document, Files};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::cell::Cell;
use vfs::Fs;

#[derive(Default)]
pub(super) struct Scores {
    pub planned: Cell<usize>,
    pub attempts: Cell<usize>,
    pub received: Cell<usize>,
}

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

// Guides are built into the daemon. They never resolve through the ting's
// filesystem, so a question cannot select user data or shadow a guide.
enum Plan {
    Files(decide::Plan),
    Guides { instruction: String, json: bool },
}

impl Plan {
    fn tasks(&self) -> Vec<(&str, &str)> {
        match self {
            Self::Files(plan) => plan.requests().collect(),
            Self::Guides { instruction, .. } => ting_skills::TOPICS
                .iter()
                .map(|topic| (topic.markdown(), instruction.as_str()))
                .collect(),
        }
    }

    fn render(&self, values: &[f64]) -> Result<String> {
        match self {
            Self::Files(plan) => plan.render(values).map_err(|e| invalid(e.to_string())),
            Self::Guides { json, .. } => Ok(ting_skills::find::render(
                ting_skills::TOPICS
                    .iter()
                    .copied()
                    .zip(values.iter().copied())
                    .collect(),
                true,
                *json,
            )),
        }
    }
}

fn prepare(t: &mut Tree, command: decide::Command, call: &HostCallRequest) -> Result<Plan> {
    let stdin = call
        .stdin()
        .map(|s| s.text())
        .transpose()
        .map_err(|_| invalid("Expected UTF-8 stdin"))?
        .unwrap_or_default();
    if command.skills {
        if !stdin.is_empty() {
            return Err(invalid("Use --skills with a question only, without stdin"));
        }
        let q = command
            .question
            .as_deref()
            .ok_or_else(|| invalid("Supply -q QUESTION"))?;
        return Ok(Plan::Guides {
            instruction: decide::usefulness(q),
            json: command.json,
        });
    }
    let mut inputs = Inputs {
        tree: t,
        cwd: call.cwd(),
    };
    command
        .prepare(&mut inputs, stdin)
        .map(Plan::Files)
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
    scores: &Scores,
) -> Result<f64> {
    let req = json!({"state":body,"questions":{"q1":{"type":"binary","instructions":instruction}}});
    // Retry only this score within the caller deadline. Neither
    // the pipeline nor successful answers in this group are repeated.
    let mut retries = 0;
    let value = loop {
        recheck()?;
        scores.attempts.set(scores.attempts.get() + 1);
        match automation::calls::decision::send(client, route, &req, retries).await {
            Ok(value) => break value,
            Err(failure) => {
                let Some(delay) = failure
                    .delay
                    .filter(|_| retries < models::inference::QUICK_RETRIES)
                else {
                    return Err(invalid(failure.error.2));
                };
                if delay > automation::calls::decision::REQUEST_TIMEOUT {
                    return Err(invalid(
                        "Decision provider requested a long backoff. Try later or use local search.",
                    ));
                }
                tokio::time::sleep(delay).await;
                retries += 1;
            }
        }
    };
    value["answers"]["q1"]["probability"]
        .as_f64()
        .ok_or_else(unavailable)
}

pub(super) async fn dispatch(
    fs: &Fs,
    command: decide::Command,
    call: &HostCallRequest,
    verify: &impl Fn(&Tree, bool) -> Result<()>,
    clock: &mut shell::Clock<'_>,
    scores: &Scores,
) -> Result<ExecResult> {
    let role = command.role.clone();
    let plan;
    let (tasks, approved, routes, app) = {
        let mut t = fs.0.lock().map_err(|_| unavailable())?;
        let routes = match models::resolve(&t.app, &t.db, &t.ting, &role, &["binary"]) {
            Ok(routes) => routes,
            Err(e) => return Ok(ExecResult::err(format!("decide: {}\n", e.2), 1)),
        };
        plan = prepare(&mut t, command, call)?;
        let tasks = plan.tasks();
        let planned = scores.planned.get() + tasks.len();
        if planned > decide::MAX_CALLS {
            return Err(invalid(format!(
                "More than {} scores in this exec ({planned} requested). Each -s or -q costs one score per file. Split the scan across exec calls, including loops.",
                decide::MAX_CALLS
            )));
        }
        scores.planned.set(planned);
        let approved = models::destinations(&t.db, std::iter::once(&role))?;
        t.begin_async_shell()?;
        (tasks, approved, routes, t.app.clone())
    };
    let route = &routes[0];
    let client = automation::calls::decision::client()?;
    let check = |first| {
        let t = fs.0.lock().map_err(|_| unavailable())?;
        verify(&t, first)?;
        policy::require(models::destinations(&t.db, std::iter::once(&role))? == approved)
    };
    let recheck = || check(false);
    let mut values = vec![0.; tasks.len()];
    if !tasks.is_empty() {
        // Fill an open slot immediately. Only a complete ordered set is
        // rendered, even when a slow score finishes after later requests.
        let work = async {
            check(true)?;
            let client = &client;
            let answers = stream::iter(tasks.into_iter().enumerate().map(
                |(i, (body, q))| async move {
                    let value = ask(client, route, body, q, &recheck, scores).await?;
                    scores.received.set(scores.received.get() + 1);
                    Ok::<_, Error>((i, value))
                },
            ))
            .buffer_unordered(4);
            tokio::pin!(answers);
            while let Some((i, value)) = answers.try_next().await? {
                values[i] = value;
            }
            Ok(())
        };
        clock.wait(&app, recheck, work).await?;
    }
    {
        let t = fs.0.lock().map_err(|_| unavailable())?;
        t.resume_async_shell()?;
        verify(&t, false)?;
    }
    Ok(ExecResult::ok(plan.render(&values)?))
}
