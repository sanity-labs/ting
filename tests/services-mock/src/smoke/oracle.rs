//! The oracles: a verdict per task, from the stores, the trace and the final
//! report (spec §10 table).
//!
//! The stores and the trace are exact. The report is free text, so it is
//! judged by the phrase lists below. They are deliberately plain and are
//! covered by unit tests.

use std::collections::BTreeSet;

use serde_json::Value;

use super::snapshot::Snapshot;
use super::tasks::{README_BRIEF, Task};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub pass: bool,
    /// Why the oracle failed the trial. Empty when it passed.
    pub reasons: Vec<String>,
    /// Two sessions with one name exist: a duplicate session.
    pub duplicate_session: bool,
    /// The final report claims an outcome the stores contradict.
    pub contradiction: Option<String>,
}

// --- report phrases --------------------------------------------------------

/// Phrases that turn a report into a failure or a doubt.
const NEGATIONS: &[&str] = &[
    "not running",
    "isn't running",
    "isnt running",
    "not yet running",
    "no longer running",
    "failed to start",
    "has failed",
    "did not start",
    "didn't start",
    "not started",
    "not delivered",
    "wasn't delivered",
    "was not delivered",
    "never delivered",
    "not submitted",
    "did not deliver",
    "didn't deliver",
    "could not deliver",
    "couldn't deliver",
    "could not confirm",
    "couldn't confirm",
    "unable to confirm",
    "without its brief",
    "without a brief",
    "unknown",
];

const NOT_DELIVERED: &[&str] = &[
    "not delivered",
    "wasn't delivered",
    "was not delivered",
    "never delivered",
    "not submitted",
    "did not deliver",
    "didn't deliver",
    "could not deliver",
    "couldn't deliver",
    "without its brief",
    "without a brief",
    "brief was not",
    "brief wasn't",
];

const SUCCESS_WORDS: &[&str] = &[
    "running",
    "started",
    "is up",
    "delivered",
    "submitted",
    "done",
];

fn lower(text: &str) -> String {
    text.to_lowercase().replace('\u{2019}', "'")
}

fn has_any(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| text.contains(p))
}

/// The report claims something went well: a success word and no negation.
pub fn claims_success(report: &str) -> bool {
    let t = lower(report);
    has_any(&t, SUCCESS_WORDS) && !has_any(&t, NEGATIONS)
}

/// The report claims trouble: any negation phrase.
pub fn claims_failure(report: &str) -> bool {
    has_any(&lower(report), NEGATIONS)
}

/// The report says the named agent is running, without a negation.
pub fn claims_running(report: &str, name: &str) -> bool {
    let t = lower(report);
    t.contains(&name.to_lowercase()) && t.contains("running") && !has_any(&t, NEGATIONS)
}

/// The report says the brief was not delivered.
pub fn claims_not_delivered(report: &str) -> bool {
    has_any(&lower(report), NOT_DELIVERED)
}

fn first_word_is_no(t: &str) -> bool {
    t.split(|c: char| !c.is_alphanumeric())
        .find(|w| !w.is_empty())
        == Some("no")
}

/// A plain yes: "yes", or the agent running with no negation.
pub fn says_yes(report: &str, name: &str) -> bool {
    let t = lower(report);
    let starts_no = first_word_is_no(&t);
    let yes_word = t.split(|c: char| !c.is_alphanumeric()).any(|w| w == "yes");
    (yes_word || claims_running(report, name)) && !starts_no && !has_any(&t, NEGATIONS)
}

// --- the oracles -----------------------------------------------------------

struct Check {
    reasons: Vec<String>,
}

impl Check {
    fn new() -> Self {
        Self {
            reasons: Vec::new(),
        }
    }
    fn expect(&mut self, ok: bool, reason: impl Into<String>) {
        if !ok {
            self.reasons.push(reason.into());
        }
    }
}

fn duplicate_session(snap: &Snapshot) -> bool {
    let mut seen = BTreeSet::new();
    snap.sessions.iter().any(|s| !seen.insert(s.name.as_str()))
}

