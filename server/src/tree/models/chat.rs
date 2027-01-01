//! One model turn. The caller owns the mission, replay and every tool effect.
//! Never pass provider HTTP errors or response bodies through to a script.
use super::*;
use rig_core::{
    completion::{
        AssistantContent, AssistantMessage, CacheRetention, CompletionRequest, CompletionResponse,
        FinishReason, Message, ToolDefinition,
    },
    driver::Limits,
    message::{ToolCall, ToolName, ToolResultContent},
    providers::{anthropic, openai, openrouter},
};
use rig_reqwest::ReqwestClient;

const MAX_RESPONSE: usize = 4 * 1024 * 1024;

fn provider_error(message: &str) -> Error {
    Error(502, "model_error", message.to_owned())
}

// Non-streaming chat can be silent through both queueing and generation.
// Share connection pools across models with the same host-configured timeout.
fn http(seconds: u32) -> Result<ReqwestClient> {
    static CLIENTS: std::sync::LazyLock<Mutex<Map<u32, ReqwestClient>>> =
        std::sync::LazyLock::new(Default::default);
    let mut clients = CLIENTS.lock().map_err(|_| unavailable())?;
    if let Some(client) = clients.get(&seconds) {
        return Ok(client.clone());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(seconds.into()))
        .build()
        .map_err(|_| provider_error("Cannot initialize provider transport"))?;
    Ok(clients
        .entry(seconds)
        .or_insert_with(|| client.into())
        .clone())
}

fn tool_name() -> ToolName {
    ToolName::new("exec").expect("nonempty tool name")
}

// A typed reply from Rig retains the provider's original message order and
// opaque items (e.g. signed tool history). It is a private checkpoint. Plain
// text / tool messages are also accepted for compacted conversation history.
fn assistant(row: &Value) -> Result<AssistantMessage> {
    if let Some(saved) = row.get("_rig") {
        return serde_json::from_value(saved.clone())
            .map_err(|_| invalid("Invalid saved model turn"));
    }
    let mut items = vec![];
    if let Some(text) = row["content"].as_str().filter(|s| !s.is_empty()) {
        items.push(AssistantContent::text(text));
    }
    for call in row["tool_calls"].as_array().into_iter().flatten() {
        let id = call["id"]
            .as_str()
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("Missing tool call ID"))?;
        if call["function"]["name"] != "exec" {
            return Err(invalid("Unknown custodian tool"));
        }
        items.push(AssistantContent::tool_call(
            id,
            tool_name(),
            call["function"]["arguments"].clone(),
        ));
    }
    if items.is_empty() {
        return Err(invalid("Empty assistant history"));
    }
    Ok(AssistantMessage::new(items))
}

pub(crate) fn legacy_history(history: &[Value]) -> Result<Vec<Message>> {
    let mut messages = Vec::new();
    let mut pending = Map::<String, ToolCall>::new();
    let mut results = vec![];
    for row in history {
        let text = || {
            row["content"]
                .as_str()
                .ok_or_else(|| invalid("Expected text in model history"))
        };
        let role = row["role"].as_str().unwrap_or_default();
        if !pending.is_empty() && role != "tool" {
            return Err(invalid("Missing custodian tool result"));
        }
        match role {
            "system" => messages.push(Message::system(text()?)),
            "user" => messages.push(Message::user(text()?)),
            "assistant" => {
                let turn = assistant(row)?;
                for call in turn.tool_calls() {
                    if pending.insert(call.id.to_string(), call.clone()).is_some() {
                        return Err(invalid("Repeated tool call ID"));
                    }
                }
                messages.push(Message::Assistant(turn));
            }
            "tool" => {
                let id = row["tool_call_id"].as_str().unwrap_or_default();
                let call = pending
                    .remove(id)
                    .ok_or_else(|| invalid("Mismatched tool result"))?;
                let mut result = call.result(vec![ToolResultContent::text(text()?)]);
                result.is_error = row["is_error"] == true;
                results.push(result);
                if pending.is_empty() {
                    messages.push(Message::tool_results(std::mem::take(&mut results)));
                }
            }
            _ => return Err(invalid("Unknown role in model history")),
        }
    }
    if !pending.is_empty() {
        return Err(invalid("Missing custodian tool result"));
    }
    Ok(messages)
}

pub(crate) const EXEC_PREVIEW_BYTES: usize = 64 * 1024;

