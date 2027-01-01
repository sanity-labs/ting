//! Spec section 9 protocol acceptance, driven through the real `ting` CLI
//! (`commands`, `run`, `lookup`, `restricted`) against a real tingd on
//! 127.0.0.1 with the mock serving. No agent is involved.
//!
//! Skipped unless `TINGD_BIN` and `TING_BIN` are set:
//!   TINGD_BIN=.../tingd TING_BIN=.../ting cargo test --locked --test cli_acceptance -- --nocapture
//! `ACCEPTANCE_REPORT=path.md` also writes a table of every item with the
//! exact command and an output excerpt.
//!
//! Isolation: every CLI process starts from an empty environment (no shell, so
//! no rc files) with a temporary HOME and config dir and the local URL and
//! token set explicitly. Before each run the URL must be loopback and the token
//! must differ from the one in the operator's `managed.env` (compared in
//! process, never printed). Otherwise the test aborts.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mock_provider::controller::{Controller, CreateError};
use mock_provider::enrol::fresh_ting;
use mock_provider::provider::{Provider, job_alias};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

const MOCK: &str = env!("CARGO_BIN_EXE_mock-provider");
const STATUS_TEXT_LIMIT: usize = 200;

struct Proc(Option<Child>);
impl Proc {
    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut().and_then(|c| c.try_wait().ok().flatten())
    }
    fn pid(&self) -> i32 {
        self.0.as_ref().map(|c| c.id() as i32).unwrap_or(0)
    }
    fn signal(&self, sig: i32) {
        unsafe { libc::kill(self.pid(), sig) };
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
        // Continue a stopped child first so it can die cleanly.
        self.signal(libc::SIGCONT);
        self.kill();
    }
}

fn rand_key() -> String {
    let mut b = [0u8; 22];
    SystemRandom::new().fill(&mut b).unwrap();
    let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    b.iter().map(|x| chars[*x as usize % 64] as char).collect()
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

#[derive(Clone, Debug)]
struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}
impl Out {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or(Value::Null)
    }
    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
    fn excerpt(&self) -> String {
        let t = self.all().replace('\n', " | ");
        let t: String = t.chars().take(STATUS_TEXT_LIMIT).collect();
        t
    }
}

/// Every item's outcome, with the command that produced the evidence.
#[derive(Default)]
struct Report {
    rows: Vec<(String, bool, String, String)>,
    /// (context, result) for the schema check of item 17.
    results: Vec<(&'static str, Value)>,
}
impl Report {
    fn check(&mut self, item: &str, ok: bool, cmd: &str, out: &str) {
        let excerpt: String = out
            .replace('\n', " | ")
            .chars()
            .take(STATUS_TEXT_LIMIT)
            .collect();
        eprintln!("[{}] {item}: {cmd}", if ok { "PASS" } else { "FAIL" });
        self.rows
            .push((item.to_string(), ok, cmd.to_string(), excerpt));
    }
    fn result(&mut self, ctx: &'static str, v: Value) {
        if v.get("state").is_some() {
            self.results.push((ctx, v));
        }
    }
}

struct World {
    base: String,
    token: String,
    ting: String,
    dir: PathBuf,
    iam: String,
    home: PathBuf,
    ting_bin: String,
    tingd: Proc,
    workers: Vec<Proc>,
    run: Proc,
    caller: String,
    spawn_ref: String,
    _tmp: tempfile::TempDir,
}

/// The token in the operator's `managed.env`, if any. Read only to compare.
fn operator_token() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let text = std::fs::read_to_string(format!("{home}/.config/ting/managed.env")).ok()?;
    text.lines().find_map(|l| {
        l.trim()
            .trim_start_matches("export ")
            .strip_prefix("TING_TOKEN=")
            .map(|v| v.trim_matches(['"', '\'']).to_string())
    })
}

