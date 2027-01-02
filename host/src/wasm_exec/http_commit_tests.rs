//! The commit predicate for HTTP-shaped verbs (ADR-0161 D7, D9, D10): a status of 400 or more is an error
//! return, so the frame's writes, its hooks and its buffered events are discarded, at every consistency
//! level and whatever the level's own commit strategy is.
//!
//! The guest is `examples/http-probe-gated`. Besides the ops `http_response_tests` lists, these cells use:
//!
//! * `{"op":"publish","topic":..,"name":..,"data":<string, default "">}` calls `event.publish`,
//!   and `{"op":"publish-ephemeral",..}`, with the same members, `event.publish-ephemeral`.
//! * `{"op":"set-at-if","path":..,"value":<string>,"expected":<string, absent = none>}` calls
//!   `object.set-at-if(path, "value", text(value), expected)`.
//! * `{"op":"remove","name":..}` and `{"op":"remove-at","path":..,"name":..}` call `object.remove` and
//!   `object.remove-at`.
//! * `{"op":"remove-at-if",..}` calls `object.remove-at-if`, on the bound object when `path` is absent.
//! * `{"op":"update-at",..}` and `{"op":"update-at-if",..}` call `object.update-at` and
//!   `object.update-at-if`, on the bound object when `path` is absent.
//!
//! A failing call appends `ERR:<code>:<message>;` to the body and the script goes on, as for the other ops.
//!
//! Levels. The host has two commit strategies: `atomic-invocation`, and the per-key path both `conditional`
//! and `eventual` run (an unrecognised `RESTACT_CONSISTENCY` falls back to `conditional`). Each cell runs the
//! three names so a later `eventual` path of its own is held to the same rule.
//!
//! A mid-frame observation parks the frame in a native function (the gate) that a composed call reaches, and
//! reads from the test thread while it waits; a frame that never reaches the gate fails the test with its own
//! result instead of hanging it.
//!
//! The fixtures are installed straight into the registry and the pre-instantiation cache, as
//! `http_response_tests` does: deploy refuses the `request` and `response` imports until the handler
//! feature is on.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::gated_probe_bytes;
use super::*;
use crate::http_verb::frame::HttpOutcome;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::{HttpDecl, Redirects};
use crate::policy::Policy;
use crate::store::{Attrs, MemStore};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

const SHA: &str = "http-commit-test:probe";

static NEXT: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

