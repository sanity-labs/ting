//! Proof is checked once per HTTP request. The binding and terminal state are
//! checked on every actor resolution, including long poll and live refreshes.
use super::*;
use axum::http::{HeaderMap, Method, Uri};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_NONCES: usize = 1_000_000;
const MAX_NONCES_PER_TOKEN: usize = 250_000;
const MAX_NONCES_PER_KEY: usize = 25_000;

#[derive(Clone, Copy)]
pub struct NonceLimits {
    pub per_key: usize,
    pub per_token: usize,
    pub global: usize,
}
impl Default for NonceLimits {
    fn default() -> Self {
        Self {
            per_key: MAX_NONCES_PER_KEY,
            per_token: MAX_NONCES_PER_TOKEN,
            global: MAX_NONCES,
        }
    }
}

struct NonceEntry {
    expires: u64,
    token: [u8; 16],
    key: [u8; 16],
}

fn tag(prefix: &[u8], value: &[u8]) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(prefix);
    h.update(value);
    h.finalize()[..16].try_into().unwrap()
}

fn dec(counts: &mut HashMap<[u8; 16], usize>, key: [u8; 16]) {
    if let Some(n) = counts.get_mut(&key) {
        *n -= 1;
        if *n == 0 {
            counts.remove(&key);
        }
    }
}

fn nonce_busy() -> Error {
    Error(
        429,
        "busy",
        "Too many recent signed requests. Retry shortly.".into(),
    )
}

// One cache per daemon. A restart forgets nonces but never extends proof validity.
pub struct Nonces {
    entries: HashMap<[u8; 16], NonceEntry>,
    by_token: HashMap<[u8; 16], usize>,
    by_key: HashMap<[u8; 16], usize>,
    // Lower bound on all live entry expirations; prevents repeated O(n) scans within one second.
    next_expiry: u64,
    limits: NonceLimits,
}

impl Default for Nonces {
    fn default() -> Self {
        Self::with_limits(NonceLimits::default())
    }
}

impl Nonces {
    pub fn with_limits(limits: NonceLimits) -> Self {
        Self {
            entries: HashMap::new(),
            by_token: HashMap::new(),
            by_key: HashMap::new(),
            next_expiry: u64::MAX,
            limits,
        }
    }

    fn reserve(
        &mut self,
        nonce: [u8; 16],
        token: [u8; 16],
        key: [u8; 16],
        expires: u64,
        at: u64,
    ) -> Result<()> {
        if expires < at {
            return Err(proof_error());
        }
        if let Some(existing) = self.entries.get(&nonce) {
            if existing.expires >= at {
                return Err(proof_error());
            }
            let old = self.entries.remove(&nonce).unwrap();
            dec(&mut self.by_token, old.token);
            dec(&mut self.by_key, old.key);
        }
        let limits = self.limits;
        let key_full = |s: &Self| s.by_key.get(&key).copied().unwrap_or(0) >= limits.per_key;
        let token_full =
            |s: &Self| s.by_token.get(&token).copied().unwrap_or(0) >= limits.per_token;
        let global_full = |s: &Self| s.entries.len() >= limits.global;
        if key_full(self) || token_full(self) || global_full(self) {
            // Reclaim expired entries on demand, but never evict live ones.
            self.expire(at);
            if key_full(self) || token_full(self) {
                return Err(nonce_busy());
            }
            if global_full(self) {
                return Err(unavailable());
            }
        }
        self.entries.insert(
            nonce,
            NonceEntry {
                expires,
                token,
                key,
            },
        );
        *self.by_token.entry(token).or_default() += 1;
        *self.by_key.entry(key).or_default() += 1;
        self.next_expiry = self.next_expiry.min(expires);
        Ok(())
    }

    pub fn expire(&mut self, at: u64) {
        if at <= self.next_expiry {
            return;
        }
        let by_token = &mut self.by_token;
        let by_key = &mut self.by_key;
        let mut next = u64::MAX;
        self.entries.retain(|_, entry| {
            if entry.expires >= at {
                next = next.min(entry.expires);
                true
            } else {
                dec(by_token, entry.token);
                dec(by_key, entry.key);
                false
            }
        });
        self.next_expiry = next;
    }
}

