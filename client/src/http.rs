use super::*;
use std::{
    env,
    net::{SocketAddr, ToSocketAddrs},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use url::Url;

fn is_service_route(path: &str) -> bool {
    let mut parts = path.split('?').next().unwrap_or_default().split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some("tings"), Some(_), Some("commands" | "services"))
    )
}

// Validate before conversion to a map can erase conflicting outcomes or error codes.
fn service_response(
    response: ureq::Response,
    method: &str,
    path: &str,
) -> std::result::Result<Value, retry::ExchangeError> {
    use std::io::Read;
    // Leave room for HTTP metadata around a full service frame.
    const LIMIT: usize = 2 * ting_services::MAX_FRAME_BYTES;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| retry::ExchangeError::Response {
            kind: retry::ResponseErrorKind::TruncatedOrIo,
            method: method.to_owned(),
            route: retry::safe_route(path),
            message: "Incomplete service response".into(),
        })?;
    if bytes.len() > LIMIT {
        return Err(retry::ExchangeError::invalid_shape(
            method,
            path,
            "Oversized service response",
        ));
    }
    ting_services::parse_slice_no_duplicate_keys(&bytes).map_err(|_| {
        retry::ExchangeError::invalid_shape(method, path, "Malformed service JSON response")
    })
}

/// DNS resolver bounded by a dial timeout and cancellation flag so synchronous
/// system DNS cannot outlive a one-shot retry deadline. Only DNS runs on the
/// helper thread; no socket is opened or request written if resolution times out.
struct BoundedResolver {
    timeout: Duration,
    cancel: Arc<AtomicBool>,
}

impl ureq::Resolver for BoundedResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        if self.cancel.load(Ordering::SeqCst) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Cancelled",
            ));
        }
        if let Ok(addr) = netloc.parse::<SocketAddr>() {
            return Ok(vec![addr]);
        }
        let target = netloc.to_owned();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let res = target.to_socket_addrs().map(|it| it.collect::<Vec<_>>());
            let _ = tx.send(res);
        });
        let start = Instant::now();
        let gran = Duration::from_millis(50);
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "Cancelled",
                ));
            }
            let elapsed = start.elapsed();
            if elapsed >= self.timeout {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "DNS lookup timed out",
                ));
            }
            let wait = self.timeout.saturating_sub(elapsed).min(gran);
            match rx.recv_timeout(wait) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(std::io::Error::other("DNS resolver thread exited"));
                }
            }
        }
    }
}

/// Fresh unpooled HTTP agent for a single one-shot attempt: pooling and redirects
/// are disabled so ureq can never internally resend on a recycled socket.
fn build_one_shot_agent(dial_timeout: Duration, cancel: Arc<AtomicBool>) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .timeout_connect(dial_timeout)
        .timeout_read(Duration::from_secs(90))
        .timeout_write(Duration::from_secs(90))
        .resolver(BoundedResolver {
            timeout: dial_timeout,
            cancel,
        })
        .build()
}

pub struct Client {
    http: ureq::Agent,
    keys: Option<Arc<keys::Keys>>,
    pub(crate) manual: bool,
    base: String,
    token: String,
    pub identity: String,
    pub session: String,
    pub harness: String,
    pub external: String,
    pub source: String,
    pub lease: String,
    names: bool,
    quiet: bool,
    warnings: std::cell::RefCell<std::collections::BTreeSet<String>>,
    pending_warnings: std::cell::RefCell<Vec<String>>,
    page: Vec<(String, String)>,
    one_shot: Option<Arc<Mutex<retry::OneShotBudget>>>,
}
pub const HARNESS_KEYS: [(&str, &str); 4] = [
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
    ("opencode", "OPENCODE_SESSION_ID"),
    ("spinor", "SPINOR_SESSION_ID"),
];

/// Returns `true` when any known agent harness session variable is present.
pub fn in_agent_session() -> bool {
    HARNESS_KEYS.iter().any(|(_, key)| env_value(key).is_some())
}

/// Variables a harness needs for native delivery, besides its session ID.
pub fn delivery_keys(harness: &str) -> &'static [&'static str] {
    match harness {
        "claude" => &[
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
        ],
        "spinor" => &["SPINOR_MESSAGING_SOCKET"],
        _ => &[],
    }
}
pub fn env_value(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}
fn header(s: &str) -> Result<()> {
    ensure!(
        s.bytes().all(|b| b.is_ascii_graphic()),
        "Invalid credential or identity selector"
    );
    Ok(())
}
fn endpoint(raw: &str) -> Result<String> {
    let url = Url::parse(raw).context("Invalid TING_URL")?;
    let local = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (local && url.scheme() == "http"),
        "TING_URL requires HTTPS outside loopback"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Use a server URL without credentials, query or fragment"
    );
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

