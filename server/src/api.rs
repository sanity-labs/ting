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
const MAX_WAITS_PER_ACTOR: usize = 16;
const MAX_WAITS_PER_TOKEN: usize = 2048;
const MAX_WAITS_GLOBAL: usize = 8192;

#[derive(Clone, Copy)]
pub struct WaitLimits {
    pub per_actor: usize,
    pub per_token: usize,
    pub global: usize,
}
impl Default for WaitLimits {
    fn default() -> Self {
        Self {
            per_actor: MAX_WAITS_PER_ACTOR,
            per_token: MAX_WAITS_PER_TOKEN,
            global: MAX_WAITS_GLOBAL,
        }
    }
}

#[derive(Default)]
struct WaitState {
    by_actor: HashMap<String, Vec<Arc<Notify>>>,
    by_token: HashMap<String, usize>,
    total: usize,
}

#[derive(Clone)]
pub struct Waits {
    state: Arc<Mutex<WaitState>>,
    limits: WaitLimits,
}
impl Default for Waits {
    fn default() -> Self {
        Self::with_limits(WaitLimits::default())
    }
}
struct Wait {
    waits: Waits,
    token: String,
    actor: String,
    signal: Arc<Notify>,
}
impl Waits {
    pub fn with_limits(limits: WaitLimits) -> Self {
        Self {
            state: Default::default(),
            limits,
        }
    }
    fn listen(&self, token: &str, actor: &str) -> Result<Wait> {
        let signal = Arc::new(Notify::new());
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state.total >= self.limits.global
            || state.by_token.get(token).copied().unwrap_or(0) >= self.limits.per_token
            || state.by_actor.get(actor).map_or(0, Vec::len) >= self.limits.per_actor
        {
            return Err(Error(
                429,
                "busy",
                "Too many concurrent poll requests. Retry shortly.".into(),
            ));
        }
        state
            .by_actor
            .entry(actor.into())
            .or_default()
            .push(signal.clone());
        *state.by_token.entry(token.into()).or_default() += 1;
        state.total += 1;
        Ok(Wait {
            waits: self.clone(),
            token: token.into(),
            actor: actor.into(),
            signal,
        })
    }
    pub fn wake(&self, key: &str) {
        if let Ok(state) = self.state.lock()
            && let Some(list) = state.by_actor.get(key)
        {
            for signal in list {
                signal.notify_one()
            }
        }
    }
    pub fn all(&self) {
        if let Ok(state) = self.state.lock() {
            for signal in state.by_actor.values().flatten() {
                signal.notify_one()
            }
        }
    }
    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.state.lock().unwrap().total
    }
}
impl Drop for Wait {
    fn drop(&mut self) {
        if let Ok(mut state) = self.waits.state.lock() {
            if let Some(list) = state.by_actor.get_mut(&self.actor) {
                list.retain(|s| !Arc::ptr_eq(s, &self.signal));
                if list.is_empty() {
                    state.by_actor.remove(&self.actor);
                }
            }
            if let Some(n) = state.by_token.get_mut(&self.token) {
                *n -= 1;
                if *n == 0 {
                    state.by_token.remove(&self.token);
                }
            }
            state.total -= 1;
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
        }
    }
    pub fn param(&self, k: &str) -> Option<&str> {
        self.query.get(k).map(String::as_str)
    }
    pub fn params(&self) -> Params<'_> {
        Params {
            path: &self.path,
            query: &self.query,
        }
    }
    pub fn limit(&self) -> Result<usize> {
        self.params().limit()
    }
    pub fn page(&self, scope: &str, items: Vec<Value>) -> Result {
        self.params().page(scope, items)
    }
}

// Read options are also used by the virtual shell. They carry no credentials.
pub(crate) struct Params<'a> {
    pub path: &'a str,
    pub query: &'a BTreeMap<String, String>,
}
impl Params<'_> {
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

// Classify once, before decoding the body. Ordinary traffic (including
// long polls) should not allocate path vectors to rule out service routes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ServiceRoute {
    Other,
    Discovery,
    Invoke,
    Lookup,
}

impl ServiceRoute {
    fn classify(method: &Method, path: &str) -> Self {
        let Some((_, rest)) = path.strip_prefix("tings/").and_then(|s| s.split_once('/')) else {
            return Self::Other;
        };
        match (method.as_str(), rest) {
            ("POST", "commands") => Self::Invoke,
            ("GET", "commands") => Self::Discovery,
            ("GET", rest) => {
                let mut parts = rest.split('/');
                match parts.next() {
                    Some("commands") if parts.by_ref().take(3).count() == 2 => Self::Discovery,
                    Some("services")
                        if parts.nth(1) == Some("calls") && parts.by_ref().take(2).count() == 1 =>
                    {
                        Self::Lookup
                    }
                    _ => Self::Other,
                }
            }
            _ => Self::Other,
        }
    }

