//! Origin half of lazy feed delivery for a visiting member. The home owns
//! checkpoints, copies and cursors; nothing here writes a guest feed.
use super::*;
use router::source::Request;
use service::TingCall;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Tasks {
    history: String,
    full: bool,
    bounded: bool,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Op {
    /// One bounded page for the admitted member.
    Scan {
        request: Request,
        #[serde(default)]
        large: bool,
    },
    /// Live task state for a brief or status. Priority facts travel frozen
    /// with each materialized copy instead.
    Brief { tasks: Tasks },
}

pub(super) fn receive(app: &App, call: &TingCall, op: Value) -> Result {
    let op: Op = serde_json::from_value(op).map_err(|_| invalid("Invalid delivery operation"))?;
    match op {
        Op::Scan { request, large } => {
            if large && request.window.budget.rows != 1 {
                return Err(invalid("Large scan requires a single-copy window"));
            }
            let page = call.scan(app, &request)?;
            serde_json::to_value(page).map_err(|_| unavailable())
        }
        Op::Brief { tasks: t } => Ok(json!(router::brief::origin_tasks(
            app, call, &t.history, t.full, t.bounded
        )?)),
    }
}
