use super::*;
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, Method, Uri},
};
use std::collections::{BTreeMap, HashMap};
use tokio::{
    sync::Notify,
    time::{Instant, timeout_at},
};

// Only pending long polls need registrations. One permit coalesces a burst,
// including a send racing the initial check. Dropping a cancelled HTTP
// request unregisters the wait for that actor.
#[derive(Clone, Default)]
pub struct Waits(Arc<Mutex<HashMap<String, Vec<Arc<Notify>>>>>);
struct Wait {
    waits: Waits,
    actor: String,
    signal: Arc<Notify>,
}
impl Waits {
    fn listen(&self, actor: &str) -> Result<Wait> {
        let signal = Arc::new(Notify::new());
        let mut map = self.0.lock().map_err(|_| unavailable())?;
        map.entry(actor.into()).or_default().push(signal.clone());
        Ok(Wait {
            waits: self.clone(),
            actor: actor.into(),
            signal,
        })
    }
    pub fn wake(&self, key: &str) {
        if let Ok(map) = self.0.lock()
            && let Some(list) = map.get(key)
        {
            for signal in list {
                signal.notify_one()
            }
        }
    }
    pub fn all(&self) {
        if let Ok(map) = self.0.lock() {
            for signal in map.values().flatten() {
                signal.notify_one()
            }
        }
    }
}
impl Drop for Wait {
    fn drop(&mut self) {
        if let Ok(mut map) = self.waits.0.lock()
            && let Some(list) = map.get_mut(&self.actor)
        {
            list.retain(|s| !Arc::ptr_eq(s, &self.signal));
            if list.is_empty() {
                map.remove(&self.actor);
            }
        }
    }
}

#[derive(Clone)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub token: String,
    pub proof: Option<Arc<identity::Proof>>,
    pub auth: restricted::Grant,
    pub identity: String,
    pub session: String,
    pub lease: String,
    pub key: String,
    pub if_match: Option<String>,
    pub if_none_match: Option<String>,
    pub digest: Option<String>,
    pub body: Value,
    pub(crate) query: BTreeMap<String, String>,
    pub(crate) query_pairs: Vec<(String, String)>,
}
impl Call {
    #[cfg(test)]
    pub fn test(app: &App) -> Self {
        Self {
            method: String::new(),
            path: String::new(),
            token: String::new(),
            proof: None,
            auth: restricted::Grant::parse(app, "", false).unwrap(),
            identity: String::new(),
            session: String::new(),
            lease: String::new(),
            key: String::new(),
            if_match: None,
            if_none_match: None,
            digest: None,
            body: json!({}),
            query: BTreeMap::new(),
            query_pairs: Vec::new(),
        }
    }
    pub fn param(&self, k: &str) -> Option<&str> {
        self.query.get(k).map(String::as_str)
    }
    pub fn limit(&self) -> Result<usize> {
        self.param("limit")
            .unwrap_or("100")
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=500).contains(n))
            .ok_or_else(|| invalid("Limit must be 1–500"))
    }
    pub fn page(&self, scope: &str, items: Vec<Value>) -> Result {
        let limit = self.limit()?;
        let mut filters = self.query.clone();
        filters.remove("cursor");
        filters.remove("limit");
        let signature =
            |n: usize| hex(&hash(&json!([scope, self.path, filters, n]).to_string())[..12]);
        let start = if let Some(c) = self.param("cursor") {
            let (raw, tag) = c.split_once('.').ok_or_else(|| invalid("Invalid cursor"))?;
            let n = raw.parse().map_err(|_| invalid("Invalid cursor"))?;
            if signature(n) != tag {
                return Err(invalid("Stale or mismatched cursor"));
            }
            n
        } else {
            0
        };
        let end = start.saturating_add(limit);
        let next = (end < items.len()).then(|| format!("{end}.{}", signature(end)));
        Ok(
            json!({"items":items.into_iter().skip(start).take(limit).collect::<Vec<_>>(),"next":next}),
        )
    }
}

