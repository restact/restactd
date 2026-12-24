//! The ancestor-creation probe ends at the invocation's deadline (ADR-0118). On the Fs store the
//! probe makes one `get_attrs` per descendant, and a host call is not interrupted by the epoch, so
//! the walk must look at the clock itself and answer a typed timeout. The guest must not be able to
//! catch it, and a commit that cannot finish its re-probe in time is refused, never committed unprobed.
//!
//! The rig: the parent's children `c0..c9` (owned by the writer, so a complete walk admits) have
//! their state files swapped for FIFOs. A read of one blocks until a helper thread writes it. `c0` is
//! answered well past the deadline and `c1..c9` never, so a probe that carries on after the deadline
//! blocks on `c1` for good. Every cell runs on a helper thread behind `bounded`, so a regression
//! FAILS the cell rather than hanging the suite. Run without `RESTACT_DATABASE_URL`: a
//! process-isolation worker inherits it.
//!
//! The verb cells need the obj-probe artifact (and, for a script, the js-runner or py-runner); they skip
//! with a note when it is absent and panic under `RESTACT_REQUIRE_DEMO=1` / `_JS=1` / `_PY=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::ancestry_guard::AncestryGuard;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{is_probe_timeout, probe_deadline_passed, FsStore, MemStore, Probe, ProbeDeadline, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::wall_rig::Written;
use crate::tests::wasi_wall_tests::{bounded, setup, wait_opts, MARGIN};
use crate::wasm_exec::{DeployOptions, InvokeError, VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
const JS_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PY_REL: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";
const CHILDREN: usize = 10;

// ---- fixtures -------------------------------------------------------------------------------

fn read_artifact(rel: &str, what: &str, kind: crate::tests::require_artifact::Artifact) -> Option<Vec<u8>> {
    match std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(kind, what);
            None
        }
    }
}

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn owned(owner: &str) -> crate::store::Attrs {
    BTreeMap::from([
        ("k".to_string(), serde_json::Value::from("v".to_string())),
        ("$owner".to_string(), serde_json::Value::from(owner.to_string())),
    ])
}

fn child(parent: &str, i: usize) -> String {
    format!("{parent}/c{i}")
}

fn seed_children(store: &dyn Store, parent: &str) {
    for i in 0..CHILDREN {
        store.put_attrs(&child(parent, i), &owned("alice")).unwrap();
    }
}

fn state_file(dir: &Path, path: &str) -> PathBuf {
    dir.join("state").join(format!("{}.json", crate::store::sha256_hex(path.as_bytes())))
}

/// Replace each path's state file with a FIFO; returns the first one's saved bytes.
fn to_fifos(dir: &Path, paths: &[String]) -> Vec<u8> {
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

/// Answer the first read of `path`'s FIFO with `bytes`, `hold` after that read began; `wrote` is stamped
/// as they go in. A write-only open of a FIFO fails (`ENXIO`) until a reader has it open, so the
/// writer waits for the reader and the answer is `hold` after the read began, whenever that is. The
/// closing of a FIFO with no reader frees its buffer, so a write that raced a reader still starting
/// (a worker process spawning) would be lost and the reader would block for good.
fn write_later(dir: &Path, path: &str, bytes: Vec<u8>, hold: Duration, wrote: Arc<Written>) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // The platform's flag: a literal is Linux's value only.
    let nonblock = rustix::fs::OFlags::NONBLOCK.bits() as i32;
    let f = state_file(dir, path);
    std::thread::spawn(move || {
        let give_up = Instant::now() + Duration::from_secs(60);
        let mut w = loop {
            match std::fs::OpenOptions::new().write(true).custom_flags(nonblock).open(&f) {
                Ok(w) => break w,
                Err(_) if Instant::now() < give_up => std::thread::sleep(Duration::from_millis(2)),
                Err(_) => return,
            }
        };
        std::thread::sleep(hold);
        // Stamped first, so the caller never reads it unset after the bytes are in; the margin only gets stricter.
        let _ = wrote.set(Instant::now());
        let _ = w.write_all(&bytes);
    });
}

/// Releases every FIFO still standing when a cell ends (a failed cell leaves its blocked reader or
/// the gate's writer behind), so no thread outlives the temp dir blocked.
struct FifoGuard {
    dir: PathBuf,
    paths: Vec<String>,
    gate: Option<PathBuf>,
    stop: Arc<AtomicBool>,
}

impl FifoGuard {
    fn new(dir: &Path, paths: Vec<String>) -> Self {
        FifoGuard { dir: dir.to_path_buf(), paths, gate: None, stop: Arc::new(AtomicBool::new(false)) }
    }
}

impl Drop for FifoGuard {
    fn drop(&mut self) {
        use std::io::Write;
        self.stop.store(true, Ordering::SeqCst);
        let release = |f: &Path| {
            if std::fs::symlink_metadata(f).is_ok_and(|m| m.file_type().is_fifo()) {
                if let Ok(mut w) = std::fs::OpenOptions::new().read(true).write(true).open(f) {
                    let _ = w.write_all(b"{}");
                }
            }
        };
        for p in &self.paths {
            release(&state_file(&self.dir, p));
        }
        if let Some(g) = &self.gate {
            release(g);
        }
    }
}

// ---- A. the store walk ----------------------------------------------------------------------

fn past() -> Instant {
    Instant::now().checked_sub(Duration::from_secs(1)).expect("an instant a second ago")
}

fn put_own(s: &dyn Store, path: &str) {
    s.put_attrs(path, &owned("alice")).unwrap();
}

