//! RFC 8785 canonical JSON for the `json` feature (mirrors `host/src/canonical_json.rs`; the SDK
//! must not depend on the host crate). The host re-normalizes on write, so this only has to emit the
//! same bytes for the values a guest builds.

use serde_json::{Number, Value};

pub(crate) fn canonical(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, &mut out);
    out
}

fn write_value(v: &Value, out: &mut String) {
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
        Value::Object(o) => {
            let mut entries: Vec<_> = o.iter().collect();
            // Keys sort by UTF-16 code units, not bytes.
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

fn write_number(n: &Number, out: &mut String) {
    if n.is_i64() || n.is_u64() {
        out.push_str(&n.to_string());
    } else {
        // A `Value` cannot hold NaN/inf.
        out.push_str(&es6_f64(n.as_f64().unwrap_or(0.0)));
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

#[cfg(test)]
mod tests {
    use super::canonical;
    use serde_json::json;

    #[test]
    fn rfc8785_vectors() {
        assert_eq!(canonical(&json!({"b": 1, "a": [true, null, "x"]})), r#"{"a":[true,null,"x"],"b":1}"#);
        // UTF-16 order: U+FF5E (BMP) sorts after U+1F600 (surrogate pair D83D...).
        assert_eq!(canonical(&json!({"\u{ff5e}": 1, "\u{1f600}": 2})), "{\"\u{1f600}\":2,\"\u{ff5e}\":1}");
        assert_eq!(canonical(&json!("a\"\\\n\u{1}")), r#""a\"\\\n\u0001""#);
        for (f, want) in [
            (1.5, "1.5"),
            (3.0, "3"),
            (-0.0, "0"),
            (1e21, "1e+21"),
            (1e-7, "1e-7"),
            (0.000001, "0.000001"),
            (123456789012345680000.0, "123456789012345680000"),
            (0.1, "0.1"),
        ] {
            assert_eq!(canonical(&json!(f)), want);
        }
        assert_eq!(canonical(&json!(9007199254740991i64)), "9007199254740991");
    }
}
