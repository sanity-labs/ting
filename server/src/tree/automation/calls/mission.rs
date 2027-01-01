//! Rig owns turn progression and tool pairing. Ting admits one model request
//! or one tool at a time, checkpointing each answer with its effects.
use super::*;
use models::chat;
use rig_agent::run::{
    AgentRun, AgentRunStep, InvalidToolCallAction, ModelTurn, ModelTurnOutcome, PendingToolCall,
    RunSpec, prepare_request,
};
use rig_core::{
    completion::Message,
    tool::{ToolExecutionError, ToolOutput, ToolResult, feedback},
};
use vfs::Fs;

fn agent_error(_: rig_agent::run::PromptError) -> Error {
    invalid("Invalid custodian turn or checkpoint")
}

pub(super) fn start(system: String, mission: &str) -> Box<AgentRun> {
    Box::new(
        AgentRun::new(Message::user(mission))
            .with_history([Message::system(system)])
            .max_turns(usize::MAX),
    )
}

// The first two messages are always the approved instructions and mission.
// Compaction replaces only the tail and leaves Ting's receipts and guards intact.
fn resume(mut messages: Vec<Message>) -> Result<Box<AgentRun>> {
    let prompt = messages.pop().ok_or_else(unavailable)?;
    Ok(Box::new(
        AgentRun::new(prompt)
            .with_history(messages)
            .max_turns(usize::MAX),
    ))
}

fn turn_tokens(usage: &Value) -> Option<u64> {
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    (input > 0 && output > 0).then(|| input.saturating_add(output))
}

fn bytes(messages: &[Arc<Message>]) -> usize {
    messages
        .iter()
        .map(|m| serde_json::to_vec(&**m).map_or(0, |v| v.len()))
        .sum()
}

fn should_compact(messages: &[Arc<Message>], measured: Option<u64>, window: Option<u64>) -> bool {
    if messages.len() <= 2 {
        return false;
    }
    let window = window.unwrap_or(32_000);
    // After a measured turn only the latest batch of tool results is new.
    let extra = if measured.is_some() {
        &messages[messages.len() - 1..]
    } else {
        messages
    };
    measured
        .unwrap_or_default()
        .saturating_add((bytes(extra) as u64).div_ceil(2))
        >= window - window / 5
}

