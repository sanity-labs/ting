//! Resolve installation-local names at the boundary. The workers, receipts,
//! grants, cursors and saved deliveries always use canonical IDs.
use super::*;
use api::Call;
use std::collections::BTreeMap;
use ting_skills::resources::{is_slug, is_ting_id, qualifier};

pub(crate) fn lookup(db: &Connection, slug: &str) -> Result<(String, String)> {
    Ok(db
        .prepare_cached(
            "SELECT t.id,t.slug FROM ting_slugs s JOIN tings t ON t.id=s.ting_id
         WHERE s.slug=? AND t.state!='creating'",
        )?
        .query_row([slug], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

pub fn deprecated(old: &str, current: &str) -> String {
    format!("Slug '{old}' is deprecated. Use '{current}' instead.")
}

struct Resolution {
    id: String,
    warning: Option<String>,
}

#[derive(Default)]
pub struct Resolver {
    resolved: BTreeMap<String, Resolution>,
    extra: Vec<String>,
}

// Resolve an actor selector only under a valid credential.
fn actor(app: &App, req: &Call, value: &mut String) -> Result<()> {
    if ting_skills::actors::slug(value) {
        let db = app.db()?;
        auth::user(&db, req)?;
        let id = actors::resolve(&db, value)?;
        if !req.auth.policy.users.allows(&id) && sessions::optional(&db, req)?.as_ref() != Some(&id)
        {
            return Err(missing());
        }
        *value = id;
    }
    Ok(())
}

/// Unlike the local service directory, a peer can resolve names only among
/// the current members of its pinned ting. Unknown and hidden look alike.
pub(crate) fn origin_actor(
    db: &Connection,
    ting: &str,
    actor: &str,
    policy: &policy::Policy,
    selector: &str,
) -> Result<String> {
    if !ting_skills::actors::slug(selector) {
        return Ok(selector.into());
    }
    db.prepare_cached("SELECT s.agent_id FROM actor_slugs s JOIN joined_tings j USING(agent_id) WHERE j.ting_id=? AND s.slug=?")?
        .query_row(params![ting,selector],|r|r.get(0)).optional()?.filter(|id:&String|id==actor||policy.users.allows(id)).ok_or_else(missing)
}

impl Resolver {
    pub fn warnings(&self) -> impl Iterator<Item = &str> {
        self.resolved
            .values()
            .filter_map(|r| r.warning.as_deref())
            .chain(self.extra.iter().map(String::as_str))
    }

    pub fn extend<'a>(&mut self, warnings: impl Iterator<Item = &'a str>) {
        // Header values are ASCII. Paths can hold other characters.
        self.extra.extend(warnings.map(|w| {
            w.chars()
                .map(|c| {
                    if c.is_ascii() && !c.is_control() {
                        c
                    } else {
                        '?'
                    }
                })
                .collect()
        }));
    }

    // A PATCH through an older spelling can change the recommendation.
    pub fn renamed(&mut self, row: &Value) {
        if let Some(slug) = row["slug"].as_str() {
            for (old, r) in &mut self.resolved {
                if row["id"] == r.id && r.warning.is_some() {
                    r.warning = Some(if old == slug {
                        format!("Slug '{old}' was deprecated and is now current again.")
                    } else {
                        deprecated(old, slug)
                    });
                }
            }
        }
    }

    pub fn headers(&self, response: &mut Response) {
        for warning in self.warnings() {
            response
                .headers_mut()
                .append("x-ting-warning", warning.parse().expect("ASCII slugs"));
        }
    }

    pub fn resolve(&mut self, app: &App, req: &Call, name: &str) -> Result<Option<&str>> {
        if is_ting_id(name) || !is_slug(name) {
            return Ok(None);
        }
        if !self.resolved.contains_key(name) {
            let db = app.db()?;
            auth::user(&db, req)?;
            let (id, current) = lookup(&db, name)?;
            if !req.access(&db, None)?.catalog(&id) {
                // A feed grant can still read saved copies after leaving.
                // The normal operation-specific checks still run on the ID.
                let actor = sessions::resolve(&db, req, false).map_err(|_| missing())?.0;
                drop(db);
                if !router::has_delivery(app, &actor, &id)? {
                    return Err(missing());
                }
            }
            let warning = (name != current).then(|| deprecated(name, &current));
            self.resolved
                .insert(name.into(), Resolution { id, warning });
        }
        Ok(Some(&self.resolved[name].id))
    }

    fn reference(&mut self, app: &App, req: &Call, s: &mut String, dotted: bool) -> Result<()> {
        let prefix = if dotted {
            s.split_once('.').map(|p| p.0)
        } else {
            qualifier(s)
        };
        if let Some(name) = prefix
            && let Some(id) = self.resolve(app, req, name)?
        {
            s.replace_range(..name.len(), id);
        }
        Ok(())
    }

    fn fields(&mut self, app: &App, req: &Call, body: &mut Value, keys: &[&str]) -> Result<()> {
        for key in keys {
            let Some(value) = body.get_mut(*key) else {
                continue;
            };
            let fields = match value {
                Value::Array(values) => values.as_mut_slice(),
                other => std::slice::from_mut(other),
            };
            for field in fields {
                if let Value::String(s) = field {
                    self.reference(app, req, s, false)?;
                }
            }
        }
        Ok(())
    }

    // Address fields (unlike search terms) can name a service as alias:slug.
    fn destinations(&mut self, app: &App, req: &Call, v: &mut Value) -> Result<()> {
        if let Some(to) = v.get_mut("to") {
            let targets = match to {
                Value::Array(a) => a.as_mut_slice(),
                item => std::slice::from_mut(item),
            };
            for item in targets {
                if let Value::String(s) = item
                    && let Some(ting) = ting_skills::actors::qualifier(s)
                    && let Some(id) = self.resolve(app, req, ting)?
                {
                    s.replace_range(..ting.len(), id);
                }
            }
        }
        Ok(())
    }

    pub fn query(&mut self, app: &App, req: &Call, v: &mut Value) -> Result<()> {
        if let Some(Value::String(name)) = v.get_mut("ting")
            && let Some(id) = self.resolve(app, req, name)?
        {
            *name = id.into();
        }
        if v["type"] == "feed" || !v["ting"].as_str().is_some_and(|t| app.links.is_linked(t)) {
            actors::query(v, |s| actor(app, req, s))?;
        }
        self.destinations(app, req, v)
    }

    // Only visit selector fields, never user content, metadata or scripts.
    pub fn request(&mut self, app: &App, req: &mut Call) -> Result<()> {
        const PREFIX: &str = "tings/";
        if let Some(path) = req.path.strip_prefix(PREFIX) {
            let name = path.split('/').next().unwrap();
            if let Some(id) = self.resolve(app, req, name)? {
                req.path
                    .replace_range(PREFIX.len()..PREFIX.len() + name.len(), id);
            }
        }
        if let Some(name) = req.param("ting")
            && let Some(id) = self.resolve(app, req, name)?
        {
            req.query.insert("ting".into(), id.into());
        }
        for key in ["to", "matching"] {
            if let Some(mut value) = req.query.remove(key) {
                if key == "to"
                    && let Some(ting) = ting_skills::actors::qualifier(&value)
                    && let Some(id) = self.resolve(app, req, ting)?
                {
                    value.replace_range(..ting.len(), id);
                } else {
                    self.reference(app, req, &mut value, false)?;
                }
                req.query.insert(key.into(), value);
            }
        }
        let by_id =
            req.path == "actors" || req.path.ends_with("/actors") || req.path.ends_with("/members");
        // Feed selectors are evaluated at home. A linked roster or message
        // query must instead resolve service names among origin members.
        let peer_selectors = app.links.any()
            && !req.path.starts_with("feed")
            && req
                .path
                .strip_prefix("tings/")
                .and_then(|s| s.split('/').next())
                .or(req.param("ting"))
                .is_some_and(|t| app.links.is_linked(t));
        for key in ["from", "to", "owner", "assigned_to", "id"] {
            if peer_selectors {
                break;
            }
            if (key != "id" || by_id) && req.param(key).is_some_and(ting_skills::actors::slug) {
                let mut value = req.query.remove(key).unwrap();
                actor(app, req, &mut value)?;
                req.query.insert(key.into(), value);
            }
        }
        let mut body = std::mem::take(&mut req.body);
        if req.path == "tokens/restrict"
            && let Some(Value::Array(users)) = body.get_mut("users")
        {
            for user in users {
                if let Value::String(name) = user {
                    actor(app, req, name)?
                }
            }
        }
        match req.path.as_str() {
            "connect" | "tokens/restrict" => {
                if let Some(Value::Array(names)) = body.get_mut("tings") {
                    for name in names {
                        if let Value::String(s) = name
                            && let Some(id) = self.resolve(app, req, s)?
                        {
                            *s = id.into();
                        }
                    }
                }
            }
            "query" => self.query(app, req, &mut body)?,
            path => match path.split('/').collect::<Vec<_>>().as_slice() {
                ["tings", _, "messages"] => {
                    if let Some(Value::String(reply)) = body.get_mut("reply_to") {
                        self.reference(app, req, reply, true)?;
                    }
                    self.destinations(app, req, &mut body)?;
                }
                ["tings", _, "subscriptions"] => {
                    if let Some(Value::String(id)) = body.get_mut("id") {
                        self.reference(app, req, id, true)?;
                    }
                    self.fields(app, req, &mut body, &["target"])?;
                }
                ["tings", _, "resources"] => {
                    self.fields(app, req, &mut body, &["target", "dest", "scope", "terms"])?;
                    if let Some(q) = body.get_mut("query") {
                        self.fields(app, req, q, &["target", "id", "glob"])?;
                    }
                }
                _ => {}
            },
        }
        req.body = body;
        Ok(())
    }
}

// Batch by the IDs actually visible on this page, including retained copies
// from tings the recipient has since left.
pub fn current<'a>(
    db: &Connection,
    ids: impl Iterator<Item = &'a str>,
) -> Result<BTreeMap<String, String>> {
    let ids: std::collections::BTreeSet<_> = ids.collect();
    if ids.is_empty() {
        return Ok(Default::default());
    }
    Ok(db.prepare_cached(
        "SELECT id,slug FROM tings WHERE slug IS NOT NULL AND id IN (SELECT value FROM json_each(?))"
    )?.query_map([json!(ids).to_string()], |r| Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}
