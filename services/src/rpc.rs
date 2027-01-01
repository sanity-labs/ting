//! JSON-RPC 2.0 wire types, error codes, result states, and per-direction monotone ID tracking.

use crate::command::{DeclareParams, DeclareResult};
use crate::id::{
    is_valid_error_name, is_valid_iam_id, is_valid_key, is_valid_name, is_valid_revision,
    is_valid_ting_id,
};
use crate::json::{is_rfc8785_safe_number, parse_no_duplicate_keys};
use crate::{
    ERR_CLAIMS_FULL, ERR_CLAIMS_UNAVAILABLE, ERR_KEY_REUSED, MAX_FRAME_BYTES, RPC_INVALID_PARAMS,
    RPC_INVALID_REQUEST, RPC_METHOD_NOT_FOUND, RPC_PARSE_ERROR, SERVICE_ERROR_MAX,
    SERVICE_ERROR_MIN, WireError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Tracks strictly increasing integer JSON-RPC IDs for one direction on a connection.
#[derive(Debug, Default, Clone)]
pub struct RpcIdTracker {
    last: Option<u64>,
}

impl RpcIdTracker {
    pub fn new() -> Self {
        Self { last: None }
    }

    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// Validates that `id` is strictly greater than any previously observed ID
    /// in this direction, then records it.
    pub fn observe(&mut self, id: u64) -> Result<(), WireError> {
        if let Some(prev) = self.last
            && id <= prev
        {
            return Err(WireError::NonMonotoneId {
                previous: prev,
                received: id,
            });
        }
        self.last = Some(id);
        Ok(())
    }
}

/// Independent monotone ID trackers for both directions on one service socket.
#[derive(Debug, Default, Clone)]
pub struct DirectionIdTrackers {
    pub service_to_ting: RpcIdTracker,
    pub ting_to_service: RpcIdTracker,
}

/// Parameters for `invoke` (`ting -> service`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InvokeParams {
    pub ting: String,
    pub caller: String,
    pub key: String,
    pub command: String,
    pub revision: String,
    pub args: Map<String, Value>,
}

