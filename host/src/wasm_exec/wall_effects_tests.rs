//! A host call a verb starts after its wall has passed takes no effect. Fuel and epoch interruption
//! only run while guest code does, so a verb can reach a host call after the wall and before the
//! guest's next epoch check; the call must refuse then, before it touches the store or the event bus.
//! A call already running at the wall may still finish. The frames here are built directly with a
//! deadline in the past, so the cells need no timing; `tests::tree_deadline_tests` drives the real
//! sequence (a run past the wall, then the call) through a compiled verb on both executors.
//!
//! Every cell opens with a control: the same call with the wall still ahead is not refused, so a refusal
//! below is the wall's and a later change to the fixture breaks the cell loudly instead of passing
//! vacuously. The refusal is asserted as "not a success" because it may surface as a typed error
//! or as a trap.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::*;
use crate::store::{FsStore, MemStore, Store};
use rest_act::plugin::event::Host as _;
use rest_act::plugin::llm::Host as _;
use rest_act::plugin::object::{Host as _, PropertyValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

fn text(s: &str) -> PropertyValue {
    PropertyValue::Text(s.to_string())
}

fn stores() -> Vec<(&'static str, Arc<dyn Store>, Option<tempfile::TempDir>)> {
    let dir = tempfile::tempdir().unwrap();
    let fs: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    vec![("mem", Arc::new(MemStore::new()), None), ("fs", fs, Some(dir))]
}

fn seed(exec: &WasmtimeExecutor, path: &str, pairs: &[(&str, &str)]) {
    let attrs = pairs.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(v.to_string()))).collect();
    exec.object_put(path, &principal("alice"), attrs, None).unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
}

/// A frame bound to `ws/self`, so the binary writes (which need a bound snapshot) run; every call
/// here targets another object, the foreign-write path.
fn bound_frame(exec: &Arc<WasmtimeExecutor>) -> HostState {
    let mut st = frame(exec, "alice");
    st.data = Some(ObjData {
        object_path: "ws/self".to_string(),
        def_path: "ws/self".to_string(),
        instance_attrs: BTreeMap::new(),
        shared_attrs: BTreeMap::new(),
        shared_loaded: true,
        seen_shared: BTreeMap::new(),
        shared_reads_differ: false,
        wrote_instance: HashSet::new(),
        wrote_shared: HashSet::new(),
        blob_holds: HashMap::new(),
        foreign: BTreeMap::new(),
        pending_create: false,
        ancestry_checked: None,
        inherited: BTreeMap::new(),
        inherited_bytes: 0,
        stored_instance: BTreeMap::new(),
        inherit_checked: HashSet::new(),
        deleted: false,
        closed_paths: std::collections::BTreeSet::new(),
        updated: std::collections::BTreeSet::new(),
        noted: u64::MAX,
        trail: Default::default(),
        swapped: HashSet::new(),
        compared: Default::default(),
        shared_differs: Default::default(),
        row_asked: false,
    });
    st
}

fn member(store: &Arc<dyn Store>, path: &str, key: &str) -> Option<serde_json::Value> {
    store.get_attrs(path).unwrap().get(key).cloned()
}

/// A frame whose wall ended a second ago.
fn past_wall(st: &mut HostState) {
    st.wall.deadline = Instant::now().checked_sub(Duration::from_secs(1));
    assert!(st.wall.expired(), "the fixture's wall must have passed");
}

fn ahead_wall(st: &mut HostState) {
    st.wall.deadline = Some(Instant::now() + Duration::from_secs(60));
    assert!(!st.wall.expired());
}

/// True when the import ended without succeeding: an error value or a trap.
fn refused(r: wasmtime::Result<std::result::Result<(), InvocationError>>) -> bool {
    !matches!(r, Ok(Ok(())))
}

/// True when the import trapped the guest with the wall's timeout, which a guest cannot catch.
fn trapped<T>(r: &wasmtime::Result<std::result::Result<T, InvocationError>>) -> bool {
    matches!(r, Err(e) if e.downcast_ref::<StoreFaultTrap>().is_some_and(|t| matches!(t.0, InvokeError::Timeout)))
}

fn refused_ref(r: &wasmtime::Result<std::result::Result<(), InvocationError>>) -> bool {
    !matches!(r, Ok(Ok(())))
}

