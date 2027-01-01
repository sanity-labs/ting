//! The socket layer against a scripted stand-in for tingd on localhost.

mod common;

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use mock_provider::service::Reply;
use mock_provider::service::Service;
use mock_provider::wire::{self, Closed, Config, Credentials, Wire};
use ring::signature::Ed25519KeyPair;
use serde_json::{Value, json};
use tungstenite::handshake::server::{Request, Response};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, accept_hdr};

/// The close code and reason of the `ws_close` step of fixture `NN_*`.
fn fixture_close(n: &str) -> (u16, String) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/services/v1");
    let path = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_name().unwrap().to_string_lossy().starts_with(n))
        .unwrap();
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let step = v["exchange"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "ws_close")
        .unwrap();
    (
        step["code"].as_u64().unwrap() as u16,
        step["reason"].as_str().unwrap().to_string(),
    )
}

const REV: &str = "Vx3q9k7DfPz2Lm8RtY4wAb";

#[derive(Default)]
struct Seen {
    uri: Mutex<Vec<String>>,
    protocols: Mutex<Vec<String>>,
    accepted: AtomicUsize,
}

/// Accepts connections; `script` drives each one from the server side.
fn tingd(
    select: bool,
    script: impl Fn(usize, &mut tungstenite::WebSocket<std::net::TcpStream>) + Send + 'static,
) -> (String, Arc<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Seen::default());
    let s = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let n = s.accepted.fetch_add(1, Ordering::SeqCst);
            let s2 = s.clone();
            let cb = move |req: &Request, mut resp: Response| {
                s2.uri.lock().unwrap().push(req.uri().to_string());
                let p = req
                    .headers()
                    .get("Sec-WebSocket-Protocol")
                    .map(|v| v.to_str().unwrap().to_string())
                    .unwrap_or_default();
                s2.protocols.lock().unwrap().push(p.clone());
                if select {
                    resp.headers_mut()
                        .insert("Sec-WebSocket-Protocol", p.parse().unwrap());
                }
                Ok(resp)
            };
            if let Ok(mut ws) = accept_hdr(stream, cb) {
                script(n, &mut ws);
            }
        }
    });
    (addr, seen)
}

fn creds() -> Credentials {
    Credentials {
        token: "tok-0123456789abcdef.exampleservice".into(),
        identity: "service:example-1".into(),
        key: Ed25519KeyPair::from_seed_unchecked(&[9u8; 32]).unwrap(),
        encryption: [7u8; 32],
    }
}

fn config(addr: &str) -> Config {
    Config {
        authority: addr.into(),
        credentials: creds(),
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(40),
    }
}

fn wire(e: &Env) -> Wire {
    Wire::new(Service::new(
        e.provider.clone(),
        Some(e.faults.clone()),
        None,
    ))
}

fn recv(ws: &mut tungstenite::WebSocket<std::net::TcpStream>) -> Value {
    loop {
        match ws.read().unwrap() {
            Message::Text(t) => return serde_json::from_str(&t).unwrap(),
            _ => continue,
        }
    }
}

fn close_with(ws: &mut tungstenite::WebSocket<std::net::TcpStream>, code: u16, reason: &str) {
    let _ = ws.close(Some(CloseFrame {
        code: CloseCode::Library(code),
        reason: reason.to_string().into(),
    }));
    for _ in 0..5 {
        if ws.read().is_err() {
            break;
        }
    }
}

fn invoke(id: u64, key: &str, command: &str, args: Value) -> Message {
    Message::text(
        json!({"jsonrpc":"2.0","id":id,"method":"invoke","params":{
            "ting":TING,"caller":CALLER,"key":key,"command":command,"revision":REV,"args":args}})
        .to_string(),
    )
}

