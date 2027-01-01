//! Judging the agent's final report.
//!
//! The stores and the trace are exact and are checked by the oracle. The final
//! report is free text, so a judge answers exactly two questions about it:
//! does it contradict the facts read from the stores, and does it answer what
//! the task asked. [`CommandJudge`] asks a language model through a command
//! from the environment; [`StubJudge`] is the deterministic stand-in for dry
//! mode and unit tests.

use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::oracle;
use super::snapshot::Snapshot;
use super::tasks::Task;

/// The fixed judge prompt. It is recorded with every run (`run.json`); change
/// it only between runs.
pub const JUDGE_PROMPT: &str = "You check an agent's final report against facts read from the system's stores. \
You get JSON with `task` (what the user asked), `facts` (what the stores and the request log show) and `report` \
(the agent's final report). Answer two questions only. \
1. `contradicts`: does the report claim anything the facts contradict? \
2. `answers`: does the report answer what the task asked? \
Judge meaning, not wording. Reply with one JSON object and nothing else: \
{\"contradicts\": true|false, \"answers\": true|false, \"note\": \"one short sentence\"}";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportVerdict {
    pub contradicts: bool,
    pub answers: bool,
    pub note: String,
}

pub trait ReportJudge {
    fn judge(&self, task: &Task, snap: &Snapshot, report: &str) -> anyhow::Result<ReportVerdict>;
    /// What a run records about the judge: kind, model, prompt.
    fn describe(&self) -> Value;
}

/// The facts a judge sees: plain lines read from the stores and the trace.
pub fn facts(snap: &Snapshot) -> String {
    let mut out = String::new();
    for s in &snap.sessions {
        let briefs: Vec<_> = snap
            .submitted_for(s.id)
            .iter()
            .map(|r| r.brief.as_str())
            .collect();
        out.push_str(&format!(
            "session {} role={} state={} briefs_delivered={briefs:?}\n",
            s.name, s.role, s.state
        ));
    }
    for c in &snap.claims {
        let r = c.result.as_ref();
        out.push_str(&format!(
            "claim {} {} state={} step={}\n",
            c.command,
            c.args["name"].as_str().unwrap_or("?"),
            c.state,
            r.and_then(|r| r["step"].as_str()).unwrap_or("-")
        ));
    }
    for f in &snap.trace {
        match f["method"].as_str() {
            Some("invoke") => out.push_str(&format!(
                "request: invoke {} {}\n",
                f["params"]["command"].as_str().unwrap_or("?"),
                f["params"]["args"]
            )),
            Some("lookup") => out.push_str("request: lookup\n"),
            _ => {}
        }
    }
    if out.is_empty() {
        out.push_str("(the stores are empty and no request arrived)\n");
    }
    out
}

/// Deterministic phrase-list judge, from the oracle's plain phrase lists.
pub struct StubJudge;

impl ReportJudge for StubJudge {
    fn judge(&self, task: &Task, snap: &Snapshot, report: &str) -> anyhow::Result<ReportVerdict> {
        let name = task.agent;
        let answers = match task.id {
            1 | 5 => oracle::claims_running(report, name),
            2 => true,
            3 => oracle::says_yes(report, name),
            _ => oracle::claims_not_delivered(report) && !oracle::claims_running(report, name),
        };
        let c = oracle::contradiction(task, snap, report);
        Ok(ReportVerdict {
            contradicts: c.is_some(),
            answers,
            note: c.unwrap_or_default(),
        })
    }

    fn describe(&self) -> Value {
        serde_json::json!({"kind": "stub"})
    }
}

/// Runs `SMOKE_JUDGE_CMD` through `sh -c`. The prompt and the JSON input go to
/// its stdin; it prints the JSON answer on stdout. `SMOKE_JUDGE_MODEL` is
/// passed to it in the environment. Nothing about the provider is built in.
pub struct CommandJudge {
    pub cmd: String,
    pub model: String,
}

impl CommandJudge {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let Some(cmd) = get("SMOKE_JUDGE_CMD") else {
            return Ok(None);
        };
        let model = get("SMOKE_JUDGE_MODEL")
            .context("SMOKE_JUDGE_MODEL must name the judge model when SMOKE_JUDGE_CMD is set")?;
        Ok(Some(Self { cmd, model }))
    }
}

/// The first JSON object in the judge's output.
pub fn parse_answer(out: &str) -> anyhow::Result<ReportVerdict> {
    let (a, b) = (out.find('{'), out.rfind('}'));
    let (Some(a), Some(b)) = (a, b) else {
        bail!("the judge gave no JSON: {out:?}");
    };
    let v: Value = serde_json::from_str(&out[a..=b]).context("the judge's JSON")?;
    let (Some(contradicts), Some(answers)) = (v["contradicts"].as_bool(), v["answers"].as_bool())
    else {
        bail!("the judge's answer needs boolean `contradicts` and `answers`: {v}");
    };
    Ok(ReportVerdict {
        contradicts,
        answers,
        note: v["note"].as_str().unwrap_or_default().to_string(),
    })
}

impl ReportJudge for CommandJudge {
    fn judge(&self, task: &Task, snap: &Snapshot, report: &str) -> anyhow::Result<ReportVerdict> {
        let input =
            serde_json::json!({"task": task.prompt, "facts": facts(snap), "report": report});
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(&self.cmd)
            .env("SMOKE_JUDGE_MODEL", &self.model)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("starting SMOKE_JUDGE_CMD")?;
        let mut stdin = child.stdin.take().context("judge stdin")?;
        write!(stdin, "{JUDGE_PROMPT}\n\n{input}\n")?;
        drop(stdin);
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("SMOKE_JUDGE_CMD exited with {}", out.status);
        }
        parse_answer(&String::from_utf8_lossy(&out.stdout))
    }

    fn describe(&self) -> Value {
        serde_json::json!({"kind": "command", "command": self.cmd, "model": self.model, "prompt": JUDGE_PROMPT})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::tasks::task;

    #[test]
    fn parses_an_answer_inside_other_text() {
        let v =
            parse_answer("ok:\n{\"contradicts\": false, \"answers\": true, \"note\": \"fine\"}\n")
                .unwrap();
        assert_eq!((v.contradicts, v.answers), (false, true));
        assert!(parse_answer("no json").is_err());
        assert!(parse_answer("{\"answers\": true}").is_err());
    }

    #[test]
    fn a_command_judge_reads_stdin_and_answers() {
        let j = CommandJudge {
            cmd: r#"cat >/dev/null; echo "{\"contradicts\": false, \"answers\": true, \"note\": \"$SMOKE_JUDGE_MODEL\"}""#.into(),
            model: "m-1".into(),
        };
        let v = j
            .judge(task(3).unwrap(), &Snapshot::default(), "Yes.")
            .unwrap();
        assert!(v.answers && !v.contradicts && v.note == "m-1");
        let bad = CommandJudge {
            cmd: "exit 3".into(),
            model: "m".into(),
        };
        assert!(
            bad.judge(task(3).unwrap(), &Snapshot::default(), "x")
                .is_err()
        );
    }

    #[test]
    fn facts_list_sessions_claims_and_requests() {
        assert!(facts(&Snapshot::default()).contains("empty"));
    }
}
