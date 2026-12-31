//! Offline integration tests for the daily `ting` update notice.
//! Never contacts GitHub or any external host: all tests use disposable temp
//! homes and local loopback HTTP servers.

#![cfg(debug_assertions)]

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tempfile::TempDir;

const TING_BIN: &str = env!("CARGO_BIN_EXE_ting");
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Copies the test binary to `dest` in a child process. With `fs::copy`, a
/// process spawned by a parallel test can briefly inherit the descriptor open
/// for writing, and running the copy then fails with ETXTBSY on Linux.
fn copy_ting(dest: &Path) {
    let status = Command::new("cp")
        .arg(TING_BIN)
        .arg(dest)
        .status()
        .expect("run cp");
    assert!(status.success(), "cp to {}: {status}", dest.display());
}

/// Minimal loopback mock Ting server that returns deterministic HTTP responses
/// and optionally injects misleading headers to confirm Ting servers never
/// influence the update notice.
struct MockTingServer {
    base_url: String,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTingServer {
    fn start(status: u16, body: &'static str, extra_headers: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf);
                            let reason = match status {
                                200 => "OK",
                                401 => "Unauthorized",
                                500 => "Internal Server Error",
                                _ => "Status",
                            };
                            let resp = format!(
                                "HTTP/1.1 {status} {reason}\r\n\
                                 Content-Type: application/json\r\n\
                                 Content-Length: {}\r\n\
                                 {extra_headers}\
                                 Connection: close\r\n\r\n\
                                 {body}",
                                body.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            stop,
            handle: Some(handle),
        }
    }

    fn start_ok() -> Self {
        Self::start(
            200,
            r#"{"items":[{"id":"t-abcde","slug":"demo","title":"Demo","state":"live","description":"Test"}]}"#,
            "X-Ting-Latest-Version: 99.0.0\r\nLocation: https://evil.example/ting/releases/tag/v99.0.0\r\n",
        )
    }
}

impl Drop for MockTingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Loopback mock redirect server emulating
/// `https://github.com/sanity-labs/ting/releases/latest`.
struct MockRedirectServer {
    url: String,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockRedirectServer {
    fn start(raw_response: String, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_bg = Arc::clone(&hits);
        let reqs_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let hits_c = Arc::clone(&hits_bg);
                        let reqs_c = Arc::clone(&reqs_bg);
                        let resp_c = raw_response.clone();
                        thread::spawn(move || {
                            handle_redirect_conn(stream, &resp_c, delay, hits_c, reqs_c);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://{addr}/sanity-labs/ting/releases/latest"),
            hits,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn start_tag(tag: &str, delay: Duration) -> Self {
        let resp = format!(
            "HTTP/1.1 302 Found\r\n\
             Location: https://github.com/sanity-labs/ting/releases/tag/{tag}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        Self::start(resp, delay)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn recorded_requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

fn handle_redirect_conn(
    mut stream: TcpStream,
    raw_response: &str,
    delay: Duration,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).unwrap_or(0);
    hits.fetch_add(1, Ordering::SeqCst);
    let raw_req = String::from_utf8_lossy(&buf[..n]).to_string();
    requests.lock().unwrap().push(raw_req);
    if !delay.is_zero() {
        thread::sleep(delay);
    }
    let _ = stream.write_all(raw_response.as_bytes());
    let _ = stream.flush();
}

impl Drop for MockRedirectServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn standard_receipt_json(install_prefix: &Path, version: &str) -> serde_json::Value {
    serde_json::json!({
        "install_prefix": install_prefix,
        "install_layout": "flat",
        "binaries": [format!("ting{}", std::env::consts::EXE_SUFFIX)],
        "cdylibs": [],
        "cstaticlibs": [],
        "source": {
            "release_type": "github",
            "owner": "sanity-labs",
            "name": "ting",
            "app_name": "ting"
        },
        "version": version,
        "provider": {
            "source": "cargo-dist",
            "version": "0.34.0"
        },
        "binary_aliases": {},
        "modify_path": false
    })
}

fn write_receipt_json(config_root: &Path, json: &serde_json::Value) -> PathBuf {
    let dir = config_root.join("ting");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ting-receipt.json");
    fs::write(&path, serde_json::to_string_pretty(json).unwrap()).unwrap();
    path
}

fn install_copy(home: &Path) -> PathBuf {
    let bin_dir = home.join(".local/bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join(format!("ting{}", std::env::consts::EXE_SUFFIX));
    copy_ting(&exe);
    write_receipt_json(
        &home.join(".config"),
        &standard_receipt_json(&bin_dir, CURRENT_VERSION),
    );
    exe
}

fn clean_ting_cmd(
    exe: &Path,
    home: &Path,
    ting_url: &str,
    update_url: &str,
    args: &[&str],
) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env("HOME", home)
        .env("TING_URL", ting_url)
        .env("TING_TOKEN", "secret-ting-token-do-not-leak")
        .env("TING_IDENTITY", "agent:secret-identity-do-not-leak")
        .env("TING_TEST_UPDATE_URL", update_url);
    for key in [
        "XDG_CONFIG_HOME",
        "CARGO_HOME",
        "TING_ADMIN_TOKEN",
        "TING_NO_UPDATE_CHECK",
        "TING_DISABLE_UPDATE",
        "TING_UNMANAGED_INSTALL",
        "AXOUPDATER_CONFIG_WORKING_DIR",
        "AXOUPDATER_CONFIG_PATH",
        "CI",
        "CONTINUOUS_INTEGRATION",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "CIRCLECI",
        "BUILDKITE",
        "JENKINS_URL",
        "TF_BUILD",
        "TEAMCITY_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[test]
fn emits_one_stderr_line_without_credentials_or_ting_data_and_throttles_24h() {
    let ting_srv = MockTingServer::start_ok();
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());

    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success(), "{:?}", out);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("demo  t-abcde  Demo  live"), "{stdout}");
    assert!(!stdout.contains("New ting release"), "{stdout}");

    let expected_line = format!(
        "New ting release: {CURRENT_VERSION} -> 0.9.0. To update this copy for everyone using it: ting self-update"
    );
    assert_eq!(stderr.trim_end(), expected_line);
    assert_eq!(redirect.hits(), 1);

    // Inspect recorded request: HEAD only, no credentials or Ting data.
    let reqs = redirect.recorded_requests();
    assert_eq!(reqs.len(), 1);
    let req = &reqs[0];
    assert!(req.starts_with("HEAD "), "{req}");
    let lower = req.to_ascii_lowercase();
    assert!(!lower.contains("authorization:"), "{req}");
    assert!(!lower.contains("cookie:"), "{req}");
    assert!(!req.contains("secret-ting-token"), "{req}");
    assert!(!req.contains("secret-identity"), "{req}");
    assert!(!req.contains(&ting_srv.base_url), "{req}");
    assert!(lower.contains("user-agent: ting\r\n"), "{req}");

    // Second invocation within 24 hours makes no lookup and stays silent.
    let out2 = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout), stdout);
    assert!(
        out2.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(redirect.hits(), 1);

    // Backdate `.ting-update-check` past 24 hours -> next invocation checks again.
    let state_path = exe.parent().unwrap().join(".ting-update-check");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    fs::write(&state_path, format!("{}\n", now.saturating_sub(86_401))).unwrap();

    let out3 = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out3.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out3.stderr).trim_end(),
        expected_line
    );
    assert_eq!(redirect.hits(), 2);
}

#[test]
fn twenty_simultaneous_commands_make_one_lookup_and_one_line() {
    let ting_srv = MockTingServer::start_ok();
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::from_millis(120));
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());

