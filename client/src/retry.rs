//! Shared HTTP failure classification, safe diagnostics, and connector outage tracking.
use crate::http::HttpError;
use rand::{Rng, rngs::OsRng};
#[cfg(any(test, debug_assertions))]
use std::env;
use std::{
    fmt, io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// Default connector retry timings (production values).
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(5);
pub const DEFAULT_NOTICE_AFTER: Duration = Duration::from_secs(120);
pub const DEFAULT_RECOVERY_PROBATION: Duration = Duration::from_secs(10);
pub const DEFAULT_RENEW_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_CONNECTOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_NOTICE_TIMEOUT: Duration = Duration::from_secs(3);
pub const DEFAULT_SLEEP_GRANULARITY: Duration = Duration::from_millis(50);
/// Upper bound on parsed numeric `Retry-After` values so sleeps can never overflow `Instant`.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// Default one-shot CLI retry timings (production values).
pub const DEFAULT_ONE_SHOT_BUDGET: Duration = Duration::from_secs(95);
pub const DEFAULT_ONE_SHOT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
pub const DEFAULT_ONE_SHOT_MAX_BACKOFF: Duration = Duration::from_secs(3);
pub const DEFAULT_ONE_SHOT_JSON_TIMEOUT: Duration = Duration::from_secs(40);
pub const DEFAULT_ONE_SHOT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_ONE_SHOT_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// Strip query/fragment from a relative `/v1/...` path and escape control characters
/// so error diagnostics never leak query parameters (such as `request=`, `cursor=`)
/// or inject terminal control sequences.
pub fn safe_route(path: &str) -> String {
    let raw = path.split(['?', '#']).next().unwrap_or("");
    let trimmed = raw.trim_start_matches('/');
    let route = if trimmed.is_empty() {
        "/v1".to_owned()
    } else if trimmed.starts_with("v1/") || trimmed == "v1" {
        format!("/{trimmed}")
    } else {
        format!("/v1/{trimmed}")
    };
    ting_skills::escape(&route)
}

/// Parse a numeric `Retry-After` header (non-negative integer seconds).
/// Invalid values, negative numbers, and HTTP-dates are ignored.
pub fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
    let raw = header?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>()
        .ok()
        .map(|s| Duration::from_secs(s).min(MAX_RETRY_AFTER))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Proven pre-request DNS lookup failure (transient, no bytes sent).
    Dns,
    /// Proven pre-request connection failure (transient, no bytes sent).
    ConnectTransient,
    /// Permanent pre-request transport, TLS/certificate, proxy-auth, permission, or config error.
    PermanentPreSend,
    /// Permanent mid-flight I/O or TLS record error (potentially post-send).
    PermanentIo,
    /// Mid-flight or post-connect I/O error (transient, potentially post-send).
    IoTransient,
    /// Protocol-level failure such as unexpected redirect or malformed HTTP response.
    Protocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseErrorKind {
    /// I/O error or unexpected EOF while reading/parsing a 2xx response (transient, post-send).
    TruncatedOrIo,
    /// Complete but malformed JSON body (fatal, post-send).
    MalformedJson,
    /// Valid JSON whose shape violates the endpoint contract (fatal, post-send).
    InvalidShape,
    /// Non-2xx status returned as an Ok response (e.g. 3xx redirect with redirects=0).
    UnexpectedStatus(u16),
}

#[derive(Debug, Clone)]
pub enum ExchangeError {
    /// Definite local failure before any network send (preflight, signing, serialization).
    Local {
        method: String,
        route: String,
        message: String,
    },
    /// HTTP status error (4xx/5xx).
    Http(Box<HttpError>),
    /// Transport-level failure from ureq.
    Transport {
        kind: TransportKind,
        method: String,
        route: String,
        base: String,
        hint: String,
    },
    /// Response status or body parsing failure.
    Response {
        kind: ResponseErrorKind,
        method: String,
        route: String,
        message: String,
    },
}

impl ExchangeError {
    /// True only for a recognized `409 stale_lease` response (connector-only reacquisition).
    pub fn is_stale_lease(&self) -> bool {
        matches!(
            self,
            Self::Http(h) if h.code == 409 && h.recognized && h.kind == "stale_lease"
        )
    }

    /// True for an HTTP 404 that lacks a recognized JSON error envelope.
    pub fn is_bare_404(&self) -> bool {
        matches!(self, Self::Http(h) if h.code == 404 && !h.recognized)
    }

    /// True when this failure is a transient outage or interruption eligible for retry.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Local { .. } => false,
            Self::Http(h) => {
                matches!(h.code, 408 | 429 | 500..=599) || (h.code == 404 && !h.recognized)
            }
            Self::Transport { kind, .. } => matches!(
                kind,
                TransportKind::Dns | TransportKind::ConnectTransient | TransportKind::IoTransient
            ),
            Self::Response { kind, .. } => matches!(kind, ResponseErrorKind::TruncatedOrIo),
        }
    }

    /// True only when we have proof no HTTP request bytes reached the server
    /// AND the failure is transient.
    pub fn is_proven_pre_send_transient(&self) -> bool {
        matches!(
            self,
            Self::Transport {
                kind: TransportKind::Dns | TransportKind::ConnectTransient,
                ..
            }
        )
    }

    /// Construct a fatal response-shape error naming the failing method and route.
    pub fn invalid_shape(method: &str, path: &str, message: impl Into<String>) -> Self {
        Self::Response {
            kind: ResponseErrorKind::InvalidShape,
            method: method.to_owned(),
            route: safe_route(path),
            message: message.into(),
        }
    }

    /// True when the server returned a recognized client-error envelope (or 413
    /// payload-too-large). Note: multi-phase endpoints that commit before a
    /// secondary read (such as `POST /v1/connect?view=orientation`) must handle
    /// post-commit auth refusals explicitly at the call site.
    pub fn is_recognized_refusal(&self) -> bool {
        matches!(
            self,
            Self::Http(h)
                if (h.recognized && (400..500).contains(&h.code) && !matches!(h.code, 408 | 429))
                    || h.code == 413
        )
    }

    /// True when the server may already have received and processed this request.
    pub fn may_have_acted(&self) -> bool {
        match self {
            Self::Local { .. } => false,
            Self::Transport { kind, .. } => !matches!(
                kind,
                TransportKind::Dns
                    | TransportKind::ConnectTransient
                    | TransportKind::PermanentPreSend
            ),
            Self::Http(_) => !self.is_recognized_refusal(),
            Self::Response { .. } => true,
        }
    }

    /// True for terminal authentication or closed-identity failures that must
    /// never be swallowed (e.g., by `--bodies` per-row error handling).
    pub fn is_fatal_auth(&self) -> bool {
        matches!(
            self,
            Self::Http(h)
                if h.code == 401
                    || h.code == 410
                    || (h.recognized
                        && matches!(
                            h.kind.as_str(),
                            "unauthorized" | "identity_closed" | "identity_proof" | "no_identity"
                        ))
        )
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http(h) => h.retry_after,
            _ => None,
        }
    }

    pub fn warnings(&self) -> &[String] {
        match self {
            Self::Http(h) => &h.warnings,
            _ => &[],
        }
    }

    /// Convert into an `anyhow::Error` while preserving direct `HttpError` downcasts.
    pub fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Http(h) => (*h).into(),
            other => other.into(),
        }
    }
}

impl fmt::Display for ExchangeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local {
                method,
                route,
                message,
            } => {
                let m = ting_skills::escape(method);
                let r = ting_skills::escape(route);
                let msg = ting_skills::escape(message);
                if m.is_empty() || r.is_empty() {
                    write!(f, "{msg}")
                } else {
                    write!(f, "{m} {r}: {msg}")
                }
            }
            Self::Http(h) => write!(f, "{h}"),
            Self::Transport {
                method,
                route,
                base,
                hint,
                ..
            } => {
                let b = ting_skills::escape(base);
                let m = ting_skills::escape(method);
                let r = ting_skills::escape(route);
                let h = ting_skills::escape(hint);
                if m.is_empty() || r.is_empty() {
                    write!(f, "Cannot reach Ting at {b}. {h}")
                } else {
                    write!(f, "Cannot reach Ting at {b}. {m} {r}: {h}")
                }
            }
            Self::Response {
                kind,
                method,
                route,
                message,
            } => {
                let m = ting_skills::escape(method);
                let r = ting_skills::escape(route);
                let msg = ting_skills::escape(message);
                match kind {
                    ResponseErrorKind::UnexpectedStatus(code) => {
                        if m.is_empty() || r.is_empty() {
                            write!(f, "Unexpected response (HTTP {code})")
                        } else {
                            write!(f, "Unexpected response (HTTP {code}) on {m} {r}")
                        }
                    }
                    ResponseErrorKind::TruncatedOrIo
                    | ResponseErrorKind::MalformedJson
                    | ResponseErrorKind::InvalidShape => {
                        if m.is_empty() || r.is_empty() {
                            write!(f, "{msg}")
                        } else {
                            write!(f, "Invalid response on {m} {r}: {msg}")
                        }
                    }
                }
            }
        }
    }
}

impl std::error::Error for ExchangeError {}

/// Classify a `std::io::Error` into transient network/socket failure vs permanent error.
pub fn is_transient_io_error(err: &io::Error) -> bool {
    match err.kind() {
        io::ErrorKind::PermissionDenied
        | io::ErrorKind::InvalidData
        | io::ErrorKind::InvalidInput
        | io::ErrorKind::Unsupported
        | io::ErrorKind::AddrInUse => false,
        io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::TimedOut
        | io::ErrorKind::WouldBlock
        | io::ErrorKind::Interrupted
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::NotConnected
        | io::ErrorKind::AddrNotAvailable => true,
        // OS-level network errors that Rust maps to Other (e.g. ENETUNREACH/EHOSTUNREACH/ENETDOWN)
        // carry a raw_os_error; non-OS custom errors (e.g. wrapped TLS/config errors) do not.
        _ => err.raw_os_error().is_some(),
    }
}

