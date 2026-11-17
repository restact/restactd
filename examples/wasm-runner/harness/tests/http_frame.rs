//! The HTTP frame (mode 0x03, ADR-0162 D2, D6, H16, H17): an uploaded component that imports `request` and
//! `response` is accepted by VALIDATE and runs only in a 0x03 RUN, where the runner forwards each call to the host
//! verbatim and keeps no HTTP state. The reference side is direct mode, restactd's own engine shape with the same doubles.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, FUEL, MEMORY};
use wasm_runner_harness::frame::{self, forged_sentence, Envelope, RunHeader};
use wasm_runner_harness::{Doubles, Env, Pair, Reply};

const REQUEST: &str = "rest-act:plugin/request@0.1.0";
const RESPONSE: &str = "rest-act:plugin/response@0.1.0";

fn http_probe() -> Envelope {
    Pair::get().validate(&fixtures::http_probe()).unwrap_or_else(|e| panic!("VALIDATE refused http-probe: {}: {}", e.code, e.message))
}

fn http(input: &str, d: Doubles) -> Reply {
    Pair::get().run_envelope_http(&http_probe(), FUEL, MEMORY, input.as_bytes(), d)
}

fn direct(input: &str, d: Doubles) -> Reply {
    Direct::get().run(&fixtures::http_probe(), input.as_bytes(), FUEL, MEMORY, d)
}

/// A request the doubles answer from: method GET and one declared header.
fn request() -> Doubles {
    Doubles { method: "GET".into(), request_headers: [("x-a".to_string(), "va".to_string())].into(), ..Doubles::default() }
}

fn http_lines(r: &Reply) -> Vec<&str> {
    r.trace.lines().iter().map(String::as_str).filter(|l| l.starts_with("request.") || l.starts_with("response.")).collect()
}

const FULL: &str = r#"[{"op":"set-status","value":201},{"op":"set-header","name":"Location","value":"/x"},
  {"op":"set-content-type","value":"text/plain"},{"op":"method"},{"op":"header","name":"x-a"},{"op":"body","value":"ok"}]"#;

// 1. VALIDATE accepts an HTTP verb and reports its imports and functions.

#[test]
fn validate_accepts_http_probe_and_lists_both_interfaces_and_their_functions() {
    let env = http_probe();
    for i in [REQUEST, RESPONSE] {
        assert!(env.imports.iter().any(|n| n == i), "{i} missing from {:?}", env.imports);
    }
    for f in [
        format!("{REQUEST}#method"),
        format!("{REQUEST}#header"),
        format!("{RESPONSE}#set-status"),
        format!("{RESPONSE}#set-header"),
        format!("{RESPONSE}#set-content-type"),
    ] {
        assert!(env.functions.contains(&f), "{f} missing from {:?}", env.functions);
    }
}

// 2. Only the declared shape of the two interfaces is accepted.

#[test]
fn validate_accepts_a_component_importing_only_request() {
    let env = Pair::get().validate(&fixtures::importing(REQUEST)).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(env.imports, [REQUEST]);
}

