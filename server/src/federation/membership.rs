//! Home half of a membership change. Persist intent before contacting the
//! origin. Never hold the home transaction over a call to another installation.
use super::*;
use crate::{
    api::Call,
    service::{self, GuestProfile, Visitor},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) link: String,
    pub(crate) origin: String,
    pub(crate) url: String,
}

impl Target {
    pub(crate) fn live(db: &Connection, ting: &str) -> Result<Self> {
        db.prepare_cached(
            "SELECT link_id, origin, url FROM linked_tings l JOIN tings t ON t.id=l.ting_id
            WHERE l.ting_id=? AND l.disabled_ms IS NULL AND t.state='live'",
        )?
        .query_row([ting], |r| {
            Ok(Self {
                link: r.get(0)?,
                origin: r.get(1)?,
                url: r.get(2)?,
            })
        })
        .map_err(Into::into)
    }
}

/// Regular ting operations require a confirmed join at home as well as the
/// live membership checked at the origin. A stale response grants nothing.
pub(crate) fn target(db: &Connection, req: &Call, ting: &str) -> Result<(Target, Visitor)> {
    auth::user(db, req)?;
    let (actor, _) = sessions::resolve(db, req, false)?;
    let dest = Target::live(db, ting)?;
    let generation = db
        .prepare_cached(
            "SELECT generation FROM link_members JOIN joined_tings USING(ting_id,agent_id)
        WHERE agent_id=? AND ting_id=? AND desired AND confirmed",
        )?
        .query_row(params![actor, ting], |r| r.get(0))
        .optional()?
        .ok_or_else(|| Error(403, "forbidden", "Join this ting first".into()))?;
    let (visitor, _) = service::project(db, req, ting, generation, &dest.link, false)?;
    Ok((dest, visitor))
}

/// A single remote operation, whether the adapter is in-process or HTTP. No
/// home lock survives the call. Even a valid origin response does not grant
/// continuing access after the home token, binding or join has changed.
/// An error after dispatch is not evidence that an origin write rolled back.
pub(crate) fn roundtrip<T>(
    app: &App,
    req: &Call,
    ting: &str,
    send: impl FnOnce(&Target, &Visitor) -> Result<T>,
) -> Result<T> {
    let (destination, caller) = target(&*app.db()?, req, ting)?;
    let result = send(&destination, &caller);
    let (current, live) = target(&*app.db()?, req, ting)?;
    if current != destination
        || live.actor != caller.actor
        || live.keys != caller.keys
        || live.generation != caller.generation
    {
        return Err(conflict("Link or membership changed during request"));
    }
    result
}

/// Ordinary rights decide a membership change. The one exception lets a
/// `tings: subscribed` token finish a leave already staged for this IAM: its
/// saved join, and therefore its selector match, went away with the first
/// attempt. Only that unconfirmed leave qualifies; it never adds or joins.
pub(crate) fn finishes_leave(db: &Connection, req: &Call, actor: &str, ting: &str) -> Result<bool> {
    Ok(req.auth.policy.tings == crate::policy::Selector::Subscribed
        && db
            .prepare_cached(
                "SELECT 1 FROM link_members WHERE ting_id=? AND agent_id=? AND NOT desired AND NOT confirmed",
            )?
            .exists(params![ting, actor])?)
}

/// Returns whether only the unconfirmed-leave exception admits this change.
fn authorize(db: &Connection, req: &Call, actor: &str, ting: &str, joined: bool) -> Result<bool> {
    let policy = req.access(db, Some(actor))?;
    if policy.ting(ting).is_ok() {
        return Ok(false);
    }
    if !joined && finishes_leave(db, req, actor, ting)? {
        return Ok(true);
    }
    policy.ting(ting)?;
    Ok(false)
}

