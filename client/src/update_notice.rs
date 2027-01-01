//! Daily stderr notice for installer-managed `ting` copies when a newer plain
//! `X.Y.Z` release is published on GitHub Releases.
//!
//! Runs only after a successful eligible command that contacted the Ting
//! server. Never sends credentials or Ting data, never reads anything from a
//! Ting server, never changes stdout or the exit code, and bounds total added
//! latency (including DNS) to at most one second.

use crate::cli::{Cli, Cmd, Shared};
use crate::self_update;
use axoupdater::Version;
use std::env;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CHECK_STATE_FILENAME: &str = ".ting-update-check";
const CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Wall-clock budget for the entire lookup (including DNS), leaving scheduling
/// headroom so added latency stays at most one second.
const LOOKUP_BUDGET: Duration = Duration::from_millis(900);
const LATEST_RELEASE_URL: &str = "https://github.com/sanity-labs/ting/releases/latest";
const EXPECTED_TAG_PREFIX: &str = "https://github.com/sanity-labs/ting/releases/tag/v";

/// Returns `true` when this CLI invocation may show a daily update notice if
/// it succeeds.
pub(crate) fn is_eligible(cli: &Cli) -> bool {
    if cli.json {
        return false;
    }
    !matches!(
        cli.cmd,
        Some(
            Cmd::Connect { .. }
                | Cmd::Mcp { .. }
                | Cmd::Shared(Shared::Skill { .. })
                | Cmd::SelfUpdate { .. }
        )
    )
}

/// Check once per 24 hours per installed copy for a newer release and emit a
/// single stderr line if found. All errors, timeouts, and stderr write
/// failures are completely silent.
pub(crate) fn maybe_notify() {
    if is_suppressed_by_env() {
        return;
    }
    let Ok(copy) = self_update::validate_updatable_copy() else {
        return;
    };
    let Some(now_secs) = now_unix_secs() else {
        return;
    };
    if !try_claim_daily_check(&copy.expected_path, now_secs) {
        return;
    }
    if let Some(latest) = fetch_latest(LOOKUP_BUDGET)
        && copy.current_version < latest
    {
        write_notice_stderr(&format_notice(&copy.current_version, &latest));
    }
}

pub(crate) fn format_notice(current: &Version, latest: &Version) -> String {
    format!(
        "New ting release: {current} -> {latest}. To update this copy for everyone using it: ting self-update"
    )
}

fn write_notice_stderr(line: &str) {
    let mut stderr = io::stderr().lock();
    let _ = writeln!(stderr, "{line}");
    let _ = stderr.flush();
}

fn env_flag_truthy(key: &str) -> bool {
    let Some(val) = env::var_os(key) else {
        return false;
    };
    let Some(s) = val.to_str() else {
        return true;
    };
    let s = s.trim();
    !s.is_empty() && !s.eq_ignore_ascii_case("0") && !s.eq_ignore_ascii_case("false")
}

fn is_suppressed_by_env() -> bool {
    if env::var_os("TING_NO_UPDATE_CHECK")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        })
    {
        return true;
    }
    const CI_VARS: &[&str] = &[
        "CI",
        "CONTINUOUS_INTEGRATION",
        "GITHUB_ACTIONS",
        "GITLAB_CI",
        "CIRCLECI",
        "BUILDKITE",
        "JENKINS_URL",
        "TF_BUILD",
        "TEAMCITY_VERSION",
    ];
    CI_VARS.iter().any(|k| env_flag_truthy(k))
}

fn now_unix_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

fn open_state_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts.open(path)
}

