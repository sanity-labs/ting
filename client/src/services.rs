//! Host-only CLI implementation for connected Ting services:
//! - `ting commands [NAME] [--in TING]`
//! - `ting run REF ARGS [--request-id KEY]`
//! - `ting lookup TING SERVICE KEY`

use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use std::collections::BTreeSet;
use std::io::Write;
use ting_services::{
    CallResult, CommandRef, ErrorEnvelope, HelpCommandResponse, InvokeHttpRequest, JsonParseError,
    ListCommandItem, ListCommandsResponse, LookupResult, ParamSpec, ParamType,
    ServiceErrorEnvelope, is_valid_iam_id, is_valid_key, is_valid_name, parse_no_duplicate_keys,
};

/// Upper bound on pages walked by `ting commands` to guard against a misbehaving server.
const MAX_LIST_PAGES: usize = 1000;
/// Maximum number of listed commands for which `ting commands` (text mode) fetches
/// per-command parameter/enum summaries automatically.
const MAX_INLINE_HELP_ITEMS: usize = 50;

pub fn commands(client: &Client, name: Option<&str>, ting: Option<&str>, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    commands_with_io(client, name, ting, json, &mut stdout, &mut stderr)
}

pub fn run(
    client: &Client,
    reference: &str,
    args: &str,
    request_id: Option<&str>,
    json: bool,
) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let raw_args = read_args_input(args)?;
    run_with_io(
        client,
        reference,
        &raw_args,
        request_id,
        json,
        &mut stdout,
        &mut stderr,
    )
}

pub fn lookup(client: &Client, ting: &str, service: &str, key: &str, json: bool) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    lookup_with_io(client, ting, service, key, json, &mut stdout, &mut stderr)
}

fn read_args_input(args: &str) -> Result<String> {
    if args != "-" {
        return Ok(args.to_owned());
    }
    if io::stdin().is_terminal() {
        bail!(
            "No JSON arguments on stdin (args was '-'). Nothing was sent. Pass a JSON object argument or pipe UTF-8 JSON to stdin, e.g. `ting run <REF> '{{}}'`."
        );
    }
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf).context(
        "Could not read UTF-8 JSON arguments from stdin. Nothing was sent. Provide valid UTF-8 JSON and retry `ting run`.",
    )?;
    Ok(buf)
}

fn generate_call_key() -> String {
    let mut raw = [0u8; 16];
    OsRng.fill_bytes(&mut raw);
    let key = URL_SAFE_NO_PAD.encode(raw);
    debug_assert!(is_valid_key(&key));
    key
}

fn is_safe_unquoted_word(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
}

pub(crate) fn shell_quote(s: &str) -> String {
    let escaped = ting_skills::escape(s);
    if is_safe_unquoted_word(&escaped) {
        escaped
    } else {
        format!("'{}'", escaped.replace('\'', r"'\''"))
    }
}

pub(crate) fn format_lookup_command(
    base: &str,
    identity: &str,
    session: &str,
    ting: &str,
    service: &str,
    key: &str,
) -> String {
    let mut parts = vec![format!("TING_URL={}", shell_quote(base)), "ting".to_owned()];
    if !identity.is_empty() {
        parts.push("--identity".to_owned());
        parts.push(shell_quote(identity));
    } else if !session.is_empty() {
        parts.push("--session".to_owned());
        parts.push(shell_quote(session));
    }
    parts.push("lookup".to_owned());
    parts.push(shell_quote(ting));
    parts.push(shell_quote(service));
    parts.push(shell_quote(key));
    parts.join(" ")
}

fn format_lookup_line(
    client: &Client,
    ting: &str,
    service: &str,
    key: &str,
    caller: &str,
) -> String {
    let cmd = format_lookup_command(
        client.base(),
        &client.identity,
        &client.session,
        ting,
        service,
        key,
    );
    format!("lookup: {cmd} (caller {caller})")
}

fn write_service_block(out: &mut dyn Write, text: &str) -> io::Result<()> {
    for line in text.split('\n') {
        if line.is_empty() {
            writeln!(out)?;
        } else {
            writeln!(out, "  {}", ting_skills::escape(line))?;
        }
    }
    Ok(())
}

fn format_param_type(p: &ParamSpec) -> String {
    let base = match p.param_type {
        ParamType::Text => "text".to_owned(),
        ParamType::Number => "number".to_owned(),
        ParamType::Flag => "flag".to_owned(),
        ParamType::Enum => format!("one of: {}", p.values.as_deref().unwrap_or(&[]).join(" | ")),
    };
    if p.required {
        format!("{base}, required")
    } else {
        base
    }
}