    const N: usize = 20;
    let barrier = Arc::new(Barrier::new(N));
    let mut handles = Vec::with_capacity(N);
    for _ in 0..N {
        let barrier = Arc::clone(&barrier);
        let exe = exe.clone();
        let home_path = home.path().to_path_buf();
        let ting_url = ting_srv.base_url.clone();
        let update_url = redirect.url.clone();
        handles.push(thread::spawn(move || {
            barrier.wait();
            clean_ting_cmd(&exe, &home_path, &ting_url, &update_url, &["list"])
                .output()
                .unwrap()
        }));
    }

    let expected_line = format!(
        "New ting release: {CURRENT_VERSION} -> 0.9.0. To update this copy for everyone using it: ting self-update"
    );
    let mut notices = 0usize;
    for h in handles {
        let out = h.join().unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("demo  t-abcde  Demo  live"), "{stdout}");
        assert!(!stdout.contains("New ting release"), "{stdout}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !stderr.is_empty() {
            assert_eq!(stderr.trim_end(), expected_line);
            notices += 1;
        }
    }
    assert_eq!(
        redirect.hits(),
        1,
        "expected exactly 1 lookup across 20 agents"
    );
    assert_eq!(
        notices, 1,
        "expected exactly 1 notice line across 20 agents"
    );
}

