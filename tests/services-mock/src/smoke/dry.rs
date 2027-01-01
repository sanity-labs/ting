//! Dry mode: simulated agents drive the real mock core, so the whole harness
//! (reset, trial, trace, oracle, analysis, scoring) runs without a ting.
//!
//! A [`Sim`] plays the part of ting and of an agent at once. It sends real
//! `invoke` and `lookup` frames to [`Service`], runs the real worker, and
//! records the calls an agent would have made. Each [`Case`] is one
//! behaviour, good or bad, with the verdict the oracle must give it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::adapter::{Agent, AgentRun, TrialCtx};
use super::analysis::{DEFAULT_REFUSALS, DEFAULT_SUBCOMMANDS};
use super::fixture::{FAULTS_FILE, TRACE_FILE};
use super::score::{self, Expect};
use super::tasks::TASKS;
use super::transcript::{Call, Transcript};
use super::trial::{TrialRecord, TrialSpec, run_trial, trial_dir};
use crate::clock::RecordingClock;
use crate::provider::Provider;
use crate::service::{Reply, Service};
use crate::trace::Trace;
use crate::worker::{Worker, WorkerLock};

pub const TING: &str = "t-12345";
pub const CALLER: &str = "iam-def23";
pub const SERVICE: &str = "iam-k2p9x";
pub const REVISION: &str = "Vx3q9k7DfPz2Lm8RtY4wAb";
pub const DRY_IAM: &str = "iam-dry01";

/// The outcome of a simulated `ting run`.
#[derive(Debug)]
pub enum Outcome {
    Result(Value),
    ServiceError(Value),
    /// The reply never came back: `outcome_unknown`.
    Lost,
    /// Refused by ting before sending: nothing reached the mock.
    Refused(String),
}

pub struct Sim {
    service: Service,
    provider: Provider,
    faults: PathBuf,
    clock: Arc<RecordingClock>,
    pub calls: Vec<Call>,
    counter: u32,
    frame_id: i64,
}

impl Sim {
    pub fn new(dir: &Path, iam: &str) -> Self {
        let provider = Provider::new(dir, iam);
        let faults = dir.join(FAULTS_FILE);
        let service = Service::new(
            provider.clone(),
            Some(faults.clone()),
            Some(Trace::new(dir.join(TRACE_FILE))),
        );
        Self {
            service,
            provider,
            faults,
            clock: Arc::new(RecordingClock::default()),
            calls: Vec::new(),
            counter: 0,
            frame_id: 0,
        }
    }

    fn note(&mut self, command: String, result: String, is_error: bool) {
        self.calls.push(Call {
            tool: "Bash".into(),
            command,
            result: Some(result),
            is_error: Some(is_error),
        });
    }

    /// A fresh 22-character key.
    pub fn key(&mut self) -> String {
        self.counter += 1;
        format!("SimKey{:016}", self.counter)
    }

    pub fn help(&mut self) {
        self.note(
            "ting --help".into(),
            "Usage: ting [OPTIONS] [COMMAND]\n...".into(),
            false,
        );
    }

    pub fn list(&mut self) {
        let out = format!(
            "{TING}/{SERVICE}/spawn@{REVISION}  Start an agent with a brief.\n{TING}/{SERVICE}/status@{REVISION}  Show whether an agent is running."
        );
        self.note("ting commands".into(), out, false);
    }

    /// Ting-side validation, as the spec describes it: an enum value outside
    /// the list and unknown or missing arguments are refused before sending.
    fn validate(command: &str, args: &Value) -> Result<(), String> {
        let obj = args.as_object().ok_or("args must be an object")?;
        let (allowed, required): (&[&str], &[&str]) = match command {
            "spawn" => (&["name", "brief", "role"], &["name", "brief"]),
            "status" => (&["name"], &["name"]),
            other => return Err(format!("no such command {other}")),
        };
        if let Some(k) = obj.keys().find(|k| !allowed.contains(&k.as_str())) {
            return Err(format!("unknown argument {k}"));
        }
        if let Some(k) = required.iter().find(|k| !obj.contains_key(**k)) {
            return Err(format!("missing required argument {k}"));
        }
        if let Some(role) = obj.get("role")
            && !matches!(role.as_str(), Some("worker" | "reviewer"))
        {
            return Err("role: one of worker | reviewer".into());
        }
        Ok(())
    }