#[test]
fn a_response_member_the_host_lacks_is_refused_naming_the_instance_like_restactd() {
    let wasm = fixtures::verb_component(&format!(r#"(import "{RESPONSE}" (instance (export "secret" (func))))"#));
    let d = Direct::get().precheck(&wasm).expect_err("restactd refuses a member its linker lacks");
    assert_eq!(d.code, "disallowed-import");
    let r = Pair::get().validate(&wasm).expect_err("the runner refuses it too");
    assert_eq!(r.code, "disallowed-import");
    assert!(r.message.contains(RESPONSE), "{}", r.message);
}

#[test]
fn a_look_alike_interface_name_is_still_refused() {
    let wasm = fixtures::importing("rest-act:plugin/requests@0.1.0");
    let r = Pair::get().validate(&wasm).expect_err("an undefined interface is refused");
    assert_eq!(r.code, "disallowed-import");
    assert_eq!(r.message, frame::disallowed_import_message("rest-act:plugin/requests@0.1.0"));
}

// 4. A 0x03 RUN forwards each call verbatim and in order.

#[test]
fn an_http_run_forwards_each_call_in_order_and_answers_the_body() {
    let r = http(FULL, request());
    assert_eq!(r.ok(), b"GETvaok", "{:?}", r.result);
    assert_eq!(
        http_lines(&r),
        [
            "response.set-status(201)",
            "response.set-header(Location, /x)",
            "response.set-content-type(text/plain)",
            "request.method()",
            "request.header(x-a)",
        ]
    );
}

// 5. A refusal reaches the verb verbatim; the runner does not turn it into another code.

#[test]
fn a_denied_setter_is_handed_to_the_verb_and_the_run_goes_on() {
    let d = request().denying_function("set-status", "invalid-verb-response", "d");
    let r = http(r#"[{"op":"set-status","value":201},{"op":"body","value":"b"}]"#, d);
    assert_eq!(r.ok(), b"ERR:invalid-verb-response:d;b", "{:?}", r.result);
    assert_eq!(http_lines(&r), ["response.set-status(201)"]);
}

#[test]
fn a_denied_header_read_reaches_the_verb_verbatim() {
    let d = request().denying_function("header", "invalid-input", "undeclared");
    let r = http(r#"[{"op":"header","name":"x-b"},{"op":"body","value":"b"}]"#, d);
    assert_eq!(r.ok(), b"ERR:invalid-input:undeclared;b", "{:?}", r.result);
}

// 6. Codes a verb returns in an HTTP frame.

#[test]
fn a_returned_invalid_verb_response_is_the_verbs_own_not_minted_by_the_runner() {
    let r = http(r#"[{"op":"fail","code":"invalid-verb-response","message":"m"}]"#, request());
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("invalid-verb-response", "m"));
    assert!(http_lines(&r).is_empty(), "no import was reached: {:?}", r.trace);
}

#[test]
fn a_runner_code_no_import_handed_is_a_forgery_in_an_http_frame_too() {
    for code in ["trap", "cpu-budget", "memory-limit", "internal"] {
        let r = http(&format!(r#"[{{"op":"fail","code":"{code}","message":"m"}}]"#), request());
        let e = r.err();
        assert_eq!(e.code, "invalid-input", "forged {code}");
        assert_eq!(e.message, forged_sentence(code, "m"), "forged {code}");
    }
}

#[test]
fn a_runner_code_a_setter_handed_passes_only_as_the_exact_pair() {
    let handed = || request().denying_function("set-status", "trap", "h");
    let r = http(r#"[{"op":"set-status","value":201},{"op":"fail","code":"trap","message":"h"}]"#, handed());
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("trap", "h"), "the pair an import handed over");
    let r = http(r#"[{"op":"set-status","value":201},{"op":"fail","code":"trap","message":"other"}]"#, handed());
    let e = r.err();
    assert_eq!((e.code.as_str(), e.message.as_str()), ("invalid-input", forged_sentence("trap", "other").as_str()), "a different message is forged");
}

// 7. Limits in an HTTP frame answer as restactd answers the same verb.

#[test]
fn limits_in_an_http_frame_answer_like_restactd() {
    let env = http_probe();
    let wasm = fixtures::http_probe();
    let cases: [(&str, &str, u64, u64); 3] = [
        ("trap", r#"[{"op":"trap"}]"#, FUEL, MEMORY),
        ("cpu-budget", FULL, 1, MEMORY),
        ("memory-limit", FULL, FUEL, frame::MIN_INNER_MEMORY),
    ];
    for (code, input, fuel, memory) in cases {
        let want = Direct::get().run(&wasm, input.as_bytes(), fuel, memory, request());
        assert_eq!(want.err().code, code, "direct mode (restactd) for {code}: {:?}", want.err());
        let got = Pair::get().run_envelope_http(&env, fuel, memory, input.as_bytes(), request());
        assert_eq!(got.result, want.result, "{code}");
    }
}

// 8. A 0x01 RUN of an HTTP artifact is refused before anything is linked.

#[test]
fn a_plain_run_of_an_http_artifact_is_internal_naming_the_import_and_calls_nothing() {
    let env = http_probe();
    let first = env.imports.iter().find(|n| *n == REQUEST || *n == RESPONSE).expect("http-probe imports an http interface");
    let (r, seen) = settled(|d| Pair::get().run_envelope(&env, FUEL, MEMORY, FULL.as_bytes(), d), request());
    let e = r.err();
    assert_eq!(e.code, "internal", "{e:?}");
    assert_eq!(e.message, format!("the artifact imports '{first}', which runs only in an HTTP frame (mode 0x03)"));
    assert!(r.trace.lines().is_empty(), "no import may be called in a plain RUN: {:?}", r.trace);
    // The refusal comes before the store, and a frame without a store never settles (ADR-0162 D6).
    assert!(seen.is_empty(), "a refused plain RUN settled {seen:?}");
}

#[test]
fn the_same_artifact_runs_in_the_http_frame_after_the_plain_refusal() {
    let env = http_probe();
    assert_eq!(Pair::get().run_envelope(&env, FUEL, MEMORY, FULL.as_bytes(), request()).err().code, "internal");
    assert_eq!(Pair::get().run_envelope_http(&env, FUEL, MEMORY, FULL.as_bytes(), request()).ok(), b"GETvaok");
}

/// Names Wasmtime links to the host's `0.1.0` (and a versionless one, which the version-stripping rule still
/// matches), and an HTTP import that is not the first entry: the plain frame refuses each, naming the first HTTP
/// entry as declared, and calls nothing. The HTTP frame running the same artifact shows that it is the refusal, not
/// the artifact, that stopped the plain one. Per-mode linking, the second lock, is pinned by `run::tests` in the
/// runner crate.
#[test]
fn a_plain_run_refuses_every_spelling_of_an_http_import_and_an_http_import_that_is_not_first() {
    let host = r#"(import "rest-act:plugin/host@0.1.0" (instance))"#;
    let imp = |n: &str| format!(r#"(import "{n}" (instance))"#);
    let cases: [(&str, Vec<u8>, &str); 5] = [
        ("another patch version", fixtures::importing("rest-act:plugin/response@0.1.1"), "rest-act:plugin/response@0.1.1"),
        ("build metadata", fixtures::importing("rest-act:plugin/request@0.1.0+x"), "rest-act:plugin/request@0.1.0+x"),
        ("a later entry", fixtures::verb_component(&format!("{host}{}", imp("rest-act:plugin/request@0.1.0+x"))), "rest-act:plugin/request@0.1.0+x"),
        ("the first of two", fixtures::verb_component(&format!("{}{}", imp("rest-act:plugin/request@0.1.0"), imp("rest-act:plugin/request@0.1.1"))), "rest-act:plugin/request@0.1.0"),
        ("no version", fixtures::importing("rest-act:plugin/request"), "rest-act:plugin/request"),
    ];
    for (what, wasm, named) in cases {
        let env = Pair::get().validate(&wasm).unwrap_or_else(|e| panic!("{what}: VALIDATE refused: {}: {}", e.code, e.message));
        let plain = Pair::get().run_envelope(&env, FUEL, MEMORY, b"", Doubles::default());
        let e = plain.err();
        assert_eq!(e.code, "internal", "{what}: {e:?}");
        assert_eq!(e.message, format!("the artifact imports '{named}', which runs only in an HTTP frame (mode 0x03)"), "{what}");
        assert!(plain.trace.lines().is_empty(), "{what}: {:?}", plain.trace);
        Pair::get().run_envelope_http(&env, FUEL, MEMORY, b"", Doubles::default()).ok();
    }
}

#[test]
fn a_plain_runs_refusal_text_is_capped() {
    let long = format!("rest-act:plugin/request@0.1.0+{}", "a".repeat(3000));
    let env = Pair::get().validate(&fixtures::importing(&long)).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    let e = Pair::get().run_envelope(&env, FUEL, MEMORY, b"", Doubles::default());
    assert_eq!(e.err().code, "internal");
    assert!(e.err().message.len() <= 1024, "{} bytes", e.err().message.len());
}

// 9. A non-HTTP artifact runs the same in both modes.

#[test]
fn an_http_run_of_a_non_http_artifact_answers_exactly_as_a_plain_run() {
    let cases: [(&str, Vec<u8>, &str); 4] = [
        ("probe echo", fixtures::probe(), "echo hi"),
        ("probe compose", fixtures::probe(), "compose other:verb x"),
        ("probe fail", fixtures::probe(), "forge cpu-budget m"),
        ("word-count", fixtures::word_count(), "one two three"),
    ];
    for (label, wasm, input) in cases {
        let env = fixtures::compiled(&wasm);
        let plain = Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), Doubles::default());
        let via_http = Pair::get().run_envelope_http(&env, FUEL, MEMORY, input.as_bytes(), Doubles::default());
        assert_eq!(via_http.result, plain.result, "{label}");
        assert_eq!(via_http.trace, plain.trace, "{label}");
        assert!(plain.result.is_ok() || plain.err().code == "invalid-input", "{label}: the control did not run: {:?}", plain.result);
    }
}

// 10. Header and integrity failures read the same in both modes.

#[test]
fn header_and_integrity_failures_in_an_http_frame_read_as_in_a_plain_run() {
    let env = fixtures::compiled(&fixtures::probe());
    let good = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, FUEL, MEMORY) };
    assert_eq!(Pair::get().run_http(&good, &env.artifact, b"echo hi", Doubles::default()).ok(), b"hi", "the unmutated HTTP frame must run first");
    let mutations: [(&str, RunHeader); 4] = [
        ("a wrong sha256", RunHeader { expected_sha256: [7u8; 32], ..good.clone() }),
        ("header version 2", RunHeader { version: 2, ..good.clone() }),
        ("a reserved byte", RunHeader { reserved: [0, 1, 0], ..good.clone() }),
        ("zero fuel", RunHeader { fuel: 0, ..good.clone() }),
    ];
    for (what, h) in mutations {
        let plain = Pair::get().run(&h, &env.artifact, b"echo hi", Doubles::default());
        let via_http = Pair::get().run_http(&h, &env.artifact, b"echo hi", Doubles::default());
        assert_eq!(plain.err().code, "internal", "{what}");
        assert_eq!(via_http.result, plain.result, "{what}");
    }
}

#[test]
fn the_script_runners_option_bit_is_not_the_wasm_runners() {
    let env = fixtures::compiled(&fixtures::probe());
    let h = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, FUEL, MEMORY) };
    for mode in [0x81u8, 0x83] {
        let f = frame::run_frame_mode(mode, &h, &env.artifact, b"echo hi");
        let r = Pair::get().runner_call(&f, &Env::default(), Doubles::default());
        assert_eq!(r.err().code, "internal", "mode {mode:#04x}");
        assert!(r.err().message.contains("unsupported frame mode"), "mode {mode:#04x}: {}", r.err().message);
    }
}

// 11. The two builds' own imports.

#[test]
fn the_runtime_build_imports_request_and_response_and_the_compiler_build_does_not() {
    let runner = Pair::get().runner_imports();
    for i in [REQUEST, RESPONSE] {
        assert!(runner.iter().any(|n| n == i), "{i} missing from the runtime build's imports: {runner:?}");
    }
    let compiler = Pair::get().compiler_imports();
    assert!(!compiler.iter().any(|n| n.contains("plugin/request") || n.contains("plugin/response")), "{compiler:?}");
}

// 12. Direct mode (restactd with the token on and `http=true`) and the pair agree.

#[test]
fn the_pair_and_direct_mode_answer_an_http_verb_alike() {
    type Case = (&'static str, &'static str, fn() -> Doubles);
    let cases: [Case; 4] = [
        ("every op", FULL, request),
        ("a refused setter", FULL, || request().denying_function("set-status", "invalid-verb-response", "d")),
        ("a refused set-header", r#"[{"op":"set-header","name":"X-B","value":"v"},{"op":"body","value":"b"}]"#, || request().denying_function("set-header", "invalid-verb-response", "no")),
        ("a returned error", r#"[{"op":"set-status","value":204},{"op":"fail","code":"invalid-input","message":"e"}]"#, request),
    ];
    for (label, input, doubles) in cases {
        let (d, p) = (direct(input, doubles()), http(input, doubles()));
        assert!(!http_lines(&d).is_empty(), "{label}: the direct run reached no HTTP import, so it proves nothing");
        assert_eq!(p.result, d.result, "{label}");
        assert_eq!(p.trace, d.trace, "{label}");
    }
}

// 13. The fuel ledger sees an HTTP frame as it sees a plain one: one settle once the store exists,
// whatever the outcome, and the same answer in both modes.

fn settled(f: impl FnOnce(Doubles) -> Reply, d: Doubles) -> (Reply, Vec<u64>) {
    let left = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let l = left.clone();
    let r = f(d.with_settle(move |n| l.lock().expect("settle log").push(n)));
    let seen = left.lock().expect("settle log").clone();
    (r, seen)
}

#[test]
fn an_http_frame_settles_once_on_every_outcome() {
    let env = http_probe();
    let cases: [(&str, &str, u64, u64, Option<&str>); 4] = [
        ("ok", FULL, FUEL, MEMORY, None),
        ("a returned error", r#"[{"op":"fail","code":"invalid-input","message":"e"}]"#, FUEL, MEMORY, Some("invalid-input")),
        ("trap", r#"[{"op":"trap"}]"#, FUEL, MEMORY, Some("trap")),
        ("cpu-budget", FULL, 1, MEMORY, Some("cpu-budget")),
    ];
    for (what, input, fuel, memory, code) in cases {
        let (r, seen) = settled(|d| Pair::get().run_envelope_http(&env, fuel, memory, input.as_bytes(), d), request());
        match code {
            None => assert!(r.result.is_ok(), "{what}: {:?}", r.result),
            Some(c) => assert_eq!(r.err().code, c, "{what}"),
        }
        assert_eq!(seen.len(), 1, "{what}: settled {} times", seen.len());
        assert!(seen[0] <= fuel, "{what}: left {} of {fuel}", seen[0]);
        assert_eq!(seen[0] > 0, code != Some("cpu-budget"), "{what}: only a frame that ran out of fuel reports 0");
    }
}

#[test]
fn a_plain_verb_answers_and_settles_alike_in_either_mode() {
    let env = Pair::get().validate(&fixtures::demo()).expect("VALIDATE accepts the demo verb");
    for input in ["echo hi", "bogus"] {
        let (plain, p) = settled(|d| Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), d), Doubles::default());
        let (http, h) = settled(|d| Pair::get().run_envelope_http(&env, FUEL, MEMORY, input.as_bytes(), d), Doubles::default());
        assert_eq!(http.result, plain.result, "{input}");
        assert_eq!((p.len(), h.len()), (1, 1), "{input}: one settle per mode");
    }
}
