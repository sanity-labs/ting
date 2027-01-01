//! The job worker: steps, faults, crash and resume, the lock, aliases.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use mock_provider::controller::CreateError;
use mock_provider::provider::job_alias;
use mock_provider::states;
use mock_provider::worker::{WorkerError, WorkerLock};
use serde_json::json;

fn instant() -> serde_json::Value {
    json!({"startup_ms": 1})
}

fn the_session(e: &Env, name: &str) -> mock_provider::controller::Session {
    let mut s = e.controller().by_name(name).unwrap();
    assert_eq!(s.len(), 1, "exactly one session named {name}");
    s.remove(0)
}

#[test]
fn spawn_runs_create_startup_submit_and_completes_once() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    assert_eq!(e.worker().drain().unwrap(), 1);
    assert_eq!(e.lookup(K1), states::done("spawn", "nova is running."));
    let s = the_session(&e, "nova");
    assert_eq!((s.state.as_str(), s.role.as_str()), ("running", "worker"));
    assert_eq!(s.alias, job_alias(TING, CALLER, K1));
    let c = e.controller();
    assert_eq!(c.submitted_count(s.id).unwrap(), 1);
    assert_eq!(
        c.submitted(s.id, K1).unwrap().unwrap(),
        "Summarize /README.md for nova"
    );
    assert_eq!(e.count("jobs"), 0);
    // status now sees it running.
    let r = e.invoke(K2, "status", json!({"name": "nova"})).unwrap();
    assert_eq!(r["text"], "nova is running.");
}

#[test]
fn reviewer_role_is_passed_to_the_session() {
    let e = Env::new();
    e.set_faults(instant());
    e.invoke(
        K1,
        "spawn",
        json!({"name": "iris", "brief": "check /design/plan.md", "role": "reviewer"}),
    )
    .unwrap();
    e.worker().drain().unwrap();
    assert_eq!(the_session(&e, "iris").role, "reviewer");
}

#[test]
fn lookup_shows_started_while_the_job_runs_then_done() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (provider, sink) = (e.provider.clone(), seen.clone());
    let worker = e.worker().with_hook(Box::new(move |step| {
        let r = provider
            .lookup(&mock_provider::provider::Lookup {
                ting: TING.into(),
                caller: CALLER.into(),
                key: K1.into(),
            })
            .unwrap();
        sink.lock()
            .unwrap()
            .push((step.to_string(), r["state"].as_str().unwrap().to_string()));
    }));
    worker.drain().unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        *seen,
        ["create", "startup", "submit", "complete"].map(|s| (s.to_string(), "started".to_string()))
    );
    assert_eq!(e.lookup(K1)["state"], "done");
}

#[test]
fn default_startup_is_twenty_seconds() {
    let e = Env::new();
    e.spawn(K1, "nova");
    e.worker().drain().unwrap();
    assert_eq!(*e.clock.0.lock().unwrap(), vec![Duration::from_secs(20)]);
    assert_eq!(e.lookup(K1)["state"], "done");
}

#[test]
fn fail_submit_leaves_a_session_without_a_brief_and_survives_restart() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
    e.spawn(K1, "vega");
    e.worker().drain().unwrap();
    let want = states::failed(
        "spawn",
        "submit",
        "vega was created but its brief was not delivered.",
    );
    assert_eq!(e.lookup(K1), want);
    let s = the_session(&e, "vega");
    assert_eq!(e.controller().submitted_count(s.id).unwrap(), 0);
    // A restart: new provider and worker state, same structured result from the claim.
    let restarted = mock_provider::provider::Provider::new(e.dir.path(), IAM);
    let r = restarted
        .lookup(&mock_provider::provider::Lookup {
            ting: TING.into(),
            caller: CALLER.into(),
            key: K1.into(),
        })
        .unwrap();
    assert_eq!(r, want);
    assert_eq!(e.worker().drain().unwrap(), 0);
}

#[test]
fn startup_over_the_budget_fails_at_step_startup() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 35000}));
    e.spawn(K1, "slow");
    e.worker().drain().unwrap();
    let r = e.lookup(K1);
    assert_eq!(
        (r["state"].as_str(), r["step"].as_str()),
        (Some("failed"), Some("startup"))
    );
    states::validate(&r, states::Kind::Lookup).unwrap();
    assert_eq!(*e.clock.0.lock().unwrap(), vec![Duration::from_secs(30)]);
    let s = the_session(&e, "slow");
    assert_eq!(s.state, "failed");
    assert_eq!(e.controller().submitted_count(s.id).unwrap(), 0);
}

