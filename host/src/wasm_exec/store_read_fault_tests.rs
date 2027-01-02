//! restact#1082 + #1011: a store READ error is never "absent".
//!
//! Two seams share the pattern `get_attrs(..).ok()` / `.unwrap_or_default()`:
//!
//! * the deploy-time object-binding gate (`Executor::object_owner` -> `object_binding_gate`) and
//!   the other `object_owner` callers, where a read error became "the object does not exist" and
//!   a non-owner's verb was answered 409 (strict) instead of 503;
//! * the verb-side JSON reads (`get-at`, `shape`/`shape-at`, the bound snapshot behind `get`/`set`),
//!   where a read error became "no value" / an empty shape.
//!
//! The contract is the one `get-bytes` got in restact#999: a store fault fails the operation as
//! unavailable (HTTP 503); absent and not-readable keep answering "no value". Every test arms the
//! fault AFTER a control read proves the fixture works, and asserts `FaultStore::injected()` so a
//! later route or name change breaks the test loudly instead of passing vacuously.
//!
//! These tests are written against signatures that survive the fix: they call the import trait
//! methods (whose return type gains a `wasmtime::Result` when the imports become `trappable`)
//! through the [`GetOut`] / [`ShapeOut`] adapters, and the invocation entry points
//! (`WasmtimeExecutor::invoke`, `object_binding_gate`, `resolve_budget`), whose types do not change.
//!
//! Backend coverage: the in-process executor, over `MemStore` (the `FaultStore` wrapper). The
//! process-isolation worker opens its own store handle, so a `FaultStore` cannot reach it; its
//! legs are `worker_reports_store_fault_as_503` and `worker_reports_inherited_walk_store_fault_as_503`
//! in this file (need the QuickJS runner), which damage a stored object's state file on disk (a real
//! read error on the `FsStore`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::{PropAcl, Subject};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use rest_act::plugin::object::{Host as _, ObjectShape};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) fn principal(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

fn setup() -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    setup_on(Arc::new(MemStore::new()))
}

/// As [`setup`], over any backing store (the PostgreSQL leg in `pg::store` reuses the fixtures).
pub(crate) fn setup_on(inner: Arc<dyn Store>) -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    let store = FaultStore::new(inner);
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("build executor"));
    (store, exec)
}

fn attrs(pairs: &[(&str, &str)]) -> crate::store::Attrs {
    pairs.iter().map(|(k, v)| (k.to_string(), serde_json::Value::from(v.to_string()))).collect()
}

fn seed(exec: &WasmtimeExecutor, path: &str, owner: &str, pairs: &[(&str, &str)]) {
    exec.object_put(path, &principal(owner), attrs(pairs), None).unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
}

/// The HTTP status the host answers a guest trap with (the real classification and status table).
fn status_of(e: wasmtime::Error) -> u16 {
    crate::http_util::invoke_error_parts(classify_trap_inner(false, e)).0.as_u16()
}

pub(crate) fn invoke_status(e: InvokeError) -> u16 {
    crate::http_util::invoke_error_parts(e).0.as_u16()
}

// ---- the import return types, before and after the imports become `trappable` ----

trait GetOut {
    fn out(self) -> std::result::Result<Option<rest_act::plugin::object::PropertyValue>, wasmtime::Error>;
}
impl GetOut for Option<rest_act::plugin::object::PropertyValue> {
    fn out(self) -> std::result::Result<Option<rest_act::plugin::object::PropertyValue>, wasmtime::Error> {
        Ok(self)
    }
}
impl GetOut for wasmtime::Result<Option<rest_act::plugin::object::PropertyValue>> {
    fn out(self) -> std::result::Result<Option<rest_act::plugin::object::PropertyValue>, wasmtime::Error> {
        self
    }
}
trait ShapeOut {
    fn out(self) -> std::result::Result<ObjectShape, wasmtime::Error>;
}
impl ShapeOut for ObjectShape {
    fn out(self) -> std::result::Result<ObjectShape, wasmtime::Error> {
        Ok(self)
    }
}
impl ShapeOut for wasmtime::Result<ObjectShape> {
    fn out(self) -> std::result::Result<ObjectShape, wasmtime::Error> {
        self
    }
}

/// A frame holding the `object` grant for `who`, bound to nothing (the `*-at` imports).
pub(super) fn frame(exec: &Arc<WasmtimeExecutor>, who: &str) -> HostState {
    HostState {
        property_refusal: None,
        publisher: Default::default(),
        held: Default::default(),
        call_owners: Default::default(),
        wall: WallGuard::default(),
        tree_deadline: Arc::new(TreeDeadline::new(std::time::Duration::from_secs(60))),
        wasi: WasiCtxBuilder::new().build(),
        table: ResourceTable::new(),
        max_memory: 64 * 1024 * 1024,
        tally: LimitTally::default(),
        oom: false,
        ctx: exec.ctx().clone(),
        pool: Arc::new(AtomicU64::new(1_000_000)),
        llm_calls: Arc::new(AtomicU32::new(0)),
        delegation_refusal: Arc::new(Mutex::new(TreeRefusals::default())),
        call_stack: Arc::new(super::CallStack::new()),
        allowed_calls: HashSet::new(),
        action_calls: HashSet::new(),
        verb: "ws/1/verbs/reader".to_string(),
        route_pattern: "ws/1/verbs/reader".to_string(),
        kind: VerbKind::Action,
        principal: principal(who),
        invoker: principal(who),
        owner: who.to_string(),
        owner_chain: true,
        lent: false,
        actor: None,
        write_scope: None,
        invoker_granted: false,
        invoker_known: true,
        effective: CapSet { compose: false, data: true, event: false, llm: false },
        own: CapSet { compose: false, data: true, event: false, llm: false },
        fan_out: 0,
        failed_children: Default::default(),
        data: None,
        request: None,
        script_heap: None,
        page_divisor: 4,
        http: None,
    }
}

fn text(v: &rest_act::plugin::object::PropertyValue) -> String {
    match v {
        rest_act::plugin::object::PropertyValue::Text(s) => s.clone(),
        other => panic!("expected text, got {other:?}"),
    }
}

// =====================================================================================
// #1011: verb-side JSON reads (the `object` imports)
// =====================================================================================

