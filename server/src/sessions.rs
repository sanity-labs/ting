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
    Ok((field("name")?, field("description")?))
}

fn validate_profile(name: Option<&str>, desc: Option<&str>) -> Result<()> {
    if let Some(n) = name {
        check_text(n, 128, "name")?
    }
    if desc.is_some_and(|s| s.len() > 4096) {
        return Err(invalid("Description exceeds 4096 bytes"));
    }
    Ok(())
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SessionDefaults {
    name: Option<String>,
    description: Option<String>,
    join: Vec<String>,
}

impl SessionDefaults {
    fn read(req: &Call) -> Result<Self> {
        let Some(raw) = req.body.get("session_defaults") else {
            return Ok(Self::default());
        };
        let raw = raw
            .as_str()
            .ok_or_else(|| invalid("Expected session_defaults JSON text"))?;
        if !raw.trim_start().starts_with('{') {
            return Err(invalid("TING_SESSION_DEFAULTS must be a JSON object"));
        }
        serde_json::from_str(raw)
            .map_err(|e| invalid(format!("Invalid TING_SESSION_DEFAULTS ({e})")))
    }

    fn join(
        &self,
        db: &Connection,
        req: &Call,
        actor: &str,
        kind: &str,
        mut pending: Option<&mut Vec<federation::Change>>,
    ) -> Result<()> {
        // An explicit connect list replaces the complete membership set.
        if req.path == "join-all" || (req.path == "connect" && req.body.get("tings").is_some()) {
            return Ok(());
        }
        let no_welcome = match req.body.get("no_welcome") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid("Expected boolean no_welcome"))?,
        };
        if !req.auth.policy.manage.subscriptions {
            // Explicit defaults must succeed; automatic onboarding is optional.
            return require(self.join.is_empty());
        }
        let policy = req.access(db, Some(actor))?;
        if kind == "agent" && !no_welcome {
            // Only the current local slug counts, never a reserved former name.
            let sql = "SELECT t.id FROM ting_slugs s JOIN tings t ON t.id=s.ting_id
                       WHERE s.slug='main' AND t.slug=s.slug AND t.state='live'
                       AND NOT EXISTS(SELECT 1 FROM linked_tings WHERE ting_id=t.id)";
            let main: Option<String> = db
                .prepare_cached(sql)?
                .query_row([], |r| r.get(0))
                .optional()?;
            if let Some(id) = main
                && policy.tings.allows(&id)
            {
                add(db, actor, &id)?;
            }
        }
        for target in &self.join {
            let id = if ting_skills::resources::is_slug(target) {
                let (id, _) = slugs::lookup(db, target)?;
                if !policy.catalog(&id) {
                    return Err(missing());
                }
                id
            } else {
                target.clone()
            };
            policy.ting(&id)?;
            if db
                .prepare_cached("SELECT 1 FROM linked_tings WHERE ting_id=?")?
                .exists([&id])?
            {
                let changes = pending
                    .as_deref_mut()
                    .ok_or_else(|| invalid("Join this linked ting explicitly"))?;
                if req.session.is_empty() && req.identity.is_empty() {
                    return Err(invalid("Create the IAM first, then join this linked ting"));
                }
                changes.push(federation::Change::stage(db, req, &id, true)?);
            } else {
                add(db, actor, &id)?;
            }
        }
        Ok(())
    }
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

fn binding(req: &Call, row: &rusqlite::Row<'_>) -> Result<(String, Option<String>)> {
    let policy = &req.auth.policy;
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
    let a: String = row.get(0)?;
    identity::check(
        req,
        &a,
        row.get_ref(4)?
            .as_str_or_null()
            .map_err(|_| unavailable())?,
        row.get(5)?,
        row.get(6)?,
    )?;
    Ok((a, None))
}

