//! restact#486 (T6 review fix, decision 6): `output::sanitize_line` cleans a server-supplied value
//! that is printed on ONE line of human output. Beyond `sanitize`, it replaces newline and tab,
//! the bidi controls (U+202A-U+202E, U+2066-U+2069) and the zero-width and format characters
//! (U+200B-U+200F, U+2028, U+2029, U+FEFF). Each is replaced by U+FFFD, so the length in chars
//! is preserved and a reader can see something was removed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::output::sanitize_line;

#[test]
fn newline_and_tab_become_replacement_chars() {
    let s = sanitize_line("a\nfeatures:  FAKE\tb\r\nc");
    assert!(
        !s.contains('\n') && !s.contains('\t') && !s.contains('\r'),
        "{s:?}"
    );
    assert!(s.starts_with("a\u{fffd}features:"), "{s:?}");
}

#[test]
fn bidi_controls_are_removed() {
    for c in ('\u{202a}'..='\u{202e}').chain('\u{2066}'..='\u{2069}') {
        let s = sanitize_line(&format!("x{c}y"));
        assert_eq!(s, "x\u{fffd}y", "U+{:04X}", c as u32);
    }
}

#[test]
fn zero_width_and_format_characters_are_removed() {
    let cs = ('\u{200b}'..='\u{200f}').chain(['\u{2028}', '\u{2029}', '\u{feff}']);
    for c in cs {
        let s = sanitize_line(&format!("x{c}y"));
        assert_eq!(s, "x\u{fffd}y", "U+{:04X}", c as u32);
    }
}

#[test]
fn it_still_does_everything_sanitize_does() {
    let s = sanitize_line("a\u{1b}[31m\u{7f}\u{9b}b");
    assert!(!s.chars().any(|c| c.is_control()), "{s:?}");
}

#[test]
fn ordinary_text_is_unchanged() {
    for t in [
        "docs:summarize",
        "ws/{id}:rowCreate",
        "caf\u{e9} \u{65e5}\u{672c}\u{8a9e} \u{1f600}",
        "",
    ] {
        assert_eq!(sanitize_line(t), t);
    }
}
