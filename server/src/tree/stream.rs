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
const CONTENT_BLOCK: usize = 64 * 1024;

#[derive(Default, Clone)]
pub(crate) struct Transfers {
    active: Arc<Mutex<Map<String, Arc<Mutex<Session>>>>>,
    pins: Arc<Mutex<Map<String, Arc<()>>>>,
}
struct Session {
    ting: String,
    actor: String,
    token: [u8; 32],
    used: Instant,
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
impl Transfers {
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
            .cloned()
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
                        map.retain(|_, s| s.try_lock().map_or(true, |s| s.used.elapsed() < IDLE));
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
    fn check(&mut self, req: &Call, ting_id: &str, actor: &str) -> Result<()> {
        if self.ting != ting_id
            || self.actor != actor
            || self.token != hash(&req.token)
            || self.used.elapsed() >= IDLE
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

pub(crate) fn control(app: &App, req: &Call, ting_id: &str, actor: &str, rest: &[&str]) -> Result {
    policy::require(req.auth.policy.actions.allows("resource.read"))?;
    let mut tree = Tree::open(app, req, ting_id, actor, false)?;
    match (req.method.as_str(), rest) {
        ("POST", []) => {
            let v = &req.body;
            let id = secret();
            let mut result = json!({"id":id,"idle_seconds":IDLE.as_secs()});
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
                _pin: tree.pin,
                data,
            };
            let mut map = app.transfers.active.lock().map_err(|_| unavailable())?;
            if map.len() >= 16 {
                return Err(busy());
            }
            map.insert(id, Arc::new(Mutex::new(session)));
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
            s.check(req, ting_id, actor)?;
            let Data::Receive(upload) = &mut s.data else {
                return Err(missing());
            };
            let out = upload.publish(&mut tree, req)?;
            app.transfers.remove(id)?;
            Ok(out)
        }
        ("DELETE", [id]) => {
            let handle = app.transfers.session(id)?;
            let mut s = handle.try_lock().map_err(|_| busy())?;
            s.check(req, ting_id, actor)?;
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
            let actor = authorize(&app, &req, &ting_id, method == Method::PATCH)?;
            let handle = app.transfers.session(&id)?;
            let mut session = handle.try_lock().map_err(|_| busy())?;
            session.check(&req, &ting_id, &actor)?;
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

enum ContentRange {
    Full,
    Partial(u64, u64),
    Unsatisfiable,
}

fn if_match_allows(raw: Option<&str>, digest: &str) -> bool {
    let Some(raw) = raw else {
        return true;
    };
    let mut rest = files::trim_ows(raw);
    if rest == "*" {
        return true;
    }
    loop {
        rest = files::trim_ows(rest);
        let weak = if let Some(after) = rest.strip_prefix("W/") {
            rest = after;
            true
        } else {
            false
        };
        let Some(after_open) = rest.strip_prefix('"') else {
            return false;
        };
        let Some(end) = after_open.find('"') else {
            return false;
        };
        let tag = &after_open[..end];
        if tag.is_empty() || !tag.bytes().all(files::is_etagc) {
            return false;
        }
        if !weak && tag.eq_ignore_ascii_case(digest) {
            return true;
        }
        rest = files::trim_ows(&after_open[end + 1..]);
        if rest.is_empty() {
            return false;
        }
        let Some(next) = rest.strip_prefix(',') else {
            return false;
        };
        rest = next;
    }
}

fn if_range_allows(headers: &HeaderMap, digest: &str) -> bool {
    let mut all = headers.get_all("if-range").iter();
    let Some(first) = all.next() else {
        return true;
    };
    if all.next().is_some() {
        return false;
    }
    let Ok(raw) = first.to_str() else {
        return false;
    };
    let s = files::trim_ows(raw);
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .is_some_and(|tag| {
            !tag.is_empty() && tag.bytes().all(files::is_etagc) && tag.eq_ignore_ascii_case(digest)
        })
}

fn content_range(headers: &HeaderMap, total: u64, digest: &str) -> ContentRange {
    let mut all = headers.get_all("range").iter();
    let Some(first) = all.next() else {
        return ContentRange::Full;
    };
    if all.next().is_some() {
        return ContentRange::Full;
    }
    if !if_range_allows(headers, digest) {
        return ContentRange::Full;
    }
    let Ok(raw) = first.to_str() else {
        return ContentRange::Full;
    };
    let s = files::trim_ows(raw);
    let Some(spec) = s
        .get(..6)
        .filter(|u| u.eq_ignore_ascii_case("bytes="))
        .map(|_| &s[6..])
    else {
        return ContentRange::Full;
    };
    if spec.contains(',') {
        return ContentRange::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return ContentRange::Full;
    };
    if (a.is_empty() && b.is_empty())
        || !a.bytes().all(|c| c.is_ascii_digit())
        || !b.bytes().all(|c| c.is_ascii_digit())
    {
        return ContentRange::Full;
    }
    if a.is_empty() {
        if total == 0 || b.bytes().all(|c| c == b'0') {
            return ContentRange::Unsatisfiable;
        }
        let suffix = b.parse::<u64>().unwrap_or(u64::MAX);
        ContentRange::Partial(total.saturating_sub(suffix), total)
    } else if b.is_empty() {
        let Ok(start) = a.parse::<u64>() else {
            return ContentRange::Unsatisfiable;
        };
        if start >= total {
            return ContentRange::Unsatisfiable;
        }
        ContentRange::Partial(start, total)
    } else {
        match (a.parse::<u128>(), b.parse::<u128>()) {
            (Ok(f), Ok(l)) if f > l => ContentRange::Full,
            (Ok(f), Ok(l)) => {
                if f >= total as u128 {
                    return ContentRange::Unsatisfiable;
                }
                let start = f as u64;
                let end = l.saturating_add(1).min(total as u128) as u64;
                ContentRange::Partial(start, end)
            }
            _ => ContentRange::Full,
        }
    }
}

fn item_path_for_content(db: &Connection, res_id: &str) -> Result<String> {
    if let Some(p) = db
        .prepare_cached("SELECT path FROM resources WHERE id=?")?
        .query_row([res_id], |r| r.get::<_, String>(0))
        .optional()?
    {
        return Ok(p);
    }
    if let Some(p) = db
        .prepare_cached("SELECT path FROM deleted WHERE id=?")?
        .query_row([res_id], |r| r.get::<_, String>(0))
        .optional()?
    {
        return Ok(p);
    }
    Ok(db
        .prepare_cached(
            "SELECT COALESCE(path, old_path) FROM changes WHERE resource=? ORDER BY commit_seq DESC LIMIT 1",
        )?
        .query_row([res_id], |r| r.get::<_, String>(0))
        .optional()?
        .unwrap_or_default())
}

pub(crate) async fn contents(
    State(app): State<App>,
    Route((ting_id, res_id, blake3)): Route<(String, String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Result<Response> {
    let Ok(stream_permit) = app.content_streams.clone().try_acquire_owned() else {
        return Response::builder()
            .status(StatusCode::SERVICE_UNAVAILABLE)
            .header("Retry-After", "1")
            .header("Cache-Control", "no-store")
            .header("Content-Type", "application/json")
            .body(Body::from(
                json!({
                    "error": "unavailable",
                    "message": "Too many concurrent content streams. Retry shortly."
                })
                .to_string(),
            ))
            .map_err(|_| unavailable());
    };
    let req = api::parse(&app, method.clone(), uri, headers.clone(), Map::new(), &[])?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _stream_permit = stream_permit;
        let mut respond = Some(tx);
        let mut slugs = slugs::Resolver::default();
        let mut run = || -> Result<Response> {
            if !matches!(method, Method::GET | Method::HEAD) {
                return Err(missing());
            }
            let ting_id = slugs
                .resolve(&app, &req, &ting_id)?
                .unwrap_or(&ting_id)
                .to_owned();
            let actor = authorize(&app, &req, &ting_id, false)?;
            if !valid(&res_id, "res-", 8) || blake3::Hash::from_hex(&blake3).is_err() {
                return Err(missing());
            }
            let digest_hex = blake3.to_ascii_lowercase();
            let none_match = files::parse_if_none_match_get(req.if_none_match.as_deref())?;

            let tree = Tree::open(&app, &req, &ting_id, &actor, true)?;
            let rev: i64 = tree
                .db
                .prepare_cached(
                    "SELECT revision FROM versions
                     WHERE id=? AND digest=? AND retained=1 AND (expires IS NULL OR expires>?)
                     ORDER BY revision DESC LIMIT 1",
                )?
                .query_row(params![res_id, digest_hex, tree.at], |r| r.get(0))
                .optional()?
                .ok_or_else(missing)?;
            let file = tree.version(&res_id, rev).map_err(|_| missing())?;
            let path = item_path_for_content(&tree.db, &res_id)?;
            let ctype = files::content_type(&path, file.binary);
            let etag = format!("\"{}\"", file.digest);

            if !if_match_allows(req.if_match.as_deref(), &file.digest) {
                tree.db.execute_batch("ROLLBACK")?;
                drop(tree.pin);
                app.workers.recycle(tree.ting, tree.db);
                return Response::builder()
                    .status(StatusCode::PRECONDITION_FAILED)
                    .header("Cache-Control", "no-store")
                    .header("Content-Type", "application/json")
                    .body(Body::from(
                        json!({
                            "error": "precondition_failed",
                            "message": "If-Match precondition failed"
                        })
                        .to_string(),
                    ))
                    .map_err(|_| unavailable());
            }

            if none_match.matches(&file.digest) {
                tree.db.execute_batch("ROLLBACK")?;
                drop(tree.pin);
                app.workers.recycle(tree.ting, tree.db);
                authorize(&app, &req, &ting_id, false)?;
                return Response::builder()
                    .status(StatusCode::NOT_MODIFIED)
                    .header("ETag", etag)
                    .header("Cache-Control", "private, no-cache")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(Body::empty())
                    .map_err(|_| unavailable());
            }

            if method == Method::HEAD {
                tree.db.execute_batch("ROLLBACK")?;
                drop(tree.pin);
                app.workers.recycle(tree.ting, tree.db);
                authorize(&app, &req, &ting_id, false)?;
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", ctype)
                    .header("ETag", etag)
                    .header("Cache-Control", "private, no-cache")
                    .header("Accept-Ranges", "bytes")
                    .header("Content-Length", file.size)
                    .header("X-Content-Type-Options", "nosniff")
                    .body(Body::empty())
                    .map_err(|_| unavailable());
            }

            let (status, start, end, content_range_header) =
                match content_range(&headers, file.size, &file.digest) {
                    ContentRange::Full => (StatusCode::OK, 0, file.size, None),
                    ContentRange::Partial(start, end) => (
                        StatusCode::PARTIAL_CONTENT,
                        start,
                        end,
                        Some(format!("bytes {start}-{}/{}", end - 1, file.size)),
                    ),
                    ContentRange::Unsatisfiable => {
                        tree.db.execute_batch("ROLLBACK")?;
                        drop(tree.pin);
                        app.workers.recycle(tree.ting, tree.db);
                        return Response::builder()
                            .status(StatusCode::RANGE_NOT_SATISFIABLE)
                            .header("Content-Range", format!("bytes */{}", file.size))
                            .header("Cache-Control", "no-store")
                            .header("Content-Type", "application/json")
                            .body(Body::from(
                                json!({
                                    "error": "range",
                                    "message": "Requested range is not satisfiable"
                                })
                                .to_string(),
                            ))
                            .map_err(|_| unavailable());
                    }
                };

            // Open the stored file before releasing the ting's pin, then release the
            // SQLite reader and pin before sending any bytes.
            let mut reader = file.reader(&tree.blob_dir())?;
            tree.db.execute_batch("ROLLBACK")?;
            drop(tree.pin);
            app.workers.recycle(tree.ting, tree.db);
            if authorize(&app, &req, &ting_id, false)? != actor {
                return Err(missing());
            }

            let mut builder = Response::builder()
                .status(status)
                .header("Content-Type", ctype)
                .header("ETag", etag)
                .header("Cache-Control", "private, no-cache")
                .header("Accept-Ranges", "bytes")
                .header("Content-Length", end - start)
                .header("X-Content-Type-Options", "nosniff");
            if let Some(cr) = content_range_header {
                builder = builder.header("Content-Range", cr);
            }
            if start == end {
                return builder.body(Body::empty()).map_err(|_| unavailable());
            }

            if start != 0 {
                reader.seek(SeekFrom::Start(start)).map_err(blob::storage)?;
            }
            let (sender, receiver) = mpsc::channel::<std::io::Result<Bytes>>(2);
            let body = Body::from_stream(ReceiverStream::new(receiver));
            let mut response = builder.body(body).map_err(|_| unavailable())?;
            slugs.headers(&mut response);
            respond
                .take()
                .unwrap()
                .send(Ok(response))
                .map_err(|_| unavailable())?;

            let rt = tokio::runtime::Handle::current();
            let mut checked = Instant::now();
            let mut recheck = || -> Result<()> {
                if checked.elapsed() >= Duration::from_secs(1) {
                    if authorize(&app, &req, &ting_id, false)? != actor {
                        return Err(missing());
                    }
                    checked = Instant::now();
                }
                Ok(())
            };
            let mut left = end - start;
            let result = (|| -> Result<()> {
                while left > 0 {
                    recheck()?;
                    let mut buf = vec![0; left.min(CONTENT_BLOCK as u64) as usize];
                    reader.read_exact(&mut buf).map_err(blob::storage)?;
                    left -= buf.len() as u64;
                    rt.block_on(timeout(IO_TIMEOUT, sender.send(Ok(buf.into()))))
                        .map_err(|_| unavailable())?
                        .map_err(|_| unavailable())?;
                }
                Ok(())
            })();
            if let Err(e) = result {
                let _ = sender.try_send(Err(std::io::Error::other(e.2)));
            }
            Ok(StatusCode::OK.into_response())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::{A, TING_ID, setup};
    use axum::body::to_bytes;

    async fn call_contents(
        app: &App,
        method: Method,
        res_id: &str,
        blake3: &str,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer key.test".parse().unwrap());
        headers.insert("x-ting-identity", "test".parse().unwrap());
        for (k, v) in extra {
            headers.append(
                axum::http::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        let uri: Uri = format!("/v1/tings/{TING_ID}/contents/{res_id}/{blake3}")
            .parse()
            .unwrap();
        match contents(
            State(app.clone()),
            Route((TING_ID.into(), res_id.into(), blake3.into())),
            method,
            uri,
            headers,
        )
        .await
        {
            Ok(resp) => resp,
            Err(e) => e.into_response(),
        }
    }

    #[test]
    fn content_type_table_handles_passive_active_and_case() {
        assert_eq!(files::content_type("/a/photo.PNG", true), "image/png");
        assert_eq!(files::content_type("/a/photo.jpg", true), "image/jpeg");
        assert_eq!(files::content_type("/a/clip.Mp4", true), "video/mp4");
        assert_eq!(files::content_type("/a/song.WEBA", true), "audio/webm");
        assert_eq!(files::content_type("/a/font.woff2", true), "font/woff2");
        // Executable/active types and PDF stay on the safe fallback.
        for path in [
            "/page.html",
            "/page.HTM",
            "/icon.svg",
            "/data.xml",
            "/app.js",
            "/app.mjs",
            "/doc.pdf",
            "/unknown.xyz",
            "/noext",
        ] {
            assert_eq!(
                files::content_type(path, false),
                "text/plain; charset=utf-8",
                "{path}"
            );
            assert_eq!(
                files::content_type(path, true),
                "application/octet-stream",
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn contents_route_http_table_and_edge_cases() {
        let (_dir, app, mut req) = setup();
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({
            "changes": [
                {"op": "put", "path": "/hello.txt", "content": "0123456789"},
                {"op": "put", "path": "/empty.txt", "content": ""},
                {"op": "put", "path": "/other.txt", "content": "different"},
                {"op": "put", "path": "/page.html", "content": "<script>alert(1)</script>"}
            ]
        });
        let committed = request(&app, &req, TING_ID, A, "files").unwrap();
        let files_arr = committed["files"].as_array().unwrap();
        let hello_id = files_arr[0]["id"].as_str().unwrap().to_owned();
        let hello_hash = files_arr[0]["blake3"].as_str().unwrap().to_owned();
        let empty_id = files_arr[1]["id"].as_str().unwrap().to_owned();
        let empty_hash = files_arr[1]["blake3"].as_str().unwrap().to_owned();
        let other_hash = files_arr[2]["blake3"].as_str().unwrap().to_owned();
        let html_id = files_arr[3]["id"].as_str().unwrap().to_owned();
        let html_hash = files_arr[3]["blake3"].as_str().unwrap().to_owned();
        let etag = format!("\"{hello_hash}\"");

        // 200 full file
        let r = call_contents(&app, Method::GET, &hello_id, &hello_hash, &[]).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["etag"], etag);
        assert_eq!(r.headers()["cache-control"], "private, no-cache");
        assert_eq!(r.headers()["accept-ranges"], "bytes");
        assert_eq!(r.headers()["content-length"], "10");
        assert_eq!(r.headers()["x-content-type-options"], "nosniff");
        assert_eq!(r.headers()["content-type"], "text/plain; charset=utf-8");
        assert_eq!(
            to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
            b"0123456789"
        );

        // HTML stays text/plain with nosniff
        let r = call_contents(&app, Method::GET, &html_id, &html_hash, &[]).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-type"], "text/plain; charset=utf-8");
        assert_eq!(r.headers()["x-content-type-options"], "nosniff");

        // 206 single ranges: closed, open, suffix, end shortened, last byte
        for (hdr, expected_cr, expected_body) in [
            ("bytes=0-3", "bytes 0-3/10", b"0123".as_slice()),
            ("bytes=7-", "bytes 7-9/10", b"789".as_slice()),
            ("bytes=-4", "bytes 6-9/10", b"6789".as_slice()),
            ("bytes=5-999", "bytes 5-9/10", b"56789".as_slice()),
            ("bytes=9-9", "bytes 9-9/10", b"9".as_slice()),
        ] {
            let r =
                call_contents(&app, Method::GET, &hello_id, &hello_hash, &[("range", hdr)]).await;
            assert_eq!(r.status(), 206, "{hdr}");
            assert_eq!(r.headers()["content-range"], expected_cr, "{hdr}");
            assert_eq!(
                r.headers()["content-length"],
                expected_body.len().to_string(),
                "{hdr}"
            );
            assert_eq!(r.headers()["etag"], etag);
            assert_eq!(r.headers()["cache-control"], "private, no-cache");
            assert_eq!(
                to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
                expected_body,
                "{hdr}"
            );
        }

        // 416 unsatisfiable ranges and empty file ranges
        for hdr in ["bytes=10-10", "bytes=10-", "bytes=-0"] {
            let r =
                call_contents(&app, Method::GET, &hello_id, &hello_hash, &[("range", hdr)]).await;
            assert_eq!(r.status(), 416, "{hdr}");
            assert_eq!(r.headers()["content-range"], "bytes */10", "{hdr}");
        }
        let r = call_contents(&app, Method::GET, &empty_id, &empty_hash, &[]).await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-length"], "0");
        assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());
        for hdr in ["bytes=0-0", "bytes=0-", "bytes=-1"] {
            let r =
                call_contents(&app, Method::GET, &empty_id, &empty_hash, &[("range", hdr)]).await;
            assert_eq!(r.status(), 416, "empty {hdr}");
            assert_eq!(r.headers()["content-range"], "bytes */0", "empty {hdr}");
        }

        // Ignored ranges -> 200
        for hdr in [
            "bytes=0-1, 2-3",
            "items=0-5",
            "bytes=abc-def",
            "bytes=5-2",
            "bytes=-",
        ] {
            let r =
                call_contents(&app, Method::GET, &hello_id, &hello_hash, &[("range", hdr)]).await;
            assert_eq!(r.status(), 200, "ignored {hdr}");
            assert_eq!(
                to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
                b"0123456789"
            );
        }

        // If-None-Match checked before Range -> 304
        for inm in [etag.as_str(), &format!("W/{etag}"), "*"] {
            let r = call_contents(
                &app,
                Method::GET,
                &hello_id,
                &hello_hash,
                &[("if-none-match", inm), ("range", "bytes=0-1")],
            )
            .await;
            assert_eq!(r.status(), 304, "{inm}");
            assert_eq!(r.headers()["etag"], etag);
            assert_eq!(r.headers()["cache-control"], "private, no-cache");
            assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());
        }

        // If-Range: strong match -> 206; weak/other/date -> 200
        let r = call_contents(
            &app,
            Method::GET,
            &hello_id,
            &hello_hash,
            &[("range", "bytes=0-3"), ("if-range", &etag)],
        )
        .await;
        assert_eq!(r.status(), 206);
        assert_eq!(
            to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
            b"0123"
        );
        for ir in [
            format!("W/{etag}"),
            "\"deadbeef\"".into(),
            "Wed, 21 Oct 2015 07:28:00 GMT".into(),
        ] {
            let r = call_contents(
                &app,
                Method::GET,
                &hello_id,
                &hello_hash,
                &[("range", "bytes=0-3"), ("if-range", &ir)],
            )
            .await;
            assert_eq!(r.status(), 200, "if-range {ir}");
            assert_eq!(
                to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
                b"0123456789"
            );
        }

        // If-Match: strong match / * -> 200; mismatch / weak -> 412
        let r = call_contents(
            &app,
            Method::GET,
            &hello_id,
            &hello_hash,
            &[("if-match", &etag)],
        )
        .await;
        assert_eq!(r.status(), 200);
        for im in ["\"other\"", &format!("W/{etag}")] {
            let r = call_contents(
                &app,
                Method::GET,
                &hello_id,
                &hello_hash,
                &[("if-match", im)],
            )
            .await;
            assert_eq!(r.status(), 412, "if-match {im}");
        }

        // HEAD ignores Range and returns full Content-Length with empty body
        let r = call_contents(
            &app,
            Method::HEAD,
            &hello_id,
            &hello_hash,
            &[("range", "bytes=0-1")],
        )
        .await;
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["content-length"], "10");
        assert_eq!(r.headers()["etag"], etag);
        assert!(to_bytes(r.into_body(), 1024).await.unwrap().is_empty());

        // Another resource's hash -> 404 (even with If-None-Match: *)
        let r = call_contents(
            &app,
            Method::GET,
            &hello_id,
            &other_hash,
            &[("if-none-match", "*")],
        )
        .await;
        assert_eq!(r.status(), 404);
    }

    #[tokio::test]
    async fn contents_route_deleted_expired_blob_permissions_and_proof_tampering() {
        let (_dir, mut app, mut req) = setup();
        app.retention = 10_000;

        // Write a binary >64 KiB blob as /clip.MP4
        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut tree = Tree::open(&app, &req, TING_ID, A, false).unwrap();
        tree.put("/clip.MP4", &payload).unwrap();
        let node = tree.node("/clip.MP4").unwrap();
        let clip_id = node.id.clone();
        let clip_hash = node.file.as_ref().unwrap().digest.clone();
        tree.finish(&req, json!({})).unwrap();

        // Delete /clip.MP4; retained version is still readable and keeps video/mp4 from last path
        req.method = "POST".into();
        req.path = format!("tings/{TING_ID}/files");
        req.body = json!({"changes": [{"op": "delete", "path": "/clip.MP4"}]});
        request(&app, &req, TING_ID, A, "files").unwrap();

        let r = call_contents(
            &app,
            Method::GET,
            &clip_id,
            &clip_hash,
            &[("range", "bytes=65530-65549")],
        )
        .await;
        assert_eq!(r.status(), 206);
        assert_eq!(r.headers()["content-type"], "video/mp4");
        assert_eq!(
            to_bytes(r.into_body(), 1024).await.unwrap().as_ref(),
            &payload[65530..65550]
        );

        // Expire the version -> 404
        app.workers
            .run(TING_ID, |db| {
                db.execute("UPDATE versions SET expires=1 WHERE id=?", [&clip_id])?;
                Ok(())
            })
            .unwrap();
        let r = call_contents(&app, Method::GET, &clip_id, &clip_hash, &[]).await;
        assert_eq!(r.status(), 404);

        // Write a fresh file for permission, concurrency, and proof tests
        req.body = json!({"changes": [{"op": "put", "path": "/pic.png", "content": "abcde"}]});
        let out = request(&app, &req, TING_ID, A, "files").unwrap();
        let pic_id = out["files"][0]["id"].as_str().unwrap().to_owned();
        let pic_hash = out["files"][0]["blake3"].as_str().unwrap().to_owned();

        // Restricted token without resource.read -> 403
        app.db()
            .unwrap()
            .execute(
                "INSERT INTO tokens VALUES('tok-0123456789abcdef',?,'user',0,0,NULL)",
                [hash("parent").as_slice()],
            )
            .unwrap();
        let mut issue_req = req.clone();
        issue_req.body = json!({
            "identity": "*",
            "tings": "*",
            "users": "*",
            "actions": ["message.send"]
        });
        let restricted_tok =
            restricted::issue(&app, &issue_req, "tok-0123456789abcdef").unwrap()["token"]
                .as_str()
                .unwrap()
                .to_owned();
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            format!("Bearer {restricted_tok}").parse().unwrap(),
        );
        h.insert("x-ting-identity", "test".parse().unwrap());
        let uri: Uri = format!("/v1/tings/{TING_ID}/contents/{pic_id}/{pic_hash}")
            .parse()
            .unwrap();
        let resp = contents(
            State(app.clone()),
            Route((TING_ID.into(), pic_id.clone(), pic_hash.clone())),
            Method::GET,
            uri.clone(),
            h,
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), 403);

        // Tampered Range or If-Range on a signed request -> 401
        let key = ring::signature::Ed25519KeyPair::from_seed_unchecked(&[3; 32]).unwrap();
        let keys = ting_proof::public_keys(&key, [4; 32]);
        let digest = ting_proof::digest_header(b"");
        let target = format!("/v1/tings/{TING_ID}/contents/{pic_id}/{pic_hash}");
        let proof_req = ting_proof::Request {
            method: "GET",
            authority: "127.0.0.1:7744",
            target: &target,
        };
        let now_s = now() as u64 / 1000;
        let nonce = "0123456789abcdef0123456789abcdef";
        let etag = format!("\"{pic_hash}\"");
        for tamper_header in ["range", "if-range"] {
            let mut h = HeaderMap::new();
            h.insert("host", "127.0.0.1:7744".parse().unwrap());
            h.insert("authorization", "Bearer key.test".parse().unwrap());
            h.insert("x-ting-identity", "test".parse().unwrap());
            h.insert("range", "bytes=0-1".parse().unwrap());
            h.insert("if-range", etag.parse().unwrap());
            h.insert("x-ting-keys", keys.parse().unwrap());
            h.insert("content-digest", digest.parse().unwrap());
            let (input, sig) = proof_req.sign(
                |k| h.get(k).and_then(|v| v.to_str().ok()),
                &key,
                now_s,
                nonce,
            );
            h.insert("signature-input", input.parse().unwrap());
            h.insert("signature", sig.parse().unwrap());
            // Tamper after signing!
            h.insert(tamper_header, "tampered".parse().unwrap());
            let err = contents(
                State(app.clone()),
                Route((TING_ID.into(), pic_id.clone(), pic_hash.clone())),
                Method::GET,
                uri.clone(),
                h,
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, 403, "tampered {tamper_header}");
            assert_eq!(err.1, "identity_proof", "tampered {tamper_header}");
        }

        // Concurrency limit -> 503 with Retry-After
        let held = app.content_streams.acquire_many(64).await.unwrap();
        let r = call_contents(&app, Method::GET, &pic_id, &pic_hash, &[]).await;
        assert_eq!(r.status(), 503);
        assert!(r.headers().contains_key("retry-after"));
        drop(held);
    }
}