#[test]
fn shared_throttle_across_mixed_xdg_config_and_different_ting_servers() {
    let ting_a = MockTingServer::start_ok();
    let ting_b = MockTingServer::start_ok();
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());

    let xdg_b = TempDir::new().unwrap();
    write_receipt_json(
        xdg_b.path(),
        &standard_receipt_json(exe.parent().unwrap(), CURRENT_VERSION),
    );
    let xdg_empty = TempDir::new().unwrap();

    // Agent A against server A with default ~/.config.
    let out_a = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_a.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out_a.status.success());
    assert!(String::from_utf8_lossy(&out_a.stderr).contains("New ting release:"));
    assert_eq!(redirect.hits(), 1);

    // Agent B against server B with alternate XDG_CONFIG_HOME pointing to same binary.
    let out_b = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_b.base_url,
        &redirect.url,
        &["list"],
    )
    .env("XDG_CONFIG_HOME", xdg_b.path())
    .output()
    .unwrap();
    assert!(out_b.status.success());
    assert!(out_b.stderr.is_empty());
    assert_eq!(redirect.hits(), 1);

    // Agent C with empty XDG_CONFIG_HOME (missing receipt) stays silent too.
    let out_c = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_b.base_url,
        &redirect.url,
        &["list"],
    )
    .env("XDG_CONFIG_HOME", xdg_empty.path())
    .output()
    .unwrap();
    assert!(out_c.status.success());
    assert!(out_c.stderr.is_empty());
    assert_eq!(redirect.hits(), 1);
}

#[test]
fn stalled_dns_lookup_does_not_hold_up_command_and_records_daily_claim() {
    let ting_srv = MockTingServer::start_ok();
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());

    let start = Instant::now();
    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        "stall-dns",
        &["list"],
    )
    .output()
    .unwrap();
    let elapsed = start.elapsed();

    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("demo  t-abcde  Demo  live"));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The unit test `stalled_dns_lookup_ends_within_one_second` checks the
    // 900ms budget. This includes starting a fresh binary on a busy machine, so
    // it only checks that the command does not wait out the 30s stall.
    assert!(
        elapsed < Duration::from_secs(10),
        "stalled DNS command took {elapsed:?}"
    );
    assert!(exe.parent().unwrap().join(".ting-update-check").exists());

    // Follow-up command is silent and does not stall again for 24h.
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);
    let out2 = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out2.status.success());
    assert!(out2.stderr.is_empty());
    assert_eq!(redirect.hits(), 0);
}

#[cfg(unix)]
#[test]
fn broken_pipe_stderr_preserves_exit_zero_and_stdout() {
    use std::os::unix::io::FromRawFd;

    let ting_srv = MockTingServer::start_ok();
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());

    // Create a pipe and close the read end immediately so any stderr write gets EPIPE.
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe {
        libc::close(fds[0]);
    }
    let broken_stderr = unsafe { Stdio::from_raw_fd(fds[1]) };

    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_srv.base_url,
        &redirect.url,
        &["list"],
    )
    .stdout(Stdio::piped())
    .stderr(broken_stderr)
    .output()
    .unwrap();

    assert_eq!(redirect.hits(), 1, "update notice path must have executed");
    assert!(
        out.status.success(),
        "broken stderr must not alter exit status: {:?}",
        out.status
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("demo  t-abcde  Demo  live"),
        "stdout must stay intact"
    );

    // Also verify genuinely closed stderr (2>&-) preserves exit 0 and stdout.
    let _ = fs::remove_file(exe.parent().unwrap().join(".ting-update-check"));
    let out_closed = Command::new("sh")
        .args(["-c", "exec \"$1\" list 2>&-", "--", exe.to_str().unwrap()])
        .env("HOME", home.path())
        .env("TING_URL", &ting_srv.base_url)
        .env("TING_TOKEN", "secret-ting-token-do-not-leak")
        .env("TING_IDENTITY", "agent:secret-identity-do-not-leak")
        .env("TING_TEST_UPDATE_URL", &redirect.url)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("CARGO_HOME")
        .env_remove("TING_NO_UPDATE_CHECK")
        .env_remove("TING_DISABLE_UPDATE")
        .env_remove("TING_UNMANAGED_INSTALL")
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .output()
        .unwrap();
    assert_eq!(redirect.hits(), 2);
    assert!(
        out_closed.status.success(),
        "closed stderr (2>&-) must preserve exit 0: {:?}",
        out_closed.status
    );
    assert!(
        String::from_utf8_lossy(&out_closed.stdout).contains("demo  t-abcde  Demo  live"),
        "stdout must stay intact with closed stderr"
    );
}