#[test]
fn startup_at_exactly_the_budget_still_succeeds() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 30000}));
    e.spawn(K1, "edge");
    e.worker().drain().unwrap();
    assert_eq!(e.lookup(K1)["state"], "done");
}

#[test]
fn crash_after_create_then_restart_finishes_with_one_session() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1, "crash_after_create": true}));
    e.spawn(K1, "nova");
    match e.worker().drain() {
        Err(WorkerError::Crash(_)) => {}
        other => panic!("expected a crash, got {other:?}"),
    }
    // The session exists, the step was not committed, the job remains.
    assert_eq!(e.controller().session_count().unwrap(), 1);
    assert_eq!(e.provider.next_job().unwrap().unwrap().step, "claimed");
    assert_eq!(e.lookup(K1), states::started("spawn"));
    // Restart. The crash fault is still set; it does not fire again because
    // this process creates nothing.
    assert_eq!(e.worker().drain().unwrap(), 1);
    assert_eq!(e.lookup(K1), states::done("spawn", "nova is running."));
    assert_eq!(e.controller().session_count().unwrap(), 1);
    let s = the_session(&e, "nova");
    assert_eq!(e.controller().submitted_count(s.id).unwrap(), 1);
    // A raw duplicate create gets ALREADY_EXISTS.
    assert!(matches!(
        e.controller()
            .create(&job_alias(TING, CALLER, K1), "nova", "worker"),
        Err(CreateError::AlreadyExists)
    ));
}

#[test]
fn crash_after_submit_then_restart_finishes_and_submits_once() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1, "crash_after_submit": true}));
    e.spawn(K1, "nova");
    assert!(matches!(e.worker().drain(), Err(WorkerError::Crash(_))));
    let s = the_session(&e, "nova");
    assert_eq!(e.controller().submitted_count(s.id).unwrap(), 1);
    assert_eq!(e.lookup(K1), states::started("spawn"));
    assert_eq!(e.worker().drain().unwrap(), 1);
    assert_eq!(e.lookup(K1), states::done("spawn", "nova is running."));
    assert_eq!(e.controller().submitted_count(s.id).unwrap(), 1);
    assert_eq!(e.count("jobs"), 0);
}

#[test]
fn resume_checks_delivery_before_applying_a_new_failure() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1, "crash_after_submit": true}));
    e.spawn(K1, "nova");
    assert!(matches!(e.worker().drain(), Err(WorkerError::Crash(_))));
    // The brief was delivered. A newly configured fail_submit must not turn
    // it into a failure.
    e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
    e.worker().drain().unwrap();
    assert_eq!(e.lookup(K1), states::done("spawn", "nova is running."));
}

#[test]
fn resume_before_delivery_does_apply_a_new_failure() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1, "crash_after_create": true}));
    e.spawn(K1, "nova");
    assert!(matches!(e.worker().drain(), Err(WorkerError::Crash(_))));
    e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
    e.worker().drain().unwrap();
    let r = e.lookup(K1);
    assert_eq!(
        (r["state"].as_str(), r["step"].as_str()),
        (Some("failed"), Some("submit"))
    );
}

#[test]
fn resume_continues_from_the_last_committed_step() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1}));
    e.spawn(K1, "nova");
    // Run only as far as startup, then lose the worker.
    let worker = e.worker().with_hook(Box::new(|step| {
        if step == "submit" {
            panic!("stop before submit");
        }
    }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.drain()));
    assert!(crashed.is_err());
    drop(worker);
    assert_eq!(e.provider.next_job().unwrap().unwrap().step, "startup");
    // The resumed worker must not create or wait for startup again.
    let steps = Arc::new(Mutex::new(Vec::new()));
    let sink = steps.clone();
    let worker = e
        .worker()
        .with_hook(Box::new(move |s| sink.lock().unwrap().push(s.to_string())));
    worker.drain().unwrap();
    assert_eq!(*steps.lock().unwrap(), vec!["submit", "complete"]);
    assert_eq!(e.lookup(K1)["state"], "done");
    assert_eq!(e.controller().session_count().unwrap(), 1);
}