/// Non-blocking per-installed-copy 24-hour claim written before any network
/// use. Stored beside the canonical target executable so all agents sharing
/// that copy share one timestamp regardless of `XDG_CONFIG_HOME` or server URL.
fn try_claim_daily_check(expected_path: &Path, now_secs: u64) -> bool {
    let Some(dir) = expected_path.parent() else {
        return false;
    };
    let state_path = dir.join(CHECK_STATE_FILENAME);
    let Ok(file) = open_state_file(&state_path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut lock) = crate::self_update::FileLock::try_acquire(file) else {
        return false;
    };
    let file = lock.file();

    let mut buf = [0u8; 64];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    if let Ok(text) = std::str::from_utf8(&buf[..n])
        && let Ok(last_secs) = text.trim().parse::<u64>()
        && now_secs.abs_diff(last_secs) < CHECK_INTERVAL_SECS
    {
        return false;
    }

    file.seek(SeekFrom::Start(0)).is_ok()
        && file.set_len(0).is_ok()
        && writeln!(file, "{now_secs}").is_ok()
        && file.flush().is_ok()
}

fn parse_plain_version(raw: &str) -> Option<Version> {
    Version::parse(raw)
        .ok()
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
}

fn parse_redirect_location(location: &str) -> Option<Version> {
    let rest = location.strip_prefix(EXPECTED_TAG_PREFIX)?;
    parse_plain_version(rest)
}