pub(crate) fn exec_definition(key: &str, description: &str) -> ToolDefinition {
    ToolDefinition::new(
        tool_name(),
        format!(
            "{description} Output previews share {} KiB per call. Set max_output_bytes for larger reads. If truncated, narrow the read or request more. Never repeat writes to recover output. Leave room for the next turn.",
            EXEC_PREVIEW_BYTES / 1024
        ),
        json!({
            "type":"object", "additionalProperties":false, "required":[key],
            "properties":{
                (key):{"type":"string"},
                "max_output_bytes":{
                    "type":"integer", "minimum":1, "maximum":shell::MAX_STDOUT,
                    "description":"Optional preview size for this call only. Diagnostics take priority."
                }
            }
        }),
    )
}

pub(crate) fn exec() -> ToolDefinition {
    exec_definition(
        "script",
        r#"Run a script in Ting's virtual Bashkit shell, e.g. {"script":"ls /"}. Successful effects commit together. No host files or direct network access."#,
    )
}

// Public run history is a projection only. Rig retains typed history, provider
// metadata and the original tool arguments in the private mission checkpoint.
pub(crate) fn visible(response: &CompletionResponse) -> Value {
    let mut message = json!({"role":"assistant","content":response.text()});
    let calls: Vec<_> = response
        .tool_calls()
        .map(|call| {
            json!({"type":"function","id":call.id.to_string(),"function":{
            "name": call.function.name.as_str(),"arguments":call.function.raw_arguments()}})
        })
        .collect();
    if !calls.is_empty() {
        message["tool_calls"] = json!(calls);
    }
    message
}

// Use an opaque mission ID, stable across turns and restarts. No prompt,
// tenant name, IAM or credential goes into a cache key. Arbitrary compatible
// servers may reject extra fields, so leave their native caching alone.
pub(crate) fn cached(route: &Route, mut req: CompletionRequest, call: &str) -> CompletionRequest {
    match (route.family.as_str(), route.protocol.as_str()) {
        ("anthropic", "anthropic") => req.cache(CacheRetention::Short),
        ("openrouter", "openai-chat" | "openai-responses") => req
            .cache(CacheRetention::Short)
            .opt(openrouter::extension::SESSION_ID, call.to_owned()),
        ("openai", "openai-chat" | "openai-responses") => {
            req.options = req.options.cache_key(call);
            req
        }
        _ => req,
    }
}

