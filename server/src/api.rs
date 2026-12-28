use super::*;
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, Method, Uri},
};
use std::collections::BTreeMap;
use tokio::time::{Instant, timeout_at};

pub struct Call {
    pub method: String,
    path: String,
    pub token: String,
    pub session: String,
    pub harness: String,
    pub external: String,
    pub lease: String,
    pub key: String,
    pub body: Value,
    query: BTreeMap<String, String>,
}
impl Call {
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
    let req = Arc::new(Call {
        method: method.to_string(),
        path,
        token,
        session: header("x-nuum-session"),
        harness: header("x-nuum-harness"),
        external: header("x-nuum-external"),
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
    let until = Instant::now() + Duration::from_secs(wait);
    let mut changes = app.changes.subscribe();
    loop {
        changes.borrow_and_update();
        let (a, q) = (app.clone(), req.clone());
        let result = tokio::task::spawn_blocking(move || dispatch(&a, &q))
            .await
            .map_err(|_| unavailable())??;
        if wait == 0 || !result.is_null() {
            return Ok(Json(result));
        }
        if timeout_at(until, changes.changed()).await.is_err() {
            return Ok(Json(Value::Null));
        }
    }
}

fn dispatch(app: &App, req: &Call) -> Result {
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
        auth::user(&db, &req.token)?;
        match op {
            ("GET", [kind @ ("spaces" | "channels")]) => return catalog::list(&db, req, kind),
            ("GET", [kind @ ("spaces" | "channels"), id]) => return catalog::read(&db, kind, id),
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
            _ => sessions::resolve(&db, req, false)?.0,
        }
    };
    match op {
        ("POST", ["spaces", uu, "messages"]) => messages::send(app, req, uu, &a, None),
        ("POST", ["channels", ch, "messages"]) => {
            let space = catalog::owner(&*app.db()?, ch, false)?;
            messages::send(app, req, &space, &a, Some(ch))
        }
        ("GET", ["spaces", uu, "messages", mid]) => messages::read(app, req, uu, &a, mid),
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