pub fn resolve(db: &Connection, req: &Call, create: bool) -> Result<(String, Option<String>)> {
    resolve_for_change(db, req, create, None)
}
fn resolve_for_change(
    db: &Connection,
    req: &Call,
    create: bool,
    pending: Option<&mut Vec<federation::Change>>,
) -> Result<(String, Option<String>)> {
    let policy = &req.auth.policy;
    require(policy.identity.is_some())?;
    let manual = req.identity.is_empty() && req.session.is_empty();
    let legacy = !req.session.is_empty();
    if !manual {
        let selector = if legacy { &req.session } else { &req.identity };
        let sql = if legacy {
            "SELECT agent_id,display_name,description,identity,keys,closed_ms,reason
             FROM agents WHERE scope_id='default' AND session_id=? AND closed_ms IS NULL"
        } else {
            "SELECT agent_id,display_name,description,identity,keys,closed_ms,reason
             FROM agents WHERE scope_id='default' AND identity=? AND closed_ms IS NULL"
        };
        let mut q = db.prepare_cached(sql)?;
        let mut rows = q.query([selector])?;
        let live = rows.next()?;
        if let Some(row) = live {
            let saved = row
                .get_ref(4)?
                .as_str_or_null()
                .map_err(|_| unavailable())?;
            if saved.is_none()
                || req
                    .proof
                    .as_ref()
                    .is_none_or(|p| Some(p.keys.as_str()) == saved)
            {
                return binding(req, row);
            }
        }

        // A delayed close or stale connector still belongs to its original IAM.
        // Check history only on a miss or key mismatch, never on the hot path.
        let mut reusable_session = false;
        if let Some(proof) = &req.proof {
            let sql = if legacy {
                "SELECT agent_id,display_name,description,identity,keys,closed_ms,reason
                 FROM agents WHERE scope_id='default' AND session_id=? AND closed_ms IS NOT NULL"
            } else {
                "SELECT agent_id,display_name,description,identity,keys,closed_ms,reason
                 FROM agents WHERE scope_id='default' AND identity=? AND closed_ms IS NOT NULL"
            };
            let mut history = db.prepare_cached(sql)?;
            let mut previous = history.query([selector])?;
            while let Some(row) = previous.next()? {
                let keys = row.get_ref(4)?.as_str().map_err(|_| unavailable())?;
                if keys
                    .split(' ')
                    .zip(proof.keys.split(' '))
                    .any(|(old, new)| old == new)
                {
                    return binding(req, row);
                }
                reusable_session |=
                    legacy && row.get_ref(3)?.as_str().ok() == Some(selector.as_str());
            }
        }
        if let Some(row) = live {
            return binding(req, row);
        }
        if legacy && !reusable_session {
            return Err(missing());
        }
    }
    if !create {
        return Err(Error(
            404,
            "no_identity",
            if manual {
                "No identity selected. Set TING_IDENTITY, pass --identity or run inside a supported harness. ting iam --name NAME creates one."
            } else {
                "The selected identity is not registered or was closed. ting join <TING> or ting iam --name NAME registers it."
            }
            .into(),
        ));
    }
    enroll(db, req, manual, legacy, pending)
}

