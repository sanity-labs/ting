//! Shared HTTP failure classification, safe diagnostics, and connector outage tracking.
use crate::http::HttpError;
use rand::{Rng, rngs::OsRng};
use std::{env, fmt, io, time::Duration};

/// Default connector retry timings (production values).
pub const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
pub const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(5);
pub const DEFAULT_NOTICE_AFTER: Duration = Duration::from_secs(120);
pub const DEFAULT_RECOVERY_PROBATION: Duration = Duration::from_secs(10);
pub const DEFAULT_RENEW_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_CONNECTOR_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_SLEEP_GRANULARITY: Duration = Duration::from_millis(50);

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
    raw.parse::<u64>().ok().map(Duration::from_secs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    /// Proven pre-request DNS lookup failure (transient, no bytes sent).
    Dns,
    /// Proven pre-request connection failure (transient, no bytes sent).
    ConnectTransient,
    /// Permanent transport, TLS/certificate, proxy-auth, permission, or config error.
    Permanent,
    /// Mid-flight or post-connect I/O error (transient, potentially post-send).
    IoTransient,
    /// Protocol-level failure such as unexpected redirect or malformed HTTP response.
    Protocol,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseErrorKind {
    /// I/O error or unexpected EOF while reading/parsing a 2xx response (transient, post-send).
    TruncatedOrIo,
    /// Complete but malformed JSON or unexpected response shape (fatal, post-send).
    MalformedJson,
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

    /// True when the server may already have received and processed this request.
    #[allow(dead_code)]
    pub fn may_have_acted(&self) -> bool {
        match self {
            Self::Local { .. } => false,
            Self::Transport { kind, .. } => {
                !matches!(kind, TransportKind::Dns | TransportKind::ConnectTransient)
            }
            Self::Http(_) | Self::Response { .. } => true,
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
                    ResponseErrorKind::TruncatedOrIo | ResponseErrorKind::MalformedJson => {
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
            TransportKind::Permanent,
            "Invalid TING_URL or unsupported scheme.",
        ),
        ureq::ErrorKind::InvalidProxyUrl => {
            (TransportKind::Permanent, "Invalid proxy URL configuration.")
        }
        ureq::ErrorKind::ProxyUnauthorized => (
            TransportKind::Permanent,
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
                (TransportKind::Permanent, "Invalid hostname in TING_URL.")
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
                        TransportKind::Permanent,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    );
                }
                if !is_transient_io_error(ioe) {
                    return (
                        TransportKind::Permanent,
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
                        TransportKind::Permanent,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    ),
                    io::ErrorKind::InvalidData => (
                        TransportKind::Permanent,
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
                        TransportKind::Permanent,
                        "Connection failed due to TLS or transport configuration error.",
                    ),
                };
            }
            if error.source().is_some() {
                return (
                    TransportKind::Permanent,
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
                        TransportKind::Permanent,
                        "Network access denied. Check your sandbox or firewall permissions.",
                    ),
                    io::ErrorKind::InvalidData => (
                        TransportKind::Permanent,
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
                        TransportKind::Permanent,
                        "Transport error. Check TING_URL and TLS configuration.",
                    ),
                };
            }
            (
                TransportKind::Permanent,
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
            sleep_granularity: DEFAULT_SLEEP_GRANULARITY,
        }
    }
}

