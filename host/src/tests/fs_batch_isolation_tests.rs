//! restactd#1793 under `RESTACT_ISOLATION=process`: a worker's atomic commit that the filesystem store refuses
//! part-way answers 503 `unavailable` and leaves every object it wrote as it was.
//!
//! The worker is the built `restactd` behind a wrapper script that exports `RESTACT_TEST_FS_BATCH_FAIL_AT`
//! (debug builds only), which makes the worker's own `FsStore` fail that path's state write inside
//! `put_attrs_batch`. The same verb runs first behind an unarmed wrapper: its three writes land, so a wrapper
//! that never starts the worker, or a verb that writes nothing, fails the cell instead of passing it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

fn js_opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: HashSet::new(),
        source_media_type: "text/javascript".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: false,
        grant_data: true,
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

/// A worker wrapper: atomic consistency and, when `fail_at` names a path, that path's batch write failing.
fn wrapper(dir: &Path, name: &str, fail_at: Option<&str>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let arm = fail_at
        .map(|p| format!("RESTACT_TEST_FS_BATCH_FAIL_AT='{p}'\nexport RESTACT_TEST_FS_BATCH_FAIL_AT\n"))
        .unwrap_or_default();
    let script = dir.join(name);
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nRESTACT_CONSISTENCY='atomic-invocation'\nexport RESTACT_CONSISTENCY\n{arm}exec '{}' \"$@\"\n",
            host.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

const A1: &str = "fsbiso/a1";
const MID: &str = "fsbiso/mid";
const Z1: &str = "fsbiso/z1";

#[test]
fn fsb_a_worker_whose_atomic_commit_the_store_refuses_part_way_leaves_every_object_unchanged() {
    let js = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = crate::store::fs_store_root(dir.path());
    let store: Arc<dyn Store> = Arc::new(FsStore::open(&root).unwrap());
    store.page_token_key(&[7u8; 32]).unwrap();
    let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
    inner.set_atomic_invocation(true);
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    let src = format!(
        r#"function invoke(i){{ obj.setAt("{A1}","k","new"); obj.setAt("{MID}","k","new"); obj.setAt("{Z1}","k","new"); return "ok"; }}"#
    );
    pe.deploy_source("fsbiso:go", src.as_bytes(), js_opts()).expect("deploy");
    let k = |p: &str| store.get_attrs(p).unwrap().get("k").and_then(|v| v.as_str().map(str::to_string));
    let seed = || {
        for p in [A1, MID, Z1] {
            store.put_attrs(p, &Attrs::from([("k".to_string(), "v0".into())])).unwrap();
        }
    };
    let anon = Principal::anonymous();

    // Control: behind an unarmed wrapper the same verb lands all three writes.
    seed();
    pe.set_exe(wrapper(dir.path(), "worker-ok.sh", None));
    pe.invoke("fsbiso:go", Some(VerbKind::Action), &anon, Vec::new())
        .unwrap_or_else(|e| panic!("control: the worker commit must succeed: {e:?}"));
    assert_eq!(
        [k(A1), k(MID), k(Z1)],
        [Some("new".into()), Some("new".into()), Some("new".into())],
        "control: the worker's batch landed"
    );

    // The armed worker's own store fails the middle key's state write.
    seed();
    pe.set_exe(wrapper(dir.path(), "worker-armed.sh", Some(MID)));
    let r = pe.invoke("fsbiso:go", Some(VerbKind::Action), &anon, Vec::new());
    let (status, code, detail) = match r {
        Err(e) => crate::http_util::invoke_error_parts(e),
        Ok(out) => panic!("a refused commit must fail the call, got {}", String::from_utf8_lossy(&out)),
    };
    assert_eq!((status, code.as_str()), (StatusCode::SERVICE_UNAVAILABLE, "unavailable"), "{detail}");
    assert_eq!(
        [k(A1), k(MID), k(Z1)],
        [Some("v0".into()), Some("v0".into()), Some("v0".into())],
        "no object the worker wrote moved"
    );
}
