//! Socket state is disposable. All catch-up uses authoritative SQLite positions.
use super::*;
use axum::{
    extract::{
        State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, Method, Uri},
};
use query::{Page, Query};
use serde::Deserialize;
use std::collections::{BTreeMap as Map, BTreeSet as Set};
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};

#[derive(Clone)]
pub struct Signals(broadcast::Sender<Option<String>>);
impl Default for Signals {
    fn default() -> Self {
        Self(broadcast::channel(512).0)
    }
}
impl Signals {
    pub fn registry(&self) {
        let _ = self.0.send(None);
    }
    pub fn ting(&self, id: &str) {
        if self.0.receiver_count() > 0 {
            let _ = self.0.send(Some(id.into()));
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Login {
    token: String,
    identity: Option<String>,
    #[serde(default)]
    proof: Map<String, String>,
}

pub async fn upgrade(
    State(app): State<App>,
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
) -> Result<Response> {
    if uri.query().is_some() {
        return Err(invalid("Use Authorization or a first login frame"));
    }
    let req = if headers.contains_key("authorization") {
        let req = api::parse(
            &app,
            Method::GET,
            uri.clone(),
            headers.clone(),
            Map::new(),
            &[],
        )?;
        auth::user(&*app.db()?, &req)?;
        Some(req)
    } else {
        None
    };
    Ok(ws
        .max_message_size(128 * 1024)
        .max_frame_size(128 * 1024)
        .on_upgrade(move |mut socket| async move {
            if let Err(e) = run(&app, &mut socket, req, headers, uri).await {
                let _ = send(&mut socket, json!({"error":e.1,"message":e.2})).await;
            }
            // 1012 Service Restart tells clients to reconnect to the next process.
            let frame = app.shutdown.requested().then(|| CloseFrame {
                code: 1012,
                reason: "Server restarting".into(),
            });
            let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(frame))).await;
        }))
}

async fn send(ws: &mut WebSocket, v: Value) -> Result<()> {
    let text = v.to_string();
    if text.len() > 64 * 1024 * 1024 {
        return Err(invalid("Live response exceeds 64 MiB. Narrow views"));
    }
    timeout(Duration::from_secs(10), ws.send(Message::Text(text.into())))
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    generation: Option<u64>,
    replace: Option<Map<String, Value>>,
    open: Option<Map<String, Value>>,
    close: Option<Vec<String>>,
}

struct View {
    query: Query,
    forward: Option<Query>,
    // Streams retain only a forward position. State views retain a bounded window.
    seen: Option<i64>,
    membership_rev: Option<i64>,
    state: Option<Vec<Value>>,
    more: bool,
    bytes: usize,
}
#[derive(Default)]
struct Views {
    generation: Option<u64>,
    map: Map<String, View>,
}

impl Views {
    fn edit(
        &mut self,
        text: &str,
        app: &App,
        req: &api::Call,
        slugs: &mut slugs::Resolver,
    ) -> Result<()> {
        let edit: Edit = serde_json::from_str(text).map_err(|e| invalid(e.to_string()))?;
        let replace = edit.replace.is_some();
        if replace == (edit.open.is_some() || edit.close.is_some()) {
            return Err(invalid("Send replace or open/close"));
        }
        let mut wanted = if replace {
            Map::new()
        } else {
            self.map
                .iter()
                .map(|(k, v)| (k.clone(), v.query.clone()))
                .collect()
        };
        let close = edit.close.unwrap_or_default();
        for id in &close {
            wanted.remove(id);
        }
        for (id, mut v) in edit.replace.or(edit.open).unwrap_or_default() {
            check_text(&id, 128, "view ID")?;
            if close.contains(&id) {
                return Err(invalid("Cannot open and close the same ID"));
            }
            slugs.query(app, req, &mut v)?;
            let q = query::parse(v)?;
            if q.stream().is_some_and(|s| s.before.is_some()) {
                return Err(invalid("Use HTTP for historical pages"));
            }
            wanted.insert(id, q);
        }
        if wanted.len() > 64 {
            return Err(invalid("At most 64 live views"));
        }
        // Validate the whole edit before replacing any view.
        self.map.retain(|k, v| wanted.get(k) == Some(&v.query));
        for (id, query) in wanted {
            self.map.entry(id).or_insert_with(|| View {
                forward: query.stream().map(|_| query.forward_batch()),
                query,
                seen: None,
                membership_rev: None,
                state: None,
                more: false,
                bytes: 0,
            });
        }
        self.generation = edit.generation;
        Ok(())
    }

