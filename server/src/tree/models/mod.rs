//! The server owns credentials and provider endpoints. A ting can only
//! order routes already allowed by the host. Discovery never grants access.
use super::*;
use serde::{Deserialize, Serialize};

pub(crate) mod chat;
mod discovery;
mod inspect;
use discovery::Discovery;
pub(crate) use inspect::request;

const ROLES: &str = "/.config/models.toml";
const DECISIONS: &[&str] = &["binary", "choice", "score", "box"];
const CAPABILITIES: &[&str] = &["tools", "binary", "choice", "score", "box", "image"];

#[derive(Clone)]
pub(crate) struct Catalogue {
    providers: Arc<Map<String, Provider>>,
    // Network waits in the blocking API must never occupy all dispatch slots.
    listings: Arc<Semaphore>,
}
impl Default for Catalogue {
    fn default() -> Self {
        Self {
            providers: Default::default(),
            listings: Arc::new(Semaphore::new(4)),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostFile {
    version: u32,
    providers: Map<String, Config>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    family: String,
    base_url: Option<String>,
    base_url_env: Option<String>,
    credential_env: Option<String>,
    #[serde(default)]
    anonymous: bool,
    tings: Option<Set<String>>,
    #[serde(default)]
    expose_discovered: bool,
    list_models: Option<bool>,
    #[serde(default)]
    models: Map<String, Model>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    protocol: String,
    #[serde(default)]
    capabilities: Set<String>,
    context_length: Option<u64>,
    max_output_tokens: Option<u64>,
    // Omission must preserve existing route fingerprints and approvals.
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_after_tokens: Option<u64>,
}

pub(crate) const DEFAULT_CONTEXT_LENGTH: u64 = 32_000;

// Return the usable threshold, independent of cumulative usage. The host
// may request earlier compaction but cannot spend the model's reply budget.
pub(crate) fn compact_after_tokens(
    window: u64,
    output: Option<u64>,
    requested: Option<u64>,
) -> u64 {
    let reserve = rig_memory::CompactionSettings::default()
        .reserve_tokens
        .min(window / 4)
        .max(output.filter(|&n| n < window).unwrap_or(0));
    let default = if window >= 1_000_000 { 400_000 } else { window };
    requested.unwrap_or(default).min(window - reserve)
}

impl Model {
    fn compact_after_tokens(&self) -> u64 {
        compact_after_tokens(
            self.context_length.unwrap_or(DEFAULT_CONTEXT_LENGTH),
            self.max_output_tokens,
            self.compact_after_tokens,
        )
    }
}

struct Provider {
    config: Config,
    url: String,
    key: Option<String>,
    discovery: Discovery,
}
impl Provider {
    fn ready(&self) -> bool {
        self.config.anonymous || self.key.is_some()
    }
    fn visible(&self, ting: &str) -> bool {
        self.config.tings.as_ref().is_none_or(|t| t.contains(ting))
    }
    fn supports_listing(&self) -> bool {
        self.config.list_models.unwrap_or(true)
    }
}

fn slug(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn model_id(s: &str) -> bool {
    (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()) && !s.contains("://")
}

fn endpoint(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw).ok()?;
    let host = url.host_str()?;
    let local = host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    ((url.scheme() == "https" || (local && url.scheme() == "http"))
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.as_str().trim_end_matches('/').to_owned())
}

impl Config {
    fn activate(self) -> anyhow::Result<Provider> {
        use anyhow::{Context, ensure};
        let default = match self.family.as_str() {
            "openai" => Some("https://api.openai.com/v1"),
            "anthropic" => Some("https://api.anthropic.com/v1"),
            "openrouter" => Some("https://openrouter.ai/api/v1"),
            "openai-compatible" => None,
            _ => anyhow::bail!("Unknown provider family"),
        };
        ensure!(
            self.tings.iter().flatten().all(|t| valid(t, "t-", 5)),
            "Expected stable ting IDs"
        );
        ensure!(
            self.base_url.is_none() || self.base_url_env.is_none(),
            "Choose base_url or base_url_env"
        );
        ensure!(
            self.anonymous != self.credential_env.is_some(),
            "Choose credential_env or anonymous=true"
        );
        let env = |name: &str| -> anyhow::Result<Option<String>> {
            ensure!(slug(name), "Invalid environment variable name");
            Ok(std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        };
        let raw = match &self.base_url_env {
            Some(name) => env(name)?,
            None => self.base_url.clone().or_else(|| default.map(str::to_owned)),
        };
        let url = raw.as_deref().and_then(endpoint).context("Expected an HTTPS API base URL or loopback HTTP URL without credentials, query or fragment")?;
        let key = self
            .credential_env
            .as_deref()
            .map(env)
            .transpose()?
            .flatten();
        ensure!(
            key.iter().all(|s| s.bytes().all(|b| b.is_ascii_graphic())),
            "Invalid credential format"
        );
        for (id, m) in &self.models {
            ensure!(model_id(id), "Invalid model ID");
            let typed = match m.protocol.as_str() {
                "systemone" | "decisions" => true,
                "anthropic" | "openai-chat" | "openai-responses" => false,
                _ => anyhow::bail!("Unknown model protocol"),
            };
            ensure!(
                m.capabilities
                    .iter()
                    .all(|c| CAPABILITIES.contains(&c.as_str())
                        && (c == "image" || typed == DECISIONS.contains(&c.as_str()))),
                "Unsupported capability for this protocol"
            );
            ensure!(
                m.context_length != Some(0)
                    && m.max_output_tokens != Some(0)
                    && m.compact_after_tokens != Some(0),
                "Expected positive token limits"
            );
        }
        Ok(Provider {
            config: self,
            url,
            key,
            discovery: Default::default(),
        })
    }
}

impl Catalogue {
    pub(crate) fn load(path: Option<PathBuf>) -> anyhow::Result<Self> {
        use anyhow::Context;
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let source = fs::read_to_string(path).context("Cannot read host models file")?;
        // TOML errors may echo full lines, including configuration secrets.
        let file: HostFile = toml::from_str(&source).map_err(|e| {
            anyhow::anyhow!(
                "Invalid host models TOML at byte {}. See tingd skill providers.",
                e.span().map_or(0, |r| r.start)
            )
        })?;
        anyhow::ensure!(file.version == 1, "Expected model configuration version 1");
        let mut providers = Map::new();
        for (name, config) in file.providers {
            anyhow::ensure!(slug(&name), "Expected a provider name");
            let p = config
                .activate()
                .with_context(|| format!("Invalid model provider {name}"))?;
            providers.insert(name, p);
        }
        Ok(Self {
            providers: Arc::new(providers),
            ..Default::default()
        })
    }
    fn provider(&self, ting: &str, name: &str) -> Option<&Provider> {
        self.providers.get(name).filter(|p| p.visible(ting))
    }
}

// Keep the validated declarations independent of provider health. Saving a
// role must work when an optional connection is temporarily unavailable.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleFile {
    version: u32,
    roles: Map<String, Role>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Role {
    description: String,
    routes: Vec<Candidate>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    provider: String,
    model: String,
}

fn parse_roles(source: &str) -> Result<Map<String, Role>> {
    let file: RoleFile = toml::from_str(source).map_err(|e| {
        invalid(format!(
            "{ROLES}: invalid model roles at byte {}. See ting skill models.",
            e.span().map_or(0, |r| r.start)
        ))
    })?;
    if file.version != 1 {
        return Err(invalid(format!("{ROLES}: expected version 1")));
    }
    for (name, r) in &file.roles {
        if !slug(name) || r.routes.is_empty() {
            return Err(invalid(format!(
                "{ROLES}: expected a named role with at least one route"
            )));
        }
        check_text(&r.description, 500, "Role description")?;
        let mut pairs = Set::new();
        for c in &r.routes {
            if !slug(&c.provider) || !model_id(&c.model) || !pairs.insert((&c.provider, &c.model)) {
                return Err(invalid(format!(
                    "{ROLES}: invalid or repeated provider/model pair in {name}"
                )));
            }
        }
    }
    Ok(file.roles)
}

impl Tree {
    pub(super) fn validate_model_roles(&self) -> Result<()> {
        let Some(Some(n)) = self.staged.get(ROLES) else {
            return Ok(());
        };
        let bytes =
            self.file(n)?.inline().map(str::to_owned).ok_or_else(|| {
                invalid(format!("{ROLES}: expected a text file up to {FILE} bytes"))
            })?;
        for (name, r) in parse_roles(&bytes)? {
            if r.routes
                .iter()
                .any(|c| c.lookup(&self.app.models, &self.ting).is_none())
            {
                return Err(invalid(format!(
                    "{ROLES}: unknown or inaccessible provider/model in {name}. See ting models."
                )));
            }
        }
        Ok(())
    }
}
fn roles(db: &Connection) -> Result<(Option<i64>, Map<String, Role>)> {
    let row:Option<(i64,Option<String>)>=db.query_row(
        "SELECT r.content_rev,v.content FROM resources r LEFT JOIN versions v ON v.id=r.id AND v.revision=r.content_rev WHERE r.path=? AND r.content_rev IS NOT NULL",
        [ROLES],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    match row {
        None => Ok((None, Map::new())),
        Some((rev, Some(source))) => Ok((Some(rev), parse_roles(&source)?)),
        _ => Err(invalid(format!(
            "{ROLES}: expected text up to {FILE} bytes"
        ))),
    }
}
impl Candidate {
    fn lookup<'a>(&self, cfg: &'a Catalogue, ting: &str) -> Option<(&'a Provider, &'a Model)> {
        let provider = cfg.provider(ting, &self.provider)?;
        Some((provider, provider.config.models.get(&self.model)?))
    }
    fn eligible<'a>(
        &self,
        cfg: &'a Catalogue,
        ting: &str,
        requires: &[&str],
    ) -> std::result::Result<(&'a Provider, &'a Model), &'static str> {
        let (p, m) = self
            .lookup(cfg, ting)
            .ok_or("Unknown or inaccessible model")?;
        if !p.ready() {
            return Err("Credential missing");
        }
        if !supports(&m.capabilities, requires) {
            return Err("Capability not declared");
        }
        Ok((p, m))
    }
}
fn supports(caps: &Set<String>, requires: &[&str]) -> bool {
    requires.iter().all(|want| match *want {
        "decision" => DECISIONS.iter().any(|c| caps.contains(*c)),
        c => caps.contains(c),
    })
}

// Route intentionally implements neither Debug nor Serialize. Provider
// credentials and endpoints must not escape into run history or responses.
pub(crate) struct Route {
    pub provider: String,
    pub model: String,
    pub family: String,
    pub protocol: String,
    pub base_url: String,
    pub key: Option<String>,
    pub context_length: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub compact_after_tokens: u64,
    pub fingerprint: String,
}
fn route_id(c: &Candidate, p: &Provider, m: &Model) -> String {
    hex(&hash(&json!([c, p.config.family, p.url, m]).to_string()))
}

pub(super) fn destinations(db: &Connection, names: &Value) -> Result {
    let mut out = json!({});
    if let Some(names) = names.as_object() {
        let (_, roles) = roles(db)?;
        for name in names.keys() {
            out[name] = json!(roles.get(name).ok_or_else(missing)?);
        }
    }
    Ok(out)
}

pub(crate) fn fingerprint(app: &App, db: &Connection, ting: &str, role: &str) -> Result<String> {
    let (_, roles) = roles(db)?;
    let role = roles
        .get(role)
        .ok_or_else(|| invalid("Unknown model role"))?;
    let ids = role
        .routes
        .iter()
        .map(|c| {
            let (p, m) = c
                .lookup(&app.models, ting)
                .ok_or_else(|| invalid("Unknown or inaccessible model"))?;
            Ok(route_id(c, p, m))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(hex(&hash(&json!([role, ids]).to_string())))
}

pub(crate) fn resolve(
    app: &App,
    db: &Connection,
    ting: &str,
    role: &str,
    requires: &[&str],
) -> Result<Vec<Route>> {
    let (_, roles) = roles(db)?;
    let role = roles
        .get(role)
        .ok_or_else(|| invalid("Unknown model role"))?;
    let mut routes = vec![];
    for c in &role.routes {
        if let Ok((p, m)) = c.eligible(&app.models, ting, requires) {
            routes.push(Route {
                provider: c.provider.clone(),
                model: c.model.clone(),
                family: p.config.family.clone(),
                protocol: m.protocol.clone(),
                base_url: p.url.clone(),
                key: p.key.clone(),
                context_length: m.context_length,
                max_output_tokens: m.max_output_tokens,
                compact_after_tokens: m.compact_after_tokens(),
                fingerprint: route_id(c, p, m),
            });
        }
    }
    if routes.is_empty() {
        return Err(invalid("No eligible route. See ting models explain."));
    }
    Ok(routes)
}