pub async fn handle(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(query_pairs): Query<Vec<(String, String)>>,
    bytes: Bytes,
) -> Result<Response> {
    let names = headers.get("x-ting-names").is_some_and(|v| v == "true");
    let query: BTreeMap<String, String> = query_pairs.iter().cloned().collect();
    let mut req = parse(&app, method, uri, headers, query, &bytes)?;
    req.query_pairs = query_pairs;
    // Queue manual shells before they can occupy all HTTP dispatch slots.
    static SHELLS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);
    let _shell = if req.method == "POST"
        && matches!(
            req.path.split('/').collect::<Vec<_>>().as_slice(),
            ["tings", _, "exec"]
        ) {
        Some(SHELLS.acquire().await.map_err(|_| unavailable())?)
    } else {
        None
    };
    let mut slugs = slugs::Resolver::default();

    let wait = if matches!(
        (req.method.as_str(), req.path.as_str()),
        ("GET" | "POST", "connection/events") | ("GET", "feed/poll")
    ) {
        req.param("wait")
            .unwrap_or("0")
            .parse::<u64>()
            .map_err(|_| invalid("Invalid wait"))?
            .min(30)
    } else {
        0
    };
    let mut until = Instant::now() + Duration::from_secs(wait);
    if let Some(expiry) = req.auth.expires {
        until = until.min(Instant::now() + Duration::from_millis((expiry - now()).max(0) as u64));
    }
    loop {
        // Bound active SQLite work, never the number of sleeping listeners.
        let permit = app
            .dispatch
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable())?;
        let a = app.clone();
        let (q, resolved, result, listener, deadline) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut listener = None;
            let mut deadline = None;
            let result = slugs.request(&a, &mut req).and_then(|()| {
                let mut result = dispatch(&a, &req, wait != 0, &mut listener, &mut deadline)?;
                if req.method == "PATCH" {
                    slugs.renamed(&result);
                }
                // Send warnings travel as headers, like deprecated slugs.
                if req.method == "POST"
                    && req.path.ends_with("/messages")
                    && let Some(list) = result.as_object_mut().and_then(|o| o.remove("warnings"))
                {
                    slugs.extend(
                        list.as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str),
                    );
                }
                if names && (req.path.starts_with("feed") || req.path.starts_with("tings/")) {
                    messages::with_names(&a, &mut result)?;
                }
                Ok(Json(result))
            });
            (req, slugs, result, listener, deadline)
        })
        .await
        .map_err(|_| unavailable())?;
        req = q;
        slugs = resolved;
        let Some(listener) = listener.filter(|_| result.as_ref().is_ok_and(|v| v.0.is_null()))
        else {
            let mut response = result.into_response();
            slugs.headers(&mut response);
            return Ok(response);
        };
        let wake = deadline
            .map(|t| Instant::now() + Duration::from_millis((t - now()).max(0) as u64))
            .unwrap_or(until);
        // A draining server answers like an expired wait so clients re-poll
        // against the next process.
        if Instant::now() >= until
            || app.shutdown.requested()
            || (tokio::select! {
                r = timeout_at(until.min(wake), listener.signal.notified()) => r.is_err(),
                _ = app.shutdown.wait() => true,
            } && (wake >= until || app.shutdown.requested()))
        {
            if req.auth.expires.is_some_and(|t| now() >= t) {
                return Err(auth::denied());
            }
            let mut response = Json(Value::Null).into_response();
            slugs.headers(&mut response);
            return Ok(response);
        }
    }
}
pub(crate) fn parse(
    app: &App,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    bytes: &[u8],
) -> Result<Call> {
    parse_inner(app, method, uri, headers, query, bytes, true)
}

pub(crate) fn parse_raw(
    app: &App,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    bytes: &[u8],
) -> Result<Call> {
    parse_inner(app, method, uri, headers, query, bytes, false)
}

