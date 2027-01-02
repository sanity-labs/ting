//! Persistent, bounded OpenSSH client transport for the stdio peer protocol.
//!
//! One `ssh -T <destination> tingd peer-stdio` process is one session. A
//! session carries one RPC at a time and is then parked for reuse by the same
//! exact destination. Any doubt about the stream (timeout, bad greeting,
//! invalid lengths, EOF, write or size errors, cancellation) kills the process;
//! an RPC is never replayed because its reply was lost, since it may have
//! committed. Idle processes are reaped after five minutes, at shutdown and
//! when the pool is dropped. `ssh` is taken from the daemon's `PATH`.
use super::{
    GREETING, Incoming, RECEIPT_LIMIT, REPLY_LIMIT, REQUEST_LIMIT, busy, invalid, large, lost,
    oversized, unavailable,
};
use crate::{Error, Result, ssh_target::Target};
use std::{
    ffi::OsString,
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, Weak},
    task::{Context, Poll, Waker},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::AbortHandle,
    time::Instant,
};

#[cfg(test)]
mod tests;

const IDLE: Duration = Duration::from_secs(300);
/// Parked sessions across all destinations (the peer limit is four in flight).
const MAX_IDLE: usize = 4;
/// Hard ceiling on concurrently *active* sessions; parked ones are extra.
const MAX_ACTIVE: usize = 4;
const COMMAND: &str = "tingd peer-stdio";
/// Everything else (server secrets, tokens, proxies) is deliberately dropped.
const ENV: [&str; 5] = ["HOME", "PATH", "USER", "LOGNAME", "SSH_AUTH_SOCK"];
/// Security-relevant settings passed after `-T -a -x`. Command-line options beat
/// the operator's ssh_config. `IgnoreUnknown` lets old clients skip newer keys.
const OPTIONS: [&str; 21] = [
    "IgnoreUnknown=UpdateHostKeys,ForkAfterAuthentication,StdinNull",
    "ForkAfterAuthentication=no",
    "StdinNull=no",
    "BatchMode=yes",
    "PreferredAuthentications=publickey",
    "PubkeyAuthentication=yes",
    "PasswordAuthentication=no",
    "HostbasedAuthentication=no",
    "GSSAPIAuthentication=no",
    "StrictHostKeyChecking=yes",
    "UpdateHostKeys=no",
    "RequestTTY=no",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
    "ControlMaster=no",
    "ControlPath=none",
    "ControlPersist=no",
    "PermitLocalCommand=no",
    "ServerAliveInterval=30",
    "ServerAliveCountMax=3",
];

/// Nothing was submitted yet; safe, actionable and free of remote diagnostics.
fn connect_failed() -> Error {
    Error(
        502,
        "peer_unavailable",
        "Could not start SSH delegate. Check passwordless SSH and known_hosts for the daemon account; see tingd skill federation."
            .into(),
    )
}

pub(super) struct Pool(Arc<Inner>);
struct Inner {
    program: OsString,
    /// Arguments before the SSH ones; always empty outside tests.
    prefix: Vec<OsString>,
    idle_for: Duration,
    max_idle: usize,
    active: Arc<Semaphore>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    idle: Vec<Idle>,
    closed: bool,
    next: u64,
}
struct Idle {
    id: u64,
    key: String,
    session: Session,
    _timer: Timer,
}
/// Cancels the idle timer when the session is taken, evicted or dropped.
struct Timer(AbortHandle);
impl Drop for Timer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Default for Pool {
    fn default() -> Self {
        Self::with("ssh".into(), Vec::new(), IDLE, MAX_IDLE)
    }
}

impl Pool {
    fn with(program: OsString, prefix: Vec<OsString>, idle_for: Duration, max_idle: usize) -> Self {
        Self(Arc::new(Inner {
            program,
            prefix,
            idle_for,
            max_idle,
            active: Arc::new(Semaphore::new(MAX_ACTIVE)),
            state: Mutex::default(),
        }))
    }

