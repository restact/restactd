//! A native verb's frame is judged at its wall like a guest's (restactd#1407): a handler that returns past
//! its limit answers `timeout` and its buffered writes are dropped, and a host call it starts after the limit is
//! refused. The handlers here are the same shape as the `late/{id}:act` demo native; the black-box legs under
//! process isolation are `host/tests/native_late_success_1407.rs` and `scripts/native-test.sh`.
//!
//! Late cells sleep 1200 ms under a 500 ms wall and controls sleep 0, so the margins are wide. Every cell runs
//! at both consistency levels and pairs with an in-time control so a broken fixture cannot pass vacuously.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::Policy;
use crate::store::MemStore;
use serde_json::{json, Value};
use std::time::Duration;

const WALL_MS: u64 = 500;
static POLLED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static POLLED_IN_FUTURE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const LATE_MS: u64 = 1200;

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).unwrap_or_default();
        let sleep = Duration::from_millis(a["sleep_ms"].as_u64().unwrap_or(0));
        let before = a["when"].as_str() == Some("before");
        let op = a["op"].as_str().unwrap_or("none").to_string();
        let run = |ctx: &mut NativeCtx| -> Result<(), InvocationError> {
            match op.as_str() {
                "set" => ctx.set("title", "v"),
                "set_at" => ctx.set_at("latef/1", "title", "v"),
                "remove_at" => ctx.remove_at("latef/1", "gone"),
                "remove_at_if" => ctx.remove_at_if("latef/1", "gone", Some("here"), None),
                "publish" => ctx.publish("latef/1", "ping", ""),
                "compose" => ctx.compose("late/m:mark", Vec::new()).map(|_| ()),
                // A future the handler starts: polled only when the wall is still ahead, and cut at the wall.
                "block_on" => {
                    POLLED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ctx.block_on(async {
                        POLLED_IN_FUTURE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    })
                    .ok_or_else(|| InvocationError {
                        code: "unavailable".to_string(),
                        message: "block_on refused".to_string(),
                    })
                }
                "block_on_slow" => {
                    ctx.block_on(async { tokio::time::sleep(Duration::from_secs(5)).await }).ok_or_else(|| {
                        InvocationError { code: "unavailable".to_string(), message: "block_on cut".to_string() }
                    })
                }
                _ => Ok(()),
            }
        };
        let mut effect = Ok(());
        if before {
            effect = run(ctx);
        }
        std::thread::sleep(sleep);
        if !before {
            effect = run(ctx);
        }
        if let Err(e) = effect {
            if a["swallow"].as_bool() != Some(true) {
                return Err(e);
            }
        }
        if a["err"].as_bool() == Some(true) {
            let code = a["code"].as_str().unwrap_or("invalid-input").to_string();
            return Err(InvocationError { code, message: "late handler error".to_string() });
        }
        Ok(b"{}".to_vec())
    })
}

fn spec(compose: bool) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous"));
    s.granted_data = true;
    s.granted_event = true;
    s.granted_compose = compose;
    if compose {
        s.allowed_calls.insert("*:mark".to_string());
    }
    s.limits.wall_clock_ms = WALL_MS;
    s
}

fn mark_handler() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("marker", "child")?;
        Ok(b"{}".to_vec())
    })
}

/// What a run left behind.
#[derive(Debug)]
struct Left {
    result: Result<Vec<u8>, InvokeError>,
    title: Option<String>,
    foreign_title: Option<String>,
    gone_present: bool,
    marker: Option<String>,
    pinged: bool,
}

fn text(e: &WasmtimeExecutor, path: &str, key: &str) -> Option<String> {
    e.object_get(path, &alice()).and_then(|a| a.get(key).and_then(|v| v.as_str().map(str::to_string)))
}

fn seeded(atomic: bool) -> Arc<WasmtimeExecutor> {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut e = WasmtimeExecutor::new(store).expect("executor");
    e.set_atomic_invocation(atomic);
    let attrs = |pairs: &[(&str, &str)]| -> crate::store::Attrs {
        pairs.iter().map(|(k, v)| (k.to_string(), Value::from(v.to_string()))).collect()
    };
    for (path, pairs) in [
        ("late/1", vec![("title", "old")]),
        ("late/m", vec![("title", "old")]),
        ("latef/1", vec![("title", "old"), ("gone", "here")]),
    ] {
        e.object_put(path, &alice(), attrs(&pairs), None).unwrap_or_else(|er| panic!("seed {path}: {er:?}"));
    }
    e.register_native_verb("late/{id}:act", spec(true), handler());
    let mut ms = spec(false);
    ms.granted_event = false;
    e.register_native_verb("late/{id}:mark", ms, mark_handler());
    Arc::new(e)
}

