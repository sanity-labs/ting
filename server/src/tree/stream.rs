//! HTTP transfers hold descriptors, never a long-lived SQLite transaction.
use super::*;
use axum::{
    body::{Body, Bytes},
    extract::{Path as Route, State},
    http::{HeaderMap, Method, Uri},
};
use std::{io::SeekFrom, time::Instant};
use ting_skills::resources::Entry;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use transfer::Snapshot;

const IDLE: Duration = Duration::from_secs(15 * 60);
const IO_TIMEOUT: Duration = Duration::from_secs(90);
const MAX_BYTES: u64 = 1 << 40;
const BLOCK: usize = 128 * 1024;
const MAX_TRANSFERS_PER_ACTOR: usize = 8;
const MAX_TRANSFERS_PER_TOKEN: usize = 64;
const MAX_TRANSFERS_GLOBAL: usize = 256;

#[derive(Clone, Copy)]
pub(crate) struct TransferLimits {
    pub(crate) per_actor: usize,
    pub(crate) per_token: usize,
    pub(crate) global: usize,
    pub(crate) idle: Duration,
}
impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            per_actor: MAX_TRANSFERS_PER_ACTOR,
            per_token: MAX_TRANSFERS_PER_TOKEN,
            global: MAX_TRANSFERS_GLOBAL,
            idle: IDLE,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Transfers {
    active: Arc<Mutex<Map<String, Slot>>>,
    pins: Arc<Mutex<Map<String, Arc<()>>>>,
    limits: TransferLimits,
}
impl Default for Transfers {
    fn default() -> Self {
        Self::with_limits(TransferLimits::default())
    }
}
struct Slot {
    actor: String,
    token_id: String,
    session: Arc<Mutex<Session>>,
}
struct Session {
    ting: String,
    actor: String,
    token: [u8; 32],
    used: Instant,
    closed: bool,
    _pin: Arc<()>,
    data: Data,
}
enum Data {
    Receive(Box<Upload>),
    Send(Arc<Snapshot>),
}
struct Upload {
    dest: String,
    parents: bool,
    entries: Vec<Entry>,
    base: i64,
    observed: Map<String, Option<i64>>,
    lengths: Vec<Option<u64>>,
    files: Vec<FileData>,
    inline: u64,
    offset: u64,
    current: blob::Spool,
    failed: bool,
}
impl Upload {
    fn finish_file(&mut self, dir: &Path) -> Result<()> {
        let f = std::mem::take(&mut self.current).finish(dir)?;
        if !f.blob() {
            self.inline += f.size;
            if self.inline > BUDGET as u64 {
                return Err(invalid("More than 8 MiB of inline text. Split the copy."));
            }
        }
        self.files.push(f);
        Ok(())
    }
    fn write(&mut self, dir: &Path, mut bytes: &[u8]) -> Result<()> {
        if self.failed {
            return Err(conflict("Failed transfer. Start a new upload."));
        }
        self.failed = true;
        if bytes.len() as u64 > MAX_BYTES - self.offset {
            return Err(invalid("Upload exceeds 1 TiB. Split the transfer."));
        }
        while let Some(&length) = self.lengths.get(self.files.len()) {
            let n = length.map_or(bytes.len(), |size| {
                (size - self.current.len).min(bytes.len() as u64) as usize
            });
            if n > 0 {
                self.current.append(dir, &bytes[..n])?;
                self.offset += n as u64;
                bytes = &bytes[n..];
            }
            if Some(self.current.len) == length {
                self.finish_file(dir)?
            } else {
                break;
            }
        }
        if !bytes.is_empty() {
            return Err(invalid("More data than declared in the manifest"));
        }
        self.failed = false;
        Ok(())
    }
    fn publish(&mut self, t: &mut Tree, req: &Call) -> Result {
        if self.failed || req.body["size"].as_u64() != Some(self.offset) {
            return Err(conflict("Incomplete upload or wrong byte count"));
        }
        let dir = t.blob_dir();
        self.write(&dir, &[])?;
        if self.lengths == [None] && self.files.is_empty() {
            self.failed = true;
            self.finish_file(&dir)?;
            self.failed = false;
        }
        let hashes = req.body["digests"]
            .as_array()
            .ok_or_else(|| invalid("Expected file digests"))?;
        if self.files.len() != self.lengths.len()
            || hashes.len() != self.files.len()
            || self
                .files
                .iter()
                .zip(hashes)
                .any(|(f, h)| h.as_str() != Some(&f.digest))
        {
            return Err(conflict(
                "Incomplete file or BLAKE3 mismatch. Restart the copy.",
            ));
        }
        t.base = self.base;
        t.observed.clone_from(&self.observed);
        t.paths.extend(self.observed.keys().cloned());
        t.validate(&t.db)?;
        t.upload(&self.dest, &self.entries, Some(&self.files), self.parents)?;
        t.finish(req, json!({"reference":format!("{}:{}",t.ting,self.dest)}))
    }
}
fn prune_expired(map: &mut Map<String, Slot>, now: Instant, idle: Duration) {
    map.retain(|_, slot| match slot.session.try_lock() {
        Ok(mut s) => {
            if !s.closed && now.saturating_duration_since(s.used) < idle {
                true
            } else {
                s.closed = true;
                false
            }
        }
        Err(_) => true,
    });
}

