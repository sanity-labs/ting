//! Catalog and subscription metadata live in the registry. The physical
//! "nuums" table and directory keep their v1 names for existing installations.
use super::*;
use api::Call;
use policy::{Selector, require};

pub fn owner(db: &Connection, ch: &str, live: bool) -> Result<String> {
    if !valid(ch, "ch-", 5) {
        return Err(missing());
    }
    let (space, state): (String, String) = db.query_row(
        "SELECT space_id,state FROM channels WHERE id=?",
        [ch],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    sessions::target(db, &space, live)?;
    if live && state != "live" {
        return Err(conflict("Channel is archived"));
    }
    Ok(space)
}

fn fields(req: &Call) -> Result<(Option<&str>, Option<&str>)> {
    let field = |key: &str| {
        req.body
            .get(key)
            .map(|v| v.as_str().ok_or_else(|| invalid("Expected text")))
            .transpose()
    };
    let title = field("title")?;
    let description = field("description")?;
    if let Some(t) = title {
        check_text(t, 256, "title")?
    }
    if description.is_some_and(|s| s.len() > 4096) {
        return Err(invalid("Description too long"));
    }
    Ok((title, description))
}
fn object(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let mut v = json!({
        "id":row.get::<_,String>(0)?,
        "title":row.get::<_,String>(1)?,
        "description":row.get::<_,String>(2)?,
        "state":row.get::<_,String>(3)?
    });
    if let Some(space) = row.get::<_, Option<String>>(4)? {
        v["space"] = json!(space)
    }
    Ok(v)
}
pub fn list(db: &Connection, req: &Call, kind: &str) -> Result {
    let access = req.access(db, None)?;
    let filter = req.param("filter").unwrap_or("live");
    if !matches!(filter, "live" | "archived" | "all") {
        return Err(invalid("Invalid filter"));
    }
    let space = req.param("space");
    if let Some(id) = space {
        require(access.catalog(id, None))?;
        sessions::target(db, id, false)?
    }
    let sql = if kind == "spaces" {
        "SELECT id,title,description,state,NULL FROM nuums WHERE state!='creating'
         AND (?1='all' OR state=?1) AND ?2 IS NULL ORDER BY id"
    } else {
        "SELECT id,title,description,state,space_id FROM channels
         WHERE (?1='all' OR state=?1) AND (?2 IS NULL OR space_id=?2) ORDER BY id"
    };
    let mut items: Vec<Value> = db
        .prepare(sql)?
        .query_map(params![filter, space], object)?
        .collect::<rusqlite::Result<_>>()?;
    items.retain(|v| {
        let id = v["id"].as_str().unwrap_or_default();
        match v["space"].as_str() {
            Some(space) => access.catalog(space, Some(id)),
            None => access.catalog(id, None),
        }
    });
    req.page(kind, items)
}
pub fn read(db: &Connection, req: &Call, kind: &str, id: &str) -> Result {
    let access = req.access(db, None)?;
    if kind == "spaces" {
        require(access.catalog(id, None))?
    } else {
        require(access.catalog(&owner(db, id, false)?, Some(id)))?
    }
    metadata(db, kind, id)
}
fn metadata(db: &Connection, kind: &str, id: &str) -> Result {
    let sql = if kind == "spaces" {
        sessions::target(db, id, false)?;
        "SELECT id,title,description,state,NULL FROM nuums WHERE id=?"
    } else {
        owner(db, id, false)?;
        "SELECT id,title,description,state,space_id FROM channels WHERE id=?"
    };
    Ok(db.query_row(sql, [id], object)?)
}
pub fn update(db: &Connection, req: &Call, kind: &str, id: &str) -> Result {
    req.auth.policy.management(kind)?;
    read(db, req, kind, id)?;
    let (title, description) = fields(req)?;
    if title.is_none() && description.is_none() {
        return Err(invalid("Supply a title or description"));
    }
    let sql = if kind == "spaces" {
        sessions::target(db, id, true)?;
        "UPDATE nuums SET title=coalesce(?,title),description=coalesce(?,description) WHERE id=?"
    } else {
        owner(db, id, true)?;
        "UPDATE channels SET title=coalesce(?,title),description=coalesce(?,description) WHERE id=?"
    };
    db.execute(sql, params![title, description, id])?;
    metadata(db, kind, id)
}
pub fn create(app: &App, req: &Call, kind: &str) -> Result {
    let grant = &req.auth.policy;
    grant.management(kind)?;
    let auto = grant.manage.subscriptions
        && grant.identity.is_some()
        && (!req.identity.is_empty() || !req.session.is_empty())
        && if kind == "spaces" {
            grant.spaces == Selector::Subscribed
        } else {
            grant.channels == Selector::Subscribed
        };
    let (title, desc) = fields(req)?;
    let title = title.ok_or_else(|| invalid("Title is required"))?;
    let desc = desc.unwrap_or_default();
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    auth::user(&db, req)?;
    let creator = auto
        .then(|| sessions::resolve(&db, req, true).map(|v| v.0))
        .transpose()?;
    if kind == "channels" {
        let policy = req.access(&db, creator.as_deref())?;
        let hint = || invalid("Specify --space <id> or join exactly one space");
        let space = match req.body.get("space") {
            Some(value) => value.as_str().ok_or_else(hint)?.to_owned(),
            None => {
                let (actor, _) = sessions::resolve(&db, req, false)
                    .map_err(|e| if e.1 == "no_identity" { hint() } else { e })?;
                let mut joined = sessions::joined(&db, &actor)?;
                joined.retain(|s| policy.spaces.allows(s));
                let [only] = joined.as_slice() else {
                    return Err(hint());
                };
                only.clone()
            }
        };
        policy.space(&space)?;
        sessions::target(&db, &space, true)?;
        loop {
            let ch = id("ch-", 5);
            if db.execute(
                "INSERT OR IGNORE INTO channels VALUES(?,?,?,?,'live')",
                params![ch, space, title, desc],
            )? == 1
            {
                if let Some(a) = &creator {
                    sessions::add(&db, a, &space)?;
                    db.execute(
                        "INSERT INTO channel_joins(channel_id,agent_id) VALUES(?,?)",
                        params![ch, a],
                    )?;
                    sessions::subscription(&db, &space, a, &ch, true, Some(sessions::WEEK), None)?;
                }
                let result = metadata(&db, kind, &ch)?;
                db.commit()?;
                drop(guard);
                if let Some(a) = creator {
                    app.workers
                        .run(&space, |db| router::flush(app, db, &space))?;
                    app.waits.wake(&a)
                }
                return Ok(result);
            }
        }
    }
    let uu = loop {
        let uu = id("uu", 5);
        if db.execute(
            "INSERT OR IGNORE INTO nuums VALUES(?,?,?,'creating')",
            params![uu, title, desc],
        )? == 1
        {
            break uu;
        }
    };
    db.commit()?;
    drop(guard);
    app.workers.initialize(&uu, creator.as_deref())?;
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    db.execute("UPDATE nuums SET state='live' WHERE id=?", [&uu])?;
    if let Some(a) = &creator {
        sessions::add(&db, a, &uu)?
    }
    let result = metadata(&db, kind, &uu)?;
    db.commit()?;
    if let Some(a) = creator {
        app.waits.wake(&a)
    }
    Ok(result)
}

pub fn archive(app: &App, req: &Call, kind: &str, id: &str) -> Result {
    req.auth.policy.management(kind)?;
    let channel = kind == "channels";
    let space = {
        let db = app.db()?;
        auth::user(&db, req)?;
        if channel {
            let space = owner(&db, id, false)?;
            req.access(&db, None)?.space(&space)?;
            space
        } else {
            sessions::target(&db, id, false)?;
            id.to_owned()
        }
    };
    // Serialize the fence after already admitted sends in this space.
    let (state, id) = (app.clone(), id.to_owned());
    let uu = space.clone();
    app.workers.run(&space, move |db| {
        let mut guard = state.db()?;
        let tx = guard.transaction()?;
        auth::user(&tx, req)?;
        if channel {req.access(&tx,None)?.space(&uu)?}
        tx.execute("INSERT INTO pending_subscriptions(id,space,actor,channel,joined,created_ms)
            SELECT 'evt-'||lower(hex(randomblob(12))),space_id,agent_id,channel_id,0,?
            FROM channel_joins JOIN channels ON id=channel_id WHERE space_id=? AND (? IS NULL OR channel_id=?)",
            params![now(),uu,channel.then_some(&id),id])?;
        if channel {
            tx.execute("UPDATE channels SET state='archived' WHERE id=?", [&id])?;
            tx.execute("DELETE FROM channel_joins WHERE channel_id=?", [&id])?;
        } else {
            tx.execute("UPDATE nuums SET state='archived' WHERE id=?", [&id])?;
            tx.execute("DELETE FROM joined_nuums WHERE nuum_id=?", [&id])?;
            tx.execute(
                "UPDATE channels SET state='archived' WHERE space_id=?",
                [&id],
            )?;
            tx.execute(
                "DELETE FROM channel_joins WHERE channel_id IN
                (SELECT id FROM channels WHERE space_id=?)",
                [&id],
            )?;
        }
        tx.commit()?;
        drop(guard);
        router::flush(&state,db,&uu)?;
        state.wake();
        Ok(json!({"id":id,"state":"archived"}))
    })
}
