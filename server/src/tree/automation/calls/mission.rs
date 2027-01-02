//! Rig owns turn progression and tool pairing. Ting admits one model request
//! or one tool at a time, checkpointing each answer with its effects.
use super::*;
use models::chat;
use rig_agent::run::{
    AgentRun, AgentRunStep, InvalidToolCallAction, ModelTurn, ModelTurnOutcome, PendingToolCall,
    RunSpec, TurnPolicy, prepare_request,
};
use rig_core::{
    completion::{CompletionRequest, CompletionResponse, Message, ToolDefinition},
    message::ToolCall,
    tool::{ToolExecutionError, ToolOutput, ToolResult, feedback},
};
use vfs::Fs;

pub(super) fn agent_error(_: rig_agent::run::PromptError) -> Error {
    invalid("Invalid agent turn or checkpoint")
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
pub(super) fn resume(mut messages: Vec<Message>) -> Result<Box<AgentRun>> {
    let prompt = messages.pop().ok_or_else(unavailable)?;
    Ok(Box::new(
        AgentRun::new(prompt)
            .with_history(messages)
            .max_turns(usize::MAX),
    ))
}

pub(super) fn prepare(
    ctx: &Context,
    route: &Route,
    call: &str,
    history: &[Arc<Message>],
    prompt: Message,
    tools: Vec<Arc<ToolDefinition>>,
) -> Result<(CompletionRequest, TurnPolicy, Option<memory::Plan>)> {
    let prepared = prepare_request(
        &RunSpec::new(),
        &Default::default(),
        prompt,
        history,
        tools,
        None,
        None,
    )
    .map_err(|_| invalid("Cannot prepare agent request"))?;
    let plan = memory::plan(ctx, route, &prepared.request)?;
    let req = match &plan {
        Some(plan) => plan.request(route)?,
        None => chat::cached(route, prepared.request, call),
    };
    Ok((req, prepared.policy, plan))
}

// Both foreground answers and durable custodians use Rig's turn pairing,
// context compaction and usage accounting. Only custodians persist receipts.
pub(super) fn accept(
    ctx: &mut Context,
    response: CompletionResponse,
    policy: TurnPolicy,
    plan: Option<memory::Plan>,
    names: &[&str],
) -> Result<(Option<String>, Vec<Value>)> {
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
    let mut skipped = Vec::new();
    if let Some(plan) = plan {
        if let Some(messages) = plan.apply(&response)? {
            ctx.agent = Some(resume(messages)?);
            ctx.last_turn_tokens = None;
            ctx.compacted += 1;
        } else {
            // Rig can reissue the pending step. Keep the more compact
            // original transcript and reassess after the next model turn.
            ctx.skip_compaction = true;
        }
    } else {
        ctx.skip_compaction = false;
        ctx.last_turn_tokens = response.usage.context_tokens().filter(|n| *n > 0);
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
        let mut turn = ModelTurn::from_response(response, policy);
        // The typed message preserves provider metadata. Do not persist raw HTTP payloads.
        turn.raw = Value::Null;
        let mut outcome = agent.model_response(turn).map_err(agent_error)?;
        while let ModelTurnOutcome::NeedsResolution(bad) = outcome {
            let why = feedback::unknown_tool_feedback(&bad.tool_name, names.iter().copied());
            outcome = agent
                .resolve_invalid_tool_call(InvalidToolCallAction::skip(why))
                .map_err(agent_error)?;
        }
        match agent.next_step().map_err(agent_error)? {
            AgentRunStep::Done(report) => {
                let text = report.output();
                return Ok((Some(text), skipped));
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
    Ok((None, skipped))
}

// Validate against this mission's advertised schema. Both expose exec,
// with different arguments and authority.
pub(super) fn tool_input<'a>(
    ticket: &'a PendingToolCall,
    tools: &[Arc<ToolDefinition>],
) -> Result<(Value, std::result::Result<&'a ToolCall, String>)> {
    match ticket {
        PendingToolCall::Malformed(c) => Ok((
            json!(c.id().to_string()),
            Err(feedback::invalid_arguments_feedback(
                c.name().as_str(),
                c.raw_arguments(),
            )),
        )),
        PendingToolCall::Execute(c) => {
            let def = tools
                .iter()
                .find(|d| &d.name == c.name())
                .ok_or_else(unavailable)?;
            let tool = c.tool_call();
            let input = match feedback::arguments_refusal(&def.parameters, tool) {
                Some(why) => Err(why),
                None => Ok(tool),
            };
            Ok((json!(c.id().to_string()), input))
        }
        _ => Err(unavailable()),
    }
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
            return tool(
                app,
                ting,
                job,
                state,
                None,
                call["id"].clone(),
                Ok((script, chat::EXEC_PREVIEW_BYTES)),
            );
        }
        ctx.agent = Some(resume(chat::legacy_history(&ctx.messages)?)?);
        ctx.messages.clear();
    }
    let agent = ctx.agent.as_mut().ok_or_else(unavailable)?;
    let (history, prompt) = match agent.next_step().map_err(agent_error)? {
        AgentRunStep::CallTools { calls } => {
            let call = calls.first().ok_or_else(unavailable)?;
            let (id, input) = tool_input(call, &[Arc::new(chat::exec())])?;
            let script = match input {
                Ok(tool) => Ok((
                    tool.function.arguments["script"]
                        .as_str()
                        .ok_or_else(unavailable)?,
                    preview_bytes(tool),
                )),
                Err(why) => Err(why),
            };
            return tool(app, ting, job, state, Some(call.clone()), id, script);
        }
        AgentRunStep::CallModel {
            history, prompt, ..
        } => (history, prompt),
        AgentRunStep::Done(_) => return Err(unavailable()),
    };
    let (req, policy, plan) = prepare(
        &state.context,
        &state.route,
        &state.call,
        &history,
        (*prompt).clone(),
        vec![Arc::new(chat::exec())],
    )?;
    let mut kind = if plan.is_some() {
        "compaction"
    } else {
        "model"
    };
    let Some(response) = infer(
        app,
        ting,
        job,
        &state,
        kind,
        chat::turn(&state.route, req, state.retries),
    )?
    else {
        return Ok(());
    };
    let ctx = &mut state.context;
    let msg = chat::visible(&response);
    let usage = json!(response.usage);
    let (report, skipped) = accept(ctx, response, policy, plan, &["exec"])?;
    if ctx.skip_compaction {
        kind = "compaction_skipped";
    }
    if let Some(text) = report {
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
    app.workers.run(ting, |db| {
        let tx = db.transaction()?;
        job.check(&tx)?;
        let reg = app.db()?;
        job.authorize(&reg, ting)?;
        advance(&tx, job, &state.call, state.turn, ctx)?;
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

pub(super) fn output(id: Value, body: String, ok: bool) -> Value {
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

// Rig validates the bounded integer before dispatch, including whole JSON
// numbers such as 65536.0. The limit belongs only to the current ticket.
pub(super) fn preview_bytes(tool: &ToolCall) -> usize {
    tool.function
        .arguments
        .get("max_output_bytes")
        .and_then(Value::as_f64)
        .map_or(chat::EXEC_PREVIEW_BYTES, |v| v as usize)
}

// Bound individual streams before serializing. A noisy stdout must not hide
// stderr, the exit status or the reason a successful command rolled back.
pub(super) fn observation(mut result: Value, ok: bool, mut budget: usize) -> String {
    if !ok {
        result["rolled_back"] = json!(true);
    }
    let streams = ["error", "stderr", "stdout"];
    for (i, key) in streams.iter().copied().enumerate() {
        // Reserve up to half for later streams, but show any result that fits.
        let remaining: usize = streams[i + 1..]
            .iter()
            .filter_map(|k| result[*k].as_str())
            .map(str::len)
            .sum();
        let limit = budget - remaining.min(budget / 2);
        if let Some(Value::String(text)) = result.get_mut(key) {
            if text.len() > limit {
                // These are output lines, not source line numbers. A pipeline
                // may combine several files or end in the middle of a line.
                let total_bytes = text.len();
                let total_lines = text.lines().count();
                text.truncate(text.floor_char_boundary(limit));
                let shown_bytes = text.len();
                let complete_lines = text.matches('\n').count();
                text.push_str("\n[truncated]");
                budget -= shown_bytes;
                result["truncated"][key] = json!({
                    "shown_bytes": shown_bytes, "total_bytes": total_bytes,
                    "complete_lines": complete_lines, "total_lines": total_lines,
                });
            } else {
                budget -= text.len();
            }
        }
    }
    result.to_string()
}

fn tool(
    app: &App,
    ting: &str,
    job: &Job,
    mut state: CallState,
    ticket: Option<PendingToolCall>,
    id: Value,
    script: std::result::Result<(&str, usize), String>,
) -> Result<()> {
    state.context.tools += 1;
    // A read-only decide pipeline may have been interrupted inside exec.
    // The command belongs to Rig. Return control instead of rerunning it.
    let script = if state.inflight {
        Err("Decision interrupted before its reply was saved. No edits committed. Inspect the current evidence before deciding whether to retry.".to_owned())
    } else {
        script
    };
    let (script, preview) = match script {
        Err(why) => {
            return save_observation(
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
    let mut tree = runtime::snapshot(app, ting, job)?;
    job.check(&tree.db)?;
    // The durable call carries the restriction across turns, restarts and compaction.
    tree.readonly |= state.request["read_only"] == true;
    let fs = Fs(Arc::new(Mutex::new(tree)));
    let response = shell::execute(&fs, script, shell::Caller::Custodian, |t, first| {
        job.check(&t.db)?;
        job.authorize(&*app.db()?, ting)?;
        if first {
            mark_inflight(app, ting, job, &state.call, state.turn)?;
        }
        Ok(())
    });
    let mut t = fs.0.lock().map_err(|_| unavailable())?;
    // For read-only missions and async exec, only the receipt can commit. Check for any persistent
    // effect even if the shell masked a failed write.
    if t.readonly {
        policy::require(t.actions.is_empty() && t.staged.keys().all(|p| virtual_path(p)))?;
    }
    let mut ok = false;
    let mut result = match response {
        Ok(r) => {
            ok = r["exit_code"] == 0 && t.failed.is_none();
            r
        }
        Err(e) if (400..500).contains(&e.0) && e.1 != "stale_run" => {
            json!({"error":e.2,"rolled_back":true})
        }
        Err(e) => return Err(e),
    };
    if let Some(block) = &t.async_shell {
        result["decision"] = block.metrics.clone();
    }
    let stale = t.staged.keys().find(|&p| {
        !virtual_path(p)
            && state
                .context
                .reads
                .get(p)
                .is_some_and(|old| Some(old) != t.observed.get(p))
    });
    if let Some(path) = stale {
        ok = false;
        result["error"] = json!(format!(
            "Article changed since last observation at {path}. Read it again before editing."
        ));
    }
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
    // Only the successful atomic boundary can publish this observation.
    // Keep the original result for the rollback path below.
    let mut observed = result.clone();
    if ok {
        let paths = t.staged.iter().filter(|(p, _)| !virtual_path(p));
        let count = paths.clone().count();
        if count > 0 || !t.actions.is_empty() {
            let mut effects = json!({"paths":count,"actions":t.actions.len()});
            if observed["stderr"].as_str().is_some_and(|s| !s.is_empty()) {
                effects["warning"] =
                    json!("Committed with diagnostics. Inspect stderr and verify saved content.");
            }
            for (path, node) in paths {
                if node
                    .as_ref()
                    .and_then(|n| n.file.as_ref())
                    .is_some_and(|f| f.size == 0)
                    && t.original(path)?
                        .and_then(|n| n.file)
                        .is_some_and(|f| f.size > 0)
                {
                    effects["warning"] = json!(format!(
                        "Previously nonempty file is now empty at {path}. Check stderr and verify immediately."
                    ));
                    break;
                }
            }
            observed["committed"] = effects;
        }
    }
    let msg = output(id.clone(), observation(observed, ok, preview), ok);
    let boundary = Boundary::Tool {
        call: state.call,
        turn: state.turn,
        context: state.context,
        ticket,
        output: msg,
    };
    if ok && !t.readonly {
        t.boundary = Some(boundary);
        let attempted = json!({"attempted":t.staged.keys().collect::<Vec<_>>()});
        match t.commit(commit::Origin::Automation(job), attempted) {
            Ok(_) => return Ok(()),
            Err(e) if matches!(e.0, 400 | 403 | 404 | 409 | 413 | 422) && e.1 != "stale_run" => {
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
                result["error"] = json!(format!("Edit rejected ({}): {}", e.1, e.2));
                let msg = output(id, observation(result, false, preview), false);
                context.reads = prior;
                return save_observation(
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
    save_observation(app, ting, job, boundary)
}
fn save_observation(app: &App, ting: &str, job: &Job, boundary: Boundary) -> Result<()> {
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

    #[test]
    fn output_preview_counts_complete_lines_and_preserves_utf8() {
        let limit = chat::EXEC_PREVIEW_BYTES;
        let exact = json!({"stdout":"a".repeat(limit)});
        let read = |value| serde_json::from_str::<Value>(&observation(value, true, limit)).unwrap();
        assert_eq!(read(exact.clone()), exact);

        let diagnostic = json!({"stderr":"e".repeat(limit - 1), "stdout":"x"});
        assert_eq!(read(diagnostic.clone()), diagnostic);

        let prefix = format!("one\ntwo\n{}", "x".repeat(limit - 9));
        let result = read(json!({"stdout":format!("{prefix}🪟\nlast")}));
        assert_eq!(
            result["truncated"]["stdout"],
            json!({
                "complete_lines":2, "total_lines":4, "shown_bytes":limit-1, "total_bytes":limit+8,
            })
        );
        assert!(result["stdout"].as_str().unwrap().starts_with(&prefix));

        let both = read(json!({"stderr":"e".repeat(limit), "stdout":"out\n".repeat(limit)}));
        for stream in ["stderr", "stdout"] {
            assert!(both["truncated"][stream]["shown_bytes"].as_u64().unwrap() > 0);
        }
        assert_eq!(both["truncated"]["stdout"]["total_lines"], limit);
    }
}