fn check_capacity(
    map: &mut Map<String, Slot>,
    actor: &str,
    token_id: &str,
    now: Instant,
    limits: TransferLimits,
) -> Result<()> {
    let over = |map: &Map<String, Slot>| {
        map.len() >= limits.global
            || map.values().filter(|s| s.actor == actor).count() >= limits.per_actor
            || map.values().filter(|s| s.token_id == token_id).count() >= limits.per_token
    };
    if over(map) {
        prune_expired(map, now, limits.idle);
        if over(map) {
            return Err(busy());
        }
    }
    Ok(())
}

impl Transfers {
    pub(crate) fn with_limits(limits: TransferLimits) -> Self {
        Self {
            active: Default::default(),
            pins: Default::default(),
            limits,
        }
    }
    #[cfg(test)]
    pub(crate) fn age_sessions(&self) {
        for slot in self.active.lock().unwrap().values() {
            slot.session.lock().unwrap().used -= self.limits.idle;
        }
    }
    pub(super) fn pin(&self, ting: &str) -> Result<Arc<()>> {
        Ok(self
            .pins
            .lock()
            .map_err(|_| unavailable())?
            .entry(ting.into())
            .or_default()
            .clone())
    }
    fn session(&self, id: &str) -> Result<Arc<Mutex<Session>>> {
        self.active
            .lock()
            .map_err(|_| unavailable())?
            .get(id)
            .map(|slot| slot.session.clone())
            .ok_or_else(missing)
    }
    fn remove(&self, id: &str) -> Result<()> {
        self.active.lock().map_err(|_| unavailable())?.remove(id);
        Ok(())
    }
    pub(crate) fn start(
        &self,
        pool: &workers::Pool,
        shutdown: crate::shutdown::Shutdown,
    ) -> std::io::Result<()> {
        let pool = pool.clone();
        let transfers = self.clone();
        // Exclusive data-directory lock is already held. Live uploads never survive startup.
        for ting in tings(&pool)? {
            let root = pool.dir.join(ting);
            let trash = root.join("reclaim");
            if trash.exists() {
                fs::remove_file(trash)?;
            }
            let dir = root.join("stage");
            if dir.is_dir() {
                fs::remove_dir_all(dir)?;
            }
        }
        std::thread::Builder::new()
            .name("blob-cleanup".into())
            .spawn(move || {
                let mut cycle = 0;
                loop {
                    if let Ok(mut map) = transfers.active.lock() {
                        prune_expired(&mut map, Instant::now(), transfers.limits.idle);
                    }
                    if cycle % 30 == 0
                        && let Ok(names) = tings(&pool)
                    {
                        for ting in names {
                            // Finish the current ting before exit; start no new ones.
                            let Some(_guard) = shutdown.guard() else {
                                break;
                            };
                            if let Err(e) = transfers.collect(&pool, &ting) {
                                eprintln!("Failed to reclaim {ting}: {e:?}");
                            }
                        }
                    }
                    cycle += 1;
                    std::thread::sleep(Duration::from_secs(10));
                }
            })?;
        Ok(())
    }
    pub(super) fn collect(&self, pool: &workers::Pool, ting: &str) -> Result<()> {
        pool.run(ting,|db|{
            db.execute("UPDATE versions SET content=NULL,retained=0 WHERE rowid IN (SELECT rowid FROM versions WHERE expires<=? AND retained=1 LIMIT 256)",[now()])?;
            Ok(())
        })?;
        let root = pool.dir.join(ting).join("blobs");
        if !root.is_dir() {
            return Ok(());
        }
        let db = pool.reader(ting)?;
        let mut query=db.prepare("SELECT EXISTS(SELECT 1 FROM versions WHERE digest=? AND retained=1 AND content IS NULL)")?;
        for bucket in fs::read_dir(root).map_err(blob::storage)? {
            for item in
                fs::read_dir(bucket.map_err(blob::storage)?.path()).map_err(blob::storage)?
            {
                let item = item.map_err(blob::storage)?;
                let digest = item.file_name().to_string_lossy().into_owned();
                if query.query_row([&digest], |r| r.get::<_, bool>(0))? {
                    continue;
                }
                // No tree can acquire a snapshot or publish a digest between
                // the final reference check and detaching this candidate.
                let pins = self.pins.lock().map_err(|_| unavailable())?;
                if pins.get(ting).is_some_and(|p| Arc::strong_count(p) > 1) {
                    continue;
                }
                if !query.query_row([&digest], |r| r.get::<_, bool>(0))? {
                    let trash = pool.dir.join(ting).join("reclaim");
                    fs::rename(item.path(), &trash).map_err(blob::storage)?;
                    drop(pins);
                    fs::remove_file(trash).map_err(blob::storage)?;
                }
            }
        }
        Ok(())
    }
}
fn tings(pool: &workers::Pool) -> std::io::Result<Vec<String>> {
    let mut result = vec![];
    for e in fs::read_dir(&pool.dir)? {
        let path = e?.path();
        if let Some(name) = path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(".sqlite"))
            && valid(name, "t-", 5)
        {
            result.push(name.into())
        }
    }
    Ok(result)
}

