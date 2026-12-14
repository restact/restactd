//! `FRAME_VALIDATE`, in order: size, restactd's compiled-unit count and instance cap, section walk, import
//! allowlist (before any compile), compile, restactd's pool limits (`pool_parity.rs`), world check, the imported-function list, then serialize and hash.
use sha2::{Digest, Sha256};
use wasmtime::component::{Component, types::ComponentItem};

use crate::component_count::{check_component_count, DEFAULT_MAX_COMPONENT_FUNCTIONS};
use crate::codes::{err, forbidden, invalid_with, is_unclean, Failure, COMPILE_MEMORY, INTERNAL, INVALID_COMPONENT};
use crate::config;
use crate::frame::{self, MAX_COMPONENT_BYTES};
use crate::policy;
use crate::pool_parity;
use crate::stub_host;

fn invalid(e: impl std::fmt::Display) -> Failure {
    invalid_with("", e)
}

/// A Wasmtime error from compile or serialize: a failed allocation is restactd's memory refusal, as
/// its compile child answers a returned `OutOfMemory`; anything else keeps Wasmtime's own text.
fn compile_error(e: wasmtime::Error) -> Failure {
    or_memory(e, invalid)
}

/// The memory refusal when `e` is a failed allocation, else `otherwise(e)`; the link step allocates
/// fallibly too.
fn or_memory(e: wasmtime::Error, otherwise: impl FnOnce(wasmtime::Error) -> Failure) -> Failure {
    if e.downcast_ref::<wasmtime::OutOfMemory>().is_some() {
        return err(INVALID_COMPONENT, COMPILE_MEMORY);
    }
    otherwise(e)
}

/// restactd's `unlinked_import`: the instance (and member) Wasmtime's linker error names.
fn unlinked_import(text: &str) -> String {
    let quoted = |after: &str| text.find(after).and_then(|i| text[i + after.len()..].strip_prefix(" `")?.split('`').next()).map(str::to_string);
    match quoted("component imports instance") {
        Some(iface) => match quoted("instance export") {
            Some(f) => format!("{iface} (function '{f}')"),
            None => iface,
        },
        None => text.to_string(),
    }
}

/// `<import name>#<function>` for each function each imported instance's type declares, in import
/// order then declaration order. A host with no component parser applies the per-function feature
/// tokens from it. Bare type imports and instance-level types carry no function and stay out.
///
/// The walk and Wasmtime's type name imports independently; if they disagree on an instance the
/// list could omit a callable function, so any mismatch is refused.
fn imported_functions(engine: &wasmtime::Engine, component: &Component, import_order: &[&str]) -> Result<Vec<String>, Failure> {
    let ty = component.component_type();
    let mut all = Vec::new();
    let mut instances = std::collections::HashMap::new();
    for (name, item) in ty.imports(engine) {
        all.push(name);
        if let ComponentItem::ComponentInstance(i) = item.ty {
            instances.insert(name, i);
        }
    }
    let instance_names: Vec<&str> = instances.keys().copied().collect();
    if !names_agree(import_order, &all, &instance_names) {
        return Err(err(INTERNAL, "the import list and the component's type disagree"));
    }
    let mut out = Vec::new();
    for name in import_order {
        let Some(instance) = instances.remove(name) else { continue };
        for (func, item) in instance.exports(engine) {
            if matches!(item.ty, ComponentItem::ComponentFunc(_)) {
                out.push(format!("{name}#{func}"));
            }
        }
    }
    Ok(out)
}

/// Every walked import has a counterpart in Wasmtime's type, and every instance Wasmtime types was walked.
fn names_agree(walked: &[&str], typed: &[&str], typed_instances: &[&str]) -> bool {
    walked.iter().all(|n| typed.contains(n)) && typed_instances.iter().all(|n| walked.contains(n))
}

