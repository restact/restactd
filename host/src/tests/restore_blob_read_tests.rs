//! A worker's restore reads no deployed code it does not run (restactd#1816).
//!
//! Under process isolation every call's worker restores the registry, and deciding whether a record's
//! code is a component needs one bit, not the bytes. A record states its kind, so the restore indexes it
//! unread and the call that runs the code reads it once. These tests count blob bytes at the store seam
//! (never time) over N distinct, padded components: a restore may read a header-sized constant per
//! record, and reading the bodies is the failure.
//!
//! The first cells pin the writers of the kind; the rest pin the isolation worker's restore and its check
//! at invoke. The cells that run a worker build the `IsolationWorker` role, the one `worker.rs` constructs;
//! the writer cells use `Server`, the role that writes.
//!
//! Filter: `cargo test -p restactd --lib restore_blob_read_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use crate::auth::Principal;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::policy::Policy;
use crate::store::{sha256_hex, DeploymentRecord, FsStore, MemStore, Store};
use crate::tests::blob_read_tests::CountingStore;
use crate::wasm_exec::{DeployOptions, Limits, StoreRole, VerbKind, WasmtimeExecutor};

pub(crate) const N: usize = 50;
/// What a restore may read per record: a header, not a body.
pub(crate) const HEADER_BOUND: u64 = 64;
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
    WasmtimeExecutor::with_backends(store, coordinator, Arc::new(crate::quota::Quotas::from_env()), role)
        .expect("executor")
}

/// Deploy `N` distinct components into `store`; return each route with its blob sha.
pub(crate) fn deploy_all(store: &Arc<dyn Store>) -> Vec<(String, String)> {
    let exec = build(store.clone(), StoreRole::Server);
    (0..N)
        .map(|i| {
            let route = format!("rb:v{i}");
            let info = exec.deploy(&route, &padded(i), opts()).expect("deploy");
            (route, info.sha256)
        })
        .collect()
}

fn stores() -> Vec<(&'static str, Arc<dyn Store>, Option<tempfile::TempDir>)> {
    let dir = tempfile::tempdir().unwrap();
    let fs: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).unwrap());
    vec![("mem", Arc::new(MemStore::new()), None), ("fs", fs, Some(dir))]
}

fn a_worker_restore_reads_no_component_bodies() {
    for (label, store, _guard) in stores() {
        let deployed = deploy_all(&store);
        let counting = CountingStore::new(store);
        let exec = build(counting.clone(), StoreRole::IsolationWorker);
        assert_eq!(exec.descriptors().len(), N, "{label}: control: every record restored");
        let bound = HEADER_BOUND * N as u64;
        assert!(
            counting.bytes_read() <= bound,
            "{label}: a worker restore of {N} distinct components read {} blob bytes (bound {bound}; bodies are about {} each)",
            counting.bytes_read(),
            PAD
        );
        assert_eq!(deployed.len(), N);
    }
}

/// The code a call runs is still fetched and verified on the call's own path, and only that code.
fn an_invoke_after_a_worker_restore_reads_only_the_blob_it_runs() {
    for (label, store, _guard) in stores() {
        let deployed = deploy_all(&store);
        let counting = CountingStore::new(store);
        let exec = build(counting.clone(), StoreRole::IsolationWorker);
        counting.reset();
        let (route, sha) = &deployed[7];
        exec.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
            .unwrap_or_else(|e| panic!("{label}: the restored verb runs: {e:?}"));
        assert!(counting.reads_of(sha) >= 1, "{label}: the blob a call runs is read on the call's path");
        for (other, other_sha) in deployed.iter().filter(|(r, _)| r != route) {
            assert_eq!(counting.reads_of(other_sha), 0, "{label}: invoking {route} read {other}'s blob");
        }
    }
}

/// A record in today's stored JSON shape, with no `component` field, restores in the worker and runs.
fn a_record_written_before_any_new_field_restores_in_a_worker_and_runs() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let bytes = padded(1);
    let sha = sha256_hex(&bytes);
    store.put_blob(&sha, &bytes).unwrap();
    let json = format!(
        r#"{{"route":"rb:old","kind":"action","sha256":"{sha}","fuel":1000000,"memory_bytes":16777216,"wall_clock_ms":5000,
            "allowed_calls":[],"imports":[],"source_media_type":"application/wasm","created_at_unix":42,"owner":"anonymous",
            "read":"public","execute":"public","write":"owner","data_properties":[]}}"#
    );
    let rec: DeploymentRecord = serde_json::from_str(&json).expect("today's record shape parses");
    store.put_deployment(&rec).unwrap();
    let exec = build(store, StoreRole::IsolationWorker);
    assert!(exec.verb_info("rb:old").is_some(), "the old-shape record is indexed");
    exec.invoke("rb:old", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect("and runs");
}

