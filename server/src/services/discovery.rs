//! Command discovery endpoints:
//! - `GET /v1/tings/{ting}/commands` (bounded paginated listing)
//! - `GET /v1/tings/{ting}/commands/{service}/{name}` (full command help)

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use std::collections::BTreeMap;
use std::ops::Bound;
use ting_services::{
    CommandRef, HelpCommandResponse, ListCommandItem, ListCommandsResponse, is_valid_iam_id,
    is_valid_name,
};

/// Fixed plaintext buffer size: 1 length byte + up to 47 payload bytes (max valid
/// `{iam}/{cmd}` is 9 + 1 + 32 = 42 bytes), zero-padded so neither content nor
/// length of any scanned IAM or command leaks through the continuation token.
const CURSOR_PLAINTEXT_LEN: usize = 48;
const CURSOR_NONCE_LEN: usize = aead::NONCE_LEN; // 12
const CURSOR_TAG_LEN: usize = 16; // ChaCha20-Poly1305 tag
const CURSOR_RAW_LEN: usize = CURSOR_NONCE_LEN + CURSOR_PLAINTEXT_LEN + CURSOR_TAG_LEN; // 76
/// Exact URL-safe unpadded base64 length of `CURSOR_RAW_LEN` (76 bytes -> 102 chars).
const ENCODED_CURSOR_LEN: usize = (CURSOR_RAW_LEN * 4).div_ceil(3);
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

fn cursor_aad(ting_id: &str, caller: &str, filters: &BTreeMap<String, String>) -> Vec<u8> {
    json!(["ting.service.cursor.v1", ting_id, caller, filters])
        .to_string()
        .into_bytes()
}

fn cursor_aead_key(key: &[u8; 32]) -> Result<LessSafeKey> {
    UnboundKey::new(&aead::CHACHA20_POLY1305, key)
        .map(LessSafeKey::new)
        .map_err(|_| unavailable())
}

fn encode_cursor(
    key: &[u8; 32],
    ting_id: &str,
    caller: &str,
    filters: &BTreeMap<String, String>,
    iam: &str,
    command: Option<&str>,
) -> Result<String> {
    let payload = match command {
        Some(cmd) => format!("{iam}/{cmd}"),
        None => iam.to_owned(),
    };
    let payload_bytes = payload.as_bytes();
    if payload_bytes.len() >= CURSOR_PLAINTEXT_LEN {
        return Err(unavailable());
    }
    let mut buf = Vec::with_capacity(CURSOR_PLAINTEXT_LEN + CURSOR_TAG_LEN);
    buf.push(payload_bytes.len() as u8);
    buf.extend_from_slice(payload_bytes);
    buf.resize(CURSOR_PLAINTEXT_LEN, 0);

    let nonce_bytes: [u8; CURSOR_NONCE_LEN] = OsRng.r#gen();
    let aad = cursor_aad(ting_id, caller, filters);
    let aead_key = cursor_aead_key(key)?;
    aead_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&aad),
            &mut buf,
        )
        .map_err(|_| unavailable())?;

    let mut raw = Vec::with_capacity(CURSOR_RAW_LEN);
    raw.extend_from_slice(&nonce_bytes);
    raw.extend_from_slice(&buf);
    debug_assert_eq!(raw.len(), CURSOR_RAW_LEN);
    let encoded = B64.encode(raw);
    debug_assert_eq!(encoded.len(), ENCODED_CURSOR_LEN);
    Ok(encoded)
}

