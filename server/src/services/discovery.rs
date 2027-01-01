//! Command discovery endpoints:
//! - `GET /v1/tings/{ting}/commands` (bounded paginated listing)
//! - `GET /v1/tings/{ting}/commands/{service}/{name}` (full command help)

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::hmac;
use std::collections::BTreeMap;
use std::ops::Bound;
use subtle::ConstantTimeEq;
use ting_services::{
    CommandRef, HelpCommandResponse, ListCommandItem, ListCommandsResponse, is_valid_iam_id,
    is_valid_name,
};

const CURSOR_TAG_LEN: usize = 16;
const ENVELOPE_OVERHEAD: usize = r#"{"commands":[],"next":}"#.len();

#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorPos {
    iam: String,
    command: Option<String>,
}

fn cursor_filters(req: &api::Call) -> BTreeMap<String, String> {
    let mut filters = req.query.clone();
    filters.remove("cursor");
    filters
}

fn cursor_mac(
    key: &[u8; 32],
    ting_id: &str,
    caller: &str,
    filters: &BTreeMap<String, String>,
    payload: &str,
) -> [u8; CURSOR_TAG_LEN] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let input = json!([ting_id, caller, filters, payload]).to_string();
    let tag = hmac::sign(&k, input.as_bytes());
    let mut out = [0u8; CURSOR_TAG_LEN];
    out.copy_from_slice(&tag.as_ref()[..CURSOR_TAG_LEN]);
    out
}

fn encode_cursor(
    key: &[u8; 32],
    ting_id: &str,
    caller: &str,
    filters: &BTreeMap<String, String>,
    iam: &str,
    command: Option<&str>,
) -> String {
    let payload = match command {
        Some(cmd) => format!("{iam}/{cmd}"),
        None => iam.to_owned(),
    };
    let tag = cursor_mac(key, ting_id, caller, filters, &payload);
    let mut raw = Vec::with_capacity(payload.len() + CURSOR_TAG_LEN);
    raw.extend_from_slice(payload.as_bytes());
    raw.extend_from_slice(&tag);
    B64.encode(raw)
}

fn decode_cursor(
    key: &[u8; 32],
    ting_id: &str,
    caller: &str,
    filters: &BTreeMap<String, String>,
    raw_cursor: &str,
) -> Result<CursorPos> {
    let bytes = B64
        .decode(raw_cursor)
        .map_err(|_| invalid("Invalid cursor"))?;
    if bytes.len() <= CURSOR_TAG_LEN || bytes.len() > 64 {
        return Err(invalid("Invalid cursor"));
    }
    let (payload_bytes, tag) = bytes.split_at(bytes.len() - CURSOR_TAG_LEN);
    let payload = std::str::from_utf8(payload_bytes).map_err(|_| invalid("Invalid cursor"))?;
    let expected = cursor_mac(key, ting_id, caller, filters, payload);
    if !bool::from(tag.ct_eq(&expected)) {
        return Err(invalid("Stale or mismatched cursor"));
    }
    match payload.split_once('/') {
        Some((iam, cmd)) => {
            if !is_valid_iam_id(iam) || !is_valid_name(cmd) {
                return Err(invalid("Invalid cursor"));
            }
            Ok(CursorPos {
                iam: iam.to_owned(),
                command: Some(cmd.to_owned()),
            })
        }
        None => {
            if !is_valid_iam_id(payload) {
                return Err(invalid("Invalid cursor"));
            }
            Ok(CursorPos {
                iam: payload.to_owned(),
                command: None,
            })
        }
    }
}

/// Verifies caller authorization and live ting membership under `db`.
/// Absent, archived, inaccessible, and unjoined tings all return indistinguishable 404.
fn verify_caller_in_ting(db: &Connection, req: &api::Call, ting_id: &str) -> Result<String> {
    auth::user(db, req)?;
    policy::require(req.auth.parent.is_none())?;
    let caller = sessions::resolve(db, req, false)?.0;
    let policy = req.access(db, Some(&caller))?;
    if policy.ting(ting_id).is_err() {
        return Err(missing());
    }
    match sessions::target(db, ting_id, true) {
        Ok(()) => {}
        Err(Error(404 | 409, _, _)) => return Err(missing()),
        Err(e) => return Err(e),
    }
    if !is_member(db, &caller, ting_id)? {
        return Err(missing());
    }
    Ok(caller)
}

