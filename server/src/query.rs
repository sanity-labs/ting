//! One-off reads and live windows share these definitions and executors.
use super::*;
use api::Call;
use serde::Deserialize;

fn limit() -> usize {
    50
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Query {
    Tings {
        filter: Option<String>,
        #[serde(default = "limit")]
        limit: usize,
    },
    Actors {
        id: Option<String>,
        ting: Option<String>,
        filter: Option<String>,
        #[serde(default = "limit")]
        limit: usize,
    },
    Resource {
        ting: String,
        id: Option<String>,
        path: Option<String>,
        #[serde(default)]
        include: Vec<Include>,
    },
    Resources {
        ting: String,
        path: String,
        #[serde(default)]
        include: Vec<Include>,
        #[serde(default = "limit")]
        limit: usize,
        start: Option<String>,
        kind: Option<String>,
        owner: Option<String>,
        assigned_to: Option<String>,
        state: Option<String>,
    },
    Workflows {
        ting: String,
        path: Option<String>,
        state: Option<String>,
        assigned_to: Option<String>,
        #[serde(default)]
        unassigned: bool,
        #[serde(default)]
        all: bool,
        #[serde(default = "limit")]
        limit: usize,
    },
    Search {
        ting: String,
        text: String,
        path: Option<String>,
        #[serde(default = "limit")]
        limit: usize,
    },
    Messages(Stream),
    Events(Stream),
    History(Stream),
    Feed(Stream),
}

#[derive(Clone, Copy, Deserialize, serde::Serialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum Include {
    Workflow,
    Subscribers,
    Content,
    Messages,
    Children,
}

#[derive(Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Stream {
    pub ting: Option<String>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub thread: Option<String>,
    pub search: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    #[serde(default)]
    pub bodies: bool,
    /// When true and `to` names a resource path or ID, match messages targeting
    /// any current resource at or below that folder (following moves).
    #[serde(default)]
    pub subtree: bool,
    #[serde(default = "limit")]
    pub limit: usize,
}

impl Query {
    pub fn stream(&self) -> Option<&Stream> {
        match self {
            Self::Messages(s) | Self::Events(s) | Self::History(s) | Self::Feed(s) => Some(s),
            _ => None,
        }
    }
    // A viewport may start with just one row. Forward delivery should drain
    // a burst in bounded batches independent of that initial window.
    pub fn forward_batch(&self) -> Self {
        let mut q = self.clone();
        if let Self::Messages(s) | Self::Events(s) | Self::History(s) | Self::Feed(s) = &mut q {
            s.limit = 500;
        }
        q
    }
    pub(crate) fn home_group<'a>(&'a self, app: &App) -> &'a str {
        if let Self::Actors { ting: Some(t), .. } = self
            && app.links.is_linked(t)
        {
            return t;
        }
        self.group()
    }
    pub fn group(&self) -> &str {
        match self {
            Self::Tings { .. } | Self::Actors { .. } => "registry",
            Self::Feed(_) => "feed",
            Self::Resource { ting, .. }
            | Self::Resources { ting, .. }
            | Self::Search { ting, .. }
            | Self::Workflows { ting, .. } => ting,
            Self::Messages(s) | Self::Events(s) | Self::History(s) => {
                s.ting.as_deref().unwrap_or_default()
            }
        }
    }
    fn mine(&self) -> bool {
        match self {
            Self::Resources {
                owner, assigned_to, ..
            } => [owner, assigned_to]
                .iter()
                .any(|v| v.as_deref() == Some("me")),
            Self::Workflows { assigned_to, .. } => assigned_to.as_deref() == Some("me"),
            _ => false,
        }
    }
    pub fn limit(&self) -> usize {
        match self {
            Self::Resource { .. } => 1,
            Self::Actors { limit, .. }
            | Self::Tings { limit, .. }
            | Self::Resources { limit, .. }
            | Self::Search { limit, .. }
            | Self::Workflows { limit, .. } => *limit,
            Self::Messages(s) | Self::Events(s) | Self::History(s) | Self::Feed(s) => s.limit,
        }
    }
}

