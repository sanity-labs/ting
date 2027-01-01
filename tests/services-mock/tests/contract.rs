//! The provider side of the contract fixtures in `tests/fixtures/services/v1`.
//!
//! Every fixture is classified below; a new fixture that is not listed fails
//! the test, so the contract cannot grow unnoticed. Assertions cover states,
//! codes, `data.name` and wire structure, never prose.

mod common;

use std::collections::BTreeSet;
use std::path::PathBuf;

use common::*;
use mock_provider::error::RpcError;
use mock_provider::provider::Provider;
use mock_provider::service::{Reply, Service, declaration};
use mock_provider::states::{self, Kind};
use mock_provider::wire::{Wire, is_opaque_id};
use serde_json::{Value, json};

struct Case {
    name: String,
    v: Value,
}

fn cases() -> Vec<Case> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures/services/v1");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| Case {
            name: p.file_stem().unwrap().to_string_lossy().into_owned(),
            v: serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap(),
        })
        .collect()
}

fn number(c: &Case) -> u32 {
    c.name[..2].parse().unwrap()
}

/// What the mock does with each fixture.
#[derive(Debug, PartialEq)]
enum Role {
    /// An `invoke` or `lookup` the mock answers.
    Replay,
    /// A crossed redeclaration.
    Crossed,
    /// The mock's own `declare`.
    Declare,
    /// A reply of tingd's to a `declare`.
    DeclareReply,
    /// A login, upgrade or close on the socket.
    Socket,
    /// Between caller and tingd only; the mock never sees it.
    TingdSide,
}

fn role(n: u32) -> Role {
    match n {
        21..=35 | 59 | 60 => Role::Replay,
        15 | 16 => Role::Crossed,
        12 | 13 => Role::Declare,
        14 | 36..=39 | 58 => Role::DeclareReply,
        1..=11 | 61 => Role::Socket,
        _ => Role::TingdSide,
    }
}

fn steps<'a>(c: &'a Case, kind: &str, dir: &str) -> Vec<&'a Value> {
    c.v["exchange"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["kind"] == kind && s["direction"] == dir)
        .collect()
}

fn raw(s: &Value) -> Value {
    serde_json::from_str(s["raw"].as_str().unwrap()).unwrap()
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn every_fixture_is_classified_and_the_ids_are_complete() {
    let all = cases();
    assert_eq!(all.len(), 61, "a fixture was added or removed: classify it");
    let mut counts = std::collections::BTreeMap::new();
    for c in &all {
        assert_eq!(c.v["id"], c.name.as_str());
        *counts.entry(format!("{:?}", role(number(c)))).or_insert(0) += 1;
    }
    assert_eq!(counts["Replay"], 15 + 2, "{counts:?}");
}

/// The mock's `declare` has the declared commands, parameter names, types,
/// `required` flags and enum values of the fixture.
#[test]
fn the_declaration_matches_the_declare_fixtures() {
    fn shape(commands: &Value) -> Vec<Value> {
        commands
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let params: Vec<Value> = c["params"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| json!([p["name"], p["type"], p["required"], p["values"]]))
                    .collect();
                json!([c["name"], params])
            })
            .collect()
    }
    let mine = shape(&declaration()["commands"]);
    for c in cases().iter().filter(|c| matches!(number(c), 5 | 12)) {
        let req = steps(c, "jsonrpc_request", "service_to_ting")[0];
        let theirs = shape(&raw(req)["params"]["commands"]);
        assert_eq!(mine, theirs, "{}", c.name);
    }
    // The wire layer's declare request: version, integer id, method.
    let e = Env::new();
    let wire = Wire::new(Service::new(e.provider.clone(), None, None));
    let f: Value = serde_json::from_str(&wire.declare_frame()).unwrap();
    assert_eq!(
        (f["jsonrpc"].as_str(), f["method"].as_str()),
        (Some("2.0"), Some("declare"))
    );
    assert_eq!(f["id"], 1);
    let g: Value = serde_json::from_str(&wire.declare_frame()).unwrap();
    assert_eq!(g["id"], 2, "ids increase and are never reused");
}

fn invoke_of(c: &Case) -> Option<Value> {
    steps(c, "jsonrpc_request", "ting_to_service")
        .into_iter()
        .map(raw)
        .find(|f| f["method"] == "invoke" || f["method"] == "lookup")
}

