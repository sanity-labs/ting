//! A single, strictly encoded RFC 9421 profile. Both endpoints reconstruct the
//! covered component list themselves. A caller cannot choose to omit fields.
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use ring::{
    digest,
    signature::{self, KeyPair},
};

pub const FIELDS: &[&str] = &[
    "authorization",
    "x-ting-identity",
    "x-ting-session",
    "x-ting-harness",
    "x-ting-external",
    "x-ting-lease",
    "idempotency-key",
    "range",
    "upload-offset",
    "if-match",
    "if-none-match",
    "if-range",
    "x-ting-keys",
    "content-digest",
];

pub fn digest_header(bytes: &[u8]) -> String {
    format!(
        "sha-256=:{}:",
        B64.encode(digest::digest(&digest::SHA256, bytes))
    )
}
pub fn public_keys(key: &signature::Ed25519KeyPair, encryption: [u8; 32]) -> String {
    format!(
        "{} {}",
        B64.encode(key.public_key()),
        B64.encode(encryption)
    )
}
pub struct Request<'a> {
    pub method: &'a str,
    pub authority: &'a str,
    pub target: &'a str,
}
impl Request<'_> {
    fn base<'a>(
        &self,
        get: impl Fn(&str) -> Option<&'a str>,
        created: u64,
        nonce: &str,
    ) -> (String, String) {
        let mut names = String::new();
        let mut lines = String::new();
        let mut add = |name: &str, value: &str| {
            if !names.is_empty() {
                names.push(' ')
            }
            names.push_str(&format!("\"{name}\""));
            lines.push_str(&format!("\"{name}\": {value}\n"));
        };
        add("@method", self.method);
        add("@authority", &self.authority.to_ascii_lowercase());
        add("@request-target", self.target);
        for &name in FIELDS {
            if let Some(value) = get(name) {
                add(name, value)
            }
        }
        let params = format!(
            "({names});created={created};nonce=\"{nonce}\";alg=\"ed25519\";tag=\"ting-v1\""
        );
        lines.push_str(&format!("\"@signature-params\": {params}"));
        (format!("ting={params}"), lines)
    }
    pub fn sign<'a>(
        &self,
        get: impl Fn(&str) -> Option<&'a str>,
        key: &signature::Ed25519KeyPair,
        created: u64,
        nonce: &str,
    ) -> (String, String) {
        let (input, base) = self.base(get, created, nonce);
        (
            input,
            format!("ting=:{}:", B64.encode(key.sign(base.as_bytes()))),
        )
    }
    pub fn verify<'a>(
        &self,
        get: impl Fn(&str) -> Option<&'a str>,
        now: u64,
    ) -> Option<(u64, &'a str)> {
        let input = get("signature-input")?;
        let (time, rest) = input.split_once(";created=")?.1.split_once(";nonce=\"")?;
        let created: u64 = time.parse().ok()?;
        let nonce = rest.split_once('"')?.0;
        if created.abs_diff(now) > 60
            || nonce.len() != 32
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let (sign, enc) = get("x-ting-keys")?.split_once(' ')?;
        let pk: [u8; 32] = B64.decode(sign).ok()?.try_into().ok()?;
        let _: [u8; 32] = B64.decode(enc).ok()?.try_into().ok()?;
        let sig = B64
            .decode(
                get("signature")?
                    .strip_prefix("ting=:")?
                    .strip_suffix(':')?,
            )
            .ok()?;
        let (expected, base) = self.base(get, created, nonce);
        if input != expected {
            return None;
        }
        signature::UnparsedPublicKey::new(&signature::ED25519, pk)
            .verify(base.as_bytes(), &sig)
            .ok()?;
        Some((created + 60, nonce))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn condition_headers_are_covered_in_order_and_omitted_when_absent() {
        let key = signature::Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let keys = public_keys(&key, [9; 32]);
        let req = Request {
            method: "PUT",
            authority: "127.0.0.1:7744",
            target: "/v1/tings/t-12345/files/a.txt",
        };
        let nonce = "0123456789abcdef0123456789abcdef";
        let mut h = BTreeMap::from([
            ("authorization", "Bearer tok".to_owned()),
            ("x-ting-keys", keys.clone()),
            ("content-digest", digest_header(b"hello")),
        ]);
        let (input_plain, sig_plain) =
            req.sign(|k| h.get(k).map(String::as_str), &key, 1000, nonce);
        assert_eq!(
            input_plain,
            "ting=(\"@method\" \"@authority\" \"@request-target\" \"authorization\" \"x-ting-keys\" \"content-digest\");created=1000;nonce=\"0123456789abcdef0123456789abcdef\";alg=\"ed25519\";tag=\"ting-v1\""
        );
        h.insert("signature-input", input_plain);
        h.insert("signature", sig_plain);
        assert_eq!(
            req.verify(|k| h.get(k).map(String::as_str), 1000),
            Some((1060, nonce))
        );

        let mut hc = BTreeMap::from([
            ("authorization", "Bearer tok".to_owned()),
            ("upload-offset", "0".to_owned()),
            ("if-match", "\"deadbeef\"".to_owned()),
            ("if-none-match", "*".to_owned()),
            ("if-range", "\"deadbeef\"".to_owned()),
            ("x-ting-keys", keys),
            ("content-digest", digest_header(b"hello")),
        ]);
        let (input, sig) = req.sign(|k| hc.get(k).map(String::as_str), &key, 1000, nonce);
        assert!(
            input.contains(
                "\"upload-offset\" \"if-match\" \"if-none-match\" \"if-range\" \"x-ting-keys\" \"content-digest\""
            ),
            "unexpected input: {input}"
        );
        hc.insert("signature-input", input);
        hc.insert("signature", sig);
        assert_eq!(
            req.verify(|k| hc.get(k).map(String::as_str), 1000),
            Some((1060, nonce))
        );

        // Tampering with or stripping if-match or if-range fails verification.
        for key_name in ["if-match", "if-range"] {
            let mut tampered = hc.clone();
            tampered.insert(key_name, "\"other\"".to_owned());
            assert!(
                req.verify(|k| tampered.get(k).map(String::as_str), 1000)
                    .is_none()
            );

            let mut stripped = hc.clone();
            stripped.remove(key_name);
            assert!(
                req.verify(|k| stripped.get(k).map(String::as_str), 1000)
                    .is_none()
            );
        }
    }
}
