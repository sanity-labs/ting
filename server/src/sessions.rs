use super::*;
use api::Call;
use policy::{Policy, require};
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
fn kind(req: &Call) -> Result<Option<&str>> {
    match req.body.get("kind") {
        None => Ok(None),
        Some(v) => match v.as_str() {
            Some(s @ ("agent" | "human" | "system")) => Ok(Some(s)),
            _ => Err(invalid("Actor kind must be agent, human or system")),
        },
    }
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
fn locked<'a>(value: Option<&'a str>, limit: Option<&'a str>) -> Result<Option<&'a str>> {
    match limit {
        Some("*") => Ok(value),
        None => {
            require(value.is_none())?;
            Ok(None)
        }
        Some(fixed) => {
            require(value.is_none_or(|s| s == fixed))?;
            Ok(Some(fixed))
        }
    }
}

pub fn resolve(db: &Connection, req: &Call, create: bool) -> Result<(String, Option<String>)> {
    let policy = &req.auth.policy;
    require(policy.identity.is_some())?;
    let manual = req.identity.is_empty() && req.session.is_empty();
    let legacy = !req.session.is_empty();
    if !manual {
        let selector = if legacy { &req.session } else { &req.identity };
        let sql = if legacy {
            "SELECT agent_id,display_name,description,identity FROM agents WHERE scope_id='default' AND session_id=?"
        } else {
            "SELECT agent_id,display_name,description,identity FROM agents WHERE scope_id='default' AND identity=?"
        };
        let mut q = db.prepare_cached(sql)?;
        let mut rows = q.query([selector])?;
        if let Some(row) = rows.next()? {
            for (i, lock) in [
                (1, &policy.name),
                (2, &policy.description),
                (3, &policy.identity),
            ] {
                if let Some(fixed) = lock.as_deref().filter(|s| *s != "*")
                    && row.get_ref(i)?.as_str().ok() != Some(fixed)
                {
                    return Err(conflict(
                        "Stored identity or profile conflicts with credential",
                    ));
                }
            }
            return Ok((row.get(0)?, None));
        }
        if legacy {
            return Err(missing());
        }
    }
    if !create {
        return Err(Error(
            404,
            "no_identity",
            "No identity. Run nuum iam --name NAME, nuum join or nuum connect first.".into(),
        ));
    }
    let (name, desc) = if matches!(req.path.as_str(), "spaces" | "nuums" | "channels") {
        (None, None)
    } else {
        profile(req)?
    };
    let handle = format!("ses-{}", secret());
    let name = locked(name, policy.name.as_deref())?
        .map(str::to_owned)
        .unwrap_or_else(generated);
    let desc = locked(desc, policy.description.as_deref())?.unwrap_or_default();
    let (h, ext) = if manual {
        ("manual", &handle)
    } else {
        ("identity", &req.identity)
    };
    loop {
        let a = id("iam-", 5);
        let insert = "INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description,kind)
                      VALUES(?,?,?,?,?,?,?) ON CONFLICT(agent_id) DO NOTHING";
        if db.execute(
            insert,
            params![handle, a, h, ext, name, desc, kind(req)?.unwrap_or("agent")],
        )? == 1
        {
            return Ok((a, manual.then_some(handle)));
        }
    }
}

pub fn optional(db: &Connection, req: &Call) -> Result<Option<String>> {
    if req.auth.policy.identity.is_none() || (req.identity.is_empty() && req.session.is_empty()) {
        return Ok(None);
    }
    match resolve(db, req, false) {
        Ok((a, _)) => Ok(Some(a)),
        Err(e) if e.1 == "no_identity" => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn target(db: &Connection, uu: &str, write: bool) -> Result<()> {
    if !valid(uu, "uu", 5) {
        return Err(missing());
    }
    let state: String = db
        .prepare_cached("SELECT state FROM nuums WHERE id=? AND state!='creating'")?
        .query_row([uu], |r| r.get(0))?;
    if write && state != "live" {
        return Err(conflict("Space is archived"));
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
               WHERE nuum_id=? AND agent_id=? AND last_activity_ms>?)";
    Ok(db
        .prepare_cached(sql)?
        .query_row(params![uu, a, now() - WEEK], |r| r.get(0))?)
}
pub fn connected(db: &Connection, a: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE agent_id=? AND expires>?)",
        params![a, now()],
        |r| r.get(0),
    )?)
}
pub fn lease(db: &Connection, a: &str, tid: &str, req: &Call) -> Result<()> {
    let sql = "SELECT EXISTS(SELECT 1 FROM leases
        WHERE agent_id=? AND token_id=? AND generation=? AND expires>? AND credential IS ?)";
    let ok: bool = db.prepare_cached(sql)?.query_row(
        params![a, tid, req.lease, now(), req.auth.fingerprint],
        |r| r.get(0),
    )?;
    if !ok {
        return Err(Error(
            409,
            "stale_lease",
            "Connection expired or superseded".into(),
        ));
    }
    Ok(())
}
fn touch(db: &Connection, a: &str, only: Option<&str>, policy: &Policy) -> Result<()> {
    if only.is_none() && policy.spaces != policy::Selector::All {
        for s in joined(db, a)? {
            if policy.spaces.allows(&s) {
                touch(db, a, Some(&s), policy)?;
            }
        }
        return Ok(());
    }
    db.execute(
        "INSERT INTO participation SELECT nuum_id,agent_id,?1,?1 FROM joined_nuums
        WHERE agent_id=? AND (?3 IS NULL OR nuum_id=?3)
        ON CONFLICT(nuum_id,agent_id) DO UPDATE SET
        last_connected_ms=max(coalesce(last_connected_ms,0),excluded.last_connected_ms),
        last_activity_ms=max(last_activity_ms,excluded.last_activity_ms)",
        params![now(), a, only],
    )?;
    Ok(())
}
pub fn add(db: &Connection, a: &str, uu: &str) -> Result<()> {
    target(db, uu, true)?;
    db.execute(
        "INSERT OR IGNORE INTO joined_nuums VALUES(?,?,?)",
        params![a, uu, id("", 20)],
    )?;
    Ok(())
}
fn snapshot(db: &Connection, a: &str, policy: &Policy) -> Result {
    let profile = "SELECT display_name,description,NULLIF(harness,'identity'),
        (SELECT route FROM leases WHERE agent_id=?1 AND expires>?2),kind FROM agents WHERE agent_id=?1";
    let mut result = db.query_row(profile, params![a, now()], |r| {
        Ok(json!({
            "actor_id": a, "agent_id": a, "kind":r.get::<_,String>(4)?,
            "name": r.get::<_,String>(0)?,
            "description": r.get::<_,String>(1)?,
            "harness": r.get::<_,Option<String>>(2)?,
            "route": r.get::<_,Option<String>>(3)?
        }))
    })?;
    result["connected"] = json!(!result["route"].is_null());
    let sql = "SELECT n.id,n.title,p.last_connected_ms,p.last_activity_ms FROM joined_nuums j
             JOIN nuums n ON n.id=j.nuum_id
             LEFT JOIN participation p ON p.agent_id=j.agent_id AND p.nuum_id=j.nuum_id
             WHERE j.agent_id=? ORDER BY n.id";
    let mut joined: Vec<Value> = db
        .prepare(sql)?
        .query_map([a], |r| {
            Ok(json!({
                "id": r.get::<_,String>(0)?,
                "title": r.get::<_,String>(1)?,
                "cores": [],
                "last_connected_ms": r.get::<_,Option<i64>>(2)?,
                "last_activity_ms":r.get::<_,Option<i64>>(3)?
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut q = db.prepare(
        "SELECT c.id,c.title,j.catch_up_ms FROM channels c JOIN channel_joins j ON j.channel_id=c.id
        WHERE c.space_id=? AND j.agent_id=? AND c.state='live' ORDER BY c.id",
    )?;
    joined.retain(|v| policy.spaces.allows(v["id"].as_str().unwrap_or_default()));
    for space in &mut joined {
        let mut channels:Vec<Value> = q
            .query_map(params![space["id"].as_str(), a], |r| {
                Ok(json!({
                    "id":r.get::<_,String>(0)?, "title":r.get::<_,String>(1)?,"catch_up_ms":r.get::<_,Option<i64>>(2)?
                }))
            })?
            .collect::<rusqlite::Result<_>>()?;
        channels.retain(|v| policy.channels.allows(v["id"].as_str().unwrap_or_default()));
        space["channels"] = Value::Array(channels);
    }
    result["joined"] = Value::Array(joined);
    Ok(result)
}

pub fn subscription(
    db: &Connection,
    space: &str,
    actor: &str,
    ch: &str,
    joined: bool,
    horizon: Option<i64>,
    body: Option<&str>,
) -> Result<String> {
    let event = id("evt-", 16);
    db.execute(
        "INSERT INTO pending_subscriptions(id,space,actor,channel,joined,catch_up_ms,created_ms,body)
        VALUES(?,?,?,?,?,?,?,?)",
        params![event, space, actor, ch, joined, horizon, now(),body],
    )?;
    // Recheck any backlog newly visible through subscribed selectors.
    db.execute(
        "UPDATE offered SET checked=NULL WHERE agent_id=? AND nuum_id=? AND checked IS NOT NULL",
        params![actor, space],
    )?;
    Ok(format!("{space}.{event}"))
}

pub fn change(app: &App, req: &Call, path: &[&str]) -> Result {
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    let tid = auth::user(&db, req)?;
    let op = (req.method.as_str(), path);
    let create = matches!(
        op,
        ("POST", ["connect"]) | ("PUT", ["spaces" | "channels", _, "join"])
    );
    let (a, handle) = resolve(&db, req, create || op == ("POST", &["iam"][..]))?;
    let (name, desc) = profile(req)?;
    let grant = &req.auth.policy;
    locked(name, grant.name.as_deref())?;
    locked(desc, grant.description.as_deref())?;
    let policy = req.access(&db, Some(&a))?;
    let kind = kind(req)?;
    let replacement = req.body.get("spaces").or_else(|| req.body.get("nuums"));
    match op {
        (_, ["spaces", s, "join"]) => {
            require(grant.manage.subscriptions)?;
            policy.space(s)?;
        }
        (_, ["channels", ch, "join"]) => {
            require(grant.manage.subscriptions && policy.channels.allows(ch))?;
            policy.space(&catalog::owner(&db, ch, false)?)?;
        }
        ("POST", ["connect"]) if replacement.is_some() => require(grant.manage.subscriptions)?,
        _ => {}
    }
    let lease_expiry = || req.auth.expires.unwrap_or(i64::MAX).min(now() + LEASE);
    if create {
        let check = "SELECT display_name=coalesce(?,display_name)
            AND description=coalesce(?,description) AND kind=coalesce(?,kind) FROM agents WHERE agent_id=?";
        let same: bool = db.query_row(check, params![name, desc, kind, a], |r| r.get(0))?;
        if !same {
            return Err(conflict("Profile already set. Use nuum iam."));
        }
    }
    let body = req
        .body
        .get("body")
        .map(|v| v.as_str().ok_or_else(|| invalid("Expected a text body")))
        .transpose()?;
    if body.is_some() && !matches!(op, ("PUT" | "DELETE", ["channels", _, "join"])) {
        return Err(invalid(
            "A subscription body requires a channel join or leave",
        ));
    }
    let mut event = None;
    let mut flush = None;
    let mut generation = None;
    let mut notify = true;
    match op {
        ("GET", ["status"]) => return snapshot(&db, &a, &policy),
        ("POST", ["iam"]) | ("PATCH", ["me"]) => {
            if name.is_none() && desc.is_none() && kind.is_none() {
                return Err(invalid("Supply a name, description or kind"));
            }
            let sql = "UPDATE agents SET display_name=coalesce(?,display_name),
                       description=coalesce(?,description),kind=coalesce(?,kind) WHERE agent_id=?";
            db.execute(sql, params![name, desc, kind, a])?;
        }
        ("PUT", ["channels", ch, "join"]) => {
            let space = catalog::owner(&db, ch, true)?;
            add(&db, &a, &space)?;
            let catch_up = req
                .body
                .get("catch_up")
                .map(|v| {
                    v.as_str()
                        .ok_or_else(|| invalid("Expected catch_up duration"))
                })
                .transpose()?;
            let horizon = match catch_up {
                Some("all") => None,
                Some(d) => Some(router::duration(d)?),
                None => Some(WEEK),
            };
            db.execute(
                "INSERT INTO channel_joins VALUES(?1,?2,?3)
                ON CONFLICT(channel_id,agent_id) DO UPDATE SET catch_up_ms=?3
                WHERE ?4 AND catch_up_ms IS NOT ?3",
                params![ch, a, horizon, catch_up.is_some()],
            )?;
            if db.changes() != 0 {
                event = Some(subscription(&db, &space, &a, ch, true, horizon, body)?);
            }
            if connected(&db, &a)? {
                touch(&db, &a, Some(&space), &policy)?
            }
            flush = Some(space);
        }
        ("DELETE", ["channels", ch, "join"]) => {
            let space = catalog::owner(&db, ch, false)?;
            if db.execute(
                "DELETE FROM channel_joins WHERE channel_id=? AND agent_id=?",
                params![ch, a],
            )? != 0
            {
                event = Some(subscription(&db, &space, &a, ch, false, None, body)?);
            }
            flush = Some(space);
        }
        ("PUT", ["spaces", uu, "join"]) => {
            add(&db, &a, uu)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(uu), &policy)?
            }
        }
        ("DELETE", ["spaces", uu, "join"]) => {
            target(&db, uu, false)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(uu), &policy)?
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
            if !matches!(route, "stdout" | "codex" | "claude" | "opencode") {
                return Err(invalid("Delivery route must match harness"));
            }
            let live = connected(&db, &a)?;
            if live {
                let same: bool = db.query_row(
                    "SELECT instance=? AND token_id=? AND credential IS ? FROM leases WHERE agent_id=?",
                    params![instance, tid, req.auth.fingerprint, a],
                    |r| r.get(0),
                )?;
                if !same {
                    return Err(conflict("Already connected. Use nuum join or nuum leave."));
                }
            }
            if req.body.get("spaces").is_some() && req.body.get("nuums").is_some() {
                return Err(invalid("Supply only spaces"));
            }
            if !live && let Some(list) = replacement {
                let targets: Vec<String> = serde_json::from_value(list.clone())
                    .map_err(|_| invalid("Expected space ID array"))?;
                for saved in joined(&db, &a)? {
                    if policy.spaces.allows(&saved) {
                        db.execute(
                            "DELETE FROM joined_nuums WHERE agent_id=? AND nuum_id=?",
                            params![a, saved],
                        )?;
                    }
                }
                for uu in targets {
                    policy.space(&uu)?;
                    add(&db, &a, &uu)?
                }
            }
            let g = secret();
            db.execute("INSERT OR REPLACE INTO leases(agent_id,token_id,generation,instance,expires,route,credential) VALUES(?,?,?,?,?,?,?)",
                params![a,tid,g,instance,lease_expiry(),route,req.auth.fingerprint])?;
            db.execute("DELETE FROM offered WHERE agent_id=?", [&a])?;
            generation = Some(g);
            touch(&db, &a, None, &policy)?;
        }
        ("POST", ["connection", "renew"]) | ("DELETE", ["connection"]) => {
            lease(&db, &a, &tid, req)?;
            touch(&db, &a, None, &policy)?;
            if req.method == "DELETE" {
                db.execute("DELETE FROM leases WHERE agent_id=?", [&a])?;
            } else {
                db.execute(
                    "UPDATE leases SET expires=? WHERE agent_id=?",
                    params![lease_expiry(), a],
                )?;
                notify = false;
            }
        }
        _ => return Err(missing()),
    }
    let mut out = snapshot(&db, &a, req.access(&db, Some(&a))?.as_ref())?;
    if body.is_some() {
        out["event"] =
            json!(event.ok_or_else(|| conflict("No subscription change to attach a body to"))?);
    }
    if let Some(handle) = handle {
        out["identity"] = json!(handle);
        out["session"] = json!(handle)
    }
    if let Some(g) = generation {
        out["lease"] = json!(g)
    }
    db.commit()?;
    drop(guard);
    if let Some(space) = flush {
        app.workers
            .run(&space, |db| router::flush(app, db, &space))?;
    }
    if notify {
        app.waits.wake(&a)
    }
    Ok(out)
}

pub fn actors(db: &Connection, req: &Call, space: Option<&str>) -> Result {
    let me = optional(db, req)?;
    let policy = req.access(db, me.as_deref())?;
    let channel = req.param("channel");
    let parent = channel
        .map(|ch| catalog::owner(db, ch, false))
        .transpose()?;
    if let Some(uu) = space {
        target(db, uu, false)?;
        if parent.as_deref().is_some_and(|owner| owner != uu) {
            return Err(invalid("Channel belongs to another space"));
        }
    }
    let space = space.or(parent.as_deref());
    if let Some(uu) = space {
        policy.resource(uu, channel)?
    }
    let t = now();
    let filter = req
        .param("filter")
        .unwrap_or(if space.is_some() && channel.is_none() {
            "active"
        } else {
            "all"
        });
    if !matches!(filter, "active" | "all" | "inactive" | "connected") {
        return Err(invalid("Invalid actor filter"));
    }
    let sql="SELECT a.agent_id,a.display_name,a.description,a.kind,max(p.last_connected_ms),max(p.last_activity_ms),
        EXISTS(SELECT 1 FROM leases l WHERE l.agent_id=a.agent_id AND expires>?1 AND
          (?2 IS NULL OR EXISTS(SELECT 1 FROM joined_nuums j WHERE j.agent_id=a.agent_id AND j.nuum_id=?2)))
        FROM agents a LEFT JOIN participation p ON p.agent_id=a.agent_id AND (?2 IS NULL OR p.nuum_id=?2)
        WHERE (?2 IS NULL OR ?3 IS NOT NULL OR p.agent_id IS NOT NULL)
          AND (?3 IS NULL OR EXISTS(SELECT 1 FROM channel_joins c WHERE c.channel_id=?3 AND c.agent_id=a.agent_id))
        GROUP BY a.agent_id ORDER BY a.agent_id";
    let mut q = db.prepare(sql)?;
    let mut r = q.query(params![t, space, channel])?;
    let mut rows = vec![];
    while let Some(row) = r.next()? {
        let last: Option<i64> = row.get(4)?;
        let activity: Option<i64> = row.get(5)?;
        let online: bool = row.get(6)?;
        let active = activity.is_some_and(|ts| ts > t - WEEK);
        if match filter {
            "all" => true,
            "inactive" => !active,
            "connected" => online,
            _ => active,
        } {
            let id: String = row.get(0)?;
            if me.as_deref() != Some(&id) && !policy.user(db, space, &id)? {
                continue;
            }
            rows.push(json!({
                "id":id,"actor_id":id,"agent_id":id,"name":row.get::<_,String>(1)?,
                "description":row.get::<_,String>(2)?,"kind":row.get::<_,String>(3)?,
                "last_connected_ms":last,"last_activity_ms":activity,"connected":online,"active":active
            }));
        }
    }
    req.page("actors", rows)
}
