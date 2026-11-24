//! A deployment record states the kind of its code (restactd#1816).
//!
//! An isolation worker's restore needs one bit per record, whether `sha256` names a component, and
//! reads the blob for it unless the record says. These cells pin that every writer of a code-bearing
//! record says.
//!
//! Filter: `cargo test -p restactd --lib restore_blob_read_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::Policy;
use crate::store::{MemStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, StoreRole, VerbKind, WasmtimeExecutor};

pub(crate) const PAD: usize = 4096;

pub(crate) fn opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

/// A valid verb component, distinct per `i`, with a `PAD`-byte data segment so its body dwarfs its header.
pub(crate) fn padded(i: usize) -> Vec<u8> {
    let pad = "a".repeat(PAD);
    crate::tests::link_at_deploy_tests::verb_component(&format!(
        r#"(core module (func (export "f{i}")) (memory 1) (data (i32.const 0) "{pad}"))"#
    ))
}

pub(crate) fn build(store: Arc<dyn Store>, role: StoreRole) -> WasmtimeExecutor {
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    WasmtimeExecutor::with_backends(store, coordinator, Arc::new(crate::quota::Quotas::from_env()), role).expect("executor")
}

/// The `component` member of the stored record, as the store serializes it (absent when false).
fn component_flag(store: &Arc<dyn Store>, route: &str) -> serde_json::Value {
    serde_json::to_value(store.deployment(route).unwrap().expect("record")).unwrap()["component"].clone()
}

#[test]
fn deploy_code_replacement_and_rollback_record_the_component_kind() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = build(store.clone(), StoreRole::Server);
    let first = exec.deploy("rb:w", &padded(1), opts()).expect("deploy");
    assert_eq!(component_flag(&store, "rb:w"), true, "deploy");
    exec.replace_code("rb:w", &padded(2), None, None, None).expect("exists").expect("replace");
    assert_eq!(component_flag(&store, "rb:w"), true, "code replacement");
    exec.rollback("rb:w", &first.sha256, None, None, None, None, None).expect("exists").expect("rollback");
    assert_eq!(component_flag(&store, "rb:w"), true, "rollback");
}

/// Every writer of a code-bearing record records the kind, whatever the route's shape.
#[test]
fn an_instance_path_definition_records_the_component_kind() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    build(store.clone(), StoreRole::Server).deploy("rb/{id}:inst", &padded(5), opts()).expect("deploy");
    assert_eq!(component_flag(&store, "rb/{id}:inst"), true);
}

/// A script verb's record names the runner, a component, so a worker indexes it unread.
#[test]
fn a_script_verb_records_the_component_kind_of_its_runner() {
    use crate::tests::require_artifact::Artifact;
    let rel = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
    let Ok(runner) = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)) else {
        crate::tests::require_artifact::missing(Artifact::Js, rel);
        return;
    };
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let exec = build(store.clone(), StoreRole::Server);
    exec.register_script_runtime("text/javascript", &runner).expect("register js runner");
    let o = DeployOptions { source_media_type: "text/javascript".to_string(), ..opts() };
    exec.deploy_source("rb:js", b"function invoke(i){ return 'ok'; }", o).expect("deploy script");
    assert_eq!(component_flag(&store, "rb:js"), true);
}

/// Only `commit_wasm` and `commit_source` build a record from scratch, and both state the kind: a third
/// writer, or one that forgets it, sends every isolated call back to reading that blob.
///
/// The scan covers `deploy.rs`, where both live, with the literals' exact indentation; a writer added in
/// another file is not caught here. It cannot go unnoticed either way: a struct literal names every field,
/// so a new writer must decide the kind, and `false` (unknown) fails safe, as the worker then reads the blob.
#[test]
fn only_the_two_commit_paths_build_a_record_and_both_record_the_kind() {
    let src = include_str!("../wasm_exec/deploy.rs");
    assert_eq!(src.matches("let mut rec = DeploymentRecord {").count(), 2, "a new writer of deployment records needs the kind decided");
    assert_eq!(src.matches("            component: true,\n").count(), 2, "both writers record the kind");
}
