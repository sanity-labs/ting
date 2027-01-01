//! The worker lock across real processes: stall, resume and kill.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mock_provider::controller::Controller;
use mock_provider::provider::{Invoke, Lookup, Provider};
use mock_provider::worker::WorkerLock;
use serde_json::{Value, json};

const IAM: &str = "iam-k2p9x";
const TING: &str = "t-12345";
const CALLER: &str = "iam-def23";

struct Env {
    dir: tempfile::TempDir,
    provider: Provider,
    faults: PathBuf,
    children: Vec<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Env {
    fn new(startup_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let provider = Provider::new(dir.path(), IAM);
        Provider::init(&provider.provider_path, IAM).unwrap();
        let faults = dir.path().join("faults.json");
        std::fs::write(&faults, json!({"startup_ms": startup_ms}).to_string()).unwrap();
        Self {
            dir,
            provider,
            faults,
            children: Vec::new(),
        }
    }

    fn worker(&mut self) -> usize {
        let child = Command::new(env!("CARGO_BIN_EXE_mock-provider"))
            .args(["worker", "--dir"])
            .arg(self.dir.path())
            .args(["--iam", IAM])
            .env("MOCK_FAULTS", &self.faults)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        self.children.push(child);
        self.children.len() - 1
    }

    fn spawn_job(&self, key: &str, name: &str) {
        self.provider
            .invoke(&Invoke {
                ting: TING.into(),
                caller: CALLER.into(),
                key: key.into(),
                command: "spawn".into(),
                args: json!({"name": name, "brief": "Summarize /README.md"}),
            })
            .unwrap();
    }

    fn lookup(&self, key: &str) -> Value {
        self.provider
            .lookup(&Lookup {
                ting: TING.into(),
                caller: CALLER.into(),
                key: key.into(),
            })
            .unwrap()
    }

    fn controller(&self) -> Controller {
        Controller::open(&self.provider.controller_path).unwrap()
    }

    fn lock_is_held(&self) -> bool {
        WorkerLock::try_acquire(&self.provider.worker_lock_path())
            .unwrap()
            .is_none()
    }

    fn sessions(&self, name: &str) -> Vec<mock_provider::controller::Session> {
        self.controller().by_name(name).unwrap()
    }
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn signal(child: &Child, sig: i32) {
    assert_eq!(unsafe { libc::kill(child.id() as i32, sig) }, 0);
}

fn submitted(e: &Env, name: &str) -> i64 {
    let s = e.sessions(name);
    s.iter()
        .map(|s| e.controller().submitted_count(s.id).unwrap())
        .sum()
}

const KEY: &str = "Qm3vT8kLp2XcR7nW4yZa9B";

#[test]
fn a_stalled_holder_keeps_the_lock_and_finishes_the_job_once_when_resumed() {
    let mut e = Env::new(2500);
    e.spawn_job(KEY, "nova");
    let a = e.worker();
    wait_for("A to take the lock", Duration::from_secs(10), || {
        e.lock_is_held()
    });
    let b = e.worker();
    // A is in the middle of startup: the session exists and is starting.
    wait_for("A to create the session", Duration::from_secs(10), || {
        !e.sessions("nova").is_empty()
    });
    signal(&e.children[a], libc::SIGSTOP);
    // Well past the startup time, B has run nothing and the job is untouched.
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(e.lookup(KEY)["state"], "started");
    assert_eq!(e.sessions("nova").len(), 1);
    assert_eq!(e.sessions("nova")[0].state, "starting");
    assert_eq!(submitted(&e, "nova"), 0);
    assert!(e.lock_is_held());
    assert!(e.children[b].try_wait().unwrap().is_none());
    // Resume A: it finishes the job, once.
    signal(&e.children[a], libc::SIGCONT);
    wait_for("the job to finish", Duration::from_secs(10), || {
        e.lookup(KEY)["state"] == "done"
    });
    assert_eq!(e.sessions("nova").len(), 1);
    assert_eq!(e.sessions("nova")[0].state, "running");
    assert_eq!(submitted(&e, "nova"), 1);
    let r = e.lookup(KEY);
    assert_eq!(
        (r["state"].as_str(), r["command"].as_str()),
        (Some("done"), Some("spawn"))
    );
}

#[test]
fn killing_the_holder_lets_the_waiting_worker_resume_and_record_once() {
    let mut e = Env::new(2500);
    e.spawn_job(KEY, "nova");
    let a = e.worker();
    wait_for("A to take the lock", Duration::from_secs(10), || {
        e.lock_is_held()
    });
    let _b = e.worker();
    wait_for("A to create the session", Duration::from_secs(10), || {
        !e.sessions("nova").is_empty()
    });
    signal(&e.children[a], libc::SIGKILL);
    e.children[a].wait().unwrap();
    // B takes the lock and resumes from the last committed step.
    wait_for("B to finish the job", Duration::from_secs(15), || {
        e.lookup(KEY)["state"] == "done"
    });
    assert_eq!(e.sessions("nova").len(), 1);
    assert_eq!(e.sessions("nova")[0].state, "running");
    assert_eq!(submitted(&e, "nova"), 1);
    let r = e.lookup(KEY);
    assert_eq!(
        (r["state"].as_str(), r["command"].as_str()),
        (Some("done"), Some("spawn"))
    );
    // The lock is still held, now by B.
    assert!(e.lock_is_held());
}

#[test]
fn a_crash_fault_exits_the_process_and_a_restart_resumes() {
    let mut e = Env::new(1);
    std::fs::write(
        &e.faults,
        json!({"startup_ms": 1, "crash_after_submit": true}).to_string(),
    )
    .unwrap();
    e.spawn_job(KEY, "nova");
    let a = e.worker();
    let status = e.children[a].wait().unwrap();
    assert_eq!(status.code(), Some(86));
    assert_eq!(e.lookup(KEY)["state"], "started");
    assert!(
        !e.lock_is_held(),
        "the kernel released the lock when the process died"
    );
    e.worker();
    wait_for(
        "the restarted worker to finish",
        Duration::from_secs(10),
        || e.lookup(KEY)["state"] == "done",
    );
    assert_eq!(e.sessions("nova").len(), 1);
    assert_eq!(submitted(&e, "nova"), 1);
}
