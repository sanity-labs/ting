//! Home-owned projection state of an IAM: its profile and its dismissal.
//!
//! A home dismissal is an owner flag at each origin that holds the projected
//! IAM. It never replaces an origin operator's own dismissal: `dismissed_actors`
//! is the union of `local_dismissals` (origin operator) and a home flag held in
//! `peer_profiles`. Both sides are fenced by one home generation per IAM.
//! Home: the change, its generation and the pending routes commit in one
//! transaction; a route leaves `profile_pending` only after the origin
//! acknowledged a generation at least that new. Nothing here polls.
use super::*;
use crate::service::{GuestProfile, Visitor};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

/// Generation and dismissal of a home IAM. Carried by a join and by every
/// update. Generation 0 is the initial state and is never written to a peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct State {
    pub generation: i64,
    pub dismissed: bool,
}

/// Wire data for a generation-fenced refresh. Authority comes from the peer
/// key, the link and the IAM binding, never from this payload alone.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub link: String,
    pub ting: String,
    pub actor: String,
    pub keys: String,
    pub generation: i64,
    pub dismissed: bool,
    pub profile: Option<GuestProfile>,
}

// ---- Home ----

/// Current state of a home IAM. A dismissal from before this table counts as
/// generation 1, so an older peer state can always be ordered against it.
pub(crate) fn state(db: &Connection, actor: &str) -> Result<State> {
    Ok(db
        .prepare_cached(
            "SELECT COALESCE((SELECT generation FROM profile_state WHERE agent_id=?1),
             EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?1)),
             EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?1)",
        )?
        .query_row([actor], |r| {
            Ok(State {
                generation: r.get(0)?,
                dismissed: r.get(1)?,
            })
        })?)
}

/// Home change to the projected profile (name, description, kind, commands).
/// Call in the same transaction as the edit. Only routes where this IAM is
/// currently desired-joined on an enabled link are refreshed; a left or
/// replaced grant sees the snapshot again on its next join. Returns whether
/// any refresh is now pending; the caller then runs `flush` unlocked.
pub(crate) fn touch(db: &Connection, actor: &str) -> Result<bool> {
    enqueue(db, actor, false)
}

/// Home dismissal or recall. Always advances the generation, since a later
/// join must be ordered against it even with no route to notify now.
pub(crate) fn dismissal_changed(db: &Connection, actor: &str) -> Result<bool> {
    enqueue(db, actor, true)
}

fn enqueue(db: &Connection, actor: &str, force: bool) -> Result<bool> {
    let routes = db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM link_members m JOIN linked_tings l
             ON l.ting_id=m.ting_id AND l.disabled_ms IS NULL WHERE m.agent_id=? AND m.desired)",
        )?
        .query_row([actor], |r| r.get::<_, bool>(0))?;
    if routes || force {
        let next = state(db, actor)?.generation + 1;
        db.prepare_cached(
            "INSERT INTO profile_state VALUES(?1,?2) ON CONFLICT(agent_id) DO UPDATE SET generation=excluded.generation",
        )?
        .execute(params![actor, next])?;
        db.prepare_cached(
            "INSERT INTO profile_pending SELECT m.agent_id,m.ting_id,l.link_id,?2
             FROM link_members m JOIN linked_tings l ON l.ting_id=m.ting_id AND l.disabled_ms IS NULL
             WHERE m.agent_id=?1 AND m.desired
             ON CONFLICT(agent_id,ting_id,link_id) DO UPDATE SET generation=excluded.generation",
        )?
        .execute(params![actor, next])?;
    }
    pending(db, actor)
}

/// Does any refresh for this IAM still await an acknowledgement?
pub(crate) fn pending(db: &Connection, actor: &str) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM profile_pending WHERE agent_id=?)")?
        .query_row([actor], |r| r.get(0))?)
}

pub(crate) fn guest_profile(db: &Connection, actor: &str) -> Result<GuestProfile> {
    Ok(db
        .prepare_cached(
            "SELECT a.display_name,a.description,a.kind,c.commands FROM agents a
             LEFT JOIN actor_commands c USING(agent_id) WHERE a.agent_id=?",
        )?
        .query_row([actor], |r| {
            Ok(GuestProfile {
                name: r.get(0)?,
                description: r.get(1)?,
                kind: r.get(2)?,
                commands: r.get(3)?,
                state: None,
            })
        })?)
}

