//! restact#244: all invocations in one request tree share ONE wall-clock deadline (core draft,
//! composition rule 3). A sub-invocation runs within what remains of the root's wall
//! and never gets a fresh one; a child's own, smaller wall still applies (the minimum).
//!
//! Fixtures are WAT components (no built artifact): each verb sleeps `pre_ms` through the
//! `monotonic-clock` (the host cuts such a wait to the frame's wall, restact#976), then composes
//! its child, if any, and returns the child's result UNCHANGED with no guest work after the call.
//! That last part matters: a root that did guest work after its child returned would be trapped by
//! its own epoch deadline and hide a child that ran past it. Every cell runs on both
//! executor backends (in-process, process isolation) and fails, rather than hangs, on a regression.
use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store as _};
use crate::tests::wasi_wall_tests::{bounded, setup, wait_opts, MARGIN};
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A verb: sleep `pre_ms`, then (if `child`) compose it and return its result as is.
///
/// The `pre_ms` sleep is repeated `repeat` times as straight-line code (no loop, so no epoch check
/// between the waits).
pub(crate) fn chain_component(pre_ms: u64, repeat: usize, child: Option<&str>, write: bool) -> Vec<u8> {
    chain_component_late(pre_ms, repeat, child, write, Late::Nothing)
}

/// A host call a verb makes once its waits are over, on the foreign object `wf`.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Late {
    Nothing,
    /// `object.set-at("wf", "title", "v")`.
    SetAt,
    /// `event.publish("wf", "ping", "")`.
    Publish,
}

/// [`chain_component`] that, after its waits and before it composes, makes the `late` call.
pub(crate) fn chain_component_late(
    pre_ms: u64,
    repeat: usize,
    child: Option<&str>,
    write: bool,
    late: Late,
) -> Vec<u8> {
    wat::parse_str(chain_wat(pre_ms, repeat, child, write, late)).expect("fixture is valid WAT")
}