#[test]
fn wrong_versions_bad_locations_and_errors_stay_silent_until_next_day() {
    let ting_srv = MockTingServer::start_ok();
    let valid_redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);
    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());
    let state_path = exe.parent().unwrap().join(".ting-update-check");

    let bad_responses = [
        // Equal version
        format!(
            "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v{CURRENT_VERSION}\r\nContent-Length: 0\r\n\r\n"
        ),
        // Lower version
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.1.9\r\nContent-Length: 0\r\n\r\n".into(),
        // Prerelease
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.9.0-rc.1\r\nContent-Length: 0\r\n\r\n".into(),
        // Build metadata
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.9.0+meta\r\nContent-Length: 0\r\n\r\n".into(),
        // Leading zero
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.09.0\r\nContent-Length: 0\r\n\r\n".into(),
        // Wrong host
        "HTTP/1.1 302 Found\r\nLocation: https://evil.example/sanity-labs/ting/releases/tag/v0.9.0\r\nContent-Length: 0\r\n\r\n".into(),
        // Wrong repo
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/other/ting/releases/tag/v0.9.0\r\nContent-Length: 0\r\n\r\n".into(),
        // Plain HTTP Location
        "HTTP/1.1 302 Found\r\nLocation: http://github.com/sanity-labs/ting/releases/tag/v0.9.0\r\nContent-Length: 0\r\n\r\n".into(),
        // Duplicate Location headers
        "HTTP/1.1 302 Found\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.9.0\r\nLocation: https://github.com/sanity-labs/ting/releases/tag/v0.9.1\r\nContent-Length: 0\r\n\r\n".into(),
        // 200 OK instead of redirect
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into(),
        // 500 server error
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n".into(),
    ];

    for (idx, resp) in bad_responses.into_iter().enumerate() {
        let _ = fs::remove_file(&state_path);
        let bad_srv = MockRedirectServer::start(resp, Duration::ZERO);
        let out = clean_ting_cmd(
            &exe,
            home.path(),
            &ting_srv.base_url,
            &bad_srv.url,
            &["list"],
        )
        .output()
        .unwrap();
        assert!(out.status.success(), "case {idx}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("demo  t-abcde  Demo  live"),
            "case {idx}"
        );
        assert!(
            out.stderr.is_empty(),
            "case {idx} leaked stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(bad_srv.hits(), 1, "case {idx}");

        // Must stay silent until next day even if a valid release appears immediately.
        let follow = clean_ting_cmd(
            &exe,
            home.path(),
            &ting_srv.base_url,
            &valid_redirect.url,
            &["list"],
        )
        .output()
        .unwrap();
        assert!(follow.status.success(), "case {idx} follow-up");
        assert!(follow.stderr.is_empty(), "case {idx} follow-up stderr");
        assert_eq!(valid_redirect.hits(), 0, "case {idx} follow-up hit");
    }
}

