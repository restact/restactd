//! A damaged `objects.json` under process isolation. The server opened the store before the file
//! was damaged; each invocation then runs in a REAL worker process that opens the data directory
//! itself. The worker must not die at open: a verb that needs no object access still answers,
//! and a verb that queries objects gets `503 unavailable`, the same as in-process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

fn js_opts(grant_data: bool) -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: HashSet::new(),
        source_media_type: "text/javascript".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data,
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

const PLAIN: &str = "function invoke(i){ return 'plain-ok'; }";
const QUERY: &str = r#"function invoke(i){ return JSON.stringify(obj.query({prefix:"idx/", limit:10})); }"#;

#[test]
fn a_damaged_object_index_does_not_break_a_worker_that_needs_no_objects() {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    // The in-process executor over the same directory, with its own cold handle.
    let inproc =
        WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
    let inner = WasmtimeExecutor::new(store).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    // The worker's FsStore needs the server's page-token key.
    FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    inproc.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    for (name, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        exec.deploy_source("wrk:plain", PLAIN.as_bytes(), js_opts(false)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        exec.deploy_source("wrk:query", QUERY.as_bytes(), js_opts(true)).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    }
    // Control: with an intact index both answer.
    let anon = Principal::anonymous();
    for (name, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        let out = exec
            .invoke("wrk:plain", Some(VerbKind::Action), &anon, Vec::new())
            .unwrap_or_else(|e| panic!("{name}: control plain: {e:?}"));
        assert_eq!(out, b"plain-ok", "{name}");
    }

    let index = crate::store::fs_store_root(dir.path()).join("objects.json");
    let garbage: &[u8] = b"{ this is not json";
    std::fs::write(&index, garbage).unwrap();

    for (name, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        match exec.invoke("wrk:plain", Some(VerbKind::Action), &anon, Vec::new()) {
            Ok(out) => assert_eq!(out, b"plain-ok", "{name}"),
            Err(e) => {
                let (status, code, detail) = crate::http_util::invoke_error_parts(e);
                panic!("{name}: a verb with no object grant must still answer 200 over a damaged index, got {status} {code}: {detail}");
            }
        }
        let err = match exec.invoke("wrk:query", Some(VerbKind::Action), &anon, Vec::new()) {
            Err(e) => e,
            Ok(out) => {
                panic!("{name}: obj.query over a damaged index must fail, got {}", String::from_utf8_lossy(&out))
            }
        };
        let (status, code, detail) = crate::http_util::invoke_error_parts(err);
        assert_eq!((status, code.as_str()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"), "{name}: {detail}");
    }
    assert_eq!(std::fs::read(&index).unwrap(), garbage, "no executor rewrites the damaged index");
}
