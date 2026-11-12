//! restact#1041: the engine pins the threads proposal off. A core module that declares a `shared`
//! memory or uses an atomic instruction fails validation at deploy as `invalid-component`, on the
//! pooling allocator and on the on-demand fallback alike. Without the pin, the pool refused a shared
//! memory for its own reasons, but the on-demand allocator accepted it, and its growth bypassed the
//! verb's ResourceLimiter. Each refusal must be a parse failure, so the pool's own check can't pass
//! for the pin.
//!
//! Run with `cargo test -p restactd --lib wasm_threads`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use crate::policy::Policy;
use crate::store::MemStore;
use crate::wasm_exec::{DeployError, DeployOptions, Limits, VerbKind, WasmtimeExecutor};

fn opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Function,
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

/// (allocator, executor): the production engine (pooling) and the on-demand fallback.
fn engines() -> Vec<(&'static str, WasmtimeExecutor)> {
    vec![
        ("pooling", WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("pooling executor")),
        ("on-demand", WasmtimeExecutor::new_on_demand(Arc::new(MemStore::new())).expect("on-demand executor")),
    ]
}

/// A complete verb (it exports `invoke`) carrying `module` as an extra, uninstantiated core module,
/// so the only reason to refuse it is what `module` declares.
fn verb_with(module: &str) -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component(module)
}

const SHARED_MEMORY: &str = "(core module (memory 1 2 shared))";
// Atomic instructions on an ordinary (non-shared) memory: needs the threads proposal, not sharing.
const ATOMIC_LOAD: &str = "(core module (memory 1) (func (result i32) i32.const 0 i32.atomic.load))";
const ATOMIC_NOTIFY: &str =
    "(core module (memory 1) (func (result i32) i32.const 0 i32.const 1 memory.atomic.notify))";
const ATOMIC_RMW: &str = "(core module (memory 1) (func (result i32) i32.const 0 i32.const 1 i32.atomic.rmw.add))";

fn assert_refused(what: &str, module: &str) {
    for (alloc, exec) in engines() {
        let r = exec.deploy("threads:probe", &verb_with(module), opts());
        match r {
            Err(DeployError::InvalidComponent(m)) => {
                assert!(
                    m.contains("failed to parse") || m.contains("failed to compile"),
                    "{alloc}: {what}: the refusal must come from validation, not the allocator: {m}"
                );
            }
            Err(other) => panic!("{alloc}: {what}: expected InvalidComponent, got {other:?}"),
            Ok(_) => panic!("{alloc}: {what}: must be refused at deploy, was accepted"),
        }
    }
}

#[test]
fn a_shared_memory_is_refused_at_deploy_on_both_allocators() {
    assert_refused("shared memory", SHARED_MEMORY);
}

#[test]
fn an_atomic_load_is_refused_at_deploy_on_both_allocators() {
    assert_refused("i32.atomic.load", ATOMIC_LOAD);
}

#[test]
fn memory_atomic_notify_is_refused_at_deploy_on_both_allocators() {
    assert_refused("memory.atomic.notify", ATOMIC_NOTIFY);
}

#[test]
fn an_atomic_read_modify_write_is_refused_at_deploy_on_both_allocators() {
    assert_refused("i32.atomic.rmw.add", ATOMIC_RMW);
}

/// Control: the same fixture shape with a plain, unshared memory still deploys, so the refusals
/// above come from the threads pin and not from the fixture.
#[test]
fn a_plain_memory_still_deploys_on_both_allocators() {
    for (alloc, exec) in engines() {
        let bytes = verb_with("(core module (memory 1 2) (func (result i32) i32.const 0 i32.load))");
        exec.deploy("threads:control", &bytes, opts())
            .unwrap_or_else(|e| panic!("{alloc}: a plain memory must deploy: {e:?}"));
    }
}
