//! The shared rig for the host-call wall cells (`shape_wall_`, `query_wall_`): a store read can
//! block (a FIFO standing in for a stalled disk or database connection) and a host call is not
//! interrupted by the epoch, so the loop must look at the clock itself between reads.
//!
//! A cell names the object paths whose state files are swapped for FIFOs. The first one is written
//! 600 ms after the store's read opens it, past the 300 ms wall that read's invocation started
//! before opening (under process isolation the worker starts the wall, so a late worker start
//! moves it), and the rest are never written: a call that carries on after the wall blocks on the
//! second for good. Every cell runs on a helper thread behind
//! `bounded`, so a regression FAILS the cell rather than hanging the suite. Run without
//! `RESTACT_DATABASE_URL`: a process-isolation worker inherits it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::FsStore;
use crate::tests::grants_tests::token;
use crate::tests::wasi_wall_tests::{bounded, setup, wait_opts, MARGIN};
use crate::wasm_exec::{DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};

pub(crate) const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
pub(crate) const JS_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
/// Held after the reader opens the FIFO: the 300 ms wall plus slack, so the wall has passed when the bytes arrive.
const WRITE_FIRST_AFTER_OPEN: Duration = Duration::from_millis(600);

pub(crate) fn read_artifact(rel: &str, what: &str, kind: crate::tests::require_artifact::Artifact) -> Option<Vec<u8>> {
    match std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(kind, what);
            None
        }
    }
}

pub(crate) fn probe_wasm() -> Option<Vec<u8>> {
    read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo)
}

pub(crate) fn js_runner() -> Option<Vec<u8>> {
    read_artifact(JS_REL, "js-runner.wasm", crate::tests::require_artifact::Artifact::Js)
}

pub(crate) fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

pub(crate) fn state_file(dir: &Path, path: &str) -> PathBuf {
    crate::store::fs_store_root(dir).join("state").join(format!("{}.json", crate::store::sha256_hex(path.as_bytes())))
}

/// Opens every FIFO still standing and writes it, so a thread parked on one is released before the
/// temp dir goes (a failed cell leaves its blocked reader behind).
pub(crate) struct FifoGuard(pub(crate) PathBuf, pub(crate) Vec<String>);

impl Drop for FifoGuard {
    fn drop(&mut self) {
        use std::io::Write;
        for p in &self.1 {
            let f = state_file(&self.0, p);
            if std::fs::symlink_metadata(&f).is_ok_and(|m| m.file_type().is_fifo()) {
                if let Ok(mut w) = std::fs::OpenOptions::new().read(true).write(true).open(&f) {
                    let _ = w.write_all(b"{}");
                }
            }
        }
    }
}

/// Replace the state file of each of `paths` with a FIFO. Returns the first one's saved bytes.
pub(crate) fn swap_for_fifos(dir: &Path, paths: &[String]) -> Vec<u8> {
    let saved = std::fs::read(state_file(dir, &paths[0])).unwrap_or_else(|e| {
        panic!("the state file of {} is not where the filesystem store keeps it ({e}): the rig is stale", paths[0])
    });
    for p in paths {
        let f = state_file(dir, p);
        std::fs::remove_file(&f).unwrap_or_else(|e| panic!("remove {}: {e}", f.display()));
        let st = std::process::Command::new("mkfifo").arg(&f).status().expect("mkfifo");
        assert!(st.success(), "mkfifo {}", f.display());
    }
    saved
}

/// Write `bytes` into `path`'s FIFO `WRITE_FIRST_AFTER_OPEN` after a reader opens it; `wrote` is set to the
/// instant they go in. Keyed to the reader, not the clock, so a slow worker start cannot put the wall
/// after the write.
pub(crate) fn write_first_later(dir: &Path, path: &str, bytes: Vec<u8>, wrote: Arc<Written>) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let f = state_file(dir, path);
    std::thread::spawn(move || {
        // A non-blocking write open fails with ENXIO until a reader has the FIFO open.
        let give_up = Instant::now() + Duration::from_secs(30);
        let mut w = loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
                .open(&f)
            {
                Ok(w) => break w,
                Err(e)
                    if e.raw_os_error() == Some(rustix::io::Errno::NXIO.raw_os_error()) && Instant::now() < give_up =>
                {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) => panic!("open fifo {}: {e}", f.display()),
            }
        };
        // The fd stays open: closing it first would hand the reader EOF. Blocking again, so a payload
        // larger than the pipe waits for the reader instead of failing with EAGAIN.
        rustix::fs::fcntl_setfl(&w, rustix::fs::OFlags::empty()).expect("clear O_NONBLOCK");
        std::thread::sleep(WRITE_FIRST_AFTER_OPEN);
        // Stamped first, so the caller never reads it unset after the bytes are in; the margin only gets stricter.
        let _ = wrote.set(Instant::now());
        w.write_all(&bytes).expect("write fifo");
    });
}

pub(crate) fn attrs(v: &str) -> crate::store::Attrs {
    [("k".to_string(), serde_json::Value::from(v.to_string()))].into_iter().collect()
}

pub(crate) fn opts(js: bool) -> DeployOptions {
    let mut o = wait_opts();
    o.grant_data = true;
    o.policy = crate::policy::Policy::default_for("alice");
    if js {
        o.source_media_type = "text/javascript".to_string();
    }
    o
}

/// One cell: what to seed, which objects to turn into FIFOs, and the verb to run.
pub(crate) struct Rig {
    pub(crate) what: &'static str,
    pub(crate) process: bool,
    /// `Some(source)` runs a script verb on the JS runner; `None` runs obj-probe.
    pub(crate) js_source: Option<&'static str>,
    pub(crate) input: &'static [u8],
    pub(crate) seed: fn(&WasmtimeExecutor, &Path),
    /// The first is written 600 ms after the store's read opens it; the others never.
    pub(crate) fifos: Vec<String>,
}

