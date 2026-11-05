//! restact#244: all invocations in one request tree share ONE wall-clock deadline (draft
//! composition rule 3, ADR-0141). A sub-invocation runs within what remains of the root's wall
//! and never gets a fresh one; a child's own, smaller wall still applies (the minimum).
//!
//! Fixtures are WAT components (no built artifact): each verb sleeps `pre_ms` through the
//! `monotonic-clock` (the host cuts such a wait to the frame's wall, restact#976), then composes
//! its child, if any, and returns the child's result UNCHANGED with no guest work after the call.
//! That last part matters: a root that does more guest work after its child returns would be
//! trapped by its own (root) epoch deadline today and hide the bug. Every cell runs on both
//! executor backends (in-process, process isolation) and fails, rather than hangs, on a regression.
use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store as _};
use crate::wasi_wall_tests::{bounded, wait_opts};
use crate::wasm_exec::{DeployOptions, InvokeError, Limits, VerbKind, WasmtimeExecutor};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A verb: sleep `pre_ms`, then (if `child`) compose it and return its result as is.
fn chain_component(pre_ms: u64, child: Option<&str>) -> Vec<u8> {
    let compose_import = if child.is_some() {
        r#"(import "rest-act:plugin/compose@0.1.0" (instance $comp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "invoke" (func (param "verb" string) (param "input" (list u8)) (result (result (list u8) (error $e2)))))))"#
    } else {
        ""
    };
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
    let sleep = if pre_ms > 0 { format!("i64.const {} call $sub call $block", pre_ms * 1_000_000) } else { String::new() };
    let src = format!(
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
  (core module $m
    (import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "block" (func $block (param i32)))
    {core_import}
    (func (export "invoke") (param i32 i32) (result i32)
      {sleep}
      {call}
      i32.const 0))
  (core instance $i (instantiate $m
    (with "h" (instance (export "sub" (func $sub)) (export "block" (func $block)) {core_with}))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// (route, wall_ms, pre-sleep ms, child route)
type Frame = (&'static str, u64, u64, Option<&'static str>);

fn opts(wall_ms: u64, child: Option<&str>) -> DeployOptions {
    DeployOptions {
        limits: Limits { wall_clock_ms: wall_ms, ..Limits::default() },
        grant_compose: child.is_some(),
        allowed_calls: child.map(|c| c.to_string()).into_iter().collect(),
        ..wait_opts()
    }
}

/// True for a timeout however the backend reports it: the root's own `Timeout`, or a child's
/// `timeout` passed up through the compose boundary (HTTP 408 either way).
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
    let Some(bin) = crate::delegation_stamp_tests::host_binary() else {
        crate::require_artifact::missing(crate::require_artifact::Artifact::Demo, "restactd binary");
        return Vec::new();
    };
    bounded(what, move |_rt| {
        let dir = tempfile::tempdir().unwrap();
        let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap());
        let inner = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
        let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
        FsStore::open(dir.path()).unwrap().page_token_key(&[7u8; 32]).unwrap();
        pe.set_exe(bin);
        pe.set_worker_timeout_ms(30_000);
        let process: Arc<dyn Executor> = Arc::new(pe);
        let mut res = Vec::new();
        for (name, exec) in [("in-process", inproc), ("process-isolation", process)] {
            for (route, wall, pre, child) in frames.iter().rev() {
                exec.deploy(route, &chain_component(*pre, *child), opts(*wall, *child)).unwrap_or_else(|e| panic!("{what} / {name}: deploy {route}: {e:?}"));
            }
            let t = Instant::now();
            let r = exec.invoke(frames[0].0, Some(VerbKind::Action), &Principal::anonymous(), Vec::new());
            res.push((name, r, t.elapsed()));
        }
        res
    })
}

/// Sanity: the fixtures link, compose and finish when nothing is near a wall. Without this a
/// broken fixture would turn every timeout cell below into a vacuous pass.
#[test]
fn fixture_chain_completes_when_within_every_wall() {
    let out = run_tree("fixture sanity", vec![("wl:r", 5_000, 50, Some("wl:m")), ("wl:m", 5_000, 50, Some("wl:l")), ("wl:l", 5_000, 50, None)]);
    for (name, r, took) in &out {
        assert!(r.is_ok(), "{name}: the fixture chain must succeed, got {r:?}");
        assert!(*took >= Duration::from_millis(140), "{name}: all three sleeps must have run, took {took:?}");
    }
}

/// (a) Six frames, each well inside its own 1000 ms wall (600 ms of sleep) but 3600 ms end to end,
/// against a root wall of 1000 ms. The tree ends 408 near 1000 ms (the bound leaves room for the
/// process backend's worker start, about a second). Today every frame arms a fresh wall, so the
/// leaf runs to ~3600 ms before the root's own epoch deadline traps it on resume: still 408,
/// but D times late.
#[test]
fn a_tree_whose_frames_each_fit_but_together_exceed_the_root_wall_is_cut_at_the_root_wall() {
    let frames = ["wl:f0", "wl:f1", "wl:f2", "wl:f3", "wl:f4", "wl:f5"];
    let tree = frames.iter().enumerate().map(|(i, r)| (*r, 1_000, 600, frames.get(i + 1).copied())).collect();
    for (name, r, took) in run_tree("tree exceeds root wall", tree) {
        assert!(is_timeout(&r), "{name}: want a timeout at the root's wall, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(700), "{name}: the tree was cut before the root's wall ({took:?})");
        assert!(took < Duration::from_millis(3_000), "{name}: ran on past the root's 1000 ms wall ({took:?}; the chain sleeps 3600 ms)");
    }
}

/// (b) A child deployed with a far larger wall (20 s) than the root (800 ms) is still cut at the
/// root's deadline. The child would sleep 5 s; today it does.
#[test]
fn a_child_with_a_larger_wall_is_cut_at_the_root_deadline() {
    let out = run_tree("larger child wall", vec![("wl:r", 800, 300, Some("wl:big")), ("wl:big", 20_000, 5_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want a timeout at the root's wall, got {r:?} after {took:?}");
        assert!(took < Duration::from_millis(3_500), "{name}: the child ran past the root deadline ({took:?}; it sleeps 5 s)");
    }
}

/// (c) Regression guard (passes today): a child whose own wall (400 ms) is below the time left in
/// the tree (20 s) times out at its own wall, not later.
#[test]
fn a_child_with_a_smaller_wall_still_times_out_at_its_own_wall() {
    let out = run_tree("smaller child wall", vec![("wl:r", 20_000, 0, Some("wl:short")), ("wl:short", 400, 3_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want the child's timeout, got {r:?} after {took:?}");
        assert!(took >= Duration::from_millis(250), "{name}: timed out before the child's own wall ({took:?})");
        assert!(took < Duration::from_millis(2_500), "{name}: the child's own 400 ms wall did not apply ({took:?}; it sleeps 3 s)");
    }
}

/// (d) A frame that would start after the tree deadline does not run. The root's wait is cut at its
/// 500 ms wall, then it composes a child that would sleep 4 s. Today the child gets a fresh wall and
/// sleeps its 4 s; after the fix it never starts, so the call ends within a second or two. (The
/// "no fuel charged" half of the rule is not observable from here; elapsed time is the proxy.)
#[test]
fn a_frame_starting_after_the_tree_deadline_does_not_run() {
    let out = run_tree("late child", vec![("wl:r", 500, 2_000, Some("wl:late")), ("wl:late", 20_000, 4_000, None)]);
    for (name, r, took) in out {
        assert!(is_timeout(&r), "{name}: want a timeout, got {r:?} after {took:?}");
        assert!(took < Duration::from_millis(3_000), "{name}: the late child ran ({took:?}; it sleeps 4 s)");
    }
}
