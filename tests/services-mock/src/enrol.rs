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

/// A signed HTTP call as an identity: the token, `X-Ting-Identity`, the
/// mock's `x-ting-keys` and an RFC 9421 proof over the request. `extra` are
/// more signed headers, such as `Idempotency-Key`. Returns status and body.
pub fn signed_call(
    method: &str,
    url: &str,
    token: &str,
    identity: &str,
    keys: &MockKeys,
    body: Option<&str>,
    extra: &[(&str, &str)],
) -> anyhow::Result<(u16, Value)> {
    let bytes = body.unwrap_or("").as_bytes();
    let public = keys.public();
    let digest = ting_proof::digest_header(bytes);
    let auth = format!("Bearer {token}");
    let parsed = url::Url::parse(url)?;
    let req = ting_proof::Request {
        method,
        authority: &parsed[url::Position::BeforeHost..url::Position::AfterPort],
        target: &parsed[url::Position::BeforePath..],
    };
    let get = |k: &str| match k {
        "authorization" => Some(auth.as_str()),
        "x-ting-identity" => Some(identity),
        "x-ting-keys" => Some(public.as_str()),
        "content-digest" => Some(digest.as_str()),
        other => extra
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(other))
            .map(|(_, v)| *v),
    };
    let mut nonce = [0u8; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| anyhow::anyhow!("no randomness"))?;
    let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let created = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let (input, sig) = req.sign(get, &keys.signing, created, &nonce);
    let mut r = ureq::request(method, url)
        .set("Authorization", &auth)
        .set("X-Ting-Identity", identity)
        .set("X-Ting-Keys", &public)
        .set("Content-Digest", &digest)
        .set("Signature-Input", &input)
        .set("Signature", &sig);
    for (n, v) in extra {
        r = r.set(n, v);
    }
    if body.is_some() {
        r = r.set("Content-Type", "application/json");
    }
    let resp = match body {
        Some(b) => r.send_string(b),
        None => r.call(),
    };
    let (status, text) = match resp {
        Ok(r) => (r.status(), r.into_string()?),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => return Err(e).context("request"),
    };
    let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
    Ok((status, v))
}

/// Enrols and returns the IAM id (`iam-xxxxx`).
pub fn enrol(
    base: &str,
    token: &str,
    identity: &str,
    name: &str,
    keys: &MockKeys,
) -> anyhow::Result<String> {
    let url = format!("{}/v1/iam", base.trim_end_matches('/'));
    let body = json!({"name": name}).to_string();
    let (status, v) = signed_call("POST", &url, token, identity, keys, Some(&body), &[])?;
    if status != 200 {
        bail!("enrolment refused: HTTP {status}: {v}");
    }
    v["actor_id"]
        .as_str()
        .filter(|s| s.starts_with("iam-"))
        .map(str::to_owned)
        .with_context(|| format!("no iam id in the response: {v}"))
}

/// Joins an enrolled identity to a ting.
pub fn join(
    base: &str,
    token: &str,
    identity: &str,
    ting: &str,
    keys: &MockKeys,
) -> anyhow::Result<()> {
    let url = format!("{}/v1/tings/{ting}/join", base.trim_end_matches('/'));
    let (status, v) = signed_call("PUT", &url, token, identity, keys, Some("{}"), &[])?;
    if status != 200 {
        bail!("join refused: HTTP {status}: {v}");
    }
    Ok(())
}

/// Creates a new ting on the tingd and joins the mock's enrolled IAM to it
/// (`dir` is the mock's directory from `enrol`). Returns the ting id.
pub fn fresh_ting(
    base: &str,
    token: &str,
    dir: &std::path::Path,
    title: &str,
) -> anyhow::Result<String> {
    let url = format!("{}/v1/tings", base.trim_end_matches('/'));
    let created: Value = ureq::post(&url)
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(json!({ "title": title }))
        .context("creating the trial ting")?
        .into_json()?;
    let ting = created["id"]
        .as_str()
        .with_context(|| format!("no ting id in {created}"))?
        .to_owned();
    let identity = std::fs::read_to_string(dir.join(IDENTITY_FILE))
        .with_context(|| format!("reading {IDENTITY_FILE} in {}", dir.display()))?;
    let keys = MockKeys::load_or_create(&dir.join(KEY_FILE))?;
    join(base, token, identity.trim(), &ting, &keys)?;
    Ok(ting)
}
