use super::*;
use subtle::ConstantTimeEq;

pub fn denied() -> Error {
    Error(401, "unauthorized", "Invalid or revoked credential".into())
}
pub fn user(db: &Connection, req: &api::Call) -> Result<String> {
    let id = user_token(db, req)?;
    if let Some(proof) = &req.proof {
        proof.admit(&id)?
    }
    Ok(id)
}
fn user_token(db: &Connection, req: &api::Call) -> Result<String> {
    let bearer = &req.token;
    if let Some(parent) = &req.auth.parent {
        if req.auth.expires.is_some_and(|t| now() >= t) {
            return Err(denied());
        }
        let ok:bool=db.prepare_cached("SELECT EXISTS(SELECT 1 FROM tokens WHERE id=? AND revoked_ms IS NULL AND generation=(SELECT generation FROM scope))")?
            .query_row([parent],|r|r.get(0))?;
        if !ok {
            return Err(denied());
        }
        return Ok(parent.clone());
    }
    let (id, secret) = bearer.split_once('.').ok_or_else(denied)?;
    let digest: Vec<u8> = db
        .prepare_cached(
            "SELECT verifier FROM tokens WHERE id=? AND revoked_ms IS NULL
        AND generation=(SELECT generation FROM scope)",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?
        .ok_or_else(denied)?;
    if !bool::from(digest.ct_eq(&hash(secret))) {
        return Err(denied());
    }
    Ok(id.into())
}
pub fn admin(app: &App, req: &api::Call, path: &[&str]) -> Result {
    let mut db = app.db()?;
    if !bool::from(hash(&req.token).ct_eq(&app.admin)) {
        if user(&db, req).is_ok() {
            return Err(Error(403, "forbidden", "Requires the admin key".into()));
        }
        return Err(denied());
    }
    let tx = db.transaction()?;
    let result = match (req.method.as_str(), path) {
        ("POST", ["tokens"]) => {
            let label = req.body["label"].as_str().unwrap_or_default();
            check_text(label, 128, "label")?;
            let key = secret();
            let mut tid = id("tok-", 16);
            while tx.execute(
                "INSERT OR IGNORE INTO tokens VALUES(?,?,?,(SELECT generation FROM scope),?,NULL)",
                params![tid, hash(&key).as_slice(), label, now()],
            )? == 0
            {
                tid = id("tok-", 16)
            }
            json!({"id":tid,"token":format!("{tid}.{key}"),"label":label})
        }
        ("GET", ["tokens"]) => {
            let rows = tx
                .prepare("SELECT id,label,created_ms,revoked_ms FROM tokens ORDER BY id")?
                .query_map([], |r| {
                    Ok(
                        json!({"id":r.get::<_,String>(0)?,"label":r.get::<_,String>(1)?,
                    "created_ms":r.get::<_,i64>(2)?,"revoked_ms":r.get::<_,Option<i64>>(3)?}),
                    )
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            req.page("tokens", rows)?
        }
        ("POST", ["tokens", "revoke-all"]) => {
            tx.execute("UPDATE scope SET generation=generation+1", [])?;
            let n = tx.execute(
                "UPDATE tokens SET revoked_ms=? WHERE revoked_ms IS NULL",
                [now()],
            )?;
            tx.execute("DELETE FROM leases", [])?;
            json!({"revoked":n})
        }
        ("DELETE", ["tokens", id]) => {
            if tx.execute(
                "UPDATE tokens SET revoked_ms=coalesce(revoked_ms,?) WHERE id=?",
                params![now(), id],
            )? == 0
            {
                return Err(missing());
            }
            tx.execute("DELETE FROM leases WHERE token_id=?", [id])?;
            json!({"revoked":id})
        }
        _ => return Err(missing()),
    };
    tx.commit()?;
    if req.method != "GET" {
        app.wake()
    }
    Ok(result)
}
