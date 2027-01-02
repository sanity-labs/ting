//! Home catalog state. An alias never changes a remote ID, and uninstalling
//! a route does not free a name or let a new origin inherit a checkpoint.
use super::*;
use crate::{api::Call, catalog};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Offer {
    pub link: String,
    pub id: String,
    pub title: String,
    pub description: String,
    pub welcome: String,
    pub slug: Option<String>,
}

pub(super) fn manage(db: &Connection, req: &Call) -> Result<()> {
    auth::user(db, req)?;
    // A link delegates the full strength of an installation; even a grant
    // that can edit metadata is not authority to delegate a stronger grant.
    policy::require(req.auth.parent.is_none())
}

pub(super) fn install(app: &App, req: &Call, url: &str, origin: &str, offer: Offer) -> Result {
    let Offer {
        link,
        id,
        title,
        description,
        welcome,
        slug,
    } = offer;
    let slug = catalog::slug(req)?.map(str::to_owned).or(slug);
    if !valid(&id, "t-", 5)
        || !valid(&link, "link-", 24)
        || description.len() > 4096
        || slug
            .as_deref()
            .is_some_and(|s| !ting_skills::resources::is_slug(s))
    {
        return Err(invalid("Invalid linked ting metadata"));
    }
    check_text(&title, 256, "title")?;
    ting_skills::welcome(&welcome).map_err(invalid)?;
    let mut db = app.db()?;
    let tx = db.transaction()?;
    manage(&tx, req)?;
    let existing: Option<(String, String, bool)> = tx
        .query_row(
            "SELECT origin,link_id,disabled_ms IS NULL FROM linked_tings WHERE ting_id=?",
            [&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((pinned, previous, live)) = existing {
        if pinned != origin || (live && previous != link) {
            return Err(conflict("Ting ID is already reserved"));
        }
        if live {
            let mut row = catalog::metadata(&tx, &id)?;
            if row["slug"].as_str() != slug.as_deref() {
                return Err(conflict("Ting already linked under a different name"));
            }
            row["link"] = json!(link);
            return Ok(row);
        }
        if previous == link {
            return Err(conflict("This link was removed. Request a new invitation"));
        }
        tx.execute(
            "UPDATE tings SET title=?,description=?,welcome=?,state='live' WHERE id=?",
            params![title, description, welcome, id],
        )?;
        tx.execute(
            "UPDATE linked_tings SET link_id=?,url=?,disabled_ms=NULL WHERE ting_id=?",
            params![link, url, id],
        )?;
        tx.execute("DELETE FROM link_members WHERE ting_id=?", [&id])?;
    } else {
        // Do not transition through 'creating': that triggers automatic local
        // join-all and crash recovery that would create a shadow SQLite file.
        let created = tx.execute(
            "INSERT INTO tings(id,title,description,welcome,state) VALUES(?,?,?,?,'live') ON CONFLICT(id) DO NOTHING",
            params![id, title, description, welcome],
        )?;
        if created == 0 {
            return Err(conflict("Ting ID is already reserved"));
        }
        tx.execute(
            "INSERT INTO linked_tings(ting_id,link_id,origin,url) VALUES(?,?,?,?)",
            params![id, link, origin, url],
        )?;
    }
    if let Some(slug) = slug {
        catalog::reserve(&tx, &id, &slug)?;
    }
    let mut row = catalog::metadata(&tx, &id)?;
    row["link"] = json!(link);
    tx.commit()?;
    // Publish before releasing the registry to readers. Never remove the hint.
    app.links.reserve(id);
    drop(db);
    app.wake();
    Ok(row)
}

pub(super) fn unlink(app: &App, req: &Call, ting: &str) -> Result {
    let mut db = app.db()?;
    let tx = db.transaction()?;
    manage(&tx, req)?;
    let previous = match Target::live(&tx, ting) {
        Ok(dest) => Some(dest),
        Err(Error(404, ..)) => None,
        Err(e) => return Err(e),
    };
    if tx.execute(
        "UPDATE linked_tings SET disabled_ms=coalesce(disabled_ms,?) WHERE ting_id=?",
        params![now(), ting],
    )? == 0
    {
        return Err(missing());
    }
    tx.execute("UPDATE tings SET state='archived' WHERE id=?", [ting])?;
    tx.execute("DELETE FROM joined_tings WHERE ting_id=?", [ting])?;
    tx.execute(
        "UPDATE link_members SET desired=0,confirmed=0,generation=generation+1 WHERE ting_id=? AND desired",
        [ting],
    )?;
    tx.commit()?;
    drop(db);
    app.wake();
    if let Some(dest) = previous {
        withdraw(app, dest);
    }
    Ok(json!({"id":ting}))
}
