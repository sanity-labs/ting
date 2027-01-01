//! Validates every contract vector in `tests/fixtures/services/v1/*.json`
//! against `ting-services` wire types, parsers, and validators.

use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use ting_services::{
    CallResult, CloseCode, CommandSpec, DirectionIdTrackers, ErrorEnvelope, HelpCommandResponse,
    InvokeHttpRequest, InvokeParams, InvokeParseError, ListCommandsResponse, LoginFrame,
    LookupResult, ParamSpec, ParamType, RpcRequest, RpcResponse, SUBPROTOCOL, ServiceErrorEnvelope,
    WireError, canonicalize_jcs, is_valid_iam_id, is_valid_key, is_valid_ting_id,
};

#[derive(Debug, Deserialize)]
struct CaseFile {
    id: String,
    version: String,
    #[allow(dead_code)]
    transport: String,
    #[allow(dead_code)]
    direction: String,
    method: String,
    #[allow(dead_code)]
    description: String,
    #[serde(default)]
    preconditions: Option<Value>,
    substitutions: BTreeMap<String, Value>,
    exchange: Vec<Step>,
    expected: Expected,
}

#[derive(Debug, Deserialize)]
struct Step {
    step: usize,
    #[allow(dead_code)]
    transport: String,
    direction: String,
    kind: String,
    #[serde(default)]
    http_method: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    headers: Vec<[String; 2]>,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    raw_body: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    raw: Option<String>,
    #[serde(default)]
    code: Option<u16>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Expected {
    disposition: String,
    #[serde(default)]
    http_status: Option<u16>,
    #[serde(default)]
    http_error: Option<String>,
    #[serde(default)]
    rpc_error_code: Option<i64>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    provider_state: Option<String>,
    #[serde(default)]
    close_code: Option<u16>,
    #[serde(default)]
    close_reason: Option<String>,
    #[serde(default)]
    reconnect: Option<bool>,
    #[serde(default)]
    wire_valid: Option<bool>,
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/services/v1")
}

fn declared_commands(case: &CaseFile) -> BTreeMap<String, CommandSpec> {
    let mut cmds = BTreeMap::new();
    cmds.insert(
        "spawn".into(),
        CommandSpec {
            name: "spawn".into(),
            doc:
                "Start an agent with a brief.\n\nReplies at once; check progress with ting lookup."
                    .into(),
            params: vec![
                ParamSpec {
                    name: "name".into(),
                    param_type: ParamType::Text,
                    required: true,
                    values: None,
                    doc: Some("Agent name".into()),
                },
                ParamSpec {
                    name: "brief".into(),
                    param_type: ParamType::Text,
                    required: true,
                    values: None,
                    doc: Some("First message".into()),
                },
                ParamSpec {
                    name: "role".into(),
                    param_type: ParamType::Enum,
                    required: false,
                    values: Some(vec!["worker".into(), "reviewer".into()]),
                    doc: Some("Agent role (default worker)".into()),
                },
            ],
        },
    );
    cmds.insert(
        "status".into(),
        CommandSpec {
            name: "status".into(),
            doc: "Show whether an agent is running.".into(),
            params: vec![ParamSpec {
                name: "name".into(),
                param_type: ParamType::Text,
                required: true,
                values: None,
                doc: Some("Agent name".into()),
            }],
        },
    );
    if let Some(cmd_val) = case
        .preconditions
        .as_ref()
        .and_then(|p| p.get("declared_command"))
    {
        let extra: CommandSpec = serde_json::from_value(cmd_val.clone()).unwrap();
        extra.validate().unwrap();
        cmds.insert(extra.name.clone(), extra);
    }
    cmds
}

fn expand_repeat_substitutions(raw: &str, subs: &BTreeMap<String, Value>) -> String {
    let mut out = raw.to_owned();
    for (token, meta) in subs {
        if let (Some(ch), Some(count)) = (
            meta.get("repeat_char").and_then(Value::as_str),
            meta.get("repeat_count").and_then(Value::as_u64),
        ) {
            out = out.replace(token, &ch.repeat(count as usize));
        }
    }
    out
}

#[test]
fn validate_all_v1_contract_fixtures() {
    let dir = fixture_dir();
    assert!(
        dir.join("README.md").is_file(),
        "tests/fixtures/services/v1/README.md must exist"
    );

    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("read fixtures dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    assert!(
        files.len() >= 50,
        "expected full v1 fixture suite, found {}",
        files.len()
    );

    let mut seen_http_statuses = BTreeSet::new();
    let mut seen_call_states = BTreeSet::new();
    let mut seen_lookup_states = BTreeSet::new();
    let mut seen_rpc_errors = BTreeSet::new();
    let mut seen_close_codes = BTreeSet::new();

    for path in &files {
        let stem = path.file_stem().unwrap().to_str().unwrap();
        let text = fs::read_to_string(path).expect("read fixture");
        let case: CaseFile = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("invalid fixture JSON in {}: {e}", path.display()));
        assert_eq!(case.id, stem, "case.id must match filename stem");
        assert_eq!(case.version, SUBPROTOCOL);
        assert!(
            !case.exchange.is_empty(),
            "case {} must have at least one step",
            case.id
        );

        let commands = declared_commands(&case);
        let mut id_trackers = DirectionIdTrackers::default();
        let mut last_invoked_command: Option<String> = None;

        for (idx, step) in case.exchange.iter().enumerate() {
            assert_eq!(
                step.step,
                idx + 1,
                "case {} step numbering must be 1..=N",
                case.id
            );

            match step.kind.as_str() {
                "ws_login" => {
                    let raw = step.raw.as_deref().expect("ws_login needs raw");
                    let parsed = LoginFrame::parse_frame(raw);
                    if case.expected.wire_valid == Some(false) {
                        assert!(
                            parsed.is_err(),
                            "case {} expected invalid login frame",
                            case.id
                        );
                    } else {
                        parsed.unwrap_or_else(|e| {
                            panic!("case {} valid login frame failed: {e}", case.id)
                        });
                    }
                }
                "ws_error" => {
                    let raw = step.raw.as_deref().expect("ws_error needs raw");
                    let env: ErrorEnvelope = serde_json::from_str(raw)
                        .unwrap_or_else(|e| panic!("case {} invalid ws_error: {e}", case.id));
                    if let Some(expected_err) = &case.expected.http_error {
                        assert_eq!(&env.error, expected_err);
                    }
                }
                "ws_raw" => {
                    let raw = step.raw.as_deref().expect("ws_raw needs raw");
                    assert!(
                        matches!(RpcRequest::parse_frame(raw), Err(WireError::InvalidJson(_))),
                        "case {} ws_raw must fail JSON parsing",
                        case.id
                    );
                }
                "ws_close" => {
                    let code = step.code.expect("ws_close needs code");
                    let reason = step.reason.as_deref().expect("ws_close needs reason");
                    let cc = CloseCode::from_code(code)
                        .unwrap_or_else(|| panic!("case {} unknown close code {code}", case.id));
                    assert_eq!(
                        cc.reason(),
                        reason,
                        "case {} close reason mismatch",
                        case.id
                    );
                    if let Some(expected_code) = case.expected.close_code {
                        assert_eq!(code, expected_code);
                    }
                    if let Some(expected_reason) = &case.expected.close_reason {
                        assert_eq!(reason, expected_reason);
                    }
                    if let Some(reconnect) = case.expected.reconnect {
                        assert_eq!(
                            cc.should_reconnect(),
                            reconnect,
                            "case {} reconnect policy mismatch",
                            case.id
                        );
                    }
                    seen_close_codes.insert(code);
                }
                "jsonrpc_request" => {
                    let raw = step.raw.as_deref().expect("jsonrpc_request needs raw");
                    let parsed = RpcRequest::parse_frame(raw);
                    if case.expected.wire_valid == Some(false) && step.step == 1 {
                        let err = parsed.expect_err(&format!(
                            "case {} expected invalid jsonrpc_request",
                            case.id
                        ));
                        if let Some(expected_rpc) = case.expected.rpc_error_code {
                            assert_eq!(
                                err.rpc_code(),
                                expected_rpc,
                                "case {} rpc error code mismatch (err={err:?})",
                                case.id
                            );
                        }
                    } else {
                        let req = parsed.unwrap_or_else(|e| {
                            panic!(
                                "case {} step {} invalid jsonrpc_request: {e}",
                                case.id, step.step
                            )
                        });
                        // Verify per-direction monotone IDs
                        match step.direction.as_str() {
                            "service_to_ting" => {
                                id_trackers.service_to_ting.observe(req.id()).unwrap()
                            }
                            "ting_to_service" => {
                                id_trackers.ting_to_service.observe(req.id()).unwrap()
                            }
                            other => panic!("unexpected rpc direction {other}"),
                        }
                        // Verify round-trip encoding stays within 128 KiB
                        let encoded = req.to_frame().unwrap();
                        let reparsed = RpcRequest::parse_frame(&encoded).unwrap();
                        assert_eq!(req, reparsed, "case {} round-trip mismatch", case.id);

                        if let RpcRequest::Invoke { params, .. } = &req {
                            last_invoked_command = Some(params.command.clone());
                            // Verify args canonicalize cleanly per RFC 8785
                            canonicalize_jcs(&Value::Object(params.args.clone())).unwrap();
                        }
                    }
                }
                "jsonrpc_response" => {
                    let raw = step.raw.as_deref().expect("jsonrpc_response needs raw");
                    let method = step.method.as_deref();
                    let expect_invalid_reply = case.expected.disposition == "unknown_outcome"
                        && case.expected.wire_valid == Some(false);

                    match method {
                        Some("declare") => {
                            let res = RpcResponse::parse_declare(raw).unwrap_or_else(|e| {
                                panic!("case {} invalid declare response: {e}", case.id)
                            });
                            if let (_, Err(rpc_err)) = res {
                                seen_rpc_errors.insert(rpc_err.code);
                                if let Some(exp) = case.expected.rpc_error_code {
                                    assert_eq!(rpc_err.code, exp);
                                }
                            }
                        }
                        Some("invoke") => {
                            let expected_cmd = last_invoked_command.as_deref().unwrap_or("spawn");
                            let parsed = RpcResponse::parse_invoke(raw, expected_cmd);
                            if expect_invalid_reply {
                                assert!(
                                    parsed.is_err(),
                                    "case {} expected invalid invoke reply",
                                    case.id
                                );
                            } else {
                                let (_, res) = parsed.unwrap_or_else(|e| {
                                    panic!("case {} invalid invoke response: {e}", case.id)
                                });
                                match res {
                                    Ok(call_res) => {
                                        seen_call_states.insert(call_res.state().to_owned());
                                        if let Some(exp_state) = &case.expected.state {
                                            assert_eq!(call_res.state(), exp_state);
                                        }
                                        if let Some(exp_provider_state) =
                                            &case.expected.provider_state
                                        {
                                            assert_eq!(call_res.state(), exp_provider_state);
                                        }
                                    }
                                    Err(rpc_err) => {
                                        seen_rpc_errors.insert(rpc_err.code);
                                        if let Some(exp) = case.expected.rpc_error_code {
                                            assert_eq!(rpc_err.code, exp);
                                        }
                                    }
                                }
                            }
                        }
                        Some("lookup") => {
                            let parsed = RpcResponse::parse_lookup(raw);
                            if expect_invalid_reply {
                                assert!(
                                    parsed.is_err(),
                                    "case {} expected invalid lookup reply",
                                    case.id
                                );
                            } else {
                                let (_, res) = parsed.unwrap_or_else(|e| {
                                    panic!("case {} invalid lookup response: {e}", case.id)
                                });
                                match res {
                                    Ok(lookup_res) => {
                                        seen_lookup_states.insert(lookup_res.state().to_owned());
                                        if let Some(exp_state) = &case.expected.state {
                                            assert_eq!(lookup_res.state(), exp_state);
                                        }
                                    }
                                    Err(rpc_err) => {
                                        seen_rpc_errors.insert(rpc_err.code);
                                        if let Some(exp) = case.expected.rpc_error_code {
                                            assert_eq!(rpc_err.code, exp);
                                        }
                                    }
                                }
                            }
                        }
                        None => {
                            let resp = RpcResponse::parse_frame(raw).unwrap_or_else(|e| {
                                panic!("case {} invalid rpc error frame: {e}", case.id)
                            });
                            if let RpcResponse::Error { error, .. } = resp {
                                seen_rpc_errors.insert(error.code);
                                if let Some(exp) = case.expected.rpc_error_code {
                                    assert_eq!(error.code, exp);
                                }
                            } else {
                                panic!("case {} expected RPC error response", case.id);
                            }
                        }
                        Some(other) => panic!("unexpected rpc method {other}"),
                    }
                }
                "http_request" => {
                    let http_method = step.http_method.as_deref().unwrap();
                    let req_path = step.path.as_deref().unwrap();
                    let raw_body = expand_repeat_substitutions(
                        step.raw_body.as_deref().unwrap_or(""),
                        &case.substitutions,
                    );

                    if http_method == "POST" && req_path.ends_with("/commands") {
                        let path_ting = req_path
                            .strip_prefix("/v1/tings/")
                            .and_then(|s| s.strip_suffix("/commands"))
                            .expect("valid invoke path");
                        assert!(is_valid_ting_id(path_ting));

                        // Validate Idempotency-Key headers (presence, no duplicates, 22-char pattern)
                        let keys: Vec<&str> = step
                            .headers
                            .iter()
                            .filter(|[k, _]| k.eq_ignore_ascii_case("idempotency-key"))
                            .map(|[_, v]| v.as_str())
                            .collect();

                        let key_ok = keys.len() == 1 && is_valid_key(keys[0]);
                        let body_parsed =
                            InvokeHttpRequest::parse_for_ting(raw_body.as_bytes(), path_ting);

                        match case.expected.http_error.as_deref() {
                            Some("invalid_input") => {
                                assert!(
                                    !key_ok
                                        || matches!(
                                            body_parsed,
                                            Err(InvokeParseError::InvalidInput(_))
                                        ),
                                    "case {} expected invalid_input",
                                    case.id
                                );
                            }
                            Some("invalid_args") => {
                                assert!(key_ok, "case {} should have valid key", case.id);
                                match body_parsed {
                                    Err(InvokeParseError::InvalidArgs(_)) => {}
                                    Ok(inv) => {
                                        let cmd = &commands[&inv.reference.command];
                                        assert!(
                                            matches!(
                                                cmd.validate_args(&inv.args),
                                                Err(WireError::InvalidArgs(_))
                                            ),
                                            "case {} expected InvalidArgs from validate_args",
                                            case.id
                                        );
                                    }
                                    Err(InvokeParseError::InvalidInput(e)) => {
                                        panic!(
                                            "case {} expected InvalidArgs, got InvalidInput: {e}",
                                            case.id
                                        );
                                    }
                                }
                            }
                            Some("too_large") => {
                                assert!(key_ok);
                                let inv = body_parsed.unwrap();
                                let cmd = &commands[&inv.reference.command];
                                cmd.validate_args(&inv.args).unwrap();
                                let rpc = RpcRequest::Invoke {
                                    id: 1,
                                    params: InvokeParams {
                                        ting: inv.reference.ting,
                                        caller: "iam-def23".into(),
                                        key: keys[0].into(),
                                        command: inv.reference.command,
                                        revision: inv.reference.revision,
                                        args: inv.args,
                                    },
                                };
                                assert!(
                                    matches!(rpc.to_frame(), Err(WireError::FrameTooLarge { .. })),
                                    "case {} must exceed 128 KiB encoded invoke frame",
                                    case.id
                                );
                            }
                            _ => {
                                assert!(key_ok, "case {} valid invoke needs valid key", case.id);
                                let inv = body_parsed.unwrap_or_else(|e| {
                                    panic!("case {} invoke body parse failed: {e}", case.id)
                                });
                                last_invoked_command = Some(inv.reference.command.clone());
                                let cmd = &commands[&inv.reference.command];
                                cmd.validate_args(&inv.args).unwrap_or_else(|e| {
                                    panic!("case {} invoke args validation failed: {e}", case.id)
                                });
                            }
                        }
                    } else if http_method == "GET" && req_path.contains("/calls/") {
                        let rest = req_path.strip_prefix("/v1/tings/").unwrap();
                        let parts: Vec<&str> = rest.split('/').collect();
                        assert_eq!(parts.len(), 5);
                        assert!(is_valid_ting_id(parts[0]));
                        assert_eq!(parts[1], "services");
                        assert!(is_valid_iam_id(parts[2]));
                        assert_eq!(parts[3], "calls");
                        let key = parts[4];
                        if case.expected.http_error.as_deref() == Some("invalid_input") {
                            assert!(
                                !is_valid_key(key),
                                "case {} expected invalid lookup key",
                                case.id
                            );
                        } else {
                            assert!(
                                is_valid_key(key),
                                "case {} expected valid lookup key",
                                case.id
                            );
                        }
                    }
                }
                "http_response" => {
                    let status = step.status.expect("http_response needs status");
                    seen_http_statuses.insert(status);
                    if let Some(exp_status) = case.expected.http_status {
                        assert_eq!(status, exp_status, "case {} status mismatch", case.id);
                    }
                    let body = step.raw_body.as_deref().unwrap_or("");
                    match status {
                        101 => {
                            assert!(body.is_empty());
                            assert!(
                                step.headers.iter().any(|[k, v]| {
                                    k.eq_ignore_ascii_case("sec-websocket-protocol")
                                        && v == SUBPROTOCOL
                                }),
                                "case {} 101 must negotiate {}",
                                case.id,
                                SUBPROTOCOL
                            );
                        }
                        200 => match case.method.as_str() {
                            "GET /v1/tings/{ting}/commands" => {
                                let resp: ListCommandsResponse =
                                    serde_json::from_str(body).unwrap();
                                resp.validate().unwrap();
                            }
                            "GET /v1/tings/{ting}/commands/{service}/{name}" => {
                                let resp: HelpCommandResponse = serde_json::from_str(body).unwrap();
                                resp.validate().unwrap();
                            }
                            "POST /v1/tings/{ting}/commands" => {
                                let res: CallResult = serde_json::from_str(body).unwrap();
                                let expected_cmd =
                                    last_invoked_command.as_deref().unwrap_or("spawn");
                                res.validate_for_command(expected_cmd).unwrap();
                                seen_call_states.insert(res.state().to_owned());
                                if let Some(exp_state) = &case.expected.state {
                                    assert_eq!(res.state(), exp_state);
                                }
                            }
                            "GET /v1/tings/{ting}/services/{iam}/calls/{key}" => {
                                let res: LookupResult = serde_json::from_str(body).unwrap();
                                res.validate().unwrap();
                                seen_lookup_states.insert(res.state().to_owned());
                                if let Some(exp_state) = &case.expected.state {
                                    assert_eq!(res.state(), exp_state);
                                }
                            }
                            other => panic!("unexpected 200 method {other}"),
                        },
                        502 => {
                            let env: ServiceErrorEnvelope = serde_json::from_str(body)
                                .unwrap_or_else(|e| {
                                    panic!("case {} invalid 502 envelope: {e}", case.id)
                                });
                            env.validate().unwrap();
                            if let Some(exp_rpc) = case.expected.rpc_error_code {
                                assert_eq!(env.service.code, exp_rpc);
                            }
                        }
                        504 => {
                            // Must be payload-free (only error + message, no service/result fields)
                            let env: ErrorEnvelope =
                                serde_json::from_str(body).unwrap_or_else(|e| {
                                    panic!(
                                        "case {} 504 must be payload-free ErrorEnvelope: {e}",
                                        case.id
                                    )
                                });
                            assert_eq!(env.error, "outcome_unknown");
                        }
                        401 | 403 | 404 | 409 | 413 | 422 | 429 => {
                            let env: ErrorEnvelope =
                                serde_json::from_str(body).unwrap_or_else(|e| {
                                    panic!("case {} invalid error envelope: {e}", case.id)
                                });
                            if let Some(exp_err) = &case.expected.http_error {
                                assert_eq!(&env.error, exp_err);
                            }
                        }
                        other => panic!("unexpected HTTP status {other} in case {}", case.id),
                    }
                }
                other => panic!("unknown step kind '{other}' in case {}", case.id),
            }
        }
    }

