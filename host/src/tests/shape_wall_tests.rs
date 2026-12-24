//! `shape` ends at the invocation's wall clock. A store read can block (here a FIFO standing in for
//! a stalled disk or database connection) and a host call is not interrupted by the epoch, so the
//! loop must look at the clock itself between reads and trap, and the guest must not be able to
//! catch that trap.
//!
//! The rig (`wall_rig`): `p` has children `c0..c9`. Their state files are swapped for FIFOs, so a
//! read of one blocks until a helper thread writes it. `c0` is written 600 ms after the store's read
//! opens it, past the 300 ms wall, and `c1..c9` are never written: a shape that carries on after the wall blocks on
//! `c1` for good.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;

use crate::store::{FsStore, Store};
use crate::tests::grants_tests::state_on;
use crate::tests::wall_rig::{
    alice, assert_ends_at_wall, attrs, http, probe_wasm, run_rig, swap_for_fifos, write_first_later, FifoGuard,
    Outcome, Rig, Written,
};
use crate::tests::wasi_wall_tests::{bounded, setup, MARGIN};
use crate::wasm_exec::WasmtimeExecutor;

const CHILDREN: usize = 10;

fn child(i: usize) -> String {
    format!("p/c{i}")
}

fn fifos() -> Vec<String> {
    (0..CHILDREN).map(child).collect()
}

fn seed_tree(exec: &WasmtimeExecutor, _dir: &std::path::Path) {
    exec.object_put("p", &alice(), attrs("p"), None).expect("seed p");
    for i in 0..CHILDREN {
        exec.object_put(&child(i), &alice(), attrs("c"), None).expect("seed child");
    }
}

const JS_SWALLOW: &str =
    r#"function invoke(i){ try { obj.shapeAt("p"); } catch (e) { return "caught"; } return "returned"; }"#;

fn run(what: &'static str, process: bool, js: bool) -> Option<Outcome> {
    run_rig(Rig {
        what,
        process,
        js_source: js.then_some(JS_SWALLOW),
        input: b"shapeat p",
        seed: seed_tree,
        fifos: fifos(),
    })
}

#[test]
fn shape_wall_ends_at_the_wall_in_process() {
    let Some(out) = run("shape in-process", false, false) else { return };
    assert_ends_at_wall("shape in-process", out);
}

#[test]
fn shape_wall_ends_at_the_wall_under_process_isolation() {
    let Some(out) = run("shape process-isolation", true, false) else { return };
    assert_ends_at_wall("shape process-isolation", out);
}

/// A script's `try`/`catch` around `obj.shapeAt` must not see the timeout: the verb gets
/// `Err(Timeout)`, never the `caught` answer.
#[test]
fn shape_wall_js_runner_cannot_swallow_it_in_process() {
    let Some(out) = run("js shapeAt in-process", false, true) else { return };
    assert_ends_at_wall("js shapeAt in-process", out);
}

#[test]
fn shape_wall_js_runner_cannot_swallow_it_under_process_isolation() {
    let Some(out) = run("js shapeAt process-isolation", true, true) else { return };
    assert_ends_at_wall("js shapeAt process-isolation", out);
}

// ---- over HTTP ------------------------------------------------------------------------------

/// A shape held past the wall answers `504` with the problem code `timeout`, the same status and code
/// as a spin verb that overruns its wall clock.
#[test]
fn shape_wall_http_answers_504_timeout() {
    let Some(wasm) = probe_wasm() else { return };
    let dir = tempfile::tempdir().unwrap();
    let _guard = FifoGuard(dir.path().to_path_buf(), fifos());
    let d = dir.path().to_path_buf();
    let (spin, shape, took, wrote) = bounded("shape over http", move |rt| {
        let st = setup(|| {
            rt.block_on(async {
                let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap());
                let st = state_on(store);
                let deploy = |q: String| {
                    let (st, wasm) = (st.clone(), wasm.clone());
                    async move {
                        let (s, _, t) = http(&st, "POST", &format!("/act/modules?{q}"), "application/wasm", wasm).await;
                        assert_eq!(s, StatusCode::CREATED, "deploy: {t}");
                    }
                };
                deploy("verb=wl:shape&kind=action&exec=public&wall_ms=300&object=allow".into()).await;
                // Fuel far past what 300 ms burns, so the wall clock is what cuts the spin, not the fuel pool.
                deploy(
                    "verb=sp/{id}:spin&kind=action&exec=public&wall_ms=300&fuel=100000000000000&object=allow".into(),
                )
                .await;
                for path in std::iter::once("p".to_string()).chain((0..CHILDREN).map(child)).chain(["sp/x".to_string()])
                {
                    let (s, _, t) =
                        http(&st, "PUT", &format!("/act/{path}"), "application/json", br#"{"k":"1"}"#.to_vec()).await;
                    assert_eq!(s, StatusCode::CREATED, "seed {path}: {t}");
                }
                st
            })
        });
        rt.block_on(async {
            let spin = tokio::time::timeout(
                MARGIN,
                http(&st, "POST", "/act/sp/x:spin", "text/plain", b"setbytes-spin text/plain x".to_vec()),
            )
            .await
            .unwrap_or_else(|_| panic!("the spin verb was not cut within {MARGIN:?}"));

            let saved = swap_for_fifos(&d, &fifos());
            let wrote = Arc::new(Written::new());
            write_first_later(&d, &child(0), saved, wrote.clone());
            let t = Instant::now();
            let shape =
                tokio::time::timeout(MARGIN, http(&st, "POST", "/act/wl:shape", "text/plain", b"shapeat p".to_vec()))
                    .await
                    .unwrap_or_else(|_| panic!("the shape call never answered within {MARGIN:?}"));
            (spin, shape, t.elapsed(), wrote.get().is_some())
        })
    });
    assert!(wrote, "the read of c0 was never held, so the rig proved nothing");
    assert!(took >= Duration::from_millis(500), "answered after {took:?}, before c0's FIFO was written");
    assert_eq!(spin.0, StatusCode::GATEWAY_TIMEOUT, "control: a spin verb is cut at its wall: {}", spin.2);
    assert_eq!(shape.0, StatusCode::GATEWAY_TIMEOUT, "a shape held past the wall: {}", shape.2);
    assert_eq!(shape.1["restact_code"], serde_json::json!("timeout"), "{}", shape.2);
    assert_eq!(spin.1["restact_code"], serde_json::json!("timeout"), "control: {}", spin.2);
    assert_eq!(
        shape.1["restact_code"], spin.1["restact_code"],
        "the same code as an epoch overrun: {} vs {}",
        shape.2, spin.2
    );
    assert_eq!(shape.1["status"], spin.1["status"], "the same status field as an epoch overrun");
}