// All clones of a long poll or socket share this one verified request.
// A second HTTP request always needs a fresh nonce.
pub struct Proof {
    nonces: Arc<Mutex<Nonces>>,
    pub(super) keys: String,
    key_id: [u8; 16],
    nonce: [u8; 16],
    expires: u64,
    admitted: AtomicBool,
}
impl Proof {
    // auth::user holds the registry lock across first admission for this request.
    pub fn admit(&self, token_id: &str) -> Result<()> {
        if self.admitted.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.nonces.lock().map_err(|_| unavailable())?.reserve(
            self.nonce,
            tag(b"token:", token_id.as_bytes()),
            self.key_id,
            self.expires,
            now() as u64 / 1000,
        )?;
        self.admitted.store(true, Ordering::Relaxed);
        Ok(())
    }
}

fn proof_error() -> Error {
    Error(
        403,
        "identity_proof",
        "Identity proof required or invalid. Restore the original Ting identity keys.".into(),
    )
}

pub fn verify(
    app: &App,
    req: &api::Call,
    method: &Method,
    uri: &Uri,
    h: &HeaderMap,
    body: &[u8],
) -> Result<Option<Arc<Proof>>> {
    if !["signature", "signature-input", "x-ting-keys"]
        .iter()
        .any(|&k| h.contains_key(k))
    {
        return Ok(None);
    }
    let get = |k: &str| h.get(k).and_then(|v| v.to_str().ok());
    for &name in ting_proof::FIELDS
        .iter()
        .chain(&["host", "signature", "signature-input"])
    {
        if h.get_all(name).iter().count() > 1 || (h.contains_key(name) && get(name).is_none()) {
            return Err(proof_error());
        }
    }
    let stream = method == Method::PATCH
        && matches!(
            req.path.split('/').collect::<Vec<_>>().as_slice(),
            ["tings", _, "transfers", _, "data"]
        );
    if !stream && get("content-digest") != Some(ting_proof::digest_header(body).as_str()) {
        return Err(proof_error());
    }
    let request = ting_proof::Request {
        method: method.as_str(),
        authority: uri
            .authority()
            .map(|a| a.as_str())
            .or_else(|| get("host"))
            .ok_or_else(proof_error)?,
        target: uri.path_and_query().ok_or_else(proof_error)?.as_str(),
    };
    let time = now() as u64 / 1000;
    let (expires, nonce) = request.verify(get, time).ok_or_else(proof_error)?;
    let keys = get("x-ting-keys").ok_or_else(proof_error)?;
    // A restricted token that cannot choose arbitrary identities shares one per-caller bucket
    // so it cannot bypass its per-key quota by signing non-actor routes with throwaway keys.
    let key_id = match req.auth.fingerprint {
        Some(fp) if req.auth.policy.identity.as_deref() != Some("*") => tag(b"restricted:", &fp),
        _ => tag(b"keys:", keys.as_bytes()),
    };
    Ok(Some(Arc::new(Proof {
        nonces: app.nonces.clone(),
        keys: keys.into(),
        key_id,
        nonce: u128::from_str_radix(nonce, 16)
            .map_err(|_| proof_error())?
            .to_be_bytes(),
        expires,
        admitted: AtomicBool::new(false),
    })))
}

pub fn enrollment_keys(req: &api::Call) -> Result<&str> {
    Ok(&req.proof.as_ref().ok_or_else(proof_error)?.keys)
}

pub fn check(
    req: &api::Call,
    actor: &str,
    saved: Option<&str>,
    closed: Option<i64>,
    reason: Option<String>,
) -> Result<()> {
    let closing = req.method == "POST" && req.path == "iam/close";
    if let Some(saved) = saved {
        if req.proof.as_ref().map(|p| p.keys.as_str()) != Some(saved) {
            return Err(proof_error());
        }
        if !closing && let Some(at) = closed {
            return Err(closed_error(actor, at, reason));
        }
    } else if closing {
        // Legacy actors have no owner proof. Never let a selector claim one.
        return Err(Error(
            403,
            "identity_unprotected",
            "Legacy identity has no registered owner and cannot be closed.".into(),
        ));
    }
    Ok(())
}

fn closed_error(a: &str, at: i64, reason: Option<String>) -> Error {
    let when = chrono::DateTime::from_timestamp_millis(at)
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| at.to_string());
    let mut message = format!("{a} permanently closed at {when}.");
    if let Some(reason) = reason {
        message.push(' ');
        message.push_str(&reason);
    }
    Error(410, "identity_closed", message)
}