fn format_inline_params(params: &[ParamSpec]) -> String {
    if params.is_empty() {
        return "(none)".to_owned();
    }
    params
        .iter()
        .map(|p| format!("{} ({})", p.name, format_param_type(p)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_example_args(params: &[ParamSpec]) -> String {
    let required: Vec<&ParamSpec> = params.iter().filter(|p| p.required).collect();
    if required.is_empty() {
        return "{}".to_owned();
    }
    let fields: Vec<String> = required
        .into_iter()
        .map(|p| {
            let placeholder = match p.param_type {
                ParamType::Text => "\"...\"".to_owned(),
                ParamType::Number => "0".to_owned(),
                ParamType::Flag => "true".to_owned(),
                ParamType::Enum => {
                    let first = p
                        .values
                        .as_deref()
                        .and_then(|v| v.first())
                        .map(String::as_str)
                        .unwrap_or("...");
                    format!("\"{first}\"")
                }
            };
            format!("\"{}\":{placeholder}", p.name)
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

fn parse_ting_busy(h: &http::HttpError) -> Option<ErrorEnvelope> {
    if h.code != 429 || !h.recognized || h.kind != "busy" {
        return None;
    }
    let env: ErrorEnvelope = serde_json::from_value(h.details.clone()).ok()?;
    (env.error == "busy").then_some(env)
}

fn parse_service_error(h: &http::HttpError) -> Option<ServiceErrorEnvelope> {
    if h.code != 502 || !h.recognized || h.kind != "service_error" {
        return None;
    }
    let env: ServiceErrorEnvelope = serde_json::from_value(h.details.clone()).ok()?;
    env.validate().ok()?;
    Some(env)
}

fn validate_caller_status(v: &Value) -> std::result::Result<(), String> {
    retry::require_actor_snapshot(v)?;
    match v["actor_id"].as_str() {
        Some(id) if is_valid_iam_id(id) => Ok(()),
        _ => Err("Status response missing valid caller IAM ID".to_owned()),
    }
}

fn validate_list_response_for_ting(ting_id: &str, v: &Value) -> std::result::Result<(), String> {
    let parsed: ListCommandsResponse = serde_json::from_value(v.clone())
        .map_err(|e| format!("Invalid command list response: {e}"))?;
    parsed
        .validate()
        .map_err(|e| format!("Invalid command list response: {e}"))?;
    if parsed.next.as_deref() == Some("") {
        return Err("Invalid command list response: empty pagination cursor".to_owned());
    }
    for item in &parsed.commands {
        if item.reference.ting != ting_id {
            return Err(format!(
                "Command list item '{}' belongs to ting '{}', expected '{ting_id}'",
                item.reference, item.reference.ting
            ));
        }
    }
    Ok(())
}

fn validate_help_response_for(
    ting_id: &str,
    service: &str,
    name: &str,
    v: &Value,
) -> std::result::Result<(), String> {
    let parsed: HelpCommandResponse = serde_json::from_value(v.clone())
        .map_err(|e| format!("Invalid command help response: {e}"))?;
    parsed
        .validate()
        .map_err(|e| format!("Invalid command help response: {e}"))?;
    if parsed.reference.ting != ting_id {
        return Err(format!(
            "Command help ting '{}' does not match requested ting '{ting_id}'",
            parsed.reference.ting
        ));
    }
    if parsed.service != service || parsed.name != name {
        return Err(format!(
            "Command help '{}/{}' does not match requested '{service}/{name}'",
            parsed.service, parsed.name
        ));
    }
    Ok(())
}

fn validate_call_result_for(command: &str, v: &Value) -> std::result::Result<(), String> {
    let parsed: CallResult =
        serde_json::from_value(v.clone()).map_err(|e| format!("Invalid call result: {e}"))?;
    parsed
        .validate_for_command(command)
        .map_err(|e| format!("Invalid call result: {e}"))
}

fn validate_lookup_result(v: &Value) -> std::result::Result<(), String> {
    let parsed: LookupResult =
        serde_json::from_value(v.clone()).map_err(|e| format!("Invalid lookup result: {e}"))?;
    parsed
        .validate()
        .map_err(|e| format!("Invalid lookup result: {e}"))?;
    Ok(())
}

fn resolve_canonical_ting(client: &Client, explicit: Option<&str>) -> Result<String> {
    let selected = resources::select(client, explicit).map_err(|e| {
        if let Some(h) = e.downcast_ref::<http::HttpError>() {
            if h.kind == "no_identity" {
                return e;
            }
            if h.code == 403 && h.recognized && h.kind == "forbidden" {
                return anyhow::anyhow!(
                    "Forbidden (HTTP 403): service commands require a general token (restricted tokens cannot use services in v1). Nothing was sent. Retry with a general TING_TOKEN or see `ting skill services`."
                );
            }
        }
        anyhow::anyhow!("{e:#} Nothing was sent.")
    })?;
    resources::canonical(client, &selected).map_err(|e| {
        if let Some(h) = e.downcast_ref::<http::HttpError>() {
            if h.kind == "no_identity" {
                return e;
            }
            if h.code == 403 && h.recognized && h.kind == "forbidden" {
                return anyhow::anyhow!(
                    "Forbidden (HTTP 403): service commands require a general token (restricted tokens cannot use services in v1). Nothing was sent. Retry with a general TING_TOKEN or see `ting skill services`."
                );
            }
        }
        let clean = ting_skills::escape(&selected);
        anyhow::anyhow!(
            "Could not resolve ting '{clean}': {e:#}. Nothing was sent. Run `ting list` or `ting status` to check your tings."
        )
    })
}

fn walk_list_pages(client: &Client, ting_id: &str) -> Result<Vec<ListCommandItem>> {
    let mut cursor: Option<String> = None;
    let mut seen_cursors: BTreeSet<String> = BTreeSet::new();
    let mut all = Vec::new();
    let validate = |v: &Value| validate_list_response_for_ting(ting_id, v);

    for _ in 0..MAX_LIST_PAGES {
        let path = match &cursor {
            None => format!("tings/{ting_id}/commands"),
            Some(c) => {
                let encoded: String = url::form_urlencoded::byte_serialize(c.as_bytes()).collect();
                format!("tings/{ting_id}/commands?cursor={encoded}")
            }
        };
        let value = client
            .execute_json_with_policy(
                "GET",
                &path,
                None,
                None,
                retry::ReplayClass::SafeRead,
                None,
                retry::ResponseValidation::always(&validate),
            )
            .map_err(|fail| format_discovery_error(fail, ting_id, None))?;
        let page: ListCommandsResponse =
            serde_json::from_value(value).context("Failed to decode validated command list")?;
        all.extend(page.commands);
        match page.next {
            None => return Ok(all),
            Some(next) => {
                if !seen_cursors.insert(next.clone()) {
                    bail!(
                        "Server returned a repeated pagination cursor while listing commands in {ting_id}. Nothing was sent. Run `ting commands --in {ting_id}` again."
                    );
                }
                cursor = Some(next);
            }
        }
    }
    bail!(
        "Command listing in {ting_id} exceeded {MAX_LIST_PAGES} pages. Nothing was sent. Run `ting commands --in {ting_id}` again or inspect a specific service with `ting commands SERVICE/NAME --in {ting_id}`."
    )
}

fn fetch_help(
    client: &Client,
    ting_id: &str,
    service: &str,
    name: &str,
    selector_for_error: &str,
) -> std::result::Result<HelpCommandResponse, retry::OneShotFailure> {
    let path = format!("tings/{ting_id}/commands/{service}/{name}");
    let validate = |v: &Value| validate_help_response_for(ting_id, service, name, v);
    let value = client.execute_json_with_policy(
        "GET",
        &path,
        None,
        None,
        retry::ReplayClass::SafeRead,
        None,
        retry::ResponseValidation::always(&validate),
    )?;
    let _ = selector_for_error;
    serde_json::from_value(value).map_err(|e| retry::OneShotFailure {
        error: retry::ExchangeError::invalid_shape("GET", &path, e.to_string()),
        may_have_committed: false,
        cancelled: false,
    })
}

fn format_discovery_error(
    fail: retry::OneShotFailure,
    ting_id: &str,
    selector: Option<&str>,
) -> anyhow::Error {
    if let retry::ExchangeError::Http(h) = fail.error {
        if h.kind == "no_identity" {
            return (*h).into();
        }
        if h.code == 403 && h.recognized && h.kind == "forbidden" {
            return anyhow::anyhow!(
                "Forbidden (HTTP 403): service commands require a general token (restricted tokens cannot use services in v1). Nothing was sent. Retry with a general TING_TOKEN or see `ting skill services`."
            );
        }
        if h.code == 404 && h.recognized && h.kind == "not_found" {
            return match selector {
                Some(sel) => {
                    let sel_clean = ting_skills::escape(sel);
                    anyhow::anyhow!(
                        "Not found (HTTP 404): command '{sel_clean}' is not available in {ting_id}, the service disconnected, or this server does not support services. Nothing was sent. Run `ting commands --in {ting_id}` to list current commands."
                    )
                }
                None => anyhow::anyhow!(
                    "Not found (HTTP 404): ting '{ting_id}' is unavailable or not joined, you lack access, or this server does not support services. Nothing was sent. Check your server and joined tings with `ting status`."
                ),
            };
        }
        if h.code == 404 && !h.recognized {
            return anyhow::anyhow!(
                "Unexpected HTTP 404 from server or proxy (unrecognized error body). Nothing was sent. Check TING_URL and server status with `ting status`."
            );
        }
        if h.code == 422 && h.recognized {
            return anyhow::anyhow!(
                "Invalid command discovery request (HTTP 422 {}): {}. Nothing was sent. Re-run `ting commands --in {ting_id}`.",
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg)
            );
        }
        if h.code == 401
            || h.code == 410
            || (h.recognized
                && matches!(
                    h.kind.as_str(),
                    "unauthorized" | "identity_closed" | "identity_proof"
                ))
        {
            return anyhow::anyhow!(
                "Authentication or identity error (HTTP {} {}): {}. Nothing was sent. Run `ting status` to check your token and identity.",
                h.code,
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg)
            );
        }
        return anyhow::anyhow!(
            "Command discovery failed ({h}). Nothing was sent. Check server status with `ting status` and retry `ting commands --in {ting_id}`."
        );
    }
    anyhow::anyhow!(
        "Command discovery failed ({}). Nothing was sent. Check server status with `ting status` and retry `ting commands --in {ting_id}`.",
        ting_skills::escape(&fail.error.to_string())
    )
}

fn commands_with_io(
    client: &Client,
    name: Option<&str>,
    ting: Option<&str>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<()> {
    match name {
        None => {
            let ting_id = resolve_canonical_ting(client, ting)?;
            let items = walk_list_pages(client, &ting_id)?;
            if json {
                let payload = ListCommandsResponse {
                    commands: items,
                    next: None,
                };
                writeln!(stdout, "{}", serde_json::to_string(&payload)?)?;
                return Ok(());
            }
            if items.is_empty() {
                writeln!(
                    stderr,
                    "No service commands in {ting_id}. Nothing was sent. Check connected actors with `ting list actors --in {ting_id}` or see `ting skill services`."
                )?;
                return Ok(());
            }

            let fetch_inline = items.len() <= MAX_INLINE_HELP_ITEMS;
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    writeln!(stdout)?;
                }
                let help = if fetch_inline {
                    match fetch_help(client, &ting_id, &item.service, &item.name, &item.name) {
                        Ok(h) => Some(h),
                        Err(fail) if matches!(&fail.error, retry::ExchangeError::Http(h) if h.code == 404 && h.recognized) => {
                            None
                        }
                        Err(fail)
                            if fail.error.is_fatal_auth()
                                || matches!(&fail.error, retry::ExchangeError::Http(h) if h.code == 403 && h.recognized) =>
                        {
                            return Err(format_discovery_error(fail, &ting_id, Some(&item.name)));
                        }
                        Err(_) => None,
                    }
                } else {
                    None
                };

                let shown_ref = help
                    .as_ref()
                    .map(|h| &h.reference)
                    .unwrap_or(&item.reference);
                writeln!(stdout, "{shown_ref}")?;
                writeln!(stdout, "  Service  {}", item.service)?;
                writeln!(stdout, "  Command  {}", item.name)?;
                writeln!(stdout, "  Summary  {}", ting_skills::escape(&item.summary))?;
                if let Some(h) = &help {
                    writeln!(stdout, "  Params   {}", format_inline_params(&h.params))?;
                }
            }
            if !fetch_inline {
                writeln!(
                    stderr,
                    "Run `ting commands <SERVICE>/<NAME> --in {ting_id}` to see parameters and allowed enum values, or `ting run <REF> '<JSON_ARGS>'` to call."
                )?;
            } else {
                writeln!(
                    stderr,
                    "Run `ting commands <NAME> --in {ting_id}` for full help, or `ting run <REF> '<JSON_ARGS>'` to call."
                )?;
            }
            Ok(())
        }
        Some(selector) => {
            let (ting_id, service, cmd_name) = if selector.contains('@') {
                let parsed = CommandRef::parse(selector).map_err(|e| {
                    let clean = ting_skills::escape(selector);
                    anyhow::anyhow!(
                        "Invalid command reference '{clean}' ({e}). Nothing was sent. Run `ting commands` to list valid references."
                    )
                })?;
                if let Some(chosen) = ting {
                    let chosen_canonical = resolve_canonical_ting(client, Some(chosen))?;
                    if chosen_canonical != parsed.ting {
                        let chosen_clean = ting_skills::escape(chosen);
                        bail!(
                            "--in {chosen_clean} does not match the ting in '{parsed}' ({}). Nothing was sent. Run `ting commands {parsed}` or pass `--in {}`.",
                            parsed.ting,
                            parsed.ting
                        );
                    }
                }
                (parsed.ting, parsed.service, parsed.command)
            } else if let Some((svc, cmd)) = selector.split_once('/') {
                if !is_valid_iam_id(svc) || !is_valid_name(cmd) {
                    let clean = ting_skills::escape(selector);
                    bail!(
                        "Invalid command selector '{clean}': expected NAME, SERVICE/NAME (e.g. iam-k2p9x/spawn), or a full reference. Nothing was sent. Run `ting commands` to list available commands."
                    );
                }
                let ting_id = resolve_canonical_ting(client, ting)?;
                (ting_id, svc.to_owned(), cmd.to_owned())
            } else {
                if !is_valid_name(selector) {
                    let clean = ting_skills::escape(selector);
                    bail!(
                        "Invalid command name '{clean}': expected a lowercase command name, SERVICE/NAME, or a full reference. Nothing was sent. Run `ting commands` to list available commands."
                    );
                }
                let ting_id = resolve_canonical_ting(client, ting)?;
                let items = walk_list_pages(client, &ting_id)?;
                let matches: Vec<&ListCommandItem> =
                    items.iter().filter(|it| it.name == selector).collect();
                match matches.as_slice() {
                    [] => bail!(
                        "Command '{selector}' was not found in {ting_id}. Nothing was sent. Run `ting commands --in {ting_id}` to list available commands."
                    ),
                    [only] => (ting_id, only.service.clone(), only.name.clone()),
                    many => {
                        let mut msg = format!(
                            "Command '{selector}' is offered by multiple services in {ting_id}. Nothing was sent. Disambiguate by service:"
                        );
                        for m in many {
                            msg.push_str(&format!(
                                "\n  ting commands {}/{} --in {ting_id}  ({})",
                                m.service, m.name, m.reference
                            ));
                        }
                        bail!(msg);
                    }
                }
            };

            let help = fetch_help(client, &ting_id, &service, &cmd_name, selector)
                .map_err(|fail| format_discovery_error(fail, &ting_id, Some(selector)))?;
            if json {
                writeln!(stdout, "{}", serde_json::to_string(&help)?)?;
                return Ok(());
            }

            writeln!(stdout, "Ref      {}", help.reference)?;
            writeln!(stdout, "Service  {}", help.service)?;
            writeln!(stdout, "Command  {}", help.name)?;
            if !help.doc.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Description (from service {}):", help.service)?;
                write_service_block(stdout, &help.doc)?;
            }
            writeln!(stdout)?;
            if help.params.is_empty() {
                writeln!(stdout, "Parameters (from service {}): none", help.service)?;
            } else {
                writeln!(stdout, "Parameters (from service {}):", help.service)?;
                let name_width = help.params.iter().map(|p| p.name.len()).max().unwrap_or(0);
                let type_strings: Vec<String> = help.params.iter().map(format_param_type).collect();
                let type_width = type_strings.iter().map(String::len).max().unwrap_or(0);
                for (p, ty) in help.params.iter().zip(type_strings.iter()) {
                    let doc_clean = ting_skills::escape(p.doc.as_deref().unwrap_or(""));
                    if doc_clean.is_empty() {
                        writeln!(stdout, "  {:name_width$}  {ty}", p.name)?;
                    } else {
                        writeln!(
                            stdout,
                            "  {:name_width$}  {:type_width$}  {doc_clean}",
                            p.name, ty
                        )?;
                    }
                }
            }
            let skeleton = format_example_args(&help.params);
            writeln!(
                stderr,
                "Call with: ting run {} '{skeleton}'",
                help.reference
            )?;
            Ok(())
        }
    }
}

fn validate_raw_args(raw_args: &str, cmd_ref: &CommandRef) -> Result<String> {
    let trimmed = raw_args.trim();
    let parsed = parse_no_duplicate_keys(trimmed).map_err(|e| match e {
        JsonParseError::Syntax(msg) => anyhow::anyhow!(
            "Invalid JSON arguments ({msg}). Nothing was sent. Pass a valid JSON object, e.g. `ting run {cmd_ref} '{{}}'`, or inspect parameters with `ting commands {}/{} --in {}`.",
            cmd_ref.service,
            cmd_ref.command,
            cmd_ref.ting
        ),
        JsonParseError::DuplicateKey { key, .. } => {
            let key_clean = ting_skills::escape(&key);
            anyhow::anyhow!(
                "Duplicate JSON argument key '{key_clean}'. Nothing was sent. Remove the duplicate key and inspect parameters with `ting commands {}/{} --in {}`.",
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.ting
            )
        }
        JsonParseError::UnsafeNumber { token, .. } => {
            let tok_clean = ting_skills::escape(&token);
            anyhow::anyhow!(
                "Argument number '{tok_clean}' is outside RFC 8785 / IEEE 754 safe precision. Nothing was sent. Pass an exact IEEE 754 / safe integer number and inspect parameters with `ting commands {}/{} --in {}`.",
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.ting
            )
        }
    })?;
    if !parsed.is_object() {
        bail!(
            "Arguments must be a JSON object (e.g. '{{}}'). Nothing was sent. Run `ting commands {}/{} --in {}` to inspect required parameters.",
            cmd_ref.service,
            cmd_ref.command,
            cmd_ref.ting
        );
    }
    let body = format!(
        r#"{{"ref":{},"args":{trimmed}}}"#,
        serde_json::to_string(&cmd_ref.to_string())?
    );
    InvokeHttpRequest::parse_for_ting(body.as_bytes(), &cmd_ref.ting).map_err(|e| {
        anyhow::anyhow!(
            "Invalid invoke payload ({e}). Nothing was sent. Run `ting commands {}/{} --in {}` to inspect parameters.",
            cmd_ref.service,
            cmd_ref.command,
            cmd_ref.ting
        )
    })?;
    Ok(body)
}

fn run_with_io(
    client: &Client,
    reference: &str,
    raw_args: &str,
    request_id: Option<&str>,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<()> {
    let cmd_ref = CommandRef::parse(reference).map_err(|e| {
        let clean = ting_skills::escape(reference);
        anyhow::anyhow!(
            "Invalid command reference '{clean}' ({e}). Nothing was sent. Pass a full reference TING/SERVICE-IAM/COMMAND@REVISION (short names are never run). Run `ting commands` to list full references."
        )
    })?;

    let call_key = match request_id {
        Some(k) => {
            if !is_valid_key(k) {
                let clean = ting_skills::escape(k);
                bail!(
                    "Invalid --request-id '{clean}': expected exactly 22 characters from [A-Za-z0-9_-]. Nothing was sent. Omit --request-id to generate a new key, or pass the exact 22-character key printed by an earlier `ting run`."
                );
            }
            k.to_owned()
        }
        None => generate_call_key(),
    };

    let body_json = validate_raw_args(raw_args, &cmd_ref)?;

    // Resolve caller IAM via validated status before printing the recovery tuple or POSTing.
    let status = client
        .call_read_validated(
            "GET",
            "status?view=joins",
            Value::Null,
            &validate_caller_status,
        )
        .map_err(|e| {
            if let Some(h) = e.downcast_ref::<http::HttpError>() {
                if h.kind == "no_identity" {
                    return e;
                }
                if h.code == 403 && h.recognized && h.kind == "forbidden" {
                    return anyhow::anyhow!(
                        "Forbidden (HTTP 403): calling service commands requires a general token (restricted tokens cannot use services in v1). Nothing was sent. Retry with a general TING_TOKEN or see `ting skill services`."
                    );
                }
            }
            anyhow::anyhow!(
                "Could not verify caller identity before sending ({e:#}). Nothing was sent. Run `ting status` to check your server, token and identity."
            )
        })?;
    let caller_iam = status["actor_id"]
        .as_str()
        .context("Validated status missing actor_id")?;

    let lookup_cmd = format_lookup_command(
        client.base(),
        &client.identity,
        &client.session,
        &cmd_ref.ting,
        &cmd_ref.service,
        &call_key,
    );
    writeln!(
        stderr,
        "{}",
        format_lookup_line(
            client,
            &cmd_ref.ting,
            &cmd_ref.service,
            &call_key,
            caller_iam
        )
    )?;
    stderr.flush()?;

    let path = format!("tings/{}/commands", cmd_ref.ting);
    let validate = |v: &Value| validate_call_result_for(&cmd_ref.command, v);
    let value = client
        .execute_json_with_policy(
            "POST",
            &path,
            Some(&body_json),
            Some(&call_key),
            retry::ReplayClass::ProvenPreSendOnly,
            None,
            retry::ResponseValidation::always(&validate),
        )
        .map_err(|fail| format_run_error(fail, &cmd_ref, &call_key, &lookup_cmd))?;

    let result: CallResult =
        serde_json::from_value(value).context("Failed to decode validated call result")?;

    if json {
        writeln!(stdout, "{}", serde_json::to_string(&result)?)?;
        return Ok(());
    }

    match &result {
        CallResult::Accepted { command, text } => {
            writeln!(stdout, "State    accepted")?;
            writeln!(stdout, "Service  {}", cmd_ref.service)?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {call_key}")?;
            if !text.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Output from service {}:", cmd_ref.service)?;
                write_service_block(stdout, text)?;
            }
            writeln!(stderr, "Check progress with: {lookup_cmd}")?;
        }
        CallResult::Started { command } => {
            writeln!(stdout, "State    started")?;
            writeln!(stdout, "Service  {}", cmd_ref.service)?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {call_key}")?;
            writeln!(
                stderr,
                "Job from earlier claim is still running. Check progress with: {lookup_cmd}"
            )?;
        }
        CallResult::Done { command, text } => {
            writeln!(stdout, "State    done")?;
            writeln!(stdout, "Service  {}", cmd_ref.service)?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {call_key}")?;
            if !text.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Output from service {}:", cmd_ref.service)?;
                write_service_block(stdout, text)?;
            }
        }
        CallResult::Failed {
            command,
            step,
            text,
        } => {
            let step_clean = ting_skills::escape(step);
            writeln!(stdout, "State    failed")?;
            writeln!(stdout, "Service  {}", cmd_ref.service)?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Step     {step_clean}")?;
            writeln!(stdout, "Key      {call_key}")?;
            if !text.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Output from service {}:", cmd_ref.service)?;
                write_service_block(stdout, text)?;
            }
            writeln!(
                stderr,
                "Call failed at step '{step_clean}' (recorded by service {}). Inspect the output above before starting a new call.",
                cmd_ref.service
            )?;
        }
        CallResult::Stranded { command } => {
            writeln!(stdout, "State    stranded")?;
            writeln!(stdout, "Service  {}", cmd_ref.service)?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {call_key}")?;
            writeln!(
                stderr,
                "Call was claimed by service {} with no job and no recorded outcome (stranded). Outcome is unknown; do not assume success or failure, and do not re-run automatically.",
                cmd_ref.service
            )?;
        }
    }
    Ok(())
}