/// Classify a `ureq::Transport` error into typed `TransportKind` and a safe user-facing hint.
pub fn classify_transport(error: &ureq::Transport) -> (TransportKind, &'static str) {
    use std::error::Error as StdError;
    let io_err = error.source().and_then(|e| e.downcast_ref::<io::Error>());
    let kind = error.kind();

    match kind {
        ureq::ErrorKind::InvalidUrl
        | ureq::ErrorKind::UnknownScheme
        | ureq::ErrorKind::InsecureRequestHttpsOnly => (
            TransportKind::PermanentPreSend,
            "Invalid TING_URL or unsupported scheme.",
        ),
        ureq::ErrorKind::InvalidProxyUrl => (
            TransportKind::PermanentPreSend,
            "Invalid proxy URL configuration.",
        ),
        ureq::ErrorKind::ProxyUnauthorized => (
            TransportKind::PermanentPreSend,
            "Proxy authentication failed. Check proxy credentials.",
        ),
        ureq::ErrorKind::TooManyRedirects => (
            TransportKind::Protocol,
            "Unexpected HTTP redirect. Check TING_URL.",
        ),
        ureq::ErrorKind::BadStatus | ureq::ErrorKind::BadHeader => (
            TransportKind::Protocol,
            "Malformed HTTP response from server or proxy. Check TING_URL.",
        ),
        ureq::ErrorKind::Dns => {
            // ureq wraps invalid TLS SNI hostname syntax in ErrorKind::Dns with
            // message "parsing '<host>'" and a non-io::Error source.
            let invalid_sni = error.message().is_some_and(|m| m.starts_with("parsing '"))
                || (error.source().is_some() && io_err.is_none());
            if invalid_sni {
                (
                    TransportKind::PermanentPreSend,
                    "Invalid hostname in TING_URL.",
                )
            } else {
                (
                    TransportKind::Dns,
                    "Host lookup failed. Check the hostname in TING_URL.",
                )
            }
        }
        ureq::ErrorKind::ProxyConnect => {
            if let Some(ioe) = io_err {
                if ioe.kind() == io::ErrorKind::PermissionDenied {
                    return (
                        TransportKind::PermanentPreSend,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    );
                }
                if !is_transient_io_error(ioe) {
                    return (
                        TransportKind::PermanentPreSend,
                        "Proxy connection failed permanently. Check proxy configuration.",
                    );
                }
            }
            (
                TransportKind::ConnectTransient,
                "Could not connect to proxy. Check network and proxy availability.",
            )
        }
        ureq::ErrorKind::ConnectionFailed => {
            if let Some(ioe) = io_err {
                return match ioe.kind() {
                    io::ErrorKind::PermissionDenied => (
                        TransportKind::PermanentPreSend,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    ),
                    io::ErrorKind::InvalidData => (
                        TransportKind::PermanentPreSend,
                        "TLS handshake or certificate verification failed. Check TING_URL and certificates.",
                    ),
                    io::ErrorKind::TimedOut => (
                        TransportKind::ConnectTransient,
                        "Connection timed out. Check TING_URL and network access.",
                    ),
                    _ if is_transient_io_error(ioe) => (
                        TransportKind::ConnectTransient,
                        "Check TING_URL and make sure tingd is running.",
                    ),
                    _ => (
                        TransportKind::PermanentPreSend,
                        "Connection failed due to TLS or transport configuration error.",
                    ),
                };
            }
            if error.source().is_some() {
                return (
                    TransportKind::PermanentPreSend,
                    "Connection failed due to TLS or transport configuration error.",
                );
            }
            (
                TransportKind::ConnectTransient,
                "Check TING_URL and make sure tingd is running.",
            )
        }
        ureq::ErrorKind::Io => {
            if let Some(ioe) = io_err {
                return match ioe.kind() {
                    io::ErrorKind::PermissionDenied => (
                        TransportKind::PermanentIo,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    ),
                    io::ErrorKind::InvalidData => (
                        TransportKind::PermanentIo,
                        "TLS protocol or certificate error. Check TING_URL and certificates.",
                    ),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => (
                        TransportKind::IoTransient,
                        "Request timed out. Check TING_URL and network access.",
                    ),
                    _ if is_transient_io_error(ioe) => (
                        TransportKind::IoTransient,
                        "Connection interrupted. Check TING_URL and make sure tingd is running.",
                    ),
                    _ => (
                        TransportKind::PermanentIo,
                        "Transport error. Check TING_URL and TLS configuration.",
                    ),
                };
            }
            (
                TransportKind::PermanentIo,
                "Transport error. Check TING_URL and TLS configuration.",
            )
        }
        ureq::ErrorKind::HTTP => (TransportKind::Protocol, "Unexpected HTTP transport error."),
    }
}

/// Classify a `serde_json::Error` from reading a 2xx JSON response body.
pub fn classify_json_error(err: &serde_json::Error) -> (ResponseErrorKind, String) {
    if err.is_io() || err.is_eof() {
        (
            ResponseErrorKind::TruncatedOrIo,
            "Response interrupted or truncated while reading JSON".to_owned(),
        )
    } else {
        (
            ResponseErrorKind::MalformedJson,
            "Response body was not valid JSON".to_owned(),
        )
    }
}

/// Format an `HttpError` cleanly with request method/route and no empty punctuation.
pub fn format_http_error(h: &HttpError) -> String {
    let method = ting_skills::escape(&h.method);
    let route = ting_skills::escape(&h.route);
    let ctx = if !method.is_empty() && !route.is_empty() {
        format!(" on {method} {route}")
    } else {
        String::new()
    };
    let kind = ting_skills::escape(h.kind.trim());
    let msg = ting_skills::escape(h.msg.trim());
    if h.recognized && !kind.is_empty() {
        if msg.is_empty() {
            format!("HTTP {} {kind}{ctx}", h.code)
        } else {
            format!("HTTP {} {kind}{ctx}: {msg}", h.code)
        }
    } else if h.code == 413 && !msg.is_empty() {
        format!("HTTP 413{ctx}: {msg}")
    } else if h.code == 404 {
        format!("HTTP 404{ctx} (unrecognized response); check TING_URL or server availability")
    } else {
        format!("HTTP {}{ctx} (unrecognized response)", h.code)
    }
}

/// Timing configuration for the long-lived connector retry and outage policy.
#[derive(Debug, Clone, Copy)]
pub struct RetryConfig {
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub notice_after: Duration,
    pub recovery_probation: Duration,
    pub renew_interval: Duration,
    pub request_timeout: Duration,
    pub cleanup_timeout: Duration,
    pub notice_timeout: Duration,
    pub sleep_granularity: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
            notice_after: DEFAULT_NOTICE_AFTER,
            recovery_probation: DEFAULT_RECOVERY_PROBATION,
            renew_interval: DEFAULT_RENEW_INTERVAL,
            request_timeout: DEFAULT_CONNECTOR_REQUEST_TIMEOUT,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            notice_timeout: DEFAULT_NOTICE_TIMEOUT,
            sleep_granularity: DEFAULT_SLEEP_GRANULARITY,
        }
    }
}

impl RetryConfig {
    /// Load connector timings. In debug/test builds, honors internal test-only
    /// millisecond overrides (bounded to prevent timer overflow); release builds
    /// always use production defaults.
    pub fn for_connector() -> Self {
        #[allow(unused_mut)]
        let mut cfg = Self::default();
        #[cfg(any(test, debug_assertions))]
        {
            const MAX_TEST_MS: u64 = 86_400_000;
            let ms = |name: &str| {
                env::var(name)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|&v| v > 0)
                    .map(|v| Duration::from_millis(v.min(MAX_TEST_MS)))
            };
            if let Some(d) = ms("TING_TEST_BACKOFF_MS") {
                cfg.initial_backoff = d;
                cfg.max_backoff = d.saturating_mul(4).max(d);
            }
            if let Some(d) = ms("TING_TEST_OUTAGE_MS") {
                cfg.notice_after = d;
            }
            if let Some(d) = ms("TING_TEST_PROBATION_MS") {
                cfg.recovery_probation = d;
            }
            if let Some(d) = ms("TING_TEST_RENEW_MS") {
                cfg.renew_interval = d;
            }
            if let Some(d) = ms("TING_TEST_REQUEST_TIMEOUT_MS") {
                cfg.request_timeout = d;
            }
            if let Some(d) = ms("TING_TEST_CLEANUP_TIMEOUT_MS") {
                cfg.cleanup_timeout = d;
            }
            if let Some(d) = ms("TING_TEST_NOTICE_TIMEOUT_MS") {
                cfg.notice_timeout = d;
            }
        }
        cfg
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutageAction {
    None,
    AnnounceUnreachable { bare_404_hint: bool },
    AnnounceRecovered,
}

impl OutageAction {
    pub fn notice_text(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::AnnounceUnreachable {
                bare_404_hint: true,
            } => Some(
                "Ting unreachable for 2 minutes (HTTP 404 from endpoint); still retrying. Check TING_URL / endpoint and server availability.",
            ),
            Self::AnnounceUnreachable {
                bare_404_hint: false,
            } => Some(
                "Ting unreachable for 2 minutes; still retrying. Check TING_URL and server availability.",
            ),
            Self::AnnounceRecovered => Some("Ting reconnected."),
        }
    }
}

/// Process-wide outage clock, backoff, and notice state machine for `ting connect`.
///
/// Uses caller-supplied monotonic timestamps (`Duration` since process start) so
/// production uses `Instant::now()` and unit tests can drive exact edge times.
#[derive(Debug, Clone)]
pub struct OutageState {
    config: RetryConfig,
    started_at: Option<Duration>,
    backoff_step: u32,
    announced: bool,
    all_bare_404: bool,
    last_bare_404: bool,
    failed_at_or_after_boundary: bool,
    healthy_since: Option<Duration>,
    saw_events: bool,
    saw_renew: bool,
}

