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
fn forged_runner_codes_vs_passthrough_codes() {
    for code in ["cpu-budget", "memory-limit", "trap", "internal"] {
        let r = probe(&format!("forge {code} m"), Doubles::default());
        let e = r.err();
        assert_eq!(e.code, "invalid-input", "forged {code}");
        assert_eq!(e.message, forged_sentence(code, "m"), "forged {code}");
    }
    for code in ["not-found", "unauthorized", "forbidden", "invalid-input", "quota"] {
        let r = probe(&format!("forge {code} m"), Doubles::default());
        let e = r.err();
        assert_eq!((e.code.as_str(), e.message.as_str()), (code, "m"), "{code}");
    }
}

#[test]
fn handed_in_runner_code_passes_through_only_as_exact_pair() {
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

    // The import hands back ("internal", "boom"); the verb then raises ("internal", "other").
    let d = || Doubles::default().with_compose(|_, _| Err(("internal".into(), "boom".into())));
    // Different message is forged.
    let r = probe("compose-forge other:verb internal other", d());
    assert_eq!(r.trace.of("compose.").len(), 1, "the import was reached");
    assert_eq!(r.err().code, "invalid-input");
    assert_eq!(r.err().message, forged_sentence("internal", "other"));
    // The exact pair the import handed over is honoured when the verb raises it itself.
    let r = probe("compose-forge other:verb internal boom", d());
    assert_eq!((r.err().code.as_str(), r.err().message.as_str()), ("internal", "boom"));
    // Different runner code is forged.
    let r = probe("compose-forge other:verb cpu-budget boom", d());
    assert_eq!(r.err().code, "invalid-input");
    assert_eq!(r.err().message, forged_sentence("cpu-budget", "boom"));
}