fn format_run_error(
    fail: retry::OneShotFailure,
    cmd_ref: &CommandRef,
    call_key: &str,
    lookup_cmd: &str,
) -> anyhow::Error {
    if let retry::ExchangeError::Http(h) = fail.error {
        if h.kind == "no_identity" {
            return (*h).into();
        }
        if h.code == 403 && h.recognized && h.kind == "forbidden" {
            return anyhow::anyhow!(
                "Forbidden (HTTP 403): calling service commands requires a general token (restricted tokens cannot use services in v1). Nothing was sent. Retry with a general TING_TOKEN or see `ting skill services`."
            );
        }
        if h.code == 404 && h.recognized && h.kind == "not_found" {
            return anyhow::anyhow!(
                "Not found (HTTP 404): ting '{}', service '{}', or command '{}' is unavailable, you lack access, or this server does not support services. Nothing was sent. Run `ting commands --in {}` to check available commands (or `ting status`).",
                cmd_ref.ting,
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.ting
            );
        }
        if h.code == 404 && !h.recognized {
            return anyhow::anyhow!(
                "Unexpected HTTP 404 from server or proxy (unrecognized error body). The call may have been sent, or TING_URL may not point to a services-capable Ting server. Check with `{lookup_cmd}` or `ting status`."
            );
        }
        if h.code == 409 && h.recognized && h.kind == "declaration_changed" {
            return anyhow::anyhow!(
                "Declaration changed (HTTP 409): command '{}/{}' changed since you listed it. Nothing was sent. Run `ting commands {}/{} --in {}` to get the new reference.",
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.ting
            );
        }
        if h.code == 413 {
            let detail_msg = h
                .details
                .get("message")
                .and_then(Value::as_str)
                .map(ting_skills::escape)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Arguments exceed the 128 KiB limit".to_owned());
            return anyhow::anyhow!(
                "Request too large (HTTP 413): {detail_msg}. Nothing was sent. Reduce argument size and run `ting run {cmd_ref} '<SMALLER_ARGS>'`."
            );
        }
        if h.code == 422 && h.recognized && h.kind == "invalid_args" {
            return anyhow::anyhow!(
                "Invalid arguments (HTTP 422 invalid_args): {}. Nothing was sent. Run `ting commands {}/{} --in {}` to check required parameters and allowed values.",
                ting_skills::escape(&h.msg),
                cmd_ref.service,
                cmd_ref.command,
                cmd_ref.ting
            );
        }
        if h.code == 422 && h.recognized {
            return anyhow::anyhow!(
                "Invalid request (HTTP 422 {}): {}. Nothing was sent. Check the reference, arguments and --request-id, or run `ting commands --in {}`.",
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg),
                cmd_ref.ting
            );
        }
        if h.code == 429 {
            if let Some(env) = parse_ting_busy(&h) {
                return anyhow::anyhow!(
                    "Ting is busy (HTTP 429 busy): {}. Nothing was sent to service {}. Wait briefly and retry manually with `ting run {cmd_ref} '<ARGS>'` (or `--request-id {call_key}`).",
                    ting_skills::escape(&env.message),
                    cmd_ref.service
                );
            }
            return anyhow::anyhow!(
                "HTTP 429 from proxy or gateway (not a Ting busy refusal). Outcome is unknown because the call may have been sent. Do not start a new call with a fresh key; check first with `{lookup_cmd}`."
            );
        }
        if h.code == 502 {
            if let Some(env) = parse_service_error(&h) {
                return format_structured_service_error_run(&env, cmd_ref, call_key, lookup_cmd);
            }
            return anyhow::anyhow!(
                "HTTP 502 Bad Gateway (unrecognized or malformed error body, not a structured Ting service_error). Outcome is unknown because the call may have been sent. Do not start a new call with a fresh key; check first with `{lookup_cmd}`."
            );
        }
        if h.code == 504 && h.recognized && h.kind == "outcome_unknown" {
            return anyhow::anyhow!(
                "Outcome unknown (HTTP 504 outcome_unknown): the call may have been sent to service {} without a releasable reply. Do not start a new call with a fresh key; run `{lookup_cmd}`.",
                cmd_ref.service
            );
        }
        if h.code == 401
            || h.code == 410
            || (h.recognized
                && matches!(
                    h.kind.as_str(),
                    "unauthorized" | "identity_closed" | "identity_proof"
                ))
        {
            return anyhow::anyhow!(
                "Authentication or identity error (HTTP {} {}): {}. Nothing was sent. Run `ting status` to check your token and identity.",
                h.code,
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg)
            );
        }
        if !fail.may_have_committed {
            return anyhow::anyhow!(
                "Call refused ({h}). Nothing was sent. Check `ting commands --in {}` or `ting status`.",
                cmd_ref.ting
            );
        }
        return anyhow::anyhow!(
            "Outcome unknown ({h}). The call may have been sent to service {}. Do not start a new call with a fresh key; run `{lookup_cmd}`.",
            cmd_ref.service
        );
    }

    if !fail.may_have_committed {
        return anyhow::anyhow!(
            "Call did not reach the server ({}). Nothing was sent. Check TING_URL and server status with `ting status`, then retry `ting run` manually.",
            ting_skills::escape(&fail.error.to_string())
        );
    }

    match &fail.error {
        retry::ExchangeError::Response {
            kind: retry::ResponseErrorKind::InvalidShape,
            message,
            ..
        } => anyhow::anyhow!(
            "Outcome unknown: malformed reply from server ({}). The call may have been sent to service {}. Do not start a new call with a fresh key; run `{lookup_cmd}`.",
            ting_skills::escape(message),
            cmd_ref.service
        ),
        retry::ExchangeError::Response {
            kind: retry::ResponseErrorKind::TruncatedOrIo,
            ..
        } => anyhow::anyhow!(
            "Outcome unknown: connection dropped or reply truncated before completion. The call may have been sent to service {}. Do not start a new call with a fresh key; run `{lookup_cmd}`.",
            cmd_ref.service
        ),
        other => anyhow::anyhow!(
            "Outcome unknown ({}). The call may have been sent to service {}. Do not start a new call with a fresh key; run `{lookup_cmd}`.",
            ting_skills::escape(&other.to_string()),
            cmd_ref.service
        ),
    }
}

