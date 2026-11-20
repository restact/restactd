//! VALIDATE refuses by restactd's rules and in its order: size, parse, import allowlist before any
//! compile, then compile and the world check.
use wasm_runner_harness::fixtures::{self};
use wasm_runner_harness::frame::{self, disallowed_import_message};
use wasm_runner_harness::Pair;

fn refusal(wasm: &[u8]) -> (String, String) {
    match Pair::get().validate(wasm) {
        Err(e) => (e.code, e.message),
        Ok(_) => panic!("VALIDATE accepted a component it must refuse"),
    }
}

#[test]
fn a_component_importing_a_socket_interface_is_refused_disallowed_import() {
    for name in ["wasi:sockets/tcp@0.2.0", "wasi:sockets/network@0.2.6", "wasi:http/types@0.2.0"] {
        let (code, msg) = refusal(&fixtures::importing(name));
        assert_eq!(code, "disallowed-import", "{name}");
        assert!(msg.contains(&disallowed_import_message(name)), "{name}: {msg}");
    }
}

#[test]
fn an_undefined_host_interface_and_a_plain_name_import_are_refused() {
    for name in ["rest-act:plugin/secret@0.1.0", "rest-act:plugin/object-evil@0.1.0", "plain"] {
        let (code, msg) = refusal(&fixtures::importing(name));
        assert_eq!(code, "disallowed-import", "{name}");
        assert!(msg.contains(&disallowed_import_message(name)), "{name}: {msg}");
    }
}

#[test]
fn the_first_offending_import_is_the_one_named() {
    let c = fixtures::verb_component(
        r#"(import "wasi:cli/exit@0.2.6" (instance))
           (import "wasi:sockets/udp@0.2.6" (instance))
           (import "rest-act:plugin/secret@0.1.0" (instance))"#,
    );
    let (code, msg) = refusal(&c);
    assert_eq!(code, "disallowed-import");
    assert!(msg.contains("wasi:sockets/udp@0.2.6"), "{msg}");
    assert!(!msg.contains("secret"), "{msg}");
}

#[test]
fn a_disallowed_import_beats_an_invalid_function_body() {
    // The body below does not validate, so any compile would answer invalid-component first.
    let c = fixtures::wat(
        r#"(component
          (import "wasi:sockets/tcp@0.2.0" (instance))
          (core module $m (func (export "f") (result i32) i32.add)))"#,
    );
    let (code, msg) = refusal(&c);
    assert_eq!(code, "disallowed-import", "{msg}");
    // Control: the same body with only allowed imports is a compile failure.
    let c = fixtures::wat(r#"(component (core module $m (func (export "f") (result i32) i32.add)))"#);
    assert_eq!(refusal(&c).0, "invalid-component");
}

#[test]
fn a_component_over_ten_mib_is_refused_invalid_component() {
    let base = fixtures::verb_component("");
    let (code, _) = refusal(&fixtures::pad_to(&base, frame::MAX_COMPONENT_BYTES + 1));
    assert_eq!(code, "invalid-component");
}

#[test]
fn a_component_of_exactly_ten_mib_is_not_refused_for_its_size() {
    let base = fixtures::verb_component("");
    let r = Pair::get().validate(&fixtures::pad_to(&base, frame::MAX_COMPONENT_BYTES));
    assert!(r.is_ok(), "a component at the cap is refused: {:?}", r.err());
}

#[test]
fn bytes_that_are_not_a_component_are_refused_invalid_component() {
    for bytes in [&b""[..], b"not wasm", b"\0asm\x01\0\0\0", &[0u8; 64]] {
        assert_eq!(refusal(bytes).0, "invalid-component", "{bytes:02x?}");
    }
}

#[test]
fn a_component_without_the_verb_export_is_refused_invalid_component() {
    let c = fixtures::wat(r#"(component (import "rest-act:plugin/host@0.1.0" (instance)))"#);
    assert_eq!(refusal(&c).0, "invalid-component");
}

/// A component whose `invoke` is missing or of another type does not implement the verb world; the
/// message says so, as restactd's own world check does.
#[test]
fn a_component_that_does_not_implement_the_verb_world_says_so() {
    const LEAD: &str = "the component does not implement the verb world: ";
    let missing = fixtures::wat(r#"(component (import "rest-act:plugin/host@0.1.0" (instance)))"#);
    let wrong_type = fixtures::wat(
        r#"(component
  (core module $m (func (export "invoke") (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $f (func (result u32)))
  (func (export "invoke") (type $f) (canon lift (core func $i "invoke"))))"#,
    );
    for (label, wasm) in [("no invoke", missing), ("invoke of the wrong type", wrong_type)] {
        let (code, msg) = refusal(&wasm);
        assert_eq!(code, "invalid-component", "{label}: {msg}");
        assert!(msg.starts_with(LEAD), "{label}: {msg}");
    }
}

/// The shared vector (`examples/wasm-runner/tests/import-policy.json`) is what keeps the runner's
/// allowlist and restactd's together: every entry is a verdict the runner must give.
#[test]
fn the_runner_gives_every_verdict_in_the_import_policy_vector() {
    let path = fixtures::repo_root().join("examples/wasm-runner/tests/import-policy.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("the vector is JSON");
    let entries = doc["entries"].as_array().expect("entries array");
    assert!(entries.len() >= 20, "the vector is too thin to guard anything: {} entries", entries.len());
    let mut wrong = Vec::new();
    for e in entries {
        let name = e["import"].as_str().expect("import");
        let want = e["runner"].as_str().expect("runner verdict");
        let got = match Pair::get().validate(&fixtures::importing(name)) {
            Ok(_) => "accept".to_string(),
            Err(err) if err.code == "disallowed-import" => err.code,
            Err(err) => format!("{} ({})", err.code, err.message),
        };
        if got != want {
            wrong.push(format!("{name}: the vector says {want}, the runner answered {got}"));
        }
    }
    assert!(wrong.is_empty(), "the runner disagrees with the vector:\n{}", wrong.join("\n"));
}

#[test]
fn the_envelope_lists_the_components_top_level_imports_as_declared_in_order() {
    let names = ["wasi:random/random@0.2.6", "rest-act:plugin/host@0.1.0", "wasi:cli/environment@0.2.3"];
    let extra: String = names.iter().map(|n| format!(r#"(import "{n}" (instance))"#)).collect();
    let env = Pair::get().validate(&fixtures::verb_component(&extra)).expect("the component is valid");
    assert_eq!(env.imports, names);
}

#[test]
fn the_envelope_lists_the_same_imports_direct_mode_reads_from_the_component() {
    for (name, wasm) in [("demo", fixtures::demo()), ("word_count", fixtures::word_count())] {
        let mut want = wasm_runner_harness::direct::Direct::get().imports(&wasm);
        let mut got = Pair::get().validate(&wasm).expect("valid").imports;
        assert!(!want.is_empty(), "{name} declares no imports; the test would prove nothing");
        want.sort();
        got.sort();
        assert_eq!(got, want, "{name}");
    }
}