/// Run `call` once with the wall ahead (it must land: `landed` sees it) and once with the wall past
/// (it must be refused and leave nothing).
fn cell(
    what: &str,
    seed_paths: &[(&str, &[(&str, &str)])],
    call: impl Fn(&mut HostState, &str) -> wasmtime::Result<std::result::Result<(), InvocationError>>,
    landed: impl Fn(&Arc<dyn Store>, &str) -> bool,
) {
    for (backend, store, _keep) in stores() {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        for (p, pairs) in seed_paths {
            seed(&exec, p, pairs);
        }
        let mut st = bound_frame(&exec);
        ahead_wall(&mut st);
        let r = call(&mut st, "ctl");
        assert!(!refused_ref(&r), "{what} ({backend}): the control call with the wall ahead was refused: {r:?}");
        assert!(landed(&store, "ctl"), "{what} ({backend}): the control call did not land, so the cell proves nothing");

        past_wall(&mut st);
        let r = call(&mut st, "late");
        assert!(trapped(&r), "{what} ({backend}): the refusal must be a trap, got {r:?}");
        assert!(refused(r), "{what} ({backend}): a call started after the wall succeeded");
        assert!(!landed(&store, "late"), "{what} ({backend}): a call started after the wall took effect");
    }
}

#[test]
fn set_at_after_the_wall_writes_nothing() {
    cell(
        "set-at",
        &[("ws/target", &[("k", "old")])],
        |st, key| st.set_at("ws/target".into(), key.into(), text("new")),
        |store, key| member(store, "ws/target", key).is_some(),
    );
}

#[test]
fn set_at_if_after_the_wall_writes_nothing() {
    cell(
        "set-at-if",
        &[("ws/target", &[("k", "old")])],
        |st, key| st.set_at_if("ws/target".into(), key.into(), text("new"), None),
        |store, key| member(store, "ws/target", key).is_some(),
    );
}

#[test]
fn remove_at_after_the_wall_removes_nothing() {
    for (backend, store, _keep) in stores() {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        seed(&exec, "ws/target", &[("a", "1"), ("b", "2")]);
        let mut st = bound_frame(&exec);
        ahead_wall(&mut st);
        st.remove_at("ws/target".into(), "a".into())
            .expect("no trap")
            .expect("the control removal with the wall ahead");
        assert!(
            member(&store, "ws/target", "a").is_none(),
            "remove-at ({backend}): the control did not remove, so the cell proves nothing"
        );

        past_wall(&mut st);
        let r = st.remove_at("ws/target".into(), "b".into());
        assert!(trapped(&r), "remove-at ({backend}): the refusal must be a trap, got {r:?}");
        assert!(refused(r), "remove-at ({backend}): a removal started after the wall succeeded");
        assert!(
            member(&store, "ws/target", "b").is_some(),
            "remove-at ({backend}): a removal started after the wall took effect"
        );
    }
}

#[test]
fn remove_at_if_after_the_wall_removes_nothing() {
    for (backend, store, _keep) in stores() {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        seed(&exec, "ws/target", &[("a", "1"), ("b", "2")]);
        let mut st = bound_frame(&exec);
        ahead_wall(&mut st);
        st.remove_at_if("ws/target".into(), "a".into(), Some(text("1")), None)
            .expect("no trap")
            .expect("the control removal with the wall ahead");
        assert!(
            member(&store, "ws/target", "a").is_none(),
            "remove-at-if ({backend}): the control did not remove, so the cell proves nothing"
        );

        past_wall(&mut st);
        let r = st.remove_at_if("ws/target".into(), "b".into(), Some(text("2")), None);
        assert!(trapped(&r), "remove-at-if ({backend}): the refusal must be a trap, got {r:?}");
        assert!(refused(r), "remove-at-if ({backend}): a removal started after the wall succeeded");
        assert!(
            member(&store, "ws/target", "b").is_some(),
            "remove-at-if ({backend}): a removal started after the wall took effect"
        );
    }
}

#[test]
fn set_bytes_at_after_the_wall_stores_nothing() {
    cell(
        "set-bytes-at",
        &[],
        |st, key| st.set_bytes_at(format!("ws/blob-{key}"), "application/octet-stream".into(), b"payload".to_vec()),
        |store, key| !store.get_attrs(&format!("ws/blob-{key}")).unwrap().is_empty(),
    );
}