impl InvokeParams {
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_ting_id(&self.ting) {
            return Err(WireError::InvalidParams(format!(
                "Invalid ting ID '{}'",
                self.ting
            )));
        }
        if !is_valid_iam_id(&self.caller) {
            return Err(WireError::InvalidParams(format!(
                "Invalid caller IAM '{}'",
                self.caller
            )));
        }
        if !is_valid_key(&self.key) {
            return Err(WireError::InvalidParams(format!(
                "Invalid key '{}'",
                self.key
            )));
        }
        if !is_valid_name(&self.command) {
            return Err(WireError::InvalidParams(format!(
                "Invalid command name '{}'",
                self.command
            )));
        }
        if !is_valid_revision(&self.revision) {
            return Err(WireError::InvalidParams(format!(
                "Invalid revision '{}'",
                self.revision
            )));
        }
        for (k, v) in &self.args {
            if !is_valid_name(k) {
                return Err(WireError::InvalidArgs(format!(
                    "Invalid argument name '{k}'"
                )));
            }
            match v {
                Value::String(_) | Value::Bool(_) => {}
                Value::Number(n) => {
                    if !is_rfc8785_safe_number(n) {
                        return Err(WireError::InvalidArgs(format!(
                            "Argument '{k}' must be an RFC 8785-representable JSON number"
                        )));
                    }
                }
                Value::Null | Value::Array(_) | Value::Object(_) => {
                    return Err(WireError::InvalidArgs(format!(
                        "Argument '{k}' must be a flat text, number, or flag value"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Parameters for `lookup` (`ting -> service`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookupParams {
    pub ting: String,
    pub caller: String,
    pub key: String,
}

impl LookupParams {
    pub fn validate(&self) -> Result<(), WireError> {
        if !is_valid_ting_id(&self.ting) {
            return Err(WireError::InvalidParams(format!(
                "Invalid ting ID '{}'",
                self.ting
            )));
        }
        if !is_valid_iam_id(&self.caller) {
            return Err(WireError::InvalidParams(format!(
                "Invalid caller IAM '{}'",
                self.caller
            )));
        }
        if !is_valid_key(&self.key) {
            return Err(WireError::InvalidParams(format!(
                "Invalid key '{}'",
                self.key
            )));
        }
        Ok(())
    }
}

/// Result returned by `invoke` (and as HTTP 200 body for `POST /v1/tings/{ting}/commands`).
/// Note: `none` is NOT a valid call result state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum CallResult {
    Accepted {
        command: String,
        text: String,
    },
    Started {
        command: String,
    },
    Done {
        command: String,
        text: String,
    },
    Failed {
        command: String,
        step: String,
        text: String,
    },
    Stranded {
        command: String,
    },
}

fn take_exact_string(map: &mut Map<String, Value>, field: &str) -> Result<String, String> {
    match map.remove(field) {
        Some(Value::String(s)) => Ok(s),
        Some(_) => Err(format!("field '{field}' must be a string")),
        None => Err(format!("missing required field '{field}'")),
    }
}

fn ensure_no_extra_fields(map: &Map<String, Value>) -> Result<(), String> {
    if let Some(extra) = map.keys().next() {
        return Err(format!("unknown field '{extra}'"));
    }
    Ok(())
}

impl<'de> Deserialize<'de> for CallResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let state = take_exact_string(&mut map, "state").map_err(serde::de::Error::custom)?;
        let res = match state.as_str() {
            "accepted" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                let text = take_exact_string(&mut map, "text").map_err(serde::de::Error::custom)?;
                Self::Accepted { command, text }
            }
            "started" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                Self::Started { command }
            }
            "done" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                let text = take_exact_string(&mut map, "text").map_err(serde::de::Error::custom)?;
                Self::Done { command, text }
            }
            "failed" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                let step = take_exact_string(&mut map, "step").map_err(serde::de::Error::custom)?;
                let text = take_exact_string(&mut map, "text").map_err(serde::de::Error::custom)?;
                Self::Failed {
                    command,
                    step,
                    text,
                }
            }
            "stranded" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                Self::Stranded { command }
            }
            other => {
                return Err(serde::de::Error::custom(format!(
                    "invalid call result state '{other}'"
                )));
            }
        };
        ensure_no_extra_fields(&map).map_err(serde::de::Error::custom)?;
        Ok(res)
    }
}

impl CallResult {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Accepted { .. } => "accepted",
            Self::Started { .. } => "started",
            Self::Done { .. } => "done",
            Self::Failed { .. } => "failed",
            Self::Stranded { .. } => "stranded",
        }
    }

    pub fn command(&self) -> &str {
        match self {
            Self::Accepted { command, .. }
            | Self::Started { command }
            | Self::Done { command, .. }
            | Self::Failed { command, .. }
            | Self::Stranded { command } => command,
        }
    }

    /// Validates command name, required fields (non-blank `step` on `failed`),
    /// and that `command` matches the invoked command.
    pub fn validate_for_command(&self, expected_command: &str) -> Result<(), WireError> {
        let cmd = self.command();
        if !is_valid_name(cmd) {
            return Err(WireError::InvalidReply(format!(
                "Invalid command name '{cmd}' in call result"
            )));
        }
        if cmd != expected_command {
            return Err(WireError::InvalidReply(format!(
                "Call result command '{cmd}' does not match invoked command '{expected_command}'"
            )));
        }
        if let Self::Failed { step, .. } = self
            && step.trim().is_empty()
        {
            return Err(WireError::InvalidReply(
                "Failed call result requires a non-empty step".into(),
            ));
        }
        Ok(())
    }
}

