//! Authenticated, point-to-point peer RPC. No client bearer, forwarded headers,
//! caller-provided path, or implicit retries (a lost reply may hide a commit).
use crate::{
    App, Connection, Duration, Error, OptionalExtension, OsRng, Result, Value, auth, conflict,
    hash, invalid, missing, now, params, unavailable,
};
use axum::{
    RequestExt,
    body::to_bytes,
    extract::{Request, State as AxumState},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    net::IpAddr,
    sync::{Arc, Mutex},
};
use tokio::sync::{OnceCell, Semaphore};
mod admission;
pub(crate) mod delegate;
mod frame;
mod large;
#[cfg(test)]
mod large_tests;
mod ssh;
#[cfg(test)]
mod tests;

const GREETING: &[u8; 8] = b"TINGSSH1";
const RECEIPT_LIMIT: usize = large::MANIFEST.div_ceil(3) * 4;
const REQUEST_LIMIT: usize = 2 << 20;
const REPLY_LIMIT: usize = 8 << 20;

#[derive(Clone, Default)]
pub(crate) struct State(Arc<Limits>);
struct Limits {
    incoming: Arc<Semaphore>,
    outgoing: Semaphore,
    feeds: Semaphore,
    stages: Arc<Semaphore>,
    refreshing: Mutex<HashSet<String>>,
    client: OnceCell<reqwest::Client>,
    ssh: ssh::Pool,
    peers: SshPeers,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            incoming: Arc::new(Semaphore::new(4)),
            outgoing: Semaphore::new(4),
            feeds: Semaphore::new(2),
            stages: Arc::new(Semaphore::new(2)),
            refreshing: Default::default(),
            client: OnceCell::new(),
            ssh: Default::default(),
            peers: Default::default(),
        }
    }
}
/// At most one background traversal per actor and two per installation, the
/// same width as feed RPCs. Never queue a job or mark an unattempted source.
pub(crate) struct Refresh(Arc<Limits>, String);
/// An absent list trusts unrestricted link managers to select a destination.
/// An explicit empty set (the `none` switch) disables even saved SSH links.
#[derive(Default)]
pub(crate) struct SshPeers(Option<HashSet<String>>);
impl SshPeers {
    pub(crate) fn parse(entries: &[String]) -> anyhow::Result<Self> {
        if entries.is_empty() {
            return Ok(Self(None));
        }
        let mut peers = HashSet::new();
        if entries != ["none"] {
            for entry in entries {
                let target = crate::ssh_target::Target::parse(entry).ok_or_else(|| {
                    anyhow::anyhow!(
                        "Expected --ssh-peer ssh://[user@]host[:port] or --ssh-peer none alone"
                    )
                })?;
                peers.insert(target.url.to_owned());
            }
        }
        Ok(Self(Some(peers)))
    }
    fn check(&self, target: crate::ssh_target::Target<'_>) -> Result<()> {
        if self
            .0
            .as_ref()
            .is_some_and(|peers| !peers.contains(target.url))
        {
            return Err(Error(
                403,
                "forbidden",
                "SSH destination not permitted by this installation".into(),
            ));
        }
        Ok(())
    }
}

impl State {
    pub(crate) fn with_peers(peers: SshPeers) -> Self {
        Self(Arc::new(Limits {
            peers,
            ..Default::default()
        }))
    }

    pub(crate) fn shutdown(&self) {
        self.0.ssh.shutdown();
    }

