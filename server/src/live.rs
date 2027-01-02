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
use std::collections::{BTreeMap as Map, BTreeSet as Set, HashMap};
use std::hash::Hash;
use tokio::{
    sync::broadcast,
    time::{sleep, timeout},
};

const MAX_LIVE_PER_CLIENT: usize = 32;
const MAX_LIVE_PER_TOKEN: usize = 1024;
const MAX_LIVE_GLOBAL: usize = 4096;
const MAX_LIVE_PENDING: usize = 64;

#[derive(Clone, Copy)]
pub struct LiveLimits {
    pub per_client: usize,
    pub per_token: usize,
    pub global: usize,
    pub pending: usize,
}
impl Default for LiveLimits {
    fn default() -> Self {
        Self {
            per_client: MAX_LIVE_PER_CLIENT,
            per_token: MAX_LIVE_PER_TOKEN,
            global: MAX_LIVE_GLOBAL,
            pending: MAX_LIVE_PENDING,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Client {
    Actor(String),
    Anonymous(String),
}

#[derive(Default)]
struct LiveState {
    total: usize,
    pending: usize,
    by_token: HashMap<String, usize>,
    by_client: HashMap<Client, usize>,
}

fn dec_map<K: Eq + Hash>(map: &mut HashMap<K, usize>, key: &K) {
    if let Some(n) = map.get_mut(key) {
        *n -= 1;
        if *n == 0 {
            map.remove(key);
        }
    }
}

fn live_busy() -> Error {
    Error(
        429,
        "busy",
        "Too many live connections. Retry shortly.".into(),
    )
}

#[derive(Clone)]
pub struct Connections {
    state: Arc<Mutex<LiveState>>,
    limits: LiveLimits,
}
impl Default for Connections {
    fn default() -> Self {
        Self::with_limits(LiveLimits::default())
    }
}

enum GuardState {
    Pending,
    Authenticated { token: String, client: Client },
}

pub(crate) struct Guard {
    connections: Connections,
    state: GuardState,
}

impl Connections {
    pub fn with_limits(limits: LiveLimits) -> Self {
        Self {
            state: Default::default(),
            limits,
        }
    }

    pub(crate) fn acquire_pending(&self) -> Result<Guard> {
        let mut s = self.state.lock().map_err(|_| unavailable())?;
        if s.pending >= self.limits.pending || s.total >= self.limits.global {
            return Err(live_busy());
        }
        s.pending += 1;
        s.total += 1;
        Ok(Guard {
            connections: self.clone(),
            state: GuardState::Pending,
        })
    }

    pub(crate) fn acquire(&self, token: String, client: Client) -> Result<Guard> {
        let mut s = self.state.lock().map_err(|_| unavailable())?;
        if s.total >= self.limits.global
            || s.by_token.get(&token).copied().unwrap_or(0) >= self.limits.per_token
            || s.by_client.get(&client).copied().unwrap_or(0) >= self.limits.per_client
        {
            return Err(live_busy());
        }
        s.total += 1;
        *s.by_token.entry(token.clone()).or_default() += 1;
        *s.by_client.entry(client.clone()).or_default() += 1;
        Ok(Guard {
            connections: self.clone(),
            state: GuardState::Authenticated { token, client },
        })
    }

    #[cfg(test)]
    pub(crate) fn counts(&self) -> (usize, usize) {
        let s = self.state.lock().unwrap();
        (s.total, s.pending)
    }
}

impl Guard {
    fn authenticate(&mut self, token: String, client: Client) -> Result<()> {
        let mut s = self.connections.state.lock().map_err(|_| unavailable())?;
        debug_assert!(matches!(self.state, GuardState::Pending));
        // `total` already accounts for this upgraded socket.
        if s.by_token.get(&token).copied().unwrap_or(0) >= self.connections.limits.per_token
            || s.by_client.get(&client).copied().unwrap_or(0) >= self.connections.limits.per_client
        {
            return Err(live_busy());
        }
        s.pending -= 1;
        *s.by_token.entry(token.clone()).or_default() += 1;
        *s.by_client.entry(client.clone()).or_default() += 1;
        self.state = GuardState::Authenticated { token, client };
        Ok(())
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Ok(mut s) = self.connections.state.lock() {
            s.total -= 1;
            match &self.state {
                GuardState::Pending => s.pending -= 1,
                GuardState::Authenticated { token, client } => {
                    dec_map(&mut s.by_token, token);
                    dec_map(&mut s.by_client, client);
                }
            }
        }
    }
}

fn authenticate(app: &App, req: &api::Call) -> Result<(String, Client)> {
    let db = app.db()?;
    let token = auth::user(&db, req)?;
    let client = match sessions::optional(&db, req)? {
        Some(actor) => Client::Actor(actor),
        None => Client::Anonymous(token.clone()),
    };
    Ok((token, client))
}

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
    let (req, mut guard) = if headers.contains_key("authorization") {
        let req = api::parse(
            &app,
            Method::GET,
            uri.clone(),
            headers.clone(),
            Map::new(),
            &[],
        )?;
        let (token, client) = authenticate(&app, &req)?;
        let guard = app.live_connections.acquire(token, client)?;
        (Some(req), guard)
    } else {
        (None, app.live_connections.acquire_pending()?)
    };
    Ok(ws
        .max_message_size(128 * 1024)
        .max_frame_size(128 * 1024)
        .on_upgrade(move |mut socket| async move {
            if let Err(e) = run(&app, &mut socket, req, &mut guard, headers, uri).await {
                let _ = send(&mut socket, json!({"error":e.1,"message":e.2})).await;
            }
            // 1012 Service Restart tells clients to reconnect to the next process.
            let frame = app.shutdown.requested().then(|| CloseFrame {
                code: 1012,
                reason: "Server restarting".into(),
            });
            let _ = timeout(Duration::from_secs(1), socket.send(Message::Close(frame))).await;
            drop(guard);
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
    linked_feed_timer: bool,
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
            let q = query::parse_home(app, v)?;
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
            let group = v.query.home_group(app);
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
            // A slow peer must not stall the other windows on this socket.
            // Linked tree/directory streams have no subscription protocol;
            // one-off queries still work. Personal feed windows are local.
            let batch = if app.links.is_linked(&group) {
                Err(federation::operations::unsupported())
            } else {
                query::batch(app, req, &group, &reads)
            };
            let pages = match batch {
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
        let actor = sessions::optional(&db, req)?;
        let feed_can_follow_peer = app.links.any()
            && self.map.values().any(|v| match &v.query {
                Query::Feed(s) => s.ting.as_deref().is_none_or(|t| app.links.is_linked(t)),
                _ => false,
            });
        self.linked_feed_timer = match actor {
            Some(a) if feed_can_follow_peer => router::linked_feed(app, &db, &a)?,
            _ => false,
        };
        // Presence can change without a write when a lease or activity expires.
        let expiry = if presence {
            db.query_row("SELECT min(deadline) FROM (SELECT expires AS deadline FROM leases UNION ALL SELECT last_activity_ms+? FROM participation) WHERE deadline>?",params![sessions::WEEK,started],|r|r.get(0))?
        } else {
            None
        };
        let expiry = expiry
            .into_iter()
            .chain(self.linked_feed_timer.then(|| now() + 2000))
            .min();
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
    guard: &mut Guard,
    mut headers: HeaderMap,
    uri: Uri,
) -> Result<()> {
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
        let (token, client) = authenticate(app, &req)?;
        guard.authenticate(token, client)?;
        req
    };
    let mut rx = app.live.0.subscribe();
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
                if !dirty.all && !views.map.values().any(|v|dirty.groups.contains(v.query.home_group(app))){
                    dirty=Dirty::default();
                    continue;
                }
            },
            _=sleep(Duration::from_millis(deadline.saturating_sub(now()).clamp(0,86400000) as u64))=>{
                dirty.groups.insert("registry".into());
                if views.linked_feed_timer{dirty.groups.insert("feed".into());}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foreign_live_tree_closes_only_its_view_without_contacting_origin() {
        let dir = tempfile::tempdir().unwrap();
        let token = "tok-aaaaaaaaaaaaaaaa.app";
        let app = service::in_process::node(dir.path(), token);
        service::in_process::catalog(&app, "t-local");
        app.links.reserve("t-other".into());
        let mut req = api::Call::test(&app);
        req.path = "live".into();
        req.token = token.into();
        let mut views = Views::default();
        let edit = json!({"replace":{"local":{"type":"tings"},"remote":{"type":"resources","ting":"t-other","path":"/*"}}});
        views
            .edit(&edit.to_string(), &app, &req, &mut Default::default())
            .unwrap();
        let (packets, _, _) = views.refresh(&app, &req, Dirty::default()).unwrap();
        let changes = packets
            .iter()
            .flat_map(|p| p["changes"].as_array().unwrap());
        assert!(changes.clone().any(|v| v["view"] == "remote"
            && v["error"] == "unsupported_link_operation"
            && v["closed"] == true));
        assert!(
            changes
                .into_iter()
                .any(|v| v["view"] == "local" && v["snapshot"][0]["id"] == "t-local")
        );
        assert!(!app.workers.exists("t-other").unwrap());
    }
    #[test]
    fn live_connection_limits_isolate_clients_tokens_and_release_on_drop() {
        let conns = Connections::with_limits(LiveLimits {
            per_client: 2,
            per_token: 3,
            global: 4,
            pending: 2,
        });
        let a1 = conns
            .acquire("tok-1".into(), Client::Actor("iam-a".into()))
            .unwrap();
        let a2 = conns
            .acquire("tok-1".into(), Client::Actor("iam-a".into()))
            .unwrap();
        // Per-client limit reached for iam-a; iam-b on the same token still connects.
        let err = conns
            .acquire("tok-1".into(), Client::Actor("iam-a".into()))
            .err()
            .unwrap();
        assert_eq!((err.0, err.1), (429, "busy"));
        let b1 = conns
            .acquire("tok-1".into(), Client::Actor("iam-b".into()))
            .unwrap();
        // Per-token limit (3) reached for tok-1; tok-2 still connects up to global (4).
        let err = conns
            .acquire("tok-1".into(), Client::Actor("iam-b".into()))
            .err()
            .unwrap();
        assert_eq!((err.0, err.1), (429, "busy"));
        let c1 = conns
            .acquire("tok-2".into(), Client::Anonymous("tok-2".into()))
            .unwrap();
        // Global limit (4) reached; even pending upgrade is refused.
        assert_eq!(conns.acquire_pending().err().unwrap().0, 429);

        // Release one slot from tok-1 and test pending -> authenticated promotion + refusal.
        drop(a1);
        let mut p1 = conns.acquire_pending().unwrap();
        // Promoting p1 into tok-1 fails because tok-1 is at 2 (wait: tok-1 has a2, b1 = 2, so iam-a has 1 -> succeeds!).
        p1.authenticate("tok-1".into(), Client::Actor("iam-a".into()))
            .unwrap();
        // Now tok-1 is back at 3 (a2, b1, p1), global at 4. Drop b1 and test refused promotion.
        drop(b1);
        let mut p2 = conns.acquire_pending().unwrap();
        // iam-a already has 2 (a2, p1), so promoting p2 as iam-a fails with 429 busy.
        assert_eq!(
            p2.authenticate("tok-1".into(), Client::Actor("iam-a".into()))
                .unwrap_err()
                .0,
            429
        );
        // Dropping p2 releases the pending and global counts cleanly.
        drop(p2);
        drop((a2, c1, p1));

        let s = conns.state.lock().unwrap();
        assert_eq!(s.total, 0);
        assert_eq!(s.pending, 0);
        assert!(s.by_token.is_empty());
        assert!(s.by_client.is_empty());
    }
}
