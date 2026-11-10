//! The release gate (ADR-0161 D2): readiness constants, the switch defaults that follow them, the
//! pure refusal and its texts, and the documentation rows that appear exactly when a token is ready.
//!
//! Contract these tests pin, for the implementer (this file is not in the module tree until the
//! names exist; add `#[cfg(test)] mod release_gate_tests;` to `http_verb/mod.rs`):
//!
//! - `pub(crate) const VERB_HTTP_HANDLER_READY: bool` and `pub(crate) const WEBHOOK_VERIFICATION_READY: bool`,
//!   both `false`;
//! - `pub(crate) fn release_gate(token: &str, ready: bool, release_build: bool, switch_on: bool) -> Result<(), String>`
//!   where `token` is `"verb-http-handler"` or `"webhook-verification"`; `Err` is the whole
//!   `fatal:` line;
//! - `config_from_values` takes the default of each switch from its constant.
//!
//! The gate in a real release binary, and its inert-variable warnings, are covered by `scripts/release-gate-test.sh`.

use super::{
    config_from_values, release_gate, EnvValues, VERB_HTTP_HANDLER_READY, WEBHOOK_VERIFICATION_READY,
};

const HANDLERS: &str = "verb-http-handler";
const WEBHOOK: &str = "webhook-verification";

#[test]
fn only_a_switch_on_for_an_unfinished_token_in_a_release_build_refuses() {
    for token in [HANDLERS, WEBHOOK] {
        for ready in [false, true] {
            for release in [false, true] {
                for on in [false, true] {
                    let got = release_gate(token, ready, release, on);
                    let want_refusal = on && !ready && release;
                    assert_eq!(got.is_err(), want_refusal, "{token} ready={ready} release={release} on={on}: {got:?}");
                }
            }
        }
    }
}

#[test]
fn the_webhook_refusal_is_the_documented_fatal_line() {
    let e = release_gate(WEBHOOK, false, true, true).expect_err("refuses");
    assert_eq!(
        e,
        "fatal: RESTACT_WEBHOOK_VERIFICATION=on, but webhook verification is not finished in this release; unset the variable or set it to off"
    );
}

#[test]
fn the_handlers_refusal_names_its_variable_and_says_the_feature_is_not_finished() {
    let e = release_gate(HANDLERS, false, true, true).expect_err("refuses");
    assert!(e.starts_with("fatal: RESTACT_VERB_HTTP_HANDLERS=on"), "{e}");
    assert!(e.contains("not finished in this release"), "{e}");
    assert!(e.contains("unset the variable or set it to off"), "{e}");
    assert!(!e.contains("RESTACT_WEBHOOK_VERIFICATION"), "names only its own variable: {e}");
}

#[test]
// The constants are the unfinished state until a token ships; the assertion is meant to be constant.
#[allow(clippy::assertions_on_constants)]
fn both_constants_are_false_until_a_token_is_finished() {
    assert!(!VERB_HTTP_HANDLER_READY && !WEBHOOK_VERIFICATION_READY);
}

#[test]
fn each_switch_default_follows_its_constant() {
    let first = config_from_values(&EnvValues::default()).expect("parses");
    assert_eq!(first.is_some(), VERB_HTTP_HANDLER_READY, "the first switch's default is its constant");
    // An explicit value beats the default either way.
    assert!(config_from_values(&EnvValues { handlers: Some("1"), ..Default::default() }).expect("parses").is_some());
    assert!(config_from_values(&EnvValues { handlers: Some("0"), ..Default::default() }).expect("parses").is_none());

    let on = |webhook| EnvValues { handlers: Some("1"), webhook, secrets_mount: true, ..Default::default() };
    let default = config_from_values(&on(None)).expect("parses").expect("on");
    assert_eq!(default.webhooks.is_some(), WEBHOOK_VERIFICATION_READY, "the second switch's default is its constant");
    assert!(config_from_values(&on(Some("1"))).expect("parses").expect("on").webhooks.is_some());
    assert!(config_from_values(&on(Some("0"))).expect("parses").expect("on").webhooks.is_none());
}

#[test]
fn a_switch_variable_is_documented_exactly_when_its_constant_is_true() {
    let docs = include_str!("../../../docs/configuration.md");
    let row = |var: &str| docs.lines().any(|l| l.starts_with(&format!("| `{var}`")));
    assert_eq!(row("RESTACT_VERB_HTTP_HANDLERS"), VERB_HTTP_HANDLER_READY, "RESTACT_VERB_HTTP_HANDLERS row vs its constant");
    assert_eq!(row("RESTACT_WEBHOOK_VERIFICATION"), WEBHOOK_VERIFICATION_READY, "RESTACT_WEBHOOK_VERIFICATION row vs its constant");
}