/// Build the current snapshot for a route, only if that route is still the
/// IAM's desired membership on this enabled grant: an edit made after a leave
/// or relink is never sent to an origin that was already left. None: the IAM
/// is closed or the route is no longer current.
fn snapshot(db: &Connection, actor: &str, ting: &str, link: &str) -> Result<Option<Update>> {
    if !db
        .prepare_cached(
            "SELECT 1 FROM link_members m JOIN linked_tings l ON l.ting_id=m.ting_id
             WHERE m.agent_id=? AND m.ting_id=? AND m.desired AND l.link_id=? AND l.disabled_ms IS NULL",
        )?
        .exists(params![actor, ting, link])?
    {
        return Ok(None);
    }
    let keys: Option<Option<String>> = db
        .prepare_cached(
            "SELECT keys FROM agents WHERE agent_id=? AND scope_id='default' AND closed_ms IS NULL",
        )?
        .query_row([actor], |r| r.get(0))
        .optional()?;
    let Some(Some(keys)) = keys else {
        return Ok(None);
    };
    let st = state(db, actor)?;
    Ok(Some(Update {
        link: link.into(),
        ting: ting.into(),
        actor: actor.into(),
        keys,
        generation: st.generation,
        dismissed: st.dismissed,
        profile: Some(guest_profile(db, actor)?),
    }))
}

/// Deliver every pending refresh for one IAM. Returns whether any remains.
/// No registry guard is held across an origin call. A route that was unlinked,
/// replaced or belongs to a closed IAM is dropped, since no grant remains that
/// could address it, as is one that was left. A failure of any kind, including
/// an older peer rejecting the request, stays pending.
pub(crate) fn flush(app: &App, actor: &str) -> Result<bool> {
    if !app.links.any() {
        return Ok(false);
    }
    let routes = {
        let db = app.db()?;
        db.execute(
            "DELETE FROM profile_pending WHERE agent_id=?1 AND (
             NOT EXISTS(SELECT 1 FROM linked_tings l WHERE l.ting_id=profile_pending.ting_id
             AND l.link_id=profile_pending.link_id AND l.disabled_ms IS NULL)
             OR NOT EXISTS(SELECT 1 FROM link_members m WHERE m.agent_id=profile_pending.agent_id
             AND m.ting_id=profile_pending.ting_id AND m.desired)
             OR EXISTS(SELECT 1 FROM agents WHERE agent_id=?1 AND closed_ms IS NOT NULL))",
            [actor],
        )?;
        db.prepare_cached(
            "SELECT p.ting_id,l.link_id,l.origin,l.url FROM profile_pending p JOIN linked_tings l
             ON l.ting_id=p.ting_id AND l.link_id=p.link_id AND l.disabled_ms IS NULL
             WHERE p.agent_id=? ORDER BY p.ting_id",
        )?
        .query_map([actor], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Target {
                    link: r.get(1)?,
                    origin: r.get(2)?,
                    url: r.get(3)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut pending = false;
    for (ting, dest) in routes {
        if app.shutdown.requested() {
            return Err(unavailable());
        }
        // Check and drop under one guard: a route that is stale now cannot
        // take a newer generation enqueued by a rejoin with it.
        let update = {
            let db = app.db()?;
            let update = snapshot(&db, actor, &ting, &dest.link)?;
            if update.is_none() {
                db.execute(
                    "DELETE FROM profile_pending WHERE agent_id=? AND ting_id=? AND link_id=?",
                    params![actor, ting, dest.link],
                )?;
            }
            update
        };
        let Some(update) = update else {
            continue;
        };
        let sent = update.generation;
        // Only an acknowledgement of this IAM at this generation or newer counts.
        let done = matches!(send(app, &dest, Request::Profile { sync: update }),
            Ok(ref r) if r["actor_id"] == actor && r["generation"].as_i64().is_some_and(|g| g >= sent));
        if !done {
            pending = true;
            continue;
        }
        // A newer change to this route kept a higher pending generation.
        let left = app.db()?.execute(
            "DELETE FROM profile_pending WHERE agent_id=? AND ting_id=? AND link_id=? AND generation<=?",
            params![actor, ting, dest.link, sent],
        )?;
        pending |= left == 0
            && app
                .db()?
                .prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM profile_pending WHERE agent_id=? AND ting_id=? AND link_id=?)",
                )?
                .query_row(params![actor, ting, dest.link], |r| r.get::<_, bool>(0))?;
    }
    Ok(pending)
}