/// A deadline already passed: no row is read and the answer is the typed timeout, on both stores.
/// The Fs rows are FIFOs nobody writes, so any read of one hangs the cell.
fn a_probe_whose_deadline_has_passed_reads_no_row_and_times_out() {
    let mem = MemStore::new();
    for i in 0..3 {
        put_own(&mem, &child("ws", i));
    }
    let _g = ProbeDeadline::enter(Some(past()));
    let e = mem
        .probe_foreign_descendant("ws", Some("alice"), 100)
        .expect_err("the mem probe must refuse past its deadline");
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(is_probe_timeout(&e), "the error carries the typed marker: {e}");
    drop(_g);

    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let guard = FifoGuard::new(&d, (0..3).map(|i| child("ws", i)).collect());
    let store = FsStore::open(&d).unwrap();
    for i in 0..3 {
        put_own(&store, &child("ws", i));
    }
    to_fifos(&d, &guard.paths);
    let r = bounded("fs probe past its deadline", move |_rt| {
        let _g = ProbeDeadline::enter(Some(past()));
        let t = Instant::now();
        (store.probe_foreign_descendant("ws", Some("alice"), 100), t.elapsed())
    });
    let (r, took) = r;
    let e = r.expect_err("the fs probe must refuse past its deadline");
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(is_probe_timeout(&e), "{e}");
    assert!(took < MARGIN, "answered after {took:?}");
}

/// A deadline that passes while a row is being read: the walk stops before the next row instead of
/// visiting them all. `c0` is held for 400 ms against a 150 ms deadline, and `c1..` never answer.
fn a_probe_stops_at_the_row_boundary_after_its_deadline_passes() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let paths: Vec<String> = (0..CHILDREN).map(|i| child("ws", i)).collect();
    let _guard = FifoGuard::new(&d, paths.clone());
    let store = FsStore::open(&d).unwrap();
    seed_children(&store, "ws");
    let saved = to_fifos(&d, &paths);
    let wrote = Arc::new(Written::new());
    write_later(&d, &paths[0], saved, Duration::from_millis(400), wrote.clone());
    let (r, took) = bounded("fs probe deadline partway", move |_rt| {
        let _g = ProbeDeadline::enter(Instant::now().checked_add(Duration::from_millis(150)));
        let t = Instant::now();
        (store.probe_foreign_descendant("ws", Some("alice"), 100), t.elapsed())
    });
    assert!(
        took >= Duration::from_millis(350),
        "ended after {took:?}, before c0 was written: no read was held, the rig proved nothing"
    );
    let e = r.expect_err("the probe must stop at its deadline, not walk on to the unanswered rows");
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut, "{e}");
    assert!(is_probe_timeout(&e), "{e}");
    assert!(took < MARGIN, "answered after {took:?}");
}

/// No deadline in scope: the probe answers as it always did. Pinned; true before the change.
fn a_probe_with_no_deadline_scope_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    let mem = MemStore::new();
    for s in [&mem as &dyn Store, &fs] {
        for i in 0..5 {
            put_own(s, &child("ws", i));
        }
        assert!(matches!(s.probe_foreign_descendant("ws", Some("alice"), 100), Ok(Probe::None)));
        assert!(matches!(s.probe_foreign_descendant("ws", Some("alice"), 5), Ok(Probe::BoundReached)));
        s.put_attrs("ws/z", &owned("bob")).unwrap();
        match s.probe_foreign_descendant("ws", Some("alice"), 100) {
            Ok(Probe::Foreign { path, .. }) => assert_eq!(path, "ws/z"),
            other => panic!("expected Foreign, got {other:?}"),
        }
    }
}

/// A deadline still in the future, and an explicit `None`, change no answer either.
fn a_probe_inside_a_future_or_empty_deadline_scope_answers_as_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let fs = FsStore::open(dir.path()).unwrap();
    let mem = MemStore::new();
    for s in [&mem as &dyn Store, &fs] {
        for i in 0..5 {
            put_own(s, &child("ws", i));
        }
        let far = Instant::now().checked_add(Duration::from_secs(3600));
        for scope in [far, None] {
            let _g = ProbeDeadline::enter(scope);
            assert!(matches!(s.probe_foreign_descendant("ws", Some("alice"), 100), Ok(Probe::None)), "scope {scope:?}");
        }
    }
}

/// The scope restores what it found, nested or not, and a nested scope only tightens: a later or empty
/// deadline inside an earlier one never loosens it. A probe's timeout leaves nothing behind.
fn the_deadline_scope_restores_the_previous_value_on_drop_and_a_nested_one_only_tightens() {
    use crate::store::probe_deadline;
    assert!(!probe_deadline_passed(), "no scope, no deadline");
    {
        let _outer = ProbeDeadline::enter(Some(past()));
        assert!(probe_deadline_passed());
        {
            let _inner = ProbeDeadline::enter(None);
            assert!(probe_deadline_passed(), "an inner None does not lift the outer deadline");
            {
                let _deepest = ProbeDeadline::enter(Some(past()));
                assert!(probe_deadline_passed());
            }
            assert!(probe_deadline_passed(), "the outer deadline is still there after the deepest drops");
        }
        assert!(probe_deadline_passed(), "the outer deadline is back after the inner drops");
        let far = Instant::now().checked_add(Duration::from_secs(3600));
        {
            let _later = ProbeDeadline::enter(far);
            assert!(probe_deadline_passed(), "a deadline an hour away does not loosen one already passed");
        }
        assert!(probe_deadline_passed());
        // Another thread has its own scope.
        assert!(!std::thread::spawn(probe_deadline_passed).join().unwrap(), "the scope is per thread");
    }
    // Tighter wins in either order, and each drop restores what was there.
    let now = Instant::now();
    let (near, mid, far) =
        (now + Duration::from_secs(1800), now + Duration::from_secs(3600), now + Duration::from_secs(7200));
    {
        let _a = ProbeDeadline::enter(Some(mid));
        assert_eq!(probe_deadline(), Some(mid));
        {
            let _later = ProbeDeadline::enter(Some(far));
            assert_eq!(probe_deadline(), Some(mid), "a later deadline inside an earlier one is ignored");
            let _none = ProbeDeadline::enter(None);
            assert_eq!(probe_deadline(), Some(mid), "so is no deadline");
        }
        {
            let _tighter = ProbeDeadline::enter(Some(near));
            assert_eq!(probe_deadline(), Some(near), "an earlier deadline inside a later one wins");
            let _again = ProbeDeadline::enter(Some(mid));
            assert_eq!(probe_deadline(), Some(near));
        }
        assert_eq!(probe_deadline(), Some(mid), "the drop restores the enclosing deadline");
    }
    {
        let _empty = ProbeDeadline::enter(None);
        let _set = ProbeDeadline::enter(Some(near));
        assert_eq!(probe_deadline(), Some(near), "a deadline inside an empty scope applies");
    }
    assert!(!probe_deadline_passed(), "the outermost drop clears it");
    // A timed-out probe does not leave the deadline behind for the next one on the thread.
    let mem = MemStore::new();
    put_own(&mem, "ws/c0");
    {
        let _g = ProbeDeadline::enter(Some(past()));
        assert!(mem.probe_foreign_descendant("ws", Some("alice"), 100).is_err());
    }
    assert!(matches!(mem.probe_foreign_descendant("ws", Some("alice"), 100), Ok(Probe::None)));
}

