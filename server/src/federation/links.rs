//! Grants live at the origin. Only the verifier survives an invitation,
//! and only the daemon that redeemed it can recover the original receipt.
use super::*;
use crate::api::Call;
use mount::manage;

const DAY_MS: i64 = 86_400_000;

fn local(db: &Connection, ting: &str) -> Result<()> {
    sessions::target(db, ting, true)?;
    if db
        .prepare_cached("SELECT 1 FROM linked_tings WHERE ting_id=?")?
        .exists([ting])?
    {
        return Err(conflict("Only a ting's origin can issue invitations"));
    }
    Ok(())
}

pub(super) fn issue(db: &Connection, req: &Call, ting: &str) -> Result {
    manage(db, req)?;
    local(db, ting)?;
    wire::public(db)?;
    let invite = secret();
    let expires = now() + DAY_MS;
    db.execute("DELETE FROM invitations WHERE expires_ms<=?", [now()])?;
    db.execute(
        "INSERT INTO invitations(verifier,ting_id,expires_ms) VALUES(?,?,?)",
        params![hash(&invite).as_slice(), ting, expires],
    )?;
    Ok(json!({"invite":invite,"expires_ms":expires}))
}

pub(super) fn redeem(app: &App, peer: &str, invite: &str, until: i64) -> Result {
    if invite.len() != 64 {
        return Err(auth::denied());
    }
    let mut db = app.db()?;
    let tx = db.transaction()?;
    let verifier = hash(invite);
    let (ting, receipt): (String, Option<String>) = tx
        .query_row(
            "SELECT ting_id,link_id FROM invitations WHERE verifier=? AND expires_ms>?",
            params![verifier.as_slice(), now()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(auth::denied)?;
    local(&tx, &ting)?;
    let link = if let Some(link) = receipt {
        // A lost response or a local alias collision may require the same
        // authenticated home to retry. Never restore a revoked grant.
        let live = tx.prepare_cached(
            "SELECT 1 FROM peer_links WHERE id=? AND ting_id=? AND peer=? AND revoked_ms IS NULL",
        )?.exists(params![link, ting, peer])?;
        if !live {
            return Err(auth::denied());
        }
        link
    } else {
        let link = id("link-", 24);
        let inserted = tx.execute(
            "INSERT INTO peer_links(id,ting_id,peer,created_ms) VALUES(?,?,?,?) ON CONFLICT DO NOTHING",
            params![link, ting, peer, now()],
        )?;
        if inserted == 0 {
            return Err(conflict(
                "This installation already has a link. Revoke the existing link first",
            ));
        }
        tx.execute(
            "UPDATE invitations SET link_id=? WHERE verifier=?",
            params![link, verifier.as_slice()],
        )?;
        link
    };
    let mut result = catalog::metadata(&tx, &ting)?;
    result.as_object_mut().unwrap().remove("state");
    result["link"] = json!(link);
    policy::require(now() < until)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn list(db: &Connection, req: &Call, ting: &str) -> Result {
    manage(db, req)?;
    sessions::target(db, ting, false)?;
    let items = db.prepare(
            "SELECT id,peer,created_ms,revoked_ms FROM peer_links WHERE ting_id=? ORDER BY created_ms,id",
        )?
        .query_map([ting], |r| {
            Ok(json!({
                "id": r.get::<_,String>(0)?, "peer": r.get::<_,String>(1)?,
                "created_ms": r.get::<_,i64>(2)?, "revoked_ms": r.get::<_,Option<i64>>(3)?
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    req.page(ting, items)
}

pub(super) enum Revoker<'a> {
    Operator(&'a Call),
    Home(&'a str),
}

pub(super) fn revoke(app: &App, who: Revoker<'_>, link: &str) -> Result {
    let mut db = app.db()?;
    let tx = db.transaction()?;
    let peer = match who {
        Revoker::Operator(req) => {
            manage(&tx, req)?;
            None
        }
        Revoker::Home(peer) => Some(peer),
    };
    let (ting, revoked): (String, i64) = tx.query_row(
        "UPDATE peer_links SET revoked_ms=coalesce(revoked_ms,?1)
        WHERE id=?2 AND (?3 IS NULL OR peer=?3) RETURNING ting_id,revoked_ms",
        params![now(), link, peer],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // An old revoke retry must not evict an actor that has since rejoined
    // under a new link to the same home.
    tx.execute(
        "DELETE FROM joined_tings WHERE ting_id=? AND agent_id IN
        (SELECT agent_id FROM peer_members WHERE link_id=? AND joined)",
        params![ting, link],
    )?;
    tx.execute("UPDATE peer_members SET joined=0 WHERE link_id=?", [link])?;
    tx.commit()?;
    drop(db);
    app.wake();
    app.live.ting(&ting);
    Ok(json!({"id":link,"revoked_ms":revoked}))
}
