//! The invocation write scope at every write site (ADR-0187): outside the scope a write is refused
//! `forbidden` with one fixed sentence, decided from the target's path before anything stored there is read (an
//! existing, an absent and an unreadable target answer alike, and a record that cannot be read does not change the
//! answer), inside the scope the write is unchanged, and the commit re-checks what the call-time checks decided.
//!
//! The foreign-path sites run at both consistency levels; `scripts/verb-contract-test.sh` drives the same cells over
//! HTTP for Wasm, JavaScript and the isolation worker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::*;
use crate::policy::{Policy, PropAcl, Subject};
use crate::store::MemStore;
use crate::tests::fault_store_tests::FaultStore;
use crate::write_scope::{invoke_write_scope, with_invoke_write_scope, TreeWriteScope, WriteScope, REFUSAL};
use rest_act::plugin::event::Host as _;
use rest_act::plugin::object::Host as _;
use serde_json::json;

struct Fx {
    store: Arc<FaultStore>,
    exec: Arc<WasmtimeExecutor>,
}

fn fx(atomic: bool) -> Fx {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    Fx { store, exec: Arc::new(exec) }
}

fn attrs(pairs: &[(&str, &str)]) -> crate::store::Attrs {
    pairs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect()
}

impl Fx {
    fn seed(&self, path: &str, owner: &str, pairs: &[(&str, &str)]) {
        self.exec
            .object_put(path, &principal(owner), attrs(pairs), None)
            .unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
    }