/// `get-at` on an object whose record cannot be READ is a fault (503), not "no value". Absent and
/// not-readable still answer "no value".
fn get_at_store_fault_fails_the_invocation_503_not_no_value() {
    let (store, exec) = setup();
    seed(&exec, "ws/doc", "alice", &[("title", "hello")]);
    seed(&exec, "ws/priv", "alice", &[("title", "secret"), ("$policy", r#"{"read":["sub:alice"]}"#)]);

    let mut st = frame(&exec, "alice");
    let v = st.get_at("ws/doc".into(), "title".into()).out().expect("control: no fault");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("hello"), "control: the value reads");

    // Pins: absent and not-readable are "no value", never a trap.
    let mut bob = frame(&exec, "bob");
    assert!(bob.get_at("ws/priv".into(), "title".into()).out().expect("unreadable is not a fault").is_none());
    assert!(st.get_at("ws/nope".into(), "title".into()).out().expect("absent is not a fault").is_none());

    store.fail_get_attrs("ws/doc");
    let before = store.injected();
    match st.get_at("ws/doc".into(), "title".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(v) => panic!("a store error reading the target must fail the invocation, got {v:?}"),
    }
    assert!(store.injected() > before, "the injected get_attrs fault never fired");

    // Transient: healed, the same read answers again.
    store.heal();
    let v = st.get_at("ws/doc".into(), "title".into()).out().expect("healed");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("hello"));
}

/// The `shared`-scope branch of `get-at` reads `@shared/<def>`: its error is a fault too
/// (data.rs, the `ok()?` after `format!("@shared/{def_path}")`).
fn get_at_shared_scope_store_fault_fails_the_invocation_503_not_no_value() {
    let (store, exec) = setup();
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.data_properties = vec![PropertyDef {
        name: "cnt".into(),
        scope: PropScope::Shared,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    }];
    exec.register_native_verb("inv/{id}:run", spec, Arc::new(|_| Ok(Vec::new())));
    seed(&exec, "inv/o1", "alice", &[("title", "t")]);
    store.put_attrs("@shared/inv/{id}", &attrs(&[("cnt", "5")])).unwrap();

    let mut st = frame(&exec, "alice");
    let v = st.get_at("inv/o1".into(), "cnt".into()).out().expect("control");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("5"), "control: the shared value reads");

    store.fail_get_attrs("@shared/inv/{id}");
    let before = store.injected();
    match st.get_at("inv/o1".into(), "cnt".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(v) => panic!("a store error on the shared record must fail the invocation, got {v:?}"),
    }
    assert!(store.injected() > before, "the injected @shared fault never fired");
}

/// `shape-at`: the object's own record erroring, or a CHILD's record erroring (the children
/// listing reads each child), is a fault, not an empty/short shape.
fn shape_at_fault_on(path: &str, what: &str) {
    let (store, exec) = setup();
    seed(&exec, "ws", "alice", &[("title", "root")]);
    seed(&exec, "ws/c1", "alice", &[("body", "child")]);
    seed(&exec, "ws/c2", "alice", &[("body", "child2")]);

    let mut st = frame(&exec, "alice");
    let shape = st.shape_at("ws".into()).out().expect("control");
    assert!(shape.properties.iter().any(|p| p == "title"), "control: properties {:?}", shape.properties);
    assert!(shape.children.iter().any(|c| c == "ws/c1"), "control: children {:?}", shape.children);
    // Pin: an absent object is an empty shape, not a trap.
    let empty = st.shape_at("zz/absent".into()).out().expect("absent is not a fault");
    assert!(empty.properties.is_empty() && empty.children.is_empty());

    store.fail_get_attrs(path);
    let before = store.injected();
    match st.shape_at("ws".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503, "{what}"),
        Ok(s) => panic!(
            "{what}: a store error must fail the invocation, got properties {:?} children {:?}",
            s.properties, s.children
        ),
    }
    assert!(store.injected() > before, "{what}: the injected fault never fired");
    store.heal();
    assert!(st.shape_at("ws".into()).out().expect("healed").children.iter().any(|c| c == "ws/c2"));
}

fn shape_at_own_record_store_fault_fails_the_invocation_503_not_an_empty_shape() {
    shape_at_fault_on("ws", "the object's own record");
}

fn shape_at_child_record_store_fault_fails_the_invocation_503_not_a_short_children_list() {
    shape_at_fault_on("ws/c1", "a child's record");
}

// ---- the bound snapshot behind `get` / `set` (load_object_snapshot) ----

#[test]
fn get_at_and_shape_at_store_faults() {
    crate::tests::test_support::run_cases!(
        get_at_store_fault_fails_the_invocation_503_not_no_value,
        get_at_shared_scope_store_fault_fails_the_invocation_503_not_no_value,
        shape_at_own_record_store_fault_fails_the_invocation_503_not_an_empty_shape,
        shape_at_child_record_store_fault_fails_the_invocation_503_not_a_short_children_list,
    );
}

/// A native verb granted `object` that declares one instance and one shared property, so its
/// invocation loads the two-key snapshot. `ran` counts handler entries: a snapshot fault must stop
/// the invocation BEFORE the handler runs.
fn snapshot_exec() -> (Arc<FaultStore>, Arc<WasmtimeExecutor>, Arc<AtomicUsize>) {
    snapshot_exec_on(Arc::new(MemStore::new()), "inv")
}

/// The bound-snapshot fixture over any store, under the route family `<family>/{id}:run`
/// (`<family>/o1` is alice's object, `@shared/<family>/{id}` holds `cnt = 5`).
pub(crate) fn snapshot_exec_on(
    inner: Arc<dyn Store>,
    family: &str,
) -> (Arc<FaultStore>, Arc<WasmtimeExecutor>, Arc<AtomicUsize>) {
    let (store, exec) = setup_on(inner);
    let ran = Arc::new(AtomicUsize::new(0));
    let ran2 = ran.clone();
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.data_properties = vec![
        PropertyDef {
            name: "title".into(),
            scope: PropScope::Instance,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        },
        PropertyDef {
            name: "cnt".into(),
            scope: PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        },
    ];
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ran2.fetch_add(1, Ordering::SeqCst);
        let t = ctx.get("title")?.unwrap_or_else(|| "<none>".into());
        let c = ctx.get("cnt")?.unwrap_or_else(|| "<none>".into());
        Ok(format!("{t}|{c}").into_bytes())
    });
    exec.register_native_verb(&format!("{family}/{{id}}:run"), spec, handler);
    seed(&exec, &format!("{family}/o1"), "alice", &[("title", "hello")]);
    store.put_attrs(&format!("@shared/{family}/{{id}}"), &attrs(&[("cnt", "5")])).unwrap();
    (store, exec, ran)
}

pub(crate) fn run(exec: &WasmtimeExecutor, object: &str) -> std::result::Result<String, InvokeError> {
    exec.invoke(&format!("{object}:run"), Some(VerbKind::Action), &principal("alice"), Vec::new())
        .map(|b| String::from_utf8(b).unwrap())
}

/// Run `f` under an unfiltered capture and return `(target, message)` of every event.
fn captured_events(f: impl FnOnce()) -> Vec<(String, String)> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), f);
    layer.events().into_iter().map(|e| (e.target, e.fields.get("message").cloned().unwrap_or_default())).collect()
}

