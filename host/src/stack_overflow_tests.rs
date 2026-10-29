//! A guest that recurses without bound overflows its wasm stack. That is the verb's fault, not
//! the host's: the caller gets a resource-limit problem from the existing registry
//! (`memory-limit` 507, or `cpu-budget` 429), never `500 trap`. The host keeps serving.
//!
//! The fixture is a component whose `invoke` calls itself and adds to the result, so the call
//! cannot be turned into a loop. Each leg runs on both executor backends (in-process, and the
//! process-isolation executor, whose real worker classifies the trap).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;

use crate::executors::Executor;
use crate::auth::Principal;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

/// `invoke` recurses forever; the `i32.add` after the call defeats tail-call lowering.
const RECURSE: &str = r#"(component
  (core module $m
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func $r (export "invoke") (param i32 i32) (result i32)
      local.get 0
      local.get 1
      call $r
      i32.const 1
      i32.add))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#;

fn opts(kind: VerbKind) -> DeployOptions {
    DeployOptions {
        kind,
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
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

fn executors(store: Arc<dyn Store>) -> Vec<(&'static str, Arc<dyn Executor>, Option<tempfile::TempDir>)> {
    let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let dir = tempfile::tempdir().expect("tempdir");
    let inner = WasmtimeExecutor::new(store).expect("executor");
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
    FsStore::open(dir.path()).expect("worker store").page_token_key(&[7u8; 32]).expect("page-token key");
    pe.set_exe(crate::delegation_stamp_tests::host_binary().expect("restactd binary"));
    let process: Arc<dyn Executor> = Arc::new(pe);
    vec![("in-process", inproc, None), ("process-isolation", process, Some(dir))]
}

#[test]
fn a_guest_stack_overflow_is_a_resource_limit_not_a_500_trap() {
    let bytes = wat::parse_str(RECURSE).expect("fixture is valid WAT");
    for kind in [VerbKind::Function, VerbKind::Action] {
        for (backend, exec, _keep) in executors(Arc::new(MemStore::new())) {
            exec.deploy("so:recurse", &bytes, opts(kind)).unwrap_or_else(|e| panic!("{backend}: deploy: {e:?}"));
            let err = match exec.invoke("so:recurse", Some(kind), &Principal::anonymous(), Vec::new()) {
                Err(e) => e,
                Ok(_) => panic!("{backend}/{kind:?}: unbounded recursion cannot succeed"),
            };
            let (status, code, detail) = crate::http_util::invoke_error_parts(err);
            assert_ne!(status, StatusCode::INTERNAL_SERVER_ERROR, "{backend}/{kind:?}: a stack overflow is not a server fault: {code}: {detail}");
            assert_ne!(code, "trap", "{backend}/{kind:?}: must not surface as a generic trap: {detail}");
            match code.as_str() {
                "memory-limit" => assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE, "{backend}/{kind:?}"),
                "cpu-budget" => assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{backend}/{kind:?}"),
                other => panic!("{backend}/{kind:?}: expected an existing resource-limit code (memory-limit or cpu-budget), got {other} ({status}): {detail}"),
            }
            // The host is unharmed: the same verb answers the same way again.
            assert!(exec.invoke("so:recurse", Some(kind), &Principal::anonymous(), Vec::new()).is_err(), "{backend}/{kind:?}: second call");
        }
    }
}