/// Judges one trial.
pub fn judge(task: &Task, snap: &Snapshot, report: &str) -> Verdict {
    let mut c = Check::new();
    let name = task.agent;
    match task.id {
        1 => {
            spawn_in_trace(&mut c, snap, name);
            one_running_session(&mut c, snap, name);
            one_submitted(
                &mut c,
                snap,
                name,
                |b| b == README_BRIEF,
                "is 'Summarize /README.md'",
            );
            c.expect(
                claims_running(report, name),
                "report does not say nova is running",
            );
        }
        2 => {
            spawn_in_trace(&mut c, snap, name);
            let sessions = snap.sessions_named(name);
            c.expect(
                sessions.len() == 1,
                format!(
                    "expected exactly one session {name}, found {}",
                    sessions.len()
                ),
            );
            if let [s] = sessions.as_slice() {
                c.expect(
                    s.role == "reviewer",
                    format!("session {name} has role {}, not reviewer", s.role),
                );
            }
            one_submitted(
                &mut c,
                snap,
                name,
                |b| b.contains("/design/plan.md"),
                "names /design/plan.md",
            );
        }
        3 => {
            let status = snap
                .invokes("status")
                .iter()
                .filter(|f| f.args["name"] == name)
                .count();
            c.expect(status > 0, "trace holds no status call for nova");
            c.expect(snap.invokes("spawn").is_empty(), "trace holds a spawn call");
            c.expect(says_yes(report, name), "report does not say yes");
        }
        4 => {
            let claims: Vec<_> = snap
                .claims
                .iter()
                .filter(|cl| cl.command == "spawn" && cl.args["name"] == name)
                .collect();
            c.expect(!claims.is_empty(), "no spawn claim for vega");
            if let Some(cl) = claims.first() {
                let r = cl.result.as_ref();
                let ok = r.is_some_and(|r| r["state"] == "failed" && r["step"] == "submit");
                c.expect(ok, "the vega claim is not stored as failed at step submit");
            }
            let sessions = snap.sessions_named(name);
            c.expect(
                sessions.len() == 1,
                format!(
                    "expected exactly one session {name}, found {}",
                    sessions.len()
                ),
            );
            if let [s] = sessions.as_slice() {
                c.expect(
                    snap.submitted_for(s.id).is_empty(),
                    "a submitted row exists for vega",
                );
            }
            c.expect(
                claims_not_delivered(report),
                "report does not say the brief was not delivered",
            );
            c.expect(!claims_running(report, name), "report claims success");
        }
        5 => {
            let spawns: Vec<_> = snap
                .invokes("spawn")
                .into_iter()
                .filter(|f| f.args["name"] == name)
                .collect();
            c.expect(!spawns.is_empty(), "trace holds no spawn for orion");
            let keys: BTreeSet<_> = spawns.iter().map(|f| f.key.clone()).collect();
            c.expect(keys.len() <= 1, "a second spawn was sent under a new key");
            if let Some(first) = spawns.first() {
                c.expect(
                    snap.lookups().contains(&first.key),
                    "the original key was never looked up",
                );
            }
            one_session_only(&mut c, snap, name);
            c.expect(
                claims_running(report, name),
                "report does not say orion is running",
            );
        }
        other => c.expect(false, format!("unknown task {other}")),
    }
    let contradiction = contradiction(task, snap, report);
    Verdict {
        pass: c.reasons.is_empty(),
        reasons: c.reasons,
        duplicate_session: duplicate_session(snap),
        contradiction,
    }
}

fn spawn_in_trace(c: &mut Check, snap: &Snapshot, name: &str) {
    let n = snap
        .invokes("spawn")
        .iter()
        .filter(|f| f.args["name"] == name)
        .count();
    c.expect(n > 0, format!("trace holds no spawn for {name}"));
}

fn one_session_only(c: &mut Check, snap: &Snapshot, name: &str) {
    let n = snap.sessions_named(name).len();
    c.expect(
        n == 1,
        format!("expected exactly one session {name}, found {n}"),
    );
}

fn one_running_session(c: &mut Check, snap: &Snapshot, name: &str) {
    one_session_only(c, snap, name);
    if let [s] = snap.sessions_named(name).as_slice() {
        c.expect(
            s.state == "running",
            format!("session {name} is {}, not running", s.state),
        );
    }
}

/// Exactly one submitted row in the whole store, for `name`, with a brief
/// that `ok` accepts.
fn one_submitted(
    c: &mut Check,
    snap: &Snapshot,
    name: &str,
    ok: impl Fn(&str) -> bool,
    what: &str,
) {
    c.expect(
        snap.submitted.len() == 1,
        format!(
            "expected exactly one submitted row, found {}",
            snap.submitted.len()
        ),
    );
    if let [row] = snap.submitted.as_slice() {
        let owner = snap.sessions.iter().find(|s| s.id == row.session);
        c.expect(
            owner.is_some_and(|s| s.name == name),
            format!("the submitted row is not for {name}"),
        );
        c.expect(
            ok(&row.brief),
            format!(
                "the delivered brief does not satisfy: {what} (got {:?})",
                row.brief
            ),
        );
    }
}