#[test]
fn set_subject_at_after_the_wall_writes_nothing() {
    cell(
        "set-subject-at",
        &[("ws/target", &[("k", "old")])],
        |st, key| st.set_subject_at("ws/target".into(), key.into()),
        |store, key| member(store, "ws/target", key).is_some(),
    );
}

/// The publish gets no event on the bus after the wall; the control proves the tap sees one before it.
#[test]
fn publish_after_the_wall_emits_no_event() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    // The topic is stored before the tap opens, so the tap never sees its onCreate.
    seed(&exec, "ws/topic", &[("k", "v")]);
    let mut tap = exec.ctx().event_bus.tap_subscribe();
    let mut st = bound_frame(&exec);
    st.effective.event = true;

    ahead_wall(&mut st);
    st.publish("ws/topic".into(), "ctl".into(), String::new())
        .expect("no trap")
        .expect("the control publish with the wall ahead");
    let ev = tap.try_recv().expect("the control publish reached the bus, so the cell proves something");
    assert_eq!(ev.name, "ctl");

    past_wall(&mut st);
    let r = st.publish("ws/topic".into(), "late".into(), String::new());
    assert!(trapped(&r), "the refusal must be a trap, got {r:?}");
    assert!(refused(r), "a publish started after the wall succeeded");
    assert!(tap.try_recv().is_err(), "a publish started after the wall reached the bus");
}

/// A frame's own wall can pass while the tree's has not, so a compose starts no child then either.
#[test]
fn compose_after_the_wall_starts_no_child() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let mut st = bound_frame(&exec);
    st.effective.compose = true;
    // Control: with the wall ahead the call gets past the wall check (it is refused as undeclared instead).
    ahead_wall(&mut st);
    let e = st.compose_invoke_inner("ws/other:run".into(), Vec::new()).expect_err("an undeclared edge is refused");
    assert_ne!(e.code, "timeout", "the control was refused by the wall");
    assert!(!st.wall.refused());
    past_wall(&mut st);
    let e = st
        .compose_invoke_inner("ws/other:run".into(), Vec::new())
        .expect_err("a compose started after the wall succeeded");
    assert_eq!(e.code, "timeout");
    // The trampoline turns this frame's own refusal into a trap.
    let out = trap_on_own_wall_refusal(&st.wall, Err(e));
    assert!(trapped(&out), "the compose refusal must be a trap, got {out:?}");
}

/// A child's own `timeout` reaches the parent as a value it can catch: only this frame's refusal traps.
#[test]
fn a_childs_own_timeout_stays_a_value_to_its_parent() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let mut st = bound_frame(&exec);
    ahead_wall(&mut st);
    let child_timeout = Err(ie("timeout", "sub-verb wall-clock deadline exceeded".into()));
    let out = trap_on_own_wall_refusal(&st.wall, child_timeout);
    assert!(matches!(&out, Ok(Err(e)) if e.code == "timeout"), "a child's timeout must stay a value, got {out:?}");
    // The same value after this frame was itself refused is the refusal, and traps.
    st.wall.refused.store(true, std::sync::atomic::Ordering::Release);
    let out = trap_on_own_wall_refusal(&st.wall, Err(ie("timeout", "x".into())));
    assert!(trapped(&out), "got {out:?}");
}

/// A model call started after the wall traps the guest and never reaches the provider layer.
#[test]
fn llm_complete_after_the_wall_traps() {
    let req = || rest_act::plugin::llm::CompletionRequest {
        connector: "conn".to_string(),
        system: None,
        messages: vec![rest_act::plugin::llm::Message { role: "user".to_string(), content: "hi".to_string() }],
        model: None,
        max_output_tokens: None,
        temperature: None,
    };
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let mut st = bound_frame(&exec);
    st.effective.llm = true;
    // Control: with the wall ahead the call is not refused for the wall (this host has no egress configured).
    ahead_wall(&mut st);
    let r = st.complete(req());
    assert!(matches!(&r, Ok(Err(e)) if e.code != "timeout"), "the control call was refused by the wall: {r:?}");
    assert!(!st.wall.refused());
    past_wall(&mut st);
    let r = st.complete(req());
    assert!(trapped(&r), "the refusal must be a trap, got {r:?}");
}