fn format_structured_service_error_run(
    env: &ServiceErrorEnvelope,
    cmd_ref: &CommandRef,
    call_key: &str,
    lookup_cmd: &str,
) -> anyhow::Error {
    let svc = &cmd_ref.service;
    let code = env.service.code;
    let name = env
        .service
        .data
        .as_ref()
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str);
    let label = match name {
        Some(n) => format!("error {code} ({n})"),
        None => format!("error {code}"),
    };
    let svc_msg = ting_skills::escape(&env.service.message);
    match code {
        1001 => anyhow::anyhow!(
            "Service {svc} refused the call ({label}): claim store unavailable. Message from service {svc}: {svc_msg}. The call reached {svc} and was refused. Wait for {svc} to recover, then check `{lookup_cmd}` or retry manually."
        ),
        1002 => anyhow::anyhow!(
            "Service {svc} refused the call ({label}): key '{call_key}' was already used with a different command or arguments. Message from service {svc}: {svc_msg}. No new work was started. Run `{lookup_cmd}` to inspect the existing claim, or omit `--request-id` for a fresh key."
        ),
        1003 => anyhow::anyhow!(
            "Service {svc} refused the call ({label}): claim store is full. Message from service {svc}: {svc_msg}. No new work was started. Existing calls can still be checked with `ting lookup`."
        ),
        -32602 => anyhow::anyhow!(
            "Service {svc} refused the call ({label}): invalid params or unavailable revision. Message from service {svc}: {svc_msg}. The service refused without acting. Run `ting commands {svc}/{} --in {}` to inspect the current declaration.",
            cmd_ref.command,
            cmd_ref.ting
        ),
        _ => anyhow::anyhow!(
            "Service {svc} refused the call ({label}). Message from service {svc}: {svc_msg}. The call was sent to service {svc} and refused. Run `ting commands {svc}/{} --in {}` or `{lookup_cmd}`.",
            cmd_ref.command,
            cmd_ref.ting
        ),
    }
}