/// Result returned by `lookup` (and as HTTP 200 body for `GET /v1/tings/{ting}/services/{iam}/calls/{key}`).
/// Note: `accepted` is NOT a valid lookup result state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum LookupResult {
    Started {
        command: String,
    },
    Done {
        command: String,
        text: String,
    },
    Failed {
        command: String,
        step: String,
        text: String,
    },
    Stranded {
        command: String,
    },
    None,
}

impl<'de> Deserialize<'de> for LookupResult {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let state = take_exact_string(&mut map, "state").map_err(serde::de::Error::custom)?;
        let res = match state.as_str() {
            "started" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                Self::Started { command }
            }
            "done" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                let text = take_exact_string(&mut map, "text").map_err(serde::de::Error::custom)?;
                Self::Done { command, text }
            }
            "failed" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                let step = take_exact_string(&mut map, "step").map_err(serde::de::Error::custom)?;
                let text = take_exact_string(&mut map, "text").map_err(serde::de::Error::custom)?;
                Self::Failed {
                    command,
                    step,
                    text,
                }
            }
            "stranded" => {
                let command =
                    take_exact_string(&mut map, "command").map_err(serde::de::Error::custom)?;
                Self::Stranded { command }
            }
            "none" => Self::None,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "invalid lookup result state '{other}'"
                )));
            }
        };
        ensure_no_extra_fields(&map).map_err(serde::de::Error::custom)?;
        Ok(res)
    }
}

impl LookupResult {
    pub fn state(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::Done { .. } => "done",
            Self::Failed { .. } => "failed",
            Self::Stranded { .. } => "stranded",
            Self::None => "none",
        }
    }

    pub fn command(&self) -> Option<&str> {
        match self {
            Self::Started { command }
            | Self::Done { command, .. }
            | Self::Failed { command, .. }
            | Self::Stranded { command } => Some(command),
            Self::None => None,
        }
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if let Some(cmd) = self.command()
            && !is_valid_name(cmd)
        {
            return Err(WireError::InvalidReply(format!(
                "Invalid command name '{cmd}' in lookup result"
            )));
        }
        if let Self::Failed { step, .. } = self
            && step.trim().is_empty()
        {
            return Err(WireError::InvalidReply(
                "Failed lookup result requires a non-empty step".into(),
            ));
        }
        Ok(())
    }
}

/// JSON-RPC 2.0 error object (`{code, message, data?}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn standard(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn named(code: i64, name: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: Some(serde_json::json!({ "name": name })),
        }
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if self.message.is_empty() {
            return Err(WireError::InvalidReply(
                "JSON-RPC error message must not be empty".into(),
            ));
        }
        let expected_name: Option<&str> = match self.code {
            RPC_PARSE_ERROR | RPC_INVALID_REQUEST | RPC_METHOD_NOT_FOUND | RPC_INVALID_PARAMS => {
                return Ok(());
            }
            ERR_CLAIMS_UNAVAILABLE => Some("claims_unavailable"),
            ERR_KEY_REUSED => Some("key_reused"),
            ERR_CLAIMS_FULL => Some("claims_full"),
            c if (SERVICE_ERROR_MIN..=SERVICE_ERROR_MAX).contains(&c) => None,
            other => {
                return Err(WireError::InvalidReply(format!(
                    "Disallowed JSON-RPC error code {other}"
                )));
            }
        };
        let Some(data) = self.data.as_ref().and_then(Value::as_object) else {
            return Err(WireError::InvalidReply(format!(
                "JSON-RPC error code {} requires a data object with 'name'",
                self.code
            )));
        };
        let Some(name) = data.get("name").and_then(Value::as_str) else {
            return Err(WireError::InvalidReply(format!(
                "JSON-RPC error code {} requires string data.name",
                self.code
            )));
        };
        if let Some(expected) = expected_name {
            if name != expected {
                return Err(WireError::InvalidReply(format!(
                    "JSON-RPC error code {} requires data.name '{expected}', got '{name}'",
                    self.code
                )));
            }
        } else if !is_valid_error_name(name) {
            return Err(WireError::InvalidReply(format!(
                "Invalid service error name '{name}' for code {}",
                self.code
            )));
        }
        Ok(())
    }
}

