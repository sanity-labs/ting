use super::*;
use api::Call;
use policy::{Selector, require};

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
pub(crate) fn slug(req: &Call) -> Result<Option<&str>> {
    req.body.get("slug").map(|v| {
        v.as_str().filter(|s| ting_skills::resources::is_slug(s))
            .ok_or_else(|| invalid("Expected a slug of 1–63 lowercase letters or digits with single hyphens, including a letter. Ting IDs, resource IDs and 'subscribed' are reserved."))
    }).transpose()
}

pub(crate) fn reserve(db: &Connection, id: &str, slug: &str) -> Result<()> {
    db.execute(
        "INSERT INTO ting_slugs(slug,ting_id,created_ms) VALUES(?,?,?) ON CONFLICT(slug) DO NOTHING",
        params![slug, id, now()],
    )?;
    let owned: bool = db.query_row(
        "SELECT ting_id=? FROM ting_slugs WHERE slug=?",
        params![id, slug],
        |r| r.get(0),
    )?;
    if !owned {
        return Err(conflict("Slug is already reserved"));
    }
    db.execute("UPDATE tings SET slug=? WHERE id=?", params![slug, id])?;
    Ok(())
}

fn welcome(req: &Call) -> Result<Option<&str>> {
    let Some(raw) = req.body.get("welcome") else {
        return Ok(None);
    };
    let text = raw
        .as_str()
        .ok_or_else(|| invalid("Expected welcome text"))?;
    ting_skills::welcome(text).map_err(invalid)?;
    Ok(Some(text))
}
fn object(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id":row.get::<_,String>(0)?, "slug":row.get::<_,Option<String>>(5)?,
        "title":row.get::<_,String>(1)?,
        "description":row.get::<_,String>(2)?,
        "state":row.get::<_,String>(3)?, "welcome":row.get::<_,String>(4)?
    }))
}
pub fn list(db: &Connection, req: &Call) -> Result {
    let access = req.access(db, None)?;
    let filter = req.param("filter").unwrap_or("live");
    if !matches!(filter, "live" | "archived" | "all") {
        return Err(invalid("Invalid filter"));
    }
    let mut items: Vec<Value> = db
        .prepare(
            "SELECT id,title,description,state,welcome,slug FROM tings WHERE state!='creating'
                  AND (?1='all' OR state=?1) ORDER BY id",
        )?
        .query_map([filter], object)?
        .collect::<rusqlite::Result<_>>()?;
    items.retain(|v| access.catalog(v["id"].as_str().unwrap_or_default()));
    req.page("tings", items)
}
pub fn read(db: &Connection, req: &Call, id: &str) -> Result {
    require(req.access(db, None)?.catalog(id))?;
    sessions::target(db, id, false)?;
    metadata(db, id)
}
pub(crate) fn metadata(db: &Connection, id: &str) -> Result {
    Ok(db.query_row(
        "SELECT id,title,description,state,welcome,slug FROM tings WHERE id=?",
        [id],
        object,
    )?)
}
pub fn update(db: &mut Connection, req: &Call, id: &str) -> Result {
    require(req.auth.policy.manage.tings)?;
    sessions::target(db, id, true)?;
    let (title, description) = fields(req)?;
    let welcome = welcome(req)?;
    if (title.is_some() || description.is_some() || welcome.is_some())
        && db
            .prepare_cached("SELECT 1 FROM linked_tings WHERE ting_id=?")?
            .exists([id])?
    {
        return Err(conflict(
            "Only the local alias can be changed here. Edit the ting at its origin",
        ));
    }
    let slug = slug(req)?;
    if title.is_none() && description.is_none() && welcome.is_none() && slug.is_none() {
        return Err(invalid("Supply a slug, title, description or welcome"));
    }
    let tx = db.transaction()?;
    if let Some(slug) = slug {
        reserve(&tx, id, slug)?;
    }
    tx.execute(
        "UPDATE tings SET title=coalesce(?,title),description=coalesce(?,description),welcome=coalesce(?,welcome) WHERE id=?",
        params![title, description, welcome,id],
    )?;
    let row = metadata(&tx, id)?;
    tx.commit()?;
    Ok(row)
}
pub fn create(app: &App, req: &Call) -> Result {
    let grant = &req.auth.policy;
    require(grant.manage.tings)?;
    let auto = grant.manage.subscriptions
        && grant.identity.is_some()
        && (!req.identity.is_empty() || !req.session.is_empty())
        && grant.tings == Selector::Subscribed;
    let (title, desc) = fields(req)?;
    let slug = slug(req)?;
    let title = title.ok_or_else(|| invalid("Title is required"))?;
    let desc = desc.unwrap_or_default();
    let welcome = welcome(req)?.unwrap_or_default();
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    auth::user(&db, req)?;
    let creator = auto
        .then(|| sessions::resolve(&db, req, true).map(|v| v.0))
        .transpose()?;
    let ting_id = loop {
        let ting_id = id("t-", 5);
        if db.execute(
            "INSERT OR IGNORE INTO tings(id,title,description,state,welcome) VALUES(?,?,?,'creating',?)",
            params![ting_id, title, desc, welcome],
        )? == 1
        {
            break ting_id;
        }
    };
    if let Some(slug) = slug {
        reserve(&db, &ting_id, slug)?;
    }
    db.commit()?;
    drop(guard);
    app.workers.initialize(&ting_id, creator.as_deref())?;
    let mut guard = app.db()?;
    let db = guard.transaction()?;
    db.execute("UPDATE tings SET state='live' WHERE id=?", [&ting_id])?;
    if let Some(a) = &creator {
        sessions::add(&db, a, &ting_id)?
    }
    let watchers = strings(&db, "SELECT agent_id FROM join_all", [])?;
    let result = metadata(&db, &ting_id)?;
    db.commit()?;
    app.live.registry();
    for actor in watchers {
        app.waits.wake(&actor)
    }
    if let Some(a) = creator {
        app.waits.wake(&a)
    }
    Ok(result)
}

pub fn archive(app: &App, req: &Call, id: &str) -> Result {
    require(req.auth.policy.manage.tings)?;
    sessions::target(&*app.db()?, id, false)?;
    if app.links.is_linked(id) {
        return Err(conflict("Use unlink to remove a linked ting"));
    }
    // Serialize the fence after already admitted writes in this ting.
    app.workers.run(id, |_| {
        let mut guard = app.db()?;
        let tx = guard.transaction()?;
        auth::user(&tx, req)?;
        let slug: Option<String> = tx.query_row(
            "UPDATE tings SET state='archived' WHERE id=? RETURNING slug",
            [id],
            |r| r.get(0),
        )?;
        tx.execute("DELETE FROM joined_tings WHERE ting_id=?", [id])?;
        tx.commit()?;
        drop(guard);
        app.wake();
        Ok(json!({"id":id,"slug":slug,"state":"archived"}))
    })
}