/// Linked tings where this IAM has an unfinished membership intent: a join not
/// yet acknowledged or a leave not yet acknowledged. These have no saved
/// join to enumerate, so a replacement must look at the intents themselves.
/// Unlinked or archived routes are excluded; nothing can be sent to them.
pub(crate) fn unfinished(db: &Connection, actor: &str) -> Result<Vec<String>> {
    let mut q = db.prepare_cached(
        "SELECT m.ting_id FROM link_members m
        JOIN linked_tings l ON l.ting_id=m.ting_id JOIN tings t ON t.id=m.ting_id
        WHERE m.agent_id=? AND (m.desired OR NOT m.confirmed)
        AND l.disabled_ms IS NULL AND t.state='live' ORDER BY m.ting_id",
    )?;
    Ok(q.query_map([actor], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub(crate) struct Change {
    pub(crate) dest: Target,
    pub(crate) visitor: Visitor,
    pub(crate) profile: GuestProfile,
    pub(crate) joined: bool,
}

impl Change {
    /// Call inside the transaction that resolved/enrolled the actor. Repeating
    /// a request reuses its generation. A reversal fences every earlier reply.
    pub(crate) fn stage(db: &Connection, req: &Call, ting: &str, joined: bool) -> Result<Self> {
        auth::user(db, req)?;
        policy::require(req.auth.policy.manage.subscriptions)?;
        let (a, _) = sessions::resolve(db, req, false)?;
        let finish = authorize(db, req, &a, ting, joined)?;
        let dest = Target::live(db, ting)?;
        let generation = db.prepare_cached("INSERT INTO link_members(ting_id,agent_id,generation,desired,confirmed) VALUES(?1,?2,1,?3,0)
            ON CONFLICT(ting_id,agent_id) DO UPDATE SET generation=generation+(desired!=excluded.desired),
            confirmed=confirmed AND desired=excluded.desired, desired=excluded.desired RETURNING generation")?
            .query_row(params![ting, a, joined], |r| r.get(0))?;
        let (visitor, profile) = service::project(db, req, ting, generation, &dest.link, finish)?;
        if joined {
            // An origin may accept a join even when its reply never reaches
            // this home. Include it in cleanup before making the RPC.
            db.execute(
                "INSERT OR IGNORE INTO identity_tings VALUES(?,?)",
                params![a, ting],
            )?;
            db.execute(
                "INSERT OR IGNORE INTO link_releases(agent_id,ting_id,link_id,origin,url) VALUES(?,?,?,?,?)",
                params![a, ting, dest.link, dest.origin, dest.url],
            )?;
        } else {
            db.execute(
                "DELETE FROM joined_tings WHERE agent_id=? AND ting_id=?",
                params![a, ting],
            )?;
        }
        Ok(Self {
            dest,
            visitor,
            profile,
            joined,
        })
    }

    /// A bulk request may spend time talking to other origins first. Do not
    /// vouch for a stale actor, credential or superseded intent at dispatch.
    pub(super) fn recheck(&self, db: &Connection, req: &Call) -> Result<()> {
        auth::user(db, req)?;
        let (actor, _) = sessions::resolve(db, req, false)?;
        let v = &self.visitor;
        policy::require(actor == v.actor && req.auth.policy.manage.subscriptions)?;
        // Leaving already removed the saved join and thus its `subscribed`
        // right. A leave can only finish that previously authorized intent.
        if self.joined {
            req.access(db, Some(&actor))?.ting(&v.ting)?;
        }
        let current = db.prepare_cached(
            "SELECT 1 FROM link_members WHERE ting_id=? AND agent_id=? AND generation=? AND desired=?",
        )?.exists(params![v.ting, actor, v.generation, self.joined])?;
        if !current || Target::live(db, &v.ting)? != self.dest {
            return Err(conflict("Link or membership changed during request"));
        }
        Ok(())
    }

    /// Execute only after the origin has acknowledged this exact change.
    pub(crate) fn confirm(&self, app: &App, req: &Call) -> Result<()> {
        let mut db = app.db()?;
        let tx = db.transaction()?;
        self.recheck(&tx, req)?;
        let v = &self.visitor;
        tx.execute(
            "UPDATE link_members SET confirmed=1 WHERE agent_id=? AND ting_id=?",
            params![v.actor, v.ting],
        )?;
        if self.joined {
            sessions::add(&tx, &v.actor, &v.ting)?;
        }
        tx.commit()?;
        drop(db);
        app.live.registry();
        app.waits.wake(&v.actor);
        Ok(())
    }
}

pub(crate) fn membership_closed(db: &Connection, peer: &str, v: &Visitor) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT 1 FROM peer_closures c JOIN peer_links l ON l.id=c.link_id
        WHERE c.link_id=? AND c.agent_id=? AND l.peer=?",
        )?
        .exists(params![v.link, v.actor, peer])?)
}

/// Closure is permanent for a home-owned IAM, including past memberships.
/// Bind it to a known peer and this ting first. Each release touches just the
/// named origin ledger, never a selector or a guest's non-existent feed.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Closure {
    pub link: String,
    pub ting: String,
    pub actor: String,
    pub keys: String,
    pub reason: Option<String>,
}
impl Closure {
    pub(super) fn release(&self, app: &App, peer: &str, until: i64) -> Result {
        if let Some(reason) = &self.reason {
            check_text(reason, 1024, "reason")?;
            policy::require(!reason.chars().any(char::is_control))?;
        }
        {
            let mut reg = app.db()?;
            let tx = reg.transaction()?;
            // A revoked peer may still retire *its own* previously bound
            // IAM. This narrow notification never authorizes a read, a new
            // enrollment, or any other action against a revoked grant.
            let live = tx
                .prepare_cached(
                    "SELECT revoked_ms IS NULL FROM peer_links WHERE id=? AND ting_id=? AND peer=?",
                )?
                .query_row(params![self.link, self.ting, peer], |r| r.get::<_, bool>(0))
                .optional()?
                .ok_or_else(auth::denied)?;
            policy::require(valid(&self.actor, "iam-", 5) && now() < until)?;
            let bound = tx
                .prepare_cached(
                    "SELECT a.keys=? AND a.scope_id='peer:'||? FROM peer_members m
                 JOIN agents a ON a.agent_id=m.agent_id WHERE m.link_id=? AND m.agent_id=?",
                )?
                .query_row(params![self.keys, peer, self.link, self.actor], |r| {
                    r.get::<_, bool>(0)
                })
                .optional()?;
            // A missing binding is not permission to touch an existing IAM.
            // Just fence this peer's delayed join; it may arrive after close.
            if bound.is_none() {
                if live {
                    tx.execute(
                        "INSERT OR IGNORE INTO peer_closures VALUES(?,?)",
                        params![self.link, self.actor],
                    )?;
                }
                tx.commit()?;
                return Ok(json!({"actor_id":self.actor}));
            }
            policy::require(bound == Some(true))?;
            tx.execute(
                "UPDATE agents SET closed_ms=?, reason=? WHERE agent_id=? AND closed_ms IS NULL",
                params![now(), self.reason, self.actor],
            )?;
            super::profiles::closed(&tx, peer, &self.actor)?;
            tx.execute(
                "DELETE FROM joined_tings WHERE ting_id=? AND agent_id=?",
                params![self.ting, self.actor],
            )?;
            tx.execute(
                "UPDATE peer_members SET joined=0 WHERE link_id=? AND agent_id=?",
                params![self.link, self.actor],
            )?;
            tx.commit()?;
        }
        app.wake();
        tree::release_actor(app, &self.ting, &self.actor)?;
        app.db()?.execute(
            "DELETE FROM identity_tings WHERE agent_id=? AND ting_id=?",
            params![self.actor, self.ting],
        )?;
        Ok(json!({"actor_id":self.actor}))
    }
}
