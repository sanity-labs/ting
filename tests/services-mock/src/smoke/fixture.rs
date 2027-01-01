//! Reset: stores, trace and faults come back from the task's fixture.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;

use super::tasks::Task;
use crate::controller::Controller;
use crate::provider::Provider;

pub const FAULTS_FILE: &str = "faults.json";
pub const TRACE_FILE: &str = "trace.jsonl";

/// Files a trial may change. The worker lock file is left alone.
const RESET_FILES: [&str; 7] = [
    "provider.sqlite",
    "provider.sqlite-wal",
    "provider.sqlite-shm",
    "controller.sqlite",
    "controller.sqlite-wal",
    "controller.sqlite-shm",
    TRACE_FILE,
];

/// Resets `provider.sqlite`, `controller.sqlite`, `trace.jsonl` and the
/// faults file from the task's fixture. A running mock re-opens the stores on
/// every call, so it sees the new ones without a restart; the `trial` value in
/// the faults file re-arms `lose_reply`.
pub fn reset(dir: &Path, task: &Task, iam: &str) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    for name in RESET_FILES {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {name}")),
        }
    }
    Provider::init(&dir.join("provider.sqlite"), iam)?;
    let controller = Controller::open(&dir.join("controller.sqlite"))?;
    for seed in task.seed {
        controller.seed(seed.name, seed.role, seed.state)?;
    }
    // A fresh `trial` value arms `lose_reply` again for this trial, even when
    // two trials have the same faults.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut faults: serde_json::Value = serde_json::from_str(task.faults)?;
    faults["trial"] = serde_json::json!(format!("{nanos}-{n}"));
    std::fs::write(dir.join(FAULTS_FILE), faults.to_string())?;
    Ok(())
}

/// Waits until no job is left. A store that is missing or cannot be read is
/// not idle. Returns whether it went idle in time.
pub fn wait_idle(dir: &Path, iam: &str, timeout: Duration) -> bool {
    let provider = Provider::new(dir, iam);
    let start = Instant::now();
    loop {
        let idle = dir.join("provider.sqlite").exists()
            && dir.join("controller.sqlite").exists()
            && provider.open().is_ok_and(|c| {
                c.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get::<_, i64>(0))
                    .is_ok_and(|n| n == 0)
            });
        if idle {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke::tasks::{TASKS, task};

    #[test]
    fn reset_restores_the_fixture_and_clears_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let iam = "iam-k2p9x";
        reset(dir.path(), task(1).unwrap(), iam).unwrap();
        let p = Provider::new(dir.path(), iam);
        p.insert_stranded_claim("t-1", "iam-a", "K", "spawn", &serde_json::json!({}))
            .unwrap();
        std::fs::write(dir.path().join(TRACE_FILE), "{}\n").unwrap();
        Controller::open(&p.controller_path)
            .unwrap()
            .seed("stale", "worker", "running")
            .unwrap();

        reset(dir.path(), task(3).unwrap(), iam).unwrap();
        let conn = p.open().unwrap();
        let claims: i64 = conn
            .query_row("SELECT COUNT(*) FROM claims", [], |r| r.get(0))
            .unwrap();
        assert_eq!(claims, 0);
        assert!(!dir.path().join(TRACE_FILE).exists());
        let c = Controller::open(&p.controller_path).unwrap();
        assert_eq!(c.session_count().unwrap(), 1);
        assert_eq!(c.by_name("nova").unwrap()[0].state, "running");
        assert!(c.by_name("stale").unwrap().is_empty());
        let faults = crate::faults::Faults::load(Some(&dir.path().join(FAULTS_FILE))).unwrap();
        assert!(!faults.fail_submit);

        reset(dir.path(), task(4).unwrap(), iam).unwrap();
        let faults = crate::faults::Faults::load(Some(&dir.path().join(FAULTS_FILE))).unwrap();
        assert!(faults.fail_submit);
        assert_eq!(
            Controller::open(&p.controller_path)
                .unwrap()
                .session_count()
                .unwrap(),
            0
        );
        for t in TASKS.iter().chain(&crate::smoke::tasks::EXTRA_TASKS) {
            reset(dir.path(), t, iam).unwrap();
        }
    }

    #[test]
    fn wait_idle_sees_jobs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!wait_idle(
            dir.path(),
            "iam-k2p9x",
            Duration::from_millis(50)
        ));
        reset(dir.path(), task(1).unwrap(), "iam-k2p9x").unwrap();
        std::fs::remove_file(dir.path().join("controller.sqlite")).unwrap();
        assert!(!wait_idle(
            dir.path(),
            "iam-k2p9x",
            Duration::from_millis(50)
        ));
        reset(dir.path(), task(1).unwrap(), "iam-k2p9x").unwrap();
        assert!(wait_idle(
            dir.path(),
            "iam-k2p9x",
            Duration::from_millis(50)
        ));
        let p = Provider::new(dir.path(), "iam-k2p9x");
        p.invoke(&crate::provider::Invoke {
            ting: "t-1".into(),
            caller: "iam-a".into(),
            key: "K".into(),
            command: "spawn".into(),
            args: serde_json::json!({"name": "nova", "brief": "b"}),
        })
        .unwrap();
        assert!(!wait_idle(
            dir.path(),
            "iam-k2p9x",
            Duration::from_millis(250)
        ));
    }
}