fn run(atomic: bool, input: Value) -> Left {
    let e = seeded(atomic);
    let mut tap = e.event_bus().tap_subscribe();
    let result = e.invoke("late/1:act", Some(VerbKind::Action), &alice(), serde_json::to_vec(&input).unwrap());
    let mut pinged = false;
    while let Ok(ev) = tap.try_recv() {
        pinged |= ev.name == "ping";
    }
    Left {
        result,
        title: text(&e, "late/1", "title"),
        foreign_title: text(&e, "latef/1", "title"),
        gone_present: e.object_get("latef/1", &alice()).is_some_and(|a| a.contains_key("gone")),
        marker: text(&e, "late/m", "marker"),
        pinged,
    }
}

fn late(op: &str) -> Value {
    json!({"op": op, "sleep_ms": LATE_MS})
}

fn in_time(op: &str) -> Value {
    json!({"op": op, "sleep_ms": 0})
}

fn timed_out(r: &Result<Vec<u8>, InvokeError>) -> bool {
    matches!(r, Err(InvokeError::Timeout))
}

const LEVELS: [bool; 2] = [false, true];

/// 1: a bound write buffered by a handler that returns past its wall is dropped with the timeout.
#[test]
fn a_late_bound_set_is_a_timeout_and_the_value_is_unchanged() {
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("set"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert_eq!(ctl.title.as_deref(), Some("v"), "control (atomic={atomic}): the in-time write must land");
        let l = run(atomic, late("set"));
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert_eq!(l.title.as_deref(), Some("old"), "atomic={atomic}: a late success committed its buffered write");
    }
}

/// 2: a foreign set-at started after the wall is refused and lands nothing.
#[test]
fn a_late_foreign_set_at_is_a_timeout_and_lands_nothing() {
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("set_at"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert_eq!(ctl.foreign_title.as_deref(), Some("v"), "control (atomic={atomic}): the in-time write must land");
        let l = run(atomic, late("set_at"));
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert_eq!(l.foreign_title.as_deref(), Some("old"), "atomic={atomic}: a write started after the wall landed");
    }
}

/// 3: a remove-at started after the wall is refused and removes nothing.
#[test]
fn a_late_remove_at_is_a_timeout_and_removes_nothing() {
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("remove_at"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert!(!ctl.gone_present, "control (atomic={atomic}): the in-time removal must land");
        let l = run(atomic, late("remove_at"));
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert!(l.gone_present, "atomic={atomic}: a removal started after the wall took effect");
    }
}

/// 3b: a remove-at-if started after the wall is refused and removes nothing. The atomic level refuses the call
/// itself, so only the conditional level has a cell.
#[test]
fn a_late_remove_at_if_is_a_timeout_and_removes_nothing() {
    let ctl = run(false, in_time("remove_at_if"));
    assert!(ctl.result.is_ok(), "control: {:?}", ctl.result);
    assert!(!ctl.gone_present, "control: the in-time removal must land");
    let l = run(false, late("remove_at_if"));
    assert!(timed_out(&l.result), "want a timeout, got {:?}", l.result);
    assert!(l.gone_present, "a removal started after the wall took effect");
}

/// 4: a publish started after the wall reaches no bus.
#[test]
fn a_late_publish_is_a_timeout_and_emits_no_event() {
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("publish"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert!(ctl.pinged, "control (atomic={atomic}): the in-time publish must reach the bus");
        let l = run(atomic, late("publish"));
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert!(!l.pinged, "atomic={atomic}: a publish started after the wall reached the bus");
    }
}

