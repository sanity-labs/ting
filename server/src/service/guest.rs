use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

/// Wire data, not authorization by itself. The transport supplies `peer` and
/// `until` from its verifier; the home never supplies those as authority.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Projection {
    pub read: bool,
    pub write: bool,
    pub send: bool,
    pub subscriptions: bool,
    pub users: Selector,
    pub expires_ms: Option<i64>,
    pub credential_tag: String,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Visitor {
    pub link: String,
    pub ting: String,
    pub actor: String,
    pub keys: String,
    pub generation: i64,
    pub grant: Projection,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuestProfile {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub commands: Option<String>,
    /// Home generation and dismissal. Omitted while both are initial, so a
    /// join of a never-dismissed IAM keeps its earlier wire form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::federation::profiles::State>,
}
impl Visitor {
    fn policy(&self) -> Result<Policy> {
        let mut actions = std::collections::BTreeSet::new();
        for (yes, action) in [
            (self.grant.read, "resource.read"),
            (self.grant.write, "resource.write"),
            (self.grant.send, "message.send"),
        ] {
            if yes {
                actions.insert(action.to_owned());
            }
        }
        let policy = Policy {
            tings: Selector::Ids([self.ting.clone()].into()),
            users: self.grant.users.clone(),
            actions: Selector::Ids(actions),
            manage: policy::Manage {
                tings: false,
                subscriptions: self.grant.subscriptions,
            },
            ..Default::default()
        };
        policy.validate()?;
        Ok(policy)
    }
    fn validate(&self, peer: &str, until: i64) -> Result<i64> {
        let key =
            |s: &str| s.len() == 44 && STANDARD.decode(s).is_ok_and(|bytes| bytes.len() == 32);
        let deadline = until.min(self.grant.expires_ms.unwrap_or(i64::MAX));
        require(
            deadline > now()
                && key(peer)
                && self
                    .keys
                    .split_once(' ')
                    .is_some_and(|(a, b)| key(a) && key(b))
                && valid(&self.actor, "iam-", 5)
                && valid(&self.ting, "t-", 5)
                && self.generation > 0,
        )?;
        check_text(&self.link, 160, "link ID")?;
        check_text(&self.grant.credential_tag, 160, "credential tag")?;
        Ok(deadline)
    }
}

/// Admission of ordinary requests at the home. Never project a legacy IAM
/// without enrolled keys, or reuse a cached `subscribed` resolution.
pub(crate) fn project(
    db: &Connection,
    req: &Call,
    ting: &str,
    generation: i64,
    link: &str,
    // Finishing an already staged leave for `tings: subscribed`: the saved join
    // that matched is gone. Name just this ting; no other right changes.
    finishing_leave: bool,
) -> Result<(Visitor, GuestProfile)> {
    auth::user(db, req)?;
    let actor = sessions::resolve(db, req, false)?.0;
    let mut p = req.access(db, Some(&actor))?;
    if finishing_leave {
        p.to_mut().tings = Selector::Ids([ting.to_string()].into());
    }
    project_actor(
        db,
        &actor,
        ting,
        generation,
        link,
        &p,
        req.auth.expires,
        hex(&hash(
            &json!(["ting-grant-v1", ting, link, req.token]).to_string(),
        )),
    )
}
/// For a route whose home credential, selector/lease and dynamic membership
/// have already been checked under this registry guard.
#[allow(clippy::too_many_arguments)]
pub(crate) fn project_actor(
    db: &Connection,
    actor: &str,
    ting: &str,
    generation: i64,
    link: &str,
    p: &Policy,
    expires: Option<i64>,
    credential_tag: String,
) -> Result<(Visitor, GuestProfile)> {
    p.ting(ting)?;
    require(expires.is_none_or(|t| t > now()))?;
    let (keys,profile)=db.prepare_cached("SELECT a.keys,a.display_name,a.description,a.kind,c.commands,COALESCE(s.generation,d.agent_id IS NOT NULL),d.agent_id IS NOT NULL FROM agents a LEFT JOIN actor_commands c USING(agent_id) LEFT JOIN profile_state s USING(agent_id) LEFT JOIN dismissed_actors d USING(agent_id) WHERE a.agent_id=? AND a.scope_id='default' AND a.closed_ms IS NULL")?.query_row([actor],|r| {
        let state = crate::federation::profiles::State{generation:r.get(5)?,dismissed:r.get(6)?};
        Ok((r.get::<_,Option<String>>(0)?, GuestProfile{name:r.get(1)?,description:r.get(2)?,kind:r.get(3)?,commands:r.get(4)?,
            state:(state!=Default::default()).then_some(state)}))})?;
    let keys = keys.ok_or_else(|| {
        Error(
            403,
            "identity_unprotected",
            "Link operations require a keyed IAM".into(),
        )
    })?;
    Ok((
        Visitor {
            link: link.into(),
            ting: ting.into(),
            actor: actor.into(),
            keys,
            generation,
            grant: Projection {
                read: p.actions.allows("resource.read"),
                write: p.actions.allows("resource.write"),
                send: p.actions.allows("message.send"),
                subscriptions: p.manage.subscriptions,
                users: p.users.clone(),
                expires_ms: expires,
                credential_tag,
            },
        },
        profile,
    ))
}
impl TingCall {
    pub fn attested(db: &Connection, peer: &str, v: &Visitor, until: i64) -> Result<Self> {
        let until = v.validate(peer, until)?;
        let call = Self {
            ting: v.ting.clone(),
            actor: v.actor.clone(),
            policy: v.policy()?,
            authority: Authority(Proof::Peer {
                home: peer.into(),
                link: v.link.clone(),
                keys: v.keys.clone(),
                generation: v.generation,
                until,
                receipt_scope: hex(&hash(&json!(["visitor-v1", peer, v]).to_string())),
            }),
        };
        call.check(db)?;
        Ok(call)
    }
}

/// Apply a generation-fenced membership command as a single registry
/// transaction. No guest actor worker, token, session alias or lease exists.
pub(crate) fn membership(
    app: &App,
    peer: &str,
    v: &Visitor,
    profile: &GuestProfile,
    joined: bool,
    until: i64,
) -> Result<()> {
    let mut reg = app.db()?;
    let tx = reg.transaction()?;
    let deadline = v.validate(peer, until)?;
    v.policy()?;
    require(v.grant.subscriptions)?;
    require(tx.prepare_cached("SELECT 1 FROM peer_links l JOIN tings t ON t.id=l.ting_id WHERE l.id=? AND l.peer=? AND l.revoked_ms IS NULL AND t.state='live' AND t.id=? AND NOT EXISTS(SELECT 1 FROM linked_tings WHERE ting_id=t.id)")?.exists(params![v.link,peer,v.ting])?)?;
    require(!federation::membership_closed(&tx, peer, v)?)?;
    federation::profiles::check_profile(profile)?;
    let scope = format!("peer:{peer}");
    let created = tx.execute("INSERT INTO agents(session_id,agent_id,scope_id,harness,external_id,display_name,description,kind,keys) VALUES (?1,?1,?2,'peer',?1,?3,?4,?5,?6) ON CONFLICT(agent_id) DO NOTHING",params![v.actor,scope,profile.name,profile.description,profile.kind,v.keys])? == 1;
    if !tx
        .prepare_cached(
            "SELECT 1 FROM agents WHERE agent_id=? AND scope_id=? AND keys=? AND closed_ms IS NULL",
        )?
        .exists(params![v.actor, scope, v.keys])?
    {
        return Err(conflict("IAM belongs to another binding or is closed"));
    }
    let previous: Option<(i64, bool)> = tx
        .prepare_cached(
            "SELECT generation,joined FROM peer_members WHERE link_id=? AND agent_id=?",
        )?
        .query_row(params![v.link, v.actor], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?;
    if let Some((n, was)) = previous
        && n >= v.generation
    {
        if n == v.generation && was == joined {
            return Ok(());
        }
        return Err(conflict("Membership generation was superseded"));
    }
    tx.execute("INSERT INTO peer_members VALUES(?,?,?,?) ON CONFLICT(link_id,agent_id) DO UPDATE SET generation=excluded.generation,joined=excluded.joined",params![v.link,v.actor,v.generation,joined])?;
    if joined {
        federation::profiles::join(&tx, peer, v, profile, created)?;
        sessions::add(&tx, &v.actor, &v.ting)?;
        tx.execute("INSERT INTO participation(ting_id,agent_id,last_activity_ms) VALUES(?,?,?) ON CONFLICT(ting_id,agent_id) DO UPDATE SET last_activity_ms=excluded.last_activity_ms",params![v.ting,v.actor,now()])?;
    } else {
        tx.execute(
            "DELETE FROM joined_tings WHERE agent_id=? AND ting_id=?",
            params![v.actor, v.ting],
        )?;
    }
    require(now() < deadline)?;
    tx.commit()?;
    drop(reg);
    app.live.registry();
    app.live.ting(&v.ting);
    Ok(())
}