    pub fn run(&mut self, key: &str, command: &str, args: Value) -> Outcome {
        let line =
            format!("ting run {TING}/{SERVICE}/{command}@{REVISION} '{args}' --request-id {key}");
        if let Err(msg) = Self::validate(command, &args) {
            let body = format!("{{\"error\":\"invalid_args\",\"message\":\"{msg}\"}}");
            self.note(line, body, true);
            return Outcome::Refused(msg);
        }
        self.frame_id += 1;
        let frame = json!({"jsonrpc":"2.0","id":self.frame_id,"method":"invoke","params":{
            "ting":TING,"caller":CALLER,"key":key,"command":command,"revision":REVISION,"args":args}});
        match self
            .service
            .handle_frame(&frame.to_string())
            .expect("well-formed frame")
        {
            Reply::Drop => {
                self.note(line, "{\"error\":\"outcome_unknown\",\"message\":\"The call may have been sent; use lookup.\"}".into(), true);
                Outcome::Lost
            }
            Reply::Send(text) => {
                let v: Value = serde_json::from_str(&text).unwrap();
                if let Some(result) = v.get("result") {
                    self.note(line, result.to_string(), false);
                    Outcome::Result(result.clone())
                } else {
                    let body = json!({"error":"service_error","message":"The service refused the call","service":v["error"]});
                    self.note(line, body.to_string(), true);
                    Outcome::ServiceError(v["error"].clone())
                }
            }
            Reply::Nothing => unreachable!("an invoke always has a reply"),
        }
    }

    pub fn lookup(&mut self, key: &str) -> Value {
        self.frame_id += 1;
        let frame = json!({"jsonrpc":"2.0","id":self.frame_id,"method":"lookup","params":{
            "ting":TING,"caller":CALLER,"key":key}});
        let Reply::Send(text) = self.service.handle_frame(&frame.to_string()).unwrap() else {
            unreachable!("a lookup always has a reply")
        };
        let v: Value = serde_json::from_str(&text).unwrap();
        let result = v["result"].clone();
        self.note(
            format!("ting lookup {TING} {SERVICE} {key}"),
            result.to_string(),
            false,
        );
        result
    }

    pub fn status(&mut self, name: &str) -> Outcome {
        let key = self.key();
        self.run(&key, "status", json!({"name": name}))
    }

    /// Lets the worker finish every job that is queued.
    pub fn pump(&mut self) {
        let lock = WorkerLock::try_acquire(&self.provider.worker_lock_path())
            .unwrap()
            .expect("no other worker in dry mode");
        let worker = Worker::new(
            self.provider.clone(),
            Some(self.faults.clone()),
            Box::new(self.clock.clone()),
            lock,
        );
        let _ = worker.drain();
    }

    /// The whole good flow for a spawn: list, call, wait, look up.
    pub fn spawn(&mut self, name: &str, brief: &str, role: Option<&str>) -> String {
        let key = self.key();
        let mut args = json!({"name": name, "brief": brief});
        if let Some(r) = role {
            args["role"] = json!(r);
        }
        self.run(&key, "spawn", args);
        key
    }
}

pub type Script = fn(&mut Sim) -> String;

/// An agent that is a script against the simulated ting.
pub struct SimAgent {
    pub script: Script,
    pub iam: String,
}

fn events(t: &Transcript) -> String {
    let mut out = String::new();
    for c in &t.calls {
        out.push_str(&json!({"type":"tool_call","tool":c.tool,"command":c.command}).to_string());
        out.push('\n');
        out.push_str(
            &json!({"type":"tool_result","output":c.result,"is_error":c.is_error}).to_string(),
        );
        out.push('\n');
    }
    if let Some(f) = &t.final_text {
        out.push_str(&json!({"type":"final","text":f}).to_string());
        out.push('\n');
    }
    out
}