/// A record in today's shape over a core module (no kind, no source) is read at restore, as on every node, and
/// skipped: it resolves as not deployed. Widening the kind-known path to it would answer 503 here instead.
fn a_legacy_core_module_record_is_read_once_at_restore_and_resolves_as_not_deployed() {
    for (label, store, _guard) in stores() {
        let bytes = wat::parse_str("(module)").unwrap();
        let sha = sha256_hex(&bytes);
        store.put_blob(&sha, &bytes).unwrap();
        let json = format!(
            r#"{{"route":"rb:core","kind":"action","sha256":"{sha}","fuel":1000000,"memory_bytes":16777216,"wall_clock_ms":5000,
                "allowed_calls":[],"imports":[],"source_media_type":"application/wasm","created_at_unix":42,"owner":"anonymous",
                "read":"public","execute":"public","write":"owner","data_properties":[]}}"#
        );
        store
            .put_deployment(&serde_json::from_str::<DeploymentRecord>(&json).expect("today's record shape parses"))
            .unwrap();
        let counting = CountingStore::new(store);
        let exec = build(counting.clone(), StoreRole::IsolationWorker);
        assert_eq!(counting.reads_of(&sha), 1, "{label}: the restore reads a record that states no kind, once");
        assert!(exec.verb_info("rb:core").is_none(), "{label}: a core module is skipped, never indexed");
        assert!(
            matches!(
                invoke(&exec, "rb:core"),
                Err(crate::wasm_exec::InvokeError::VerbNotDeployed | crate::wasm_exec::InvokeError::NotFound)
            ),
            "{label}: it answers not deployed, not a store fault"
        );
    }
}

/// A stored record in today's JSON shape plus `"component":true`, over `bytes` stored at `sha`.
fn put_claiming_component(store: &Arc<dyn Store>, route: &str, sha: &str) {
    let json = format!(
        r#"{{"route":"{route}","kind":"action","sha256":"{sha}","fuel":1000000,"memory_bytes":16777216,"wall_clock_ms":5000,
            "allowed_calls":[],"imports":[],"source_media_type":"application/wasm","created_at_unix":42,"owner":"anonymous",
            "read":"public","execute":"public","write":"owner","data_properties":[],"component":true}}"#
    );
    store.put_deployment(&serde_json::from_str::<DeploymentRecord>(&json).expect("record parses")).unwrap();
}

fn invoke(exec: &WasmtimeExecutor, route: &str) -> Result<Vec<u8>, crate::wasm_exec::InvokeError> {
    exec.invoke(route, Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
}

/// A record that claims a component over bytes that are not one fails closed at invoke: the damaged-blob
/// 503 (`Unavailable`), never a 404 and never a run.
fn a_component_claim_over_bytes_that_are_not_a_component_answers_unavailable() {
    let core_module = wat::parse_str("(module)").unwrap();
    for (what, bytes) in [("a core module", core_module), ("garbage", b"not wasm at all".to_vec())] {
        for (label, store, _guard) in stores() {
            let sha = sha256_hex(&bytes);
            store.put_blob(&sha, &bytes).unwrap();
            put_claiming_component(&store, "rb:liar", &sha);
            let exec = build(store, StoreRole::IsolationWorker);
            match invoke(&exec, "rb:liar") {
                Err(crate::wasm_exec::InvokeError::Unavailable(_)) => {}
                other => panic!("{label} {what}: expected the damaged-blob Unavailable, got {other:?}"),
            }
        }
    }
}

/// A component claim whose blob is gone still indexes (declarations, resolution) and answers `Unavailable`.
fn a_component_claim_with_the_blob_deleted_answers_unavailable_not_not_found() {
    for (label, store, _guard) in stores() {
        put_claiming_component(&store, "rb:gone", &sha256_hex(b"never stored"));
        let exec = build(store, StoreRole::IsolationWorker);
        match invoke(&exec, "rb:gone") {
            Err(crate::wasm_exec::InvokeError::Unavailable(_)) => {}
            other => panic!("{label}: expected Unavailable, got {other:?}"),
        }
        assert!(exec.verb_info("rb:gone").is_some(), "{label}: the record stays indexed");
    }
}

/// The `component` member of the stored record, as the store serializes it (absent when false).
fn component_flag(store: &Arc<dyn Store>, route: &str) -> serde_json::Value {
    serde_json::to_value(store.deployment(route).unwrap().expect("record")).unwrap()["component"].clone()
}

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
fn an_instance_path_definition_records_the_component_kind() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    build(store.clone(), StoreRole::Server).deploy("rb/{id}:inst", &padded(5), opts()).expect("deploy");
    assert_eq!(component_flag(&store, "rb/{id}:inst"), true);
}

