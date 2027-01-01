//! The frame seam, driven with the §8 example frames.

mod common;

use common::*;
use mock_provider::service::{Reply, Service, declaration};
use mock_provider::trace::Trace;
use serde_json::{Value, json};

fn service(e: &Env) -> Service {
    Service::new(
        e.provider.clone(),
        Some(e.faults.clone()),
        Some(Trace::new(e.dir.path().join("trace.jsonl"))),
    )
}

fn send(s: &Service, frame: Value) -> Value {
    match s.handle_frame(&frame.to_string()).unwrap() {
        Reply::Send(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected a reply, got {other:?}"),
    }
}

fn invoke_frame(id: i64, key: &str, command: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"invoke","params":{
        "ting":TING,"caller":CALLER,"key":key,"command":command,
        "revision":"Vx3q9k7DfPz2Lm8RtY4wAb","args":args}})
}

fn lookup_frame(id: i64, key: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"lookup","params":{"ting":TING,"caller":CALLER,"key":key}})
}

#[test]
fn declaration_is_exactly_the_spec_frame() {
    let spec: Value = serde_json::from_str(
        r#"{"jsonrpc":"2.0","id":1,"method":"declare","params":{"commands":[
  {"name":"spawn","doc":"Start an agent with a brief.\n\nReplies at once; check progress with ting lookup.",
   "params":[{"name":"name","type":"text","required":true,"doc":"Agent name"},
             {"name":"brief","type":"text","required":true,"doc":"First message"},
             {"name":"role","type":"enum","values":["worker","reviewer"],"doc":"Agent role (default worker)"}]},
  {"name":"status","doc":"Show whether an agent is running.",
   "params":[{"name":"name","type":"text","required":true,"doc":"Agent name"}]}]}}"#,
    )
    .unwrap();
    assert_eq!(declaration(), spec["params"]);
}

#[test]
fn spec_examples_invoke_and_lookup() {
    let e = Env::new();
    let s = service(&e);
    let args = json!({"brief":"Summarize /README.md","name":"nova","role":"reviewer"});
    let r = send(
        &s,
        invoke_frame(17, "Qm3vT8kLp2XcR7nW4yZa9B", "spawn", args),
    );
    assert_eq!(
        r,
        json!({"jsonrpc":"2.0","id":17,"result":{"state":"accepted","command":"spawn","text":"Starting nova (reviewer)."}})
    );
    let r = send(&s, lookup_frame(20, "Qm3vT8kLp2XcR7nW4yZa9B"));
    assert_eq!(
        r,
        json!({"jsonrpc":"2.0","id":20,"result":{"state":"started","command":"spawn"}})
    );
    e.set_faults(json!({"startup_ms": 1}));
    e.worker().drain().unwrap();
    let r = send(&s, lookup_frame(21, "Qm3vT8kLp2XcR7nW4yZa9B"));
    assert_eq!(r["result"]["state"], "done");
    assert_eq!(r["result"]["command"], "spawn");
    let r = send(&s, lookup_frame(22, "Zz3vT8kLp2XcR7nW4yZa9B"));
    assert_eq!(
        r,
        json!({"jsonrpc":"2.0","id":22,"result":{"state":"none"}})
    );
}

#[test]
fn spec_examples_status_and_errors() {
    let e = Env::new();
    e.controller().seed("nova", "worker", "running").unwrap();
    let s = service(&e);
    let r = send(&s, invoke_frame(18, K1, "status", json!({"name":"nova"})));
    assert_eq!(r["id"], 18);
    assert_eq!(r["result"]["state"], "done");
    assert_eq!(r["result"]["command"], "status");
    // key_reused: exactly the §8 frame.
    let r = send(&s, invoke_frame(21, K1, "status", json!({"name":"iris"})));
    assert_eq!(r["error"]["code"], 1002);
    assert_eq!(r["error"]["data"]["name"], "key_reused");
    // A service-defined error: exactly the §8 shape.
    let r = send(&s, invoke_frame(22, K2, "status", json!({"name":"vega"})));
    assert_eq!(r["error"]["code"], 2001);
    assert_eq!(r["error"]["data"]["name"], "no_such_agent");
    let r = send(
        &s,
        json!({"jsonrpc":"2.0","id":23,"method":"invoke","params":{"ting":TING}}),
    );
    assert_eq!(r["error"]["code"], -32602);
    let r = send(
        &s,
        json!({"jsonrpc":"2.0","id":24,"method":"nope","params":{}}),
    );
    assert_eq!(r["error"]["code"], -32601);
}

#[test]
fn stranded_and_claims_unavailable_over_frames() {
    let e = Env::new();
    e.provider
        .insert_stranded_claim(TING, CALLER, K1, "spawn", &Env::spawn_args("orion"))
        .unwrap();
    let s = service(&e);
    let r = send(&s, invoke_frame(19, K1, "spawn", Env::spawn_args("orion")));
    assert_eq!(r["result"], json!({"state":"stranded","command":"spawn"}));
    let gone = tempfile::tempdir().unwrap();
    let s = Service::new(
        mock_provider::provider::Provider::new(gone.path(), IAM),
        None,
        None,
    );
    let r = send(&s, lookup_frame(1, K1));
    assert_eq!(r["error"]["code"], 1001);
    assert_eq!(r["error"]["data"]["name"], "claims_unavailable");
}

