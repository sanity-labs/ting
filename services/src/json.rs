//! Strict JSON parsing (rejecting duplicate keys before `Value`) and RFC 8785 (JCS)
//! canonicalization with IEEE 754 binary64 numeric round-trip validation.

use crate::WireError;
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::cell::RefCell;
use std::fmt;

/// Error returned by strict no-duplicate-key JSON parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonParseError {
    Syntax(String),
    DuplicateKey { key: String, in_args: bool },
}

impl From<JsonParseError> for WireError {
    fn from(err: JsonParseError) -> Self {
        match err {
            JsonParseError::Syntax(msg) => WireError::InvalidJson(msg),
            JsonParseError::DuplicateKey { key, in_args } => {
                WireError::DuplicateKey { key, in_args }
            }
        }
    }
}

impl fmt::Display for JsonParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(msg) => write!(f, "Invalid JSON: {msg}"),
            Self::DuplicateKey { key, .. } => write!(f, "Duplicate JSON key '{key}'"),
        }
    }
}

impl std::error::Error for JsonParseError {}

struct DuplicateCapture {
    found: RefCell<Option<(String, bool)>>,
}

struct StrictSeed<'a> {
    capture: &'a DuplicateCapture,
    depth: usize,
    in_args: bool,
}

impl<'de, 'a> DeserializeSeed<'de> for StrictSeed<'a> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(StrictVisitor {
            capture: self.capture,
            depth: self.depth,
            in_args: self.in_args,
        })
    }
}

struct StrictVisitor<'a> {
    capture: &'a DuplicateCapture,
    depth: usize,
    in_args: bool,
}

impl<'de, 'a> Visitor<'de> for StrictVisitor<'a> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite JSON number"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictSeed {
            capture: self.capture,
            depth: self.depth + 1,
            in_args: self.in_args,
        })? {
            out.push(elem);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                *self.capture.found.borrow_mut() = Some((key.clone(), self.in_args));
                return Err(de::Error::custom(format!("duplicate key '{key}'")));
            }
            let child_in_args = self.in_args || (self.depth == 0 && key == "args");
            let val = map.next_value_seed(StrictSeed {
                capture: self.capture,
                depth: self.depth + 1,
                in_args: child_in_args,
            })?;
            out.insert(key, val);
        }
        Ok(Value::Object(out))
    }
}

/// Parses a JSON string into a `serde_json::Value`, rejecting duplicate object
/// keys at every nesting level (including Unicode-escaped equivalents) BEFORE
/// `Value` can collapse them, and rejecting trailing bytes.
pub fn parse_no_duplicate_keys(input: &str) -> Result<Value, JsonParseError> {
    let capture = DuplicateCapture {
        found: RefCell::new(None),
    };
    let mut de = serde_json::Deserializer::from_str(input);
    let seed = StrictSeed {
        capture: &capture,
        depth: 0,
        in_args: false,
    };
    match seed.deserialize(&mut de) {
        Ok(val) => {
            de.end()
                .map_err(|e| JsonParseError::Syntax(e.to_string()))?;
            Ok(val)
        }
        Err(e) => {
            if let Some((key, in_args)) = capture.found.into_inner() {
                return Err(JsonParseError::DuplicateKey { key, in_args });
            }
            Err(JsonParseError::Syntax(e.to_string()))
        }
    }
}

/// Byte-slice variant of [`parse_no_duplicate_keys`].
pub fn parse_slice_no_duplicate_keys(bytes: &[u8]) -> Result<Value, JsonParseError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|e| JsonParseError::Syntax(format!("Invalid UTF-8: {e}")))?;
    parse_no_duplicate_keys(s)
}

/// Checks whether a `u64` converts to IEEE 754 binary64 (`f64`) without precision loss.
fn u64_exact_in_f64(u: u64) -> bool {
    if u == 0 {
        return true;
    }
    let bits = 64 - u.leading_zeros();
    bits <= 53 || u.trailing_zeros() >= bits - 53
}

