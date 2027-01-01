//! One admission, one model turn or one tool receipt. The next admission can
//! reconstruct the entire mission from the saved context after a restart.
use super::*;
use vfs::Fs;

fn request(route: &Route, messages: &[Value]) -> Result {
    tokio::runtime::Handle::current().block_on(models::chat::turn(route, messages))
}

// Rig reports the full input (including cached tokens) and output (including
// reasoning). Only subsequent tool results still need estimating. A provider
// may omit usage, and older checkpoints have no measurement.
fn turn_tokens(usage: &Value) -> Option<u64> {
    let input = usage["input_tokens"].as_u64()?;
    let output = usage["output_tokens"].as_u64()?;
    (input > 0 && output > 0).then(|| input.saturating_add(output))
}

fn should_compact(ctx: &Context, window: Option<u64>) -> bool {
    if ctx.messages.len() <= 2 {
        return false;
    }
    // Leave a fifth of the configured window for the reply and checkpoint.
    let window = window.unwrap_or(32_000);
    let target = window - window / 5;
    let mut tokens = ctx.last_turn_tokens.unwrap_or_default();
    for row in ctx.messages.iter().rev() {
        if ctx.last_turn_tokens.is_some() && row["role"] != "tool" {
            break;
        }
        // Conservative fallback when the provider tokenizer is unavailable.
        tokens = tokens.saturating_add((row.to_string().len() as u64).div_ceil(2));
    }
    tokens >= target
}

pub(super) fn step(app: &App, ting: &str, job: &Job, mut state: CallState) -> Result<()> {
    if !state.context.pending.is_empty() {
        return tool(app, ting, job, state);
    }
    let ctx = &mut state.context;
    let compact = should_compact(ctx, state.route.context_length);
    let mut turn = if compact {
        let mut transcript = ctx.messages.clone();
        transcript.push(json!({"role":"user","content":"Checkpoint this unfinished mission now. Return only a concise summary of coverage, source IDs, committed changes, conflicts and next steps. Do not call tools."}));
        request(&state.route, &transcript)?
    } else {
        request(&state.route, &ctx.messages)?
    };
    ctx.turns += 1;
    if let Some(usage) = turn["usage"].as_object() {
        for (k, v) in usage {
            if let Some(count) = v.as_u64() {
                let total = ctx.usage.entry(k.clone()).or_default();
                *total = total.saturating_add(count);
            }
        }
    }
    let mut msg = turn["message"].take();
    let calls = msg["tool_calls"].as_array().cloned().unwrap_or_default();
    let text = msg["content"].as_str().unwrap_or_default().to_owned();
    if compact {
        if !calls.is_empty() || text.trim().is_empty() {
            return Err(invalid("Expected a compaction summary"));
        }
        let bytes: usize = ctx.messages.iter().map(|m| m.to_string().len()).sum();
        ctx.messages.truncate(2);
        ctx.last_turn_tokens = None;
        ctx.messages.push(json!({"role":"user","content":format!("Continue your mission using this summary of earlier work. Verify it against the ting.\n{text}")}));
        ctx.compacted += 1;
        if ctx
            .messages
            .iter()
            .map(|m| m.to_string().len())
            .sum::<usize>()
            >= bytes
        {
            return Err(invalid("Summary did not reduce context size"));
        }
    } else if calls.is_empty() {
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
    } else {
        ctx.last_turn_tokens = turn_tokens(&turn["usage"]);
        ctx.pending = calls;
        ctx.messages.push(msg.clone());
    }
    if let Some(m) = msg.as_object_mut() {
        m.remove("_rig");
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
            &json!({"message":msg,"usage":turn["usage"]}),
        )?;
        tx.commit()?;
        Ok(())
    })
}

fn tool(app: &App, ting: &str, job: &Job, mut state: CallState) -> Result<()> {
    state.context.tools += 1;
    let call = state.context.pending.remove(0);
    let args = decode(
        call["function"]["arguments"]
            .as_str()
            .ok_or_else(unavailable)?,
    )?;
    let script = args["script"]
        .as_str()
        .ok_or_else(|| invalid("Missing tool script"))?;
    check_text(script, 128 * 1024, "Tool script")?;
    let tree = runtime::snapshot(app, ting, job)?;
    job.check(&tree.db)?;
    let fs = Fs(Arc::new(Mutex::new(tree)));
    let mut bash = shell::interpreter(&fs);
    let response = tokio::runtime::Handle::current().block_on(bash.exec(script));
    let mut t = fs.0.lock().map_err(|_| unavailable())?;
    let mut ok = false;
    let output = match response {
        Ok(r) if r.stdout_truncated || r.stderr_truncated => {
            "Output limit exceeded. Narrow the command.".into()
        }
        Ok(r) => {
            ok = r.exit_code == 0 && t.failed.is_none();
            json!({"exit_code":r.exit_code,"stdout":r.stdout.to_string(),"stderr":r.stderr.to_string(),"error":t.failed}).to_string()
        }
        Err(_) => "Shell execution failed".into(),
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
    let msg = json!({"role":"tool","tool_call_id":call["id"],"content":body,"is_error":!ok});
    state.context.messages.push(msg.clone());
    let boundary = Boundary::Tool {
        call: state.call,
        turn: state.turn,
        context: state.context,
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
                    ..
                }) = t.boundary.take()
                else {
                    return Err(unavailable());
                };
                let msg = json!({"role":"tool","tool_call_id":call_id(&context),"content":"Edit rejected. Check current files, permissions and structure before retrying.","is_error":true});
                context.reads = prior;
                context.messages.pop();
                context.messages.push(msg.clone());
                return reject(
                    app,
                    ting,
                    job,
                    Boundary::Tool {
                        call,
                        turn,
                        context,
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
fn call_id(ctx: &Context) -> Value {
    ctx.messages
        .last()
        .map(|m| m["tool_call_id"].clone())
        .unwrap_or_default()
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

    fn transcript() -> Context {
        Context {
            messages: vec![
                json!({"role":"system","content":"instructions"}),
                json!({"role":"user","content":"mission"}),
                json!({"role":"assistant","content":"x".repeat(270_000)}),
                json!({"role":"tool","content":"observations"}),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn full_window_and_legacy_checkpoints() {
        let json = serde_json::to_value(transcript()).unwrap();
        assert!(json.get("last_turn_tokens").is_none());
        let ctx: Context = serde_json::from_value(json).unwrap();
        assert!(should_compact(&ctx, None));
        assert!(should_compact(&ctx, Some(128_000)));
        assert!(!should_compact(&ctx, Some(1_048_576)));
        assert!(!should_compact(&ctx, Some(u64::MAX)));
        assert_eq!(turn_tokens(&json!({"input_tokens": 5})), None);
        assert_eq!(
            turn_tokens(&json!({"input_tokens":0,"output_tokens":1})),
            None
        );
    }

    #[test]
    fn measured_turn_survives_restart_and_counts_only_new_tool_results() {
        let mut ctx = transcript();
        ctx.usage.insert("input_tokens".into(), 3_000_000);
        ctx.last_turn_tokens = turn_tokens(&json!({
            "input_tokens": 799_000, "cached_input_tokens": 780_000, "output_tokens": 900
        }));
        let mut restored: Context =
            serde_json::from_slice(&serde_json::to_vec(&ctx).unwrap()).unwrap();
        assert!(!should_compact(&restored, Some(1_000_000)));
        restored
            .messages
            .push(json!({"role":"tool","content":"x".repeat(220)}));
        assert!(should_compact(&restored, Some(1_000_000)));
        assert!(!should_compact(&restored, Some(1_048_576)));
    }
}
