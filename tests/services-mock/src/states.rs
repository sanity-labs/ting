//! Call and lookup result forms (spec §5 state table) and their validation.

use serde_json::{Map, Value, json};

/// Which reply a result is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Call,
    Lookup,
}

pub fn accepted(command: &str, text: &str) -> Value {
    json!({"state": "accepted", "command": command, "text": text})
}

pub fn started(command: &str) -> Value {
    json!({"state": "started", "command": command})
}

pub fn done(command: &str, text: &str) -> Value {
    json!({"state": "done", "command": command, "text": text})
}

pub fn failed(command: &str, step: &str, text: &str) -> Value {
    json!({"state": "failed", "command": command, "step": step, "text": text})
}

pub fn stranded(command: &str) -> Value {
    json!({"state": "stranded", "command": command})
}

pub fn none() -> Value {
    json!({"state": "none"})
}

/// `(state, allowed in call, allowed in lookup, required fields)`.
const TABLE: &[(&str, bool, bool, &[&str])] = &[
    ("accepted", true, false, &["command", "text"]),
    ("started", true, true, &["command"]),
    ("done", true, true, &["command", "text"]),
    ("failed", true, true, &["command", "text", "step"]),
    ("stranded", true, true, &["command"]),
    ("none", false, true, &[]),
];

/// Checks a result against the state table: the state is known and allowed
/// for `kind`, every required field is a non-empty string, and nothing else
/// is present.
pub fn validate(result: &Value, kind: Kind) -> Result<(), String> {
    let obj: &Map<String, Value> = result.as_object().ok_or("result is not an object")?;
    let state = obj
        .get("state")
        .and_then(Value::as_str)
        .ok_or("missing string `state`")?;
    let (_, call_ok, lookup_ok, required) = TABLE
        .iter()
        .find(|row| row.0 == state)
        .ok_or_else(|| format!("unknown state `{state}`"))?;
    let allowed = match kind {
        Kind::Call => *call_ok,
        Kind::Lookup => *lookup_ok,
    };
    if !allowed {
        return Err(format!(
            "state `{state}` is not allowed in a {kind:?} result"
        ));
    }
    for field in *required {
        match obj.get(*field).and_then(Value::as_str) {
            Some(s) if !s.is_empty() => {}
            _ => return Err(format!("state `{state}` requires string field `{field}`")),
        }
    }
    for key in obj.keys() {
        if key != "state" && !required.contains(&key.as_str()) {
            return Err(format!("state `{state}` does not allow field `{key}`"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_constructor_validates_for_its_kinds() {
        let call = [
            accepted("spawn", "Starting nova (worker)."),
            started("spawn"),
            done("status", "nova is running."),
            failed("spawn", "submit", "not delivered"),
            stranded("spawn"),
        ];
        for r in &call {
            validate(r, Kind::Call).unwrap_or_else(|e| panic!("{r}: {e}"));
        }
        let lookup = [
            started("spawn"),
            done("spawn", "x"),
            failed("spawn", "startup", "x"),
            stranded("spawn"),
            none(),
        ];
        for r in &lookup {
            validate(r, Kind::Lookup).unwrap_or_else(|e| panic!("{r}: {e}"));
        }
    }

    #[test]
    fn rejects_wrong_kind_missing_and_extra_fields() {
        assert!(validate(&accepted("spawn", "x"), Kind::Lookup).is_err());
        assert!(validate(&none(), Kind::Call).is_err());
        assert!(validate(&json!({"state": "done", "command": "spawn"}), Kind::Call).is_err());
        assert!(
            validate(
                &json!({"state": "failed", "command": "spawn", "text": "x"}),
                Kind::Lookup
            )
            .is_err()
        );
        assert!(
            validate(
                &json!({"state": "started", "command": "spawn", "text": "x"}),
                Kind::Call
            )
            .is_err()
        );
        assert!(validate(&json!({"state": "weird"}), Kind::Call).is_err());
        assert!(validate(&json!("done"), Kind::Call).is_err());
    }
}