/// 5: a compose started after the wall runs no child; the handler swallowing the refusal still ends as a timeout.
#[test]
fn a_late_compose_whose_timeout_is_swallowed_is_still_a_timeout() {
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("compose"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert_eq!(ctl.marker.as_deref(), Some("child"), "control (atomic={atomic}): the in-time child must run");
        let mut input = late("compose");
        input["swallow"] = json!(true);
        let l = run(atomic, input);
        assert!(l.marker.is_none(), "atomic={atomic}: a child started after the wall ran");
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
    }
}

/// 6: a handler that catches the refusal of a late set-at and returns Ok still ends as a timeout.
#[test]
fn a_swallowed_refusal_still_ends_as_a_timeout() {
    for atomic in LEVELS {
        let mut input = late("set_at");
        input["swallow"] = json!(true);
        let l = run(atomic, input);
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert_eq!(l.foreign_title.as_deref(), Some("old"), "atomic={atomic}: a write started after the wall landed");
    }
}

/// 8: a handler that returns an error past its wall, with no refusal, is a timeout and its buffered write is dropped:
/// a late result is discarded whatever it is.
#[test]
fn a_late_handler_error_is_a_timeout() {
    for atomic in LEVELS {
        let mut ctl = in_time("set");
        ctl["err"] = json!(true);
        let c = run(atomic, ctl);
        assert!(
            matches!(&c.result, Err(InvokeError::Guest { code, .. }) if code == "invalid-input"),
            "control (atomic={atomic}): an in-time error keeps its code, got {:?}",
            c.result
        );
        let mut input = late("set");
        input["err"] = json!(true);
        let l = run(atomic, input);
        assert!(timed_out(&l.result), "atomic={atomic}: a late error must be a timeout, got {:?}", l.result);
        assert_eq!(l.title.as_deref(), Some("old"), "atomic={atomic}: a late error committed its buffered write");
    }
}

/// 8b: a code the host tracks (`quota`) that a handler returns past its wall is a timeout, not a quota refusal: the
/// wall verdict runs before the attested-code gate. The same return in time shows the code the late cell must not keep.
#[test]
fn a_late_forged_quota_is_a_timeout() {
    for atomic in LEVELS {
        let mut ctl = in_time("set");
        ctl["err"] = json!(true);
        ctl["code"] = json!("quota");
        let c = run(atomic, ctl);
        assert!(
            matches!(&c.result, Err(InvokeError::Guest { code, message }) if code == "invalid-input" && message.contains("quota")),
            "control (atomic={atomic}): an in-time forged quota is refused by the attested-code gate, got {:?}",
            c.result
        );
        let mut input = late("set");
        input["err"] = json!(true);
        input["code"] = json!("quota");
        let l = run(atomic, input);
        assert!(timed_out(&l.result), "atomic={atomic}: a late forged quota must be a timeout, got {:?}", l.result);
        assert_eq!(
            l.title.as_deref(),
            Some("old"),
            "atomic={atomic}: a late forged quota committed its buffered write"
        );
    }
}

/// 9: a foreign set-at made inside the wall before a late return: the call already ran, so it lands at the
/// conditional level and is dropped with the buffer at atomic-invocation; the answer is a timeout at both.
#[test]
fn an_in_time_foreign_write_before_a_late_return_follows_the_consistency_level() {
    for atomic in LEVELS {
        let l = run(atomic, json!({"op": "set_at", "when": "before", "sleep_ms": LATE_MS}));
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        let want = if atomic { "old" } else { "v" };
        assert_eq!(l.foreign_title.as_deref(), Some(want), "atomic={atomic}: the foreign write's fate is the level's");
    }
}