    fn refresh(
        &mut self,
        app: &App,
        req: &api::Call,
        dirty: Dirty,
    ) -> Result<(Vec<Value>, Dirty, Option<i64>)> {
        let mut groups: Map<String, Vec<String>> = Map::new();
        let mut again = Dirty::default();
        let mut packets = vec![];
        let mut size = 0;
        let mut retained: usize = self.map.values().map(|v| v.bytes).sum();
        let mut presence = false;
        let started = now();
        for (name, v) in &self.map {
            let group = v.query.group();
            presence |= matches!(v.query, Query::Actors { .. });
            if dirty.all || dirty.groups.contains(group) || (v.state.is_none() && v.seen.is_none())
            {
                groups.entry(group.into()).or_default().push(name.clone());
            }
        }
        for (group, names) in groups {
            let reads = names
                .iter()
                .map(|name| {
                    let v = &self.map[name];
                    let after = v.seen.or_else(|| v.query.stream().and_then(|s| s.after));
                    let read = if after.is_some() {
                        v.forward.as_ref().unwrap_or(&v.query)
                    } else {
                        &v.query
                    };
                    (read, after)
                })
                .collect::<Vec<_>>();
            let pages = match query::batch(app, req, &group, &reads) {
                Ok(p) => p,
                Err(e) if e.0 == 401 => return Err(e),
                Err(e) => names
                    .iter()
                    .map(|_| Err(Error(e.0, e.1, e.2.clone())))
                    .collect(),
            };
            let mut changes = vec![];
            for (name, page) in names.into_iter().zip(pages) {
                let v = self.map.get_mut(&name).unwrap();
                match page {
                    Err(e) => {
                        changes.push(json!({"view":name,"error":e.1,"message":e.2,"closed":true}));
                        self.map.remove(&name);
                    }
                    Ok(p) => {
                        if let Some(rev) = p.membership_rev
                            && v.membership_rev.is_some_and(|prev| prev != rev)
                        {
                            // Subtree membership changed (move/delete): re-read
                            // a fresh full snapshot and emit with `reset: true`.
                            match query::batch(app, req, &group, &[(&v.query, None)]) {
                                Ok(mut fresh) => {
                                    if let Some(Ok(fp)) = fresh.pop()
                                        && let Some(n) = fp.through
                                    {
                                        v.seen = Some(n);
                                        v.membership_rev = fp.membership_rev;
                                        let mut change = json!({
                                            "view": name,
                                            "snapshot": fp.items,
                                            "through": n,
                                            "more": fp.more,
                                            "reset": true
                                        });
                                        if let Some(r) = fp.membership_rev {
                                            change["membership_rev"] = json!(r);
                                        }
                                        changes.push(change);
                                    }
                                }
                                Err(e) if e.0 == 401 => return Err(e),
                                Err(e) => {
                                    changes.push(json!({"view":name,"error":e.1,"message":e.2,"closed":true}));
                                    self.map.remove(&name);
                                }
                            }
                            continue;
                        }
                        if p.through.is_none() {
                            retained -= v.bytes;
                            v.bytes = p.items.iter().map(|row| row.to_string().len()).sum();
                            retained += v.bytes;
                            if retained > 32 * 1024 * 1024 {
                                return Err(invalid("Live state exceeds 32 MiB. Narrow views"));
                            }
                        }
                        if p.more
                            && (v.seen.is_some()
                                || v.query.stream().is_some_and(|s| s.after.is_some()))
                        {
                            again.groups.insert(group.clone());
                        }
                        if let Some(change) = v.apply(&name, p) {
                            changes.push(change);
                        }
                    }
                }
            }
            if !changes.is_empty() {
                let mut packet = json!({"changes":changes,"generation":self.generation});
                if group.starts_with("t-") {
                    packet["ting"] = json!(group);
                }
                size += packet.to_string().len();
                if size > 64 * 1024 * 1024 {
                    return Err(invalid("Live response exceeds 64 MiB. Narrow views"));
                }
                packets.push(packet);
            }
        }
        let db = app.db()?;
        auth::user(&db, req)?;
        sessions::optional(&db, req)?;
        // Presence can change without a write when a lease or activity expires.
        let expiry = if presence {
            db.query_row("SELECT min(deadline) FROM (SELECT expires AS deadline FROM leases UNION ALL SELECT last_activity_ms+? FROM participation) WHERE deadline>?",params![sessions::WEEK,started],|r|r.get(0))?
        } else {
            None
        };
        Ok((packets, again, expiry))
    }
}
fn ids(rows: &[Value]) -> Vec<&str> {
    rows.iter().map(|v| v["id"].as_str().unwrap()).collect()
}
impl View {
    fn apply(&mut self, name: &str, p: Page) -> Option<Value> {
        if let Some(n) = p.through {
            if p.membership_rev.is_some() {
                self.membership_rev = p.membership_rev;
            }
            let first = self.seen.replace(n).is_none();
            if first && self.query.stream()?.after.is_none() {
                let mut change = json!({"view":name,"snapshot":p.items,"through":n,"more":p.more});
                if let Some(rev) = p.membership_rev {
                    change["membership_rev"] = json!(rev);
                }
                return Some(change);
            }
            return (first || !p.items.is_empty())
                .then(|| json!({"view":name,"append":p.items,"through":n,"more":p.more}));
        }
        let more = std::mem::replace(&mut self.more, p.more);
        let old = self.state.replace(p.items);
        let rows = self.state.as_ref().unwrap();
        let Some(prev) = old else {
            return Some(json!({"view":name,"snapshot":rows,"more":p.more}));
        };
        if prev == *rows && more == p.more {
            return None;
        }
        let before: Map<_, _> = ids(&prev).into_iter().zip(&prev).collect();
        let order = ids(rows);
        let keys: Set<_> = order.iter().copied().collect();
        let remove = before
            .keys()
            .filter(|k| !keys.contains(**k))
            .collect::<Vec<_>>();
        let upsert = order
            .iter()
            .zip(rows)
            .filter_map(|(k, v)| (before.get(k) != Some(&v)).then_some(v))
            .collect::<Vec<_>>();
        Some(json!({"view":name,"remove":remove,"upsert":upsert,"order":order,"more":p.more}))
    }
}

#[derive(Default)]
struct Dirty {
    all: bool,
    groups: Set<String>,
}
impl Dirty {
    fn mark(&mut self, event: Option<String>) {
        if let Some(ting) = event {
            self.groups.insert(ting);
            self.groups.insert("feed".into());
            self.groups.insert("registry".into());
        } else {
            self.all = true;
        }
    }
    fn pending(&self) -> bool {
        self.all || !self.groups.is_empty()
    }
}

async fn run(
    app: &App,
    ws: &mut WebSocket,
    req: Option<api::Call>,
    mut headers: HeaderMap,
    uri: Uri,
) -> Result<()> {
    let mut rx = app.live.0.subscribe();
    let req = if let Some(req) = req {
        req
    } else {
        let Ok(Some(Ok(Message::Text(text)))) = timeout(Duration::from_secs(5), ws.recv()).await
        else {
            return Err(auth::denied());
        };
        let login: Login = serde_json::from_str(&text).map_err(|_| auth::denied())?;
        headers.insert(
            "authorization",
            format!("Bearer {}", login.token)
                .parse()
                .map_err(|_| auth::denied())?,
        );
        if let Some(id) = login.identity {
            headers.append("x-ting-identity", id.parse().map_err(|_| auth::denied())?);
        }
        for (k, v) in login.proof {
            if !matches!(
                k.as_str(),
                "signature" | "signature-input" | "content-digest" | "x-ting-keys"
            ) {
                return Err(auth::denied());
            }
            headers.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).map_err(|_| auth::denied())?,
                v.parse().map_err(|_| auth::denied())?,
            );
        }
        let req = api::parse(app, Method::GET, uri, headers, Map::new(), &[])?;
        auth::user(&*app.db()?, &req)?;
        req
    };
    let req = Arc::new(req);
    // Live sockets end at shutdown; clients reconnect and catch up from SQLite.
    let Some(_guard) = app.shutdown.guard() else {
        return Ok(());
    };
    let mut views = Views::default();
    let mut dirty = Dirty::default();
    let mut presence = None;
    loop {
        let deadline = presence
            .into_iter()
            .chain(req.auth.expires)
            .min()
            .unwrap_or(i64::MAX);
        let mut edit = None;
        tokio::select! {
            msg=ws.recv()=>match msg{
                Some(Ok(Message::Text(text)))=>edit=Some(text),
                Some(Ok(Message::Ping(_) | Message::Pong(_)))=>continue,
                _=>return Ok(())
            },
            event=rx.recv(),if !dirty.pending()=>{
                dirty.mark(event.unwrap_or(None));
                sleep(Duration::from_millis(10)).await;
                for _ in 0..512{
                    match rx.try_recv(){
                        Ok(e)=>dirty.mark(e),
                        Err(broadcast::error::TryRecvError::Lagged(_))=>dirty.all=true,
                        Err(_)=>break
                    }
                }
                if !dirty.all && !views.map.values().any(|v|dirty.groups.contains(v.query.group())){
                    dirty=Dirty::default();
                    continue;
                }
            },
            _=sleep(Duration::from_millis(deadline.saturating_sub(now()).clamp(0,86400000) as u64))=>{
                dirty.groups.insert("registry".into());
            }
            _=tokio::task::yield_now(),if dirty.pending()=>{}
            _=app.shutdown.wait()=>return Ok(())
        }
        let permit = app
            .dispatch
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| unavailable())?;
        let a = app.clone();
        let r = req.clone();
        let (state, (packets, again, expiry)) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut slugs = slugs::Resolver::default();
            let change = edit
                .map(|text| views.edit(&text, &a, &r, &mut slugs))
                .transpose();
            let (mut packets, again, expiry) = match change {
                Ok(_) => views.refresh(&a, &r, dirty)?,
                Err(e) => (vec![json!({"error":e.1,"message":e.2})], dirty, presence),
            };
            let warnings: Vec<_> = slugs.warnings().collect();
            if !warnings.is_empty() {
                if packets.is_empty() {
                    packets.push(json!({"changes":[],"generation":views.generation}));
                }
                packets[0]["warnings"] = json!(warnings);
            }
            Ok::<_, Error>((views, (packets, again, expiry)))
        })
        .await
        .map_err(|_| unavailable())??;
        views = state;
        dirty = again;
        presence = expiry;
        for packet in packets {
            send(ws, packet).await?;
        }
    }
}