    /// Bob's objects of every kind a stranger's write meets, and alice's own.
    fn seed_all(&self) {
        self.seed("ws/in/doc", "alice", &[("k", "v")]);
        self.seed("ws/out/theirs", "bob", &[("k", "v")]);
        self.seed("ws/out/private", "bob", &[("k", "v"), ("$policy", r#"{"read":["sub:bob"],"write":["sub:bob"]}"#)]);
        self.seed("ws/out/open", "bob", &[("k", "v"), ("$policy", r#"{"read":["public"],"write":["public"]}"#)]);
    }

    /// A frame running as alice, holding the `object` grant, bound to `ws/in/doc`.
    fn alice(&self, scope: Option<&str>) -> HostState {
        let mut st = frame(&self.exec, "alice");
        st.data = Some(bound("ws/in/doc", "ws/in/doc", &[("$owner", "alice"), ("k", "v")], false));
        st.write_scope = scope.map(|s| scoped(s, &st.principal));
        st
    }
}

fn scope(text: &str) -> Arc<WriteScope> {
    Arc::new(WriteScope::parse_value(text).expect("a valid scope"))
}

fn scoped(text: &str, root: &Principal) -> Arc<TreeWriteScope> {
    Arc::new(TreeWriteScope::new(scope(text), root))
}

pub(super) fn bound(path: &str, def: &str, stored: &[(&str, &str)], pending: bool) -> ObjData {
    let a = attrs(stored);
    ObjData {
        object_path: path.to_string(),
        def_path: def.to_string(),
        instance_attrs: a.clone(),
        stored_instance: a,
        shared_attrs: BTreeMap::new(),
        shared_loaded: true,
        seen_shared: BTreeMap::new(),
        shared_reads_differ: false,
        wrote_instance: HashSet::new(),
        wrote_shared: HashSet::new(),
        blob_holds: HashMap::new(),
        foreign: BTreeMap::new(),
        pending_create: pending,
        ancestry_checked: None,
        inherited: BTreeMap::new(),
        inherited_bytes: 0,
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
    }
}

const OUTSIDE: [&str; 4] = ["ws/out/theirs", "ws/out/private", "ws/out/open", "ws/out/absent"];

fn refused(r: std::result::Result<(), InvocationError>, what: &str) {
    match r {
        Err(e) => assert_eq!((e.code.as_str(), e.message.as_str()), ("forbidden", REFUSAL), "{what}"),
        Ok(()) => panic!("{what}: the write went through outside the scope"),
    }
}

fn trapped(r: wasmtime::Result<std::result::Result<(), InvocationError>>) -> std::result::Result<(), InvocationError> {
    r.expect("no trap")
}

/// Every target outside the scope answers the one refusal; nothing is read at any of them (the log is unchanged, and
/// a fault armed on each is never hit); nothing is written or buffered; with no scope the same call reaches the
/// targets that admit it; inside the scope it succeeds.
fn foreign_site(
    atomic: bool,
    name: &str,
    op: impl Fn(&mut HostState, &str) -> std::result::Result<(), InvocationError>,
) {
    let f = fx(atomic);
    f.seed_all();
    let mut st = f.alice(Some("\"ws/in\""));
    let reads = f.store.get_attrs_log().len();
    for t in OUTSIDE {
        refused(op(&mut st, t), &format!("{name} {t} atomic={atomic}"));
    }
    assert_eq!(f.store.get_attrs_log().len(), reads, "{name}: a refused write reads nothing at the target");
    for t in OUTSIDE {
        f.store.fail_get_attrs(t);
    }
    let injected = f.store.injected();
    for t in OUTSIDE {
        refused(op(&mut st, t), &format!("{name} {t} with the record unreadable"));
    }
    assert_eq!(f.store.injected(), injected, "{name}: no read, so no fault was hit");
    f.store.heal();
    assert!(st.data.as_ref().unwrap().foreign.is_empty(), "{name}: nothing was buffered");
    assert!(f.store.get_attrs("ws/out/absent").unwrap().is_empty(), "{name}: nothing was created");
    assert_eq!(f.store.get_attrs("ws/out/open").unwrap().get("k"), Some(&json!("v")), "{name}: nothing was changed");

    // The control: unscoped, the call reaches a target that admits it, so the refusal above was the scope's.
    let mut free = f.alice(None);
    op(&mut free, "ws/out/open").unwrap_or_else(|e| panic!("{name}: unscoped control: {e:?}"));
    // Inside the scope the call is unchanged.
    let mut inside = f.alice(Some("\"ws/in\""));
    op(&mut inside, "ws/in/doc").unwrap_or_else(|e| panic!("{name}: inside the scope: {e:?}"));
}

fn both_levels(name: &str, op: impl Fn(&mut HostState, &str) -> std::result::Result<(), InvocationError> + Copy) {
    for atomic in [false, true] {
        foreign_site(atomic, name, op);
    }
}

#[test]
fn set_at_outside_the_scope_is_refused_before_any_read() {
    both_levels("set-at", |st, t| st.set_at_value(t.to_string(), "k".into(), json!("w"), false));
}

#[test]
fn set_at_creating_outside_the_scope_creates_nothing() {
    for atomic in [false, true] {
        let f = fx(atomic);
        f.seed_all();
        let mut st = f.alice(Some("\"ws/in\""));
        refused(st.set_at_value("ws/out/new/deeper".into(), "k".into(), json!("w"), false), "creating set-at");
        assert!(f.store.get_attrs("ws/out/new/deeper").unwrap().is_empty());
        assert!(st.data.as_ref().unwrap().foreign.is_empty());
        // An unscoped call creates it, which is what the scope forbids.
        let mut free = f.alice(None);
        free.set_at_value("ws/out/new/deeper".into(), "k".into(), json!("w"), false).expect("control creates");
    }
}

#[test]
fn set_at_if_outside_the_scope_is_refused_before_any_read() {
    // The conditional level only: the atomic level refuses a compare-and-swap for every target (ADR-0046).
    foreign_site(false, "set-at-if", |st, t| {
        st.set_at_if_value(t.to_string(), "k".into(), json!("w"), Some(json!("v")))
    });
}

#[test]
fn remove_at_outside_the_scope_is_refused_before_any_read() {
    both_levels("remove-at", |st, t| trapped(st.remove_at(t.to_string(), "k".into())));
}

#[test]
fn set_bytes_at_outside_the_scope_is_refused_before_any_read() {
    both_levels("set-bytes-at", |st, t| trapped(st.set_bytes_at(t.to_string(), "image/png".into(), vec![1, 2, 3])));
}

#[test]
fn set_subject_at_outside_the_scope_is_refused_before_any_read() {
    both_levels("set-subject-at", |st, t| trapped(st.set_subject_at(t.to_string(), "k".into())));
}

/// The bound object in three states: stored and readable only by its owner's default policy, stored and hidden from
/// the caller, and not stored at all. The refusal does not tell them apart.
type Stored = Vec<(&'static str, &'static str)>;
type SiteOp = Box<dyn Fn(&mut HostState) -> std::result::Result<(), InvocationError>>;

fn bound_states() -> [(&'static str, Stored, bool); 3] {
    [
        ("stored", vec![("$owner", "bob"), ("k", "v")], false),
        (
            "hidden",
            vec![("$owner", "bob"), ("k", "v"), ("$policy", r#"{"read":["sub:bob"],"write":["sub:bob"]}"#)],
            false,
        ),
        ("absent", vec![], true),
    ]
}

fn bound_site(name: &str, op: impl Fn(&mut HostState) -> std::result::Result<(), InvocationError>) {
    for atomic in [false, true] {
        let f = fx(atomic);
        for (state, stored, pending) in bound_states() {
            let mut st = f.alice(Some("\"ws/in\""));
            st.data = Some(bound("ws/out/theirs", "ws/out/theirs", &stored, pending));
            refused(op(&mut st), &format!("{name} on a {state} bound object, atomic={atomic}"));
            let d = st.data.as_ref().unwrap();
            assert!(d.wrote_instance.is_empty() && d.wrote_shared.is_empty(), "{name} {state}: nothing was buffered");
        }
        // Inside the scope the same call is unchanged.
        let mut st = f.alice(Some("\"ws/in\""));
        op(&mut st).unwrap_or_else(|e| panic!("{name}: inside the scope, atomic={atomic}: {e:?}"));
        let mut free = f.alice(None);
        free.data = Some(bound("ws/out/theirs", "ws/out/theirs", &[("$owner", "alice"), ("k", "v")], false));
        op(&mut free).unwrap_or_else(|e| panic!("{name}: unscoped control, atomic={atomic}: {e:?}"));
    }
}

#[test]
fn a_bound_set_outside_the_scope_is_refused() {
    bound_site("set", |st| st.set_value("k".into(), json!("w"), false));
}

#[test]
fn a_bound_set_at_of_the_bound_path_is_decided_as_a_set() {
    bound_site("set-at of the bound path", |st| {
        let p = st.data.as_ref().unwrap().object_path.clone();
        st.set_at_value(p, "k".into(), json!("w"), false)
    });
}

#[test]
fn a_bound_remove_outside_the_scope_is_refused() {
    bound_site("remove", |st| st.remove("k".into()));
}

#[test]
fn a_bound_remove_at_of_the_bound_path_is_decided_as_a_remove() {
    bound_site("remove-at of the bound path", |st| {
        let p = st.data.as_ref().unwrap().object_path.clone();
        trapped(st.remove_at(p, "k".into()))
    });
}

#[test]
fn a_bound_set_bytes_outside_the_scope_is_refused() {
    bound_site("set-bytes", |st| trapped(st.set_bytes("image/png".into(), vec![1, 2, 3])));
}

#[test]
fn a_bound_set_bytes_at_of_the_bound_path_is_decided_as_set_bytes() {
    bound_site("set-bytes-at of the bound path", |st| {
        let p = st.data.as_ref().unwrap().object_path.clone();
        trapped(st.set_bytes_at(p, "image/png".into(), vec![1, 2, 3]))
    });
}

#[test]
fn a_bound_set_subject_outside_the_scope_is_refused() {
    bound_site("set-subject", |st| trapped(st.set_subject("k".into())));
}

#[test]
fn a_none_scope_refuses_every_write() {
    let f = fx(false);
    f.seed_all();
    let mut st = f.alice(None);
    st.write_scope = Some(scoped("none", &st.principal));
    refused(st.set_value("k".into(), json!("w"), false), "bound set");
    refused(st.set_at_value("ws/in/doc2".into(), "k".into(), json!("w"), false), "set-at");
    refused(st.remove("k".into()), "remove");
    st.effective.event = true;
    refused(trapped(st.publish("ws/in/doc".into(), "changed".into(), "{}".into())), "publish");
    assert_eq!(st.get_value("k".into()).unwrap(), Some(json!("v")), "reads are not scoped");
}

fn shared_fixture(f: &Fx) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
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
    f.exec.register_native_verb("inv/{id}:run", spec, Arc::new(|_| Ok(Vec::new())));
}

#[test]
fn a_shared_scoped_member_is_decided_by_the_object_it_is_declared_on() {
    for atomic in [false, true] {
        let f = fx(atomic);
        shared_fixture(&f);
        let site = |scope: &str, op: &dyn Fn(&mut HostState) -> std::result::Result<(), InvocationError>| {
            let mut st = f.alice(Some(scope));
            st.data = Some(bound("inv/o1", "inv/{id}", &[("$owner", "alice")], false));
            let r = op(&mut st);
            (r, st)
        };
        let ops: [(&str, SiteOp); 2] = [
            ("set", Box::new(|st| st.set_value("cnt".into(), json!("1"), false))),
            ("remove", Box::new(|st| st.remove("cnt".into()))),
        ];
        for (name, op) in &ops {
            // The bound object is inside the scope, but the shared value lives on the definition object: outside it.
            let (r, st) = site("\"inv/o1\"", op.as_ref());
            refused(r, &format!("shared {name}, a scope naming only the bound object, atomic={atomic}"));
            assert!(st.data.as_ref().unwrap().wrote_shared.is_empty());
            // An ancestor of the definition object holds it.
            let (r, st) = site("\"inv\"", op.as_ref());
            r.unwrap_or_else(|e| panic!("shared {name}, an ancestor scope, atomic={atomic}: {e:?}"));
            assert!(st.data.as_ref().unwrap().wrote_shared.contains("cnt"));
            // A plain (instance) write of the same object is unaffected by the shared rule.
        }
        let mut st = f.alice(Some("\"inv/o1\""));
        st.data = Some(bound("inv/o1", "inv/{id}", &[("$owner", "alice")], false));
        st.set_value("other".into(), json!("1"), false)
            .expect("an undeclared member lands on the bound object, inside the scope");
    }
}

fn events_fx(enabled: bool) -> Fx {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_events_enabled(enabled);
    Fx { store, exec: Arc::new(exec) }
}

fn http_frame() -> crate::http_verb::frame::HttpFrame {
    use crate::http_verb::frame::{FrameRules, HttpFrame};
    use crate::http_verb::response::RedirectGrant;
    HttpFrame::synthetic(VerbKind::Action).with_rules(Some(FrameRules {
        kind: VerbKind::Action,
        verb_name: None,
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: Vec::new(),
    }))
}

#[test]
fn a_publish_outside_the_scope_leaves_no_trace() {
    for enabled in [true, false] {
        for http in [false, true] {
            let f = events_fx(enabled);
            // Stored ahead of the invocation scope and the mark, so its onCreate counts in neither.
            f.seed("ws/in/topic", "alice", &[("k", "v")]);
            let _tree = crate::events::InvocationEventScope::enter();
            let mut st = f.alice(Some("\"ws/in\""));
            st.effective.event = true;
            st.http = http.then(http_frame);
            let mark = f.exec.ctx().event_bus.replay_mark();
            let charged = crate::events::invocation_event_bytes();
            let case = format!("events enabled={enabled}, http frame={http}");
            refused(trapped(st.publish("ws/out/topic".into(), "changed".into(), r#"{"a":1}"#.into())), &case);
            assert_eq!(f.exec.ctx().event_bus.replay_mark(), mark, "{case}: not retained");
            assert_eq!(crate::events::invocation_event_bytes(), charged, "{case}: not charged to the invocation");
            if let Some(h) = st.http.as_mut() {
                assert!(h.take_events().is_empty(), "{case}: not buffered for the commit");
            }
            // The scope bounds the topic as it does an object: a prefix of it does not hold it, a boundary-sharing sibling neither.
            refused(
                trapped(st.publish("ws/inside".into(), "changed".into(), "{}".into())),
                &format!("{case}: a sibling prefix"),
            );
            // Inside the scope the call is unchanged.
            trapped(st.publish("ws/in/topic".into(), "changed".into(), "{}".into()))
                .unwrap_or_else(|e| panic!("{case}: {e:?}"));
            assert!(crate::events::invocation_event_bytes() > charged, "{case}: an admitted publish is charged");
            match st.http.as_mut() {
                Some(h) => assert_eq!(
                    h.take_events().len(),
                    usize::from(enabled),
                    "{case}: an HTTP frame buffers it, unless events are off"
                ),
                None if enabled => assert_ne!(f.exec.ctx().event_bus.replay_mark(), mark, "{case}: retained"),
                None => assert_eq!(f.exec.ctx().event_bus.replay_mark(), mark, "{case}: events are off"),
            }
        }
    }
}

#[test]
fn a_function_still_answers_the_purity_refusal_before_the_scope() {
    let f = fx(false);
    f.seed_all();
    let mut st = f.alice(Some("\"ws/in\""));
    st.kind = VerbKind::Function;
    st.effective.event = true;
    let code = |r: std::result::Result<(), InvocationError>| r.unwrap_err().code;
    assert_eq!(code(st.set_at_value("ws/out/theirs".into(), "k".into(), json!("w"), false)), "forbidden-side-effect");
    assert_eq!(code(trapped(st.remove_at("ws/out/theirs".into(), "k".into()))), "forbidden-side-effect");
    assert_eq!(code(trapped(st.publish("ws/out/t".into(), "changed".into(), "{}".into()))), "forbidden-side-effect");
}

// ---- the commit re-checks what the call-time checks decided -------------------------------------------------

fn foreign_buf(wrote: &[&str]) -> ForeignBuf {
    ForeignBuf {
        attrs: attrs(&[("k", "w")]),
        stored: BTreeMap::new(),
        wrote: wrote.iter().map(|s| s.to_string()).collect(),
        pending_create: true,
        ancestry_checked: None,
        deleted: false,
        noted: u64::MAX,
        trail: Default::default(),
        compared: Default::default(),
    }
}

#[test]
fn the_commit_refuses_a_buffered_write_outside_the_scope_before_any_lock() {
    type Mk = fn(&mut ObjData);
    let cases: [(&str, Mk); 4] = [
        ("an instance write", |d| {
            d.instance_attrs.insert("k".into(), json!("w"));
            d.wrote_instance.insert("k".into());
        }),
        ("a shared write", |d| {
            d.shared_attrs.insert("k".into(), json!("w"));
            d.wrote_shared.insert("k".into());
        }),
        ("a foreign write", |d| {
            d.foreign.insert("ws/out/x".into(), foreign_buf(&["k"]));
        }),
        ("a staged blob", |d| {
            d.blob_holds.insert("ws/out/x".into(), ("alice".into(), 3, "sha".into()));
        }),
    ];
    for atomic in [false, true] {
        for (what, mk) in cases {
            let f = fx(atomic);
            let alice = principal("alice");
            let ts = TreeWriteScope::new(scope("\"ws/in\""), &alice);
            let mut d = bound("ws/out/x", "ws/out/{id}", &[], true);
            mk(&mut d);
            let reads = f.store.get_attrs_log().len();
            let r = persist_object_data_checked(&f.exec.ctx, &d, &alice, atomic, Some(&ts));
            assert!(matches!(&r, Err(InvokeError::Forbidden(m)) if m == REFUSAL), "{what}, atomic={atomic}: {r:?}");
            assert_eq!(f.store.get_attrs_log().len(), reads, "{what}: refused before the store is touched");
            assert!(f.store.get_attrs("ws/out/x").unwrap().is_empty(), "{what}: nothing was committed");
            assert!(
                f.store.get_attrs("ws/out/{id}").unwrap().is_empty()
                    && f.store.get_attrs("@shared/ws/out/{id}").unwrap().is_empty()
            );
        }
    }
}

#[test]
fn the_commit_admits_a_write_inside_the_scope_and_every_write_with_no_scope() {
    for atomic in [false, true] {
        let alice = principal("alice");
        let ts = TreeWriteScope::new(scope("\"ws/in\""), &alice);
        for scoped in [true, false] {
            let f = fx(atomic);
            let mut d = bound("ws/in/x", "ws/in/x", &[], true);
            d.instance_attrs.insert("k".into(), json!("w"));
            d.wrote_instance.insert("k".into());
            persist_object_data_checked(&f.exec.ctx, &d, &alice, atomic, scoped.then_some(&ts))
                .expect("inside the scope");
            assert_eq!(
                f.store.get_attrs("ws/in/x").unwrap().get("k"),
                Some(&json!("w")),
                "atomic={atomic} scoped={scoped}"
            );
        }
        let f = fx(atomic);
        let mut d = bound("ws/out/x", "ws/out/x", &[], true);
        d.instance_attrs.insert("k".into(), json!("w"));
        d.wrote_instance.insert("k".into());
        persist_object_data_checked(&f.exec.ctx, &d, &alice, atomic, None).expect("no scope: unchanged");
        assert_eq!(f.store.get_attrs("ws/out/x").unwrap().get("k"), Some(&json!("w")));
    }
}

#[test]
fn a_frame_the_scope_does_not_bind_is_not_refused() {
    // Every frame of a scoped tree runs as the scoping caller, so this is the defence in depth: the scope binds a
    // principal by its real subject, an anonymous root binds the anonymous frames under it, and only those.
    let alice = principal("alice");
    let ts = TreeWriteScope::new(scope("\"ws/in\""), &alice);
    assert!(ts.binds(&alice) && !ts.binds(&principal("bob")) && !ts.binds(&Principal::anonymous()));
    let anon = TreeWriteScope::new(scope("\"ws/in\""), &Principal::anonymous());
    assert!(anon.binds(&Principal::anonymous()) && !anon.binds(&alice));
    assert!(!anon.admits_owner("alice") && !ts.admits_owner("bob") && ts.admits_owner("alice"));
    assert!(ts.contains("ws/in") && ts.contains("ws/in/a") && !ts.contains("ws/inside") && !ts.contains("ws"));
    assert!(data::write_scope_refusal(Some(&ts), &principal("bob"), "ws/out").is_ok());
    assert!(data::write_scope_refusal(Some(&ts), &alice, "ws/out").is_err());
    assert!(data::write_scope_refusal(None, &alice, "ws/out").is_ok());
}

#[test]
fn a_refused_set_bytes_writes_no_blob() {
    let sha = crate::store::sha256_hex(&[1, 2, 3]);
    for atomic in [false, true] {
        let f = fx(atomic);
        f.seed_all();
        let mut st = f.alice(Some("\"ws/in\""));
        for t in OUTSIDE {
            refused(
                trapped(st.set_bytes_at(t.to_string(), "image/png".into(), vec![1, 2, 3])),
                &format!("set-bytes-at {t} atomic={atomic}"),
            );
        }
        st.data = Some(bound("ws/out/theirs", "ws/out/theirs", &[("$owner", "bob"), ("k", "v")], false));
        refused(trapped(st.set_bytes("image/png".into(), vec![1, 2, 3])), &format!("set-bytes atomic={atomic}"));
        assert!(
            matches!(f.store.get_blob_bounded(&sha, 100).unwrap(), crate::store::BlobRead::Missing),
            "atomic={atomic}: a refused set-bytes stored no blob"
        );

        // Control: the same bytes through an admitted in-scope call are stored under their sha256, so the check above can fail.
        let g = fx(atomic);
        g.seed_all();
        let mut inside = g.alice(Some("\"ws/in\""));
        trapped(inside.set_bytes_at("ws/in/doc".to_string(), "image/png".into(), vec![1, 2, 3]))
            .unwrap_or_else(|e| panic!("atomic={atomic}: inside the scope: {e:?}"));
        assert!(
            matches!(g.store.get_blob_bounded(&sha, 100).unwrap(), crate::store::BlobRead::Found(_)),
            "atomic={atomic}: control: an admitted set-bytes-at stores its blob"
        );
    }
}

// ---- native verbs, hooks -------------------------------------------------------------------------------------

type Outcomes = Arc<Mutex<Vec<(String, String)>>>;

fn code_of(r: std::result::Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.code, e.message),
    }
}

#[test]
fn a_native_verbs_writes_are_scoped_like_a_guests() {
    let f = fx(false);
    f.seed_all();
    f.seed("ws/out/topic", "alice", &[("k", "v")]);
    let out: Outcomes = Default::default();
    let o = out.clone();
    let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let note = |label: &str, r: std::result::Result<(), InvocationError>| {
            o.lock().unwrap().push((label.to_string(), code_of(r)))
        };
        note("set", ctx.set("k", "v1"));
        note("set-value", ctx.set_value("k", &json!(2)));
        note("set-at", ctx.set_at("ws/out/open", "k", "w"));
        note("set-value-at", ctx.set_value_at("ws/out/open", "k", &json!(3)));
        note("remove", ctx.remove("k"));
        note("remove-at", ctx.remove_at("ws/out/open", "k"));
        note("set-subject", ctx.set_subject("k"));
        note("set-subject-at", ctx.set_subject_at("ws/out/open", "k"));
        note("publish", ctx.publish("ws/out/topic", "changed", "{}"));
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    spec.granted_event = true;
    f.exec.register_native_verb("nv/{id}:go", spec, handler);
    let go = |sc: Option<&str>| {
        with_invoke_write_scope(sc.map(scope), || {
            f.exec.invoke("nv/1:go", Some(VerbKind::Action), &principal("alice"), Vec::new())
        })
    };
    let outcome = |label: &str| out.lock().unwrap().iter().find(|(l, _)| l == label).map(|(_, c)| c.clone()).unwrap();

    // The scope holds the bound object and nothing else: its own writes land, every write elsewhere is refused.
    go(Some("\"nv/1\"")).expect("the verb runs");
    for label in ["set", "set-value", "remove", "set-subject"] {
        assert_eq!(outcome(label), "ok", "{label}: a write to the bound object inside the scope");
    }
    for label in ["set-at", "set-value-at", "remove-at", "set-subject-at", "publish"] {
        assert_eq!(outcome(label), format!("forbidden: {REFUSAL}"), "{label}");
    }
    assert_eq!(f.store.get_attrs("ws/out/open").unwrap().get("k"), Some(&json!("v")), "nothing outside changed");
    out.lock().unwrap().clear();

    // Nothing the verb is bound to is inside "ws": its bound writes are refused too.
    go(Some("\"ws\"")).expect("the verb runs");
    for label in ["set", "set-value", "remove", "set-subject"] {
        assert_eq!(outcome(label), format!("forbidden: {REFUSAL}"), "{label}");
    }
    out.lock().unwrap().clear();

    // Control: with no scope the foreign write reaches bob's public-write object.
    go(None).expect("the verb runs");
    assert_eq!(outcome("set-at"), "ok");
    assert_eq!(outcome("publish"), "ok");
    assert!(invoke_write_scope().is_none());
}

#[test]
fn a_strangers_verb_composing_the_callers_own_runs_as_owner_verb_is_refused_at_the_write() {
    let f = fx(false);
    f.seed_all();
    let out: Outcomes = Default::default();
    // Alice's own runs_as=owner verb: entering it is admitted, so the write it makes is what the scope decides.
    let o = out.clone();
    let own: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        o.lock().unwrap().push(("own".to_string(), code_of(ctx.set_at("ws/out/open", "k", "w"))));
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    spec.runs_as_owner = true;
    f.exec.register_native_verb("al/{id}:own", spec, own);
    // Bob's verb, which runs as its caller and composes alice's.
    let o = out.clone();
    let stranger: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
        let r = ctx
            .compose("al/1:own", Vec::new())
            .map(|_| ())
            .map_err(|e| InvocationError { code: e.code, message: e.message });
        o.lock().unwrap().push(("compose".to_string(), code_of(r)));
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("bob"));
    spec.granted_compose = true;
    // Grants attenuate down a composition, so the caller's verb holds the object grant its callee needs.
    spec.granted_data = true;
    spec.allowed_calls.insert("*:own".to_string());
    f.exec.register_native_verb("st/{id}:go", spec, stranger);
    let go = |sc: Option<&str>| {
        with_invoke_write_scope(sc.map(scope), || {
            f.exec.invoke("st/1:go", Some(VerbKind::Action), &principal("alice"), Vec::new())
        })
    };
    let outcome = |label: &str| out.lock().unwrap().iter().find(|(l, _)| l == label).map(|(_, c)| c.clone()).unwrap();

    go(Some("\"ws/in\"")).expect("the stranger's verb runs");
    assert_eq!(outcome("own"), format!("forbidden: {REFUSAL}"), "the write is refused although alice owns the verb");
    assert_eq!(outcome("compose"), "ok", "entering the caller's own runs_as=owner verb is admitted");
    assert_eq!(f.store.get_attrs("ws/out/open").unwrap().get("k"), Some(&json!("v")), "nothing outside changed");

    // Control: with no scope the same chain writes bob's public-write object.
    out.lock().unwrap().clear();
    go(None).expect("the stranger's verb runs");
    assert_eq!(outcome("own"), "ok");
    assert_eq!(f.store.get_attrs("ws/out/open").unwrap().get("k"), Some(&json!("w")));
}

#[test]
fn a_hook_the_caller_registered_still_writes_outside_the_scope() {
    // ADR-0187 D11: a lifecycle hook runs under its registrant's authority and no request's scope binds it.
    let f = fx(false);
    f.seed("hk/1", "alice", &[("k", "v")]);
    let writer: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set("k", "changed")?;
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    f.exec.register_native_verb("hk/{id}:go", spec, writer);
    let hook: NativeHandler = Arc::new(|ctx: &mut NativeCtx| {
        ctx.set_at("hooked/elsewhere", "k", "by-hook")?;
        Ok(b"done".to_vec())
    });
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.granted_data = true;
    f.exec.register_native_verb("hk/{id}:onChange", spec, hook);

    let r = with_invoke_write_scope(Some(scope("\"hk/1\"")), || {
        f.exec.invoke("hk/1:go", Some(VerbKind::Action), &principal("alice"), Vec::new())
    });
    r.expect("the scoped write succeeds");
    assert_eq!(f.store.get_attrs("hk/1").unwrap().get("k"), Some(&json!("changed")));
    assert_eq!(
        f.store.get_attrs("hooked/elsewhere").unwrap().get("k"),
        Some(&json!("by-hook")),
        "the hook wrote outside the scope"
    );
}
