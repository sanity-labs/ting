//! JSON-RPC errors the provider can answer with (spec §5, error-code table).

use serde_json::{Value, json};

pub const INVALID_PARAMS: i64 = -32602;
pub const UNKNOWN_METHOD: i64 = -32601;
pub const INVALID_REQUEST: i64 = -32600;
pub const PARSE_ERROR: i64 = -32700;
pub const CLAIMS_UNAVAILABLE: i64 = 1001;
pub const KEY_REUSED: i64 = 1002;
pub const CLAIMS_FULL: i64 = 1003;
/// Service-defined: a `status` call named an agent that does not exist.
pub const NO_SUCH_AGENT: i64 = 2001;

/// An error reply: `{code, message, data?}`.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    /// `data.name`, when the code has a name.
    pub name: Option<&'static str>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>, name: Option<&'static str>) -> Self {
        Self {
            code,
            message: message.into(),
            name,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message, None)
    }

    pub fn claims_unavailable() -> Self {
        Self::new(
            CLAIMS_UNAVAILABLE,
            "Claim store unavailable",
            Some("claims_unavailable"),
        )
    }

    pub fn key_reused() -> Self {
        Self::new(
            KEY_REUSED,
            "Key already used with other arguments",
            Some("key_reused"),
        )
    }

    pub fn claims_full() -> Self {
        Self::new(CLAIMS_FULL, "Claim store is full", Some("claims_full"))
    }

    pub fn no_such_agent(name: &str) -> Self {
        Self::new(
            NO_SUCH_AGENT,
            format!("No agent named {name}"),
            Some("no_such_agent"),
        )
    }

    /// The JSON-RPC `error` member.
    pub fn to_json(&self) -> Value {
        match self.name {
            Some(name) => {
                json!({"code": self.code, "message": self.message, "data": {"name": name}})
            }
            None => json!({"code": self.code, "message": self.message}),
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for RpcError {}
