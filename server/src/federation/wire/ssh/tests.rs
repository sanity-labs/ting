//! The "ssh" program is a `/bin/sh` shim speaking the stdio protocol, run via
//! `Pool::with("/bin/sh", [shim], ..)` (no PATH changes, no ETXTBSY races).
use super::*;
use std::time::Duration;
use tempfile::TempDir;

const SECS: Duration = Duration::from_secs(10);

fn octal(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("\\{b:03o}")).collect()
}
/// `printf` command writing a reply frame: receipt length, body length, data.
fn frame(receipt: u32, body: u32, data: &[u8]) -> String {
    let mut raw = receipt.to_be_bytes().to_vec();
    raw.extend(body.to_be_bytes());
    raw.extend(data);
    format!("printf '{}'", octal(&raw))
}
fn ok(body: &[u8]) -> String {
    frame(0, body.len() as u32, body)
}
/// One byte at a time with pauses, to exercise partial reads.
fn dribble(raw: &[u8]) -> String {
    let items: String = raw.iter().map(|b| format!("'\\{b:03o}' ")).collect();
    format!("for b in {items}; do printf \"$b\"; sleep 0.01; done")
}

struct Fx {
    dir: TempDir,
    pool: Pool,
}
impl Fx {
    /// `start` runs before the greeting; `each` after each request is consumed.
    fn new(start: &str, each: &str, idle: Duration, max_idle: usize) -> Self {
        Self::greeting(start, "printf TINGSSH1", each, idle, max_idle)
    }
    fn greeting(start: &str, greet: &str, each: &str, idle: Duration, max_idle: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display();
        let script = format!(
            r#"D='{d}'
echo $$ >> "$D/pids"
printf '%s\n' "$@" > "$D/argv"
env | cut -d= -f1 | sort > "$D/env"
{start}
{greet}
while :; do
  h=$(dd bs=1 count=4 2>/dev/null | od -An -tx1 | tr -d ' \n')
  [ -z "$h" ] && exit 0
  dd bs=1 count=$((0x$h)) >/dev/null 2>&1
  echo r >> "$D/reqs"
  {each}
done
"#
        );
        let path = dir.path().join("ssh.sh");
        std::fs::write(&path, script).unwrap();
        let pool = Pool::with("/bin/sh".into(), vec![path.into()], idle, max_idle);
        Self { dir, pool }
    }
    fn simple(each: &str) -> Self {
        Self::new("", each, IDLE, MAX_IDLE)
    }
    fn lines(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join(name))
            .map(|s| s.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }
    fn pids(&self) -> Vec<u32> {
        self.lines("pids")
            .iter()
            .map(|p| p.parse().unwrap())
            .collect()
    }
    async fn call(&self, url: &str, request: &[u8]) -> Result<Incoming> {
        self.call_within(url, request, SECS).await
    }
    async fn call_within(&self, url: &str, request: &[u8], t: Duration) -> Result<Incoming> {
        let target = Target::parse(url).unwrap();
        self.pool
            .exchange(target, request.to_vec(), t, None, Ok)
            .await
    }
}
/// Reaped, not merely killed: a zombie would still show in `ps`.
async fn gone(pid: u32) -> bool {
    for _ in 0..100 {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        if out.stdout.iter().all(u8::is_ascii_whitespace) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}
fn frame_bytes(r: Incoming) -> Vec<u8> {
    match r {
        Incoming::Frame(raw) => raw,
        other => panic!("{other:?}"),
    }
}
fn code(r: Result<Incoming>) -> (u16, &'static str) {
    let e = r.unwrap_err();
    (e.0, e.1)
}
fn expected() -> large::Expected {
    large::Expected {
        home: [1; 32],
        pin: [2; 32],
        until: 0,
        binding: [3; 32],
    }
}

#[test]
fn argv_is_fixed_and_separate() {
    let t = |s| Target::parse(s).unwrap();
    let a = argv(
        t("ssh://bob@host.example:2222/"),
        Duration::from_millis(2500),
    );
    assert_eq!(&a[..3], ["-T", "-a", "-x"]);
    assert!(a.windows(2).any(|w| w == ["-o", "BatchMode=yes"]));
    assert!(
        a.windows(2)
            .any(|w| w == ["-o", "StrictHostKeyChecking=yes"])
    );
    assert!(a.windows(2).any(|w| w == ["-o", "ControlPath=none"]));
    assert!(a.windows(2).any(|w| w == ["-o", "ClearAllForwardings=yes"]));
    assert!(a.windows(2).any(|w| w == ["-o", "ConnectTimeout=3"]));
    assert!(a.windows(2).any(|w| w == ["-p", "2222"]));
    assert!(a.windows(2).any(|w| w == ["-l", "bob"]));
    assert_eq!(a[a.len() - 3..], ["--", "host.example", "tingd peer-stdio"]);
    // IPv6 is unbracketed, plain aliases carry no -l/-p, a huge deadline is capped.
    let a = argv(t("ssh://[::1]"), Duration::from_secs(300));
    assert!(!a.contains(&"-l".into()) && !a.contains(&"-p".into()));
    assert_eq!(a[a.len() - 3..], ["--", "::1", "tingd peer-stdio"]);
    assert!(a.contains(&"ConnectTimeout=30".to_string()));
}

#[tokio::test]
async fn round_trip_argv_and_clean_environment() {
    let fx = Fx::simple(&ok(b"REPLY"));
    let got = fx.call("ssh://bob@prod:2200", b"hello").await.unwrap();
    assert_eq!(frame_bytes(got), b"REPLY");
    let argv = fx.lines("argv");
    assert_eq!(argv.last().unwrap(), "tingd peer-stdio");
    assert_eq!(argv[argv.len() - 3..][1], "prod");
    let env = fx.lines("env");
    let allowed = [
        "HOME",
        "PATH",
        "USER",
        "LOGNAME",
        "SSH_AUTH_SOCK",
        "PWD",
        "_",
        "SHLVL",
        "OLDPWD",
    ];
    for name in &env {
        assert!(allowed.contains(&name.as_str()), "leaked {name}");
    }
}

#[tokio::test]
async fn sequential_calls_reuse_one_process_per_destination() {
    let fx = Fx::simple(&ok(b"OK"));
    for _ in 0..3 {
        assert_eq!(frame_bytes(fx.call("ssh://a", b"x").await.unwrap()), b"OK");
    }
    assert_eq!(fx.pids().len(), 1);
    assert_eq!(fx.lines("reqs").len(), 3);
    // A different spelling (user, port or alias) is a different destination.
    fx.call("ssh://u@a", b"x").await.unwrap();
    fx.call("ssh://a:22", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 3);
    fx.call("ssh://a", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 3);
}

#[tokio::test]
async fn concurrent_calls_use_separate_sessions() {
    let fx = Fx::simple(&format!("sleep 0.3; {}", ok(b"OK")));
    let (a, b) = tokio::join!(fx.call("ssh://a", b"1"), fx.call("ssh://a", b"2"));
    a.unwrap();
    b.unwrap();
    assert_eq!(fx.pids().len(), 2);
    // Both are parked now and reusable.
    fx.call("ssh://a", b"3").await.unwrap();
    assert_eq!(fx.pids().len(), 2);
}

#[tokio::test]
async fn partial_reads_and_writes() {
    let mut reply = 0u32.to_be_bytes().to_vec();
    reply.extend(5u32.to_be_bytes());
    reply.extend(b"slow!");
    let fx = Fx::greeting("", &dribble(b"TINGSSH1"), &dribble(&reply), IDLE, MAX_IDLE);
    let request = vec![7u8; 100_000];
    assert_eq!(
        frame_bytes(fx.call("ssh://a", &request).await.unwrap()),
        b"slow!"
    );
}

#[tokio::test]
async fn bad_greeting_is_sanitized_and_killed() {
    // A shell banner; also nothing may be sent before the greeting matched.
    let fx = Fx::greeting(
        "",
        "printf 'Welcome to host\\n'; sleep 5",
        "",
        IDLE,
        MAX_IDLE,
    );
    let e = fx.call("ssh://a", b"secret").await.unwrap_err();
    assert_eq!((e.0, e.1), (502, "peer_unavailable"));
    assert!(e.2.contains("Could not start SSH delegate"));
    assert!(fx.lines("reqs").is_empty());
    assert!(gone(fx.pids()[0]).await);
}

#[tokio::test]
async fn spawn_failure_is_actionable() {
    let pool = Pool::with("/nonexistent/ssh".into(), vec![], IDLE, MAX_IDLE);
    let target = Target::parse("ssh://a").unwrap();
    let e = pool
        .exchange(target, b"x".to_vec(), SECS, None, Ok)
        .await
        .unwrap_err();
    assert_eq!((e.0, e.1), (502, "peer_unavailable"));
    assert!(e.2.contains("Could not start SSH delegate"));
}

#[tokio::test]
async fn early_exit_before_greeting() {
    let fx = Fx::greeting("", "exit 255", "", IDLE, MAX_IDLE);
    let e = fx.call("ssh://a", b"x").await.unwrap_err();
    assert_eq!(e.1, "peer_unavailable");
    assert!(e.2.contains("Could not start"));
}

#[tokio::test]
async fn deadline_covers_connect_and_kills() {
    let fx = Fx::new("sleep 5", "", IDLE, MAX_IDLE);
    let started = std::time::Instant::now();
    let r = fx
        .call_within("ssh://a", b"x", Duration::from_millis(300))
        .await;
    assert_eq!(code(r).1, "peer_unavailable");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert!(gone(fx.pids()[0]).await);
}

#[tokio::test]
async fn deadline_covers_reply_and_discards_without_retry() {
    let fx = Fx::simple("sleep 5");
    let started = std::time::Instant::now();
    let r = fx
        .call_within("ssh://a", b"x", Duration::from_millis(600))
        .await;
    assert_eq!(code(r), (502, "peer_unavailable"));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(fx.lines("reqs").len(), 1, "never replayed");
    assert!(gone(fx.pids()[0]).await);
}

#[cfg(unix)]
#[tokio::test]
async fn timed_out_login_stops_jump_helper_too() {
    let fx = Fx::new(
        "sleep 30 & echo $! > \"$D/helper\"; wait",
        "",
        IDLE,
        MAX_IDLE,
    );
    assert!(
        fx.call_within("ssh://a", b"x", Duration::from_secs(1))
            .await
            .is_err()
    );
    assert!(gone(fx.pids()[0]).await);
    let helper = fx.lines("helper")[0].clone();
    // Grandchildren can briefly be zombies until init collects them.
    for _ in 0..60 {
        let status = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &helper])
            .output()
            .unwrap();
        let status = String::from_utf8_lossy(&status.stdout);
        if status.trim().is_empty() || status.trim().starts_with('Z') {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("proxy helper survived connection timeout");
}

#[tokio::test]
async fn cancellation_reaps_the_process() {
    let fx = Fx::simple("sleep 5");
    let r = tokio::time::timeout(Duration::from_millis(500), fx.call("ssh://a", b"x")).await;
    assert!(r.is_err());
    assert!(gone(fx.pids()[0]).await);
}

#[tokio::test]
async fn lost_reply_discards_session_and_next_call_reconnects() {
    // The first process dies mid-body; later ones behave. No internal retry.
    let each = format!(
        "if [ $(wc -l < \"$D/pids\") -eq 1 ]; then printf '\\000\\000\\000\\000\\000\\000\\000\\005ab'; exit 0; fi; {}",
        ok(b"fine")
    );
    let fx = Fx::simple(&each);
    assert_eq!(
        code(fx.call("ssh://a", b"x").await),
        (502, "peer_unavailable")
    );
    assert_eq!(fx.lines("reqs").len(), 1);
    assert_eq!(
        frame_bytes(fx.call("ssh://a", b"x").await.unwrap()),
        b"fine"
    );
    assert_eq!(fx.pids().len(), 2);
    assert_eq!(fx.lines("reqs").len(), 2);
}

#[tokio::test]
async fn bad_reply_lengths_are_rejected_and_discard() {
    let cases = [
        ("zero body", frame(0, 0, b"")),
        ("over reply limit", frame(0, REPLY_LIMIT as u32 + 1, b"")),
        ("huge", frame(0, u32::MAX, b"")),
        // A receipt is only valid when a large scan was requested.
        ("unexpected receipt", frame(3, 2, b"abab")),
    ];
    for (name, reply) in cases {
        let fx = Fx::simple(&reply);
        assert_eq!(
            code(fx.call("ssh://a", b"x").await).1,
            "peer_unavailable",
            "{name}"
        );
        assert!(gone(fx.pids()[0]).await, "{name}");
    }
}

#[tokio::test]
async fn expected_large_bounds_and_bad_receipts() {
    let long = RECEIPT_LIMIT as u32 + 1;
    let cases = [
        ("long receipt", frame(long, 2, b"")),
        ("zero body", frame(3, 0, b"abc")),
        ("over max", frame(3, large::MAX as u32 + 1, b"abc")),
        ("garbage receipt", frame(3, 2, b"abab")),
        ("non ascii", frame(3, 2, &[0xff, 0xfe, 0xfd, b'a', b'b'])),
    ];
    for (name, reply) in cases {
        let fx = Fx::simple(&reply);
        let target = Target::parse("ssh://a").unwrap();
        let r = fx
            .pool
            .exchange(target, b"x".to_vec(), SECS, Some(expected()), Ok)
            .await;
        assert_eq!(code(r).1, "peer_unavailable", "{name}");
        assert!(gone(fx.pids()[0]).await, "{name}");
    }
}

#[tokio::test]
async fn request_size_is_checked_before_any_process() {
    let fx = Fx::simple(&ok(b"OK"));
    let target = Target::parse("ssh://a").unwrap();
    let r = fx.pool.exchange(target, vec![], SECS, None, Ok).await;
    assert_eq!(r.unwrap_err().0, 422);
    let r = fx
        .pool
        .exchange(target, vec![0; REQUEST_LIMIT + 1], SECS, None, Ok)
        .await;
    assert_eq!(r.unwrap_err().0, 413);
    assert!(fx.pids().is_empty());
    let exact = vec![1; REQUEST_LIMIT];
    assert_eq!(
        frame_bytes(fx.call("ssh://a", &exact[..1000]).await.unwrap()),
        b"OK"
    );
}

#[tokio::test]
async fn idle_sessions_expire_and_are_reaped() {
    let fx = Fx::new("", &ok(b"OK"), Duration::from_millis(200), MAX_IDLE);
    fx.call("ssh://a", b"x").await.unwrap();
    assert!(gone(fx.pids()[0]).await);
    assert!(fx.pool.0.lock().idle.is_empty());
    fx.call("ssh://a", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 2);
}

#[tokio::test]
async fn taking_a_session_cancels_its_timer() {
    let fx = Fx::new(
        "",
        &format!("sleep 0.3; {}", ok(b"OK")),
        Duration::from_millis(500),
        4,
    );
    fx.call("ssh://a", b"x").await.unwrap();
    // Reuse keeps the same process alive beyond the first idle deadline.
    tokio::time::sleep(Duration::from_millis(300)).await;
    fx.call("ssh://a", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 1);
}

#[tokio::test]
async fn idle_pool_is_bounded_and_evicts_oldest() {
    let fx = Fx::new("", &ok(b"OK"), IDLE, 2);
    for host in ["a", "b", "c"] {
        fx.call(&format!("ssh://{host}"), b"x").await.unwrap();
    }
    let pids = fx.pids();
    assert!(gone(pids[0]).await);
    assert_eq!(fx.pool.0.lock().idle.len(), 2);
    assert!(!gone_now(pids[1]) && !gone_now(pids[2]));
    // "a" was evicted so it needs a new process; "c" is still warm.
    fx.call("ssh://c", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 3);
    fx.call("ssh://a", b"x").await.unwrap();
    assert_eq!(fx.pids().len(), 4);
}
fn gone_now(pid: u32) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    out.stdout.iter().all(u8::is_ascii_whitespace)
}

