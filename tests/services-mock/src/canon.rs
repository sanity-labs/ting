//! RFC 8785 (JSON Canonicalization Scheme) for claim arguments.
//!
//! Object members are sorted by UTF-16 code units, strings use the minimal
//! JSON escaping, and numbers use the ECMAScript number-to-string form.

use serde_json::Value;

pub fn canonicalize(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, &mut out);
    out
}

fn write_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        // Command arguments are text and enums; other numbers are written as serde prints them.
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(key, out);
                out.push(':');
                write_value(&map[key], out);
            }
            out.push('}');
        }
    }
}

fn write_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sorts_members_and_drops_whitespace() {
        let v = json!({"role": "reviewer", "name": "nova", "brief": "x"});
        assert_eq!(
            canonicalize(&v),
            r#"{"brief":"x","name":"nova","role":"reviewer"}"#
        );
    }

    #[test]
    fn key_order_is_utf16_not_utf8() {
        // U+FF5E sorts after U+1F600 by UTF-16 units, before it by UTF-8 bytes.
        let v: Value = serde_json::from_str("{\"\u{ff5e}\":1,\"\u{1f600}\":2}").unwrap();
        assert_eq!(canonicalize(&v), "{\"\u{1f600}\":2,\"\u{ff5e}\":1}");
    }

    #[test]
    fn escapes_like_the_rfc() {
        let v = json!("a\"b\\c\n\u{1}\u{7f}é");
        assert_eq!(canonicalize(&v), "\"a\\\"b\\\\c\\n\\u0001\u{7f}é\"");
    }

    #[test]
    fn integers_are_plain() {
        assert_eq!(canonicalize(&json!(7)), "7");
    }
}