/// Returns `true` iff `n` is a finite JSON number that round-trips cleanly
/// through IEEE 754 binary64 (RFC 8785 / ECMAScript `Number`) without integer
/// precision truncation.
pub fn is_rfc8785_safe_number(n: &Number) -> bool {
    if let Some(u) = n.as_u64() {
        return u64_exact_in_f64(u);
    }
    if let Some(i) = n.as_i64() {
        return u64_exact_in_f64(i.unsigned_abs());
    }
    n.as_f64().is_some_and(f64::is_finite)
}

/// Formats a finite `f64` according to RFC 8785 §3.2.2.3 (ECMAScript `Number::toString`).
pub fn format_rfc8785_number(v: f64) -> Result<String, WireError> {
    if !v.is_finite() {
        return Err(WireError::InvalidArgs("JSON number must be finite".into()));
    }
    if v == 0.0 {
        // Handles both +0.0 and -0.0 per RFC 8785.
        return Ok("0".to_owned());
    }
    let negative = v.is_sign_negative();
    let abs = v.abs();

    // Use `serde_json`'s shortest-round-trip float serializer (zmij/Dragonbox)
    // rather than std `{:e}`, matching ECMAScript Number::toString digit selection.
    let raw = serde_json::to_string(&abs)
        .map_err(|_| WireError::InvalidArgs("Failed to format JSON number".into()))?;
    let (mantissa, base_exp) = match raw.find(['e', 'E']) {
        Some(idx) => {
            let e: i32 = raw[idx + 1..]
                .parse()
                .map_err(|_| WireError::InvalidArgs("Invalid number exponent".into()))?;
            (&raw[..idx], e)
        }
        None => (raw.as_str(), 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    let mut all = String::with_capacity(int_part.len() + frac_part.len());
    all.push_str(int_part);
    all.push_str(frac_part);
    let lead_zeros = all.bytes().take_while(|&b| b == b'0').count();
    let trimmed = all[lead_zeros..].trim_end_matches('0');
    if trimmed.is_empty() {
        return Ok("0".to_owned());
    }
    let digits = trimmed;
    let k = digits.len() as i32;
    let n = (int_part.len() as i32) - (lead_zeros as i32) + base_exp;
    let exp = n - 1;

    let mut out = String::with_capacity(32);
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(digits);
    } else if k == 1 {
        let sign = if exp >= 0 { '+' } else { '-' };
        out.push_str(digits);
        out.push('e');
        out.push(sign);
        out.push_str(&exp.unsigned_abs().to_string());
    } else {
        let sign = if exp >= 0 { '+' } else { '-' };
        out.push_str(&digits[..1]);
        out.push('.');
        out.push_str(&digits[1..]);
        out.push('e');
        out.push(sign);
        out.push_str(&exp.unsigned_abs().to_string());
    }
    Ok(out)
}

fn write_rfc8785_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_jcs(value: &Value, out: &mut String) -> Result<(), WireError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if !is_rfc8785_safe_number(n) {
                return Err(WireError::InvalidArgs(format!(
                    "Number {n} does not round-trip losslessly under RFC 8785"
                )));
            }
            let f = n
                .as_f64()
                .ok_or_else(|| WireError::InvalidArgs("JSON number out of f64 range".into()))?;
            out.push_str(&format_rfc8785_number(f)?);
        }
        Value::String(s) => write_rfc8785_string(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, elem) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_jcs(elem, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            // RFC 8785 §3.2.3: sort keys by UTF-16 code unit sequence.
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_rfc8785_string(k, out);
                out.push(':');
                write_jcs(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Serializes `value` into RFC 8785 (JSON Canonicalization Scheme) UTF-8 text.
/// Rejects integers that cannot round-trip losslessly through IEEE 754 `f64`.
pub fn canonicalize_jcs(value: &Value) -> Result<String, WireError> {
    let mut out = String::new();
    write_jcs(value, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_duplicate_keys_at_any_depth_including_unicode_escapes() {
        let err = parse_no_duplicate_keys(r#"{"a":1,"a":2}"#).unwrap_err();
        assert_eq!(
            err,
            JsonParseError::DuplicateKey {
                key: "a".into(),
                in_args: false
            }
        );

        let err = parse_no_duplicate_keys(r#"{"a":1,"\u0061":2}"#).unwrap_err();
        assert_eq!(
            err,
            JsonParseError::DuplicateKey {
                key: "a".into(),
                in_args: false
            }
        );

        let err = parse_no_duplicate_keys(r#"{"ref":"x","args":{"name":"nova","name":"vega"}}"#)
            .unwrap_err();
        assert_eq!(
            err,
            JsonParseError::DuplicateKey {
                key: "name".into(),
                in_args: true
            }
        );

        let err = parse_no_duplicate_keys(r#"{"list":[{"k":1,"k":2}]}"#).unwrap_err();
        assert_eq!(
            err,
            JsonParseError::DuplicateKey {
                key: "k".into(),
                in_args: false
            }
        );

        assert!(parse_no_duplicate_keys(r#"{"a":1} trailing"#).is_err());
    }

    #[test]
    fn rfc8785_numbers_and_round_trips() {
        // RFC 8785 Appendix B test vectors
        let cases: &[(f64, &str)] = &[
            (0.0, "0"),
            (-0.0, "0"),
            (1.0, "1"),
            (-1.0, "-1"),
            (4.50, "4.5"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (0.0000001, "1e-7"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1e30, "1e+30"),
            (1.5e21, "1.5e+21"),
            (333333333.3333333, "333333333.3333333"),
            (9007199254740991.0, "9007199254740991"),
            (-9007199254740991.0, "-9007199254740991"),
            (5e-324, "5e-324"),
            (f64::MAX, "1.7976931348623157e+308"),
            (0.30000000000000004, "0.30000000000000004"),
            (1e-23, "1e-23"),
            (1e23, "1e+23"),
            (9.999999999999997e-7, "9.999999999999997e-7"),
        ];
        for &(val, expected) in cases {
            let formatted = format_rfc8785_number(val).unwrap();
            assert_eq!(formatted, expected, "for {val:?}");
            // Round-trip back through JSON and re-canonicalize
            let reparsed: Value = serde_json::from_str(&formatted).unwrap();
            assert_eq!(canonicalize_jcs(&reparsed).unwrap(), expected);
        }

        // Non-round-trippable integers rejected
        let bad_pos: Value = serde_json::from_str("9007199254740993").unwrap();
        assert!(!is_rfc8785_safe_number(bad_pos.as_number().unwrap()));
        assert!(canonicalize_jcs(&bad_pos).is_err());

        let bad_neg: Value = serde_json::from_str("-9007199254740993").unwrap();
        assert!(!is_rfc8785_safe_number(bad_neg.as_number().unwrap()));
        assert!(canonicalize_jcs(&bad_neg).is_err());

        let bad_u64_max: Value = serde_json::from_str("18446744073709551615").unwrap();
        assert!(!is_rfc8785_safe_number(bad_u64_max.as_number().unwrap()));

        // Safe integers accepted
        let ok_safe: Value = serde_json::from_str("9007199254740991").unwrap();
        assert!(is_rfc8785_safe_number(ok_safe.as_number().unwrap()));
        assert_eq!(canonicalize_jcs(&ok_safe).unwrap(), "9007199254740991");

        // 1 and 1.0 canonicalize identically, as do 0 and -0.0
        let a: Value = serde_json::from_str(r#"{"b":1.0,"a":-0.0}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":0,"b":1}"#).unwrap();
        assert_eq!(canonicalize_jcs(&a).unwrap(), r#"{"a":0,"b":1}"#);
        assert_eq!(canonicalize_jcs(&a).unwrap(), canonicalize_jcs(&b).unwrap());
    }

    #[test]
    fn rfc8785_utf16_key_sorting_and_string_escaping() {
        // RFC 8785 §3.2.3: U+E000 (BMP, UTF-16 0xE000) sorts AFTER U+1F600 (surrogate pair 0xD83D 0xDE00),
        // even though in UTF-8 U+E000 < U+1F600.
        let val = json!({
            "\u{E000}": 1,
            "\u{1F600}": 2,
            "b": "line\n\t\u{0007}\"\\",
            "a": true
        });
        let canon = canonicalize_jcs(&val).unwrap();
        assert_eq!(
            canon,
            "{\"a\":true,\"b\":\"line\\n\\t\\u0007\\\"\\\\\",\"\u{1F600}\":2,\"\u{E000}\":1}"
        );
    }
}