/// Typed JSON-RPC 2.0 request on `/v1/service`.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcRequest {
    Declare { id: u64, params: DeclareParams },
    Invoke { id: u64, params: InvokeParams },
    Lookup { id: u64, params: LookupParams },
}

#[derive(Serialize)]
struct RawRequest<'a, P: Serialize> {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    params: &'a P,
}

impl RpcRequest {
    pub fn id(&self) -> u64 {
        match self {
            Self::Declare { id, .. } | Self::Invoke { id, .. } | Self::Lookup { id, .. } => *id,
        }
    }

    pub fn method(&self) -> &'static str {
        match self {
            Self::Declare { .. } => "declare",
            Self::Invoke { .. } => "invoke",
            Self::Lookup { .. } => "lookup",
        }
    }

    /// Parses and validates a raw JSON-RPC 2.0 request text frame.
    /// Enforces `<= MAX_FRAME_BYTES`, no duplicate JSON keys, `"jsonrpc": "2.0"`,
    /// integer `id`, exact allowed envelope keys, and method parameter validation.
    pub fn parse_frame(raw: &str) -> Result<Self, WireError> {
        check_frame_len(raw.len())?;
        let val = parse_no_duplicate_keys(raw)?;
        let Some(obj) = val.as_object() else {
            return Err(WireError::InvalidRequest(
                "JSON-RPC frame must be a JSON object".into(),
            ));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params") {
                return Err(WireError::InvalidRequest(format!(
                    "Unknown JSON-RPC request field '{key}'"
                )));
            }
        }
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(WireError::InvalidRequest(
                "JSON-RPC field 'jsonrpc' must be \"2.0\"".into(),
            ));
        }
        let id = parse_strict_u64(obj.get("id"))
            .ok_or_else(|| WireError::InvalidRequest("JSON-RPC 'id' must be an integer".into()))?;
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Err(WireError::InvalidRequest(
                "JSON-RPC 'method' must be a string".into(),
            ));
        };
        let Some(params_val) = obj.get("params") else {
            return Err(WireError::InvalidParams(
                "JSON-RPC request missing 'params'".into(),
            ));
        };
        match method {
            "declare" => {
                let params: DeclareParams = serde_json::from_value(params_val.clone())
                    .map_err(|e| WireError::InvalidParams(e.to_string()))?;
                params.validate()?;
                Ok(Self::Declare { id, params })
            }
            "invoke" => {
                let params: InvokeParams = serde_json::from_value(params_val.clone())
                    .map_err(|e| WireError::InvalidParams(e.to_string()))?;
                params.validate()?;
                Ok(Self::Invoke { id, params })
            }
            "lookup" => {
                let params: LookupParams = serde_json::from_value(params_val.clone())
                    .map_err(|e| WireError::InvalidParams(e.to_string()))?;
                params.validate()?;
                Ok(Self::Lookup { id, params })
            }
            other => Err(WireError::UnknownMethod(other.to_owned())),
        }
    }

    /// Serializes the request as JSON-RPC 2.0 text and checks `<= MAX_FRAME_BYTES`.
    pub fn to_frame(&self) -> Result<String, WireError> {
        match self {
            Self::Declare { id, params } => encode_checked_frame(&RawRequest {
                jsonrpc: "2.0",
                id: *id,
                method: "declare",
                params,
            }),
            Self::Invoke { id, params } => encode_checked_frame(&RawRequest {
                jsonrpc: "2.0",
                id: *id,
                method: "invoke",
                params,
            }),
            Self::Lookup { id, params } => encode_checked_frame(&RawRequest {
                jsonrpc: "2.0",
                id: *id,
                method: "lookup",
                params,
            }),
        }
    }
}

/// Parsed JSON-RPC 2.0 response envelope before method-specific result typing.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcResponse {
    Result { id: u64, result: Value },
    Error { id: Option<u64>, error: RpcError },
}