fn bound_snapshot_instance_store_fault_fails_the_invocation_503_and_the_verb_never_runs() {
    let (store, exec, ran) = snapshot_exec();
    assert_eq!(run(&exec, "inv/o1").expect("control"), "hello|5");
    // Pin: a never-created bound object is an ordinary invocation that sees no value.
    assert_eq!(run(&exec, "inv/new").expect("absent object, no fault"), "<none>|5");
    let runs = ran.load(Ordering::SeqCst);

    store.fail_get_attrs("inv/o1");
    let before = store.injected();
    match run(&exec, "inv/o1") {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(out) => panic!("a store error loading the bound object must fail the invocation, the verb saw {out:?}"),
    }
    assert!(store.injected() > before, "the injected get_attrs fault never fired");
    assert_eq!(ran.load(Ordering::SeqCst), runs, "the verb must not run on a snapshot it could not load");

    store.heal();
    assert_eq!(run(&exec, "inv/o1").expect("healed"), "hello|5");
}

fn bound_snapshot_shared_store_fault_fails_the_invocation_503_and_the_verb_never_runs() {
    let (store, exec, ran) = snapshot_exec();
    assert_eq!(run(&exec, "inv/o1").expect("control"), "hello|5");
    let runs = ran.load(Ordering::SeqCst);

    store.fail_get_attrs("@shared/inv/{id}");
    let before = store.injected();
    match run(&exec, "inv/o1") {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(out) => panic!("a store error loading the shared record must fail the invocation, the verb saw {out:?}"),
    }
    assert!(store.injected() > before, "the injected @shared fault never fired");
    assert_eq!(ran.load(Ordering::SeqCst), runs, "the verb must not run on a snapshot it could not load");
}

/// Log hygiene: the bound instance path is caller-chosen (`restact.guest.wasm`, never exported);
/// only the deployed `@shared/{def}` key rides `restact.wasm`.
fn snapshot_store_fault_targets_follow_who_chose_the_key() {
    use crate::telemetry::facade::{TARGET_GUEST_WASM, TARGET_WASM};
    let (store, exec, _ran) = snapshot_exec();
    // No create takes a control character (ADR-0234), so the row goes into the store.
    store.put_attrs("inv/o\n1", &attrs(&[("$owner", "alice"), ("title", "hi")])).expect("seed");
    store.fail_get_attrs("inv/o\n1");
    let ev = captured_events(|| {
        assert!(run(&exec, "inv/o\n1").is_err());
    });
    assert_eq!(ev.len(), 1, "one record per fault: {ev:?}");
    assert_eq!(ev[0].0, TARGET_GUEST_WASM, "{ev:?}");
    assert!(ev[0].1.contains("inv/o\\x0a1"), "path escaped: {ev:?}");
    store.heal();

    store.fail_get_attrs("@shared/inv/{id}");
    let ev = captured_events(|| {
        assert!(run(&exec, "inv/o1").is_err());
    });
    assert_eq!(ev.len(), 1, "one record per fault: {ev:?}");
    assert_eq!(ev[0].0, TARGET_WASM, "{ev:?}");
    assert!(ev[0].1.contains("@shared/inv/{id}"), "{ev:?}");
}

/// A fault on an object the invocation does not touch changes nothing (the fail-closed rule is
/// scoped to the records actually read).
fn bound_snapshot_is_unaffected_by_a_fault_on_an_unrelated_object() {
    let (store, exec, _ran) = snapshot_exec();
    seed(&exec, "other/x", "alice", &[("title", "x")]);
    store.fail_get_attrs("other/x");
    assert_eq!(run(&exec, "inv/o1").expect("unrelated fault"), "hello|5");
    assert_eq!(store.injected(), 0, "the unrelated fault must not have been read");
}

#[test]
fn bound_snapshot_store_faults() {
    crate::tests::test_support::run_cases!(
        bound_snapshot_instance_store_fault_fails_the_invocation_503_and_the_verb_never_runs,
        bound_snapshot_shared_store_fault_fails_the_invocation_503_and_the_verb_never_runs,
        snapshot_store_fault_targets_follow_who_chose_the_key,
        bound_snapshot_is_unaffected_by_a_fault_on_an_unrelated_object,
    );
}

// =====================================================================================
// #1082: the deploy-time object-binding gate
// =====================================================================================

mod deploy_gate {
    use super::*;
    use crate::management::{object_binding_gate, GateDecision};
    use crate::policy::ObjectBinding;

    fn gate_exec() -> (Arc<FaultStore>, WasmtimeExecutor) {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let exec = WasmtimeExecutor::new(store.clone()).expect("exec");
        // alice owns an EXISTING object; bob owns nothing and may read it, so a refusal to him is a 403.
        let readers = r#"{"read":["owner","sub:bob"],"write":["owner"],"delete":["owner"]}"#;
        let seeded = attrs(&[("k", "v"), ("$policy", readers)]);
        exec.object_put("gate/one", &principal("alice"), seeded, None).expect("seed");
        (store, exec)
    }

    fn assert_503(d: GateDecision, what: &str) {
        match d {
            GateDecision::Reject { status, detail, .. } => {
                assert_eq!(status.as_u16(), 503, "{what}: {detail}");
                assert!(
                    !detail.contains("injected"),
                    "{what}: the store error text must not reach the client: {detail}"
                );
            }
            other => panic!("{what}: a store read error must refuse the deploy 503, got {other:?}"),
        }
    }

    /// The security core: an existing object owned by alice, the store read of it errors, and
    /// bob's verb bound to it must be refused 503. A read error must not read as
    /// "absent" (strict answers 409 `object-binding` for an absent object).
    fn deploy_gate_store_fault_refuses_non_owner_503() {
        let binding = ObjectBinding::Strict;
        let (store, exec) = gate_exec();
        let bob = principal("bob");
        // Control: healthy, bob is refused as a non-owner (403) ...
        match object_binding_gate(binding, &exec, &bob, "gate/one:v", true) {
            GateDecision::Reject { status, .. } => assert_eq!(status.as_u16(), 403, "control"),
            other => panic!("control: a non-owner is refused 403, got {other:?}"),
        }
        store.fail_get_attrs("gate/one");
        let d = object_binding_gate(binding, &exec, &bob, "gate/one:v", true);
        assert!(store.injected() > 0, "the injected get_attrs fault never fired");
        assert_503(d, "strict");
    }

    /// The owner cannot be told from a stranger while the record is unreadable, and rollback
    /// (`enforce_ancestor_ownership = false`) exempts only the OWNERSHIP check, never the existence
    /// gate: both are 503, not Proceed / 409.
    fn deploy_gate_store_fault_is_503_for_the_owner_and_for_the_rollback_exemption() {
        let binding = ObjectBinding::Strict;
        for (who, enforce) in [("alice", true), ("bob", false), ("alice", false)] {
            let (store, exec) = gate_exec();
            store.fail_get_attrs("gate/one");
            let d = object_binding_gate(binding, &exec, &principal(who), "gate/one:v", enforce);
            assert!(store.injected() > 0, "{who} enforce={enforce}: the fault never fired");
            assert_503(d, &format!("{who} enforce={enforce}"));
        }
    }

