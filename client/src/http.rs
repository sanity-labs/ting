use super::*;
use std::{env, time::Duration};
use url::Url;

pub struct Client {
    http: ureq::Agent,
    keys: Option<std::sync::Arc<keys::Keys>>,
    manual: bool,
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
            | Cmd::Feed {
                action: None,
                page: options,
                ..
            }
            | Cmd::Feed {
                action: Some(FeedAction::Subscriptions { page: options, .. }),
                ..
            }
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
                        Cmd::Feed { .. }
                            | Cmd::Read { .. }
                            | Cmd::Messages { .. }
                            | Cmd::Resource(_)
                            | Cmd::Send { .. }
                            | Cmd::Cp { .. }
                    )
                ),
            page,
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
    pub fn drain_warnings(&self) -> Vec<String> {
        std::mem::take(&mut *self.pending_warnings.borrow_mut())
    }
    pub fn has_identity(&self) -> bool {
        !self.identity.is_empty() || !self.session.is_empty()
    }
    /// Check that the server answers and accepts the token, without involving
    /// any actor. A restricted token can always list the tings it may see.
    pub fn probe(&self) -> Result<()> {
        let result = self
            .http
            .request("GET", &format!("{}/v1/tings", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
            .query("limit", "1")
            .timeout(Duration::from_secs(10))
            .call();
        match self.check_response("GET", "tings", result) {
            Ok((response, warnings)) => {
                let v: Value = serde_json::from_reader(response.into_reader()).unwrap_or_default();
                ensure!(
                    v["items"].is_array(),
                    "Unexpected response from {}. Is this a Ting server?",
                    self.base
                );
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
            Err(e) => {
                self.emit_warnings(e.warnings());
                Err(e.into_anyhow())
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
    pub fn call(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let body = (!body.is_null()).then(|| body.to_string());
        self.request(method, path, body.as_deref(), None)
    }
    pub fn close_iam(&self, body: Value) -> Result<Value> {
        let receipt = self.call("POST", "iam/close", body)?;
        ensure!(
            receipt["closed_ms"].is_i64() && receipt["actor_id"].is_string(),
            "Invalid closure receipt"
        );
        if let Some(keys) = &self.keys {
            keys.retire().context(
                "IAM closed, but failed to remove its local keys. Retry ting iam close.",
            )?;
        }
        Ok(receipt)
    }
    pub fn send(&self, path: &str, body: Value, key: &str) -> Result<Value> {
        self.request("POST", path, Some(&body.to_string()), Some(key))
    }
    pub fn restrict(&self, manifest: &str) -> Result<Value> {
        self.request("POST", "tokens/restrict", Some(manifest), None)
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
        let route = retry::safe_route(path);
        let mut req = self.raw(method, path, key).timeout(timeout);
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
        let mut result: Value = serde_json::from_reader(response.into_reader()).map_err(|err| {
            let (kind, message) = retry::classify_json_error(&err);
            retry::ExchangeError::Response {
                kind,
                method: method.to_owned(),
                route: route.clone(),
                message,
            }
        })?;
        self.emit_warnings(&warnings);
        if self.manual && result["joined"].is_array() {
            result["identity"] = json!(self.identity);
            result["session"] = json!(self.identity);
        }
        if self.names {
            ting_skills::intelligible(&mut result);
        }
        Ok(result)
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
    pub fn raw(&self, method: &str, path: &str, key: Option<&str>) -> ureq::Request {
        let path = path.strip_suffix('?').unwrap_or(path);
        let mut req = self
            .http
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
                let v = response.into_json::<Value>().unwrap_or(Value::Null);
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
}