#[tokio::test]
async fn parked_session_that_exited_is_replaced_without_sending() {
    // The shim serves a single request, then exits.
    let fx = Fx::simple(&format!("{}; exit 0", ok(b"OK")));
    fx.call("ssh://a", b"x").await.unwrap();
    assert!(gone_reaped_soon(&fx).await);
    assert_eq!(frame_bytes(fx.call("ssh://a", b"x").await.unwrap()), b"OK");
    assert_eq!(fx.pids().len(), 2);
    assert_eq!(fx.lines("reqs").len(), 2);
}
/// Wait until the parked shim has exited (it is then a zombie or gone).
async fn gone_reaped_soon(fx: &Fx) -> bool {
    let pid = fx.pids()[0];
    for _ in 0..100 {
        let out = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        if stat.trim().is_empty() || stat.trim().starts_with('Z') {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn stray_bytes_on_a_parked_session_discard_it() {
    // Unsolicited output after the reply (e.g. a late banner) poisons the stream.
    let fx = Fx::simple(&format!("{}; printf junk; sleep 5", ok(b"OK")));
    fx.call("ssh://a", b"x").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let r = tokio::time::timeout(Duration::from_secs(1), fx.call("ssh://a", b"x")).await;
    // Second call used a fresh process (which also ends with junk after reply).
    assert_eq!(frame_bytes(r.unwrap().unwrap()), b"OK");
    assert_eq!(fx.pids().len(), 2);
    assert!(gone(fx.pids()[0]).await);
}

#[tokio::test]
async fn shutdown_kills_idle_and_refuses_new_work() {
    let fx = Fx::simple(&ok(b"OK"));
    fx.call("ssh://a", b"x").await.unwrap();
    fx.call("ssh://b", b"x").await.unwrap();
    fx.pool.shutdown();
    for pid in fx.pids() {
        assert!(gone(pid).await);
    }
    assert_eq!(code(fx.call("ssh://a", b"x").await).0, 503);
}

#[tokio::test]
async fn in_flight_session_is_not_parked_after_shutdown() {
    let fx = Fx::simple(&format!("sleep 0.3; {}", ok(b"OK")));
    let (r, ()) = tokio::join!(fx.call("ssh://a", b"x"), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        fx.pool.shutdown();
    });
    r.unwrap();
    assert!(fx.pool.0.lock().idle.is_empty());
    assert!(gone(fx.pids()[0]).await);
}

#[tokio::test]
async fn dropping_the_pool_leaves_no_process() {
    let fx = Fx::simple(&ok(b"OK"));
    fx.call("ssh://a", b"x").await.unwrap();
    let pid = fx.pids()[0];
    let Fx { dir, pool } = fx;
    drop(pool);
    assert!(gone(pid).await);
    drop(dir);
}

#[tokio::test]
async fn active_sessions_are_bounded() {
    let fx = Fx::simple(&format!("sleep 1; {}", ok(b"OK")));
    let results = tokio::join!(
        fx.call("ssh://a", b"x"),
        fx.call("ssh://a", b"x"),
        fx.call("ssh://a", b"x"),
        fx.call("ssh://a", b"x"),
        fx.call("ssh://a", b"x"),
    );
    assert_eq!(MAX_ACTIVE, 4);
    let all = [results.0, results.1, results.2, results.3, results.4];
    assert_eq!(all.iter().filter(|r| r.is_ok()).count(), MAX_ACTIVE);
    let busy: Vec<_> = all.into_iter().filter_map(|r| r.err()).collect();
    assert_eq!(busy.len(), 1);
    assert_eq!(busy[0].0, 429);
    assert_eq!(fx.pids().len(), MAX_ACTIVE);
}

/// Feeds one byte per poll with a pending wake in between.
struct Trickle {
    data: Vec<u8>,
    at: usize,
    flip: bool,
}
impl AsyncRead for Trickle {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        self.flip = !self.flip;
        if self.flip {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if self.at < self.data.len() && buf.remaining() > 0 {
            buf.put_slice(&self.data[self.at..=self.at]);
            self.at += 1;
        }
        Poll::Ready(Ok(()))
    }
}
fn trickle(data: Vec<u8>) -> Trickle {
    Trickle {
        data,
        at: 0,
        flip: false,
    }
}

#[tokio::test]
async fn read_reply_handles_one_byte_reads_and_leaves_rest() {
    let mut raw = vec![0, 0, 0, 0, 0, 0, 0, 3];
    raw.extend(b"abcNEXT");
    let mut r = trickle(raw);
    assert_eq!(frame_bytes(read_reply(&mut r, None).await.unwrap()), b"abc");
    let mut rest = Vec::new();
    r.data.drain(..r.at);
    rest.extend(r.data);
    assert_eq!(rest, b"NEXT");
}

#[tokio::test]
async fn read_reply_rejects_truncation_and_bad_lengths() {
    for raw in [
        vec![],
        vec![0, 0, 0, 0, 0, 0],
        vec![0, 0, 0, 0, 0, 0, 0, 5, b'a', b'b'],
        vec![0, 0, 0, 0, 0, 0, 0, 0],
        vec![0, 0, 0, 1, 0, 0, 0, 1, b'a', b'b'],
    ] {
        assert!(read_reply(&mut trickle(raw), None).await.is_err());
    }
    let mut big = vec![0, 0, 0, 0];
    big.extend((REPLY_LIMIT as u32 + 1).to_be_bytes());
    assert!(read_reply(&mut trickle(big), None).await.is_err());
    // Exactly the limit is accepted up to EOF-less truncation detection.
    let mut max = vec![0, 0, 0, 0];
    max.extend((REPLY_LIMIT as u32).to_be_bytes());
    max.extend(vec![1u8; REPLY_LIMIT]);
    let mut reader = &max[..];
    let got = read_reply(&mut reader, None).await.unwrap();
    assert_eq!(frame_bytes(got).len(), REPLY_LIMIT);
}
