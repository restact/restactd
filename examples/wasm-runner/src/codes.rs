//! The error codes this runner raises, and the rule that only the runner raises its own (ADR-0147).
use std::collections::BTreeSet;

/// An error answer: the code and message the host's own gate then reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

pub fn err(code: &str, message: impl Into<String>) -> Failure {
    Failure { code: code.to_string(), message: message.into() }
}

#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const CPU_BUDGET: &str = "cpu-budget";
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MEMORY_LIMIT: &str = "memory-limit";
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const TRAP: &str = "trap";
pub const INTERNAL: &str = "internal";
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const INVALID_INPUT: &str = "invalid-input";
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub const INVALID_COMPONENT: &str = "invalid-component";
pub const DISALLOWED_IMPORT: &str = "disallowed-import";

#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
/// restactd's `is_format_char`: invisible characters that can spoof or hide text.
fn is_format_char(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

/// A character `invalid_with` would drop or replace.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn is_unclean(c: char) -> bool {
    is_format_char(c) || c.is_control() || c == '\u{2028}' || c == '\u{2029}'
}

/// The detail restactd's management lead and `context` leave room for (its `invalid_component`).
const DETAIL_CAP: usize = 512;
const LEAD_CHARS: usize = "not a valid WebAssembly component: ".len();

/// `invalid-component` with Wasmtime's text cleaned as restactd cleans it: format characters
/// dropped, control and line separators as one space, runs of spaces collapsed, cut at 512
/// characters with an ellipsis.
pub fn invalid_with(context: &str, e: impl std::fmt::Display) -> Failure {
    let mut text = String::new();
    for c in format!("{e:#}").chars() {
        if is_format_char(c) || matches!(c as u32, 0x2060..=0x206F | 0xE0000..=0xE007F) {
            continue;
        }
        let c = if c.is_control() || c == '\u{2028}' || c == '\u{2029}' { ' ' } else { c };
        if c == ' ' && text.ends_with(' ') {
            continue;
        }
        text.push(c);
    }
    let budget = DETAIL_CAP.saturating_sub(LEAD_CHARS + context.chars().count());
    if text.chars().count() > budget {
        text = text.chars().take(budget.saturating_sub(1)).collect();
        text.push('\u{2026}');
    }
    err(INVALID_COMPONENT, format!("{context}{text}"))
}

/// Wasmtime's text, cut so one hostile component cannot return a megabyte of error.
pub fn cut(mut s: String) -> String {
    const MAX_MESSAGE: usize = 1024;
    if s.len() > MAX_MESSAGE {
        let mut at = MAX_MESSAGE;
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
    s
}

/// The codes only this runner may attest.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub const MINTED: [&str; 4] = [CPU_BUDGET, MEMORY_LIMIT, TRAP, INTERNAL];

#[cfg_attr(feature = "compiler", allow(dead_code))]
pub fn is_minted(code: &str) -> bool {
    MINTED.contains(&code)
}

/// The runner codes a forwarded import handed the verb during this frame.
#[derive(Default)]
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub struct Handed(BTreeSet<(String, String)>);

#[cfg_attr(feature = "compiler", allow(dead_code))]
impl Handed {
    /// Record an import's error; only a runner code can license a verb to raise it.
    pub fn note(&mut self, code: &str, message: &str) {
        if is_minted(code) {
            self.0.insert((code.to_string(), message.to_string()));
        }
    }

    fn holds(&self, code: &str, message: &str) -> bool {
        self.0.contains(&(code.to_string(), message.to_string()))
    }
}

/// A verb's own `Err(code, message)`. A runner code passes only when a forwarded import handed the
/// verb that exact pair in this frame; otherwise it is a forgery and answers `invalid-input`.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub fn gate(handed: &Handed, code: String, message: String) -> Failure {
    if is_minted(&code) && !handed.holds(&code, &message) {
        return err(INVALID_INPUT, format!("the verb raised '{code}', a code only the host may raise: {message}"));
    }
    Failure { code, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_code_passes_only_as_the_exact_pair_an_import_handed_over() {
        let mut h = Handed::default();
        h.note("internal", "boom");
        assert_eq!(gate(&h, "internal".into(), "boom".into()), err("internal", "boom"));
        assert_eq!(gate(&h, "internal".into(), "other".into()).code, INVALID_INPUT);
        assert_eq!(gate(&h, "trap".into(), "boom".into()).code, INVALID_INPUT);
    }

    #[test]
    fn other_codes_pass_through_and_are_never_recorded() {
        let mut h = Handed::default();
        h.note("not-found", "x");
        assert_eq!(gate(&h, "not-found".into(), "x".into()), err("not-found", "x"));
        assert_eq!(gate(&h, "quota".into(), "y".into()), err("quota", "y"));
        assert!(h.0.is_empty());
    }

    #[test]
    fn the_forgery_sentence_is_the_script_runners() {
        let f = gate(&Handed::default(), "cpu-budget".into(), "m".into());
        assert_eq!(f.message, "the verb raised 'cpu-budget', a code only the host may raise: m");
    }

    /// The early extern-name validation runs exactly for the characters the cleaner changes, so no
    /// character is cleaned out of a quoted name without the verdict following restactd's.
    #[cfg(feature = "compiler")]
    #[test]
    fn the_early_validation_predicate_is_true_exactly_where_the_cleaner_changes_a_character() {
        let wrong: Vec<String> = (0..=0x10FFFFu32)
            .filter_map(char::from_u32)
            .filter(|&c| is_unclean(c) != (invalid_with("", c).message != c.to_string()))
            .map(|c| format!("U+{:04X}", c as u32))
            .collect();
        assert!(wrong.is_empty(), "{} code points: {:?}", wrong.len(), &wrong[..wrong.len().min(40)]);
    }
}
