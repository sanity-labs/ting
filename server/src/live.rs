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
                            // Subtree membership changed (move/delete/restore): re-read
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Call;
    use crate::tree::{
        self,
        tests::{A, TING_ID, setup},
    };

    fn refresh_ting(views: &mut Views, app: &App, req: &Call) -> Vec<Value> {
        let mut dirty = Dirty::default();
        dirty.mark(Some(TING_ID.into()));
        let (packets, _, _) = views.refresh(app, req, dirty).unwrap();
        packets
            .into_iter()
            .flat_map(|p| p["changes"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    fn change_for<'a>(changes: &'a [Value], name: &str) -> Option<&'a Value> {
        changes.iter().find(|c| c["view"] == name)
    }

    fn tldrs(change: &Value, key: &str) -> Vec<String> {
        change[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["tldr"].as_str().unwrap().to_owned())
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn subtree_live_views_reset_on_folder_delete_and_file_restore() {
        let (_dir, app, base) = setup();
        let mut req = base.clone();

        // Create /work/spec.md and /other/note.md.
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/work/spec.md", "content": "spec"},
                {"op": "put", "path": "/other/note.md", "content": "note"}
            ]
        });
        let created = tree::request(&app, &req, TING_ID, A, "files").unwrap();
        let spec_id = created["files"][0]["id"].as_str().unwrap().to_owned();
        let spec_rev = created["version"].as_i64().unwrap();
        let work_id = {
            let q = query::parse(json!({"type": "resource", "ting": TING_ID, "path": "/work"}))
                .unwrap();
            query::batch(&app, &base, TING_ID, &[(&q, None)]).unwrap()[0]
                .as_ref()
                .unwrap()
                .items[0]["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        // Post messages to /work/spec.md and /other/note.md.
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/messages");
        req.query.clear();
        req.key = "k-spec".into();
        req.body = json!({"to": ["/work/spec.md"], "tldr": "about-spec"});
        tree::request(&app, &req, TING_ID, A, "messages").unwrap();

        req.key = "k-note".into();
        req.body = json!({"to": ["/other/note.md"], "tldr": "about-note"});
        tree::request(&app, &req, TING_ID, A, "messages").unwrap();

        // Open four subtree views: by folder ID, by folder path, by list [folder_id, /other], and /other alone.
        let mut views = Views::default();
        let mut slugs = slugs::Resolver::default();
        let control = json!({
            "generation": 1,
            "replace": {
                "by_id": {"type": "messages", "ting": TING_ID, "to": work_id, "subtree": true},
                "by_path": {"type": "messages", "ting": TING_ID, "to": "/work", "subtree": true},
                "both": {"type": "messages", "ting": TING_ID, "to": [work_id, "/other"], "subtree": true},
                "other": {"type": "messages", "ting": TING_ID, "to": "/other", "subtree": true}
            }
        })
        .to_string();
        views.edit(&control, &app, &base, &mut slugs).unwrap();
        let init = refresh_ting(&mut views, &app, &base);
        assert_eq!(
            tldrs(change_for(&init, "by_id").unwrap(), "snapshot"),
            vec!["about-spec"]
        );
        assert_eq!(
            tldrs(change_for(&init, "by_path").unwrap(), "snapshot"),
            vec!["about-spec"]
        );
        assert_eq!(
            tldrs(change_for(&init, "both").unwrap(), "snapshot"),
            vec!["about-spec", "about-note"]
        );
        let init_rev = change_for(&init, "by_id").unwrap()["membership_rev"]
            .as_i64()
            .unwrap();

        // Creating a brand-new file in /work must NOT trigger a reset.
        req.path = format!("tings/{TING_ID}/files");
        req.key = "k-new".into();
        req.body = json!({"changes": [{"op": "put", "path": "/work/fresh.md", "content": "new"}]});
        tree::request(&app, &req, TING_ID, A, "files").unwrap();
        let after_create = refresh_ting(&mut views, &app, &base);
        assert!(
            change_for(&after_create, "by_id").is_none(),
            "new file must not reset subtree view: {after_create:?}"
        );
        assert!(change_for(&after_create, "by_path").is_none());

        // Delete /work/spec.md -> by_id, by_path, both all reset without about-spec.
        req.key = "k-del-spec".into();
        req.body = json!({"changes": [{"op": "delete", "path": "/work/spec.md"}]});
        tree::request(&app, &req, TING_ID, A, "files").unwrap();
        let after_del_file = refresh_ting(&mut views, &app, &base);
        let c_id = change_for(&after_del_file, "by_id").unwrap();
        assert_eq!(c_id["reset"], true);
        assert!(tldrs(c_id, "snapshot").is_empty());
        let del_file_rev = c_id["membership_rev"].as_i64().unwrap();
        assert!(del_file_rev > init_rev);
        assert_eq!(
            change_for(&after_del_file, "by_path").unwrap()["reset"],
            true
        );
        assert_eq!(
            tldrs(change_for(&after_del_file, "both").unwrap(), "snapshot"),
            vec!["about-note"]
        );

        // Bug 2: Restoring /work/spec.md must raise membership_rev and reset open views,
        // bringing about-spec back.
        req.path = format!("tings/{TING_ID}/resources");
        req.key = "k-restore-spec".into();
        req.body = json!({"op": "restore", "target": spec_id, "revision": spec_rev});
        tree::request(&app, &req, TING_ID, A, "resources").unwrap();
        let after_restore = refresh_ting(&mut views, &app, &base);
        for name in ["by_id", "by_path"] {
            let c = change_for(&after_restore, name).unwrap();
            assert_eq!(c["reset"], true, "{name} should reset on restore");
            assert_eq!(tldrs(c, "snapshot"), vec!["about-spec"]);
            assert!(c["membership_rev"].as_i64().unwrap() > del_file_rev);
        }
        let c_both = change_for(&after_restore, "both").unwrap();
        assert_eq!(c_both["reset"], true);
        assert_eq!(tldrs(c_both, "snapshot"), vec!["about-spec", "about-note"]);
        assert!(change_for(&after_restore, "other").is_none());

        // Delete /work/spec.md again, then restore it to /other/spec.md -> /other resets too!
        req.path = format!("tings/{TING_ID}/files");
        req.key = "k-del-spec-2".into();
        req.body = json!({"changes": [{"op": "delete", "path": "/work/spec.md"}]});
        tree::request(&app, &req, TING_ID, A, "files").unwrap();
        let _ = refresh_ting(&mut views, &app, &base);

        req.path = format!("tings/{TING_ID}/resources");
        req.key = "k-restore-dest".into();
        req.body = json!({"op": "restore", "target": spec_id, "revision": spec_rev, "dest": "/other/spec.md"});
        tree::request(&app, &req, TING_ID, A, "resources").unwrap();
        let after_dest = refresh_ting(&mut views, &app, &base);
        let c_other = change_for(&after_dest, "other").unwrap();
        assert_eq!(c_other["reset"], true);
        assert_eq!(tldrs(c_other, "snapshot"), vec!["about-spec", "about-note"]);

        // Put a message directly on /work so /work has a visible message before deleting /work itself.
        req.path = format!("tings/{TING_ID}/messages");
        req.key = "k-work-msg".into();
        req.body = json!({"to": ["/work"], "tldr": "about-work"});
        tree::request(&app, &req, TING_ID, A, "messages").unwrap();
        let after_msg = refresh_ting(&mut views, &app, &base);
        assert_eq!(
            tldrs(change_for(&after_msg, "by_id").unwrap(), "append"),
            vec!["about-work"]
        );

        // Bug 1: Deleting the watched folder /work itself (and its remaining child) must reset
        // by_id (missing resource ID!), by_path, and both.
        req.path = format!("tings/{TING_ID}/exec");
        req.key = "k-del-work".into();
        req.body = json!({"script": "rm -r /work"});
        let app_c = app.clone();
        let req_c = req.clone();
        tokio::task::spawn_blocking(move || tree::request(&app_c, &req_c, TING_ID, A, "exec"))
            .await
            .unwrap()
            .unwrap();
        let after_del_folder = refresh_ting(&mut views, &app, &base);
        let c_id = change_for(&after_del_folder, "by_id").unwrap();
        assert_eq!(
            c_id["reset"], true,
            "by_id must reset when watched folder is deleted"
        );
        assert!(tldrs(c_id, "snapshot").is_empty());
        let del_folder_rev = c_id["membership_rev"].as_i64().unwrap();
        assert!(del_folder_rev > 0);
        assert_eq!(
            change_for(&after_del_folder, "by_path").unwrap()["reset"],
            true
        );
        assert!(
            tldrs(
                change_for(&after_del_folder, "by_path").unwrap(),
                "snapshot"
            )
            .is_empty()
        );
        let c_both = change_for(&after_del_folder, "both").unwrap();
        assert_eq!(c_both["reset"], true);
        assert_eq!(tldrs(c_both, "snapshot"), vec!["about-spec", "about-note"]);

        // Recreating /work/fresh.md at /work does not revive deleted folder work_id,
        // and restoring /work by ID (if supported) or creating a new file does not confuse by_id.
        let _ = (work_id, del_folder_rev);
    }
}