    fn is_call(self) -> bool {
        matches!(self, Self::Invoke | Self::Lookup)
    }
}

pub async fn handle(
    State(app): State<App>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
    bytes: Bytes,
) -> Result<Response> {
    let names = headers.get("x-ting-names").is_some_and(|v| v == "true");
    let (mut req, route) = parse_inner(&app, method, uri, headers, query, &bytes, true)?;
    if route.is_call() {
        // Keep the service call state machine out of every other request's future.
        return Box::pin(services::call::handle(app, req, bytes)).await;
    }
    // Queue manual shells and synchronous automation test runs before they can
    // occupy all HTTP dispatch slots. Move the owned permit into spawn_blocking
    // alongside the dispatch permit so client cancellation cannot release it early.
    let mut shell = acquire_shell(&app.shells, needs_shell(&req)).await?;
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
    debug_assert!(shell.is_none() || wait == 0);
    let mut until = Instant::now() + Duration::from_secs(wait);
    if let Some(expiry) = req.auth.expires {
        until = until.min(Instant::now() + Duration::from_millis((expiry - now()).max(0) as u64));
    }
    let service_route = route == ServiceRoute::Discovery;
    loop {
        // A blocking task can outlive a dropped HTTP request. Stop foreground
        // inference when the caller goes away, even during a model retry.
        let (_caller, disconnect) = (req.method == "POST" && req.path.ends_with("/answer"))
            .then(tokio::sync::oneshot::channel::<()>)
            .unzip();
        let a = app.clone();
        let (q, resolved, result, listener, deadline) =
            run_admitted(&app.dispatch, &mut shell, move || {
                let mut listener = None;
                let mut deadline = None;
                let gate = if service_route {
                    services::gate_general_token(&a, &req)
                } else {
                    Ok(())
                };
                let result = gate.and_then(|()| {
                    slugs.request(&a, &mut req).and_then(|()| {
                        let mut result = dispatch(
                            &a,
                            &req,
                            wait != 0,
                            &mut listener,
                            &mut deadline,
                            disconnect,
                        )?;
                        if req.method == "PATCH" {
                            slugs.renamed(&result);
                        }
                        // Send warnings travel as headers, like deprecated slugs.
                        if req.method == "POST"
                            && req.path.ends_with("/messages")
                            && let Some(list) =
                                result.as_object_mut().and_then(|o| o.remove("warnings"))
                        {
                            slugs.extend(
                                list.as_array()
                                    .into_iter()
                                    .flatten()
                                    .filter_map(Value::as_str),
                            );
                        }
                        if names
                            && !service_route
                            && (req.path.starts_with("feed") || req.path.starts_with("tings/"))
                        {
                            messages::with_names(&a, &mut result)?;
                        }
                        Ok(Json(result))
                    })
                });
                (req, slugs, result, listener, deadline)
            })
            .await?;
        req = q;
        slugs = resolved;
        let Some(listener) = listener.filter(|_| result.as_ref().is_ok_and(|v| v.0.is_null()))
        else {
            let suppress_slug_headers = service_route && result.is_err();
            let mut response = result.into_response();
            if !suppress_slug_headers {
                slugs.headers(&mut response);
            }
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
    parse_inner(app, method, uri, headers, query, bytes, true).map(|(call, _)| call)
}

pub(crate) fn parse_raw(
    app: &App,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    bytes: &[u8],
) -> Result<Call> {
    parse_inner(app, method, uri, headers, query, bytes, false).map(|(call, _)| call)
}

fn parse_inner(
    app: &App,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    query: BTreeMap<String, String>,
    bytes: &[u8],
    parse_json: bool,
) -> Result<(Call, ServiceRoute)> {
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
    let route = if parse_json {
        ServiceRoute::classify(&method, &path)
    } else {
        ServiceRoute::Other
    };
    let body: Value = if !parse_json || route.is_call() || bytes.is_empty() {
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
    if route == ServiceRoute::Invoke
        && auth.parent.is_none()
        && (headers.get_all("idempotency-key").iter().count() > 1
            || headers
                .get("idempotency-key")
                .is_some_and(|s| s.to_str().is_err() || s.is_empty()))
    {
        return Err(invalid("Invalid or duplicate Idempotency-Key header"));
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
    };
    call.proof = identity::verify(app, &call, &method, &uri, &headers, bytes)?;
    Ok((call, route))
}

fn dispatch(
    app: &App,
    req: &Call,
    wait: bool,
    listener: &mut Option<Wait>,
    deadline: &mut Option<i64>,
    disconnect: Option<tokio::sync::oneshot::Receiver<()>>,
) -> Result {
    let path = req.path.split('/').collect::<Vec<_>>();
    match (req.method.as_str(), path.as_slice()) {
        ("POST", ["iam", "close"]) => return identity::close(app, req),
        ("POST", ["query"]) => return query::once(app, req, query::parse(req.body.clone())?),
        ("GET", ["tings", ting_id, "messages"]) => return query::messages(app, req, ting_id),
        ("GET", ["tings", ting_id, "commands"]) => {
            return services::discovery::list(app, req, ting_id);
        }
        ("GET", ["tings", ting_id, "commands", service, name]) => {
            return services::discovery::help(app, req, ting_id, service, name);
        }
        _ => {}
    }
    if let ["admin", rest @ ..] = path.as_slice() {
        return auth::admin(app, req, rest);
    }
    let op = (req.method.as_str(), path.as_slice());
    let (token_id, a) = {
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
                    *listener = Some(app.waits.listen(&parent, &a)?);
                }
                (parent, a)
            }
        }
    };
    match op {
        ("POST" | "DELETE", ["tings", ting_id, "transfers", rest @ ..]) => {
            tree::control(app, req, ting_id, &token_id, &a, rest)
        }
        (
            "POST",
            [
                "tings",
                ting_id,
                kind @ ("subscriptions" | "resources" | "exec" | "copy" | "messages" | "files"),
            ],
        ) => tree::request(app, req, ting_id, &a, kind),
        ("POST", ["tings", ting_id, "answer"]) => {
            tree::answer(app, req, ting_id, &a, disconnect.ok_or_else(unavailable)?)
        }
        ("GET", ["tings", ting_id, "models"])
        | ("POST", ["tings", ting_id, "models", "refresh"]) => {
            tree::models::request(app, req, ting_id, &a)
        }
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

fn needs_shell(req: &Call) -> bool {
    if req.method != "POST" {
        return false;
    }
    match req.path.split('/').collect::<Vec<_>>().as_slice() {
        ["tings", _, "exec" | "answer"] => true,
        ["tings", _, "automation"] => req.body.get("op").and_then(Value::as_str) == Some("test"),
        _ => false,
    }
}

async fn acquire_shell(
    shells: &Arc<Semaphore>,
    needed: bool,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
    if needed {
        Ok(Some(
            shells
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| unavailable())?,
        ))
    } else {
        Ok(None)
    }
}

pub(crate) async fn run_admitted<T: Send + 'static>(
    dispatch: &Arc<Semaphore>,
    shell: &mut Option<tokio::sync::OwnedSemaphorePermit>,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T> {
    // Bound active SQLite work, never the number of sleeping listeners.
    let permit = dispatch
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| unavailable())?;
    let shell_permit = shell.take();
    tokio::task::spawn_blocking(move || {
        // Declared after _shell so _permit drops before _shell on exit.
        let _shell = shell_permit;
        let _permit = permit;
        job()
    })
    .await
    .map_err(|_| unavailable())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_routes_require_exact_methods_and_segment_counts() {
        use ServiceRoute::*;
        for (method, path, expected) in [
            (Method::GET, "tings/t/commands", Discovery),
            (Method::GET, "tings/t/commands/iam/name", Discovery),
            (Method::POST, "tings/t/commands", Invoke),
            (Method::GET, "tings/t/services/iam/calls/key", Lookup),
            (Method::GET, "tings/t/services/iam/calls/key/more", Other),
            (Method::GET, "tings/t/services/iam/calls", Other),
            (Method::GET, "tings/t/services/iam/other/key", Other),
            (Method::POST, "tings/t/services/iam/calls/key", Other),
            (Method::GET, "tings/t/commands/iam", Other),
            (Method::GET, "tings/t/commands/iam/name/more", Other),
            (Method::POST, "tings/t/commands/iam/name", Other),
            (Method::GET, "feed/poll", Other),
            (Method::POST, "tings/t/messages", Other),
        ] {
            assert_eq!(
                ServiceRoute::classify(&method, path),
                expected,
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn notifications_are_targeted_coalesced_and_cleaned_up() {
        let waits = Waits::default();
        let a = waits.listen("tok-1", "iam-abcde").unwrap();
        let b = waits.listen("tok-1", "iam-other").unwrap();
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
        let state = waits.state.lock().unwrap();
        assert_eq!(state.total, 0);
        assert!(state.by_actor.is_empty());
        assert!(state.by_token.is_empty());
    }

    #[test]
    fn wait_limits_isolate_actors_tokens_and_release_on_drop() {
        let waits = Waits::with_limits(WaitLimits {
            per_actor: 2,
            per_token: 3,
            global: 4,
        });
        let a1 = waits.listen("tok-1", "iam-a").unwrap();
        let a2 = waits.listen("tok-1", "iam-a").unwrap();
        // Per-actor cap reached for iam-a; iam-b on same token still succeeds.
        let err = waits.listen("tok-1", "iam-a").err().unwrap();
        assert_eq!((err.0, err.1), (429, "busy"));
        let b1 = waits.listen("tok-1", "iam-b").unwrap();
        // Per-token cap (3) reached for tok-1; tok-2 still succeeds.
        assert_eq!(waits.listen("tok-1", "iam-b").err().unwrap().0, 429);
        let c1 = waits.listen("tok-2", "iam-c").unwrap();
        // Global cap (4) reached.
        assert_eq!(waits.listen("tok-3", "iam-d").err().unwrap().0, 429);
        // Dropping releases capacity.
        drop(a1);
        let a3 = waits.listen("tok-1", "iam-a").unwrap();
        drop((a2, a3, b1, c1));
        let state = waits.state.lock().unwrap();
        assert_eq!(state.total, 0);
        assert!(state.by_actor.is_empty());
        assert!(state.by_token.is_empty());
    }

    #[tokio::test]
    async fn shell_permit_survives_handler_cancellation_until_worker_finishes() {
        let shells = Arc::new(Semaphore::new(1));
        let dispatch = Arc::new(Semaphore::new(3));
        let entered = Arc::new(std::sync::Barrier::new(2));
        let release = Arc::new(std::sync::Barrier::new(2));

        // 1. Cancellation after blocking handoff keeps the shell permit held until work ends.
        let (s1, d1, e1, r1) = (
            shells.clone(),
            dispatch.clone(),
            entered.clone(),
            release.clone(),
        );
        let handler = tokio::spawn(async move {
            let mut shell = acquire_shell(&s1, true).await.unwrap();
            run_admitted(&d1, &mut shell, move || {
                e1.wait();
                r1.wait();
            })
            .await
            .unwrap();
        });

        // Wait until the blocking worker owns both permits.
        tokio::task::spawn_blocking(move || entered.wait())
            .await
            .unwrap();
        assert_eq!(shells.available_permits(), 0);
        assert_eq!(dispatch.available_permits(), 2);

        // Cancel the HTTP handler future while the blocking script is still running.
        handler.abort();
        let _ = handler.await;

        // Both permits stay held by the detached worker; queued shell work cannot bypass it.
        assert_eq!(shells.available_permits(), 0);
        assert_eq!(dispatch.available_permits(), 2);

        let (s2, d2) = (shells.clone(), dispatch.clone());
        let queued = tokio::spawn(async move {
            let mut shell = acquire_shell(&s2, true).await.unwrap();
            run_admitted(&d2, &mut shell, || 7usize).await.unwrap()
        });
        tokio::task::yield_now().await;
        assert!(!queued.is_finished());
        assert_eq!(dispatch.available_permits(), 2);

        // Unrelated non-shell work still runs immediately on the remaining dispatch permits.
        assert_eq!(
            run_admitted(&dispatch, &mut None, || 42usize)
                .await
                .unwrap(),
            42
        );

        // Release the blocked worker; queued shell now runs and all permits return.
        tokio::task::spawn_blocking(move || release.wait())
            .await
            .unwrap();
        assert_eq!(queued.await.unwrap(), 7);
        assert_eq!(shells.available_permits(), 1);
        assert_eq!(dispatch.available_permits(), 3);

        // 2. Cancellation before blocking handoff (waiting on dispatch) releases shell promptly.
        let held = dispatch.clone().acquire_many_owned(3).await.unwrap();
        let (s3, d3) = (shells.clone(), dispatch.clone());
        let waiting = tokio::spawn(async move {
            let mut shell = acquire_shell(&s3, true).await.unwrap();
            run_admitted(&d3, &mut shell, || ()).await.unwrap();
        });
        while shells.available_permits() != 0 {
            tokio::task::yield_now().await;
        }
        waiting.abort();
        let _ = waiting.await;
        assert_eq!(shells.available_permits(), 1);
        drop(held);
        assert_eq!(dispatch.available_permits(), 3);
    }
}