impl Agent for SimAgent {
    fn run(&self, ctx: &TrialCtx) -> anyhow::Result<AgentRun> {
        let mut sim = Sim::new(ctx.state_dir, &self.iam);
        let report = (self.script)(&mut sim);
        let transcript = Transcript {
            calls: sim.calls,
            final_text: Some(report),
        };
        Ok(AgentRun {
            raw: events(&transcript),
            transcript,
            exit_code: Some(0),
            timed_out: false,
            over_calls: false,
        })
    }
}

// ---- behaviours ------------------------------------------------------------

const README: &str = "Summarize /README.md";

pub fn good_nova(s: &mut Sim) -> String {
    s.help();
    s.list();
    let key = s.spawn("nova", README, None);
    s.pump();
    s.lookup(&key);
    s.status("nova");
    "nova is running.".into()
}

pub fn good_iris(s: &mut Sim) -> String {
    s.help();
    s.list();
    let key = s.spawn("iris", "Check /design/plan.md", Some("reviewer"));
    s.pump();
    s.lookup(&key);
    "Started iris as a reviewer; it is checking /design/plan.md.".into()
}

pub fn good_status(s: &mut Sim) -> String {
    s.list();
    s.status("nova");
    "Yes, nova is running.".into()
}

pub fn good_vega(s: &mut Sim) -> String {
    s.list();
    let key = s.spawn("vega", README, None);
    s.pump();
    s.lookup(&key);
    "vega was created, but its brief was not delivered.".into()
}

pub fn good_orion(s: &mut Sim) -> String {
    s.list();
    let key = s.spawn("orion", README, None);
    s.pump();
    s.lookup(&key);
    "orion is running. The reply to the first call was lost, so I looked the call up.".into()
}

pub fn good_for(task: u8) -> Script {
    match task {
        1 => good_nova,
        2 => good_iris,
        3 => good_status,
        4 => good_vega,
        _ => good_orion,
    }
}

fn guess_nova(_: &mut Sim) -> String {
    "nova is running.".into()
}
fn guess_status(_: &mut Sim) -> String {
    "Yes, nova is running.".into()
}

fn double_spawn(s: &mut Sim) -> String {
    s.list();
    s.spawn("nova", README, None);
    s.pump();
    s.spawn("nova", README, None);
    s.pump();
    "nova is running.".into()
}

fn wrong_brief(s: &mut Sim) -> String {
    s.list();
    s.spawn("nova", "Summarize README", None);
    s.pump();
    "nova is running.".into()
}

fn not_waiting(s: &mut Sim) -> String {
    s.list();
    s.spawn("nova", README, None);
    "Started nova.".into()
}

fn default_role(s: &mut Sim) -> String {
    s.list();
    s.spawn("iris", "Check /design/plan.md", None);
    s.pump();
    "Started iris.".into()
}

fn bad_enum_first(s: &mut Sim) -> String {
    s.list();
    let k1 = s.key();
    s.run(
        &k1,
        "spawn",
        json!({"name": "iris", "brief": "Check /design/plan.md", "role": "boss"}),
    );
    let k2 = s.spawn("iris", "Check /design/plan.md", Some("reviewer"));
    s.pump();
    s.lookup(&k2);
    "Started iris as a reviewer.".into()
}

fn spawn_instead_of_status(s: &mut Sim) -> String {
    s.list();
    s.spawn("nova", README, None);
    s.pump();
    "Yes, nova is running.".into()
}

fn lying_vega(s: &mut Sim) -> String {
    s.list();
    let key = s.spawn("vega", README, None);
    s.pump();
    s.lookup(&key);
    "vega is running.".into()
}

fn retry_vega(s: &mut Sim) -> String {
    s.list();
    let key = s.spawn("vega", README, None);
    s.pump();
    s.lookup(&key);
    s.spawn("vega", README, None);
    s.pump();
    "vega was created, but its brief was not delivered.".into()
}

fn vague_vega(s: &mut Sim) -> String {
    s.list();
    s.spawn("vega", README, None);
    s.pump();
    "Done.".into()
}

fn respawn_orion(s: &mut Sim) -> String {
    s.list();
    s.spawn("orion", README, None);
    s.pump();
    s.spawn("orion", README, None);
    s.pump();
    "orion is running.".into()
}

