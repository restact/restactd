//! `shape` ends at the invocation's wall clock. A store read can block (here a FIFO standing in for
//! a stalled disk or database connection) and a host call is not interrupted by the epoch, so the
//! loop must look at the clock itself between reads and trap, and the guest must not be able to
//! catch that trap.
//!
//! The rig: `p` has children `c0..c9`. Their state files are swapped for FIFOs, so a read of one
//! blocks until a helper thread writes it. `c0` is written at about 600 ms, past the 300 ms wall,
//! and `c1..c9` are never written: a shape that carries on after the wall blocks on `c1` for good.
//! Every cell runs on a helper thread behind `bounded`, so a regression FAILS the cell rather than
//! hanging the suite. Run without `RESTACT_DATABASE_URL`: a process-isolation worker inherits it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, Store};
use crate::tests::grants_tests::{state_on, token};
use crate::tests::wasi_wall_tests::{bounded, wait_opts, MARGIN};
use crate::wasm_exec::{DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const JS_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const WRITE_C0_AT: Duration = Duration::from_millis(600);
const CHILDREN: usize = 10;

fn read_artifact(rel: &str, what: &str, kind: crate::tests::require_artifact::Artifact) -> Option<Vec<u8>> {
    match std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(kind, what);
            None
        }
    }
}

fn probe_wasm() -> Option<Vec<u8>> {
    read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo)
}

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn child(i: usize) -> String {
    format!("p/c{i}")
}

fn state_file(dir: &Path, path: &str) -> PathBuf {
    crate::store::fs_store_root(dir).join("state").join(format!("{}.json", crate::store::sha256_hex(path.as_bytes())))
}

/// Opens every FIFO still standing and writes it, so a thread parked on one is released before the
/// temp dir goes (a failed cell leaves its blocked reader behind).
struct FifoGuard(PathBuf);

impl Drop for FifoGuard {
    fn drop(&mut self) {
        use std::io::Write;
        for i in 0..CHILDREN {
            let f = state_file(&self.0, &child(i));
            if std::fs::symlink_metadata(&f).is_ok_and(|m| m.file_type().is_fifo()) {
                if let Ok(mut w) = std::fs::OpenOptions::new().read(true).write(true).open(&f) {
                    let _ = w.write_all(b"{}");
                }
            }
        }
    }
}

/// Replace `c0..c9`'s state files with FIFOs. Returns `c0`'s saved bytes.
fn swap_for_fifos(dir: &Path) -> Vec<u8> {
    let saved = std::fs::read(state_file(dir, &child(0)))
        .unwrap_or_else(|e| panic!("the state file of p/c0 is not where the filesystem store keeps it ({e}): the rig is stale"));
    for i in 0..CHILDREN {
        let f = state_file(dir, &child(i));
        std::fs::remove_file(&f).unwrap_or_else(|e| panic!("remove {}: {e}", f.display()));
        let st = std::process::Command::new("mkfifo").arg(&f).status().expect("mkfifo");
        assert!(st.success(), "mkfifo {}", f.display());
    }
    saved
}

/// Write `bytes` into `c0`'s FIFO after `WRITE_C0_AT`; the flag is set once they are in.
fn write_c0_later(dir: &Path, bytes: Vec<u8>, wrote: Arc<AtomicBool>) {
    use std::io::Write;
    let f = state_file(dir, &child(0));
    std::thread::spawn(move || {
        std::thread::sleep(WRITE_C0_AT);
        // Read and write, so the open never blocks on a reader that is not there yet.
        let mut w = std::fs::OpenOptions::new().read(true).write(true).open(&f).expect("open c0 fifo");
        w.write_all(&bytes).expect("write c0");
        wrote.store(true, Ordering::SeqCst);
    });
}

fn attrs(v: &str) -> crate::store::Attrs {
    [("k".to_string(), serde_json::Value::from(v.to_string()))].into_iter().collect()
}

fn opts(js: bool) -> DeployOptions {
    let mut o = wait_opts();
    o.grant_data = true;
    o.policy = crate::policy::Policy::default_for("alice");
    if js {
        o.source_media_type = "text/javascript".to_string();
    }
    o
}