/// The text of [`chain_component_late`].
pub(crate) fn chain_wat(pre_ms: u64, repeat: usize, child: Option<&str>, write: bool, late: Late) -> String {
    let compose_import = if child.is_some() {
        r#"(import "rest-act:plugin/compose@0.1.0" (instance $comp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "invoke" (func (param "verb" string) (param "input" (list u8)) (result (result (list u8) (error $e2)))))))"#
    } else {
        ""
    };
    let set_export = if write {
        r#"(export "set" (func (param "name" string) (param "value" $pv2) (result (result (error $e2)))))"#
    } else {
        ""
    };
    let set_at_export = if late == Late::SetAt {
        r#"(export "set-at" (func (param "path" string) (param "name" string) (param "value" $pv2) (result (result (error $e2)))))"#
    } else {
        ""
    };
    let object_import = if write || late == Late::SetAt {
        format!(
            r#"(import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (type $pv (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv2 (eq $pv)))
    {set_export}
    {set_at_export}))"#
        )
    } else {
        String::new()
    };
    let lower_of = |core: &str, inst: &str, func: &str| {
        format!(
            r#"(core func ${core} (canon lower (func ${inst} "{func}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#
        )
    };
    let (mut obj_lower, mut obj_core_import, mut obj_core_with, mut obj_call) =
        (String::new(), String::new(), String::new(), String::new());
    if write {
        obj_lower += &lower_of("oset", "obj", "set");
        obj_core_import += r#"(import "h" "set" (func $set (param i32 i32 i32 i32 i32 i32)))"#;
        obj_core_with += r#"(export "set" (func $oset))"#;
        obj_call += "i32.const 3000 i32.const 5 i32.const 0 i32.const 3005 i32.const 1 i32.const 512 call $set ";
    }
    let event_import = if late == Late::Publish {
        r#"(import "rest-act:plugin/event@0.1.0" (instance $evt
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "publish" (func (param "topic" string) (param "name" string) (param "data" string) (result (result (error $e2)))))))"#
    } else {
        ""
    };
    // The late call runs after the waits, before the compose. `wf` and `ping` sit at 3100.
    let mut late_call = String::new();
    match late {
        Late::Nothing => {}
        Late::SetAt => {
            obj_lower += &lower_of("osetat", "obj", "set-at");
            obj_core_import += r#"(import "h" "set-at" (func $setat (param i32 i32 i32 i32 i32 i32 i32 i32)))"#;
            obj_core_with += r#"(export "set-at" (func $osetat))"#;
            late_call += "i32.const 3100 i32.const 2 i32.const 3000 i32.const 5 i32.const 0 i32.const 3005 i32.const 1 i32.const 512 call $setat ";
        }
        Late::Publish => {
            obj_lower += &lower_of("opub", "evt", "publish");
            obj_core_import += r#"(import "h" "publish" (func $pub (param i32 i32 i32 i32 i32 i32 i32)))"#;
            obj_core_with += r#"(export "publish" (func $opub))"#;
            late_call += "i32.const 3100 i32.const 2 i32.const 3102 i32.const 4 i32.const 0 i32.const 0 i32.const 512 call $pub ";
        }
    }
    let (data, lower, core_import, core_with, call) = match child {
        Some(c) => (
            format!(r#"(data (i32.const 2048) "{c}")"#),
            r#"(core func $cinv (canon lower (func $comp "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#.to_string(),
            r#"(import "h" "compose" (func $compose (param i32 i32 i32 i32 i32)))"#.to_string(),
            r#"(export "compose" (func $cinv))"#.to_string(),
            format!("i32.const 2048 i32.const {} i32.const 0 i32.const 0 i32.const 256 call $compose i32.const 256 return", c.len()),
        ),
        None => Default::default(),
    };
    let data = format!(r#"{data} (data (i32.const 3000) "titlev") (data (i32.const 3100) "wfping")"#);
    let sleep = if pre_ms > 0 {
        format!("i64.const {} call $sub call $block ", pre_ms * 1_000_000).repeat(repeat)
    } else {
        String::new()
    };
    format!(
        r#"(component
  (import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "[method]pollable.block" (func (param "self" (borrow $p))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))
  {compose_import}
  {object_import}
  {event_import}
  (core module $libc
    (memory (export "memory") 1)
    {data}
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $p i32)
      global.get $bump local.set $p
      global.get $bump local.get 3 i32.add global.set $bump
      local.get $p))
  (core instance $libc (instantiate $libc))
  (core func $sub (canon lower (func $clk "subscribe-duration")))
  (core func $block (canon lower (func $poll "[method]pollable.block")))
  {lower}
  {obj_lower}
  (core module $m
    (import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "block" (func $block (param i32)))
    {core_import}
    {obj_core_import}
    (func (export "invoke") (param i32 i32) (result i32)
      {obj_call}
      {sleep}
      {late_call}
      {call}
      i32.const 0))
  (core instance $i (instantiate $m
    (with "h" (instance (export "sub" (func $sub)) (export "block" (func $block)) {core_with} {obj_core_with}))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    )
}

/// (route, wall_ms, pre-sleep ms, child route)
type Frame = (&'static str, u64, u64, Option<&'static str>);

fn opts(wall_ms: u64, child: Option<&str>, data: bool) -> DeployOptions {
    DeployOptions {
        grant_data: data,
        limits: Limits { wall_clock_ms: wall_ms, ..Limits::default() },
        grant_compose: child.is_some(),
        allowed_calls: child.map(|c| c.to_string()).into_iter().collect(),
        ..wait_opts()
    }
}

/// True for a timeout however the backend reports it: the root's own `Timeout`, or a child's
/// `timeout` passed up through the compose boundary (HTTP 504 either way).
fn is_timeout(r: &Result<Vec<u8>, InvokeError>) -> bool {
    match r {
        Err(InvokeError::Timeout) => true,
        Err(InvokeError::Guest { code, .. }) | Err(InvokeError::Remote { code, .. }) => code == "timeout",
        _ => false,
    }
}

/// Deploy `frames` (leaf first) on both backends, invoke the first, and return (backend, result, elapsed).
type Outcome = (&'static str, Result<Vec<u8>, InvokeError>, Duration);

fn run_tree(what: &'static str, frames: Vec<Frame>) -> Vec<Outcome> {
    run_tree_n(what, frames, 1)
}

/// `repeat`: how many times each frame with a pre-sleep repeats it.
fn run_tree_n(what: &'static str, frames: Vec<Frame>, repeat: usize) -> Vec<Outcome> {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return Vec::new();
    };
    bounded(what, move |_rt| {
        let dir = tempfile::tempdir().unwrap();
        let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap());
        let inner =
            WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
        pe.with_test_compile_child();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(30_000);
        let process: Arc<dyn Executor> = Arc::new(pe);
        let mut res = Vec::new();
        for (name, exec) in [("in-process", inproc), ("process-isolation", process)] {
            setup(|| {
                for (route, wall, pre, child) in frames.iter().rev() {
                    exec.deploy(route, &chain_component(*pre, repeat, *child, false), opts(*wall, *child, false))
                        .unwrap_or_else(|e| panic!("{what} / {name}: deploy {route}: {e:?}"));
                }
            });
            let t = Instant::now();
            let r = exec.invoke(frames[0].0, Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            res.push((name, r, t.elapsed()));
        }
        res
    })
}

/// Sanity: the fixtures link, compose and finish when nothing is near a wall. Without this a
/// broken fixture would turn every timeout cell below into a vacuous pass.
fn fixture_chain_completes_when_within_every_wall() {
    let out = run_tree(
        "fixture sanity",
        vec![("wl:r", 5_000, 50, Some("wl:m")), ("wl:m", 5_000, 50, Some("wl:l")), ("wl:l", 5_000, 50, None)],
    );
    for (name, r, took) in &out {
        assert!(r.is_ok(), "{name}: the fixture chain must succeed, got {r:?}");
        assert!(*took >= Duration::from_millis(140), "{name}: all three sleeps must have run, took {took:?}");
    }
}

/// (a) Eight frames, each well inside its own 1000 ms wall (900 ms of sleep) but 7200 ms end to
/// end, against a root wall of 1000 ms: the tree ends in a timeout at the root's wall, long before
/// the chain's total.
fn a_tree_whose_frames_each_fit_but_together_exceed_the_root_wall_is_cut_at_the_root_wall() {
    let frames = ["wl:f0", "wl:f1", "wl:f2", "wl:f3", "wl:f4", "wl:f5", "wl:f6", "wl:f7"];
    let tree = frames.iter().enumerate().map(|(i, r)| (*r, 1_000, 900, frames.get(i + 1).copied())).collect();
    for (name, r, took) in run_tree("tree exceeds root wall", tree) {
        assert!(is_timeout(&r), "{name}: want a timeout at the root's wall, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(700), "{name}: the tree was cut before the root's wall ({took:?})");
        assert!(took < MARGIN, "{name}: ran on past the root's 1000 ms wall ({took:?}; the chain sleeps 7200 ms)");
    }
}

/// (b) A child deployed with a far larger wall (60 s) than the root (800 ms) is still cut at the
/// root's deadline; the child would sleep 8 s.
fn a_child_with_a_larger_wall_is_cut_at_the_root_deadline() {
    let out = run_tree("larger child wall", vec![("wl:r", 800, 300, Some("wl:big")), ("wl:big", 60_000, 8_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want a timeout at the root's wall, got {r:?} after {took:?}");
        assert!(took < MARGIN, "{name}: the child ran past the root deadline ({took:?}; it sleeps 8 s)");
    }
}

/// (c) A child whose own wall (400 ms) is below the time left in the tree (20 s) times out at its
/// own wall; it would sleep 8 s.
fn a_child_with_a_smaller_wall_still_times_out_at_its_own_wall() {
    let out =
        run_tree("smaller child wall", vec![("wl:r", 20_000, 0, Some("wl:short")), ("wl:short", 400, 8_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want the child's timeout, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(250), "{name}: timed out before the child's own wall ({took:?})");
        assert!(took < MARGIN, "{name}: the child's own 400 ms wall did not apply ({took:?}; it sleeps 8 s)");
    }
}

/// (d) A frame that would start after the tree deadline does not run: the root's wait is cut at its
/// 500 ms wall, then it composes a child that would sleep 8 s. (The "no fuel charged" half of the
/// rule is not observable here; elapsed time is the proxy.)
fn a_frame_starting_after_the_tree_deadline_does_not_run() {
    let out = run_tree("late child", vec![("wl:r", 500, 2_000, Some("wl:late")), ("wl:late", 60_000, 8_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want a timeout, got {r:?} after {took:?}");
        assert!(took < MARGIN, "{name}: the late child ran ({took:?}; it sleeps 8 s)");
    }
}

// A frame's own wall deadline holds when its last host call returns Ok after the deadline and the
// guest returns at once, so no epoch check follows. The "drip" frame makes 80 straight-line 5 ms
// monotonic-clock waits (400 ms, no loop and no call into guest code). Each wait is shorter than the
// slack the clock clamp allows past the deadline, so none is cut and the frame never learns it is late;
// only the host's own check on return can end it. (A compose.invoke result is lowered through the
// guest's `realloc`, which is an epoch check, so compose cannot carry this case.)

/// Ok 200 ms past the wall must end a timeout.
fn a_frame_returning_ok_after_its_wall_following_uncut_host_calls_is_a_timeout() {
    for (name, r, took) in run_tree_n("drip root", vec![("wl:d", 200, 5, None)], 80) {
        assert!(
            took >= Duration::from_millis(350),
            "{name}: the drip did not run its 400 ms ({took:?}); the cell proves nothing"
        );
        assert!(
            is_timeout(&r),
            "{name}: a frame that returned Ok past its wall must end a timeout, got {r:?} after {took:?}"
        );
    }
}

/// The same frame as a composed child under a root whose own wall is far off: the child's own wall
/// is what ends it, and the request ends a timeout.
fn a_composed_frame_returning_ok_after_its_own_wall_is_a_timeout() {
    let tree = vec![("wl:r", 20_000, 0, Some("wl:d")), ("wl:d", 200, 5, None)];
    for (name, r, took) in run_tree_n("drip child", tree, 80) {
        assert!(took >= Duration::from_millis(350), "{name}: the drip did not run ({took:?})");
        assert!(is_timeout(&r), "{name}: want a timeout, got {r:?} after {took:?}");
    }
}

/// Control: the same drip inside a wall that holds answers Ok.
fn a_frame_returning_ok_inside_its_wall_after_the_same_host_calls_answers_ok() {
    for (name, r, took) in run_tree_n("drip in time", vec![("wl:d", 5_000, 5, None)], 80) {
        assert!(r.is_ok(), "{name}: a frame inside its wall must answer Ok, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(350), "{name}: the drip did not run ({took:?})");
    }
}

/// Control: a composed child inside its wall under a root inside its own answers Ok.
fn a_composed_frame_returning_ok_inside_every_wall_answers_ok() {
    let tree = vec![("wl:r", 20_000, 0, Some("wl:d")), ("wl:d", 5_000, 5, None)];
    for (name, r, took) in run_tree_n("drip child in time", tree, 80) {
        assert!(r.is_ok(), "{name}: want Ok, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(350), "{name}: the drip did not run ({took:?})");
    }
}

type WriteOutcome = (&'static str, Result<Vec<u8>, InvokeError>, Option<crate::store::Attrs>);

/// Deploy a frame that writes a bound property, then drips 400 ms under `wall_ms`; return, per
/// backend, the result and the object's stored data afterwards.
fn run_write_drip(what: &'static str, wall_ms: u64, atomic: bool) -> Vec<WriteOutcome> {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return Vec::new();
    };
    bounded(what, move |_rt| {
        let dir = tempfile::tempdir().unwrap();
        let mut mem = WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap();
        mem.set_atomic_invocation(atomic);
        let inproc: Arc<dyn Executor> = Arc::new(mem);
        let mut inner =
            WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
        inner.set_atomic_invocation(atomic);
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
        pe.with_test_compile_child();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(30_000);
        let process: Arc<dyn Executor> = Arc::new(pe);
        let mut res = Vec::new();
        for (name, exec) in [("in-process", inproc), ("process-isolation", process)] {
            let alice = Principal { subject: Some("alice".into()), ..Default::default() };
            let seed: crate::store::Attrs =
                [("title".to_string(), serde_json::Value::from("old"))].into_iter().collect();
            setup(|| {
                exec.object_put("wl", &alice, seed, None).unwrap_or_else(|e| panic!("{what} / {name}: seed: {e:?}"));
                let mut o = opts(wall_ms, None, true);
                o.policy = crate::policy::Policy::default_for("alice");
                exec.deploy("wl:w", &chain_component(5, 80, None, true), o)
                    .unwrap_or_else(|e| panic!("{what} / {name}: deploy: {e:?}"));
            });
            let r = exec.invoke("wl:w", Some(VerbKind::Action), &alice, Vec::new());
            let stored = exec.object_get("wl", &alice);
            res.push((name, r, stored));
        }
        res
    })
}

/// A write buffered by a frame that then returns Ok past its wall is discarded with the timeout:
/// the verdict comes before the commit, at both consistency levels.
fn a_late_success_discards_the_writes_it_buffered() {
    for atomic in [false, true] {
        for (name, r, stored) in run_write_drip("late write", 200, atomic) {
            assert!(is_timeout(&r), "{name} (atomic={atomic}): want a timeout, got {r:?}");
            let title = stored.as_ref().and_then(|a| a.get("title")).and_then(|v| v.as_str());
            assert_eq!(title, Some("old"), "{name} (atomic={atomic}): the timed-out frame's write landed: {stored:?}");
        }
    }
}

/// Control: the same frame inside its wall commits the write, so the cell above can fail.
fn an_in_time_success_commits_the_write() {
    for atomic in [false, true] {
        for (name, r, stored) in run_write_drip("in-time write", 5_000, atomic) {
            assert!(r.is_ok(), "{name} (atomic={atomic}): want Ok, got {r:?}");
            let title = stored.as_ref().and_then(|a| a.get("title")).and_then(|v| v.as_str());
            assert_eq!(
                title,
                Some("v"),
                "{name} (atomic={atomic}): the in-time frame's write did not land: {stored:?}"
            );
        }
    }
}

/// What a frame that ends with a late host call left behind, per backend.
struct LateOutcome {
    backend: &'static str,
    result: Result<Vec<u8>, InvokeError>,
    /// `wf/title` afterwards.
    foreign_title: Option<String>,
    /// Whether an event named `ping` reached the host's event bus.
    pinged: bool,
}

/// Deploy a frame that drips 400 ms under `wall_ms` and then makes `late`'s call on the seeded foreign
/// object `wf`; return, per backend, the result and what the call left behind. The drip makes no epoch
/// check, so the frame reaches the call past a short wall.
fn run_late_effect(what: &'static str, late: Late, wall_ms: u64) -> Vec<LateOutcome> {
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return Vec::new();
    };
    bounded(what, move |_rt| {
        let dir = tempfile::tempdir().unwrap();
        let mem = WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap();
        let mem_bus = mem.event_bus();
        let inproc: Arc<dyn Executor> = Arc::new(mem);
        let inner =
            WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
        let inner_bus = inner.event_bus();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        pe.set_confinement(None);
        FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
        pe.with_test_compile_child();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(30_000);
        let process: Arc<dyn Executor> = Arc::new(pe);
        let mut res = Vec::new();
        for (backend, exec, bus) in [("in-process", inproc, mem_bus), ("process-isolation", process, inner_bus)] {
            let alice = Principal { subject: Some("alice".into()), ..Default::default() };
            let seed: crate::store::Attrs =
                [("title".to_string(), serde_json::Value::from("old"))].into_iter().collect();
            setup(|| {
                for path in ["wl", "wf"] {
                    exec.object_put(path, &alice, seed.clone(), None)
                        .unwrap_or_else(|e| panic!("{what} / {backend}: seed {path}: {e:?}"));
                }
                let mut o = opts(wall_ms, None, true);
                o.grant_event = late == Late::Publish;
                o.policy = crate::policy::Policy::default_for("alice");
                exec.deploy("wl:w", &chain_component_late(5, 80, None, false, late), o)
                    .unwrap_or_else(|e| panic!("{what} / {backend}: deploy: {e:?}"));
            });
            let mut tap = bus.tap_subscribe();
            let result = exec.invoke("wl:w", Some(VerbKind::Action), &alice, Vec::new());
            let foreign_title =
                exec.object_get("wf", &alice).and_then(|a| a.get("title").and_then(|v| v.as_str().map(str::to_string)));
            let mut pinged = false;
            while let Ok(ev) = tap.try_recv() {
                pinged |= ev.name == "ping";
            }
            res.push(LateOutcome { backend, result, foreign_title, pinged });
        }
        res
    })
}

/// A frame that runs past its wall and then writes another object ends `504` and the write does not land.
fn a_set_at_a_frame_starts_after_its_wall_does_not_land() {
    for o in run_late_effect("late set-at", Late::SetAt, 200) {
        assert!(is_timeout(&o.result), "{}: want a timeout, got {:?}", o.backend, o.result);
        assert_eq!(o.foreign_title.as_deref(), Some("old"), "{}: a write started after the wall landed", o.backend);
    }
}

/// Control: the same frame inside its wall writes the object, so the cell above can fail.
fn a_set_at_inside_the_wall_lands() {
    for o in run_late_effect("in-time set-at", Late::SetAt, 5_000) {
        assert!(o.result.is_ok(), "{}: want Ok, got {:?}", o.backend, o.result);
        assert_eq!(o.foreign_title.as_deref(), Some("v"), "{}: the in-time write did not land", o.backend);
    }
}

/// A frame that runs past its wall and then publishes ends `504` and no event reaches the bus.
fn a_publish_a_frame_starts_after_its_wall_emits_no_event() {
    for o in run_late_effect("late publish", Late::Publish, 200) {
        assert!(is_timeout(&o.result), "{}: want a timeout, got {:?}", o.backend, o.result);
        assert!(!o.pinged, "{}: a publish started after the wall reached the bus", o.backend);
    }
}

/// Control: the same frame inside its wall publishes, so the cell above can fail.
fn a_publish_inside_the_wall_reaches_the_bus() {
    for o in run_late_effect("in-time publish", Late::Publish, 5_000) {
        assert!(o.result.is_ok(), "{}: want Ok, got {:?}", o.backend, o.result);
        assert!(o.pinged, "{}: the in-time publish did not reach the bus", o.backend);
    }
}

#[test]
fn tree_deadline_chain_and_frame_wall_cases() {
    crate::tests::test_support::run_cases!(
        fixture_chain_completes_when_within_every_wall,
        a_tree_whose_frames_each_fit_but_together_exceed_the_root_wall_is_cut_at_the_root_wall,
        a_child_with_a_larger_wall_is_cut_at_the_root_deadline,
        a_child_with_a_smaller_wall_still_times_out_at_its_own_wall,
        a_frame_starting_after_the_tree_deadline_does_not_run,
    );
}

#[test]
fn tree_deadline_late_ok_and_buffered_write_cases() {
    crate::tests::test_support::run_cases!(
        a_frame_returning_ok_after_its_wall_following_uncut_host_calls_is_a_timeout,
        a_composed_frame_returning_ok_after_its_own_wall_is_a_timeout,
        a_frame_returning_ok_inside_its_wall_after_the_same_host_calls_answers_ok,
        a_composed_frame_returning_ok_inside_every_wall_answers_ok,
        a_late_success_discards_the_writes_it_buffered,
        an_in_time_success_commits_the_write,
    );
}

#[test]
fn tree_deadline_set_at_and_publish_after_wall_cases() {
    crate::tests::test_support::run_cases!(
        a_set_at_a_frame_starts_after_its_wall_does_not_land,
        a_set_at_inside_the_wall_lands,
        a_publish_a_frame_starts_after_its_wall_emits_no_event,
        a_publish_inside_the_wall_reaches_the_bus,
    );
}
