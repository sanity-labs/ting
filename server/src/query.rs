//! One-off reads and live windows share these definitions and executors.
use super::*;
use api::Call;
use serde::Deserialize;

fn limit() -> usize {
    50
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Query {
    Spaces {
        filter: Option<String>,
        #[serde(default = "limit")]
        limit: usize,
    },
    Actors {
        id: Option<String>,
        space: Option<String>,
        filter: Option<String>,
        #[serde(default = "limit")]
        limit: usize,
    },
    Resource {
        space: String,
        id: Option<String>,
        path: Option<String>,
        #[serde(default)]
        include: Vec<Include>,
    },
    Resources {
        space: String,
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
        space: String,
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
        space: String,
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

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub enum Include {
    Workflow,
    Subscribers,
    Content,
    Messages,
    Children,
}

#[derive(Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Stream {
    pub space: Option<String>,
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
    pub fn group(&self) -> &str {
        match self {
            Self::Spaces { .. } | Self::Actors { .. } => "registry",
            Self::Feed(_) => "feed",
            Self::Resource { space, .. }
            | Self::Resources { space, .. }
            | Self::Search { space, .. }
            | Self::Workflows { space, .. } => space,
            Self::Messages(s) | Self::Events(s) | Self::History(s) => {
                s.space.as_deref().unwrap_or_default()
            }
        }
    }
    pub fn limit(&self) -> usize {
        match self {
            Self::Resource { .. } => 1,
            Self::Actors { limit, .. }
            | Self::Spaces { limit, .. }
            | Self::Resources { limit, .. }
            | Self::Search { limit, .. }
            | Self::Workflows { limit, .. } => *limit,
            Self::Messages(s) | Self::Events(s) | Self::History(s) | Self::Feed(s) => s.limit,
        }
    }
}

pub fn parse(v: Value) -> Result<Query> {
    let mut q: Query = serde_json::from_value(v).map_err(|e| invalid(e.to_string()))?;
    if !(1..=500).contains(&q.limit()) {
        return Err(invalid("Limit must be 1–500"));
    }
    if !matches!(
        q,
        Query::Actors { .. } | Query::Spaces { .. } | Query::Feed(_)
    ) && !valid(q.group(), "uu", 5)
    {
        return Err(invalid("Expected space ID"));
    }
    if let Some(s) = q.stream() {
        if s.before.is_some_and(|n| n <= 0)
            || s.after.is_some_and(|n| n < 0)
            || (s.before.is_some() && s.after.is_some())
        {
            return Err(invalid("Use before (>0) or after (>=0), exclusively"));
        }
        if s.space.as_ref().is_some_and(|u| !valid(u, "uu", 5)) {
            return Err(invalid("Expected space ID"));
        }
        if s.from.as_ref().is_some_and(|a| !valid(a, "iam-", 5))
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
                "Feed and history windows accept space, before, after and limit",
            ));
        }
    }
    if let Query::Resource { id, path, .. } = &q
        && id.is_some() == path.is_some()
    {
        return Err(invalid("Select a resource by id or path"));
    }
    match &mut q {
        Query::Spaces { filter, .. } => {
            filter.get_or_insert_with(|| "live".into());
        }
        Query::Actors {
            filter, space, id, ..
        } => {
            if id.as_ref().is_some_and(|a| !valid(a, "iam-", 5)) {
                return Err(invalid("Expected actor ID"));
            }
            filter.get_or_insert_with(|| {
                if space.is_some() {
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

pub fn messages(app: &App, req: &Call, space: &str) -> Result {
    let mut v = json!({"type":"messages","space":space});
    for (key, value) in &req.query {
        v[key] = match key.as_str() {
            "type" | "space" => return Err(invalid("Unexpected query parameter")),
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
    once(app, req, parse(v)?)
}

pub struct Page {
    pub items: Vec<Value>,
    pub more: bool,
    pub through: Option<i64>,
}
impl Page {
    pub fn state(mut items: Vec<Value>, limit: usize) -> Self {
        let more = items.len() > limit;
        items.truncate(limit);
        Self {
            items,
            more,
            through: None,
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
        })
    }
}

pub fn once(app: &App, req: &Call, q: Query) -> Result {
    let page = batch(
        app,
        req,
        q.group(),
        &[(&q, q.stream().and_then(|s| s.after))],
    )?
    .remove(0)?;
    Ok(json!({"items":page.items,"more":page.more,"through":page.through}))
}

pub type Read<'a> = (&'a Query, Option<i64>);

pub fn batch(app: &App, req: &Call, group: &str, reads: &[Read<'_>]) -> Result<Vec<Result<Page>>> {
    let a = {
        let db = app.db()?;
        auth::user(&db, req)?;
        if group == "registry" {
            return Ok(reads.iter().map(|(q, _)| registry(&db, req, q)).collect());
        }
        sessions::resolve(&db, req, false)?.0
    };
    if group == "feed" {
        return Ok(reads
            .iter()
            .map(|(q, after)| router::window(app, req, &a, q.stream().unwrap(), *after))
            .collect());
    }
    tree::views::read(app, req, group, &a, reads)
}

fn registry(db: &Connection, req: &Call, q: &Query) -> Result<Page> {
    let mut call = req.clone();
    call.query.clear();
    call.query.insert("limit".into(), q.limit().to_string());
    let (filter, space) = match q {
        Query::Actors {
            space, filter, id, ..
        } => {
            if let Some(id) = id {
                call.query.insert("id".into(), id.clone());
            }
            (filter, space.as_deref())
        }
        Query::Spaces { filter, .. } => (filter, None),
        _ => return Err(invalid("Expected registry query")),
    };
    if let Some(f) = filter {
        call.query.insert("filter".into(), f.clone());
    }
    let mut result = if matches!(q, Query::Spaces { .. }) {
        let mut v = catalog::list(db, &call)?;
        if let Some(a) = sessions::optional(db, &call)? {
            let joined = sessions::joined(db, &a)?;
            for row in v["items"].as_array_mut().unwrap() {
                row["joined"] = json!(joined.iter().any(|s| row["id"] == *s));
            }
        }
        v
    } else {
        sessions::actors(db, &call, space)?
    };
    Ok(Page {
        items: std::mem::take(result["items"].as_array_mut().unwrap()),
        more: result["next"].is_string(),
        through: None,
    })
}
