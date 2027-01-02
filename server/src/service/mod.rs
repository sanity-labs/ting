//! The in-process contract between an IAM home and one ting origin. Neither
//! a bearer nor an HTTP route is accepted by an origin operation.
use super::*;
use api::{Call, Params};
use policy::{Policy, Selector, require};
use serde::{Deserialize, Serialize};
mod guest;
#[cfg(test)]
pub(crate) use guest::Projection;
pub(crate) use guest::{GuestProfile, Visitor, membership, project};

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Exec,
    Resources,
    Subscriptions,
    Messages,
    Files,
    Copy,
}
impl Kind {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "exec" => Self::Exec,
            "resources" => Self::Resources,
            "subscriptions" => Self::Subscriptions,
            "messages" => Self::Messages,
            "files" => Self::Files,
            "copy" => Self::Copy,
            _ => return Err(missing()),
        })
    }
}

/// Bound at the IAM home under one registry guard. No bearer, selector or
/// session is passed to the origin. An empty actor is for a local query only.
pub(crate) struct HomeCall<'a> {
    db: &'a Connection,
    req: &'a Call,
    parent: String,
    actor: String,
}
impl<'a> HomeCall<'a> {
    pub fn bind(db: &'a Connection, req: &'a Call, anonymous: bool) -> Result<Self> {
        let parent = auth::user(db, req)?;
        let actor = if anonymous && req.anonymous() {
            String::new()
        } else {
            sessions::resolve(db, req, false)?.0
        };
        Ok(Self {
            db,
            req,
            parent,
            actor,
        })
    }
    pub fn local(self, ting: &str) -> Result<TingCall> {
        TingCall::from_home(self.db, self.req, ting, &self.actor, self.parent)
    }
}

impl Kind {
    fn validate(self, p: &Policy, body: &Value, key: &str) -> Result<bool> {
        require(match self {
            Self::Messages => p.actions.allows("message.send"),
            Self::Files => p.actions.allows("resource.read") && p.actions.allows("resource.write"),
            _ => p.actions.allows("resource.read"),
        })?;
        let read_only = match body.get("read_only") {
            None => false,
            Some(Value::Bool(v)) => *v,
            _ => return Err(invalid("Expected read_only boolean")),
        };
        if self == Self::Messages || !key.is_empty() {
            check_text(key, 160, "Idempotency-Key")?;
        }
        Ok(read_only)
    }
}

