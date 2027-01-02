//! The same selectors govern discovery, state changes and delivery.
use super::*;
use serde::Deserialize;
use std::collections::BTreeSet;

#[derive(Clone, Deserialize, serde::Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Selector {
    #[serde(rename = "*")]
    All,
    Subscribed,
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
            Self::Subscribed => field == "tings",
            Self::Ids(ids) => ids.iter().all(|id| {
                if field == "actions" {
                    matches!(
                        id.as_str(),
                        "identity.close" | "message.send" | "resource.read" | "resource.write"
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
    pub tings: bool,
    pub subscriptions: bool,
}

#[derive(Default, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub identity: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub tings: Selector,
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
            tings: Selector::All,
            users: Selector::All,
            actions: Selector::All,
            manage: Manage {
                tings: true,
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
        self.tings.validate("tings", "t-")?;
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
    pub fn ting(&self, ting: &str) -> Result<()> {
        require(self.tings.allows(ting))
    }
    pub fn catalog(&self, ting: &str) -> bool {
        self.manage.tings || self.tings.allows(ting)
    }
}

impl api::Call {
    /// A regular user token can join any ting, so it can also read one without
    /// an identity. Restricted tokens always act as an enrolled actor.
    pub fn anonymous(&self) -> bool {
        self.auth.parent.is_none() && self.identity.is_empty() && self.session.is_empty()
    }
    // Resolve saved subscriptions under the registry lock for each use.
    pub fn access<'a>(
        &'a self,
        db: &Connection,
        actor: Option<&str>,
    ) -> Result<std::borrow::Cow<'a, Policy>> {
        use std::borrow::Cow;
        if let Some(a) = actor {
            identity::live(db, a)?
        }
        let policy = &self.auth.policy;
        if policy.tings != Selector::Subscribed {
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
        p.tings = Selector::Ids(sessions::joined(db, a)?.into_iter().collect());
        Ok(Cow::Owned(p))
    }
}
