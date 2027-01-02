//! The import allowlist restactd applies at deploy (`ALLOWED_IMPORT_PREFIXES`, `HOST_INTERFACES`,
//! `check_imports`, `undefined_host_interface` in `host/src/wasm_exec/`), applied here to the
//! component's own top-level import names before anything is compiled. `tests/import-policy.json`
//! holds this copy and restactd's to the same verdicts.
use wasmparser::{Encoding, Parser, Payload};

use crate::codes::{forbidden, invalid_with, Failure};
#[cfg(test)]
use crate::codes::{DISALLOWED_IMPORT, INVALID_COMPONENT};

pub const ALLOWED_IMPORT_PREFIXES: &[&str] =
    &["rest-act:plugin/", "wasi:cli/", "wasi:io/", "wasi:clocks/", "wasi:filesystem/", "wasi:random/"];

pub const HOST_INTERFACES: &[&str] =
    &["types", "host", "compose", "object", "event", "identity", "llm", "request", "response"];

/// The two interfaces only an HTTP frame (mode 0x03) links, matched without the version.
#[cfg_attr(feature = "compiler", allow(dead_code))]
pub fn is_http_interface(name: &str) -> bool {
    matches!(interface(name), "rest-act:plugin/request" | "rest-act:plugin/response")
}

/// The context Wasmtime gives its own parse and validation errors inside `Component::new`.
const PARSE_FAILED: &str = "failed to parse WebAssembly module: ";

/// One top-level import: the name as declared, and the interface it implements when it declares one.
pub struct Import {
    pub name: String,
    pub implements: Option<String>,
}

/// What a walk of the component's sections found. Function bodies are never validated here.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub struct Walk {
    pub imports: Vec<Import>,
}

/// Walk every section of `bytes`, nested ones included. Unparsable bytes are `invalid-component`,
/// in the words Wasmtime's parser gives restactd.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn walk(bytes: &[u8]) -> Result<Walk, Failure> {
    let bad = |e: wasmparser::BinaryReaderError| invalid_with(PARSE_FAILED, e);
    let mut imports = Vec::new();
    let mut depth = 0usize;
    let mut first = true;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(bad)? {
            Payload::Version { encoding, .. } => {
                if first && encoding != Encoding::Component {
                    return Err(invalid_with(PARSE_FAILED, "attempted to parse a wasm module with a component parser"));
                }
                first = false;
            }
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) => depth = depth.saturating_sub(1),
            Payload::ComponentImportSection(r) if depth == 0 => {
                for imp in r {
                    let imp = imp.map_err(bad)?;
                    // Bare type imports (a world's `use`) are not interface imports; restactd's
                    // import list, wasmtime's `component_type().imports()`, omits them too.
                    if matches!(imp.ty, wasmparser::ComponentTypeRef::Type(_)) {
                        continue;
                    }
                    let name = imp.name;
                    imports.push(Import {
                        name: name.full_name().into_owned(),
                        implements: name.full_implements().map(|c| c.into_owned()),
                    });
                }
            }
            _ => {}
        }
    }
    Ok(Walk { imports })
}

/// restactd compiles, and so validates extern names, before its allowlist quotes one. Wasmtime runs
/// this same wasmparser validator inside `Component::new`, under this context, so the text is
/// restactd's. Function bodies are never handed to it, so no Cranelift or body validation runs here.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn validate_names(bytes: &[u8]) -> Result<(), Failure> {
    let bad = |e: wasmparser::BinaryReaderError| invalid_with(PARSE_FAILED, e);
    let mut validator = wasmparser::Validator::new_with_features(wasmparser::WasmFeatures::all());
    for payload in Parser::new(0).parse_all(bytes) {
        validator.payload(&payload.map_err(bad)?).map_err(bad)?;
    }
    Ok(())
}

fn interface(name: &str) -> &str {
    name.split('@').next().unwrap_or(name)
}

fn prefix_allowed(name: &str) -> bool {
    ALLOWED_IMPORT_PREFIXES.iter().any(|p| interface(name).starts_with(p))
}

fn host_interface_undefined(name: &str) -> bool {
    interface(name).strip_prefix("rest-act:plugin/").is_some_and(|n| !HOST_INTERFACES.contains(&n))
}