#[test]
fn store_walk_probe_deadline_cases() {
    crate::tests::test_support::run_cases!(
        a_probe_whose_deadline_has_passed_reads_no_row_and_times_out,
        a_probe_stops_at_the_row_boundary_after_its_deadline_passes,
        a_probe_with_no_deadline_scope_is_unchanged,
        a_probe_inside_a_future_or_empty_deadline_scope_answers_as_without_one,
        the_deadline_scope_restores_the_previous_value_on_drop_and_a_nested_one_only_tightens,
    );
}

// ---- B. the verb tier, through the real frame -------------------------------------------------

/// What the verb answered, how long the call took, how long it ran on after c0's bytes went in (`None`: never
/// written, so no read was held), and whether `p` exists afterwards.
type Out = (Result<Vec<u8>, InvokeError>, Duration, Option<Duration>, bool);
/// An [`Out`] and the verb wall that attempt ran under.
type Walled = (Duration, Out);

#[derive(Clone, Copy)]
struct Cell {
    process: bool,
    atomic: bool,
}

fn opts(media: Option<&str>) -> DeployOptions {
    let mut o = wait_opts();
    o.grant_data = true;
    o.policy = crate::policy::Policy::default_for("alice");
    if let Some(m) = media {
        o.source_media_type = m.to_string();
    }
    o
}

fn walled_opts(media: Option<&str>, wall: Duration) -> DeployOptions {
    let mut o = opts(media);
    o.limits.wall_clock_ms = u64::try_from(wall.as_millis()).unwrap();
    o
}

const JS: &str = "text/javascript";
const PY: &str = "text/x-python";

/// Deploy `verb` (obj-probe, or the script), seed `p/c0..c9` as alice's, hold their reads, and run
/// `input`, which creates `p`. Returns an [`Out`] and the verb wall it ran under.
fn run_creating(what: &'static str, cell: Cell, js_src: Option<&'static str>, input: &'static str) -> Option<Walled> {
    run_creating_in(what, cell, js_src.map(|s| (JS, s)), input)
}

/// `run_creating` with a script of either tier: `(media type, source)`.
fn run_creating_in(
    what: &'static str,
    cell: Cell,
    script: Option<(&'static str, &'static str)>,
    input: &'static str,
) -> Option<Walled> {
    // The wall starts with the frame, so a busy machine can spend all of it before the first read.
    until_held(
        |wall| run_creating_once(what, cell, script, input, wall).map(|out| (wall, out)),
        |out| out.as_ref().is_none_or(|(_, (_, _, wrote, _))| wrote.is_some()),
        |out| {
            let Some((wall, (r, _, _, p_exists))) = out else { return };
            assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: past its {wall:?} wall, got {r:?}");
            assert!(!p_exists, "{what}: a creation past its {wall:?} wall was admitted");
        },
    )
}

fn run_creating_once(
    what: &'static str,
    cell: Cell,
    script: Option<(&'static str, &'static str)>,
    input: &'static str,
    wall: Duration,
) -> Option<Out> {
    let wasm = match script {
        None => Some(read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo)?),
        Some(_) => None,
    };
    let runner = match script {
        Some((JS, _)) => {
            Some((JS, read_artifact(JS_REL, "js-runner.wasm", crate::tests::require_artifact::Artifact::Js)?))
        }
        Some((PY, _)) => {
            Some((PY, read_artifact(PY_REL, "py_runner.wasm", crate::tests::require_artifact::Artifact::Py)?))
        }
        Some((m, _)) => panic!("no runner for {m}"),
        None => None,
    };
    let bin = if cell.process {
        let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
            return None;
        };
        Some(bin)
    } else {
        None
    };
    let dir = tempfile::tempdir().unwrap();
    // The data directory; the store's files live under it (the worker opens the same root).
    let data = dir.path().to_path_buf();
    let d = crate::store::fs_store_root(&data);
    let paths: Vec<String> = (0..CHILDREN).map(|i| child("p", i)).collect();
    let _guard = FifoGuard::new(&d, paths.clone());
    let out = bounded(what, move |_rt| {
        let (store, exec) = setup(|| {
            let store = Arc::new(FsStore::open(&d).unwrap());
            seed_children(&*store, "p");
            let mut inner = WasmtimeExecutor::new(store.clone()).unwrap();
            inner.set_ancestry_guard(AncestryGuard::Objects);
            inner.set_atomic_invocation(cell.atomic);
            let exec: Arc<dyn Executor> = if let Some(bin) = bin {
                FsStore::open(&d).unwrap().page_token_key(&[7u8; 32]).unwrap();
                let mut pe = ProcessExecutor::new(inner, Some(data.to_str().unwrap().to_string())).unwrap();
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(bin);
                // Longer than the hang guard: a worker that ignores the wall fails the cell instead of ending in the kill's Timeout.
                pe.set_worker_timeout_ms(30_000);
                if let Some((m, r)) = &runner {
                    pe.register_script_runtime(m, r).expect("register the runner");
                }
                Arc::new(pe)
            } else {
                if let Some((m, r)) = &runner {
                    inner.register_script_runtime(m, r).expect("register the runner");
                }
                Arc::new(inner)
            };
            match (&wasm, script) {
                (Some(w), _) => exec.deploy("wl:mk", w, walled_opts(None, wall)).expect("deploy obj-probe"),
                (None, Some((m, src))) => {
                    exec.deploy_source("wl:mk", src.as_bytes(), walled_opts(Some(m), wall)).expect("deploy the script")
                }
                (None, None) => unreachable!("a cell has a wasm or a script"),
            };
            (store, exec)
        });
        let saved = to_fifos(&d, &paths);
        let wrote = Arc::new(Written::new());
        write_later(&d, &paths[0], saved, held_past(wall), wrote.clone());
        let t = Instant::now();
        let r = exec.invoke("wl:mk", Some(VerbKind::Action), &alice(), input.as_bytes().to_vec());
        let end = Instant::now();
        let took = end - t;
        let p_exists = !store.get_attrs("p").unwrap().is_empty();
        (r, took, wrote.get().map(|w| end.saturating_duration_since(*w)), p_exists)
    });
    Some(out)
}

