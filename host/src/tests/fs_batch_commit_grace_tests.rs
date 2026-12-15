//! restactd#1793 under `RESTACT_ISOLATION=process`: the parent never kills a worker part-way through its atomic
//! commit, so a verb's write set lands whole or not at all.
//!
//! The worker is the built `restactd` behind a wrapper script that exports `RESTACT_TEST_FS_BATCH_PAUSE_DIR`
//! (debug builds only): the worker's own `FsStore` parks its batch after the first key lands, until the test
//! releases it. The test releases it 200 ms after the parent's kill deadline. A worker parked past its deadline
//! and killed leaves the first key written and the rest not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::Policy;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

/// The release lands 200 ms past this original kill time, inside the grant, so the cell proves the grant and not a
/// lucky original deadline.
const KILL_MS: u64 = 4_000;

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

/// A worker wrapper: atomic consistency and, when `pause_dir` is set, the batch parked after its first key.
fn wrapper(dir: &Path, name: &str, pause_dir: Option<&Path>) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let host = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
    let arm = pause_dir
        .map(|p| format!("RESTACT_TEST_FS_BATCH_PAUSE_DIR='{}'\nexport RESTACT_TEST_FS_BATCH_PAUSE_DIR\n", p.display()))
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

const A1: &str = "fsgrace/a1";
const MID: &str = "fsgrace/mid";
const Z1: &str = "fsgrace/z1";

fn executor(dir: &Path) -> Option<(ProcessExecutor, Arc<dyn Store>)> {
    let js = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return None;
    };
    let root = crate::store::fs_store_root(dir);
    let store: Arc<dyn Store> = Arc::new(FsStore::open(&root).unwrap());
    store.page_token_key(&[7u8; 32]).unwrap();
    let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
    inner.set_atomic_invocation(true);
    let mut pe = ProcessExecutor::new(inner, Some(dir.to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_worker_timeout_ms(KILL_MS);
    pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    let src = format!(
        r#"function invoke(i){{ obj.setAt("{A1}","k","new"); obj.setAt("{MID}","k","new"); obj.setAt("{Z1}","k","new"); return "ok"; }}"#
    );
    pe.deploy_source("fsgrace:go", src.as_bytes(), js_opts()).expect("deploy");
    Some((pe, store))
}

fn seed(store: &Arc<dyn Store>) {
    for p in [A1, MID, Z1] {
        store.put_attrs(p, &Attrs::from([("k".to_string(), "v0".into())])).unwrap();
    }
}

fn values(store: &Arc<dyn Store>) -> Vec<Option<String>> {
    [A1, MID, Z1]
        .iter()
        .map(|p| store.get_attrs(p).unwrap().get("k").and_then(|v| v.as_str().map(str::to_string)))
        .collect()
}

#[test]
fn fsg_control_without_a_pause_the_worker_commit_lands_all_three_objects() {
    let dir = tempfile::tempdir().unwrap();
    let Some((mut pe, store)) = executor(dir.path()) else { return };
    seed(&store);
    pe.set_exe(wrapper(dir.path(), "worker-ok.sh", None));
    pe.invoke("fsgrace:go", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
        .unwrap_or_else(|e| panic!("control: the commit must succeed: {e:?}"));
    assert_eq!(values(&store), vec![Some("new".into()); 3], "control: all three objects landed");
}

#[test]
fn fsg_a_worker_parked_inside_its_commit_past_the_kill_deadline_never_leaves_a_torn_set() {
    let dir = tempfile::tempdir().unwrap();
    let Some((mut pe, store)) = executor(dir.path()) else { return };
    seed(&store);
    let pause = dir.path().join("pause");
    std::fs::create_dir(&pause).unwrap();
    pe.set_exe(wrapper(dir.path(), "worker-parked.sh", Some(&pause)));

    let started = Instant::now();
    let runner = std::thread::spawn(move || {
        pe.invoke("fsgrace:go", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).map(|_| ())
    });

    // The intercept must fire: a worker that never reaches the commit would pass the all-or-none check vacuously.
    let reached = pause.join("reached");
    let give_up = Instant::now() + Duration::from_secs(30);
    while !reached.exists() {
        assert!(Instant::now() < give_up, "the worker never parked inside its batch: the seam did not fire");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        Duration::from_millis(KILL_MS + 200) < crate::frames::COMMIT_GRACE,
        "the release must land inside the grant, past the original kill time"
    );
    let release_at = started + Duration::from_millis(KILL_MS + 200);
    std::thread::sleep(release_at.saturating_duration_since(Instant::now()));
    std::fs::write(pause.join("release"), b"").unwrap();
    let outcome = runner.join().unwrap();

    let got = values(&store);
    // The batch started, so none of it landing is unreachable once `reached` fired: the grant made it whole.
    assert!(outcome.is_ok(), "the call must succeed after the release: {outcome:?}");
    assert_eq!(got, vec![Some("new".to_string()); 3], "the write set landed whole: {got:?}");
}

#[test]
fn fsg_a_commit_request_the_parent_does_not_grant_discards_the_set_as_a_known_failure() {
    // The same refusal serves a late answer, an unreadable one and a dead channel: the worker writes nothing.
    let js = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    store.page_token_key(&[7u8; 32]).unwrap();
    seed(&store);
    let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
    inner.set_atomic_invocation(true);
    inner.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    let src = format!(
        r#"function invoke(i){{ obj.setAt("{A1}","k","new"); obj.setAt("{MID}","k","new"); obj.setAt("{Z1}","k","new"); return "ok"; }}"#
    );
    inner.deploy_source("fsgrace:go", src.as_bytes(), js_opts()).expect("deploy");

    crate::frames::tests_refusal::refuse_next(crate::frames::FrameError::Malformed(
        "the parent refused the commit as past its deadline",
    ));
    let (out, unknown) = crate::worker::run_in_request_context(|| {
        inner.invoke("fsgrace:go", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
    });
    assert!(out.is_err(), "the refused commit fails the call: {out:?}");
    assert_eq!(values(&store), vec![Some("v0".to_string()); 3], "nothing was written");
    assert!(!unknown, "a refusal before any write is a known failure");

    // Control: the next call has no refusal queued and lands whole.
    inner.invoke("fsgrace:go", Some(VerbKind::Action), &Principal::anonymous(), Vec::new()).expect("control");
    assert_eq!(values(&store), vec![Some("new".to_string()); 3]);
}
