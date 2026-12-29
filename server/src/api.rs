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
// request unregisters it from every topic.
#[derive(Clone, Default)]
pub struct Waits(Arc<Mutex<HashMap<String, Vec<Arc<Notify>>>>>);
struct Wait {
    waits: Waits,
    topics: Vec<String>,
    signal: Arc<Notify>,
}
impl Waits {
    fn listen(&self, db: &Connection, a: &str) -> Result<Wait> {
        let mut topics = strings(
            db,
            "SELECT j.channel_id FROM channel_joins j
            JOIN channels c ON c.id=j.channel_id JOIN joined_nuums s ON s.nuum_id=c.space_id
            AND s.agent_id=j.agent_id WHERE j.agent_id=?",
            [a],
        )?;
        topics.extend(sessions::joined(db, a)?);
        topics.push(a.into());
        let signal = Arc::new(Notify::new());
        let mut map = self.0.lock().map_err(|_| unavailable())?;
        for key in &topics {
            map.entry(key.clone()).or_default().push(signal.clone());
        }
        Ok(Wait {
            waits: self.clone(),
            topics,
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
        if let Ok(mut map) = self.waits.0.lock() {
            for key in &self.topics {
                if let Some(list) = map.get_mut(key) {
                    list.retain(|s| !Arc::ptr_eq(s, &self.signal));
                    if list.is_empty() {
                        map.remove(key);
                    }
                }
            }
        }
    }
}

pub struct Call {
    pub method: String,
    pub path: String,
    pub token: String,
    pub auth: restricted::Grant,
    pub identity: String,
    pub session: String,
    pub lease: String,
    pub key: String,
    pub body: Value,
    query: BTreeMap<String, String>,
}
impl Call {
    #[cfg(test)]
    pub fn test(app: &App) -> Self {
        Self {
            method: String::new(),
            path: String::new(),
            token: String::new(),
            auth: restricted::Grant::parse(app, "", false).unwrap(),
            identity: String::new(),
            session: String::new(),
            lease: String::new(),
            key: String::new(),
            body: json!({}),
            query: BTreeMap::new(),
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
    Query(query): Query<BTreeMap<String, String>>,
    bytes: Bytes,
) -> Result<Json<Value>> {
    let header = |key: &str| {
        headers
            .get(key)
            .and_then(|s| s.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    let token = header("authorization")
        .strip_prefix("Bearer ")
        .unwrap_or_default()
        .to_owned();
    let body: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| invalid("Invalid JSON"))?
    };
    if !body.is_object() {
        return Err(invalid("Expected a JSON object"));
    }
    let path = uri
        .path()
        .strip_prefix("/v1/")
        .ok_or_else(missing)?
        .to_owned();
    if path == "tokens/restrict" && !bytes.is_empty() {
        // Typed deserialization detects duplicate fields before the JSON
        // object used for signing has a chance to collapse them.
        serde_json::from_slice::<policy::Policy>(&bytes)
            .map_err(|_| invalid("Unknown, duplicate or malformed restriction"))?;
    }
    let auth = restricted::Grant::parse(&app, &token, path.starts_with("admin/"))?;
    for key in [
        "authorization",
        "x-nuum-identity",
        "x-nuum-session",
        "x-nuum-harness",
        "x-nuum-external",
    ] {
        if headers.get_all(key).iter().count() > 1
            || headers
                .get(key)
                .is_some_and(|s| s.to_str().is_err() || s.is_empty())
        {
            return Err(invalid("Invalid or duplicate selector header"));
        }
    }
    let mut identity = header("x-nuum-identity");
    let session = header("x-nuum-session");
    let harness = header("x-nuum-harness");
    let external = header("x-nuum-external");
    if !identity.is_empty() {
        policy::identity(&identity)?
    }
    if !harness.is_empty() || !external.is_empty() {
        if !identity.is_empty()
            || !session.is_empty()
            || !matches!(harness.as_str(), "codex" | "claude" | "opencode")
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
    if body.get("body_id").is_some() {
        return Err(invalid("Body IDs are private"));
    }
    let req = Arc::new(Call {
        auth,
        identity,
        method: method.to_string(),
        path,
        token,
        session,
        lease: header("x-nuum-lease"),
        key: header("idempotency-key"),
        body,
        query,
    });
    let wait = if req.method == "GET" && req.path.ends_with("/events") {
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
        let (a, q) = (app.clone(), req.clone());
        let (result, listener) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut listener = None;
            let result = dispatch(&a, &q, wait != 0, &mut listener)?;
            Ok::<_, Error>((result, listener))
        })
        .await
        .map_err(|_| unavailable())??;
        let Some(listener) = listener.filter(|_| result.is_null()) else {
            return Ok(Json(result));
        };
        if Instant::now() >= until || timeout_at(until, listener.signal.notified()).await.is_err() {
            if req.auth.expires.is_some_and(|t| now() >= t) {
                return Err(auth::denied());
            }
            return Ok(Json(Value::Null));
        }
    }
}

fn dispatch(app: &App, req: &Call, wait: bool, listener: &mut Option<Wait>) -> Result {
    let mut path = req.path.split('/').collect::<Vec<_>>();
    // Preserve the v1 transport spelling for existing deployments.
    if path.first() == Some(&"nuums") {
        path[0] = "spaces";
    }
    if let ["admin", rest @ ..] = path.as_slice() {
        return auth::admin(app, req, rest);
    }
    let op = (req.method.as_str(), path.as_slice());
    let a = {
        let db = app.db()?;
        let parent = auth::user(&db, req)?;
        match op {
            ("GET", ["skills"]) => return Ok(nuum_skills::index()),
            ("GET", ["skills", name]) => {
                return nuum_skills::Topic::find(name)
                    .map(nuum_skills::Topic::document)
                    .ok_or_else(missing);
            }
            ("POST", ["tokens", "restrict"]) => return restricted::issue(app, req, &parent),
            ("GET", [kind @ ("spaces" | "channels")]) => return catalog::list(&db, req, kind),
            ("GET", [kind @ ("spaces" | "channels"), id]) => {
                return catalog::read(&db, req, kind, id);
            }
            ("PATCH", [kind @ ("spaces" | "channels"), id]) => {
                return catalog::update(&db, req, kind, id);
            }
            ("GET", ["spaces", uu, "members" | "actors"]) => {
                return sessions::actors(&db, req, Some(uu));
            }
            ("GET", ["actors"]) => return sessions::actors(&db, req, req.param("space")),
            ("POST", [kind @ ("spaces" | "channels")]) => {
                drop(db);
                return catalog::create(app, req, kind);
            }
            ("POST", [kind @ ("spaces" | "channels"), id, "archive"]) => {
                drop(db);
                return catalog::archive(app, req, kind, id);
            }
            (_, ["connect" | "status" | "iam" | "me" | "connection"])
            | (_, ["connection", "renew"])
            | (_, ["spaces" | "channels", _, "join"]) => {
                drop(db);
                return sessions::change(app, req, &path);
            }
            _ => {
                let a = sessions::resolve(&db, req, false)?.0;
                if wait {
                    *listener = Some(app.waits.listen(&db, &a)?);
                }
                a
            }
        }
    };
    match op {
        ("POST", ["spaces", uu, kind @ ("resources" | "exec" | "copy")]) => {
            tree::request(app, req, uu, &a, kind)
        }
        ("POST", ["spaces", uu, "messages"]) => messages::send(app, req, uu, &a, None),
        ("POST", ["channels", ch, "messages"]) => {
            let space = catalog::owner(&*app.db()?, ch, false)?;
            messages::send(app, req, &space, &a, Some(ch))
        }
        ("GET", ["spaces", uu, "messages" | "events", mid]) => {
            messages::read(app, req, uu, &a, mid)
        }
        ("GET", ["spaces", uu, "inbox"]) => router::inbox(app, req, &a, Some(uu), None),
        ("GET", ["channels", ch, "inbox"]) => {
            let space = catalog::owner(&*app.db()?, ch, false)?;
            router::inbox(app, req, &a, Some(&space), Some(ch))
        }
        ("POST", ["inbox", "mark"]) => router::mark(app, req, &a),
        ("GET", ["inbox", ordinal]) => router::lookup(app, req, &a, ordinal),
        ("GET", ["inbox"]) => router::inbox(app, req, &a, None, None),
        ("GET", ["spaces", uu, "events"]) => router::pull(app, req, &a, uu),
        ("GET", ["connection", "events"]) => router::poll(app, req, &a),
        ("POST", ["spaces", uu, "events", batch, "ack"]) => router::ack(app, req, &a, uu, batch),
        _ => Err(missing()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn notifications_are_targeted_coalesced_and_cleaned_up() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("registry.sql")).unwrap();
        db.execute_batch(
            "
            INSERT INTO agents VALUES ('s','iam-abcde','default','manual','x','a','','agent');
            INSERT INTO nuums VALUES ('uu12345','Space','','live');
            INSERT INTO channels VALUES ('ch-abcde','uu12345','Channel','','live');
            INSERT INTO joined_nuums VALUES ('iam-abcde','uu12345','join');
            INSERT INTO channel_joins(channel_id,agent_id) VALUES ('ch-abcde','iam-abcde');
        ",
        )
        .unwrap();
        let waits = Waits::default();
        let a = waits.listen(&db, "iam-abcde").unwrap();
        let b = waits.listen(&db, "iam-other").unwrap();
        // Both signal before the caller has even entered its async wait.
        waits.wake("ch-abcde");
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
