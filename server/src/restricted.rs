//! V2 JSON macaroons with exactly one first-party caveat.
//! The signing root rotates with the admin credential. Never expose or persist it.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use policy::{Policy, require};
use ring::hmac;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Macaroon {
    i: String,
    c: [Caveat; 1],
    s64: String,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Caveat {
    i: String,
}

#[derive(Clone)]
pub struct Grant {
    pub parent: Option<String>,
    pub policy: Policy,
    pub expires: Option<i64>,
    pub fingerprint: Option<[u8; 32]>,
}

fn manifest(value: &Value) -> Result<(Policy, Option<i64>)> {
    let fields = value
        .as_object()
        .ok_or_else(|| invalid("Expected a manifest object"))?;
    for (k, v) in fields {
        if v.is_null() || (k == "manage") != v.is_object() {
            return Err(invalid("Invalid restriction value"));
        }
    }
    let policy: Policy = serde_json::from_value(value.clone())
        .map_err(|_| invalid("Unknown or malformed restriction"))?;
    let expires = policy.validate()?;
    Ok((policy, expires))
}

fn signing_key(admin: &[u8; 32], identifier: &str) -> hmac::Key {
    let key = |bytes: &[u8]| hmac::Key::new(hmac::HMAC_SHA256, bytes);
    let root = hmac::sign(&key(admin), b"ting/restricted/v1");
    let derived = hmac::sign(&key(b"macaroons-key-generator"), root.as_ref());
    key(hmac::sign(&key(derived.as_ref()), identifier.as_bytes()).as_ref())
}

pub fn issue(app: &App, req: &api::Call, parent: &str) -> Result {
    require(req.auth.parent.is_none())?;
    let (policy, expires) = manifest(&req.body)?;
    if expires.is_some_and(|t| t <= now()) {
        return Err(invalid("Expiry must be in the future"));
    }
    let i = format!("ting:v1:{parent}:{}", id("", 24));
    let caveat = Caveat {
        i: req.body.to_string(),
    };
    let sig = hmac::sign(&signing_key(&app.admin, &i), caveat.i.as_bytes());
    let m = Macaroon {
        i,
        c: [caveat],
        s64: B64.encode(sig.as_ref()),
    };
    let token = format!(
        "ting_{}",
        B64.encode(serde_json::to_vec(&m).map_err(|_| unavailable())?)
    );
    if token.len() > 16384 {
        return Err(invalid("Restriction too large"));
    }
    Ok(json!({"token":token,"expires":policy.expires}))
}

impl Grant {
    pub fn parse(app: &App, token: &str, admin: bool) -> Result<Self> {
        let Some(raw) = token.strip_prefix("ting_").filter(|_| !admin) else {
            return Ok(Self {
                policy: Policy::regular(),
                expires: None,
                parent: None,
                fingerprint: None,
            });
        };
        let verify = || -> Option<Self> {
            if token.len() > 16384 {
                return None;
            }
            let bytes = B64.decode(raw).ok()?;
            let m: Macaroon = serde_json::from_slice(&bytes).ok()?;
            if serde_json::to_vec(&m).ok()? != bytes {
                return None;
            }
            let (parent, nonce) = m.i.strip_prefix("ting:v1:")?.split_once(':')?;
            if !valid(parent, "tok-", 16) || !valid(nonce, "", 24) {
                return None;
            }
            let content = m.c[0].i.as_bytes();
            let sig = B64.decode(m.s64).ok()?;
            hmac::verify(&signing_key(&app.admin, &m.i), content, &sig).ok()?;
            let (policy, expires) = manifest(&serde_json::from_slice(content).ok()?).ok()?;
            Some(Self {
                parent: Some(parent.to_owned()),
                policy,
                expires,
                fingerprint: Some(hash(token)),
            })
        };
        verify().ok_or_else(auth::denied)
    }
}