impl Session {
    fn check(&mut self, req: &Call, ting_id: &str, actor: &str, idle: Duration) -> Result<()> {
        if self.closed
            || self.ting != ting_id
            || self.actor != actor
            || self.token != hash(&req.token)
            || self.used.elapsed() >= idle
        {
            return Err(missing());
        }
        self.used = Instant::now();
        Ok(())
    }
}
fn busy() -> Error {
    Error(429, "busy", "Transfer busy. Retry shortly.".into())
}

pub(crate) fn control(
    app: &App,
    req: &Call,
    ting_id: &str,
    token_id: &str,
    actor: &str,
    rest: &[&str],
) -> Result {
    policy::require(req.auth.policy.actions.allows("resource.read"))?;
    let mut tree = Tree::open(app, req, ting_id, actor, false)?;
    let idle = app.transfers.limits.idle;
    match (req.method.as_str(), rest) {
        ("POST", []) => {
            {
                let mut map = app.transfers.active.lock().map_err(|_| unavailable())?;
                check_capacity(
                    &mut map,
                    actor,
                    token_id,
                    Instant::now(),
                    app.transfers.limits,
                )?;
            }
            let v = &req.body;
            let id = secret();
            let mut result = json!({"id":id,"idle_seconds":idle.as_secs()});
            let data = if let Some(dest) = v["dest"].as_str() {
                policy::require(tree.write)?;
                let dest = tree.dest(dest, v["name"].as_str().unwrap_or_default())?;
                let entries: Vec<Entry> = serde_json::from_value(v["entries"].clone())
                    .map_err(|_| invalid("Expected file manifest"))?;
                if entries.iter().any(|e| {
                    e.digest
                        .as_ref()
                        .is_some_and(|s| blake3::Hash::from_hex(s).is_err())
                }) {
                    return Err(invalid("Expected 64 hexadecimal digits per BLAKE3 digest"));
                }
                let parents = v["parents"] == true;
                tree.upload(&dest, &entries, None, parents)?;
                let lengths: Vec<_> = entries.iter().filter(|e| !e.dir).map(|e| e.size).collect();
                if lengths.iter().flatten().map(|n| *n as u128).sum::<u128>() > MAX_BYTES as u128 {
                    return Err(invalid("Upload exceeds 1 TiB. Split the transfer."));
                }
                Data::Receive(Box::new(Upload {
                    dest,
                    parents,
                    entries,
                    base: tree.base,
                    observed: tree.observed,
                    lengths,
                    files: vec![],
                    inline: 0,
                    offset: 0,
                    current: Default::default(),
                    failed: false,
                }))
            } else {
                let src = clean(
                    v["source"]
                        .as_str()
                        .ok_or_else(|| invalid("Expected source or dest"))?,
                )?;
                let snap = tree.export(&src, v["recursive"] == true, transfer::version(v)?)?;
                result["entries"] = json!(snap.entries);
                result["name"] = json!(name(&src));
                result["size"] = json!(snap.total);
                Data::Send(Arc::new(snap))
            };
            let session = Session {
                ting: ting_id.into(),
                actor: actor.into(),
                token: hash(&req.token),
                used: Instant::now(),
                closed: false,
                _pin: tree.pin,
                data,
            };
            let mut map = app.transfers.active.lock().map_err(|_| unavailable())?;
            check_capacity(
                &mut map,
                actor,
                token_id,
                Instant::now(),
                app.transfers.limits,
            )?;
            map.insert(
                id,
                Slot {
                    actor: actor.into(),
                    token_id: token_id.into(),
                    session: Arc::new(Mutex::new(session)),
                },
            );
            Ok(result)
        }
        ("POST", [id, "commit"]) => {
            check_text(&req.key, 160, "Idempotency-Key")?;
            policy::require(tree.write)?;
            if let Some(receipt) = tree.receipt(&tree.db, req)? {
                return Ok(receipt);
            }
            let handle = app.transfers.session(id)?;
            let mut s = handle.try_lock().map_err(|_| busy())?;
            if s.closed || s.used.elapsed() >= idle {
                s.closed = true;
                drop(s);
                app.transfers.remove(id)?;
                return Err(missing());
            }
            s.check(req, ting_id, actor, idle)?;
            let Data::Receive(upload) = &mut s.data else {
                return Err(missing());
            };
            let out = upload.publish(&mut tree, req)?;
            s.closed = true;
            drop(s);
            app.transfers.remove(id)?;
            Ok(out)
        }
        ("DELETE", [id]) => {
            let handle = app.transfers.session(id)?;
            let mut s = handle.try_lock().map_err(|_| busy())?;
            if s.closed || s.used.elapsed() >= idle {
                s.closed = true;
                drop(s);
                app.transfers.remove(id)?;
                return Err(missing());
            }
            s.check(req, ting_id, actor, idle)?;
            s.closed = true;
            drop(s);
            app.transfers.remove(id)?;
            Ok(json!({}))
        }
        _ => Err(missing()),
    }
}