    pub(crate) fn refresh(&self, who: &str) -> Option<Refresh> {
        let mut jobs = self.0.refreshing.lock().ok()?;
        if jobs.len() >= 2 || !jobs.insert(who.to_owned()) {
            return None;
        }
        Some(Refresh(self.0.clone(), who.to_owned()))
    }
}
impl Drop for Refresh {
    fn drop(&mut self) {
        self.0
            .refreshing
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}
fn busy() -> Error {
    Error(429, "busy", "Peer transport busy; retry shortly".into())
}
fn oversized() -> Error {
    Error(413, "too_large", "Peer frame exceeds size limit".into())
}
fn lost() -> Error {
    Error(
        502,
        "peer_unavailable",
        "No authenticated reply. A submitted operation may have committed.".into(),
    )
}

/// Installation management only. The inbound endpoint must never generate a key.
pub(super) fn public(db: &Connection) -> Result<String> {
    Ok(STANDARD.encode(admission::key(db, true)?.public_key()))
}

/// Only an origin (scheme, authority, optional trailing slash) is accepted.
/// In particular URL parsing must not silently canonicalize userinfo, a path,
/// whitespace or legacy integer/octal IPv4 shorthand into a valid loopback URL.
pub(super) fn url(input: &str) -> Result<String> {
    if input.starts_with("ssh://") {
        return crate::ssh_target::Target::parse(input)
            .map(|target| target.url.to_owned())
            .ok_or_else(|| invalid("Expected ssh://[user@]host[:port]"));
    }
    let bad =
        || invalid("Expected an SSH or HTTPS origin, or HTTP with a literal loopback address");
    if input.len() > 2048
        || input
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'\\' | b'?' | b'#' | b'@' | b'%'))
    {
        return Err(bad());
    }
    let (scheme, rest) = input.split_once("://").ok_or_else(bad)?;
    let authority = rest.trim_end_matches('/');
    if !matches!(scheme, "https" | "http")
        || authority.is_empty()
        || authority.contains('/')
        || authority.ends_with(':')
    {
        return Err(bad());
    }
    let a = authority
        .parse::<axum::http::uri::Authority>()
        .map_err(|_| bad())?;
    if scheme == "http"
        && !a
            .host()
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return Err(bad());
    }
    let url = reqwest::Url::parse(input).map_err(|_| bad())?;
    if url.host_str().is_none() {
        return Err(bad());
    }
    Ok(url.as_str().trim_end_matches('/').into())
}

/// Keep remote error messages (which might contain secrets or local paths)
/// out of the reply. Only authenticated, enumerated outcomes reach the caller.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Ok(Value),
    Error(u16),
}
impl Reply {
    fn outcome(self) -> Result {
        match self {
            Reply::Ok(v) => Ok(v),
            Reply::Error(s) => Err(match s {
                400 | 422 => invalid("Origin rejected the operation"),
                401 => auth::denied(),
                403 => Error(403, "forbidden", "Operation not permitted by origin".into()),
                404 => missing(),
                409 => conflict("Conflicting operation or state at origin"),
                410 => Error(410, "gone", "No longer available at origin".into()),
                412 => Error(412, "precondition_failed", "[]".into()),
                413 => oversized(),
                429 => busy(),
                501 => Error(501, "unsupported", "Unsupported peer operation".into()),
                _ => lost(),
            }),
        }
    }
}

fn serve_http(app: &App, raw: &[u8]) -> Result<Outgoing> {
    let f = frame::verify(raw, REQUEST_LIMIT)?;
    let key = admission::key(&*app.db()?, false)?;
    let ours = frame::pubid(&key);
    if !match f.tag {
        frame::BOOTSTRAP => f.recipient == [0; 32],
        frame::PINNED => f.recipient == ours,
        _ => false,
    } {
        return Err(auth::denied());
    }
    let peer = STANDARD.encode(f.sender);
    let mut scan = false;
    let mut stage = None;
    let result = (|| {
        if f.sender == ours {
            return Err(invalid("Cannot link an installation to itself"));
        }
        let request: Value =
            serde_json::from_slice(f.payload).map_err(|_| invalid("Invalid peer request"))?;
        if (f.tag == frame::BOOTSTRAP) != (request["kind"] == "redeem") {
            return Err(auth::denied());
        }
        admission::admit(&mut *app.db()?, &peer, &f, &request)?;
        scan = request["kind"] == "operation" && request["op"]["kind"] == "scan";
        if scan && request["op"]["large"] == true {
            // Reserve disk/concurrency capacity BEFORE materializing the copy.
            stage = Some(
                app.links
                    .wire
                    .0
                    .stages
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| busy())?,
            );
        }
        super::receive(app, &peer, f.until, request)
    })();
    frame::fresh(f.until, now())?;
    let binding = Sha256::digest(raw).into();
    let reply = match result {
        Ok(v) => Reply::Ok(v),
        Err(e) => Reply::Error(e.0),
    };
    let sign = |r| {
        frame::sign(
            &key,
            frame::REPLY,
            &f.sender,
            f.until,
            &binding,
            r,
            REPLY_LIMIT,
        )
    };
    match sign(&reply) {
        Ok(raw) => Ok(Outgoing::Frame(raw)),
        Err(_) if let (Some(stage), Reply::Ok(page)) = (stage, &reply) => {
            match large::stage(&key, &f, &binding, page, stage) {
                Ok(output) => Ok(output),
                Err(e) => Ok(Outgoing::Frame(sign(&Reply::Error(e.0))?)),
            }
        }
        // Only a read-only scan can be retried. An oversized ordinary
        // mutation receipt still says nothing about whether it committed.
        Err(_) => Ok(Outgoing::Frame(sign(&Reply::Error(if scan {
            413
        } else {
            502
        }))?)),
    }
}