pub(super) fn step(app: &App, ting: &str, job: &Job, mut state: CallState) -> Result<()> {
    let ctx = &mut state.context;
    if ctx.agent.is_none() {
        // Finish any already accepted legacy calls before importing history.
        if !ctx.pending.is_empty() {
            let call = ctx.pending.remove(0);
            let args = decode(
                call["function"]["arguments"]
                    .as_str()
                    .ok_or_else(unavailable)?,
            )?;
            let script = args["script"].as_str().ok_or_else(unavailable)?;
            return tool(app, ting, job, state, None, call["id"].clone(), Ok(script));
        }
        ctx.agent = Some(resume(chat::legacy_history(&ctx.messages)?)?);
        ctx.messages.clear();
    }
    let agent = ctx.agent.as_mut().ok_or_else(unavailable)?;
    let mut messages = match agent.next_step().map_err(agent_error)? {
        AgentRunStep::CallTools { calls } => {
            let call = calls.first().ok_or_else(unavailable)?;
            let (id, script) = match call {
                PendingToolCall::Malformed(c) => (
                    c.id(),
                    Err(feedback::invalid_arguments_feedback(
                        c.name().as_str(),
                        c.raw_arguments(),
                    )),
                ),
                PendingToolCall::Execute(c) => {
                    let request = c.tool_call();
                    let script =
                        match feedback::arguments_refusal(&chat::exec().parameters, request) {
                            Some(message) => Err(message),
                            None => Ok(request
                                .function
                                .arguments
                                .get("script")
                                .and_then(Value::as_str)
                                .ok_or_else(unavailable)?),
                        };
                    (c.id(), script)
                }
                _ => return Err(unavailable()),
            };
            return tool(
                app,
                ting,
                job,
                state,
                Some(call.clone()),
                json!(id.to_string()),
                script,
            );
        }
        AgentRunStep::CallModel {
            mut history,
            prompt,
            ..
        } => {
            history.push(prompt);
            history
        }
        AgentRunStep::Done(_) => return Err(unavailable()),
    };
    mark_inflight(app, ting, job, &state)?;
    let ctx = &mut state.context;
    let compact = should_compact(&messages, ctx.last_turn_tokens, state.route.context_length);
    let (prompt, tools) = if compact {
        (
            Message::user(
                "Checkpoint this unfinished mission now. Return only a concise summary of coverage, source IDs, committed changes, conflicts and next steps. Do not call tools.",
            ),
            vec![],
        )
    } else {
        let prompt = messages.pop().ok_or_else(unavailable)?;
        ((*prompt).clone(), vec![Arc::new(chat::exec())])
    };
    let prepared = prepare_request(
        &RunSpec::new(),
        &Default::default(),
        prompt,
        &messages,
        tools,
        None,
        None,
    )
    .map_err(|_| invalid("Cannot prepare custodian request"))?;
    let response =
        tokio::runtime::Handle::current().block_on(chat::turn(&state.route, prepared.request))?;
    ctx.turns += 1;
    let usage = json!(response.usage);
    if let Some(fields) = usage.as_object() {
        for (k, v) in fields {
            if let Some(count) = v.as_u64() {
                let total = ctx.usage.entry(k.clone()).or_default();
                *total = total.saturating_add(count);
            }
        }
    }
    let msg = chat::visible(&response);
    let mut skipped = Vec::new();
    if compact {
        let text = response.text();
        if response.tool_calls().next().is_some() || text.trim().is_empty() {
            return Err(invalid("Expected a compaction summary"));
        }
        let summary = Message::user(format!(
            "Continue your mission using this summary of earlier work. Verify it against the ting.\n{text}"
        ));
        if bytes(&[Arc::new(summary.clone())]) >= bytes(&messages[2..]) {
            return Err(invalid("Summary did not reduce context size"));
        }
        ctx.agent = Some(resume(vec![
            (*messages[0]).clone(),
            (*messages[1]).clone(),
            summary,
        ])?);
        ctx.last_turn_tokens = None;
        ctx.compacted += 1;
    } else {
        ctx.last_turn_tokens = turn_tokens(&usage);
        let agent = ctx.agent.as_mut().ok_or_else(unavailable)?;
        // Rig may already have answered calls cut off by the output limit.
        let cut_off = response
            .cut_off_calls()
            .map(|c| {
                output(
                    json!(c.id.to_string()),
                    feedback::output_limit_feedback(
                        c.function.name.as_str(),
                        &c.function.raw_arguments(),
                    ),
                    false,
                )
            })
            .collect::<Vec<_>>();
        let mut turn = ModelTurn::from_response(response, prepared.policy);
        // The typed message preserves provider metadata. Do not persist raw HTTP payloads.
        turn.raw = Value::Null;
        let mut outcome = agent.model_response(turn).map_err(agent_error)?;
        while let ModelTurnOutcome::NeedsResolution(bad) = outcome {
            let why = feedback::unknown_tool_feedback(&bad.tool_name, ["exec"]);
            outcome = agent
                .resolve_invalid_tool_call(InvalidToolCallAction::skip(why))
                .map_err(agent_error)?;
        }
        match agent.next_step().map_err(agent_error)? {
            AgentRunStep::Done(report) => {
                let text = report.output();
                if text.trim().is_empty() {
                    return Err(invalid("Expected a final custodian report"));
                }
                let status = if text.trim_start().starts_with("PARTIAL:") {
                    "partial"
                } else if text.trim_start().starts_with("BLOCKED:") {
                    "blocked"
                } else {
                    "completed"
                };
                let result = json!({"status":status,"report":text,"usage":ctx.usage,"turns":ctx.turns,"tools":ctx.tools,"compactions":ctx.compacted});
                return finish(app, ting, job, &state, result);
            }
            AgentRunStep::CallModel { prompt, .. } => {
                // Rig already answered the entire batch (e.g. an unavailable tool).
                for r in prompt.results() {
                    let body = r
                        .content
                        .iter()
                        .filter_map(|c| c.as_text())
                        .collect::<String>();
                    skipped.push(output(json!(r.call.to_string()), body, false));
                }
            }
            AgentRunStep::CallTools { .. } => skipped = cut_off,
        }
        ctx.tools += skipped.len() as u64;
    }
    app.workers.run(ting, |db| {
        let tx = db.transaction()?;
        job.check(&tx)?;
        let reg = app.db()?;
        job.authorize(&reg, ting)?;
        advance(&tx, job, &state.call, state.turn, ctx)?;
        let kind = if compact { "compaction" } else { "model" };
        record(
            &tx,
            &job.id,
            &state.call,
            kind,
            &json!({"message":msg,"usage":usage}),
        )?;
        for out in skipped {
            record(
                &tx,
                &job.id,
                &state.call,
                "tool",
                &json!({"output":out,"committed":[]}),
            )?;
        }
        tx.commit()?;
        Ok(())
    })
}

