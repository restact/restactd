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

// 13. The fuel ledger sees an HTTP frame as it sees a plain one: one settle once the store exists,
// whatever the outcome, and the same answer in both modes.
fn settled(f: impl FnOnce(Doubles) -> Reply, d: Doubles) -> (Reply, Vec<u64>) {
    let left = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let l = left.clone();
    let r = f(d.with_settle(move |n| l.lock().expect("settle log").push(n)));
    let seen = left.lock().expect("settle log").clone();
    (r, seen)
}

const FULL: &str = r#"[{"op":"set-status","value":201},{"op":"set-header","name":"Location","value":"/x"},
  {"op":"set-content-type","value":"text/plain"},{"op":"method"},{"op":"header","name":"x-a"},{"op":"body","value":"ok"}]"#;

#[test]
fn http_validate_interfaces_shape_and_build_import_split() {
    // 1. VALIDATE accepts an HTTP verb and reports its imports and functions.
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

    let req_only = Pair::get().validate(&fixtures::importing(REQUEST)).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(req_only.imports, [REQUEST]);

    let bad_member = fixtures::verb_component(&format!(r#"(import "{RESPONSE}" (instance (export "secret" (func))))"#));
    assert_eq!(Direct::get().precheck(&bad_member).expect_err("restactd refuses").code, "disallowed-import");
    let r = Pair::get().validate(&bad_member).expect_err("runner refuses");
    assert_eq!(r.code, "disallowed-import");
    assert!(r.message.contains(RESPONSE), "{}", r.message);

    // Only the declared shape of the two interfaces is accepted.
    let lookalike = Pair::get().validate(&fixtures::importing("rest-act:plugin/requests@0.1.0")).expect_err("lookalike refused");
    assert_eq!(lookalike.code, "disallowed-import");
    assert_eq!(lookalike.message, frame::disallowed_import_message("rest-act:plugin/requests@0.1.0"));

    // Runtime build imports request & response; compiler build does not.
    // 11. The two builds' own imports.
    let runner = Pair::get().runner_imports();
    for i in [REQUEST, RESPONSE] {
        assert!(runner.iter().any(|n| n == i), "{i} missing from runner imports: {runner:?}");
    }
    let compiler = Pair::get().compiler_imports();
    assert!(!compiler.iter().any(|n| n.contains("plugin/request") || n.contains("plugin/response")), "{compiler:?}");
}

#[test]
fn http_run_forwarding_and_denied_calls() {
    // 4. A 0x03 RUN forwards each call verbatim and in order.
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

    // 5. A refusal reaches the verb verbatim; the runner does not turn it into another code.
    let d = request().denying_function("set-status", "invalid-verb-response", "d");
    let r = http(r#"[{"op":"set-status","value":201},{"op":"body","value":"b"}]"#, d);
    assert_eq!(r.ok(), b"ERR:invalid-verb-response:d;b", "{:?}", r.result);
    assert_eq!(http_lines(&r), ["response.set-status(201)"]);

    let d = request().denying_function("header", "invalid-input", "undeclared");
    let r = http(r#"[{"op":"header","name":"x-b"},{"op":"body","value":"b"}]"#, d);
    assert_eq!(r.ok(), b"ERR:invalid-input:undeclared;b", "{:?}", r.result);

    // The other request reads are forwarded each under its own name too.
    let calls = Pair::get().validate(&fixtures::http_calls()).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    let query = [("tag", "a"), ("other", "b"), ("tag", "c")].map(|(k, v)| (k.to_string(), v.to_string()));
    let d = Doubles { request_query: query.into(), ..request() };
    let r = Pair::get().run_envelope_http(&calls, FUEL, MEMORY, b"", d);
    assert_eq!(r.ok(), b"/restact/act;a;a|c", "{:?}", r.result);
    assert_eq!(http_lines(&r), ["request.query(tag)", "request.query-all(tag)"]);
    let root = r.trace.lines().iter().filter(|l| *l == "host.api-root()").count();
    assert_eq!(root, 1, "{:?}", r.trace);
}

/// `api-root` is a function of `host`, so a component that imports it from `request` is refused as any unknown member is.
#[test]
fn api_root_is_a_function_of_host_and_not_of_request() {
    let importing = |interface: &str| {
        fixtures::verb_component(&format!(r#"(import "{interface}" (instance (export "api-root" (func (result string)))))"#))
    };
    const HOST: &str = "rest-act:plugin/host@0.1.0";
    let ok = Pair::get().validate(&importing(HOST)).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    assert_eq!(ok.functions, [format!("{HOST}#api-root")]);
    assert!(Direct::get().precheck(&importing(HOST)).is_ok(), "restactd's engine links it");

    let old = importing(REQUEST);
    assert_eq!(Direct::get().precheck(&old).expect_err("restactd refuses").code, "disallowed-import");
    let e = Pair::get().validate(&old).expect_err("runner refuses");
    assert_eq!(e.code, "disallowed-import");
    assert!(e.message.contains(REQUEST), "{}", e.message);
}

#[test]
fn http_frame_returned_forged_and_handed_in_codes() {
    // 6. Codes a verb returns in an HTTP frame.
    let r = http(r#"[{"op":"fail","code":"invalid-verb-response","message":"m"}]"#, request());
    assert_eq!((r.err().code.as_str(), r.err().message.as_str()), ("invalid-verb-response", "m"));
    assert!(http_lines(&r).is_empty(), "{:?}", r.trace);

    for code in ["trap", "cpu-budget", "memory-limit", "internal"] {
        let r = http(&format!(r#"[{{"op":"fail","code":"{code}","message":"m"}}]"#), request());
        let e = r.err();
        assert_eq!(e.code, "invalid-input", "forged {code}");
        assert_eq!(e.message, forged_sentence(code, "m"), "forged {code}");
    }

    let handed = || request().denying_function("set-status", "trap", "h");
    let r = http(r#"[{"op":"set-status","value":201},{"op":"fail","code":"trap","message":"h"}]"#, handed());
    assert_eq!((r.err().code.as_str(), r.err().message.as_str()), ("trap", "h"));
    let r = http(r#"[{"op":"set-status","value":201},{"op":"fail","code":"trap","message":"other"}]"#, handed());
    assert_eq!((r.err().code.as_str(), r.err().message.as_str()), ("invalid-input", forged_sentence("trap", "other").as_str()));
}

#[test]
fn http_frame_limits_and_direct_mode_parity() {
    // 7. Limits in an HTTP frame answer as restactd answers the same verb.
    let env = http_probe();
    let wasm = fixtures::http_probe();
    for (code, input, fuel, memory) in [
        ("trap", r#"[{"op":"trap"}]"#, FUEL, MEMORY),
        ("cpu-budget", FULL, 1, MEMORY),
        ("memory-limit", FULL, FUEL, frame::MIN_INNER_MEMORY),
    ] {
        let want = Direct::get().run(&wasm, input.as_bytes(), fuel, memory, request());
        assert_eq!(want.err().code, code, "direct {code}: {:?}", want.err());
        let got = Pair::get().run_envelope_http(&env, fuel, memory, input.as_bytes(), request());
        assert_eq!(got.result, want.result, "{code}");
    }

    // 12. Direct mode (restactd with the token on and `http=true`) and the pair agree.
    type Case = (&'static str, &'static str, fn() -> Doubles);
    let cases: [Case; 4] = [
        ("every op", FULL, request),
        ("a refused setter", FULL, || request().denying_function("set-status", "invalid-verb-response", "d")),
        ("a refused set-header", r#"[{"op":"set-header","name":"X-B","value":"v"},{"op":"body","value":"b"}]"#, || request().denying_function("set-header", "invalid-verb-response", "no")),
        ("a returned error", r#"[{"op":"set-status","value":204},{"op":"fail","code":"invalid-input","message":"e"}]"#, request),
    ];
    for (label, input, doubles) in cases {
        let (d, p) = (direct(input, doubles()), http(input, doubles()));
        assert!(!http_lines(&d).is_empty(), "{label}: no HTTP import traced");
        assert_eq!(p.result, d.result, "{label}");
        assert_eq!(p.trace, d.trace, "{label}");
    }
}

#[test]
fn plain_run_refuses_http_imports_all_spellings_and_caps_message() {
    // 8. A 0x01 RUN of an HTTP artifact is refused before anything is linked.
    let env = http_probe();
    let first = env.imports.iter().find(|n| *n == REQUEST || *n == RESPONSE).expect("http-probe imports http");
    let (r, seen) = settled(|d| Pair::get().run_envelope(&env, FUEL, MEMORY, FULL.as_bytes(), d), request());
    let e = r.err();
    assert_eq!(e.code, "internal", "{e:?}");
    assert_eq!(e.message, format!("the artifact imports '{first}', which runs only in an HTTP frame (mode 0x03)"));
    assert!(r.trace.lines().is_empty(), "{:?}", r.trace);
    // The refusal comes before the store, and a frame without a store never settles (ADR-0162 D6).
    assert!(seen.is_empty(), "refused plain RUN settled {seen:?}");

    // Same artifact runs in HTTP mode right after plain refusal.
    assert_eq!(Pair::get().run_envelope_http(&env, FUEL, MEMORY, FULL.as_bytes(), request()).ok(), b"GETvaok");

    // Names Wasmtime links to the host's `0.1.0` (and a versionless one, which the version-stripping rule still
    // matches), and an HTTP import that is not the first entry: the plain frame refuses each, naming the first HTTP
    // entry as declared, and calls nothing. The HTTP frame running the same artifact shows that it is the refusal, not
    // the artifact, that stopped the plain one. Per-mode linking, the second lock, is pinned by `run::tests` in the
    // runner crate.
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

    let long = format!("rest-act:plugin/request@0.1.0+{}", "a".repeat(3000));
    let env = Pair::get().validate(&fixtures::importing(&long)).unwrap_or_else(|e| panic!("{}: {}", e.code, e.message));
    let e = Pair::get().run_envelope(&env, FUEL, MEMORY, b"", Doubles::default());
    assert_eq!(e.err().code, "internal");
    assert!(e.err().message.len() <= 1024, "{} bytes", e.err().message.len());
}

#[test]
fn non_http_parity_header_errors_option_bits_and_http_settlement() {
    for (label, wasm, input) in [
        // 9. A non-HTTP artifact runs the same in both modes.
        ("probe echo", fixtures::probe(), "echo hi"),
        ("probe compose", fixtures::probe(), "compose other:verb x"),
        ("probe fail", fixtures::probe(), "forge cpu-budget m"),
        ("word-count", fixtures::word_count(), "one two three"),
    ] {
        let env = fixtures::compiled(&wasm);
        let plain = Pair::get().run_envelope(&env, FUEL, MEMORY, input.as_bytes(), Doubles::default());
        let via_http = Pair::get().run_envelope_http(&env, FUEL, MEMORY, input.as_bytes(), Doubles::default());
        assert_eq!(via_http.result, plain.result, "{label}");
        assert_eq!(via_http.trace, plain.trace, "{label}");
        assert!(plain.result.is_ok() || plain.err().code == "invalid-input", "{label}");
    }

    // 10. Header and integrity failures read the same in both modes.
    let env = fixtures::compiled(&fixtures::probe());
    let good = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, FUEL, MEMORY) };
    assert_eq!(Pair::get().run_http(&good, &env.artifact, b"echo hi", Doubles::default()).ok(), b"hi");
    for (what, h) in [
        ("a wrong sha256", RunHeader { expected_sha256: [7u8; 32], ..good.clone() }),
        ("header version 2", RunHeader { version: 2, ..good.clone() }),
        ("a reserved byte", RunHeader { reserved: [0, 1, 0], ..good.clone() }),
        ("zero fuel", RunHeader { fuel: 0, ..good.clone() }),
    ] {
        let plain = Pair::get().run(&h, &env.artifact, b"echo hi", Doubles::default());
        let via_http = Pair::get().run_http(&h, &env.artifact, b"echo hi", Doubles::default());
        assert_eq!(plain.err().code, "internal", "{what}");
        assert_eq!(via_http.result, plain.result, "{what}");
    }

    for mode in [0x81u8, 0x83] {
        let f = frame::run_frame_mode(mode, &good, &env.artifact, b"echo hi");
        let r = Pair::get().runner_call(&f, &Env::default(), Doubles::default());
        assert_eq!(r.err().code, "internal", "mode {mode:#04x}");
        assert!(r.err().message.contains("unsupported frame mode"), "mode {mode:#04x}: {}", r.err().message);
    }

    // Settle once on every HTTP outcome.
    let henv = http_probe();
    for (what, input, fuel, memory, code) in [
        ("ok", FULL, FUEL, MEMORY, None),
        ("a returned error", r#"[{"op":"fail","code":"invalid-input","message":"e"}]"#, FUEL, MEMORY, Some("invalid-input")),
        ("trap", r#"[{"op":"trap"}]"#, FUEL, MEMORY, Some("trap")),
        ("cpu-budget", FULL, 1, MEMORY, Some("cpu-budget")),
    ] {
        let (r, seen) = settled(|d| Pair::get().run_envelope_http(&henv, fuel, memory, input.as_bytes(), d), request());
        match code {
            None => assert!(r.result.is_ok(), "{what}: {:?}", r.result),
            Some(c) => assert_eq!(r.err().code, c, "{what}"),
        }
        assert_eq!(seen.len(), 1, "{what}");
        assert!(seen[0] <= fuel, "{what}");
        assert_eq!(seen[0] > 0, code != Some("cpu-budget"), "{what}");
    }

    // Plain verb answers and settles alike in both modes.
    let demo_env = Pair::get().validate(&fixtures::demo()).expect("demo");
    for input in ["echo hi", "bogus"] {
        let (plain, p) = settled(|d| Pair::get().run_envelope(&demo_env, FUEL, MEMORY, input.as_bytes(), d), Doubles::default());
        let (via_http, h) = settled(|d| Pair::get().run_envelope_http(&demo_env, FUEL, MEMORY, input.as_bytes(), d), Doubles::default());
        assert_eq!(via_http.result, plain.result, "{input}");
        assert_eq!((p.len(), h.len()), (1, 1), "{input}");
    }
}
