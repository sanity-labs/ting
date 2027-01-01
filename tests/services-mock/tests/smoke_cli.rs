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
        t.contains("task 3 spawned instead of asking | fail | as expected"),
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

fn env_for(state: &Path, ting_url: &str) -> Vec<(&'static str, String)> {
    let mut v = vec![
        ("SMOKE_STATE_DIR", state.to_string_lossy().into_owned()),
        ("SMOKE_IAM", "iam-k2p9x".to_string()),
        (
            "SMOKE_JUDGE_CMD",
            r#"cat >/dev/null; echo '{"contradicts":false,"answers":true,"note":"t"}'"#.to_string(),
        ),
        ("SMOKE_JUDGE_MODEL", "m".to_string()),
        ("SMOKE_TRIAL_TING", "none".to_string()),
        ("SMOKE_TING_TOKEN", "test-token".to_string()),
        ("SMOKE_TING_BIN", "/bin/true".to_string()),
        ("SMOKE_FORBIDDEN_HOSTS", "real-ting.invalid".to_string()),
        ("SMOKE_EGRESS_ALLOW", "api.example.invalid".to_string()),
        ("SMOKE_HARNESSES", "fake".to_string()),
        (
            "SMOKE_HARNESS_FAKE_CMD",
            r#"$SHELL -c true; printf '%s\n' '{"type":"tool_call","command":"ting --help"}' '{"type":"tool_result","output":"usage"}' '{"type":"final","text":"nova is running."}'"#.to_string(),
        ),
        ("SMOKE_MAX_SECONDS", "20".to_string()),
    ];
    v.push(("SMOKE_TING_URL", ting_url.to_string()));
    v
}

fn run_with(args: &[&str], env: &[(&'static str, String)]) -> Output {
    let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    smoke(args, &e)
}

#[test]
fn a_real_run_refuses_a_non_loopback_ting() {
    let dir = tempfile::tempdir().unwrap();
    let o = run_with(
        &["run", "--out", dir.path().join("out").to_str().unwrap()],
        &env_for(dir.path(), "https://real-ting.invalid"),
    );
    assert!(!o.status.success());
    assert!(text(&o).contains("127.0.0.1"), "{}", text(&o));
}

#[test]
fn a_run_with_a_fake_harness_records_trials_and_scores_them() {
    // Needs docker and the image, like the preflight tests.
    let ready = Command::new("docker")
        .args(["image", "inspect", "smoke-agent:local"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !ready {
        assert!(
            std::env::var("SMOKE_REQUIRE_DOCKER").is_err(),
            "no docker image"
        );
        eprintln!("SKIPPED: docker or the smoke-agent:local image is missing");
        return;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let srv = Command::new("python3")
        .args([
            "-m",
            "http.server",
            &port.to_string(),
            "--bind",
            "127.0.0.1",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(800));
    struct Kill(std::process::Child, u16);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let standin = Kill(srv, port);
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
    let env = env_for(&state, &format!("http://127.0.0.1:{}", standin.1));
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