pub fn live(db: &Connection, a: &str) -> Result<()> {
    let mut q = db.prepare_cached(
        "SELECT closed_ms,reason FROM agents WHERE agent_id=? AND closed_ms IS NOT NULL",
    )?;
    if let Some(row) = q.query([a])?.next()? {
        return Err(closed_error(a, row.get(0)?, row.get(1)?));
    }
    Ok(())
}

/// A dismissed IAM stays live for inspection and membership, but cannot
/// receive direct messages or connect until recalled.
pub fn available(db: &Connection, a: &str) -> Result<()> {
    let mut q = db.prepare_cached(
        "SELECT closed_ms,reason FROM agents WHERE agent_id=?1 AND
         (closed_ms IS NOT NULL OR EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?1))",
    )?;
    if let Some(row) = q.query([a])?.next()? {
        if let Some(at) = row.get(0)? {
            return Err(closed_error(a, at, row.get(1)?));
        }
        return Err(Error(
            409,
            "actor_dismissed",
            format!("{a} is dismissed. Recall it first."),
        ));
    }
    Ok(())
}

pub fn close(app: &App, req: &api::Call) -> Result {
    policy::require(req.auth.policy.actions.allows("identity.close"))?;
    let reason = req
        .body
        .get("reason")
        .map(|v| v.as_str().ok_or_else(|| invalid("Expected reason text")))
        .transpose()?;
    if let Some(s) = reason {
        check_text(s, 1024, "Closure reason")?;
        if s.chars().any(char::is_control) {
            return Err(invalid("Use a single line of plain text"));
        }
    }
    let (a, receipt) = {
        let mut db = app.db()?;
        let tx = db.transaction()?;
        auth::user(&tx, req)?;
        let a = sessions::resolve(&tx, req, false)?.0;
        if tx.execute(
            "UPDATE agents SET closed_ms=?,reason=? WHERE agent_id=? AND closed_ms IS NULL",
            params![now(), reason, a],
        )? == 1
        {
            tx.execute("DELETE FROM dismissed_actors WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM leases WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM joined_tings WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM actor_slugs WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM actor_commands WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM join_all WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM scanned WHERE agent_id=?", [&a])?;
        }
        let receipt = tx.query_row(
            "SELECT closed_ms,reason FROM agents WHERE agent_id=?",
            [&a],
            |r| {
                Ok(json!({
                    "actor_id": a,
                    "closed_ms": r.get::<_,i64>(0)?,
                    "reason": r.get::<_,Option<String>>(1)?
                }))
            },
        )?;
        tx.commit()?;
        (a, receipt)
    };
    app.wake();
    cleanup(app, &a, true)?;
    Ok(receipt)
}

// Never wait for a ting writer while holding the registry lock. Cleanup is
// idempotent across process death between the separate SQLite commits.
fn cleanup(app: &App, a: &str, notify_peers: bool) -> Result<()> {
    let tings = strings(
        &*app.db()?,
        "SELECT ting_id FROM identity_tings WHERE agent_id=?",
        [a],
    )?;
    let mut pending = false;
    for ting in tings {
        if app.links.is_linked(&ting) {
            // Offline origins must not block local startup, or prevent cleanup
            // in another ting. Keep failed notifications on the durable list.
            if !notify_peers {
                continue;
            }
            if federation::close(app, a, &ting).is_err() {
                pending = true;
                continue;
            }
        } else {
            tree::release_actor(app, &ting, a)?;
        }
        app.db()?.execute(
            "DELETE FROM identity_tings WHERE agent_id=? AND ting_id=?",
            params![a, ting],
        )?;
    }
    if pending {
        // A known, committed local close is not a transient gateway error.
        // Report the failed dependency without triggering a CLI replay loop.
        return Err(Error(
            424,
            "cleanup_pending",
            "IAM permanently closed here; remote cleanup is pending. Retry close to check again."
                .into(),
        ));
    }
    Ok(())
}
pub fn recover(app: &App) -> Result<()> {
    let pending = strings(
        &*app.db()?,
        "SELECT DISTINCT agent_id FROM identity_tings JOIN agents USING(agent_id) WHERE closed_ms IS NOT NULL",
        [],
    )?;
    for a in pending {
        cleanup(app, &a, false)?
    }
    Ok(())
}