fn authorize(app: &App, req: &Call, ting_id: &str, upload: bool) -> Result<String> {
    let actor = {
        let db = app.db()?;
        auth::user(&db, req)?;
        sessions::resolve(&db, req, false)?.0
    };
    let p = access(&*app.db()?, req, ting_id, &actor)?;
    policy::require(
        p.actions.allows("resource.read") && (!upload || p.actions.allows("resource.write")),
    )?;
    Ok(actor)
}

pub(crate) async fn raw(
    State(app): State<App>,
    Route((ting_id, id)): Route<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Result<Response> {
    let req = api::parse(&app, method.clone(), uri, headers.clone(), Map::new(), &[])?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let mut respond = Some(tx);
        let mut slugs = slugs::Resolver::default();
        let run = || -> Result<Response> {
            let ting_id = slugs
                .resolve(&app, &req, &ting_id)?
                .unwrap_or(&ting_id)
                .to_owned();
            if app.links.is_linked(&ting_id) {
                return federation::operations::reject(&app, &req, &ting_id);
            }
            let actor = authorize(&app, &req, &ting_id, method == Method::PATCH)?;
            let handle = app.transfers.session(&id)?;
            let mut session = handle.try_lock().map_err(|_| busy())?;
            let idle = app.transfers.limits.idle;
            if session.closed || session.used.elapsed() >= idle {
                session.closed = true;
                drop(session);
                app.transfers.remove(&id)?;
                return Err(missing());
            }
            session.check(&req, &ting_id, &actor, idle)?;
            // Even a multi-hour stream gets the full idle window after disconnect.
            struct Active<'a>(&'a mut Session);
            impl Drop for Active<'_> {
                fn drop(&mut self) {
                    self.0.used = Instant::now();
                }
            }
            let active = Active(&mut session);
            let dir = app.workers.dir.join(&ting_id);
            let rt = tokio::runtime::Handle::current();
            let mut checked = Instant::now();
            let mut recheck = || -> Result<()> {
                if checked.elapsed() >= Duration::from_secs(1) {
                    if authorize(&app, &req, &ting_id, method == Method::PATCH)? != actor {
                        return Err(missing());
                    }
                    checked = Instant::now();
                }
                Ok(())
            };
            match (&mut active.0.data, method.as_str()) {
                (Data::Receive(up), "HEAD") => {
                    Ok([("Upload-Offset", up.offset.to_string())].into_response())
                }
                (Data::Receive(up), "PATCH") => {
                    if headers
                        .get("upload-offset")
                        .and_then(|v| v.to_str().ok()?.parse().ok())
                        != Some(up.offset)
                    {
                        return Err(conflict(&format!("Expected Upload-Offset {}", up.offset)));
                    }
                    let mut stream = body.into_data_stream();
                    while let Some(frame) = rt
                        .block_on(timeout(IO_TIMEOUT, stream.next()))
                        .map_err(|_| invalid("Upload stalled for 90 seconds"))?
                    {
                        let bytes = frame.map_err(|_| {
                            invalid("Upload interrupted. Check the accepted offset.")
                        })?;
                        for buf in bytes.chunks(BLOCK) {
                            recheck()?;
                            up.write(&dir, buf)?;
                        }
                    }
                    Ok(Json(json!({"offset":up.offset})).into_response())
                }
                (Data::Send(batch), "GET" | "HEAD") => {
                    let (start, end) = range(&headers, batch.total)?;
                    let mut response = Response::builder()
                        .header("Content-Type", "application/octet-stream")
                        .header("Accept-Ranges", "bytes")
                        .header("Content-Length", end - start)
                        .header("Cache-Control", "no-store");
                    if headers.contains_key("range") {
                        response = response.status(206).header(
                            "Content-Range",
                            format!("bytes {start}-{}/{}", end - 1, batch.total),
                        );
                    }
                    let (sender, receiver) = mpsc::channel::<std::io::Result<Bytes>>(2);
                    let body = Body::from_stream(ReceiverStream::new(receiver));
                    let response = response.body(body).map_err(|_| unavailable())?;
                    if method == Method::HEAD {
                        return Ok(response);
                    }
                    let mut response = response;
                    slugs.headers(&mut response);
                    respond
                        .take()
                        .unwrap()
                        .send(Ok(response))
                        .map_err(|_| unavailable())?;
                    let result = download(batch, &dir, start, end, |bytes| {
                        recheck()?;
                        rt.block_on(timeout(IO_TIMEOUT, sender.send(Ok(bytes))))
                            .map_err(|_| unavailable())?
                            .map_err(|_| unavailable())
                    });
                    if let Err(e) = result {
                        let _ = sender.try_send(Err(std::io::Error::other(e.2)));
                    }
                    Ok(StatusCode::OK.into_response())
                }
                _ => Err(missing()),
            }
        };
        let result = run();
        if let Some(tx) = respond {
            let mut response = result.into_response();
            slugs.headers(&mut response);
            let _ = tx.send(Ok(response));
        }
    });
    rx.await.map_err(|_| unavailable())?
}
fn range(headers: &HeaderMap, total: u64) -> Result<(u64, u64)> {
    let Some(range) = headers.get("range") else {
        return Ok((0, total));
    };
    let bad = || {
        Error(
            416,
            "range",
            "Expected a single byte range within the transfer".into(),
        )
    };
    let (a, b) = range
        .to_str()
        .ok()
        .and_then(|s| s.strip_prefix("bytes=")?.split_once('-'))
        .ok_or_else(bad)?;
    let (start, end) = if a.is_empty() {
        (total.saturating_sub(b.parse().map_err(|_| bad())?), total)
    } else {
        (
            a.parse().map_err(|_| bad())?,
            if b.is_empty() {
                total
            } else {
                b.parse::<u64>()
                    .map_err(|_| bad())?
                    .saturating_add(1)
                    .min(total)
            },
        )
    };
    if start >= end {
        return Err(bad());
    }
    Ok((start, end))
}
fn download(
    batch: &Snapshot,
    dir: &Path,
    start: u64,
    end: u64,
    mut send: impl FnMut(Bytes) -> Result<()>,
) -> Result<()> {
    let mut base = 0;
    for f in &batch.files {
        if base >= end {
            break;
        }
        if base + f.size > start && f.size > 0 {
            let mut reader = f.reader(dir)?;
            let skip = start.saturating_sub(base);
            if skip != 0 {
                reader.seek(SeekFrom::Start(skip)).map_err(blob::storage)?;
            }
            let mut left = (end - base).min(f.size) - skip;
            while left > 0 {
                let mut buf = vec![0; left.min(BLOCK as u64) as usize];
                reader.read_exact(&mut buf).map_err(blob::storage)?;
                left -= buf.len() as u64;
                send(buf.into())?;
            }
        }
        base += f.size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_session_handle_is_rejected_after_close() {
        let (_dir, app, req) = crate::tree::tests::setup();
        let handle = Arc::new(Mutex::new(Session {
            ting: crate::tree::tests::TING_ID.into(),
            actor: crate::tree::tests::A.into(),
            token: hash(&req.token),
            used: Instant::now(),
            closed: false,
            _pin: app.transfers.pin(crate::tree::tests::TING_ID).unwrap(),
            data: Data::Send(Default::default()),
        }));
        let stale = handle.clone();
        {
            let mut s = handle.lock().unwrap();
            s.check(
                &req,
                crate::tree::tests::TING_ID,
                crate::tree::tests::A,
                IDLE,
            )
            .unwrap();
            s.closed = true;
        }
        let err = stale
            .lock()
            .unwrap()
            .check(
                &req,
                crate::tree::tests::TING_ID,
                crate::tree::tests::A,
                IDLE,
            )
            .unwrap_err();
        assert_eq!(err.0, 404);
    }
}
