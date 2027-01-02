use super::*;
use frame::{Frame, Id};
use rand::RngCore;

fn seed(db: &Connection) -> Result<Option<Id>> {
    Ok(db
        .query_row("SELECT seed FROM installation WHERE singleton=1", [], |r| {
            r.get(0)
        })
        .optional()?)
}

/// Invoked only on local management paths. Fence older binaries in the same
/// transaction as the key creation, including inside an existing transaction.
fn create(db: &Connection) -> Result<Id> {
    let seed = random()?;
    db.pragma_update(None, "user_version", 17)?;
    db.execute(
        "INSERT INTO installation(singleton,seed) VALUES(1,?)",
        [&seed],
    )?;
    Ok(seed)
}

pub(super) fn random() -> Result<Id> {
    let mut data = [0; 32];
    OsRng.try_fill_bytes(&mut data).map_err(|_| unavailable())?;
    Ok(data)
}

pub(super) fn key(db: &Connection, initialize: bool) -> Result<Ed25519KeyPair> {
    let seed = match seed(db)? {
        Some(s) => s,
        None if !initialize => return Err(auth::denied()),
        None if db.is_autocommit() => {
            let tx = db.unchecked_transaction()?;
            let s = create(&tx)?;
            tx.commit()?;
            s
        }
        None => create(db)?,
    };
    Ed25519KeyPair::from_seed_unchecked(&seed).map_err(|_| unavailable())
}

pub(super) fn invitation(request: &Value) -> Option<&str> {
    if request["kind"] != "redeem" || request.as_object()?.len() != 2 {
        return None;
    }
    request["invite"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// Proof of a random key is not permission to occupy replay storage. Check
/// for a known peer or a valid bootstrap invitation first. These are *not*
/// grants to act: the dispatcher still checks the grant and its target at use.
pub(super) fn admit(db: &mut Connection, peer: &str, f: &Frame<'_>, request: &Value) -> Result<()> {
    let tx = db.transaction()?;
    let clock = now();
    let known = if f.tag == frame::BOOTSTRAP {
        let invite = invitation(request).ok_or_else(auth::denied)?;
        tx.prepare_cached(
            "SELECT 1 FROM invitations i LEFT JOIN peer_links l ON l.id=i.link_id
            WHERE i.verifier=? AND i.expires_ms>? AND (i.link_id IS NULL OR l.peer=?)",
        )?
        .exists(params![hash(invite), clock, peer])?
    } else {
        // Revoked peers may need a negative response or a revocation receipt.
        tx.prepare_cached("SELECT 1 FROM peer_links WHERE peer=?")?
            .exists([peer])?
    };
    if !known {
        return Err(auth::denied());
    }
    nonce(&tx, f, clock)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn nonce(db: &Connection, f: &Frame<'_>, clock: i64) -> Result<()> {
    frame::fresh(f.until, clock)?;
    let floor: i64 = db.query_row(
        "SELECT coalesce(max(floor_ms),0) FROM peer_clock",
        [],
        |r| r.get(0),
    )?;
    if f.until <= floor {
        return Err(auth::denied());
    }
    // Safe even if the wall clock moves back after this cleanup or a restart.
    db.execute("DELETE FROM peer_nonces WHERE until_ms<=?", [clock])?;
    db.execute("INSERT INTO peer_clock VALUES(1,?) ON CONFLICT(singleton) DO UPDATE SET floor_ms=excluded.floor_ms WHERE excluded.floor_ms>peer_clock.floor_ms", [clock])?;
    let full: bool = db
        .prepare_cached(
            "SELECT (SELECT count(*) FROM peer_nonces)>=8192 OR
        (SELECT count(*) FROM peer_nonces WHERE peer=?1)>=1024",
        )?
        .query_row([&f.sender], |r| r.get(0))?;
    if full {
        return Err(busy());
    }
    if db.execute(
        "INSERT INTO peer_nonces(peer,nonce,until_ms) VALUES(?,?,?) ON CONFLICT DO NOTHING",
        params![f.sender, f.binding, f.until],
    )? != 1
    {
        return Err(conflict("Peer assertion already used"));
    }
    Ok(())
}