/// The three levels a cell runs at, with the executor flag each maps to.
fn levels() -> [(&'static str, bool); 3] {
    [("eventual", false), ("conditional", false), ("atomic-invocation", true)]
}

/// An executor over `store` with the probe compiled and cached under one sha every verb below shares.
pub(crate) fn rig_on(store: Arc<dyn crate::store::Store>, atomic: bool) -> Arc<WasmtimeExecutor> {
    let mut e = WasmtimeExecutor::new(store).expect("executor");
    e.set_atomic_invocation(atomic);
    let (component, _census) = crate::compile_cache::load_component(None, &e.ctx.engine, &gated_probe_bytes())
        .expect("the probe is a component");
    let ip = e.ctx.linker.instantiate_pre(&component).expect("the host defines every import the probe uses");
    let pre: VerbPre =
        Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the probe implements the verb world"));
    e.ctx.pre_cache.lock_safe().insert(SHA, pre, 0, &super::pre_cache::Key::Host);
    Arc::new(e)
}

fn rig(atomic: bool) -> Arc<WasmtimeExecutor> {
    rig_on(Arc::new(MemStore::new()), atomic)
}

fn decl() -> HttpDecl {
    HttpDecl {
        request_query: Vec::new(),
        request_query_any: false,
        request_headers: Vec::new(),
        produces: Vec::new(),
        redirects: Redirects::None,
        verify: None,
    }
}

// A cell parks a frame at the gate while it does other work; a wall the hold can pass ends the frame as Timeout
// on a loaded runner, so the cells' own wall is far above any hold.
const WALL_MS: u64 = 60_000;

/// Register the probe as `object:verb`, owned by alice, with the data, compose and event capabilities and an
/// edge to each of `calls`. `http` is the deployment's declaration; `None` is a verb that is not an HTTP verb.
fn put(e: &WasmtimeExecutor, object: &str, verb: &str, kind: VerbKind, http: Option<HttpDecl>, calls: &[&str]) {
    put_declaring(e, object, verb, kind, http, calls, vec![]);
}

fn put_declaring(
    e: &WasmtimeExecutor,
    object: &str,
    verb: &str,
    kind: VerbKind,
    http: Option<HttpDecl>,
    calls: &[&str],
    data_properties: Vec<crate::policy::PropertyDef>,
) {
    e.ctx.registry.insert(
        object,
        verb,
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            sha256: SHA.to_string(),
            kind,
            limits: Limits { wall_clock_ms: WALL_MS, ..Limits::default() },
            imports: [
                "rest-act:plugin/request@0.1.0",
                "rest-act:plugin/response@0.1.0",
                "rest-act:plugin/object@0.1.0",
                "rest-act:plugin/compose@0.1.0",
                "rest-act:plugin/event@0.1.0",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            allowed_calls: calls.iter().map(|s| s.to_string()).collect(),
            // What a deploy records: every edge of an action caller whose target is not a deployed function is an action call.
            action_calls: if kind == VerbKind::Action {
                calls.iter().map(|s| s.to_string()).collect()
            } else {
                Default::default()
            },
            policy: Policy::owner_only("alice"),
            granted_compose: true,
            granted_data: true,
            granted_event: true,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            http,
            schemas: Default::default(),
            data_properties: data_properties.into_iter().map(Arc::new).collect(),
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        },
    );
}

/// Store `path` as alice's, with `value` as its `value` property when given.
fn seed(e: &WasmtimeExecutor, path: &str, value: Option<&str>) {
    let mut a = Attrs::new();
    if let Some(v) = value {
        a.insert("value".into(), json!(v));
    }
    e.object_put(path, &who("alice"), a, None).unwrap_or_else(|er| panic!("seed {path}: {er:?}"));
}

fn value_of(e: &WasmtimeExecutor, path: &str) -> Option<String> {
    e.ctx.store.get_attrs(path).unwrap_or_default().get("value").and_then(|v| v.as_str().map(str::to_string))
}

/// A guest that, when run, writes `m = "1"` on `marker`: a hook that records that it fired. It imports
/// only `object`, so a real deploy accepts it.
pub(crate) fn hook_guest(marker: &str) -> Vec<u8> {
    assert!(marker.len() <= 16, "the fixture's path slot is 16 bytes");
    let src = format!(
        r#"(component
  (import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (type $pv0 (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv (eq $pv0)))
    (export "set-at" (func (param "path" string) (param "name" string) (param "value" $pv) (result (result (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096))
  (core instance $mi (instantiate $mem))
  (alias export $obj "set-at" (func $setat))
  (core func $setat_l (canon lower (func $setat) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $o (export "set-at" (func $setat_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "o" "set-at" (func $setat (param i32 i32 i32 i32 i32 i32 i32 i32)))
    (data (i32.const 128) "{marker}")
    (data (i32.const 144) "m")
    (data (i32.const 164) "1")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $setat (i32.const 128) (i32.const {len}) (i32.const 144) (i32.const 1) (i32.const 0) (i32.const 164) (i32.const 1) (i32.const 96))
      (i32.store (i32.const 0) (i32.const 0))
      (i32.store (i32.const 4) (i32.const 176))
      (i32.store (i32.const 8) (i32.const 0))
      (i32.const 0)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "o" (instance $o))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#,
        len = marker.len()
    );
    wat::parse_str(&src).expect("fixture is valid WAT")
}

/// An `onChange` hook on `object` that records that it fired on `marker`.
fn hook(e: &WasmtimeExecutor, object: &str, marker: &str) {
    hook_on(e, object, "onChange", marker);
}

fn hook_on(e: &WasmtimeExecutor, object: &str, verb: &str, marker: &str) {
    let (component, _census) =
        crate::compile_cache::load_component(None, &e.ctx.engine, &hook_guest(marker)).expect("hook compiles");
    let ip = e.ctx.linker.instantiate_pre(&component).expect("the host defines the hook's import");
    let pre: VerbPre = Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("world"));
    let sha = format!("http-commit-test:{verb}:{object}");
    e.ctx.pre_cache.lock_safe().insert(&sha, pre, 0, &super::pre_cache::Key::Host);
    e.ctx.registry.insert(
        object,
        verb,
        DeployedVerb {
            call_owners: Default::default(),
            declared: Default::default(),
            owner_authored: false,
            code_writer: crate::registry::CodeWriter::NotOwner,
            anonymous_code: false,
            sha256: sha,
            kind: VerbKind::Action,
            limits: Limits::default(),
            imports: vec!["rest-act:plugin/object@0.1.0".to_string()],
            allowed_calls: Default::default(),
            action_calls: Default::default(),
            policy: Policy::owner_only("alice"),
            granted_compose: false,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            source_media_type: "application/wasm".into(),
            source_sha256: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            http: None,
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            invoker_via: Vec::new(),
            elevated: None,
            paused: false,
            code_fault: None,
            native: None,
        },
    );
}

/// What every cell observes. Equal before and after a discarded call.
#[derive(Debug, PartialEq, Clone)]
struct Seen {
    bound: Option<String>,
    foreign: Option<String>,
    bound_hook_fired: bool,
    foreign_hook_fired: bool,
    topic_events: Vec<String>,
    bound_events: Vec<String>,
    foreign_events: Vec<String>,
}

/// One world per cell: a bound object and a foreign one (both holding `v0`), an event topic, a hook on each
/// object, and the HTTP action `<tag>/main:run` bound to the first.
struct W {
    route: String,
    bound: String,
    foreign: String,
    topic: String,
    mark_bound: String,
    mark_foreign: String,
}

fn names(e: &WasmtimeExecutor, topic: &str) -> Vec<String> {
    e.event_bus().subscribe(topic, 0).0.into_iter().map(|ev| ev.name).collect()
}

fn fired(e: &WasmtimeExecutor, marker: &str) -> bool {
    !e.ctx.store.get_attrs(marker).unwrap_or_default().is_empty()
}

fn seen(e: &WasmtimeExecutor, w: &W) -> Seen {
    Seen {
        bound: value_of(e, &w.bound),
        foreign: value_of(e, &w.foreign),
        bound_hook_fired: fired(e, &w.mark_bound),
        foreign_hook_fired: fired(e, &w.mark_foreign),
        topic_events: names(e, &w.topic),
        bound_events: names(e, &w.bound),
        foreign_events: names(e, &w.foreign),
    }
}

/// `http`: the verb is an HTTP action (`true`) or a plain one. `calls` are the edges it declares.
fn world_with(e: &WasmtimeExecutor, http: bool, calls: &[&str]) -> W {
    let t = format!("w{}", NEXT.fetch_add(1, Ordering::SeqCst));
    let w = W {
        route: format!("{t}/main:run"),
        bound: format!("{t}/main"),
        foreign: format!("{t}/fx"),
        topic: format!("{t}/ev"),
        mark_bound: format!("{t}/mb"),
        mark_foreign: format!("{t}/mf"),
    };
    seed(e, &w.bound, Some("v0"));
    seed(e, &w.foreign, Some("v0"));
    seed(e, &w.topic, None);
    put(e, &w.bound, "run", VerbKind::Action, http.then(decl), calls);
    hook(e, &w.bound, &w.mark_bound);
    hook(e, &w.foreign, &w.mark_foreign);
    w
}

fn world(e: &WasmtimeExecutor) -> W {
    world_with(e, true, &[])
}

fn status(v: u16) -> Value {
    json!({"op": "set-status", "value": v})
}
fn body(v: &str) -> Value {
    json!({"op": "body", "value": v})
}
fn set(v: &str) -> Value {
    json!({"op": "set", "value": v})
}
fn set_at(path: &str, v: &str) -> Value {
    json!({"op": "set-at", "path": path, "value": v})
}
fn publish(topic: &str, name: &str) -> Value {
    json!({"op": "publish", "topic": topic, "name": name})
}
fn publish_ephemeral(topic: &str, name: &str) -> Value {
    json!({"op": "publish-ephemeral", "topic": topic, "name": name})
}
fn set_at_if(path: &str, v: &str, expected: Option<&str>) -> Value {
    match expected {
        Some(x) => json!({"op": "set-at-if", "path": path, "value": v, "expected": x}),
        None => json!({"op": "set-at-if", "path": path, "value": v}),
    }
}
fn remove(name: &str) -> Value {
    json!({"op": "remove", "name": name})
}
fn remove_at(path: &str, name: &str) -> Value {
    json!({"op": "remove-at", "path": path, "name": name})
}
fn compose(route: &str, input: &str) -> Value {
    json!({"op": "compose", "route": route, "input": input})
}

/// The bound write, the foreign write and the event, then `code` when given, and a body.
fn writes(w: &W, code: Option<u16>) -> Vec<Value> {
    let mut v = vec![set("v1"), set_at(&w.foreign, "v2"), publish(&w.topic, "note")];
    v.extend(code.map(status));
    v.push(body("done"));
    v
}

fn run_http(e: &WasmtimeExecutor, route: &str, ops: &[Value]) -> Result<HttpOutcome, InvokeError> {
    e.invoke_http(route, None, &who("alice"), serde_json::to_vec(ops).unwrap(), entry("POST"))
}

fn run_plain(e: &WasmtimeExecutor, route: &str, ops: &[Value]) -> Result<Vec<u8>, InvokeError> {
    e.invoke(route, None, &who("alice"), serde_json::to_vec(ops).unwrap())
}

fn ok(r: Result<HttpOutcome, InvokeError>) -> HttpOutcome {
    r.unwrap_or_else(|e| panic!("expected an outcome, got {e:?}"))
}

fn text(o: &HttpOutcome) -> String {
    String::from_utf8_lossy(&o.body).to_string()
}

// ---- parking a frame mid-run -----------------------------------------------------------------------

/// A native function that, when a frame calls it, reports that it was reached and waits to be released.
struct Gate {
    reached: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn native(e: &WasmtimeExecutor, route: &str, kind: VerbKind, h: NativeHandler) {
    let (object, _) = split_route(route);
    seed(e, object, None);
    let mut spec = NativeVerbSpec::new(kind, Policy::owner_only("alice"));
    spec.granted_event = true;
    e.register_native_verb(route, spec, h);
}

fn gate(e: &WasmtimeExecutor, route: &str) -> Gate {
    let (reached_tx, reached) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    let (reached_tx, release_rx) = (std::sync::Mutex::new(reached_tx), std::sync::Mutex::new(release_rx));
    let (object, _) = split_route(route);
    seed(e, object, None);
    let mut spec = NativeVerbSpec::new(VerbKind::Function, Policy::owner_only("alice"));
    spec.limits.wall_clock_ms = WALL_MS;
    e.register_native_verb(
        route,
        spec,
        Arc::new(move |_ctx: &mut NativeCtx| {
            reached_tx.lock().unwrap().send(()).ok();
            // A released or abandoned gate both end the wait; the 20 s bound keeps a broken test from hanging.
            release_rx.lock().unwrap().recv_timeout(Duration::from_secs(20)).ok();
            Ok(b"gate".to_vec())
        }),
    );
    Gate { reached, release }
}

/// Run `call` on its own thread, wait until it is parked in `g`, run `during` here, release it, and return what
/// the call returned. A call that never reaches the gate fails the test with its own result.
fn parked<T: Send + 'static>(
    e: &Arc<WasmtimeExecutor>,
    g: &Gate,
    call: impl FnOnce(&WasmtimeExecutor) -> T + Send + 'static,
    during: impl FnOnce(),
) -> T {
    let e2 = e.clone();
    let h = std::thread::spawn(move || call(&e2));
    if g.reached.recv_timeout(Duration::from_secs(15)).is_err() {
        g.release.send(()).ok();
        let finished = h.join().map(|_| "returned without reaching the gate").unwrap_or("panicked");
        panic!("the frame never reached the gate (it {finished}): its script did not run to the compose call");
    }
    during();
    g.release.send(()).ok();
    h.join().expect("the frame thread")
}

// ---- the fixture itself ----------------------------------------------------------------------------

/// Control for every cell: the probe has the ops these cells use. A plain verb at the per-key level runs each
/// and none is refused, so a red cell below is the commit predicate's gap and not a missing op.
#[test]
fn the_probe_has_the_ops_the_commit_cells_use() {
    let e = rig(false);
    let w = world_with(&e, false, &[]);
    seed(&e, &format!("{}-b", w.foreign), Some("keep"));
    let ops = vec![
        publish(&w.topic, "note"),
        set_at_if(&w.foreign, "v3", Some("v0")),
        remove_at(&format!("{}-b", w.foreign), "value"),
        remove("value"),
        body("done"),
    ];
    let out =
        String::from_utf8(run_plain(&e, &w.route, &ops).unwrap_or_else(|er| panic!("a probe op is missing: {er:?}")))
            .unwrap();
    assert_eq!(out, "done", "no op failed: {out}");
    assert!(names(&e, &w.topic).contains(&"note".to_string()), "publish published");
    assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v3"), "set-at-if compared and wrote at the per-key level");
    assert_eq!(value_of(&e, &format!("{}-b", w.foreign)), None, "remove-at removed");
    assert_eq!(value_of(&e, &w.bound), None, "remove removed");
}

// ---- the commit predicate ----------------------------------------------------------------------------

/// A verb that sets a bound property and a foreign `set-at`, publishes an event, and answers 409: neither write
/// is visible afterwards, no hook fired, no event is on the bus, and the body is still served.
/// Kills: a per-key path that commits the foreign write at the call, a commit that ignores the status, events
/// published at the call, hooks fired for a discarded write.
#[test]
fn a_409_discards_the_writes_the_hooks_and_the_events_at_every_level() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let before = seen(&e, &w);
        let o = ok(run_http(&e, &w.route, &writes(&w, Some(409))));
        assert_eq!(o.status, 409, "[{level}]");
        assert_eq!(o.body, b"done", "[{level}] the verb's body is still served");
        let after = seen(&e, &w);
        assert_eq!(after.bound.as_deref(), Some("v0"), "[{level}] the bound write was discarded: {after:?}");
        assert_eq!(after.foreign.as_deref(), Some("v0"), "[{level}] the foreign write was discarded: {after:?}");
        assert!(
            !after.bound_hook_fired && !after.foreign_hook_fired,
            "[{level}] no hook fired for a discarded write: {after:?}"
        );
        assert!(
            !after.topic_events.contains(&"note".to_string()),
            "[{level}] the buffered event was dropped: {after:?}"
        );
        assert_eq!(after, before, "[{level}] nothing observable changed: {after:?}");
    }
}

/// The control for the cell above: the same script answering 201 persists both writes, fires both hooks and
/// publishes the event, and the event comes after the commit's own lifecycle events.
/// Kills: a predicate that discards everything; events published before the commit.
#[test]
fn a_201_persists_both_writes_fires_the_hooks_and_publishes_the_event_after_the_commit() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let o = ok(run_http(&e, &w.route, &writes(&w, Some(201))));
        assert_eq!((o.status, o.body.as_slice()), (201, &b"done"[..]), "[{level}]");
        let s = seen(&e, &w);
        assert_eq!(s.bound.as_deref(), Some("v1"), "[{level}] {s:?}");
        assert_eq!(s.foreign.as_deref(), Some("v2"), "[{level}] {s:?}");
        assert!(s.bound_hook_fired && s.foreign_hook_fired, "[{level}] both hooks fired after the commit: {s:?}");
        assert_eq!(
            s.topic_events.iter().filter(|n| *n == "note").count(),
            1,
            "[{level}] the event was published once: {s:?}"
        );
        let seq_of = |topic: &str, name: &str| {
            e.event_bus().subscribe(topic, 0).0.into_iter().filter(|ev| ev.name == name).map(|ev| ev.seq).max()
        };
        let note = seq_of(&w.topic, "note").expect("the verb's event");
        let bound_change = seq_of(&w.bound, "onChange").expect("the bound write's lifecycle event");
        let foreign_change = seq_of(&w.foreign, "onChange").expect("the foreign write's lifecycle event");
        assert!(
            note > bound_change && note > foreign_change,
            "[{level}] the verb's event is published after the commit ({note} vs {bound_change}, {foreign_change})"
        );
    }
}

/// 400 is the first status that discards; 399 and every admitted status below it commit. Each case in its own
/// world on one executor.
/// Kills: a predicate on `>= 500`, or on `> 400`.
#[test]
fn the_commit_predicate_turns_on_a_status_of_400() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for code in [400u16, 404, 409, 422] {
            let w = world(&e);
            let o = ok(run_http(&e, &w.route, &writes(&w, Some(code))));
            assert_eq!(o.status, code, "[{level}]");
            let s = seen(&e, &w);
            assert_eq!(
                (s.bound.as_deref(), s.foreign.as_deref()),
                (Some("v0"), Some("v0")),
                "[{level}] {code} discards: {s:?}"
            );
            assert!(!s.topic_events.contains(&"note".to_string()), "[{level}] {code} drops the event: {s:?}");
        }
        for code in [200u16, 201, 202] {
            let w = world(&e);
            let o = ok(run_http(&e, &w.route, &writes(&w, Some(code))));
            assert_eq!(o.status, code, "[{level}]");
            let s = seen(&e, &w);
            assert_eq!(
                (s.bound.as_deref(), s.foreign.as_deref()),
                (Some("v1"), Some("v2")),
                "[{level}] {code} commits: {s:?}"
            );
            assert!(s.topic_events.contains(&"note".to_string()), "[{level}] {code} publishes the event: {s:?}");
        }
        // No status set at all is a 200.
        let w = world(&e);
        ok(run_http(&e, &w.route, &writes(&w, None)));
        assert_eq!(seen(&e, &w).foreign.as_deref(), Some("v2"), "[{level}] an unset status commits");
    }
}

