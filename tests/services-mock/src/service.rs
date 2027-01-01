//! The seam between the wire and the provider.
//!
//! The socket layer (subprotocol, signing, login, reconnect, `replaced`,
//! declaration tracking) reads text frames from the socket, hands each to
//! [`Service::handle_frame`] and writes back whatever it returns. Nothing
//! here touches a socket.

use serde_json::{Value, json};
use std::sync::Mutex;

use crate::error::{self, RpcError};
use crate::faults::Faults;
use crate::provider::{Invoke, Lookup, Provider};
use crate::states::{self, Kind};
use crate::trace::Trace;

/// What the wire layer does with a handled frame.
#[derive(Debug, PartialEq)]
pub enum Reply {
    /// Write this text frame.
    Send(String),
    /// Write nothing: the mock acted and recorded, then lost the reply.
    Drop,
    /// Nothing to answer: a response frame, which the wire layer matches to
    /// its own requests (for example the `declare` result).
    Nothing,
}

/// The frame cannot be parsed as JSON-RPC at all. The wire layer closes the
/// generation with `protocol_error`.
#[derive(Debug, PartialEq, Eq)]
pub struct ProtocolError(pub String);

pub struct Service {
    provider: Provider,
    faults_path: Option<std::path::PathBuf>,
    trace: Option<Trace>,
    /// The `trial` value whose `lose_reply` has already fired.
    lost_for: Mutex<Option<Option<Value>>>,
}

/// The `declare` params, exactly as in spec §8.
pub fn declaration() -> Value {
    json!({"commands": [
        {"name": "spawn",
         "doc": "Start an agent with a brief.\n\nReplies at once; check progress with ting lookup.",
         "params": [
            {"name": "name", "type": "text", "required": true, "doc": "Agent name"},
            {"name": "brief", "type": "text", "required": true, "doc": "First message"},
            {"name": "role", "type": "enum", "values": ["worker", "reviewer"], "doc": "Agent role (default worker)"}]},
        {"name": "status",
         "doc": "Show whether an agent is running.",
         "params": [{"name": "name", "type": "text", "required": true, "doc": "Agent name"}]}]})
}

impl Service {
    pub fn new(
        provider: Provider,
        faults_path: Option<std::path::PathBuf>,
        trace: Option<Trace>,
    ) -> Self {
        Self {
            provider,
            faults_path,
            trace,
            lost_for: Mutex::new(None),
        }
    }

    pub fn provider(&self) -> &Provider {
        &self.provider
    }

    /// Records a received frame that the wire layer answers itself.
    pub fn trace_frame(&self, text: &str) {
        if let Some(trace) = &self.trace {
            trace.record(text);
        }
    }

    /// Handles one received text frame.
    pub fn handle_frame(&self, text: &str) -> Result<Reply, ProtocolError> {
        if let Some(trace) = &self.trace {
            trace.record(text);
        }
        let frame: Value =
            serde_json::from_str(text).map_err(|e| ProtocolError(format!("not JSON: {e}")))?;
        let obj = frame
            .as_object()
            .ok_or_else(|| ProtocolError("frame is not an object".into()))?;
        if obj.contains_key("result") || obj.contains_key("error") {
            return Ok(Reply::Nothing);
        }
        let id = obj
            .get("id")
            .filter(|v| v.is_i64() || v.is_u64())
            .cloned()
            .ok_or_else(|| ProtocolError("request without an integer id".into()))?;
        let method = obj
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| ProtocolError("request without a method".into()))?;
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        let outcome = match method {
            "invoke" => {
                let result = parse_invoke(&params).and_then(|req| self.provider.invoke(&req));
                if let Ok(result) = &result {
                    debug_assert!(states::validate(result, Kind::Call).is_ok());
                }
                // The first invoke's reply is lost after the mock has acted.
                let faults = self.faults();
                if faults.lose_reply {
                    let mut fired = self.lost_for.lock().unwrap();
                    if fired.as_ref() != Some(&faults.trial) {
                        *fired = Some(faults.trial);
                        return Ok(Reply::Drop);
                    }
                }
                result
            }
            "lookup" => {
                let result = parse_lookup(&params).and_then(|req| self.provider.lookup(&req));
                if let Ok(result) = &result {
                    debug_assert!(states::validate(result, Kind::Lookup).is_ok());
                }
                result
            }
            other => Err(RpcError::new(
                error::UNKNOWN_METHOD,
                format!("unknown method `{other}`"),
                None,
            )),
        };
        let frame = match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e.to_json()}),
        };
        Ok(Reply::Send(frame.to_string()))
    }

    pub fn hold_replies(&self) -> bool {
        self.faults().hold_replies
    }

    fn faults(&self) -> Faults {
        Faults::load(self.faults_path.as_deref()).unwrap_or_else(|e| {
            eprintln!("faults: {e:#}");
            Faults::default()
        })
    }
}

fn field(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params(format!("missing `{name}`")))
}

fn parse_invoke(params: &Value) -> Result<Invoke, RpcError> {
    Ok(Invoke {
        ting: field(params, "ting")?,
        caller: field(params, "caller")?,
        key: field(params, "key")?,
        command: field(params, "command")?,
        // `revision` is checked by the wire layer, which owns the declarations.
        args: params
            .get("args")
            .cloned()
            .ok_or_else(|| RpcError::invalid_params("missing `args`"))?,
    })
}

fn parse_lookup(params: &Value) -> Result<Lookup, RpcError> {
    Ok(Lookup {
        ting: field(params, "ting")?,
        caller: field(params, "caller")?,
        key: field(params, "key")?,
    })
}