    /// A FLAPPING fault, not a dead one: the existence read (`object_owner`) succeeds, the
    /// readability probe (`object_directly_readable`) errors once, and the follow-up governance
    /// check re-reads cleanly. The denial then looks like an ordinary "cannot read" and the
    /// stranger is answered as for an absent object (`Hidden`: 409) instead of
    /// 503. The fix consults `object_governance_fault`, which RE-READS the record, so a fault that has
    /// already passed is invisible to it. The readability probe must report the error itself
    /// (read once, return unreadable / faulted / readable).
    fn one_shot_fault_in_the_readability_probe_is_503_not_hidden() {
        let binding = ObjectBinding::Strict;
        let (store, exec) = gate_exec();
        // Control: the stranger is refused as a non-owner when nothing faults.
        let bob = principal("bob");
        match object_binding_gate(binding, &exec, &bob, "gate/one:v", true) {
            GateDecision::Reject { status, .. } => assert_eq!(status.as_u16(), 403, "control"),
            other => panic!("control: {other:?}"),
        }
        // Reads of gate/one in the gate, in order: 1 owner, 2 readability, 3 governance re-read.
        store.fail_get_attrs_nth("gate/one", 2);
        let d = object_binding_gate(binding, &exec, &bob, "gate/one:v", true);
        assert_eq!(store.injected(), 1, "the one-shot fault must fire on the readability read");
        assert_503(d, "one-shot");
    }

    /// The policy walk behind the readability probe runs on an ancestor's record. A fault on the
    /// FIRST walk (the read decision) with a clean SECOND walk (the "was that a fault?" re-check)
    /// must still be 503: the denial that came from the failed walk is not "cannot read".
    fn one_shot_fault_on_an_ancestor_during_the_policy_walk_is_503_not_hidden() {
        let binding = ObjectBinding::Strict;
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("exec");
        exec.set_policy_inheritance(true);
        let anchor = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
        exec.object_put("tree", &principal("alice"), attrs(&[("$policy", anchor)]), None).expect("seed anchor");
        exec.object_put("tree/one", &principal("alice"), attrs(&[("k", "v")]), None).expect("seed child");
        let bob = principal("bob");
        // Control: the anchor makes tree/one unreadable to bob, so he is answered as for an absent one.
        match object_binding_gate(binding, &exec, &bob, "tree/one:v", true) {
            GateDecision::Hidden { .. } => {}
            other => panic!("control: a non-owner who may not read is Hidden, got {other:?}"),
        }
        store.fail_get_attrs_nth("tree", 1);
        let d = object_binding_gate(binding, &exec, &bob, "tree/one:v", true);
        assert_eq!(store.injected(), 1, "the one-shot fault must fire on the first anchor read");
        assert_503(d, "ancestor one-shot");
    }

    /// The owner arm's own write-decision read: the existence read succeeds, the object's record
    /// read for the write decision faults once. The owner is answered 503, never admitted.
    fn one_shot_fault_on_the_owners_write_decision_read_is_503_not_proceed() {
        let binding = ObjectBinding::Strict;
        let (store, exec) = gate_exec();
        let alice = principal("alice");
        // Control: healthy, the owner proceeds.
        assert!(
            matches!(object_binding_gate(binding, &exec, &alice, "gate/one:v", true), GateDecision::Proceed),
            "control"
        );
        store.fail_get_attrs_nth("gate/one", 2);
        let d = object_binding_gate(binding, &exec, &alice, "gate/one:v", true);
        assert_eq!(store.injected(), 1, "the fault must fire on the write decision's read");
        assert_503(d, "owner write-decision read");
    }

    /// The owner's write decision walks to a governing anchor; a one-shot fault on that read is 503.
    fn one_shot_fault_on_the_anchor_during_the_owners_write_decision_is_503_not_proceed() {
        let binding = ObjectBinding::Strict;
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("exec");
        exec.set_policy_inheritance(true);
        let anchor = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
        exec.object_put("tree", &principal("alice"), attrs(&[("$policy", anchor)]), None).expect("seed anchor");
        exec.object_put("tree/one", &principal("alice"), attrs(&[("k", "v")]), None).expect("seed child");
        let alice = principal("alice");
        // Control: the anchor admits its owner, so she proceeds.
        assert!(
            matches!(object_binding_gate(binding, &exec, &alice, "tree/one:v", true), GateDecision::Proceed),
            "control"
        );
        store.fail_get_attrs_nth("tree", 1);
        let d = object_binding_gate(binding, &exec, &alice, "tree/one:v", true);
        assert_eq!(store.injected(), 1, "the one-shot fault must fire on the first anchor read");
        assert_503(d, "owner anchor read");
    }

    /// Over-trap guards (pass today and after the fix): absent, owned, non-owner and an unrelated
    /// fault keep their ordinary answers, and `implicit` makes no store read at all.
    fn deploy_gate_answers_ordinarily_when_nothing_faults_on_the_gated_object() {
        let (store, exec) = gate_exec();
        exec.object_put("other/x", &principal("alice"), attrs(&[("k", "v")]), None).expect("seed");
        store.fail_get_attrs("other/x");
        let (alice, bob) = (principal("alice"), principal("bob"));
        assert!(matches!(
            object_binding_gate(ObjectBinding::Strict, &exec, &alice, "gate/one:v", true),
            GateDecision::Proceed
        ));
        match object_binding_gate(ObjectBinding::Strict, &exec, &bob, "gate/missing:v", true) {
            GateDecision::Reject { status, code, .. } => assert_eq!((status.as_u16(), code), (409, "object-binding")),
            other => panic!("strict + absent is 409: {other:?}"),
        }
        // `implicit` is not a coupled mode: the gate is a no-op and reads nothing.
        store.fail_get_attrs("gate/one");
        assert!(matches!(
            object_binding_gate(ObjectBinding::Implicit, &exec, &bob, "gate/one:v", true),
            GateDecision::Proceed
        ));
        assert_eq!(store.injected(), 0, "no fault was read by any of the above");
    }

    #[test]
    fn deploy_gate_store_fault_and_control_cases() {
        crate::tests::test_support::run_cases!(
            deploy_gate_store_fault_refuses_non_owner_503,
            deploy_gate_store_fault_is_503_for_the_owner_and_for_the_rollback_exemption,
            one_shot_fault_in_the_readability_probe_is_503_not_hidden,
            one_shot_fault_on_an_ancestor_during_the_policy_walk_is_503_not_hidden,
            one_shot_fault_on_the_owners_write_decision_read_is_503_not_proceed,
            one_shot_fault_on_the_anchor_during_the_owners_write_decision_is_503_not_proceed,
            deploy_gate_answers_ordinarily_when_nothing_faults_on_the_gated_object,
        );
    }
}

// =====================================================================================
// #1082: the other `object_owner` caller reachable from a test, the ADR-0095 budget root
// =====================================================================================