/// A trap and a returned `invocation-error` discard an HTTP frame's writes and events too, at every level.
/// Kills: a per-key path whose foreign write has already committed when the frame fails.
#[test]
fn a_trap_or_an_error_return_discards_an_http_frames_writes_and_events_at_every_level() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for (what, tail) in [
            ("trap", json!({"op": "trap"})),
            ("error", json!({"op": "fail", "code": "invalid-input", "message": "no"})),
        ] {
            let w = world(&e);
            let before = seen(&e, &w);
            let mut ops = writes(&w, Some(201));
            ops.push(tail);
            let r = run_http(&e, &w.route, &ops);
            assert!(r.is_err(), "[{level}] {what}: the frame failed: {r:?}");
            assert_eq!(seen(&e, &w), before, "[{level}] {what}: nothing observable changed");
        }
    }
}

/// A buffered event is checked at the call: a refused one is reported to the verb at once, is never buffered,
/// and the valid ones around it still go out after the commit, in call order.
/// Kills: validation deferred to the commit; a buffer that reorders.
#[test]
fn an_event_is_checked_at_the_call_and_the_buffer_keeps_call_order() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let ops = vec![
            publish(&w.topic, "first"),
            publish(&w.topic, "gap"),
            publish(&w.topic, "second"),
            status(201),
            body("ok"),
        ];
        let o = ok(run_http(&e, &w.route, &ops));
        assert!(
            text(&o).contains("ERR:forbidden"),
            "[{level}] the reserved name was refused at the call: {}",
            text(&o)
        );
        let got: Vec<String> =
            names(&e, &w.topic).into_iter().filter(|n| n == "first" || n == "second" || n == "gap").collect();
        assert_eq!(
            got,
            ["first", "second"],
            "[{level}] the refused event never reached the bus; the others kept their order"
        );
    }
}

// ---- no visibility before the frame returns ------------------------------------------------------------

/// A foreign write by an HTTP frame is not visible to a concurrent reader before the frame returns, at every
/// level, and neither is its event or its hook; after it returns 201 all three are. The frame is parked in the
/// gate between its writes and its return.
/// Kills: a per-key foreign write that commits at the call.
#[test]
fn a_foreign_write_of_an_http_frame_is_not_visible_to_a_concurrent_reader_before_it_returns() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world_with(&e, true, &["gate/x:wait"]);
        let g = gate(&e, "gate/x:wait");
        let mut ops = writes(&w, Some(201));
        ops.insert(3, compose("gate/x:wait", ""));
        let route = w.route.clone();
        let (e_reader, w_reader) = (e.clone(), &w);
        let mid = parked_read(&e, &g, move |e| run_http(e, &route, &ops), || seen(&e_reader, w_reader));
        let (mid, out) = mid;
        assert_eq!(
            mid.foreign.as_deref(),
            Some("v0"),
            "[{level}] the foreign write is not visible before the frame returns: {mid:?}"
        );
        assert_eq!(mid.bound.as_deref(), Some("v0"), "[{level}] nor the bound one: {mid:?}");
        assert!(!mid.topic_events.contains(&"note".to_string()), "[{level}] nor the event: {mid:?}");
        assert!(!mid.foreign_hook_fired && !mid.bound_hook_fired, "[{level}] nor a hook: {mid:?}");
        assert_eq!(ok(out).status, 201, "[{level}]");
        let end = seen(&e, &w);
        assert_eq!(
            (end.bound.as_deref(), end.foreign.as_deref()),
            (Some("v1"), Some("v2")),
            "[{level}] after it returns, both are: {end:?}"
        );
        assert!(
            end.topic_events.contains(&"note".to_string()) && end.foreign_hook_fired,
            "[{level}] and so are the event and the hook: {end:?}"
        );
    }
}

/// [`parked`] where `during` returns a value.
fn parked_read<T: Send + 'static, R>(
    e: &Arc<WasmtimeExecutor>,
    g: &Gate,
    call: impl FnOnce(&WasmtimeExecutor) -> T + Send + 'static,
    during: impl FnOnce() -> R,
) -> (R, T) {
    let mut slot = None;
    let out = parked(e, g, call, || slot = Some(during()));
    (slot.expect("the reader ran"), out)
}

/// The guard for the refactor: a plain verb behaves at each level exactly as it did. At the per-key levels its
/// foreign write is committed at the call (a concurrent reader sees it, and it survives a later trap) and its
/// event is on the bus at the call; at `atomic-invocation` neither is visible before the return, and a trap
/// discards both.
/// Kills: the HTTP predicate leaking onto a verb that is not an HTTP verb.
#[test]
fn a_plain_verb_keeps_its_levels_commit_behaviour() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world_with(&e, false, &["gate/x:wait"]);
        let g = gate(&e, "gate/x:wait");
        let mut ops = writes(&w, None);
        ops.insert(3, compose("gate/x:wait", ""));
        let route = w.route.clone();
        let (e_reader, w_reader) = (e.clone(), &w);
        let (mid, out) = parked_read(&e, &g, move |e| run_plain(e, &route, &ops), || seen(&e_reader, w_reader));
        out.unwrap_or_else(|er| panic!("[{level}] the plain verb ran: {er:?}"));
        if atomic {
            assert_eq!(mid.foreign.as_deref(), Some("v0"), "[{level}] buffered until the return: {mid:?}");
        } else {
            assert_eq!(mid.foreign.as_deref(), Some("v2"), "[{level}] committed at the call: {mid:?}");
            assert_eq!(
                mid.foreign_events.iter().filter(|n| *n == "onChange").count(),
                1,
                "[{level}] and its lifecycle event is out: {mid:?}"
            );
        }
        assert_eq!(
            mid.topic_events.contains(&"note".to_string()),
            !atomic,
            "[{level}] the event is out at the call, or waits for the commit at the atomic level: {mid:?}"
        );
        assert_eq!(mid.bound.as_deref(), Some("v0"), "[{level}] the bound write waits for the return: {mid:?}");
        let end = seen(&e, &w);
        assert_eq!((end.bound.as_deref(), end.foreign.as_deref()), (Some("v1"), Some("v2")), "[{level}] {end:?}");
        assert!(end.bound_hook_fired && end.foreign_hook_fired, "[{level}] the hooks fired: {end:?}");
        assert_eq!(end.topic_events.iter().filter(|n| *n == "note").count(), 1, "[{level}] the event once: {end:?}");

        // A trap after the writes: the per-key level has committed the foreign write, atomic discards it.
        let w = world_with(&e, false, &[]);
        let mut ops = writes(&w, None);
        ops.push(json!({"op": "trap"}));
        assert!(run_plain(&e, &w.route, &ops).is_err(), "[{level}] the trap surfaces");
        let after = seen(&e, &w);
        assert_eq!(
            after.foreign.as_deref(),
            Some(if atomic { "v0" } else { "v2" }),
            "[{level}] a trap leaves the foreign write {}: {after:?}",
            if atomic { "discarded" } else { "committed" }
        );
        assert_eq!(after.bound.as_deref(), Some("v0"), "[{level}] and never the bound one: {after:?}");
        assert_eq!(
            after.topic_events.contains(&"note".to_string()),
            !atomic,
            "[{level}] the event goes the way of the foreign write: {after:?}"
        );
    }
}

// ---- composition (D7) -----------------------------------------------------------------------------------

/// Counts its calls and answers `ran`.
fn counting(e: &WasmtimeExecutor, route: &str, kind: VerbKind) -> Arc<AtomicUsize> {
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    native(
        e,
        route,
        kind,
        Arc::new(move |_ctx: &mut NativeCtx| {
            n2.fetch_add(1, Ordering::SeqCst);
            Ok(b"ran".to_vec())
        }),
    );
    n
}

/// A compose from an HTTP frame to an action is refused at run time, with `forbidden-side-effect` and the
/// detail D7 names, and the action does not run. Controls: the same compose to a function runs, and a plain
/// action's compose to the action runs, so the refusal belongs to the HTTP frame.
/// Kills: no run-time refusal (an HTTP verb that reaches an action through a declaration the deploy check
/// would have refused).
#[test]
fn an_http_frame_may_not_compose_an_action_and_a_plain_action_may() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let act = counting(&e, "cm/act:go", VerbKind::Action);
        let fun = counting(&e, "cm/fun:peek", VerbKind::Function);
        let w = world_with(&e, true, &["cm/act:go", "cm/fun:peek"]);
        let o = ok(run_http(&e, &w.route, &[compose("cm/act:go", ""), body("|"), compose("cm/fun:peek", "")]));
        let t = text(&o);
        assert_eq!(act.load(Ordering::SeqCst), 0, "[{level}] the action did not run: {t}");
        assert!(t.contains("ERR:forbidden-side-effect:"), "[{level}] refused as a call to an action: {t}");
        assert!(
            t.contains("an HTTP verb may call only functions in this version")
                && t.contains("cm/act:go")
                && t.contains("is an action"),
            "[{level}] the detail is D7's and names the callee: {t}"
        );
        assert!(t.ends_with("ran"), "[{level}] control: the function ran: {t}");
        assert_eq!(fun.load(Ordering::SeqCst), 1, "[{level}] control");

        let plain = world_with(&e, false, &["cm/act:go"]);
        let out = String::from_utf8(run_plain(&e, &plain.route, &[compose("cm/act:go", "")]).unwrap()).unwrap();
        assert_eq!(
            (out.as_str(), act.load(Ordering::SeqCst)),
            ("ran", 1),
            "[{level}] control: a plain action may call the action"
        );
    }
}