fn parse_inner(
    app: &App,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    bytes: &[u8],
    parse_json: bool,
) -> Result<Call> {
    let header = |key: &str| {
        headers
            .get(key)
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let opt_header = |key: &str| {
        headers
            .get(key)
            .and_then(|s| s.to_str().ok())
            .map(str::to_owned)
    };
    let token = header("authorization")
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_owned();
    let path = uri
        .path()
        .strip_prefix("/v1/")
        .ok_or_else(missing)?
        .to_owned();
    let body: Value = if !parse_json || bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(bytes).map_err(|_| invalid("Invalid JSON"))?
    };
    if !body.is_object() {
        return Err(invalid("Expected a JSON object"));
    }
    if parse_json && path == "tokens/restrict" && !bytes.is_empty() {
        // Typed deserialization detects duplicate fields before the JSON
        // object used for signing has a chance to collapse them.
        serde_json::from_slice::<policy::Policy>(bytes)
            .map_err(|_| invalid("Unknown, duplicate or malformed restriction"))?;
    }
    let auth = restricted::Grant::parse(app, &token, path.starts_with("admin/"))?;
    for key in [
        "authorization",
        "x-ting-identity",
        "x-ting-session",
        "x-ting-harness",
        "x-ting-external",
    ] {
        if headers.get_all(key).iter().count() > 1
            || headers
                .get(key)
                .is_some_and(|s| s.to_str().is_err() || s.is_empty())
        {
            return Err(invalid("Invalid or duplicate selector header"));
        }
    }
    for key in ["if-match", "if-none-match"] {
        if headers.get_all(key).iter().count() > 1
            || headers
                .get(key)
                .is_some_and(|s| s.to_str().is_err() || s.is_empty())
        {
            return Err(invalid("Invalid or duplicate condition header"));
        }
    }
    let mut identity = header("x-ting-identity");
    let session = header("x-ting-session");
    let harness = header("x-ting-harness");
    let external = header("x-ting-external");
    if !identity.is_empty() {
        policy::identity(&identity)?
    }
    if !harness.is_empty() || !external.is_empty() {
        if !identity.is_empty()
            || !session.is_empty()
            || !matches!(harness.as_str(), "codex" | "claude" | "opencode" | "spinor")
        {
            return Err(invalid("Ambiguous identity or unknown harness"));
        }
        check_text(&external, 512, "conversation ID")?;
        identity = format!("{harness}:{external}");
    }
    if !session.is_empty() && !identity.is_empty() {
        return Err(invalid("Conflicting identity selectors"));
    }
    if let Some(fixed) = auth.policy.identity.as_deref().filter(|s| *s != "*") {
        policy::require(
            (identity.is_empty() || identity == fixed) && (session.is_empty() || session == fixed),
        )?;
        identity = fixed.to_owned();
    }
    if auth.policy.identity.is_none() {
        policy::require(identity.is_empty() && session.is_empty())?
    }
    if parse_json && body.get("body_id").is_some() {
        return Err(invalid("Body IDs are private"));
    }
    let mut call = Call {
        proof: None,
        auth,
        identity,
        method: method.to_string(),
        path,
        token,
        session,
        lease: header("x-ting-lease"),
        key: header("idempotency-key"),
        if_match: opt_header("if-match"),
        if_none_match: opt_header("if-none-match"),
        digest: None,
        body,
        query,
        query_pairs: Vec::new(),
    };
    call.proof = identity::verify(app, &call, &method, &uri, &headers, bytes)?;
    Ok(call)
}