impl OutageState {
    pub fn new(config: RetryConfig) -> Self {
        Self {
            config,
            started_at: None,
            backoff_step: 0,
            announced: false,
            all_bare_404: false,
            last_bare_404: false,
            failed_at_or_after_boundary: false,
            healthy_since: None,
            saw_events: false,
            saw_renew: false,
        }
    }

    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        self.started_at.is_some()
    }

    #[cfg(test)]
    pub fn is_announced(&self) -> bool {
        self.announced
    }

    /// Cancel any in-progress recovery probation when a lease is invalidated,
    /// while preserving the active outage episode's start and announcement state.
    pub fn on_lease_invalidated(&mut self) {
        self.healthy_since = None;
        self.saw_events = false;
        self.saw_renew = false;
    }

    /// Record a transient failure whose attempt started at `attempt_started`
    /// and completed at `now`. Returns whether an outage notice should be emitted.
    ///
    /// Never emits merely because a sleep finished or a stale pre-boundary request
    /// returned late; requires a fresh failed probe begun at or after
    /// `started_at + notice_after`.
    pub fn on_failure(
        &mut self,
        attempt_started: Duration,
        now: Duration,
        bare_404: bool,
    ) -> OutageAction {
        let start = if let Some(existing) = self.started_at {
            self.all_bare_404 = self.all_bare_404 && bare_404;
            existing
        } else {
            let s = attempt_started.min(now);
            self.started_at = Some(s);
            self.all_bare_404 = bare_404;
            self.backoff_step = 0;
            self.failed_at_or_after_boundary = false;
            s
        };
        self.last_bare_404 = bare_404;
        // Any failure during probation cancels probation while preserving
        // the episode's `started_at` and `announced` state.
        self.on_lease_invalidated();

        let boundary = start.saturating_add(self.config.notice_after);
        let post_boundary = attempt_started >= boundary;
        if post_boundary {
            self.failed_at_or_after_boundary = true;
        }
        if !self.announced && post_boundary {
            self.announced = true;
            OutageAction::AnnounceUnreachable {
                bare_404_hint: self.last_bare_404,
            }
        } else {
            OutageAction::None
        }
    }

    /// True if startup has never obtained a lease, every failure has been a bare
    /// 404, and a fresh attempt begun at or after the notice threshold also failed.
    pub fn should_abort_startup_bare_404(&self) -> bool {
        self.all_bare_404 && self.failed_at_or_after_boundary
    }

    /// Compute the next retry delay (50–100% jitter on exponential backoff,
    /// honoring numeric Retry-After without busy-looping, capped at the notice
    /// boundary when unannounced and at renewal time when holding an active lease).
    ///
    /// When a pre-boundary attempt straddled the notice threshold (`now >= boundary`
    /// while still unannounced), returns `Duration::ZERO` so a fresh post-boundary
    /// verification probe runs promptly without waiting for a long `Retry-After`.
    pub fn next_delay(
        &mut self,
        now: Duration,
        retry_after: Option<Duration>,
        lease_renew_due_in: Option<Duration>,
        jitter_unit: f64,
    ) -> Duration {
        let shift = self.backoff_step.min(16);
        let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let base = self
            .config
            .initial_backoff
            .saturating_mul(mult)
            .min(self.config.max_backoff);
        self.backoff_step = self.backoff_step.saturating_add(1);

        let factor = 0.5 + 0.5 * jitter_unit.clamp(0.0, 1.0);
        let jittered_ms = ((base.as_millis() as f64) * factor).round().max(1.0) as u64;
        let base_delay = Duration::from_millis(jittered_ms);
        let mut delay = base_delay;

        // Honor valid numeric Retry-After (clamped to MAX_RETRY_AFTER), never spinning
        // below our jittered floor and never keeping an active lease idle beyond renewal
        // simply to follow a long hint.
        if let Some(hint) = retry_after {
            delay = delay.max(hint.min(MAX_RETRY_AFTER));
            if let Some(renew_in) = lease_renew_due_in
                && delay > renew_in
            {
                delay = renew_in.max(base_delay);
            }
        }

        // Cap sleep to permit a fresh probe right at the notice boundary; if a
        // pre-boundary attempt already straddled the boundary, probe promptly.
        if !self.announced
            && let Some(start) = self.started_at
        {
            let boundary = start.saturating_add(self.config.notice_after);
            let until_boundary = boundary.saturating_sub(now);
            if until_boundary == Duration::ZERO {
                return Duration::ZERO;
            }
            if delay > until_boundary {
                delay = until_boundary;
            }
        }

        delay
    }

    pub fn next_delay_random(
        &mut self,
        now: Duration,
        retry_after: Option<Duration>,
        lease_renew_due_in: Option<Duration>,
    ) -> Duration {
        let unit: f64 = OsRng.r#gen();
        self.next_delay(now, retry_after, lease_renew_due_in, unit)
    }

    /// Record a valid events response (page or null) under a usable lease
    /// when no prior operation (such as ack confirmation) remains blocked.
    pub fn on_events_success(&mut self, now: Duration) -> OutageAction {
        if self.started_at.is_none() {
            return OutageAction::None;
        }
        if self.healthy_since.is_none() {
            self.healthy_since = Some(now);
            self.saw_renew = false;
        }
        self.saw_events = true;
        self.maybe_recover(now)
    }

    /// Record a successful lease renewal. An isolated renewal never starts
    /// recovery probation on its own; it only completes probation once events
    /// are also working and the probation window has elapsed.
    pub fn on_renew_success(&mut self, now: Duration) -> OutageAction {
        if self.started_at.is_none() || self.healthy_since.is_none() {
            return OutageAction::None;
        }
        self.saw_renew = true;
        self.maybe_recover(now)
    }

    fn maybe_recover(&mut self, now: Duration) -> OutageAction {
        let Some(since) = self.healthy_since else {
            return OutageAction::None;
        };
        if self.saw_events
            && self.saw_renew
            && now.saturating_sub(since) >= self.config.recovery_probation
        {
            let was_announced = self.announced;
            self.started_at = None;
            self.backoff_step = 0;
            self.announced = false;
            self.all_bare_404 = false;
            self.last_bare_404 = false;
            self.failed_at_or_after_boundary = false;
            self.healthy_since = None;
            self.saw_events = false;
            self.saw_renew = false;
            if was_announced {
                return OutageAction::AnnounceRecovered;
            }
        }
        OutageAction::None
    }
}

/// Timing configuration for bounded one-shot CLI command retries.
#[derive(Debug, Clone, Copy)]
pub struct OneShotConfig {
    pub total_budget: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    pub json_timeout: Duration,
    pub probe_timeout: Duration,
    pub dial_timeout: Duration,
    pub sleep_granularity: Duration,
}

impl Default for OneShotConfig {
    fn default() -> Self {
        Self {
            total_budget: DEFAULT_ONE_SHOT_BUDGET,
            initial_backoff: DEFAULT_ONE_SHOT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_ONE_SHOT_MAX_BACKOFF,
            json_timeout: DEFAULT_ONE_SHOT_JSON_TIMEOUT,
            probe_timeout: DEFAULT_ONE_SHOT_PROBE_TIMEOUT,
            dial_timeout: DEFAULT_ONE_SHOT_DIAL_TIMEOUT,
            sleep_granularity: DEFAULT_SLEEP_GRANULARITY,
        }
    }
}

impl OneShotConfig {
    /// Load one-shot retry timings. In debug/test builds, honors internal test-only
    /// millisecond overrides (bounded to prevent timer overflow); release builds
    /// always use production defaults.
    pub fn for_cli() -> Self {
        #[allow(unused_mut)]
        let mut cfg = Self::default();
        #[cfg(any(test, debug_assertions))]
        {
            const MAX_TEST_MS: u64 = 86_400_000;
            let ms = |name: &str| {
                env::var(name)
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .filter(|&v| v > 0)
                    .map(|v| Duration::from_millis(v.min(MAX_TEST_MS)))
            };
            if let Some(d) = ms("TING_TEST_ONE_SHOT_BUDGET_MS") {
                cfg.total_budget = d;
            }
            if let Some(d) = ms("TING_TEST_ONE_SHOT_BACKOFF_MS") {
                cfg.initial_backoff = d;
                cfg.max_backoff = d
                    .saturating_mul(12)
                    .min(DEFAULT_ONE_SHOT_MAX_BACKOFF)
                    .max(d);
            }
            if let Some(d) = ms("TING_TEST_ONE_SHOT_MAX_BACKOFF_MS") {
                cfg.max_backoff = d.max(cfg.initial_backoff);
            }
            if let Some(d) = ms("TING_TEST_ONE_SHOT_TIMEOUT_MS") {
                cfg.json_timeout = d;
            }
            if let Some(d) = ms("TING_TEST_ONE_SHOT_PROBE_TIMEOUT_MS") {
                cfg.probe_timeout = d;
            }
            if let Some(d) = ms("TING_TEST_ONE_SHOT_DIAL_TIMEOUT_MS") {
                cfg.dial_timeout = d;
            }
        }
        cfg
    }
}

/// Explicit replay safety class for a buffered HTTP operation.
/// Deny by default (`Default` is `None`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayClass {
    /// Never automatically retry (default for unclassified or non-one-shot calls).
    #[default]
    None,
    /// Pure read or dry-run: retry any transient failure, including ambiguous post-send failures.
    SafeRead,
    /// Keyed mutation backed by a durable server receipt (`(actor, request)` + digest check).
    /// Safe to retry any transient failure ONLY when a nonempty `Idempotency-Key` is supplied
    /// with unchanged body, credentials, and resolved target. Without a key, degrades to
    /// `ProvenPreSendOnly`.
    KeyedWrite,
    /// Narrow inherently repeatable mutation without an idempotency key:
    /// `POST iam/close` (same original signing identity), `DELETE admin/tokens/{id}`,
    /// and `POST tings/{ting}/archive`.
    RepeatableWrite,
    /// Unproven buffered write: retry ONLY proven pre-send transient failures (`Dns`,
    /// `ConnectTransient`) on an unpooled connection with redirects disabled.
    ProvenPreSendOnly,
}

impl ReplayClass {
    /// True for any mutating replay class that must track sticky `may_have_committed`.
    pub fn is_write(self) -> bool {
        matches!(
            self,
            Self::KeyedWrite | Self::RepeatableWrite | Self::ProvenPreSendOnly
        )
    }

    /// Resolve the effective replay class given whether a nonempty `Idempotency-Key` is present.
    /// `KeyedWrite` without a key safely degrades to `ProvenPreSendOnly`.
    pub fn effective(self, has_nonempty_key: bool) -> Self {
        if self == Self::KeyedWrite && !has_nonempty_key {
            Self::ProvenPreSendOnly
        } else {
            self
        }
    }