/// A compose through a `*:` pattern is refused at run time from an HTTP frame even when the callee is a
/// function, and runs from a plain verb and through an exact edge.
/// Kills: a run-time check that looks only at the callee's kind.
#[test]
fn an_http_frame_may_not_compose_through_a_star_pattern() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let fun = counting(&e, "st/fun:peek", VerbKind::Function);
        let w = world_with(&e, true, &["*:peek"]);
        let o = ok(run_http(&e, &w.route, &[compose("st/fun:peek", ""), body("|")]));
        let t = text(&o);
        assert!(
            t.contains("ERR:forbidden-side-effect:"),
            "[{level}] the pattern edge is refused as a side effect: {t}"
        );
        assert!(
            t.contains("an HTTP verb may call only functions in this version")
                && t.contains("st/fun:peek")
                && t.contains("'*:' pattern"),
            "[{level}] the detail is D7's and names the callee and the pattern: {t}"
        );
        assert_eq!(fun.load(Ordering::SeqCst), 0, "[{level}] the callee did not run");

        let exact = world_with(&e, true, &["st/fun:peek"]);
        let o = ok(run_http(&e, &exact.route, &[compose("st/fun:peek", "")]));
        assert_eq!(
            (text(&o).as_str(), fun.load(Ordering::SeqCst)),
            ("ran", 1),
            "[{level}] control: an exact edge to a function is admitted"
        );

        let plain = world_with(&e, false, &["*:peek"]);
        let out = String::from_utf8(run_plain(&e, &plain.route, &[compose("st/fun:peek", "")]).unwrap()).unwrap();
        assert_eq!(
            (out.as_str(), fun.load(Ordering::SeqCst)),
            ("ran", 2),
            "[{level}] control: a plain verb may use the pattern"
        );
    }
}

/// An HTTP frame below a plain action is still an HTTP frame: it may not compose an action, nor reach a
/// function through a `*:` pattern, and neither callee runs. A plain action may compose the HTTP action
/// (D7 limits an HTTP verb's callees, not its callers).
/// Kills: a run-time refusal that applies only to the root frame.
#[test]
fn an_http_action_below_a_plain_action_may_not_compose_an_action_or_a_star_edge() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let act = counting(&e, "rv/act:go", VerbKind::Action);
        let fun = counting(&e, "rv/fun:peek", VerbKind::Function);
        seed(&e, "rv/h", None);
        put(&e, "rv/h", "run", VerbKind::Action, Some(decl()), &["rv/act:go", "*:peek"]);
        let w = world_with(&e, false, &["rv/h:run"]);
        let run = |inner: Value| {
            let ops = [compose("rv/h:run", &json!([inner]).to_string())];
            String::from_utf8(
                run_plain(&e, &w.route, &ops)
                    .unwrap_or_else(|er| panic!("[{level}] the plain action composes the HTTP action: {er:?}")),
            )
            .unwrap()
        };
        let t = run(compose("rv/act:go", ""));
        assert!(t.contains("ERR:forbidden-side-effect:"), "[{level}] the action is refused: {t}");
        assert!(
            t.contains("an HTTP verb may call only functions in this version")
                && t.contains("rv/act:go")
                && t.contains("is an action"),
            "[{level}] the detail is D7's: {t}"
        );
        assert_eq!(act.load(Ordering::SeqCst), 0, "[{level}] the action did not run");
        let t = run(compose("rv/fun:peek", ""));
        assert!(
            t.contains("ERR:forbidden-side-effect:") && t.contains("'*:' pattern"),
            "[{level}] the pattern edge is refused: {t}"
        );
        assert_eq!(fun.load(Ordering::SeqCst), 0, "[{level}] the function did not run");
    }
}

/// A `*:` pattern on a function record records no exact edge, so only the purity rule refuses the action (ADR-0043).
/// Kills: a function frame that composes an action whenever the edge check does not catch it.
#[test]
fn a_function_frame_reaching_an_action_through_a_pattern_is_refused_by_the_purity_rule() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let act = counting(&e, "fp/act:go", VerbKind::Action);
        let fun = counting(&e, "fp/fun:go", VerbKind::Function);
        seed(&e, "fp/f", None);
        seed(&e, "fp/a", None);
        put(&e, "fp/f", "run", VerbKind::Function, None, &["*:go"]);
        put(&e, "fp/a", "run", VerbKind::Action, None, &["*:go"]);
        let w = world_with(&e, false, &["fp/f:run", "fp/a:run"]);
        let run = |caller: &str, inner: Value| {
            let ops = [compose(caller, &json!([inner]).to_string())];
            String::from_utf8(
                run_plain(&e, &w.route, &ops)
                    .unwrap_or_else(|er| panic!("[{level}] the root composes {caller}: {er:?}")),
            )
            .unwrap()
        };
        let t = run("fp/f:run", compose("fp/act:go", ""));
        assert!(t.contains("ERR:forbidden-side-effect:"), "[{level}] the action is refused: {t}");
        assert!(
            t.contains("a function may not invoke the action 'fp/act:go'"),
            "[{level}] with the purity rule's detail: {t}"
        );
        assert_eq!(act.load(Ordering::SeqCst), 0, "[{level}] the action did not run");
        let t = run("fp/f:run", compose("fp/fun:go", ""));
        assert!(
            t.ends_with("ran") && !t.contains("ERR:"),
            "[{level}] control: the function runs through the pattern: {t}"
        );
        assert_eq!(fun.load(Ordering::SeqCst), 1, "[{level}] control");
        let t = run("fp/a:run", compose("fp/act:go", ""));
        assert!(t.ends_with("ran") && !t.contains("ERR:"), "[{level}] control: an action frame runs the action: {t}");
        assert_eq!(act.load(Ordering::SeqCst), 1, "[{level}] control");
    }
}

/// The refusal is decided on the record the call runs: handed an action record beneath an HTTP frame, the
/// resolved-record path refuses it with D7's detail and the action does not run; without the HTTP flag the
/// same record runs.
/// Kills: a decision taken on an earlier, separate read of the registry.
#[test]
fn the_http_compose_refusal_is_decided_on_the_resolved_record() {
    let e = rig(false);
    let act = counting(&e, "rv/act:go", VerbKind::Action);
    let call = |under_http: bool| {
        let resolved = resolve_route_def(&e.ctx.registry, "rv/act", "go").expect("deployed");
        let p = who("alice");
        invoke_core_resolved(
            &e.ctx,
            "rv/act:go",
            Vec::new(),
            &Arc::new(AtomicU64::new(1_000_000_000)),
            &Arc::new(AtomicU32::new(0)),
            &Arc::new(TreeDeadline::new(Duration::from_secs(10))),
            &Arc::new(Mutex::new(TreeRefusals::default())),
            &Arc::new(CallStack::new()),
            &p,
            &p,
            &None,
            &None,
            CallerCtx {
                caps: CapSet::all(),
                kind: Some(VerbKind::Action),
                edge: None,
                under_http,
                owner_chain: false,
                invoker_known: true,
                lent: false,
                hook_root: false,
                pinned_owner: None,
            },
            resolved,
            None,
        )
    };
    match call(true) {
        Err(InvokeError::FunctionSideEffect(d)) => assert!(
            d.contains("an HTTP verb may call only functions in this version")
                && d.contains("rv/act:go")
                && d.contains("is an action"),
            "D7's detail: {d}"
        ),
        other => panic!("an action beneath an HTTP frame must be refused: {other:?}"),
    }
    assert_eq!(act.load(Ordering::SeqCst), 0, "the action did not run");
    assert_eq!(call(false).expect("control: a plain caller runs it"), b"ran".to_vec());
    assert_eq!(act.load(Ordering::SeqCst), 1);
}

// ---- blob writes (D9) -----------------------------------------------------------------------------------

fn set_bytes_at(path: &str, data: &str) -> Value {
    json!({"op": "set-bytes-at", "path": path, "content_type": "text/plain", "data": data})
}

fn has_blob(e: &WasmtimeExecutor, path: &str) -> bool {
    e.ctx.store.get_attrs(path).unwrap_or_default().contains_key("$blob")
}

/// An HTTP frame's `set-bytes-at` of a foreign path is buffered like `set-at`: a 409 leaves the path without
/// the blob and fires no hook, at every level; a 201 lands it and fires the hook.
/// Kills: a blob write that follows the consistency level instead of the frame (written at the call).
#[test]
fn an_http_frames_set_bytes_at_is_buffered_and_discarded_with_the_frame() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let o = ok(run_http(&e, &w.route, &[set_bytes_at(&w.foreign, "hello"), status(409), body("done")]));
        assert_eq!(text(&o), "done", "[{level}] the write was accepted at the call: {}", text(&o));
        assert!(!has_blob(&e, &w.foreign), "[{level}] a 409 leaves the blob unwritten");
        assert!(!fired(&e, &w.mark_foreign), "[{level}] and fires no hook");
        assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v0"), "[{level}] the property is untouched");

        let o = ok(run_http(&e, &w.route, &[set_bytes_at(&w.foreign, "hello"), status(201), body("done")]));
        assert_eq!(text(&o), "done", "[{level}] {}", text(&o));
        assert!(has_blob(&e, &w.foreign), "[{level}] a 201 lands the blob");
        assert!(fired(&e, &w.mark_foreign), "[{level}] and fires the hook");
    }
}

// ---- compare-and-swap (D9) --------------------------------------------------------------------------------

/// `set-at-if` in an HTTP frame fails `unsupported-consistency` at every level, with a detail that names the
/// HTTP frame, is never compared (a matching expected value does not write; a mismatching one is not
/// `precondition-failed`) and writes nothing. Controls: at the per-key levels a plain verb's `set-at-if`
/// compares and writes, and a mismatch is `precondition-failed`.
/// Kills: a CAS that commits at the call from an HTTP frame, and a refusal that quotes the consistency level.
#[test]
fn set_at_if_in_an_http_frame_is_refused_without_a_compare_or_a_write() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let ops = vec![
            set_at_if(&w.foreign, "v9", Some("v0")),
            body("|"),
            set_at_if(&w.foreign, "v9", Some("other")),
            body("|"),
            set_at_if(&w.bound, "v9", Some("v0")),
        ];
        let o = ok(run_http(&e, &w.route, &ops));
        let t = text(&o);
        let parts: Vec<&str> = t.split('|').collect();
        assert_eq!(parts.len(), 3, "[{level}] {t}");
        for p in &parts {
            assert!(
                p.starts_with("ERR:unsupported-consistency:"),
                "[{level}] every attempt is refused as unsupported: {t}"
            );
            assert!(
                p.contains("HTTP verb") && p.contains("set-at-if"),
                "[{level}] the detail names the HTTP frame: {p}"
            );
        }
        assert!(!t.contains("precondition-failed"), "[{level}] never compared: {t}");
        assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v0"), "[{level}] the foreign object was not written");
        assert_eq!(value_of(&e, &w.bound).as_deref(), Some("v0"), "[{level}] nor the bound one");
    }
    // The control: the per-key level's own contract is unchanged for a plain verb.
    for (level, atomic) in levels().into_iter().filter(|l| !l.1) {
        let e = rig(atomic);
        let w = world_with(&e, false, &[]);
        let out = String::from_utf8(
            run_plain(
                &e,
                &w.route,
                &[set_at_if(&w.foreign, "v3", Some("nope")), body("|"), set_at_if(&w.foreign, "v3", Some("v0"))],
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            out.starts_with("ERR:precondition-failed:"),
            "[{level}] control: a mismatch is a failed precondition: {out}"
        );
        assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v3"), "[{level}] control: a match writes");
    }
}