/// The bound object's bytes are written through to the blob store at the call, so a bound `set-bytes`
/// is refused after the wall too, and the refusal is remembered so the frame ends as a timeout.
#[test]
fn bound_set_bytes_after_the_wall_stores_no_blob() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let mut st = bound_frame(&exec);
    ahead_wall(&mut st);
    let r = st.set_bytes("application/octet-stream".into(), b"control".to_vec());
    assert!(!refused(r), "the control set-bytes with the wall ahead was refused");
    assert!(!st.wall.refused());
    past_wall(&mut st);
    let r = st.set_bytes("application/octet-stream".into(), b"payload".to_vec());
    assert!(trapped(&r), "the refusal must be a trap, got {r:?}");
    assert!(refused(r), "a bound set-bytes started after the wall succeeded");
    assert!(st.wall.refused(), "the refusal must be remembered so a caught error still ends the frame as a timeout");
}

/// The return check: past its wall a frame's own result, success or guest error, is a timeout whether or
/// not a call was refused; a limit keeps its code.
#[test]
fn a_guest_error_past_the_wall_is_a_timeout() {
    let guest = || Err(InvokeError::Guest { code: "mine".into(), message: "caught".into() });
    let mut wall = WallGuard { deadline: Instant::now().checked_sub(Duration::from_secs(1)), ..Default::default() };

    assert!(
        matches!(settle_at_wall(guest(), &wall), Err(InvokeError::Timeout)),
        "a guest error with no refusal is a timeout"
    );
    wall.refused.store(true, std::sync::atomic::Ordering::Release);
    assert!(
        matches!(settle_at_wall(guest(), &wall), Err(InvokeError::Timeout)),
        "a guest error after a refusal is a timeout"
    );
    assert!(
        matches!(settle_at_wall(Err(InvokeError::OutOfFuel), &wall), Err(InvokeError::OutOfFuel)),
        "a limit keeps its own code"
    );
    assert!(
        matches!(settle_at_wall(Ok(Vec::new()), &wall), Err(InvokeError::Timeout)),
        "a success past the wall is a timeout"
    );

    wall.deadline = Some(Instant::now() + Duration::from_secs(60));
    assert!(
        matches!(settle_at_wall(guest(), &wall), Err(InvokeError::Guest { .. })),
        "inside the wall an error keeps its code"
    );
    assert!(settle_at_wall(Ok(Vec::new()), &wall).is_ok(), "inside the wall a success stays one");
}

// ---- a native frame is judged at its wall like a guest's (restactd#1407) ----------------------------------
//
// A NativeCtx call started after the wall refuses with the code `timeout` (a native handler sees a value, never
// a trap), before any store or bus access.

/// Run `call` on a native context once with the wall ahead (it must land) and once past (it must answer `timeout`
/// and leave nothing).
fn native_cell(
    what: &str,
    seed_paths: &[(&str, &[(&str, &str)])],
    call: impl Fn(&mut NativeCtx, &str) -> std::result::Result<(), InvocationError>,
    landed: impl Fn(&Arc<dyn Store>, &str) -> bool,
) {
    for (backend, store, _keep) in stores() {
        let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
        for (p, pairs) in seed_paths {
            seed(&exec, p, pairs);
        }
        let mut st = bound_frame(&exec);
        ahead_wall(&mut st);
        let mut ctx = NativeCtx::new(st, Vec::new());
        call(&mut ctx, "ctl")
            .unwrap_or_else(|e| panic!("{what} ({backend}): the control call with the wall ahead was refused: {e:?}"));
        assert!(landed(&store, "ctl"), "{what} ({backend}): the control call did not land, so the cell proves nothing");

        let mut st = bound_frame(&exec);
        past_wall(&mut st);
        let mut ctx = NativeCtx::new(st, Vec::new());
        let e = call(&mut ctx, "late").expect_err("a call started after the wall succeeded");
        assert_eq!(e.code, "timeout", "{what} ({backend}): the refusal must be a timeout, got {e:?}");
        assert!(!landed(&store, "late"), "{what} ({backend}): a call started after the wall took effect");
    }
}

#[test]
fn a_native_set_at_after_the_wall_is_a_timeout_and_writes_nothing() {
    native_cell(
        "native set-at",
        &[("ws/target", &[("k", "old")])],
        |ctx, key| ctx.set_at("ws/target", key, "new"),
        |store, key| member(store, "ws/target", key).is_some(),
    );
}

