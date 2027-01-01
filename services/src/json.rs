//! Strict RFC 8259 JSON parsing (rejecting duplicate keys and unsafe integers on
//! the raw token stream before `serde_json::Value` conversion) and RFC 8785 (JCS)
//! canonicalization with IEEE 754 binary64 numeric formatting.

use crate::WireError;
use serde_json::{Map, Number, Value};
use std::fmt;

/// Maximum IEEE 754 binary64 / RFC 8259 §6 safe integer magnitude (`2^53 - 1`).
pub const MAX_SAFE_INTEGER: u64 = (1u64 << 53) - 1; // 9_007_199_254_740_991

/// Maximum JSON nesting depth accepted by the strict wire parser.
const MAX_JSON_DEPTH: usize = 128;

/// Error returned by strict no-duplicate-key / safe-number JSON parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonParseError {
    Syntax(String),
    DuplicateKey { key: String, in_args: bool },
    UnsafeNumber { token: String, in_args: bool },
}

impl From<JsonParseError> for WireError {
    fn from(err: JsonParseError) -> Self {
        match err {
            JsonParseError::Syntax(msg) => WireError::InvalidJson(msg),
            JsonParseError::DuplicateKey { key, in_args } => {
                WireError::DuplicateKey { key, in_args }
            }
            JsonParseError::UnsafeNumber {
                token,
                in_args: true,
            } => WireError::InvalidArgs(format!(
                "JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
            )),
            JsonParseError::UnsafeNumber {
                token,
                in_args: false,
            } => WireError::InvalidRequest(format!(
                "JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
            )),
        }
    }
}

impl fmt::Display for JsonParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(msg) => write!(f, "Invalid JSON: {msg}"),
            Self::DuplicateKey { key, .. } => write!(f, "Duplicate JSON key '{key}'"),
            Self::UnsafeNumber { token, .. } => write!(
                f,
                "JSON number '{token}' is outside RFC 8785 / IEEE 754 safe precision"
            ),
        }
    }
}

impl std::error::Error for JsonParseError {}

