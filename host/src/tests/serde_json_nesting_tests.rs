//! RUSTSEC-2026-0650: with serde_json's `raw_value` feature on (it is, through feature unification),
//! parsing into `Value` re-parses a `$serde_json::private::RawValue` member's text with a fresh
//! recursion budget, so nested layers defeat the 128 depth limit and overflow the stack, which aborts
//! the process. The paths below parse attacker-chosen bytes before or without authentication; each must
//! answer with an error or a plain value, never crash. The parse runs on a modest stack so the overflow
//! is deterministic on a vulnerable serde_json.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

const STACK: usize = 1024 * 1024;
const LAYERS: usize = 20;

/// The advisory's payload: each layer wraps the previous one, escaped, in a RawValue-keyed object.
fn payload(layers: usize) -> String {
    let mut nested = "1".to_string();
    for _ in 0..layers {
        let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120)).replace('\\', "\\u005c").replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    nested
}

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(STACK).spawn(f).unwrap().join().expect("the parse thread panicked")
}

#[test]
fn the_payload_is_a_sane_size_for_a_request_body() {
    // Guards the fixture: a payload too large for the 128 KiB request head limit that bounds a bearer would make the tests below vacuous.
    assert!(payload(LAYERS).len() < 100 * 1024, "{}", payload(LAYERS).len());
}

#[test]
fn a_raw_value_nest_in_a_request_body_is_an_error_not_a_crash() {
    let body = payload(LAYERS);
    // Either answer is fine; reaching the end means no stack overflow.
    let _ = on_small_stack(move || crate::strict_json::from_slice(body.as_bytes()).is_ok());
}

#[test]
fn a_raw_value_nest_in_a_verb_output_is_an_error_not_a_crash() {
    let body = payload(LAYERS);
    let _ = on_small_stack(move || crate::strict_json::from_slice_allow_nul(body.as_bytes()).is_ok());
}

#[test]
fn a_raw_value_nest_in_an_unverified_bearer_payload_does_not_crash() {
    // `names_delegated_aud` reads the payload before any signature check, so any caller reaches it.
    let token = format!("e30.{}.c2ln", URL_SAFE_NO_PAD.encode(payload(LAYERS)));
    let named = on_small_stack(move || crate::auth::names_delegated_aud(&token));
    assert!(!named, "a payload that names no audience does not name the delegated one");
}