    /// Whether `err` may be retried automatically under this replay class.
    pub fn can_retry(self, err: &ExchangeError, has_nonempty_key: bool) -> bool {
        if !err.is_transient() {
            return false;
        }
        match self.effective(has_nonempty_key) {
            Self::None => false,
            Self::SafeRead | Self::KeyedWrite | Self::RepeatableWrite => true,
            Self::ProvenPreSendOnly => err.is_proven_pre_send_transient(),
        }
    }
}

/// Exhaustive replay classification for `POST tings/{ting}/resources`.
pub fn resource_action_replay(op: &ting_skills::resources::Action) -> ReplayClass {
    use ting_skills::{resources::Action, structure::Query as StructureQuery, workflow::Workflow};
    match op {
        Action::Overview {}
        | Action::Scripts { .. }
        | Action::Search(_)
        | Action::History { .. } => ReplayClass::SafeRead,
        Action::Meta { set, owner, .. } => {
            if set.is_empty() && owner.is_none() {
                ReplayClass::SafeRead
            } else {
                ReplayClass::KeyedWrite
            }
        }
        Action::Structure { query, .. } => match query {
            None
            | Some(
                StructureQuery::Type { .. }
                | StructureQuery::Templates { .. }
                | StructureQuery::Template { .. }
                | StructureQuery::Validate {},
            )
            | Some(StructureQuery::Create { dry_run: true, .. }) => ReplayClass::SafeRead,
            Some(StructureQuery::Create { dry_run: false, .. }) => ReplayClass::KeyedWrite,
        },
        Action::Workflow { query } => match query {
            Workflow::Show { .. } | Workflow::List { .. } => ReplayClass::SafeRead,
            Workflow::Create { .. }
            | Workflow::Start { .. }
            | Workflow::Update { .. }
            | Workflow::Claim { .. } => ReplayClass::KeyedWrite,
        },
        Action::Flag { .. } | Action::Archive { .. } | Action::Restore { .. } => {
            ReplayClass::KeyedWrite
        }
    }
}

/// Exhaustive replay classification for `POST tings/{ting}/automation`.
pub fn automation_replay(action: &ting_skills::automation::Automation) -> ReplayClass {
    use ting_skills::automation::Automation;
    match action {
        Automation::Status
        | Automation::List
        | Automation::Show { .. }
        | Automation::Subscriptions { .. }
        | Automation::Explain { .. }
        | Automation::Runs { .. }
        | Automation::Trace { .. }
        | Automation::Logs { follow: false, .. }
        | Automation::Test { apply: false, .. }
        | Automation::Replay { apply: false, .. }
        | Automation::Reconcile { apply: false, .. } => ReplayClass::SafeRead,
        Automation::Logs { follow: true, .. } => ReplayClass::None,
        Automation::Flush { .. }
        | Automation::Stop { .. }
        | Automation::Start { .. }
        | Automation::Enable { .. }
        | Automation::Disable { .. }
        | Automation::Test { apply: true, .. }
        | Automation::Replay { apply: true, .. }
        | Automation::Reconcile { apply: true, .. } => ReplayClass::ProvenPreSendOnly,
    }
}

fn has_error_envelope(v: &serde_json::Value) -> bool {
    v.as_object().is_some_and(|o| {
        o.get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|s| !s.trim().is_empty())
    })
}

fn nonempty_str(v: &serde_json::Value, field: &str) -> bool {
    v.get(field)
        .and_then(|f| f.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// Validator for a parsed 2xx JSON response.
pub type ResponseValidator<'a> = &'a dyn Fn(&serde_json::Value) -> std::result::Result<(), String>;

/// Separate always-on shape validation and post-ambiguity receipt validation.
#[derive(Clone, Copy, Default)]
pub struct ResponseValidation<'a> {
    /// Runs on every 2xx JSON response before reporting success, mutating local
    /// state, or printing output. On writes, failure is terminal and treated as
    /// potentially post-send (`may_have_committed = true`).
    pub always: Option<ResponseValidator<'a>>,
    /// Runs only when an earlier attempt was already ambiguous (`may_have_committed`),
    /// so valid receiptless first responses (e.g. no-ops or definitive shell exit)
    /// are preserved while replays after ambiguity require a durable receipt.
    pub after_ambiguity: Option<ResponseValidator<'a>>,
}

impl<'a> ResponseValidation<'a> {
    pub const fn always(validator: ResponseValidator<'a>) -> Self {
        Self {
            always: Some(validator),
            after_ambiguity: None,
        }
    }

    pub const fn both(
        always: ResponseValidator<'a>,
        after_ambiguity: ResponseValidator<'a>,
    ) -> Self {
        Self {
            always: Some(always),
            after_ambiguity: Some(after_ambiguity),
        }
    }
}

/// Validator for keyed writes replayed after an earlier ambiguous attempt (and
/// always-on for upload commit): requires a nonempty `commit` receipt and no error envelope.
pub fn require_commit_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx response".to_owned());
    }
    if nonempty_str(v, "commit") {
        Ok(())
    } else {
        Err("No commit receipt returned".to_owned())
    }
}

/// Always-on validator for `POST tings/{ting}/messages` (`ting send`).
pub fn require_send_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx send response".to_owned());
    }
    if nonempty_str(v, "commit") && nonempty_str(v, "id") && nonempty_str(v, "reference") {
        Ok(())
    } else {
        Err("Invalid send receipt".to_owned())
    }
}

/// Always-on validator for `POST tings/{ting}/exec`. Preserves valid receiptless
/// no-ops and definitive nonzero shell exits on a clean first attempt.
pub fn require_exec_result(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx exec response".to_owned());
    }
    if v.is_object()
        && v["exit_code"].is_i64()
        && v["stdout"].is_string()
        && v["stderr"].is_string()
    {
        Ok(())
    } else {
        Err("Invalid exec response".to_owned())
    }
}

/// Always-on validator for `POST tings/{ting}/copy`.
pub fn require_copy_result(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx copy response".to_owned());
    }
    if nonempty_str(v, "reference") {
        Ok(())
    } else {
        Err("Invalid copy response".to_owned())
    }
}

/// Always-on validator for `POST tings/{ting}/subscriptions`.
pub fn require_subscription_result(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx subscription response".to_owned());
    }
    if nonempty_str(v, "id") && nonempty_str(v, "reference") && nonempty_str(v, "target") {
        Ok(())
    } else {
        Err("Invalid subscription response".to_owned())
    }
}

/// Always-on validator for mutating `POST tings/{ting}/resources` actions.
pub fn require_resource_write_result(
    op: &ting_skills::resources::Action,
    v: &serde_json::Value,
) -> std::result::Result<(), String> {
    use ting_skills::resources::Action;
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx resource response".to_owned());
    }
    let ok = match op {
        Action::Meta { .. }
        | Action::Flag { .. }
        | Action::Archive { .. }
        | Action::Restore { .. } => {
            nonempty_str(v, "id") && nonempty_str(v, "path") && nonempty_str(v, "reference")
        }
        Action::Structure { .. } => v["structure"] == "create" && nonempty_str(v, "path"),
        Action::Workflow { .. } => {
            nonempty_str(v, "id") && nonempty_str(v, "state") && nonempty_str(v, "reference")
        }
        _ => v.is_object() && !v.as_object().is_some_and(|o| o.is_empty()),
    };
    if ok {
        Ok(())
    } else {
        Err("Invalid resource response".to_owned())
    }
}

/// Always-on validator for mutating `POST tings/{ting}/automation` actions.
pub fn require_automation_write_result(
    op: &ting_skills::automation::Automation,
    v: &serde_json::Value,
) -> std::result::Result<(), String> {
    use ting_skills::automation::Automation;
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx automation response".to_owned());
    }
    let ok = match op {
        Automation::Stop { .. } | Automation::Start { .. } => {
            nonempty_str(v, "state") && v["seq"].is_i64()
        }
        Automation::Enable { .. } | Automation::Disable { .. } => {
            nonempty_str(v, "name") && v["enabled"].is_boolean()
        }
        Automation::Test { apply: true, .. } => {
            nonempty_str(v, "run") && nonempty_str(v, "status") && v["committed"].is_boolean()
        }
        Automation::Replay { apply: true, .. } | Automation::Reconcile { apply: true, .. } => {
            v["eligible"].is_i64() && v["submitted"].is_i64()
        }
        _ => v.is_object() && !v.as_object().is_some_and(|o| o.is_empty()),
    };
    if ok {
        Ok(())
    } else {
        Err("Invalid automation response".to_owned())
    }
}

/// Always-on validator for `GET /v1/status`, `PUT/DELETE tings/{id}/join`,
/// `POST /v1/iam`, and `PATCH /v1/me` actor snapshots.
pub fn require_actor_snapshot(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx status response".to_owned());
    }
    if nonempty_str(v, "actor_id") && v["joined"].is_array() {
        Ok(())
    } else {
        Err("Invalid status snapshot response".to_owned())
    }
}

/// Always-on validator for `POST /v1/tings` and `PATCH /v1/tings/{id}`.
pub fn require_ting_record(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx ting response".to_owned());
    }
    if nonempty_str(v, "id") && nonempty_str(v, "state") {
        Ok(())
    } else {
        Err("Invalid ting response".to_owned())
    }
}

/// Always-on validator for `POST /v1/tings/{ting}/archive`.
pub fn require_archive_ting_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx archive response".to_owned());
    }
    if v["state"] == "archived" && nonempty_str(v, "id") {
        Ok(())
    } else {
        Err("Invalid archive receipt".to_owned())
    }
}

/// Always-on validator for `POST /v1/iam/close`.
pub fn require_close_iam_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx close receipt".to_owned());
    }
    if v["closed_ms"].is_i64() && nonempty_str(v, "actor_id") {
        Ok(())
    } else {
        Err("Invalid closure receipt".to_owned())
    }
}

/// Always-on validator for `POST /v1/admin/tokens`.
pub fn require_mint_token_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx token mint response".to_owned());
    }
    if nonempty_str(v, "id") && nonempty_str(v, "token") {
        Ok(())
    } else {
        Err("Invalid token mint response".to_owned())
    }
}

