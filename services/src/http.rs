//! Shared HTTP request/response wire types and pre-RPC WebSocket login frame.

use crate::command::ParamSpec;
use crate::id::{CommandRef, is_valid_iam_id, is_valid_name};
use crate::json::{JsonParseError, parse_no_duplicate_keys, parse_slice_no_duplicate_keys};
use crate::rpc::RpcError;
use crate::{WireError, obj};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// One command entry in `GET /v1/tings/{ting}/commands`.
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListCommandItem {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub service: String,
    pub name: String,
    pub summary: String,
}

impl<'de> Deserialize<'de> for ListCommandItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let ref_str = obj::take_string(&mut map, "ref").map_err(de::Error::custom)?;
        let reference = CommandRef::parse(&ref_str).map_err(de::Error::custom)?;
        let service = obj::take_string(&mut map, "service").map_err(de::Error::custom)?;
        let name = obj::take_string(&mut map, "name").map_err(de::Error::custom)?;
        let summary = obj::take_string(&mut map, "summary").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self {
            reference,
            service,
            name,
            summary,
        })
    }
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
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListCommandsResponse {
    pub commands: Vec<ListCommandItem>,
    pub next: Option<String>,
}

impl<'de> Deserialize<'de> for ListCommandsResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let raw_cmds = obj::take_array(&mut map, "commands").map_err(de::Error::custom)?;
        let next = obj::take_nullable_string(&mut map, "next").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        let mut commands = Vec::with_capacity(raw_cmds.len());
        for item in raw_cmds {
            let cmd: ListCommandItem = serde_json::from_value(item).map_err(de::Error::custom)?;
            commands.push(cmd);
        }
        Ok(Self { commands, next })
    }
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
        let encoded =
            serde_json::to_vec(self).map_err(|e| WireError::InvalidJson(e.to_string()))?;
        if encoded.len() > crate::MAX_LIST_BYTES {
            return Err(WireError::InvalidReply(format!(
                "List response size {} bytes exceeds {} byte limit",
                encoded.len(),
                crate::MAX_LIST_BYTES
            )));
        }
        Ok(())
    }
}

/// Response body for `GET /v1/tings/{ting}/commands/{service}/{name}`.
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HelpCommandResponse {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub service: String,
    pub name: String,
    pub doc: String,
    pub params: Vec<ParamSpec>,
}

impl<'de> Deserialize<'de> for HelpCommandResponse {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let ref_str = obj::take_string(&mut map, "ref").map_err(de::Error::custom)?;
        let reference = CommandRef::parse(&ref_str).map_err(de::Error::custom)?;
        let service = obj::take_string(&mut map, "service").map_err(de::Error::custom)?;
        let name = obj::take_string(&mut map, "name").map_err(de::Error::custom)?;
        let doc = obj::take_string(&mut map, "doc").map_err(de::Error::custom)?;
        let raw_params = obj::take_array(&mut map, "params").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        let mut params = Vec::with_capacity(raw_params.len());
        for item in raw_params {
            let p: ParamSpec = serde_json::from_value(item).map_err(de::Error::custom)?;
            params.push(p);
        }
        Ok(Self {
            reference,
            service,
            name,
            doc,
            params,
        })
    }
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
        let mut seen = BTreeSet::new();
        for p in &self.params {
            p.validate()?;
            if !seen.insert(p.name.as_str()) {
                return Err(WireError::InvalidReply(format!(
                    "Duplicate parameter name '{}' in help response",
                    p.name
                )));
            }
        }
        Ok(())
    }
}

/// Request body for `POST /v1/tings/{ting}/commands`.
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InvokeHttpRequest {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    pub args: Map<String, Value>,
}

impl<'de> Deserialize<'de> for InvokeHttpRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let ref_str = obj::take_string(&mut map, "ref").map_err(de::Error::custom)?;
        let reference = CommandRef::parse(&ref_str).map_err(de::Error::custom)?;
        let args = obj::take_object(&mut map, "args").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self { reference, args })
    }
}

/// Distinguishes `422 invalid_input` (envelope/ref/syntax) from `422 invalid_args`
/// (duplicate key or unsafe number inside `args`).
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
    /// keys and unsafe integer tokens before `Value` conversion and checking that
    /// `ref`'s ting matches `path_ting`.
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
            JsonParseError::UnsafeNumber {
                token,
                in_args: true,
            } => InvokeParseError::InvalidArgs(format!(
                "Argument number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
            )),
            JsonParseError::UnsafeNumber {
                token,
                in_args: false,
            } => InvokeParseError::InvalidInput(format!(
                "JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
            )),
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
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorEnvelope {
    pub error: String,
    pub message: String,
}

impl<'de> Deserialize<'de> for ErrorEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let error = obj::take_string(&mut map, "error").map_err(de::Error::custom)?;
        let message = obj::take_string(&mut map, "message").map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self { error, message })
    }
}

/// HTTP 502 `service_error` envelope preserving the service's JSON-RPC error object.
/// Strictly deserializes from a JSON object only.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ServiceErrorEnvelope {
    pub error: String,
    pub message: String,
    pub service: RpcError,
}

