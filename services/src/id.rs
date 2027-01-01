//! Identifier validators, command references, and doc summary extraction.

use crate::{KEY_LEN, MAX_NAME_LEN, MAX_SUMMARY_BYTES, REVISION_LEN, WireError};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

fn is_opaque_token(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validates an opaque idempotency key: exact 22 chars from `[A-Za-z0-9_-]`.
/// Never decodes; compares pattern only.
pub fn is_valid_key(s: &str) -> bool {
    is_opaque_token(s, KEY_LEN)
}

/// Validates an opaque declaration revision: exact 22 chars from `[A-Za-z0-9_-]`.
pub fn is_valid_revision(s: &str) -> bool {
    is_opaque_token(s, REVISION_LEN)
}

/// Validates a command or parameter name: `[a-z][a-z0-9-]{0,31}`.
pub fn is_valid_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NAME_LEN
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Validates an enum value: `[a-z0-9][a-z0-9._-]{0,31}`.
pub fn is_valid_enum_value(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NAME_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes[1..].iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(*b, b'.' | b'_' | b'-')
        })
}

/// Validates a service-defined error `data.name`: `[a-z_]{1,32}`.
pub fn is_valid_error_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_NAME_LEN
        && bytes.iter().all(|b| b.is_ascii_lowercase() || *b == b'_')
}

fn is_prefixed_id(s: &str, prefix: &str, len: usize) -> bool {
    s.strip_prefix(prefix).is_some_and(|rest| {
        rest.len() == len
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// Validates a Ting ID: `t-` followed by 5 lowercase alphanumeric characters.
pub fn is_valid_ting_id(s: &str) -> bool {
    is_prefixed_id(s, "t-", 5)
}

/// Validates an IAM ID: `iam-` followed by 5 lowercase alphanumeric characters.
pub fn is_valid_iam_id(s: &str) -> bool {
    is_prefixed_id(s, "iam-", 5)
}

/// Extracts the first paragraph of a Markdown `doc` string and truncates it on
/// a valid UTF-8 character boundary to at most `MAX_SUMMARY_BYTES` (256 bytes).
pub fn summary_from_doc(doc: &str) -> String {
    let first = doc.split("\n\n").next().unwrap_or("").trim();
    if first.len() <= MAX_SUMMARY_BYTES {
        return first.to_owned();
    }
    let mut end = MAX_SUMMARY_BYTES;
    while end > 0 && !first.is_char_boundary(end) {
        end -= 1;
    }
    first[..end].to_owned()
}

/// Parsed command reference of the form `TING/SERVICE-IAM/COMMAND@REVISION`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandRef {
    pub ting: String,
    pub service: String,
    pub command: String,
    pub revision: String,
}

impl CommandRef {
    pub fn new(
        ting: impl Into<String>,
        service: impl Into<String>,
        command: impl Into<String>,
        revision: impl Into<String>,
    ) -> Result<Self, WireError> {
        let r = Self {
            ting: ting.into(),
            service: service.into(),
            command: command.into(),
            revision: revision.into(),
        };
        r.validate()?;
        Ok(r)
    }

    pub fn parse(s: &str) -> Result<Self, WireError> {
        let mut parts = s.split('/');
        let Some(ting) = parts.next() else {
            return Err(WireError::InvalidParams("Invalid command reference".into()));
        };
        let Some(service) = parts.next() else {
            return Err(WireError::InvalidParams("Invalid command reference".into()));
        };
        let Some(cmd_rev) = parts.next() else {
            return Err(WireError::InvalidParams("Invalid command reference".into()));
        };
        if parts.next().is_some() {
            return Err(WireError::InvalidParams("Invalid command reference".into()));
        }
        let Some((command, revision)) = cmd_rev.split_once('@') else {
            return Err(WireError::InvalidParams(
                "Command reference must include @REVISION".into(),
            ));
        };
        Self::new(ting, service, command, revision)
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_ting_id(&self.ting) {
            return Err(WireError::InvalidParams(format!(
                "Invalid ting ID '{}' in command reference",
                self.ting
            )));
        }
        if !is_valid_iam_id(&self.service) {
            return Err(WireError::InvalidParams(format!(
                "Invalid service IAM '{}' in command reference",
                self.service
            )));
        }
        if !is_valid_name(&self.command) {
            return Err(WireError::InvalidParams(format!(
                "Invalid command name '{}' in command reference",
                self.command
            )));
        }
        if !is_valid_revision(&self.revision) {
            return Err(WireError::InvalidParams(format!(
                "Invalid revision '{}' in command reference",
                self.revision
            )));
        }
        Ok(())
    }
}

impl fmt::Display for CommandRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}/{}/{}@{}",
            self.ting, self.service, self.command, self.revision
        )
    }
}