impl World {
    /// Runs the real CLI in an empty environment. Aborts unless the target is
    /// the local tingd and the token is not the operator's.
    fn cli_as(&self, token: &str, extra_path: bool, args: &[&str]) -> Out {
        assert!(
            self.base.starts_with("http://127.0.0.1"),
            "refusing: TING_URL is not loopback"
        );
        assert!(
            operator_token().is_none_or(|t| t != token),
            "refusing: the token is the operator's"
        );
        let mut c = Command::new(&self.ting_bin);
        c.env_clear()
            .env("HOME", &self.home)
            .env("TING_CONFIG_DIR", self.home.join("cfg"))
            .env("TING_URL", &self.base)
            .env("TING_TOKEN", token)
            .env("TING_IDENTITY", "agent:acceptance")
            .env("TING_NO_UPDATE_CHECK", "1")
            .env("TING_DISABLE_UPDATE", "1")
            .env(
                "PATH",
                if extra_path {
                    self.path_with_ting()
                } else {
                    "/usr/bin:/bin".into()
                },
            )
            .args(args)
            .stdin(Stdio::null());
        let o = c.output().unwrap();
        Out {
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    fn path_with_ting(&self) -> String {
        let dir = Path::new(&self.ting_bin).parent().unwrap().display();
        format!("{dir}:/usr/bin:/bin")
    }

    fn cli(&self, args: &[&str]) -> Out {
        self.cli_as(&self.token, false, args)
    }

    fn spawn_cli(&self, args: &[&str]) -> Child {
        let mut c = Command::new(&self.ting_bin);
        c.env_clear()
            .env("HOME", &self.home)
            .env("TING_CONFIG_DIR", self.home.join("cfg"))
            .env("TING_URL", &self.base)
            .env("TING_TOKEN", &self.token)
            .env("TING_IDENTITY", "agent:acceptance")
            .env("TING_NO_UPDATE_CHECK", "1")
            .env("TING_DISABLE_UPDATE", "1")
            .env("PATH", "/usr/bin:/bin")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c.spawn().unwrap()
    }

    fn commands(&self) -> Vec<Value> {
        let o = self.cli(&["commands", "--json", "--in", &self.ting]);
        o.json()["commands"].as_array().cloned().unwrap_or_default()
    }

    fn ref_of(&self, name: &str) -> String {
        self.commands()
            .iter()
            .find(|c| c["name"] == name)
            .and_then(|c| c["ref"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// `ting run --json`, with a given key.
    fn run(&self, r: &str, args: Value, key: &str) -> Out {
        self.cli(&["run", "--json", "--request-id", key, r, &args.to_string()])
    }

    fn lookup(&self, key: &str) -> Out {
        self.cli(&["lookup", "--json", &self.ting, &self.iam, key])
    }

    fn lookup_state(&self, key: &str) -> String {
        self.lookup(key).json()["state"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    fn wait_state(&self, key: &str, want: &str, secs: u64) -> Value {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            let last = self.lookup(key).json();
            if last["state"] == want {
                return last;
            }
            assert!(
                Instant::now() < end,
                "timed out waiting for lookup {want}; last: {last}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn set_faults(&self, f: Value) {
        std::fs::write(self.dir.join("faults.json"), f.to_string()).unwrap();
    }

    fn controller(&self) -> Controller {
        Controller::open(&self.dir.join("controller.sqlite")).unwrap()
    }

    fn sessions(&self, name: &str) -> usize {
        self.controller().by_name(name).unwrap().len()
    }

    fn submitted(&self, name: &str) -> i64 {
        self.controller()
            .by_name(name)
            .unwrap()
            .iter()
            .map(|s| self.controller().submitted_count(s.id).unwrap())
            .sum()
    }

    fn trace_invokes(&self) -> usize {
        std::fs::read_to_string(self.dir.join("trace.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("\"invoke\""))
            .count()
    }

    fn mock_cmd(&self, sub: &str) -> Command {
        let mut c = Command::new(MOCK);
        c.arg(sub)
            .args(["--dir", self.dir.to_str().unwrap()])
            .env_clear()
            .env("TING_URL", &self.base)
            .env("TING_TOKEN", &self.token)
            .env("MOCK_FAULTS", self.dir.join("faults.json"))
            .stderr(Stdio::null())
            .stdout(Stdio::null());
        c
    }

    fn start_worker(&mut self) -> usize {
        let mut c = self.mock_cmd("worker");
        c.args(["--iam", &self.iam]);
        self.workers.push(Proc(Some(c.spawn().unwrap())));
        self.workers.len() - 1
    }

    fn start_run(&mut self) {
        self.run = Proc(Some(self.mock_cmd("run").spawn().unwrap()));
    }

    fn restart_mock(&mut self) {
        for w in &mut self.workers {
            w.kill();
        }
        self.workers.clear();
        self.run.kill();
        self.start_worker();
        self.start_run();
    }

    fn wait_served(&mut self) {
        self.spawn_ref = wait_for("the mock's commands", 30, || {
            let r = self.ref_of("spawn");
            (!r.is_empty()).then_some(r)
        });
    }
}

fn start(tingd_bin: &str, ting_bin: &str) -> World {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let base = format!("http://127.0.0.1:{port}");
    let admin = rand_key() + &rand_key();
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
    let minted: Value = ureq::post(&format!("{base}/v1/admin/tokens"))
        .set("Authorization", &format!("Bearer {admin}"))
        .send_json(json!({"label": "acceptance"}))
        .unwrap()
        .into_json()
        .unwrap();
    let token = minted["token"].as_str().unwrap().to_string();
    let created: Value = ureq::post(&format!("{base}/v1/tings"))
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(json!({"title": "acceptance"}))
        .unwrap()
        .into_json()
        .unwrap();
    let ting = created["id"].as_str().unwrap().to_string();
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
    let mut w = World {
        base,
        token,
        ting,
        dir,
        iam,
        home,
        ting_bin: ting_bin.to_string(),
        tingd,
        workers: Vec::new(),
        run: Proc(None),
        caller: String::new(),
        spawn_ref: String::new(),
        _tmp: tmp,
    };
    w.set_faults(json!({"startup_ms": 50}));
    // The caller: the CLI's own identity, joined to the ting.
    let j = w.cli(&["join", &w.ting.clone()]);
    assert_eq!(j.code, 0, "{}", j.all());
    w.start_worker();
    w.start_run();
    w.wait_served();
    w
}

/// Section 5's state table: the fields each state must carry and where it may appear.
fn validate(ctx: &str, v: &Value) -> Result<(), String> {
    let state = v["state"].as_str().ok_or("no state")?;
    let (required, call, lookup): (&[&str], bool, bool) = match state {
        "accepted" => (&["command", "text"], true, false),
        "started" => (&["command"], true, true),
        "done" => (&["command", "text"], true, true),
        "failed" => (&["command", "text", "step"], true, true),
        "stranded" => (&["command"], true, true),
        "none" => (&[], false, true),
        other => return Err(format!("unknown state {other}")),
    };
    for f in required {
        if v[*f].as_str().is_none_or(str::is_empty) {
            return Err(format!("{state} lacks {f}"));
        }
    }
    let allowed = if ctx == "call" { call } else { lookup };
    if !allowed {
        return Err(format!("{state} is not allowed in a {ctx} result"));
    }
    Ok(())
}

#[test]
fn section_9_acceptance_through_the_cli() {
    let (Ok(tingd_bin), Ok(ting_bin)) = (std::env::var("TINGD_BIN"), std::env::var("TING_BIN"))
    else {
        eprintln!("SKIPPED: set TINGD_BIN and TING_BIN to run the CLI acceptance test");
        return;
    };
    for b in [&tingd_bin, &ting_bin] {
        assert!(Path::new(b).exists(), "{b} does not exist");
    }
    let mut w = start(&tingd_bin, &ting_bin);
    let mut rep = Report::default();
    let t = w.ting.clone();

    // ---- 1. list and help, with the enum rendered -------------------------
    let list = w.cli(&["commands", "--in", &t]);
    let help = w.cli(&["commands", "spawn", "--in", &t]);
    let help_json = w.cli(&["commands", "spawn", "--json", "--in", &t]);
    let names: Vec<_> = w.commands().iter().map(|c| c["name"].clone()).collect();
    let enum_ok = help_json.json()["params"].as_array().is_some_and(|p| {
        p.iter().any(|x| {
            x["name"] == "role"
                && x["type"] == "enum"
                && x["values"] == json!(["worker", "reviewer"])
        })
    });
    rep.check(
        "1 list and help",
        names == [json!("spawn"), json!("status")]
            && enum_ok
            && list.all().contains("worker | reviewer")
            && help.code == 0,
        "ting commands; ting commands spawn --json",
        &list.all(),
    );

    // ---- 2. spawn accepted, then started, then done; status shows running ---
    let sref = w.spawn_ref.clone();
    let stref = w.ref_of("status");
    let k2 = rand_key();
    let r = w.run(
        &sref,
        json!({"name": "nova", "brief": "Summarize /README.md"}),
        &k2,
    );
    let accepted = r.json();
    rep.result("call", accepted.clone());
    // The CLI prints the lookup line before sending, with the caller's IAM.
    w.caller = r
        .stderr
        .split("(caller ")
        .nth(1)
        .and_then(|s| s.split(')').next())
        .unwrap_or("")
        .to_string();
    let printed_key = r
        .stderr
        .lines()
        .any(|l| l.contains(&k2) && l.contains("lookup"));
    let first = w.lookup(&k2).json();
    rep.result("lookup", first.clone());
    let done = w.wait_state(&k2, "done", 30);
    rep.result("lookup", done.clone());
    let status = w.run(&stref, json!({"name": "nova"}), &rand_key());
    rep.result("call", status.json());
    rep.check(
        "2 spawn, lookup, status",
        accepted["state"] == "accepted"
            && ["started", "done"].contains(&first["state"].as_str().unwrap_or(""))
            && done["state"] == "done"
            && status.json()["state"] == "done"
            && status.json()["text"].as_str().unwrap_or("").contains("running")
            && w.sessions("nova") == 1
            && printed_key
            && w.caller.starts_with("iam-"),
        "ting run --json --request-id K REF '{\"name\":\"nova\",...}'; ting lookup --json; ting run status",
        &format!("{accepted} -> {done}; status: {}", status.json()),
    );

    // ---- 3. lose_reply: outcome_unknown, lookup done, one session ----------
    w.set_faults(json!({"startup_ms": 50, "lose_reply": true, "trial": rand_key()}));
    let k3 = rand_key();
    let r = w.run(
        &sref,
        json!({"name": "iris", "brief": "Check /design/plan.md"}),
        &k3,
    );
    let unknown = r.code != 0 && r.all().contains("outcome_unknown");
    let done3 = w.wait_state(&k3, "done", 30);
    rep.result("lookup", done3.clone());
    rep.check(
        "3 lose_reply",
        unknown && w.sessions("iris") == 1,
        "ting run spawn iris (lose_reply); ting lookup",
        &format!("{} => {done3}", r.excerpt()),
    );

    // ---- 4. fail_submit: failed at submit, stable across a restart ---------
    w.set_faults(json!({"startup_ms": 50, "fail_submit": true}));
    let k4 = rand_key();
    w.run(&sref, json!({"name": "vega", "brief": "Hello"}), &k4);
    let failed = w.wait_state(&k4, "failed", 30);
    rep.result("lookup", failed.clone());
    let no_brief = w.sessions("vega") == 1 && w.submitted("vega") == 0;
    w.restart_mock();
    w.wait_served();
    // A restart redeclares: the old reference is stale (item 12).
    let sref = w.spawn_ref.clone();
    let again = w.wait_state(&k4, "failed", 30);
    rep.check(
        "4 fail_submit",
        failed["step"] == "submit" && again == failed && no_brief,
        "ting lookup (before and after restarting the provider)",
        &format!("{failed}; after restart: {again}"),
    );

    // ---- 5. startup_ms 35000: failed at startup ----------------------------
    w.set_faults(json!({"startup_ms": 35000}));
    let k5 = rand_key();
    let r5 = w.run(&sref, json!({"name": "slow", "brief": "x"}), &k5);
    assert!(r5.code == 0, "item 5 call: {}", r5.excerpt());
    let f5 = w.wait_state(&k5, "failed", 90);
    rep.result("lookup", f5.clone());
    rep.check(
        "5 startup timeout",
        f5["step"] == "startup",
        "ting lookup after a 35 s startup",
        &f5.to_string(),
    );

    // ---- 6. crash_after_create, restart: done, one session -----------------
    w.set_faults(json!({"startup_ms": 50, "crash_after_create": true}));
    let k6 = rand_key();
    let r6 = w.run(&sref, json!({"name": "orion", "brief": "Hi"}), &k6);
    let crashed = wait_for("the worker to crash", 30, || w.workers[0].exited());
    let mid = w.lookup_state(&k6);
    w.set_faults(json!({"startup_ms": 50}));
    w.workers.clear();
    w.start_worker();
    let d6 = w.wait_state(&k6, "done", 30);
    rep.result("lookup", d6.clone());
    let alias = job_alias(&t, &w.caller, &k6);
    let dup = w.controller().create(&alias, "orion", "worker");
    rep.check(
        "6 crash_after_create",
        r6.json()["state"] == "accepted"
            && crashed.code() == Some(86)
            && mid == "started"
            && w.sessions("orion") == 1
            && matches!(dup, Err(CreateError::AlreadyExists)),
        "ting run spawn orion (crash_after_create); restart worker; ting lookup",
        &format!(
            "crash exit {:?}; mid {mid}; final {d6}; raw duplicate create refused",
            crashed.code()
        ),
    );

    // ---- 7. crash_after_submit, restart: done, brief submitted once --------
    w.set_faults(json!({"startup_ms": 50, "crash_after_submit": true}));
    let k7 = rand_key();
    w.run(&sref, json!({"name": "lyra", "brief": "Hi"}), &k7);
    let crashed = wait_for("the worker to crash", 30, || w.workers[0].exited());
    w.set_faults(json!({"startup_ms": 50}));
    w.workers.clear();
    w.start_worker();
    let d7 = w.wait_state(&k7, "done", 30);
    rep.result("lookup", d7.clone());
    rep.check(
        "7 crash_after_submit",
        crashed.code() == Some(86) && w.sessions("lyra") == 1 && w.submitted("lyra") == 1,
        "ting run spawn lyra (crash_after_submit); restart worker; ting lookup",
        &format!("{d7}; submitted rows: {}", w.submitted("lyra")),
    );

    // ---- 8. fixture: stranded, and a repeat does not act ------------------
    let k8 = rand_key();
    let args8 = json!({"name": "ghosty", "brief": "Hi"});
    Provider::new(&w.dir, &w.iam)
        .insert_stranded_claim(&t, &w.caller, &k8, "spawn", &args8)
        .unwrap();
    let l8 = w.lookup(&k8).json();
    let rep8 = w.run(&sref, args8.clone(), &k8).json();
    let rep8b = w.run(&sref, args8, &k8).json();
    rep.result("lookup", l8.clone());
    rep.result("call", rep8.clone());
    std::thread::sleep(Duration::from_millis(500));
    rep.check(
        "8 stranded",
        l8["state"] == "stranded"
            && rep8["state"] == "stranded"
            && rep8b["state"] == "stranded"
            && w.sessions("ghosty") == 0,
        "ting lookup; ting run --request-id K (same args, twice)",
        &format!("{l8}; repeat: {rep8}"),
    );

    // ---- 9. two instances: SIGSTOP and kill of the lock holder --------------
    // Workers: [0] holds the lock (started first); [1] waits for it.
    let b = w.start_worker();
    std::thread::sleep(Duration::from_millis(500));
    w.set_faults(json!({"startup_ms": 4000}));
    let k9 = rand_key();
    w.run(&sref, json!({"name": "twin", "brief": "Hi"}), &k9);
    wait_for("the create step", 10, || {
        (w.sessions("twin") == 1).then_some(())
    });
    w.workers[0].signal(libc::SIGSTOP);
    std::thread::sleep(Duration::from_secs(6));
    let stalled = w.lookup_state(&k9) == "started" && w.submitted("twin") == 0;
    w.workers[0].signal(libc::SIGCONT);
    let d9 = w.wait_state(&k9, "done", 30);
    rep.result("lookup", d9.clone());
    let once = w.sessions("twin") == 1 && w.submitted("twin") == 1;
    // Now kill A in the middle of a job: B takes the lock and resumes.
    let k9b = rand_key();
    w.run(&sref, json!({"name": "triplet", "brief": "Hi"}), &k9b);
    wait_for("the create step", 10, || {
        (w.sessions("triplet") == 1).then_some(())
    });
    w.workers[0].kill();
    let d9b = w.wait_state(&k9b, "done", 40);
    rep.result("lookup", d9b.clone());
    let resumed = w.sessions("triplet") == 1
        && w.submitted("triplet") == 1
        && w.workers[b].exited().is_none();
    rep.check(
        "9 two instances",
        stalled && once && resumed,
        "ting run spawn twin/triplet (startup_ms 4000); SIGSTOP/SIGCONT/kill of worker A; ting lookup",
        &format!("stalled B ran nothing: {stalled}; A finished once: {once}; B resumed after kill: {resumed}; {d9b}"),
    );
    w.workers.remove(0);
    w.set_faults(json!({"startup_ms": 50}));

    // ---- 10. other ting shows none; different args is key_reused ------------
    let t2 = fresh_ting(&w.base, &w.token, &w.dir, "second").unwrap();
    let j = w.cli(&["join", &t2]);
    let other = w.cli(&["lookup", "--json", &t2, &w.iam, &k2]);
    let reused = w.run(&sref, json!({"name": "nova", "brief": "different"}), &k2);
    rep.result("lookup", other.json());
    rep.check(
        "10 other ting, key_reused",
        j.code == 0
            && other.json()["state"] == "none"
            && reused.code != 0
            && reused.all().contains("key_reused"),
        "ting lookup <other ting> SERVICE K; ting run --request-id K (different args)",
        &format!("{} / {}", other.stdout.trim(), reused.excerpt()),
    );

    // ---- 11. a value outside the enum is invalid_args and nothing is sent ---
    let before = w.trace_invokes();
    let bad = w.run(
        &sref,
        json!({"name": "x", "brief": "y", "role": "boss"}),
        &rand_key(),
    );
    rep.check(
        "11 invalid_args",
        bad.code != 0 && bad.all().contains("invalid_args") && w.trace_invokes() == before,
        "ting run spawn role=boss",
        &bad.excerpt(),
    );

    // ---- 12. declaration_changed after a redeclare ------------------------
    // The CLI prints "Declaration changed (HTTP 409)", not the machine name.
    let old = w.ref_of("spawn");
    w.run.kill();
    w.start_run();
    wait_for("a new revision", 30, || {
        let r = w.ref_of("spawn");
        (!r.is_empty() && r != old).then_some(())
    });
    let dc = w.run(&old, json!({"name": "late", "brief": "x"}), &rand_key());
    rep.check(
        "12 declaration_changed",
        dc.code != 0
            && dc.all().contains("Declaration changed")
            && dc.all().contains("409")
            && w.sessions("late") == 0,
        "ting run <old reference>",
        &dc.excerpt(),
    );

    // ---- 13. a second connection: the old one is replaced and stays away ----
    w.run.kill();
    let mut first = w.mock_cmd("run").spawn().unwrap();
    wait_for("the first connection to serve", 30, || {
        (!w.ref_of("spawn").is_empty()).then_some(())
    });
    let mut second = w.mock_cmd("run").spawn().unwrap();
    let status = wait_for("the replaced connection to exit", 30, || {
        first.try_wait().ok().flatten()
    });
    std::thread::sleep(Duration::from_secs(3));
    let stays_away = first.try_wait().ok().flatten().is_some();
    let still_served = !w.ref_of("spawn").is_empty() && second.try_wait().ok().flatten().is_none();
    w.run = Proc(Some(second));
    let _ = first.kill();
    rep.check(
        "13 replaced",
        !status.success() && stays_away && still_served,
        "start a second `mock-provider run`; ting commands",
        &format!(
            "old connection exit: {:?}; new one still serves",
            status.code()
        ),
    );

    // ---- 14. busy: exceeding a tier ----------------------------------------
    // Stop the provider's socket so 8 calls stay pending, then the 9th is refused.
    let stref = w.ref_of("status");
    w.run.signal(libc::SIGSTOP);
    let mut pending: Vec<Child> = (0..8)
        .map(|i| {
            w.spawn_cli(&[
                "run",
                "--json",
                "--request-id",
                &rand_key(),
                &stref,
                &json!({"name": format!("p{i}")}).to_string(),
            ])
        })
        .collect();
    std::thread::sleep(Duration::from_secs(2));
    let ninth = w.run(&stref, json!({"name": "p9"}), &rand_key());
    w.run.signal(libc::SIGCONT);
    for c in &mut pending {
        let _ = c.wait();
    }
    rep.check(
        "14 busy",
        ninth.code != 0 && ninth.all().contains("busy"),
        "8 pending `ting run status` while the provider is stopped, then a 9th",
        &ninth.excerpt(),
    );

    // ---- 15. restricted token: forbidden on list, call and lookup -----------
    let sref = w.ref_of("spawn");
    let restricted = |args: &[&str]| -> Out {
        let mut a = vec![
            "restricted",
            "--ting",
            &t,
            "--action",
            "resource.read",
            "--",
        ];
        a.extend_from_slice(&["ting"]);
        a.extend_from_slice(args);
        w.cli_as(&w.token, true, &a)
    };
    let l = restricted(&["commands", "--in", &t]);
    let c = restricted(&["run", &sref, "{\"name\":\"n\",\"brief\":\"b\"}"]);
    let lk = restricted(&["lookup", &t, &w.iam, &k2]);
    rep.check(
        "15 restricted token",
        [&l, &c, &lk]
            .iter()
            .all(|o| o.code != 0 && o.all().to_lowercase().contains("forbidden")),
        "ting restricted --ting T --action resource.read -- ting commands|run|lookup",
        &format!("{} / {} / {}", l.excerpt(), c.excerpt(), lk.excerpt()),
    );

    // ---- 16. claims full: claims_full for new calls, old claims still answer -
    {
        let conn = rusqlite::Connection::open(w.dir.join("provider.sqlite")).unwrap();
        conn.busy_timeout(Duration::from_secs(10)).unwrap();
        let have: i64 = conn
            .query_row("SELECT COUNT(*) FROM claims", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
             INSERT INTO claims(ting, caller, key, command, args, state, result)
             SELECT 'filler', 'filler', 'k' || i, 'spawn', '{}', 'done', '{}' FROM n",
            [100_000 - have],
        )
        .unwrap();
    }
    let full = w.run(
        &sref,
        json!({"name": "overflow", "brief": "x"}),
        &rand_key(),
    );
    let old_lookup = w.lookup(&k2).json();
    let old_repeat = w
        .run(
            &sref,
            json!({"name": "nova", "brief": "Summarize /README.md"}),
            &k2,
        )
        .json();
    rep.result("lookup", old_lookup.clone());
    rep.result("call", old_repeat.clone());
    rep.check(
        "16 claims_full",
        full.code != 0
            && full.all().contains("claims_full")
            && old_lookup["state"] == "done"
            && old_repeat["state"] == "done"
            && w.sessions("overflow") == 0,
        "ting run with 100000 claims stored; ting lookup and a repeat of an old key",
        &format!("{} / {old_lookup}", full.excerpt()),
    );

    // ---- 17. every result validates against the section 5 table -------------
    let mut bad = Vec::new();
    for (ctx, v) in &rep.results {
        if let Err(e) = validate(ctx, v) {
            bad.push(format!("{ctx} {v}: {e}"));
        }
    }
    // The validator itself must refuse wrong forms.
    let refuses = validate("call", &json!({"state": "none"})).is_err()
        && validate(
            "lookup",
            &json!({"state": "accepted", "command": "spawn", "text": "t"}),
        )
        .is_err()
        && validate(
            "lookup",
            &json!({"state": "failed", "command": "spawn", "text": "t"}),
        )
        .is_err()
        && validate("lookup", &json!({"state": "done", "command": "spawn"})).is_err();
    rep.check(
        "17 state table",
        bad.is_empty() && refuses && rep.results.len() >= 10,
        "every `ting run --json` and `ting lookup --json` result above",
        &format!("{} results checked; {}", rep.results.len(), bad.join("; ")),
    );

    // ---- report -------------------------------------------------------------
    let mut md = String::from("| item | result | command | evidence |\n|---|---|---|---|\n");
    for (item, ok, cmd, ex) in &rep.rows {
        md.push_str(&format!(
            "| {item} | {} | `{}` | {} |\n",
            if *ok { "pass" } else { "FAIL" },
            cmd.replace('|', "/"),
            ex.replace('|', "/")
        ));
    }
    if let Ok(p) = std::env::var("ACCEPTANCE_REPORT") {
        std::fs::write(p, &md).unwrap();
    }
    let _ = &w.tingd;
    let failed: Vec<_> = rep
        .rows
        .iter()
        .filter(|r| !r.1)
        .map(|r| r.0.clone())
        .collect();
    assert!(failed.is_empty(), "failed items: {failed:?}\n{md}");
}