/// The same from a function the HTTP verb composes: it writes nothing, and the refusal is not a compare's
/// outcome. A function's write is refused by C2 before the level or the frame is looked at, so the code is
/// `forbidden-side-effect`; the task text's `unsupported-consistency` for this case is unreachable in this
/// version (D7 allows no action beneath an HTTP frame).
/// Kills: a CAS that reaches the store from beneath an HTTP frame.
#[test]
fn set_at_if_from_a_function_an_http_verb_composes_writes_nothing() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world_with(&e, true, &["ch/child:get"]);
        put(&e, "ch/child", "get", VerbKind::Function, None, &[]);
        seed(&e, "ch/child", None);
        let child_ops = serde_json::to_string(&[set_at_if(&w.foreign, "v9", Some("v0"))]).unwrap();
        let o = ok(run_http(&e, &w.route, &[compose("ch/child:get", &child_ops)]));
        let t = text(&o);
        assert!(
            t.starts_with("ERR:forbidden-side-effect:"),
            "[{level}] refused as a function's write, never compared: {t}"
        );
        assert!(!t.contains("precondition-failed"), "[{level}] {t}");
        assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v0"), "[{level}] nothing was written");
    }
}

/// `update-at` and `update-at-if` from a function the HTTP verb composes are a function's write too: purity is asked
/// before the level, the frame or any stored value.
/// Kills: an update, or a compare, that reaches the store from beneath an HTTP frame.
#[test]
fn an_update_from_a_function_an_http_verb_composes_writes_nothing() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world_with(&e, true, &["ch/child:get"]);
        put(&e, "ch/child", "get", VerbKind::Function, None, &[]);
        seed(&e, "ch/child", Some("v0"));
        let mut compared = update_at_if(Some(&w.foreign), "v9", "v0");
        compared["compare"] = json!("value");
        let ops = [
            update_at(Some(&w.foreign), "v9"),
            body("|"),
            update_at_if(Some(&w.foreign), "v9", "v0"),
            body("|"),
            compared,
            body("|"),
            update_at_if(Some(&w.foreign), "v9", "other"),
            body("|"),
            update_at(None, "v9"),
            body("|"),
            update_at_if(None, "v9", "v0"),
        ];
        let child_ops = serde_json::to_string(&ops).unwrap();
        let t = text(&ok(run_http(&e, &w.route, &[compose("ch/child:get", &child_ops)])));
        let parts: Vec<&str> = t.split('|').collect();
        assert_eq!(parts.len(), 6, "[{level}] {t}");
        for p in &parts {
            assert!(p.starts_with("ERR:forbidden-side-effect:"), "[{level}] refused as a function's write: {t}");
        }
        for path in [w.foreign.as_str(), "ch/child"] {
            assert_eq!(value_of(&e, path).as_deref(), Some("v0"), "[{level}] {path}: nothing was written");
        }
    }
}

// ---- remove and remove-at (D9) --------------------------------------------------------------------------

/// `remove` and `remove-at` are buffered beside `set-at` and discarded with it on a 4xx, and applied on a 2xx.
/// Kills: a `remove-at` that commits at the call at the per-key levels.
#[test]
fn remove_and_remove_at_are_discarded_on_a_4xx_and_applied_on_a_2xx() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for (code, removed) in [(409u16, false), (201, true)] {
            let w = world(&e);
            let ops = vec![
                remove("value"),
                remove_at(&w.foreign, "value"),
                publish(&w.topic, "note"),
                status(code),
                body("done"),
            ];
            let o = ok(run_http(&e, &w.route, &ops));
            assert_eq!(o.status, code, "[{level}]");
            assert!(!text(&o).contains("ERR:") && text(&o) == "done", "[{level}] neither call failed: {}", text(&o));
            let s = seen(&e, &w);
            let want = if removed { None } else { Some("v0") };
            assert_eq!(s.bound.as_deref(), want, "[{level}] {code}: the bound remove: {s:?}");
            assert_eq!(s.foreign.as_deref(), want, "[{level}] {code}: the foreign remove-at: {s:?}");
            assert_eq!(s.foreign_hook_fired, removed, "[{level}] {code}: the hook follows the commit: {s:?}");
        }
    }
}

// ---- the authorization floor (D10) --------------------------------------------------------------------------

fn policy_change(e: &WasmtimeExecutor, topic: &str) {
    let mut a = Attrs::new();
    a.insert("$policy".into(), json!(r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#));
    e.object_put(topic, &who("alice"), a, None).expect("a $policy change by the owner");
}

fn owner_change(e: &WasmtimeExecutor, topic: &str) {
    let moved = crate::reown::move_object_owner(
        e.ctx.store.as_ref(),
        e.ctx.coordinator.as_ref(),
        topic,
        "alice",
        "bob",
        "op",
        &crate::replay_floor::MarkSource::Bus(&e.ctx.event_bus),
    );
    assert_eq!(moved, Ok(true), "the owner moved");
}

/// What a subscriber on `topic` saw after the frame: the live frames, as `(seq, name)`, and the retained names.
fn live(rx: &mut crate::events::LiveReceiver) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push((ev.seq, ev.name));
    }
    out
}

/// A frame that buffers an event on `topic` and on an untouched `other`, is parked, has `change` applied to
/// `topic` meanwhile, and answers `code`. Returns the live frames of both topics and the retained names of
/// both.
#[cfg_attr(not(feature = "postgres"), allow(dead_code))] // the PostgreSQL cell reads the topic names
pub(crate) struct FloorRun {
    pub(crate) topic: String,
    pub(crate) other: String,
    pub(crate) topic_live: Vec<(u64, String)>,
    pub(crate) other_live: Vec<(u64, String)>,
    pub(crate) topic_retained: Vec<String>,
    pub(crate) other_retained: Vec<String>,
}

fn floor_run(e: &Arc<WasmtimeExecutor>, change: fn(&WasmtimeExecutor, &str), code: u16) -> FloorRun {
    let w = world_with(e, true, &["gate/x:wait"]);
    let other = format!("{}-o", w.topic);
    seed(e, &other, None);
    let g = gate(e, "gate/x:wait");
    let bus = e.event_bus();
    let (_, mut rx_topic) = bus.subscribe(&w.topic, 0);
    let (_, mut rx_other) = bus.subscribe(&other, 0);
    let ops = vec![
        publish(&w.topic, "note"),
        publish(&other, "note"),
        compose("gate/x:wait", ""),
        status(code),
        body("done"),
    ];
    let route = w.route.clone();
    let topic = w.topic.clone();
    let e2 = e.clone();
    let ((), out) = parked_read(e, &g, move |e| run_http(e, &route, &ops), || change(&e2, &topic));
    assert_eq!(ok(out).status, code);
    // Drop the lifecycle events of the change itself: only the verb's event and the gap are the subject.
    let keep = |v: Vec<(u64, String)>| v.into_iter().filter(|(_, n)| n == "note" || n == "gap").collect::<Vec<_>>();
    FloorRun {
        topic: w.topic.clone(),
        other: other.clone(),
        topic_live: keep(live(&mut rx_topic)),
        other_live: keep(live(&mut rx_other)),
        topic_retained: names(e, &w.topic).into_iter().filter(|n| n == "note" || n == "gap").collect(),
        other_retained: names(e, &other).into_iter().filter(|n| n == "note" || n == "gap").collect(),
    }
}

/// An event buffered before a `$policy` or `$owner` change on its topic and published after it is dropped; the
/// subscriber gets one sequence-0 `gap` and the bus retains nothing; a topic no change touched keeps its event
/// and gets no gap. The frame answers 201, so the drop is the floor's and not the status's.
/// Kills: a buffer published without the floor check (the change's readers see an event built under the old
/// authority), one gap per event, a retained gap, a gap on the untouched topic.
#[test]
fn an_event_buffered_before_a_policy_or_owner_change_is_dropped_with_a_gap() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for (what, change) in [("$policy", policy_change as fn(&WasmtimeExecutor, &str)), ("$owner", owner_change)] {
            let r = floor_run(&e, change, 201);
            assert_eq!(
                r.topic_live,
                [(0, "gap".to_string())],
                "[{level}] {what}: the subscriber gets one seq-0 gap and no event: {:?}",
                r.topic_live
            );
            assert!(
                r.topic_retained.is_empty(),
                "[{level}] {what}: nothing is retained, the gap included: {:?}",
                r.topic_retained
            );
            assert_eq!(
                r.other_retained,
                ["note"],
                "[{level}] {what}: control: the topic no change touched keeps its event"
            );
            assert_eq!(
                r.other_live.iter().map(|f| f.1.as_str()).collect::<Vec<_>>(),
                ["note"],
                "[{level}] {what}: and its subscriber gets no gap: {:?}",
                r.other_live
            );
        }
    }
}

/// The control: a change that landed before the frame started is below its reserved `S0`, so the event is
/// delivered with no gap. The change is made on a quiet bus, where a frame that read the high-water instead of
/// reserving a value would date itself at the change's own mark and drop the event.
/// Kills: an `S0` taken as the bus's high-water (equal to the last change's mark on a quiet bus).
#[test]
fn a_change_before_the_frame_started_does_not_drop_its_events() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world_with(&e, true, &[]);
        policy_change(&e, &w.topic);
        let (_, mut rx) = e.event_bus().subscribe(&w.topic, 0);
        let o = ok(run_http(&e, &w.route, &[publish(&w.topic, "note"), status(201), body("done")]));
        assert_eq!(o.status, 201, "[{level}]");
        let got: Vec<String> = live(&mut rx).into_iter().map(|f| f.1).filter(|n| n == "note" || n == "gap").collect();
        assert_eq!(got, ["note"], "[{level}] delivered, and no gap: {got:?}");
    }
}