/// restactd's two passes, in its order: every name against the prefixes, then every `rest-act:plugin/`
/// name against the interfaces the host defines. The first offending name is the one reported. A
/// label that implements an interface is held to the same rules as the interface it implements.
pub fn check_imports(imports: &[Import]) -> Result<(), Failure> {
    let names = || {
        imports
            .iter()
            .flat_map(|i| std::iter::once((&i.name, &i.name)).chain(i.implements.iter().map(|m| (&i.name, m))))
    };
    if let Some((declared, _)) = names().find(|(_, n)| !prefix_allowed(n)) {
        return Err(forbidden(declared));
    }
    if let Some((declared, _)) = names().find(|(_, n)| host_interface_undefined(n)) {
        return Err(forbidden(declared));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imp(n: &str) -> Import {
        Import { name: n.into(), implements: None }
    }

    fn component(imports: &str) -> Vec<u8> {
        wat::parse_str(format!("(component {imports})")).unwrap()
    }

    #[test]
    fn the_vector_verdicts_hold_for_the_name_rules() {
        let doc: serde_json::Value = serde_json::from_str(include_str!("../tests/import-policy.json")).unwrap();
        for e in doc["entries"].as_array().unwrap() {
            let name = e["import"].as_str().unwrap();
            let got = check_imports(&[imp(name)]);
            match e["runner"].as_str().unwrap() {
                "accept" => assert!(got.is_ok(), "{name}"),
                _ => assert_eq!(got.unwrap_err().code, DISALLOWED_IMPORT, "{name}"),
            }
        }
    }

    #[test]
    fn the_http_interfaces_are_accepted_with_and_without_a_version() {
        for n in [
            "rest-act:plugin/request@0.1.0",
            "rest-act:plugin/response@0.1.0",
            "rest-act:plugin/request",
            "rest-act:plugin/response",
        ] {
            assert!(check_imports(&[imp(n)]).is_ok(), "{n}");
        }
    }

    /// The `0x01` refusal keys on this predicate, so it must see the names Wasmtime links to the host's `0.1.0`.
    #[test]
    fn the_http_predicate_matches_the_interface_without_its_version() {
        for n in [
            "rest-act:plugin/request",
            "rest-act:plugin/response",
            "rest-act:plugin/request@0.1.0",
            "rest-act:plugin/response@0.1.1",
            "rest-act:plugin/request@0.1.9",
            "rest-act:plugin/request@0.1.0+build",
        ] {
            assert!(is_http_interface(n), "{n}");
        }
        for n in [
            "rest-act:plugin/requests@0.1.0",
            "rest-act:plugin/responsex",
            "rest-act:plugin/host@0.1.0",
            "other:plugin/request@0.1.0",
            "request",
        ] {
            assert!(!is_http_interface(n), "{n}");
        }
    }

    #[test]
    fn the_http_predicate_agrees_with_the_vectors_http_marker() {
        let doc: serde_json::Value = serde_json::from_str(include_str!("../tests/import-policy.json")).unwrap();
        for e in doc["entries"].as_array().unwrap() {
            let name = e["import"].as_str().unwrap();
            assert_eq!(is_http_interface(name), e.get("host_rule").and_then(|v| v.as_str()) == Some("http"), "{name}");
        }
    }

    #[test]
    fn a_look_alike_of_an_http_interface_is_an_undefined_interface() {
        for n in ["rest-act:plugin/requests@0.1.0", "rest-act:plugin/responsex@0.1.0", "rest-act:plugin/requests"] {
            let e = check_imports(&[imp(n)]).unwrap_err();
            assert_eq!(
                (e.code.as_str(), e.message.as_str()),
                (DISALLOWED_IMPORT, format!("module imports forbidden interface '{n}'").as_str()),
                "{n}"
            );
        }
    }

    #[test]
    fn the_prefix_pass_runs_before_the_undefined_interface_pass() {
        let e = check_imports(&[imp("rest-act:plugin/secret@0.1.0"), imp("wasi:sockets/tcp@0.2.0")]).unwrap_err();
        assert_eq!(e.message, "module imports forbidden interface 'wasi:sockets/tcp@0.2.0'");
    }

    #[test]
    fn a_label_implementing_a_forbidden_interface_is_refused() {
        let i = Import { name: "wasi:cli/environment".into(), implements: Some("wasi:sockets/tcp".into()) };
        assert_eq!(check_imports(&[i]).unwrap_err().code, DISALLOWED_IMPORT);
    }

    #[test]
    fn the_walk_lists_top_level_imports_in_declaration_order_with_versions() {
        let c = component(
            r#"(import "wasi:random/random@0.2.6" (instance))
               (import "rest-act:plugin/host@0.1.0" (instance))
               (import "wasi:random/random@0.2.6" (instance))"#,
        );
        let w = walk(&c).unwrap();
        let names: Vec<&str> = w.imports.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["wasi:random/random@0.2.6", "rest-act:plugin/host@0.1.0", "wasi:random/random@0.2.6"]);
    }

    #[test]
    fn a_bare_type_import_is_not_an_interface_import() {
        let c = wat::parse_str(
            r#"(component (import "payload" (type (sub resource))) (import "wasi:cli/exit@0.2.6" (instance)))"#,
        )
        .unwrap();
        let names: Vec<_> = walk(&c).unwrap().imports.into_iter().map(|i| i.name).collect();
        assert_eq!(names, ["wasi:cli/exit@0.2.6"]);
    }

    #[test]
    fn imports_of_a_nested_component_are_not_top_level() {
        let c = component(r#"(component (import "wasi:sockets/tcp@0.2.0" (instance)))"#);
        assert!(walk(&c).unwrap().imports.is_empty());
    }

    #[test]
    fn the_walk_does_not_validate_function_bodies() {
        let c = component(r#"(import "wasi:cli/exit@0.2.6" (instance)) (core module (func (result i32) i32.add))"#);
        assert_eq!(walk(&c).unwrap().imports.len(), 1);
    }

    #[test]
    fn bytes_that_are_not_a_component_are_invalid_component() {
        for b in [&b""[..], b"not wasm", b"\0asm\x01\0\0\0", &[0u8; 64]] {
            assert_eq!(walk(b).err().map(|e| e.code), Some(INVALID_COMPONENT.to_string()), "{b:02x?}");
        }
    }

    /// The parse refuses an extern name with control or bidi characters before the allowlist sees
    /// it; the allowlist's refusal cleans the name anyway, so its text is safe whatever reaches it.
    #[test]
    fn an_import_name_with_control_characters_is_quoted_clean() {
        let e = check_imports(&[imp("url=<\u{1b}[31m\u{202e}EVIL\n>")]).unwrap_err();
        assert_eq!(e.code, DISALLOWED_IMPORT);
        assert!(e.message.contains("EVIL"), "{:?}", e.message);
        let bad: Vec<char> = e.message.chars().filter(|c| c.is_control() || *c == '\u{202e}').collect();
        assert!(bad.is_empty(), "{bad:?} in {:?}", e.message);
    }
}
