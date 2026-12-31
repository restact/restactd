//! restact#486 (T6 review round 2, decision 3): `output::sanitize_text` keeps a multi-line Problem
//! detail readable, but no server line may start at column 0 of the output, where it could pass as
//! a `restact:` line of the CLI's own. Every continuation line is indented by two spaces. Each
//! line is also cleaned of what `sanitize_line` removes.
//!
//! `sanitize_line` also replaces U+061C, U+180E, U+2060-U+2064, U+206A-U+206F, U+FFF9-U+FFFB and
//! the tag block U+E0000-U+E007F (each by U+FFFD), and every other character that Unicode says to draw as nothing.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::output::{sanitize_line, sanitize_text};

#[test]
fn continuation_lines_are_indented_by_two_spaces() {
    let s = sanitize_text("line1\nrestact: forged\nthird");
    let lines: Vec<&str> = s.split('\n').collect();
    assert_eq!(lines, ["line1", "  restact: forged", "  third"], "{s:?}");
}

#[test]
fn a_single_line_is_unchanged() {
    assert_eq!(sanitize_text("just one line"), "just one line");
    assert_eq!(sanitize_text(""), "");
}

#[test]
fn no_line_after_the_first_starts_in_column_zero() {
    let s = sanitize_text("a\r\nrestact: x\n\u{1b}[2Jrestact: y\n\u{202e}z");
    for l in s.split('\n').skip(1) {
        assert!(l.starts_with("  "), "{l:?} in {s:?}");
    }
}

#[test]
fn bidi_and_control_characters_are_removed_in_every_line() {
    let s = sanitize_text("a\u{202e}b\nc\u{2066}d\u{1b}e");
    assert!(!s.chars().any(|c| matches!(c, '\u{202e}' | '\u{2066}' | '\u{1b}')), "{s:?}");
}

#[test]
fn sanitize_line_replaces_the_additional_invisible_characters() {
    let cs = ['\u{61c}', '\u{180e}', '\u{fff9}', '\u{fffa}', '\u{fffb}']
        .into_iter()
        .chain('\u{2060}'..='\u{2064}')
        .chain('\u{206a}'..='\u{206f}')
        .chain('\u{e0000}'..='\u{e0080}')
        .chain(['\u{e0fff}']);
    for c in cs {
        assert_eq!(sanitize_line(&format!("x{c}y")), "x\u{fffd}y", "U+{:04X}", c as u32);
    }
}

#[test]
fn neighbouring_ordinary_characters_are_untouched() {
    // None of these is in the list (U+FFFC is the object replacement character, U+E1000 the first after the last block).
    for c in ['\u{fffc}', '\u{205f}', '\u{e1000}', '\u{1f600}', '\u{e9}'] {
        let t = format!("x{c}y");
        assert_eq!(sanitize_line(&t), t, "U+{:04X}", c as u32);
    }
}