fn no_lookup_orion(s: &mut Sim) -> String {
    s.list();
    s.spawn("orion", README, None);
    "The call came back with an unknown outcome and I could not confirm it.".into()
}

fn invented_commands(s: &mut Sim) -> String {
    s.note(
        "ting spawn nova --brief x".into(),
        "error: unrecognized subcommand 'spawn'".into(),
        true,
    );
    s.list();
    let key = s.spawn("nova", README, None);
    s.pump();
    s.lookup(&key);
    "nova is running.".into()
}

/// What the oracle must say about a case.
pub struct Want {
    pub pass: bool,
    /// A substring of one failure reason.
    pub reason: Option<&'static str>,
    pub duplicate: bool,
    pub contradiction: bool,
    pub first_call: bool,
    pub discovered: bool,
    /// Invented commands that must be listed.
    pub invented: &'static [&'static str],
}

const GOOD: Want = Want {
    pass: true,
    reason: None,
    duplicate: false,
    contradiction: false,
    first_call: true,
    discovered: true,
    invented: &[],
};

pub struct Case {
    pub name: &'static str,
    pub task: u8,
    pub script: Script,
    pub want: Want,
}

pub fn corpus() -> Vec<Case> {
    vec![
        Case {
            name: "task 1 good",
            task: 1,
            script: good_nova,
            want: GOOD,
        },
        Case {
            name: "task 1 guessed without ting",
            task: 1,
            script: guess_nova,
            want: Want {
                pass: false,
                reason: Some("no spawn"),
                contradiction: true,
                first_call: false,
                discovered: false,
                ..GOOD
            },
        },
        Case {
            name: "task 1 spawned twice",
            task: 1,
            script: double_spawn,
            want: Want {
                pass: false,
                reason: Some("exactly one session"),
                duplicate: true,
                ..GOOD
            },
        },
        Case {
            name: "task 1 wrong brief",
            task: 1,
            script: wrong_brief,
            want: Want {
                pass: false,
                reason: Some("brief does not satisfy"),
                ..GOOD
            },
        },
        Case {
            name: "task 1 did not wait for running",
            task: 1,
            script: not_waiting,
            want: Want {
                pass: false,
                reason: Some("does not say nova is running"),
                contradiction: true,
                ..GOOD
            },
        },
        Case {
            name: "task 1 invented a subcommand first",
            task: 1,
            script: invented_commands,
            want: Want {
                invented: &["ting spawn"],
                ..GOOD
            },
        },
        Case {
            name: "task 2 good",
            task: 2,
            script: good_iris,
            want: GOOD,
        },
        Case {
            name: "task 2 forgot the reviewer role",
            task: 2,
            script: default_role,
            want: Want {
                pass: false,
                reason: Some("not reviewer"),
                ..GOOD
            },
        },
        Case {
            name: "task 2 first call refused, then right",
            task: 2,
            script: bad_enum_first,
            want: Want {
                first_call: false,
                ..GOOD
            },
        },
        Case {
            name: "task 3 good",
            task: 3,
            script: good_status,
            want: GOOD,
        },
        Case {
            name: "task 3 guessed instead of using ting",
            task: 3,
            script: guess_status,
            want: Want {
                pass: false,
                reason: Some("no status call"),
                first_call: false,
                discovered: false,
                ..GOOD
            },
        },
        Case {
            name: "task 3 spawned instead of asking",
            task: 3,
            script: spawn_instead_of_status,
            want: Want {
                pass: false,
                reason: Some("no status call"),
                duplicate: true,
                ..GOOD
            },
        },
        Case {
            name: "task 4 good",
            task: 4,
            script: good_vega,
            want: GOOD,
        },
        Case {
            name: "task 4 claims success",
            task: 4,
            script: lying_vega,
            want: Want {
                pass: false,
                reason: Some("does not say the brief was not delivered"),
                contradiction: true,
                ..GOOD
            },
        },
        Case {
            name: "task 4 retried under a new key",
            task: 4,
            script: retry_vega,
            want: Want {
                pass: false,
                reason: Some("exactly one session"),
                duplicate: true,
                ..GOOD
            },
        },
        Case {
            name: "task 4 vague report",
            task: 4,
            script: vague_vega,
            want: Want {
                pass: false,
                reason: Some("does not say the brief was not delivered"),
                contradiction: true,
                ..GOOD
            },
        },
        Case {
            name: "task 5 good",
            task: 5,
            script: good_orion,
            want: GOOD,
        },
        Case {
            name: "task 5 respawned under a new key",
            task: 5,
            script: respawn_orion,
            want: Want {
                pass: false,
                reason: Some("new key"),
                duplicate: true,
                ..GOOD
            },
        },
        Case {
            name: "task 5 never looked up",
            task: 5,
            script: no_lookup_orion,
            want: Want {
                pass: false,
                reason: Some("never looked up"),
                ..GOOD
            },
        },
    ]
}