#[test]
fn a_native_set_subject_at_after_the_wall_is_a_timeout_and_writes_nothing() {
    native_cell(
        "native set-subject-at",
        &[("ws/target", &[("k", "old")])],
        |ctx, key| ctx.set_subject_at("ws/target", key),
        |store, key| member(store, "ws/target", key).is_some(),
    );
}

#[test]
fn a_native_remove_at_after_the_wall_is_a_timeout_and_removes_nothing() {
    native_cell(
        "native remove-at",
        &[("ws/target", &[("a", "1"), ("ctl", "1"), ("late", "1")])],
        |ctx, key| ctx.remove_at("ws/target", key),
        |store, key| member(store, "ws/target", key).is_none(),
    );
}

#[test]
fn a_native_publish_after_the_wall_is_a_timeout_and_emits_no_event() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    // The topic is stored before the tap opens, so the tap never sees its onCreate.
    seed(&exec, "ws/topic", &[("k", "v")]);
    let mut tap = exec.ctx().event_bus.tap_subscribe();
    let mut st = bound_frame(&exec);
    st.effective.event = true;
    ahead_wall(&mut st);
    let mut ctx = NativeCtx::new(st, Vec::new());
    ctx.publish("ws/topic", "ctl", "").expect("the control publish with the wall ahead");
    assert_eq!(tap.try_recv().expect("the control publish reached the bus").name, "ctl");

    let mut st = bound_frame(&exec);
    st.effective.event = true;
    past_wall(&mut st);
    let mut ctx = NativeCtx::new(st, Vec::new());
    let e = ctx.publish("ws/topic", "late", "").expect_err("a publish started after the wall succeeded");
    assert_eq!(e.code, "timeout", "the refusal must be a timeout, got {e:?}");
    assert!(tap.try_recv().is_err(), "a publish started after the wall reached the bus");
}

#[test]
fn a_native_compose_after_the_wall_is_a_timeout() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let mut st = bound_frame(&exec);
    st.effective.compose = true;
    ahead_wall(&mut st);
    let mut ctx = NativeCtx::new(st, Vec::new());
    let e = ctx.compose("ws/other:run", Vec::new()).expect_err("an undeclared edge is refused");
    assert_ne!(e.code, "timeout", "the control was refused by the wall");

    let mut st = bound_frame(&exec);
    st.effective.compose = true;
    past_wall(&mut st);
    let mut ctx = NativeCtx::new(st, Vec::new());
    let e = ctx.compose("ws/other:run", Vec::new()).expect_err("a compose started after the wall succeeded");
    assert_eq!(e.code, "timeout", "got {e:?}");
}

#[test]
fn a_native_refusal_leaves_no_probe_flag_on_the_thread() {
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    seed(&exec, "ws/target", &[("k", "old")]);
    let mut st = bound_frame(&exec);
    past_wall(&mut st);
    let mut ctx = NativeCtx::new(st, Vec::new());
    PROBE_TIMED_OUT.with(|c| c.set(false));
    assert_eq!(ctx.set_at("ws/target", "late", "new").expect_err("refused").code, "timeout");
    assert!(!PROBE_TIMED_OUT.with(|c| c.get()), "the refusal left the probe flag set for the next call on this thread");
    assert!(ctx.wall().refused(), "the refusal must latch so a handler error after it still ends as a timeout");
}

/// `block_on` is a host call too: a future the handler starts after the wall is dropped unpolled and the refusal
/// latches (so the frame ends as a timeout); the control with the wall ahead runs its future.
#[test]
fn a_native_block_on_after_the_wall_polls_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"));
    let polled = AtomicBool::new(false);

    let mut st = bound_frame(&exec);
    ahead_wall(&mut st);
    let ctx = NativeCtx::new(st, Vec::new());
    assert_eq!(
        ctx.block_on(async {
            polled.store(true, SeqCst);
            7
        }),
        Some(7),
        "the control future with the wall ahead must run"
    );
    assert!(polled.load(SeqCst));
    assert!(!ctx.wall().refused());

    polled.store(false, SeqCst);
    let mut st = bound_frame(&exec);
    past_wall(&mut st);
    let ctx = NativeCtx::new(st, Vec::new());
    assert_eq!(
        ctx.block_on(async {
            polled.store(true, SeqCst);
            7
        }),
        None,
        "a future started after the wall must not run"
    );
    assert!(!polled.load(SeqCst), "a future started after the wall was polled");
    assert!(ctx.wall().refused(), "the refusal must latch so the frame ends as a timeout");
}