enum Outgoing {
    Frame(Vec<u8>),
    Copy(large::Export),
}

#[cfg(test)]
fn serve(app: &App, raw: &[u8]) -> Result<Vec<u8>> {
    match serve_http(app, raw)? {
        Outgoing::Frame(frame) => Ok(frame),
        Outgoing::Copy(_) => Err(oversized()),
    }
}

pub(crate) async fn receive(
    AxumState(app): AxumState<App>,
    request: Request,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse;
    let guard = app.shutdown.guard().ok_or_else(unavailable)?;
    let permit = app
        .links
        .wire
        .0
        .incoming
        .clone()
        .try_acquire_owned()
        .map_err(|_| busy())?;
    // Acquire before body collection. Enforce both the local server setting
    // and the protocol cap, including for chunked requests without a length.
    let raw = tokio::time::timeout(
        Duration::from_secs(5),
        to_bytes(request.into_limited_body(), REQUEST_LIMIT),
    )
    .await
    .map_err(|_| Error(408, "timeout", "Peer upload timed out".into()))?
    .map_err(|_| oversized())?;
    let job = tokio::task::spawn_blocking(move || {
        // Cancellation/timeouts don't release capacity while a job is still running.
        let (_permit, _guard) = (permit, guard);
        serve_http(&app, &raw)
    });
    let output = tokio::time::timeout(Duration::from_secs(35), job)
        .await
        .map_err(|_| lost())?
        .map_err(|_| unavailable())??;
    match output {
        Outgoing::Frame(raw) => Ok(raw.into_response()),
        Outgoing::Copy(export) => export.response(),
    }
}