// ---- events for open streams only (ADR-0233) ---------------------------------------------------------
//
// At the per-key level: what an HTTP verb's tree holds back does not depend on the level.

/// The names of the ephemeral events `rx` has not read yet.
fn ephemeral(rx: &mut crate::events::EphemeralReceiver) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv()).map(|ev| ev.name.clone()).collect()
}

/// An HTTP verb's ephemeral event waits for the commit: nobody has it while the frame is parked with its writes
/// unmade, and the topic's receivers have it once the frame answered 201. It is kept nowhere.
#[test]
fn an_http_frames_ephemeral_event_goes_out_after_the_commit() {
    let e = rig(false);
    let w = world_with(&e, true, &["gate/x:wait"]);
    let g = gate(&e, "gate/x:wait");
    let mut rx = e.event_bus().subscribe_ephemeral(&w.topic);
    let ops = vec![
        set_at(&w.foreign, "v2"),
        publish_ephemeral(&w.topic, "typing"),
        compose("gate/x:wait", ""),
        status(201),
        body("done"),
    ];
    let route = w.route.clone();
    let during = || (ephemeral(&mut rx), value_of(&e, &w.foreign));
    let ((sent, foreign), out) = parked_read(&e, &g, move |e| run_http(e, &route, &ops), during);
    assert_eq!((sent, foreign.as_deref()), (Vec::new(), Some("v0")), "nothing before the commit");
    let o = ok(out);
    assert_eq!((o.status, !text(&o).contains("ERR:")), (201, true), "every op was accepted: {}", text(&o));
    assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v2"), "the write is committed");
    assert_eq!(ephemeral(&mut rx), ["typing"], "once, after the commit");
    assert!(!names(&e, &w.topic).contains(&"typing".to_string()), "not kept: {:?}", names(&e, &w.topic));
}

/// Where the frame's writes are dropped, by its status, a trap or an error return, its ephemeral event is too.
#[test]
fn an_ephemeral_event_is_dropped_with_the_http_frames_writes() {
    let e = rig(false);
    for (what, tail) in [
        ("400", status(400)),
        ("409", status(409)),
        ("trap", json!({"op": "trap"})),
        ("error", json!({"op": "fail", "code": "invalid-input", "message": "no"})),
    ] {
        let w = world(&e);
        let mut rx = e.event_bus().subscribe_ephemeral(&w.topic);
        let dropped = [set_at(&w.foreign, "v2"), publish_ephemeral(&w.topic, "dropped"), tail];
        if let Ok(o) = run_http(&e, &w.route, &dropped) {
            assert!(!text(&o).contains("ERR:"), "{what}: every op was accepted: {}", text(&o));
        }
        assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v0"), "{what}: the write is dropped");
        ok(run_http(&e, &w.route, &[publish_ephemeral(&w.topic, "sent"), status(201)]));
        assert_eq!(ephemeral(&mut rx), ["sent"], "{what}: only the event of the frame that committed");
    }
}

/// An ephemeral event that waited for the commit while the topic's policy or owner changed is dropped, and the
/// receivers of the topic get no gap; a topic that did not change keeps its event.
#[test]
fn an_ephemeral_event_that_waited_through_a_policy_or_owner_change_is_dropped() {
    for (what, change) in [("$policy", policy_change as fn(&WasmtimeExecutor, &str)), ("$owner", owner_change)] {
        let e = rig(false);
        let w = world_with(&e, true, &["gate/x:wait"]);
        let other = format!("{}-o", w.topic);
        seed(&e, &other, None);
        let g = gate(&e, "gate/x:wait");
        let bus = e.event_bus();
        let (mut changed, mut untouched) = (bus.subscribe_ephemeral(&w.topic), bus.subscribe_ephemeral(&other));
        let (_, mut kept) = bus.subscribe(&w.topic, 0);
        let ops = vec![
            publish_ephemeral(&w.topic, "typing"),
            publish_ephemeral(&other, "typing"),
            compose("gate/x:wait", ""),
            status(201),
            body("done"),
        ];
        let route = w.route.clone();
        let ((), out) = parked_read(&e, &g, move |e| run_http(e, &route, &ops), || change(&e, &w.topic));
        assert_eq!(ok(out).status, 201, "{what}");
        assert!(ephemeral(&mut changed).is_empty(), "{what}: built under the old authority");
        assert_eq!(ephemeral(&mut untouched), ["typing"], "{what}: control");
        let kept = live(&mut kept);
        assert!(!kept.iter().any(|(_, n)| n == "gap" || n == "typing"), "{what}: no gap says so: {kept:?}");
    }
}

/// A test transport over a log the test reads. `reserve` is what `reserve_seq` answers (`None`: the transport
/// reserves nothing); the mark is a constant `("e", 9)`, so a topic marked before the frame sits at 9.
struct Recording {
    log: std::sync::Mutex<Vec<(String, String)>>,
    reserve: Option<u64>,
}

impl crate::events::EventTransport for Recording {
    fn publish(&self, t: &str, n: &str, _d: &str, _p: Option<&crate::policy::PreDeleteRead>) -> u64 {
        let mut l = self.log.lock().unwrap();
        l.push((t.to_string(), n.to_string()));
        l.len() as u64 + 100
    }
    fn replay(&self, _t: &str, _a: u64, _e: usize, _b: usize) -> (Vec<crate::events::Event>, bool) {
        (Vec::new(), false)
    }
    fn replay_mark(&self) -> Option<(String, u64)> {
        Some(("e".to_string(), 9))
    }
    fn deleted_since(&self, _t: &[String], _m: u64) -> Option<Vec<String>> {
        Some(Vec::new())
    }
    fn deleted_after(&self, _t: &str, _s: u64) -> bool {
        false
    }
    fn reserve_seq(&self) -> Option<u64> {
        self.reserve
    }
}

/// A transport that reserves nothing dates the frame at 0, which every marked topic is at or above: the event
/// on a marked topic is withheld (fail closed), the one on an unmarked topic goes out. With a transport that
/// reserves a value above the mark, the marked topic's event goes out too, so the withholding is the dating's.
/// Kills: a frame that falls back to a counter that is not the cluster's, or to the transport's mark.
#[test]
fn a_frame_that_cannot_reserve_its_mark_withholds_marked_topics_and_keeps_unmarked_ones() {
    for (reserve, marked_delivered) in [(None, false), (Some(500u64), true)] {
        let e = rig(false);
        let t = Arc::new(Recording { log: Default::default(), reserve });
        e.event_bus().set_transport(t.clone());
        let w = world_with(&e, true, &[]);
        let plain = format!("{}-p", w.topic);
        seed(&e, &plain, None);
        policy_change(&e, &w.topic);
        t.log.lock().unwrap().clear();
        let ops = vec![publish(&w.topic, "note"), publish(&plain, "note"), status(201), body("done")];
        assert_eq!(ok(run_http(&e, &w.route, &ops)).status, 201);
        let notes: Vec<String> =
            t.log.lock().unwrap().iter().filter(|(_, n)| n == "note").map(|(topic, _)| topic.clone()).collect();
        assert!(notes.contains(&plain), "reserve={reserve:?}: an unmarked topic's event goes out: {notes:?}");
        assert_eq!(
            notes.contains(&w.topic),
            marked_delivered,
            "reserve={reserve:?}: the marked topic's event: {notes:?}"
        );
    }
}

// ---- shared with the PostgreSQL cells ----------------------------------------------------------------------

/// The floor cells against an executor the caller built over another store and bus transport: a `$policy`
/// change made mid-frame (the run), and the topic of a frame that began after its topic's change.
#[cfg(feature = "postgres")]
pub(crate) fn floor_cells_on(e: &Arc<WasmtimeExecutor>) -> (FloorRun, String) {
    let dropped = floor_run(e, policy_change, 201);
    let w = world_with(e, true, &[]);
    policy_change(e, &w.topic);
    ok(run_http(e, &w.route, &[publish(&w.topic, "note"), status(201), body("done")]));
    (dropped, w.topic)
}

/// A plain action composing an HTTP action that writes and then answers 409 sees `conflict`, and the
/// child's write does not land when the root commits (ADR-0161 D15, D9).
#[test]
fn a_plain_root_composing_an_http_action_that_answers_409_sees_conflict_and_nothing_lands() {
    let e = rig(false);
    seed(&e, "mx/k", None);
    put(&e, "mx/k", "act", VerbKind::Action, Some(decl()), &[]);
    put(&e, "mx/r", "go", VerbKind::Action, None, &["mx/k:act"]);
    let child_ops = serde_json::to_string(&[set("child-wrote"), status(409), body("taken")]).unwrap();
    let out = run_plain(&e, "mx/r:go", &[compose("mx/k:act", &child_ops)]).expect("the root ran");
    let text = String::from_utf8_lossy(&out).to_string();
    assert!(text.starts_with("ERR:conflict:") && text.contains("409"), "the caller sees the table's code: {text}");
    assert!(!text.contains("taken"), "the child's body is not passed up: {text}");
    assert_eq!(value_of(&e, "mx/k"), None, "the child's write is discarded with its 409");
}

// ---- events of any verb at the atomic level (ADR-0046) -----------------------------------------------------

/// The events `rx` and `eph` have not read yet that a verb of these tests published.
fn sent(
    rx: &mut crate::events::LiveReceiver,
    eph: &mut crate::events::EphemeralReceiver,
) -> (Vec<String>, Vec<String>) {
    let kept = live(rx).into_iter().map(|(_, n)| n).filter(|n| !n.starts_with("on")).collect();
    (kept, ephemeral(eph))
}