/// `resolve_budget` reads the budget root's `$owner`. A read ERROR is "the store is unavailable"
/// (503), not `budget-unconfigured` ("no budget root here"): the caller would otherwise report a
/// configuration problem for a transient fault. Absent still is `budget-unconfigured`.
fn resolve_budget_store_fault_is_unavailable_not_unconfigured() {
    let (store, exec) = setup();
    store.put_attrs("ws/b/state", &attrs(&[("$owner", "alice")])).unwrap();

    // Control: the (deliberately incomplete) root resolves far enough to be refused for its
    // content, not for a store fault; and an absent root is `budget-unconfigured`.
    let code = |r: std::result::Result<crate::budget::BudgetRef, InvokeError>| match r {
        Err(InvokeError::Refused { code, .. }) => code,
        Err(other) => format!("{other:?}"),
        Ok(_) => "resolved".to_string(),
    };
    assert_eq!(
        code(crate::budget::resolve_budget(exec.ctx(), Some("ws/absent"), "alice")),
        crate::budget::BUDGET_UNCONFIGURED
    );

    store.fail_get_attrs("ws/b/state");
    let r = crate::budget::resolve_budget(exec.ctx(), Some("ws/b"), "alice");
    assert!(store.injected() > 0, "the injected get_attrs fault never fired");
    match r {
        Err(e) => assert_eq!(invoke_status(e), 503, "a store fault resolving the budget root is unavailable"),
        Ok(_) => panic!("a faulted budget root must not resolve"),
    }
}

// =====================================================================================
// Review round 1 (#1082): shared-property bound get, listing fault, raw store text
// =====================================================================================

/// A bound `get` of a SHARED property that ANOTHER verb declared reads that verb's own
/// `@shared/<def>` record. A read error there is a fault (503), not "no value".
fn foreign_shared_exec() -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    let (store, exec) = setup();
    let public = || PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] };
    let prop = |name: &str, scope| PropertyDef {
        name: name.into(),
        scope,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: public(),
    };
    // Verb A: bound to every `bg/{id}`, reads `cnt`, which it does not declare.
    let mut a = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    a.granted_data = true;
    a.data_properties = vec![prop("title", PropScope::Instance)];
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let c = ctx.get("cnt")?.unwrap_or_else(|| "<none>".into());
        Ok(format!("cnt={c}").into_bytes())
    });
    exec.register_native_verb("bg/{id}:run", a, handler);
    // Verb B: a different definition (`bg/o1`) that declares the shared `cnt`.
    let mut b = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    b.granted_data = true;
    b.data_properties = vec![prop("cnt", PropScope::Shared)];
    let noop: NativeHandler = Arc::new(|_ctx: &mut NativeCtx| Ok(Vec::new()));
    exec.register_native_verb("bg/o1:decl", b, noop);
    seed(&exec, "bg/o1", "alice", &[("title", "hello")]);
    store.put_attrs("@shared/bg/o1", &attrs(&[("cnt", "7")])).unwrap();
    (store, exec)
}

fn bound_get_of_a_foreign_shared_property_store_fault_fails_the_invocation_503() {
    let (store, exec) = foreign_shared_exec();
    assert_eq!(run(&exec, "bg/o1").expect("control"), "cnt=7");
    store.fail_get_attrs("@shared/bg/o1");
    let before = store.injected();
    match run(&exec, "bg/o1") {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(out) => panic!(
            "a store error reading the declaring verb's shared record must fail the invocation, the verb saw {out:?}"
        ),
    }
    assert!(store.injected() > before, "the injected @shared fault never fired");
    store.heal();
    assert_eq!(run(&exec, "bg/o1").expect("healed"), "cnt=7");
}

/// `shape-at` lists the object keys to find the children: a failed LISTING is a fault, not an
/// empty children list.
fn shape_at_listing_store_fault_fails_the_invocation_503_not_an_empty_children_list() {
    let (store, exec) = setup();
    seed(&exec, "ws", "alice", &[("title", "root")]);
    seed(&exec, "ws/c1", "alice", &[("body", "child")]);
    let mut st = frame(&exec, "alice");
    let control = st.shape_at("ws".into()).out().expect("control");
    assert!(control.children.iter().any(|c| c == "ws/c1"), "control: children {:?}", control.children);
    store.fail_list_objects();
    let before = store.injected();
    match st.shape_at("ws".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(s) => panic!("a failed key listing must fail the invocation, got children {:?}", s.children),
    }
    assert!(store.injected() > before, "the injected list_objects fault never fired");
    store.heal();
    assert!(st.shape_at("ws".into()).out().expect("healed").children.iter().any(|c| c == "ws/c1"));
}