fn lookup_with_io(
    client: &Client,
    ting: &str,
    service: &str,
    key: &str,
    json: bool,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<()> {
    if checked_ting(ting).is_err() {
        let clean = ting_skills::escape(ting);
        bail!(
            "Invalid ting '{clean}': expected a ting slug or ID (t-12345). Nothing was sent; no work was started. Run `ting list` to find your ting ID."
        );
    }
    if !is_valid_iam_id(service) {
        let clean = ting_skills::escape(service);
        bail!(
            "Invalid service IAM '{clean}': expected an IAM ID like iam-k2p9x. Nothing was sent; no work was started. Run `ting commands --in {}` to list service IAMs.",
            ting_skills::escape(ting)
        );
    }
    if !is_valid_key(key) {
        let clean = ting_skills::escape(key);
        bail!(
            "Invalid call key '{clean}': expected exactly 22 characters from [A-Za-z0-9_-]. Nothing was sent; no work was started. Pass the exact key printed to stderr by `ting run`."
        );
    }

    let ting_id = resources::canonical(client, ting).map_err(|e| {
        if let Some(h) = e.downcast_ref::<http::HttpError>() {
            if h.kind == "no_identity" {
                return e;
            }
            if h.code == 403 && h.recognized && h.kind == "forbidden" {
                return anyhow::anyhow!(
                    "Forbidden (HTTP 403): service lookup requires a general token (restricted tokens cannot use services in v1). Nothing was sent; no work was started. Retry with a general TING_TOKEN or see `ting skill services`."
                );
            }
        }
        let clean = ting_skills::escape(ting);
        anyhow::anyhow!(
            "Could not resolve ting '{clean}' ({e:#}). Nothing was sent; no work was started. Run `ting list` or `ting status` to check your tings."
        )
    })?;

    let lookup_cmd = format_lookup_command(
        client.base(),
        &client.identity,
        &client.session,
        &ting_id,
        service,
        key,
    );

    let path = format!("tings/{ting_id}/services/{service}/calls/{key}");
    let value = client
        .execute_json_with_policy(
            "GET",
            &path,
            None,
            None,
            retry::ReplayClass::ProvenPreSendOnly,
            None,
            retry::ResponseValidation::always(&validate_lookup_result),
        )
        .map_err(|fail| format_lookup_error(fail, &ting_id, service, &lookup_cmd))?;

    let result: LookupResult =
        serde_json::from_value(value).context("Failed to decode validated lookup result")?;

    if json {
        writeln!(stdout, "{}", serde_json::to_string(&result)?)?;
        return Ok(());
    }

    match &result {
        LookupResult::Started { command } => {
            writeln!(stdout, "State    started")?;
            writeln!(stdout, "Service  {service}")?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {key}")?;
            writeln!(
                stderr,
                "Call is still in progress. Check again with: {lookup_cmd}"
            )?;
        }
        LookupResult::Done { command, text } => {
            writeln!(stdout, "State    done")?;
            writeln!(stdout, "Service  {service}")?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {key}")?;
            if !text.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Output from service {service}:")?;
                write_service_block(stdout, text)?;
            }
        }
        LookupResult::Failed {
            command,
            step,
            text,
        } => {
            let step_clean = ting_skills::escape(step);
            writeln!(stdout, "State    failed")?;
            writeln!(stdout, "Service  {service}")?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Step     {step_clean}")?;
            writeln!(stdout, "Key      {key}")?;
            if !text.is_empty() {
                writeln!(stdout)?;
                writeln!(stdout, "Output from service {service}:")?;
                write_service_block(stdout, text)?;
            }
            writeln!(
                stderr,
                "Call failed at step '{step_clean}' (recorded by service {service}). Inspect the output above before starting a new call."
            )?;
        }
        LookupResult::Stranded { command } => {
            writeln!(stdout, "State    stranded")?;
            writeln!(stdout, "Service  {service}")?;
            writeln!(stdout, "Command  {command}")?;
            writeln!(stdout, "Key      {key}")?;
            writeln!(
                stderr,
                "Call was claimed by service {service} with no job and no recorded outcome (stranded). Outcome is unknown; do not assume success or failure, and do not re-run automatically."
            )?;
        }
        LookupResult::None => {
            writeln!(stdout, "State    none")?;
            writeln!(stdout, "Service  {service}")?;
            writeln!(stdout, "Key      {key}")?;
            writeln!(
                stderr,
                "No claim recorded right now (snapshot only; an earlier call may still arrive). Do not start a new call with a fresh key unless you know nothing was sent. Check again with: {lookup_cmd}"
            )?;
        }
    }
    Ok(())
}

