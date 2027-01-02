//! Single-ting RPCs. These are alternatives to (not variants of) the public
//! HTTP API: there is no route, token, actor override or callback in a request.
use super::*;
use crate::{
    api::Params,
    service::{Kind, TingCall},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Execute {
    body: Value,
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct View {
    query: Value,
    after: Option<i64>,
}

/// Only the public directory filters are encoded. The receiver constructs
/// the path/cursor scope and ting itself, and never imports a query map.
#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct List {
    limit: Option<String>,
    cursor: Option<String>,
    filter: Option<String>,
    id: Option<String>,
}
impl List {
    fn from_request(req: &Call) -> Self {
        let param = |k| req.param(k).map(str::to_owned);
        Self {
            limit: param("limit"),
            cursor: param("cursor"),
            filter: param("filter"),
            id: param("id"),
        }
    }
    fn params(&self, db: &Connection, call: &TingCall) -> Result<BTreeMap<String, String>> {
        let mut map = BTreeMap::new();
        for (k, v) in [
            ("cursor", &self.cursor),
            ("limit", &self.limit),
            ("filter", &self.filter),
        ] {
            if let Some(v) = v {
                map.insert(k.into(), v.clone());
            }
        }
        if let Some(id) = &self.id {
            map.insert(
                "id".into(),
                slugs::origin_actor(db, &call.ting, &call.actor, &call.policy, id)?,
            );
        }
        Ok(map)
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Exec(Execute),
    Resources(Execute),
    Messages(Execute),
    Files(Execute),
    Copy(Execute),
    Subscriptions(Execute),
    Event { id: String },
    SubscriptionList { matching: Option<String> },
    Actors { list: List },
    Services { list: List },
    Profile { name: String },
    Views { reads: Vec<View> },
}

pub(crate) fn unsupported() -> Error {
    Error(
        422,
        "unsupported_link_operation",
        "This operation is not supported on a linked ting".into(),
    )
}

pub(super) fn receive(app: &App, call: &TingCall, op: Value) -> Result {
    let op: Operation =
        serde_json::from_value(op).map_err(|_| invalid("Invalid peer ting operation"))?;
    let (kind, execute) = match op {
        Operation::Exec(e) => (Kind::Exec, e),
        Operation::Resources(e) => (Kind::Resources, e),
        Operation::Subscriptions(e) => (Kind::Subscriptions, e),
        Operation::Files(e) => (Kind::Files, e),
        Operation::Messages(e) => (Kind::Messages, e),
        Operation::Copy(e) => (Kind::Copy, e),
        Operation::Event { id } => {
            if !valid(&id, "msg-", 12) && !valid(&id, "evt-", 12) {
                return Err(invalid("Expected message or event ID"));
            }
            return call.event(app, &id);
        }
        Operation::SubscriptionList { matching } => {
            return Ok(json!(call.subscriptions(app, matching.as_deref())?));
        }
        Operation::Actors { list } => return list_actors(app, call, &list),
        Operation::Services { list } => {
            let db = app.db()?;
            call.check(&db)?;
            let query = list.params(&db, call)?;
            return actors::directory_page(
                &db,
                &Params {
                    path: &format!("tings/{}/services", call.ting),
                    query: &query,
                },
                Some(&call.actor),
                &call.policy,
                Some(&call.ting),
            );
        }
        Operation::Profile { name } => {
            let db = app.db()?;
            call.check(&db)?;
            let id = slugs::origin_actor(&db, &call.ting, &call.actor, &call.policy, &name)?;
            let mut value =
                actors::profile(&db, &id, &call.policy, Some(&call.actor), Some(&call.ting))?;
            if let Some(m) = value.as_object_mut() {
                m.remove("identity");
            }
            return Ok(value);
        }
        Operation::Views { reads } => return read_views(app, call, reads),
    };
    let fields = execute
        .body
        .as_object()
        .ok_or_else(|| invalid("Expected operation object"))?;
    // The remaining execute families each have their own typed parser in
    // the shared executor. Shell and copy take JSON locally; specify their
    // peer envelopes here so new local-only options are never implicit.
    let allowed: &[&str] = match kind {
        Kind::Exec => &["script", "message", "read_only"],
        Kind::Copy => &["source", "dest", "recursive", "at"],
        _ => &[],
    };
    if !allowed.is_empty() && fields.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid("Unexpected peer operation option"));
    }
    let _slot = if kind == Kind::Exec {
        Some(
            app.shells
                .try_acquire()
                .map_err(|_| Error(429, "busy", "Shell capacity busy".into()))?,
        )
    } else {
        None
    };
    call.execute(app, kind, &execute.body, &execute.key)
}