/// Reuse the existing closure journal; this is not a delivery pump. No
/// per-IAM work, and not even a registry query on an unlinked installation.
pub fn retry_closures(app: &App) {
    if !app.links.any() {
        return;
    }
    let Ok(db) = app.db() else { return };
    let pending = strings(
        &db,
        "SELECT DISTINCT agent_id FROM identity_tings JOIN agents USING(agent_id)
        JOIN linked_tings USING(ting_id) WHERE closed_ms IS NOT NULL AND scope_id='default'",
        [],
    );
    drop(db);
    if let Ok(pending) = pending {
        for a in pending {
            if app.shutdown.requested() {
                break;
            }
            let _ = cleanup(app, &a, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_expiration_is_inclusive_and_capacity_preserves_live_entries() {
        let mut seen = Nonces::with_limits(NonceLimits {
            per_key: 2,
            per_token: 2,
            global: 1,
        });
        let a = [1; 16];
        let b = [2; 16];
        let t1 = tag(b"token:", b"tok-1");
        let t2 = tag(b"token:", b"tok-2");
        let k1 = tag(b"keys:", b"key-1");
        let k2 = tag(b"keys:", b"key-2");
        seen.reserve(a, t1, k1, 60, 0).unwrap();
        seen.expire(60);
        // Inclusive expiry: still live at t=60, so replay is 403 and global cap is 503.
        assert_eq!(seen.reserve(a, t1, k1, 90, 60).unwrap_err().0, 403);
        assert_eq!(seen.reserve(b, t2, k2, 90, 60).unwrap_err().0, 503);
        assert_eq!(seen.reserve(a, t1, k1, 90, 60).unwrap_err().0, 403);
        // On-demand expiry at t=61 reclaims the expired entry without calling expire() first.
        assert_eq!(seen.reserve(a, t1, k1, 60, 61).unwrap_err().0, 403);
        seen.reserve(b, t2, k2, 90, 61).unwrap();
        assert_eq!(seen.entries.len(), 1);
        assert_eq!(seen.by_token.get(&t1), None);
        assert_eq!(seen.by_token.get(&t2), Some(&1));
    }

    #[test]
    fn nonce_quotas_isolate_keys_and_tokens_without_evicting_live_entries() {
        let mut seen = Nonces::with_limits(NonceLimits {
            per_key: 2,
            per_token: 3,
            global: 5,
        });
        let t1 = tag(b"token:", b"tok-1");
        let t2 = tag(b"token:", b"tok-2");
        let k1 = tag(b"keys:", b"key-1");
        let k2 = tag(b"keys:", b"key-2");
        let k3 = tag(b"keys:", b"key-3");

        // Key k1 fills its per-key quota (2).
        seen.reserve([1; 16], t1, k1, 60, 10).unwrap();
        seen.reserve([2; 16], t1, k1, 60, 10).unwrap();
        let err = seen.reserve([3; 16], t1, k1, 60, 10).unwrap_err();
        assert_eq!((err.0, err.1), (429, "busy"));
        // Live entries are never evicted: replaying [1; 16] still returns 403.
        assert_eq!(seen.reserve([1; 16], t1, k1, 90, 10).unwrap_err().0, 403);

        // Teammate k2 on the SAME token t1 still gets served up to per_token (3).
        seen.reserve([4; 16], t1, k2, 60, 10).unwrap();
        // Now token t1 is at per_token (3); another key k2 cannot exceed t1's budget.
        let err = seen.reserve([5; 16], t1, k2, 60, 10).unwrap_err();
        assert_eq!((err.0, err.1), (429, "busy"));

        // Different token t2 still gets served cleanly.
        seen.reserve([6; 16], t2, k3, 70, 10).unwrap();
        seen.reserve([7; 16], t2, k3, 70, 10).unwrap();

        // At t=61, t1's entries expired while t2's (expires=70) remain live.
        // On-demand expiry frees t1's slots while keeping t2's live nonces protected!
        seen.reserve([8; 16], t1, k1, 120, 61).unwrap();
        assert_eq!(seen.reserve([6; 16], t2, k3, 120, 61).unwrap_err().0, 403);
        assert_eq!(seen.by_token.get(&t1), Some(&1));
        assert_eq!(seen.by_key.get(&k1), Some(&1));
        assert_eq!(seen.by_key.get(&k2), None);
        assert_eq!(seen.by_token.get(&t2), Some(&2));

        // After everything expires, all tracking maps are completely empty.
        seen.expire(121);
        assert!(seen.entries.is_empty());
        assert!(seen.by_token.is_empty());
        assert!(seen.by_key.is_empty());
        assert_eq!(seen.next_expiry, u64::MAX);
    }
}