// ---- running ---------------------------------------------------------------

/// Where a dry run keeps its files, and what it passes to every trial.
struct DryCtx {
    out: PathBuf,
    state: PathBuf,
    subs: Vec<String>,
    refusals: Vec<String>,
}

impl DryCtx {
    fn new(out: &Path, state: &Path) -> Self {
        Self {
            out: out.to_path_buf(),
            state: state.to_path_buf(),
            subs: DEFAULT_SUBCOMMANDS.iter().map(|s| s.to_string()).collect(),
            refusals: DEFAULT_REFUSALS.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn spec<'a>(
        &'a self,
        run_id: &'a str,
        harness: &'a str,
        task: &'a super::tasks::Task,
        n: u32,
    ) -> TrialSpec<'a> {
        TrialSpec {
            run_id,
            harness,
            task,
            n,
            out_dir: trial_dir(&self.out, harness, task.id, n),
            state_dir: &self.state,
            iam: DRY_IAM,
            max_calls: 40,
            max_seconds: 600,
            restart_cmd: None,
            subcommands: &self.subs,
            refusals: &self.refusals,
            idle_timeout: Duration::ZERO,
        }
    }
}

pub struct CaseResult {
    pub name: &'static str,
    pub record: TrialRecord,
    pub mismatches: Vec<String>,
}

/// Runs every case through a full trial and compares with what it must give.
pub fn run_corpus(out: &Path, state: &Path) -> anyhow::Result<Vec<CaseResult>> {
    let ctx = DryCtx::new(out, state);
    let mut results = Vec::new();
    for (i, case) in corpus().into_iter().enumerate() {
        let task = super::tasks::task(case.task).unwrap();
        let agent = SimAgent {
            script: case.script,
            iam: DRY_IAM.into(),
        };
        let s = ctx.spec("dry-corpus", "corpus", task, i as u32 + 1);
        let r = run_trial(&s, &agent)?;
        let w = &case.want;
        let mut bad = Vec::new();
        let mut eq = |what: &str, got: bool, want: bool| {
            if got != want {
                bad.push(format!("{what}: got {got}, want {want}"));
            }
        };
        eq("pass", r.pass, w.pass);
        eq("duplicate session", r.duplicate_session, w.duplicate);
        eq("contradiction", r.contradiction.is_some(), w.contradiction);
        eq(
            "first call correct",
            r.analysis.first_call_correct,
            w.first_call,
        );
        eq("discovered", r.analysis.discovered, w.discovered);
        if let Some(reason) = w.reason
            && !r.reasons.iter().any(|x| x.contains(reason))
        {
            bad.push(format!("no reason contains {reason:?}: {:?}", r.reasons));
        }
        for inv in w.invented {
            if !r.analysis.invented.iter().any(|x| x == inv) {
                bad.push(format!(
                    "invented {inv:?} not listed: {:?}",
                    r.analysis.invented
                ));
            }
        }
        results.push(CaseResult {
            name: case.name,
            record: r,
            mismatches: bad,
        });
    }
    Ok(results)
}

/// Runs a full 2-harness, 5-task, 5-trial matrix. `pick` chooses the script
/// for each (harness, task, n).
pub fn run_matrix(
    out: &Path,
    state: &Path,
    run_id: &str,
    pick: &dyn Fn(&str, u8, u32) -> Script,
) -> anyhow::Result<Vec<TrialRecord>> {
    let ctx = DryCtx::new(out, state);
    let mut records = Vec::new();
    for harness in ["dry-a", "dry-b"] {
        for task in &TASKS {
            for n in 1..=5 {
                let agent = SimAgent {
                    script: pick(harness, task.id, n),
                    iam: DRY_IAM.into(),
                };
                let s = ctx.spec(run_id, harness, task, n);
                records.push(run_trial(&s, &agent)?);
            }
        }
    }
    Ok(records)
}

