//! Restoring the deployed verbs does work linear in their count (restactd#1787).
//!
//! The boot restore (`Server` role) and every isolation worker's restore (`Worker` role) both run
//! `load_from_store`, one `index_one` per stored record. These tests seed a store with N records and
//! count `Seg` comparisons inside the registry (`registry::work`), never time: a restore whose work
//! per record grows with N is quadratic. Every record shares one verb name, so a scan that tests the
//! verb first still compares each entry's path.
//!
//! One filter selects the file: `cargo test -p restactd --lib registry_restore_work_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::registry::work;
use crate::store::{sha256_hex, DeploymentRecord, MemStore, Store};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor};

/// A component header: enough for `looks_like_component`, so a record indexes without compiling.
const COMPONENT: [u8; 8] = [0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
/// Comparisons per restored record, however many records there are: a few probes of an index.
const PER_RECORD_BOUND: u64 = 8;
const SMALL: usize = 500;
const LARGE: usize = 2000;

fn record(route: &str, sha: &str) -> DeploymentRecord {
    DeploymentRecord {
        call_owners: Default::default(),
        code_written_by: None,
        code_full_authority: false,
        code_written_delegated: false,
        declarations_written_by: None,
        props_written_by: None,
        route: route.to_string(),
        kind: crate::wasm_exec::VerbKind::Action,
        sha256: sha.to_string(),
        fuel: 1,
        memory_bytes: 2,
        wall_clock_ms: 3,
        allowed_calls: Vec::new(),
        action_calls: Default::default(),
        imports: Vec::new(),
        source_media_type: "application/wasm".to_string(),
        created_at_unix: 42,
        owner: "anonymous".to_string(),
        read: vec!["public".to_string()],
        execute: vec!["public".to_string()],
        write: vec!["owner".to_string()],
        granted_compose: false,
        granted_data: false,
        granted_event: false,
        granted_llm: false,
        grants_held: None,
        http: None,
        produces: None,
        description: None,
        requires: Vec::new(),
        input_schema: None,
        output_schema: None,
        source_sha256: None,
        component: false,
        data_properties: vec![],
        runs_as_owner: false,
        invoker_grant: false,
        invoker_via: Vec::new(),
        paused: false,
        deployed_by: None,
        first_deployed_at_unix: None,
        code_deployed_at_unix: None,
        history: vec![],
        delegation: Default::default(),
    }
}

/// A store holding `n` deployments of the verb `run` at `items/i00000`..., all on one blob.
fn seeded(n: usize) -> Arc<dyn Store> {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let sha = sha256_hex(&COMPONENT);
    store.put_blob(&sha, &COMPONENT).unwrap();
    for i in 0..n {
        store.put_deployment(&record(&format!("items/i{i:05}:run"), &sha)).unwrap();
    }
    store
}

fn build(store: &Arc<dyn Store>, role: StoreRole) -> WasmtimeExecutor {
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    WasmtimeExecutor::with_backends(store.clone(), coordinator, Arc::new(crate::quota::Quotas::from_env()), role)
        .expect("executor")
}

/// Comparisons a restore of `n` records made, beyond what an empty store's restore makes.
fn restore_work(n: usize, role: StoreRole) -> u64 {
    let empty = seeded(0);
    work::reset();
    drop(build(&empty, role));
    let base = work::seg_eq();
    let store = seeded(n);
    work::reset();
    let exec = build(&store, role);
    let w = work::seg_eq().saturating_sub(base);
    assert_eq!(exec.descriptors().len(), n, "control: every record was restored");
    w
}

fn assert_linear(role: StoreRole, label: &str) {
    let (small, large) = (restore_work(SMALL, role), restore_work(LARGE, role));
    let bound = PER_RECORD_BOUND * LARGE as u64;
    assert!(
        large <= bound,
        "{label} restore: {SMALL} records took {small} comparisons, {LARGE} took {large} (bound {bound})"
    );
    assert!(
        large <= small * (LARGE / SMALL) as u64 * 2 + PER_RECORD_BOUND,
        "{label} restore grew faster than the record count: {SMALL} -> {small}, {LARGE} -> {large}"
    );
}

#[test]
fn a_workers_restore_does_work_linear_in_the_record_count() {
    assert_linear(StoreRole::Worker, "worker");
}

#[test]
fn the_boot_restore_does_work_linear_in_the_record_count() {
    assert_linear(StoreRole::Server, "boot");
}

#[test]
fn a_reconcile_over_unchanged_records_does_work_linear_in_the_record_count() {
    let store = seeded(LARGE);
    let exec = build(&store, StoreRole::Worker);
    work::reset();
    exec.reload_all();
    let w = work::seg_eq();
    let bound = PER_RECORD_BOUND * LARGE as u64;
    assert!(w <= bound, "reload_all over {LARGE} unchanged records took {w} comparisons (bound {bound})");
    assert_eq!(exec.descriptors().len(), LARGE, "control: nothing was dropped");
}

/// What a restore must keep, whatever it does inside: both roles list the same routes in sorted order,
/// and a wildcard beside a literal resolves literal-first.
#[test]
fn a_restore_lists_sorted_and_resolves_literal_over_wildcard_in_both_roles() {
    let store = seeded(0);
    let sha = sha256_hex(&COMPONENT);
    store.put_blob(&sha, &COMPONENT).unwrap();
    let mut routes: Vec<String> =
        ["zz:run", "items/{id}:run", "items/7:run", "items:run", "items/{id}/sub/{id}:run", ":root"]
            .iter()
            .map(|r| r.to_string())
            .collect();
    for i in 0..60 {
        routes.push(format!("bulk/b{i:03}:run"));
    }
    for r in &routes {
        store.put_deployment(&record(r, &sha)).unwrap();
    }
    let mut listings = Vec::new();
    for role in [StoreRole::Worker, StoreRole::Server] {
        let exec = build(&store, role);
        let listed: Vec<String> = exec.descriptors().into_iter().map(|d| d.route).collect();
        assert_eq!(listed.len(), routes.len(), "{role:?}: every record listed once");
        assert!(listed.windows(2).all(|w| w[0] <= w[1]), "{role:?}: listing not sorted: {listed:?}");
        assert!(exec.resolve_kind("items/7:run").is_some());
        assert!(exec.resolve_kind("items/8:run").is_some(), "the wildcard serves the other ids");
        assert!(exec.resolve_kind("nowhere:run").is_none());
        listings.push(listed);
    }
    assert_eq!(listings[0], listings[1], "worker and boot restore list the same routes");
}
