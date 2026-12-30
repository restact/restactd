//! Characters that a reader of a log line or a terminal does not see. The client crate is published on its own, so
//! `host/src/invisible.rs` and `cli/src/invisible.rs` are the same file; a static guard compares them.

/// Is `c` a Unicode format character (general category Cf)? The table matches Unicode 17.0
/// exactly: 21 ranges, 170 code points. A pinned test counts them, so a change to the table is deliberate.
pub(crate) fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// Whether Unicode 17.0 says to draw `c` as nothing (`Default_Ignorable_Code_Point`), apart from the format characters,
/// which `is_format_char` has, and the variation selectors, which ordinary emoji hold.
pub(crate) fn is_undrawn(c: char) -> bool {
    matches!(c as u32,
        0x034F | 0x115F..=0x1160 | 0x17B4..=0x17B5 | 0x2065 | 0x3164 | 0xFFA0 | 0xFFF0..=0xFFF8
        | 0xE0000 | 0xE0002..=0xE001F | 0xE0080..=0xE00FF | 0xE01F0..=0xE0FFF)
}

fn is_variation_selector(c: char) -> bool {
    matches!(c as u32, 0x180B..=0x180D | 0x180F | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
}

/// Drawn as nothing or, for the Braille blank, as a space.
fn is_unseen(c: char) -> bool {
    is_format_char(c) || is_undrawn(c) || c == '\u{2800}'
}

/// Each character of `s`, and whether a reader would miss it. A variation selector is missed unless it can select
/// something: a visible non-ASCII character stands before it, or it is part of a keycap emoji.
pub(crate) fn with_unseen(s: &str) -> impl Iterator<Item = (char, bool)> + '_ {
    let mut chars = s.chars().peekable();
    let mut before = None;
    std::iter::from_fn(move || {
        let c = chars.next()?;
        let unseen = if is_variation_selector(c) { !selects(before, c, chars.peek().copied()) } else { is_unseen(c) };
        before = Some(c);
        Some((c, unseen))
    })
}

fn selects(before: Option<char>, selector: char, after: Option<char>) -> bool {
    match before {
        Some('0'..='9' | '#' | '*') => selector == '\u{fe0f}' && after == Some('\u{20e3}'),
        Some(b) => !b.is_ascii() && !b.is_control() && !b.is_whitespace() && !is_unseen(b) && !is_variation_selector(b),
        None => false,
    }
}
