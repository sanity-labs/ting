//! Actor aliases and declarations live in the registry, independent of leases.
use super::*;
use api::Call;
use ting_skills::actors::{Declaration, Invocation, slug};

pub fn resolve(db: &Connection, name: &str) -> Result<String> {
    if !slug(name) {
        return Ok(name.to_owned());
    }
    db.prepare_cached("SELECT agent_id FROM actor_slugs WHERE slug=?")?
        .query_row([name], |r| r.get(0))
        .optional()?
        .ok_or_else(|| invalid(format!("Unknown actor {name}")))
}

pub fn query(v: &mut Value, resolve: impl Fn(&mut String) -> Result<()>) -> Result<()> {
    let fields: &[&str] = match v["type"].as_str() {
        Some("actors") => &["id"],
        Some("messages" | "events" | "feed") => &["to", "from"],
        Some("resources" | "workflows") => &["owner", "assigned_to"],
        _ => &[],
    };
    for key in fields {
        if let Some(Value::String(name)) = v.get_mut(*key) {
            resolve(name)?
        }
    }
    Ok(())
}

pub fn declaration(db: &Connection, id: &str) -> Result<Declaration> {
    let data: Option<String> = db
        .prepare_cached("SELECT commands FROM actor_commands WHERE agent_id=?")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    decode(data)
}

pub fn decode(data: Option<String>) -> Result<Declaration> {
    match data {
        Some(data) => serde_json::from_str(&data).map_err(|_| unavailable()),
        None => Ok(Declaration { commands: vec![] }),
    }
}

/// Outcome of an operator dismissal or recall at this installation.
pub struct Dismissal {
    pub id: String,
    /// Still dismissed by the IAM's home after an operator recall here.
    pub home: bool,
    /// A home refresh for this IAM has not yet been acknowledged.
    pub pending: bool,
}

/// An operator's dismissal is this installation's own flag. It is independent
/// of the IAM's home: a home recall never clears it and a local recall never
/// clears the home's. `dismissed_actors` stays the union every reader uses.
/// A home IAM's dismissal is also projected to each joined origin (durably).
pub fn set_dismissed(
    db: &mut Connection,
    req: &Call,
    name: &str,
    dismissed: bool,
) -> Result<Dismissal> {
    // This changes another actor across the installation, beyond a restricted grant.
    policy::require(req.auth.parent.is_none())?;
    let tx = db.transaction()?;
    sessions::optional(&tx, req)?;
    let id = resolve(&tx, name)?;
    let owned: Option<bool> = tx
        .prepare_cached(
            "SELECT scope_id='default' FROM agents WHERE agent_id=? AND closed_ms IS NULL",
        )?
        .query_row([&id], |r| r.get(0))
        .optional()?;
    let Some(owned) = owned else {
        return Err(missing());
    };
    let dismissed_now = |tx: &Connection| -> Result<bool> {
        Ok(tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?)")?
            .query_row([&id], |r| r.get(0))?)
    };
    let was = dismissed_now(&tx)?;
    if dismissed {
        tx.execute("INSERT OR IGNORE INTO local_dismissals VALUES(?)", [&id])?;
        tx.execute("INSERT OR IGNORE INTO dismissed_actors VALUES(?)", [&id])?;
        tx.execute("DELETE FROM leases WHERE agent_id=?", [&id])?;
    } else {
        tx.execute("DELETE FROM local_dismissals WHERE agent_id=?", [&id])?;
        if !federation::profiles::home_dismissed(&tx, &id)? {
            tx.execute("DELETE FROM dismissed_actors WHERE agent_id=?", [&id])?;
        }
    }
    let home = !dismissed && dismissed_now(&tx)?;
    let pending = if !owned {
        false
    } else if was != dismissed_now(&tx)? {
        federation::profiles::dismissal_changed(&tx, &id)?
    } else {
        federation::profiles::pending(&tx, &id)?
    };
    tx.commit()?;
    Ok(Dismissal { id, home, pending })
}