/// Not deserializable. Created by local admission, or only after the peer
/// verifier has authenticated the exact operation, destination and deadline.
#[derive(Clone)]
pub(crate) struct TingCall {
    pub(crate) ting: String,
    pub(crate) actor: String,
    pub(crate) policy: Policy,
    pub(crate) authority: Authority,
}
#[derive(Clone)]
pub(crate) struct Authority(Proof);
#[derive(Clone)]
enum Proof {
    Local {
        parent: String,
        expires: Option<i64>,
    },
    Peer {
        home: String,
        link: String,
        keys: String,
        generation: i64,
        until: i64,
        receipt_scope: String,
    },
}
impl Authority {
    pub(crate) fn peer_deadline(&self) -> Option<i64> {
        match &self.0 {
            Proof::Peer { until, .. } => Some(*until),
            _ => None,
        }
    }
    pub fn visiting(&self) -> bool {
        matches!(self.0, Proof::Peer { .. })
    }
    pub fn check(&self, db: &Connection, ting: &str, actor: &str) -> Result<()> {
        match &self.0 {
            Proof::Local { parent, expires } => {
                // One registry statement for the live path, including dynamic
                // membership. Only failures need the detailed public errors.
                let state = "SELECT
                    EXISTS(SELECT 1 FROM tokens WHERE id=?1 AND revoked_ms IS NULL
                           AND generation=(SELECT generation FROM scope)),
                    EXISTS(SELECT 1 FROM tings WHERE id=?2 AND state='live'),
                    ?3='' OR EXISTS(SELECT 1 FROM joined_tings j JOIN agents a USING(agent_id)
                        WHERE j.ting_id=?2 AND j.agent_id=?3 AND a.closed_ms IS NULL)";
                let (token, live, joined): (bool, bool, bool) = db
                    .prepare_cached(state)?
                    .query_row(params![parent, ting, actor], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?;
                if !token || expires.is_some_and(|t| now() >= t) {
                    return Err(auth::denied());
                }
                if !live {
                    sessions::target(db, ting, true)?;
                }
                if !joined {
                    identity::live(db, actor)?;
                    return require(false);
                }
            }
            Proof::Peer {
                home,
                link,
                keys,
                generation,
                until,
                ..
            } => {
                let live = "SELECT 1 FROM peer_links l JOIN peer_members m ON m.link_id=l.id
                    JOIN agents a ON a.agent_id=m.agent_id JOIN joined_tings j ON j.agent_id=a.agent_id AND j.ting_id=l.ting_id
                    JOIN tings t ON t.id=l.ting_id WHERE l.id=? AND l.peer=? AND l.ting_id=? AND l.revoked_ms IS NULL AND t.state='live'
                    AND m.generation=? AND m.joined AND a.agent_id=? AND a.keys=? AND a.scope_id='peer:'||l.peer AND a.closed_ms IS NULL";
                require(
                    now() < *until
                        && db
                            .prepare_cached(live)?
                            .exists(params![link, home, ting, generation, actor, keys])?,
                )?;
            }
        }
        Ok(())
    }
}
impl TingCall {
    /// Called after transport admission resolved `actor` with sessions::resolve
    /// (or admitted an anonymous query). Keep the legacy join error wording.
    pub(crate) fn local(db: &Connection, req: &Call, ting: &str, actor: &str) -> Result<Self> {
        let parent = auth::user(db, req)?;
        // This adapter's actor may have been resolved under an earlier guard.
        if !actor.is_empty() {
            identity::live(db, actor)?;
        }
        Self::from_home(db, req, ting, actor, parent)
    }
    fn from_home(
        db: &Connection,
        req: &Call,
        ting: &str,
        actor: &str,
        parent: String,
    ) -> Result<Self> {
        let policy = if actor.is_empty() {
            require(req.anonymous())?;
            sessions::target(db, ting, true)?;
            req.auth.policy.clone()
        } else {
            // The actor binding was checked under this registry guard. Resolve
            // a subscribed selector for this operation, not for every ting the
            // actor has joined. Membership is checked again at publication.
            let mut p = req.auth.policy.clone();
            let status = "SELECT
                EXISTS(SELECT 1 FROM joined_tings WHERE ting_id=?1 AND agent_id=?2),
                EXISTS(SELECT 1 FROM tings WHERE id=?1 AND state='live')";
            let (joined, live): (bool, bool) = db
                .prepare_cached(status)?
                .query_row(params![ting, actor], |r| Ok((r.get(0)?, r.get(1)?)))?;
            if p.tings == Selector::Subscribed {
                require(joined)?;
                p.tings = Selector::Ids([ting.to_owned()].into());
            } else {
                p.ting(ting)?;
            }
            if !live || !valid(ting, "t-", 5) {
                sessions::target(db, ting, true)?;
            }
            if !joined && p.manage.subscriptions {
                return Err(Error(
                    403,
                    "forbidden",
                    format!("You have not joined {ting}. Run ting join {ting} first."),
                ));
            }
            require(joined)?;
            p
        };
        Ok(Self {
            ting: ting.into(),
            actor: actor.into(),
            policy,
            authority: Authority(Proof::Local {
                parent,
                expires: req.auth.expires,
            }),
        })
    }
    pub fn check(&self, db: &Connection) -> Result<()> {
        self.authority.check(db, &self.ting, &self.actor)
    }
    /// The public peer adapter gets a closed list of operations. There is no
    /// way to inject a path, an origin credential or an unchecked retry digest.
    pub fn execute(&self, app: &App, kind: Kind, body: &Value, key: &str) -> Result {
        self.check(&*app.db()?)?;
        let Proof::Peer { receipt_scope, .. } = &self.authority.0 else {
            return Err(unavailable());
        };
        let digest =
            (!key.is_empty()).then(|| hex(&hash(&json!([receipt_scope, kind, body]).to_string())));
        let read_only = kind.validate(&self.policy, body, key)?;
        let result = tree::execute(
            app,
            self,
            kind,
            read_only,
            Work {
                body,
                key,
                digest,
                transfer_commit: false,
                wait: None,
            },
        );
        self.check(&*app.db()?)?;
        result
    }
    pub fn views(&self, app: &App, reads: &[query::Read<'_>]) -> Result<Vec<Result<query::Page>>> {
        self.check(&*app.db()?)?;
        tree::views::batch(app, self, reads)
    }
    pub fn event(&self, app: &App, mid: &str) -> Result {
        self.check(&*app.db()?)?;
        let value = app.workers.run(&self.ting, |db| {
            messages::source_event(
                db,
                app,
                &self.ting,
                &self.actor,
                mid,
                &self.policy,
                self.policy.actions.allows("resource.read"),
            )
        })?;
        self.check(&*app.db()?)?;
        Ok(value)
    }
    pub fn subscriptions(&self, app: &App, matching: Option<&str>) -> Result<Vec<Value>> {
        self.check(&*app.db()?)?;
        tree::source_subscriptions(app, self, matching)
    }
    /// Match for the admitted member only. A request cannot substitute either
    /// a different recipient or a different source. Recheck before exporting
    /// a materialized copy (including attribution and private reasons).
    pub fn scan(
        &self,
        app: &App,
        req: &router::source::Request,
    ) -> Result<router::source::DeliveryPage> {
        self.check(&*app.db()?)?;
        require(
            req.ting == self.ting
                && (req.window.mode == router::source::Mode::Dm
                    || self.policy.actions.allows("resource.read")),
        )?;
        let result = router::source::origin_scan(app, &self.actor, req, &self.policy.users);
        self.check(&*app.db()?)?;
        result
    }
    pub fn actors(&self, app: &App, params: &Params<'_>) -> Result {
        let reg = app.db()?;
        self.check(&reg)?;
        sessions::actor_page(
            &reg,
            params,
            Some(&self.ting),
            Some(&self.actor),
            &self.policy,
        )
    }
}

/// Non-authorizing operation metadata. The digest for old local receipts is
/// preserved exactly; the token that contributed to it stays at home.
pub(crate) struct Work<'a> {
    pub body: &'a Value,
    pub key: &'a str,
    pub digest: Option<String>,
    pub transfer_commit: bool,
    pub wait: Option<(tokio::time::Instant, tokio::sync::watch::Receiver<()>)>,
}
impl<'a> Work<'a> {
    pub fn local(req: &'a Call) -> Self {
        let digest = (!req.key.is_empty()).then(|| {
            req.digest.clone().unwrap_or_else(|| {
                let fingerprint = hex(&hash(&req.token));
                let value = if req.method == "POST"
                    && matches!(
                        req.path.split('/').collect::<Vec<_>>().as_slice(),
                        ["tings", _, "files"]
                    ) {
                    json!(["files", req.method, req.path, req.body, fingerprint])
                } else {
                    json!([req.path, req.body, fingerprint])
                };
                hex(&hash(&value.to_string()))
            })
        });
        let transfer_commit = req.method == "POST"
            && req.path.ends_with("/commit")
            && matches!(
                req.path.split('/').collect::<Vec<_>>().as_slice(),
                ["tings", _, "transfers", _, "commit"]
            );
        Self {
            body: &req.body,
            key: &req.key,
            digest,
            transfer_commit,
            wait: req.exec_wait.clone(),
        }
    }
}

pub(crate) fn local_execute(app: &App, req: &Call, ting: &str, kind: Kind) -> Result {
    let (caller, read_only) = {
        let reg = app.db()?;
        let home = HomeCall::bind(&reg, req, false)?;
        if kind == Kind::Files && (req.if_match.is_some() || req.if_none_match.is_some()) {
            return Err(invalid("Use per-change if_match in batch requests"));
        }
        // Preserve the local API's validation order before consulting membership.
        let read_only = kind.validate(&req.auth.policy, &req.body, &req.key)?;
        (home.local(ting)?, read_only)
    };
    tree::execute(app, &caller, kind, read_only, Work::local(req))
}

#[cfg(test)]
pub(crate) mod in_process;
