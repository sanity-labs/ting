//! Validate the fields that a home uses as typed references, SQLite JSON and
//! native brief inputs. A valid peer signature authenticates its source, not a
//! reference to some other ting. Never interpret opaque command/result data.
use super::*;
use std::collections::BTreeSet;

fn event(s: &str) -> bool {
    valid(s, "msg-", 12) || valid(s, "evt-", 12)
}
fn actor(s: &str) -> bool {
    valid(s, "iam-", 5)
        || s == "system"
        || s.strip_prefix("automation-")
            .is_some_and(|r| valid(r, "res-", 8))
}
fn path(s: &str) -> bool {
    s == "/"
        || (s.starts_with('/')
            && s.len() <= 2048
            && !s.chars().any(char::is_control)
            && s[1..]
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != ".." && part.len() <= 255))
}
fn only(v: &Value, keys: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.keys().all(|k| keys.contains(&k.as_str())))
}
fn optional(v: &Value, ok: impl Fn(&str) -> bool) -> bool {
    v.is_null() || v.as_str().is_some_and(ok)
}
fn reference(v: &Value, ting: &str, id: &str) -> bool {
    v.as_str().and_then(|s| s.split_once('.')) == Some((ting, id))
}

pub(super) fn envelope(v: &Value, ting: &str, seq: i64, mode: Mode) -> bool {
    let Some(id) = v["id"].as_str().filter(|s| event(s)) else {
        return false;
    };
    only(
        v,
        &[
            "ting",
            "seq",
            "reference",
            "id",
            "sender",
            "sender_name",
            "type",
            "summary",
            "kind",
            "created_ms",
            "to",
            "thread_id",
            "reply_to",
            "has_body",
            "tldr",
            "resources",
            "cause",
            "workflow",
            "rule",
            "because",
            "command",
            "result",
        ],
    ) && v["ting"].as_str() == Some(ting)
        && v["seq"].as_i64() == Some(seq)
        && reference(&v["reference"], ting, id)
        && v["sender"].as_str().is_some_and(actor)
        && v["sender_name"].is_string()
        && v["type"]
            .as_str()
            .is_some_and(|t| !t.is_empty() && (t == "message") == valid(id, "msg-", 12))
        && v["created_ms"].is_i64()
        && v["has_body"].is_boolean()
        && optional(&v["thread_id"], |s| valid(s, "msg-", 12))
        && optional(&v["reply_to"], |s| {
            s.split_once('.')
                .is_some_and(|(t, id)| t == ting && valid(id, "msg-", 12))
        })
        && v["to"]
            .as_array()
            .is_some_and(|a| a.iter().all(|v| v.as_str().is_some_and(actor)))
        && match v.get("resources").filter(|v| !v.is_null()) {
            None => v["kind"] == "dm",
            Some(targets) => {
                mode == Mode::Full
                    && v["kind"] == "resource"
                    && targets.as_array().is_some_and(|a| {
                        a.iter().all(|t| {
                            only(t, &["id", "reference"])
                                && t["id"].as_str().is_some_and(|id| valid(id, "res-", 8))
                                && t["reference"]
                                    .as_str()
                                    .and_then(|s| s.split_once(':'))
                                    .is_some_and(|(source, p)| source == ting && path(p))
                        })
                    })
            }
        }
        && v.get("workflow").filter(|w| !w.is_null()).is_none_or(|w| {
            only(w, &["id", "state", "assignee", "description"])
                && matches!(
                    w["state"].as_str(),
                    Some("pending" | "in-progress" | "completed" | "cancelled")
                )
                && optional(&w["description"], |s| s.chars().count() <= 1024)
                && w["id"].as_str().is_some_and(|s| valid(s, "wf-", 8))
                && optional(&w["assignee"], actor)
        })
        && v.get("cause").is_none_or(|c| {
            only(c, &["run", "event", "root"])
                && c["run"].as_str().is_some_and(|s| valid(s, "run-", 16))
                && c["event"].as_str().is_some_and(event)
                && c["root"].as_str().is_some_and(event)
        })
}

pub(super) fn reasons(ting: &str, encoded: &str, reasons: &Value) -> bool {
    // Bound nested JSON separately: subscription_ids is a STRING in the outer
    // representation, and will later be parsed by both Rust and SQLite.
    if encoded.len() > MAX_BYTES {
        return false;
    }
    let Ok(ids) = serde_json::from_str::<Vec<&str>>(encoded) else {
        return false;
    };
    if !ids
        .iter()
        .all(|s| *s == "own" || valid(s, "wf-", 8) || valid(s, "sub-", 12))
    {
        return false;
    }
    let mut pending: BTreeSet<_> = ids.into_iter().collect();
    pending.remove("own");
    let Some(reasons) = reasons.as_array() else {
        return false;
    };
    for r in reasons {
        let Some(id) = r["id"].as_str() else {
            return false;
        };
        if id == "system" {
            if !only(r, &["id", "workflows", "because"])
                || !r["because"].is_string()
                || !r["workflows"].as_array().is_some_and(|a| {
                    !a.is_empty()
                        && a.iter().all(|v| {
                            v.as_str()
                                .is_some_and(|s| valid(s, "wf-", 8) && pending.remove(s))
                        })
                })
            {
                return false;
            }
        } else if !valid(id, "sub-", 12)
            || !pending.remove(id)
            || !only(
                r,
                &["ting", "reference", "id", "target", "events", "because"],
            )
            || r["ting"].as_str() != Some(ting)
            || !reference(&r["reference"], ting, id)
            || !r["target"]
                .as_str()
                .is_some_and(|s| valid(s, "res-", 8) || path(s))
            || !optional(&r["because"], |s| s.chars().count() <= 1024)
            || !r["events"].as_array().is_some_and(|a| {
                a.len() <= 32
                    && a.iter()
                        .all(|v| v.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 96))
            })
        {
            return false;
        }
    }
    pending.is_empty()
}