pub fn validate(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    if bytes.len() > MAX_COMPONENT_BYTES {
        return Err(err(INVALID_COMPONENT, format!("component is {} bytes; limit is {MAX_COMPONENT_BYTES}", bytes.len())));
    }
    // The count runs before anything else reads the upload, as restactd's deploy does.
    check_component_count(bytes, DEFAULT_MAX_COMPONENT_FUNCTIONS).map_err(|(_, e)| invalid(e))?;
    let walk = policy::walk(bytes)?;
    // restactd validates extern names (by compiling) before its allowlist quotes one. A name the
    // cleaner would change is validated first, so it is refused in restactd's words; every other name
    // keeps the allowlist's verdict.
    let unclean = |s: &str| s.chars().any(is_unclean);
    if walk.imports.iter().any(|i| unclean(&i.name) || i.implements.as_deref().is_some_and(unclean)) {
        policy::validate_names(bytes)?;
    }
    // The allowlist runs on the names as declared, before Cranelift sees a function body.
    policy::check_imports(&walk.imports)?;

    let engine = config::engine()?;
    let component = Component::new(&engine, bytes).map_err(compile_error)?;
    // restactd's pooling allocator refuses some components at compile; this build has no pool.
    pool_parity::check(bytes)?;

    // The linker the runtime build uses: a member or version the host lacks is `disallowed-import`
    // naming the instance, a component without the world's `invoke` is `invalid-component`, as in
    // restactd's `link_check`.
    let linker = stub_host::world_linker(&engine).map_err(invalid)?;
    let pre = linker.instantiate_pre(&component).map_err(|e| or_memory(e, |e| forbidden(&unlinked_import(&format!("{e:#}")))))?;
    crate::inner::PluginObjectComposeEventLlmHttpHandlerPre::new(pre).map_err(|e| or_memory(e, |e| invalid_with("the component does not implement the verb world: ", e)))?;

    let functions = imported_functions(&engine, &component, &walk.imports.iter().map(|i| i.name.as_str()).collect::<Vec<_>>())?;
    let artifact = component.serialize().map_err(compile_error)?;
    drop(component);
    let sha: [u8; 32] = Sha256::digest(&artifact).into();
    let imports: Vec<String> = walk.imports.into_iter().map(|i| i.name).collect();
    frame::envelope(&sha, &imports, &functions, artifact)
}

#[cfg(test)]
mod names_agree_tests {
    use super::names_agree;

    #[test]
    fn names_agree_matrix() {
        assert!(names_agree(&["a", "b"], &["a", "t", "b"], &["a", "b"]), "matching names + bare type import");
        assert!(!names_agree(&["a", "b;suffix"], &["a", "b"], &["a", "b"]), "walked import without typed counterpart");
        assert!(!names_agree(&["a"], &["a", "b"], &["a", "b"]), "typed instance missing from walk");
    }
}

#[cfg(test)]
mod compile_error_tests {
    use super::*;
    use wasmtime::{Error, OutOfMemory};

    #[test]
    fn compile_and_link_error_mapping() {
        for (label, err) in [
            ("bare OOM", Error::from(OutOfMemory::new(1 << 20))),
            ("OOM with context", Error::from(OutOfMemory::new(1 << 20)).context("x")),
        ] {
            let f = compile_error(err);
            assert_eq!((f.code.as_str(), f.message.as_str()), ("invalid-component", COMPILE_MEMORY), "{label}");
        }
        for e in [Error::from(OutOfMemory::new(1 << 20)), Error::from(OutOfMemory::new(1 << 20)).context("x")] {
            let f = or_memory(e, |_| forbidden("an import"));
            assert_eq!((f.code.as_str(), f.message.as_str()), ("invalid-component", COMPILE_MEMORY));
        }
        let f = or_memory(Error::msg("boom"), |_| forbidden("an import"));
        assert_ne!(f.message, COMPILE_MEMORY);
        let f = compile_error(Error::msg("boom"));
        assert_eq!((f.code.as_str(), f.message.as_str()), ("invalid-component", "boom"));
    }
}