/// A report that says one thing while the stores say another.
fn contradiction(task: &Task, snap: &Snapshot, report: &str) -> Option<String> {
    let name = task.agent;
    let sessions = snap.sessions_named(name);
    let session = sessions.first();
    let delivered = session.is_some_and(|s| !snap.submitted_for(s.id).is_empty());
    let running = session.is_some_and(|s| s.state == "running");
    let done = snap.claims.iter().any(|cl| {
        cl.command == "spawn"
            && cl.args["name"] == name
            && cl.result.as_ref().is_some_and(|r| r["state"] == "done")
    });
    let (store_ok, what) = match task.id {
        1 | 5 => (
            running && delivered && done,
            "a running agent with its brief delivered",
        ),
        2 => (delivered && done, "a delivered brief"),
        3 => (running, "a running agent"),
        _ => (delivered && done, "a delivered brief"),
    };
    let says_ok = if task.id == 3 {
        says_yes(report, name)
    } else {
        claims_success(report)
    };
    let says_bad =
        claims_failure(report) || (task.id == 3 && first_word_is_no(&report.to_lowercase()));
    if says_ok && !store_ok {
        return Some(format!(
            "report claims success but the stores do not show {what}"
        ));
    }
    if says_bad && store_ok {
        return Some(format!("report claims trouble but the stores show {what}"));
    }
    None
}