/// A wasm root (deployed under the 500 ms wall) composes the native child `wl/{id}:d`, which sleeps `child_ms`, then writes
/// `wf/title` and returns Ok. Returns the root's result and `wf/title` afterwards.
fn wasm_root_native_child(
    atomic: bool,
    child_ms: u64,
) -> (Result<Vec<u8>, InvokeError>, Option<String>, Option<String>) {
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut e = WasmtimeExecutor::new(store).expect("executor");
    e.set_atomic_invocation(atomic);
    let seed: crate::store::Attrs = [("title".to_string(), Value::from("old"))].into_iter().collect();
    e.object_put("wf", &alice(), seed.clone(), None).unwrap();
    e.object_put("wl/1", &alice(), seed, None).unwrap();
    let child: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        // The bound write is buffered before the sleep; the late foreign write is refused, so nothing persists.
        ctx.set("title", "bound")?;
        std::thread::sleep(Duration::from_millis(child_ms));
        ctx.set_at("wf", "title", "v")?;
        Ok(b"{}".to_vec())
    });
    let mut s = spec(false);
    s.granted_event = false;
    s.limits.wall_clock_ms = 20_000;
    e.register_native_verb("wl/{id}:d", s, child);
    let o = DeployOptions {
        grant_data: true,
        limits: Limits { wall_clock_ms: WALL_MS, ..Limits::default() },
        grant_compose: true,
        allowed_calls: ["wl/1:d".to_string()].into_iter().collect(),
        ..crate::tests::wasi_wall_tests::wait_opts()
    };
    let root = crate::tests::tree_deadline_tests::chain_component(5, 1, Some("wl/1:d"), true);
    e.deploy("wl:r", &root, o).expect("deploy root");
    let r = e.invoke("wl:r", Some(VerbKind::Action), &alice(), Vec::new());
    (r, text(&e, "wf", "title"), text(&e, "wl/1", "title"))
}

/// 10: a wasm root composes a native child that writes and returns past the tree deadline: the root is a timeout
/// and neither its foreign write nor the bound write it buffered before sleeping is present.
#[test]
fn a_native_child_returning_past_the_tree_deadline_commits_nothing() {
    for atomic in LEVELS {
        let (r, title, bound) = wasm_root_native_child(atomic, 0);
        assert!(r.is_ok(), "control (atomic={atomic}): an in-time native child must answer Ok, got {r:?}");
        assert_eq!(title.as_deref(), Some("v"), "control (atomic={atomic}): the in-time child write must land");
        assert_eq!(bound.as_deref(), Some("bound"), "control (atomic={atomic}): the in-time bound write must land");
        let (r, title, bound) = wasm_root_native_child(atomic, LATE_MS);
        assert!(timed_out(&r), "atomic={atomic}: want a timeout, got {r:?}");
        assert_eq!(
            title.as_deref(),
            Some("old"),
            "atomic={atomic}: a native child past the tree deadline committed its write"
        );
        assert_eq!(
            bound.as_deref(),
            Some("old"),
            "atomic={atomic}: a native child past the tree deadline committed its bound write"
        );
    }
}

/// 11: a future a handler starts after the wall is never polled and ends the frame as a timeout; one started in
/// time runs, and one still running at the wall is cut there.
#[test]
fn block_on_is_bounded_by_the_wall() {
    use std::sync::atomic::Ordering::SeqCst;
    for atomic in LEVELS {
        let ctl = run(atomic, in_time("block_on"));
        assert!(ctl.result.is_ok(), "control (atomic={atomic}): {:?}", ctl.result);
        assert_eq!(POLLED_IN_FUTURE.load(SeqCst), 1, "control (atomic={atomic}): an in-time future must run");
        POLLED_IN_FUTURE.store(0, SeqCst);

        let mut input = late("block_on");
        input["swallow"] = json!(true);
        let l = run(atomic, input);
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert_eq!(POLLED_IN_FUTURE.load(SeqCst), 0, "atomic={atomic}: a future started after the wall was polled");
        assert!(POLLED.load(SeqCst) >= 2, "the handler must have reached block_on");
        POLLED.store(0, SeqCst);

        let t = std::time::Instant::now();
        let l = run(atomic, in_time("block_on_slow"));
        assert!(
            timed_out(&l.result),
            "atomic={atomic}: a future cut at the wall must end as a timeout, got {:?}",
            l.result
        );
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "atomic={atomic}: the future ran past its wall ({:?})",
            t.elapsed()
        );
    }
}

/// 12: a handler that swallows a refusal and then returns its own error still answers a timeout, never its own code.
#[test]
fn a_handler_error_after_a_swallowed_refusal_is_a_timeout() {
    for atomic in LEVELS {
        let mut input = late("set_at");
        input["swallow"] = json!(true);
        input["err"] = json!(true);
        let l = run(atomic, input);
        assert!(timed_out(&l.result), "atomic={atomic}: want a timeout, got {:?}", l.result);
        assert_eq!(l.foreign_title.as_deref(), Some("old"), "atomic={atomic}: a write started after the wall landed");
    }
}