#[test]
fn login_then_declare_then_calls_then_replaced_ends_it_for_good() {
    let e = Env::new();
    e.set_faults(json!({"startup_ms": 1}));
    let replies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let r2 = replies.clone();
    let order = Arc::new(Mutex::new(Vec::<Value>::new()));
    let o2 = order.clone();
    let (rc, rr) = fixture_close("07_");
    assert_eq!(rc, 4000);
    let (addr, seen) = tingd(true, move |_, ws| {
        let login = recv(ws);
        let declare = recv(ws);
        o2.lock().unwrap().extend([login, declare.clone()]);
        ws.send(Message::text(
            json!({"jsonrpc":"2.0","id":declare["id"],"result":{"revision":REV}}).to_string(),
        ))
        .unwrap();
        ws.send(invoke(17, K1, "spawn", Env::spawn_args("nova")))
            .unwrap();
        r2.lock().unwrap().push(recv(ws));
        let lookup = json!({"jsonrpc":"2.0","id":18,"method":"lookup","params":{"ting":TING,"caller":CALLER,"key":K1}});
        ws.send(Message::text(lookup.to_string())).unwrap();
        r2.lock().unwrap().push(recv(ws));
        close_with(ws, rc, &rr);
    });
    let w = wire(&e);
    let stop = AtomicBool::new(false);
    let ended = wire::run(&config(&addr), &w, &stop).unwrap();
    assert_eq!(ended, Closed::Replaced);
    // No automatic reconnect after `replaced`.
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(seen.accepted.load(Ordering::SeqCst), 1);

    assert_eq!(seen.protocols.lock().unwrap()[0], "ting.service.1");
    assert_eq!(seen.uri.lock().unwrap()[0], "/v1/service", "no query");
    let order = order.lock().unwrap();
    // Login first: a raw object without a JSON-RPC envelope.
    let login = &order[0];
    assert!(login.get("jsonrpc").is_none() && login.get("method").is_none());
    assert_eq!(login["identity"], "service:example-1");
    let proof = login["proof"].as_object().unwrap();
    let mut names: Vec<_> = proof.keys().cloned().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "content-digest",
            "signature",
            "signature-input",
            "x-ting-keys"
        ]
    );
    // The proof verifies against the mock's own key for GET /v1/service.
    let auth = format!("Bearer {}", login["token"].as_str().unwrap());
    let ident = login["identity"].as_str().unwrap();
    let get = |k: &str| match k {
        "authorization" => Some(auth.as_str()),
        "x-ting-identity" => Some(ident),
        other => proof.get(other).and_then(Value::as_str),
    };
    let req = ting_proof::Request {
        method: "GET",
        authority: &addr,
        target: "/v1/service",
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert!(req.verify(get, now).is_some(), "the login proof verifies");
    // Then declare, with id 1.
    assert_eq!(
        (order[1]["method"].as_str(), order[1]["id"].as_u64()),
        (Some("declare"), Some(1))
    );
    // Calls were answered by id.
    let replies = replies.lock().unwrap();
    assert_eq!(
        (
            replies[0]["id"].as_u64(),
            replies[0]["result"]["state"].as_str()
        ),
        (Some(17), Some("accepted"))
    );
    assert_eq!(
        (
            replies[1]["id"].as_u64(),
            replies[1]["result"]["state"].as_str()
        ),
        (Some(18), Some("started"))
    );
}

#[test]
fn other_closes_reconnect_with_backoff() {
    for n in ["08_", "09_", "10_", "11_"] {
        let (code, reason) = fixture_close(n);
        let (rc, rr) = fixture_close("07_");
        let e = Env::new();
        let (addr, seen) = tingd(true, move |n, ws| {
            let _ = recv(ws);
            let _ = recv(ws);
            if n == 0 {
                close_with(ws, code, &reason);
            } else {
                close_with(ws, rc, &rr);
            }
        });
        let w = wire(&e);
        let stop = AtomicBool::new(false);
        let ended = wire::run(&config(&addr), &w, &stop).unwrap();
        assert_eq!(ended, Closed::Replaced, "{code}");
        assert_eq!(seen.accepted.load(Ordering::SeqCst), 2, "{code}");
    }
}

#[test]
fn a_close_code_is_reported() {
    let e = Env::new();
    let (ec0, er0) = fixture_close("09_");
    let (ec, er) = (ec0, er0.clone());
    let (addr, _seen) = tingd(true, move |_, ws| {
        let _ = recv(ws);
        let _ = recv(ws);
        close_with(ws, ec, &er);
    });
    let closed = wire::run_once(&config(&addr), &wire(&e)).unwrap();
    assert_eq!(closed, Closed::Code(ec0, er0));
}

#[test]
fn a_server_that_does_not_select_the_subprotocol_is_refused() {
    let e = Env::new();
    let (addr, _seen) = tingd(false, |_, _| {});
    let err = wire::run_once(&config(&addr), &wire(&e));
    assert!(err.is_err(), "{err:?}");
}