    // Assert complete protocol coverage across the fixture suite
    for status in [101, 200, 403, 404, 409, 413, 422, 429, 502, 504] {
        assert!(
            seen_http_statuses.contains(&status),
            "missing fixture coverage for HTTP status {status}"
        );
    }
    for state in ["accepted", "started", "done", "failed", "stranded"] {
        assert!(
            seen_call_states.contains(state),
            "missing fixture coverage for invoke state '{state}'"
        );
    }
    for state in ["started", "done", "failed", "stranded", "none"] {
        assert!(
            seen_lookup_states.contains(state),
            "missing fixture coverage for lookup state '{state}'"
        );
    }
    for code in [-32700, -32600, -32601, -32602, 1001, 1002, 1003, 2001] {
        assert!(
            seen_rpc_errors.contains(&code),
            "missing fixture coverage for JSON-RPC error code {code}"
        );
    }
    for close in [1001, 4000, 4001, 4002, 4003, 4004] {
        assert!(
            seen_close_codes.contains(&close),
            "missing fixture coverage for WS close code {close}"
        );
    }
}

#[test]
fn derived_schema_matches_spec_for_all_param_types() {
    let cmd = CommandSpec {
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
                name: "count".into(),
                param_type: ParamType::Number,
                required: false,
                values: None,
                doc: None,
            },
            ParamSpec {
                name: "verbose".into(),
                param_type: ParamType::Flag,
                required: false,
                values: None,
                doc: None,
            },
            ParamSpec {
                name: "role".into(),
                param_type: ParamType::Enum,
                required: false,
                values: Some(vec!["worker".into(), "reviewer".into()]),
                doc: None,
            },
        ],
    };
    cmd.validate().unwrap();
    let schema = cmd.json_schema();
    assert_eq!(
        schema,
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "number"},
                "verbose": {"type": "boolean"},
                "role": {"type": "string", "enum": ["worker", "reviewer"]}
            },
            "required": ["name"],
            "additionalProperties": false
        })
    );
    // Validate args including numeric canonicalization equivalence
    let a: Map<String, Value> =
        serde_json::from_str(r#"{"name":"nova","count":1.0,"verbose":false,"role":"worker"}"#)
            .unwrap();
    let b: Map<String, Value> =
        serde_json::from_str(r#"{"role":"worker","verbose":false,"count":1,"name":"nova"}"#)
            .unwrap();
    cmd.validate_args(&a).unwrap();
    cmd.validate_args(&b).unwrap();
    assert_eq!(
        canonicalize_jcs(&Value::Object(a)).unwrap(),
        canonicalize_jcs(&Value::Object(b)).unwrap()
    );
}

fn json_string_inner(s: &str) -> String {
    let encoded = serde_json::to_string(s).unwrap();
    encoded[1..encoded.len() - 1].to_owned()
}

fn substitute_in_raw_json(raw: &str, replacements: &BTreeMap<String, String>) -> String {
    let mut out = raw.to_owned();
    for (placeholder, concrete) in replacements {
        let escaped_from = json_string_inner(placeholder);
        let escaped_to = json_string_inner(concrete);
        out = out.replace(&escaped_from, &escaped_to);
    }
    out
}

#[test]
fn replay_substitution_handles_escaped_login_proof_in_case_05() {
    let path = fixture_dir().join("05_ws_login_frame_ok.json");
    let case: CaseFile = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let login_step = case
        .exchange
        .iter()
        .find(|s| s.kind == "ws_login")
        .expect("case 05 must contain ws_login");
    let raw = login_step.raw.as_deref().unwrap();

    // Build concrete replacements for every harness-generated placeholder in case 05,
    // including a freshly signed signature-input containing embedded quotes.
    let new_token = "tok-fedcba9876543210.replayedservice".to_owned();
    let new_identity = "service:replayed-9".to_owned();
    let new_keys =
        "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC= DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD="
            .to_owned();
    let new_sig_input = "ting=(\"@method\" \"@authority\" \"@request-target\" \"authorization\" \"x-ting-identity\" \"x-ting-keys\" \"content-digest\");created=1735689999;nonce=\"fedcba9876543210fedcba9876543210\";alg=\"ed25519\";tag=\"ting-v1\"".to_owned();
    let new_sig = "ting=:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB==:".to_owned();

    let mut replacements = BTreeMap::new();
    for (placeholder, meta) in &case.substitutions {
        let role = meta.get("role").and_then(Value::as_str).unwrap();
        match role {
            "service_token" => {
                replacements.insert(placeholder.clone(), new_token.clone());
            }
            "service_identity" => {
                replacements.insert(placeholder.clone(), new_identity.clone());
            }
            "proof_keys" => {
                replacements.insert(placeholder.clone(), new_keys.clone());
            }
            "proof_signature_input" => {
                replacements.insert(placeholder.clone(), new_sig_input.clone());
            }
            "proof_signature" => {
                replacements.insert(placeholder.clone(), new_sig.clone());
            }
            _ => {}
        }
    }
    assert_eq!(
        replacements.len(),
        5,
        "all 5 harness placeholders in case 05 must be mapped"
    );

    let substituted = substitute_in_raw_json(raw, &replacements);
    let parsed = LoginFrame::parse_frame(&substituted)
        .expect("substituted case 05 ws_login frame must remain valid LoginFrame JSON");
    assert_eq!(parsed.token, new_token);
    assert_eq!(parsed.identity.as_deref(), Some(new_identity.as_str()));
    assert_eq!(
        parsed.proof.get("x-ting-keys").map(String::as_str),
        Some(new_keys.as_str())
    );
    assert_eq!(
        parsed.proof.get("signature-input").map(String::as_str),
        Some(new_sig_input.as_str())
    );
    assert_eq!(
        parsed.proof.get("signature").map(String::as_str),
        Some(new_sig.as_str())
    );
}

#[test]
fn crossed_redeclaration_vs_current_pin_and_unparseable_and_pagination_invariants() {
    let dir = fixture_dir();

    // Case 15: provider returns `accepted` on WS, caller receives payload-free 504 outcome_unknown
    let c15: CaseFile = serde_json::from_str(
        &fs::read_to_string(dir.join("15_ws_declare_crossed_call_dispatched.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(c15.expected.provider_state.as_deref(), Some("accepted"));
    assert_eq!(c15.expected.http_status, Some(504));
    assert_eq!(c15.expected.http_error.as_deref(), Some("outcome_unknown"));
    let c15_ws = c15.exchange[3].raw.as_deref().unwrap();
    assert!(matches!(
        RpcResponse::parse_invoke(c15_ws, "spawn").unwrap().1,
        Ok(CallResult::Accepted { .. })
    ));
    let c15_http: ErrorEnvelope =
        serde_json::from_str(c15.exchange[4].raw_body.as_deref().unwrap()).unwrap();
    assert_eq!(c15_http.error, "outcome_unknown");

    // Case 16: provider returns -32602 on WS AFTER step 3 minted rev B -> caller receives payload-free 504
    let c16: CaseFile = serde_json::from_str(
        &fs::read_to_string(dir.join("16_ws_declare_crossed_call_refused.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(c16.expected.rpc_error_code, Some(-32602));
    assert_eq!(c16.expected.http_status, Some(504));
    assert_eq!(c16.expected.http_error.as_deref(), Some("outcome_unknown"));
    let c16_ws = c16.exchange[3].raw.as_deref().unwrap();
    assert!(matches!(
        RpcResponse::parse_invoke(c16_ws, "spawn").unwrap().1,
        Err(ref e) if e.code == -32602
    ));
    let c16_http: ErrorEnvelope =
        serde_json::from_str(c16.exchange[4].raw_body.as_deref().unwrap()).unwrap();
    assert_eq!(c16_http.error, "outcome_unknown");

    // Case 60: provider returns -32602 on WS while original pin is still current -> caller receives 502 service_error
    let c60: CaseFile = serde_json::from_str(
        &fs::read_to_string(dir.join("60_error_32602_invoke_current_pin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(c60.expected.rpc_error_code, Some(-32602));
    assert_eq!(c60.expected.http_status, Some(502));
    assert_eq!(c60.expected.http_error.as_deref(), Some("service_error"));
    let c60_http: ServiceErrorEnvelope =
        serde_json::from_str(c60.exchange[3].raw_body.as_deref().unwrap()).unwrap();
    assert_eq!(c60_http.service.code, -32602);

    // Cases 08 and 36: aligned deterministic output (-32700 id:null then close 4001 protocol_error)
    for name in [
        "08_ws_close_4001_protocol_error.json",
        "36_rpc_error_32700_parse_error.json",
    ] {
        let c: CaseFile =
            serde_json::from_str(&fs::read_to_string(dir.join(name)).unwrap()).unwrap();
        assert_eq!(c.exchange.len(), 3, "{name} must have 3 steps");
        assert_eq!(c.exchange[0].kind, "ws_raw");
        assert_eq!(c.exchange[1].kind, "jsonrpc_response");
        let resp = RpcResponse::parse_frame(c.exchange[1].raw.as_deref().unwrap()).unwrap();
        assert!(matches!(
            resp,
            RpcResponse::Error { id: None, ref error } if error.code == -32700
        ));
        assert_eq!(c.exchange[2].kind, "ws_close");
        assert_eq!(c.exchange[2].code, Some(4001));
        assert_eq!(c.exchange[2].reason.as_deref(), Some("protocol_error"));
    }

    // Case 18: paginated list returns `next`, followed by `?cursor=<next>` returning `next: null`
    let c18: CaseFile = serde_json::from_str(
        &fs::read_to_string(dir.join("18_http_list_commands_paginated.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(c18.exchange.len(), 4);
    let page1: ListCommandsResponse =
        serde_json::from_str(c18.exchange[1].raw_body.as_deref().unwrap()).unwrap();
    let cursor = page1.next.expect("page 1 must return next cursor");
    assert_eq!(
        c18.exchange[2].path.as_deref(),
        Some(format!("/v1/tings/t-12345/commands?cursor={cursor}").as_str())
    );
    let page2: ListCommandsResponse =
        serde_json::from_str(c18.exchange[3].raw_body.as_deref().unwrap()).unwrap();
    assert!(
        page2.next.is_none(),
        "page 2 must terminate with next: null"
    );
}