/// Always-on validator for `DELETE /v1/admin/tokens/{id}`.
pub fn require_revoke_token_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx revoke response".to_owned());
    }
    if nonempty_str(v, "revoked") {
        Ok(())
    } else {
        Err("Invalid revoke receipt".to_owned())
    }
}

/// Always-on validator for `POST /v1/admin/tokens/revoke-all`.
pub fn require_revoke_all_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx revoke-all response".to_owned());
    }
    if v["revoked"].is_u64() {
        Ok(())
    } else {
        Err("Invalid revoke-all response".to_owned())
    }
}

/// Always-on validator for `POST /v1/tokens/restrict`.
pub fn require_restricted_token_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx restricted token response".to_owned());
    }
    if nonempty_str(v, "token") {
        Ok(())
    } else {
        Err("Invalid restricted token response".to_owned())
    }
}

/// Always-on validator for `POST /v1/tings/{ting}/transfers` (transfer start).
pub fn require_transfer_start_receipt(v: &serde_json::Value) -> std::result::Result<(), String> {
    if has_error_envelope(v) {
        return Err("Unexpected error payload in 2xx transfer start response".to_owned());
    }
    if nonempty_str(v, "id") {
        Ok(())
    } else {
        Err("Invalid transfer start response".to_owned())
    }
}

/// Narrow allowlist of genuine Ting identity-resolution/degradation errors on
/// `GET /v1/status` after `probe()` already confirmed reachability and token validity.
/// Rejects arbitrary proxy/gateway 4xx error envelopes (e.g. `404 not_found` with
/// unknown route or `403 access_denied`).
pub fn is_status_identity_error(h: &HttpError, has_legacy_session: bool) -> bool {
    if !h.recognized {
        return false;
    }
    match (h.code, h.kind.as_str()) {
        (404, "no_identity")
        | (403, "identity_proof")
        | (410, "identity_closed")
        | (403, "forbidden") => true,
        (404, "not_found") if has_legacy_session && h.msg == "Not found or inaccessible" => true,
        _ => false,
    }
}

/// Shared retry budget across all buffered HTTP calls of one CLI invocation.
/// Tracks elapsed time spent in buffered HTTP attempts, response parsing, and
/// retry sleeps while excluding user think time, stdin reads, and byte streams.
#[derive(Debug)]
pub struct OneShotBudget {
    config: OneShotConfig,
    spent: Duration,
    cancelled: Arc<AtomicBool>,
}

impl OneShotBudget {
    pub fn new(config: OneShotConfig) -> Self {
        Self::with_cancel(config, Arc::new(AtomicBool::new(false)))
    }

    pub fn with_cancel(config: OneShotConfig, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            config,
            spent: Duration::ZERO,
            cancelled,
        }
    }

    pub fn config(&self) -> OneShotConfig {
        self.config
    }

    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn remaining(&self) -> Duration {
        self.config.total_budget.saturating_sub(self.spent)
    }

    pub fn spend(&mut self, elapsed: Duration) {
        self.spent = self.spent.saturating_add(elapsed);
    }

    /// Compute `(request_timeout, dial_timeout)` clamped to remaining budget and
    /// operation caps, or `None` if cancelled or exhausted.
    pub fn attempt_timeouts(&self, op_cap: Duration) -> Option<(Duration, Duration)> {
        if self.is_cancelled() {
            return None;
        }
        let rem = self.remaining();
        if rem.is_zero() {
            return None;
        }
        let req_timeout = rem.min(op_cap);
        let dial_timeout = rem.min(self.config.dial_timeout).min(req_timeout);
        Some((req_timeout, dial_timeout))
    }

    /// Compute the next backoff delay (50–100% jitter on 250ms..3s exponential
    /// backoff, honoring numeric `Retry-After` up to remaining budget).
    /// Returns `None` if cancelled or if waiting `delay` would leave no budget
    /// for another attempt.
    pub fn compute_delay(
        &self,
        step: u32,
        retry_after: Option<Duration>,
        jitter_unit: f64,
    ) -> Option<Duration> {
        if self.is_cancelled() {
            return None;
        }
        let shift = step.min(16);
        let mult = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        let base = self
            .config
            .initial_backoff
            .saturating_mul(mult)
            .min(self.config.max_backoff);
        let factor = 0.5 + 0.5 * jitter_unit.clamp(0.0, 1.0);
        let jittered_ms = ((base.as_millis() as f64) * factor).round().max(1.0) as u64;
        let base_delay = Duration::from_millis(jittered_ms);
        let delay = match retry_after {
            Some(hint) => base_delay.max(hint.min(MAX_RETRY_AFTER)),
            None => base_delay,
        };
        let rem = self.remaining();
        if delay >= rem {
            return None;
        }
        Some(delay)
    }

    pub fn next_delay_random(&self, step: u32, retry_after: Option<Duration>) -> Option<Duration> {
        let unit: f64 = OsRng.r#gen();
        self.compute_delay(step, retry_after, unit)
    }

    /// Sleep up to `delay`, checking cancellation every `sleep_granularity` and
    /// accounting actual elapsed time to this budget. Returns `true` if the full
    /// sleep completed without cancellation or exhaustion.
    pub fn sleep(&mut self, delay: Duration) -> bool {
        if self.is_cancelled() || self.remaining().is_zero() {
            return false;
        }
        let start = Instant::now();
        let gran = self.config.sleep_granularity.max(Duration::from_millis(1));
        while !self.is_cancelled() {
            let elapsed = start.elapsed();
            if elapsed >= delay {
                break;
            }
            let left = delay.saturating_sub(elapsed);
            let budget_left = self.remaining().saturating_sub(elapsed);
            if budget_left.is_zero() {
                self.spend(start.elapsed());
                return false;
            }
            thread::sleep(left.min(budget_left).min(gran));
        }
        self.spend(start.elapsed());
        !self.is_cancelled() && !self.remaining().is_zero()
    }
}

/// Typed failure returned by one-shot retry orchestration, carrying sticky
/// `may_have_committed` across attempts.
#[derive(Debug)]
pub struct OneShotFailure {
    pub error: ExchangeError,
    pub may_have_committed: bool,
    #[allow(dead_code)]
    pub cancelled: bool,
}

/// User-facing diagnostic when a buffered write failed with an ambiguous outcome.
/// Deliberately does NOT expose an inner `HttpError` source so outer handlers
/// (such as `structure` rejection / "rolled back" formatting) never mask uncertainty.
#[derive(Debug, Clone)]
pub struct OutcomeUnknown {
    pub operation: String,
    pub cause: String,
    pub check: String,
}

impl OutcomeUnknown {
    pub fn new(
        operation: impl Into<String>,
        cause: impl Into<String>,
        check: impl Into<String>,
    ) -> Self {
        Self {
            operation: operation.into(),
            cause: cause.into(),
            check: check.into(),
        }
    }
}

impl fmt::Display for OutcomeUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let op = ting_skills::escape(self.operation.trim());
        let cause = ting_skills::escape(self.cause.trim());
        let check = ting_skills::escape(self.check.trim());
        let cause_clean = cause.trim_end_matches('.');
        if op.is_empty() {
            write!(f, "Outcome unknown: {cause_clean}. {check}")
        } else {
            write!(f, "Outcome unknown ({op}): {cause_clean}. {check}")
        }
    }
}

impl std::error::Error for OutcomeUnknown {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn http_err(code: u16, kind: &str, msg: &str, recognized: bool) -> ExchangeError {
        ExchangeError::Http(Box::new(HttpError {
            code,
            kind: kind.to_owned(),
            details: json!({}),
            msg: msg.to_owned(),
            method: "GET".to_owned(),
            route: "/v1/connection/events".to_owned(),
            retry_after: None,
            recognized,
            warnings: vec![],
        }))
    }

    #[test]
    fn default_timings_match_contract() {
        let cfg = RetryConfig::default();
        assert_eq!(cfg.initial_backoff, Duration::from_millis(250));
        assert_eq!(cfg.max_backoff, Duration::from_secs(5));
        assert_eq!(cfg.notice_after, Duration::from_secs(120));
        assert_eq!(cfg.recovery_probation, Duration::from_secs(10));
        assert_eq!(cfg.renew_interval, Duration::from_secs(10));
        assert!(cfg.request_timeout <= Duration::from_secs(10));
        assert!(cfg.cleanup_timeout <= Duration::from_secs(2));
        assert!(cfg.sleep_granularity <= Duration::from_millis(100));
    }