/// Startup or explicit retry of every unfinished refresh. Best effort.
pub(crate) fn flush_all(app: &App) -> Result<()> {
    if !app.links.any() {
        return Ok(());
    }
    let actors = strings(
        &*app.db()?,
        "SELECT DISTINCT agent_id FROM profile_pending",
        [],
    )?;
    for actor in actors {
        if app.shutdown.requested() {
            break;
        }
        let _ = flush(app, &actor);
    }
    Ok(())
}

// ---- Origin ----

/// Is this IAM dismissed by its home? Only a row of the peer that owns the
/// IAM's binding counts; another installation's row for the same ID does not.
pub(crate) fn home_dismissed(db: &Connection, actor: &str) -> Result<bool> {
    Ok(db
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM peer_profiles p JOIN agents a ON a.agent_id=p.agent_id
             AND a.scope_id='peer:'||p.peer WHERE p.agent_id=? AND p.dismissed)",
        )?
        .query_row([actor], |r| r.get(0))?)
}

/// Set or clear the home owner's share of `dismissed_actors`. An existing
/// row with no owner is the origin operator's; keep it through a recall.
fn set_flag(db: &Connection, actor: &str, on: bool) -> Result<()> {
    if on {
        db.execute(
            "INSERT OR IGNORE INTO local_dismissals SELECT agent_id FROM dismissed_actors WHERE agent_id=?",
            [actor],
        )?;
        db.execute("INSERT OR IGNORE INTO dismissed_actors VALUES(?)", [actor])?;
    } else {
        db.execute(
            "DELETE FROM dismissed_actors WHERE agent_id=?1
             AND NOT EXISTS(SELECT 1 FROM local_dismissals WHERE agent_id=?1)",
            [actor],
        )?;
    }
    Ok(())
}

fn write_profile(db: &Connection, actor: &str, p: &GuestProfile) -> Result<()> {
    db.execute(
        "UPDATE agents SET display_name=?,description=?,kind=? WHERE agent_id=?",
        params![p.name, p.description, p.kind, actor],
    )?;
    db.execute("DELETE FROM actor_commands WHERE agent_id=?", [actor])?;
    if let Some(data) = &p.commands {
        db.execute(
            "INSERT INTO actor_commands VALUES(?,?)",
            params![actor, data],
        )?;
    }
    Ok(())
}

pub(crate) fn check_profile(p: &GuestProfile) -> Result<()> {
    check_text(&p.name, 128, "name")?;
    policy::require(
        p.description.len() <= 4096 && matches!(p.kind.as_str(), "human" | "agent" | "system"),
    )?;
    if let Some(data) = &p.commands {
        policy::require(data.len() <= 65536)?;
        actors::decode(Some(data.clone()))?
            .validate()
            .map_err(invalid)?;
    }
    Ok(())
}

struct Held {
    keys: String,
    generation: i64,
    dismissed: bool,
    profile: Option<String>,
}

fn held(db: &Connection, peer: &str, actor: &str) -> Result<Option<Held>> {
    Ok(db
        .prepare_cached(
            "SELECT keys,generation,dismissed,profile FROM peer_profiles WHERE peer=? AND agent_id=?",
        )?
        .query_row(params![peer, actor], |r| {
            Ok(Held {
                keys: r.get(0)?,
                generation: r.get(1)?,
                dismissed: r.get(2)?,
                profile: r.get(3)?,
            })
        })
        .optional()?)
}

fn store(
    db: &Connection,
    peer: &str,
    actor: &str,
    keys: &str,
    st: State,
    profile: Option<&str>,
) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO peer_profiles VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(peer,agent_id) DO UPDATE SET
         generation=excluded.generation,dismissed=excluded.dismissed,profile=excluded.profile",
    )?
    .execute(params![peer, actor, keys, st.generation, st.dismissed, profile])?;
    Ok(())
}