impl Serialize for CommandRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for CommandRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_opaque_keys_and_revisions() {
        assert!(is_valid_key("Qm3vT8kLp2XcR7nW4yZa9B"));
        assert!(is_valid_key("a_b-0123456789ABCDEFGH"));
        assert!(!is_valid_key("short"));
        assert!(!is_valid_key("Qm3vT8kLp2XcR7nW4yZa9BB"));
        assert!(!is_valid_key("Qm3vT8kLp2XcR7nW4yZa9!"));
        assert!(!is_valid_key("Qm3vT8kLp2XcR7nW4yZa9="));
        assert!(is_valid_revision("Vx3q9k7DfPz2Lm8RtY4wAb"));
        assert!(!is_valid_revision("Vx3q9k7DfPz2Lm8RtY4wA+"));
    }

    #[test]
    fn validates_names_enums_and_error_names() {
        assert!(is_valid_name("a"));
        assert!(is_valid_name("spawn"));
        assert!(is_valid_name("run-step-2"));
        assert!(is_valid_name(&"a".repeat(32)));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name(&"a".repeat(33)));
        assert!(!is_valid_name("1abc"));
        assert!(!is_valid_name("-abc"));
        assert!(!is_valid_name("Spawn"));
        assert!(!is_valid_name("a_b"));

        assert!(is_valid_enum_value("worker"));
        assert!(is_valid_enum_value("0"));
        assert!(is_valid_enum_value("v1.2_beta-3"));
        assert!(is_valid_enum_value(&"a".repeat(32)));
        assert!(!is_valid_enum_value(""));
        assert!(!is_valid_enum_value(&"a".repeat(33)));
        assert!(!is_valid_enum_value(".hidden"));
        assert!(!is_valid_enum_value("_hidden"));
        assert!(!is_valid_enum_value("-dash"));
        assert!(!is_valid_enum_value("Worker"));

        assert!(is_valid_error_name("no_such_agent"));
        assert!(is_valid_error_name("a"));
        assert!(is_valid_error_name(&"a".repeat(32)));
        assert!(!is_valid_error_name(""));
        assert!(!is_valid_error_name(&"a".repeat(33)));
        assert!(!is_valid_error_name("err1"));
        assert!(!is_valid_error_name("no-such"));
        assert!(!is_valid_error_name("Err"));
    }

    #[test]
    fn parses_command_ref() {
        let r = CommandRef::parse("t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb").unwrap();
        assert_eq!(r.ting, "t-12345");
        assert_eq!(r.service, "iam-k2p9x");
        assert_eq!(r.command, "spawn");
        assert_eq!(r.revision, "Vx3q9k7DfPz2Lm8RtY4wAb");
        assert_eq!(
            r.to_string(),
            "t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb"
        );

        assert!(CommandRef::parse("t-12345/iam-k2p9x/spawn").is_err());
        assert!(CommandRef::parse("t-12345/iam-k2p9x/spawn@short").is_err());
        assert!(CommandRef::parse("bad/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb").is_err());
        assert!(CommandRef::parse("t-12345/bad/spawn@Vx3q9k7DfPz2Lm8RtY4wAb").is_err());
        assert!(CommandRef::parse("t-12345/iam-k2p9x/Spawn@Vx3q9k7DfPz2Lm8RtY4wAb").is_err());
        assert!(CommandRef::parse("t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb/extra").is_err());
    }

    #[test]
    fn truncates_utf8_summary_safely() {
        assert_eq!(
            summary_from_doc("First paragraph.\n\nSecond paragraph."),
            "First paragraph."
        );
        // 3-byte UTF-8 character '€' repeated 100 times (300 bytes) -> 85 * 3 = 255 bytes
        let euros = "€".repeat(100);
        let summary = summary_from_doc(&euros);
        assert_eq!(summary.len(), 255);
        assert_eq!(summary.chars().count(), 85);
    }
}