fn format_lookup_error(
    fail: retry::OneShotFailure,
    ting_id: &str,
    service: &str,
    lookup_cmd: &str,
) -> anyhow::Error {
    if let retry::ExchangeError::Http(h) = fail.error {
        if h.kind == "no_identity" {
            return (*h).into();
        }
        if h.code == 403 && h.recognized && h.kind == "forbidden" {
            return anyhow::anyhow!(
                "Forbidden (HTTP 403): service lookup requires a general token (restricted tokens cannot use services in v1). Nothing was sent; no work was started. Retry with a general TING_TOKEN or see `ting skill services`."
            );
        }
        if h.code == 404 && h.recognized && h.kind == "not_found" {
            return anyhow::anyhow!(
                "Not found (HTTP 404): ting '{ting_id}' or service '{service}' is unavailable, you lack access, or this server does not support services. Nothing was sent; no work was started. Check `ting status` and `ting commands --in {ting_id}`, then retry `{lookup_cmd}`."
            );
        }
        if h.code == 404 && !h.recognized {
            return anyhow::anyhow!(
                "Unexpected HTTP 404 from server or proxy (unrecognized error body). No work was started. Check TING_URL with `ting status`, then retry `{lookup_cmd}`."
            );
        }
        if h.code == 422 && h.recognized {
            return anyhow::anyhow!(
                "Invalid lookup request (HTTP 422 {}): {}. Nothing was sent; no work was started. Check ting, service IAM and 22-character key, then retry `{lookup_cmd}`.",
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg)
            );
        }
        if h.code == 429 {
            if let Some(env) = parse_ting_busy(&h) {
                return anyhow::anyhow!(
                    "Ting is busy (HTTP 429 busy): {}. Nothing was sent to service {service}; no work was started. Wait briefly and retry `{lookup_cmd}`.",
                    ting_skills::escape(&env.message)
                );
            }
            return anyhow::anyhow!(
                "HTTP 429 from proxy or gateway (not a Ting busy refusal). No work was started. Wait briefly and retry `{lookup_cmd}`."
            );
        }
        if h.code == 502 {
            if let Some(env) = parse_service_error(&h) {
                let code = env.service.code;
                let name = env
                    .service
                    .data
                    .as_ref()
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str);
                let label = match name {
                    Some(n) => format!("error {code} ({n})"),
                    None => format!("error {code}"),
                };
                let svc_msg = ting_skills::escape(&env.service.message);
                return anyhow::anyhow!(
                    "Service {service} refused lookup ({label}). Message from service {service}: {svc_msg}. No work was started. Retry `{lookup_cmd}` once the service recovers."
                );
            }
            return anyhow::anyhow!(
                "HTTP 502 Bad Gateway (unrecognized or malformed error body, not a structured Ting service_error). No work was started. Retry `{lookup_cmd}`."
            );
        }
        if h.code == 504 && h.recognized && h.kind == "outcome_unknown" {
            return anyhow::anyhow!(
                "Lookup outcome unknown (HTTP 504 outcome_unknown): no releasable reply arrived from service {service}. No work was started. Retry `{lookup_cmd}`."
            );
        }
        if h.code == 401
            || h.code == 410
            || (h.recognized
                && matches!(
                    h.kind.as_str(),
                    "unauthorized" | "identity_closed" | "identity_proof"
                ))
        {
            return anyhow::anyhow!(
                "Authentication or identity error (HTTP {} {}): {}. Nothing was sent; no work was started. Run `ting status` to check your token and identity, then retry `{lookup_cmd}`.",
                h.code,
                ting_skills::escape(&h.kind),
                ting_skills::escape(&h.msg)
            );
        }
        return anyhow::anyhow!(
            "Lookup failed ({h}). No work was started. Retry `{lookup_cmd}` or check `ting status`."
        );
    }

    anyhow::anyhow!(
        "Lookup failed ({}). No work was started. Retry `{lookup_cmd}` or check `ting status`.",
        ting_skills::escape(&fail.error.to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    const TING: &str = "t-12345";
    const SVC: &str = "iam-k2p9x";
    const SVC2: &str = "iam-m9q4z";
    const CALLER: &str = "iam-def23";
    const REV: &str = "Vx3q9k7DfPz2Lm8RtY4wAb";
    const KEY: &str = "Qm3vT8kLp2XcR7nW4yZa9B";

    fn fast_cfg() -> retry::OneShotConfig {
        retry::OneShotConfig {
            total_budget: Duration::from_millis(1500),
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(60),
            json_timeout: Duration::from_millis(1500),
            probe_timeout: Duration::from_millis(1500),
            dial_timeout: Duration::from_millis(500),
            sleep_granularity: Duration::from_millis(10),
        }
    }

    fn http_json(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn http_text(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn status_ok() -> String {
        http_json(
            "200 OK",
            &json!({
                "actor_id": CALLER,
                "name": "Caller",
                "joined": [{"id": TING, "title": "Demo"}]
            })
            .to_string(),
        )
    }

    enum StubReply {
        Raw(String),
        DropAfterRead,
    }

    struct CapturedRequest {
        method: String,
        target: String,
        headers: String,
        body: String,
    }

    fn spawn_scripted_stub<F>(
        count: usize,
        handler: F,
    ) -> (
        String,
        Arc<Mutex<Vec<CapturedRequest>>>,
        thread::JoinHandle<()>,
    )
    where
        F: Fn(usize, &CapturedRequest) -> StubReply + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        let handle = thread::spawn(move || {
            for idx in 0..count {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let mut req_buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header_end = end + 4;
                        let headers = String::from_utf8_lossy(&req_buf[..end]);
                        let content_len = headers
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if req_buf.len() >= header_end + content_len {
                            break;
                        }
                    }
                }
                let end = req_buf
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .unwrap_or(req_buf.len());
                let header_str = String::from_utf8_lossy(&req_buf[..end]).into_owned();
                let first_line = header_str.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let body = if end + 4 <= req_buf.len() {
                    String::from_utf8_lossy(&req_buf[end + 4..]).into_owned()
                } else {
                    String::new()
                };
                let req = CapturedRequest {
                    method,
                    target,
                    headers: header_str,
                    body,
                };
                let reply = handler(idx, &req);
                cap_clone.lock().unwrap().push(req);
                match reply {
                    StubReply::Raw(raw) => {
                        let _ = stream.write_all(raw.as_bytes());
                        let _ = stream.flush();
                    }
                    StubReply::DropAfterRead => {
                        drop(stream);
                    }
                }
            }
        });
        (format!("http://{addr}"), captured, handle)
    }

    struct FlushFlagWriter {
        buf: Vec<u8>,
        flushed: Arc<AtomicBool>,
    }

    impl FlushFlagWriter {
        fn new(flushed: Arc<AtomicBool>) -> Self {
            Self {
                buf: Vec::new(),
                flushed,
            }
        }
    }

    impl Write for FlushFlagWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            if String::from_utf8_lossy(&self.buf).contains("lookup: ") {
                self.flushed.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    #[test]
    fn shell_quote_and_lookup_line_are_shell_safe() {
        let plain = format_lookup_command("https://ting.example", "claude:abc", "", TING, SVC, KEY);
        assert_eq!(
            plain,
            format!(
                "TING_URL=https://ting.example ting --identity claude:abc lookup {TING} {SVC} {KEY}"
            )
        );

        let tricky = format_lookup_command(
            "https://ting.example/path?a=1",
            "agent:a'b$(id)\x1b[31m",
            "",
            TING,
            SVC,
            KEY,
        );
        assert!(
            tricky.contains("--identity 'agent:a'\\''b$(id)\\u{1b}[31m'"),
            "{tricky}"
        );
        assert!(!tricky.contains('\x1b'));
    }

    #[test]
    fn generate_call_key_is_22_chars_and_unique() {
        let k1 = generate_call_key();
        let k2 = generate_call_key();
        assert_eq!(k1.len(), 22);
        assert!(is_valid_key(&k1));
        assert!(is_valid_key(&k2));
        assert_ne!(k1, k2);
    }

    #[test]
    fn run_rejects_short_name_and_bad_args_before_network() {
        let c = Client::test_for_services("http://127.0.0.1:1", "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();

        // Short name must never be run.
        let e = run_with_io(&c, "spawn", "{}", None, false, &mut out, &mut err).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("Nothing was sent"), "{msg}");
        assert!(msg.contains("ting commands"), "{msg}");
        assert!(err.is_empty(), "must not print lookup line on invalid ref");

        // SERVICE/NAME without @REVISION must never be run.
        let e = run_with_io(
            &c,
            &format!("{SVC}/spawn"),
            "{}",
            None,
            false,
            &mut out,
            &mut err,
        )
        .unwrap_err();
        assert!(e.to_string().contains("Nothing was sent"));

        // Invalid --request-id.
        let full = format!("{TING}/{SVC}/spawn@{REV}");
        let e = run_with_io(&c, &full, "{}", Some("short"), false, &mut out, &mut err).unwrap_err();
        assert!(e.to_string().contains("Nothing was sent"));

        // Duplicate keys in raw JSON args.
        let e = run_with_io(
            &c,
            &full,
            r#"{"name":"a","name":"b"}"#,
            None,
            false,
            &mut out,
            &mut err,
        )
        .unwrap_err();
        assert!(e.to_string().contains("Duplicate"));
        assert!(e.to_string().contains("Nothing was sent"));

        // Unsafe integer precision.
        let e = run_with_io(
            &c,
            &full,
            r#"{"n":9007199254740993}"#,
            None,
            false,
            &mut out,
            &mut err,
        )
        .unwrap_err();
        assert!(e.to_string().contains("safe precision"));
        assert!(e.to_string().contains("Nothing was sent"));

        // Non-object args.
        let e = run_with_io(&c, &full, "[1,2]", None, false, &mut out, &mut err).unwrap_err();
        assert!(e.to_string().contains("JSON object"));
        assert!(e.to_string().contains("Nothing was sent"));
    }

    #[test]
    fn run_flushes_recovery_line_to_stderr_strictly_before_post() {
        let flushed = Arc::new(AtomicBool::new(false));
        let seen_flushed_at_post = Arc::new(AtomicBool::new(false));
        let f_clone = Arc::clone(&flushed);
        let s_clone = Arc::clone(&seen_flushed_at_post);

        let (base, captured, handle) = spawn_scripted_stub(2, move |idx, req| {
            if idx == 0 {
                assert_eq!(req.method, "GET");
                assert_eq!(req.target, "/v1/status?view=joins");
                // Recovery line must NOT be flushed before status completes.
                assert!(!f_clone.load(Ordering::SeqCst));
                StubReply::Raw(status_ok())
            } else {
                assert_eq!(req.method, "POST");
                assert_eq!(req.target, format!("/v1/tings/{TING}/commands"));
                // Recovery line MUST already be written and flushed before POST arrives!
                s_clone.store(f_clone.load(Ordering::SeqCst), Ordering::SeqCst);
                StubReply::Raw(http_json(
                    "200 OK",
                    r#"{"state":"accepted","command":"spawn","text":"Starting \u001b[31mnova\u001b[0m.\r\nLine 2"}"#,
                ))
            }
        });

        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = FlushFlagWriter::new(Arc::clone(&flushed));
        let full = format!("{TING}/{SVC}/spawn@{REV}");
        run_with_io(
            &c,
            &full,
            r#"{"name":"nova","brief":"hi"}"#,
            Some(KEY),
            false,
            &mut out,
            &mut err,
        )
        .unwrap();
        handle.join().unwrap();

        assert!(
            seen_flushed_at_post.load(Ordering::SeqCst),
            "stderr lookup line must be flushed strictly before POST is sent"
        );
        let err_s = String::from_utf8(err.buf).unwrap();
        assert!(
            err_s.starts_with(&format!(
                "lookup: TING_URL={base} ting --identity claude:abc lookup {TING} {SVC} {KEY} (caller {CALLER})\n"
            )),
            "stderr: {err_s}"
        );
        let out_s = String::from_utf8(out).unwrap();
        assert!(out_s.contains("State    accepted"), "{out_s}");
        assert!(
            out_s.contains(&format!("Output from service {SVC}:")),
            "{out_s}"
        );
        assert!(out_s.contains("\\u{1b}[31mnova\\u{1b}[0m.\\r"), "{out_s}");
        assert!(!out_s.contains('\x1b'), "ESC must be escaped: {out_s:?}");
        assert!(!out_s.contains('\r'), "CR must be escaped: {out_s:?}");

        // Verify POST carried Idempotency-Key header and exact raw args JSON.
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(
            reqs[1]
                .headers
                .to_ascii_lowercase()
                .contains(&format!("idempotency-key: {KEY}").to_ascii_lowercase()),
            "{}",
            reqs[1].headers
        );
        assert_eq!(
            reqs[1].body,
            format!(r#"{{"ref":"{full}","args":{{"name":"nova","brief":"hi"}}}}"#)
        );
    }

    #[test]
    fn json_mode_emits_exact_wire_objects_for_commands_run_and_lookup() {
        let full = format!("{TING}/{SVC}/spawn@{REV}");
        let list_body = json!({
            "commands": [{
                "ref": full,
                "service": SVC,
                "name": "spawn",
                "summary": "Start an agent."
            }],
            "next": null
        })
        .to_string();
        let help_body = json!({
            "ref": full,
            "service": SVC,
            "name": "spawn",
            "doc": "Start an agent.",
            "params": [{"name": "role", "type": "enum", "values": ["worker", "reviewer"]}]
        })
        .to_string();
        let run_body = r#"{"state":"done","command":"spawn","text":"ok"}"#;
        let lookup_body =
            r#"{"state":"failed","command":"spawn","step":"submit","text":"not delivered"}"#;

        let l = list_body.clone();
        let h = help_body.clone();
        let (base, _cap, handle) = spawn_scripted_stub(5, move |idx, _| match idx {
            0 => StubReply::Raw(http_json("200 OK", &l)),
            1 => StubReply::Raw(http_json("200 OK", &h)),
            2 => StubReply::Raw(status_ok()),
            3 => StubReply::Raw(http_json("200 OK", run_body)),
            4 => StubReply::Raw(http_json("200 OK", lookup_body)),
            _ => unreachable!(),
        });

        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();

        commands_with_io(&c, None, Some(TING), true, &mut out, &mut err).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["commands"][0]["ref"], full);
        assert!(v["next"].is_null());

        out.clear();
        err.clear();
        commands_with_io(&c, Some(&full), Some(TING), true, &mut out, &mut err).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["params"][0]["values"], json!(["worker", "reviewer"]));

        out.clear();
        err.clear();
        run_with_io(&c, &full, "{}", Some(KEY), true, &mut out, &mut err).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v,
            json!({"state": "done", "command": "spawn", "text": "ok"})
        );
        assert!(
            String::from_utf8(err.clone())
                .unwrap()
                .contains(&format!("lookup {TING} {SVC} {KEY}"))
        );

        out.clear();
        err.clear();
        lookup_with_io(&c, TING, SVC, KEY, true, &mut out, &mut err).unwrap();
        handle.join().unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v,
            json!({"state": "failed", "command": "spawn", "step": "submit", "text": "not delivered"})
        );
    }

    #[test]
    fn run_formats_all_ting_error_classes_with_sent_status_and_next_command() {
        let full = format!("{TING}/{SVC}/spawn@{REV}");
        let cases: &[(&str, &str, &str, &str)] = &[
            (
                "403 Forbidden",
                r#"{"error":"forbidden","message":"Services require a general token"}"#,
                "Nothing was sent",
                "TING_TOKEN",
            ),
            (
                "409 Conflict",
                r#"{"error":"declaration_changed","message":"The command changed"}"#,
                "Nothing was sent",
                "ting commands",
            ),
            (
                "413 Payload Too Large",
                r#"{"error":"too_large","message":"Frame exceeds 128 KiB"}"#,
                "Nothing was sent",
                "ting run",
            ),
            (
                "422 Unprocessable Entity",
                r#"{"error":"invalid_args","message":"role must be one of: worker | reviewer"}"#,
                "Nothing was sent",
                "ting commands",
            ),
            (
                "504 Gateway Timeout",
                r#"{"error":"outcome_unknown","message":"No reply"}"#,
                "may have been sent",
                "lookup",
            ),
            (
                "502 Bad Gateway",
                r#"{"error":"service_error","message":"The service refused the call","service":{"code":2001,"message":"No agent \u202evega","data":{"name":"no_such_agent"}}}"#,
                "error 2001 (no_such_agent)",
                "Message from service",
            ),
        ];

        let replies: Vec<(String, String)> = cases
            .iter()
            .map(|(st, body, _, _)| ((*st).to_owned(), (*body).to_owned()))
            .collect();
        let (base, _cap, handle) = spawn_scripted_stub(cases.len() * 2, move |idx, _| {
            if idx % 2 == 0 {
                StubReply::Raw(status_ok())
            } else {
                let (st, body) = &replies[idx / 2];
                StubReply::Raw(http_json(st, body))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        for (_, _, expect_a, expect_b) in cases {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
            let msg = e.to_string();
            assert!(msg.contains(expect_a), "missing {expect_a:?} in {msg}");
            assert!(msg.contains(expect_b), "missing {expect_b:?} in {msg}");
            assert!(!msg.contains('\u{202e}'), "bidi must be escaped: {msg:?}");
        }
        handle.join().unwrap();
    }

    #[test]
    fn run_distinguishes_ting_busy_from_proxy_429_and_never_retries() {
        let full = format!("{TING}/{SVC}/spawn@{REV}");

        // 1. Ting's own 429 busy -> "Nothing was sent", single POST.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_json(
                    "429 Too Many Requests",
                    r#"{"error":"busy","message":"Service queue full"}"#,
                ))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("Ting is busy"), "{msg}");
        assert!(msg.contains("Nothing was sent"), "{msg}");

        // 2. Proxy 429 (plain text / non-Ting body) -> "Outcome is unknown", points to lookup, single POST.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_text("429 Too Many Requests", "rate limited by edge"))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("proxy or gateway"), "{msg}");
        assert!(msg.contains("Outcome is unknown"), "{msg}");
        assert!(msg.contains(&format!("lookup {TING} {SVC} {KEY}")), "{msg}");
    }

    #[test]
    fn run_distinguishes_structured_502_from_proxy_502_and_handles_dropped_or_malformed() {
        let full = format!("{TING}/{SVC}/spawn@{REV}");

        // 1. Structured 502 service_error (1002 key_reused) with control chars in service message.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_json(
                    "502 Bad Gateway",
                    r#"{"error":"service_error","message":"The service refused the call","service":{"code":1002,"message":"Bad \u001b[31margs\u001b[0m","data":{"name":"key_reused"}}}"#,
                ))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("error 1002 (key_reused)"), "{msg}");
        assert!(
            msg.contains(&format!("Message from service {SVC}:")),
            "{msg}"
        );
        assert!(msg.contains("\\u{1b}[31margs\\u{1b}[0m"), "{msg}");
        assert!(!msg.contains('\x1b'));
        assert!(msg.contains(&format!("lookup {TING} {SVC} {KEY}")), "{msg}");

        // 2. Proxy 502 HTML/text -> Outcome is unknown, never retries.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_text("502 Bad Gateway", "<html>502</html>"))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("Outcome is unknown"), "{msg}");
        assert!(msg.contains(&format!("lookup {TING} {SVC} {KEY}")), "{msg}");

        // 3. Dropped connection after POST -> Outcome unknown, single POST, points to lookup.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::DropAfterRead
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("Outcome unknown"), "{msg}");
        assert!(msg.contains(&format!("lookup {TING} {SVC} {KEY}")), "{msg}");

        // 4. Malformed 200 reply (`state: "none"` is forbidden for invoke!) -> Outcome unknown, single POST.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, _| {
            if idx == 0 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_json("200 OK", r#"{"state":"none"}"#))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let msg = e.to_string();
        assert!(msg.contains("Outcome unknown"), "{msg}");
        assert!(msg.contains("malformed reply"), "{msg}");
        assert!(msg.contains(&format!("lookup {TING} {SVC} {KEY}")), "{msg}");
    }

    #[test]
    fn run_and_commands_handle_old_server_404() {
        let full = format!("{TING}/{SVC}/spawn@{REV}");
        let (base, _captured, handle) = spawn_scripted_stub(3, |idx, _| {
            if idx == 0 {
                // `ting commands --in t-12345` -> old tingd JSON 404
                StubReply::Raw(http_json(
                    "404 Not Found",
                    r#"{"error":"not_found","message":"Not found"}"#,
                ))
            } else if idx == 1 {
                StubReply::Raw(status_ok())
            } else {
                StubReply::Raw(http_json(
                    "404 Not Found",
                    r#"{"error":"not_found","message":"Not found"}"#,
                ))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();

        let e = commands_with_io(&c, None, Some(TING), false, &mut out, &mut err).unwrap_err();
        assert!(e.to_string().contains("does not support services"), "{e}");
        assert!(e.to_string().contains("Nothing was sent"), "{e}");

        let e = run_with_io(&c, &full, "{}", Some(KEY), false, &mut out, &mut err).unwrap_err();
        handle.join().unwrap();
        assert!(e.to_string().contains("does not support services"), "{e}");
        assert!(e.to_string().contains("Nothing was sent"), "{e}");
    }

    #[test]
    fn commands_walks_pages_shows_enums_and_disambiguates_by_service() {
        let page1 = json!({
            "commands": [{
                "ref": format!("{TING}/{SVC}/spawn@{REV}"),
                "service": SVC,
                "name": "spawn",
                "summary": "Start an agent\x1b[31m."
            }],
            "next": "cur1"
        })
        .to_string();
        // Empty intermediate page with cursor!
        let page2 = json!({
            "commands": [],
            "next": "cur2"
        })
        .to_string();
        let page3 = json!({
            "commands": [{
                "ref": format!("{TING}/{SVC2}/spawn@{REV}"),
                "service": SVC2,
                "name": "spawn",
                "summary": "Other spawn."
            }],
            "next": null
        })
        .to_string();
        let help1 = json!({
            "ref": format!("{TING}/{SVC}/spawn@{REV}"),
            "service": SVC,
            "name": "spawn",
            "doc": "Start an agent.\n\nSecond paragraph.",
            "params": [
                {"name": "name", "type": "text", "required": true, "doc": "Agent name"},
                {"name": "role", "type": "enum", "values": ["worker", "reviewer"], "doc": "Role"}
            ]
        })
        .to_string();
        let help2 = json!({
            "ref": format!("{TING}/{SVC2}/spawn@{REV}"),
            "service": SVC2,
            "name": "spawn",
            "doc": "Other spawn.",
            "params": []
        })
        .to_string();

        let p1 = page1.clone();
        let p2 = page2.clone();
        let p3 = page3.clone();
        let h1 = help1.clone();
        let h2 = help2.clone();
        let reqs = Arc::new(AtomicUsize::new(0));
        let reqs_c = Arc::clone(&reqs);
        // 5 requests for listing (3 pages + 2 help) + 3 pages for ambiguous bare name + 1 for disambiguated help = 9
        let (base, _cap, handle) = spawn_scripted_stub(9, move |_, req| {
            reqs_c.fetch_add(1, Ordering::SeqCst);
            if req.target == format!("/v1/tings/{TING}/commands") {
                StubReply::Raw(http_json("200 OK", &p1))
            } else if req.target == format!("/v1/tings/{TING}/commands?cursor=cur1") {
                StubReply::Raw(http_json("200 OK", &p2))
            } else if req.target == format!("/v1/tings/{TING}/commands?cursor=cur2") {
                StubReply::Raw(http_json("200 OK", &p3))
            } else if req.target == format!("/v1/tings/{TING}/commands/{SVC}/spawn") {
                StubReply::Raw(http_json("200 OK", &h1))
            } else if req.target == format!("/v1/tings/{TING}/commands/{SVC2}/spawn") {
                StubReply::Raw(http_json("200 OK", &h2))
            } else {
                panic!("unexpected target {}", req.target);
            }
        });

        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();

        // 1. Listing walks all 3 pages (including empty middle page), escapes summary, shows enum values.
        commands_with_io(&c, None, Some(TING), false, &mut out, &mut err).unwrap();
        let out_s = String::from_utf8(out.clone()).unwrap();
        assert!(
            out_s.contains(&format!("{TING}/{SVC}/spawn@{REV}")),
            "{out_s}"
        );
        assert!(
            out_s.contains(&format!("{TING}/{SVC2}/spawn@{REV}")),
            "{out_s}"
        );
        assert!(out_s.contains("one of: worker | reviewer"), "{out_s}");
        assert!(out_s.contains("\\u{1b}[31m."), "{out_s}");
        assert!(!out_s.contains('\x1b'));

        // 2. Bare name `spawn` offered by two services -> refuses with disambiguation hint.
        out.clear();
        err.clear();
        let e =
            commands_with_io(&c, Some("spawn"), Some(TING), false, &mut out, &mut err).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("multiple services"), "{msg}");
        assert!(msg.contains(&format!("ting commands {SVC}/spawn")), "{msg}");
        assert!(
            msg.contains(&format!("ting commands {SVC2}/spawn")),
            "{msg}"
        );

        // 3. Disambiguated SERVICE/NAME fetches exact help and shows enum values.
        let sel = format!("{SVC}/spawn");
        commands_with_io(&c, Some(&sel), Some(TING), false, &mut out, &mut err).unwrap();
        handle.join().unwrap();
        let out_s = String::from_utf8(out).unwrap();
        assert!(out_s.contains("role  one of: worker | reviewer"), "{out_s}");
        assert!(
            out_s.contains(&format!("Description (from service {SVC}):")),
            "{out_s}"
        );
    }

    #[test]
    fn lookup_rejects_accepted_and_never_auto_invokes() {
        // 1. Server returns forbidden `state: "accepted"` on lookup -> treated as invalid lookup reply, single GET.
        let (base, captured, handle) = spawn_scripted_stub(2, |idx, req| {
            assert_eq!(req.method, "GET", "lookup must never POST/invoke");
            if idx == 0 {
                StubReply::Raw(http_json(
                    "200 OK",
                    r#"{"state":"accepted","command":"spawn","text":"nope"}"#,
                ))
            } else {
                StubReply::Raw(http_json("200 OK", r#"{"state":"none"}"#))
            }
        });
        let c = Client::test_for_services(&base, "claude:abc", "", fast_cfg());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let e = lookup_with_io(&c, TING, SVC, KEY, false, &mut out, &mut err).unwrap_err();
        assert!(e.to_string().contains("No work was started"), "{e}");

        // 2. Lookup returning `none` succeeds, explains snapshot-only, never invokes.
        out.clear();
        err.clear();
        lookup_with_io(&c, TING, SVC, KEY, false, &mut out, &mut err).unwrap();
        handle.join().unwrap();
        assert_eq!(captured.lock().unwrap().len(), 2);
        let out_s = String::from_utf8(out).unwrap();
        let err_s = String::from_utf8(err).unwrap();
        assert!(out_s.contains("State    none"), "{out_s}");
        assert!(err_s.contains("snapshot only"), "{err_s}");
    }
}
