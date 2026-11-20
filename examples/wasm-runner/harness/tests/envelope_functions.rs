//! VALIDATE's envelope names the functions each imported instance declares, so a host with no component
//! parser can tell a verb that calls a separately tokened object method from one that does not.
use std::collections::BTreeSet;

use wasm_runner_harness::fixtures;
use wasm_runner_harness::frame::Envelope;
use wasm_runner_harness::Pair;

const OBJECT: &str = "rest-act:plugin/object@0.1.0";
const BYTE_METHODS: [&str; 4] = ["get-bytes", "get-bytes-at", "set-bytes", "set-bytes-at"];

fn entry(function: &str) -> String {
    format!("{OBJECT}#{function}")
}

#[test]
fn the_parser_reads_both_lists_of_a_version_two_envelope() {
    let mut b = vec![2u8];
    b.extend_from_slice(&[9u8; 32]);
    for list in [&["a:b/c@1.0.0", "wasi:cli/exit"][..], &["a:b/c@1.0.0#g", "a:b/c@1.0.0#f", "wasi:cli/exit#exit"][..]] {
        b.extend_from_slice(&(list.len() as u32).to_le_bytes());
        for n in list {
            b.extend_from_slice(&(n.len() as u16).to_le_bytes());
            b.extend_from_slice(n.as_bytes());
        }
    }
    b.extend_from_slice(b"ARTIFACT");
    let e = Envelope::parse(&b).unwrap();
    assert_eq!(e.imports, ["a:b/c@1.0.0", "wasi:cli/exit"]);
    assert_eq!(e.functions, ["a:b/c@1.0.0#g", "a:b/c@1.0.0#f", "wasi:cli/exit#exit"]);
    assert_eq!(e.artifact, b"ARTIFACT");
}

#[test]
fn a_truncated_function_list_is_refused() {
    let mut b = vec![2u8];
    b.extend_from_slice(&[9u8; 32]);
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes());
    b.extend_from_slice(&40u16.to_le_bytes());
    b.extend_from_slice(b"short");
    assert!(Envelope::parse(&b).is_err());
}

#[test]
fn the_compiler_lists_a_byte_methods_imports_functions() {
    let env = Pair::get().validate(&fixtures::object_importing(&["set-bytes"])).expect("valid");
    assert_eq!(env.imports, [OBJECT]);
    assert_eq!(env.functions, [entry("set-bytes")]);
}

#[test]
fn the_compiler_lists_no_byte_method_for_an_object_importer_that_only_gets() {
    let env = Pair::get().validate(&fixtures::object_importing(&["get"])).expect("valid");
    assert_eq!(env.functions, [entry("get")]);
    assert!(!env.functions.iter().any(|f| BYTE_METHODS.iter().any(|m| f.ends_with(&format!("#{m}")))), "{:?}", env.functions);
}

#[test]
fn the_compiler_lists_every_byte_method_a_real_verb_imports() {
    let env = Pair::get().validate(&fixtures::probe()).expect("valid");
    for m in BYTE_METHODS {
        assert!(env.functions.contains(&entry(m)), "{m} missing from {:?}", env.functions);
    }
}

const RANDOM: &str = "wasi:random/random@0.2.6";

