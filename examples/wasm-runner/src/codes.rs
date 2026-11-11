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
}