/// The invocation ends at its wall with the typed timeout, because the probe stopped at the wall, and
/// the creation the timed-out probe could not clear did not happen (fail closed).
fn assert_ends_at_wall(what: &str, (wall, out): Walled) {
    let (r, took, after_write, p_exists) = out;
    let after_write =
        after_write.unwrap_or_else(|| panic!("{what}: the read of c0 was never held, so the rig proved nothing"));
    assert!(took >= held_past(wall), "{what}: ended after {took:?}, before c0's FIFO was written, so no read was held");
    assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: want Err(Timeout), got {r:?}");
    // From c0's release, past the wall by then: a worker's start comes before the wall and is not the wall's to bound.
    assert!(after_write < MARGIN, "{what}: ended {after_write:?} after c0 was released, past its {wall:?} wall");
    assert!(!p_exists, "{what}: a creation whose probe timed out was admitted anyway");
}

const IN_PROCESS: Cell = Cell { process: false, atomic: false };
const ATOMIC: Cell = Cell { process: false, atomic: true };
const ISOLATED: Cell = Cell { process: true, atomic: false };

/// A creating `set-at` under a prefix holding many of the caller's own descendants outlives the wall
/// inside the probe: the invocation answers `timeout`. Without a deadline in the walk it blocks on
/// `c1`, and the verb's own error code would be refused as a forged host code (not a timeout).
fn a_creating_set_at_ends_at_the_wall_when_the_probe_outlives_it() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating("set-at probe wall", cell, None, "setat p k v") else { return };
        assert_ends_at_wall(&format!("set-at, {n}"), out);
    }
}

fn a_creating_set_at_ends_at_the_wall_under_process_isolation() {
    let Some(out) = run_creating("set-at probe wall, isolated", ISOLATED, None, "setat p k v") else { return };
    assert_ends_at_wall("set-at, process isolation", out);
}

/// obj-probe's `multi` turns a failed op into an `ERR:` line and goes on, then `trap` fails the
/// verb with its own error. A timeout the guest could catch ends as that trap, not as a timeout; a
/// timeout that traps the frame ends it at the first `setat`, so the second never runs. That the
/// timeout leaves no "admitted" memo behind is the trap ending the frame, not something this cell shows.
fn a_guest_cannot_catch_the_probe_timeout_in_a_wasm_verb() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating("swallow wasm", cell, None, "multi\nsetat p k v\nsetat p k w\ntrap") else {
            return;
        };
        assert_ends_at_wall(&format!("multi swallow, {n}"), out);
    }
}

/// Pins the ancestor-claim refusal reaching the guest as a value it can catch, under both consistency
/// levels: `set-at` returns it, `multi` renders an `ERR:` line, and the next write goes on. The probe-timeout
/// marker itself is pinned by the `probe_timeout_trap_tests` unit cells in `wasm_exec.rs`.
fn a_refusal_that_is_not_the_probe_timeout_still_reaches_the_guest_as_a_value() {
    let Some(wasm) = read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo) else {
        return;
    };
    for (n, atomic) in [("per-write", false), ("atomic-invocation", true)] {
        let store = Arc::new(MemStore::new());
        store.put_attrs("q/x", &owned("bob")).unwrap();
        let mut exec = WasmtimeExecutor::new(store.clone()).unwrap();
        exec.set_ancestry_guard(AncestryGuard::Objects);
        exec.set_atomic_invocation(atomic);
        exec.deploy("wl:mk", &wasm, opts(None)).expect("deploy obj-probe");
        let out = exec
            .invoke("wl:mk", Some(VerbKind::Action), &alice(), b"multi\nsetat q k v\nsetat r k w".to_vec())
            .unwrap_or_else(|e| panic!("{n}: a claim is a value the guest catches, got {e:?}"));
        let text = String::from_utf8_lossy(&out).to_string();
        let mut lines = text.lines();
        assert!(lines.next().is_some_and(|l| l.starts_with("ERR:ancestor-claim")), "{n}: {text}");
        assert_eq!(lines.next(), Some("ok"), "{n}: the write after the refusal still ran: {text}");
        assert!(store.get_attrs("q").unwrap().is_empty(), "{n}: the refused creation happened");
    }
}

const JS_RETHROW: &str = r#"function invoke(i){ try { obj.setAt("p","k","v"); } catch (e) { throw new Error("swallowed:" + String(e && e.message)); } return "returned"; }"#;
const JS_SWALLOW_AND_RETURN: &str =
    r#"function invoke(i){ try { obj.setAt("p","k","v"); } catch (e) { return "caught"; } return "returned"; }"#;

