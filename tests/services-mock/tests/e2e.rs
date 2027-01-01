//! End to end against a real tingd on 127.0.0.1 with a throwaway data
//! directory and a temporary HOME. Skipped unless `TINGD_BIN` names a tingd
//! binary. Drives the real HTTP endpoints as a caller and asserts on states,
//! codes and `data.name` only.
//!
//! TINGD_BIN=/path/to/tingd cargo test --locked --test e2e -- --nocapture

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mock_provider::controller::Controller;
use mock_provider::enrol::{enrol, join, signed_call};
use mock_provider::keys::MockKeys;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

const MOCK: &str = env!("CARGO_BIN_EXE_mock-provider");

struct Proc(Option<Child>);
impl Proc {
    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut().and_then(|c| c.try_wait().ok().flatten())
    }
    fn kill(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

fn rand_id() -> String {
    let mut b = [0u8; 16];
    SystemRandom::new().fill(&mut b).unwrap();
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut s: Vec<u8> = b.iter().map(|x| chars[*x as usize % 64]).collect();
    let mut more = [0u8; 6];
    SystemRandom::new().fill(&mut more).unwrap();
    s.extend(more.iter().map(|x| chars[*x as usize % 64]));
    String::from_utf8(s).unwrap()
}

fn wait_for<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct World {
    base: String,
    token: String,
    ting: String,
    dir: PathBuf,
    iam: String,
    caller: MockKeys,
    identity: &'static str,
    tingd: Proc,
    worker: Proc,
    run: Proc,
    _tmp: tempfile::TempDir,
}

impl World {
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        key: Option<&str>,
    ) -> (u16, Value) {
        let url = format!("{}{path}", self.base);
        let body = body.map(|b| b.to_string());
        let extra: Vec<(&str, &str)> = key.map(|k| ("Idempotency-Key", k)).into_iter().collect();
        signed_call(
            method,
            &url,
            &self.token,
            self.identity,
            &self.caller,
            body.as_deref(),
            &extra,
        )
        .unwrap()
    }

    fn commands(&self) -> Vec<Value> {
        let (st, v) = self.call(
            "GET",
            &format!("/v1/tings/{}/commands", self.ting),
            None,
            None,
        );
        assert_eq!(st, 200, "{v}");
        v["commands"].as_array().cloned().unwrap_or_default()
    }

    fn ref_of(&self, name: &str) -> String {
        self.commands()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("no command {name}"))["ref"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn invoke(&self, r: &str, args: Value, key: &str) -> (u16, Value) {
        self.call(
            "POST",
            &format!("/v1/tings/{}/commands", self.ting),
            Some(json!({"ref": r, "args": args})),
            Some(key),
        )
    }

    fn lookup(&self, key: &str) -> (u16, Value) {
        self.call(
            "GET",
            &format!("/v1/tings/{}/services/{}/calls/{key}", self.ting, self.iam),
            None,
            None,
        )
    }

    fn set_faults(&self, f: Value) {
        std::fs::write(self.dir.join("faults.json"), f.to_string()).unwrap();
    }

    fn sessions(&self, name: &str) -> usize {
        Controller::open(&self.dir.join("controller.sqlite"))
            .unwrap()
            .by_name(name)
            .unwrap()
            .len()
    }

    fn mock_cmd(&self, sub: &str) -> Command {
        let mut c = Command::new(MOCK);
        c.arg(sub)
            .args(["--dir", self.dir.to_str().unwrap()])
            .env_clear()
            .env("TING_URL", &self.base)
            .env("TING_TOKEN", &self.token)
            .env("MOCK_FAULTS", self.dir.join("faults.json"))
            .stderr(Stdio::piped())
            .stdout(Stdio::null());
        c
    }

    fn start_worker(&mut self) {
        let mut c = self.mock_cmd("worker");
        c.args(["--iam", &self.iam]).stderr(Stdio::null());
        self.worker = Proc(Some(c.spawn().unwrap()));
    }

    fn start_run(&mut self) {
        self.run = Proc(Some(
            self.mock_cmd("run").stderr(Stdio::null()).spawn().unwrap(),
        ));
    }

    fn wait_served(&self) -> String {
        wait_for("the mock's commands to be listed", 20, || {
            let c = self.commands();
            (!c.is_empty()).then(|| c[0]["ref"].as_str().unwrap().to_string())
        })
    }
}

fn start(tingd_bin: &str) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let base = format!("http://127.0.0.1:{port}");
    let admin = rand_id() + &rand_id();
    let child = Command::new(tingd_bin)
        .args(["--listen", &format!("127.0.0.1:{port}"), "--data-dir"])
        .arg(tmp.path().join("data"))
        .env_clear()
        .env("HOME", &home)
        .env("TING_ADMIN_TOKEN", &admin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start tingd");
    let tingd = Proc(Some(child));
    wait_for("tingd to listen", 30, || {
        std::net::TcpStream::connect(("127.0.0.1", port)).ok()
    });
    // A general token, a ting.
    let minted: Value = ureq::post(&format!("{base}/v1/admin/tokens"))
        .set("Authorization", &format!("Bearer {admin}"))
        .send_json(json!({"label": "e2e"}))
        .unwrap()
        .into_json()
        .unwrap();
    let token = minted["token"].as_str().unwrap().to_string();
    let created: Value = ureq::post(&format!("{base}/v1/tings"))
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(json!({"title": "e2e"}))
        .unwrap()
        .into_json()
        .unwrap();
    let ting = created["id"].as_str().unwrap().to_string();
    // The caller, enrolled with its own keys.
    let caller = MockKeys::load_or_create(&tmp.path().join("caller.key")).unwrap();
    let identity = "claude:e2e-caller";
    enrol(&base, &token, identity, "caller", &caller).unwrap();
    join(&base, &token, identity, &ting, &caller).unwrap();
    // The mock, enrolled by its own subcommand, which also runs init.
    let dir = tmp.path().join("mock");
    let out = Command::new(MOCK)
        .args(["enrol", "--dir", dir.to_str().unwrap(), "--join", &ting])
        .env_clear()
        .env("TING_URL", &base)
        .env("TING_TOKEN", &token)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let iam = String::from_utf8(out.stdout).unwrap().trim().to_string();
    assert!(iam.starts_with("iam-"), "{iam}");
    let mut w = World {
        base,
        token,
        ting,
        dir,
        iam,
        caller,
        identity,
        tingd,
        worker: Proc(None),
        run: Proc(None),
        _tmp: tmp,
    };
    w.set_faults(json!({"startup_ms": 1500}));
    w.start_worker();
    w.start_run();
    w
}

fn error_name(v: &Value) -> Option<&str> {
    v["service"]["data"]["name"].as_str()
}

#[test]
fn the_mock_against_a_real_tingd() {
    let bin = std::env::var("TINGD_BIN").expect("set TINGD_BIN to a tingd binary");
    assert!(Path::new(&bin).exists(), "TINGD_BIN does not exist: {bin}");
    let mut w = start(&bin);
    let spawn_ref = w.wait_served();

    // list and help.
    let cmds = w.commands();
    let names: Vec<_> = cmds.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["spawn", "status"]);
    let (st, help) = w.call(
        "GET",
        &format!("/v1/tings/{}/commands/{}/spawn", w.ting, w.iam),
        None,
        None,
    );
    assert_eq!(st, 200, "{help}");
    let role = help["params"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "role")
        .unwrap();
    assert_eq!(
        (
            role["type"].as_str(),
            role["values"].as_array().map(Vec::len)
        ),
        (Some("enum"), Some(2))
    );

    // spawn with an enum argument: accepted, then started, then done.
    let k1 = rand_id();
    let args = json!({"name": "nova", "brief": "Summarize /README.md", "role": "reviewer"});
    let (st, r) = w.invoke(&spawn_ref, args.clone(), &k1);
    assert_eq!((st, r["state"].as_str()), (200, Some("accepted")), "{r}");
    let (st, r) = w.invoke(&spawn_ref, args.clone(), &k1);
    assert_eq!(
        (st, r["state"].as_str()),
        (200, Some("started")),
        "repeat while running: {r}"
    );
    let (st, r) = w.lookup(&k1);
    assert_eq!((st, r["state"].as_str()), (200, Some("started")), "{r}");
    wait_for("nova to finish", 30, || {
        (w.lookup(&k1).1["state"] == "done").then_some(())
    });
    // A repeat returns the stored result.
    let (st, r) = w.invoke(&spawn_ref, args.clone(), &k1);
    assert_eq!(
        (st, r["state"].as_str(), r["command"].as_str()),
        (200, Some("done"), Some("spawn")),
        "{r}"
    );
    assert_eq!(w.sessions("nova"), 1);

    // key_reused with changed args.
    let (st, r) = w.invoke(
        &spawn_ref,
        json!({"name": "vega", "brief": "Different"}),
        &k1,
    );
    assert_eq!(
        (st, r["error"].as_str(), error_name(&r)),
        (502, Some("service_error"), Some("key_reused")),
        "{r}"
    );

    // A role outside the enum is refused before it reaches the mock.
    let (st, r) = w.invoke(
        &spawn_ref,
        json!({"name": "x", "brief": "b", "role": "boss"}),
        &rand_id(),
    );
    assert_eq!(
        (st, r["error"].as_str()),
        (422, Some("invalid_args")),
        "{r}"
    );

    // lookup miss.
    let (st, r) = w.lookup(&rand_id());
    assert_eq!((st, r["state"].as_str()), (200, Some("none")), "{r}");

    // status: one agent, then two with the same name.
    let status_ref = w.ref_of("status");
    let (st, r) = w.invoke(&status_ref, json!({"name": "nova"}), &rand_id());
    assert_eq!(
        (st, r["state"].as_str(), r["command"].as_str()),
        (200, Some("done"), Some("status")),
        "{r}"
    );
    let k2 = rand_id();
    w.invoke(&spawn_ref, json!({"name": "nova", "brief": "Again"}), &k2);
    wait_for("the second nova", 30, || {
        (w.lookup(&k2).1["state"] == "done").then_some(())
    });
    assert_eq!(w.sessions("nova"), 2);
    let (st, r) = w.invoke(&status_ref, json!({"name": "nova"}), &rand_id());
    assert_eq!((st, r["state"].as_str()), (200, Some("done")), "{r}");
    // Unknown agent: a service error, and no claim to look up.
    let k3 = rand_id();
    let (st, r) = w.invoke(&status_ref, json!({"name": "ghost"}), &k3);
    assert_eq!(
        (st, r["error"].as_str(), error_name(&r)),
        (502, Some("service_error"), Some("no_such_agent")),
        "{r}"
    );
    assert_eq!(w.lookup(&k3).1["state"], "none");

    // A lost reply, recovered by lookup with the same key.
    w.set_faults(json!({"startup_ms": 50, "lose_reply": true, "trial": "t1"}));
    let k4 = rand_id();
    let iris = json!({"name": "iris", "brief": "Hello"});
    let (st, r) = w.invoke(&spawn_ref, iris.clone(), &k4);
    assert_eq!(
        (st, r["error"].as_str()),
        (504, Some("outcome_unknown")),
        "{r}"
    );
    let (st, r) = w.lookup(&k4);
    assert!(
        st == 200 && matches!(r["state"].as_str(), Some("started" | "done")),
        "{r}"
    );
    wait_for("iris", 30, || {
        (w.lookup(&k4).1["state"] == "done").then_some(())
    });
    assert_eq!(w.sessions("iris"), 1);

    // A crash fault and resume after a restart: one session, one delivery.
    w.set_faults(json!({"startup_ms": 50, "crash_after_create": true}));
    let k5 = rand_id();
    let (st, r) = w.invoke(&spawn_ref, json!({"name": "orion", "brief": "Hi"}), &k5);
    assert_eq!((st, r["state"].as_str()), (200, Some("accepted")), "{r}");
    let status = wait_for("the worker to crash", 20, || w.worker.exited());
    assert_eq!(status.code(), Some(86));
    assert_eq!(w.lookup(&k5).1["state"], "started");
    w.set_faults(json!({"startup_ms": 50}));
    w.start_worker();
    wait_for("orion after the restart", 30, || {
        (w.lookup(&k5).1["state"] == "done").then_some(())
    });
    assert_eq!(w.sessions("orion"), 1);

    // declaration_changed after a redeclare: the old ref is pinned to a revision
    // the mock no longer serves after it reconnects.
    let old = w.ref_of("spawn");
    w.run.kill();
    w.start_run();
    wait_for("a new revision", 30, || {
        let c = w.commands();
        (!c.is_empty() && c[0]["ref"].as_str() != Some(old.as_str())).then_some(())
    });
    let (st, r) = w.invoke(&old, json!({"name": "late", "brief": "x"}), &rand_id());
    assert_eq!(
        (st, r["error"].as_str()),
        (409, Some("declaration_changed")),
        "{r}"
    );
    assert_eq!(w.sessions("late"), 0);

    // A bad login is closed with 4004: the mock exits at once and does not reconnect.
    let bad = w.dir.parent().unwrap().join("mock-bad");
    std::fs::create_dir_all(&bad).unwrap();
    for f in ["identity.txt", "iam.txt"] {
        std::fs::copy(w.dir.join(f), bad.join(f)).unwrap();
    }
    let mut refused = Proc(Some(
        Command::new(MOCK)
            .args(["run", "--dir", bad.to_str().unwrap()])
            .env_clear()
            .env("TING_URL", &w.base)
            .env("TING_TOKEN", &w.token)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    wait_for("permanent login refusal to stop the provider", 5, || {
        refused.exited()
    });
    let out = refused.0.take().unwrap().wait_with_output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refused the login for good"), "{err}");
    assert!(!err.contains("reconnecting"), "{err}");
    // The good connection is untouched.
    assert!(!w.commands().is_empty());

    // A fresh trial ting: the mock serves it, and it shares nothing with the first.
    let t2 = mock_provider::enrol::fresh_ting(&w.base, &w.token, &w.dir, "trial").unwrap();
    assert_ne!(t2, w.ting);
    join(&w.base, &w.token, w.identity, &t2, &w.caller).unwrap();
    let (st, v) = w.call("GET", &format!("/v1/tings/{t2}/commands"), None, None);
    assert_eq!(st, 200, "{v}");
    assert!(!v["commands"].as_array().unwrap().is_empty(), "{v}");
    let _ = &mut w.tingd;
}