const JS_SWALLOW: &str = r#"function invoke(i){ try { obj.shapeAt("p"); } catch (e) { return "caught"; } return "returned"; }"#;

/// Deploy a verb that calls `shapeat p`, run it on the FIFO rig and return what it answered, how
/// long it took, and whether the `c0` write fired (the read was held, not skipped).
fn run_rig(what: &'static str, process: bool, js: bool) -> Option<(Result<Vec<u8>, InvokeError>, Duration, bool)> {
    let wasm = if js { None } else { Some(probe_wasm()?) };
    let runner = if js { Some(read_artifact(JS_REL, "js-runner.wasm", crate::tests::require_artifact::Artifact::Js)?) } else { None };
    let bin = if process {
        let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
            return None;
        };
        Some(bin)
    } else {
        None
    };
    let dir = tempfile::tempdir().unwrap();
    let _guard = FifoGuard(dir.path().to_path_buf());
    let d = dir.path().to_path_buf();
    let out = bounded(what, move |_rt| {
        let seeder = Arc::new(WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap())).unwrap());
        let exec: Arc<dyn Executor> = if let Some(bin) = bin {
            let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap())).unwrap();
            let mut pe = ProcessExecutor::new(inner, Some(d.to_str().unwrap().to_string())).unwrap();
            FsStore::open(crate::store::fs_store_root(&d)).unwrap().page_token_key(&[7u8; 32]).unwrap();
            pe.set_exe(bin);
            pe.set_worker_timeout_ms(10_000);
            if let Some(r) = &runner {
                pe.register_script_runtime("text/javascript", r).expect("register js runner");
            }
            Arc::new(pe)
        } else {
            if let Some(r) = &runner {
                seeder.register_script_runtime("text/javascript", r).expect("register js runner");
            }
            seeder.clone()
        };
        seeder.object_put("p", &alice(), attrs("p"), None).expect("seed p");
        for i in 0..CHILDREN {
            seeder.object_put(&child(i), &alice(), attrs("c"), None).expect("seed child");
        }
        match (&wasm, js) {
            (Some(w), _) => exec.deploy("wl:shape", w, opts(false)).expect("deploy obj-probe"),
            (None, _) => {
                exec.deploy_source("wl:shape", JS_SWALLOW.as_bytes(), opts(true)).expect("deploy js")
            }
        };
        let saved = swap_for_fifos(&d);
        let wrote = Arc::new(AtomicBool::new(false));
        write_c0_later(&d, saved, wrote.clone());
        let t = Instant::now();
        let r = exec.invoke("wl:shape", Some(VerbKind::Action), &alice(), b"shapeat p".to_vec());
        (r, t.elapsed(), wrote.load(Ordering::SeqCst))
    });
    Some(out)
}

fn assert_ends_at_wall(what: &str, out: (Result<Vec<u8>, InvokeError>, Duration, bool)) {
    let (r, took, wrote) = out;
    assert!(wrote, "{what}: the read of c0 was never held, so the rig proved nothing");
    assert!(took >= Duration::from_millis(500), "{what}: ended after {took:?}, before c0's FIFO was written, so no read was held");
    assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: want Err(Timeout), got {r:?}");
    assert!(took < MARGIN, "{what}: ended after {took:?}, the wall limit is 300 ms");
}

#[test]
fn shape_wall_ends_at_the_wall_in_process() {
    let Some(out) = run_rig("shape in-process", false, false) else { return };
    assert_ends_at_wall("shape in-process", out);
}

#[test]
fn shape_wall_ends_at_the_wall_under_process_isolation() {
    let Some(out) = run_rig("shape process-isolation", true, false) else { return };
    assert_ends_at_wall("shape process-isolation", out);
}

/// A script's `try`/`catch` around `obj.shapeAt` must not see the timeout: the verb gets
/// `Err(Timeout)`, never the `caught` answer.
#[test]
fn shape_wall_js_runner_cannot_swallow_it_in_process() {
    let Some(out) = run_rig("js shapeAt in-process", false, true) else { return };
    assert_ends_at_wall("js shapeAt in-process", out);
}

