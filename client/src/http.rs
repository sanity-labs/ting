use super::*;
use std::{env, time::Duration};
use url::Url;

pub struct Client {
    http: ureq::Agent,
    base: String,
    token: String,
    pub session: String,
    pub harness: String,
    pub external: String,
    pub source: String,
    pub lease: String,
    page: Vec<(String, String)>,
}
fn env_value(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}
fn header(s: &str) -> Result<()> {
    ensure!(
        s.bytes().all(|b| b.is_ascii_graphic()),
        "Invalid credential or session selector"
    );
    Ok(())
}
fn endpoint(raw: &str) -> Result<String> {
    let url = Url::parse(raw).context("Invalid NUUM_URL")?;
    let local = match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain("localhost")) => true,
        _ => false,
    };
    ensure!(
        url.scheme() == "https" || (local && url.scheme() == "http"),
        "NUUM_URL requires HTTPS outside loopback"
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
            "NUUM_ADMIN_TOKEN"
        } else {
            "NUUM_TOKEN"
        };
        let token = env_value(token_key).with_context(|| format!("Set {token_key}"))?;
        header(&token)?;
        let base =
            endpoint(&env_value("NUUM_URL").unwrap_or_else(|| "http://127.0.0.1:7744".into()))?;
        let mut page = vec![];
        if let Some(c) = &cli.cursor {
            page.push(("cursor".into(), c.clone()))
        }
        if let Some(n) = cli.limit {
            page.push(("limit".into(), n.to_string()))
        }
        let mut client = Self {
            http: ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(5))
                .timeout(Duration::from_secs(40))
                .build(),
            token,
            base,
            session: String::new(),
            external: String::new(),
            harness: String::new(),
            source: "manual".into(),
            lease: String::new(),
            page,
        };
        if !identity {
            return Ok(client);
        }
        if let Some(session) = &cli.session {
            ensure!(!session.is_empty(), "Empty session handle");
            client.session = session.clone();
            client.source = "--session".into()
        } else {
            for (h, key) in [
                ("claude", "CLAUDE_CODE_SESSION_ID"),
                ("codex", "CODEX_THREAD_ID"),
                ("opencode", "OPENCODE_SESSION_ID"),
            ] {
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
                if let Some(s) = env_value("NUUM_SESSION_ID") {
                    client.session = s;
                    client.source = "NUUM_SESSION_ID".into()
                }
            }
        }
        header(&client.session)?;
        header(&client.external)?;
        Ok(client)
    }
    pub fn call(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        self.request(method, path, &body, None)
    }
    pub fn send(&self, path: &str, body: Value, key: &str) -> Result<Value> {
        self.request("POST", path, &body, Some(key))
    }
    fn request(&self, method: &str, path: &str, body: &Value, key: Option<&str>) -> Result<Value> {
        let mut req = self
            .http
            .request(method, &format!("{}/v1/{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token));
        for (name, value) in [
            ("X-Nuum-Session", &self.session),
            ("X-Nuum-Harness", &self.harness),
            ("X-Nuum-External", &self.external),
            ("X-Nuum-Lease", &self.lease),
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
        let result = if body.is_null() {
            req.call()
        } else {
            req.send_json(body)
        };
        match result {
            Ok(response) => {
                ensure!(
                    (200..300).contains(&response.status()),
                    "Unexpected response (HTTP {})",
                    response.status()
                );
                Ok(serde_json::from_reader(response.into_reader())?)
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
                        "Connection timed out. Check NUUM_URL and network access."
                    }
                    _ if error.kind() == ureq::ErrorKind::Dns => {
                        "Host lookup failed. Check the hostname in NUUM_URL."
                    }
                    _ => "Check NUUM_URL and make sure nuumd is running.",
                };
                bail!("Cannot reach Nuum at {}. {hint}", self.base)
            }
        }
    }
}

#[derive(Debug)]
pub struct HttpError {
    pub code: u16,
    pub kind: String,
    msg: String,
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
        assert!(endpoint("https://nuum.example.com").is_ok());
        assert!(endpoint("https://u:p@example.com").is_err());
    }
}