/// At the atomic level a plain verb's events, the ephemeral one too, reach a stream after the commit, in call
/// order and behind the commit's own lifecycle events.
/// Kills: an event sent at the call, or before the rows can be read.
#[test]
fn at_the_atomic_level_a_plain_verbs_events_go_out_after_its_commit() {
    let e = rig(true);
    let w = world_with(&e, false, &["gate/x:wait"]);
    let g = gate(&e, "gate/x:wait");
    let bus = e.event_bus();
    let (mut rx, mut eph) = (bus.subscribe(&w.topic, 0).1, bus.subscribe_ephemeral(&w.topic));
    let ops = vec![
        publish(&w.topic, "first"),
        set_at(&w.foreign, "v2"),
        publish_ephemeral(&w.topic, "typing"),
        publish(&w.topic, "second"),
        compose("gate/x:wait", ""),
        body("done"),
    ];
    let route = w.route.clone();
    let during = || (sent(&mut rx, &mut eph), value_of(&e, &w.foreign));
    let (mid, out) = parked_read(&e, &g, move |e| run_plain(e, &route, &ops), during);
    assert_eq!(mid, ((vec![], vec![]), Some("v0".to_string())), "nothing before the commit");
    assert!(!String::from_utf8(out.expect("the verb ran")).unwrap().contains("ERR:"), "every op was accepted");
    assert_eq!(value_of(&e, &w.foreign).as_deref(), Some("v2"), "the write is stored");
    let order = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(sent(&mut rx, &mut eph), (order(&["first", "second"]), order(&["typing"])));
    let seq_of = |topic: &str, name: &str| {
        bus.subscribe(topic, 0).0.into_iter().filter(|ev| ev.name == name).map(|ev| ev.seq).max()
    };
    let (first, change) = (seq_of(&w.topic, "first"), seq_of(&w.foreign, "onChange"));
    assert!(change.is_some() && first > change, "behind the write's own event: {first:?}, {change:?}");
}

/// A plain verb that traps or returns an error sends none of its events at the atomic level. At the other
/// levels they are out at the call.
#[test]
fn at_the_atomic_level_a_failed_plain_verb_sends_no_event() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for (what, tail) in [
            ("trap", json!({"op": "trap"})),
            ("error", json!({"op": "fail", "code": "invalid-input", "message": "no"})),
        ] {
            let w = world_with(&e, false, &[]);
            let bus = e.event_bus();
            let (mut rx, mut eph) = (bus.subscribe(&w.topic, 0).1, bus.subscribe_ephemeral(&w.topic));
            let ops = [publish(&w.topic, "note"), publish_ephemeral(&w.topic, "typing"), tail];
            assert!(run_plain(&e, &w.route, &ops).is_err(), "[{level}] {what}: the verb failed");
            let n = usize::from(!atomic);
            let (kept, short) = sent(&mut rx, &mut eph);
            assert_eq!((kept.len(), short.len()), (n, n), "[{level}] {what}: {kept:?} {short:?}");
        }
    }
}

/// A commit that is refused sends no event, for a plain verb as for an HTTP verb: here the object the verb
/// updates is deleted while it runs.
#[test]
fn at_the_atomic_level_a_refused_commit_sends_no_event() {
    for (http, deleted) in [(false, false), (false, true), (true, false), (true, true)] {
        let e = rig(true);
        let w = world_with(&e, http, &["gate/x:wait"]);
        let g = gate(&e, "gate/x:wait");
        let bus = e.event_bus();
        let (mut rx, mut eph) = (bus.subscribe(&w.topic, 0).1, bus.subscribe_ephemeral(&w.topic));
        let ops = vec![
            update_at(Some(&w.foreign), "u1"),
            publish(&w.topic, "note"),
            publish_ephemeral(&w.topic, "typing"),
            compose("gate/x:wait", ""),
            body("done"),
        ];
        let route = w.route.clone();
        let call = move |e: &WasmtimeExecutor| match http {
            true => run_http(e, &route, &ops).map(|o| o.body),
            false => run_plain(e, &route, &ops),
        };
        let change = || {
            if deleted {
                delete_object(&e, &w.foreign);
            }
        };
        let ((), out) = parked_read(&e, &g, call, change);
        let (kept, short) = sent(&mut rx, &mut eph);
        if !deleted {
            assert!(out.is_ok(), "http={http} control: nothing is deleted: {out:?}");
            assert_eq!((kept.len(), short.len()), (1, 1), "http={http} control: {kept:?} {short:?}");
            continue;
        }
        let err = crate::wasm_exec::invoke_error_to_ie(out.expect_err("the commit is refused"));
        assert_eq!(err.code, "conflict", "http={http}: {}", err.message);
        assert_eq!((kept, short), (vec![], vec![]), "http={http}");
    }
}

/// Each frame of a tree commits on its own, so a child that succeeded has sent its events when its caller
/// fails, and the caller's own are dropped. A child that failed sends none when its caller succeeds.
#[test]
fn at_the_atomic_level_each_frame_sends_its_own_events_when_it_commits() {
    let e = rig(true);
    seed(&e, "he/k", None);
    put(&e, "he/k", "run", VerbKind::Action, None, &[]);
    let trap = json!({"op": "trap"});
    for (child_fails, want) in [(false, "child"), (true, "caller")] {
        let w = world_with(&e, false, &["he/k:run"]);
        let bus = e.event_bus();
        let (mut rx, mut eph) = (bus.subscribe(&w.topic, 0).1, bus.subscribe_ephemeral(&w.topic));
        let mut child = vec![publish(&w.topic, "child")];
        let mut ops = vec![publish(&w.topic, "caller")];
        if child_fails {
            child.push(json!({"op": "fail", "code": "invalid-input", "message": "no"}));
        }
        ops.push(compose("he/k:run", &json!(child).to_string()));
        if !child_fails {
            ops.push(trap.clone());
        }
        assert_eq!(run_plain(&e, &w.route, &ops).is_err(), !child_fails, "child_fails={child_fails}");
        assert_eq!(sent(&mut rx, &mut eph).0, [want], "child_fails={child_fails}");
    }
}

/// A native verb's events wait for its commit too, in call order, and a failed one sends none.
/// Kills: a hold that only a guest's frame gives back, so a native verb's events are lost.
#[test]
fn at_the_atomic_level_a_native_verbs_events_wait_for_its_commit() {
    for (level, atomic) in levels() {
        for fails in [false, true] {
            let e = rig(atomic);
            seed(&e, "nh/t", None);
            let bus = e.event_bus();
            let (mut rx, mut eph) = (bus.subscribe("nh/t", 0).1, bus.subscribe_ephemeral("nh/t"));
            let (tx, seen) = mpsc::channel();
            let (tx, inner) = (std::sync::Mutex::new(tx), bus.clone());
            native(
                &e,
                "nh/v:go",
                VerbKind::Action,
                Arc::new(move |ctx: &mut NativeCtx| {
                    ctx.publish("nh/t", "first", "{}")?;
                    ctx.publish_ephemeral("nh/t", "typing", "{}")?;
                    ctx.publish("nh/t", "second", "{}")?;
                    let out = inner.subscribe("nh/t", 0).0.iter().filter(|ev| ev.name == "first").count();
                    tx.lock().unwrap().send(out).ok();
                    if fails {
                        return Err(ie("invalid-input", "no".into()));
                    }
                    Ok(Vec::new())
                }),
            );
            let at = format!("[{level}] fails={fails}");
            assert_eq!(e.invoke("nh/v:go", None, &who("alice"), Vec::new()).is_err(), fails, "{at}");
            assert_eq!(seen.recv().expect("the handler ran"), usize::from(!atomic), "{at}: out at the call");
            let (kept, short) = sent(&mut rx, &mut eph);
            if atomic && fails {
                assert_eq!((kept.len(), short.len()), (0, 0), "{at}");
            } else {
                assert_eq!(kept, ["first", "second"], "{at}");
                assert_eq!(short, ["typing"], "{at}");
            }
        }
    }
}

/// A lifecycle hook is a frame of its own: what it publishes goes out when it commits, and not when it fails.
/// The write that fired it stands either way.
#[test]
fn at_the_atomic_level_a_failed_hook_sends_no_event() {
    for fails in [false, true] {
        let e = rig(true);
        seed(&e, "hh/t", None);
        native(
            &e,
            "hh/o:onChange",
            VerbKind::Action,
            Arc::new(move |ctx: &mut NativeCtx| {
                ctx.publish("hh/t", "hooked", "{}")?;
                match fails {
                    true => Err(ie("invalid-input", "no".into())),
                    false => Ok(Vec::new()),
                }
            }),
        );
        seed(&e, "hh/o", Some("v1"));
        assert_eq!(value_of(&e, "hh/o").as_deref(), Some("v1"), "fails={fails}");
        assert_eq!(names(&e, "hh/t").contains(&"hooked".to_string()), !fails, "fails={fails}");
    }
}

/// An event a plain verb holds while its topic's policy changes is judged as an HTTP verb's is: it is dropped,
/// and the topic's stream gets one gap. A topic that did not change keeps its event.
/// Kills: a hold whose frame took no mark at its start, in a guest's frame or in a native verb's.
#[test]
fn at_the_atomic_level_an_event_held_through_a_policy_change_is_dropped_with_a_gap() {
    for native_verb in [false, true] {
        let e = rig(true);
        let w = world_with(&e, false, &["gate/x:wait"]);
        let other = format!("{}-o", w.topic);
        seed(&e, &other, None);
        let bus = e.event_bus();
        let (mut changed, mut untouched) = (bus.subscribe(&w.topic, 0).1, bus.subscribe(&other, 0).1);
        if native_verb {
            let (e2, t, o) = (Arc::downgrade(&e), w.topic.clone(), other.clone());
            let handler = move |ctx: &mut NativeCtx| {
                ctx.publish(&t, "note", "{}")?;
                ctx.publish(&o, "note", "{}")?;
                policy_change(&e2.upgrade().expect("the executor"), &t);
                Ok(Vec::new())
            };
            native(&e, "ph/v:go", VerbKind::Action, Arc::new(handler));
            e.invoke("ph/v:go", None, &who("alice"), Vec::new()).expect("the native verb ran");
        } else {
            let g = gate(&e, "gate/x:wait");
            let ops = vec![publish(&w.topic, "note"), publish(&other, "note"), compose("gate/x:wait", ""), body("ok")];
            let route = w.route.clone();
            let ((), out) = parked_read(&e, &g, move |e| run_plain(e, &route, &ops), || policy_change(&e, &w.topic));
            out.expect("the verb ran");
        }
        let keep = |v: Vec<(u64, String)>| v.into_iter().filter(|(_, n)| n == "note" || n == "gap").collect::<Vec<_>>();
        assert_eq!(keep(live(&mut changed)), [(0, "gap".to_string())], "native={native_verb}");
        let untouched = keep(live(&mut untouched));
        assert_eq!(untouched.len(), 1, "native={native_verb}: {untouched:?}");
        assert_eq!(untouched[0].1, "note", "native={native_verb}: control");
    }
}

// ---- update-at and update-at-if (ADR-0230) -----------------------------------------------------------------