struct Parser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn syntax<T>(&self, msg: impl Into<String>) -> Result<T, JsonParseError> {
        Err(JsonParseError::Syntax(format!(
            "{} at byte {}",
            msg.into(),
            self.pos
        )))
    }

    fn parse_value(
        &mut self,
        depth: usize,
        in_params: bool,
        in_args: bool,
    ) -> Result<Value, JsonParseError> {
        if depth > MAX_JSON_DEPTH {
            return self.syntax("JSON nesting depth exceeded");
        }
        self.skip_ws();
        let Some(b) = self.peek() else {
            return self.syntax("unexpected end of JSON input");
        };
        match b {
            b'{' => self.parse_object(depth, in_params, in_args),
            b'[' => self.parse_array(depth, in_args),
            b'"' => self.parse_string().map(Value::String),
            b't' => self.expect_literal(b"true", Value::Bool(true)),
            b'f' => self.expect_literal(b"false", Value::Bool(false)),
            b'n' => self.expect_literal(b"null", Value::Null),
            b'-' | b'0'..=b'9' => self.parse_number(in_args),
            _ => self.syntax("unexpected character"),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: Value) -> Result<Value, JsonParseError> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            self.syntax("invalid JSON literal")
        }
    }

    fn parse_object(
        &mut self,
        depth: usize,
        in_params: bool,
        in_args: bool,
    ) -> Result<Value, JsonParseError> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = Map::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return self.syntax("expected object key string");
            }
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err(JsonParseError::DuplicateKey { key, in_args });
            }
            self.skip_ws();
            if self.next_byte() != Some(b':') {
                return self.syntax("expected ':' after object key");
            }
            let child_in_params = depth == 0 && key == "params";
            let child_in_args = in_args
                || (depth == 0 && key == "args")
                || (depth == 1 && in_params && key == "args");
            let val = self.parse_value(depth + 1, child_in_params, child_in_args)?;
            map.insert(key, val);
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b'}') => return Ok(Value::Object(map)),
                _ => return self.syntax("expected ',' or '}' in object"),
            }
        }
    }

    fn parse_array(&mut self, depth: usize, in_args: bool) -> Result<Value, JsonParseError> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut arr = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Value::Array(arr));
        }
        loop {
            let val = self.parse_value(depth + 1, false, in_args)?;
            arr.push(val);
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b']') => return Ok(Value::Array(arr)),
                _ => return self.syntax("expected ',' or ']' in array"),
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, JsonParseError> {
        let Some(slice) = self.bytes.get(self.pos..self.pos + 4) else {
            return self.syntax("incomplete \\u escape");
        };
        let mut val: u16 = 0;
        for &b in slice {
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u16,
                b'a'..=b'f' => (b - b'a' + 10) as u16,
                b'A'..=b'F' => (b - b'A' + 10) as u16,
                _ => return self.syntax("invalid hex digit in \\u escape"),
            };
            val = (val << 4) | digit;
        }
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, JsonParseError> {
        self.pos += 1; // '"'
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                out.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return self.syntax("unescaped control character in string");
            }
            if b == b'\\' {
                out.push_str(&self.input[chunk_start..self.pos]);
                self.pos += 1;
                let Some(esc) = self.next_byte() else {
                    return self.syntax("unterminated escape sequence");
                };
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.pos + 2 > self.bytes.len()
                                || &self.bytes[self.pos..self.pos + 2] != b"\\u"
                            {
                                return self.syntax("lone high surrogate in string");
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return self.syntax("invalid low surrogate in string");
                            }
                            let cp =
                                0x10000 + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp).ok_or_else(|| {
                                JsonParseError::Syntax("invalid surrogate".into())
                            })?;
                            out.push(ch);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return self.syntax("lone low surrogate in string");
                        } else {
                            let ch = char::from_u32(code as u32)
                                .ok_or_else(|| JsonParseError::Syntax("invalid unicode".into()))?;
                            out.push(ch);
                        }
                    }
                    _ => return self.syntax("invalid escape character"),
                }
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        self.syntax("unterminated JSON string")
    }

    fn parse_number(&mut self, in_args: bool) -> Result<Value, JsonParseError> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return self.syntax("invalid JSON number"),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.syntax("expected digit after decimal point");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return self.syntax("expected digit in exponent");
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let token = &self.input[start..self.pos];
        if !is_float {
            // Inspect original integer token before any float conversion.
            // Reject integers outside the RFC 8259 §6 IEEE 754 safe range [-(2^53-1), 2^53-1].
            let Ok(v) = token.parse::<i64>() else {
                return Err(JsonParseError::UnsafeNumber {
                    token: token.to_owned(),
                    in_args,
                });
            };
            if v.unsigned_abs() > MAX_SAFE_INTEGER {
                return Err(JsonParseError::UnsafeNumber {
                    token: token.to_owned(),
                    in_args,
                });
            }
            return Ok(Value::Number(Number::from(v)));
        }
        // Decimal/exponent token: parse via Rust's exact IEEE 754 binary64 parser.
        let Ok(f) = token.parse::<f64>() else {
            return self.syntax("invalid floating-point number");
        };
        if !f.is_finite() {
            return Err(JsonParseError::UnsafeNumber {
                token: token.to_owned(),
                in_args,
            });
        }
        let Some(num) = Number::from_f64(f) else {
            return Err(JsonParseError::UnsafeNumber {
                token: token.to_owned(),
                in_args,
            });
        };
        Ok(Value::Number(num))
    }
}

/// Parses a JSON string into a `serde_json::Value`, rejecting duplicate object
/// keys at every nesting level (including Unicode-escaped equivalents), rejecting
/// integer tokens outside `[-(2^53 - 1), 2^53 - 1]` before float conversion,
/// parsing decimal/exponent tokens with exact IEEE 754 binary64 rounding, and
/// rejecting trailing bytes.
pub fn parse_no_duplicate_keys(input: &str) -> Result<Value, JsonParseError> {
    let mut parser = Parser::new(input);
    let val = parser.parse_value(0, false, false)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return parser.syntax("trailing data after JSON value");
    }
    Ok(val)
}

/// Byte-slice variant of [`parse_no_duplicate_keys`].
pub fn parse_slice_no_duplicate_keys(bytes: &[u8]) -> Result<Value, JsonParseError> {
    let s = std::str::from_utf8(bytes)
        .map_err(|e| JsonParseError::Syntax(format!("Invalid UTF-8: {e}")))?;
    parse_no_duplicate_keys(s)
}