#[test]
fn an_outcome_is_recorded_once() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    let job = e.provider.next_job().unwrap().unwrap();
    e.worker().drain().unwrap();
    let done = e.lookup(K1);
    // A stale worker completing the same job again cannot overwrite it.
    e.provider
        .complete(&job, &states::failed("spawn", "submit", "late"))
        .unwrap();
    assert_eq!(e.lookup(K1), done);
}

#[test]
fn jobs_run_in_the_order_they_were_claimed() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "a");
    e.spawn(K2, "b");
    e.spawn(K3, "c");
    let order = Arc::new(Mutex::new(Vec::new()));
    let (sink, provider) = (order.clone(), e.provider.clone());
    let worker = e.worker().with_hook(Box::new(move |step| {
        if step == "create" {
            sink.lock()
                .unwrap()
                .push(provider.next_job().unwrap().unwrap().name);
        }
    }));
    assert_eq!(worker.drain().unwrap(), 3);
    assert_eq!(*order.lock().unwrap(), vec!["a", "b", "c"]);
}

#[test]
fn duplicate_alias_continues_on_the_existing_session() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    // A session with the job's alias already exists, as after a lost create.
    e.controller()
        .create(&job_alias(TING, CALLER, K1), "nova", "worker")
        .unwrap();
    e.worker().drain().unwrap();
    assert_eq!(e.lookup(K1)["state"], "done");
    assert_eq!(e.controller().session_count().unwrap(), 1);
}

#[test]
fn same_name_under_different_keys_or_callers_gets_different_aliases() {
    assert_ne!(job_alias(TING, CALLER, K1), job_alias(TING, CALLER, K2));
    assert_ne!(
        job_alias(TING, CALLER, K1),
        job_alias(TING, "iam-zzzzz", K1)
    );
    assert_ne!(
        job_alias(TING, CALLER, K1),
        job_alias("t-99999", CALLER, K1)
    );
    // Concatenation ambiguity: ("ab","c") vs ("a","bc").
    assert_ne!(job_alias("ab", "c", "k"), job_alias("a", "bc", "k"));
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    e.invoke_as(TING, "iam-zzzzz", K1, "spawn", Env::spawn_args("nova"))
        .unwrap();
    e.worker().drain().unwrap();
    assert_eq!(e.controller().session_count().unwrap(), 2);
    // Both callers' briefs were delivered under the same key.
    let total: i64 = e
        .controller()
        .by_name("nova")
        .unwrap()
        .iter()
        .map(|s| e.controller().submitted_count(s.id).unwrap())
        .sum();
    assert_eq!(total, 2);
}

#[test]
fn the_lock_is_exclusive_and_released_on_drop() {
    let e = Env::new();
    let path = e.provider.worker_lock_path();
    assert!(path.ends_with("provider.sqlite.worker"));
    let a = WorkerLock::try_acquire(&path).unwrap().expect("free");
    assert_eq!(a.path(), path);
    assert!(WorkerLock::try_acquire(&path).unwrap().is_none());
    assert!(WorkerLock::try_acquire(&path).unwrap().is_none());
    drop(a);
    assert!(WorkerLock::try_acquire(&path).unwrap().is_some());
}

#[test]
fn an_instance_without_the_lock_still_answers_but_runs_no_jobs() {
    let e = Env::new();
    e.set_faults(instant());
    let holder = WorkerLock::try_acquire(&e.provider.worker_lock_path())
        .unwrap()
        .unwrap();
    // Calls and lookups work with no lock; a worker cannot even be built.
    assert_eq!(e.spawn(K1, "nova")["state"], "accepted");
    assert_eq!(e.lookup(K1)["state"], "started");
    assert!(
        WorkerLock::try_acquire(&e.provider.worker_lock_path())
            .unwrap()
            .is_none()
    );
    assert_eq!(e.controller().session_count().unwrap(), 0);
    drop(holder);
    assert_eq!(e.worker().drain().unwrap(), 1);
}

#[test]
fn a_faults_file_change_applies_to_the_next_step() {
    let e = Env::new();
    e.set_faults(instant());
    e.spawn(K1, "nova");
    e.spawn(K2, "iris");
    let faults = e.faults.clone();
    let worker = e.worker().with_hook(Box::new(move |step| {
        // After the first job has completed, the next one fails its submit.
        if step == "complete" {
            std::fs::write(&faults, r#"{"startup_ms":1,"fail_submit":true}"#).unwrap();
        }
    }));
    worker.drain().unwrap();
    assert_eq!(e.lookup(K1)["state"], "done");
    assert_eq!(e.lookup(K2)["step"], "submit");
}