#[derive(Serialize)]
struct RawResultResponse<'a, R: Serialize> {
    jsonrpc: &'static str,
    id: u64,
    result: &'a R,
}

#[derive(Serialize)]
struct RawErrorResponse<'a> {
    jsonrpc: &'static str,
    id: Option<u64>,
    error: &'a RpcError,
}

impl RpcResponse {
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::Result { id, .. } => Some(*id),
            Self::Error { id, .. } => *id,
        }
    }

    /// Parses and validates the JSON-RPC 2.0 response envelope, enforcing
    /// `<= MAX_FRAME_BYTES`, no duplicate JSON keys, `"jsonrpc": "2.0"`,
    /// integer `id` (`null` allowed only on `-32700` / `-32600` errors),
    /// XOR `result` vs `error`, and error code/name validation.
    pub fn parse_frame(raw: &str) -> Result<Self, WireError> {
        check_frame_len(raw.len())?;
        let val = parse_no_duplicate_keys(raw)?;
        let Some(obj) = val.as_object() else {
            return Err(WireError::InvalidReply(
                "JSON-RPC response must be a JSON object".into(),
            ));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "jsonrpc" | "id" | "result" | "error") {
                return Err(WireError::InvalidReply(format!(
                    "Unknown JSON-RPC response field '{key}'"
                )));
            }
        }
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(WireError::InvalidReply(
                "JSON-RPC field 'jsonrpc' must be \"2.0\"".into(),
            ));
        }
        let has_result = obj.contains_key("result");
        let has_error = obj.contains_key("error");
        if has_result == has_error {
            return Err(WireError::InvalidReply(
                "JSON-RPC response must contain exactly one of 'result' or 'error'".into(),
            ));
        }
        let id_val = obj.get("id");
        if has_result {
            let id = parse_strict_u64(id_val).ok_or_else(|| {
                WireError::InvalidReply("JSON-RPC result response requires integer 'id'".into())
            })?;
            let result = obj["result"].clone();
            Ok(Self::Result { id, result })
        } else {
            let error: RpcError = serde_json::from_value(obj["error"].clone())
                .map_err(|e| WireError::InvalidReply(format!("Invalid JSON-RPC error: {e}")))?;
            error.validate()?;
            let id = match id_val {
                Some(Value::Null)
                    if matches!(error.code, RPC_PARSE_ERROR | RPC_INVALID_REQUEST) =>
                {
                    None
                }
                other => Some(parse_strict_u64(other).ok_or_else(|| {
                    WireError::InvalidReply("JSON-RPC error response requires integer 'id'".into())
                })?),
            };
            Ok(Self::Error { id, error })
        }
    }

    /// Parses a response to `declare` and validates `DeclareResult` or `RpcError`.
    pub fn parse_declare(
        raw: &str,
    ) -> Result<(Option<u64>, Result<DeclareResult, RpcError>), WireError> {
        match Self::parse_frame(raw)? {
            Self::Result { id, result } => {
                let res: DeclareResult = serde_json::from_value(result)
                    .map_err(|e| WireError::InvalidReply(e.to_string()))?;
                res.validate()?;
                Ok((Some(id), Ok(res)))
            }
            Self::Error { id, error } => Ok((id, Err(error))),
        }
    }

    /// Parses a response to `invoke` and validates `CallResult` against `expected_command`
    /// or `RpcError`.
    pub fn parse_invoke(
        raw: &str,
        expected_command: &str,
    ) -> Result<(Option<u64>, Result<CallResult, RpcError>), WireError> {
        match Self::parse_frame(raw)? {
            Self::Result { id, result } => {
                let res: CallResult = serde_json::from_value(result)
                    .map_err(|e| WireError::InvalidReply(e.to_string()))?;
                res.validate_for_command(expected_command)?;
                Ok((Some(id), Ok(res)))
            }
            Self::Error { id, error } => Ok((id, Err(error))),
        }
    }

    /// Parses a response to `lookup` and validates `LookupResult` or `RpcError`.
    pub fn parse_lookup(
        raw: &str,
    ) -> Result<(Option<u64>, Result<LookupResult, RpcError>), WireError> {
        match Self::parse_frame(raw)? {
            Self::Result { id, result } => {
                let res: LookupResult = serde_json::from_value(result)
                    .map_err(|e| WireError::InvalidReply(e.to_string()))?;
                res.validate()?;
                Ok((Some(id), Ok(res)))
            }
            Self::Error { id, error } => Ok((id, Err(error))),
        }
    }

    pub fn encode_result<R: Serialize>(id: u64, result: &R) -> Result<String, WireError> {
        encode_checked_frame(&RawResultResponse {
            jsonrpc: "2.0",
            id,
            result,
        })
    }

    pub fn encode_error(id: Option<u64>, error: &RpcError) -> Result<String, WireError> {
        encode_checked_frame(&RawErrorResponse {
            jsonrpc: "2.0",
            id,
            error,
        })
    }
}