/// A script that catches the `set-at` error and fails with its own error still answers `timeout`.
fn a_guest_cannot_catch_the_probe_timeout_in_a_javascript_verb() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating("swallow js", cell, Some(JS_RETHROW), "") else { return };
        assert_ends_at_wall(&format!("js catch and rethrow, {n}"), out);
    }
}

/// The same script returning success after the catch. The at-return wall check also turns this into a
/// timeout; the cell pins that the creation is still not admitted and the walk still stopped.
fn a_javascript_verb_that_catches_the_probe_timeout_and_returns_success_still_times_out() {
    let Some(out) = run_creating("swallow js ok", IN_PROCESS, Some(JS_SWALLOW_AND_RETURN), "") else { return };
    assert_ends_at_wall("js catch and return", out);
}

#[test]
fn verb_set_at_probe_deadline_cases() {
    crate::tests::test_support::run_cases!(
        a_creating_set_at_ends_at_the_wall_when_the_probe_outlives_it,
        a_creating_set_at_ends_at_the_wall_under_process_isolation,
        a_guest_cannot_catch_the_probe_timeout_in_a_wasm_verb,
        a_refusal_that_is_not_the_probe_timeout_still_reaches_the_guest_as_a_value,
        a_guest_cannot_catch_the_probe_timeout_in_a_javascript_verb,
        a_javascript_verb_that_catches_the_probe_timeout_and_returns_success_still_times_out,
    );
}

// ---- set-subject-at writes through the same path, so it stops at the same wall ------------------

/// A creating `set-subject-at` runs the ancestor-creation probe as `set-at` does, so it ends at the wall too.
fn a_creating_set_subject_at_ends_at_the_wall_when_the_probe_outlives_it() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating("set-subject-at probe wall", cell, None, "setsubjectat p k") else { return };
        assert_ends_at_wall(&format!("set-subject-at, {n}"), out);
    }
}

fn a_creating_set_subject_at_ends_at_the_wall_under_process_isolation() {
    let Some(out) = run_creating("set-subject-at probe wall, isolated", ISOLATED, None, "setsubjectat p k") else {
        return;
    };
    assert_ends_at_wall("set-subject-at, process isolation", out);
}

fn a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_wasm_verb() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) =
            run_creating("swallow set-subject-at wasm", cell, None, "multi\nsetsubjectat p k\nsetsubjectat p j\ntrap")
        else {
            return;
        };
        assert_ends_at_wall(&format!("multi swallow set-subject-at, {n}"), out);
    }
}

const JS_SUBJECT_RETHROW: &str = r#"function invoke(i){ try { obj.setSubjectAt("p","k"); } catch (e) { throw new Error("swallowed:" + String(e && e.message)); } return "returned"; }"#;
const PY_SUBJECT_RETHROW: &str = "def invoke(i):\n    try:\n        obj.set_subject_at('p', 'k')\n    except Exception as e:\n        raise Exception('swallowed:' + str(e))\n    return 'returned'\n";

fn a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_javascript_verb() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating("swallow set-subject-at js", cell, Some(JS_SUBJECT_RETHROW), "") else { return };
        assert_ends_at_wall(&format!("js set-subject-at catch and rethrow, {n}"), out);
    }
}

fn a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_python_verb() {
    for (n, cell) in [("per-write", IN_PROCESS), ("atomic-invocation", ATOMIC)] {
        let Some(out) = run_creating_in("swallow set-subject-at py", cell, Some((PY, PY_SUBJECT_RETHROW)), "") else {
            return;
        };
        assert_ends_at_wall(&format!("python set-subject-at catch and rethrow, {n}"), out);
    }
}

#[test]
fn verb_set_subject_at_probe_deadline_cases() {
    crate::tests::test_support::run_cases!(
        a_creating_set_subject_at_ends_at_the_wall_when_the_probe_outlives_it,
        a_creating_set_subject_at_ends_at_the_wall_under_process_isolation,
        a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_wasm_verb,
        a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_javascript_verb,
        a_guest_cannot_catch_a_set_subject_at_probe_timeout_in_a_python_verb,
    );
}

// ---- the write scope and the probe trap, each alone ----------------------------------------------
//
// For a root frame the tree deadline bounds the walk at the wall and the epoch tick traps the guest once
// the import returns, so the cells above pass on those alone. Here a composed child's wall is shorter
// than the tree deadline, and a request deadline is shorter than the frame's epoch deadline, so only
// the write scope, or only the trap, can end the cell.

/// A composed child whose wall is 10 s shorter than its root's: the tree deadline is the root's, so only
/// the child's own write scope stops its probe after `c0`. Without it the walk blocks on `c1`, which
/// is never answered, and the cell's hang guard fails it.
fn run_composed_child(what: &'static str, op: &'static str) -> Option<Walled> {
    until_held(
        |wall| run_composed_child_once(what, op, wall).map(|out| (wall, out)),
        |out| out.as_ref().is_none_or(|(_, (_, _, wrote, _))| wrote.is_some()),
        |out| {
            let Some((wall, (r, _, _, p_exists))) = out else { return };
            assert!(child_timed_out(r), "{what}: past the child's {wall:?} wall, got {r:?}");
            assert!(!p_exists, "{what}: a creation past the child's {wall:?} wall was admitted");
        },
    )
}