fn list_actors(app: &App, call: &TingCall, list: &List) -> Result {
    let query = list.params(&*app.db()?, call)?;
    call.actors(
        app,
        &Params {
            path: &format!("tings/{}/actors", call.ting),
            query: &query,
        },
    )
}

// Check the outer query's actual target before resolving actor selectors.
// parse() then validates every field/limit exactly as it does locally. Home
// feed and global/catalogue queries have no encoding on this path.
fn read_views(app: &App, call: &TingCall, reads: Vec<View>) -> Result {
    if reads.is_empty() || reads.len() > 64 {
        return Err(invalid("Expected 1–64 scoped views"));
    }
    let queries = {
        let db = app.db()?;
        call.check(&db)?;
        reads
            .into_iter()
            .map(|View { mut query, after }| {
                policy::require(
                    query["ting"].as_str() == Some(&call.ting)
                        && !matches!(query["type"].as_str(), Some("feed" | "tings")),
                )?;
                actors::query(&mut query, |s| {
                    *s = slugs::origin_actor(&db, &call.ting, &call.actor, &call.policy, s)?;
                    Ok(())
                })?;
                let q = query::parse(query)?;
                if after.is_some_and(|n| n < 0)
                    || after.is_some() && q.stream().is_none_or(|s| s.before.is_some())
                {
                    return Err(invalid("Invalid viewport position"));
                }
                Ok((q, after))
            })
            .collect::<Result<Vec<_>>>()?
    };
    // Tree queries share one snapshot. Directory entries are read under the
    // origin registry, not by a public registry query under a fake token.
    let tree: Vec<_> = queries
        .iter()
        .filter(|(q, _)| !matches!(q, query::Query::Actors { .. }))
        .map(|(q, a)| (q, *a))
        .collect();
    let mut results = if tree.is_empty() {
        Vec::new()
    } else {
        call.views(app, &tree)?
    }
    .into_iter();
    let mut pages = Vec::with_capacity(queries.len());
    for (q, _) in queries {
        let page = if let query::Query::Actors {
            ting,
            filter,
            id,
            limit,
        } = q
        {
            policy::require(ting.as_deref() == Some(&call.ting))?;
            query::Page::from_list(list_actors(
                app,
                call,
                &List {
                    id,
                    filter,
                    limit: Some(limit.to_string()),
                    cursor: None,
                },
            )?)?
        } else {
            results.next().ok_or_else(unavailable)??
        };
        pages.push(page);
    }
    call.check(&*app.db()?)?;
    Ok(json!(pages))
}

