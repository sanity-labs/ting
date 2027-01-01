//! Shared HTTP request/response wire types and pre-RPC WebSocket login frame.

use crate::WireError;
use crate::command::ParamSpec;
use crate::id::{CommandRef, is_valid_iam_id, is_valid_name};
use crate::json::{JsonParseError, parse_no_duplicate_keys, parse_slice_no_duplicate_keys};
use crate::rpc::RpcError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// One command entry in `GET /v1/tings/{ting}/commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListCommandItem {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub service: String,
    pub name: String,
    pub summary: String,
}

impl ListCommandItem {
    pub fn validate(&self) -> Result<(), WireError> {
        self.reference.validate()?;
        if !is_valid_iam_id(&self.service) || self.service != self.reference.service {
            return Err(WireError::InvalidReply(
                "List item service disagrees with ref".into(),
            ));
        }
        if !is_valid_name(&self.name) || self.name != self.reference.command {
            return Err(WireError::InvalidReply(
                "List item name disagrees with ref".into(),
            ));
        }
        if self.summary.len() > crate::MAX_SUMMARY_BYTES {
            return Err(WireError::InvalidReply(
                "List item summary exceeds 256 bytes".into(),
            ));
        }
        Ok(())
    }
}

/// Response body for `GET /v1/tings/{ting}/commands`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListCommandsResponse {
    pub commands: Vec<ListCommandItem>,
    pub next: Option<String>,
}

impl ListCommandsResponse {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.commands.len() > crate::MAX_LIST_COMMANDS {
            return Err(WireError::InvalidReply(
                "List response exceeds maximum command count".into(),
            ));
        }
        for item in &self.commands {
            item.validate()?;
        }
        Ok(())
    }
}

/// Response body for `GET /v1/tings/{ting}/commands/{service}/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelpCommandResponse {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub service: String,
    pub name: String,
    pub doc: String,
    pub params: Vec<ParamSpec>,
}

impl HelpCommandResponse {
    pub fn validate(&self) -> Result<(), WireError> {
        self.reference.validate()?;
        if !is_valid_iam_id(&self.service) || self.service != self.reference.service {
            return Err(WireError::InvalidReply(
                "Help response service disagrees with ref".into(),
            ));
        }
        if !is_valid_name(&self.name) || self.name != self.reference.command {
            return Err(WireError::InvalidReply(
                "Help response name disagrees with ref".into(),
            ));
        }
        if self.params.len() > crate::MAX_PARAMS {
            return Err(WireError::InvalidReply(
                "Help response exceeds maximum parameter count".into(),
            ));
        }
        for p in &self.params {
            p.validate()?;
        }
        Ok(())
    }
}

/// Request body for `POST /v1/tings/{ting}/commands`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvokeHttpRequest {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub args: Map<String, Value>,
}

/// Distinguishes `422 invalid_input` (envelope/ref/syntax) from `422 invalid_args`
/// (duplicate key inside `args`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvokeParseError {
    InvalidInput(String),
    InvalidArgs(String),
}

impl fmt::Display for InvokeParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(msg) | Self::InvalidArgs(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for InvokeParseError {}

impl InvokeHttpRequest {
    /// Parses `POST /v1/tings/{ting}/commands` bytes while detecting duplicate
    /// keys before `Value` collapses them and checking that `ref`'s ting matches `path_ting`.
    pub fn parse_for_ting(bytes: &[u8], path_ting: &str) -> Result<Self, InvokeParseError> {
        let value = parse_slice_no_duplicate_keys(bytes).map_err(|e| match e {
            JsonParseError::Syntax(msg) => {
                InvokeParseError::InvalidInput(format!("Invalid JSON: {msg}"))
            }
            JsonParseError::DuplicateKey { key, in_args: true } => {
                InvokeParseError::InvalidArgs(format!("Duplicate argument key '{key}'"))
            }
            JsonParseError::DuplicateKey {
                key,
                in_args: false,
            } => InvokeParseError::InvalidInput(format!("Duplicate JSON key '{key}'")),
        })?;
        let Some(obj) = value.as_object() else {
            return Err(InvokeParseError::InvalidInput(
                "Expected a JSON object".into(),
            ));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "ref" | "args") {
                return Err(InvokeParseError::InvalidInput(format!(
                    "Unknown field '{key}'"
                )));
            }
        }
        let Some(ref_str) = obj.get("ref").and_then(Value::as_str) else {
            return Err(InvokeParseError::InvalidInput(
                "Missing or non-string 'ref' field".into(),
            ));
        };
        let reference = CommandRef::parse(ref_str)
            .map_err(|e| InvokeParseError::InvalidInput(e.to_string()))?;
        if reference.ting != path_ting {
            return Err(InvokeParseError::InvalidInput(
                "Reference ting does not match request path".into(),
            ));
        }
        let Some(args) = obj.get("args").and_then(Value::as_object) else {
            return Err(InvokeParseError::InvalidInput(
                "Missing or non-object 'args' field".into(),
            ));
        };
        Ok(Self {
            reference,
            args: args.clone(),
        })
    }
}