fn update_at(path: Option<&str>, v: &str) -> Value {
    match path {
        Some(p) => json!({"op": "update-at", "path": p, "value": v}),
        None => json!({"op": "update-at", "value": v}),
    }
}
fn update_at_if(path: Option<&str>, v: &str, expected: &str) -> Value {
    let mut op = json!({"op": "update-at-if", "value": v, "expected": expected});
    if let Some(p) = path {
        op["path"] = json!(p);
    }
    op
}

/// Redeploy `object`'s `run` declaring the shared property `cnt`.
fn declare_shared(e: &WasmtimeExecutor, object: &str, calls: &[&str]) {
    let cnt = crate::policy::PropertyDef {
        name: "cnt".into(),
        scope: crate::policy::PropScope::Shared,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: crate::policy::PropAcl {
            read: vec![crate::policy::Subject::Public],
            write: vec![crate::policy::Subject::Public],
        },
    };
    put_declaring(e, object, "run", VerbKind::Action, Some(decl()), calls, vec![cnt]);
}

fn shared_cnt(e: &WasmtimeExecutor, w: &W) -> String {
    text(&ok(run_http(e, &w.route, &[json!({"op": "get", "name": "cnt"})])))
}

fn stored(e: &WasmtimeExecutor, path: &str) -> Attrs {
    e.ctx.store.get_attrs(path).unwrap_or_default()
}

fn delete_object(e: &WasmtimeExecutor, path: &str) {
    crate::executors::Executor::object_delete(e, path, &who("alice"), false, None).expect("delete by the owner");
}

fn announced(e: &WasmtimeExecutor, path: &str) -> usize {
    names(e, path).iter().filter(|n| *n == "onChange" || *n == "onCreate").count()
}

/// The held writes beside an update of `target`: another object, a shared property and an event.
fn beside(w: &W, target_bound: bool) -> Vec<Value> {
    let other = if target_bound { set_at(&w.foreign, "o1") } else { set("o1") };
    vec![other, json!({"op": "set", "name": "cnt", "value": "5"}), publish(&w.topic, "note")]
}

/// A parked HTTP frame that holds an `update-at`; `during` runs before it returns. Returns the world, the
/// frame's result and what `during` saw.
fn held_update<R>(
    e: &Arc<WasmtimeExecutor>,
    target_bound: bool,
    during: impl FnOnce(&W, &str) -> R,
) -> (W, String, Result<HttpOutcome, InvokeError>, R) {
    let w = world_with(e, true, &["gate/x:wait"]);
    declare_shared(e, &w.bound, &["gate/x:wait"]);
    hook_on(e, &w.bound, "onCreate", &format!("{}b", w.mark_bound));
    hook_on(e, &w.foreign, "onCreate", &format!("{}b", w.mark_foreign));
    let g = gate(e, "gate/x:wait");
    let target = if target_bound { w.bound.clone() } else { w.foreign.clone() };
    let mut ops = vec![update_at((!target_bound).then_some(target.as_str()), "u1")];
    ops.extend(beside(&w, target_bound));
    ops.extend([compose("gate/x:wait", ""), body("done")]);
    let route = w.route.clone();
    let (seen, out) = parked_read(e, &g, move |e| run_http(e, &route, &ops), || during(&w, &target));
    (w, target, out, seen)
}

/// Kills: a held update that creates the object it was meant to update, or lets the frame's other writes,
/// events or hooks through.
#[test]
fn an_object_deleted_before_an_http_frame_commits_its_update_is_a_conflict() {
    for (level, atomic) in levels() {
        for target_bound in [true, false] {
            let at = format!("{level} bound={target_bound}");
            let e = rig(atomic);
            // Control: nothing is deleted, so everything is stored.
            let (w, target, out, ()) = held_update(&e, target_bound, |_, _| ());
            assert_eq!(ok(out).status, 200, "[{at}] control");
            let other = if target_bound { &w.foreign } else { &w.bound };
            assert_eq!(value_of(&e, &target).as_deref(), Some("u1"), "[{at}] control: the update");
            assert_eq!(value_of(&e, other).as_deref(), Some("o1"), "[{at}] control: the other write");
            assert_eq!(shared_cnt(&e, &w), "get=5;", "[{at}] control: the shared write");
            assert_eq!(names(&e, &w.topic).iter().filter(|n| *n == "note").count(), 1, "[{at}] control: the event");

            let (w, target, out, before) = held_update(&e, target_bound, |_, target| {
                delete_object(&e, target);
                announced(&e, target)
            });
            let err = out.expect_err(&format!("[{at}] the frame must fail"));
            let err = crate::wasm_exec::invoke_error_to_ie(err);
            assert_eq!(err.code, "conflict", "[{at}] {}", err.message);
            assert!(stored(&e, &target).is_empty(), "[{at}] no object was made: {:?}", stored(&e, &target));
            let other = if target_bound { &w.foreign } else { &w.bound };
            assert_eq!(value_of(&e, other).as_deref(), Some("v0"), "[{at}] the other write is not stored");
            assert!(!names(&e, &w.topic).contains(&"note".to_string()), "[{at}] nor the event");
            assert_eq!(announced(&e, &target), before, "[{at}] no onChange or onCreate");
            let (mine, theirs) = (&w.mark_bound, &w.mark_foreign);
            for marker in [mine.clone(), theirs.clone(), format!("{mine}b"), format!("{theirs}b")] {
                assert!(!fired(&e, &marker), "[{at}] a hook fired: {marker}");
            }
            // The declaration keeps the shared state, so a read after the delete still shows an unstored write.
            if !target_bound {
                assert_eq!(shared_cnt(&e, &w), "get=<none>;", "[{at}] the shared write is not stored");
            }
        }
    }
}

#[test]
fn an_object_deleted_and_created_again_takes_the_held_update_of_an_http_frame() {
    for (level, atomic) in levels() {
        for target_bound in [true, false] {
            let at = format!("{level} bound={target_bound}");
            let e = rig(atomic);
            let (_, target, out, ()) = held_update(&e, target_bound, |_, target| {
                delete_object(&e, target);
                seed(&e, target, Some("new"));
            });
            assert_eq!(ok(out).status, 200, "[{at}]");
            assert_eq!(value_of(&e, &target).as_deref(), Some("u1"), "[{at}]");
        }
    }
}

fn remove_at_if(path: Option<&str>, expected: &str) -> Value {
    let mut op = json!({"op": "remove-at-if", "name": "value", "expected": expected});
    if let Some(p) = path {
        op["path"] = json!(p);
    }
    op
}

/// Kills: a conditional removal that commits at the call from an HTTP frame.
#[test]
fn remove_at_if_is_unsupported_in_an_http_frame_and_in_one_composed_below() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let ops = [remove_at_if(Some(&w.foreign), "v0"), body("|"), remove_at_if(None, "v0")];
        let t = text(&ok(run_http(&e, &w.route, &ops)));
        let parts: Vec<&str> = t.split('|').collect();
        assert!(
            parts.len() == 2 && parts.iter().all(|p| p.starts_with("ERR:unsupported-consistency:")),
            "[{level}] {t}"
        );
        assert_eq!(
            (value_of(&e, &w.foreign).as_deref(), value_of(&e, &w.bound).as_deref()),
            (Some("v0"), Some("v0")),
            "[{level}] nothing removed"
        );

        // An HTTP frame composes only functions, so the composed frame here is an HTTP action below a plain one.
        seed(&e, "rx/k", Some("v0"));
        put(&e, "rx/k", "act", VerbKind::Action, Some(decl()), &[]);
        put(&e, "rx/r", "go", VerbKind::Action, None, &["rx/k:act"]);
        let child = serde_json::to_string(&[remove_at_if(None, "v0")]).unwrap();
        let out = run_plain(&e, "rx/r:go", &[compose("rx/k:act", &child)]).expect("the root ran");
        let out = String::from_utf8_lossy(&out);
        assert!(out.starts_with("ERR:unsupported-consistency:"), "[{level}] composed: {out}");
        assert_eq!(value_of(&e, "rx/k").as_deref(), Some("v0"), "[{level}] composed: nothing removed");
    }
}

/// Kills: a compare-and-swap that commits at the call from an HTTP frame.
#[test]
fn update_at_if_is_unsupported_in_an_http_frame_and_in_one_composed_below() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        let w = world(&e);
        let ops = [update_at_if(Some(&w.foreign), "v9", "v0"), body("|"), update_at_if(None, "v9", "v0")];
        let t = text(&ok(run_http(&e, &w.route, &ops)));
        let parts: Vec<&str> = t.split('|').collect();
        assert!(
            parts.len() == 2 && parts.iter().all(|p| p.starts_with("ERR:unsupported-consistency:")),
            "[{level}] {t}"
        );
        assert_eq!(
            (value_of(&e, &w.foreign).as_deref(), value_of(&e, &w.bound).as_deref()),
            (Some("v0"), Some("v0")),
            "[{level}] nothing written"
        );

        // An HTTP frame composes only functions, so the composed frame here is an HTTP action below a plain one.
        seed(&e, "ux/k", Some("v0"));
        put(&e, "ux/k", "act", VerbKind::Action, Some(decl()), &[]);
        put(&e, "ux/r", "go", VerbKind::Action, None, &["ux/k:act"]);
        let child = serde_json::to_string(&[update_at_if(None, "v9", "v0")]).unwrap();
        let out = run_plain(&e, "ux/r:go", &[compose("ux/k:act", &child)]).expect("the root ran");
        let out = String::from_utf8_lossy(&out);
        assert!(out.starts_with("ERR:unsupported-consistency:"), "[{level}] composed: {out}");
        assert_eq!(value_of(&e, "ux/k").as_deref(), Some("v0"), "[{level}] composed: nothing written");
    }
}

#[test]
fn a_held_update_is_discarded_on_a_4xx_and_applied_on_a_2xx() {
    for (level, atomic) in levels() {
        let e = rig(atomic);
        for (code, value) in [(400u16, "v0"), (409, "v0"), (201, "u1")] {
            let w = world(&e);
            let ops = [update_at(None, "u1"), update_at(Some(&w.foreign), "u1"), status(code), body("done")];
            let o = ok(run_http(&e, &w.route, &ops));
            assert_eq!((o.status, text(&o).as_str()), (code, "done"), "[{level}]");
            assert_eq!(
                (value_of(&e, &w.bound).as_deref(), value_of(&e, &w.foreign).as_deref()),
                (Some(value), Some(value)),
                "[{level}] {code}"
            );
            assert_eq!(fired(&e, &w.mark_foreign), value == "u1", "[{level}] {code}: the hook follows the commit");
        }
    }
}