/// Returns `true` iff `n` is a finite JSON number within the RFC 8259 §6 safe
/// integer range (for integer values) or finite IEEE 754 binary64 (for floats).
pub fn is_rfc8785_safe_number(n: &Number) -> bool {
    if let Some(u) = n.as_u64() {
        return u <= MAX_SAFE_INTEGER;
    }
    if let Some(i) = n.as_i64() {
        return i.unsigned_abs() <= MAX_SAFE_INTEGER;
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
/// Rejects integers outside `[-(2^53 - 1), 2^53 - 1]` and non-finite numbers.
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

        let err = parse_no_duplicate_keys(
            r#"{"jsonrpc":"2.0","id":1,"method":"invoke","params":{"args":{"x":1,"x":2}}}"#,
        )
        .unwrap_err();
        assert_eq!(
            err,
            JsonParseError::DuplicateKey {
                key: "x".into(),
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
    fn rejects_unsafe_and_beyond_machine_range_integers_before_float_conversion() {
        // Exact safe boundaries accepted (both signs)
        assert_eq!(
            canonicalize_jcs(&parse_no_duplicate_keys("9007199254740991").unwrap()).unwrap(),
            "9007199254740991"
        );
        assert_eq!(
            canonicalize_jcs(&parse_no_duplicate_keys("-9007199254740991").unwrap()).unwrap(),
            "-9007199254740991"
        );
        assert_eq!(
            canonicalize_jcs(&parse_no_duplicate_keys("-0").unwrap()).unwrap(),
            "0"
        );

        // Just past safe boundary and beyond u64/i64 machine range (both signs) rejected
        for bad in [
            "9007199254740992",
            "-9007199254740992",
            "9007199254740993",
            "-9007199254740993",
            "18446744073709551615",
            "18446744073709551616",
            "18446744073709551617",
            "-9223372036854775808",
            "-9223372036854775809",
            "999999999999999999999999999999",
            "-999999999999999999999999999999",
            "1e309",
            "-1e309",
        ] {
            let http_raw = format!(r#"{{"ref":"x","args":{{"count":{bad}}}}}"#);
            assert_eq!(
                parse_no_duplicate_keys(&http_raw).unwrap_err(),
                JsonParseError::UnsafeNumber {
                    token: bad.into(),
                    in_args: true
                },
                "expected UnsafeNumber(in_args=true) for {bad}"
            );

            let rpc_raw = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"invoke","params":{{"args":{{"count":{bad}}}}}}}"#
            );
            assert_eq!(
                parse_no_duplicate_keys(&rpc_raw).unwrap_err(),
                JsonParseError::UnsafeNumber {
                    token: bad.into(),
                    in_args: true
                },
                "expected RPC UnsafeNumber(in_args=true) for {bad}"
            );
        }
    }

    #[test]
    fn rfc8785_numbers_and_round_trips() {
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
            // Round-trip back through our strict parser (using exact f64::from_str)
            // for float tokens and safe integer tokens.
            let reparsed = if expected.contains(['.', 'e', 'E'])
                || expected
                    .parse::<i64>()
                    .is_ok_and(|i| i.unsigned_abs() <= MAX_SAFE_INTEGER)
            {
                parse_no_duplicate_keys(&formatted).unwrap()
            } else {
                // e.g. 1e20 formats as 21-digit integer string "100000000000000000000";
                // parse via exponent form to verify binary64 canonicalization.
                parse_no_duplicate_keys("1e20").unwrap()
            };
            assert_eq!(canonicalize_jcs(&reparsed).unwrap(), expected);
        }

        // 1 and 1.0 canonicalize identically, as do 0 and -0.0
        let a = parse_no_duplicate_keys(r#"{"b":1.0,"a":-0.0}"#).unwrap();
        let b = parse_no_duplicate_keys(r#"{"a":0,"b":1}"#).unwrap();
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
        // Verify surrogate pair parsing in our strict parser
        let parsed = parse_no_duplicate_keys(r#"{"emoji":"\uD83D\uDE00"}"#).unwrap();
        assert_eq!(parsed["emoji"], "\u{1F600}");
        // Lone surrogates and unescaped control chars rejected
        assert!(parse_no_duplicate_keys(r#"{"bad":"\uD800"}"#).is_err());
        assert!(parse_no_duplicate_keys(r#"{"bad":"\uDC00"}"#).is_err());
        assert!(parse_no_duplicate_keys("{\"bad\":\"\x01\"}").is_err());
    }

    #[test]
    fn malformed_unicode_escapes_crossing_multibyte_utf8_boundaries_return_syntax_error() {
        // Every case places a multibyte UTF-8 character across the 4-byte \uXXXX window
        // (both primary escape and low-surrogate escape, in values and object keys)
        // and must return JsonParseError::Syntax without panicking.
        for bad in [
            r#"{"a":"\u123é"}"#,
            r#"{"a":"\u12é"}"#,
            r#"{"a":"\u123😀"}"#,
            r#"{"a":"\u1😀"}"#,
            r#"{"a":"\u😀"}"#,
            r#"{"a":"\uD83D\u123é"}"#,
            r#"{"a":"\uD83D\u12é"}"#,
            r#"{"a":"\uD83D\u123😀"}"#,
            r#"{"a":"\uD83D\u😀"}"#,
            r#"{"\u123é":1}"#,
            r#"{"\uD83D\u123é":1}"#,
            r#"{"a":"\u12"#,
            r#"{"a":"\uD83D\u12"#,
        ] {
            let err = parse_no_duplicate_keys(bad).unwrap_err();
            assert!(
                matches!(err, JsonParseError::Syntax(_)),
                "expected Syntax error for {bad:?}, got {err:?}"
            );
        }
    }
}
