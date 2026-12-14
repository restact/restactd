//! Deploy-time parity between restactd and the wasm-runner's VALIDATE.
use wasm_runner_harness::direct::Direct;
use wasm_runner_harness::fixtures::{self, core_verb, globals_component, INVOKE_FIELDS};
use wasm_runner_harness::pool_shapes;
use wasm_runner_harness::{Doubles, Pair};

fn restactd(wasm: &[u8]) -> Option<(String, String)> {
    Direct::get().precheck(wasm).err().map(|e| (e.code, e.message))
}

fn runner(wasm: &[u8]) -> Option<(String, String)> {
    Pair::get().validate(wasm).err().map(|e| (e.code, e.message))
}

fn both_refuse(label: &str, wasm: &[u8], code: &str) -> String {
    let d = restactd(wasm).unwrap_or_else(|| panic!("{label}: restactd accepted it, so this case proves nothing"));
    assert_eq!(d.0, code, "{label}: restactd answered {}: {}", d.0, d.1);
    let r = runner(wasm).unwrap_or_else(|| panic!("{label}: the runner's VALIDATE accepted a component restactd refuses ({code})"));
    assert_eq!(r.0, code, "{label}: the runner answered {}: {}", r.0, r.1);
    r.1
}

fn both_accept(label: &str, wasm: &[u8]) {
    assert_eq!(restactd(wasm), None, "{label}: restactd refused the control");
    assert_eq!(runner(wasm), None, "{label}: the runner refused a component restactd accepts");
}

fn with_module(module_body: &str) -> Vec<u8> {
    fixtures::wat(&format!("(component (core module $x {module_body}) {INVOKE_FIELDS})"))
}

fn hex(bytes: &[u8]) -> String {
    wasm_runner_harness::frame::sha256(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn verdict(refused: Option<(String, String)>) -> String {
    refused.map_or_else(|| "ok".to_string(), |(code, _)| code)
}

fn dropped_by_restactd(c: char) -> bool {
    c.is_control()
        || matches!(c as u32,
            0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
            | 0x200B..=0x200F | 0x202A..=0x202E | 0x2028 | 0x2029 | 0x2060..=0x206F | 0xFEFF
            | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A | 0xE0000..=0xE007F)
}

fn named_instantiation_argument(name: &str) -> Vec<u8> {
    let escaped: String = name.chars().map(|c| format!("\\u{{{:x}}}", c as u32)).collect();
    fixtures::wat(&format!(
        r#"(component (type $t (func)) (core module $c (func (export "f"))) (core instance $j (instantiate $c))
           (func (export "{escaped}") (type $t) (canon lift (core func $j "f"))) {INVOKE_FIELDS})"#
    ))
}

fn restactd_cleaned(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if dropped_by_restactd(c) && !c.is_control() && c != '\u{2028}' && c != '\u{2029}' {
            continue;
        }
        let c = if dropped_by_restactd(c) { ' ' } else { c };
        if c == ' ' && out.ends_with(' ') {
            continue;
        }
        out.push(c);
    }
    let budget = 512 - "not a valid WebAssembly component: ".chars().count();
    if out.chars().count() > budget {
        out = out.chars().take(budget - 1).collect();
        out.push('\u{2026}');
    }
    out
}

#[test]
fn pinned_off_proposals_are_refused_like_restactd() {
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("call_ref", core_verb("(type $t (func (result i32))) (func $seven (type $t) i32.const 7) (elem declare func $seven)", "(drop (call_ref $t (ref.func $seven))) i32.const 0")),
        ("typed function reference table", with_module("(type $t (func)) (func $f (type $t)) (table 1 (ref null $t)) (elem declare func $f)")),
        ("exceptions", with_module("(tag $e) (func (block $b (try_table (catch_all $b) (throw $e))))")),
        ("wide arithmetic", core_verb("", "i64.const 0 i64.const 0 i64.const 0 i64.const 0 i64.add128 drop drop i32.const 0")),
        ("shared memory", with_module("(memory 1 1 shared)")),
        ("atomics", core_verb("", "(drop (i32.atomic.load (i32.const 0))) i32.const 0")),
        ("component-model async builtin", fixtures::wat(&format!("(component (core func $bp (canon backpressure.inc)) {INVOKE_FIELDS})"))),
    ];
    for (label, wasm) in cases {
        both_refuse(label, &wasm, "invalid-component");
    }
}