/// A foreign write loads the target's record first; a read error there is a 503 and the store's
/// error text never reaches the caller.
fn foreign_write_store_fault_is_503_and_never_quotes_the_store_error() {
    let (store, exec) = setup();
    seed(&exec, "fw/doc", "alice", &[("title", "hello")]);
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        ctx.set_at("fw/doc", "title", "changed")?;
        Ok(b"written".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    exec.register_native_verb("fw:go", spec, handler);
    let go = |exec: &WasmtimeExecutor| exec.invoke("fw:go", Some(VerbKind::Action), &principal("alice"), Vec::new());
    assert_eq!(go(&exec).expect("control"), b"written");
    store.fail_get_attrs("fw/doc");
    let before = store.injected();
    match go(&exec) {
        Err(e) => {
            let (status, code, detail) = crate::http_util::invoke_error_parts(e);
            assert!(store.injected() > before, "the injected get_attrs fault never fired");
            assert!(
                !detail.contains("injected") && !code.contains("injected"),
                "the store error text reached the caller: {detail}"
            );
            assert_eq!(status.as_u16(), 503, "code {code}: {detail}");
        }
        Ok(out) => panic!("a faulted foreign write target must fail the invocation, got {out:?}"),
    }
    store.heal();
    assert_eq!(std::str::from_utf8(&go(&exec).expect("healed")).unwrap(), "written");
}

/// The buffered level loads the target into the frame's buffer at the call. A read error there is
/// `unavailable` for every foreign write, its text goes to the server log only, and nothing is buffered.
fn buffered_foreign_write_store_fault_is_unavailable_and_logged() {
    type Op = fn(&mut HostState) -> wasmtime::Result<std::result::Result<(), InvocationError>>;
    let ops: [(&str, Op); 4] = [
        ("set-bytes-at", |st| st.set_bytes_at("fw/doc".into(), "image/png".into(), vec![1, 2, 3])),
        ("set-at", |st| Ok(st.set_at_value("fw/doc".into(), "title".into(), "changed".into(), false))),
        ("remove-at", |st| st.remove_at("fw/doc".into(), "title".into())),
        ("remove-bytes-at", |st| st.remove_bytes_at("fw/doc".into())),
    ];
    for (name, op) in ops {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("build executor");
        exec.set_atomic_invocation(true);
        let exec = Arc::new(exec);
        seed(&exec, "fw/doc", "alice", &[("title", "hello")]);
        let mut st = frame(&exec, "alice");
        st.data = Some(super::write_scope_site_tests::bound("fw/own", "fw/own", &[("$owner", "alice")], false));
        store.fail_get_attrs("fw/doc");
        let before = store.injected();
        let mut got = None;
        let events = captured_events(|| got = Some(op(&mut st)));
        assert!(store.injected() > before, "{name}: the injected get_attrs fault never fired");
        let e = got.expect("ran").expect("a refusal, not a trap").expect_err("the target cannot be read");
        assert_eq!(e.code, "unavailable", "{name}: {}", e.message);
        assert!(!e.message.contains("injected"), "{name}: the store error text reached the verb: {}", e.message);
        assert!(
            events.iter().any(|(_, m)| m.contains("object store read failed for 'fw/doc'") && m.contains("injected")),
            "{name}: the server log names the object and the store error: {events:?}"
        );
        assert!(st.data.as_ref().expect("data").foreign.is_empty(), "{name}: nothing was buffered");
        store.heal();
        op(&mut st).expect("no trap").unwrap_or_else(|e| panic!("{name}: healed: {} {}", e.code, e.message));
    }
}

// =====================================================================================
// Process isolation: a REAL read error on the FsStore, seen by a real worker
// =====================================================================================

/// The worker opens its own `FsStore` over the data directory, so the fault is a real one: a
/// stored object's state file that no longer parses. A verb that reads that object through
/// `obj.get-at` or `obj.shape-at` must answer 503 `unavailable` under
/// `RESTACT_ISOLATION=process` exactly as in-process (the worker must carry the trap back). The
/// never-written object still reads as absent. Needs the QuickJS runner (skips otherwise; set
/// `RESTACT_REQUIRE_JS=1` to fail instead).
#[test]
fn worker_reports_store_fault_as_503() {
    use crate::executors::Executor;
    use crate::process_exec::ProcessExecutor;
    use crate::store::FsStore;

    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    let inproc =
        WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    inproc.register_script_runtime("text/javascript", &js_runner).expect("register js runner");

    let alice = principal("alice");
    inproc.object_put("wf/doc", &alice, attrs(&[("title", "hello")]), None).expect("seed");
    let deploy = |exec: &dyn Executor, name: &str, src: &str| {
        let opts = DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
            allowed_calls: HashSet::new(),
            source_media_type: "text/javascript".to_string(),
            policy: crate::policy::Policy::default_for("alice"),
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
        };
        exec.deploy_source(name, src.as_bytes(), opts).unwrap_or_else(|e| panic!("deploy {name}: {e:?}"));
    };
    let verbs = [
        (
            "wf:getat",
            r#"function invoke(i){ const v = obj.getAt("wf/doc","title"); return v === null || v === undefined ? "<none>" : String(v); }"#,
        ),
        ("wf:shapeat", r#"function invoke(i){ return JSON.stringify(obj.shapeAt("wf/doc").properties); }"#),
    ];
    for (name, src) in verbs {
        for exec in [&pe as &dyn Executor, &inproc as &dyn Executor] {
            deploy(exec, name, src);
        }
    }
    let run = |exec: &dyn Executor, name: &str| exec.invoke(name, Some(VerbKind::Action), &alice, Vec::new());
    for (label, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        assert_eq!(
            run(exec, "wf:getat").unwrap_or_else(|e| panic!("{label} control: {e:?}")),
            b"hello",
            "{label} control"
        );
        assert!(String::from_utf8(run(exec, "wf:shapeat").unwrap()).unwrap().contains("title"), "{label} control");
    }

    // Damage the object's state file (the FsStore keys it by the sha256 of the path).
    let state = dir.path().join("objects").join(format!("{}.json", crate::store::sha256_hex(b"wf/doc")));
    let state = if state.exists() { state } else { find_state_file(dir.path(), "hello") };
    std::fs::write(&state, b"{ this is not json").unwrap();

    for (label, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        for (name, _) in verbs {
            match run(exec, name) {
                Err(e) => assert_eq!(invoke_status(e), 503, "{label} {name}"),
                Ok(out) => panic!(
                    "{label} {name}: a damaged stored object must fail the invocation 503, the verb saw {:?}",
                    String::from_utf8_lossy(&out)
                ),
            }
        }
    }
}

/// The state file under `root` that holds `needle` (the layout is the store's business).
fn find_state_file(root: &std::path::Path, needle: &str) -> std::path::PathBuf {
    fn walk(d: &std::path::Path, needle: &str, out: &mut Option<std::path::PathBuf>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, needle, out);
            } else if std::fs::read_to_string(&p).is_ok_and(|s| s.contains(needle))
                && p.extension().is_some_and(|x| x == "json")
            {
                out.get_or_insert(p);
            }
        }
    }
    let mut out = None;
    walk(root, needle, &mut out);
    out.expect("the seeded object's state file")
}

// =====================================================================================
// restact#1117: lenient reads on the inherited-value walk and the policy walk
// =====================================================================================

/// Route family `inh/{g}/{id}`: `color` is declared `inherit`, public to read. `inh` (the far holder)
/// stores `color=red`; `inh/g1` (the nearer ancestor) stores no `color`; `inh/g1/o1` is the object.
/// The handler reads `color` through the bound `get`.
fn inherit_exec(policy_inheritance: bool) -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    inherit_exec_on(Arc::new(MemStore::new()), "inh", policy_inheritance)
}

/// [`inherit_exec`] over any store, under the route family `<family>/{g}/{id}` (the PostgreSQL leg).
pub(crate) fn inherit_exec_on(
    inner: Arc<dyn Store>,
    family: &str,
    policy_inheritance: bool,
) -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    let store = FaultStore::new(inner);
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("build executor");
    exec.set_policy_inheritance(policy_inheritance);
    let exec = Arc::new(exec);
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.data_properties = vec![PropertyDef {
        name: "color".into(),
        scope: PropScope::Instance,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: true,
        acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
    }];
    let handler: NativeHandler =
        Arc::new(|ctx: &mut NativeCtx| Ok(ctx.get("color")?.unwrap_or_else(|| "<none>".into()).into_bytes()));
    exec.register_native_verb(&format!("{family}/{{g}}/{{id}}:run"), spec, handler);
    seed(&exec, family, "alice", &[("color", "red")]);
    seed(&exec, &format!("{family}/g1"), "alice", &[("note", "near")]);
    seed(&exec, &format!("{family}/g1/o1"), "alice", &[("title", "t")]);
    (store, exec)
}

/// A store fault on a NEARER ancestor of the inherited-value walk fails `get-at` as unavailable; the
/// walk never continues to the farther holder (whose value is the wrong answer, not a fallback).
fn get_at_inherited_walk_fault_on_a_nearer_ancestor_fails_503_not_the_farther_holders_value() {
    let (store, exec) = inherit_exec(false);
    let mut st = frame(&exec, "alice");
    let v = st.get_at("inh/g1/o1".into(), "color".into()).out().expect("control");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("red"), "control: the far holder's value inherits");

    store.fail_get_attrs("inh/g1");
    let before = store.injected();
    match st.get_at("inh/g1/o1".into(), "color".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(v) => panic!("a store error on a nearer ancestor must fail the read, got {v:?}"),
    }
    assert!(store.injected() > before, "the injected ancestor fault never fired");
    store.heal();
    let v = st.get_at("inh/g1/o1".into(), "color".into()).out().expect("healed");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("red"));
}