/// Apply a join's profile and snapshot in the joining transaction. `created`:
/// this join just enrolled the IAM, so an earlier update could only be held.
/// The newest generation decides the profile and the flag; a join prepared
/// before a newer update is never allowed to undo it.
pub(crate) fn join(
    db: &Connection,
    peer: &str,
    v: &Visitor,
    profile: &GuestProfile,
    created: bool,
) -> Result<()> {
    let old = held(db, peer, &v.actor)?;
    if old.as_ref().is_some_and(|h| h.keys != v.keys) {
        return Err(conflict("IAM belongs to another binding"));
    }
    let (have, dismissed) = old
        .as_ref()
        .map_or((0, false), |h| (h.generation, h.dismissed));
    let applied = dismissed && !created;
    // An older home sends no state: generation 0, never dismissed.
    let m = profile.state.unwrap_or_default();
    let (want, refresh) = if m.generation > have {
        store(db, peer, &v.actor, &v.keys, m, None)?;
        (m.dismissed, Some(profile.clone()))
    } else if m.generation < have {
        // A join prepared before a newer update never undoes it. Use the
        // profile held for an IAM that had not yet joined, if any.
        let kept = old
            .and_then(|h| h.profile)
            .and_then(|data| serde_json::from_str::<GuestProfile>(&data).ok());
        if kept.is_some() {
            let st = State {
                generation: have,
                dismissed,
            };
            store(db, peer, &v.actor, &v.keys, st, None)?;
        }
        (dismissed, kept)
    } else {
        if old.is_some_and(|h| h.profile.is_some()) {
            db.execute(
                "UPDATE peer_profiles SET profile=NULL WHERE peer=? AND agent_id=?",
                params![peer, v.actor],
            )?;
        }
        (dismissed, Some(profile.clone()))
    };
    if want != applied {
        set_flag(db, &v.actor, want)?;
    }
    if let Some(p) = refresh {
        write_profile(db, &v.actor, &p)?;
    }
    Ok(())
}

/// A permanently closed IAM keeps no dismissal state at this origin.
pub(crate) fn closed(db: &Connection, peer: &str, actor: &str) -> Result<()> {
    db.execute(
        "DELETE FROM peer_profiles WHERE peer=? AND agent_id=?",
        params![peer, actor],
    )?;
    db.execute("DELETE FROM local_dismissals WHERE agent_id=?", [actor])?;
    db.execute("DELETE FROM dismissed_actors WHERE agent_id=?", [actor])?;
    Ok(())
}

fn key(s: &str) -> bool {
    s.len() == 44 && STANDARD.decode(s).is_ok_and(|b| b.len() == 32)
}