    #[test]
    fn http_status_and_transport_classification_matrix() {
        // Transient HTTP statuses
        for code in [408, 429, 500, 502, 503, 504] {
            let e = http_err(code, "", "", false);
            assert!(e.is_transient(), "code {code} should be transient");
            assert!(e.may_have_acted());
            assert!(!e.is_proven_pre_send_transient());
        }
        // Bare 404 is transient; recognized 404 is fatal
        let bare_404 = http_err(404, "", "", false);
        assert!(bare_404.is_transient());
        assert!(bare_404.is_bare_404());
        assert!(bare_404.may_have_acted());
        assert!(!bare_404.is_proven_pre_send_transient());

        for kind in ["not_found", "no_identity"] {
            let rec_404 = http_err(404, kind, "missing", true);
            assert!(!rec_404.is_transient());
            assert!(!rec_404.is_bare_404());
        }

        // 409 stale_lease is connector-only reacquisition, not generic transient
        let stale = http_err(409, "stale_lease", "expired", true);
        assert!(stale.is_stale_lease());
        assert!(!stale.is_transient());
        let conflict = http_err(409, "conflict", "Already connected", true);
        assert!(!conflict.is_stale_lease());
        assert!(!conflict.is_transient());

        // Fatal client errors
        for (code, kind) in [
            (400, "invalid_input"),
            (401, "unauthorized"),
            (403, "forbidden"),
            (410, "identity_closed"),
            (413, ""),
            (422, "structure"),
        ] {
            let e = http_err(code, kind, "nope", !kind.is_empty());
            assert!(!e.is_transient(), "code {code} {kind} must be fatal");
        }

        // Transport kinds
        let dns = ExchangeError::Transport {
            kind: TransportKind::Dns,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "dns".into(),
        };
        assert!(dns.is_transient());
        assert!(dns.is_proven_pre_send_transient());
        assert!(!dns.may_have_acted());

        let refused = ExchangeError::Transport {
            kind: TransportKind::ConnectTransient,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "refused".into(),
        };
        assert!(refused.is_transient());
        assert!(refused.is_proven_pre_send_transient());
        assert!(!refused.may_have_acted());

        let reset = ExchangeError::Transport {
            kind: TransportKind::IoTransient,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "reset".into(),
        };
        assert!(reset.is_transient());
        assert!(!reset.is_proven_pre_send_transient());
        assert!(reset.may_have_acted());

        let perm_pre = ExchangeError::Transport {
            kind: TransportKind::PermanentPreSend,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "https://example.com".into(),
            hint: "tls".into(),
        };
        assert!(!perm_pre.is_transient());
        assert!(!perm_pre.is_proven_pre_send_transient());
        assert!(!perm_pre.may_have_acted());

        let perm_io = ExchangeError::Transport {
            kind: TransportKind::PermanentIo,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "https://example.com".into(),
            hint: "tls".into(),
        };
        assert!(!perm_io.is_transient());
        assert!(!perm_io.is_proven_pre_send_transient());
        assert!(perm_io.may_have_acted());

        // Recognized 4xx refusals did not commit; unrecognized 4xx and InvalidShape may have acted.
        let rec_409 = http_err(409, "conflict", "Already connected", true);
        assert!(rec_409.is_recognized_refusal());
        assert!(!rec_409.may_have_acted());
        let unrec_400 = http_err(400, "", "", false);
        assert!(!unrec_400.is_recognized_refusal());
        assert!(unrec_400.may_have_acted());
        let bad_shape = ExchangeError::invalid_shape("POST", "connect", "Missing lease");
        assert!(!bad_shape.is_transient());
        assert!(bad_shape.may_have_acted());
        assert!(bad_shape.to_string().contains("POST /v1/connect"));

        // Parser EOF vs complete malformed JSON
        let eof_err: serde_json::Error =
            serde_json::from_str::<serde_json::Value>("{\"a\":").unwrap_err();
        assert_eq!(
            classify_json_error(&eof_err).0,
            ResponseErrorKind::TruncatedOrIo
        );
        let html_err: serde_json::Error =
            serde_json::from_str::<serde_json::Value>("<html>404</html>").unwrap_err();
        assert_eq!(
            classify_json_error(&html_err).0,
            ResponseErrorKind::MalformedJson
        );

        // Local error never acted and never retries
        let local = ExchangeError::Local {
            method: "POST".into(),
            route: "/v1/connect".into(),
            message: "bad key".into(),
        };
        assert!(!local.is_transient());
        assert!(!local.may_have_acted());
    }

    #[test]
    fn error_formatting_redacts_query_and_escapes_control_chars() {
        assert_eq!(
            safe_route("connection/events?view=brief&request=secretkey&wait=1"),
            "/v1/connection/events"
        );
        assert_eq!(safe_route("connect?view=orientation"), "/v1/connect");
        assert_eq!(
            safe_route("tings/bad\x1b[31m/messages"),
            "/v1/tings/bad\\u{1b}[31m/messages"
        );

        let bare = http_err(404, "", "", false);
        assert_eq!(
            bare.to_string(),
            "HTTP 404 on GET /v1/connection/events (unrecognized response); check TING_URL or server availability"
        );
        assert!(!bare.to_string().contains("HTTP 404  "));

        let typed = http_err(403, "forbidden", "Access denied\x1b[2J", true);
        assert_eq!(
            typed.to_string(),
            "HTTP 403 forbidden on GET /v1/connection/events: Access denied\\u{1b}[2J"
        );

        let typed_empty_msg = http_err(409, "stale_lease", "", true);
        assert_eq!(
            typed_empty_msg.to_string(),
            "HTTP 409 stale_lease on GET /v1/connection/events"
        );
    }