/// Standard Ting HTTP error envelope (`{"error", "message"}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorEnvelope {
    pub error: String,
    pub message: String,
}

/// HTTP 502 `service_error` envelope preserving the service's JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceErrorEnvelope {
    pub error: String,
    pub message: String,
    pub service: RpcError,
}

impl ServiceErrorEnvelope {
    pub fn from_rpc_error(service: RpcError) -> Self {
        Self {
            error: "service_error".into(),
            message: "The service refused the call".into(),
            service,
        }
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if self.error != "service_error" {
            return Err(WireError::InvalidReply(format!(
                "Expected error 'service_error', got '{}'",
                self.error
            )));
        }
        self.service.validate()
    }
}

/// Pre-RPC WebSocket login frame accepted within 5 s on an unauthenticated `GET /v1/service` upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginFrame {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default)]
    pub proof: BTreeMap<String, String>,
}

impl LoginFrame {
    /// Allowed proof header keys matching `server/src/live.rs`.
    pub const ALLOWED_PROOF_HEADERS: &'static [&'static str] = &[
        "signature",
        "signature-input",
        "content-digest",
        "x-ting-keys",
    ];

    pub fn parse_frame(raw: &str) -> Result<Self, WireError> {
        if raw.len() > crate::MAX_FRAME_BYTES {
            return Err(WireError::FrameTooLarge {
                len: raw.len(),
                max: crate::MAX_FRAME_BYTES,
            });
        }
        let val = parse_no_duplicate_keys(raw)?;
        let login: Self =
            serde_json::from_value(val).map_err(|e| WireError::InvalidRequest(e.to_string()))?;
        login.validate()?;
        Ok(login)
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if self.token.is_empty() {
            return Err(WireError::InvalidRequest(
                "Login token must not be empty".into(),
            ));
        }
        for key in self.proof.keys() {
            if !Self::ALLOWED_PROOF_HEADERS.contains(&key.as_str()) {
                return Err(WireError::InvalidRequest(format!(
                    "Disallowed proof header '{key}' in login frame"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_top_level_and_args_duplicate_keys() {
        let dup_args = br#"{"ref":"t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb","args":{"name":"nova","name":"vega"}}"#;
        assert!(matches!(
            InvokeHttpRequest::parse_for_ting(dup_args, "t-12345"),
            Err(InvokeParseError::InvalidArgs(_))
        ));

        let dup_top = br#"{"ref":"t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb","ref":"t-12345/iam-k2p9x/status@Vx3q9k7DfPz2Lm8RtY4wAb","args":{}}"#;
        assert!(matches!(
            InvokeHttpRequest::parse_for_ting(dup_top, "t-12345"),
            Err(InvokeParseError::InvalidInput(_))
        ));

        let mismatch = br#"{"ref":"t-99999/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb","args":{}}"#;
        assert!(matches!(
            InvokeHttpRequest::parse_for_ting(mismatch, "t-12345"),
            Err(InvokeParseError::InvalidInput(_))
        ));
    }

    #[test]
    fn validates_login_frame() {
        let ok = r#"{"token":"tok-0123456789abcdef.secret","identity":"svc:1","proof":{"x-ting-keys":"a b","content-digest":"sha-256=:x:","signature-input":"ting=(...)","signature":"ting=:x:"}}"#;
        LoginFrame::parse_frame(ok).unwrap();

        let bad_hdr =
            r#"{"token":"tok-0123456789abcdef.secret","proof":{"authorization":"Bearer x"}}"#;
        assert!(LoginFrame::parse_frame(bad_hdr).is_err());

        let unknown = r#"{"token":"tok-0123456789abcdef.secret","extra":true}"#;
        assert!(LoginFrame::parse_frame(unknown).is_err());
    }
}
