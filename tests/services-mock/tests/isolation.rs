//! Isolation, proven from inside the trial container: only the trial's own
//! tingd is reachable, the real server and outside addresses are not, no other
//! ting credential is visible, and a trial's token is refused by every other
//! trial's tingd. Needs TINGD_BIN, TING_BIN, docker and the `smoke-agent:local`
//! image (`docker build -t smoke-agent:local sandbox`); fails when missing.

use std::path::{Path, PathBuf};

use mock_provider::smoke::sandbox::{PREFLIGHT_EXIT, Sandbox};
use mock_provider::smoke::stack::Stack;

fn env(k: &str) -> String {
    std::env::var(k).unwrap_or_else(|_| panic!("{k} must be set for the isolation test"))
}

fn sandbox(real: &str, auth: Vec<(PathBuf, String)>) -> Sandbox {
    Sandbox {
        image: "smoke-agent:local".into(),
        ting_url: String::new(),
        ting_token: String::new(),
        ting: String::new(),
        ting_bin: PathBuf::from(env("TING_BIN")),
        bins: vec![],
        root_skill: None,
        forbidden: vec![real.into()],
        allow: vec!["api.anthropic.com".into()],
        auth,
    }
}

fn stack() -> Stack {
    let mut s = Stack::new(
        Path::new(&env("TINGD_BIN")),
        Path::new(env!("CARGO_BIN_EXE_mock-provider")),
    )
    .unwrap();
    s.start_mock().unwrap();
    s
}

#[test]
fn a_trial_reaches_only_its_own_tingd() {
    let (a, b) = (stack(), stack());
    // The preflight itself: tingd, model host, proxy refusals, no other TING_*.
    let sb = sandbox("real-ting.invalid", vec![]).for_trial(&a);
    let (code, out, err) = sb.run_preflight().unwrap();
    assert_eq!(code, 0, "{out}{err}");
    // From the agent's own command: the other trial's tingd and an outside address fail.
    let probe = format!(
        "curl -sS -o /dev/null --max-time 5 --noproxy '*' http://127.0.0.1:{}/ && echo OTHER_REACHABLE; \
         curl -sS -o /dev/null --max-time 5 --noproxy '*' http://1.1.1.1/ && echo OUTSIDE_REACHABLE; \
         env | grep -F '{}' && echo FOREIGN_TOKEN; true",
        b.port, b.token
    );
    let mut p = sb.prepare(&probe, false, None).unwrap();
    let o = p.cmd.output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        !text.contains("REACHABLE") && !text.contains("FOREIGN_TOKEN"),
        "{text}"
    );
    // A's token means nothing to B's tingd, and the reverse.
    for (base, token) in [(&b.base, &a.token), (&a.base, &b.token)] {
        let r = ureq::post(&format!("{base}/v1/tings"))
            .set("Authorization", &format!("Bearer {token}"))
            .send_json(serde_json::json!({"title": "x"}));
        assert!(matches!(r, Err(ureq::Error::Status(401 | 403, _))), "{r:?}");
    }
}

#[test]
fn the_preflight_fails_on_a_planted_credential_or_a_dead_tingd() {
    let s = stack();
    let t = tempfile::tempdir().unwrap();
    let fake = t.path().join("managed.env");
    std::fs::write(&fake, "export TING_TOKEN=fake\n").unwrap();
    let planted = vec![(fake, ".config/ting/managed.env".to_string())];
    let sb = sandbox("real-ting.invalid", planted).for_trial(&s);
    let (code, _o, err) = sb.run_preflight().unwrap();
    assert_eq!(code, PREFLIGHT_EXIT, "{err}");
    assert!(err.contains("PREFLIGHT FAIL"), "{err}");
    // Checks from inside: the tingd or the proxy dying after setup fails the preflight.
    let sb = sandbox("real-ting.invalid", vec![]).for_trial(&s);
    let mut p = sb.prepare("true", true, None).unwrap();
    drop(s);
    let o = p.cmd.output().unwrap();
    assert_eq!(o.status.code(), Some(PREFLIGHT_EXIT), "dead tingd");
    let s2 = stack();
    let mut p = sb.for_trial(&s2).prepare("true", true, None).unwrap();
    p.stop_egress();
    let o = p.cmd.output().unwrap();
    assert_eq!(o.status.code(), Some(PREFLIGHT_EXIT), "dead proxy");
}

#[test]
fn the_identity_the_cli_derives_is_the_one_joined() {
    let s = stack();
    let uuid = "0f4d2c1e-8b7a-4c3d-9e2f-1a2b3c4d5e6f";
    let sb = sandbox("real-ting.invalid", vec![]).for_trial(&s);
    // Like an agent CLI, the ting CLI takes the identity from the session variable.
    let wrong = "aaaaaaaa-8b7a-4c3d-9e2f-1a2b3c4d5e6f";
    let ting = &s.ting;
    let cmd = format!(
        "echo RIGHT; CLAUDE_CODE_SESSION_ID={uuid} ting commands --in {ting} 2>&1; echo WRONG; CLAUDE_CODE_SESSION_ID={wrong} ting commands --in {ting} 2>&1; true"
    );
    let mut p = sb
        .prepare(&cmd, false, Some(&format!("claude:{uuid}")))
        .unwrap();
    let o = p.cmd.output().unwrap();
    assert_eq!(o.status.code(), Some(0), "preflight");
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    let (right, wrong_out) = out.split_once("WRONG").unwrap();
    assert!(
        right.contains(&s.ting),
        "joined identity lists the trial ting: {out}"
    );
    assert!(
        wrong_out.contains("no_identity"),
        "another session id is not registered: {out}"
    );
}
