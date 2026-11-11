//! Only the runner attests its own codes (ADR-0147): a verb that raises `cpu-budget`,
//! `memory-limit`, `trap` or `internal` itself gets `invalid-input`; any other code, and a runner
//! code a forwarded import handed the verb in the same frame, passes through unchanged.
use wasm_runner_harness::fixtures;
use wasm_runner_harness::frame::forged_sentence;
use wasm_runner_harness::{Doubles, Pair, Reply};

fn probe(input: &str, doubles: Doubles) -> Reply {
    let env = fixtures::compiled(&fixtures::probe());
    Pair::get().run_envelope(&env, fixtures::FUEL, fixtures::MEMORY, input.as_bytes(), doubles)
}

#[test]
fn a_verb_that_forges_a_runner_code_gets_invalid_input_with_the_exact_sentence() {
    for code in ["cpu-budget", "memory-limit", "trap", "internal"] {
        let r = probe(&format!("forge {code} m"), Doubles::default());
        let e = r.err();
        assert_eq!(e.code, "invalid-input", "forged {code}");
        assert_eq!(e.message, forged_sentence(code, "m"), "forged {code}");
    }
}

#[test]
fn other_codes_pass_through_to_the_hosts_own_gate_unchanged() {
    for code in ["not-found", "unauthorized", "forbidden", "invalid-input", "quota"] {
        let r = probe(&format!("forge {code} m"), Doubles::default());
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), (code, "m"), "{code}");
    }
}

#[test]
fn a_runner_code_handed_in_by_a_forwarded_import_passes_through_verbatim() {
    for code in ["internal", "cpu-budget", "memory-limit", "trap"] {
        let c = code.to_string();
        let d = Doubles::default().with_compose(move |_, _| Err((c.clone(), "boom".into())));
        let r = probe("compose other:verb x", d);
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), (code, "boom"), "{code}");
        // The compose double was reached, so the pass-through is the minted-code rule and not an
        // accident of the verb never calling out.
        assert_eq!(r.trace.of("compose."), vec![r#"compose.invoke("other:verb", "x")"#]);
    }
}

#[test]
fn a_handed_in_code_does_not_license_a_different_message() {
    // The import hands back ("internal", "boom"); the verb then raises ("internal", "other").
    let d = || Doubles::default().with_compose(|_, _| Err(("internal".into(), "boom".into())));
    let r = probe("compose-forge other:verb internal other", d());
    assert_eq!(r.trace.of("compose.").len(), 1, "the import was reached");
    assert_eq!(r.err().code, "invalid-input");
    assert_eq!(r.err().message, forged_sentence("internal", "other"));
    // The exact pair the import handed over is honoured when the verb raises it itself.
    let r = probe("compose-forge other:verb internal boom", d());
    assert_eq!((r.err().code.as_str(), r.err().message.as_str()), ("internal", "boom"));
}

#[test]
fn a_handed_in_code_does_not_license_a_different_runner_code() {
    let d = Doubles::default().with_compose(|_, _| Err(("internal".into(), "boom".into())));
    let r = probe("compose-forge other:verb cpu-budget boom", d);
    assert_eq!(r.err().code, "invalid-input");
    assert_eq!(r.err().message, forged_sentence("cpu-budget", "boom"));
}

#[test]
fn the_forge_check_does_not_leak_between_frames() {
    // A frame that was handed an internal error does not make the next frame's forgery pass.
    let d = Doubles::default().with_compose(|_, _| Err(("internal".into(), "boom".into())));
    assert_eq!(probe("compose other:verb x", d).err().code, "internal");
    let r = probe("forge internal boom", Doubles::default());
    assert_eq!(r.err().code, "invalid-input");
}