// A home cannot resolve an origin member's service slug. Parse the rest of
// the schema here and resolve/revalidate that field at the admitted origin.
pub(crate) fn parse_home(app: &App, v: Value) -> Result<Query> {
    let remote = v["type"] != "feed" && v["ting"].as_str().is_some_and(|t| app.links.is_linked(t));
    parse_inner(v, remote)
}
pub fn parse(v: Value) -> Result<Query> {
    parse_inner(v, false)
}
fn parse_inner(v: Value, remote: bool) -> Result<Query> {
    let actor = |a: &str| valid(a, "iam-", 5) || remote && ting_skills::actors::slug(a);

    let mut q: Query = serde_json::from_value(v).map_err(|e| invalid(e.to_string()))?;
    if !(1..=500).contains(&q.limit()) {
        return Err(invalid("Limit must be 1–500"));
    }
    if !matches!(
        q,
        Query::Actors { .. } | Query::Tings { .. } | Query::Feed(_)
    ) && !valid(q.group(), "t-", 5)
    {
        return Err(invalid("Expected ting ID"));
    }
    if let Some(s) = q.stream() {
        if s.before.is_some_and(|n| n <= 0)
            || s.after.is_some_and(|n| n < 0)
            || (s.before.is_some() && s.after.is_some())
        {
            return Err(invalid("Use before (>0) or after (>=0), exclusively"));
        }
        if s.ting.as_ref().is_some_and(|u| !valid(u, "t-", 5)) {
            return Err(invalid("Expected ting ID"));
        }
        if s.from.as_ref().is_some_and(|a| !actor(a))
            || s.thread.as_ref().is_some_and(|t| !valid(t, "msg-", 12))
        {
            return Err(invalid("Invalid sender or thread"));
        }
        if matches!(q, Query::Feed(_) | Query::History(_))
            && (s.bodies
                || s.to.is_some()
                || s.search.is_some()
                || s.since.is_some()
                || s.until.is_some()
                || s.thread.is_some()
                || s.from.is_some())
        {
            return Err(invalid(
                "Feed and history windows accept ting, before, after and limit",
            ));
        }
    }
    if let Query::Resource { id, path, .. } = &q
        && id.is_some() == path.is_some()
    {
        return Err(invalid("Select a resource by id or path"));
    }
    match &mut q {
        Query::Tings { filter, .. } => {
            filter.get_or_insert_with(|| "live".into());
        }
        Query::Actors {
            filter, ting, id, ..
        } => {
            if id.as_ref().is_some_and(|a| !actor(a)) {
                return Err(invalid("Expected actor ID"));
            }
            filter.get_or_insert_with(|| {
                if ting.is_some() {
                    "active".into()
                } else {
                    "all".into()
                }
            });
        }
        Query::Resource { id, path, .. }
            if id.as_ref().is_some_and(|v| !valid(v, "res-", 8))
                || path.as_ref().is_some_and(|v| !v.starts_with('/')) =>
        {
            return Err(invalid("Expected resource ID or absolute path"));
        }
        Query::Resources { kind, state, .. }
            if kind
                .as_deref()
                .is_some_and(|k| !matches!(k, "file" | "folder"))
                || state
                    .as_deref()
                    .is_some_and(|s| !matches!(s, "pending" | "in-progress")) =>
        {
            return Err(invalid("Expected file/folder and pending/in-progress"));
        }
        _ => {}
    }
    if let Query::Resource { include, .. } | Query::Resources { include, .. } = &mut q {
        include.sort();
        include.dedup();
    }
    if let Query::Resources { include, .. } = &q
        && include.contains(&Include::Content)
    {
        return Err(invalid("Request content on one resource"));
    }
    Ok(q)
}

pub fn messages(app: &App, req: &Call, ting: &str) -> Result {
    let mut v = json!({"type":"messages","ting":ting});
    for (key, value) in &req.query {
        v[key] = match key.as_str() {
            "type" | "ting" => return Err(invalid("Unexpected query parameter")),
            "bodies" => json!(
                value
                    .parse::<bool>()
                    .map_err(|_| invalid("Expected true or false"))?
            ),
            "before" | "after" | "limit" => json!(
                value
                    .parse::<i64>()
                    .map_err(|_| invalid("Expected integer"))?
            ),
            _ => json!(value),
        };
    }
    once(app, req, parse_home(app, v)?)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    pub items: Vec<Value>,
    pub more: bool,
    pub through: Option<i64>,
    pub membership_rev: Option<i64>,
}
impl Page {
    pub(crate) fn value(self) -> Value {
        json!({"items":self.items,"more":self.more,"through":self.through})
    }

