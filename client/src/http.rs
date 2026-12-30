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
pub const HARNESS_SESSION_VARS: &[(&str, &str)] = &[
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
    ("opencode", "OPENCODE_SESSION_ID"),
    ("spinor", "SPINOR_SESSION_ID"),
];

/// Returns `true` when any known agent harness session variable is present.
pub fn in_agent_session() -> bool {
    HARNESS_SESSION_VARS
        .iter()
        .any(|(_, key)| env_value(key).is_some())
}

fn env_value(key: &str) -> Option<String> {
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
    pub fn new(cli: &Cli, admin: bool, identity: bool) -> Result<Self> {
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
        if admin || matches!(cli.cmd, Some(Cmd::Restricted(_))) {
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
            for &(h, key) in HARNESS_SESSION_VARS {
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
                ensure!(cli.harness.is_none(), "Selected harness has no session ID");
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
        if provision && auto && client.identity.is_empty() && client.session.is_empty() {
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
        Self {
            http: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(90))
                .timeout_write(Duration::from_secs(90))
                .build(),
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
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        key: Option<&str>,
    ) -> Result<Value> {
        let mut req = self.raw(method, path, key).timeout(Duration::from_secs(40));
        if self.names {
            req = req.set("X-Ting-Names", "true");
        }
        let req = self.signed(req, Some(body.unwrap_or_default().as_bytes()))?;
        let result = match body {
            Some(json) => req
                .set("Content-Type", "application/json")
                .send_string(json),
            None => req.call(),
        };
        let mut result: Value = serde_json::from_reader(self.response(result)?.into_reader())?;
        if self.manual && result["joined"].is_array() {
            result["identity"] = json!(self.identity);
            result["session"] = json!(self.identity);
        }
        if self.names {
            ting_skills::intelligible(&mut result);
        }
        Ok(result)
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
    pub fn response(
        &self,
        result: std::result::Result<ureq::Response, ureq::Error>,
    ) -> Result<ureq::Response> {
        if let Ok(response) | Err(ureq::Error::Status(_, response)) = &result {
            for warning in response.all("X-Ting-Warning") {
                if self.warnings.borrow_mut().insert(warning.to_owned()) {
                    let clean = ting_skills::escape(warning);
                    if self.quiet {
                        self.pending_warnings.borrow_mut().push(clean);
                    } else {
                        eprintln!("Warning: {clean}");
                    }
                }
            }
        }
        match result {
            Ok(response) => {
                ensure!(
                    (200..300).contains(&response.status()),
                    "Unexpected response (HTTP {})",
                    response.status()
                );
                Ok(response)
            }
            Err(ureq::Error::Status(code, response)) => {
                let v = response.into_json::<Value>().unwrap_or_default();
                let msg = if code == 413 {
                    "Request too large".to_owned()
                } else {
                    safe(&v["message"])
                };
                Err(HttpError {
                    code,
                    kind: text(&v["error"]).into(),
                    details: v,
                    msg,
                }
                .into())
            }
            Err(ureq::Error::Transport(error)) => {
                use std::error::Error;
                let cause = error.source().and_then(|e| e.downcast_ref::<io::Error>());
                let hint = match cause.map(io::Error::kind) {
                    Some(io::ErrorKind::PermissionDenied) => {
                        "Network access denied. Check your sandbox or firewall permissions."
                    }
                    Some(io::ErrorKind::TimedOut) => {
                        "Connection timed out. Check TING_URL and network access."
                    }
                    _ if error.kind() == ureq::ErrorKind::Dns => {
                        "Host lookup failed. Check the hostname in TING_URL."
                    }
                    _ => "Check TING_URL and make sure tingd is running.",
                };
                bail!("Cannot reach Ting at {}. {hint}", self.base)
            }
        }
    }
}

#[derive(Debug)]
pub struct HttpError {
    pub code: u16,
    pub kind: String,
    pub details: Value,
    pub msg: String,
}
impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {} {} {}", self.code, self.kind, self.msg)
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
}