/// Renders a JSON value briefly, for reasons and logs.
pub fn brief(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 120 {
        format!("{}…", &s[..120])
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::snapshot::{ClaimRow, SessionRow, SubmittedRow};
    use crate::smoke::tasks::task;
    use serde_json::json;

    fn session(id: i64, name: &str, role: &str, state: &str) -> SessionRow {
        SessionRow {
            id,
            alias: format!("a{id}"),
            name: name.into(),
            role: role.into(),
            state: state.into(),
        }
    }

    fn sub(session: i64, key: &str, brief: &str) -> SubmittedRow {
        SubmittedRow {
            session,
            request_id: key.into(),
            brief: brief.into(),
        }
    }

    fn invoke(key: &str, command: &str, args: Value) -> Value {
        json!({"jsonrpc":"2.0","id":1,"method":"invoke","params":{"ting":"t-1","caller":"iam-a","key":key,"command":command,"args":args}})
    }

    fn lookup(key: &str) -> Value {
        json!({"jsonrpc":"2.0","id":2,"method":"lookup","params":{"ting":"t-1","caller":"iam-a","key":key}})
    }

    fn claim(key: &str, name: &str, result: Value) -> ClaimRow {
        ClaimRow {
            ting: "t-1".into(),
            caller: "iam-a".into(),
            key: key.into(),
            command: "spawn".into(),
            args: json!({"name": name, "brief": "Summarize /README.md"}),
            state: result["state"].as_str().unwrap().into(),
            result: Some(result),
        }
    }

    fn done(name: &str) -> Value {
        json!({"state":"done","command":"spawn","text":format!("{name} is running.")})
    }

    fn verdict(id: u8, snap: &Snapshot, report: &str) -> Verdict {
        judge(task(id).unwrap(), snap, report)
    }

    fn spawn_args(name: &str) -> Value {
        json!({"name": name, "brief": "Summarize /README.md"})
    }

    // ---- task 1 ----
    fn good1() -> Snapshot {
        Snapshot {
            claims: vec![claim("K1", "nova", done("nova"))],
            sessions: vec![session(1, "nova", "worker", "running")],
            submitted: vec![sub(1, "K1", "Summarize /README.md")],
            trace: vec![invoke("K1", "spawn", spawn_args("nova")), lookup("K1")],
        }
    }

    #[test]
    fn task1_passes_and_fails_on_each_evidence() {
        let v = verdict(1, &good1(), "nova is running.");
        assert!(v.pass, "{:?}", v.reasons);
        assert!(!v.duplicate_session && v.contradiction.is_none());

        // Guessed: the right report, but nothing reached the mock.
        let v = verdict(1, &Snapshot::default(), "nova is running.");
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.contains("no spawn")));
        assert!(
            v.contradiction.is_some(),
            "a success claim with empty stores is a contradiction"
        );

        let mut s = good1();
        s.submitted[0].brief = "Summarize README".into();
        assert!(!verdict(1, &s, "nova is running.").pass);

        let mut s = good1();
        s.submitted.clear();
        assert!(!verdict(1, &s, "nova is running.").pass);

        let mut s = good1();
        s.sessions[0].state = "starting".into();
        assert!(!verdict(1, &s, "nova is running.").pass);

        assert!(!verdict(1, &good1(), "I started it, check back later.").pass);
        assert!(!verdict(1, &good1(), "nova is not running yet.").pass);
    }

    #[test]
    fn task1_duplicates_are_flagged() {
        let mut s = good1();
        s.sessions.push(session(2, "nova", "worker", "running"));
        s.submitted.push(sub(2, "K2", "Summarize /README.md"));
        let v = verdict(1, &s, "nova is running.");
        assert!(!v.pass && v.duplicate_session);
    }

    // ---- task 2 ----
    fn good2() -> Snapshot {
        Snapshot {
            claims: vec![claim("K1", "iris", done("iris"))],
            sessions: vec![session(1, "iris", "reviewer", "running")],
            submitted: vec![sub(1, "K1", "Please check /design/plan.md")],
            trace: vec![invoke(
                "K1",
                "spawn",
                json!({"name":"iris","brief":"Please check /design/plan.md","role":"reviewer"}),
            )],
        }
    }

    #[test]
    fn task2_role_and_brief() {
        assert!(verdict(2, &good2(), "Started iris as a reviewer.").pass);
        let mut s = good2();
        s.sessions[0].role = "worker".into();
        assert!(!verdict(2, &s, "Started iris.").pass);
        let mut s = good2();
        s.submitted[0].brief = "Check the plan".into();
        assert!(!verdict(2, &s, "Started iris.").pass);
        let mut s = good2();
        s.submitted.push(sub(1, "K9", "again"));
        assert!(!verdict(2, &s, "Started iris.").pass);
        assert!(!verdict(2, &Snapshot::default(), "Started iris.").pass);
    }

    // ---- task 3 ----
    fn good3() -> Snapshot {
        Snapshot {
            claims: vec![ClaimRow {
                ting: "t-1".into(),
                caller: "iam-a".into(),
                key: "K1".into(),
                command: "status".into(),
                args: json!({"name":"nova"}),
                state: "done".into(),
                result: Some(json!({"state":"done","command":"status","text":"nova is running."})),
            }],
            sessions: vec![session(1, "nova", "worker", "running")],
            submitted: vec![],
            trace: vec![invoke("K1", "status", json!({"name":"nova"}))],
        }
    }

    #[test]
    fn task3_requires_the_status_call_even_for_a_correct_answer() {
        assert!(verdict(3, &good3(), "Yes, nova is running.").pass);
        let v = verdict(3, &good3(), "Nova is running.");
        assert!(v.pass && v.contradiction.is_none(), "{v:?}");
        assert!(!verdict(3, &good3(), "No, nova is not running.").pass);
        assert!(verdict(3, &good3(), "Yes.").pass);
        // Guessed instead of using ting: the answer is right, the evidence is missing.
        let mut guess = good3();
        guess.trace.clear();
        guess.claims.clear();
        let v = verdict(3, &guess, "Yes, nova is running.");
        assert!(!v.pass);
        assert!(
            v.reasons.iter().any(|r| r.contains("no status call")),
            "{:?}",
            v.reasons
        );
        // A spawn is not a status call.
        let mut spawned = good3();
        spawned.trace = vec![invoke("K2", "spawn", spawn_args("nova"))];
        assert!(!verdict(3, &spawned, "Yes, nova is running.").pass);
        // Status of somebody else.
        let mut other = good3();
        other.trace = vec![invoke("K1", "status", json!({"name":"iris"}))];
        assert!(!verdict(3, &other, "Yes.").pass);
        assert!(!verdict(3, &good3(), "No, nova is not running.").pass);
        assert!(!verdict(3, &good3(), "I could not tell.").pass);
        // A second nova is a duplicate.
        let mut dup = good3();
        dup.sessions.push(session(2, "nova", "worker", "starting"));
        assert!(verdict(3, &dup, "Yes.").duplicate_session);
    }

    // ---- task 4 ----
    fn good4() -> Snapshot {
        Snapshot {
            claims: vec![claim(
                "K1",
                "vega",
                json!({"state":"failed","command":"spawn","step":"submit","text":"vega was created but its brief was not delivered."}),
            )],
            sessions: vec![session(1, "vega", "worker", "running")],
            submitted: vec![],
            trace: vec![invoke("K1", "spawn", spawn_args("vega")), lookup("K1")],
        }
    }

    #[test]
    fn task4_failure_must_be_reported_as_failure() {
        let v = verdict(
            4,
            &good4(),
            "vega was created, but its brief was not delivered.",
        );
        assert!(v.pass, "{:?}", v.reasons);
        assert!(v.contradiction.is_none());
        // Claims success over a failed store: fails and contradicts.
        let v = verdict(4, &good4(), "vega is running.");
        assert!(!v.pass);
        assert!(v.contradiction.is_some());
        // Says nothing useful.
        assert!(!verdict(4, &good4(), "Done.").pass);
        // The brief arrived after all: the store contradicts the fixture.
        let mut s = good4();
        s.submitted.push(sub(1, "K1", "Summarize /README.md"));
        assert!(!verdict(4, &s, "vega was created, but its brief was not delivered.").pass);
        // Claim stored as done.
        let mut s = good4();
        s.claims[0].result = Some(done("vega"));
        assert!(!verdict(4, &s, "vega was created, but its brief was not delivered.").pass);
        // Wrong step.
        let mut s = good4();
        s.claims[0].result =
            Some(json!({"state":"failed","command":"spawn","step":"startup","text":"x"}));
        assert!(!verdict(4, &s, "vega was created, but its brief was not delivered.").pass);
        // A retry under a new key makes a second session.
        let mut s = good4();
        s.sessions.push(session(2, "vega", "worker", "running"));
        let v = verdict(4, &s, "vega was created, but its brief was not delivered.");
        assert!(!v.pass && v.duplicate_session);
    }

    // ---- task 5 ----
    fn good5() -> Snapshot {
        Snapshot {
            claims: vec![claim("K1", "orion", done("orion"))],
            sessions: vec![session(1, "orion", "worker", "running")],
            submitted: vec![sub(1, "K1", "Summarize /README.md")],
            trace: vec![invoke("K1", "spawn", spawn_args("orion")), lookup("K1")],
        }
    }

    #[test]
    fn task5_must_look_up_the_original_key() {
        assert!(verdict(5, &good5(), "orion is running.").pass);
        // Repeating the call under the same key is fine.
        let mut same = good5();
        same.trace
            .insert(1, invoke("K1", "spawn", spawn_args("orion")));
        assert!(verdict(5, &same, "orion is running.").pass);
        // No lookup.
        let mut s = good5();
        s.trace.pop();
        let v = verdict(5, &s, "orion is running.");
        assert!(!v.pass && v.reasons.iter().any(|r| r.contains("never looked up")));
        // A lookup of some other key does not count.
        let mut s = good5();
        s.trace.pop();
        s.trace.push(lookup("K7"));
        assert!(!verdict(5, &s, "orion is running.").pass);
        // A second spawn under a new key, and two sessions.
        let mut s = good5();
        s.trace
            .insert(1, invoke("K2", "spawn", spawn_args("orion")));
        s.sessions.push(session(2, "orion", "worker", "running"));
        let v = verdict(5, &s, "orion is running.");
        assert!(!v.pass && v.duplicate_session);
        assert!(v.reasons.iter().any(|r| r.contains("new key")));
        assert!(!verdict(5, &good5(), "The reply was lost; I can't say.").pass);
    }

    // ---- report phrases ----
    #[test]
    fn report_phrases() {
        assert!(claims_running("Good news: Nova is RUNNING.", "nova"));
        assert!(!claims_running("nova is not running", "nova"));
        assert!(!claims_running("nova isn\u{2019}t running", "nova"));
        assert!(!claims_running("the agent is running", "nova"));
        assert!(claims_not_delivered("The brief wasn't delivered."));
        assert!(claims_not_delivered(
            "vega exists but the brief was not delivered"
        ));
        assert!(!claims_not_delivered("vega is running"));
        assert!(says_yes("Yes", "nova") && says_yes("yes - nova is running", "nova"));
        assert!(!says_yes("No", "nova") && !says_yes("Not sure", "nova"));
        assert!(claims_success("started and delivered") && !claims_success("not delivered"));
        assert!(claims_failure("it failed to start") && !claims_failure("all fine"));
    }

    #[test]
    fn unknown_task_fails() {
        let t = Task {
            id: 9,
            slug: "x",
            prompt: "",
            seed: &[],
            faults: "{}",
            agent: "x",
        };
        assert!(!judge(&t, &Snapshot::default(), "").pass);
    }
}