fn output(id: Value, body: String, ok: bool) -> Value {
    json!({"role":"tool","tool_call_id":id,"content":body,"is_error":!ok})
}

// Called inside the existing commit boundary. A rejected edit never leaves
// an accepted success in the saved agent, even after a process crash.
pub(super) fn answer(
    ctx: &mut Context,
    ticket: Option<PendingToolCall>,
    msg: &Value,
) -> Result<()> {
    let Some(agent) = ctx.agent.as_mut() else {
        ctx.messages.push(msg.clone());
        return Ok(());
    };
    let body = msg["content"].as_str().ok_or_else(unavailable)?;
    let answer = match ticket.ok_or_else(unavailable)? {
        PendingToolCall::Execute(c) if msg["tool_call_id"] == c.id().to_string() => {
            c.answer(if msg["is_error"] == true {
                ToolResult::failed(ToolExecutionError::other(body).with_model_feedback(body))
            } else {
                ToolResult::success(ToolOutput::text(body))
            })
        }
        PendingToolCall::Malformed(c) if msg["tool_call_id"] == c.id().to_string() => {
            c.answer(None)
        }
        _ => return Err(unavailable()),
    };
    agent.answer(answer).map_err(agent_error)
}

fn tool(
    app: &App,
    ting: &str,
    job: &Job,
    mut state: CallState,
    ticket: Option<PendingToolCall>,
    id: Value,
    script: std::result::Result<&str, String>,
) -> Result<()> {
    state.context.tools += 1;
    let script = match script {
        Err(why) => {
            return reject(
                app,
                ting,
                job,
                Boundary::Tool {
                    call: state.call,
                    turn: state.turn,
                    context: state.context,
                    ticket,
                    output: output(id, why, false),
                },
            );
        }
        Ok(script) => script,
    };
    let tree = runtime::snapshot(app, ting, job)?;
    job.check(&tree.db)?;
    let fs = Fs(Arc::new(Mutex::new(tree)));
    let response = shell::execute(&fs, script);
    let mut t = fs.0.lock().map_err(|_| unavailable())?;
    let mut ok = false;
    let output = match response {
        Ok(r) => {
            ok = r["exit_code"] == 0 && t.failed.is_none();
            r.to_string()
        }
        Err(e) if e.1 == "invalid_input" => e.2,
        Err(e) => return Err(e),
    };
    let stale = t.staged.keys().any(|p| {
        !virtual_path(p)
            && state
                .context
                .reads
                .get(p)
                .is_some_and(|old| Some(old) != t.observed.get(p))
    });
    let output = if stale {
        ok = false;
        "Article changed since last observation. Read it again before editing.".into()
    } else {
        output
    };
    // Context and edits publish together. For a failed command, discard its
    // overlay and record the failure as a model observation instead.
    let prior = state.context.reads.clone();
    if ok {
        for (p, v) in &t.observed {
            // A directory listing or stat may reveal a newer revision.
            // Only reading the file can refresh an existing edit guard.
            if !virtual_path(p)
                && (t.content_reads.contains(p) || !state.context.reads.contains_key(p))
            {
                state.context.reads.insert(p.clone(), *v);
            }
        }
        for p in t.staged.keys() {
            state.context.reads.remove(p);
        }
    }
    let mut body = output;
    if body.len() > 32768 {
        body.truncate(body.floor_char_boundary(32768));
        body.push_str("\n[truncated, request smaller portions]");
    }
    let msg = self::output(id.clone(), body, ok);
    let boundary = Boundary::Tool {
        call: state.call,
        turn: state.turn,
        context: state.context,
        ticket,
        output: msg,
    };
    if ok {
        t.boundary = Some(boundary);
        let attempted = json!({"attempted":t.staged.keys().collect::<Vec<_>>()});
        match t.commit(commit::Origin::Automation(job), attempted) {
            Ok(_) => return Ok(()),
            Err(e) if matches!(e.0, 400 | 403 | 409 | 422) && e.1 != "stale_run" => {
                let Some(Boundary::Tool {
                    call,
                    turn,
                    mut context,
                    ticket,
                    ..
                }) = t.boundary.take()
                else {
                    return Err(unavailable());
                };
                let msg = json!({"role":"tool","tool_call_id":id,"content":"Edit rejected. Check current files, permissions and structure before retrying.","is_error":true});
                context.reads = prior;
                return reject(
                    app,
                    ting,
                    job,
                    Boundary::Tool {
                        call,
                        turn,
                        context,
                        ticket,
                        output: msg,
                    },
                );
            }
            Err(e) => return Err(e),
        }
    }
    drop(t);
    reject(app, ting, job, boundary)
}
fn reject(app: &App, ting: &str, job: &Job, boundary: Boundary) -> Result<()> {
    app.workers.run(ting, |db| {
        let tx = db.transaction()?;
        job.check(&tx)?;
        let reg = app.db()?;
        job.authorize(&reg, ting)?;
        boundary.save(&tx, job, &json!({"committed":[]}))?;
        tx.commit()?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transcript() -> Vec<Arc<Message>> {
        vec![
            Message::system("instructions"),
            Message::user("mission"),
            Message::assistant("x".repeat(270_000)),
            Message::user("observations"),
        ]
        .into_iter()
        .map(Arc::new)
        .collect()
    }

    #[test]
    fn full_window_and_legacy_checkpoints() {
        let messages = transcript();
        assert!(should_compact(&messages, None, None));
        assert!(should_compact(&messages, None, Some(128_000)));
        assert!(!should_compact(&messages, None, Some(1_048_576)));
        assert!(!should_compact(&messages, None, Some(u64::MAX)));
        assert_eq!(turn_tokens(&json!({"input_tokens": 5})), None);
        assert_eq!(
            turn_tokens(&json!({"input_tokens":0,"output_tokens":1})),
            None
        );
    }

    #[test]
    fn measured_turn_survives_restart_and_counts_only_new_tool_results() {
        let mut ctx = Context::default();
        ctx.usage.insert("input_tokens".into(), 3_000_000);
        ctx.last_turn_tokens = turn_tokens(
            &json!({"input_tokens":799_000,"cached_input_tokens":780_000,"output_tokens":900}),
        );
        let restored: Context = serde_json::from_slice(&serde_json::to_vec(&ctx).unwrap()).unwrap();
        let mut messages = transcript();
        assert!(!should_compact(
            &messages,
            restored.last_turn_tokens,
            Some(1_000_000)
        ));
        messages.push(Arc::new(Message::user("x".repeat(220))));
        assert!(should_compact(
            &messages,
            restored.last_turn_tokens,
            Some(1_000_000)
        ));
        assert!(!should_compact(
            &messages,
            restored.last_turn_tokens,
            Some(1_048_576)
        ));
    }
}