pub(crate) fn views(
    app: &App,
    req: &Call,
    ting: &str,
    reads: &[query::Read<'_>],
) -> Result<Vec<Result<query::Page>>> {
    let body = federation::call(
        app,
        req,
        ting,
        json!({"kind":"views","reads":reads.iter().map(|(q,a)|json!({"query":q,"after":a})).collect::<Vec<_>>()}),
    )?;
    let pages: Vec<query::Page> =
        serde_json::from_value(body).map_err(|_| invalid("Invalid peer viewport"))?;
    if pages.len() != reads.len()
        || reads.iter().zip(&pages).any(|((q, _), p)| {
            p.items.len() > q.limit()
                || p.through.is_some() != q.stream().is_some()
                || p.through.is_none() && p.items.iter().any(|v| !v["id"].is_string())
        })
    {
        return Err(invalid("Mismatched peer viewport"));
    }
    Ok(pages.into_iter().map(Ok).collect())
}

pub(crate) fn subscriptions(
    app: &App,
    req: &Call,
    ting: &str,
    matching: Option<&str>,
) -> Result<Vec<Value>> {
    let data = federation::call(
        app,
        req,
        ting,
        json!({"kind":"subscription_list","matching":matching}),
    )?;
    serde_json::from_value(data).map_err(|_| invalid("Invalid peer subscription list"))
}

// Route after home alias normalization. Management, membership and saved
// home views are NOT ordinary ting operations. Unknown linked paths may
// never fall back to opening a local ting database.
pub(crate) fn dispatch(app: &App, req: &Call, path: &[&str]) -> Option<Result> {
    if !app.links.any() {
        return None;
    }
    let method = req.method.as_str();
    let (ting, op) = match (method, path) {
        ("GET", ["services"] | ["actors"])
            if req.param("ting").is_some_and(|t| app.links.is_linked(t)) =>
        {
            (
                req.param("ting")?,
                json!({"kind":path[0],"list":List::from_request(req)}),
            )
        }
        ("GET", ["actors", name]) if req.param("ting").is_some_and(|t| app.links.is_linked(t)) => {
            (req.param("ting")?, json!({"kind":"profile","name":name}))
        }
        (_, ["tings", ting, rest @ ..]) if app.links.is_linked(ting) => {
            match (method, rest) {
                // The main handler owns catalogue metadata, join changes,
                // and GET messages (shared query option parser).
                (_, [] | ["join"] | ["archive"]) | ("GET", ["messages"]) => return None,
                (
                    "POST",
                    [
                        kind @ ("files" | "copy" | "exec" | "subscriptions" | "resources"
                        | "messages"),
                    ],
                ) => {
                    if *kind == "files" && (req.if_none_match.is_some() || req.if_match.is_some()) {
                        return Some(Err(invalid("Use per-change if_match in batch requests")));
                    }
                    (*ting, json!({"kind":kind,"body":req.body,"key":req.key}))
                }
                ("GET", ["members" | "actors"]) => (
                    *ting,
                    json!({"kind":"actors","list":List::from_request(req)}),
                ),
                ("GET", ["events" | "messages", id]) => return Some(read(app, req, ting, id)),
                _ => return Some(reject(app, req, ting)),
            }
        }
        _ => return None,
    };
    Some(federation::call(app, req, ting, op))
}

fn read(app: &App, req: &Call, ting: &str, id: &str) -> Result {
    let actor = {
        let db = app.db()?;
        auth::user(&db, req)?;
        sessions::resolve(&db, req, false)?.0
    };
    match router::read_saved(app, req, &actor, ting, id) {
        Err(Error(404, ..)) => federation::call(app, req, ting, json!({"kind":"event","id":id})),
        result => result,
    }
}
pub(crate) fn reject<T>(app: &App, req: &Call, ting: &str) -> Result<T> {
    // Do not reveal existence of a linked target to an unauthenticated caller.
    federation::target(&*app.db()?, req, ting)?;
    Err(unsupported())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    const T: &str = "t-other";
    const ME: &str = "iam-guest";
    #[test]
    fn codec_preserves_receipts_and_scopes_every_read() {
        let dir = tempfile::tempdir().unwrap();
        let app = service::in_process::node(dir.path(), "tok-user.test");
        service::in_process::catalog(&app, T);
        app.workers.initialize(T, None).unwrap();
        let home = STANDARD.encode([11; 32]);
        let mut v = Visitor {
            link: "link-1".into(),
            ting: T.into(),
            actor: ME.into(),
            generation: 1,
            keys: format!(
                "{} {}",
                STANDARD.encode([12; 32]),
                STANDARD.encode([13; 32])
            ),
            grant: service::Projection {
                read: true,
                send: true,
                write: true,
                subscriptions: true,
                users: policy::Selector::All,
                expires_ms: None,
                credential_tag: "one-grant".into(),
            },
        };
        let profile = GuestProfile {
            name: "Guest".into(),
            description: String::new(),
            kind: "agent".into(),
            commands: None,
            state: None,
        };
        {
            let db = app.db().unwrap();
            db.execute(
                "INSERT INTO peer_links VALUES('link-1',?,?,0,NULL)",
                params![T, home],
            )
            .unwrap();
            db.execute_batch("INSERT INTO agents(session_id,agent_id,harness,external_id,display_name,description) VALUES ('s1','iam-local','identity','private','Origin member',''),('s2','iam-away1','identity','hidden','Other','');
                INSERT INTO actor_slugs(agent_id,slug) VALUES('iam-local','member'),('iam-away1','absent');").unwrap();
            sessions::add(&db, "iam-local", T).unwrap();
            db.execute("INSERT INTO participation(ting_id,agent_id,last_activity_ms) VALUES(?,'iam-local',?)",params![T,now()]).unwrap();
        }
        service::membership(&app, &home, &v, &profile, true, now() + 60_000).unwrap();
        let call = |v: &Visitor, op: Value| {
            super::super::receive(
                &app,
                &home,
                now() + 60_000,
                json!({"kind":"operation","visitor":v,"op":op}),
            )
        };
        let send = json!({"kind":"messages","body":{"to":["member"],"tldr":"hello"},"key":"retry"});
        let receipt = call(&v, send.clone()).unwrap();
        assert_eq!(call(&v, send.clone()).unwrap(), receipt);
        let q = |q| json!({"kind":"views","reads":[{"query":q}]});
        let ledger = call(&v, q(json!({"type":"messages","ting":T,"to":"member"}))).unwrap();
        assert_eq!(ledger[0]["items"][0]["id"], receipt["id"]);
        let list = call(&v, q(json!({"type":"actors","ting":T,"id":"member"}))).unwrap();
        assert_eq!(list[0]["items"][0]["id"], "iam-local");
        assert!(
            call(&v, json!({"kind":"profile","name":"member"}))
                .unwrap()
                .get("identity")
                .is_none()
        );
        assert_eq!(
            call(&v, json!({"kind":"profile","name":"absent"}))
                .unwrap_err()
                .0,
            404
        );
        let services = call(&v, json!({"kind":"services","list":{}})).unwrap();
        assert_eq!(services["items"].as_array().unwrap().len(), 1);
        for bad in [
            q(json!({"type":"feed","ting":T})),
            q(json!({"type":"tings"})),
            q(json!({"type":"resource","ting":"t-third","path":"/"})),
            json!({"kind":"actors","list":{"ting":"t-third"}}),
            json!({"kind":"answer","body":{}}),
            json!({"kind":"messages","actor":"iam-local","body":{},"key":"w"}),
        ] {
            assert!(call(&v, bad).is_err());
        }
        assert!(call(&v,json!({"kind":"files","key":"conf","body":{"changes":[{"op":"put","path":"/.config/models.toml","content":"no"}]}})).is_err());
        v.grant.users = policy::Selector::Ids(Default::default());
        assert!(call(&v, send).is_err()); // a stronger receipt cannot be read under weaker rights
        assert!(call(&v, q(json!({"type":"actors","ting":T,"id":"member"}))).is_err());
        assert!(
            call(&v, json!({"kind":"services","list":{}})).unwrap()["items"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // A remote row is not permission to resolve arbitrary names at
        // this installation. In mixed pages, keep local enrichment intact.
        app.links.reserve("t-mount".into());
        let mut req = Call::test(&app);
        req.path = "feed".into();
        let mut copied =
            json!({"items":[{"ting":"t-mount","to":["iam-away1"]},{"ting":T,"to":["iam-local"]}]});
        messages::client_names(&app, &req, &mut copied).unwrap();
        assert!(copied["actor_names"].get("iam-away1").is_none());
        assert_eq!(copied["actor_names"]["iam-local"], "Origin member");
        assert!(!app.routers.exists(ME).unwrap());
        assert!(!app.workers.exists("t-third").unwrap());
    }
}
