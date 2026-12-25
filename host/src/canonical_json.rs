//! RFC 8785 (JCS) canonical JSON and the value normalizer for typed property values
//! (ADR-0136 D2). The canonical bytes are what the ETag, the equality filter and the keyset
//! cursor compare, so two hosts agree on them.

use serde_json::{Number, Value};

/// The member name serde_json's `raw_value` machinery reserves: deserializing into `Value` re-parses the string
/// under it, so no stored value or property name may carry it.
pub(crate) const RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

/// Largest integer magnitude a property value may carry: 2^53 - 1 (ADR-0136 D2).
const MAX_SAFE: i64 = 9_007_199_254_740_991;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CanonicalError(pub(crate) String);

impl std::fmt::Display for CanonicalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn err<T>(m: &str) -> Result<T, CanonicalError> {
    Err(CanonicalError(m.to_string()))
}

/// Fold `3.0` to `3` and `-0` to `0`; refuse an integer outside ±(2^53-1) anywhere in the tree, a
/// top-level `null` (a nested `null` is data), any string or member name holding U+0000 (#863:
/// PostgreSQL text/jsonb cannot store it, so no store may), and the member name [`RAW_VALUE_KEY`].
pub(crate) fn normalize_value(v: Value) -> Result<Value, CanonicalError> {
    if v.is_null() {
        return err("a property value may not be null");
    }
    norm(v, 1)
}

/// Does any string or member name in `v` hold U+0000? (The same rule `normalize_value` refuses.)
pub(crate) fn contains_nul(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains('\0'),
        Value::Array(a) => a.iter().any(contains_nul),
        Value::Object(o) => o.iter().any(|(k, x)| k.contains('\0') || contains_nul(x)),
        _ => false,
    }
}

/// Deepest nesting a property value may carry. Every store wraps a value in a few more levels of its
/// own JSON (manifest, row, attrs map) and `serde_json` stops at 128, so the bound leaves them room.
pub const MAX_VALUE_DEPTH: usize = 64;

fn norm(v: Value, depth: usize) -> Result<Value, CanonicalError> {
    if depth > MAX_VALUE_DEPTH && matches!(v, Value::Array(_) | Value::Object(_)) {
        return err("a property value nests deeper than 64 levels");
    }
    Ok(match v {
        Value::Number(n) => Value::Number(norm_number(&n)?),
        Value::Array(a) => Value::Array(a.into_iter().map(|x| norm(x, depth + 1)).collect::<Result<_, _>>()?),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, v)| {
                    if k.contains('\0') {
                        return err("a member name contains U+0000, which is not allowed");
                    }
                    if k == RAW_VALUE_KEY {
                        return err(&format!("reserved member name \"{RAW_VALUE_KEY}\""));
                    }
                    Ok((k, norm(v, depth + 1)?))
                })
                .collect::<Result<_, CanonicalError>>()?,
        ),
        Value::String(s) if s.contains('\0') => return err("a string contains U+0000, which is not allowed"),
        other => other,
    })
}

fn norm_number(n: &Number) -> Result<Number, CanonicalError> {
    if let Some(i) = n.as_i64() {
        return if i.unsigned_abs() <= MAX_SAFE as u64 { Ok(n.clone()) } else { err("integer outside +-(2^53-1)") };
    }
    if n.is_u64() {
        return err("integer outside +-(2^53-1)");
    }
    match n.as_f64() {
        Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() <= MAX_SAFE as f64 => Ok(Number::from(f as i64)),
        // A value rule, not a literal rule: every double of magnitude >= 2^53 is a whole number past
        // the safe range (so `1e21` is refused too; serde_json keeps no literal form to tell them apart).
        Some(f) if f.is_finite() && f.fract() != 0.0 => Ok(n.clone()),
        Some(f) if f.is_finite() => err("integer outside +-(2^53-1)"),
        _ => err("non-finite number"),
    }
}