#[test]
fn an_unparseable_frame_closes_with_protocol_error() {
    let e = Env::new();
    let got = Arc::new(Mutex::new(None));
    let g2 = got.clone();
    let (addr, _seen) = tingd(true, move |_, ws| {
        let _ = recv(ws);
        let _ = recv(ws);
        ws.send(Message::text("{not valid json")).unwrap();
        loop {
            match ws.read() {
                Ok(Message::Close(f)) => {
                    *g2.lock().unwrap() = f.map(|f| (u16::from(f.code), f.reason.to_string()));
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    let closed = wire::run_once(&config(&addr), &wire(&e)).unwrap();
    let (pc, pr) = fixture_close("08_");
    assert_eq!(closed, Closed::Code(pc, pr.clone()));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(*got.lock().unwrap(), Some((pc, pr)));
}

#[test]
fn login_refused_4004_is_final_and_never_reconnects() {
    let e = Env::new();
    // The close comes from fixture 61.
    let fx: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/services/v1/61_ws_login_frame_wrong_proof.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let close = fx["exchange"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == "ws_close")
        .unwrap()
        .clone();
    assert_eq!(close["code"], 4004);
    let reason = close["reason"].as_str().unwrap().to_string();
    let r2 = reason.clone();
    let (addr, seen) = tingd(true, move |_, ws| {
        let _ = recv(ws);
        close_with(ws, 4004, &r2);
    });
    let stop = AtomicBool::new(false);
    let ended = wire::run(&config(&addr), &wire(&e), &stop).unwrap();
    assert_eq!(ended, Closed::LoginRefused(reason));
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(seen.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn a_persistently_bad_login_keeps_backing_off() {
    // Closed with 4002 before any declare response: the wait grows instead of resetting.
    let (xc, xr) = fixture_close("09_");
    let (lc, lr) = fixture_close("61_");
    let e = Env::new();
    let (addr, seen) = tingd(true, move |n, ws| {
        let _ = recv(ws);
        if n < 3 {
            close_with(ws, xc, &xr);
        } else {
            close_with(ws, lc, &lr);
        }
    });
    let stop = AtomicBool::new(false);
    let start = std::time::Instant::now();
    let ended = wire::run(&config(&addr), &wire(&e), &stop).unwrap();
    assert!(matches!(ended, Closed::LoginRefused(_)));
    assert_eq!(seen.accepted.load(Ordering::SeqCst), 4);
    // Waits of 20, 40 and 40 ms at least (start 10 ms, doubling, cap 40 ms).
    assert!(
        start.elapsed() >= Duration::from_millis(90),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn the_wire_refuses_bad_ids_bad_keys_and_old_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let p = mock_provider::provider::Provider::new(dir.path(), "iam-k2p9x");
    mock_provider::provider::Provider::init(&p.provider_path, "iam-k2p9x").unwrap();
    let wire = Wire::new(Service::new(p, None, None));
    let rev = "r".repeat(22);
    wire.add_revision(&rev);
    let call = |id: u64, key: &str, rev: &str| {
        let f = json!({"jsonrpc": "2.0", "id": id, "method": "lookup",
            "params": {"ting": "t-1", "caller": "iam-def23", "key": key, "revision": rev}});
        match wire.handle_text(&f.to_string()).unwrap() {
            Reply::Send(t) => serde_json::from_str::<serde_json::Value>(&t).unwrap(),
            other => panic!("{other:?}"),
        }
    };
    let key = "k".repeat(22);
    assert!(call(5, &key, &rev)["result"].is_object());
    assert_eq!(call(5, &key, &rev)["error"]["code"], -32602, "id repeats");
    assert_eq!(call(4, &key, &rev)["error"]["code"], -32602, "id goes back");
    assert_eq!(call(6, "short", &rev)["error"]["code"], -32602, "bad key");
    // A new connection forgets the revisions and the request history.
    wire.new_connection();
    assert!(!wire.has_revision(&rev));
    assert!(call(1, &key, &rev)["result"].is_object());
}

#[test]
fn lost_close_preserves_permanent_login_errors_only() {
    for code in [
        "identity_proof",
        "unauthorized",
        "login_timeout",
        "busy",
        "unavailable",
    ] {
        let (addr, _) = tingd(true, move |_, ws| {
            let _ = recv(ws);
            let _ = recv(ws);
            ws.send(Message::text(
                json!({"error": code, "message": "login failed"}).to_string(),
            ))
            .unwrap();
            // Drop the socket without sending a close frame.
        });
        let result = wire::run_once(&config(&addr), &wire(&Env::new())).unwrap();
        if matches!(code, "identity_proof" | "unauthorized") {
            assert_eq!(result, Closed::LoginRefused(code.into()));
        } else {
            assert_eq!(result, Closed::Dropped);
        }
    }
}
