//! Shared wire types, protocol constants, and strict validators for `ting.service.1`.

pub mod command;
pub mod http;
pub mod id;
pub mod json;
pub mod rpc;

use std::fmt;

pub use command::{CommandSpec, DeclareParams, DeclareResult, ParamSpec, ParamType};
pub use http::{
    ErrorEnvelope, HelpCommandResponse, InvokeHttpRequest, InvokeParseError, ListCommandItem,
    ListCommandsResponse, LoginFrame, ServiceErrorEnvelope,
};
pub use id::{
    CommandRef, is_valid_enum_value, is_valid_error_name, is_valid_iam_id, is_valid_key,
    is_valid_name, is_valid_revision, is_valid_ting_id, summary_from_doc,
};
pub use json::{
    JsonParseError, MAX_SAFE_INTEGER, canonicalize_jcs, format_rfc8785_number,
    is_rfc8785_safe_number, parse_no_duplicate_keys, parse_slice_no_duplicate_keys,
};

pub(crate) mod obj {
    use serde::de;
    use serde_json::{Map, Value};

    pub(crate) fn expect_object<'de, D: de::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Map<String, Value>, D::Error> {
        let val = Value::deserialize(deserializer)?;
        match val {
            Value::Object(map) => Ok(map),
            _ => Err(de::Error::custom("expected a JSON object")),
        }
    }

    pub(crate) fn take_string(map: &mut Map<String, Value>, field: &str) -> Result<String, String> {
        match map.remove(field) {
            Some(Value::String(s)) => Ok(s),
            Some(_) => Err(format!("field '{field}' must be a string")),
            None => Err(format!("missing required field '{field}'")),
        }
    }

    pub(crate) fn take_opt_string(
        map: &mut Map<String, Value>,
        field: &str,
    ) -> Result<Option<String>, String> {
        match map.remove(field) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(format!("field '{field}' must be a string")),
        }
    }

    pub(crate) fn take_nullable_string(
        map: &mut Map<String, Value>,
        field: &str,
    ) -> Result<Option<String>, String> {
        match map.remove(field) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(format!("field '{field}' must be a string or null")),
        }
    }

    pub(crate) fn take_opt_bool(map: &mut Map<String, Value>, field: &str) -> Result<bool, String> {
        match map.remove(field) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(b),
            Some(_) => Err(format!("field '{field}' must be a boolean")),
        }
    }

    pub(crate) fn take_object(
        map: &mut Map<String, Value>,
        field: &str,
    ) -> Result<Map<String, Value>, String> {
        match map.remove(field) {
            Some(Value::Object(m)) => Ok(m),
            Some(_) => Err(format!("field '{field}' must be a JSON object")),
            None => Err(format!("missing required field '{field}'")),
        }
    }

    pub(crate) fn take_array(
        map: &mut Map<String, Value>,
        field: &str,
    ) -> Result<Vec<Value>, String> {
        match map.remove(field) {
            Some(Value::Array(a)) => Ok(a),
            Some(_) => Err(format!("field '{field}' must be a JSON array")),
            None => Err(format!("missing required field '{field}'")),
        }
    }

    pub(crate) fn finish(map: &Map<String, Value>) -> Result<(), String> {
        if let Some(extra) = map.keys().next() {
            return Err(format!("unknown field '{extra}'"));
        }
        Ok(())
    }

    use serde::Deserialize as _;
}
pub use rpc::{
    CallResult, DirectionIdTrackers, InvokeParams, LookupParams, LookupResult, RpcError,
    RpcIdTracker, RpcRequest, RpcResponse, encode_checked_frame,
};

/// WebSocket subprotocol name negotiated on `GET /v1/service`.
pub const SUBPROTOCOL: &str = "ting.service.1";

/// Maximum WebSocket frame size and maximum encoded `invoke` frame size (128 KiB).
pub const MAX_FRAME_BYTES: usize = 128 * 1024;
/// Maximum commands in one `declare`.
pub const MAX_COMMANDS: usize = 64;
/// Maximum parameters in one command.
pub const MAX_PARAMS: usize = 16;
/// Maximum values in one enum parameter.
pub const MAX_ENUM_VALUES: usize = 32;
/// Maximum length of a command, parameter, enum value, or error name.
pub const MAX_NAME_LEN: usize = 32;
/// Exact byte length of opaque idempotency keys.
pub const KEY_LEN: usize = 22;
/// Exact byte length of opaque declaration revisions.
pub const REVISION_LEN: usize = 22;
/// Maximum byte length of a command summary in list responses.
pub const MAX_SUMMARY_BYTES: usize = 256;
/// Maximum commands returned in a single list page.
pub const MAX_LIST_COMMANDS: usize = 50;
/// Maximum encoded output size in bytes for a single list page (64 KiB).
pub const MAX_LIST_BYTES: usize = 64 * 1024;
/// Maximum serving members examined in a single list request.
pub const MAX_LIST_MEMBERS_SCANNED: usize = 256;