fn extract_version_from_response(resp: &ureq::Response) -> Option<Version> {
    if !matches!(resp.status(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let locations = resp.all("location");
    let [location] = locations.as_slice() else {
        return None;
    };
    parse_redirect_location(location)
}

enum LookupTarget {
    Live,
    /// Loopback-only offline test override, compiled out of release builds.
    #[cfg(debug_assertions)]
    Loopback(String),
    /// Stalled-DNS offline test trigger, compiled out of release builds.
    #[cfg(debug_assertions)]
    StallDns,
}

#[cfg(debug_assertions)]
fn parse_test_update_url(raw: &str) -> Option<LookupTarget> {
    if raw == "stall-dns" {
        return Some(LookupTarget::StallDns);
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() == "http"
        && matches!(parsed.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
    {
        return Some(LookupTarget::Loopback(raw.to_owned()));
    }
    None
}

fn lookup_target() -> Option<LookupTarget> {
    #[cfg(debug_assertions)]
    if let Some(raw) = env::var_os("TING_TEST_UPDATE_URL") {
        let raw = raw.to_str()?;
        return parse_test_update_url(raw);
    }
    Some(LookupTarget::Live)
}

#[cfg(any(debug_assertions, test))]
struct StallingResolver;

#[cfg(any(debug_assertions, test))]
impl ureq::Resolver for StallingResolver {
    fn resolve(&self, _netloc: &str) -> io::Result<Vec<std::net::SocketAddr>> {
        thread::sleep(Duration::from_secs(30));
        Ok(Vec::new())
    }
}

fn build_agent(budget: Duration) -> ureq::AgentBuilder {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(budget)
        .timeout_connect(budget)
        .timeout_read(budget)
        .timeout_write(budget)
        .user_agent(self_update::APP_NAME)
}

fn fetch_latest(budget: Duration) -> Option<Version> {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let (url, agent) = match lookup_target()? {
        LookupTarget::Live => (LATEST_RELEASE_URL.to_owned(), build_agent(budget).build()),
        #[cfg(debug_assertions)]
        LookupTarget::Loopback(url) => (url, build_agent(budget).build()),
        #[cfg(debug_assertions)]
        LookupTarget::StallDns => (
            LATEST_RELEASE_URL.to_owned(),
            build_agent(budget).resolver(StallingResolver).build(),
        ),
    };
    fetch_latest_with_agent(url, agent, budget)
}

/// Run the isolated anonymous HEAD lookup on a worker thread bounded by a hard
/// wall-clock deadline that covers DNS resolution as well as TCP/TLS/HTTP.
/// The worker never writes to stdio or disk; when the command exits, the OS
/// terminates any worker still blocked on DNS.
fn fetch_latest_with_agent(url: String, agent: ureq::Agent, budget: Duration) -> Option<Version> {
    let (tx, rx) = mpsc::sync_channel(1);
    let spawned = thread::Builder::new()
        .name("ting-update-check".into())
        .spawn(move || {
            let result = agent
                .head(&url)
                .call()
                .ok()
                .and_then(|resp| extract_version_from_response(&resp));
            let _ = tx.send(result);
        });
    if spawned.is_err() {
        return None;
    }
    rx.recv_timeout(budget).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::net::TcpListener;
    use std::time::Instant;
    use tempfile::TempDir;

    #[test]
    fn parse_plain_version_accepts_only_canonical_xyz() {
        assert_eq!(parse_plain_version("0.2.5"), Some(Version::new(0, 2, 5)));
        assert_eq!(parse_plain_version("0.3.0"), Some(Version::new(0, 3, 0)));
        assert_eq!(
            parse_plain_version("12.34.567"),
            Some(Version::new(12, 34, 567))
        );
        assert_eq!(parse_plain_version("0.0.0"), Some(Version::new(0, 0, 0)));

        for bad in [
            "",
            "v0.3.0",
            "0.3",
            "0.3.0.1",
            "0.3.0-rc.1",
            "0.3.0+build",
            "01.2.3",
            "0.02.3",
            "0.2.03",
            "0.3.0/",
            "0.3.0?x=1",
            "0.3.0#frag",
            " 0.3.0",
            "0.3.0 ",
            "0.3.0\n",
            "+0.3.0",
            "-0.3.0",
            "999999999999999999999999999999999.0.0",
            "abc",
        ] {
            assert_eq!(parse_plain_version(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn parse_redirect_location_requires_exact_https_repo_tag_url() {
        assert_eq!(
            parse_redirect_location("https://github.com/sanity-labs/ting/releases/tag/v0.3.0"),
            Some(Version::new(0, 3, 0))
        );
        for bad in [
            "http://github.com/sanity-labs/ting/releases/tag/v0.3.0",
            "https://github.com:443/sanity-labs/ting/releases/tag/v0.3.0",
            "https://evil.example/sanity-labs/ting/releases/tag/v0.3.0",
            "https://github.com/other/ting/releases/tag/v0.3.0",
            "https://github.com/sanity-labs/other/releases/tag/v0.3.0",
            "https://github.com/sanity-labs/ting/releases/tag/0.3.0",
            "https://github.com/sanity-labs/ting/releases/tag/v0.3.0-alpha.1",
            "https://github.com/sanity-labs/ting/releases/tag/v0.3.0/",
            "https://github.com/sanity-labs/ting/releases/tag/v0.3.0?a=1",
            "https://github.com/sanity-labs/ting/releases/tag/v0.3.0#top",
            "https://GITHUB.COM/sanity-labs/ting/releases/tag/v0.3.0",
            "/sanity-labs/ting/releases/tag/v0.3.0",
            "",
        ] {
            assert_eq!(parse_redirect_location(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn notice_format_matches_exact_contract() {
        assert_eq!(
            format_notice(&Version::new(0, 2, 5), &Version::new(0, 3, 0)),
            "New ting release: 0.2.5 -> 0.3.0. To update this copy for everyone using it: ting self-update"
        );
    }

    #[test]
    fn eligibility_matches_silent_command_rules() {
        for eligible_args in [
            &["ting", "list"][..],
            &["ting", "status"][..],
            &["ting", "tui"][..],
            &["ting"][..],
            &["ting", "feed"][..],
        ] {
            let cli = Cli::try_parse_from(eligible_args).unwrap();
            assert!(is_eligible(&cli), "expected eligible: {eligible_args:?}");
        }

        for silent_args in [
            &["ting", "--json", "list"][..],
            &["ting", "list", "--json"][..],
            &["ting", "connect"][..],
            &["ting", "connect", "--deliver", "stdout"][..],
            &["ting", "mcp"][..],
            &["ting", "mcp", "--queries"][..],
            &["ting", "skill"][..],
            &["ting", "skill", "start"][..],
            &["ting", "self-update"][..],
            &["ting", "self-update", "--check"][..],
        ] {
            let cli = Cli::try_parse_from(silent_args).unwrap();
            assert!(!is_eligible(&cli), "expected silent: {silent_args:?}");
        }
    }

    #[test]
    fn daily_claim_allows_once_per_24_hours_and_refuses_symlinks() {
        let dir = TempDir::new().unwrap();
        let exe = dir.path().join("ting");
        std::fs::write(&exe, b"bin").unwrap();

        let t0 = 1_700_000_000;
        assert!(try_claim_daily_check(&exe, t0));
        // Still within 24 hours.
        assert!(!try_claim_daily_check(&exe, t0));
        assert!(!try_claim_daily_check(&exe, t0 + CHECK_INTERVAL_SECS - 1));
        // Minor backward clock skew stays suppressed.
        assert!(!try_claim_daily_check(&exe, t0 - 10));
        // A far-future recorded timestamp (>= 24h ahead) does not silence forever.
        let state = dir.path().join(CHECK_STATE_FILENAME);
        std::fs::write(&state, format!("{}\n", t0 + 3 * CHECK_INTERVAL_SECS)).unwrap();
        assert!(try_claim_daily_check(&exe, t0));
        // At exactly 24 hours, a new check is claimed.
        assert!(try_claim_daily_check(&exe, t0 + CHECK_INTERVAL_SECS));
        assert!(!try_claim_daily_check(&exe, t0 + CHECK_INTERVAL_SECS + 1));

        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::symlink;

            // Refuses symlinks without modifying the target.
            let target = dir.path().join("victim");
            std::fs::write(&target, b"keep").unwrap();
            std::fs::remove_file(&state).unwrap();
            symlink(&target, &state).unwrap();
            assert!(!try_claim_daily_check(&exe, t0 + 2 * CHECK_INTERVAL_SECS));
            assert_eq!(std::fs::read(&target).unwrap(), b"keep");

            // Refuses non-regular files (e.g. a FIFO) without blocking.
            std::fs::remove_file(&state).unwrap();
            let fifo_c = CString::new(state.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
            assert!(!try_claim_daily_check(&exe, t0 + 2 * CHECK_INTERVAL_SECS));
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn invalid_test_update_url_fails_closed() {
        assert!(parse_test_update_url("stall-dns").is_some());
        assert!(parse_test_update_url("http://127.0.0.1:8080/latest").is_some());
        for bad in [
            "",
            "not-a-url",
            "https://github.com/sanity-labs/ting/releases/latest",
            "http://example.com/latest",
            "https://127.0.0.1:8080/latest",
        ] {
            assert!(
                parse_test_update_url(bad).is_none(),
                "expected fail-closed for {bad:?}"
            );
        }
    }

    #[test]
    fn stalled_dns_lookup_ends_within_one_second() {
        let agent = build_agent(LOOKUP_BUDGET)
            .resolver(StallingResolver)
            .build();
        let start = Instant::now();
        let got = fetch_latest_with_agent(LATEST_RELEASE_URL.to_owned(), agent, LOOKUP_BUDGET);
        let elapsed = start.elapsed();
        assert_eq!(got, None);
        // Production lookup budget is 900 ms; allow scheduling headroom in tests.
        assert!(
            elapsed < Duration::from_millis(1500),
            "stalled DNS took {elapsed:?}, expected < 1.5s"
        );
    }

    #[test]
    fn duplicate_location_headers_are_rejected() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let resp = "HTTP/1.1 302 Found\r\n\
                        Location: https://github.com/sanity-labs/ting/releases/tag/v0.9.0\r\n\
                        Location: https://github.com/sanity-labs/ting/releases/tag/v0.9.1\r\n\
                        Content-Length: 0\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        });

        let url = format!("http://{addr}/releases/latest");
        let agent = build_agent(LOOKUP_BUDGET).build();
        let got = fetch_latest_with_agent(url, agent, LOOKUP_BUDGET);
        server.join().unwrap();
        assert_eq!(got, None);
    }
}
