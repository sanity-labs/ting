//! The recovery rules of spec §9, in order, and the claim store around them.

mod common;

use common::*;
use mock_provider::error::{CLAIMS_FULL, CLAIMS_UNAVAILABLE, KEY_REUSED, NO_SUCH_AGENT};
use mock_provider::provider::Provider;
use mock_provider::states::{self, Kind};
use serde_json::json;

#[test]
fn rule5_new_claim_saves_claim_and_job_and_answers_accepted() {
    let e = Env::new();
    let r = e.spawn(K1, "nova");
    assert_eq!(r, states::accepted("spawn", "Starting nova (worker)."));
    assert_eq!((e.count("claims"), e.count("jobs")), (1, 1));
    let r = e
        .invoke(
            K2,
            "spawn",
            json!({"name": "iris", "brief": "b", "role": "reviewer"}),
        )
        .unwrap();
    assert_eq!(r["text"], "Starting iris (reviewer).");
}

#[test]
fn rule5_accepted_is_only_the_first_reply() {
    let e = Env::new();
    assert_eq!(e.spawn(K1, "nova")["state"], "accepted");
    // A repeat is rule 4: the job exists, so `started`, never `accepted`.
    assert_eq!(e.spawn(K1, "nova"), states::started("spawn"));
    assert_eq!(e.spawn(K1, "nova"), states::started("spawn"));
    assert_eq!((e.count("claims"), e.count("jobs")), (1, 1));
}

#[test]
fn rule5_command_without_a_job_acts_in_the_transaction() {
    let e = Env::new();
    e.controller().seed("nova", "worker", "running").unwrap();
    let r = e.invoke(K1, "status", json!({"name": "nova"})).unwrap();
    assert_eq!(r, states::done("status", "nova is running."));
    assert_eq!((e.count("claims"), e.count("jobs")), (1, 0));
    // The stored result is returned unchanged, even after the agent changed.
    let c = e.controller();
    let s = c.by_name("nova").unwrap().remove(0);
    c.set_state(s.id, "failed").unwrap();
    assert_eq!(e.invoke(K1, "status", json!({"name": "nova"})).unwrap(), r);
    assert_eq!(e.lookup(K1), r);
}

#[test]
fn status_reports_starting_and_failed_agents() {
    let e = Env::new();
    e.controller().seed("a", "worker", "starting").unwrap();
    e.controller().seed("b", "worker", "failed").unwrap();
    assert_eq!(
        e.invoke(K1, "status", json!({"name": "a"})).unwrap()["text"],
        "a is starting."
    );
    assert_eq!(
        e.invoke(K2, "status", json!({"name": "b"})).unwrap()["text"],
        "b has failed."
    );
}

#[test]
fn status_of_unknown_agent_is_service_error_2001_and_stores_no_claim() {
    let e = Env::new();
    let err = e.invoke(K1, "status", json!({"name": "vega"})).unwrap_err();
    assert_eq!(err.code, NO_SUCH_AGENT);
    assert_eq!(err.to_json()["data"]["name"], "no_such_agent");
    assert_eq!(e.count("claims"), 0);
}

#[test]
fn rule2_other_command_or_arguments_is_key_reused() {
    let e = Env::new();
    e.spawn(K1, "nova");
    let other_args = e.invoke(K1, "spawn", Env::spawn_args("iris")).unwrap_err();
    assert_eq!(other_args.code, KEY_REUSED);
    assert_eq!(other_args.to_json()["data"]["name"], "key_reused");
    // An explicit default role is different canonical arguments.
    let mut args = Env::spawn_args("nova");
    args["role"] = json!("worker");
    assert_eq!(e.invoke(K1, "spawn", args).unwrap_err().code, KEY_REUSED);
    let other_cmd = e.invoke(K1, "status", json!({"name": "nova"})).unwrap_err();
    assert_eq!(other_cmd.code, KEY_REUSED);
    assert_eq!(e.count("claims"), 1);
}

#[test]
fn rule2_compares_canonical_arguments_not_key_order() {
    let e = Env::new();
    e.invoke(
        K1,
        "spawn",
        json!({"name": "nova", "brief": "b", "role": "reviewer"}),
    )
    .unwrap();
    let reordered: serde_json::Value =
        serde_json::from_str(r#"{"role":"reviewer","brief":"b","name":"nova"}"#).unwrap();
    assert_eq!(
        e.invoke(K1, "spawn", reordered).unwrap(),
        states::started("spawn")
    );
}

#[test]
fn rule2_comes_before_rule3() {
    let e = Env::new();
    e.spawn(K1, "nova");
    e.worker().drain().unwrap();
    assert_eq!(e.lookup(K1)["state"], "done");
    let err = e.invoke(K1, "spawn", Env::spawn_args("iris")).unwrap_err();
    assert_eq!(err.code, KEY_REUSED);
}

#[test]
fn rule3_done_and_failed_results_are_returned_unchanged() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1}));
    e.spawn(K1, "nova");
    e.worker().drain().unwrap();
    let done = states::done("spawn", "nova is running.");
    assert_eq!(e.spawn(K1, "nova"), done);
    assert_eq!(e.lookup(K1), done);

    e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
    e.spawn(K2, "vega");
    e.worker().drain().unwrap();
    let failed = states::failed(
        "spawn",
        "submit",
        "vega was created but its brief was not delivered.",
    );
    assert_eq!(e.spawn(K2, "vega"), failed);
    assert_eq!(e.lookup(K2), failed);
    assert_eq!((e.count("jobs"), e.count("claims")), (0, 2));
}

