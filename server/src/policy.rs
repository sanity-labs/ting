//! The same selectors govern discovery, state changes and delivery.
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Selector {
    #[serde(rename = "*")]
    All,
    Subscribed,
    Channel,
    #[serde(untagged)]
    Ids(BTreeSet<String>),
}
impl Default for Selector {
    fn default() -> Self {
        Self::Ids(BTreeSet::new())
    }
}
impl Selector {
    pub fn allows(&self, id: &str) -> bool {
        match self {
            Self::All => true,
            Self::Ids(ids) => ids.contains(id),
            _ => false,
        }
    }
    fn validate(&self, field: &str, prefix: &str) -> Result<()> {
        let ok = match self {
            Self::All => true,
            Self::Subscribed => matches!(field, "spaces" | "channels"),
            Self::Channel => field == "users",
            Self::Ids(ids) => ids.iter().all(|id| {
                if field == "actions" {
                    matches!(
                        id.as_str(),
                        "message.send" | "resource.read" | "resource.write"
                    )
                } else {
                    valid(id, prefix, 5)
                }
            }),
        };
        if !ok {
            return Err(invalid(format!("Invalid {field} selector")));
        }
        Ok(())
    }
}
#[derive(Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Manage {
    pub spaces: bool,
    pub channels: bool,
    pub subscriptions: bool,
}

#[derive(Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub identity: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub spaces: Selector,
    pub channels: Selector,
    pub users: Selector,
    pub actions: Selector,
    pub manage: Manage,
    pub expires: Option<String>,
}

pub fn require(ok: bool) -> Result<()> {
    if !ok {
        return Err(Error(
            403,
            "forbidden",
            "Credential does not permit this operation".into(),
        ));
    }
    Ok(())
}

pub fn identity(s: &str) -> Result<()> {
    if s == "*" || s.is_empty() || s.len() > 1024 || !s.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(
            "Expected an identity of 1–1024 visible ASCII characters other than *",
        ));
    }
    Ok(())
}

impl Policy {
    pub fn regular() -> Self {
        Self {
            identity: Some("*".into()),
            name: Some("*".into()),
            description: Some("*".into()),
            spaces: Selector::All,
            channels: Selector::All,
            users: Selector::All,
            actions: Selector::All,
            manage: Manage {
                spaces: true,
                channels: true,
                subscriptions: true,
            },
            expires: None,
        }
    }
    pub fn validate(&self) -> Result<Option<i64>> {
        if let Some(s) = self.identity.as_deref().filter(|s| *s != "*") {
            identity(s)?
        }
        if let Some(s) = &self.name {
            check_text(s, 128, "name")?
        }
        if self.description.as_ref().is_some_and(|s| s.len() > 4096) {
            return Err(invalid("Description exceeds 4096 bytes"));
        }
        self.spaces.validate("spaces", "uu")?;
        self.channels.validate("channels", "ch-")?;
        self.users.validate("users", "iam-")?;
        self.actions.validate("actions", "")?;
        self.expires
            .as_deref()
            .map(|s| {
                chrono::DateTime::parse_from_rfc3339(s)
                    .ok()
                    .filter(|d| d.offset().local_minus_utc() == 0)
                    .map(|d| d.timestamp_millis())
                    .ok_or_else(|| invalid("Expected an absolute UTC expiry"))
            })
            .transpose()
    }
    pub fn management(&self, kind: &str) -> Result<()> {
        require(if kind == "spaces" {
            self.manage.spaces
        } else {
            self.manage.channels
        })
    }
    pub fn space(&self, space: &str) -> Result<()> {
        require(self.spaces.allows(space))
    }
    pub fn resource(&self, space: &str, ch: Option<&str>) -> Result<()> {
        self.space(space)?;
        require(ch.is_none_or(|id| self.channels.allows(id)))
    }
    pub fn catalog(&self, space: &str, ch: Option<&str>) -> bool {
        match ch {
            None => self.manage.spaces || self.spaces.allows(space),
            Some(ch) => {
                self.spaces.allows(space) && (self.manage.channels || self.channels.allows(ch))
            }
        }
    }
    pub fn user(&self, db: &Connection, space: Option<&str>, id: &str) -> Result<bool> {
        if self.users != Selector::Channel {
            return Ok(self.users.allows(id));
        }
        let mut q = db.prepare_cached(
            "SELECT c.space_id,c.id FROM channel_joins j JOIN channels c ON c.id=j.channel_id
          WHERE j.agent_id=? AND c.state='live' AND (?2 IS NULL OR c.space_id=?2)",
        )?;
        let mut rows = q.query(params![id, space])?;
        while let Some(row) = rows.next()? {
            if self
                .resource(&row.get::<_, String>(0)?, Some(&row.get::<_, String>(1)?))
                .is_ok()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl api::Call {
    // Resolve saved subscriptions under the registry lock for each use.
    pub fn access<'a>(
        &'a self,
        db: &Connection,
        actor: Option<&str>,
    ) -> Result<std::borrow::Cow<'a, Policy>> {
        use std::borrow::Cow;
        let policy = &self.auth.policy;
        if policy.spaces != Selector::Subscribed && policy.channels != Selector::Subscribed {
            return Ok(Cow::Borrowed(policy));
        }
        let resolved;
        let a = if let Some(a) = actor {
            a
        } else {
            resolved = sessions::resolve(db, self, false)?.0;
            &resolved
        };
        let mut p = policy.clone();
        if p.spaces == Selector::Subscribed {
            p.spaces = Selector::Ids(sessions::joined(db, a)?.into_iter().collect());
        }
        if p.channels == Selector::Subscribed {
            p.channels = Selector::Ids(
                strings(
                    db,
                    "SELECT channel_id FROM channel_joins WHERE agent_id=?",
                    [a],
                )?
                .into_iter()
                .collect(),
            );
        }
        Ok(Cow::Owned(p))
    }
}