fn dispatch(
    app: &App,
    req: &Call,
    wait: bool,
    listener: &mut Option<Wait>,
    deadline: &mut Option<i64>,
) -> Result {
    let path = req.path.split('/').collect::<Vec<_>>();
    match (req.method.as_str(), path.as_slice()) {
        ("POST", ["iam", "close"]) => return identity::close(app, req),
        ("POST", ["query"]) => return query::once(app, req, query::parse(req.body.clone())?),
        ("GET", ["tings", ting_id, "messages"]) => return query::messages(app, req, ting_id),
        _ => {}
    }
    if let ["admin", rest @ ..] = path.as_slice() {
        return auth::admin(app, req, rest);
    }
    let op = (req.method.as_str(), path.as_slice());
    let a = {
        let mut db = app.db()?;
        let parent = auth::user(&db, req)?;
        match op {
            ("GET", ["skills"]) => return Ok(ting_skills::index()),
            ("GET", ["skills", name]) => {
                return ting_skills::Topic::find(name)
                    .map(ting_skills::Topic::document)
                    .ok_or_else(missing);
            }
            ("POST", ["tokens", "restrict"]) => return restricted::issue(app, req, &parent),
            ("GET", ["tings"]) => return catalog::list(&db, req),
            ("GET", ["tings", id]) => {
                return catalog::read(&db, req, id);
            }
            ("PATCH", ["tings", id]) => {
                let row = catalog::update(&mut db, req, id)?;
                app.live.registry();
                return Ok(row);
            }
            ("GET", ["tings", ting_id, "members" | "actors"]) => {
                return sessions::actors(&db, req, Some(ting_id));
            }
            ("GET", ["actors"]) => return sessions::actors(&db, req, req.param("ting")),
            ("POST", ["tings"]) => {
                drop(db);
                return catalog::create(app, req);
            }
            ("POST", ["tings", id, "archive"]) => {
                drop(db);
                return catalog::archive(app, req, id);
            }
            (_, ["connect" | "status" | "iam" | "me" | "connection"])
            | (_, ["connection", "renew"])
            | (_, ["tings", _, "join"]) => {
                drop(db);
                return sessions::change(app, req, &path);
            }
            _ => {
                let a = sessions::resolve(&db, req, false)?.0;
                if wait {
                    *listener = Some(app.waits.listen(&a)?);
                }
                a
            }
        }
    };
    match op {
        ("POST" | "DELETE", ["tings", ting_id, "transfers", rest @ ..]) => {
            tree::control(app, req, ting_id, &a, rest)
        }
        (
            "POST",
            [
                "tings",
                ting_id,
                kind @ ("subscriptions" | "resources" | "exec" | "copy" | "messages" | "files"),
            ],
        ) => tree::request(app, req, ting_id, &a, kind),
        ("POST", ["tings", ting_id, "automation"]) => {
            tree::automation::request(app, req, ting_id, &a)
        }
        ("GET", ["tings", ting_id, "messages" | "events", mid]) => {
            messages::read(app, req, ting_id, &a, mid)
        }
        ("GET", ["feed"]) => router::feed(app, req, &a),
        ("GET", ["feed", "subscriptions"]) => tree::list(app, req, &a),
        ("GET", ["feed", "poll"]) => router::manual_poll(app, req, &a),
        ("GET", ["feed", ordinal]) => router::show(app, req, &a, ordinal),
        ("POST", ["connection", "delivered"]) => router::delivered(app, req, &a),
        ("GET" | "POST", ["connection", "events"]) => router::poll(app, req, &a, deadline),
        _ => Err(missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn notifications_are_targeted_coalesced_and_cleaned_up() {
        let waits = Waits::default();
        let a = waits.listen("iam-abcde").unwrap();
        let b = waits.listen("iam-other").unwrap();
        // Both signal before the caller has even entered its async wait.
        waits.wake("iam-abcde");
        waits.wake("iam-abcde");
        let ready = |w: &Wait| {
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            std::pin::pin!(w.signal.notified()).poll(&mut cx).is_ready()
        };
        assert!(ready(&a));
        assert!(!ready(&a));
        assert!(!ready(&b));
        waits.wake("iam-other");
        assert!(ready(&b));
        drop((a, b));
        assert!(waits.0.lock().unwrap().is_empty());
    }
}
