use super::*;
use api::Call;
use rand::seq::SliceRandom;

pub const WEEK: i64 = 168 * 3600 * 1000;
const LEASE: i64 = 45_000;

fn generated() -> String {
    let a = [
        "Eager", "Brave", "Blue", "Sunny", "Swift", "Quiet", "Clever", "Happy", "Calm", "Bright",
        "Warm", "Wild",
    ];
    let b = [
        "Cloud", "Wolf", "Oak", "Fox", "Owl", "Pine", "Star", "Moon", "Lake", "Finch", "Kite",
        "Bear",
    ];
    format!(
        "{} {}",
        a.choose(&mut OsRng).unwrap(),
        b.choose(&mut OsRng).unwrap()
    )
}
fn profile(req: &Call) -> Result<(Option<&str>, Option<&str>)> {
    let field = |name: &str| {
        req.body
            .get(name)
            .map(|v| v.as_str().ok_or_else(|| invalid("Expected text")))
            .transpose()
    };
    let name = field("name")?;
    let desc = field("description")?;
    if let Some(n) = name {
        check_text(n, 128, "name")?
    }
    if desc.is_some_and(|s| s.len() > 4096) {
        return Err(invalid("Description exceeds 4096 bytes"));
    }
    Ok((name, desc))
}
pub fn resolve(db: &Connection, req: &Call, create: bool) -> Result<(String, Option<String>)> {
    let handle = &req.session;
    let h = &req.harness;
    let ext = &req.external;
    if !handle.is_empty() {
        if !h.is_empty() || !ext.is_empty() {
            return Err(invalid("Ambiguous session"));
        }
        let a = db.query_row(
            "SELECT agent_id FROM agents WHERE session_id=? AND scope_id='default'",
            [handle],
            |r| r.get(0),
        )?;
        return Ok((a, None));
    }
    let manual = h.is_empty() && ext.is_empty();
    if !manual {
        if !matches!(h.as_str(), "codex" | "claude" | "opencode") {
            return Err(invalid("Unknown harness"));
        }
        check_text(ext, 512, "conversation ID")?;
        let lookup = "SELECT agent_id FROM agents
                      WHERE scope_id='default' AND harness=? AND external_id=?";
        if let Some(a) = db
            .query_row(lookup, params![h, ext], |r| r.get(0))
            .optional()?
        {
            return Ok((a, None));
        }
    }
    if !create {
        return Err(Error(
            404,
            "no_session",
            "No session. Run nuum join or nuum connect first.".into(),
        ));
    }
    let (name, desc) = profile(req)?;
    let handle = secret();
    let name = name.map(str::to_string).unwrap_or_else(generated);
    let (h, ext) = if manual {
        ("manual", handle.as_str())
    } else {
        (h.as_str(), ext.as_str())
    };
    loop {
        let a = id("iam-", 5);
        let insert =
            "INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description)
                      VALUES(?,?,?,?,?,?) ON CONFLICT(agent_id) DO NOTHING";
        if db.execute(
            insert,
            params![handle, a, h, ext, name, desc.unwrap_or_default()],
        )? == 1
        {
            return Ok((a, manual.then_some(handle)));
        }
    }
}
pub fn target(db: &Connection, uu: &str, write: bool) -> Result<()> {
    if !valid(uu, "uu", 5) {
        return Err(missing());
    }
    let state: String = db.query_row(
        "SELECT state FROM nuums WHERE id=? AND state!='creating'",
        [uu],
        |r| r.get(0),
    )?;
    if write && state != "live" {
        return Err(conflict("Nuum is archived"));
    }
    Ok(())
}
pub fn joined(db: &Connection, a: &str) -> Result<Vec<String>> {
    strings(
        db,
        "SELECT nuum_id FROM joined_nuums WHERE agent_id=? ORDER BY nuum_id",
        [a],
    )
}
pub fn active(db: &Connection, uu: &str, a: &str) -> Result<bool> {
    let sql = "SELECT EXISTS(SELECT 1 FROM participation
               WHERE nuum_id=? AND agent_id=? AND last_connected_ms>?)";
    Ok(db.query_row(sql, params![uu, a, now() - WEEK], |r| r.get(0))?)
}
fn connected(db: &Connection, a: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE agent_id=? AND expires>?)",
        params![a, now()],
        |r| r.get(0),
    )?)
}
pub fn lease(db: &Connection, a: &str, tid: &str, req: &Call) -> Result<()> {
    let sql = "SELECT EXISTS(SELECT 1 FROM leases
        WHERE agent_id=? AND token_id=? AND generation=? AND expires>?)";
    let ok: bool = db.query_row(sql, params![a, tid, req.lease, now()], |r| r.get(0))?;
    if !ok {
        return Err(Error(
            409,
            "stale_lease",
            "Connection expired or superseded".into(),
        ));
    }
    Ok(())
}
fn touch(db: &Connection, a: &str, only: Option<&str>) -> Result<()> {
    db.execute("INSERT INTO participation SELECT nuum_id,agent_id,? FROM joined_nuums
        WHERE agent_id=? AND (?3 IS NULL OR nuum_id=?3)
        ON CONFLICT(nuum_id,agent_id) DO UPDATE SET last_connected_ms=max(last_connected_ms,excluded.last_connected_ms)",
        params![now(),a,only])?;
    Ok(())
}
fn add(db: &Connection, a: &str, uu: &str) -> Result<()> {
    target(db, uu, true)?;
    db.execute(
        "INSERT OR IGNORE INTO joined_nuums VALUES(?,?,?)",
        params![a, uu, id("", 20)],
    )?;
    Ok(())
}
fn snapshot(db: &Connection, a: &str) -> Result {
    let profile = "SELECT display_name,description,harness,
        (SELECT route FROM leases WHERE agent_id=?1 AND expires>?2) FROM agents WHERE agent_id=?1";
    let mut result = db.query_row(profile, params![a, now()], |r| {
        Ok(json!({
            "agent_id": a,
            "name": r.get::<_,String>(0)?,
            "description": r.get::<_,String>(1)?,
            "harness": r.get::<_,String>(2)?,
            "route": r.get::<_,Option<String>>(3)?
        }))
    })?;
    result["connected"] = json!(!result["route"].is_null());
    let sql = "SELECT n.id,n.title,p.last_connected_ms FROM joined_nuums j
             JOIN nuums n ON n.id=j.nuum_id
             LEFT JOIN participation p ON p.agent_id=j.agent_id AND p.nuum_id=j.nuum_id
             WHERE j.agent_id=? ORDER BY n.id";
    let joined = db
        .prepare(sql)?
        .query_map([a], |r| {
            Ok(json!({
                "id": r.get::<_,String>(0)?,
                "title": r.get::<_,String>(1)?,
                "cores": [],
                "last_connected_ms": r.get::<_,Option<i64>>(2)?
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    result["joined"] = Value::Array(joined);
    Ok(result)
}

pub fn change(app: &App, req: &Call, path: &[&str]) -> Result {
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    let tid = auth::user(&db, &req.token)?;
    let op = (req.method.as_str(), path);
    let create = matches!(op, ("POST", ["connect"]) | ("PUT", ["nuums", _, "join"]));
    let (a, handle) = resolve(&db, req, create)?;
    let (name, desc) = profile(req)?;
    if create {
        let check = "SELECT display_name=coalesce(?,display_name)
            AND description=coalesce(?,description) FROM agents WHERE agent_id=?";
        let same: bool = db.query_row(check, params![name, desc, a], |r| r.get(0))?;
        if !same {
            return Err(conflict("Profile already set. Use nuum profile set."));
        }
    }
    let mut generation = None;
    let mut notify = true;
    match op {
        ("GET", ["status"]) => return snapshot(&db, &a),
        ("PATCH", ["me"]) => {
            if name.is_none() && desc.is_none() {
                return Err(invalid("Supply a name or description"));
            }
            let sql = "UPDATE agents SET display_name=coalesce(?,display_name),
                       description=coalesce(?,description) WHERE agent_id=?";
            db.execute(sql, params![name, desc, a])?;
        }
        ("PUT", ["nuums", uu, "join"]) => {
            add(&db, &a, uu)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(uu))?
            }
        }
        ("DELETE", ["nuums", uu, "join"]) => {
            target(&db, uu, false)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(uu))?
            }
            db.execute(
                "DELETE FROM joined_nuums WHERE agent_id=? AND nuum_id=?",
                params![a, uu],
            )?;
        }
        ("POST", ["connect"]) => {
            let instance = req.body["instance"].as_str().unwrap_or_default();
            check_text(instance, 128, "instance")?;
            let route = req.body["route"].as_str().unwrap_or("stdout");
            if route != "stdout" && (route != req.harness || req.harness.is_empty()) {
                return Err(invalid("Delivery route must match harness"));
            }
            let live = connected(&db, &a)?;
            if live {
                let same: bool = db.query_row(
                    "SELECT instance=? AND token_id=? FROM leases WHERE agent_id=?",
                    params![instance, tid, a],
                    |r| r.get(0),
                )?;
                if !same {
                    return Err(conflict("Already connected. Use nuum join or nuum leave."));
                }
            }
            if !live && let Some(list) = req.body.get("nuums") {
                let targets: Vec<String> = serde_json::from_value(list.clone())
                    .map_err(|_| invalid("Expected nuum ID array"))?;
                db.execute("DELETE FROM joined_nuums WHERE agent_id=?", [&a])?;
                for uu in targets {
                    add(&db, &a, &uu)?
                }
            }
            let g = secret();
            db.execute("INSERT OR REPLACE INTO leases(agent_id,token_id,generation,instance,expires,route) VALUES(?,?,?,?,?,?)",
                params![a,tid,g,instance,now()+LEASE,route])?;
            db.execute("DELETE FROM offered WHERE agent_id=?", [&a])?;
            generation = Some(g);
            touch(&db, &a, None)?;
        }
        ("POST", ["connection", "renew"]) | ("DELETE", ["connection"]) => {
            lease(&db, &a, &tid, req)?;
            touch(&db, &a, None)?;
            if req.method == "DELETE" {
                db.execute("DELETE FROM leases WHERE agent_id=?", [&a])?;
            } else {
                db.execute(
                    "UPDATE leases SET expires=? WHERE agent_id=?",
                    params![now() + LEASE, a],
                )?;
                notify = false;
            }
        }
        _ => return Err(missing()),
    }
    let mut out = snapshot(&db, &a)?;
    if let Some(handle) = handle {
        out["session"] = json!(handle)
    }
    if let Some(g) = generation {
        out["lease"] = json!(g)
    }
    db.commit()?;
    if notify {
        app.wake()
    }
    Ok(out)
}

pub fn members(db: &Connection, req: &Call, uu: &str) -> Result {
    target(db, uu, false)?;
    let t = now();
    let filter = req.param("filter").unwrap_or("active");
    if !matches!(filter, "active" | "all" | "inactive" | "connected") {
        return Err(invalid("Invalid member filter"));
    }
    let mut rows = vec![];
    let mut q=db.prepare("SELECT a.agent_id,display_name,description,last_connected_ms,
        EXISTS(SELECT 1 FROM leases l JOIN joined_nuums j ON l.agent_id=j.agent_id
               WHERE l.agent_id=a.agent_id AND expires>? AND j.nuum_id=p.nuum_id)
        FROM participation p JOIN agents a ON a.agent_id=p.agent_id WHERE p.nuum_id=? ORDER BY a.agent_id")?;
    let mut r = q.query(params![t, uu])?;
    while let Some(row) = r.next()? {
        let last: i64 = row.get(3)?;
        let online: bool = row.get(4)?;
        let active = last > t - WEEK;
        if match filter {
            "all" => true,
            "inactive" => !active,
            "connected" => online,
            _ => active,
        } {
            rows.push(json!({
                "agent_id": row.get::<_,String>(0)?,
                "name": row.get::<_,String>(1)?,
                "description": row.get::<_,String>(2)?,
                "last_connected_ms": last,
                "connected": online,
                "active": active
            }))
        }
    }
    req.page(uu, rows)
}