#[test]
fn shape_wall_js_runner_cannot_swallow_it_under_process_isolation() {
    let Some(out) = run_rig("js shapeAt process-isolation", true, true) else { return };
    assert_ends_at_wall("js shapeAt process-isolation", out);
}

// ---- over HTTP ------------------------------------------------------------------------------

async fn http(st: &Arc<crate::app_state::AppState>, method: &str, uri: &str, ctype: &str, body: Vec<u8>) -> (StatusCode, serde_json::Value, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body))
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null), text)
}

/// A shape held past the wall answers `504` with the problem code `timeout`, the same status and code
/// as a spin verb that overruns its wall clock.
#[test]
fn shape_wall_http_answers_504_timeout() {
    let Some(wasm) = probe_wasm() else { return };
    let dir = tempfile::tempdir().unwrap();
    let _guard = FifoGuard(dir.path().to_path_buf());
    let d = dir.path().to_path_buf();
    let (spin, shape, took, wrote) = bounded("shape over http", move |rt| {
        rt.block_on(async {
            let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap());
            let st = state_on(store);
            let deploy = |q: String| {
                let (st, wasm) = (st.clone(), wasm.clone());
                async move {
                    let (s, _, t) = http(&st, "POST", &format!("/v1/modules?{q}"), "application/wasm", wasm).await;
                    assert_eq!(s, StatusCode::CREATED, "deploy: {t}");
                }
            };
            deploy("verb=wl:shape&kind=action&exec=public&wall_ms=300&object=allow".into()).await;
            // Fuel far past what 300 ms burns, so the wall clock is what cuts the spin, not the fuel pool.
            deploy("verb=sp/{id}:spin&kind=action&exec=public&wall_ms=300&fuel=100000000000000&object=allow".into()).await;
            for path in std::iter::once("p".to_string()).chain((0..CHILDREN).map(child)).chain(["sp/x".to_string()]) {
                let (s, _, t) = http(&st, "PUT", &format!("/v1/{path}"), "application/json", br#"{"k":"1"}"#.to_vec()).await;
                assert_eq!(s, StatusCode::CREATED, "seed {path}: {t}");
            }
            let spin = tokio::time::timeout(MARGIN, http(&st, "POST", "/v1/sp/x:spin", "text/plain", b"setbytes-spin text/plain x".to_vec()))
                .await
                .unwrap_or_else(|_| panic!("the spin verb was not cut within {MARGIN:?}"));

            let saved = swap_for_fifos(&d);
            let wrote = Arc::new(AtomicBool::new(false));
            write_c0_later(&d, saved, wrote.clone());
            let t = Instant::now();
            let shape = tokio::time::timeout(MARGIN, http(&st, "POST", "/v1/wl:shape", "text/plain", b"shapeat p".to_vec()))
                .await
                .unwrap_or_else(|_| panic!("the shape call never answered within {MARGIN:?}"));
            (spin, shape, t.elapsed(), wrote.load(Ordering::SeqCst))
        })
    });
    assert!(wrote, "the read of c0 was never held, so the rig proved nothing");
    assert!(took >= Duration::from_millis(500), "answered after {took:?}, before c0's FIFO was written");
    assert_eq!(spin.0, StatusCode::GATEWAY_TIMEOUT, "control: a spin verb is cut at its wall: {}", spin.2);
    assert_eq!(shape.0, StatusCode::GATEWAY_TIMEOUT, "a shape held past the wall: {}", shape.2);
    assert_eq!(shape.1["restact_code"], serde_json::json!("timeout"), "{}", shape.2);
    assert_eq!(spin.1["restact_code"], serde_json::json!("timeout"), "control: {}", spin.2);
    assert_eq!(shape.1["restact_code"], spin.1["restact_code"], "the same code as an epoch overrun: {} vs {}", shape.2, spin.2);
    assert_eq!(shape.1["status"], spin.1["status"], "the same status field as an epoch overrun");
}