/// Pending call/lookup tier limits.
pub const PENDING_PER_CALLER: usize = 8;
pub const PENDING_PER_SERVICE: usize = 64;
pub const PENDING_PER_TOKEN: usize = 256;
pub const PENDING_GLOBAL: usize = 1024;

/// Protocol timeouts in seconds.
pub const LOGIN_TIMEOUT_SECS: u64 = 5;
pub const FIRST_DECLARE_TIMEOUT_SECS: u64 = 5;
pub const SEND_TIMEOUT_SECS: u64 = 10;
pub const CALL_TIMEOUT_SECS: u64 = 30;

/// Standard JSON-RPC 2.0 error codes.
pub const RPC_PARSE_ERROR: i64 = -32700;
pub const RPC_INVALID_REQUEST: i64 = -32600;
pub const RPC_METHOD_NOT_FOUND: i64 = -32601;
pub const RPC_INVALID_PARAMS: i64 = -32602;

/// Protocol-defined service JSON-RPC error codes.
pub const ERR_CLAIMS_UNAVAILABLE: i64 = 1001;
pub const ERR_KEY_REUSED: i64 = 1002;
pub const ERR_CLAIMS_FULL: i64 = 1003;
/// Service-defined error code range (inclusive).
pub const SERVICE_ERROR_MIN: i64 = 2000;
pub const SERVICE_ERROR_MAX: i64 = 2999;

/// Service socket WebSocket close codes defined by `ting.service.1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseCode {
    /// Server restart (1001); reconnect with backoff.
    GoingAway,
    /// Evicted by a newer generation (4000); must NOT reconnect automatically.
    Replaced,
    /// Unparseable frame or protocol violation (4001); reconnect with backoff.
    ProtocolError,
    /// Credential expired (4002); reconnect with backoff.
    Expired,
    /// Credential revoked or IAM closed (4003); reconnect with backoff.
    Revoked,
    /// Permanent login-frame refusal (4004); must NOT reconnect automatically.
    LoginRefused,
}

impl CloseCode {
    pub const fn code(self) -> u16 {
        match self {
            Self::GoingAway => 1001,
            Self::Replaced => 4000,
            Self::ProtocolError => 4001,
            Self::Expired => 4002,
            Self::Revoked => 4003,
            Self::LoginRefused => 4004,
        }
    }

    pub const fn reason(self) -> &'static str {
        match self {
            Self::GoingAway => "going away",
            Self::Replaced => "replaced",
            Self::ProtocolError => "protocol_error",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
            Self::LoginRefused => "login_refused",
        }
    }

    /// Whether a service client should automatically reconnect with backoff after this close.
    pub const fn should_reconnect(self) -> bool {
        !matches!(self, Self::Replaced | Self::LoginRefused)
    }

    pub const fn from_code(code: u16) -> Option<Self> {
        match code {
            1001 => Some(Self::GoingAway),
            4000 => Some(Self::Replaced),
            4001 => Some(Self::ProtocolError),
            4002 => Some(Self::Expired),
            4003 => Some(Self::Revoked),
            4004 => Some(Self::LoginRefused),
            _ => None,
        }
    }
}

/// Wire validation error with a structured category for HTTP / JSON-RPC mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    FrameTooLarge { len: usize, max: usize },
    InvalidJson(String),
    DuplicateKey { key: String, in_args: bool },
    InvalidRequest(String),
    UnknownMethod(String),
    InvalidParams(String),
    InvalidArgs(String),
    InvalidReply(String),
    NonMonotoneId { previous: u64, received: u64 },
}

impl WireError {
    /// Suggested JSON-RPC error code when answering a service request.
    pub const fn rpc_code(&self) -> i64 {
        match self {
            Self::InvalidJson(_) => RPC_PARSE_ERROR,
            Self::FrameTooLarge { .. }
            | Self::DuplicateKey { .. }
            | Self::InvalidRequest(_)
            | Self::NonMonotoneId { .. }
            | Self::InvalidReply(_) => RPC_INVALID_REQUEST,
            Self::UnknownMethod(_) => RPC_METHOD_NOT_FOUND,
            Self::InvalidParams(_) | Self::InvalidArgs(_) => RPC_INVALID_PARAMS,
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { len, max } => {
                write!(f, "Frame size {len} bytes exceeds {max} byte limit")
            }
            Self::InvalidJson(msg) => write!(f, "Invalid JSON: {msg}"),
            Self::DuplicateKey { key, .. } => write!(f, "Duplicate JSON key '{key}'"),
            Self::InvalidRequest(msg) => f.write_str(msg),
            Self::UnknownMethod(m) => write!(f, "Unknown method '{m}'"),
            Self::InvalidParams(msg) => f.write_str(msg),
            Self::InvalidArgs(msg) => f.write_str(msg),
            Self::InvalidReply(msg) => f.write_str(msg),
            Self::NonMonotoneId { previous, received } => {
                write!(
                    f,
                    "Non-monotone JSON-RPC id {received} (previous was {previous})"
                )
            }
        }
    }
}

impl std::error::Error for WireError {}