fn run_composed_child_once(what: &'static str, op: &'static str, wall: Duration) -> Option<Out> {
    let wasm = read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo)?;
    let dir = tempfile::tempdir().unwrap();
    let d = crate::store::fs_store_root(dir.path());
    let paths: Vec<String> = (0..CHILDREN).map(|i| child("p", i)).collect();
    let _guard = FifoGuard::new(&d, paths.clone());
    let out = bounded(what, move |_rt| {
        let (store, exec) = setup(|| {
            let store = Arc::new(FsStore::open(&d).unwrap());
            seed_children(&*store, "p");
            let mut exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.set_ancestry_guard(AncestryGuard::Objects);
            exec.deploy("wl:mk", &wasm, walled_opts(None, wall)).expect("deploy the child");
            let mut root = walled_opts(None, wall + Duration::from_secs(10));
            root.grant_compose = true;
            root.allowed_calls = ["wl:mk".to_string()].into_iter().collect();
            exec.deploy("wo:root", &wasm, root).expect("deploy the root");
            (store, exec)
        });
        let saved = to_fifos(&d, &paths);
        let wrote = Arc::new(Written::new());
        write_later(&d, &paths[0], saved, held_past(wall), wrote.clone());
        let t = Instant::now();
        let r = exec.invoke("wo:root", Some(VerbKind::Action), &alice(), format!("call wl:mk {op}").into_bytes());
        let end = Instant::now();
        let took = end - t;
        let p_exists = !store.get_attrs("p").unwrap().is_empty();
        (r, took, wrote.get().map(|w| end.saturating_duration_since(*w)), p_exists)
    });
    Some(out)
}

/// The child's frame timed out and the root's `call` rethrew that as its own error.
fn child_timed_out(r: &Result<Vec<u8>, InvokeError>) -> bool {
    matches!(r, Err(InvokeError::Guest { code, message }) if code == "timeout" && message.contains("sub-verb wall-clock"))
}

fn assert_child_ends_at_its_wall(what: &str, (wall, out): Walled) {
    let (r, took, after_write, p_exists) = out;
    let after_write =
        after_write.unwrap_or_else(|| panic!("{what}: the read of c0 was never held, so the rig proved nothing"));
    assert!(took >= held_past(wall), "{what}: ended after {took:?}, before c0's FIFO was written");
    assert!(child_timed_out(&r), "{what}: the child's write timed out and the root rethrows it; got {r:?}");
    // The root's wall is at most 9.7 s past c0's release, less what ran before the first read.
    assert!(
        after_write < MARGIN,
        "{what}: ended {after_write:?} after c0 was released, near the root's wall, not the child's {wall:?}"
    );
    assert!(!p_exists, "{what}: a creation whose probe timed out was admitted anyway");
}

fn a_composed_child_creating_set_at_stops_at_its_wall() {
    let Some(out) = run_composed_child("composed set-at", "setat p k v") else { return };
    assert_child_ends_at_its_wall("composed set-at", out);
}

fn a_composed_child_creating_set_subject_at_stops_at_its_wall() {
    let Some(out) = run_composed_child("composed set-subject-at", "setsubjectat p k") else { return };
    assert_child_ends_at_its_wall("composed set-subject-at", out);
}

/// Run `attempt` from scratch under a longer wall or request deadline each time its call spent the whole of it
/// before it reached the held read, as a busy machine makes it. The last attempt is returned, held or not;
/// `refused` checks each attempt that is not, since an expired deadline must admit nothing either.
fn until_held<T>(attempt: impl Fn(Duration) -> T, held: impl Fn(&T) -> bool, refused: impl Fn(&T)) -> T {
    let mut out = attempt(Duration::from_millis(300));
    for ms in [1_000, 2_000] {
        if held(&out) {
            break;
        }
        refused(&out);
        out = attempt(Duration::from_millis(ms));
    }
    out
}

/// How long the read of `c0` is held under a wall or request deadline: past it, whenever the read began.
fn held_past(deadline: Duration) -> Duration {
    deadline + Duration::from_millis(300)
}

/// A short request deadline inside a 10 s verb wall: the probe stops at the request deadline, but the
/// epoch deadline follows the wall, so nothing else ends the frame. Without the trap `multi` renders the
/// timeout as an `ERR:` line, runs the next command and the call returns its output. That command is a
/// read, since a write would meet the passed deadline in its own probe and trap there. `parent` is the
/// object being created: `p` for a foreign create, `wl` (the route's bound object) for a bound one.
fn run_past_request_deadline(what: &'static str, parent: &'static str, input: &'static str) -> Option<Out> {
    until_held(
        |deadline| run_under_request_deadline(what, parent, input, deadline),
        |out| out.as_ref().is_none_or(|(_, _, wrote, _)| wrote.is_some()),
        |out| {
            let Some((r, _, _, p_exists)) = out else { return };
            assert!(matches!(r, Err(InvokeError::Timeout)), "{what}: a call past its deadline must time out");
            assert!(!p_exists, "{what}: a creation past its deadline was admitted");
        },
    )
}

fn run_under_request_deadline(
    what: &'static str,
    parent: &'static str,
    input: &'static str,
    deadline: Duration,
) -> Option<Out> {
    let wasm = read_artifact(PROBE_REL, "obj_probe.wasm", crate::tests::require_artifact::Artifact::Demo)?;
    let dir = tempfile::tempdir().unwrap();
    let d = crate::store::fs_store_root(dir.path());
    let paths: Vec<String> = (0..CHILDREN).map(|i| child(parent, i)).collect();
    let _guard = FifoGuard::new(&d, paths.clone());
    let out = bounded(what, move |_rt| {
        let (store, exec) = setup(|| {
            let store = Arc::new(FsStore::open(&d).unwrap());
            seed_children(&*store, parent);
            let mut exec = WasmtimeExecutor::new(store.clone()).unwrap();
            exec.set_ancestry_guard(AncestryGuard::Objects);
            let mut o = opts(None);
            o.limits.wall_clock_ms = 10_000;
            exec.deploy("wl:mk", &wasm, o).expect("deploy obj-probe");
            (store, exec)
        });
        let saved = to_fifos(&d, &paths);
        let wrote = Arc::new(Written::new());
        write_later(&d, &paths[0], saved, held_past(deadline), wrote.clone());
        let t = Instant::now();
        let r = crate::wasm_exec::with_request_deadline(Instant::now().checked_add(deadline), || {
            exec.invoke("wl:mk", Some(VerbKind::Action), &alice(), input.as_bytes().to_vec())
        });
        let end = Instant::now();
        let took = end - t;
        let p_exists = !store.get_attrs(parent).unwrap().is_empty();
        (r, took, wrote.get().map(|w| end.saturating_duration_since(*w)), p_exists)
    });
    Some(out)
}