    /// Send one signed request over a pooled session for this exact
    /// destination and return the verified-length reply. The whole call,
    /// connection setup included, has to finish within `timeout`.
    pub(super) async fn exchange<T>(
        &self,
        target: Target<'_>,
        request: Vec<u8>,
        timeout: Duration,
        expected: Option<large::Expected>,
        verify: impl FnOnce(Incoming) -> Result<T>,
    ) -> Result<T> {
        if request.is_empty() {
            return Err(invalid("Empty peer request"));
        }
        if request.len() > REQUEST_LIMIT {
            return Err(oversized());
        }
        let deadline = Instant::now() + timeout;
        let _active: OwnedSemaphorePermit = self
            .0
            .active
            .clone()
            .try_acquire_owned()
            .map_err(|_| busy())?;
        let mut session = match self.0.take(target.url)? {
            Some(session) => session,
            None => tokio::time::timeout_at(deadline, Session::connect(&self.0, target, timeout))
                .await
                .map_err(|_| connect_failed())??,
        };
        // Dropping the future here (timeout, cancellation or any error below)
        // drops the session, which kills and reaps its process.
        let reply = tokio::time::timeout_at(deadline, session.roundtrip(&request, expected))
            .await
            .map_err(|_| lost())??;
        let verified = verify(reply)?;
        self.0.park(session);
        Ok(verified)
    }

    /// Kill every idle process and refuse further exchanges. In-flight ones
    /// finish or time out and are not parked again.
    pub(super) fn shutdown(&self) {
        let idle = {
            let mut state = self.0.lock();
            state.closed = true;
            std::mem::take(&mut state.idle)
        };
        drop(idle);
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Most recently used live session for this destination. A parked process
    /// that died meanwhile is discarded here: nothing was sent to it yet.
    fn take(&self, key: &str) -> Result<Option<Session>> {
        loop {
            let found = {
                let mut state = self.lock();
                if state.closed {
                    return Err(unavailable());
                }
                state
                    .idle
                    .iter()
                    .rposition(|i| i.key == key)
                    .map(|at| state.idle.remove(at))
            };
            let Some(Idle {
                mut session,
                _timer: timer,
                ..
            }) = found
            else {
                return Ok(None);
            };
            drop(timer);
            if session.alive() {
                return Ok(Some(session));
            }
        }
    }

    fn park(self: &Arc<Self>, session: Session) {
        let mut evicted = Vec::new();
        let rejected = {
            let mut state = self.lock();
            if state.closed {
                Some(session)
            } else {
                state.next += 1;
                let id = state.next;
                // Spawn while locked so an expiry cannot precede the insert.
                let weak: Weak<Inner> = Arc::downgrade(self);
                let idle_for = self.idle_for;
                let timer = tokio::spawn(async move {
                    tokio::time::sleep(idle_for).await;
                    let Some(inner) = weak.upgrade() else { return };
                    let gone = {
                        let mut state = inner.lock();
                        state
                            .idle
                            .iter()
                            .position(|i| i.id == id)
                            .map(|at| state.idle.remove(at))
                    };
                    drop(gone);
                });
                state.idle.push(Idle {
                    id,
                    key: session.key.clone(),
                    session,
                    _timer: Timer(timer.abort_handle()),
                });
                while state.idle.len() > self.max_idle {
                    evicted.push(state.idle.remove(0));
                }
                None
            }
        };
        // Kill outside the lock.
        drop((rejected, evicted));
    }
}

/// Command-line arguments (after the program name) for one destination.
fn argv(target: Target<'_>, connect: Duration) -> Vec<String> {
    let mut args: Vec<String> = ["-T", "-a", "-x"].map(Into::into).into();
    for option in OPTIONS {
        args.extend(["-o".into(), option.into()]);
    }
    let secs = connect.as_secs_f64().ceil().clamp(1.0, 30.0) as u64;
    args.extend(["-o".into(), format!("ConnectTimeout={secs}")]);
    if let Some(port) = target.port {
        args.extend(["-p".into(), port.to_string()]);
    }
    if let Some(user) = target.user {
        args.extend(["-l".into(), user.into()]);
    }
    args.extend(["--".into(), target.host.into(), COMMAND.into()]);
    args
}

struct Session {
    key: String,
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}
#[cfg(unix)]
fn group_id(child: &Child) -> Option<rustix::process::Pid> {
    let pid = i32::try_from(child.id()?).ok()?;
    (pid > 1).then(|| rustix::process::Pid::from_raw(pid))?
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // A ProxyJump or ProxyCommand helper need not exit when its parent
        // dies. The unreaped group leader still owns this PID, so the group
        // cannot have been recycled. Signal before waiting on the leader.
        #[cfg(unix)]
        if let Some(group) = group_id(&child) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.start_kill();
        // Reap promptly; without a runtime, kill_on_drop and Tokio's orphan
        // queue still collect the zombie.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
            });
        }
    }
}