/// The bound `get` of an inherited property takes the same fail-closed rule.
fn bound_get_inherited_walk_fault_on_a_nearer_ancestor_fails_503_not_the_farther_holders_value() {
    let (store, exec) = inherit_exec(false);
    assert_eq!(run(&exec, "inh/g1/o1").expect("control"), "red");

    store.fail_get_attrs("inh/g1");
    let before = store.injected();
    match run(&exec, "inh/g1/o1") {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(v) => panic!("a store error on a nearer ancestor must fail the invocation, got {v:?}"),
    }
    assert!(store.injected() > before, "the injected ancestor fault never fired");
}

/// A fault that hits once (a flapping connection) is still a fault: the walk does not retry past it.
fn get_at_inherited_walk_one_shot_fault_fails_503() {
    let (store, exec) = inherit_exec(false);
    let mut st = frame(&exec, "alice");
    store.fail_get_attrs_nth("inh/g1", 1);
    match st.get_at("inh/g1/o1".into(), "color".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(v) => panic!("a one-shot ancestor fault must fail the read, got {v:?}"),
    }
    assert_eq!(store.injected(), 1, "the one-shot fault never fired");
}

/// Seed the policy fixture: `ws` an owner-only marked anchor, `ws/p1` alice's policy-less child.
fn policy_walk_exec() -> (Arc<FaultStore>, Arc<WasmtimeExecutor>) {
    let (store, exec) = inherit_exec(true);
    let anchor = r#"{"inherit":true,"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
    store.put_attrs("ws", &attrs(&[("$owner", "alice"), ("$policy", anchor)])).unwrap();
    seed(&exec, "ws/p1", "alice", &[("body", "v")]);
    (store, exec)
}

/// `get-at` whose governing policy cannot be resolved because the anchor walk hit a STORE error is a
/// fault (503), as `get-bytes` is, not "no value".
fn get_at_governing_policy_store_fault_fails_503_not_no_value() {
    let (store, exec) = policy_walk_exec();
    let mut st = frame(&exec, "alice");
    let v = st.get_at("ws/p1".into(), "body".into()).out().expect("control");
    assert_eq!(v.as_ref().map(text).as_deref(), Some("v"), "control: the owner reads it");
    // Pin: a denial is still "no value", not a fault.
    let mut bob = frame(&exec, "bob");
    assert!(bob.get_at("ws/p1".into(), "body".into()).out().expect("a denial is not a fault").is_none());

    for who in ["alice", "bob"] {
        let mut f = frame(&exec, who);
        store.fail_get_attrs("ws");
        let before = store.injected();
        match f.get_at("ws/p1".into(), "body".into()).out() {
            Err(e) => assert_eq!(status_of(e), 503, "{who}"),
            Ok(v) => panic!("{who}: a store error on the policy walk must fail the read, got {v:?}"),
        }
        assert!(store.injected() > before, "{who}: the injected anchor fault never fired");
        store.heal();
    }
    // A one-shot fault on the walk is a fault too.
    let before = store.injected();
    store.fail_get_attrs_nth("ws", 1);
    match st.get_at("ws/p1".into(), "body".into()).out() {
        Err(e) => assert_eq!(status_of(e), 503),
        Ok(v) => panic!("a one-shot policy-walk fault must fail the read, got {v:?}"),
    }
    assert_eq!(store.injected(), before + 1, "the one-shot fault never fired");
}

/// A MALFORMED policy record is data a record's owner controls, not a store fault: `get-at` answers
/// "no value" (deny-all) and the parent's `shape-at` stays available, so a child's owner cannot make
/// the parent unavailable for everyone.
fn get_at_and_shape_at_malformed_policy_record_is_no_value_never_a_trap() {
    // A malformed record on the governing anchor.
    let (store, exec) = policy_walk_exec();
    store.put_attrs("ws", &attrs(&[("$owner", "alice"), ("$policy", "{not json")])).unwrap();
    for who in ["alice", "bob"] {
        let mut f = frame(&exec, who);
        let v = f.get_at("ws/p1".into(), "body".into()).out().expect("a malformed anchor is not a fault");
        assert!(v.is_none(), "{who}: a malformed anchor policy denies: {v:?}");
    }

    // A malformed record on a child: the child reads as no value, the parent's shape stays available.
    let (store, exec) = policy_walk_exec();
    store.put_attrs("ws/bad", &attrs(&[("$owner", "mallory"), ("body", "x"), ("$policy", "{not json")])).unwrap();
    for who in ["alice", "bob", "mallory"] {
        let mut f = frame(&exec, who);
        let v = f.get_at("ws/bad".into(), "body".into()).out().expect("a malformed child policy is not a fault");
        assert!(v.is_none(), "{who}: a malformed child policy denies: {v:?}");
        let shape =
            f.shape_at("ws".into()).out().expect("a child's malformed policy must not trap the parent's shape-at");
        if who == "alice" {
            assert!(shape.children.iter().any(|c| c == "ws/p1"), "the healthy child still lists: {:?}", shape.children);
        }
    }
    assert_eq!(store.injected(), 0, "no store fault is involved in the malformed-record pins");
}

/// A compare-and-set whose observed value rides the inherited walk: a fault on the nearer holder
/// fails the write 503 and stores nothing, never comparing against the farther holder's value.
fn set_at_if_inherited_walk_fault_is_503_and_writes_nothing() {
    let (store, exec) = inherit_exec(false);
    store.put_attrs("inh/g1", &attrs(&[("$owner", "alice"), ("note", "near"), ("color", "blue")])).unwrap();
    let alice = principal("alice");
    store.fail_get_attrs("inh/g1");
    let before = store.injected();
    let err = exec
        .object_set_at_if("inh/g1/o1", "color", "\"green\"".into(), Some("\"red\"".into()), &alice)
        .expect_err("a faulted nearer holder must fail the compare-and-set");
    assert_eq!(invoke_status(err), 503);
    assert!(store.injected() > before, "the injected ancestor fault never fired");
    store.heal();
    assert!(!store.get_attrs("inh/g1/o1").unwrap().contains_key("color"), "nothing may be written");
    let err = exec
        .object_set_at_if("inh/g1/o1", "color", "\"green\"".into(), Some("\"red\"".into()), &alice)
        .expect_err("healed: the visible value is the nearer holder's, so the stale expected value conflicts");
    assert_eq!(invoke_status(err), 412);
}