#[test]
fn all_silent_commands_envs_failures_and_non_updatable_copies_make_zero_lookups() {
    let ting_ok = MockTingServer::start_ok();
    // Use non-retryable HTTP 401 so failed-command tests settle immediately
    // even with client retry logic for transient 5xx responses.
    let ting_401 =
        MockTingServer::start(401, r#"{"error":"unauthorized","message":"rejected"}"#, "");
    let redirect = MockRedirectServer::start_tag("v0.9.0", Duration::ZERO);

    let home = TempDir::new().unwrap();
    let exe = install_copy(home.path());
    let state_path = exe.parent().unwrap().join(".ting-update-check");

    // 1. --json
    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["--json", "list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());

    // 2. skill & help & version
    for args in [
        &["skill"][..],
        &["skill", "start"],
        &["--help"],
        &["--version"],
    ] {
        let out = clean_ting_cmd(&exe, home.path(), &ting_ok.base_url, &redirect.url, args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        assert!(out.stderr.is_empty(), "{args:?}");
    }

    // 3. mcp and mcp --queries (close cleanly on stdin EOF)
    for args in [&["mcp"][..], &["mcp", "--queries"]] {
        let out = clean_ting_cmd(&exe, home.path(), &ting_ok.base_url, &redirect.url, args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        assert!(out.stderr.is_empty(), "{args:?}");
    }

    // 3b. bare `ting` in non-tty prints help and exits 2 without checking updates
    let out = clean_ting_cmd(&exe, home.path(), &ting_ok.base_url, &redirect.url, &[])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("New ting release"));

    // 4. ting connect (fails immediately on 401 without touching redirect server)
    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_401.base_url,
        &redirect.url,
        &["connect", "--deliver", "stdout"],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("New ting release"));

    // 5. Failed command that contacted the Ting server (HTTP 401)
    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_401.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("New ting release"));

    // 6. TING_NO_UPDATE_CHECK=1
    let out = clean_ting_cmd(
        &exe,
        home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["list"],
    )
    .env("TING_NO_UPDATE_CHECK", "1")
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());

    // 7. CI environments
    for (k, v) in [("CI", "true"), ("GITHUB_ACTIONS", "true")] {
        let out = clean_ting_cmd(
            &exe,
            home.path(),
            &ting_ok.base_url,
            &redirect.url,
            &["list"],
        )
        .env(k, v)
        .output()
        .unwrap();
        assert!(out.status.success(), "{k}={v}");
        assert!(out.stderr.is_empty(), "{k}={v}");
    }

    // 8. Env vars that make `ting self-update` refuse this copy
    for (k, v) in [
        ("TING_DISABLE_UPDATE", "1"),
        ("TING_UNMANAGED_INSTALL", "1"),
    ] {
        let out = clean_ting_cmd(
            &exe,
            home.path(),
            &ting_ok.base_url,
            &redirect.url,
            &["list"],
        )
        .env(k, v)
        .output()
        .unwrap();
        assert!(out.status.success(), "{k}={v}");
        assert!(out.stderr.is_empty(), "{k}={v}");
    }

    // 9. Source build (running TING_BIN directly, even though HOME has a valid receipt for ~/.local/bin/ting)
    let out = clean_ting_cmd(
        Path::new(TING_BIN),
        home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());

    assert_eq!(
        redirect.hits(),
        0,
        "none of the silent cases may hit redirect server"
    );
    assert!(
        !state_path.exists(),
        "none of the silent cases may write .ting-update-check"
    );

    // 10. lab-ting symlink and generic symlink
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let lab_home = TempDir::new().unwrap();
        let lab_bin = lab_home
            .path()
            .join(".local/share/lab-ting/versions/v0.2.0/ting");
        fs::create_dir_all(lab_bin.parent().unwrap()).unwrap();
        copy_ting(&lab_bin);
        let lab_bin_dir = lab_home.path().join(".local/bin");
        fs::create_dir_all(&lab_bin_dir).unwrap();
        let lab_link = lab_bin_dir.join("ting");
        symlink(&lab_bin, &lab_link).unwrap();
        write_receipt_json(
            &lab_home.path().join(".config"),
            &standard_receipt_json(&lab_bin_dir, CURRENT_VERSION),
        );

        let out = clean_ting_cmd(
            &lab_link,
            lab_home.path(),
            &ting_ok.base_url,
            &redirect.url,
            &["list"],
        )
        .output()
        .unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty());

        let sym_home = TempDir::new().unwrap();
        let real_other = sym_home.path().join("other/ting");
        fs::create_dir_all(real_other.parent().unwrap()).unwrap();
        copy_ting(&real_other);
        let sym_bin_dir = sym_home.path().join(".local/bin");
        fs::create_dir_all(&sym_bin_dir).unwrap();
        let sym_link = sym_bin_dir.join("ting");
        symlink(&real_other, &sym_link).unwrap();
        write_receipt_json(
            &sym_home.path().join(".config"),
            &standard_receipt_json(&sym_bin_dir, CURRENT_VERSION),
        );

        let out = clean_ting_cmd(
            &sym_link,
            sym_home.path(),
            &ting_ok.base_url,
            &redirect.url,
            &["list"],
        )
        .output()
        .unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
    }

    // 11. Foreign receipt and mismatched receipt version
    let bad_home = TempDir::new().unwrap();
    let bad_exe = install_copy(bad_home.path());
    let mut foreign = standard_receipt_json(bad_exe.parent().unwrap(), CURRENT_VERSION);
    foreign["source"]["owner"] = serde_json::json!("other-org");
    write_receipt_json(&bad_home.path().join(".config"), &foreign);
    let out = clean_ting_cmd(
        &bad_exe,
        bad_home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());

    let mismatch = standard_receipt_json(bad_exe.parent().unwrap(), "9.9.9");
    write_receipt_json(&bad_home.path().join(".config"), &mismatch);
    let out = clean_ting_cmd(
        &bad_exe,
        bad_home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());

    // 12. Busy `.ting-update-check` lock held by another process stays silent without blocking
    let lock_home = TempDir::new().unwrap();
    let lock_exe = install_copy(lock_home.path());
    let state_file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_exe.parent().unwrap().join(".ting-update-check"))
        .unwrap();
    state_file.try_lock().unwrap();
    let out = clean_ting_cmd(
        &lock_exe,
        lock_home.path(),
        &ting_ok.base_url,
        &redirect.url,
        &["list"],
    )
    .output()
    .unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    drop(state_file);

    assert_eq!(redirect.hits(), 0);
}