#[test]
fn rule4_job_means_started_and_no_job_means_stranded() {
    let e = Env::new();
    e.spawn(K1, "nova");
    assert_eq!(e.lookup(K1), states::started("spawn"));

    e.provider
        .insert_stranded_claim(TING, CALLER, K2, "spawn", &Env::spawn_args("orion"))
        .unwrap();
    assert_eq!(e.lookup(K2), states::stranded("spawn"));
    // A repeat of the stranded call answers from the claim and never acts.
    assert_eq!(e.spawn(K2, "orion"), states::stranded("spawn"));
    assert_eq!(e.spawn(K2, "orion"), states::stranded("spawn"));
    assert_eq!((e.count("claims"), e.count("jobs")), (2, 1));
    assert_eq!(
        e.worker().drain().unwrap(),
        1,
        "only the first key has a job"
    );
    assert_eq!(e.controller().session_count().unwrap(), 1);
    assert_eq!(e.lookup(K2), states::stranded("spawn"));
}

#[test]
fn claim_and_job_are_saved_together_or_not_at_all() {
    let e = Env::new();
    e.provider
        .open()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER no_jobs BEFORE INSERT ON jobs BEGIN SELECT RAISE(ABORT, 'no'); END;",
        )
        .unwrap();
    let err = e.invoke(K1, "spawn", Env::spawn_args("nova")).unwrap_err();
    assert_eq!(err.code, CLAIMS_UNAVAILABLE);
    assert_eq!((e.count("claims"), e.count("jobs")), (0, 0));
    assert_eq!(e.lookup(K1), states::none());
}

#[test]
fn scope_is_ting_caller_and_key() {
    let e = Env::new();
    e.spawn(K1, "nova");
    // Other ting or caller: a miss, and the same key is free to use there.
    assert_eq!(e.lookup_as("t-99999", CALLER, K1), states::none());
    assert_eq!(e.lookup_as(TING, "iam-zzzzz", K1), states::none());
    let r = e
        .invoke_as("t-99999", CALLER, K1, "spawn", Env::spawn_args("other"))
        .unwrap();
    assert_eq!(r["state"], "accepted");
    let r = e
        .invoke_as(TING, "iam-zzzzz", K1, "spawn", Env::spawn_args("third"))
        .unwrap();
    assert_eq!(r["state"], "accepted");
    assert_eq!(e.count("claims"), 3);
    // key_reused never reveals work done elsewhere: same key, other ting, new args is simply new.
    assert_eq!(e.lookup(K1), states::started("spawn"));
}

#[test]
fn lookup_miss_is_none_and_never_creates_a_claim() {
    let e = Env::new();
    assert_eq!(e.lookup(K1), states::none());
    assert_eq!(e.count("claims"), 0);
}

#[test]
fn capacity_only_refuses_new_claims() {
    let mut e = Env::new();
    e.provider.claims_cap = 2;
    e.spawn(K1, "nova");
    e.provider
        .insert_stranded_claim(TING, CALLER, K2, "spawn", &Env::spawn_args("orion"))
        .unwrap();
    // At the cap: new claims are refused, for either command.
    let full = e.invoke(K3, "spawn", Env::spawn_args("iris")).unwrap_err();
    assert_eq!(full.code, CLAIMS_FULL);
    assert_eq!(full.to_json()["data"]["name"], "claims_full");
    e.controller().seed("nova", "worker", "running").unwrap();
    assert_eq!(
        e.invoke(K3, "status", json!({"name": "nova"}))
            .unwrap_err()
            .code,
        CLAIMS_FULL
    );
    // Old claims still answer: repeats, stranded, key_reused and lookups.
    assert_eq!(e.spawn(K1, "nova"), states::started("spawn"));
    assert_eq!(e.spawn(K2, "orion"), states::stranded("spawn"));
    assert_eq!(
        e.invoke(K1, "spawn", Env::spawn_args("iris"))
            .unwrap_err()
            .code,
        KEY_REUSED
    );
    assert_eq!(e.lookup(K1), states::started("spawn"));
    assert_eq!(e.lookup(K3), states::none());
    // Finishing a job needs no new claim, and nothing old is dropped.
    e.worker().drain().unwrap();
    assert_eq!(e.lookup(K1)["state"], "done");
    assert_eq!(e.count("claims"), 2);
}

