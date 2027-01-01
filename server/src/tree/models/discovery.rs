//! Optional, metadata-only provider probes. Keep transport responses bounded
//! even when a gateway ignores a page parameter or omits Content-Length.
use super::*;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGES: usize = 32;
const MAX_ROWS: usize = 10_000;
type Fetched<T> = std::result::Result<T, &'static str>;

#[derive(Default)]
pub(super) struct Discovery {
    snapshot: Mutex<Arc<Snapshot>>,
    fetching: Mutex<()>,
}

#[derive(Default)]
pub(super) struct Snapshot {
    pub models: Map<String, Metadata>,
    pub updated_ms: Option<i64>,
    pub error: Option<&'static str>,
    pub attempted_ms: Option<i64>,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Metadata {
    pub context_length: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub tools: Option<bool>,
    pub image: Option<bool>,
    pub decision: Option<bool>,
}

impl Discovery {
    pub fn snapshot(&self) -> Result<Arc<Snapshot>> {
        Ok(self.snapshot.lock().map_err(|_| unavailable())?.clone())
    }
}

impl Provider {
    // Called only on an admitted blocking worker. No database guard or tree
    // snapshot is held across a network request. Other readers keep using
    // the previous snapshot while a refresh is in flight.
    pub(super) fn refresh(&self, catalogue: &Catalogue) -> Result {
        if !self.supports_listing() {
            return Err(invalid("Listing disabled for this provider"));
        }
        if !self.ready() {
            return Err(invalid("Provider credential missing"));
        }
        let previous = self.discovery.snapshot()?;
        let _permit = catalogue
            .listings
            .try_acquire()
            .map_err(|_| Error(429, "busy", "Model discovery busy. Retry shortly.".into()))?;
        let _guard = self.discovery.fetching.lock().map_err(|_| unavailable())?;
        let current = self.discovery.snapshot()?;
        if Arc::ptr_eq(&current, &previous) {
            let result = tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout(Duration::from_secs(6), self.fetch())
                    .await
                    .unwrap_or(Err("Listing timed out"))
            });
            let at = now();
            let snapshot = match result {
                Ok(models) => Snapshot {
                    models,
                    updated_ms: Some(at),
                    attempted_ms: Some(at),
                    error: None,
                },
                Err(error) => Snapshot {
                    models: current.models.clone(),
                    updated_ms: current.updated_ms,
                    attempted_ms: Some(at),
                    error: Some(error),
                },
            };
            *self.discovery.snapshot.lock().map_err(|_| unavailable())? = Arc::new(snapshot);
        }
        let snapshot = self.discovery.snapshot()?;
        if let Some(error) = snapshot.error {
            return Err(Error(
                502,
                "model_listing",
                format!("{error}. Cached data, if present, is stale."),
            ));
        }
        Ok(json!({"updated_ms":snapshot.updated_ms}))
    }

    async fn fetch(&self) -> Fetched<Map<String, Metadata>> {
        // A restricted projection of catalogue fields is sufficient. Use the
        // raw listing route to request Decision models separately and keep
        // hard body, page and redirect bounds on custom OpenAI gateways too.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| "Cannot initialize listing client")?;
        let mut remaining = MAX_BYTES;
        let mut models = Map::new();
        let mut seen = Set::new();
        let anthropic = self.config.family == "anthropic";
        let router = self.config.family == "openrouter";
        let mut after = None;
        let mut decisions = false;
        for _ in 0..MAX_PAGES {
            let mut request = http.get(format!("{}/models", self.url));
            if anthropic {
                request = request
                    .header("anthropic-version", "2023-06-01")
                    .query(&[("limit", "100")]);
                if let Some(cursor) = &after {
                    request = request.query(&[("after_id", cursor)])
                }
            }
            if decisions {
                request = request.query(&[("output_modalities", "decisions")])
            }
            if let Some(key) = &self.key {
                request = if anthropic {
                    request.header("x-api-key", key)
                } else {
                    request.bearer_auth(key)
                };
            }
            let mut response = request.send().await.map_err(|_| "Provider unreachable")?;
            if !response.status().is_success() {
                return Err(match response.status().as_u16() {
                    401 | 403 => "Provider denied listing",
                    404 | 405 => "Provider does not support listing",
                    429 => "Provider rate limited listing",
                    _ => "Provider listing failed",
                });
            }
            let mut body = vec![];
            while let Some(bytes) = response
                .chunk()
                .await
                .map_err(|_| "Incomplete provider listing")?
            {
                remaining = remaining
                    .checked_sub(bytes.len())
                    .ok_or("Provider listing too large")?;
                body.extend_from_slice(&bytes);
            }
            let page: Value =
                serde_json::from_slice(&body).map_err(|_| "Invalid provider listing")?;
            let rows = page["data"].as_array().ok_or("Invalid provider listing")?;
            for row in rows {
                let id = row["id"]
                    .as_str()
                    .filter(|id| model_id(id))
                    .ok_or("Invalid model ID in listing")?;
                if self.key.as_ref().is_some_and(|key| id.contains(key)) {
                    return Err("Invalid model ID in listing");
                }
                if self.config.expose_discovered || self.config.models.contains_key(id) {
                    let record = models
                        .entry(id.to_owned())
                        .or_insert_with(Metadata::default);
                    record.update(row, decisions);
                    if models.len() > MAX_ROWS {
                        return Err("Too many advertised models");
                    }
                }
            }
            if page["has_more"] == true {
                let cursor = page["last_id"]
                    .as_str()
                    .filter(|s| model_id(s))
                    .ok_or("Missing listing cursor")?;
                if !anthropic || !seen.insert(cursor.to_owned()) {
                    return Err("Unexpected listing cursor");
                }
                after = Some(cursor.to_owned());
            } else if router && !decisions {
                decisions = true;
            } else {
                return Ok(models);
            }
        }
        Err("Too many listing pages")
    }
}

impl Metadata {
    fn update(&mut self, row: &Value, decisions: bool) {
        let caps = &row["capabilities"];
        let list = |v: &Value, name: &str| v.as_array().map(|a| a.iter().any(|x| x == name));
        self.context_length = row["context_length"]
            .as_u64()
            .or_else(|| row["max_input_tokens"].as_u64())
            .or(self.context_length);
        self.max_output_tokens = row["max_output_tokens"]
            .as_u64()
            .or_else(|| row["top_provider"]["max_completion_tokens"].as_u64())
            .or(self.max_output_tokens);
        self.tools = caps["tools"]
            .as_bool()
            .or_else(|| list(&row["supported_parameters"], "tools"))
            .or(self.tools);
        self.image = caps["vision"]
            .as_bool()
            .or_else(|| caps["image_input"]["supported"].as_bool())
            .or_else(|| list(&row["architecture"]["input_modalities"], "image"))
            .or(self.image);
        self.decision = if decisions {
            Some(true)
        } else {
            caps["systemone"]
                .as_bool()
                .or_else(|| list(&row["architecture"]["output_modalities"], "decisions"))
                .or(self.decision)
        };
    }
}