/// `GET /v1/tings/{ting}/commands`
pub fn list(app: &App, req: &api::Call, ting_id: &str) -> Result {
    // Lock order: App.registry first, then services::Registry.state.
    let db = app.db()?;
    let caller = verify_caller_in_ting(&db, req, ting_id)?;
    let filters = cursor_filters(req);
    let cursor = req
        .param("cursor")
        .map(|c| decode_cursor(&app.services.cursor_key, ting_id, &caller, &filters, c))
        .transpose()?;

    let cfg = app.services.config;
    let max_commands = cfg.max_list_commands;
    let max_bytes = cfg.max_list_bytes;
    let max_members = cfg.max_list_members;

    let svc = app.services.state.lock().map_err(|_| unavailable())?;
    let range_iter = match &cursor {
        None => svc
            .active
            .range::<str, _>((Bound::Unbounded, Bound::Unbounded)),
        Some(CursorPos {
            iam,
            command: Some(_),
        }) => svc
            .active
            .range::<str, _>((Bound::Included(iam.as_str()), Bound::Unbounded)),
        Some(CursorPos { iam, command: None }) => svc
            .active
            .range::<str, _>((Bound::Excluded(iam.as_str()), Bound::Unbounded)),
    };

    let mut iter = range_iter.peekable();
    let mut probed: usize = 0;
    let mut items: Vec<ListCommandItem> = Vec::new();
    let mut items_bytes: usize = 0;
    let mut last_finished_iam: Option<String> = None;
    let mut next_pos: Option<CursorPos> = None;

    'outer: while let Some((iam, active)) = iter.next() {
        probed += 1;
        let more_iams = iter.peek().is_some();

        let is_live_member = is_member(&db, iam, ting_id)?
            && check_service_auth(&db, &active.req, iam, active.expires).is_ok();

        if is_live_member
            && let Some(decl) = &active.declaration
            && !decl.commands.is_empty()
        {
            let cmd_range = match &cursor {
                Some(CursorPos {
                    iam: cursor_iam,
                    command: Some(last_cmd),
                }) if cursor_iam == iam => decl
                    .commands
                    .range::<str, _>((Bound::Excluded(last_cmd.as_str()), Bound::Unbounded)),
                _ => decl
                    .commands
                    .range::<str, _>((Bound::Unbounded, Bound::Unbounded)),
            };
            let mut cmd_iter = cmd_range.peekable();
            let mut emitted_in_iam: Option<String> = None;

            while let Some((cmd_name, spec)) = cmd_iter.next() {
                let more_cmds = cmd_iter.peek().is_some();
                let item = ListCommandItem {
                    reference: CommandRef {
                        ting: ting_id.to_owned(),
                        service: iam.clone(),
                        command: spec.name.clone(),
                        revision: decl.revision.clone(),
                    },
                    service: iam.clone(),
                    name: spec.name.clone(),
                    summary: spec.summary(),
                };
                let item_len = serde_json::to_vec(&item).map_err(|_| unavailable())?.len();
                let comma = usize::from(!items.is_empty());
                let new_items_bytes = items_bytes + comma + item_len;

                let has_more_after = more_cmds || more_iams;
                let next_field_len = if has_more_after {
                    let c = encode_cursor(
                        &app.services.cursor_key,
                        ting_id,
                        &caller,
                        &filters,
                        iam,
                        Some(cmd_name),
                    );
                    2 + c.len()
                } else {
                    4 // "null"
                };
                let projected_total = ENVELOPE_OVERHEAD + new_items_bytes + next_field_len;

                if items.len() >= max_commands || projected_total > max_bytes {
                    if let Some(prev_cmd) = emitted_in_iam {
                        next_pos = Some(CursorPos {
                            iam: iam.clone(),
                            command: Some(prev_cmd),
                        });
                    } else if let Some(prev_iam) = last_finished_iam {
                        next_pos = Some(CursorPos {
                            iam: prev_iam,
                            command: None,
                        });
                    } else if let Some(c) = &cursor {
                        // First command on a resumed page didn't fit in a tiny test cap.
                        next_pos = Some(c.clone());
                    }
                    break 'outer;
                }

                items.push(item);
                items_bytes = new_items_bytes;
                emitted_in_iam = Some(cmd_name.clone());
            }
        }

        last_finished_iam = Some(iam.clone());
        if more_iams && (items.len() >= max_commands || probed >= max_members) {
            next_pos = Some(CursorPos {
                iam: iam.clone(),
                command: None,
            });
            break;
        }
    }

    let next = next_pos.map(|pos| {
        encode_cursor(
            &app.services.cursor_key,
            ting_id,
            &caller,
            &filters,
            &pos.iam,
            pos.command.as_deref(),
        )
    });
    let resp = ListCommandsResponse {
        commands: items,
        next,
    };
    debug_assert!(
        serde_json::to_vec(&resp).is_ok_and(|b| b.len() <= max_bytes)
            && resp.commands.len() <= max_commands
    );
    serde_json::to_value(&resp).map_err(|_| unavailable())
}

/// `GET /v1/tings/{ting}/commands/{service}/{name}`
pub fn help(app: &App, req: &api::Call, ting_id: &str, service: &str, name: &str) -> Result {
    // Lock order: App.registry first, then services::Registry.state.
    let db = app.db()?;
    let _caller = verify_caller_in_ting(&db, req, ting_id)?;
    if !is_valid_iam_id(service) || !is_valid_name(name) {
        return Err(missing());
    }
    let svc = app.services.state.lock().map_err(|_| unavailable())?;
    let Some(active) = svc.active.get(service) else {
        return Err(missing());
    };
    if !is_member(&db, service, ting_id)?
        || check_service_auth(&db, &active.req, service, active.expires).is_err()
    {
        return Err(missing());
    }
    let Some(decl) = &active.declaration else {
        return Err(missing());
    };
    let Some(cmd) = decl.commands.get(name) else {
        return Err(missing());
    };
    let resp = HelpCommandResponse {
        reference: CommandRef {
            ting: ting_id.to_owned(),
            service: service.to_owned(),
            command: cmd.name.clone(),
            revision: decl.revision.clone(),
        },
        service: service.to_owned(),
        name: cmd.name.clone(),
        doc: cmd.doc.clone(),
        params: cmd.params.clone(),
    };
    serde_json::to_value(&resp).map_err(|_| unavailable())
}