fn check_frame_len(len: usize) -> Result<(), WireError> {
    if len > MAX_FRAME_BYTES {
        return Err(WireError::FrameTooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }
    Ok(())
}

/// Strictly extracts an integer JSON-RPC ID (`u64`); rejects floats (like `1.0`),
/// negative numbers, strings, booleans, and null.
fn parse_strict_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
}

/// Serializes `frame` to JSON text and enforces the 128 KiB frame cap.
pub fn encode_checked_frame<T: Serialize>(frame: &T) -> Result<String, WireError> {
    let text = serde_json::to_string(frame).map_err(|e| WireError::InvalidJson(e.to_string()))?;
    check_frame_len(text.len())?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_monotone_per_direction_ids() {
        let mut t = DirectionIdTrackers::default();
        t.service_to_ting.observe(1).unwrap();
        t.service_to_ting.observe(2).unwrap();
        // Independent sequence in the other direction may start at 1
        t.ting_to_service.observe(1).unwrap();
        t.ting_to_service.observe(17).unwrap();

        // Reuse or backwards ID fails
        assert!(matches!(
            t.service_to_ting.observe(2),
            Err(WireError::NonMonotoneId {
                previous: 2,
                received: 2
            })
        ));
        assert!(matches!(
            t.ting_to_service.observe(16),
            Err(WireError::NonMonotoneId {
                previous: 17,
                received: 16
            })
        ));
    }

    #[test]
    fn rejects_non_integer_ids_and_error_codes() {
        assert!(
            RpcRequest::parse_frame(
                r#"{"jsonrpc":"2.0","id":"1","method":"declare","params":{"commands":[]}}"#
            )
            .is_err()
        );
        assert!(
            RpcRequest::parse_frame(
                r#"{"jsonrpc":"2.0","id":1.0,"method":"declare","params":{"commands":[]}}"#
            )
            .is_err()
        );
        assert!(
            RpcRequest::parse_frame(
                r#"{"jsonrpc":"2.0","id":-1,"method":"declare","params":{"commands":[]}}"#
            )
            .is_err()
        );

        // Float error code rejected
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":1002.0,"message":"x","data":{"name":"key_reused"}}}"#).is_err());
        // String error code rejected
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":"1002","message":"x","data":{"name":"key_reused"}}}"#).is_err());
        // Out-of-range code rejected
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":1004,"message":"x","data":{"name":"other"}}}"#).is_err());
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":3000,"message":"x","data":{"name":"other"}}}"#).is_err());
        // Mismatched protocol error name rejected
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":1002,"message":"x","data":{"name":"wrong"}}}"#).is_err());
        // Missing data.name on 2001 rejected
        assert!(
            RpcResponse::parse_frame(
                r#"{"jsonrpc":"2.0","id":1,"error":{"code":2001,"message":"x"}}"#
            )
            .is_err()
        );
        // Bad data.name pattern on 2001 rejected
        assert!(RpcResponse::parse_frame(r#"{"jsonrpc":"2.0","id":1,"error":{"code":2001,"message":"x","data":{"name":"Bad-Name"}}}"#).is_err());
    }

    #[test]
    fn enforces_state_table_and_command_match() {
        // CallResult rejects `none`
        assert!(
            RpcResponse::parse_invoke(
                r#"{"jsonrpc":"2.0","id":1,"result":{"state":"none"}}"#,
                "spawn"
            )
            .is_err()
        );
        // CallResult rejects command mismatch
        assert!(RpcResponse::parse_invoke(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"done","command":"status","text":"ok"}}"#, "spawn").is_err());
        // CallResult rejects missing required fields
        assert!(
            RpcResponse::parse_invoke(
                r#"{"jsonrpc":"2.0","id":1,"result":{"state":"accepted","command":"spawn"}}"#,
                "spawn"
            )
            .is_err()
        );
        assert!(RpcResponse::parse_invoke(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"failed","command":"spawn","text":"err"}}"#, "spawn").is_err());
        // CallResult rejects extra fields (e.g. text on started/stranded)
        assert!(RpcResponse::parse_invoke(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"started","command":"spawn","text":"extra"}}"#, "spawn").is_err());
        assert!(RpcResponse::parse_invoke(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"stranded","command":"spawn","text":"extra"}}"#, "spawn").is_err());

        // LookupResult rejects `accepted`
        assert!(RpcResponse::parse_lookup(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"accepted","command":"spawn","text":"ok"}}"#).is_err());
        // LookupResult rejects `command` on `none`
        assert!(
            RpcResponse::parse_lookup(
                r#"{"jsonrpc":"2.0","id":1,"result":{"state":"none","command":"spawn"}}"#
            )
            .is_err()
        );
        // LookupResult accepts valid states
        assert!(
            RpcResponse::parse_lookup(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"none"}}"#)
                .unwrap()
                .1
                .is_ok()
        );
        assert!(
            RpcResponse::parse_lookup(
                r#"{"jsonrpc":"2.0","id":1,"result":{"state":"started","command":"spawn"}}"#
            )
            .unwrap()
            .1
            .is_ok()
        );
        assert!(
            RpcResponse::parse_lookup(
                r#"{"jsonrpc":"2.0","id":1,"result":{"state":"stranded","command":"spawn"}}"#
            )
            .unwrap()
            .1
            .is_ok()
        );
        assert!(RpcResponse::parse_lookup(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"done","command":"spawn","text":"ok"}}"#).unwrap().1.is_ok());
        assert!(RpcResponse::parse_lookup(r#"{"jsonrpc":"2.0","id":1,"result":{"state":"failed","command":"spawn","step":"submit","text":"err"}}"#).unwrap().1.is_ok());
    }

    #[test]
    fn enforces_128kib_frame_cap() {
        let mut args = Map::new();
        args.insert("brief".into(), Value::String("a".repeat(MAX_FRAME_BYTES)));
        let req = RpcRequest::Invoke {
            id: 1,
            params: InvokeParams {
                ting: "t-12345".into(),
                caller: "iam-def23".into(),
                key: "Qm3vT8kLp2XcR7nW4yZa9B".into(),
                command: "spawn".into(),
                revision: "Vx3q9k7DfPz2Lm8RtY4wAb".into(),
                args,
            },
        };
        assert!(matches!(
            req.to_frame(),
            Err(WireError::FrameTooLarge { .. })
        ));

        // Raw inbound frame over 128 KiB rejected before parsing
        let oversized = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{{"state":"done","command":"status","text":"{}"}}}}"#,
            "x".repeat(MAX_FRAME_BYTES)
        );
        assert!(matches!(
            RpcResponse::parse_frame(&oversized),
            Err(WireError::FrameTooLarge { .. })
        ));
    }
}