impl<'de> Deserialize<'de> for ServiceErrorEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let error = obj::take_string(&mut map, "error").map_err(de::Error::custom)?;
        let message = obj::take_string(&mut map, "message").map_err(de::Error::custom)?;
        let service_val = map
            .remove("service")
            .ok_or_else(|| de::Error::custom("missing required field 'service'"))?;
        let service: RpcError = serde_json::from_value(service_val).map_err(de::Error::custom)?;
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self {
            error,
            message,
            service,
        })
    }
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
/// Strictly deserializes from a JSON object only (rejects positional arrays).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoginFrame {
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default)]
    pub proof: BTreeMap<String, String>,
}

impl<'de> Deserialize<'de> for LoginFrame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = obj::expect_object(deserializer)?;
        let token = obj::take_string(&mut map, "token").map_err(de::Error::custom)?;
        let identity = obj::take_opt_string(&mut map, "identity").map_err(de::Error::custom)?;
        let proof = match map.remove("proof") {
            None => BTreeMap::new(),
            Some(Value::Object(pm)) => {
                let mut out = BTreeMap::new();
                for (k, v) in pm {
                    let Value::String(s) = v else {
                        return Err(de::Error::custom(format!(
                            "proof header '{k}' must be a string"
                        )));
                    };
                    out.insert(k, s);
                }
                out
            }
            Some(_) => return Err(de::Error::custom("field 'proof' must be a JSON object")),
        };
        obj::finish(&map).map_err(de::Error::custom)?;
        Ok(Self {
            token,
            identity,
            proof,
        })
    }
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
    use crate::command::ParamType;

    #[test]
    fn distinguishes_top_level_and_args_duplicate_keys_and_unsafe_integers() {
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

        // Beyond-machine-range integer args in HTTP request rejected as InvalidArgs (422 invalid_args)
        for bad in [
            "9007199254740992",
            "9007199254740993",
            "18446744073709551616",
            "18446744073709551617",
            "-9223372036854775809",
        ] {
            let body = format!(
                r#"{{"ref":"t-12345/iam-k2p9x/scale@Vx3q9k7DfPz2Lm8RtY4wAb","args":{{"count":{bad}}}}}"#
            );
            assert!(
                matches!(
                    InvokeHttpRequest::parse_for_ting(body.as_bytes(), "t-12345"),
                    Err(InvokeParseError::InvalidArgs(_))
                ),
                "expected InvalidArgs for {bad}"
            );
        }

        // Exact safe boundaries accepted
        for ok in ["9007199254740991", "-9007199254740991"] {
            let body = format!(
                r#"{{"ref":"t-12345/iam-k2p9x/scale@Vx3q9k7DfPz2Lm8RtY4wAb","args":{{"count":{ok}}}}}"#
            );
            InvokeHttpRequest::parse_for_ting(body.as_bytes(), "t-12345").unwrap();
        }
    }

    #[test]
    fn validates_login_frame_and_rejects_positional_arrays() {
        let ok = r#"{"token":"tok-0123456789abcdef.secret","identity":"svc:1","proof":{"x-ting-keys":"a b","content-digest":"sha-256=:x:","signature-input":"ting=(...)","signature":"ting=:x:"}}"#;
        LoginFrame::parse_frame(ok).unwrap();

        let bad_hdr =
            r#"{"token":"tok-0123456789abcdef.secret","proof":{"authorization":"Bearer x"}}"#;
        assert!(LoginFrame::parse_frame(bad_hdr).is_err());

        let unknown = r#"{"token":"tok-0123456789abcdef.secret","extra":true}"#;
        assert!(LoginFrame::parse_frame(unknown).is_err());

        // Positional arrays rejected for LoginFrame and HTTP envelopes
        assert!(LoginFrame::parse_frame(r#"["tok-0123456789abcdef.secret","svc:1",{}]"#).is_err());
        assert!(serde_json::from_str::<ErrorEnvelope>(r#"["forbidden","no"]"#).is_err());
        assert!(
            serde_json::from_str::<ServiceErrorEnvelope>(
                r#"["service_error","msg",[1001,"x",{"name":"claims_unavailable"}]]"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<ListCommandsResponse>(r#"[[],null]"#).is_err());
    }

    #[test]
    fn enforces_list_64kib_cap_and_help_duplicate_params() {
        let huge_cursor = "c".repeat(crate::MAX_LIST_BYTES + 1);
        let resp = ListCommandsResponse {
            commands: vec![],
            next: Some(huge_cursor),
        };
        assert!(resp.validate().is_err());

        let dup_help = HelpCommandResponse {
            reference: CommandRef::parse("t-12345/iam-k2p9x/spawn@Vx3q9k7DfPz2Lm8RtY4wAb").unwrap(),
            service: "iam-k2p9x".into(),
            name: "spawn".into(),
            doc: "Start an agent.".into(),
            params: vec![
                ParamSpec {
                    name: "name".into(),
                    param_type: ParamType::Text,
                    required: true,
                    values: None,
                    doc: None,
                },
                ParamSpec {
                    name: "name".into(),
                    param_type: ParamType::Text,
                    required: false,
                    values: None,
                    doc: None,
                },
            ],
        };
        assert!(dup_help.validate().is_err());
    }
}