pub fn profile(
    db: &Connection,
    id: &str,
    policy: &policy::Policy,
    me: Option<&str>,
    ting: Option<&str>,
) -> Result {
    let id = resolve(db, id)?;
    policy::require(me == Some(&id) || policy.users.allows(&id))?;
    if let Some(ting) = ting {
        policy.ting(ting)?;
        if !db
            .prepare_cached("SELECT 1 FROM joined_tings WHERE agent_id=? AND ting_id=?")?
            .exists(params![id, ting])?
        {
            return Err(missing());
        }
    }
    let sql = "SELECT display_name,description,kind,slug,
        EXISTS(SELECT 1 FROM leases WHERE agent_id=a.agent_id AND expires>?),
        EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=a.agent_id),a.identity
        FROM agents a LEFT JOIN actor_slugs USING(agent_id) WHERE agent_id=? AND closed_ms IS NULL";
    let mut row = db.prepare_cached(sql)?.query_row(params![now(), id], |r| {
        let mut profile = json!({
            "id":id, "name":r.get::<_,String>(0)?,
            "description":r.get::<_,String>(1)?, "kind":r.get::<_,String>(2)?,
            "slug":r.get::<_,Option<String>>(3)?, "connected":r.get::<_,bool>(4)?,
            "dismissed":r.get::<_,bool>(5)?
        });
        if me == Some(&id) || policy.identity.as_deref() == Some("*") {
            profile["identity"] = json!(r.get::<_, String>(6)?);
        }
        Ok(profile)
    })?;
    row["commands"] = json!(declaration(db, &id)?.commands);
    Ok(row)
}

pub fn directory(db: &Connection, req: &Call) -> Result {
    let me = sessions::optional(db, req)?;
    let policy = req.access(db, me.as_deref())?;
    let ting = req.param("ting");
    if let Some(t) = ting {
        policy.ting(t)?;
        sessions::target(db, t, false)?
    }
    directory_page(db, &req.params(), me.as_deref(), &policy, ting)
}

pub(crate) fn directory_page(
    db: &Connection,
    req: &api::Params<'_>,
    me: Option<&str>,
    policy: &policy::Policy,
    ting: Option<&str>,
) -> Result {
    let mut rows = vec![];
    let sql = "SELECT slug,agent_id,display_name,description,
        EXISTS(SELECT 1 FROM leases WHERE agent_id=a.agent_id AND expires>?1),
        EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=a.agent_id)
        FROM actor_slugs JOIN agents a USING(agent_id) WHERE ?2 IS NULL OR EXISTS(
        SELECT 1 FROM joined_tings WHERE agent_id=a.agent_id AND ting_id=?2) ORDER BY slug";
    let mut stmt = db.prepare_cached(sql)?;
    let mut query = stmt.query(params![now(), ting])?;
    while let Some(r) = query.next()? {
        let id: String = r.get(1)?;
        if me == Some(id.as_str()) || policy.users.allows(&id) {
            rows.push(
                json!({"id":id,"slug":r.get::<_,String>(0)?,"name":r.get::<_,String>(2)?,
                "description":r.get::<_,String>(3)?,"connected":r.get::<_,bool>(4)?,"dismissed":r.get::<_,bool>(5)?}),
            );
        }
    }
    req.page("services", rows)
}

pub fn change(db: &Connection, actor: &str, req: &Call, path: &[&str]) -> Result<()> {
    // Respect an existing grant's profile locks when editing global actor metadata.
    let field = if path == ["commands"] {
        &req.auth.policy.description
    } else {
        &req.auth.policy.name
    };
    policy::require(field.as_deref() == Some("*"))?;
    match path {
        ["commands"] => {
            let mut body = req.body.clone();
            if let Some(fields) = body.as_object_mut() {
                fields.remove("session_defaults");
                fields.remove("no_welcome");
            }
            let decl: Declaration =
                serde_json::from_value(body).map_err(|e| invalid(e.to_string()))?;
            decl.validate().map_err(invalid)?;
            let data = json!(decl).to_string();
            if data.len() > 65536 {
                return Err(invalid("Command declaration exceeds 64 KiB"));
            }
            db.execute(
                "INSERT INTO actor_commands VALUES(?,?) ON CONFLICT(agent_id)
                 DO UPDATE SET commands=excluded.commands",
                params![actor, data],
            )?;
        }
        ["services", name] if slug(name) => {
            if req.method == "DELETE" {
                if db.execute(
                    "DELETE FROM actor_slugs WHERE agent_id=? AND slug=?",
                    params![actor, name],
                )? == 0
                {
                    return Err(missing());
                }
            } else {
                if db
                    .prepare_cached("SELECT 1 FROM actor_slugs WHERE slug=? AND agent_id!=?")?
                    .exists(params![name, actor])?
                {
                    return Err(conflict("Service name taken. Choose a different name."));
                }
                if db
                    .prepare_cached("SELECT 1 FROM actor_slugs WHERE agent_id=? AND slug!=?")?
                    .exists(params![actor, name])?
                {
                    return Err(conflict("Unpublish your existing name first."));
                }
                db.execute(
                    "INSERT OR IGNORE INTO actor_slugs VALUES(?,?)",
                    params![name, actor],
                )?;
            }
        }
        _ => return Err(invalid("Invalid actor slug")),
    }
    Ok(())
}

pub fn validate(db: &Connection, id: &str, call: &Invocation) -> Result<()> {
    declaration(db, id)?
        .find(&call.name)
        .and_then(|c| c.check(&call.args))
        .map_err(invalid)
}