    #[test]
    fn retry_after_parsing() {
        assert_eq!(parse_retry_after(Some("0")), Some(Duration::from_secs(0)));
        assert_eq!(
            parse_retry_after(Some(" 42 ")),
            Some(Duration::from_secs(42))
        );
        assert_eq!(parse_retry_after(Some("-5")), None);
        assert_eq!(parse_retry_after(Some("1.5")), None);
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            None
        );
        assert_eq!(
            parse_retry_after(Some("999999999999")),
            Some(MAX_RETRY_AFTER)
        );
        assert_eq!(parse_retry_after(Some("")), None);
        assert_eq!(parse_retry_after(None), None);
    }

    #[test]
    fn outage_boundary_119_9_vs_120_and_recovery_probation() {
        let mut s = OutageState::new(RetryConfig::default());

        // First failure started at t=10.0s, finished at t=10.2s (counts network time from 10.0s)
        assert_eq!(
            s.on_failure(
                Duration::from_secs(10),
                Duration::from_millis(10_200),
                false
            ),
            OutageAction::None
        );

        // At 119.9s elapsed (t=129.9s): still silent, and sleep is capped to 100ms!
        assert_eq!(
            s.on_failure(
                Duration::from_millis(129_800),
                Duration::from_millis(129_900),
                false
            ),
            OutageAction::None
        );
        let d = s.next_delay(Duration::from_millis(129_900), None, None, 1.0);
        assert_eq!(d, Duration::from_millis(100));

        // A pre-boundary attempt straddling t=130.0s must NOT announce yet;
        // next_delay returns ZERO so a fresh post-boundary probe runs promptly.
        assert_eq!(
            s.on_failure(
                Duration::from_millis(129_950),
                Duration::from_millis(130_200),
                false
            ),
            OutageAction::None
        );
        assert_eq!(
            s.next_delay(
                Duration::from_millis(130_200),
                Some(Duration::from_secs(60)),
                None,
                1.0
            ),
            Duration::ZERO
        );

        // Fresh probe begun at or after 120.0s elapsed (t=130.2s): announce ONCE
        assert_eq!(
            s.on_failure(
                Duration::from_millis(130_200),
                Duration::from_millis(130_250),
                false
            ),
            OutageAction::AnnounceUnreachable {
                bare_404_hint: false
            }
        );
        // Subsequent failures do not re-announce
        assert_eq!(
            s.on_failure(Duration::from_secs(135), Duration::from_secs(135), false),
            OutageAction::None
        );

        // Isolated renew without events working does NOT recover or start probation
        assert_eq!(
            s.on_renew_success(Duration::from_secs(140)),
            OutageAction::None
        );
        assert_eq!(
            s.on_renew_success(Duration::from_secs(155)),
            OutageAction::None
        );
        assert!(s.is_active());

        // Events starts working at t=160s -> enters 10s probation
        assert_eq!(
            s.on_events_success(Duration::from_secs(160)),
            OutageAction::None
        );
        // Renew succeeds at t=165s (only 5s elapsed < 10s probation)
        assert_eq!(
            s.on_renew_success(Duration::from_secs(165)),
            OutageAction::None
        );
        assert!(s.is_active());

        // Lease invalidation during probation clears probation while preserving episode & announced flag
        s.on_lease_invalidated();
        assert!(s.is_active());
        assert!(s.is_announced());
        assert_eq!(
            s.on_renew_success(Duration::from_secs(175)),
            OutageAction::None
        );

        // Failure during probation at t=168s resets probation while preserving episode & announced flag
        assert_eq!(
            s.on_failure(Duration::from_secs(168), Duration::from_secs(168), false),
            OutageAction::None
        );
        assert!(s.is_active());
        assert!(s.is_announced());

        // New probation starts at t=170s; events ok at 170s, renew ok at 180s (>=10s) -> recovered!
        assert_eq!(
            s.on_events_success(Duration::from_secs(170)),
            OutageAction::None
        );
        assert_eq!(
            s.on_events_success(Duration::from_secs(179)),
            OutageAction::None
        );
        assert_eq!(
            s.on_renew_success(Duration::from_secs(180)),
            OutageAction::AnnounceRecovered
        );
        assert!(!s.is_active());
        assert!(!s.is_announced());

        // Second distinct outage episode behaves identically
        assert_eq!(
            s.on_failure(Duration::from_secs(300), Duration::from_secs(300), true),
            OutageAction::None
        );
        assert_eq!(
            s.on_failure(Duration::from_secs(420), Duration::from_secs(420), true),
            OutageAction::AnnounceUnreachable {
                bare_404_hint: true
            }
        );
    }

    #[test]
    fn silent_recovery_under_120s_and_sleep_wake_probe_first() {
        // Case 1: Single delayed/suspended request started at t=0s fails at t=250s,
        // then fresh post-boundary probe succeeds -> completely silent!
        let mut delayed = OutageState::new(RetryConfig::default());
        assert_eq!(
            delayed.on_failure(Duration::from_secs(0), Duration::from_secs(250), false),
            OutageAction::None
        );
        assert!(!delayed.is_announced());
        assert_eq!(
            delayed.next_delay(
                Duration::from_secs(250),
                Some(Duration::from_secs(120)),
                None,
                1.0
            ),
            Duration::ZERO
        );
        assert_eq!(
            delayed.on_events_success(Duration::from_secs(251)),
            OutageAction::None
        );
        assert_eq!(
            delayed.on_renew_success(Duration::from_secs(261)),
            OutageAction::None
        );
        assert!(!delayed.is_active());
        assert!(!delayed.is_announced());

        // Case 2: Sleep gap between attempts; succeeding probe after wake emits NO notice.
        let mut s = OutageState::new(RetryConfig::default());
        assert_eq!(
            s.on_failure(Duration::from_secs(0), Duration::from_secs(1), false),
            OutageAction::None
        );
        assert_eq!(
            s.on_events_success(Duration::from_secs(150)),
            OutageAction::None
        );
        assert_eq!(
            s.on_renew_success(Duration::from_secs(160)),
            OutageAction::None
        );
        assert!(!s.is_active());
        assert!(!s.is_announced());
    }

    #[test]
    fn backoff_doubles_to_5s_cap_with_50_to_100_jitter_and_retry_after() {
        let mut s = OutageState::new(RetryConfig::default());
        s.on_failure(Duration::ZERO, Duration::ZERO, false);

        // Max jitter (1.0): 250, 500, 1000, 2000, 4000, 5000, 5000
        let expected_max = [250, 500, 1000, 2000, 4000, 5000, 5000];
        for ms in expected_max {
            assert_eq!(
                s.next_delay(Duration::ZERO, None, None, 1.0),
                Duration::from_millis(ms)
            );
        }

        // Min jitter (0.0 -> 50%): 125, 250, 500, 1000, 2000, 2500
        let mut s2 = OutageState::new(RetryConfig::default());
        s2.on_failure(Duration::ZERO, Duration::ZERO, false);
        for ms in [125, 250, 500, 1000, 2000, 2500] {
            assert_eq!(
                s2.next_delay(Duration::ZERO, None, None, 0.0),
                Duration::from_millis(ms)
            );
        }

        // Retry-After: 0 must NOT busy-loop; long Retry-After respects active lease renewal
        let mut s3 = OutageState::new(RetryConfig::default());
        s3.on_failure(Duration::ZERO, Duration::ZERO, false);
        assert_eq!(
            s3.next_delay(Duration::ZERO, Some(Duration::ZERO), None, 0.0),
            Duration::from_millis(125)
        );
        assert_eq!(
            s3.next_delay(
                Duration::ZERO,
                Some(Duration::from_secs(60)),
                Some(Duration::from_secs(8)),
                0.0
            ),
            Duration::from_secs(8)
        );
        // Overdue renewal (renew_in == 0) must not collapse exponential backoff to a spin.
        assert_eq!(
            s.next_delay(Duration::from_secs(20), None, Some(Duration::ZERO), 1.0),
            Duration::from_secs(5)
        );
        assert_eq!(
            s.next_delay(
                Duration::from_secs(25),
                Some(Duration::from_secs(30)),
                Some(Duration::ZERO),
                1.0
            ),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn startup_bare_404_aborts_at_120s_but_mixed_failures_do_not() {
        let mut s = OutageState::new(RetryConfig::default());
        s.on_failure(Duration::ZERO, Duration::from_secs(1), true);
        assert!(!s.should_abort_startup_bare_404());
        // Pre-boundary straddling request must NOT abort yet.
        s.on_failure(Duration::from_secs(119), Duration::from_secs(125), true);
        assert!(!s.should_abort_startup_bare_404());
        // Fresh probe begun at or after 120s aborts startup.
        s.on_failure(Duration::from_secs(125), Duration::from_secs(126), true);
        assert!(s.should_abort_startup_bare_404());

        let mut mixed = OutageState::new(RetryConfig::default());
        mixed.on_failure(Duration::ZERO, Duration::from_secs(1), true);
        mixed.on_failure(Duration::from_secs(5), Duration::from_secs(5), false);
        mixed.on_failure(Duration::from_secs(120), Duration::from_secs(120), true);
        assert!(!mixed.should_abort_startup_bare_404());
    }

    #[test]
    fn alternating_idle_poll_and_stale_keeps_growing_backoff() {
        let mut s = OutageState::new(RetryConfig::default());
        // Failure 1 -> step 1 (250ms at unit=1.0)
        s.on_failure(Duration::from_secs(0), Duration::from_secs(0), false);
        assert_eq!(
            s.next_delay(Duration::from_secs(0), None, None, 1.0),
            Duration::from_millis(250)
        );
        // Idle poll succeeds without completing probation, then lease goes stale again.
        assert_eq!(
            s.on_events_success(Duration::from_secs(1)),
            OutageAction::None
        );
        s.on_lease_invalidated();
        s.on_failure(Duration::from_secs(2), Duration::from_secs(2), false);
        assert_eq!(
            s.next_delay(Duration::from_secs(2), None, None, 1.0),
            Duration::from_millis(500)
        );
        // Repeat alternating null poll + stale -> backoff continues growing to 1s, 2s, 4s, 5s.
        let mut t = 3u64;
        for expected_ms in [1000, 2000, 4000, 5000] {
            assert_eq!(
                s.on_events_success(Duration::from_secs(t)),
                OutageAction::None
            );
            s.on_lease_invalidated();
            s.on_failure(
                Duration::from_secs(t + 1),
                Duration::from_secs(t + 1),
                false,
            );
            assert_eq!(
                s.next_delay(Duration::from_secs(t + 1), None, None, 1.0),
                Duration::from_millis(expected_ms)
            );
            t += 2;
        }
        // Only confirmed recovery resets backoff_step back to initial 250ms.
        assert_eq!(
            s.on_events_success(Duration::from_secs(t)),
            OutageAction::None
        );
        assert_eq!(
            s.on_renew_success(Duration::from_secs(t + 10)),
            OutageAction::None
        );
        assert!(!s.is_active());
        s.on_failure(
            Duration::from_secs(t + 20),
            Duration::from_secs(t + 20),
            false,
        );
        assert_eq!(
            s.next_delay(Duration::from_secs(t + 20), None, None, 1.0),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn one_shot_default_timings_match_contract() {
        let cfg = OneShotConfig::default();
        assert_eq!(cfg.total_budget, Duration::from_secs(95));
        assert_eq!(cfg.initial_backoff, Duration::from_millis(250));
        assert_eq!(cfg.max_backoff, Duration::from_secs(3));
        assert_eq!(cfg.json_timeout, Duration::from_secs(40));
        assert_eq!(cfg.probe_timeout, Duration::from_secs(10));
        assert_eq!(cfg.dial_timeout, Duration::from_secs(5));
        assert!(cfg.sleep_granularity <= Duration::from_millis(100));
    }

    #[test]
    fn replay_class_matrix_and_deny_by_default() {
        assert_eq!(ReplayClass::default(), ReplayClass::None);

        let dns = ExchangeError::Transport {
            kind: TransportKind::Dns,
            method: "POST".into(),
            route: "/v1/tings".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "dns".into(),
        };
        let refused = ExchangeError::Transport {
            kind: TransportKind::ConnectTransient,
            method: "POST".into(),
            route: "/v1/tings".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "refused".into(),
        };
        let io_reset = ExchangeError::Transport {
            kind: TransportKind::IoTransient,
            method: "POST".into(),
            route: "/v1/tings".into(),
            base: "http://127.0.0.1:7744".into(),
            hint: "reset".into(),
        };
        let bad_gw = http_err(502, "", "", false);
        let bare_404 = http_err(404, "", "", false);
        let stale_409 = http_err(409, "stale_lease", "stale", true);
        let conflict_409 = http_err(409, "conflict", "conflict", true);
        let auth_401 = http_err(401, "unauthorized", "bad token", true);
        let trunc = ExchangeError::Response {
            kind: ResponseErrorKind::TruncatedOrIo,
            method: "POST".into(),
            route: "/v1/tings".into(),
            message: "eof".into(),
        };
        let malformed = ExchangeError::Response {
            kind: ResponseErrorKind::MalformedJson,
            method: "POST".into(),
            route: "/v1/tings".into(),
            message: "bad json".into(),
        };

        // Default None never retries anything
        for e in [&dns, &refused, &io_reset, &bad_gw, &bare_404, &trunc] {
            assert!(!ReplayClass::None.can_retry(e, true));
            assert!(!ReplayClass::None.can_retry(e, false));
        }

        // SafeRead & RepeatableWrite retry all transient failures, never fatal/409
        for class in [ReplayClass::SafeRead, ReplayClass::RepeatableWrite] {
            for e in [&dns, &refused, &io_reset, &bad_gw, &bare_404, &trunc] {
                assert!(class.can_retry(e, false), "{class:?} should retry {e:?}");
            }
            for e in [&stale_409, &conflict_409, &auth_401, &malformed] {
                assert!(!class.can_retry(e, false), "{class:?} must not retry {e:?}");
            }
        }

        // KeyedWrite retries ambiguous transient ONLY with nonempty key; degrades without key
        for e in [&dns, &refused, &io_reset, &bad_gw, &bare_404, &trunc] {
            assert!(ReplayClass::KeyedWrite.can_retry(e, true));
        }
        assert!(ReplayClass::KeyedWrite.can_retry(&dns, false));
        assert!(ReplayClass::KeyedWrite.can_retry(&refused, false));
        for e in [&io_reset, &bad_gw, &bare_404, &trunc] {
            assert!(!ReplayClass::KeyedWrite.can_retry(e, false));
        }
        for e in [&stale_409, &conflict_409, &auth_401, &malformed] {
            assert!(!ReplayClass::KeyedWrite.can_retry(e, true));
        }

        // ProvenPreSendOnly retries ONLY proven pre-send transient (Dns, ConnectTransient)
        assert!(ReplayClass::ProvenPreSendOnly.can_retry(&dns, false));
        assert!(ReplayClass::ProvenPreSendOnly.can_retry(&refused, false));
        for e in [
            &io_reset,
            &bad_gw,
            &bare_404,
            &trunc,
            &stale_409,
            &conflict_409,
            &auth_401,
            &malformed,
        ] {
            assert!(!ReplayClass::ProvenPreSendOnly.can_retry(e, false));
        }
    }

    #[test]
    fn resource_and_automation_variant_table() {
        use ting_skills::{
            automation::Automation,
            resources::{Action, History, Range},
            structure::Query as SQ,
            workflow::{StartOptions, Workflow},
        };

        // Resource Actions
        let resource_cases: Vec<(Action, ReplayClass)> = vec![
            (Action::Overview {}, ReplayClass::SafeRead),
            (Action::Scripts { command: None }, ReplayClass::SafeRead),
            (Action::Search(Box::default()), ReplayClass::SafeRead),
            (
                Action::History {
                    query: Some(History::Current {}),
                    target: None,
                    revision: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::History {
                    query: Some(History::Diff(Range {
                        glob: "/a".into(),
                        since: 0,
                        until: None,
                    })),
                    target: None,
                    revision: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Meta {
                    target: "/a".into(),
                    set: vec![],
                    owner: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Meta {
                    target: "/a".into(),
                    set: vec!["k=v".into()],
                    owner: None,
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Meta {
                    target: "/a".into(),
                    set: vec![],
                    owner: Some("me".into()),
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Structure {
                    target: None,
                    schema: false,
                    query: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Structure {
                    target: None,
                    schema: false,
                    query: Some(SQ::Validate {}),
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Structure {
                    target: None,
                    schema: false,
                    query: Some(SQ::Create {
                        name: "t".into(),
                        target: "/x".into(),
                        template: None,
                        dry_run: true,
                        parameters: vec![],
                    }),
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Structure {
                    target: None,
                    schema: false,
                    query: Some(SQ::Create {
                        name: "t".into(),
                        target: "/x".into(),
                        template: None,
                        dry_run: false,
                        parameters: vec![],
                    }),
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Workflow {
                    query: Workflow::List {
                        glob: None,
                        all: false,
                        state: None,
                        assigned_to: None,
                        unassigned: false,
                    },
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Workflow {
                    query: Workflow::Show {
                        id: "wf-12345678".into(),
                    },
                },
                ReplayClass::SafeRead,
            ),
            (
                Action::Workflow {
                    query: Workflow::Create {
                        target: "/t.md".into(),
                        content: "hi".into(),
                        options: StartOptions::default(),
                    },
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Workflow {
                    query: Workflow::Start {
                        target: "/t.md".into(),
                        options: StartOptions::default(),
                    },
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Workflow {
                    query: Workflow::Update {
                        id: "wf-12345678".into(),
                        assign: None,
                        state: Some("completed".into()),
                        description: None,
                    },
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Workflow {
                    query: Workflow::Claim {
                        id: "wf-12345678".into(),
                    },
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Flag {
                    target: "/a".into(),
                    name: "approved".into(),
                    message: None,
                    clear: false,
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Archive {
                    target: "/a".into(),
                },
                ReplayClass::KeyedWrite,
            ),
            (
                Action::Restore {
                    target: "/a".into(),
                    revision: 1,
                    dest: None,
                },
                ReplayClass::KeyedWrite,
            ),
        ];
        for (action, expected) in resource_cases {
            assert_eq!(resource_action_replay(&action), expected);
        }

        // All Automation variants
        let auto_cases: Vec<(Automation, ReplayClass)> = vec![
            (Automation::Status, ReplayClass::SafeRead),
            (Automation::List, ReplayClass::SafeRead),
            (
                Automation::Show {
                    group: None,
                    name: "a".into(),
                    before: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Subscriptions { matching: None },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Explain {
                    target: "/a".into(),
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Runs {
                    name: None,
                    since: None,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Trace { id: "run-1".into() },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Logs {
                    name: None,
                    handler: None,
                    run: None,
                    since: None,
                    tail: 50,
                    after: None,
                    follow: false,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Logs {
                    name: None,
                    handler: None,
                    run: None,
                    since: None,
                    tail: 50,
                    after: None,
                    follow: true,
                },
                ReplayClass::None,
            ),
            (
                Automation::Test {
                    group: None,
                    name: "a".into(),
                    event: Some("1".into()),
                    at: None,
                    handler: None,
                    apply: false,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Replay {
                    from: 1,
                    to: 2,
                    apply: false,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Reconcile {
                    group: None,
                    name: None,
                    apply: false,
                },
                ReplayClass::SafeRead,
            ),
            (
                Automation::Stop { because: None },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Start { because: None },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Enable {
                    name: "a".into(),
                    review: None,
                    because: None,
                    allow: vec![],
                    revision: None,
                },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Disable {
                    name: "a".into(),
                    because: None,
                },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Test {
                    group: None,
                    name: "a".into(),
                    event: Some("1".into()),
                    at: None,
                    handler: None,
                    apply: true,
                },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Replay {
                    from: 1,
                    to: 2,
                    apply: true,
                },
                ReplayClass::ProvenPreSendOnly,
            ),
            (
                Automation::Reconcile {
                    group: None,
                    name: None,
                    apply: true,
                },
                ReplayClass::ProvenPreSendOnly,
            ),
        ];
        for (action, expected) in auto_cases {
            assert_eq!(automation_replay(&action), expected);
        }
    }

    #[test]
    fn one_shot_budget_backoff_clamping_retry_after_and_cancellation() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut b = OneShotBudget::with_cancel(OneShotConfig::default(), Arc::clone(&cancel));

        // Exponential backoff 250ms, 500ms, 1s, 2s, 3s cap with 50-100% jitter
        let expected = [250u64, 500, 1000, 2000, 3000, 3000];
        for (step, ms) in expected.iter().enumerate() {
            assert_eq!(
                b.compute_delay(step as u32, None, 0.0),
                Some(Duration::from_millis(ms / 2))
            );
            assert_eq!(
                b.compute_delay(step as u32, None, 1.0),
                Some(Duration::from_millis(*ms))
            );
        }

        // Retry-After honored up to remaining time, never busy-loops on 0
        assert_eq!(
            b.compute_delay(0, Some(Duration::from_secs(0)), 1.0),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            b.compute_delay(0, Some(Duration::from_secs(12)), 1.0),
            Some(Duration::from_secs(12))
        );
        // Retry-After exceeding remaining budget stops without sleeping past budget
        assert_eq!(
            b.compute_delay(0, Some(Duration::from_secs(100)), 1.0),
            None
        );

        // Shared deadline clamps request timeout (40s JSON, 10s probe) and dial (5s)
        assert_eq!(
            b.attempt_timeouts(Duration::from_secs(40)),
            Some((Duration::from_secs(40), Duration::from_secs(5)))
        );
        assert_eq!(
            b.attempt_timeouts(Duration::from_secs(10)),
            Some((Duration::from_secs(10), Duration::from_secs(5)))
        );
        // Spend 92s -> 3s remaining -> both request and dial clamp to 3s!
        b.spend(Duration::from_secs(92));
        assert_eq!(
            b.attempt_timeouts(Duration::from_secs(40)),
            Some((Duration::from_secs(3), Duration::from_secs(3)))
        );
        assert_eq!(
            b.attempt_timeouts(Duration::from_secs(10)),
            Some((Duration::from_secs(3), Duration::from_secs(3)))
        );
        // Step 4 delay (3s at unit=1.0) >= 3s remaining -> no retry
        assert_eq!(b.compute_delay(4, None, 1.0), None);
        // Step 0 delay (250ms) < 3s remaining -> allowed
        assert_eq!(
            b.compute_delay(0, None, 1.0),
            Some(Duration::from_millis(250))
        );

        // Cancellation immediately stops attempts and delays
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(b.attempt_timeouts(Duration::from_secs(40)), None);
        assert_eq!(b.compute_delay(0, None, 1.0), None);
        assert!(!b.sleep(Duration::from_millis(50)));
    }

    #[test]
    fn outcome_unknown_formatting_and_receipt_check() {
        let u = OutcomeUnknown::new(
            "mint token",
            "HTTP 502 on POST /v1/admin/tokens (unrecognized response).",
            "Check with ting token list before minting another token.",
        );
        assert_eq!(
            u.to_string(),
            "Outcome unknown (mint token): HTTP 502 on POST /v1/admin/tokens (unrecognized response). Check with ting token list before minting another token."
        );
        assert!(require_commit_receipt(&json!({"commit": "cmt-123"})).is_ok());
        assert!(
            require_commit_receipt(&json!({"commit": "cmt-123", "error": "upstream"})).is_err()
        );
        assert!(require_commit_receipt(&json!({"commit": ""})).is_err());
        assert!(require_commit_receipt(&json!({"exit_code": 0})).is_err());
        assert!(require_commit_receipt(&json!({"committed": false, "exit_code": 1})).is_err());

        // Always-on validators reject 200 error envelopes and empty objects while
        // preserving valid receiptless shapes (no-ops and definitive shell exits).
        let proxy_err = json!({"error": "upstream unavailable"});
        let empty = json!({});
        assert!(require_send_receipt(&proxy_err).is_err());
        assert!(require_send_receipt(&empty).is_err());
        assert!(
            require_send_receipt(
                &json!({"commit": "cmt-1", "id": "msg-1", "reference": "t-1.msg-1"})
            )
            .is_ok()
        );
        assert!(require_exec_result(&proxy_err).is_err());
        assert!(require_exec_result(&empty).is_err());
        assert!(require_exec_result(&json!({"stdout": "", "stderr": "", "exit_code": 0})).is_ok());
        assert!(
            require_exec_result(
                &json!({"stdout": "", "stderr": "boom", "exit_code": 2, "committed": false})
            )
            .is_ok()
        );
        assert!(require_actor_snapshot(&empty).is_err());
        assert!(require_actor_snapshot(&proxy_err).is_err());
        assert!(require_actor_snapshot(&json!({"actor_id": "iam-1", "joined": []})).is_ok());

        // Narrow allowlist for /v1/status identity errors rejects proxy 404/403 envelopes.
        let mk = |code: u16, kind: &str, msg: &str, recognized: bool| HttpError {
            code,
            kind: kind.to_owned(),
            details: json!({}),
            msg: msg.to_owned(),
            recognized,
            retry_after: None,
            method: "GET".to_owned(),
            route: "/v1/status".to_owned(),
            warnings: vec![],
        };
        assert!(is_status_identity_error(
            &mk(404, "no_identity", "No identity", true),
            false
        ));
        assert!(is_status_identity_error(
            &mk(403, "identity_proof", "Proof invalid", true),
            false
        ));
        assert!(is_status_identity_error(
            &mk(410, "identity_closed", "Closed", true),
            false
        ));
        assert!(is_status_identity_error(
            &mk(403, "forbidden", "Forbidden", true),
            false
        ));
        assert!(is_status_identity_error(
            &mk(404, "not_found", "Not found or inaccessible", true),
            true
        ));
        assert!(!is_status_identity_error(
            &mk(404, "not_found", "Not found or inaccessible", true),
            false
        ));
        assert!(!is_status_identity_error(
            &mk(404, "not_found", "unknown route", true),
            true
        ));
        assert!(!is_status_identity_error(
            &mk(403, "access_denied", "proxy denied", true),
            false
        ));
        assert!(!is_status_identity_error(
            &mk(403, "forbidden", "unrecognized", false),
            false
        ));
    }
}