impl Client {
    /// A client with only endpoint, transport and token: no identity selection.
    pub fn endpoint_only(cli: &Cli) -> Result<Self> {
        Self::build(cli, false, false, true)
    }
    pub fn channel(cli: &Cli, harness: &str, session: &str) -> Result<Self> {
        ensure!(
            cli.identity.is_none()
                && cli.session.is_none()
                && cli.harness.as_deref().is_none_or(|h| h == harness),
            "Conflicting MCP identity selectors"
        );
        header(session)?;
        let mut client = Self::endpoint_only(cli)?;
        client.harness = harness.into();
        client.external = session.into();
        client.identity = restricted::identity_hint(&client.token)
            .filter(|grant| grant != "*")
            .unwrap_or_else(|| format!("{harness}:{session}"));
        header(&client.identity)?;
        client.provision_keys()?;
        Ok(client)
    }
    pub fn new(cli: &Cli, admin: bool, identity: bool) -> Result<Self> {
        Self::build(cli, admin, identity, false)
    }
    fn build(cli: &Cli, admin: bool, identity: bool, bare: bool) -> Result<Self> {
        let token_key = if admin {
            "TING_ADMIN_TOKEN"
        } else {
            "TING_TOKEN"
        };
        let token = env_value(token_key).with_context(|| format!("Set {token_key}"))?;
        header(&token)?;
        let base =
            endpoint(&env_value("TING_URL").unwrap_or_else(|| "http://127.0.0.1:7744".into()))?;
        let mut page = vec![];
        if let Some(
            Cmd::List { page: options, .. }
            | Cmd::Feed(Feed {
                action: None,
                page: options,
                ..
            })
            | Cmd::Feed(Feed {
                action: Some(FeedAction::Subscriptions { page: options, .. }),
                ..
            })
            | Cmd::Token(Token::List(options)),
        ) = &cli.cmd
        {
            if let Some(c) = &options.cursor {
                page.push(("cursor".into(), c.clone()))
            }
            if let Some(n) = options.limit {
                page.push(("limit".into(), n.to_string()))
            }
        }
        let mut client = Self {
            keys: None,
            manual: false,
            http: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(90))
                .timeout_write(Duration::from_secs(90))
                .build(),
            token,
            base,
            identity: String::new(),
            session: String::new(),
            external: String::new(),
            harness: String::new(),
            source: "manual".into(),
            lease: String::new(),
            quiet: false,
            warnings: Default::default(),
            pending_warnings: Default::default(),
            names: !cli.json
                && matches!(
                    cli.cmd,
                    Some(
                        Cmd::Feed(_)
                            | Cmd::Shared(
                                Shared::Read { .. }
                                    | Shared::Messages { .. }
                                    | Shared::Resource(_)
                                    | Shared::Send { .. }
                            )
                            | Cmd::Cp { .. }
                    )
                ),
            page,
            one_shot: None,
        };
        if bare || admin || matches!(cli.cmd, Some(Cmd::Restricted(_))) {
            return Ok(client);
        }
        // An unverified hint only suppresses ambient defaults. The server
        // authenticates the credential and enforces the actual selector.
        let grant = restricted::identity_hint(&client.token);
        if !identity && grant.is_none() && cli.identity.is_none() {
            return Ok(client);
        }
        let explicit = cli.identity.clone();
        if cli.session.is_some() && explicit.is_some() {
            bail!("Conflicting identity selectors")
        }
        let auto = explicit.is_none() && grant.as_deref().is_none_or(|v| v == "*");
        let delivering =
            matches!(cli.cmd, Some(Cmd::Connect { ref deliver, .. }) if deliver != "stdout");
        if let Some(session) = &cli.session {
            ensure!(!session.is_empty(), "Empty session handle");
            client.session = session.clone();
            client.source = "--session".into()
        } else if auto || delivering || cli.harness.is_some() {
            for (h, key) in HARNESS_KEYS {
                if cli.harness.as_ref().is_some_and(|v| v != h) {
                    continue;
                }
                if let Some(value) = env_value(key) {
                    ensure!(
                        client.harness.is_empty(),
                        "Both {} and {key} are present. Specify --harness.",
                        client.source
                    );
                    client.harness = h.into();
                    client.external = value;
                    client.source = key.into();
                }
            }
            if client.harness.is_empty() {
                if let Some(h) = &cli.harness {
                    let key = HARNESS_KEYS
                        .iter()
                        .find(|(name, _)| name == h)
                        .map_or("its session ID", |(_, key)| key);
                    bail!("--harness {h} was selected but {key} is not set")
                }
                if auto && let Some(s) = env_value("TING_SESSION_ID") {
                    client.session = s;
                    client.source = "TING_SESSION_ID".into()
                }
            }
        }
        if let Some(s) = explicit {
            ensure!(!s.is_empty(), "Empty identity");
            client.identity = s;
            client.source = "--identity".into();
        } else if !auto {
            client.identity = grant.clone().unwrap_or_default();
            client.source = "TING_TOKEN".into();
        } else if !client.harness.is_empty() {
            client.identity = format!("{}:{}", client.harness, client.external);
        } else if client.session.is_empty()
            && let Some(s) = env_value("TING_IDENTITY")
        {
            // A person can export this globally. Agents keep their session identity.
            client.identity = s;
            client.source = "TING_IDENTITY".into();
        }
        let provision = match &cli.cmd {
            Some(Cmd::Join { .. } | Cmd::Connect { .. }) => true,
            Some(Cmd::Iam {
                profile: p,
                action: None,
            }) => p.name.is_some() || p.description.is_some() || p.kind.is_some(),
            _ => false,
        };
        let explicit_iam = matches!(&cli.cmd, Some(Cmd::Iam { action: None, .. }));
        if provision && auto && client.identity.is_empty() && client.session.is_empty() {
            // Only an explicit `ting iam --name ...` creates an identity.
            // Joining or connecting without one is an error.
            if !explicit_iam {
                return Err(HttpError {
                    code: 404,
                    kind: "no_identity".into(),
                    details: Value::Null,
                    msg: "No identity selected".into(),
                    method: String::new(),
                    route: String::new(),
                    retry_after: None,
                    recognized: true,
                    warnings: vec![],
                }
                .into());
            }
            client.identity = format!("ses-{}{}", key(), key());
            client.manual = true;
        }
        header(&client.identity)?;
        header(&client.session)?;
        header(&client.external)?;
        let selector = if client.session.is_empty() {
            &client.identity
        } else {
            &client.session
        };
        client.keys = keys::Keys::load(
            &client.base,
            selector,
            provision || matches!(cli.cmd, Some(Cmd::Create(_))),
        )?
        .map(std::sync::Arc::new);
        Ok(client)
    }
    pub fn set_quiet(&mut self, quiet: bool) {
        self.quiet = quiet;
    }
    /// Enable bounded one-shot retries on this client with a shared command budget.
    /// Non-one-shot callers (connect, TUI, MCP, follow logs) never call this.
    pub fn enable_one_shot(&mut self, budget: Arc<Mutex<retry::OneShotBudget>>) {
        self.one_shot = Some(budget);
    }
    pub fn drain_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.pending_warnings.borrow_mut())
    }
    pub fn has_identity(&self) -> bool {
        !self.identity.is_empty() || !self.session.is_empty()
    }
    fn probe_once(
        &self,
        agent: &ureq::Agent,
        timeout: Duration,
    ) -> std::result::Result<(), retry::ExchangeError> {
        let result = agent
            .request("GET", &format!("{}/v1/tings", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .query("limit", "1")
            .timeout(timeout)
            .call();
        match self.check_response("GET", "tings", result) {
            Ok((response, warnings)) => {
                let v: Value = serde_json::from_reader(response.into_reader()).map_err(|err| {
                    let (kind, message) = retry::classify_json_error(&err);
                    retry::ExchangeError::Response {
                        kind,
                        method: "GET".to_owned(),
                        route: "/v1/tings".to_owned(),
                        message,
                    }
                })?;
                if !v["items"].is_array() {
                    return Err(retry::ExchangeError::Response {
                        kind: retry::ResponseErrorKind::InvalidShape,
                        method: "GET".to_owned(),
                        route: "/v1/tings".to_owned(),
                        message: format!(
                            "Unexpected response from {}. Is this a Ting server?",
                            self.base
                        ),
                    });
                }
                self.emit_warnings(&warnings);
                Ok(())
            }
            // A recognizable Ting refusal means the token authenticated but may not list.
            Err(retry::ExchangeError::Http(h))
                if h.code == 403 && h.recognized && h.kind == "forbidden" =>
            {
                self.emit_warnings(&h.warnings);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    /// Check that the server answers and accepts the token, without involving
    /// any actor. A restricted token can always list the tings it may see.
    pub fn probe(&self) -> Result<()> {
        let Some(budget_arc) = &self.one_shot else {
            return match self.probe_once(&self.http, retry::DEFAULT_ONE_SHOT_PROBE_TIMEOUT) {
                Ok(()) => Ok(()),
                Err(e) => {
                    self.emit_warnings(e.warnings());
                    Err(e.into_anyhow())
                }
            };
        };
        let op_cap = budget_arc.lock().unwrap().config().probe_timeout;
        let mut step: u32 = 0;
        loop {
            let (req_timeout, dial_timeout, cancel) = {
                let b = budget_arc.lock().unwrap();
                match b.attempt_timeouts(op_cap) {
                    Some((req, dial)) => (req, dial, b.cancel_flag()),
                    None => {
                        let msg = if b.is_cancelled() {
                            "Cancelled"
                        } else {
                            "Retry budget exhausted"
                        };
                        return Err(retry::ExchangeError::Local {
                            method: "GET".to_owned(),
                            route: "/v1/tings".to_owned(),
                            message: msg.to_owned(),
                        }
                        .into_anyhow());
                    }
                }
            };
            let agent = build_one_shot_agent(dial_timeout, cancel);
            let started = Instant::now();
            let attempt = self.probe_once(&agent, req_timeout);
            let elapsed = started.elapsed();
            budget_arc.lock().unwrap().spend(elapsed);
            match attempt {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let can_retry = retry::ReplayClass::SafeRead.can_retry(&err, false);
                    let delay = if can_retry {
                        budget_arc
                            .lock()
                            .unwrap()
                            .next_delay_random(step, err.retry_after())
                    } else {
                        None
                    };
                    if let Some(d) = delay {
                        step = step.saturating_add(1);
                        let slept = budget_arc.lock().unwrap().sleep(d);
                        if slept {
                            continue;
                        }
                    }
                    self.emit_warnings(err.warnings());
                    return Err(err.into_anyhow());
                }
            }
        }
    }
    /// Scope for retry drafts: this server and this sender, so unrelated
    /// callers sharing a config directory never see each other's bodies.
    pub fn draft_scope(&self) -> String {
        format!(
            "{}\n{}\n{}\n{}\n{}",
            self.base, self.identity, self.session, self.harness, self.external
        )
    }
    pub fn base(&self) -> &str {
        &self.base
    }
    /// Ensure a local signing key exists for the configured identity selector.
    pub fn provision_keys(&mut self) -> Result<()> {
        let selector = if self.session.is_empty() {
            &self.identity
        } else {
            &self.session
        };
        self.keys = keys::Keys::load(&self.base, selector, true)?.map(std::sync::Arc::new);
        Ok(())
    }
    /// Reload an already-provisioned local signing key from disk.
    pub fn reload_keys(&mut self) -> Result<()> {
        let selector = if self.session.is_empty() {
            &self.identity
        } else {
            &self.session
        };
        self.keys = keys::Keys::load(&self.base, selector, false)?.map(std::sync::Arc::new);
        Ok(())
    }
    /// Create an independent `Client` with its own HTTP agent and warning
    /// buffers, suitable for moving to a worker thread.
    pub fn duplicate(&self) -> Self {
        self.duplicate_with_pool(true, Duration::from_secs(5))
    }
    /// Create an independent `Client` with connection pooling disabled so
    /// ureq cannot internally resend on a recycled socket.
    pub fn duplicate_unpooled(&self) -> Self {
        self.duplicate_with_pool(false, Duration::from_secs(5))
    }
    /// Create an independent unpooled `Client` with a bounded connect timeout
    /// (used for bounded signal cleanup).
    pub fn duplicate_unpooled_with_connect_timeout(&self, connect_timeout: Duration) -> Self {
        self.duplicate_with_pool(false, connect_timeout.min(Duration::from_secs(5)))
    }
    fn duplicate_with_pool(&self, pooled: bool, connect_timeout: Duration) -> Self {
        let mut builder = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(connect_timeout)
            .timeout_read(Duration::from_secs(90))
            .timeout_write(Duration::from_secs(90));
        if !pooled {
            builder = builder
                .max_idle_connections(0)
                .max_idle_connections_per_host(0);
        }
        Self {
            http: builder.build(),
            keys: self.keys.clone(),
            manual: self.manual,
            base: self.base.clone(),
            token: self.token.clone(),
            identity: self.identity.clone(),
            session: self.session.clone(),
            harness: self.harness.clone(),
            external: self.external.clone(),
            source: self.source.clone(),
            lease: self.lease.clone(),
            names: false,
            quiet: self.quiet,
            warnings: Default::default(),
            pending_warnings: Default::default(),
            page: self.page.clone(),
            one_shot: None,
        }
    }
    /// Create an independent anonymous `Client` (no identity or signing headers)
    /// for read-only browsing with a regular token.
    pub fn duplicate_anonymous(&self) -> Self {
        let mut c = self.duplicate();
        c.keys = None;
        c.identity.clear();
        c.session.clear();
        c.harness.clear();
        c.external.clear();
        c.lease.clear();
        c
    }
    /// Build the WebSocket URL (`ws://` or `wss://`) and signed upgrade headers
    /// for `GET <base>/v1/live`. Omits identity headers when anonymous.
    pub fn live_upgrade(&self) -> Result<(String, Vec<(String, String)>)> {
        let http_url = format!("{}/v1/live", self.base);
        let ws_url = if let Some(rest) = http_url.strip_prefix("https://") {
            format!("wss://{rest}")
        } else if let Some(rest) = http_url.strip_prefix("http://") {
            format!("ws://{rest}")
        } else {
            bail!("Unsupported TING_URL scheme for /v1/live");
        };
        let mut headers = vec![("Authorization".to_owned(), format!("Bearer {}", self.token))];
        if self.has_identity() {
            for (name, value) in [
                ("X-Ting-Session", &self.session),
                ("X-Ting-Identity", &self.identity),
                ("X-Ting-Lease", &self.lease),
            ] {
                if !value.is_empty() {
                    headers.push((name.to_owned(), value.clone()));
                }
            }
            if let Some(keys) = &self.keys {
                let proof = keys.sign_headers("GET", &http_url, &headers, Some(&[]))?;
                headers.extend(proof);
            }
        }
        Ok((ws_url, headers))
    }
    /// Tell the user how to reuse an identity created by `ting iam`.
    pub fn identity_notice(&self, identity: &str) {
        eprintln!(
            "New identity created. Run in each new shell: export TING_IDENTITY={}",
            ting_skills::escape(identity)
        );
    }
    /// Single physical JSON call (deny-by-default: never retries).
    pub fn call(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let body = (!body.is_null()).then(|| body.to_string());
        self.request(method, path, body.as_deref(), None)
    }
    pub fn has_legacy_session(&self) -> bool {
        !self.session.is_empty()
    }
    /// One-shot safe read (`ReplayClass::SafeRead`). Surfaces the final
    /// meaningful error on failure, never `Outcome unknown`.
    pub fn call_read(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let body = (!body.is_null()).then(|| body.to_string());
        self.execute_json_with_policy(
            method,
            path,
            body.as_deref(),
            None,
            retry::ReplayClass::SafeRead,
            None,
            retry::ResponseValidation::default(),
        )
        .map_err(|fail| fail.error.into_anyhow())
    }
    /// One-shot safe read with mandatory 2xx shape validation.
    pub fn call_read_validated(
        &self,
        method: &str,
        path: &str,
        body: Value,
        validate: retry::ResponseValidator<'_>,
    ) -> Result<Value> {
        let body = (!body.is_null()).then(|| body.to_string());
        self.execute_json_with_policy(
            method,
            path,
            body.as_deref(),
            None,
            retry::ReplayClass::SafeRead,
            None,
            retry::ResponseValidation::always(validate),
        )
        .map_err(|fail| fail.error.into_anyhow())
    }
    /// One-shot buffered write with explicit `ReplayClass`, mandatory 2xx shape
    /// validation, sticky `may_have_committed`, and `Outcome unknown` reporting on
    /// ambiguous failure.
    #[allow(clippy::too_many_arguments)]
    pub fn call_write(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
        replay: retry::ReplayClass,
        operation: &str,
        check_hint: &str,
        validation: retry::ResponseValidation<'_>,
    ) -> Result<Value> {
        match self.execute_json_with_policy(method, path, body, key, replay, None, validation) {
            Ok(v) => Ok(v),
            Err(fail) if fail.may_have_committed => {
                Err(
                    retry::OutcomeUnknown::new(operation, fail.error.to_string(), check_hint)
                        .into(),
                )
            }
            Err(fail) => Err(fail.error.into_anyhow()),
        }
    }
    pub fn close_iam(&self, body: Value) -> Result<Value> {
        let check = "Check with ting status or retry ting iam close.";
        let body_str = body.to_string();
        let receipt = self.call_write(
            "POST",
            "iam/close",
            Some(&body_str),
            None,
            retry::ReplayClass::RepeatableWrite,
            "close IAM",
            check,
            retry::ResponseValidation::always(&retry::require_close_iam_receipt),
        )?;
        if let Some(keys) = &self.keys {
            keys.retire().context(
                "IAM closed, but failed to remove its local keys. Retry ting iam close.",
            )?;
        }
        Ok(receipt)
    }
    /// Single physical keyed POST (deny-by-default: never retries).
    pub fn send(&self, path: &str, body: Value, key: &str) -> Result<Value> {
        self.request("POST", path, Some(&body.to_string()), Some(key))
    }
    pub fn restrict(&self, manifest: &str) -> Result<Value> {
        self.call_write(
            "POST",
            "tokens/restrict",
            Some(manifest),
            None,
            retry::ReplayClass::ProvenPreSendOnly,
            "issue restricted token",
            "Check whether a token was already issued before requesting another restricted token.",
            retry::ResponseValidation::always(&retry::require_restricted_token_receipt),
        )
    }
    pub fn emit_warnings(&self, warnings: &[String]) {
        for warning in warnings {
            if self.warnings.borrow_mut().insert(warning.clone()) {
                let clean = ting_skills::escape(warning);
                if self.quiet {
                    self.pending_warnings.borrow_mut().push(clean);
                } else {
                    eprintln!("Warning: {clean}");
                }
            }
        }
    }
    fn exchange_json_on_agent(
        &self,
        agent: &ureq::Agent,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
        timeout: Duration,
    ) -> std::result::Result<(Value, Vec<String>), retry::ExchangeError> {
        let route = retry::safe_route(path);
        let mut req = self.raw_on(agent, method, path, key).timeout(timeout);
        if self.names {
            req = req.set("X-Ting-Names", "true");
        }
        let req = self
            .signed(req, Some(body.unwrap_or_default().as_bytes()))
            .map_err(|e| retry::ExchangeError::Local {
                method: method.to_owned(),
                route: route.clone(),
                message: format!("{e:#}"),
            })?;
        let raw_result = match body {
            Some(json) => req
                .set("Content-Type", "application/json")
                .send_string(json),
            None => req.call(),
        };
        let (response, warnings) = self.check_response(method, path, raw_result)?;
        if is_service_route(path) {
            if response.status() != 200 {
                return Err(retry::ExchangeError::invalid_shape(
                    method,
                    path,
                    "Unexpected service response status",
                ));
            }
            // Keep service data intact for the protocol validators, even in names mode.
            return Ok((service_response(response, method, path)?, warnings));
        }
        let mut result: Value = serde_json::from_reader(response.into_reader()).map_err(|err| {
            let (kind, message) = retry::classify_json_error(&err);
            retry::ExchangeError::Response {
                kind,
                method: method.to_owned(),
                route: route.clone(),
                message,
            }
        })?;
        if self.manual && result["joined"].is_array() {
            result["identity"] = json!(self.identity);
            result["session"] = json!(self.identity);
        }
        if self.names {
            ting_skills::intelligible(&mut result);
        }
        Ok((result, warnings))
    }
    /// Execute a single physical HTTP JSON exchange with a caller-specified timeout
    /// and typed failure classification. Warnings are emitted only on a valid parsed
    /// response; failed responses attach warnings to `HttpError` for the caller to
    /// surface only when terminating.
    pub fn exchange_json_with_timeout(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
        timeout: Duration,
    ) -> std::result::Result<Value, retry::ExchangeError> {
        let (result, warnings) =
            self.exchange_json_on_agent(&self.http, method, path, body, key, timeout)?;
        self.emit_warnings(&warnings);
        Ok(result)
    }
    fn validate_success(
        method: &str,
        route: &str,
        value: &Value,
        replay: retry::ReplayClass,
        may_have_committed: bool,
        validation: retry::ResponseValidation<'_>,
    ) -> std::result::Result<(), retry::OneShotFailure> {
        if let Some(check) = validation.always
            && let Err(message) = check(value)
        {
            return Err(retry::OneShotFailure {
                error: retry::ExchangeError::Response {
                    kind: retry::ResponseErrorKind::InvalidShape,
                    method: method.to_owned(),
                    route: route.to_owned(),
                    message,
                },
                may_have_committed: may_have_committed || replay.is_write(),
                cancelled: false,
            });
        }
        if may_have_committed
            && let Some(check) = validation.after_ambiguity
            && let Err(message) = check(value)
        {
            return Err(retry::OneShotFailure {
                error: retry::ExchangeError::Response {
                    kind: retry::ResponseErrorKind::InvalidShape,
                    method: method.to_owned(),
                    route: route.to_owned(),
                    message,
                },
                may_have_committed: true,
                cancelled: false,
            });
        }
        Ok(())
    }
    /// Execute a buffered JSON request under an explicit `ReplayClass`.
    /// When `one_shot` is not enabled or `replay == ReplayClass::None`, performs
    /// a single physical attempt without retrying.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_json_with_policy(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
        replay: retry::ReplayClass,
        op_cap: Option<Duration>,
        validation: retry::ResponseValidation<'_>,
    ) -> std::result::Result<Value, retry::OneShotFailure> {
        let route = retry::safe_route(path);
        let Some(budget_arc) = &self.one_shot else {
            let timeout = op_cap.unwrap_or(retry::DEFAULT_ONE_SHOT_JSON_TIMEOUT);
            return match self.exchange_json_on_agent(&self.http, method, path, body, key, timeout) {
                Ok((value, warnings)) => {
                    Self::validate_success(method, &route, &value, replay, false, validation)?;
                    self.emit_warnings(&warnings);
                    Ok(value)
                }
                Err(error) => {
                    self.emit_warnings(error.warnings());
                    let may_have_committed = replay.is_write() && error.may_have_acted();
                    Err(retry::OneShotFailure {
                        error,
                        may_have_committed,
                        cancelled: false,
                    })
                }
            };
        };
        if replay == retry::ReplayClass::None {
            let timeout = op_cap.unwrap_or(retry::DEFAULT_ONE_SHOT_JSON_TIMEOUT);
            return match self.exchange_json_on_agent(&self.http, method, path, body, key, timeout) {
                Ok((value, warnings)) => {
                    Self::validate_success(method, &route, &value, replay, false, validation)?;
                    self.emit_warnings(&warnings);
                    Ok(value)
                }
                Err(error) => {
                    self.emit_warnings(error.warnings());
                    Err(retry::OneShotFailure {
                        error,
                        may_have_committed: false,
                        cancelled: false,
                    })
                }
            };
        }
        let has_key = key.is_some_and(|k| !k.is_empty());
        let cap = op_cap.unwrap_or_else(|| budget_arc.lock().unwrap().config().json_timeout);
        let mut may_have_committed = false;
        let mut step: u32 = 0;
        loop {
            let (req_timeout, dial_timeout, cancel) = {
                let b = budget_arc.lock().unwrap();
                match b.attempt_timeouts(cap) {
                    Some((req, dial)) => (req, dial, b.cancel_flag()),
                    None => {
                        let cancelled = b.is_cancelled();
                        let msg = if cancelled {
                            "Cancelled"
                        } else {
                            "Retry budget exhausted"
                        };
                        return Err(retry::OneShotFailure {
                            error: retry::ExchangeError::Local {
                                method: method.to_owned(),
                                route: route.clone(),
                                message: msg.to_owned(),
                            },
                            may_have_committed,
                            cancelled,
                        });
                    }
                }
            };
            let agent = build_one_shot_agent(dial_timeout, cancel);
            let started = Instant::now();
            let attempt = self.exchange_json_on_agent(&agent, method, path, body, key, req_timeout);
            let elapsed = started.elapsed();
            budget_arc.lock().unwrap().spend(elapsed);
            match attempt {
                Ok((value, warnings)) => {
                    Self::validate_success(
                        method,
                        &route,
                        &value,
                        replay,
                        may_have_committed,
                        validation,
                    )?;
                    self.emit_warnings(&warnings);
                    return Ok(value);
                }
                Err(error) => {
                    if replay.is_write() && error.may_have_acted() {
                        may_have_committed = true;
                    }
                    let cancelled = budget_arc.lock().unwrap().is_cancelled();
                    let can_retry = !cancelled && replay.can_retry(&error, has_key);
                    let delay = if can_retry {
                        budget_arc
                            .lock()
                            .unwrap()
                            .next_delay_random(step, error.retry_after())
                    } else {
                        None
                    };
                    if let Some(d) = delay {
                        step = step.saturating_add(1);
                        let slept = budget_arc.lock().unwrap().sleep(d);
                        if slept {
                            continue;
                        }
                    }
                    let cancelled = budget_arc.lock().unwrap().is_cancelled();
                    self.emit_warnings(error.warnings());
                    return Err(retry::OneShotFailure {
                        error,
                        may_have_committed,
                        cancelled,
                    });
                }
            }
        }
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
    ) -> Result<Value> {
        match self.exchange_json_with_timeout(method, path, body, key, Duration::from_secs(40)) {
            Ok(v) => Ok(v),
            Err(e) => {
                self.emit_warnings(e.warnings());
                Err(e.into_anyhow())
            }
        }
    }
    pub fn signed(&self, r: ureq::Request, bytes: Option<&[u8]>) -> Result<ureq::Request> {
        match &self.keys {
            Some(k) => k.sign(r, bytes),
            None => Ok(r),
        }
    }
    fn raw_on(
        &self,
        agent: &ureq::Agent,
        method: &str,
        path: &str,
        key: Option<&str>,
    ) -> ureq::Request {
        let path = path.strip_suffix('?').unwrap_or(path);
        let mut req = agent
            .request(method, &format!("{}/v1/{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token));
        for (name, value) in [
            ("X-Ting-Session", &self.session),
            ("X-Ting-Identity", &self.identity),
            ("X-Ting-Lease", &self.lease),
        ] {
            if !value.is_empty() {
                req = req.set(name, value)
            }
        }
        if let Some(k) = key {
            req = req.set("Idempotency-Key", k)
        }
        for (name, v) in &self.page {
            req = req.query(name, v)
        }
        req
    }
    pub fn raw(&self, method: &str, path: &str, key: Option<&str>) -> ureq::Request {
        self.raw_on(&self.http, method, path, key)
    }
    fn check_response(
        &self,
        method: &str,
        path: &str,
        result: std::result::Result<ureq::Response, ureq::Error>,
    ) -> std::result::Result<(ureq::Response, Vec<String>), retry::ExchangeError> {
        let route = if path.is_empty() {
            String::new()
        } else {
            retry::safe_route(path)
        };
        match result {
            Ok(response) => {
                let status = response.status();
                if !(200..300).contains(&status) {
                    return Err(retry::ExchangeError::Response {
                        kind: retry::ResponseErrorKind::UnexpectedStatus(status),
                        method: method.to_owned(),
                        route,
                        message: format!("Unexpected response (HTTP {status})"),
                    });
                }
                let warnings = response
                    .all("X-Ting-Warning")
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                Ok((response, warnings))
            }
            Err(ureq::Error::Status(code, response)) => {
                let warnings: Vec<String> = response
                    .all("X-Ting-Warning")
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                let retry_after = retry::parse_retry_after(response.header("Retry-After"));
                let v = if is_service_route(path) {
                    service_response(response, method, path).unwrap_or(Value::Null)
                } else {
                    response.into_json::<Value>().unwrap_or(Value::Null)
                };
                let kind = v
                    .as_object()
                    .and_then(|m| m.get("error"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_default()
                    .to_owned();
                let recognized = !kind.is_empty();
                let msg = if code == 413 {
                    "Request too large".to_owned()
                } else if recognized {
                    safe(&v["message"])
                } else {
                    String::new()
                };
                let details = if recognized { v } else { Value::Null };
                Err(retry::ExchangeError::Http(Box::new(HttpError {
                    code,
                    kind,
                    details,
                    msg,
                    method: method.to_owned(),
                    route,
                    retry_after,
                    recognized,
                    warnings,
                })))
            }
            Err(ureq::Error::Transport(error)) => {
                let (kind, hint) = retry::classify_transport(&error);
                Err(retry::ExchangeError::Transport {
                    kind,
                    method: method.to_owned(),
                    route,
                    base: self.base.clone(),
                    hint: hint.to_owned(),
                })
            }
        }
    }
    pub fn response(
        &self,
        result: std::result::Result<ureq::Response, ureq::Error>,
    ) -> Result<ureq::Response> {
        match self.check_response("", "", result) {
            Ok((response, warnings)) => {
                self.emit_warnings(&warnings);
                Ok(response)
            }
            Err(e) => {
                self.emit_warnings(e.warnings());
                Err(e.into_anyhow())
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn test_for_services(
        base: &str,
        identity: &str,
        session: &str,
        cfg: retry::OneShotConfig,
    ) -> Self {
        let mut c = Self {
            http: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(2))
                .build(),
            keys: None,
            manual: false,
            base: base.to_owned(),
            token: "test-secret-token".to_owned(),
            identity: identity.to_owned(),
            session: session.to_owned(),
            harness: String::new(),
            external: String::new(),
            source: "test".to_owned(),
            lease: String::new(),
            names: false,
            quiet: true,
            warnings: Default::default(),
            pending_warnings: Default::default(),
            page: vec![],
            one_shot: None,
        };
        c.enable_one_shot(Arc::new(Mutex::new(retry::OneShotBudget::with_cancel(
            cfg,
            Arc::new(AtomicBool::new(false)),
        ))));
        c
    }
}

/// Which identity selectors and harness variables this process can see.
#[derive(Debug, Default, PartialEq)]
pub struct Detection {
    /// Where an explicit selector came from, if any.
    pub source: Option<String>,
    /// Harness session variables that are set.
    pub present: Vec<&'static str>,
    /// Extra lines about partly detected harnesses.
    pub notes: Vec<String>,
    /// Native delivery variables missing for the detected harnesses.
    pub delivery_missing: Vec<&'static str>,
}
impl Detection {
    pub fn from(
        identity: Option<&str>,
        session: Option<&str>,
        names: &[String],
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let mut d = Self::default();
        for (harness, key) in HARNESS_KEYS {
            if get(key).is_some() {
                d.present.push(key);
                for var in delivery_keys(harness) {
                    if get(var).is_none() {
                        d.delivery_missing.push(var)
                    }
                }
            }
        }
        d.source = if session.is_some() {
            Some("--session".into())
        } else if identity.is_some() {
            Some("--identity".into())
        } else if let Some(key) = d.present.first() {
            Some((*key).into())
        } else if get("TING_SESSION_ID").is_some() {
            Some("TING_SESSION_ID".into())
        } else if get("TING_IDENTITY").is_some() {
            Some("TING_IDENTITY".into())
        } else {
            None
        };
        if !d.present.contains(&"SPINOR_SESSION_ID")
            && let Some(var) = std::iter::once("SPINOR_SCRATCH")
                .filter(|k| get(k).is_some())
                .map(str::to_owned)
                .chain(names.iter().filter(|n| n.starts_with("SPINOR_")).cloned())
                .next()
        {
            d.notes.push(format!(
                "Spinor detected ({var} is set) but SPINOR_SESSION_ID is not; this Spinor is too old. Update it."
            ))
        }
        if !d.present.contains(&"CLAUDE_CODE_SESSION_ID") && get("CLAUDECODE").is_some() {
            d.notes.push("Claude Code detected (CLAUDECODE is set) but CLAUDE_CODE_SESSION_ID is not. Update it.".into())
        }
        d
    }
    pub fn current(cli: &Cli) -> Self {
        let names: Vec<String> = env::vars_os()
            .filter_map(|(k, _)| k.into_string().ok())
            .collect();
        Self::from(
            cli.identity.as_deref(),
            cli.session.as_deref(),
            &names,
            &env_value,
        )
    }
    pub fn json(&self) -> Value {
        json!({
            "checked": HARNESS_KEYS.map(|(_, k)| k),
            "present": self.present,
            "delivery_missing": self.delivery_missing,
            "notes": self.notes,
        })
    }
    /// Local rendering of the server's no_identity error.
    pub fn explain(&self) -> String {
        if let Some(source) = &self.source {
            return format!(
                "Error: The identity from {source} is not registered (no_identity). Join a ting to register it, or check the value. See skill identity."
            );
        }
        let keys = HARNESS_KEYS.map(|(_, k)| k);
        let mut s = format!(
            "Error: No identity (no_identity). Checked --identity, {}, {}, {}, {}, TING_SESSION_ID, TING_IDENTITY.\n",
            keys[0], keys[1], keys[2], keys[3]
        );
        for note in &self.notes {
            s += note;
            s += "\n"
        }
        s += "Run ting iam --name NAME, or export TING_IDENTITY=agent:NAME. See skill identity.";
        s
    }
}

#[derive(Debug, Clone)]
pub struct HttpError {
    pub code: u16,
    pub kind: String,
    pub details: Value,
    pub msg: String,
    pub method: String,
    pub route: String,
    pub retry_after: Option<Duration>,
    pub recognized: bool,
    pub warnings: Vec<String>,
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&retry::format_http_error(self))
    }
}
impl std::error::Error for HttpError {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remote_requires_tls() {
        assert!(endpoint("http://example.com").is_err());
        assert!(endpoint("http://localhost.example.com").is_err());
        assert!(endpoint("http://127.0.0.1:7744").is_ok());
        assert!(endpoint("https://ting.example.com").is_ok());
        assert!(endpoint("https://u:p@example.com").is_err());
    }
    fn detect(identity: Option<&str>, vars: &[&str]) -> Detection {
        let names: Vec<String> = vars.iter().map(|s| s.to_string()).collect();
        Detection::from(identity, None, &names, &|k| {
            vars.contains(&k).then(|| "x".to_owned())
        })
    }
    #[test]
    fn detection_reports_selectors_and_partial_harnesses() {
        let none = detect(None, &[]);
        assert_eq!(none.source, None);
        assert!(none.notes.is_empty());
        let text = none.explain();
        assert!(text.contains("export TING_IDENTITY") && text.contains("(no_identity)"));
        assert!(!text.contains("HTTP"));
        let spinor = detect(None, &["SPINOR_SCRATCH"]);
        assert!(spinor.explain().contains("too old"));
        assert!(spinor.explain().contains("SPINOR_SESSION_ID is not"));
        assert!(
            detect(None, &["SPINOR_SESSION_ID", "SPINOR_SCRATCH"])
                .notes
                .is_empty()
        );
        assert!(detect(None, &["CLAUDECODE"]).notes[0].contains("CLAUDE_CODE_SESSION_ID"));
        let env = detect(None, &["TING_IDENTITY"]);
        assert_eq!(env.source.as_deref(), Some("TING_IDENTITY"));
        assert!(
            env.explain()
                .contains("from TING_IDENTITY is not registered")
        );
        assert_eq!(
            detect(Some("a"), &["TING_IDENTITY"]).source.as_deref(),
            Some("--identity")
        );
        assert_eq!(
            detect(None, &["CODEX_THREAD_ID"]).present,
            ["CODEX_THREAD_ID"]
        );
        // Harness session and TING_SESSION_ID take precedence over TING_IDENTITY.
        let codex_and_env = detect(None, &["TING_IDENTITY", "CODEX_THREAD_ID"]);
        assert_eq!(codex_and_env.source.as_deref(), Some("CODEX_THREAD_ID"));
        assert!(
            codex_and_env
                .explain()
                .contains("from CODEX_THREAD_ID is not registered")
        );
        let session_and_env = detect(None, &["TING_IDENTITY", "TING_SESSION_ID"]);
        assert_eq!(session_and_env.source.as_deref(), Some("TING_SESSION_ID"));
        assert!(
            session_and_env
                .explain()
                .contains("from TING_SESSION_ID is not registered")
        );
        let spinor = detect(None, &["SPINOR_SESSION_ID"]);
        assert_eq!(spinor.delivery_missing, ["SPINOR_MESSAGING_SOCKET"]);
        assert_eq!(spinor.json()["present"][0], "SPINOR_SESSION_ID");
    }

    fn test_client(base: &str, cfg: retry::OneShotConfig, cancel: Arc<AtomicBool>) -> Client {
        let mut c = Client {
            http: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(2))
                .build(),
            keys: None,
            manual: false,
            base: base.to_owned(),
            token: "test-secret-token".to_owned(),
            identity: "agent:test".to_owned(),
            session: String::new(),
            harness: String::new(),
            external: String::new(),
            source: "test".to_owned(),
            lease: String::new(),
            names: false,
            quiet: true,
            warnings: Default::default(),
            pending_warnings: Default::default(),
            page: vec![],
            one_shot: None,
        };
        c.enable_one_shot(Arc::new(Mutex::new(retry::OneShotBudget::with_cancel(
            cfg, cancel,
        ))));
        c
    }

    fn fast_cfg(budget_ms: u64) -> retry::OneShotConfig {
        retry::OneShotConfig {
            total_budget: Duration::from_millis(budget_ms),
            initial_backoff: Duration::from_millis(25),
            max_backoff: Duration::from_millis(100),
            json_timeout: Duration::from_millis(budget_ms),
            probe_timeout: Duration::from_millis(budget_ms),
            dial_timeout: Duration::from_millis(500),
            sleep_granularity: Duration::from_millis(10),
        }
    }

    enum StubAction {
        Respond(&'static str),
        DropAfterRead,
        Hang(Duration),
    }

    fn spawn_stub(
        actions: Vec<StubAction>,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handle = thread::spawn(move || {
            for action in actions {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header_end = end + 4;
                        let headers = String::from_utf8_lossy(&req_buf[..end]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if req_buf.len() >= header_end + content_len {
                            break;
                        }
                    }
                }
                hits_clone.fetch_add(1, Ordering::SeqCst);
                match action {
                    StubAction::Respond(raw) => {
                        let _ = stream.write_all(raw.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                        let _ = stream.read(&mut chunk);
                    }
                    StubAction::DropAfterRead => {
                        drop(stream);
                    }
                    StubAction::Hang(dur) => {
                        thread::sleep(dur);
                        drop(stream);
                    }
                }
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[test]
    fn proven_pre_send_writes_never_repeat_on_ambiguous_or_pooled_drop() {
        let cancel = Arc::new(AtomicBool::new(false));
        for (method, path, op) in [
            ("POST", "tings", "create ting"),
            ("POST", "admin/tokens", "mint token"),
            ("POST", "admin/tokens/revoke-all", "revoke all tokens"),
            ("PUT", "tings/t-1/join", "join ting"),
            ("PATCH", "tings/t-1", "update ting"),
            ("POST", "tings/t-1/automation", "automation test --apply"),
        ] {
            // Prime with a keep-alive GET first, then drop the write after reading it.
            // Unpooled one-shot agents must never silently resend via a recycled socket.
            let (base, hits, handle) = spawn_stub(vec![
                StubAction::Respond(
                    "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: 12\r\n\r\n{\"items\":[]}",
                ),
                StubAction::DropAfterRead,
            ]);
            let c = test_client(&base, fast_cfg(2000), Arc::clone(&cancel));
            assert!(c.call_read("GET", "tings", Value::Null).is_ok());
            let err = c
                .call_write(
                    method,
                    path,
                    Some("{}"),
                    None,
                    retry::ReplayClass::ProvenPreSendOnly,
                    op,
                    "Check state.",
                    retry::ResponseValidation::default(),
                )
                .unwrap_err();
            assert!(
                err.downcast_ref::<retry::OutcomeUnknown>().is_some(),
                "{op}: expected OutcomeUnknown, got {err:#}"
            );
            assert!(err.to_string().contains("Outcome unknown"));
            assert_eq!(
                hits.load(Ordering::SeqCst),
                2,
                "{op}: expected 1 GET + 1 POST only"
            );
            handle.join().unwrap();
        }
    }

    #[test]
    fn proven_pre_send_retries_true_connection_refusal_until_server_starts() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // Grab a free port, close it so initial attempts hit ECONNREFUSED, then bind it.
        let probe_sock = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe_sock.local_addr().unwrap();
        drop(probe_sock);

        let server = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            let listener = TcpListener::bind(addr).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") && req_buf.ends_with(b"}") {
                    break;
                }
            }
            let body = r#"{"id":"t-recovered","title":"Ok","state":"live"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
            thread::sleep(Duration::from_millis(20));
        });

        let cancel = Arc::new(AtomicBool::new(false));
        let c = test_client(&format!("http://{addr}"), fast_cfg(3000), cancel);
        let v = c
            .call_write(
                "POST",
                "tings",
                Some(r#"{"title":"Ok"}"#),
                None,
                retry::ReplayClass::ProvenPreSendOnly,
                "create ting",
                "Check with ting list.",
                retry::ResponseValidation::always(&retry::require_ting_record),
            )
            .unwrap();
        assert_eq!(v["id"], "t-recovered");
        server.join().unwrap();
    }

    #[test]
    fn shared_budget_clamps_probe_retry_after_hanging_read_and_warnings() {
        // Attempt 1 (probe): 503 with Retry-After: 0 and intermediate warning
        // Attempt 2 (probe): 200 OK with final warning
        // Attempt 3 (call_read): hangs past remaining budget -> clamped and stops
        let (base, hits, handle) = spawn_stub(vec![
            StubAction::Respond(
                "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nX-Ting-Warning: intermediate-warn\r\nContent-Length: 0\r\n\r\n",
            ),
            StubAction::Respond(
                "HTTP/1.1 200 OK\r\nX-Ting-Warning: final-warn\r\nContent-Type: application/json\r\nContent-Length: 12\r\n\r\n{\"items\":[]}",
            ),
            StubAction::Hang(Duration::from_secs(3)),
        ]);
        let cancel = Arc::new(AtomicBool::new(false));
        let start = Instant::now();
        let c = test_client(&base, fast_cfg(450), cancel);
        c.probe().unwrap();
        let warnings = c.drain_warnings();
        assert_eq!(warnings, vec!["final-warn".to_owned()]);

        let err = c.call_read("GET", "status", Value::Null).unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "hanging read must be clamped by shared budget, took {elapsed:?}"
        );
        assert!(err.to_string().contains("GET /v1/status"));

        // Budget is now exhausted: a further call makes 0 network attempts.
        let before = hits.load(Ordering::SeqCst);
        assert!(c.call_read("GET", "status", Value::Null).is_err());
        assert_eq!(hits.load(Ordering::SeqCst), before);
        handle.join().unwrap();
    }

    #[test]
    fn sticky_uncertainty_across_noop_and_later_refusal_and_cancellation() {
        // 1. KeyedWrite: 502 then 200 without commit receipt -> stays may_have_committed
        let (base, _, h1) = spawn_stub(vec![
            StubAction::Respond("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"),
            StubAction::Respond(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 41\r\n\r\n{\"stdout\":\"hi\",\"stderr\":\"\",\"exit_code\":0}",
            ),
        ]);
        let c = test_client(&base, fast_cfg(2000), Arc::new(AtomicBool::new(false)));
        let fail = c
            .execute_json_with_policy(
                "POST",
                "tings/t-1/exec",
                Some(r#"{"script":"echo hi"}"#),
                Some("req-1"),
                retry::ReplayClass::KeyedWrite,
                None,
                retry::ResponseValidation::both(
                    &retry::require_exec_result,
                    &retry::require_commit_receipt,
                ),
            )
            .unwrap_err();
        assert!(fail.may_have_committed);
        assert!(fail.error.to_string().contains("No commit receipt"));
        h1.join().unwrap();

        // 1b. First-attempt 200 error envelope on send is terminal & may_have_committed (no retry!)
        let (base, hits_1b, h1b) = spawn_stub(vec![StubAction::Respond(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 32\r\n\r\n{\"error\":\"upstream unavailable\"}",
        )]);
        let c = test_client(&base, fast_cfg(2000), Arc::new(AtomicBool::new(false)));
        let fail = c
            .execute_json_with_policy(
                "POST",
                "tings/t-1/messages",
                Some(r#"{"tldr":"hi"}"#),
                Some("req-1b"),
                retry::ReplayClass::KeyedWrite,
                None,
                retry::ResponseValidation::always(&retry::require_send_receipt),
            )
            .unwrap_err();
        assert!(fail.may_have_committed);
        assert_eq!(hits_1b.load(Ordering::SeqCst), 1);
        h1b.join().unwrap();

        // 1c. Clean first-attempt receiptless exec no-op succeeds
        let (base, hits_1c, h1c) = spawn_stub(vec![StubAction::Respond(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 41\r\n\r\n{\"stdout\":\"hi\",\"stderr\":\"\",\"exit_code\":0}",
        )]);
        let c = test_client(&base, fast_cfg(2000), Arc::new(AtomicBool::new(false)));
        let ok = c
            .execute_json_with_policy(
                "POST",
                "tings/t-1/exec",
                Some(r#"{"script":"echo hi"}"#),
                Some("req-1c"),
                retry::ReplayClass::KeyedWrite,
                None,
                retry::ResponseValidation::both(
                    &retry::require_exec_result,
                    &retry::require_commit_receipt,
                ),
            )
            .unwrap();
        assert_eq!(ok["exit_code"], 0);
        assert_eq!(hits_1c.load(Ordering::SeqCst), 1);
        h1c.join().unwrap();

        // 2. KeyedWrite: 502 then 401 unauthorized -> stays may_have_committed, keeps 401 cause
        let (base, _, h2) = spawn_stub(vec![
            StubAction::Respond("HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"),
            StubAction::Respond(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 44\r\n\r\n{\"error\":\"unauthorized\",\"message\":\"revoked\"}",
            ),
        ]);
        let c = test_client(&base, fast_cfg(2000), Arc::new(AtomicBool::new(false)));
        let fail = c
            .execute_json_with_policy(
                "POST",
                "tings/t-1/messages",
                Some(r#"{"tldr":"hi"}"#),
                Some("req-2"),
                retry::ReplayClass::KeyedWrite,
                None,
                retry::ResponseValidation::always(&retry::require_send_receipt),
            )
            .unwrap_err();
        assert!(fail.may_have_committed);
        assert!(fail.error.to_string().contains("HTTP 401"));
        h2.join().unwrap();

        // 3. Cancellation stops retries during backoff without making a second request
        let (base, hits, h3) = spawn_stub(vec![StubAction::Respond(
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 5\r\nContent-Length: 0\r\n\r\n",
        )]);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let c = test_client(&base, fast_cfg(10_000), Arc::clone(&cancel));
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let fail = c
            .execute_json_with_policy(
                "GET",
                "tings",
                None,
                None,
                retry::ReplayClass::SafeRead,
                None,
                retry::ResponseValidation::default(),
            )
            .unwrap_err();
        assert!(fail.cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        h3.join().unwrap();

        // 4. BoundedResolver resolves literal SocketAddr directly and respects cancel
        let cancelled_flag = Arc::new(AtomicBool::new(true));
        let resolver = BoundedResolver {
            timeout: Duration::from_millis(50),
            cancel: cancelled_flag,
        };
        assert_eq!(
            ureq::Resolver::resolve(&resolver, "127.0.0.1:7744")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
        let ok_resolver = BoundedResolver {
            timeout: Duration::from_millis(50),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let addrs = ureq::Resolver::resolve(&ok_resolver, "127.0.0.1:7744").unwrap();
        assert_eq!(addrs.len(), 1);
    }
}