    pub(crate) fn from_list(mut result: Value) -> Result<Self> {
        Ok(Self {
            items: std::mem::take(result["items"].as_array_mut().ok_or_else(unavailable)?),
            more: result["next"].is_string(),
            through: None,
            membership_rev: None,
        })
    }

    pub fn state(mut items: Vec<Value>, limit: usize) -> Self {
        let more = items.len() > limit;
        items.truncate(limit);
        Self {
            items,
            more,
            through: None,
            membership_rev: None,
        }
    }
    // Latest windows and backward pages come from descending scans.
    // When catching up, advance only through the last returned row if truncated.
    pub fn stream(
        mut items: Vec<Value>,
        more: bool,
        after: Option<i64>,
        head: i64,
        key: &str,
    ) -> Result<Self> {
        let through = if let Some(n) = after {
            if more {
                items
                    .last()
                    .and_then(|v| v[key].as_i64())
                    .ok_or_else(unavailable)?
            } else {
                head.max(n)
            }
        } else {
            items.reverse();
            head
        };
        Ok(Self {
            items,
            more,
            through: Some(through),
            membership_rev: None,
        })
    }
}

pub fn once(app: &App, req: &Call, q: Query) -> Result {
    let page = batch(
        app,
        req,
        q.home_group(app),
        &[(&q, q.stream().and_then(|s| s.after))],
    )?
    .remove(0)?;
    Ok(page.value())
}

pub type Read<'a> = (&'a Query, Option<i64>);

pub fn batch(app: &App, req: &Call, group: &str, reads: &[Read<'_>]) -> Result<Vec<Result<Page>>> {
    if app.links.is_linked(group) {
        return federation::operations::views(app, req, group, reads);
    }
    let db = app.db()?;
    match group {
        "registry" => {
            auth::user(&db, req)?;
            Ok(reads.iter().map(|(q, _)| registry(&db, req, q)).collect())
        }
        "feed" => {
            auth::user(&db, req)?;
            let a = sessions::resolve(&db, req, false)?.0;
            drop(db);
            Ok(reads
                .iter()
                .map(|(q, after)| router::window(app, req, &a, q.stream().unwrap(), *after))
                .collect())
        }
        ting => {
            let home = service::HomeCall::bind(&db, req, true)?;
            if req.anonymous() && reads.iter().any(|(q, _)| q.mine()) {
                return Err(invalid("Select an identity to filter by me"));
            }
            policy::require(req.auth.policy.actions.allows("resource.read"))?;
            let caller = home.local(ting)?;
            drop(db);
            tree::views::batch(app, &caller, reads)
        }
    }
}

impl Query {
    pub(crate) fn registry_params(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let mut params =
            std::collections::BTreeMap::from([("limit".into(), self.limit().to_string())]);
        let filter = match self {
            Self::Actors { filter, id, .. } => {
                if let Some(id) = id {
                    params.insert("id".into(), id.clone());
                }
                filter
            }
            Self::Tings { filter, .. } => filter,
            _ => return Err(invalid("Expected registry query")),
        };
        if let Some(f) = filter {
            params.insert("filter".into(), f.clone());
        }
        Ok(params)
    }
}

fn registry(db: &Connection, req: &Call, q: &Query) -> Result<Page> {
    let mut call = req.clone();
    call.query = q.registry_params()?;
    let result = if matches!(q, Query::Tings { .. }) {
        let mut v = catalog::list(db, &call)?;
        if let Some(a) = sessions::optional(db, &call)? {
            let joined = sessions::joined(db, &a)?;
            for row in v["items"].as_array_mut().unwrap() {
                row["joined"] = json!(joined.iter().any(|s| row["id"] == *s));
            }
        }
        v
    } else if let Query::Actors { ting, .. } = q {
        sessions::actors(db, &call, ting.as_deref())?
    } else {
        return Err(invalid("Expected registry query"));
    };
    Page::from_list(result)
}