async fn exchange(
    limits: &Limits,
    endpoint: String,
    request: Vec<u8>,
    timeout: Duration,
    large: Option<large::Expected>,
) -> Result<Incoming> {
    let client = limits
        .client
        .get_or_try_init(|| async {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_proxy()
                .connect_timeout(Duration::from_secs(2))
                .pool_idle_timeout(Duration::from_secs(20))
                .pool_max_idle_per_host(2)
                .build()
                .map_err(|_| unavailable())
        })
        .await?;
    let mut response = client
        .post(endpoint)
        .timeout(timeout)
        .header("Content-Type", "application/octet-stream")
        .body(request)
        .send()
        .await
        .map_err(|_| lost())?;
    // Unsigned errors/redirects, even from a pinned URL, are not operation results.
    if response.status() != reqwest::StatusCode::OK {
        return Err(lost());
    }
    if response.headers().contains_key(large::HEADER) {
        let expected = large.ok_or_else(lost)?;
        return Ok(Incoming::Copy(large::download(response, expected).await?));
    }
    if response
        .content_length()
        .is_some_and(|n| n > REPLY_LIMIT as u64)
    {
        return Err(lost());
    }
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| lost())? {
        if chunk.len() > REPLY_LIMIT - raw.len() {
            return Err(lost());
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(Incoming::Frame(raw))
}

#[derive(Debug)]
enum Incoming {
    Frame(Vec<u8>),
    Copy(std::fs::File),
}

fn answer(
    raw: &[u8],
    home: &frame::Id,
    pin: Option<&frame::Id>,
    until: i64,
    binding: &frame::Id,
) -> Result<(String, Reply)> {
    let f = frame::verify(raw, REPLY_LIMIT).map_err(|_| lost())?;
    if f.tag != frame::REPLY
        || f.recipient != *home
        || pin.is_some_and(|p| p != &f.sender)
        || &f.binding != binding
        || f.until != until
    {
        return Err(lost());
    }
    if f.sender == *home {
        return Err(invalid("Cannot link an installation to itself"));
    }
    let reply: Reply = serde_json::from_slice(f.payload).map_err(|_| lost())?;
    frame::fresh(until, now()).map_err(|_| lost())?;
    Ok((STANDARD.encode(f.sender), reply))
}

/// Called on a Tokio blocking thread, outside of registry/actor/ting guards.
/// Never queue behind the peer limit while occupying local dispatch capacity.
pub(super) fn rpc(
    app: &App,
    origin: &str,
    pin: Option<&str>,
    request: Value,
) -> Result<(String, Value)> {
    let limits = &*app.links.wire.0;
    let pin = pin.map(frame::pin).transpose()?;
    if (pin.is_none() && admission::invitation(&request).is_none())
        || (pin.is_some() && request["kind"] == "redeem")
    {
        return Err(auth::denied());
    }
    // Enforce destination policy before generating an installation key or
    // opening or reusing a session, including on restart and deferred cleanup.
    let endpoint = url(origin)?;
    let ssh = crate::ssh_target::Target::parse(&endpoint);
    if let Some(target) = ssh {
        limits.peers.check(target)?;
    }
    let op = request["op"]["kind"].as_str();
    let feed = matches!(op, Some("scan" | "brief"));
    let _feed = if feed {
        Some(limits.feeds.try_acquire().map_err(|_| busy())?)
    } else {
        None
    };
    let _permit = limits.outgoing.try_acquire().map_err(|_| busy())?;
    let _guard = app.shutdown.guard().ok_or_else(unavailable)?;
    let key = admission::key(&*app.db()?, pin.is_none())?;
    let home = frame::pubid(&key);
    if pin == Some(home) {
        return Err(invalid("Cannot link an installation to itself"));
    }
    let large = op == Some("scan") && request["op"]["large"] == true;
    let budget = if large {
        30_000
    } else if feed {
        3_000
    } else if op == Some("exec") {
        30_000
    } else {
        12_000
    };
    let timeout = Duration::from_millis(budget);
    let until = now() + budget as i64;
    let raw = frame::sign(
        &key,
        if pin.is_none() {
            frame::BOOTSTRAP
        } else {
            frame::PINNED
        },
        &pin.unwrap_or([0; 32]),
        until,
        &admission::random()?,
        &request,
        REQUEST_LIMIT,
    )?;
    let binding = Sha256::digest(&raw).into();
    let handle = tokio::runtime::Handle::try_current().map_err(|_| unavailable())?;
    let expected = if large {
        Some(large::Expected {
            home,
            pin: pin.ok_or_else(lost)?,
            until,
            binding,
        })
    } else {
        None
    };
    // Reuse the SSH channel only after verifying this reply against this
    // request. A signed application error is valid; a stale frame is not.
    let verify = |incoming| match incoming {
        Incoming::Frame(raw) => answer(&raw, &home, pin.as_ref(), until, &binding),
        Incoming::Copy(file) => {
            // No parsing or import of partial or unverified payloads.
            let page =
                serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| lost())?;
            frame::fresh(until, now()).map_err(|_| lost())?;
            Ok((STANDARD.encode(pin.ok_or_else(lost)?), Reply::Ok(page)))
        }
    };
    let (peer, reply) = match ssh {
        Some(target) => {
            handle.block_on(limits.ssh.exchange(target, raw, timeout, expected, verify))
        }
        None => verify(handle.block_on(exchange(
            limits,
            format!("{endpoint}/v1/peer"),
            raw,
            timeout,
            expected,
        ))?),
    }?;
    Ok((peer, reply.outcome()?))
}
