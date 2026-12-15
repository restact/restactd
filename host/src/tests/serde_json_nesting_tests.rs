//! RUSTSEC-2026-0650: nested `$serde_json::private::RawValue` members must not overflow the stack when parsed
//! into `Value`. Each parse runs on a 1 MiB stack so a vulnerable serde_json aborts every time.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;

const STACK: usize = 1024 * 1024;
const LAYERS: usize = 20;

/// The advisory's payload: each layer wraps the previous one, escaped, in a RawValue-keyed object.
fn payload(layers: usize) -> String {
    let mut nested = "1".to_string();
    for _ in 0..layers {
        let text =
            format!("{}{nested}{}", "[".repeat(120), "]".repeat(120)).replace('\\', "\\u005c").replace('"', "\\u0022");
        nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
    }
    nested
}

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(STACK).spawn(f).unwrap().join().expect("the parse thread panicked")
}

#[test]
fn the_payload_is_a_sane_size_for_a_request_body() {
    // A bearer over the 128 KiB request head limit would be refused before it reached the parse.
    let encoded = URL_SAFE_NO_PAD.encode(payload(LAYERS)).len();
    assert!(encoded < 100 * 1024, "{encoded}");
}

// strict_json reads keys as plain strings and never reaches the RawValue path; these two hold that.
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
