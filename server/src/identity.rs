//! Proof is checked once per HTTP request. The binding and terminal state are
//! checked on every actor resolution, including long poll and live refreshes.
use super::*;
use axum::http::{HeaderMap, Method, Uri};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_NONCES: usize = 1_000_000;

// One cache per daemon. A restart forgets nonces but never extends proof validity.
#[derive(Default)]
pub struct Nonces(HashMap<[u8; 16], u64>);

impl Nonces {
    fn reserve(&mut self, nonce: [u8; 16], expires: u64, at: u64, limit: usize) -> Result<()> {
        if expires < at || self.0.get(&nonce).is_some_and(|&until| until >= at) {
            return Err(proof_error());
        }
        // Never evict live entries to make room for a new request.
        if self.0.len() >= limit {
            return Err(unavailable());
        }
        self.0.insert(nonce, expires);
        Ok(())
    }

    pub fn expire(&mut self, at: u64) {
        self.0.retain(|_, until| *until >= at);
    }
}

// All clones of a long poll or socket share this one verified request.
// A second HTTP request always needs a fresh nonce.
pub struct Proof {
    nonces: Arc<Mutex<Nonces>>,
    pub(super) keys: String,
    nonce: [u8; 16],
    expires: u64,
    admitted: AtomicBool,
}
impl Proof {
    // auth::user holds the registry lock across first admission for this request.
    pub fn admit(&self) -> Result<()> {
        if self.admitted.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.nonces.lock().map_err(|_| unavailable())?.reserve(
            self.nonce,
            self.expires,
            now() as u64 / 1000,
            MAX_NONCES,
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
    Ok(Some(Arc::new(Proof {
        nonces: app.nonces.clone(),
        keys: keys.into(),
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
            tx.execute("DELETE FROM leases WHERE agent_id=?", [&a])?;
            tx.execute("DELETE FROM joined_tings WHERE agent_id=?", [&a])?;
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
    cleanup(app, &a)?;
    Ok(receipt)
}

// Never wait for a ting writer while holding the registry lock. Cleanup is
// idempotent across process death between the separate SQLite commits.
fn cleanup(app: &App, a: &str) -> Result<()> {
    let tings = strings(
        &*app.db()?,
        "SELECT ting_id FROM identity_tings WHERE agent_id=?",
        [a],
    )?;
    for ting in tings {
        tree::release_actor(app, &ting, a)?;
        app.db()?.execute(
            "DELETE FROM identity_tings WHERE agent_id=? AND ting_id=?",
            params![a, ting],
        )?;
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
        cleanup(app, &a)?
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_expiration_is_inclusive_and_capacity_preserves_live_entries() {
        let mut seen = Nonces::default();
        let a = [1; 16];
        let b = [2; 16];
        seen.reserve(a, 60, 0, 1).unwrap();
        seen.expire(60);
        assert_eq!(seen.reserve(a, 90, 60, 1).unwrap_err().0, 403);
        assert_eq!(seen.reserve(b, 90, 60, 1).unwrap_err().0, 503);
        assert_eq!(seen.reserve(a, 90, 60, 1).unwrap_err().0, 403);
        seen.expire(61);
        assert_eq!(seen.reserve(a, 60, 61, 1).unwrap_err().0, 403);
        seen.reserve(b, 90, 61, 1).unwrap();
    }
}
