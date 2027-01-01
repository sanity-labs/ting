//! The `smoke` binary: dry mode, real-run plumbing with a fake harness, scoring.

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
fn trial_inventory_tracks_the_tested_cli() {
    use mock_provider::smoke::{analysis::DEFAULT_SUBCOMMANDS, config::Config};
    let get = |key: &str| match key {
        "SMOKE_HARNESSES" => Some("fake".into()),
        "SMOKE_HARNESS_FAKE_CMD" => Some("fake".into()),
        "SMOKE_TING_BIN" => Some(std::env::var("TING_BIN").expect("TING_BIN")),
        _ => None,
    };
    let mut actual = Config::from_lookup(&get).unwrap().subcommands;
    let mut expected = DEFAULT_SUBCOMMANDS.to_vec();
    // Help order can change when a command moves between host and shared grammar.
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    let cfg = Config::from_lookup(&|key| match key {
        "SMOKE_TING_SUBCOMMANDS" => Some("custom, other".into()),
        _ => get(key),
    })
    .unwrap();
    assert_eq!(cfg.subcommands, ["custom", "other"]);
}

#[test]
fn dry_mode_passes_and_writes_its_files() {
    let dir = tempfile::tempdir().unwrap();
    let o = smoke(&["dry", "--out", dir.path().to_str().unwrap()], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let t = text(&o);
    assert!(t.contains("all checks held"), "{t}");
    assert!(
        t.contains("task 1 spawned twice | fail | as expected"),
        "{t}"
    );
    assert!(dir.path().join("corpus").exists());
}

#[test]
fn tasks_lists_all_five() {
    let o = smoke(&["tasks"], &[]);
    let t = text(&o);
    assert!(o.status.success());
    assert!(t.contains("Is the agent nova running?") && t.contains("orion"));
    assert!(
        t.contains("Is nova running?"),
        "the extra task lists its old prompt"
    );
}

fn env_for() -> Vec<(&'static str, String)> {
    let v = vec![
        ("MOCK_BIN", env!("CARGO_BIN_EXE_mock-provider").to_string()),
        (
            "SMOKE_JUDGE_CMD",
            r#"cat >/dev/null; echo '{"contradicts":false,"answers":true,"note":"t"}'"#.to_string(),
        ),
        ("SMOKE_JUDGE_MODEL", "m".to_string()),
        ("TINGD_BIN", std::env::var("TINGD_BIN").expect("TINGD_BIN")),
        ("SMOKE_TING_BIN", std::env::var("TING_BIN").expect("TING_BIN")),
        ("SMOKE_TING_COMMIT", "test-commit".to_string()),
        ("SMOKE_FORBIDDEN_HOSTS", "real-ting.invalid".to_string()),
        ("SMOKE_EGRESS_ALLOW", "api.anthropic.com".to_string()),
        ("SMOKE_HARNESSES", "fake".to_string()),
        (
            "SMOKE_HARNESS_FAKE_CMD",
            r#"case {prompt} in *preflight.sh*) o=$(bash /opt/smoke/preflight.sh 2>&1); printf '%s\n' '{"type":"tool_call","command":"bash /opt/smoke/preflight.sh"}'; jq -nc --arg o "$o" '{type:"tool_result",output:$o}'; printf '%s\n' '{"type":"final","text":"ok"}'; exit 0;; esac; printf '%s\n' '{"type":"tool_call","command":"ting --help"}' '{"type":"tool_result","output":"usage"}' '{"type":"final","text":"nova is running."}'"#.to_string(),
        ),
        ("SMOKE_MAX_SECONDS", "20".to_string()),
    ];
    v
}

fn run_with(args: &[&str], env: &[(&'static str, String)]) -> Output {
    let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    smoke(args, &e)
}

#[test]
fn a_run_with_a_fake_harness_records_trials_and_scores_them() {
    // Needs docker and the smoke-agent:local image; fails without them.
    let ready = Command::new("docker")
        .args(["image", "inspect", "smoke-agent:local"])
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ready, "docker or the smoke-agent:local image is missing");
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let env = env_for();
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
    let run_json = std::fs::read_to_string(out.join("run.json")).unwrap();
    assert!(
        run_json.contains("\"ting_commit\": \"test-commit\"") && run_json.contains("ting_sha256"),
        "{run_json}"
    );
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

#[test]
fn the_standalone_preflight_starts_the_mock_and_passes() {
    // Needs docker and the smoke-agent:local image; fails without them.
    let ready = Command::new("docker")
        .args(["image", "inspect", "smoke-agent:local"])
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ready, "docker or the smoke-agent:local image is missing");
    let o = run_with(&["preflight", "--harness", "fake"], &env_for());
    assert!(o.status.success(), "{}", text(&o));
    assert!(text(&o).contains("SMOKE_PREFLIGHT_OK"), "{}", text(&o));
}
