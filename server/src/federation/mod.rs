//! Installation-local link directory. No network or signing on a local call.
use super::*;
mod delivery;
mod links;
mod membership;
mod mount;
pub(crate) mod operations;
pub(crate) mod profiles;
pub(crate) mod wire;
pub(crate) use membership::{
    Change, Target, finishes_leave, membership_closed, roundtrip, target, unfinished,
};
use std::{
    collections::HashSet,
    sync::{OnceLock, RwLock},
};

/// Canonical IDs are never repurposed. This monotonic index is only a routing
/// hint: authorizing any operation still requires a live row in the registry.
/// Local-only installations need neither a lock nor a table lookup per call.
#[derive(Clone, Default)]
pub(crate) struct Links {
    ids: Arc<OnceLock<RwLock<HashSet<String>>>>,
    pub(crate) wire: wire::State,
}

impl Links {
    pub(crate) fn load(db: &Connection, wire: wire::State) -> rusqlite::Result<Self> {
        let links = Self {
            ids: Default::default(),
            wire,
        };
        let mut q = db.prepare("SELECT ting_id FROM linked_tings")?;
        for row in q.query_map([], |r| r.get::<_, String>(0))? {
            links.reserve(row?);
        }
        Ok(links)
    }

    pub(crate) fn reserve(&self, ting: String) {
        self.ids
            .get_or_init(Default::default)
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ting);
    }

    pub(crate) fn any(&self) -> bool {
        self.ids.get().is_some()
    }

    pub(crate) fn is_linked(&self, ting: &str) -> bool {
        self.ids
            .get()
            .is_some_and(|ids| ids.read().unwrap_or_else(|e| e.into_inner()).contains(ting))
    }
}

use api::Call;
use links::Revoker;
use membership::Closure;
use service::{GuestProfile, Visitor};

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Redeem {
        invite: String,
    },
    Revoke {
        link: String,
    },
    Membership {
        visitor: Visitor,
        profile: GuestProfile,
        joined: bool,
    },
    Profile {
        sync: profiles::Update,
    },
    Close {
        closure: Closure,
    },
    Operation {
        visitor: Visitor,
        op: Value,
    },
}

fn send(app: &App, dest: &Target, request: Request) -> Result {
    let body = serde_json::to_value(request).map_err(|_| unavailable())?;
    let (_, reply) = wire::rpc(app, &dest.url, Some(&dest.origin), body)?;
    Ok(reply)
}

/// Single entry for outgoing operations. Capture and recheck under separate
/// registry guards. In particular, an actor may leave and rejoin during I/O.
pub(crate) fn call(app: &App, req: &Call, ting: &str, op: Value) -> Result {
    roundtrip(app, req, ting, |dest, visitor| {
        send(
            app,
            dest,
            Request::Operation {
                visitor: visitor.clone(),
                op,
            },
        )
    })
}

/// Only called after the wire adapter has checked its proof. A caller can
/// neither name its own peer key nor choose a later deadline in this payload.
fn receive(app: &App, peer: &str, until: i64, request: Value) -> Result {
    let request: Request =
        serde_json::from_value(request).map_err(|_| invalid("Invalid peer request"))?;
    policy::require(now() < until)?;
    match request {
        Request::Redeem { invite } => links::redeem(app, peer, &invite, until),
        Request::Revoke { link } => links::revoke(app, Revoker::Home(peer), &link),
        Request::Membership {
            visitor,
            profile,
            joined,
        } => {
            service::membership(app, peer, &visitor, &profile, joined, until)?;
            Ok(json!({}))
        }
        Request::Profile { sync } => profiles::receive(app, peer, &sync, until),
        Request::Close { closure } => closure.release(app, peer, until),
        Request::Operation { visitor, op } => {
            let call = service::TingCall::attested(&*app.db()?, peer, &visitor, until)?;
            let result = match op["kind"].as_str() {
                Some("scan" | "brief") => delivery::receive(app, &call, op),
                _ => operations::receive(app, &call, op),
            }?;
            call.check(&*app.db()?)?;
            Ok(result)
        }
    }
}

