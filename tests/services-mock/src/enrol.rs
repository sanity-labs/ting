//! Enrolment: registers the mock's IAM with its own keys.
//!
//! An IAM made by hand with the CLI carries the CLI's keys, so the mock's
//! login proof never matches it. Enrolling from the mock puts the mock's
//! `x-ting-keys` on the IAM, the same way `ting iam` does for a CLI identity:
//! `POST /v1/iam` with the token, an identity and a signed proof.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use crate::keys::MockKeys;

/// What `enrol` writes next to the stores, for `run` to read back.
pub const IDENTITY_FILE: &str = "identity.txt";
pub const IAM_FILE: &str = "iam.txt";
pub const KEY_FILE: &str = "mock.key";

/// Enrols and returns the IAM id (`iam-xxxxx`).
pub fn enrol(
    base: &str,
    token: &str,
    identity: &str,
    name: &str,
    keys: &MockKeys,
) -> anyhow::Result<String> {
    let base = base.trim_end_matches('/');
    let url = format!("{base}/v1/iam");
    let body = json!({"name": name}).to_string();
    let public = keys.public();
    let digest = ting_proof::digest_header(body.as_bytes());
    let auth = format!("Bearer {token}");
    let parsed = url::Url::parse(&url)?;
    let req = ting_proof::Request {
        method: "POST",
        authority: &parsed[url::Position::BeforeHost..url::Position::AfterPort],
        target: &parsed[url::Position::BeforePath..],
    };
    let get = |k: &str| match k {
        "authorization" => Some(auth.as_str()),
        "x-ting-identity" => Some(identity),
        "x-ting-keys" => Some(public.as_str()),
        "content-digest" => Some(digest.as_str()),
        _ => None,
    };
    let mut nonce = [0u8; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("no randomness"))?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let created = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let (input, sig) = req.sign(get, &keys.signing, created, &nonce);
    let resp = ureq::post(&url)
        .set("Authorization", &auth)
        .set("X-Ting-Identity", identity)
        .set("X-Ting-Keys", &public)
        .set("Content-Digest", &digest)
        .set("Signature-Input", &input)
        .set("Signature", &sig)
        .set("Content-Type", "application/json")
        .send_string(&body);
    let text = match resp {
        Ok(r) => r.into_string()?,
        Err(ureq::Error::Status(code, r)) => {
            bail!(
                "enrolment refused: HTTP {code}: {}",
                r.into_string().unwrap_or_default()
            )
        }
        Err(e) => return Err(e).context("enrolment request"),
    };
    let v: Value = serde_json::from_str(&text).context("enrolment response")?;
    v["actor_id"]
        .as_str()
        .filter(|s| s.starts_with("iam-"))
        .map(str::to_owned)
        .with_context(|| format!("no iam id in the response: {text}"))
}