#[test]
fn capacity_default_is_one_hundred_thousand() {
    let e = Env::new();
    assert_eq!(e.provider.claims_cap, 100_000);
}

#[test]
fn missing_file_or_other_iam_is_claims_unavailable_and_nothing_is_created() {
    let e = Env::new();
    // Different IAM.
    let other = Provider::new(e.dir.path(), "iam-other");
    let err = other
        .invoke(&mock_provider::provider::Invoke {
            ting: TING.into(),
            caller: CALLER.into(),
            key: K1.into(),
            command: "spawn".into(),
            args: Env::spawn_args("nova"),
        })
        .unwrap_err();
    assert_eq!(err.code, CLAIMS_UNAVAILABLE);
    assert_eq!(
        other
            .lookup(&mock_provider::provider::Lookup {
                ting: TING.into(),
                caller: CALLER.into(),
                key: K1.into()
            })
            .unwrap_err()
            .code,
        CLAIMS_UNAVAILABLE
    );
    // Missing file: refused, and not created by the call.
    let empty = tempfile::tempdir().unwrap();
    let missing = Provider::new(empty.path(), IAM);
    assert_eq!(
        missing
            .invoke(&mock_provider::provider::Invoke {
                ting: TING.into(),
                caller: CALLER.into(),
                key: K1.into(),
                command: "spawn".into(),
                args: Env::spawn_args("nova"),
            })
            .unwrap_err()
            .code,
        CLAIMS_UNAVAILABLE
    );
    assert!(!missing.provider_path.exists());
    // The file deleted under a running provider is noticed on the next call.
    std::fs::remove_file(&e.provider.provider_path).unwrap();
    assert_eq!(
        e.invoke(K1, "spawn", Env::spawn_args("nova"))
            .unwrap_err()
            .code,
        CLAIMS_UNAVAILABLE
    );
}

#[test]
fn init_records_the_iam_and_refuses_another() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("provider.sqlite");
    Provider::init(&path, IAM).unwrap();
    Provider::init(&path, IAM).unwrap();
    assert!(Provider::init(&path, "iam-other").is_err());
}

#[test]
fn malformed_arguments_are_invalid_params_and_store_nothing() {
    let e = Env::new();
    for (cmd, args) in [
        ("spawn", json!({"name": "nova"})),
        (
            "spawn",
            json!({"name": "nova", "brief": "b", "role": "boss"}),
        ),
        ("spawn", json!({"name": "nova", "brief": "b", "extra": 1})),
        ("spawn", json!({"name": 3, "brief": "b"})),
        ("status", json!({})),
        ("status", json!("nova")),
        ("list", json!({})),
    ] {
        let err = e.invoke(K1, cmd, args).unwrap_err();
        assert_eq!(err.code, -32602, "{cmd}");
    }
    assert_eq!(e.count("claims"), 0);
}

#[test]
fn every_answer_validates_against_the_state_table() {
    let e = Env::new();
    e.controller().seed("nova", "worker", "running").unwrap();
    e.set_faults(json!({"startup_ms": 1}));
    let mut calls = vec![e.spawn(K1, "iris"), e.spawn(K1, "iris")];
    calls.push(e.invoke(K2, "status", json!({"name": "nova"})).unwrap());
    e.provider
        .insert_stranded_claim(TING, CALLER, K3, "spawn", &Env::spawn_args("orion"))
        .unwrap();
    calls.push(e.spawn(K3, "orion"));
    let mut lookups = vec![
        e.lookup(K1),
        e.lookup(K3),
        e.lookup("Zz3vT8kLp2XcR7nW4yZa9B"),
    ];
    e.worker().drain().unwrap();
    calls.push(e.spawn(K1, "iris"));
    lookups.extend([e.lookup(K1), e.lookup(K2)]);
    e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
    let k4 = "Dd3vT8kLp2XcR7nW4yZa9B";
    e.spawn(k4, "vega");
    e.worker().drain().unwrap();
    calls.push(e.spawn(k4, "vega"));
    lookups.push(e.lookup(k4));
    for c in &calls {
        states::validate(c, Kind::Call).unwrap_or_else(|m| panic!("{c}: {m}"));
    }
    for l in &lookups {
        states::validate(l, Kind::Lookup).unwrap_or_else(|m| panic!("{l}: {m}"));
    }
    let seen: std::collections::BTreeSet<_> = calls
        .iter()
        .chain(&lookups)
        .map(|r| r["state"].as_str().unwrap().to_string())
        .collect();
    for s in ["accepted", "started", "done", "failed", "stranded", "none"] {
        assert!(seen.contains(s), "state {s} not exercised");
    }
}