/// Where the canonical writer puts its text: a buffer, or a count of the bytes.
trait Sink {
    fn push_str(&mut self, s: &str);
    fn push(&mut self, c: char);
}

impl Sink for String {
    fn push_str(&mut self, s: &str) {
        String::push_str(self, s);
    }
    fn push(&mut self, c: char) {
        String::push(self, c);
    }
}

struct ByteCount(usize);

impl Sink for ByteCount {
    fn push_str(&mut self, s: &str) {
        self.0 += s.len();
    }
    fn push(&mut self, c: char) {
        self.0 += c.len_utf8();
    }
}

/// The RFC 8785 canonical form of `v`.
pub(crate) fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, &mut out);
    out
}

/// The length in bytes of [`canonical_json`], without building it.
pub(crate) fn canonical_json_len(v: &Value) -> usize {
    let mut out = ByteCount(0);
    write_value(v, &mut out);
    out.0
}

/// [`canonical_json`] of an attribute map, without cloning it into a `Value` first.
pub(crate) fn canonical_json_map(m: &std::collections::BTreeMap<String, Value>) -> Vec<u8> {
    let mut out = String::new();
    write_map(m.iter().map(|(k, v)| (k.as_str(), v)).collect(), &mut out);
    out.into_bytes()
}

fn write_map(mut entries: Vec<(&str, &Value)>, out: &mut impl Sink) {
    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    out.push('{');
    for (i, (k, x)) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write_string(k, out);
        out.push(':');
        write_value(x, out);
    }
    out.push('}');
}

fn write_value(v: &Value, out: &mut impl Sink) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => write_number(n, out),
        Value::String(s) => write_string(s, out),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(x, out);
            }
            out.push(']');
        }
        Value::Object(o) => write_map(o.iter().map(|(k, v)| (k.as_str(), v)).collect(), out),
    }
}

fn write_string(s: &str, out: &mut impl Sink) {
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

/// Total: `normalize_value` is the one place a value is refused. An integer keeps its digits as they are.
fn write_number(n: &Number, out: &mut impl Sink) {
    match n.as_f64() {
        Some(f) if n.is_f64() && f.is_finite() => out.push_str(&es6_f64(f)),
        _ => out.push_str(&n.to_string()),
    }
}

/// ECMAScript `Number::toString` for a finite double (RFC 8785 section 3.2.2.3). `ryu` yields the
/// shortest round-trip digits with ties to even, which is what ES6 specifies; this lays them out.
fn es6_f64(f: f64) -> String {
    if f == 0.0 {
        return "0".into();
    }
    let mut buf = ryu::Buffer::new();
    let text = buf.format_finite(f.abs());
    let (mant, exp) = text.split_once('e').unwrap_or((text, "0"));
    let point = mant.find('.').unwrap_or(mant.len()) as i32;
    let all: String = mant.chars().filter(|c| *c != '.').collect();
    let lead = all.len() - all.trim_start_matches('0').len();
    let digits = all.trim_start_matches('0').trim_end_matches('0').to_string();
    let k = digits.len() as i32;
    let n = point - lead as i32 + exp.parse::<i32>().unwrap_or(0);
    let mut s = if f < 0.0 { "-".to_string() } else { String::new() };
    if k <= n && n <= 21 {
        s.push_str(&digits);
        s.push_str(&"0".repeat((n - k) as usize));
    } else if 0 < n && n <= 21 {
        s.push_str(&digits[..n as usize]);
        s.push('.');
        s.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        s.push_str("0.");
        s.push_str(&"0".repeat((-n) as usize));
        s.push_str(&digits);
    } else {
        let e = n - 1;
        s.push_str(&digits[..1]);
        if k > 1 {
            s.push('.');
            s.push_str(&digits[1..]);
        }
        s.push('e');
        s.push(if e < 0 { '-' } else { '+' });
        s.push_str(&e.abs().to_string());
    }
    s
}