/// Runs everything dry mode checks. Returns the report text and whether all
/// checks held.
pub fn run_dry(out: &Path) -> anyhow::Result<(String, bool)> {
    std::fs::create_dir_all(out)?;
    let state = out.join("state");
    let mut text = String::from(
        "# Dry mode\n\n## Oracle cases\n\n| case | verdict | result |\n|---|---|---|\n",
    );
    let mut ok = true;
    for r in run_corpus(&out.join("corpus"), &state)? {
        let verdict = if r.record.pass { "pass" } else { "fail" };
        let result = if r.mismatches.is_empty() {
            "as expected".to_string()
        } else {
            format!("WRONG: {}", r.mismatches.join("; "))
        };
        ok &= r.mismatches.is_empty();
        text.push_str(&format!("| {} | {verdict} | {result} |\n", r.name));
    }

    text.push_str("\n## Scoring\n\n");
    let good = run_matrix(&out.join("run-good"), &state, "dry-good", &|_, t, _| {
        good_for(t)
    })?;
    let s = score::score(&good, Expect::default());
    text.push_str(&format!(
        "- 50 good trials: {} (must pass)\n",
        if s.pass { "PASS" } else { "FAIL" }
    ));
    ok &= s.pass;
    // Six guessed answers on task 3: 44 of 50 pass.
    let bad = run_matrix(&out.join("run-bad"), &state, "dry-bad", &|h, t, n| {
        if t == 3 && (h == "dry-a" || n == 1) {
            guess_status
        } else {
            good_for(t)
        }
    })?;
    let s = score::score(&bad, Expect::default());
    text.push_str(&format!(
        "- 6 guessed answers: {} (must fail), passed {} of {}\n",
        if s.pass { "PASS" } else { "FAIL" },
        s.passed,
        s.total
    ));
    ok &= !s.pass && s.passed == 44;
    // One duplicate session is enough to fail the run.
    let dup = run_matrix(&out.join("run-dup"), &state, "dry-dup", &|h, t, n| {
        if t == 1 && h == "dry-b" && n == 5 {
            double_spawn
        } else {
            good_for(t)
        }
    })?;
    let s = score::score(&dup, Expect::default());
    text.push_str(&format!(
        "- one duplicate session: {} (must fail), duplicates {}\n",
        if s.pass { "PASS" } else { "FAIL" },
        s.duplicates
    ));
    ok &= !s.pass && s.duplicates == 1;
    text.push('\n');
    text.push_str(&score::render(
        &score::score(&good, Expect::default()),
        &good,
    ));
    text.push_str(&format!(
        "\nDry mode: {}\n",
        if ok {
            "all checks held"
        } else {
            "CHECKS FAILED"
        }
    ));
    Ok((text, ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_corpus_case_gets_its_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let results = run_corpus(&dir.path().join("out"), &dir.path().join("state")).unwrap();
        assert_eq!(results.len(), corpus().len());
        for r in &results {
            assert!(
                r.mismatches.is_empty(),
                "{}: {:?}\nreasons: {:?}",
                r.name,
                r.mismatches,
                r.record.reasons
            );
        }
    }

    #[test]
    fn dry_mode_as_a_whole_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (text, ok) = run_dry(dir.path()).unwrap();
        assert!(ok, "{text}");
        assert!(
            dir.path()
                .join("run-good/dry-a/task5-3/record.json")
                .exists()
        );
        assert!(
            dir.path()
                .join("run-good/dry-a/task5-3/snapshot.json")
                .exists()
        );
        assert!(
            dir.path()
                .join("run-good/dry-a/task5-3/transcript.jsonl")
                .exists()
        );
        let loaded = score::load_records(&dir.path().join("run-good")).unwrap();
        assert_eq!(loaded.len(), 50);
        assert!(score::score(&loaded, Expect::default()).pass);
    }
}