/// A script verb's record names the runner, a component, so a worker indexes it unread.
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
fn only_the_two_commit_paths_build_a_record_and_both_record_the_kind() {
    let src = include_str!("../wasm_exec/deploy.rs");
    assert_eq!(
        src.matches("let mut rec = DeploymentRecord {").count(),
        2,
        "a new writer of deployment records needs the kind decided"
    );
    assert_eq!(src.matches("            component: true,\n").count(), 2, "both writers record the kind");
}

/// A root component that composes into `rb:leaf` `calls` times. It answers with the last call's result when
/// `answer_with_child`, so a refused child shows in the root's own outcome; otherwise it answers empty.
fn composing_root(calls: usize, answer_with_child: bool) -> Vec<u8> {
    let call = "i32.const 2048 i32.const 7 i32.const 0 i32.const 0 i32.const 256 call $compose ".repeat(calls);
    let answer = if answer_with_child { 256 } else { 0 };
    wat::parse_str(format!(
        r#"(component
  (import "rest-act:plugin/compose@0.1.0" (instance $comp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "invoke" (func (param "verb" string) (param "input" (list u8)) (result (result (list u8) (error $e2)))))))
  (core module $libc
    (memory (export "memory") 1)
    (data (i32.const 2048) "rb:leaf")
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $p i32)
      global.get $bump local.set $p
      global.get $bump local.get 3 i32.add global.set $bump
      local.get $p))
  (core instance $libc (instantiate $libc))
  (core func $cinv (canon lower (func $comp "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))
  (core module $m
    (import "h" "compose" (func $compose (param i32 i32 i32 i32 i32)))
    (func (export "invoke") (param i32 i32) (result i32)
      {call}
      i32.const {answer}))
  (core instance $i (instantiate $m (with "h" (instance (export "compose" (func $cinv))))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

/// `rb:root` composing into `rb:leaf`, both deployed into `store`; returns their blob shas (root, leaf).
fn seed_tree(store: &Arc<dyn Store>, root: &[u8]) -> (String, String) {
    let seed = build(store.clone(), StoreRole::Server);
    let leaf = crate::tests::tree_deadline_tests::chain_component(0, 1, None, false);
    let leaf_sha = seed.deploy("rb:leaf", &leaf, opts()).expect("leaf").sha256;
    let root_opts =
        DeployOptions { grant_compose: true, allowed_calls: ["rb:leaf".to_string()].into_iter().collect(), ..opts() };
    let root_sha = seed.deploy("rb:root", root, root_opts).expect("root").sha256;
    (root_sha, leaf_sha)
}

/// A composed call into one verb 50 times reads that verb's blob a constant number of times, not once per call.
/// Two is the check at invoke plus the compile path's own load; fifty would be a per-frame read.
fn a_tree_calling_one_verb_fifty_times_does_not_read_its_blob_per_frame() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let (root_sha, leaf_sha) = seed_tree(&store, &composing_root(50, false));
    let counting = CountingStore::new(store);
    let exec = build(counting.clone(), StoreRole::IsolationWorker);
    invoke(&exec, "rb:root").expect("the tree runs");
    assert!(
        counting.reads_of(&leaf_sha) <= 2,
        "the leaf's blob was read {} times for one invocation",
        counting.reads_of(&leaf_sha)
    );
    assert!(
        counting.reads_of(&root_sha) <= 2,
        "the root's blob was read {} times for one invocation",
        counting.reads_of(&root_sha)
    );
}

/// A composed child whose blob is gone is refused at its own frame, as a fenced child is: the root's reply
/// carries the refusal, the root is not marked as a store fault (the parent answers the root's own outcome),
/// and a readable child runs under the same root.
fn a_composed_child_with_its_blob_gone_is_refused_and_the_root_is_not_marked() {
    use crate::registry::CodeFault;
    for (label, store, _guard) in stores() {
        let (_, leaf_sha) = seed_tree(&store, &composing_root(1, true));
        let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
        let healthy = crate::request::with_request(ctx.clone(), || {
            invoke(&build(store.clone(), StoreRole::IsolationWorker), "rb:root")
        });
        assert!(healthy.is_ok(), "{label}: control: with the child readable the root answers its result: {healthy:?}");
        assert_eq!(ctx.store_fault(), None, "{label}: control: nothing marked");

        for fault_kind in [CodeFault::Missing, CodeFault::ReadError] {
            let fault = crate::tests::fault_store_tests::FaultStore::new(store.clone());
            match fault_kind {
                CodeFault::ReadError => fault.fail_get_blob(&leaf_sha),
                CodeFault::Missing => fault.hide_blob(&leaf_sha),
            }
            let exec = build(fault, StoreRole::IsolationWorker);
            let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
            let res = crate::request::with_request(ctx.clone(), || invoke(&exec, "rb:root"));
            assert!(res.is_err(), "{label} {fault_kind:?}: the refused child reaches the root's reply: {res:?}");
            assert!(
                !matches!(
                    res,
                    Err(crate::wasm_exec::InvokeError::Unavailable(_) | crate::wasm_exec::InvokeError::Busy { .. })
                ),
                "{label} {fault_kind:?}: the root's own outcome is answered, not the child's store fault: {res:?}"
            );
            assert_eq!(ctx.store_fault(), None, "{label} {fault_kind:?}: only a root's fault is marked for the parent");
            // The child is refused by the code check, not by a raw store error surfacing as a trap.
            match &res {
                Err(crate::wasm_exec::InvokeError::Guest { code, message }) => {
                    assert_eq!(
                        code, "unavailable",
                        "{label} {fault_kind:?}: the child's refusal is the fenced answer: {res:?}"
                    );
                    assert!(
                        !message.contains(&leaf_sha),
                        "{label} {fault_kind:?}: no blob digest reaches the caller: {res:?}"
                    );
                }
                other => {
                    panic!("{label} {fault_kind:?}: expected the root to fail with the child's refusal: {other:?}")
                }
            }
        }
    }
}

/// A record whose blob is gone keeps its paused flag and HTTP declaration in a worker's registry: the restore
/// holds the record's declarations whether or not the code can be read.
fn a_record_with_its_blob_deleted_keeps_its_paused_flag_and_http_declaration_in_a_worker() {
    for (label, store, _guard) in stores() {
        let info = build(store.clone(), StoreRole::Server).deploy("rb:hk", &padded(3), opts()).expect("deploy");
        let mut rec = store.deployment("rb:hk").unwrap().expect("record");
        rec.paused = true;
        rec.http = Some(crate::http_verb::HttpDecl::default());
        store.put_deployment(&rec).unwrap();
        let fault = crate::tests::fault_store_tests::FaultStore::new(store);
        fault.hide_blob(&info.sha256);
        let exec = build(fault, StoreRole::IsolationWorker);
        assert!(exec.verb_info("rb:hk").is_some_and(|v| v.paused), "{label}: the paused flag survives the restore");
        assert!(
            exec.verb_info("rb:hk").expect("indexed").http.is_some(),
            "{label}: the HTTP declaration survives the restore"
        );
        match invoke(&exec, "rb:hk") {
            Err(crate::wasm_exec::InvokeError::Unavailable(_)) => {}
            other => panic!("{label}: expected Unavailable, got {other:?}"),
        }
    }
}

/// A read error answers `Busy` with the retry hint, and a missing blob does not.
fn a_worker_answers_a_read_error_busy_and_marks_the_store_fault_for_the_parent() {
    use crate::registry::CodeFault;
    for (label, store, _guard) in stores() {
        let info = build(store.clone(), StoreRole::Server).deploy("rb:flaky", &padded(4), opts()).expect("deploy");
        for (fault_kind, expect_busy) in [(CodeFault::ReadError, true), (CodeFault::Missing, false)] {
            let fault = crate::tests::fault_store_tests::FaultStore::new(store.clone());
            match fault_kind {
                CodeFault::ReadError => fault.fail_get_blob(&info.sha256),
                CodeFault::Missing => fault.hide_blob(&info.sha256),
            }
            let exec = build(fault, StoreRole::IsolationWorker);
            let ctx = Arc::new(crate::request::RequestContext::new("POST", Vec::new()));
            let res = crate::request::with_request(ctx.clone(), || invoke(&exec, "rb:flaky"));
            let marked = ctx.store_fault();
            match (&res, expect_busy) {
                (Err(crate::wasm_exec::InvokeError::Busy { retry_after_secs: 1, .. }), true) => {}
                (Err(crate::wasm_exec::InvokeError::Unavailable(_)), false) => {}
                other => panic!("{label} {fault_kind:?}: unexpected answer {other:?}"),
            }
            assert_eq!(
                marked,
                Some(("rb:flaky".to_string(), fault_kind)),
                "{label} {fault_kind:?}: the worker's only report is the marked store fault"
            );
        }
    }
}

/// A real worker answers a damaged, missing or unreadable blob the way the in-process executor does, and the
/// parent's detail and `Retry-After` are its own (the worker reports only the typed fault, never the store's text).
fn a_real_worker_and_the_in_process_executor_answer_a_missing_damaged_or_unreadable_blob_alike() {
    use std::os::unix::fs::PermissionsExt;
    let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return;
    };
    for damage in ["missing", "overwritten", "unreadable"] {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::store::fs_store_root(dir.path());
        let store: Arc<dyn Store> = Arc::new(FsStore::open(root.clone()).unwrap());
        let inner = WasmtimeExecutor::new(store.clone()).unwrap();
        let mut pe =
            crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host.clone());
        let sha = crate::executors::Executor::deploy(&pe, "rb:real", &padded(9), opts()).expect("deploy").sha256;
        let blob = root.join("blobs").join(format!("{sha}.wasm"));
        assert!(blob.is_file(), "{damage}: control: the blob is where the test damages it");
        match damage {
            "missing" => std::fs::remove_file(&blob).unwrap(),
            "overwritten" => std::fs::write(&blob, b"not what was stored").unwrap(),
            _ => std::fs::set_permissions(&blob, std::fs::Permissions::from_mode(0o000)).unwrap(),
        }
        if damage == "unreadable" && std::fs::read(&blob).is_ok() {
            eprintln!("  (skip) this user reads a mode-000 file");
            continue;
        }
        let inproc = build(store, StoreRole::Worker);
        let want_busy = damage == "unreadable";
        for (who, answer) in [
            (
                "worker",
                crate::executors::Executor::invoke(
                    &pe,
                    "rb:real",
                    Some(VerbKind::Action),
                    &Principal::anonymous(),
                    Vec::new(),
                ),
            ),
            ("in-process", invoke(&inproc, "rb:real")),
        ] {
            match (&answer, want_busy) {
                (Err(crate::wasm_exec::InvokeError::Busy { retry_after_secs: 1, detail }), true) => {
                    assert!(!detail.contains(sha.as_str()), "{damage} {who}: the detail names the blob")
                }
                (Err(crate::wasm_exec::InvokeError::Unavailable(detail)), false) => {
                    assert!(!detail.contains(sha.as_str()), "{damage} {who}: the detail names the blob")
                }
                other => panic!("{damage} {who}: unexpected answer {other:?}"),
            }
        }
    }
}

#[test]
fn worker_restore_and_legacy_component_cases() {
    crate::tests::test_support::run_cases!(
        a_worker_restore_reads_no_component_bodies,
        an_invoke_after_a_worker_restore_reads_only_the_blob_it_runs,
        a_record_written_before_any_new_field_restores_in_a_worker_and_runs,
        a_legacy_core_module_record_is_read_once_at_restore_and_resolves_as_not_deployed,
        a_component_claim_over_bytes_that_are_not_a_component_answers_unavailable,
        a_component_claim_with_the_blob_deleted_answers_unavailable_not_not_found,
    );
}

#[test]
fn component_kind_recording_across_commit_paths() {
    crate::tests::test_support::run_cases!(
        deploy_code_replacement_and_rollback_record_the_component_kind,
        an_instance_path_definition_records_the_component_kind,
        a_script_verb_records_the_component_kind_of_its_runner,
        only_the_two_commit_paths_build_a_record_and_both_record_the_kind,
    );
}

#[test]
fn worker_blob_caching_deletion_and_read_error_cases() {
    crate::tests::test_support::run_cases!(
        a_tree_calling_one_verb_fifty_times_does_not_read_its_blob_per_frame,
        a_composed_child_with_its_blob_gone_is_refused_and_the_root_is_not_marked,
        a_record_with_its_blob_deleted_keeps_its_paused_flag_and_http_declaration_in_a_worker,
        a_worker_answers_a_read_error_busy_and_marks_the_store_fault_for_the_parent,
        a_real_worker_and_the_in_process_executor_answer_a_missing_damaged_or_unreadable_blob_alike,
    );
}