fn assert_trapped(what: &str, out: Out) {
    let (r, took, wrote, p_exists) = out;
    assert!(wrote.is_some(), "{what}: the read of c0 was never held, so the rig proved nothing");
    assert!(
        matches!(r, Err(InvokeError::Timeout)),
        "{what}: the probe timeout must end the frame; the guest went on and returned {:?}",
        r.as_ref().map(|b| String::from_utf8_lossy(b).to_string())
    );
    assert!(took < Duration::from_secs(8), "{what}: ended after {took:?}, near the 10 s wall");
    assert!(!p_exists, "{what}: a creation whose probe timed out was admitted anyway");
}

fn a_set_at_probe_timeout_traps_before_the_wall() {
    let Some(out) = run_past_request_deadline("set-at trap", "p", "multi\nsetat p k v\nget x") else { return };
    assert_trapped("set-at", out);
}

fn a_set_subject_at_probe_timeout_traps_before_the_wall() {
    let Some(out) = run_past_request_deadline("set-subject-at trap", "p", "multi\nsetsubjectat p k\nget x") else {
        return;
    };
    assert_trapped("set-subject-at", out);
}

/// The bound form: `set-subject` creating the route's own object runs the same probe over its children.
fn a_bound_set_subject_probe_timeout_traps_before_the_wall() {
    let Some(out) = run_past_request_deadline("bound set-subject trap", "wl", "multi\nsetsubject k\nget x") else {
        return;
    };
    assert_trapped("bound set-subject", out);
}

// ---- over HTTP: commit time and the data plane --------------------------------------------------

fn app(store: Arc<dyn Store>, atomic: bool) -> Arc<crate::app_state::AppState> {
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let mut exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    exec.set_atomic_invocation(atomic);
    exec.set_policy_inheritance(true);
    exec.set_ancestry_guard(AncestryGuard::Objects);
    let st = crate::tests::http_tests::mk_state_bound(
        Arc::new(exec),
        Some(SECRET.to_vec()),
        Default::default(),
        crate::policy::ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.coordinator = coord;
    st.policy_inheritance = true;
    st.ancestry_guard = true;
    Arc::new(st)
}

struct Http {
    status: StatusCode,
    json: serde_json::Value,
    text: String,
}

async fn http(
    st: &Arc<crate::app_state::AppState>,
    method: &str,
    uri: &str,
    ctype: &str,
    body: &str,
    deadline: Option<Duration>,
) -> Http {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, ctype)
        .body(Body::from(body.to_string()))
        .unwrap();
    if let Some(d) = deadline {
        req.extensions_mut().insert(crate::compile_cache::sched::RequestDeadline(Instant::now() + d));
    }
    let resp = crate::grants::test_router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    Http { status, json: serde_json::from_str(&text).unwrap_or(serde_json::Value::Null), text }
}

/// A creating write is refused, not committed unprobed, when its commit re-probe runs after the
/// tree deadline. The bound `set` passes its call-time probe over ordinary rows. Then it reads
/// `gate`, a FIFO whose writer first swaps the bound object's children for held FIFOs (`c0` answers
/// past the wall, `c1..` never) and then releases the read. Only the commit's re-probe reads the held `c0`, so
/// a read of it shows that the frame returned inside its wall and the at-return verdict is not what answered.
fn commit_cell(atomic: bool, what: &'static str) {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    // The wall starts with the frame, so a busy machine can spend all of it before the commit.
    let (wall, out) = until_held(
        |wall| (wall, commit_past_the_wall(atomic, what, &runner, wall)),
        |(_, out)| out.wrote,
        |(wall, out)| assert_commit_refused(what, *wall, out),
    );
    assert!(
        out.wrote,
        "{what}: the commit's re-probe never read c0 under a {wall:?} wall (answered after {:?}), so nothing was held",
        out.took
    );
    assert!(out.took >= held_past(wall), "{what}: answered after {:?}, before c0's FIFO was written", out.took);
    assert_commit_refused(what, wall, &out);
}

fn assert_commit_refused(what: &str, wall: Duration, out: &CommitOut) {
    let r = &out.reply;
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{what}: {wall:?} wall: want 504, got {}: {}", r.status, r.text);
    assert_eq!(
        r.json["restact_code"],
        serde_json::json!("timeout"),
        "{what}: the refusal is the timeout, not the claim code: {}",
        r.text
    );
    assert!(!r.text.contains("ancestor-claim"), "{what}: {}", r.text);
    assert!(!out.stored, "{what}: a creation past its {wall:?} wall was committed");
}

struct CommitOut {
    reply: Http,
    took: Duration,
    /// Whether the commit's re-probe read `c0` and was held.
    wrote: bool,
    /// Whether the bound object exists afterwards.
    stored: bool,
}