/// When the first FIFO's bytes went in, once they have.
pub(crate) type Written = std::sync::OnceLock<Instant>;

/// What the verb answered, how long the call took, and how long it ran on after the first FIFO's bytes
/// went in (`None`: never written, so no read was held).
pub(crate) type Outcome = (Result<Vec<u8>, InvokeError>, Duration, Option<Duration>);

/// Deploy the verb, run it on the FIFO rig and return its [`Outcome`]. Building the executors, the runner
/// and the deploy is a [`setup`] phase: under load a cold runner compile alone can outlast the hang guard.
pub(crate) fn run_rig(rig: Rig) -> Option<Outcome> {
    let js = rig.js_source.is_some();
    let wasm = if js { None } else { Some(probe_wasm()?) };
    let runner = if js { Some(js_runner()?) } else { None };
    let bin = if rig.process {
        let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
            return None;
        };
        Some(bin)
    } else {
        None
    };
    let dir = tempfile::tempdir().unwrap();
    let _guard = FifoGuard(dir.path().to_path_buf(), rig.fifos.clone());
    let d = dir.path().to_path_buf();
    let Rig { what, js_source, input, seed, fifos, .. } = rig;
    let out = bounded(what, move |_rt| {
        let exec = setup(|| {
            let seeder = Arc::new(
                WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap())).unwrap(),
            );
            let exec: Arc<dyn Executor> = if let Some(bin) = bin {
                let inner =
                    WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(&d)).unwrap())).unwrap();
                let mut pe = ProcessExecutor::new(inner, Some(d.to_str().unwrap().to_string())).unwrap();
                pe.set_confinement(None);
                use crate::store::Store;
                FsStore::open(crate::store::fs_store_root(&d)).unwrap().page_token_key(&[7u8; 32]).unwrap();
                pe.with_test_compile_child();
                pe.set_exe(bin);
                // Longer than the hang guard: a worker that ignores the wall fails the cell instead of ending in the kill's Timeout.
                pe.set_worker_timeout_ms(30_000);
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
            seed(&seeder, &d);
            match (&wasm, js_source) {
                (Some(w), _) => exec.deploy("wl:rig", w, opts(false)).expect("deploy obj-probe"),
                (None, Some(src)) => exec.deploy_source("wl:rig", src.as_bytes(), opts(true)).expect("deploy js"),
                (None, None) => unreachable!("a cell without a wasm verb names a script"),
            };
            exec
        });
        let saved = swap_for_fifos(&d, &fifos);
        let wrote = Arc::new(Written::new());
        write_first_later(&d, &fifos[0], saved, wrote.clone());
        let t = Instant::now();
        let r = exec.invoke("wl:rig", Some(VerbKind::Action), &alice(), input.to_vec());
        let end = Instant::now();
        (r, end - t, wrote.get().map(|w| end.saturating_duration_since(*w)))
    });
    Some(out)
}

/// The call answered `Timeout` after the held read came back and well before the never-written
/// FIFOs could have let it finish. The margin runs from the held read's release, past the wall by then:
/// a worker's start and the runner's instantiation come before the wall starts, so they are not the
/// wall's to bound, and a loaded machine stretches them.
pub(crate) fn assert_ends_at_wall(what: &str, out: Outcome) {
    let (r, took, after_write) = out;
    let after_write = after_write
        .unwrap_or_else(|| panic!("{what}: the read of the first FIFO was never held, so the rig proved nothing"));
    assert!(
        took >= Duration::from_millis(500),
        "{what}: ended after {took:?}, before the first FIFO was written, so no read was held"
    );
    assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: want Err(Timeout), got {r:?}");
    assert!(
        after_write < MARGIN,
        "{what}: ended {after_write:?} after the held read was released, past its 300 ms wall"
    );
}

pub(crate) async fn http(
    st: &Arc<crate::app_state::AppState>,
    method: &str,
    uri: &str,
    ctype: &str,
    body: Vec<u8>,
) -> (StatusCode, serde_json::Value, String) {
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

/// The write follows the reader's open, not the clock: nothing is written while no reader is there,
/// and a reader that opens late still gets the bytes, held back by `WRITE_FIRST_AFTER_OPEN`.
#[test]
fn wall_rig_write_waits_for_a_late_reader_and_holds_after_its_open() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let path = "p/c0".to_string();
    let _guard = FifoGuard(dir.path().to_path_buf(), vec![path.clone()]);
    let f = state_file(dir.path(), &path);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(&f).status().expect("mkfifo").success());
    let saved = b"{\"k\":\"saved\"}".to_vec();
    let wrote = Arc::new(Written::new());
    write_first_later(dir.path(), &path, saved.clone(), wrote.clone());

    std::thread::sleep(Duration::from_millis(100));
    assert!(wrote.get().is_none(), "the write fired with no reader on the FIFO");

    let (tx, rx) = std::sync::mpsc::channel();
    let rf = f.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let opened = Instant::now();
        let mut r = std::fs::OpenOptions::new().read(true).open(&rf).expect("open reader");
        let mut got = Vec::new();
        r.read_to_end(&mut got).expect("read to end");
        let _ = tx.send((got, opened.elapsed()));
    });
    let (got, after_open) = rx.recv_timeout(Duration::from_secs(5)).expect("the late reader never got the bytes");
    assert_eq!(got, saved, "the late reader got something other than the saved bytes");
    assert!(
        after_open >= WRITE_FIRST_AFTER_OPEN,
        "the bytes arrived {after_open:?} after the reader's open, before the wall could have passed"
    );
    assert!(wrote.get().is_some(), "the write instant was not set when the bytes went in");
}