fn install(app: &App, req: &Call) -> Result {
    mount::manage(&*app.db()?, req)?;
    catalog::slug(req)?;
    let url = wire::url(
        req.body["url"]
            .as_str()
            .ok_or_else(|| invalid("Expected origin URL"))?,
    )?;
    let invite = req.body["invite"]
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("Invalid invitation"))?;
    let request = serde_json::to_value(Request::Redeem {
        invite: invite.to_owned(),
    })
    .map_err(|_| unavailable())?;
    let (origin, result) = wire::rpc(app, &url, None, request)?;
    let offer =
        serde_json::from_value(result).map_err(|_| invalid("Invalid invitation response"))?;
    mount::install(app, req, &url, &origin, offer)
}

pub(crate) fn management(app: &App, req: &Call, path: &[&str]) -> Option<Result> {
    Some(match (req.method.as_str(), path) {
        ("POST", ["tings", ting, "invitations"]) => {
            app.db().and_then(|reg| links::issue(&reg, req, ting))
        }
        ("POST", ["links"]) => install(app, req),
        ("GET", ["tings", ting, "links"]) => app.db().and_then(|reg| links::list(&reg, req, ting)),
        ("DELETE", ["links", link]) => links::revoke(app, Revoker::Operator(req), link),
        ("DELETE", ["tings", ting, "link"]) => mount::unlink(app, req, ting),
        _ => return None,
    })
}

impl Change {
    pub(crate) fn apply(self, app: &App, req: &Call) -> Result<()> {
        self.recheck(&*app.db()?, req)?;
        let request = Request::Membership {
            visitor: self.visitor.clone(),
            profile: self.profile.clone(),
            joined: self.joined,
        };
        send(app, &self.dest, request)?;
        self.confirm(app, req)
    }
}

/// Local unlink is final even if the origin is unreachable. Never aim a
/// delayed revocation at a replacement: capture the old grant in the same
/// transaction that disables it, then send a best-effort revocation.
fn withdraw(app: &App, dest: Target) {
    let _ = send(
        app,
        &dest,
        Request::Revoke {
            link: dest.link.clone(),
        },
    );
}

/// Closure is a terminal notification, not an operation on the current
/// mount. Use only the peer and grant saved when this IAM staged its join;
/// a later unlink, alias change or replacement cannot redirect a release.
pub(crate) fn close(app: &App, actor: &str, ting: &str) -> Result<()> {
    let (grants, keys, reason) = {
        let db = app.db()?;
        let (keys, reason): (String, Option<String>) = db.query_row(
            "SELECT keys,reason FROM agents WHERE agent_id=? AND scope_id='default' AND closed_ms IS NOT NULL",
            [actor], |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        let grants = db
            .prepare_cached(
                "SELECT link_id,origin,url FROM link_releases WHERE agent_id=? AND ting_id=?",
            )?
            .query_map(params![actor, ting], |r| {
                Ok(Target {
                    link: r.get(0)?,
                    origin: r.get(1)?,
                    url: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        (grants, keys, reason)
    };
    let mut pending = false;
    for dest in grants {
        if app.shutdown.requested() {
            return Err(unavailable());
        }
        let closure = Closure {
            keys: keys.clone(),
            reason: reason.clone(),
            link: dest.link.clone(),
            actor: actor.into(),
            ting: ting.into(),
        };
        if !matches!(send(app, &dest, Request::Close { closure }), Ok(ref receipt) if receipt["actor_id"] == actor)
        {
            pending = true;
            continue;
        }
        app.db()?.execute(
            "DELETE FROM link_releases WHERE agent_id=? AND ting_id=? AND link_id=?",
            params![actor, ting, dest.link],
        )?;
    }
    if pending {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