impl Session {
    /// Spawn ssh and read the greeting. No request byte is sent before the
    /// greeting matched, so any failure here has an unambiguous outcome.
    async fn connect(inner: &Inner, target: Target<'_>, timeout: Duration) -> Result<Self> {
        let mut command = Command::new(&inner.program);
        command
            .args(&inner.prefix)
            .args(argv(target, timeout))
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for name in ENV {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        // Keep SSH and its jump helpers separate from the daemon's group.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|_| connect_failed())?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(connect_failed());
        };
        let mut session = Self {
            key: target.url.to_owned(),
            child: Some(child),
            stdin,
            stdout: BufReader::with_capacity(64 << 10, stdout),
        };
        let mut greeting = [0u8; GREETING.len()];
        session
            .stdout
            .read_exact(&mut greeting)
            .await
            .map_err(|_| connect_failed())?;
        if &greeting != GREETING {
            return Err(connect_failed());
        }
        Ok(session)
    }

    /// Whether a parked process is still healthy: running, with nothing to
    /// read (EOF or stray bytes both mean the stream cannot be trusted).
    fn alive(&mut self) -> bool {
        // Don't use try_wait on Unix: reaping would allow the PID to be
        // reused before Drop has stopped the rest of the group.
        #[cfg(unix)]
        {
            use rustix::process::{WaitId, WaitIdOptions as W, waitid};
            let Some(pid) = self.child.as_ref().and_then(group_id) else {
                return false;
            };
            if !matches!(
                waitid(WaitId::Pid(pid), W::EXITED | W::NOHANG | W::NOWAIT),
                Ok(None)
            ) {
                return false;
            }
        }
        #[cfg(not(unix))]
        if !self
            .child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
        {
            return false;
        }
        let mut cx = Context::from_waker(Waker::noop());
        let mut byte = [0u8; 1];
        let mut buf = ReadBuf::new(&mut byte);
        matches!(
            Pin::new(&mut self.stdout).poll_read(&mut cx, &mut buf),
            Poll::Pending
        )
    }

    async fn roundtrip(
        &mut self,
        request: &[u8],
        expected: Option<large::Expected>,
    ) -> Result<Incoming> {
        let len = u32::try_from(request.len()).map_err(|_| oversized())?;
        self.stdin
            .write_all(&len.to_be_bytes())
            .await
            .map_err(|_| lost())?;
        self.stdin.write_all(request).await.map_err(|_| lost())?;
        self.stdin.flush().await.map_err(|_| lost())?;
        read_reply(&mut self.stdout, expected).await
    }
}

/// Read one reply: `u32 receipt length`, `u32 body length`, receipt, body.
/// Bound every length before reading or allocating. Leaves the reader exactly
/// at the end of the reply on success.
async fn read_reply(
    reader: &mut (impl AsyncRead + Unpin),
    expected: Option<large::Expected>,
) -> Result<Incoming> {
    let mut head = [0u8; 8];
    reader.read_exact(&mut head).await.map_err(|_| lost())?;
    let receipt = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let body = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if receipt == 0 {
        if body == 0 || body > REPLY_LIMIT {
            return Err(lost());
        }
        let mut raw = Vec::new();
        (&mut *reader)
            .take(body as u64)
            .read_to_end(&mut raw)
            .await
            .map_err(|_| lost())?;
        if raw.len() != body {
            return Err(lost());
        }
        return Ok(Incoming::Frame(raw));
    }
    // Only a request that asked for a large scan may get a receipt.
    let expected = expected.ok_or_else(lost)?;
    if receipt > RECEIPT_LIMIT || body == 0 || body > large::MAX {
        return Err(lost());
    }
    let mut header = vec![0u8; receipt];
    reader.read_exact(&mut header).await.map_err(|_| lost())?;
    let header = String::from_utf8(header)
        .ok()
        .filter(|h| h.is_ascii())
        .ok_or_else(lost)?;
    Ok(Incoming::Copy(
        large::download_ssh(reader, &header, body, expected).await?,
    ))
}
