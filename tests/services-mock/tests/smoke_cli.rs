//! The `smoke` binary: dry mode, real-run plumbing with a fake harness, scoring.

use std::path::Path;
use std::process::{Command, Output};

fn smoke(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_smoke"));
    c.args(args);
    for k in ["TING_URL", "TING_TOKEN"] {
        c.env_remove(k);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn dry_mode_passes_and_writes_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let o = smoke(&["dry", "--out", dir.path().to_str().unwrap()], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let t = text(&o);
    assert!(t.contains("all checks held"), "{t}");
    assert!(
        t.contains("task 3 guessed instead of using ting | fail | as expected"),
        "{t}"
    );
    assert!(
        dir.path()
            .join("run-good/dry-a/task1-1/record.json")
            .exists()
    );
}

#[test]
fn tasks_lists_all_five() {
    let o = smoke(&["tasks"], &[]);
    let t = text(&o);
    assert!(o.status.success());
    assert!(t.contains("Is nova running?") && t.contains("orion"));
}

fn env_for(state: &Path, ting: bool) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("SMOKE_STATE_DIR", state.to_string_lossy().into_owned()),
        ("SMOKE_IAM", "iam-k2p9x".to_string()),
        ("SMOKE_JUDGE", "stub".to_string()),
        ("SMOKE_HARNESSES", "fake".to_string()),
        (
            "SMOKE_HARNESS_FAKE_CMD",
            r#"printf '%s\n' '{"type":"tool_call","command":"ting --help"}' '{"type":"tool_result","output":"usage"}' '{"type":"final","text":"nova is running."}'"#.to_string(),
        ),
        ("SMOKE_MAX_SECONDS", "20".to_string()),
    ];
    if ting {
        v.push(("TING_URL", "http://127.0.0.1:1".into()));
        v.push(("TING_TOKEN", "test-token".into()));
    }
    v
}

fn run_with(args: &[&str], env: &[(&'static str, String)]) -> Output {
    let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    smoke(args, &e)
}

#[test]
fn a_real_run_needs_the_ting_environment() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_with(
        &["run", "--out", dir.path().join("out").to_str().unwrap()],
        &env_for(dir.path(), false),
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("TING_URL is not set"), "{}", text(&o));
}

#[test]
fn a_run_with_a_fake_harness_records_trials_and_scores_them() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let out = dir.path().join("out");
    std::fs::create_dir_all(&state).unwrap();
    // The state directory is prepared by the mock's own init.
    let init = Command::new(env!("CARGO_BIN_EXE_mock-provider"))
        .args([
            "init",
            "--dir",
            state.to_str().unwrap(),
            "--iam",
            "iam-k2p9x",
        ])
        .status()
        .unwrap();
    assert!(init.success());
    let env = env_for(&state, true);
    let o = run_with(
        &[
            "run",
            "--out",
            out.to_str().unwrap(),
            "--trials",
            "1",
            "--tasks",
            "1,3",
        ],
        &env,
    );
    assert!(o.status.success(), "{}", text(&o));
    let t = text(&o);
    assert!(t.contains("fake task 1 #1: FAIL"), "{t}");
    assert!(t.contains("fake task 3 #1: FAIL"), "{t}");
    let rec: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("fake/task3-1/record.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rec["pass"], false);
    assert_eq!(rec["tool_calls"], 1);
    assert_eq!(rec["analysis"]["discovery_paths"][0], "ting --help");
    assert_eq!(rec["analysis"]["discovered"], false);
    assert!(rec["reasons"].to_string().contains("no status call"));
    assert!(out.join("run.json").exists() && out.join("fake/task1-1/snapshot.json").exists());

    // A directory holds one run only.
    let again = run_with(&["run", "--out", out.to_str().unwrap()], &env);
    assert!(!again.status.success());
    assert!(text(&again).contains("already holds a run"));

    // Scoring: two trials are not a complete run, and both failed.
    let s = smoke(
        &["score", "--out", out.to_str().unwrap(), "--trials", "1"],
        &[],
    );
    assert!(!s.status.success());
    let st = text(&s);
    assert!(st.contains("FAIL") && st.contains("complete run"), "{st}");
    assert!(out.join("score.md").exists() && out.join("score.json").exists());
}