#[cold]
fn enroll(
    db: &Connection,
    req: &Call,
    manual: bool,
    legacy: bool,
    pending: Option<&mut Vec<federation::Change>>,
) -> Result<(String, Option<String>)> {
    let policy = &req.auth.policy;
    let (name, desc) = if req.path == "tings" {
        (None, None)
    } else {
        profile(req)?
    };
    let defaults = SessionDefaults::read(req)?;
    let name = name.or(defaults.name.as_deref());
    let desc = desc.or(defaults.description.as_deref());
    validate_profile(name, desc)?;
    let handle = if legacy {
        req.session.clone()
    } else if req.identity.starts_with("ses-") {
        req.identity.clone()
    } else {
        format!("ses-{}", secret())
    };
    let name = locked(name, policy.name.as_deref())?
        .map(str::to_owned)
        .unwrap_or_else(generated);
    let desc = locked(desc, policy.description.as_deref())?.unwrap_or_default();
    let (h, ext) = if manual || legacy {
        ("manual", &handle)
    } else {
        ("identity", &req.identity)
    };
    let kind = kind(req)?.unwrap_or("agent");
    let keys = identity::enrollment_keys(req)?;
    loop {
        let a = id("iam-", 5);
        let insert = "INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description,kind,keys)
                      VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(agent_id) DO NOTHING";
        if db.execute(insert, params![handle, a, h, ext, name, desc, kind, keys])? == 1 {
            defaults.join(db, req, &a, kind, pending)?;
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

pub fn target(db: &Connection, ting_id: &str, write: bool) -> Result<()> {
    if !valid(ting_id, "t-", 5) {
        return Err(missing());
    }
    let state: String = db
        .prepare_cached("SELECT state FROM tings WHERE id=? AND state!='creating'")?
        .query_row([ting_id], |r| r.get(0))?;
    if write && state != "live" {
        return Err(conflict("Ting is archived"));
    }
    Ok(())
}
pub fn joined(db: &Connection, a: &str) -> Result<Vec<String>> {
    strings(
        db,
        "SELECT ting_id FROM joined_tings WHERE agent_id=? ORDER BY ting_id",
        [a],
    )
}
pub fn feed_tings(
    app: &App,
    req: &Call,
    actor: &str,
    qualified: Option<&str>,
) -> Result<Vec<String>> {
    let reg = app.db()?;
    let policy = req.access(&reg, Some(actor))?;
    let mut tings = joined(&reg, actor)?;
    if let Some(ting) = req.param("ting").or(qualified) {
        if qualified.is_some_and(|s| s != ting) {
            return Err(invalid("Conflicting ting selectors"));
        }
        policy.ting(ting)?;
        target(&reg, ting, true)?;
        policy::require(tings.iter().any(|s| s == ting))?;
        return Ok(vec![ting.to_owned()]);
    }
    tings.retain(|s| policy.tings.allows(s));
    Ok(tings)
}
pub fn active(db: &Connection, ting_id: &str, a: &str) -> Result<bool> {
    identity::live(db, a)?;
    let sql = "SELECT EXISTS(SELECT 1 FROM participation
               WHERE ting_id=? AND agent_id=? AND last_activity_ms>?)";
    Ok(db
        .prepare_cached(sql)?
        .query_row(params![ting_id, a, now() - WEEK], |r| r.get(0))?)
}
pub fn connected(db: &Connection, a: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM leases WHERE agent_id=? AND expires>?)",
        params![a, now()],
        |r| r.get(0),
    )?)
}
// A lease can confirm at most the last feed ordinal offered to it.
pub struct Lease {
    pub offered: i64,
    pub native: bool,
}
pub fn lease(db: &Connection, a: &str, tid: &str, req: &Call) -> Result<Lease> {
    let sql = "SELECT offered,brief IS NOT NULL FROM leases
        WHERE agent_id=? AND token_id=? AND generation=? AND expires>? AND credential IS ?";
    db.prepare_cached(sql)?
        .query_row(
            params![a, tid, req.lease, now(), req.auth.fingerprint],
            |r| {
                Ok(Lease {
                    offered: r.get(0)?,
                    native: r.get(1)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| {
            Error(
                409,
                "stale_lease",
                "Connection expired or superseded".into(),
            )
        })
}
fn touch(db: &Connection, a: &str, only: Option<&str>, policy: &Policy) -> Result<()> {
    if only.is_none() && policy.tings != policy::Selector::All {
        for s in joined(db, a)? {
            if policy.tings.allows(&s) {
                touch(db, a, Some(&s), policy)?;
            }
        }
        return Ok(());
    }
    db.execute(
        "INSERT INTO participation SELECT ting_id,agent_id,?1,?1 FROM joined_tings
        WHERE agent_id=? AND (?3 IS NULL OR ting_id=?3)
        ON CONFLICT(ting_id,agent_id) DO UPDATE SET
        last_connected_ms=max(coalesce(last_connected_ms,0),excluded.last_connected_ms),
        last_activity_ms=max(last_activity_ms,excluded.last_activity_ms)",
        params![now(), a, only],
    )?;
    Ok(())
}
pub fn add(db: &Connection, a: &str, ting_id: &str) -> Result<()> {
    identity::live(db, a)?;
    target(db, ting_id, true)?;
    db.execute(
        "INSERT OR IGNORE INTO joined_tings VALUES(?,?,?)",
        params![a, ting_id, id("", 20)],
    )?;
    Ok(())
}
pub(crate) fn snapshot(db: &Connection, a: &str, policy: &Policy) -> Result {
    let profile = "SELECT display_name,description,NULLIF(harness,'identity'),
        (SELECT route FROM leases WHERE agent_id=?1 AND expires>?2),kind,keys IS NOT NULL,
        slug,EXISTS(SELECT 1 FROM join_all WHERE agent_id=?1),commands,
        EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?1)
        FROM agents LEFT JOIN actor_slugs USING(agent_id)
        LEFT JOIN actor_commands USING(agent_id) WHERE agent_id=?1";
    let (mut result, commands) = db
        .prepare_cached(profile)?
        .query_row(params![a, now()], |r| {
            Ok((
                json!({
                    "dismissed":r.get::<_,bool>(9)?, "slug":r.get::<_,Option<String>>(6)?,"join_all":r.get::<_,bool>(7)?,
                    "actor_id": a, "agent_id": a, "kind":r.get::<_,String>(4)?,
                    "name": r.get::<_,String>(0)?,
                    "description": r.get::<_,String>(1)?,
                    "harness": r.get::<_,Option<String>>(2)?,
                    "protected":r.get::<_,bool>(5)?,
                    "route": r.get::<_,Option<String>>(3)?
                }),
                r.get::<_, Option<String>>(8)?,
            ))
        })?;
    result["commands"] = json!(actors::decode(commands)?.commands);
    result["connected"] = json!(!result["route"].is_null());
    let sql =
        "SELECT n.id,n.title,p.last_connected_ms,p.last_activity_ms,n.welcome,n.slug FROM joined_tings j
             JOIN tings n ON n.id=j.ting_id
             LEFT JOIN participation p ON p.agent_id=j.agent_id AND p.ting_id=j.ting_id
             WHERE j.agent_id=? ORDER BY n.id";
    let mut joined: Vec<Value> = db
        .prepare(sql)?
        .query_map([a], |r| {
            Ok(json!({
                "id": r.get::<_,String>(0)?,
                "title": r.get::<_,String>(1)?,
                "slug":r.get::<_,Option<String>>(5)?, "cores": [],"welcome":r.get::<_,String>(4)?,
                "last_connected_ms": r.get::<_,Option<i64>>(2)?,
                "last_activity_ms":r.get::<_,Option<i64>>(3)?
            }))
        })?
        .collect::<rusqlite::Result<_>>()?;
    joined.retain(|v| policy.tings.allows(v["id"].as_str().unwrap_or_default()));
    result["joined"] = Value::Array(joined);
    Ok(result)
}

pub fn change(app: &App, req: &Call, path: &[&str]) -> Result {
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    let tid = auth::user(&db, req)?;
    let op = (req.method.as_str(), path);
    let create = matches!(
        op,
        ("POST", ["connect"])
            | (
                "PUT",
                ["tings", _, "join"] | ["join-all" | "commands"] | ["services", _]
            )
    );
    if create
        && req.identity.is_empty()
        && req.session.is_empty()
        && req.auth.policy.identity.is_some()
    {
        // Join and connect never mint an identity. `ting iam` does that.
        return Err(Error(
            404,
            "no_identity",
            "No identity selected. Set TING_IDENTITY, pass --identity or run inside a supported harness. ting iam --name NAME creates one.".into(),
        ));
    }
    let (name, desc) = profile(req)?;
    validate_profile(name, desc)?;
    let mut pending = vec![];
    let (a, handle) = resolve_for_change(
        &db,
        req,
        create || op == ("POST", &["iam"][..]),
        Some(&mut pending),
    )?;
    let grant = &req.auth.policy;
    locked(name, grant.name.as_deref())?;
    locked(desc, grant.description.as_deref())?;
    let policy = req.access(&db, Some(&a))?;
    let kind = kind(req)?;
    let replacement = req.body.get("tings");
    match op {
        (method, ["tings", s, "join"]) => {
            require(grant.manage.subscriptions)?;
            // Only a linked leave already in progress may outlive its saved join.
            let finish = method == "DELETE"
                && app.links.is_linked(s)
                && federation::finishes_leave(&db, req, &a, s)?;
            if !finish {
                policy.ting(s)?;
            }
        }
        ("POST", ["connect"]) if replacement.is_some() => require(grant.manage.subscriptions)?,
        _ => {}
    }
    let lease_expiry = || req.auth.expires.unwrap_or(i64::MAX).min(now() + LEASE);
    if create {
        let check = "SELECT display_name, display_name=coalesce(?,display_name)
            AND description=coalesce(?,description) AND kind=coalesce(?,kind) FROM agents WHERE agent_id=?";
        let (current, same): (String, bool) =
            db.query_row(check, params![name, desc, kind, a], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        if !same {
            return Err(conflict(&format!(
                "This identity already has an IAM ({current}, {a}). join and connect never change its profile. Omit the profile flags to continue as {current}. A separate agent needs its own --identity. To rename this IAM for everyone using it, run ting iam --name."
            )));
        }
    }
    let mut generation = None;
    let mut notify = true;
    match op {
        ("PUT", ["commands"]) | ("PUT" | "DELETE", ["services", _]) => {
            actors::change(&db, &a, req, path)?;
        }
        ("PUT", ["join-all"]) => {
            require(grant.manage.subscriptions)?;
            if policy.tings == policy::Selector::All {
                db.execute("INSERT OR IGNORE INTO join_all VALUES(?)", [&a])?;
            }
            for id in strings(&db, "SELECT id FROM tings WHERE state='live'", [])? {
                if policy.tings.allows(&id) {
                    if app.links.is_linked(&id) {
                        pending.push(federation::Change::stage(&db, req, &id, true)?);
                    } else {
                        add(&db, &a, &id)?;
                    }
                }
            }
            if connected(&db, &a)? {
                touch(&db, &a, None, &policy)?
            }
        }
        ("GET", ["status"]) => {
            let mut out = snapshot(&db, &a, &policy)?;
            db.commit()?;
            drop(guard);
            if req.param("view") != Some("joins") {
                router::brief::status(app, req, &a, &mut out)?;
            }
            return Ok(out);
        }
        ("POST", ["iam"]) | ("PATCH", ["me"]) => {
            if name.is_none() && desc.is_none() && kind.is_none() {
                return Err(invalid("Supply a name, description or kind"));
            }
            let sql = "UPDATE agents SET display_name=coalesce(?,display_name),
                       description=coalesce(?,description),kind=coalesce(?,kind) WHERE agent_id=?";
            db.execute(sql, params![name, desc, kind, a])?;
        }
        (method @ ("PUT" | "DELETE"), ["tings", ting_id, "join"])
            if app.links.is_linked(ting_id) =>
        {
            // Leaving a ting that was never joined is a local no-op. Do not
            // publish this IAM's profile just to tell a peer it isn't there.
            // A staged or interrupted join still needs a higher leave fence.
            let joining = method == "PUT";
            if joining
                || db.prepare_cached(
                    "SELECT 1 FROM link_members WHERE ting_id=? AND agent_id=? AND (desired OR NOT confirmed)",
                )?.exists(params![ting_id, a])?
            {
                pending.push(federation::Change::stage(&db, req, ting_id, joining)?);
            }
        }
        ("PUT", ["tings", ting_id, "join"]) => {
            add(&db, &a, ting_id)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(ting_id), &policy)?
            }
        }
        ("DELETE", ["tings", ting_id, "join"]) => {
            target(&db, ting_id, false)?;
            if connected(&db, &a)? {
                touch(&db, &a, Some(ting_id), &policy)?
            }
            db.execute(
                "DELETE FROM joined_tings WHERE agent_id=? AND ting_id=?",
                params![a, ting_id],
            )?;
        }
        ("POST", ["connect"]) => {
            identity::available(&db, &a)?;
            let instance = req.body["instance"].as_str().unwrap_or_default();
            check_text(instance, 128, "instance")?;
            let route = req.body["route"].as_str().unwrap_or("stdout");
            if !matches!(route, "stdout" | "codex" | "claude" | "opencode" | "spinor") {
                return Err(invalid("Delivery route must match harness"));
            }
            let brief_seed = match req.body.get("brief_resume") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    if route == "stdout" {
                        return Err(invalid("brief_resume requires a native delivery route"));
                    }
                    if replacement.is_some() {
                        return Err(invalid(
                            "Cannot combine tings replacement with brief_resume",
                        ));
                    }
                    Some(router::brief::seed_from_resume(v)?)
                }
            };
            let live = connected(&db, &a)?;
            if live {
                let same: bool = db.query_row(
                    "SELECT instance=? AND token_id=? AND credential IS ? FROM leases WHERE agent_id=?",
                    params![instance, tid, req.auth.fingerprint, a],
                    |r| r.get(0),
                )?;
                if !same {
                    return Err(conflict("Already connected. Use ting join or ting leave."));
                }
            }
            if !live && let Some(list) = replacement {
                let targets: Vec<String> = serde_json::from_value(list.clone())
                    .map_err(|_| invalid("Expected ting ID array"))?;
                if policy.tings == policy::Selector::All {
                    db.execute("DELETE FROM join_all WHERE agent_id=?", [&a])?;
                }
                // Saved joins are not the whole set at a linked origin: an
                // unconfirmed join or a leave awaiting its origin has no
                // saved join. Include those intents so a repeat converges.
                let mut saved_all: std::collections::BTreeSet<String> =
                    joined(&db, &a)?.into_iter().collect();
                if app.links.any() {
                    saved_all.extend(
                        federation::unfinished(&db, &a)?
                            .into_iter()
                            .filter(|id| app.links.is_linked(id)),
                    );
                }
                for saved in saved_all {
                    let linked = app.links.is_linked(&saved);
                    // A restricted token may only finish its own pending leave
                    // of a ting it can no longer see; never anything else.
                    let visible = policy.tings.allows(&saved)
                        || (linked
                            && !targets.contains(&saved)
                            && federation::finishes_leave(&db, req, &a, &saved)?);
                    if visible {
                        if linked {
                            if !targets.contains(&saved) {
                                pending.push(federation::Change::stage(&db, req, &saved, false)?);
                            }
                            continue;
                        }
                        db.execute(
                            "DELETE FROM joined_tings WHERE agent_id=? AND ting_id=?",
                            params![a, saved],
                        )?;
                    }
                }
                for ting_id in targets {
                    policy.ting(&ting_id)?;
                    if app.links.is_linked(&ting_id) {
                        pending.push(federation::Change::stage(&db, req, &ting_id, true)?);
                    } else {
                        add(&db, &a, &ting_id)?;
                    }
                }
            }
            let g = secret();
            db.execute("INSERT OR REPLACE INTO leases(agent_id,token_id,generation,instance,expires,route,credential,brief) VALUES(?,?,?,?,?,?,?,?)",
                params![a,tid,g,instance,lease_expiry(),route,req.auth.fingerprint,brief_seed])?;
            db.execute("DELETE FROM scanned WHERE agent_id=?", [&a])?;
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
    let sync_profile = app.links.any()
        && matches!(
            op,
            ("POST", ["iam"]) | ("PATCH", ["me"]) | ("PUT", ["commands"])
        )
        && federation::profiles::touch(&db, &a)?;
    // Keep the single transaction for ordinary local sessions. Only a
    // request changing linked membership needs to commit intent, release
    // the registry for I/O, then take a fresh snapshot after confirmation.
    let mut out = if pending.is_empty() {
        let value = snapshot(&db, &a, req.access(&db, Some(&a))?.as_ref())?;
        db.commit()?;
        drop(guard);
        value
    } else {
        db.commit()?;
        drop(guard);
        app.live.registry();
        app.waits.wake(&a);
        for change in pending {
            if let Err(e) = change.apply(app, req) {
                // Never strand a client that failed to receive its new lease.
                if let Some(g) = &generation {
                    app.db()?.execute(
                        "DELETE FROM leases WHERE agent_id=? AND generation=?",
                        params![a, g],
                    )?;
                }
                return Err(e);
            }
        }
        let reg = app.db()?;
        auth::user(&reg, req)?;
        let policy = req.access(&reg, Some(&a))?;
        if connected(&reg, &a)? {
            touch(&reg, &a, None, &policy)?;
        }
        snapshot(&reg, &a, &policy)?
    };
    if sync_profile {
        // Peer unavailability does not roll back a local edit. Durable
        // pending revisions are retried by the recovery sweep.
        let _ = federation::profiles::flush(app, &a);
    }
    if let Some(handle) = handle {
        out["identity"] = json!(handle);
        out["session"] = json!(handle)
    }
    if let Some(g) = generation {
        out["lease"] = json!(g)
    }
    if op == ("POST", &["connect"][..]) && req.param("view") == Some("orientation") {
        router::brief::status(app, req, &a, &mut out)?;
    }
    app.live.registry();
    if notify {
        app.waits.wake(&a)
    }
    Ok(out)
}

pub fn actors(db: &Connection, req: &Call, ting: Option<&str>) -> Result {
    let me = optional(db, req)?;
    let policy = req.access(db, me.as_deref())?;
    if let Some(ting_id) = ting {
        target(db, ting_id, false)?;
        policy.ting(ting_id)?;
    }
    actor_page(db, &req.params(), ting, me.as_deref(), &policy)
}

pub(crate) fn actor_page(
    db: &Connection,
    req: &api::Params,
    ting: Option<&str>,
    me: Option<&str>,
    policy: &policy::Policy,
) -> Result {
    let t = now();
    let filter = req
        .param("filter")
        .unwrap_or(if ting.is_some() { "active" } else { "all" });
    if !matches!(filter, "active" | "all" | "inactive" | "connected") {
        return Err(invalid("Invalid actor filter"));
    }
    let sql="SELECT a.agent_id,a.display_name,a.description,a.kind,max(p.last_connected_ms),max(p.last_activity_ms),
        EXISTS(SELECT 1 FROM leases l WHERE l.agent_id=a.agent_id AND expires>?1 AND
          (?2 IS NULL OR EXISTS(SELECT 1 FROM joined_tings j WHERE j.agent_id=a.agent_id AND j.ting_id=?2)))
        ,a.closed_ms,a.reason,a.keys,s.slug,c.commands,EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=a.agent_id) FROM agents a LEFT JOIN actor_slugs s USING(agent_id) LEFT JOIN actor_commands c USING(agent_id)
        LEFT JOIN participation p ON p.agent_id=a.agent_id AND (?2 IS NULL OR p.ting_id=?2)
        WHERE (?2 IS NULL OR p.agent_id IS NOT NULL) AND (?3 IS NULL OR a.agent_id=?3)
        GROUP BY a.agent_id ORDER BY a.agent_id";
    let mut q = db.prepare(sql)?;
    let mut r = q.query(params![t, ting, req.param("id")])?;
    let mut rows = vec![];
    while let Some(row) = r.next()? {
        let last: Option<i64> = row.get(4)?;
        let activity: Option<i64> = row.get(5)?;
        let online: bool = row.get(6)?;
        let closed: Option<i64> = row.get(7)?;
        let dismissed: bool = row.get(12)?;
        let active = !dismissed && closed.is_none() && activity.is_some_and(|ts| ts > t - WEEK);
        if match filter {
            "all" => true,
            "inactive" => !active,
            "connected" => online,
            _ => active,
        } {
            let id: String = row.get(0)?;
            if me != Some(&id) && !policy.users.allows(&id) {
                continue;
            }
            let commands = actors::decode(row.get(11)?)?.commands;
            rows.push(json!({
                "slug":row.get::<_,Option<String>>(10)?, "commands":commands,
                "id":id,"actor_id":id,"agent_id":id,"name":row.get::<_,String>(1)?,
                "description":row.get::<_,String>(2)?,"kind":row.get::<_,String>(3)?,
                "closed_ms":closed,"close_reason":row.get::<_,Option<String>>(8)?,"public_keys":row.get::<_,Option<String>>(9)?,
                "last_connected_ms":last,"last_activity_ms":activity,"connected":online,"active":active,"dismissed":dismissed
            }));
        }
    }
    req.page("actors", rows)
}

/// Replies wait in the feed until the sender connects. Polling does not count
/// as connecting, so the warning persists until `ting connect` runs.
pub fn unconnected_warning(app: &App, ting: &str, actor: &str) -> Result<Option<String>> {
    let db = app.db()?;
    let never: bool = db
        .prepare_cached(
            "SELECT NOT EXISTS(SELECT 1 FROM participation WHERE ting_id=? AND agent_id=? AND last_connected_ms IS NOT NULL)",
        )?
        .query_row(params![ting, actor], |r| r.get(0))?;
    Ok(never.then(|| {
        "You have not connected in this ting; replies wait in your feed. See skill connect.".into()
    }))
}