fn decode_cursor(
    key: &[u8; 32],
    ting_id: &str,
    caller: &str,
    filters: &BTreeMap<String, String>,
    raw_cursor: &str,
) -> Result<CursorPos> {
    if raw_cursor.len() != ENCODED_CURSOR_LEN {
        return Err(invalid("Invalid cursor"));
    }
    let bytes = B64
        .decode(raw_cursor)
        .map_err(|_| invalid("Invalid cursor"))?;
    if bytes.len() != CURSOR_RAW_LEN {
        return Err(invalid("Invalid cursor"));
    }
    let nonce_bytes: [u8; CURSOR_NONCE_LEN] = bytes[..CURSOR_NONCE_LEN]
        .try_into()
        .map_err(|_| invalid("Invalid cursor"))?;
    let mut ciphertext = bytes[CURSOR_NONCE_LEN..].to_vec();
    let aad = cursor_aad(ting_id, caller, filters);
    let aead_key = cursor_aead_key(key)?;
    let plaintext = aead_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&aad),
            &mut ciphertext,
        )
        .map_err(|_| invalid("Stale or mismatched cursor"))?;
    if plaintext.len() != CURSOR_PLAINTEXT_LEN {
        return Err(invalid("Invalid cursor"));
    }
    let payload_len = plaintext[0] as usize;
    if payload_len == 0 || payload_len >= CURSOR_PLAINTEXT_LEN {
        return Err(invalid("Invalid cursor"));
    }
    if plaintext[1 + payload_len..].iter().any(|&b| b != 0) {
        return Err(invalid("Invalid cursor"));
    }
    let payload = std::str::from_utf8(&plaintext[1..1 + payload_len])
        .map_err(|_| invalid("Invalid cursor"))?;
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
                    2 + ENCODED_CURSOR_LEN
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

    let next = next_pos
        .map(|pos| {
            encode_cursor(
                &app.services.cursor_key,
                ting_id,
                &caller,
                &filters,
                &pos.iam,
                pos.command.as_deref(),
            )
        })
        .transpose()?;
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

/// Counts live, callable commands and services for each requested ting under an
/// already-held registry connection (`db`). Requires current caller membership
/// under `db`, omits counts if the services state lock is busy or poisoned, and
/// returns an empty map for restricted tokens or when no services are connected.
pub fn counts_for_tings(
    app: &App,
    db: &Connection,
    req: &api::Call,
    caller: &str,
    ting_ids: &[&str],
) -> BTreeMap<String, (usize, usize)> {
    #[cfg(test)]
    app.services.record_count_call_for_test(ting_ids);

    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    if req.auth.parent.is_some() || ting_ids.is_empty() {
        return counts;
    }
    // Lock order: caller already holds App.registry (`db`), now try services::Registry.state.
    let Ok(svc) = app.services.state.try_lock() else {
        return counts;
    };
    if svc.active.is_empty()
        || !svc.active.values().any(|a| {
            a.declaration
                .as_ref()
                .is_some_and(|d| !d.commands.is_empty())
        })
    {
        return counts;
    }
    if auth::user(db, req).is_err() {
        return counts;
    }
    let Ok(policy) = req.access(db, Some(caller)) else {
        return counts;
    };
    let requested: Vec<&str> = {
        let mut seen = std::collections::BTreeSet::new();
        for &id in ting_ids {
            if valid(id, "t-", 5) && policy.ting(id).is_ok() {
                seen.insert(id);
            }
        }
        seen.into_iter().collect()
    };
    if requested.is_empty() {
        return counts;
    }

    const SHARED_MEMBERS: &str = "
        SELECT m.agent_id, m.ting_id
        FROM joined_tings c
        JOIN tings t ON t.id = c.ting_id AND t.state = 'live'
        JOIN joined_tings m ON m.ting_id = c.ting_id
        WHERE c.agent_id = ?1
          AND c.ting_id IN (SELECT value FROM json_each(?2))";

    let requested_json = json!(requested).to_string();
    let mut matched: BTreeMap<&str, (&ActiveGeneration, usize, Vec<String>)> = BTreeMap::new();
    {
        let Ok(mut stmt) = db.prepare_cached(SHARED_MEMBERS) else {
            return counts;
        };
        let Ok(mut rows) = stmt.query(params![caller, requested_json]) else {
            return counts;
        };
        while let Ok(Some(row)) = rows.next() {
            let Ok(iam) = row.get_ref(0).and_then(|v| Ok(v.as_str()?)) else {
                continue;
            };
            let Some((iam_key, active)) = svc.active.get_key_value(iam) else {
                continue;
            };
            let Some(cmd_count) = active
                .declaration
                .as_ref()
                .map(|d| d.commands.len())
                .filter(|&n| n > 0)
            else {
                continue;
            };
            let Ok(ting_id) = row.get::<_, String>(1) else {
                continue;
            };
            matched
                .entry(iam_key.as_str())
                .or_insert_with(|| (active, cmd_count, Vec::new()))
                .2
                .push(ting_id);
        }
    }

    for (iam, (active, cmd_count, tings)) in matched {
        if check_service_auth(db, &active.req, iam, active.expires).is_err() {
            continue;
        }
        for ting_id in tings {
            let entry = counts.entry(ting_id).or_insert((0, 0));
            entry.0 += cmd_count;
            entry.1 += 1;
        }
    }
    counts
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