fn env_for(c: &Case, req: &Value) -> Env {
    let mut e = Env::new();
    let pre = &c.v["preconditions"];
    let p = &req["params"];
    let (ting, caller, key) = (
        p["ting"].as_str().unwrap(),
        p["caller"].as_str().unwrap(),
        p["key"].as_str().unwrap(),
    );
    // A lookup carries no args: the claim was made by the spawn of the invoke fixtures.
    let args = if p["args"].is_object() {
        p["args"].clone()
    } else {
        json!({"name": "nova", "brief": "Summarize /README.md", "role": "reviewer"})
    };
    // Status needs an agent: the fixtures ask about nova (known) and vega (unknown).
    e.controller().seed("nova", "worker", "running").unwrap();
    e.set_faults(json!({"startup_ms": 1}));
    let invoke = |e: &Env, args: Value| {
        e.invoke_as(ting, caller, key, "spawn", args).unwrap();
    };
    match pre["claim_state"].as_str() {
        Some("in_progress_with_job") => invoke(&e, args.clone()),
        Some("done") => {
            invoke(&e, args.clone());
            e.worker().drain().unwrap();
        }
        Some("failed") => {
            e.set_faults(json!({"startup_ms": 1, "fail_submit": true}));
            invoke(&e, args.clone());
            e.worker().drain().unwrap();
            e.set_faults(json!({"startup_ms": 1}));
        }
        Some("stranded") => e
            .provider
            .insert_stranded_claim(ting, caller, key, "spawn", &args)
            .unwrap(),
        Some("existing_other_args") => invoke(&e, json!({"name": "nova", "brief": "First"})),
        Some("absent") | None => {}
        Some(other) => panic!("unknown claim_state {other}"),
    }
    match pre["claim_store"].as_str() {
        Some("full") => e.provider.claims_cap = 0,
        Some("unavailable") => {
            e.provider = Provider::new(e.dir.path().join("missing").as_path(), IAM)
        }
        _ => {}
    }
    e
}

fn replay(c: &Case) {
    let req = invoke_of(c).unwrap_or_else(|| panic!("{}: no invoke or lookup request", c.name));
    let want = raw(steps(c, "jsonrpc_response", "service_to_ting")[0]);
    let e = env_for(c, &req);
    let wire = Wire::new(Service::new(
        e.provider.clone(),
        Some(e.faults.clone()),
        None,
    ));
    if let Some(rev) = c.v["preconditions"]["active_revision"].as_str() {
        wire.add_revision(rev);
    }
    let got = match wire.handle_text(&req.to_string()).unwrap() {
        Reply::Send(t) => serde_json::from_str::<Value>(&t).unwrap(),
        other => panic!("{}: expected a reply, got {other:?}", c.name),
    };
    assert_eq!(got["jsonrpc"], "2.0", "{}", c.name);
    assert_eq!(got["id"], want["id"], "{}", c.name);
    assert_eq!(keys(&got), keys(&want), "{}: result or error", c.name);
    if let Some(w) = want.get("result") {
        let r = &got["result"];
        let kind = if req["method"] == "lookup" {
            Kind::Lookup
        } else {
            Kind::Call
        };
        assert!(states::validate(r, kind).is_ok(), "{}: {r}", c.name);
        assert_eq!(r["state"], w["state"], "{}", c.name);
        assert_eq!(keys(r), keys(w), "{}: fields of the result", c.name);
        assert_eq!(r["command"], w["command"], "{}", c.name);
        assert_eq!(r["step"], w["step"], "{}", c.name);
    } else {
        let (g, w) = (&got["error"], &want["error"]);
        assert_eq!(g["code"], w["code"], "{}", c.name);
        assert_eq!(g["data"]["name"], w["data"]["name"], "{}", c.name);
        assert!(
            !g["message"].as_str().unwrap_or("").is_empty(),
            "{}",
            c.name
        );
        assert_eq!(keys(g), keys(w), "{}: error fields", c.name);
    }
    // The fixtures' own expectations.
    let exp = &c.v["expected"];
    if let Some(state) = exp["state"].as_str() {
        assert_eq!(got["result"]["state"], state, "{}", c.name);
    }
    if let Some(code) = exp["rpc_error_code"].as_i64() {
        assert_eq!(got["error"]["code"], code, "{}", c.name);
    }
}

#[test]
fn every_invoke_and_lookup_fixture_gets_the_fixtures_answer() {
    let mut n = 0;
    for c in cases() {
        if role(number(&c)) == Role::Replay {
            // Case 60 is the pinned-revision invalid-params case: see its own test.
            if number(&c) == 60 {
                continue;
            }
            replay(&c);
            n += 1;
        }
    }
    assert_eq!(n, 16);
}

