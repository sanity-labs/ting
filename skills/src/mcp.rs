//! Offline skill resources, with an optional authenticated query tool for the client.
use super::*;
use std::io::{BufRead, Read};

const MODERN: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";
const VERSIONS: &[&str] = &[MODERN, LEGACY, "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: u64 = 1024 * 1024;

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[derive(Default)]
enum State {
    #[default]
    New,
    Initializing,
    Ready,
}

type Handler<'a> = &'a dyn Fn(Value) -> Result<Value, String>;
/// Optional, handshake-only extensions implemented by the client binary.
pub trait Extension {
    fn requires_handshake(&self, client_info: &Value) -> bool;
    fn initialize(&mut self, params: &Value, result: &mut Value);
    fn initialized(&mut self);
    fn tool(&self) -> Option<Value>;
    fn request(&mut self, method: &str, params: &Value) -> Option<Result<Value, String>>;
}

impl State {
    fn handle(
        &mut self,
        audience: Audience,
        request: Value,
        handler: Option<Handler<'_>>,
        extension: &mut Option<&mut dyn Extension>,
    ) -> Option<Value> {
        let method = request["method"].as_str();
        let id = &request["id"];
        let params = &request["params"];
        if request["jsonrpc"] != "2.0" || method.is_none() {
            return Some(error(&Value::Null, -32600, "Invalid request"));
        }
        if request.get("id").is_none() {
            if method == Some("notifications/initialized") && matches!(self, Self::Initializing) {
                *self = Self::Ready;
                if let Some(ext) = extension {
                    ext.initialized();
                }
            }
            return None;
        }
        if !id.is_string() && !id.is_i64() && !id.is_u64() {
            return Some(error(&Value::Null, -32600, "Invalid request ID"));
        }
        if !params.is_null() && !params.is_object() {
            return Some(error(id, -32602, "Expected named parameters"));
        }
        // Current clients declare their version and capabilities per request.
        // Only older clients need the initialize/initialized exchange.
        let meta = &params["_meta"];
        let version = meta.get("io.modelcontextprotocol/protocolVersion");
        let modern = version.is_some();
        if let Some(requested) = version {
            // Unsolicited channel notifications need a persistent handshake.
            // Clients probing discovery first can negotiate an older version.
            let supported = if extension.as_ref().is_some_and(|ext| {
                ext.requires_handshake(&meta["io.modelcontextprotocol/clientInfo"])
            }) {
                &VERSIONS[1..]
            } else {
                VERSIONS
            };
            if !supported.contains(&MODERN) || requested != MODERN {
                let mut reply = error(id, -32022, "Unsupported protocol version");
                reply["error"]["data"] = json!({"requested":requested,"supported":supported});
                return Some(reply);
            }
            if !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
                return Some(error(id, -32602, "Missing clientCapabilities"));
            }
        }
        let info = || json!({"name":"ting-skills","version":env!("CARGO_PKG_VERSION")});
        let method = method?;
        let mut capabilities = json!({"resources":{}});
        if handler.is_some() {
            capabilities["tools"] = json!({});
        }
        let mut tool = None;
        if !modern
            && matches!(self, Self::Ready)
            && let Some(ext) = extension
        {
            if let Some(result) = ext.request(method, params) {
                return Some(match result {
                    Ok(value) => json!({"jsonrpc":"2.0","id":id,"result":value}),
                    Err(message) => error(id, -32602, &message),
                });
            }
            tool = ext.tool();
        }
        let mut result = match method {
            "server/discover" if modern => json!({
                "supportedVersions":VERSIONS,
                "capabilities":capabilities,
                "instructions":audience.intro()
            }),
            "ping" => json!({}),
            "initialize" if modern => return Some(error(id, -32601, "Use server/discover")),
            "initialize" if matches!(self, Self::New) => {
                let Some(version) = params["protocolVersion"].as_str() else {
                    return Some(error(id, -32602, "Missing protocolVersion"));
                };
                let version = if VERSIONS[1..].contains(&version) {
                    version
                } else {
                    LEGACY
                };
                *self = Self::Initializing;
                let mut result = json!({"protocolVersion":version, "capabilities":capabilities,
                    "instructions":audience.intro(), "serverInfo":info()});
                if let Some(ext) = extension {
                    ext.initialize(params, &mut result);
                }
                result
            }
            "initialize" => return Some(error(id, -32600, "Already initialized")),
            _ if !modern && !matches!(self, Self::Ready) => {
                return Some(error(id, -32600, "Initialize first"));
            }
            "tools/list" if handler.is_some() || tool.is_some() => {
                let mut tools = Vec::new();
                if handler.is_some() {
                    tools.push(json!({
                        "name":"ting_query",
                        "description":"Read a Ting view. See ting://skills/live for query objects. Feed reads may ingest deliveries.",
                        "inputSchema":{"type":"object","properties":{"query":{"type":"object","required":["type"]}},"required":["query"],"additionalProperties":false}
                    }));
                }
                tools.extend(tool);
                json!({"tools":tools})
            }
            "tools/call" if handler.is_some() => {
                if params["name"] != "ting_query" || !params["arguments"]["query"].is_object() {
                    return Some(error(id, -32602, "Expected ting_query with a query object"));
                }
                match handler?(params["arguments"]["query"].clone()) {
                    Ok(page) => {
                        json!({"content":[{"type":"text","text":page.to_string()}],"structuredContent":page})
                    }
                    Err(e) => json!({"isError":true,"content":[{"type":"text","text":e}]}),
                }
            }
            "resources/list" => {
                let resources = audience
                    .topics()
                    .iter()
                    .map(|topic| {
                        json!({
                            "name":topic.name(),"description":topic.title(),
                            "uri":topic.uri(),"mimeType":"text/markdown"
                        })
                    })
                    .collect::<Vec<_>>();
                json!({"resources":resources})
            }
            "resources/templates/list" => json!({"resourceTemplates":[]}),
            "resources/read" => {
                let Some(uri) = params["uri"].as_str() else {
                    return Some(error(id, -32602, "Missing resource URI"));
                };
                let Some(topic) = uri.strip_prefix("ting://skills/").and_then(Topic::find) else {
                    return Some(error(
                        id,
                        if modern { -32602 } else { -32002 },
                        "Resource not found",
                    ));
                };
                json!({"contents":[{"uri":uri,"mimeType":"text/markdown","text":topic.markdown()}]})
            }
            _ => return Some(error(id, -32601, "Method not found")),
        };
        if modern {
            result["resultType"] = json!("complete");
            result["_meta"]["io.modelcontextprotocol/serverInfo"] = info();
            if !matches!(method, "ping" | "tools/call") {
                result["ttlMs"] = json!(300_000);
                result["cacheScope"] = json!("public");
            }
        }
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}

pub fn serve(audience: Audience) -> io::Result<()> {
    serve_queries(audience, None)
}

pub fn serve_queries(audience: Audience, handler: Option<Handler<'_>>) -> io::Result<()> {
    serve_extended(audience, handler, None)
}

pub fn write_message(value: &Value) -> io::Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{value}")?;
    output.flush()
}

pub fn serve_extended(
    audience: Audience,
    handler: Option<Handler<'_>>,
    mut extension: Option<&mut dyn Extension>,
) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut state = State::default();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = input
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP request exceeds 1 MiB",
            ));
        }
        let response = match serde_json::from_slice(&line) {
            Ok(request) => state.handle(audience, request, handler, &mut extension),
            Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(value) = response {
            write_message(&value)?;
        }
    }
}
