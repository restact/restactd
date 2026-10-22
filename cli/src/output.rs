//! What reaches the terminal. A server controls most of the text the CLI prints (verb names,
//! descriptions, Problem details, object values), so every such string is cleaned first.

use serde_json::Value;

fn is_unsafe(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t') || ('\u{7f}'..='\u{9f}').contains(&c)
}

/// `s` with every control character other than `\n` and `\t` replaced by U+FFFD: the C0 range
/// (including ESC and `\r`), DEL and the C1 range, which would otherwise let a server move the
/// cursor, rewrite earlier lines or set the window title.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if is_unsafe(c) { '\u{fffd}' } else { c })
        .collect()
}

/// `v` as JSON text that is safe to print: serde_json already escapes the C0 range, and DEL and
/// the C1 range are escaped here, so the text round-trips to the same value.
pub fn json_text(v: &Value, pretty: bool) -> String {
    let raw = if pretty {
        serde_json::to_string_pretty(v)
    } else {
        serde_json::to_string(v)
    }
    .unwrap_or_else(|_| "null".to_string());
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if ('\u{7f}'..='\u{9f}').contains(&c) {
            out.push_str(&format!("\\u{:04x}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_text_escapes_c1_and_round_trips() {
        let v = serde_json::json!({"a": "x\u{9b}y\u{7f}z\u{1b}"});
        let t = json_text(&v, false);
        assert!(!t.chars().any(is_unsafe), "{t:?}");
        assert_eq!(serde_json::from_str::<Value>(&t).unwrap(), v);
    }
}