fn commit_past_the_wall(atomic: bool, what: &'static str, runner: &str, wall: Duration) -> CommitOut {
    let runner = runner.to_string();
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let t = crate::tests::ancestry_guard_tests::tag();
    let bound = format!("{t}/7");
    let rows: Vec<String> = (0..CHILDREN).map(|i| child(&bound, i)).collect();
    let mut guard = FifoGuard::new(&d, rows.clone());
    let gate = state_file(&d, "gate");
    guard.gate = Some(gate.clone());
    let stop = guard.stop.clone();
    let wall_ms = wall.as_millis();
    let c0_written = Arc::new(Written::new());
    let (reply, took) = {
        let store: Arc<dyn Store> = Arc::new(FsStore::open(&d).unwrap());
        let c0_written2 = c0_written.clone();
        let (d2, rows2) = (d.clone(), rows.clone());
        let bound2 = bound.clone();
        bounded(what, move |rt| {
            let st = setup(|| {
                rt.block_on(async {
                    let st = app(store.clone(), atomic);
                    crate::bootstrap::bootstrap_js_runner(&st, &runner);
                    let put = http(&st, "PUT", &format!("/act/{t}"), "application/json", r#"{"k":"v"}"#, None).await;
                    assert_eq!(put.status, StatusCode::CREATED, "seed {t}: {}", put.text);
                    let src = r#"function invoke(i){ obj.set("k","v"); try { obj.getAt("gate","k"); } catch (e) {} return "ok"; }"#;
                    let uri = format!("/act/modules?verb={t}/{{id}}:mk&kind=action&exec=public&lang=text/javascript&wall_ms={wall_ms}");
                    let dep = http(&st, "POST", &uri, "text/javascript", src, None).await;
                    assert_eq!(dep.status, StatusCode::CREATED, "deploy: {}", dep.text);
                    st
                })
            });
            rt.block_on(async {
                seed_children(&*store, &bound2);
                // `gate` is a FIFO before the verb runs; its bytes are a real state file's, which a read parses.
                store.put_attrs("gate", &owned("alice")).unwrap();
                let gate_bytes = to_fifos(&d2, &["gate".to_string()]);
                let (gate2, d3) = (gate.clone(), d2.clone());
                std::thread::spawn(move || {
                    use std::io::Write;
                    let mut swapped = false;
                    loop {
                        // Blocks until the verb reads `gate`.
                        let Ok(mut w) = std::fs::OpenOptions::new().write(true).open(&gate2) else { return };
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        if !swapped {
                            swapped = true;
                            let saved = to_fifos(&d3, &rows2);
                            write_later(&d3, &rows2[0], saved, held_past(wall), c0_written2.clone());
                        }
                        let _ = w.write_all(&gate_bytes);
                        drop(w);
                        // The next open must wait for the next reader: one that is still draining
                        // this write would otherwise see the bytes twice and fail to parse them.
                        std::thread::sleep(Duration::from_millis(150));
                    }
                });
                let t0 = Instant::now();
                let r = http(&st, "POST", &format!("/act/{bound2}:mk"), "text/plain", "", None).await;
                (r, t0.elapsed())
            })
        })
    };
    let store = FsStore::open(&d).unwrap();
    let stored = !store.get_attrs(&bound).unwrap().is_empty();
    CommitOut { reply, took, wrote: c0_written.get().is_some(), stored }
}

#[test]
fn a_commit_whose_reprobe_runs_past_the_deadline_is_refused() {
    commit_cell(false, "commit, per-write");
    commit_cell(true, "commit, atomic-invocation");
}

/// The data plane passes the request's deadline (the timeout layer's `RequestDeadline`) to its one
/// probe per request: a `PUT` that creates `p` over a held walk answers `504 timeout` at the deadline.
fn a_data_plane_create_ends_at_the_request_deadline_when_the_probe_outlives_it() {
    let (r, took, wrote, stored) = until_held(
        put_under_request_deadline,
        |(_, _, wrote, _)| *wrote,
        |(r, _, _, stored)| {
            assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{}", r.text);
            assert!(!stored, "a create past its deadline was committed");
        },
    );
    assert!(wrote, "the read of c0 was never held, so the rig proved nothing");
    assert!(took >= Duration::from_millis(500), "answered after {took:?}, before c0's FIFO was written");
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{}", r.text);
    assert_eq!(r.json["restact_code"], serde_json::json!("timeout"), "{}", r.text);
    assert!(!stored, "a create whose probe timed out was committed");
}

/// The answer to the `PUT`, how long it took, whether the read was held, and whether `p` was stored.
fn put_under_request_deadline(deadline: Duration) -> (Http, Duration, bool, bool) {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_path_buf();
    let paths: Vec<String> = (0..CHILDREN).map(|i| child("p", i)).collect();
    let _guard = FifoGuard::new(&d, paths.clone());
    let d2 = d.clone();
    let (r, took, wrote) = bounded("data-plane probe deadline", move |rt| {
        rt.block_on(async {
            let store: Arc<dyn Store> = Arc::new(FsStore::open(&d2).unwrap());
            seed_children(&*store, "p");
            let st = app(store, false);
            let saved = to_fifos(&d2, &paths);
            let wrote = Arc::new(Written::new());
            write_later(&d2, &paths[0], saved, held_past(deadline), wrote.clone());
            let t = Instant::now();
            let r = tokio::time::timeout(
                deadline + MARGIN,
                http(&st, "PUT", "/act/p", "application/json", r#"{"k":"v"}"#, Some(deadline)),
            )
            .await
            .unwrap_or_else(|_| panic!("the PUT never answered within {MARGIN:?} of its deadline"));
            (r, t.elapsed(), wrote.get().is_some())
        })
    });
    let store = FsStore::open(&d).unwrap();
    let stored = !store.get_attrs("p").unwrap().is_empty();
    (r, took, wrote, stored)
}

#[test]
fn composed_child_and_request_deadline_probe_cases() {
    crate::tests::test_support::run_cases!(
        a_composed_child_creating_set_at_stops_at_its_wall,
        a_composed_child_creating_set_subject_at_stops_at_its_wall,
        a_set_at_probe_timeout_traps_before_the_wall,
        a_set_subject_at_probe_timeout_traps_before_the_wall,
        a_bound_set_subject_probe_timeout_traps_before_the_wall,
        a_data_plane_create_ends_at_the_request_deadline_when_the_probe_outlives_it,
    );
}

/// A request deadline far away, over ordinary rows: the create is admitted as before. Pinned.
#[tokio::test]
async fn a_data_plane_create_with_a_distant_request_deadline_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).unwrap());
    seed_children(&*store, "p");
    let st = app(store, false);
    let r = http(&st, "PUT", "/act/p", "application/json", r#"{"k":"v"}"#, Some(Duration::from_secs(3600))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
}