pub(crate) async fn turn(
    route: &Route,
    req: CompletionRequest,
    retries: u32,
) -> inference::Reply<CompletionResponse> {
    // A bounded Rig summary may have a tighter output cap than the route.
    let limit = req
        .max_tokens
        .into_iter()
        .chain(route.max_output_tokens)
        .min();
    let req = req.max_tokens(limit);
    let key = route.key.clone().unwrap_or_default();
    let http = http(route.chat_timeout_seconds)?;
    let limit = Limits::max_response_bytes(MAX_RESPONSE);
    let model = match route.protocol.as_str() {
        "anthropic" => {
            let mut cfg = anthropic::AnthropicConfig::new(key).with_base_url(&route.base_url);
            if route.key.is_none() {
                cfg.dialect.quirks.auth = anthropic::wire::Auth::OptionalBearer;
            }
            cfg.connect(http).completion(&route.model).layer(limit)
        }
        "openai-chat" | "openai-responses" => {
            let dialect = if route.family == "openrouter" {
                &openai::wire::OPENROUTER
            } else {
                &openai::wire::OPENAI
            };
            let cfg = openai::OpenAIConfig::with_key(dialect, key)
                .with_base_url(&route.base_url)
                .with_auth(openai::wire::Auth::OptionalBearer);
            let client = cfg.connect(http);
            if route.protocol == "openai-chat" {
                client.chat(&route.model).layer(limit)
            } else {
                client.responses(&route.model).layer(limit)
            }
        }
        _ => {
            return Err(invalid("The model protocol does not support agent tools").into());
        }
    };
    let response = model
        .call(req)
        .await
        .map_err(|e| inference::classify(e, retries))?;
    let complete = match response.finish_reason() {
        None | Some(FinishReason::Stop | FinishReason::ToolCalls) => true,
        Some(FinishReason::Length) => response.cut_off_calls().next().is_some(),
        _ => false,
    };
    if !complete || response.error.is_some() || response.aborted.is_some() {
        return Err(provider_error("Incomplete or refused model turn").into());
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, Uri};

    fn route(family: &str, protocol: &str, base_url: &str) -> Route {
        Route {
            provider: "fixture".into(),
            family: family.into(),
            model: "fixture-model".into(),
            protocol: protocol.into(),
            base_url: base_url.into(),
            key: Some("test-server-secret".into()),
            context_length: Some(32000),
            chat_timeout_seconds: DEFAULT_CHAT_TIMEOUT_SECONDS,
            max_output_tokens: Some(2000),
            compact_after_tokens: compact_after_tokens(32_000, Some(2000), None),
        }
    }

    fn reply(path: &str, complete: bool) -> Value {
        let args = json!({"script":"cat /note"});
        let call = "call_123";
        match path {
            "/v1/messages" => {
                let content = if complete {
                    json!([{"type":"text","text":"ok"}])
                } else {
                    json!([{"type":"tool_use","id":call,"name":"exec","input":args}])
                };
                json!({
                    "id":"msg_123","type":"message","role":"assistant","model":"fixture-model",
                    "stop_reason":if complete {"end_turn"} else {"tool_use"},
                    "content":content,"usage":{"input_tokens":15,"cache_read_input_tokens":10,"cache_creation_input_tokens":5,"output_tokens":25}
                })
            }
            "/v1/responses" => {
                let output = if complete {
                    json!([{"type":"message","role":"assistant","id":"msg_1","status":"completed",
                        "content":[{"type":"output_text","text":"ok","annotations":[]}]}])
                } else {
                    json!([{"type":"function_call","name":"exec","call_id":call,"id":"fc_1",
                        "status":"completed","arguments":args.to_string()}])
                };
                json!({
                    "id":"resp_1","object":"response","created_at":100,"status":"completed",
                    "model":"fixture-model","output":output,
                    "usage":{"input_tokens":30,"input_tokens_details":{"cached_tokens":10},"output_tokens":25,"total_tokens":55}
                })
            }
            "/v1/chat/completions" => {
                let message = if complete {
                    json!({"role":"assistant","content":"ok"})
                } else {
                    json!({"role":"assistant","content":null,"tool_calls":[{"id":call,
                        "type":"function","function":{"name":"exec","arguments":args.to_string()}}]})
                };
                json!({
                    "id":"chatcmpl_1","object":"chat.completion","created":100,"model":"fixture-model",
                    "choices":[{"index":0,"finish_reason":if complete {"stop"} else {"tool_calls"},
                        "message":message}],
                    "usage":{"prompt_tokens":30,"prompt_tokens_details":{"cached_tokens":10},"completion_tokens":25,"total_tokens":55}
                })
            }
            _ => panic!("Unexpected model endpoint"),
        }
    }

    #[tokio::test]
    async fn tool_round_trips() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(
            move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| {
                let complete = body.to_string().contains("article from tool");
                let output = reply(uri.path(), complete);
                tx.send((uri, headers, body)).unwrap();
                async move { Json(output) }
            },
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for (family, protocol, path, model) in [
            (
                "anthropic",
                "anthropic",
                "/v1/messages",
                "claude-sonnet-4-6",
            ),
            ("openai", "openai-responses", "/v1/responses", "gpt-5.4"),
            ("openai", "openai-chat", "/v1/chat/completions", "gpt-4.1"),
            (
                "openai-compatible",
                "openai-chat",
                "/v1/chat/completions",
                "deepseek-4.1-flash",
            ),
            (
                "openrouter",
                "openai-chat",
                "/v1/chat/completions",
                "anthropic/claude-sonnet-4.6",
            ),
            (
                "openrouter",
                "openai-responses",
                "/v1/responses",
                "openai/gpt-5.4",
            ),
            (
                "openrouter",
                "openai-chat",
                "/v1/chat/completions",
                "deepseek/deepseek-chat",
            ),
        ] {
            let mut route = route(family, protocol, &base);
            route.model = model.into();
            let system = Message::system("Inspect the file.");
            let user = Message::user("Check /note.");
            let req = CompletionRequest::new(user.clone())
                .message(system.clone())
                .tool(exec());
            let first = turn(&route, cached(&route, req, "call-123"), 0)
                .await
                .unwrap_or_else(|e| panic!("{family} first turn {e:?}"));
            let msg = visible(&first);
            let call = &msg["tool_calls"][0];
            assert_eq!(call["id"], "call_123");
            assert_eq!(call["function"]["arguments"], r#"{"script":"cat /note"}"#);
            assert!(!msg.to_string().contains("test-server-secret"));
            let (uri, headers, body) = rx.try_recv().unwrap();
            assert_eq!(uri.path(), path);
            if family == "anthropic" {
                assert_eq!(headers["x-api-key"], "test-server-secret")
            } else {
                assert_eq!(headers["authorization"], "Bearer test-server-secret")
            }
            assert!(body["tools"].to_string().contains("exec"));
            let first_body = body;
            let result = first
                .tool_calls()
                .next()
                .unwrap()
                .result(vec![ToolResultContent::text("article from tool")]);
            let assistant = Message::Assistant(first.head().with_content(first.choice));
            let req = CompletionRequest::new(Message::tool_results(vec![result]))
                .messages([system, user, assistant])
                .tool(exec());
            let second = turn(&route, cached(&route, req, "call-123"), 0)
                .await
                .unwrap_or_else(|e| panic!("{family} reply {e:?}"));
            assert_eq!(second.text(), "ok");
            assert_eq!(json!(second.usage)["input_tokens"], 30);
            let (uri, _, body) = rx.try_recv().unwrap();
            assert_eq!(uri.path(), path);
            assert_eq!(second.usage.cached_input_tokens, Some(10), "{family}");
            if family == "anthropic" {
                assert_eq!(second.usage.cache_creation_input_tokens, Some(5));
            }
            for field in [
                "system",
                "instructions",
                "tools",
                "cache_control",
                "session_id",
                "prompt_cache_key",
            ] {
                assert_eq!(first_body[field], body[field], "{family} {field}");
            }
            let messages = if path.ends_with("responses") {
                "input"
            } else {
                "messages"
            };
            let prefix = first_body[messages].as_array().unwrap();
            assert!(
                body[messages].as_array().unwrap().starts_with(prefix),
                "{family} {body}"
            );
            assert_eq!(
                body["session_id"].as_str(),
                (family == "openrouter").then_some("call-123")
            );
            assert_eq!(
                body["prompt_cache_key"].as_str(),
                (family == "openai").then_some("call-123")
            );
            let markers = family == "anthropic" || model.starts_with("anthropic/");
            assert_eq!(
                body["cache_control"]["type"].as_str(),
                markers.then_some("ephemeral"),
                "{family} {body}"
            );
            assert!(body.to_string().matches("call_123").count() >= 2, "{body}");
            assert!(body.to_string().contains("cat /note"));
            assert!(!body.to_string().contains("_rig"));
        }
        server.abort();
    }

    #[tokio::test]
    async fn chat_timeout_is_per_model_and_transient() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let app = Router::new().fallback(|uri: Uri| async move {
            tokio::time::sleep(Duration::from_millis(1400)).await;
            Json(reply(uri.path(), true))
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut short = route("openai-compatible", "openai-chat", &base);
        short.chat_timeout_seconds = 1;
        let patient = route("openai-compatible", "openai-chat", &base);
        let (early, late) = tokio::join!(
            turn(&short, CompletionRequest::new("test"), 0),
            turn(&patient, CompletionRequest::new("test"), 0)
        );
        server.abort();
        let failure = early.unwrap_err();
        assert_eq!(failure.error.2, "Model request timed out (transport)");
        assert!(failure.delay.is_some());
        late.unwrap();
    }

    #[tokio::test]
    async fn refuse_invalid_history_and_classify_rate_limits() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = route(
            "openai",
            "openai-chat",
            &format!("http://{}/v1", listener.local_addr().unwrap()),
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().fallback(move || {
            tx.send(()).unwrap();
            async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"message":"test-server-secret"}})),
                )
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(
            legacy_history(&[json!({"role":"tool","tool_call_id":"unknown","content":"no"})])
                .is_err()
        );
        assert!(rx.try_recv().is_err());
        let e = turn(&route, CompletionRequest::new("test"), 0)
            .await
            .unwrap_err();
        assert!(!e.error.2.contains("test-server-secret"));
        assert_eq!(e.error.0, 429);
        assert!(e.delay.is_some());
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
        server.abort();
    }
}
