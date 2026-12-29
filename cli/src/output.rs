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
    s.chars().map(|c| if is_unsafe(c) { '\u{fffd}' } else { c }).collect()
}

fn is_line_unsafe(c: char) -> bool {
    is_unsafe(c)
        || matches!(c, '\n' | '\t')
        || ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
        || ('\u{200b}'..='\u{200f}').contains(&c)
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{61c}' | '\u{180e}')
        || ('\u{2060}'..='\u{2064}').contains(&c)
        || ('\u{206a}'..='\u{206f}').contains(&c)
        || ('\u{fff9}'..='\u{fffb}').contains(&c)
        || ('\u{e0000}'..='\u{e007f}').contains(&c)
}

/// `YYYY-MM-DD HH:MM:SS` in UTC for a Unix time.
pub fn utc_date_time(secs: u64) -> String {
    let (y, m, d) = crate::civil::date_from_days(i64::try_from(secs / 86_400).unwrap_or(0));
    let rem = secs % 86_400;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `YYYY-MM-DD HH:MM:SS UTC` for a Unix time.
pub fn utc(secs: u64) -> String {
    format!("{} UTC", utc_date_time(secs))
}

/// `s` cleaned for ONE line of human output: everything [`sanitize`] replaces, plus `\n` and
/// `\t`, the bidi controls (U+202A-U+202E, U+2066-U+2069) and the zero-width and format
/// characters (U+200B-U+200F, U+2028, U+2029, U+FEFF, U+061C, U+180E, U+2060-U+2064,
/// U+206A-U+206F, U+FFF9-U+FFFB and the tag block U+E0000-U+E007F), each by U+FFFD. A server value cannot
/// start a line of its own or reorder the text around it.
pub fn sanitize_line(s: &str) -> String {
    s.chars().map(|c| if is_line_unsafe(c) { '\u{fffd}' } else { c }).collect()
}

/// `s` with newlines kept (so a multi-line Problem detail stays readable) and each line cleaned
/// of everything [`sanitize_line`] removes except the newline itself. Every line after the first
/// is indented by two spaces, so a server line never starts at column 0 and cannot pass as a
/// `restact:` line of the CLI's own.
pub fn sanitize_text(s: &str) -> String {
    s.split('\n').map(sanitize_line).collect::<Vec<_>>().join("\n  ")
}

fn is_bidi(c: char) -> bool {
    ('\u{202a}'..='\u{202e}').contains(&c)
        || ('\u{2066}'..='\u{2069}').contains(&c)
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{61c}')
}

/// `v` as JSON text that is safe to print: serde_json already escapes the C0 range, and DEL and
/// the C1 range are escaped here, so the text round-trips to the same value. When stdout is a
/// terminal the bidi controls are escaped as well, since they would reorder the text on screen.
pub fn json_text(v: &Value, pretty: bool) -> String {
    use std::io::IsTerminal as _;
    json_text_for(v, pretty, std::io::stdout().is_terminal())
}

/// [`json_text`] with the terminal decision made by the caller.
pub(crate) fn json_text_for(v: &Value, pretty: bool, tty: bool) -> String {
    let raw = if pretty { serde_json::to_string_pretty(v) } else { serde_json::to_string(v) }
        .unwrap_or_else(|_| "null".to_string());
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if ('\u{7f}'..='\u{9f}').contains(&c) || (tty && is_bidi(c)) {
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
    fn a_line_shows_where_a_server_put_a_character_that_is_not_seen() {
        for c in [
            '\u{ad}',
            '\u{200d}',
            '\u{202e}',
            '\u{2066}',
            '\u{feff}',
            '\u{e0041}',
            '\u{34f}',
            '\u{115f}',
            '\u{2800}',
            '\u{3164}',
            '\u{ffa0}',
            '\u{fe0f}',
            '\u{e0100}',
            '\n',
            '\t',
            '\u{2028}',
        ] {
            assert_eq!(sanitize_line(&format!("doc{c}s")), "doc\u{fffd}s", "U+{:04X}", c as u32);
        }
        let shown = "caf\u{e9} \u{2764}\u{fe0f} 1\u{fe0f}\u{20e3} \u{845b}\u{e0100}";
        assert_eq!(sanitize_line(shown), shown);
    }

    #[test]
    fn json_text_escapes_c1_and_round_trips() {
        let v = serde_json::json!({"a": "x\u{9b}y\u{7f}z\u{1b}"});
        let t = json_text(&v, false);
        assert!(!t.chars().any(is_unsafe), "{t:?}");
        assert_eq!(serde_json::from_str::<Value>(&t).unwrap(), v);
    }

    #[test]
    fn json_text_escapes_bidi_only_on_a_terminal() {
        let v = serde_json::json!({"a": "x\u{202e}y\u{2066}z\u{200f}\u{61c}"});
        let on = json_text_for(&v, false, true);
        assert!(!on.chars().any(is_bidi), "{on:?}");
        assert_eq!(serde_json::from_str::<Value>(&on).unwrap(), v);
        let off = json_text_for(&v, false, false);
        assert!(off.contains('\u{202e}'));
    }
}