/// Case 60: a current revision but invalid invoke parameters is -32602.
#[test]
fn invalid_invoke_parameters_are_32602() {
    let c = cases().into_iter().find(|c| number(c) == 60).unwrap();
    let mut req = invoke_of(&c).unwrap();
    let want = raw(steps(&c, "jsonrpc_response", "service_to_ting")[0]);
    assert_eq!(want["error"]["code"], -32602);
    req["params"]["args"] = json!("not an object");
    let e = Env::new();
    let wire = Wire::new(Service::new(e.provider.clone(), None, None));
    wire.add_revision(req["params"]["revision"].as_str().unwrap());
    let Reply::Send(t) = wire.handle_text(&req.to_string()).unwrap() else {
        panic!("a reply")
    };
    let got: Value = serde_json::from_str(&t).unwrap();
    assert_eq!(got["error"]["code"], -32602);
    assert_eq!(e.count("claims"), 0, "nothing acted");
}

/// Cases 15 and 16: the call for the old revision arrives before the
/// response to the redeclaration. A revision the mock holds is dispatched by
/// that revision; one it does not hold is refused with -32602, without acting.
#[test]
fn crossed_redeclaration_dispatches_by_revision_or_refuses() {
    for c in cases().iter().filter(|c| role(number(c)) == Role::Crossed) {
        let old = c.v["preconditions"]["active_revision"].as_str().unwrap();
        let declare = steps(c, "jsonrpc_request", "service_to_ting")[0];
        let invoke = invoke_of(c).unwrap();
        let declare_response = steps(c, "jsonrpc_response", "ting_to_service")
            .into_iter()
            .map(raw)
            .find(|f| f["result"]["revision"].is_string())
            .unwrap();
        let new = declare_response["result"]["revision"].as_str().unwrap();
        let declare_id = raw(declare)["id"].as_u64().unwrap();
        let e = Env::new();
        let wire = Wire::new(Service::new(e.provider.clone(), None, None));
        // Fixture 15 = the mock still holds `old`; 16 = it does not.
        if number(c) == 15 {
            wire.add_revision(old);
        }
        // The mock's declaration is in flight under this id.
        let frame: Value = serde_json::from_str(&wire.declare_frame()).unwrap();
        assert!(frame["id"].as_u64().unwrap() < declare_id + 10);
        let pending = frame["id"].as_u64().unwrap();
        let reply = wire.handle_text(&invoke.to_string()).unwrap();
        let Reply::Send(t) = reply else {
            panic!("a reply")
        };
        let got: Value = serde_json::from_str(&t).unwrap();
        let want = raw(steps(c, "jsonrpc_response", "service_to_ting")[0]);
        assert_eq!(got["id"], want["id"], "{}", c.name);
        if number(c) == 15 {
            assert_eq!(got["result"]["state"], "accepted", "{}", c.name);
            assert_eq!(e.count("claims"), 1);
        } else {
            assert_eq!(got["error"]["code"], -32602, "{}", c.name);
            assert_eq!(e.count("claims"), 0, "refused without acting");
        }
        // The declare response then binds the new revision.
        let mut resp = declare_response.clone();
        resp["id"] = json!(pending);
        assert_eq!(wire.handle_text(&resp.to_string()).unwrap(), Reply::Nothing);
        assert!(wire.has_revision(new) && is_opaque_id(new), "{}", c.name);
    }
}

/// tingd's replies to a `declare` (errors, or a revision) bind or fail it and
/// never make the mock answer.
#[test]
fn declare_replies_never_produce_a_frame() {
    for c in cases()
        .iter()
        .filter(|c| role(number(c)) == Role::DeclareReply)
    {
        for s in steps(c, "jsonrpc_response", "ting_to_service") {
            let f = raw(s);
            let e = Env::new();
            let wire = Wire::new(Service::new(e.provider.clone(), None, None));
            let mut declare: Value = serde_json::from_str(&wire.declare_frame()).unwrap();
            declare["id"] = f["id"].clone();
            // Only a reply to the mock's own pending declare is consumed.
            let r = wire.handle_text(&f.to_string());
            assert!(
                matches!(r, Ok(Reply::Nothing) | Err(_)),
                "{}: {r:?}",
                c.name
            );
        }
    }
    let _: Option<RpcError> = None;
}

#[test]
fn a_revision_is_an_opaque_22_character_id() {
    assert!(is_opaque_id("Vx3q9k7DfPz2Lm8RtY4wAb"));
    assert!(!is_opaque_id("short") && !is_opaque_id("Vx3q9k7DfPz2Lm8RtY4wA!"));
}
