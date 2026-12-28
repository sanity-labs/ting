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
    let path = req.path.split('/').collect::<Vec<_>>();
    if let ["admin", rest @ ..] = path.as_slice() {
        return auth::admin(app, req, rest);
    }
    let op = (req.method.as_str(), path.as_slice());
    let a = {
        let db = app.db()?;
        auth::user(&db, &req.token)?;
        match op {
            ("GET", ["nuums"]) => {
                let filter = req.param("filter").unwrap_or("live");
                if !matches!(filter, "live" | "archived" | "all") {
                    return Err(invalid("Invalid filter"));
                }
                let sql = "SELECT id,title,description,state FROM nuums
                           WHERE state!='creating' AND (?1='all' OR state=?1) ORDER BY id";
                let items = db
                    .prepare(sql)?
                    .query_map([filter], |row| {
                        Ok(json!({
                            "id": row.get::<_,String>(0)?,
                            "title": row.get::<_,String>(1)?,
                            "description": row.get::<_,String>(2)?,
                            "state": row.get::<_,String>(3)?
                        }))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                return req.page("nuums", items);
            }
            ("GET", ["nuums", uu, "members"]) => return sessions::members(&db, req, uu),
            ("POST", ["nuums"]) => {
                drop(db);
                return create(app, req);
            }
            ("POST", ["nuums", uu, "archive"]) => {
                drop(db);
                return archive(app, req, uu);
            }
            (_, ["connect" | "status" | "me" | "connection"])
            | (_, ["connection", "renew"])
            | (_, ["nuums", _, "join"]) => {
                drop(db);
                return sessions::change(app, req, &path);
            }
            _ => sessions::resolve(&db, req, false)?.0,
        }
    };
    match op {
        ("POST", ["nuums", uu, "messages"]) => messages::send(app, req, uu, &a),
        ("GET", ["nuums", uu, "messages", mid]) => messages::read(app, req, uu, &a, mid),
        ("GET", ["nuums", uu, "inbox"]) => messages::inbox(app, req, &a, Some(uu)),
        ("GET", ["inbox"]) => messages::inbox(app, req, &a, None),
        ("GET", ["nuums", uu, "events"]) => messages::pull(app, req, &a, uu),
        ("GET", ["connection", "events"]) => messages::poll(app, req, &a),
        ("POST", ["nuums", uu, "events", batch, "ack"]) => messages::ack(app, req, &a, uu, batch),
        _ => Err(missing()),
    }
}

fn create(app: &App, req: &Call) -> Result {
    let title = req.body["title"].as_str().unwrap_or_default();
    check_text(title, 256, "title")?;
    let desc = req.body["description"].as_str().unwrap_or_default();
    if desc.len() > 4096 {
        return Err(invalid("Description too long"));
    }
    let uu = {
        let db = app.db()?;
        auth::user(&db, &req.token)?;
        loop {
            let uu = id("uu", 5);
            if db.execute(
                "INSERT OR IGNORE INTO nuums VALUES(?,?,?,'creating')",
                params![uu, title, desc],
            )? == 1
            {
                break uu;
            }
        }
    };
    app.workers.initialize(&uu)?;
    app.db()?
        .execute("UPDATE nuums SET state='live' WHERE id=?", [&uu])?;
    Ok(json!({"id":uu,"title":title,"description":desc,"state":"live"}))
}
fn archive(app: &App, req: &Call, uu: &str) -> Result {
    {
        let db = app.db()?;
        auth::user(&db, &req.token)?;
        sessions::target(&db, uu, false)?;
    }
    // Serializing the fence on the worker drains previously admitted writes.
    let (state, req, n) = (app.clone(), req.token.clone(), uu.to_owned());
    app.workers.run(uu, move |_| {
        let mut guard = state.db()?;
        let tx = guard.transaction()?;
        auth::user(&tx, &req)?;
        tx.execute("UPDATE nuums SET state='archived' WHERE id=?", [&n])?;
        tx.execute("DELETE FROM joined_nuums WHERE nuum_id=?", [&n])?;
        tx.commit()?;
        state.wake();
        Ok(json!({"id":n,"state":"archived"}))
    })
}