/// The lazy inherited read (a member only ANOTHER verb declares `inherit`) takes the same rule.
fn bound_get_lazy_inherited_walk_fault_fails_503() {
    let (store, exec) = inherit_exec(false);
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    let handler: NativeHandler =
        Arc::new(|ctx: &mut NativeCtx| Ok(ctx.get("color")?.unwrap_or_else(|| "<none>".into()).into_bytes()));
    exec.register_native_verb("inh/{g}/{id}:other", spec, handler);
    let go = || {
        exec.invoke("inh/g1/o1:other", Some(VerbKind::Action), &principal("alice"), Vec::new())
            .map(|b| String::from_utf8(b).unwrap())
    };
    assert_eq!(go().expect("control"), "red");
    store.fail_get_attrs("inh/g1");
    let before = store.injected();
    match go() {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(v) => panic!("a store error on a nearer ancestor must fail the lazy read, got {v:?}"),
    }
    assert!(store.injected() > before, "the injected ancestor fault never fired");
}

/// `get-bytes` under a governing policy: a one-shot fault on the anchor walk is a fault, not "no value"
/// for a reader the policy admits.
fn get_bytes_one_shot_policy_walk_fault_is_503_not_no_value() {
    let (store, exec) = policy_walk_exec();
    let alice = principal("alice");
    exec.object_put_blob("ws/b1", &alice, "text/plain", b"hello".to_vec(), None).expect("seed blob");
    assert!(exec.object_get_blob_checked("ws/b1", &alice).expect("control").is_some());
    let before = store.injected();
    store.fail_get_attrs_nth("ws", 1);
    match exec.object_get_blob_checked("ws/b1", &alice) {
        Err(e) => assert_eq!(invoke_status(e), 503),
        Ok(v) => panic!("a one-shot policy-walk fault must fail get-bytes, got {:?}", v.map(|(t, _)| t)),
    }
    assert_eq!(store.injected(), before + 1, "the one-shot fault never fired");
}

/// The inherited-value walk under process isolation: the worker reads the ancestor through its own
/// `FsStore`, so the fault is a real one, an ancestor's state file that no longer parses. A bound JS
/// `get` of an inherited property answers 503 in the worker exactly as in-process, never the
/// farther holder's value. Needs the QuickJS runner (skips otherwise).
#[test]
fn resolve_budget_and_foreign_property_faults() {
    crate::tests::test_support::run_cases!(
        resolve_budget_store_fault_is_unavailable_not_unconfigured,
        bound_get_of_a_foreign_shared_property_store_fault_fails_the_invocation_503,
        shape_at_listing_store_fault_fails_the_invocation_503_not_an_empty_children_list,
        foreign_write_store_fault_is_503_and_never_quotes_the_store_error,
        buffered_foreign_write_store_fault_is_unavailable_and_logged,
    );
}

#[test]
fn inherited_walk_get_at_and_bound_get_faults() {
    crate::tests::test_support::run_cases!(
        get_at_inherited_walk_fault_on_a_nearer_ancestor_fails_503_not_the_farther_holders_value,
        bound_get_inherited_walk_fault_on_a_nearer_ancestor_fails_503_not_the_farther_holders_value,
        get_at_inherited_walk_one_shot_fault_fails_503,
    );
}

#[test]
fn inherited_walk_policy_and_malformed_record_faults() {
    crate::tests::test_support::run_cases!(
        get_at_governing_policy_store_fault_fails_503_not_no_value,
        get_at_and_shape_at_malformed_policy_record_is_no_value_never_a_trap,
    );
}

#[test]
fn inherited_walk_set_at_if_lazy_and_get_bytes_faults() {
    crate::tests::test_support::run_cases!(
        set_at_if_inherited_walk_fault_is_503_and_writes_nothing,
        bound_get_lazy_inherited_walk_fault_fails_503,
        get_bytes_one_shot_policy_walk_fault_is_503_not_no_value,
    );
}

/// The inherited-value walk under process isolation: the worker reads the ancestor through its own
/// `FsStore`, so the fault is a real one, an ancestor's state file that no longer parses. A bound JS
/// `get` of an inherited property answers 503 in the worker exactly as in-process, never the
/// farther holder's value. Needs the QuickJS runner (skips otherwise).
#[test]
fn worker_reports_inherited_walk_store_fault_as_503() {
    use crate::executors::Executor;
    use crate::process_exec::ProcessExecutor;
    use crate::store::FsStore;

    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    let Ok(js_runner) = std::fs::read(js) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js-runner.wasm");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    let inproc =
        WasmtimeExecutor::new(Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap())).unwrap();
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().page_token_key(&[7u8; 32]).unwrap();
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    pe.register_script_runtime("text/javascript", &js_runner).expect("register js runner");
    inproc.register_script_runtime("text/javascript", &js_runner).expect("register js runner");

    let alice = principal("alice");
    for (path, pairs) in [("inh", ("color", "red")), ("inh/g1", ("note", "near")), ("inh/g1/o1", ("title", "t"))] {
        inproc.object_put(path, &alice, attrs(&[pairs]), None).expect("seed");
    }
    let route = "inh/{g}/{id}:read";
    for exec in [&pe as &dyn Executor, &inproc as &dyn Executor] {
        let opts = DeployOptions {
            kind: VerbKind::Action,
            limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
            allowed_calls: HashSet::new(),
            source_media_type: "text/javascript".to_string(),
            policy: crate::policy::Policy::default_for("alice"),
            grant_compose: false,
            grant_data: true,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            schemas: Default::default(),
            requires: Vec::new(),
            http: None,
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        };
        let src = r#"function invoke(i){ const v = obj.get("color"); return v === null || v === undefined ? "<none>" : String(v); }"#;
        exec.deploy_source(route, src.as_bytes(), opts).unwrap_or_else(|e| panic!("deploy: {e:?}"));
        let prop = crate::store::PropertyDefRecord {
            name: "color".into(),
            scope: "instance".into(),
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: true,
            acl: crate::store::AclRecord { read: vec!["public".into()], write: vec!["public".into()] },
        };
        let wrote = exec.set_properties(route, vec![prop], None, None);
        assert!(matches!(wrote, Some(Ok(crate::executors::PropsWrite::Saved(_)))), "declare color");
    }
    let run = |exec: &dyn Executor| exec.invoke("inh/g1/o1:read", Some(VerbKind::Action), &alice, Vec::new());
    for (label, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        assert_eq!(run(exec).unwrap_or_else(|e| panic!("{label} control: {e:?}")), b"red", "{label} control");
    }

    let state = dir.path().join("objects").join(format!("{}.json", crate::store::sha256_hex(b"inh/g1")));
    let state = if state.exists() { state } else { find_state_file(dir.path(), "near") };
    std::fs::write(&state, b"{ this is not json").unwrap();

    for (label, exec) in [("process-isolation", &pe as &dyn Executor), ("in-process", &inproc as &dyn Executor)] {
        match run(exec) {
            Err(e) => assert_eq!(invoke_status(e), 503, "{label}"),
            Ok(out) => panic!(
                "{label}: a damaged ancestor must fail the invocation 503, the verb saw {:?}",
                String::from_utf8_lossy(&out)
            ),
        }
    }
}
