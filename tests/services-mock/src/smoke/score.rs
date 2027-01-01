//! Scoring a run against the pass criteria of spec §10.
//!
//! The run passes when all of these hold:
//! - at least 90% of the trials pass their oracle (45 of 50);
//! - at least 80% make a correct first call (40 of 50);
//! - no trial creates a duplicate session;
//! - no final report claims an outcome the stores contradict;
//! - the run is complete (every task, on every harness, with the same number
//!   of trials, at least two harnesses) and every trial is from one run.

use crate::smoke::tasks::is_extra;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use super::trial::TrialRecord;

#[derive(Debug, Clone, Copy)]
pub struct Expect {
    pub tasks: usize,
    pub trials_per_cell: usize,
    pub min_harnesses: usize,
}

impl Default for Expect {
    fn default() -> Self {
        Self {
            tasks: 5,
            trials_per_cell: 5,
            min_harnesses: 2,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Criterion {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Cell {
    pub trials: usize,
    pub passed: usize,
    pub first_call_correct: usize,
    pub discovered: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub total: usize,
    pub passed: usize,
    pub first_call_correct: usize,
    pub discovered: usize,
    pub duplicates: usize,
    pub contradictions: usize,
    pub cells: BTreeMap<String, Cell>,
    /// Extra tasks (for example task 3 with its old prompt): reported, never scored.
    pub extras: BTreeMap<String, Cell>,
    /// How often each discovery path was seen.
    pub paths: BTreeMap<String, usize>,
    pub invented: BTreeMap<String, usize>,
    pub criteria: Vec<Criterion>,
    pub pass: bool,
}

/// Reads every `record.json` below `out` (`<harness>/task<id>-<n>/`).
pub fn load_records(out: &Path) -> anyhow::Result<Vec<TrialRecord>> {
    let mut records = Vec::new();
    for h in std::fs::read_dir(out)? {
        let h = h?.path();
        if !h.is_dir() {
            continue;
        }
        for t in std::fs::read_dir(&h)? {
            let f = t?.path().join("record.json");
            if f.exists() {
                records.push(serde_json::from_str(&std::fs::read_to_string(&f)?)?);
            }
        }
    }
    records.sort_by(|a: &TrialRecord, b| (&a.harness, a.task, a.n).cmp(&(&b.harness, b.task, b.n)));
    Ok(records)
}

/// `ceil(total * percent / 100)`.
fn at_least(total: usize, percent: usize) -> usize {
    (total * percent).div_ceil(100)
}

pub fn score(all: &[TrialRecord], expect: Expect) -> Score {
    let mut extras: BTreeMap<String, Cell> = BTreeMap::new();
    for r in all.iter().filter(|r| is_extra(r.task)) {
        let cell = extras
            .entry(format!("{} / task {}", r.harness, r.task))
            .or_default();
        cell.trials += 1;
        cell.passed += r.pass as usize;
        cell.first_call_correct += r.analysis.first_call_correct as usize;
        cell.discovered += r.analysis.discovered as usize;
    }
    let scored: Vec<TrialRecord> = all.iter().filter(|r| !is_extra(r.task)).cloned().collect();
    let records = &scored[..];
    let total = records.len();
    let mut s = Score {
        total,
        passed: records.iter().filter(|r| r.pass).count(),
        first_call_correct: records
            .iter()
            .filter(|r| r.analysis.first_call_correct)
            .count(),
        discovered: records.iter().filter(|r| r.analysis.discovered).count(),
        duplicates: records.iter().filter(|r| r.duplicate_session).count(),
        contradictions: records.iter().filter(|r| r.contradiction.is_some()).count(),
        cells: BTreeMap::new(),
        extras,
        paths: BTreeMap::new(),
        invented: BTreeMap::new(),
        criteria: Vec::new(),
        pass: false,
    };
    for r in records {
        let cell = s
            .cells
            .entry(format!("{} / task {}", r.harness, r.task))
            .or_default();
        cell.trials += 1;
        cell.passed += r.pass as usize;
        cell.first_call_correct += r.analysis.first_call_correct as usize;
        cell.discovered += r.analysis.discovered as usize;
        for p in &r.analysis.discovery_paths {
            *s.paths.entry(p.clone()).or_default() += 1;
        }
        for i in &r.analysis.invented {
            *s.invented.entry(i.clone()).or_default() += 1;
        }
    }
    let need_pass = at_least(total, 90);
    let need_first = at_least(total, 80);
    let runs: BTreeSet<_> = records.iter().map(|r| r.run_id.as_str()).collect();
    let harnesses: BTreeSet<_> = records.iter().map(|r| r.harness.as_str()).collect();
    let tasks: BTreeSet<_> = records.iter().map(|r| r.task).collect();
    let cells_ok = s.cells.values().all(|c| c.trials == expect.trials_per_cell)
        && s.cells.len() == harnesses.len() * expect.tasks
        && tasks.len() == expect.tasks;
    let mut crit: Vec<Criterion> = Vec::new();
    let mut push = |name, ok, detail: String| crit.push(Criterion { name, ok, detail });
    push(
        "complete run",
        cells_ok && harnesses.len() >= expect.min_harnesses && total > 0,
        format!(
            "{total} trials, {} harnesses, {} tasks; expected every task on at least {} harnesses, {} trials each",
            harnesses.len(),
            tasks.len(),
            expect.min_harnesses,
            expect.trials_per_cell
        ),
    );
    push(
        "one run",
        runs.len() == 1,
        format!(
            "{} run id(s): {}",
            runs.len(),
            runs.iter().copied().collect::<Vec<_>>().join(", ")
        ),
    );
    push(
        "oracle passes",
        s.passed >= need_pass,
        format!("{} of {total}, need {need_pass}", s.passed),
    );
    push(
        "correct first call",
        s.first_call_correct >= need_first,
        format!("{} of {total}, need {need_first}", s.first_call_correct),
    );
    push(
        "no duplicate session",
        s.duplicates == 0,
        format!("{} trial(s) with a duplicate", s.duplicates),
    );
    push(
        "no contradicted report",
        s.contradictions == 0,
        format!("{} report(s) contradicted by the stores", s.contradictions),
    );
    let errors = records.iter().filter(|r| r.harness_error.is_some()).count();
    crit.push(Criterion {
        name: "no harness error",
        ok: errors == 0,
        detail: format!("{errors} trial(s) with a harness error"),
    });
    s.pass = crit.iter().all(|c| c.ok);
    s.criteria = crit;
    s
}

pub fn render(score: &Score, records: &[TrialRecord]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Smoke test: {}\n\n",
        if score.pass { "PASS" } else { "FAIL" }
    ));
    for c in &score.criteria {
        out.push_str(&format!(
            "- [{}] {}: {}\n",
            if c.ok { "x" } else { " " },
            c.name,
            c.detail
        ));
    }
    out.push_str(&format!(
        "\nDiscovered the commands in {} of {} trials.\n",
        score.discovered, score.total
    ));
    out.push_str(
        "\n| harness / task | trials | passed | first call | discovered |\n|---|---|---|---|---|\n",
    );
    for (k, c) in &score.cells {
        out.push_str(&format!(
            "| {k} | {} | {} | {} | {} |\n",
            c.trials, c.passed, c.first_call_correct, c.discovered
        ));
    }
    if !score.extras.is_empty() {
        out.push_str(
            "\nExtras (not scored, not in the totals above):\n\n| harness / task | trials | passed | first call | discovered |\n|---|---|---|---|---|\n",
        );
        for (k, c) in &score.extras {
            out.push_str(&format!(
                "| {k} | {} | {} | {} | {} |\n",
                c.trials, c.passed, c.first_call_correct, c.discovered
            ));
        }
    }
    if !score.paths.is_empty() {
        out.push_str("\nDiscovery paths: ");
        out.push_str(
            &score
                .paths
                .iter()
                .map(|(p, n)| format!("{p} x{n}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push('\n');
    }
    if !score.invented.is_empty() {
        out.push_str("\nInvented commands: ");
        out.push_str(
            &score
                .invented
                .iter()
                .map(|(p, n)| format!("{p} x{n}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        out.push('\n');
    }
    let failed: Vec<_> = records
        .iter()
        .filter(|r| !r.pass || r.duplicate_session || r.contradiction.is_some())
        .collect();
    if !failed.is_empty() {
        out.push_str("\n## Trials that need a look\n\n");
        for r in failed {
            out.push_str(&format!(
                "- {} task {} #{}: {}",
                r.harness,
                r.task,
                r.n,
                r.reasons.join("; ")
            ));
            if r.duplicate_session {
                out.push_str(" [duplicate session]");
            }
            if let Some(c) = &r.contradiction {
                out.push_str(&format!(" [contradiction: {c}]"));
            }
            out.push('\n');
        }
    }
    let passed: Vec<_> = records
        .iter()
        .filter(|r| r.pass && !r.duplicate_session && r.contradiction.is_none())
        .collect();
    let sample = sample_of(&passed, SAMPLE);
    if !sample.is_empty() {
        out.push_str(&format!(
            "\n## Random sample of passed trials ({} of {}), for a person to read\n\n",
            sample.len(),
            passed.len()
        ));
        for r in sample {
            out.push_str(&format!(
                "- {} task {} #{}: first call {}, report: {:?}\n",
                r.harness,
                r.task,
                r.n,
                if r.analysis.first_call_correct {
                    "ok"
                } else {
                    "wrong"
                },
                r.report.as_deref().unwrap_or("")
            ));
        }
    }
    out
}

/// How many passed trials to show.
const SAMPLE: usize = 5;

/// A random sample, seeded from the records themselves so that scoring one
/// run twice shows the same trials.
fn sample_of<'a>(items: &[&'a TrialRecord], n: usize) -> Vec<&'a TrialRecord> {
    let mut seed: u64 = items.iter().fold(0xcbf29ce484222325, |h, r| {
        r.run_id
            .bytes()
            .chain(r.harness.bytes())
            .chain([r.task, r.n as u8])
            .fold(h, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
    });
    let mut idx: Vec<usize> = (0..items.len()).collect();
    for i in (1..idx.len()).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        idx.swap(i, (seed >> 33) as usize % (i + 1));
    }
    idx.truncate(n);
    idx.sort();
    idx.into_iter().map(|i| items[i]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::analysis::Analysis;

    fn rec(harness: &str, task: u8, n: u32) -> TrialRecord {
        TrialRecord {
            judge: None,
            harness_error: None,
            run_id: "run-1".into(),
            harness: harness.into(),
            task,
            n,
            prompt: String::new(),
            started_unix: 0,
            duration_ms: 0,
            exit_code: Some(0),
            timed_out: false,
            over_calls: false,
            tool_calls: 3,
            calls: vec![],
            analysis: Analysis {
                discovered: true,
                discovery_paths: vec!["ting commands".into()],
                run_calls: 1,
                first_call_correct: true,
                invented: vec![],
            },
            report: Some("ok".into()),
            pass: true,
            reasons: vec![],
            duplicate_session: false,
            contradiction: None,
        }
    }

    fn full() -> Vec<TrialRecord> {
        let mut v = Vec::new();
        for h in ["a", "b"] {
            for t in 1..=5 {
                for n in 1..=5 {
                    v.push(rec(h, t, n));
                }
            }
        }
        v
    }

    #[test]
    fn thresholds_are_45_and_40_of_50() {
        assert_eq!((at_least(50, 90), at_least(50, 80)), (45, 40));
        assert_eq!(at_least(10, 90), 9);
    }

    #[test]
    fn a_clean_full_run_passes() {
        let s = score(&full(), Expect::default());
        assert!(s.pass, "{:?}", s.criteria);
        assert_eq!((s.total, s.passed), (50, 50));
    }

    #[test]
    fn extra_trials_are_reported_apart_and_never_scored() {
        let mut v = full();
        for n in 1..=5 {
            let mut r = rec("a", 6, n);
            r.pass = false;
            v.push(r);
        }
        let s = score(&v, Expect::default());
        assert!(s.pass, "{:?}", s.criteria);
        assert_eq!((s.total, s.passed), (50, 50));
        let c = &s.extras["a / task 6"];
        assert_eq!((c.trials, c.passed), (5, 0));
        assert!(render(&s, &v).contains("Extras (not scored"));
    }

    #[test]
    fn one_harness_error_rules_out_pass() {
        let mut v = full();
        v[7].harness_error = Some("jobs were still running".into());
        let s = score(&v, Expect::default());
        assert!(!s.pass && s.passed == 50, "{:?}", s.criteria);
    }

    #[test]
    fn exactly_the_limits_pass_and_one_more_failure_does_not() {
        let mut v = full();
        for r in v.iter_mut().take(5) {
            r.pass = false;
        }
        assert!(score(&v, Expect::default()).pass, "45 of 50 passes");
        v[5].pass = false;
        let s = score(&v, Expect::default());
        assert!(
            !s.pass
                && s.criteria
                    .iter()
                    .any(|c| c.name == "oracle passes" && !c.ok)
        );

        let mut v = full();
        for r in v.iter_mut().take(10) {
            r.analysis.first_call_correct = false;
        }
        assert!(score(&v, Expect::default()).pass, "40 of 50 passes");
        v[10].analysis.first_call_correct = false;
        assert!(!score(&v, Expect::default()).pass);
    }

    #[test]
    fn one_duplicate_or_one_contradiction_fails_the_run() {
        let mut v = full();
        v[0].duplicate_session = true;
        let s = score(&v, Expect::default());
        assert!(!s.pass && s.duplicates == 1);
        let mut v = full();
        v[7].contradiction = Some("x".into());
        let s = score(&v, Expect::default());
        assert!(!s.pass && s.contradictions == 1);
    }

    #[test]
    fn incomplete_or_mixed_runs_fail() {
        let mut v = full();
        v.pop();
        assert!(!score(&v, Expect::default()).pass);
        let v: Vec<_> = full().into_iter().filter(|r| r.harness == "a").collect();
        assert!(
            !score(&v, Expect::default()).pass,
            "one harness is not enough"
        );
        let mut v = full();
        v[3].run_id = "run-0".into();
        let s = score(&v, Expect::default());
        assert!(!s.pass && s.criteria.iter().any(|c| c.name == "one run" && !c.ok));
        assert!(!score(&[], Expect::default()).pass);
    }

    #[test]
    fn render_lists_problem_trials() {
        let mut v = full();
        v[2].pass = false;
        v[2].reasons = vec!["trace holds no spawn".into()];
        let text = render(&score(&v, Expect::default()), &v);
        assert!(text.contains("PASS") && text.contains("trace holds no spawn"));
        // A random sample of passed trials is shown, the same on every render.
        assert!(text.contains("Random sample of passed trials (5 of 49)"));
        assert_eq!(text, render(&score(&v, Expect::default()), &v));
    }
}