#[test]
fn pool_tables_memories_instance_sizes_and_active_data_gap() {
    both_refuse("two tables", &core_verb("(table 1 funcref) (table 1 funcref)", "i32.const 0"), "invalid-component");
    both_refuse("two memories", &core_verb("(memory 1)", "i32.const 0"), "invalid-component");
    both_accept("50k globals, one instance", &globals_component(50_000, 1));
    let msg = both_refuse("100k globals, one instance", &globals_component(100_000, 1), "invalid-component");
    assert!(!msg.is_empty());
    both_refuse("50k globals, three instances", &globals_component(50_000, 3), "invalid-component");
    both_accept("imported and defined memory", &with_module(r#"(import "a" "m" (memory 1)) (memory 1)"#));

    // Known gap: runner is stricter than restactd for many active data segments across instances.
    let mut s = String::from("(component (core module $d (memory 1) ");
    for _ in 0..30_000 {
        s.push_str(r#"(data (i32.const 0) "x")"#);
    }
    s.push(')');
    for _ in 0..8 {
        s.push_str("(core instance (instantiate $d))");
    }
    s.push_str(INVOKE_FIELDS);
    s.push(')');
    let wasm = fixtures::wat(&s);
    assert_eq!(restactd(&wasm), None, "restactd accepts it");
    let r = runner(&wasm).expect("runner refuses over 1 MiB instance state");
    assert_eq!(r.0, "invalid-component", "{}: {}", r.0, r.1);
    assert!(r.1.len() <= 1024);
}

#[test]
fn unknown_host_or_wasi_members_and_short_trap_message() {
    for (label, import, instance) in [
        ("extra function on host", r#"(import "rest-act:plugin/host@0.1.0" (instance (export "secret" (func))))"#, "rest-act:plugin/host@0.1.0"),
        ("another version of host", r#"(import "rest-act:plugin/host@0.2.0" (instance (export "log" (func))))"#, "rest-act:plugin/host@0.2.0"),
        ("unknown function on object", r#"(import "rest-act:plugin/object@0.1.0" (instance (export "nonexistent" (func))))"#, "rest-act:plugin/object@0.1.0"),
        ("wasi member the host lacks", r#"(import "wasi:cli/nonexistent@0.2.6" (instance (export "f" (func))))"#, "wasi:cli/nonexistent@0.2.6"),
    ] {
        let msg = both_refuse(label, &fixtures::verb_component(import), "disallowed-import");
        assert!(msg.contains(instance), "{label}: {msg}");
    }
    both_accept(
        "host with its real member",
        &fixtures::verb_component(
            r#"(import "rest-act:plugin/host@0.1.0" (instance
                 (type $l (enum "trace" "debug" "info" "warn" "error"))
                 (export "log-level" (type $ll (eq $l)))
                 (export "log" (func (param "level" $ll) (param "message" string)))))"#,
        ),
    );

    // Trap message is short and carries no function name.
    let wasm = fixtures::long_named_trap(50_000);
    let env = fixtures::compiled(&wasm);
    let paired = Pair::get().run_envelope(&env, fixtures::FUEL, fixtures::MEMORY, b"", Doubles::default());
    let direct = Direct::get().run(&wasm, b"", fixtures::FUEL, fixtures::MEMORY, Doubles::default());
    let (p, d) = (paired.err(), direct.err());
    assert_eq!(d.code, "trap", "{d:?}");
    assert_eq!(p.code, "trap");
    assert!(p.message.len() <= 1024, "{} bytes", p.message.len());
    assert!(!p.message.contains("NNNN"));
    assert_eq!(p.message, d.message);
}

#[test]
fn pool_parity_vector_verdicts_and_limit_brackets() {
    let path = fixtures::repo_root().join("examples/wasm-runner/tests/pool-parity.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("the vector is JSON");
    let limits = &doc["limits"];
    assert_eq!(limits["instance_state_bytes"], 128);
    assert_eq!(limits["core_instance_bytes"], 1u64 << 20);
    assert_eq!(limits["component_instance_bytes"], 1u64 << 20);
    assert_eq!(limits["max_memories_per_module"], 1);
    assert_eq!(limits["max_tables_per_module"], 1);
    assert_eq!(limits["max_memory_bytes"], 512u64 * 1024 * 1024);
    assert_eq!(limits["table_elements"], 100_000);

    let entries = doc["entries"].as_array().expect("entries array");
    assert!(entries.len() >= 20);
    for shape in ["globals", "escaped_funcs", "nested", "data_segments", "tables", "memories"] {
        let side = if shape == "data_segments" { "runner" } else { "restactd" };
        let of = |v: &str| entries.iter().filter(|e| e["shape"] == shape && e[side] == v).count();
        assert!(of("ok") > 0 && of("invalid-component") > 0, "{shape}");
    }
    assert!(
        entries.iter().any(|e| e["shape"] == "globals" && e["k"] == 0 && e["restactd"] == "invalid-component"),
        "no refused entry for a module nothing instantiates"
    );

    let mut wrong = Vec::new();
    for e in entries {
        let name = e["name"].as_str().expect("name");
        let (want_restactd, want_runner) = (e["restactd"].as_str().expect("restactd"), e["runner"].as_str().expect("runner"));
        let wasm = pool_shapes::build(e);
        if hex(&wasm) != e["sha256"].as_str().expect("sha256") {
            wrong.push(format!("{name}: sha256 mismatch ({})", hex(&wasm)));
            continue;
        }
        if want_restactd != want_runner {
            let gap = e["known_gap"].as_str().unwrap_or_default();
            if gap.is_empty() || (want_restactd != "invalid-component" && want_runner == "ok") {
                wrong.push(format!("{name}: verdicts differ without known_gap or runner laxer"));
            }
        }
        let got = verdict(restactd(&wasm));
        if got != want_restactd {
            wrong.push(format!("{name}: restactd wanted {want_restactd}, got {got}"));
        }
        let r = runner(&wasm);
        let got = verdict(r.clone());
        if got != want_runner {
            wrong.push(format!("{name}: runner wanted {want_runner}, got {got}"));
        }
        if let Some((_, message)) = r {
            if message.len() > 1024 || !(message.contains("at most") || message.contains("over")) {
                wrong.push(format!("{name}: bad refusal message: {message}"));
            }
        }
    }
    assert!(wrong.is_empty(), "the pool-parity vector does not hold:\n{}", wrong.join("\n"));
}

#[test]
fn pool_precedence_imported_core_modules_and_pinned_artifact_hashes() {
    let secret = r#"(import "rest-act:plugin/host@0.1.0" (instance (export "secret" (func))))"#;
    let both = fixtures::wat(&format!("(component (core module $x (table 1 funcref) (table 1 funcref)) {secret} {INVOKE_FIELDS})"));
    both_refuse("two tables and an unknown member", &both, "invalid-component");
    both_refuse("the unknown member alone", &fixtures::verb_component(secret), "disallowed-import");

    let host_cm = fixtures::wat(&format!(r#"(component (import "rest-act:plugin/host@0.1.0" (core module $c)) (core instance (instantiate $c)) {INVOKE_FIELDS})"#));
    both_refuse("imported core module", &host_cm, "disallowed-import");

    let wasi_cm = fixtures::wat(&format!(r#"(component (import "wasi:cli/environment@0.2.6" (core module $c)) (core instance (instantiate $c)) {INVOKE_FIELDS})"#));
    both_refuse("wasi core module import", &wasi_cm, "disallowed-import");
    both_refuse("wasi function import", &fixtures::verb_component(r#"(import "wasi:cli/exit@0.2.6" (func))"#), "disallowed-import");

    for (name, wasm, want) in [
        ("trivial verb", fixtures::verb_component(""), "5a025c07e7cb2b0f8d957bac959da8880fecafef6439b5d814e982cdde0cbd21"),
        ("oob component", fixtures::oob_component(), "beab239d4db9766b6619d04d7dcabbf3c51a4fc455f36705f1832ac1a16256dc"),
    ] {
        let env = Pair::get().validate(&wasm).unwrap_or_else(|e| panic!("{name}: {}: {}", e.code, e.message));
        assert_eq!(hex(&env.sha256), want, "{name}: the artifact changed");
    }
}

#[test]
fn invalid_component_message_cleaning_truncation_and_import_names() {
    // Control and format chars scrubbed on export name.
    let wasm = named_instantiation_argument("\u{1b}[31m\u{202e}EVIL");
    let theirs = restactd(&wasm).expect("restactd refuses");
    assert_eq!(theirs.0, "invalid-component");
    assert!(theirs.1.chars().any(dropped_by_restactd));
    let (code, message) = runner(&wasm).expect("runner refuses");
    assert_eq!(code, "invalid-component");
    assert!(message.contains("EVIL"));
    assert!(message.chars().all(|c| !dropped_by_restactd(c)), "{message:?}");
    assert!(!message.contains("  "), "{message:?}");

    // Cut at 512 chars.
    let long = named_instantiation_argument(&"é".repeat(2000));
    assert_eq!(restactd(&long).expect("restactd").0, "invalid-component");
    let (code, message) = runner(&long).expect("runner");
    assert_eq!(code, "invalid-component");
    assert!(message.chars().count() <= 512, "{} chars", message.chars().count());

    // Import names with control/format chars across forms.
    let bad = r"\1b[31m\u{202e}EVIL\0a";
    for (label, import) in [
        ("instance import", format!(r#"(import "{bad}" (instance))"#)),
        ("function import", format!(r#"(import "{bad}" (func))"#)),
        ("wasi prefix", format!(r#"(import "wasi:cli/{bad}" (instance))"#)),
        ("host prefix", format!(r#"(import "rest-act:plugin/{bad}" (instance))"#)),
    ] {
        let wasm = fixtures::wat(&format!("(component {import} {INVOKE_FIELDS})"));
        assert_eq!(restactd(&wasm).expect(label).0, "invalid-component", "{label}");
        let (code, message) = runner(&wasm).expect(label);
        assert_eq!(code, "invalid-component", "{label}: {message:?}");
        assert!(message.contains("EVIL"), "{label}: {message:?}");
        assert!(message.chars().all(|c| !dropped_by_restactd(c)), "{label}: {message:?}");
    }

    // Unassigned format code points.
    for c in ['\u{2065}', '\u{e0000}', '\u{e0002}', '\u{e001f}'] {
        let wasm = fixtures::wat(&format!(r#"(component (import "x\u{{{:x}}}y" (instance)) {INVOKE_FIELDS})"#, c as u32));
        both_refuse(&format!("U+{:04X}", c as u32), &wasm, "invalid-component");
    }

    // Exact cleaned restactd text for invalid import name and core modules.
    let wasm = fixtures::wat(&format!(r#"(component (import "\1b[31m\u{{202e}}EVIL\0a" (instance)) {INVOKE_FIELDS})"#));
    let theirs = restactd(&wasm).expect("restactd");
    let (code, message) = runner(&wasm).expect("runner");
    assert_eq!(code, "invalid-component");
    assert_eq!(message, restactd_cleaned(&theirs.1));

    for (label, wasm) in [("empty module", fixtures::wat("(module)")), ("module with a function", fixtures::wat("(module (func))"))] {
        let theirs = restactd(&wasm).expect(label);
        assert_eq!(theirs.0, "invalid-component", "{label}");
        assert!(theirs.1.contains("component parser"), "{label}: {}", theirs.1);
        let (code, message) = runner(&wasm).expect(label);
        assert_eq!(code, "invalid-component", "{label}");
        assert_eq!(message, restactd_cleaned(&theirs.1), "{label}");
    }
}

#[test]
fn no_character_the_cleaner_removes_survives_in_a_quoted_import_name() {
    let set: Vec<char> = (0..=0x10FFFFu32).filter_map(char::from_u32).filter(|c| dropped_by_restactd(*c)).collect();
    assert!(set.len() > 200, "the set is too small: {}", set.len());
    let mut wrong = Vec::new();
    for c in set {
        let wasm = fixtures::wat(&format!(r#"(component (import "q\u{{{:x}}}z" (instance)) {INVOKE_FIELDS})"#, c as u32));
        match runner(&wasm) {
            Some((code, message)) if code == "invalid-component" => {
                let quoted = message.split_once('`').and_then(|(_, rest)| rest.split_once('`')).map_or("", |(name, _)| name);
                if message.chars().any(dropped_by_restactd) || !quoted.starts_with('q') || !quoted.ends_with('z') {
                    wrong.push(format!("U+{:04X}: {message:?}", c as u32));
                }
            }
            other => wrong.push(format!("U+{:04X}: answered {other:?}", c as u32)),
        }
    }
    assert!(wrong.is_empty(), "{} code points:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
fn compile_count_units_instances_and_component_import_parity() {
    let padded_verb = |funcs: usize| {
        fixtures::wat(&format!(
            "(component (core module $pad (type $t (func)){}) {INVOKE_FIELDS})",
            " (func (type $t))".repeat(funcs)
        ))
    };
    let both_refuse_with = |label: &str, wasm: &[u8], text: &str| {
        let theirs = restactd(wasm).unwrap_or_else(|| panic!("{label}: restactd accepted it"));
        assert_eq!((theirs.0.as_str(), theirs.1.as_str()), ("invalid-component", text), "{label}: restactd");
        assert_eq!(both_refuse(label, wasm, "invalid-component"), text, "{label}: runner");
    };

    let over_units = padded_verb(50_000);
    let theirs = restactd(&over_units).expect("restactd refuses >50k");
    assert!(theirs.1.contains("the limit is 50000 (RESTACT_MAX_COMPONENT_FUNCTIONS)"), "{}", theirs.1);
    assert_eq!(both_refuse("units", &over_units, "invalid-component"), theirs.1);
    both_accept("just under the limit", &padded_verb(49_900));

    let leaf = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";
    let mut base = format!("(component (component $m0 {leaf})");
    for k in 1..=10 {
        base += &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
    }
    let over_inst = format!("{base} (instance (instantiate $m10)) (instance (instantiate $m0)))");
    both_refuse_with("2049 instances", &fixtures::wat(&over_inst), "component instantiates 2049 nested component instances; the limit is 2048");

    let exact_inst = format!("{base} (instance (instantiate $m10)) {INVOKE_FIELDS})");
    both_accept("2048 instances", &fixtures::wat(&exact_inst));

    let comp_imp = fixtures::wat("(component (import \"c\" (component $c)) (instance (instantiate $c)))");
    both_refuse_with("component-typed import", &comp_imp, "component declares a component-typed import; define nested components inside the component");
}
