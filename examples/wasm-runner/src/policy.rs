//! The import allowlist restactd applies at deploy (`ALLOWED_IMPORT_PREFIXES`, `HOST_INTERFACES`,
//! `check_imports`, `undefined_host_interface` in `host/src/wasm_exec/`), applied here to the
//! component's own top-level import names before anything is compiled. `tests/import-policy.json`
//! holds this copy and restactd's to the same verdicts.
use wasmparser::{Encoding, Parser, Payload, TypeRef};

use crate::codes::{err, Failure, DISALLOWED_IMPORT, INVALID_COMPONENT};

pub const ALLOWED_IMPORT_PREFIXES: &[&str] =
    &["rest-act:plugin/", "wasi:cli/", "wasi:io/", "wasi:clocks/", "wasi:filesystem/", "wasi:random/"];

pub const HOST_INTERFACES: &[&str] = &["types", "host", "compose", "object", "event", "identity", "llm"];

/// restactd's refusal text for a disallowed import.
fn forbidden(name: &str) -> Failure {
    err(DISALLOWED_IMPORT, format!("module imports forbidden interface '{name}'"))
}

/// One top-level import: the name as declared, and the interface it implements when it declares one.
pub struct Import {
    pub name: String,
    pub implements: Option<String>,
}

/// What a walk of the component's sections found. Function bodies are never validated here.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub struct Walk {
    pub imports: Vec<Import>,
    /// The most memories (defined plus imported) any core module declares.
    pub most_memories_in_a_module: usize,
}

#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
enum Scope {
    Module(usize),
    Component,
}

/// Walk every section of `bytes`, nested ones included. Unparsable bytes are `invalid-component`.
#[cfg_attr(not(feature = "compiler"), allow(dead_code))]
pub fn walk(bytes: &[u8]) -> Result<Walk, Failure> {
    let bad = |e: wasmparser::BinaryReaderError| err(INVALID_COMPONENT, format!("not a valid component: {e}"));
    let mut imports = Vec::new();
    let mut most = 0usize;
    let mut stack: Vec<Scope> = Vec::new();
    let mut first = true;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(bad)? {
            Payload::Version { encoding, .. } => {
                if first && encoding != Encoding::Component {
                    return Err(err(INVALID_COMPONENT, "not a component"));
                }
                first = false;
            }
            Payload::ModuleSection { .. } => stack.push(Scope::Module(0)),
            Payload::ComponentSection { .. } => stack.push(Scope::Component),
            Payload::End(_) => {
                if let Some(Scope::Module(n)) = stack.pop() {
                    most = most.max(n);
                }
            }
            Payload::MemorySection(r) => {
                if let Some(Scope::Module(n)) = stack.last_mut() {
                    *n += r.count() as usize;
                }
            }
            Payload::ImportSection(r) => {
                if let Some(Scope::Module(n)) = stack.last_mut() {
                    for imp in r.into_imports() {
                        if matches!(imp.map_err(bad)?.ty, TypeRef::Memory(_)) {
                            *n += 1;
                        }
                    }
                }
            }
            Payload::ComponentImportSection(r) if stack.is_empty() => {
                for imp in r {
                    let imp = imp.map_err(bad)?;
                    // Bare type imports (a world's `use`) are not interface imports; restactd's
                    // import list, wasmtime's `component_type().imports()`, omits them too.
                    if matches!(imp.ty, wasmparser::ComponentTypeRef::Type(_)) {
                        continue;
                    }
                    let name = imp.name;
                    imports.push(Import { name: name.full_name().into_owned(), implements: name.full_implements().map(|c| c.into_owned()) });
                }
            }
            _ => {}
        }
    }
    Ok(Walk { imports, most_memories_in_a_module: most })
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
    let names = || imports.iter().flat_map(|i| std::iter::once((&i.name, &i.name)).chain(i.implements.iter().map(|m| (&i.name, m))));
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
        let c = wat::parse_str(r#"(component (import "payload" (type (sub resource))) (import "wasi:cli/exit@0.2.6" (instance)))"#).unwrap();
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

    #[test]
    fn the_walk_counts_defined_memories_per_core_module_as_the_pool_does() {
        let one = component(r#"(core module (memory 1))"#);
        assert_eq!(walk(&one).unwrap().most_memories_in_a_module, 1);
        let two = component(r#"(core module (memory 1) (memory 1))"#);
        assert_eq!(walk(&two).unwrap().most_memories_in_a_module, 2);
        let imported = component(r#"(core module (import "a" "m" (memory 1)) (memory 1))"#);
        // The pool's limit counts defined memories only, so an imported one is not counted.
        assert_eq!(walk(&imported).unwrap().most_memories_in_a_module, 1);
        // Two modules with one memory each are fine: the pool's limit is per module.
        let split = component(r#"(core module (memory 1)) (core module (memory 1))"#);
        assert_eq!(walk(&split).unwrap().most_memories_in_a_module, 1);
    }
}
