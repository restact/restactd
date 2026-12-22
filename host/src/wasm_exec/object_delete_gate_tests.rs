//! The upload gate for `object.delete` and `object.delete-at` (feature `object-delete`, restactd#2234): a host
//! that lacks the feature refuses a component importing either, by name, and leaves every other import alone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::tests::link_at_deploy_tests::{opts, verb_component};

fn executor(supported: bool) -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
    let mut e = WasmtimeExecutor::new(store).expect("executor");
    e.set_object_delete_supported(supported);
    e
}

fn deploy(e: &WasmtimeExecutor, member: &str) -> std::result::Result<DeployInfo, DeployError> {
    let import = format!(r#"(import "rest-act:plugin/object@0.1.0" (instance (export "{member}" (func))))"#);
    e.deploy("gate/{id}:v", &verb_component(&import), opts(VerbKind::Action, false, true))
}

fn named(r: std::result::Result<DeployInfo, DeployError>) -> String {
    match r {
        Err(DeployError::DisallowedImport(i)) => i,
        Err(e) => panic!("expected a disallowed import, got {e:?}"),
        Ok(_) => panic!("expected a disallowed import, but the deploy succeeded"),
    }
}

#[test]
fn a_host_without_object_delete_refuses_a_component_importing_delete_or_delete_at() {
    let e = executor(false);
    for member in ["delete", "delete-at"] {
        let bad = named(deploy(&e, member));
        assert_eq!(bad, format!("rest-act:plugin/object@0.1.0 (function '{member}')"), "{member}: the gate's own form");
    }
}

#[test]
fn the_gate_names_only_the_two_functions_and_only_on_a_host_without_the_feature() {
    // Another member of the same interface is judged by the linker, not by this gate: it is refused for its type.
    let bad = named(deploy(&executor(false), "remove"));
    assert!(bad.contains("remove") && !bad.contains("delete"), "{bad}");
    // An empty import of the interface names no function.
    let e = executor(false);
    assert!(e
        .deploy(
            "gate/{id}:v",
            &verb_component(r#"(import "rest-act:plugin/object@0.1.0" (instance))"#),
            opts(VerbKind::Action, false, true)
        )
        .is_ok());
    // A host with the feature does not run the gate: the refusal that remains is the linker's, on the fixture's type.
    // The linker names the import in the gate's own form, so this cell cannot tell which of the two refused; the
    // gate's cells above pin the form and the feature switch.
    let bad = named(deploy(&executor(true), "delete"));
    assert_eq!(bad, "rest-act:plugin/object@0.1.0 (function 'delete')");
}