#[test]
fn lose_reply_acts_then_drops_only_the_first_invoke_reply() {
    let e = Env::new();
    e.set_faults(json!({"lose_reply": true}));
    let s = service(&e);
    let frame = invoke_frame(1, K1, "spawn", Env::spawn_args("orion"));
    assert_eq!(s.handle_frame(&frame.to_string()).unwrap(), Reply::Drop);
    // It acted and recorded.
    assert_eq!((e.count("claims"), e.count("jobs")), (1, 1));
    // Lookups and later replies are unaffected.
    assert_eq!(send(&s, lookup_frame(2, K1))["result"]["state"], "started");
    let r = send(&s, invoke_frame(3, K1, "spawn", Env::spawn_args("orion")));
    assert_eq!(r["result"]["state"], "started");
    let r = send(&s, invoke_frame(4, K2, "spawn", Env::spawn_args("iris")));
    assert_eq!(r["result"]["state"], "accepted");
    // One session results from the work.
    e.set_faults(json!({"startup_ms": 1, "lose_reply": true}));
    e.worker().drain().unwrap();
    assert_eq!(e.controller().by_name("orion").unwrap().len(), 1);
}

#[test]
fn lookup_first_is_not_a_lost_reply() {
    let e = Env::new();
    e.set_faults(json!({"lose_reply": true}));
    let s = service(&e);
    assert_eq!(send(&s, lookup_frame(1, K1))["result"]["state"], "none");
    // The first *invoke* is still the one that is dropped.
    let frame = invoke_frame(2, K1, "spawn", Env::spawn_args("orion"));
    assert_eq!(s.handle_frame(&frame.to_string()).unwrap(), Reply::Drop);
}

#[test]
fn every_received_frame_is_traced() {
    let e = Env::new();
    let s = service(&e);
    send(&s, invoke_frame(1, K1, "spawn", Env::spawn_args("nova")));
    send(&s, lookup_frame(2, K1));
    let _ = s
        .handle_frame(r#"{"jsonrpc":"2.0","id":1,"result":{"revision":"Vx3q9k7DfPz2Lm8RtY4wAb"}}"#);
    let _ = s.handle_frame("not json");
    let text = std::fs::read_to_string(e.dir.path().join("trace.jsonl")).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["method"], "invoke");
    assert_eq!(lines[0]["params"]["command"], "spawn");
    assert_eq!(lines[0]["params"]["args"]["name"], "nova");
    assert_eq!(lines[1]["method"], "lookup");
    assert_eq!(lines[3], json!({"raw": "not json"}));
}

#[test]
fn response_frames_are_left_to_the_wire_layer_and_garbage_is_a_protocol_error() {
    let e = Env::new();
    let s = service(&e);
    let declared = r#"{"jsonrpc":"2.0","id":1,"result":{"revision":"Vx3q9k7DfPz2Lm8RtY4wAb"}}"#;
    assert_eq!(s.handle_frame(declared).unwrap(), Reply::Nothing);
    for bad in [
        "nope",
        "[1]",
        r#"{"jsonrpc":"2.0","method":"invoke"}"#,
        r#"{"jsonrpc":"2.0","id":"x","method":"lookup"}"#,
        r#"{"jsonrpc":"2.0","id":1}"#,
    ] {
        assert!(s.handle_frame(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_new_trial_value_rearms_lose_reply() {
    let e = Env::new();
    e.set_faults(json!({"lose_reply": true, "trial": "t1"}));
    let s = service(&e);
    let f = |id, k| invoke_frame(id, k, "spawn", Env::spawn_args("orion"));
    assert_eq!(s.handle_frame(&f(1, K1).to_string()).unwrap(), Reply::Drop);
    assert_ne!(s.handle_frame(&f(2, K1).to_string()).unwrap(), Reply::Drop);
    // Same faults, same trial: not armed again.
    assert_ne!(s.handle_frame(&f(3, K2).to_string()).unwrap(), Reply::Drop);
    e.set_faults(json!({"lose_reply": true, "trial": "t2"}));
    let g = invoke_frame(4, K2, "status", json!({"name": "orion"}));
    assert_eq!(s.handle_frame(&g.to_string()).unwrap(), Reply::Drop);
}

#[test]
fn several_agents_with_one_name_are_all_named() {
    let e = Env::new();
    e.controller().seed("nova", "worker", "running").unwrap();
    e.controller().seed("nova", "worker", "failed").unwrap();
    let s = service(&e);
    let r = send(&s, invoke_frame(1, K1, "status", json!({"name": "nova"})));
    assert_eq!(r["result"]["state"], "done");
    let t = r["result"]["text"].as_str().unwrap();
    assert!(
        t.contains('2') && t.contains("running") && t.contains("failed"),
        "{t}"
    );
    assert!(t.find("failed") < t.find("running"), "newest first: {t}");
}