impl RetryConfig {
    /// Load connector timings, honoring internal test-only millisecond overrides
    /// when present (production defaults when unset).
    pub fn for_connector() -> Self {
        let mut cfg = Self::default();
        let ms = |name: &str| {
            env::var(name)
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&v| v > 0)
                .map(Duration::from_millis)
        };
        if let Some(d) = ms("TING_TEST_BACKOFF_MS") {
            cfg.initial_backoff = d;
            cfg.max_backoff = (d * 4).max(d);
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

    /// Record a transient failure whose attempt started at `attempt_started`
    /// and completed at `now`. Returns whether an outage notice should be emitted.
    ///
    /// Never emits merely because a sleep finished; requires a fresh failed probe
    /// at or after `started_at + notice_after`.
    pub fn on_failure(
        &mut self,
        attempt_started: Duration,
        now: Duration,
        bare_404: bool,
    ) -> OutageAction {
        if self.started_at.is_none() {
            self.started_at = Some(attempt_started.min(now));
            self.all_bare_404 = bare_404;
            self.backoff_step = 0;
        } else {
            self.all_bare_404 = self.all_bare_404 && bare_404;
        }
        self.last_bare_404 = bare_404;
        // Any failure during probation cancels probation while preserving
        // the episode's `started_at` and `announced` state.
        self.healthy_since = None;
        self.saw_events = false;
        self.saw_renew = false;

        let elapsed = now.saturating_sub(self.started_at.unwrap());
        if !self.announced && elapsed >= self.config.notice_after {
            self.announced = true;
            OutageAction::AnnounceUnreachable {
                bare_404_hint: self.last_bare_404,
            }
        } else {
            OutageAction::None
        }
    }

    /// True if startup has never obtained a lease and every failure for the
    /// full notice threshold has been a bare 404.
    pub fn should_abort_startup_bare_404(&self, now: Duration) -> bool {
        self.all_bare_404
            && self
                .started_at
                .is_some_and(|start| now.saturating_sub(start) >= self.config.notice_after)
    }

    /// Compute the next retry delay (50–100% jitter on exponential backoff,
    /// honoring numeric Retry-After without busy-looping, capped at the notice
    /// boundary when unannounced and at renewal time when holding an active lease).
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

        // Honor valid numeric Retry-After, never spinning below our jittered floor
        // and never keeping an active lease idle beyond renewal simply to follow a long hint.
        if let Some(hint) = retry_after {
            delay = delay.max(hint);
            if let Some(renew_in) = lease_renew_due_in
                && delay > renew_in
            {
                delay = renew_in.max(base_delay);
            }
        }

        // Cap sleep to permit a fresh probe right at the notice boundary.
        if !self.announced
            && let Some(start) = self.started_at
        {
            let boundary = start.saturating_add(self.config.notice_after);
            let until_boundary = boundary.saturating_sub(now);
            if until_boundary > Duration::ZERO && delay > until_boundary {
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
            self.backoff_step = 0;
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

        let perm = ExchangeError::Transport {
            kind: TransportKind::Permanent,
            method: "POST".into(),
            route: "/v1/connect".into(),
            base: "https://example.com".into(),
            hint: "tls".into(),
        };
        assert!(!perm.is_transient());
        assert!(!perm.is_proven_pre_send_transient());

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

        // Fresh probe fails at exactly 120.0s elapsed (t=130.0s): announce ONCE
        assert_eq!(
            s.on_failure(
                Duration::from_millis(129_950),
                Duration::from_secs(130),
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
        let mut s = OutageState::new(RetryConfig::default());
        assert_eq!(
            s.on_failure(Duration::from_secs(0), Duration::from_secs(1), false),
            OutageAction::None
        );
        // Even if clock advances past 120s (e.g. scheduling gap), a succeeding probe emits NO notice!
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
        assert!(!s.should_abort_startup_bare_404(Duration::from_secs(119)));
        s.on_failure(Duration::from_secs(119), Duration::from_secs(120), true);
        assert!(s.should_abort_startup_bare_404(Duration::from_secs(120)));

        let mut mixed = OutageState::new(RetryConfig::default());
        mixed.on_failure(Duration::ZERO, Duration::from_secs(1), true);
        mixed.on_failure(Duration::from_secs(5), Duration::from_secs(5), false);
        mixed.on_failure(Duration::from_secs(120), Duration::from_secs(120), true);
        assert!(!mixed.should_abort_startup_bare_404(Duration::from_secs(120)));
    }
}
