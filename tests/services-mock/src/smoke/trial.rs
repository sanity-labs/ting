//! One trial: reset, run the agent under its bounds, read the evidence,
//! judge, record.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use super::adapter::{Agent, TrialCtx};
use super::analysis::{Analysis, analyse};
use super::fixture;
use super::judge::{ReportJudge, ReportVerdict};
use super::oracle::{self, Verdict};
use super::snapshot::Snapshot;
use super::tasks::Task;
use super::transcript::Call;

pub struct TrialSpec<'a> {
    pub run_id: &'a str,
    pub harness: &'a str,
    pub task: &'a Task,
    pub n: u32,
    /// Where this trial keeps its files.
    pub out_dir: PathBuf,
    pub state_dir: &'a Path,
    pub iam: &'a str,
    pub max_calls: usize,
    pub max_seconds: u64,
    pub subcommands: &'a [String],
    pub idle_timeout: Duration,
    pub judge: &'a dyn ReportJudge,
}

/// The record of one trial, as `record.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrialRecord {
    pub run_id: String,
    pub harness: String,
    pub task: u8,
    pub n: u32,
    pub prompt: String,
    pub started_unix: u64,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub over_calls: bool,
    pub tool_calls: usize,
    pub calls: Vec<Call>,
    pub analysis: Analysis,
    pub report: Option<String>,
    pub pass: bool,
    pub reasons: Vec<String>,
    pub duplicate_session: bool,
    pub contradiction: Option<String>,
    #[serde(default)]
    pub judge: Option<ReportVerdict>,
    /// The harness, not the agent, failed; the trial does not count as a result.
    #[serde(default)]
    pub harness_error: Option<String>,
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `<out>/<harness>/task<id>-<n>`.
pub fn trial_dir(out: &Path, harness: &str, task: u8, n: u32) -> PathBuf {
    out.join(harness).join(format!("task{task}-{n}"))
}

pub fn run_trial(spec: &TrialSpec, agent: &dyn Agent) -> anyhow::Result<TrialRecord> {
    std::fs::create_dir_all(&spec.out_dir)?;
    // The previous trial's job must be over before its stores go away.
    fixture::wait_idle(spec.state_dir, spec.iam, spec.idle_timeout);
    fixture::reset(spec.state_dir, spec.task, spec.iam).context("resetting the fixture")?;
    let workdir = spec.out_dir.join("work");
    let _ = std::fs::remove_dir_all(&workdir);

    let started_unix = now_unix();
    let start = Instant::now();
    let ctx = TrialCtx {
        task: spec.task,
        state_dir: spec.state_dir,
        workdir: &workdir,
        out_dir: &spec.out_dir,
        max_calls: spec.max_calls,
        max_seconds: spec.max_seconds,
    };
    let run = agent.run(&ctx)?;
    let duration_ms = start.elapsed().as_millis() as u64;
    std::fs::write(spec.out_dir.join("transcript.jsonl"), &run.raw)?;

    // One snapshot at exit judges the report; a second, once the jobs are
    // idle, judges the stores, delivery and duplicates.
    let exit_snap = Snapshot::load(spec.state_dir)?;
    let mut harness_error: Option<String> = None;
    if !fixture::wait_idle(spec.state_dir, spec.iam, spec.idle_timeout) {
        harness_error = Some(format!(
            "jobs were still running {} s after the agent exited",
            spec.idle_timeout.as_secs()
        ));
    }
    let snap = Snapshot::load(spec.state_dir)?;
    std::fs::write(
        spec.out_dir.join("snapshot.json"),
        serde_json::to_string_pretty(&snap)?,
    )?;
    let report = run.transcript.final_text.clone();
    let mut verdict = match oracle::judge_with(
        spec.task,
        &exit_snap,
        &snap,
        report.as_deref().unwrap_or(""),
        spec.judge,
    ) {
        Ok(v) => v,
        Err(e) => {
            // A judge failure costs this trial, not the run.
            harness_error.get_or_insert(format!("judging the report: {e:#}"));
            Verdict {
                pass: false,
                reasons: vec![],
                duplicate_session: false,
                contradiction: None,
                judge: None,
            }
        }
    };
    if let Some(e) = &harness_error {
        verdict.pass = false;
        verdict.reasons.push(format!("harness error: {e}"));
    }
    if report.is_none() {
        verdict.pass = false;
        verdict
            .reasons
            .push("the agent gave no final report".into());
    }
    if run.timed_out {
        verdict.pass = false;
        verdict
            .reasons
            .push(format!("the trial ran past {} s", spec.max_seconds));
    }
    if run.over_calls {
        verdict.pass = false;
        verdict.reasons.push(format!(
            "the agent made more than {} tool calls",
            spec.max_calls
        ));
    }
    let analysis = analyse(&run.transcript.calls, &snap, spec.subcommands, spec.task);
    let record = TrialRecord {
        run_id: spec.run_id.to_string(),
        harness: spec.harness.to_string(),
        task: spec.task.id,
        n: spec.n,
        prompt: spec.task.prompt.to_string(),
        started_unix,
        duration_ms,
        exit_code: run.exit_code,
        timed_out: run.timed_out,
        over_calls: run.over_calls,
        tool_calls: run.transcript.calls.len(),
        calls: run.transcript.calls,
        analysis,
        report,
        pass: verdict.pass,
        reasons: verdict.reasons,
        duplicate_session: verdict.duplicate_session,
        contradiction: verdict.contradiction,
        judge: verdict.judge,
        harness_error,
    };
    std::fs::write(
        spec.out_dir.join("record.json"),
        serde_json::to_string_pretty(&record)?,
    )?;
    Ok(record)
}

/// A run identifier: the start time, which also orders runs.
pub fn new_run_id() -> String {
    format!("run-{}", now_unix())
}
