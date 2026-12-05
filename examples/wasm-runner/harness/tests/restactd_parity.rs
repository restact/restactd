//! Where restactd refuses a component at deploy, the runner's VALIDATE refuses it with the same
//! code: the proposals ADR-0082 pins off, the pool's per-module limits, and an import the host's
//! linker cannot satisfy. Every case first shows restactd's own side refuses, so a case that stops
//! reaching the refusal fails here instead of passing on a runner that accepts everything.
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

/// Both sides refuse with `code`; returns the runner's message.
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

/// A component whose one lifted `invoke` is trivial and which also carries an uninstantiated
/// core module holding `module_body`.
fn with_module(module_body: &str) -> Vec<u8> {
    fixtures::wat(&format!("(component (core module $x {module_body}) {INVOKE_FIELDS})"))
}

#[test]
fn a_verb_using_function_references_is_refused_like_restactd() {
    let wasm = core_verb(
        "(type $t (func (result i32))) (func $seven (type $t) i32.const 7) (elem declare func $seven)",
        "(drop (call_ref $t (ref.func $seven))) i32.const 0",
    );
    both_refuse("call_ref", &wasm, "invalid-component");
    let wasm = with_module("(type $t (func)) (func $f (type $t)) (table 1 (ref null $t)) (elem declare func $f)");
    both_refuse("typed function reference table", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_exceptions_is_refused_like_restactd() {
    let wasm = with_module("(tag $e) (func (block $b (try_table (catch_all $b) (throw $e))))");
    both_refuse("exceptions", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_wide_arithmetic_is_refused_like_restactd() {
    let wasm = core_verb("", "i64.const 0 i64.const 0 i64.const 0 i64.const 0 i64.add128 drop drop i32.const 0");
    both_refuse("wide arithmetic", &wasm, "invalid-component");
}

#[test]
fn a_verb_using_threads_is_refused_like_restactd() {
    both_refuse("shared memory", &with_module("(memory 1 1 shared)"), "invalid-component");
    let atomics = core_verb("", "(drop (i32.atomic.load (i32.const 0))) i32.const 0");
    both_refuse("atomics", &atomics, "invalid-component");
}

#[test]
fn a_component_using_component_model_async_is_refused_like_restactd() {
    // backpressure is a component-model async builtin; without the proposal it does not validate.
    let wasm = fixtures::wat(&format!("(component (core func $bp (canon backpressure.inc)) {INVOKE_FIELDS})"));
    both_refuse("component-model async builtin", &wasm, "invalid-component");
}

#[test]
fn a_module_with_two_tables_is_refused_like_restactd() {
    let wasm = core_verb("(table 1 funcref) (table 1 funcref)", "i32.const 0");
    both_refuse("two tables", &wasm, "invalid-component");
}

/// The runner's own two-memory refusal: the compiler build's native tests cannot reach it, because a
/// pulley32 component does not load on a 64-bit host, so this case pins it.
#[test]
fn a_module_with_two_memories_is_refused_like_restactd() {
    both_refuse("two memories", &core_verb("(memory 1)", "i32.const 0"), "invalid-component");
}

#[test]
fn a_core_instance_over_one_mib_is_refused_like_restactd() {
    // 100,000 globals are about 1.6 MB of instance state; 50,000 are 0.8 MB and fit.
    both_accept("50k globals, one instance", &globals_component(50_000, 1));
    let msg = both_refuse("100k globals, one instance", &globals_component(100_000, 1), "invalid-component");
    assert!(!msg.is_empty());
}

#[test]
fn a_component_whose_instances_total_over_one_mib_is_refused_like_restactd() {
    // Each instance is under the per-instance limit; together they are not.
    both_refuse("50k globals, three instances", &globals_component(50_000, 3), "invalid-component");
}

#[test]
fn a_module_that_imports_one_memory_and_defines_one_is_accepted_like_restactd() {
    // The pool counts defined memories only, and nothing instantiates this module.
    both_accept("imported and defined memory", &with_module(r#"(import "a" "m" (memory 1)) (memory 1)"#));
}

#[test]
fn an_unknown_member_or_version_of_a_host_interface_is_refused_naming_the_instance() {
    let cases = [
        ("an extra function on host", r#"(import "rest-act:plugin/host@0.1.0" (instance (export "secret" (func))))"#, "rest-act:plugin/host@0.1.0"),
        ("another version of host", r#"(import "rest-act:plugin/host@0.2.0" (instance (export "log" (func))))"#, "rest-act:plugin/host@0.2.0"),
        ("an unknown function on object", r#"(import "rest-act:plugin/object@0.1.0" (instance (export "nonexistent" (func))))"#, "rest-act:plugin/object@0.1.0"),
    ];
    for (label, import, instance) in cases {
        let msg = both_refuse(label, &fixtures::verb_component(import), "disallowed-import");
        assert!(msg.contains(instance), "{label}: the message does not name {instance}: {msg}");
    }
    // The control: the same shape with the member the host does have, `log` taking its log-level enum.
    both_accept(
        "host with its real member",
        &fixtures::verb_component(
            r#"(import "rest-act:plugin/host@0.1.0" (instance
                 (type $l (enum "trace" "debug" "info" "warn" "error"))
                 (export "log-level" (type $ll (eq $l)))
                 (export "log" (func (param "level" $ll) (param "message" string)))))"#,
        ),
    );
}

/// The inner WASI shim is typed in the runtime and compiler builds only once the WASI work lands, so
/// this case stays red until then.
#[test]
fn a_nonexistent_wasi_member_is_refused_naming_the_instance() {
    let wasm = fixtures::verb_component(r#"(import "wasi:cli/nonexistent@0.2.6" (instance (export "f" (func))))"#);
    let msg = both_refuse("wasi member the host lacks", &wasm, "disallowed-import");
    assert!(msg.contains("wasi:cli/nonexistent@0.2.6"), "{msg}");
}

#[test]
fn a_trap_message_is_short_and_carries_no_function_name() {
    let name_len = 50_000;
    let wasm = fixtures::long_named_trap(name_len);
    let env = fixtures::compiled(&wasm);
    let paired = Pair::get().run_envelope(&env, fixtures::FUEL, fixtures::MEMORY, b"", Doubles::default());
    let direct = Direct::get().run(&wasm, b"", fixtures::FUEL, fixtures::MEMORY, Doubles::default());
    let (p, d) = (paired.err(), direct.err());
    assert_eq!(d.code, "trap", "the oracle must trap: {d:?}");
    assert_eq!(p.code, "trap", "{}", p.message.chars().take(200).collect::<String>());
    assert!(p.message.len() <= 1024, "the trap message is {} bytes", p.message.len());
    assert!(!p.message.contains("NNNN"), "the message carries the verb's function names");
    assert_eq!(p.message, d.message, "the text restactd gives the same trap");
}

/// Known gap: the runner sizes runtime data without copy-on-write images, one entry per active data
/// segment where restactd has one per memory, so it refuses what restactd accepts. The runner is
/// the stricter side, and this keeps it that way.
#[test]
fn many_active_data_segments_instantiated_often_are_refused_by_the_runner_only() {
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
    assert_eq!(restactd(&wasm), None, "restactd accepts it, so the case still shows the gap");
    let r = runner(&wasm).expect("the runner refuses a component whose instance state is over 1 MiB");
    assert_eq!(r.0, "invalid-component", "{}: {}", r.0, r.1);
    assert!(r.1.len() <= 1024);
}

fn hex(bytes: &[u8]) -> String {
    wasm_runner_harness::frame::sha256(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn verdict(refused: Option<(String, String)>) -> String {
    refused.map_or_else(|| "ok".to_string(), |(code, _)| code)
}

/// Every entry of `tests/pool-parity.json` sits on one side of a limit of restactd's pool. The
/// generators make the same bytes on every side (the sha256), restactd's engine answers the entry's
/// restactd verdict, and the runner answers its own. A runner verdict that differs from restactd's
/// carries a `known_gap`, and only the runner may be the stricter side.
#[test]
fn the_runner_gives_every_verdict_in_the_pool_parity_vector() {
    let path = fixtures::repo_root().join("examples/wasm-runner/tests/pool-parity.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("the vector is JSON");
    let entries = doc["entries"].as_array().expect("entries array");
    assert!(entries.len() >= 20, "the vector is too thin to guard anything: {} entries", entries.len());
    let mut wrong = Vec::new();
    for e in entries {
        let name = e["name"].as_str().expect("name");
        let (want_restactd, want_runner) = (e["restactd"].as_str().expect("restactd verdict"), e["runner"].as_str().expect("runner verdict"));
        let wasm = pool_shapes::build(e);
        if hex(&wasm) != e["sha256"].as_str().expect("sha256") {
            wrong.push(format!("{name}: the generated component is not the one the vector pins (sha256 {})", hex(&wasm)));
            continue;
        }
        if want_restactd != want_runner {
            let gap = e["known_gap"].as_str().unwrap_or_default();
            if gap.is_empty() || (want_restactd != "invalid-component" && want_runner == "ok") {
                wrong.push(format!("{name}: the verdicts differ without a known_gap, or with the runner the laxer side"));
            }
        }
        let got = verdict(restactd(&wasm));
        if got != want_restactd {
            wrong.push(format!("{name}: the vector says restactd answers {want_restactd}, its engine answered {got}"));
        }
        let r = runner(&wasm);
        let got = verdict(r.clone());
        if got != want_runner {
            wrong.push(format!("{name}: the vector says the runner answers {want_runner}, it answered {got}"));
        }
        if let Some((_, message)) = r {
            if message.len() > 1024 || !(message.contains("at most") || message.contains("over")) {
                wrong.push(format!("{name}: the refusal does not name a limit, or is over 1,024 bytes: {message}"));
            }
        }
    }
    assert!(wrong.is_empty(), "the pool-parity vector does not hold:\n{}", wrong.join("\n"));
}

/// The header pins the numbers both sides hold; the shapes must have both a refusing and an
/// accepting entry on the edges they name, or the vector no longer brackets a limit.
#[test]
fn the_pool_parity_vector_brackets_every_limit_it_names() {
    let path = fixtures::repo_root().join("examples/wasm-runner/tests/pool-parity.json");
    let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("vector")).expect("JSON");
    let limits = &doc["limits"];
    assert_eq!(limits["instance_state_bytes"], 128);
    assert_eq!(limits["core_instance_bytes"], 1u64 << 20);
    assert_eq!(limits["component_instance_bytes"], 1u64 << 20);
    assert_eq!(limits["max_memories_per_module"], 1);
    assert_eq!(limits["max_tables_per_module"], 1);
    assert_eq!(limits["max_memory_bytes"], 512u64 * 1024 * 1024);
    assert_eq!(limits["table_elements"], 100_000);
    let entries = doc["entries"].as_array().expect("entries");
    for shape in ["globals", "escaped_funcs", "nested", "data_segments", "tables", "memories"] {
        // The data-segment shape brackets the runner's own edge: restactd accepts all of it.
        let side = if shape == "data_segments" { "runner" } else { "restactd" };
        let of = |v: &str| entries.iter().filter(|e| e["shape"] == shape && e[side] == v).count();
        assert!(of("ok") > 0 && of("invalid-component") > 0, "{shape}: the vector needs an accepted and a refused entry");
    }
    let uninstantiated = entries.iter().filter(|e| e["shape"] == "globals" && e["k"] == 0 && e["restactd"] == "invalid-component").count();
    assert!(uninstantiated > 0, "no refused entry for a module nothing instantiates");
}

/// A pool rule and an unknown member of an allowed host interface in one component: the pool rule
/// answers first, on both sides, so the answer is `invalid-component` and not `disallowed-import`.
#[test]
fn a_pool_rule_outranks_an_unknown_host_member() {
    let secret = r#"(import "rest-act:plugin/host@0.1.0" (instance (export "secret" (func))))"#;
    let both = fixtures::wat(&format!("(component (core module $x (table 1 funcref) (table 1 funcref)) {secret} {INVOKE_FIELDS})"));
    both_refuse("two tables and an unknown member", &both, "invalid-component");
    // The member alone is a link failure, so the order case really orders two refusals.
    both_refuse("the unknown member alone", &fixtures::verb_component(secret), "disallowed-import");
}

/// A core module imported under a host interface's name is refused by the link check, as restactd
/// does, not by the pool check: the runner never sizes an imported instantiation.
#[test]
fn an_imported_core_module_named_like_a_host_interface_is_a_disallowed_import() {
    let wasm = fixtures::wat(&format!(
        r#"(component (import "rest-act:plugin/host@0.1.0" (core module $c)) (core instance (instantiate $c)) {INVOKE_FIELDS})"#
    ));
    both_refuse("imported core module", &wasm, "disallowed-import");
}

/// `wasi:` names are held to the same rules as the host's: a core-module import and a top-level
/// function import under `wasi:` are not an instance the linker can satisfy.
#[test]
fn a_wasi_core_module_or_function_import_is_a_disallowed_import() {
    let module = fixtures::wat(&format!(
        r#"(component (import "wasi:cli/environment@0.2.6" (core module $c)) (core instance (instantiate $c)) {INVOKE_FIELDS})"#
    ));
    both_refuse("wasi core module import", &module, "disallowed-import");
    let func = fixtures::verb_component(r#"(import "wasi:cli/exit@0.2.6" (func))"#);
    both_refuse("wasi function import", &func, "disallowed-import");
}

/// The hand-written components' artifacts do not depend on any example build, so their hashes are
/// pinned: the pool check reads a component and writes nothing, and a change to what VALIDATE emits
/// for the same input is a deliberate one, re-blessed here.
#[test]
fn the_artifacts_of_two_fixed_components_are_unchanged() {
    for (name, wasm, want) in [
        ("trivial verb", fixtures::verb_component(""), "68751a6e7fbdd3a995bbdd2dade53e20475b6ea6c57bc60f0a579e4b3ce05d84"),
        ("oob component", fixtures::oob_component(), "9f5ed2d7ece10247abc544e23626f93f60c9c55e5e8ba159f845e3f3c95a2e52"),
    ] {
        let env = Pair::get().validate(&wasm).unwrap_or_else(|e| panic!("{name}: {}: {}", e.code, e.message));
        assert_eq!(hex(&env.sha256), want, "{name}: the artifact changed");
    }
}

/// Wasmtime's text can quote an upload's own names, so the answer is cleaned as restactd's deploy
/// cleans it: control and format characters (ANSI escapes, bidi overrides) never reach an operator's
/// terminal, and the text is capped at 512 characters.
fn dropped_by_restactd(c: char) -> bool {
    // restactd's `is_format_char`, its extra formatting ranges, and its control rule.
    c.is_control()
        || matches!(c as u32,
            0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
            | 0x200B..=0x200F | 0x202A..=0x202E | 0x2028 | 0x2029 | 0x2060..=0x206F | 0xFEFF
            | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A | 0xE0000..=0xE007F)
}

// An export name that is not kebab-case: Wasmtime's validation error quotes it.
fn named_instantiation_argument(name: &str) -> Vec<u8> {
    let escaped: String = name.chars().map(|c| format!("\\u{{{:x}}}", c as u32)).collect();
    fixtures::wat(&format!(
        r#"(component (type $t (func)) (core module $c (func (export "f"))) (core instance $j (instantiate $c))
           (func (export "{escaped}") (type $t) (canon lift (core func $j "f"))) {INVOKE_FIELDS})"#
    ))
}

#[test]
fn an_invalid_component_message_carries_no_control_or_format_character() {
    let wasm = named_instantiation_argument("\u{1b}[31m\u{202e}EVIL");
    let theirs = restactd(&wasm).expect("restactd refuses the invalid export name");
    assert_eq!(theirs.0, "invalid-component");
    assert!(theirs.1.chars().any(dropped_by_restactd), "the case must put a raw control or format character in Wasmtime's text: {:?}", theirs.1);
    let (code, message) = runner(&wasm).expect("the runner refuses it too");
    assert_eq!(code, "invalid-component");
    assert!(message.contains("EVIL"), "the name's visible part survives: {message:?}");
    let bad: Vec<char> = message.chars().filter(|c| dropped_by_restactd(*c)).collect();
    assert!(bad.is_empty(), "the message carries {bad:?}: {message:?}");
    assert!(!message.contains("  "), "runs of spaces collapse to one: {message:?}");
}

#[test]
fn an_invalid_component_message_is_cut_at_512_characters() {
    let wasm = named_instantiation_argument(&"é".repeat(2000));
    let theirs = restactd(&wasm).expect("restactd refuses the invalid export name");
    assert_eq!(theirs.0, "invalid-component");
    let (code, message) = runner(&wasm).expect("the runner refuses it too");
    assert_eq!(code, "invalid-component");
    assert!(message.chars().count() <= 512, "{} characters", message.chars().count());
}

/// A top-level import name holding control or format characters is refused `invalid-component`, and
/// the text never quotes it raw: that would carry ANSI and bidi controls to an operator's terminal.
/// restactd validates extern names before its allowlist, so both sides answer `invalid-component`.
#[test]
fn an_import_name_with_control_or_format_characters_is_invalid_component_and_clean() {
    let bad = r"\1b[31m\u{202e}EVIL\0a";
    let cases = [
        ("an instance import", format!(r#"(import "{bad}" (instance))"#)),
        ("a function import", format!(r#"(import "{bad}" (func))"#)),
        ("under an allowed wasi prefix", format!(r#"(import "wasi:cli/{bad}" (instance))"#)),
        ("under the host prefix", format!(r#"(import "rest-act:plugin/{bad}" (instance))"#)),
    ];
    for (label, import) in cases {
        let wasm = fixtures::wat(&format!("(component {import} {INVOKE_FIELDS})"));
        let (oracle, _) = restactd(&wasm).unwrap_or_else(|| panic!("{label}: the oracle accepted it"));
        assert_eq!(oracle, "invalid-component", "{label}: the oracle");
        let (code, message) = runner(&wasm).unwrap_or_else(|| panic!("{label}: the runner accepted it"));
        assert_eq!(code, "invalid-component", "{label}: {message:?}");
        assert!(message.contains("EVIL"), "{label}: the name's visible part survives: {message:?}");
        let bad_chars: Vec<char> = message.chars().filter(|c| dropped_by_restactd(*c)).collect();
        assert!(bad_chars.is_empty(), "{label}: the message carries {bad_chars:?}: {message:?}");
    }
}

/// restactd's cleaner (`DeployError::invalid_component`, host/src/wasm_exec/types.rs) over a whole
/// text: format characters dropped, control and line separators one space, runs of spaces
/// collapsed, cut at 512 characters less its 35-character lead.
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

/// Characters the cleaner drops that the rest of the runner's rules could miss: U+2065 and the tag
/// block below U+E0020. In a kebab-invalid name, restactd refuses at compile, so both answer
/// `invalid-component`.
#[test]
fn an_import_name_with_an_unassigned_format_code_point_is_invalid_component_on_both_sides() {
    for c in ['\u{2065}', '\u{e0000}', '\u{e0002}', '\u{e001f}'] {
        let wasm = fixtures::wat(&format!(r#"(component (import "x\u{{{:x}}}y" (instance)) {INVOKE_FIELDS})"#, c as u32));
        both_refuse(&format!("U+{:04X} in an import name", c as u32), &wasm, "invalid-component");
    }
}

/// `url=<...>` is a valid extern name, so both sides reach the allowlist and refuse it; the
/// runner's text then quotes it without the control and bidi characters. Only the runner's text is
/// asserted: the oracle quotes the name as it is.
#[test]
fn a_valid_extern_name_with_control_characters_is_a_disallowed_import_with_clean_text() {
    let wasm = fixtures::wat(&format!(r#"(component (import "url=<\1b[31m\u{{202e}}EVIL\0a>" (instance)) {INVOKE_FIELDS})"#));
    let theirs = restactd(&wasm).expect("restactd refuses the import");
    assert_eq!(theirs.0, "disallowed-import", "{}", theirs.1);
    let (code, message) = runner(&wasm).expect("the runner refuses the import");
    assert_eq!(code, "disallowed-import", "{message:?}");
    assert!(message.contains("EVIL"), "{message:?}");
    let bad: Vec<char> = message.chars().filter(|c| dropped_by_restactd(*c)).collect();
    assert!(bad.is_empty(), "the message carries {bad:?}: {message:?}");
}

/// The early refusal reads as restactd's own: the same text its compile gives, cleaned.
#[test]
fn the_text_for_an_invalid_import_name_is_restactds_cleaned() {
    let wasm = fixtures::wat(&format!(r#"(component (import "\1b[31m\u{{202e}}EVIL\0a" (instance)) {INVOKE_FIELDS})"#));
    let theirs = restactd(&wasm).expect("restactd refuses the name");
    assert_eq!(theirs.0, "invalid-component");
    let (code, message) = runner(&wasm).expect("the runner refuses the name");
    assert_eq!(code, "invalid-component");
    assert_eq!(message, restactd_cleaned(&theirs.1));
}

/// Every character the cleaner removes, in a valid extern name that reaches the allowlist: the
/// refusal quotes the name, and the runner's text holds none of them. restactd quotes these names
/// as they are, so only the runner's text is asserted.
#[test]
fn no_character_the_cleaner_removes_survives_in_a_quoted_import_name() {
    let set: Vec<char> = (0..=0x10FFFFu32).filter_map(char::from_u32).filter(|c| dropped_by_restactd(*c)).collect();
    assert!(set.len() > 200, "the set is too small to be the cleaner's: {}", set.len());
    let mut wrong = Vec::new();
    for c in set {
        let wasm = fixtures::wat(&format!(r#"(component (import "url=<a\u{{{:x}}}b>" (instance)) {INVOKE_FIELDS})"#, c as u32));
        match runner(&wasm) {
            Some((code, message)) if code == "disallowed-import" => {
                // The fixed text around the name already holds both letters, so only the quoted name is read.
                let quoted = message.split_once('\'').and_then(|(_, rest)| rest.rsplit_once('\'')).map_or("", |(name, _)| name);
                if message.chars().any(dropped_by_restactd) || !quoted.contains('a') || !quoted.contains('b') {
                    wrong.push(format!("U+{:04X}: {message:?}", c as u32));
                }
            }
            other => wrong.push(format!("U+{:04X}: answered {other:?}", c as u32)),
        }
    }
    assert!(wrong.is_empty(), "{} code points:\n{}", wrong.len(), wrong.join("\n"));
}

/// A core module is not a component: restactd's compile says so in Wasmtime's words, and the runner
/// answers the same text, cleaned.
#[test]
fn a_core_module_is_refused_with_restactds_text() {
    for (label, wasm) in [("empty module", fixtures::wat("(module)")), ("module with a function", fixtures::wat("(module (func))"))] {
        let theirs = restactd(&wasm).unwrap_or_else(|| panic!("{label}: restactd accepted it"));
        assert_eq!(theirs.0, "invalid-component", "{label}");
        assert!(theirs.1.contains("component parser"), "{label}: {}", theirs.1);
        let (code, message) = runner(&wasm).unwrap_or_else(|| panic!("{label}: the runner accepted it"));
        assert_eq!(code, "invalid-component", "{label}: {message}");
        assert_eq!(message, restactd_cleaned(&theirs.1), "{label}");
    }
}

/// restactd counts compiled units and flattened instances before it compiles (ADR-0082, ADR-0164), so the
/// runner refuses in the same words at the same default limits.
mod compile_count {
    use super::*;

    /// A verb plus a padding module of one function type and `funcs` empty functions.
    fn padded_verb(funcs: usize) -> Vec<u8> {
        fixtures::wat(&format!(
            "(component (core module $pad (type $t (func)){}) {INVOKE_FIELDS})",
            " (func (type $t))".repeat(funcs)
        ))
    }

    /// Both sides give `text` as the refusal, byte for byte.
    fn both_refuse_with(label: &str, wasm: &[u8], text: &str) {
        let theirs = restactd(wasm).unwrap_or_else(|| panic!("{label}: restactd accepted it, so this case proves nothing"));
        assert_eq!((theirs.0.as_str(), theirs.1.as_str()), ("invalid-component", text), "{label}: restactd");
        assert_eq!(both_refuse(label, wasm, "invalid-component"), text, "{label}: the runner");
    }

    // 1 pad type + 50,000 pad functions, plus the verb's own units: over 50,000.
    #[test]
    fn units_over_the_default_limit_are_refused_like_restactd() {
        let wasm = padded_verb(50_000);
        let theirs = restactd(&wasm).unwrap_or_else(|| panic!("restactd accepted it, so this case proves nothing"));
        assert!(theirs.1.contains("the limit is 50000 (RESTACT_MAX_COMPONENT_FUNCTIONS)"), "{}", theirs.1);
        assert_eq!(both_refuse("units", &wasm, "invalid-component"), theirs.1);
    }

    // The verb is about 6 units and the pad 1 + 49,900, well under 50,000.
    #[test]
    fn units_just_under_the_limit_are_accepted_by_both() {
        both_accept("just under the limit", &padded_verb(49_900));
    }

    // Depth 10 is 2048 instances; a second instantiation of the leaf is the 2049th.
    #[test]
    fn instances_over_the_cap_are_refused_like_restactd() {
        let leaf = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";
        let mut w = format!("(component (component $m0 {leaf})");
        for k in 1..=10 {
            w += &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
        }
        w += " (instance (instantiate $m10)) (instance (instantiate $m0)))";
        both_refuse_with("2049 instances", &fixtures::wat(&w), "component instantiates 2049 nested component instances; the limit is 2048");
    }

    // The verb's root plus the depth-10 chain below it flatten to exactly 2048 instances, the cap itself.
    #[test]
    fn exactly_the_instance_cap_is_accepted_by_both() {
        let leaf = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";
        let mut w = format!("(component (component $m0 {leaf})");
        for k in 1..=10 {
            w += &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
        }
        w += &format!(" (instance (instantiate $m10)) {INVOKE_FIELDS})");
        both_accept("2048 instances", &fixtures::wat(&w));
    }

    #[test]
    fn a_component_typed_import_is_refused_like_restactd() {
        let wasm = fixtures::wat("(component (import \"c\" (component $c)) (instance (instantiate $c)))");
        both_refuse_with(
            "component-typed import",
            &wasm,
            "component declares a component-typed import; define nested components inside the component",
        );
    }
}