/// Receive a home refresh. Generations are ordered per (peer, IAM). A revoked
/// grant denies ordinary access, so it is acknowledged without any change. A
/// bound IAM is updated in place; one that has not joined yet is held.
pub(super) fn receive(app: &App, peer: &str, u: &Update, until: i64) -> Result {
    policy::require(
        valid(&u.actor, "iam-", 5)
            && valid(&u.ting, "t-", 5)
            && u.generation > 0
            && u.keys
                .split_once(' ')
                .is_some_and(|(a, b)| key(a) && key(b)),
    )?;
    check_text(&u.link, 160, "link ID")?;
    if let Some(p) = &u.profile {
        check_profile(p)?;
    }
    let ack = json!({"actor_id":u.actor,"generation":u.generation});
    {
        let mut reg = app.db()?;
        let tx = reg.transaction()?;
        let live = tx
            .prepare_cached(
                "SELECT revoked_ms IS NULL FROM peer_links WHERE id=? AND ting_id=? AND peer=?",
            )?
            .query_row(params![u.link, u.ting, peer], |r| r.get::<_, bool>(0))
            .optional()?
            .ok_or_else(auth::denied)?;
        let fenced = tx
            .prepare_cached("SELECT 1 FROM peer_closures WHERE link_id=? AND agent_id=?")?
            .exists(params![u.link, u.actor])?;
        let agent: Option<(String, Option<String>, Option<i64>)> = tx
            .prepare_cached("SELECT scope_id,keys,closed_ms FROM agents WHERE agent_id=?")?
            .query_row([&u.actor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let present = match &agent {
            Some((scope, keys, closed)) => {
                policy::require(
                    *scope == format!("peer:{peer}") && keys.as_deref() == Some(&u.keys),
                )?;
                if closed.is_some() {
                    return Ok(ack);
                }
                true
            }
            None => false,
        };
        if fenced || !live {
            return Ok(ack);
        }
        let old = held(&tx, peer, &u.actor)?;
        if old.as_ref().is_some_and(|h| h.keys != u.keys) {
            return Err(conflict("IAM belongs to another binding"));
        }
        if let Some(h) = &old {
            if h.generation > u.generation {
                return Ok(json!({"actor_id":u.actor,"generation":h.generation}));
            }
            if h.generation == u.generation {
                policy::require(h.dismissed == u.dismissed)?;
                return Ok(ack);
            }
        }
        let held_profile = match (&u.profile, present) {
            (Some(p), false) => Some(json!(p).to_string()),
            _ => None,
        };
        let st = State {
            generation: u.generation,
            dismissed: u.dismissed,
        };
        store(&tx, peer, &u.actor, &u.keys, st, held_profile.as_deref())?;
        if present {
            if old.as_ref().is_some_and(|h| h.dismissed) != u.dismissed {
                set_flag(&tx, &u.actor, u.dismissed)?;
            }
            if let Some(p) = &u.profile {
                write_profile(&tx, &u.actor, p)?;
            }
        }
        policy::require(now() < until)?;
        tx.commit()?;
    }
    app.live.registry();
    app.live.ting(&u.ting);
    app.waits.wake(&u.actor);
    Ok(ack)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{self, Projection, in_process};

    const TING: &str = "t-other";
    const TOKEN: &str = "tok-aaaaaaaaaaaaaaaa.test-user";
    const ACTOR: &str = "iam-guest";

    fn peer() -> String {
        STANDARD.encode([1u8; 32])
    }
    fn keys() -> String {
        format!(
            "{} {}",
            STANDARD.encode([2u8; 32]),
            STANDARD.encode([3u8; 32])
        )
    }
    fn origin() -> (tempfile::TempDir, App, Call, Visitor) {
        let dir = tempfile::tempdir().unwrap();
        let app = in_process::node(dir.path(), TOKEN);
        in_process::catalog(&app, TING);
        app.workers.initialize(TING, None).unwrap();
        let mut req = Call::test(&app);
        req.token = TOKEN.into();
        let invite = links::issue(&app.db().unwrap(), &req, TING).unwrap()["invite"]
            .as_str()
            .unwrap()
            .to_owned();
        let link = links::redeem(&app, &peer(), &invite, now() + 60_000).unwrap()["link"]
            .as_str()
            .unwrap()
            .to_owned();
        let visitor = Visitor {
            link,
            ting: TING.into(),
            actor: ACTOR.into(),
            keys: keys(),
            generation: 1,
            grant: Projection {
                read: true,
                write: true,
                send: true,
                subscriptions: true,
                users: policy::Selector::All,
                expires_ms: None,
                credential_tag: "scope".into(),
            },
        };
        (dir, app, req, visitor)
    }
    fn profile(name: &str, generation: i64, dismissed: bool) -> GuestProfile {
        GuestProfile {
            name: name.into(),
            description: String::new(),
            kind: "agent".into(),
            commands: None,
            state: (generation > 0).then_some(State {
                generation,
                dismissed,
            }),
        }
    }
    fn join(app: &App, v: &Visitor, p: &GuestProfile) -> Result<()> {
        let mut v = v.clone();
        // Each call is a new membership generation, as a real rejoin would be.
        v.generation = 1 + p.state.map_or(0, |s| s.generation);
        service::membership(app, &peer(), &v, p, true, now() + 60_000)
    }
    fn update(v: &Visitor, generation: i64, dismissed: bool, name: &str) -> Update {
        Update {
            link: v.link.clone(),
            ting: v.ting.clone(),
            actor: v.actor.clone(),
            keys: v.keys.clone(),
            generation,
            dismissed,
            profile: Some(profile(name, 0, false)),
        }
    }
    fn send(app: &App, peer: &str, u: &Update) -> Result {
        receive(app, peer, u, now() + 60_000)
    }
    fn dismissed(app: &App) -> bool {
        app.db()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM dismissed_actors WHERE agent_id=?)",
                [ACTOR],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn name(app: &App) -> String {
        app.db()
            .unwrap()
            .query_row(
                "SELECT display_name FROM agents WHERE agent_id=?",
                [ACTOR],
                |r| r.get(0),
            )
            .unwrap()
    }
    fn operator(app: &App, req: &Call, on: bool) -> actors::Dismissal {
        let mut db = app.db().unwrap();
        db.execute(
            "INSERT OR IGNORE INTO actor_slugs VALUES('guest1',?)",
            [ACTOR],
        )
        .unwrap();
        actors::set_dismissed(&mut db, req, "guest1", on).unwrap()
    }

    #[test]
    fn home_and_operator_dismissals_are_independent_and_fenced() {
        let (_dir, app, req, v) = origin();
        join(&app, &v, &profile("Guest", 0, false)).unwrap();
        assert!(!dismissed(&app));
        let ack = send(&app, &peer(), &update(&v, 2, true, "Renamed")).unwrap();
        assert_eq!(ack["generation"], 2);
        assert!(dismissed(&app));
        assert_eq!(name(&app), "Renamed");
        assert_eq!(
            identity::available(&app.db().unwrap(), ACTOR)
                .unwrap_err()
                .1,
            "actor_dismissed"
        );
        // A delayed older recall is fenced, and reports the newer generation.
        assert_eq!(
            send(&app, &peer(), &update(&v, 1, false, "Old")).unwrap()["generation"],
            2
        );
        assert!(dismissed(&app));
        assert_eq!(name(&app), "Renamed");
        // An operator dismissal survives the home's recall.
        assert!(!operator(&app, &req, true).home);
        send(&app, &peer(), &update(&v, 3, false, "Renamed")).unwrap();
        assert!(dismissed(&app));
        // ... and the home's dismissal survives the operator's recall.
        assert!(!operator(&app, &req, false).home);
        assert!(!dismissed(&app));
        send(&app, &peer(), &update(&v, 4, true, "Renamed")).unwrap();
        let recalled = operator(&app, &req, false);
        assert!(recalled.home && dismissed(&app));
        send(&app, &peer(), &update(&v, 5, false, "Renamed")).unwrap();
        assert!(!dismissed(&app));
        assert!(
            !app.db()
                .unwrap()
                .prepare("SELECT 1 FROM local_dismissals")
                .unwrap()
                .exists([])
                .unwrap()
        );
        // Same generation is idempotent but cannot flip the flag.
        send(&app, &peer(), &update(&v, 5, false, "Renamed")).unwrap();
        assert!(send(&app, &peer(), &update(&v, 5, true, "Renamed")).is_err());
    }

    #[test]
    fn an_operator_dismissal_made_before_the_home_flag_is_kept() {
        let (_dir, app, req, v) = origin();
        join(&app, &v, &profile("Guest", 0, false)).unwrap();
        operator(&app, &req, true);
        send(&app, &peer(), &update(&v, 1, true, "Guest")).unwrap();
        send(&app, &peer(), &update(&v, 2, false, "Guest")).unwrap();
        assert!(dismissed(&app));
    }

    #[test]
    fn an_early_update_is_held_for_a_delayed_join() {
        let (_dir, app, _req, v) = origin();
        send(&app, &peer(), &update(&v, 2, true, "Latest")).unwrap();
        assert!(
            !app.db()
                .unwrap()
                .prepare("SELECT 1 FROM agents WHERE agent_id=?")
                .unwrap()
                .exists([ACTOR])
                .unwrap()
        );
        // The join was prepared before the dismissal, and an older home sends no state.
        join(&app, &v, &profile("Stale", 0, false)).unwrap();
        assert!(dismissed(&app));
        assert_eq!(name(&app), "Latest");
        // A later stale rejoin may not undo either.
        join(&app, &v, &profile("Stale", 1, false)).unwrap();
        assert!(dismissed(&app));
        assert_eq!(name(&app), "Latest");
        // A join prepared after the recall does.
        join(&app, &v, &profile("Fresh", 3, false)).unwrap();
        assert!(!dismissed(&app));
        assert_eq!(name(&app), "Fresh");
    }

    #[test]
    fn a_first_join_of_a_dismissed_iam_is_dismissed() {
        let (_dir, app, _req, v) = origin();
        join(&app, &v, &profile("Guest", 4, true)).unwrap();
        assert!(dismissed(&app));
        join(&app, &v, &profile("Guest", 5, false)).unwrap();
        assert!(!dismissed(&app));
    }

    #[test]
    fn a_revoked_grant_or_other_peer_changes_nothing() {
        let (_dir, app, req, v) = origin();
        join(&app, &v, &profile("Guest", 0, false)).unwrap();
        let other = STANDARD.encode([9u8; 32]);
        assert!(send(&app, &other, &update(&v, 2, true, "Evil")).is_err());
        assert!(!dismissed(&app));
        links::revoke(&app, links::Revoker::Operator(&req), &v.link).unwrap();
        send(&app, &peer(), &update(&v, 2, true, "Evil")).unwrap();
        assert!(!dismissed(&app));
        assert_eq!(name(&app), "Guest");
        let wrong = Update {
            keys: format!(
                "{} {}",
                STANDARD.encode([5u8; 32]),
                STANDARD.encode([6u8; 32])
            ),
            ..update(&v, 3, true, "Evil")
        };
        assert!(send(&app, &peer(), &wrong).is_err());
    }

    #[test]
    fn closing_drops_home_state() {
        let (_dir, app, _req, v) = origin();
        join(&app, &v, &profile("Guest", 2, true)).unwrap();
        assert!(dismissed(&app));
        closed(&app.db().unwrap(), &peer(), ACTOR).unwrap();
        assert!(!dismissed(&app));
        assert!(!home_dismissed(&app.db().unwrap(), ACTOR).unwrap());
    }

    #[test]
    fn home_enqueues_only_current_joined_enabled_routes() {
        let (_dir, app, _req, _v) = origin();
        in_process::catalog(&app, "t-home1");
        in_process::catalog(&app, "t-home2");
        let db = app.db().unwrap();
        db.execute("INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys) VALUES('s','iam-alice','default','identity','a','Alice','','agent',?)", [keys()]).unwrap();
        for (ting, desired, disabled) in [("t-home1", 1, None::<i64>), ("t-home2", 0, None)] {
            db.execute(
                "INSERT INTO linked_tings VALUES(?1,'link-'||?1,'origin','http://x',?2)",
                params![ting, disabled],
            )
            .unwrap();
            db.execute(
                "INSERT INTO link_members VALUES(?,'iam-alice',1,?,1)",
                params![ting, desired],
            )
            .unwrap();
        }
        // An edit with a current route bumps; without one it does nothing.
        assert!(touch(&db, "iam-alice").unwrap());
        assert_eq!(state(&db, "iam-alice").unwrap().generation, 1);
        let rows: Vec<String> =
            strings(&db, "SELECT ting_id||link_id FROM profile_pending", []).unwrap();
        assert_eq!(rows, ["t-home1link-t-home1"]);
        // Dismissal always advances, and raises the pending generation.
        db.execute("INSERT INTO dismissed_actors VALUES('iam-alice')", [])
            .unwrap();
        assert!(dismissal_changed(&db, "iam-alice").unwrap());
        assert_eq!(
            state(&db, "iam-alice").unwrap(),
            State {
                generation: 2,
                dismissed: true
            }
        );
        assert_eq!(
            db.query_row("SELECT generation FROM profile_pending", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        // Snapshots exist only for the current desired route on the same grant.
        assert!(
            snapshot(&db, "iam-alice", "t-home1", "link-t-home1")
                .unwrap()
                .is_some()
        );
        assert!(
            snapshot(&db, "iam-alice", "t-home1", "link-other")
                .unwrap()
                .is_none()
        );
        assert!(
            snapshot(&db, "iam-alice", "t-home2", "link-t-home2")
                .unwrap()
                .is_none()
        );
        db.execute("UPDATE link_members SET desired=0", []).unwrap();
        assert!(
            snapshot(&db, "iam-alice", "t-home1", "link-t-home1")
                .unwrap()
                .is_none()
        );
        db.execute("DELETE FROM profile_pending", []).unwrap();
        assert!(!touch(&db, "iam-alice").unwrap());
        assert_eq!(state(&db, "iam-alice").unwrap().generation, 2);
    }

    #[test]
    fn join_state_is_omitted_until_the_iam_has_history() {
        let p = profile("Guest", 0, false);
        assert!(json!(p).get("state").is_none());
        assert!(json!(profile("Guest", 1, true)).get("state").is_some());
    }
}