fn random_import(functions: &[&str]) -> String {
    let exports: String = functions
        .iter()
        .map(|f| match *f {
            "get-random-u64" => r#"(export "get-random-u64" (func (result u64)))"#,
            "get-random-bytes" => r#"(export "get-random-bytes" (func (param "len" u64) (result (list u8))))"#,
            other => panic!("{other}"),
        })
        .collect();
    format!(r#"(import "{RANDOM}" (instance {exports}))"#)
}

#[test]
fn every_byte_method_is_listed_in_the_order_the_instance_declares_it() {
    let declared = ["set-bytes-at", "get", "get-bytes-at", "set-bytes", "get-bytes"];
    let env = Pair::get().validate(&fixtures::object_importing(&declared)).expect("valid");
    assert_eq!(env.functions, declared.map(entry));
}

#[test]
fn a_wasi_import_is_listed_under_its_own_name_after_the_earlier_imports() {
    let wasm = fixtures::verb_component(&format!("{}{}", fixtures::object_import(&["get-bytes"]), random_import(&["get-random-u64", "get-random-bytes"])));
    let env = Pair::get().validate(&wasm).expect("valid");
    assert_eq!(env.imports, [OBJECT, RANDOM]);
    assert_eq!(env.functions, [entry("get-bytes"), format!("{RANDOM}#get-random-u64"), format!("{RANDOM}#get-random-bytes")]);
}

#[test]
fn imports_follow_the_declaration_order_whatever_their_names_sort_to() {
    let wasm = fixtures::verb_component(&format!("{}{}", random_import(&["get-random-u64"]), fixtures::object_import(&["get"])));
    let env = Pair::get().validate(&wasm).expect("valid");
    assert_eq!(env.imports, [RANDOM, OBJECT]);
    assert_eq!(env.functions, [format!("{RANDOM}#get-random-u64"), entry("get")]);
}

#[test]
fn an_instance_with_no_functions_adds_no_entry_and_no_import_adds_none() {
    let env = Pair::get().validate(&fixtures::importing("rest-act:plugin/host@0.1.0")).expect("valid");
    assert_eq!(env.imports, ["rest-act:plugin/host@0.1.0"]);
    assert!(env.functions.is_empty(), "{:?}", env.functions);
    let bare = Pair::get().validate(&fixtures::verb_component("")).expect("valid");
    assert!(bare.imports.is_empty() && bare.functions.is_empty());
}

/// Every entry belongs to an imported instance, and entries stay grouped in import order.
#[test]
fn function_entries_follow_the_import_order() {
    let env = Pair::get().validate(&fixtures::probe()).expect("valid");
    let owner = |f: &String| env.imports.iter().position(|i| f.split_once('#').is_some_and(|(n, _)| n == i)).unwrap_or_else(|| panic!("{f} names no import"));
    let owners: Vec<usize> = env.functions.iter().map(owner).collect();
    assert!(owners.windows(2).all(|w| w[0] <= w[1]), "{:?}", env.functions);
}

fn declared_by_the_component(wasm: &[u8]) -> BTreeSet<String> {
    use wasmtime::component::types::ComponentItem;
    let engine = wasmtime::Engine::default();
    let component = wasmtime::component::Component::new(&engine, wasm).expect("compiles");
    let mut out = BTreeSet::new();
    for (name, item) in component.component_type().imports(&engine) {
        if let ComponentItem::ComponentInstance(instance) = item.ty {
            for (f, kind) in instance.exports(&engine) {
                if matches!(kind.ty, ComponentItem::ComponentFunc(_)) {
                    out.insert(format!("{name}#{f}"));
                }
            }
        }
    }
    out
}

#[test]
fn the_envelope_lists_the_functions_wasmtime_reads_from_the_component() {
    for (name, wasm) in [("demo", fixtures::demo()), ("word_count", fixtures::word_count()), ("probe", fixtures::probe())] {
        let want = declared_by_the_component(&wasm);
        assert!(!want.is_empty(), "{name} imports no functions; the test would prove nothing");
        let got: BTreeSet<String> = Pair::get().validate(&wasm).expect("valid").functions.into_iter().collect();
        assert_eq!(got, want, "{name}");
    }
}

/// A component whose only import is an empty instance whose name carries one name option: `0x00` is `implements`, `0x01`
/// is a version suffix. The `0x02` name form that carries them needs the `cm-implements` or `cm-canon-names` features.
fn name_with_option(name: &str, option: u8, value: &str) -> Vec<u8> {
    let s = |x: &str| [&[x.len() as u8][..], x.as_bytes()].concat();
    let import = [&[0x02u8][..], &s(name), &[0x01, option], &s(value), &[0x05, 0x00]].concat();
    let mut b = vec![0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
    b.extend_from_slice(&[0x07, 0x03, 0x01, 0x42, 0x00]);
    b.push(0x0a);
    b.push((1 + import.len()) as u8);
    b.push(0x01);
    b.extend_from_slice(&import);
    b
}

/// The runner's import list and Wasmtime's type name an import differently once a name carries an option, so the
/// compiler must keep refusing these names: an engine that accepted them would need the two lists reconciled first.
#[test]
fn a_name_with_a_version_suffix_or_an_implements_label_is_refused_today() {
    for (what, wasm) in [
        ("version suffix", name_with_option("rest-act:plugin/host", 0x01, "@0.1.0")),
        ("implements", name_with_option("rest-act:plugin/host", 0x00, "rest-act:plugin/host@0.1.0")),
    ] {
        let e = Pair::get().validate(&wasm).expect_err(what);
        assert_eq!(e.code, "invalid-component", "{what}: {e:?}");
        assert!(e.message.contains("the `cm-implements` feature is not active"), "{what}: {e:?}");
    }
}

/// Wasmtime links `@0.1.x` to the host's `@0.1.0`, so an interface can appear under another patch version and twice.
/// The list keeps each name as declared.
#[test]
fn an_object_interface_imported_twice_lists_both_entries_as_declared() {
    let at = |version: &str, functions: &[&str]| fixtures::object_import(functions).replace("object@0.1.0", &format!("object@{version}"));
    let wasm = fixtures::verb_component(&format!("{}{}", at("0.1.0", &["get"]), at("0.1.1", &["get-bytes"])));
    let env = Pair::get().validate(&wasm).expect("valid");
    assert_eq!(env.imports, ["rest-act:plugin/object@0.1.0", "rest-act:plugin/object@0.1.1"]);
    assert_eq!(env.functions, ["rest-act:plugin/object@0.1.0#get", "rest-act:plugin/object@0.1.1#get-bytes"]);
}

/// The one a real toolchain builds, not hand-written WAT: wit-component types the object import with only `get`.
#[test]
fn a_cargo_built_verb_that_only_gets_lists_no_byte_method() {
    let env = Pair::get().validate(&fixtures::object_get()).expect("valid");
    let object: Vec<&String> = env.functions.iter().filter(|f| f.starts_with("rest-act:plugin/object@")).collect();
    assert_eq!(object, [&entry("get")]);
}