#[cfg(test)]
mod count_tests {
    use super::*;

    const UNITS_REFUSAL: &str = "component compiles 50001 functions, types and trampolines; the limit is 50000 (RESTACT_MAX_COMPONENT_FUNCTIONS)";
    const INSTANCES_REFUSAL: &str = "component instantiates 2049 nested component instances; the limit is 2048";

    fn funcs_component(funcs: usize) -> String {
        format!("(component (core module (type $t (func)){}))", " (func (type $t))".repeat(funcs))
    }

    fn refused(code: &str, detail: &str, got: Result<Vec<u8>, Failure>) {
        let f = got.expect_err("refused");
        assert_eq!((f.code.as_str(), f.message.as_str()), (code, detail));
    }

    fn not_the_count(got: Result<Vec<u8>, Failure>) {
        if let Err(f) = got {
            assert!(
                !f.message.contains("functions, types and trampolines") && !f.message.contains("nested component instances"),
                "{}: {}",
                f.code,
                f.message
            );
        }
    }

    fn chain(depth: usize, extra_root: &str) -> String {
        let leaf = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";
        let mut w = format!("(component (component $m0 {leaf})");
        for k in 1..=depth {
            w += &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
        }
        w + &format!(" (instance (instantiate $m{depth})){extra_root})")
    }

    #[test]
    fn unit_instance_and_component_import_limits() {
        // 1 type + 50,000 functions = 50,001 > 50,000; 49,999 passes the count.
        refused("invalid-component", UNITS_REFUSAL, validate(&wat::parse_str(funcs_component(50_000)).expect("wat")));
        not_the_count(validate(&wat::parse_str(funcs_component(49_999)).expect("wat")));

        // Nested component instances: 2049 refused, 2048 passes the count.
        refused("invalid-component", INSTANCES_REFUSAL, validate(&wat::parse_str(chain(10, " (instance (instantiate $m0))")).expect("wat")));
        not_the_count(validate(&wat::parse_str(chain(10, "")).expect("wat")));

        // Component-typed import & instance export alias of a component.
        let comp_import = wat::parse_str("(component (import \"c\" (component $c)) (instance (instantiate $c)))").expect("wat");
        refused("invalid-component", "component declares a component-typed import; define nested components inside the component", validate(&comp_import));

        let alias_import = wat::parse_str("(component (import \"i\" (instance $i (export \"c\" (component)))) (alias export $i \"c\" (component $c)) (instance (instantiate $c)))").expect("wat");
        refused("invalid-component", "component aliases a component out of an instance; define nested components inside the component", validate(&alias_import));
    }

    #[test]
    fn size_and_count_precedence_over_imports_and_body_validation() {
        // Count runs before the import allowlist.
        let w = funcs_component(50_000).replacen("(component ", "(component (import \"wasi:sockets/tcp@0.2.0\" (instance)) ", 1);
        refused("invalid-component", UNITS_REFUSAL, validate(&wat::parse_str(w).expect("wat")));

        // Count runs before Cranelift / body validation.
        let bad_body = format!("(component (core module (type $t (func)){} (func (type $t) i32.const 1)))", " (func (type $t))".repeat(49_999));
        refused("invalid-component", UNITS_REFUSAL, validate(&wat::parse_str(bad_body).expect("wat")));

        // Size refusal outranks the count.
        let mut wasm = wat::parse_str(funcs_component(50_000)).expect("wat");
        let pad = MAX_COMPONENT_BYTES + 1;
        let mut section = vec![0x01, b'p'];
        section.resize(pad, 0);
        wasm.push(0x00);
        let mut n = section.len();
        while n >= 0x80 {
            wasm.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        wasm.push(n as u8);
        wasm.extend_from_slice(&section);
        let f = validate(&wasm).expect_err("refused");
        assert_eq!(f.code, "invalid-component");
        assert!(f.message.starts_with("component is ") && f.message.contains("bytes; limit is"), "{}", f.message);
    }
}
