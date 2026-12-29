//! Every verb write function refuses a target below a secrets mount path at the call, at both consistency levels,
//! guest and native, with one code and sentence decided from the path alone (restactd#2531). The data plane is in
//! `tests/below_slot_tests.rs`; `scripts/verb-contract-test.sh` drives the isolation worker.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::*;
use crate::policy::{Policy, PropAcl, Subject};
use crate::store::MemStore;
use crate::tests::below_slot_tests::BELOW_TEXT;
use crate::tests::fault_store_tests::FaultStore;
use crate::write_scope::{TreeWriteScope, WriteScope, REFUSAL};
use rest_act::plugin::object::{Host as _, PropertyValue};
use serde_json::json;

const MOUNT: &str = "{t}/secrets/{n}";
const BOUND: &str = "ws/secrets/one/theirs";
const FOREIGN: [&str; 4] = [BOUND, "ws/secrets/one/private", "ws/secrets/one/absent", "ws/secrets/one/a/b"];

struct Fx {
    store: Arc<FaultStore>,
    exec: Arc<WasmtimeExecutor>,
}

fn fx(atomic: bool) -> Fx {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    exec.set_secrets_mount_pattern(Some(MOUNT.to_string()));
    Fx { store, exec: Arc::new(exec) }
}

fn attrs(pairs: &[(&str, &str)]) -> crate::store::Attrs {
    pairs.iter().map(|(k, v)| (k.to_string(), json!(v))).collect()
}

impl Fx {
    /// Stored past the write path, as data from before the mount was configured is.
    fn seed(&self, path: &str, pairs: &[(&str, &str)]) {
        self.store.put_attrs(path, &attrs(pairs)).expect("seed");
    }

    fn seed_all(&self) {
        self.seed(BOUND, &[("$owner", "alice"), ("k", "v")]);
        self.seed(
            "ws/secrets/one/private",
            &[("$owner", "bob"), ("k", "v"), ("$policy", r#"{"read":["sub:bob"],"write":["sub:bob"]}"#)],
        );
        self.seed("ws/secrets/one/a/b", &[("$owner", "alice"), ("k", "v")]);
    }

    fn alice(&self) -> HostState {
        let mut st = frame(&self.exec, "alice");
        st.data = Some(bound("ws/plain", "ws/plain", &[("$owner", "alice"), ("k", "v")], false));
        st
    }
}

fn bound(path: &str, def: &str, stored: &[(&str, &str)], pending: bool) -> ObjData {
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
    }
}

fn outcome(r: std::result::Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{}: {}", e.code, e.message),
    }
}

fn refusal() -> String {
    format!("invalid-input: {BELOW_TEXT}")
}

fn trapped(r: wasmtime::Result<std::result::Result<(), InvocationError>>) -> std::result::Result<(), InvocationError> {
    r.expect("no trap")
}

type Op = fn(&mut HostState, &str) -> std::result::Result<(), InvocationError>;

const FOREIGN_OPS: [(&str, Op, bool); 7] = [
    ("set-at", |st, t| st.set_at_value(t.to_string(), "k".into(), json!("w"), false), true),
    // The atomic level refuses a compare-and-swap for every target (ADR-0046).
    ("set-at-if", |st, t| st.set_at_if_value(t.to_string(), "k".into(), json!("w"), Some(json!("v"))), false),
    ("set-subject-at", |st, t| trapped(st.set_subject_at(t.to_string(), "k".into())), true),
    ("remove-at", |st, t| trapped(st.remove_at(t.to_string(), "k".into())), true),
    ("set-bytes-at", |st, t| trapped(st.set_bytes_at(t.to_string(), "image/png".into(), vec![1, 2, 3])), true),
    ("remove-bytes-at", |st, t| trapped(st.remove_bytes_at(t.to_string())), true),
    // A leading slash names the same object.
    (
        "set-at with a leading slash",
        |st, t| trapped(st.set_at(format!("/{t}"), "k".into(), PropertyValue::Text("w".into()))),
        true,
    ),
];

#[test]
fn every_write_by_path_below_a_slot_is_refused_at_the_call_without_a_read() {
    let mut wrong = Vec::new();
    for atomic in [false, true] {
        for (name, op, at_atomic) in FOREIGN_OPS {
            if atomic && !at_atomic {
                continue;
            }
            for t in FOREIGN {
                let f = fx(atomic);
                f.seed_all();
                let before = f.store.get_attrs(t).unwrap();
                let mut st = f.alice();
                f.store.fail_get_attrs(t);
                let injected = f.store.injected();
                let got = outcome(op(&mut st, t));
                let read = f.store.injected() != injected;
                f.store.heal();
                let buffered = !st.data.as_ref().unwrap().foreign.is_empty();
                let changed = f.store.get_attrs(t).unwrap() != before;
                if got != refusal() || read || buffered || changed {
                    wrong.push(format!(
                        "{name} {t} atomic={atomic}: {got} (read={read} buffered={buffered} changed={changed})"
                    ));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

type BoundOp = fn(&mut HostState) -> std::result::Result<(), InvocationError>;

fn here(st: &HostState) -> String {
    st.data.as_ref().unwrap().object_path.clone()
}

const BOUND_OPS: [(&str, BoundOp); 9] = [
    ("set", |st| st.set_value("k".into(), json!("w"), false)),
    ("set-at of the bound path", |st| {
        let p = here(st);
        st.set_at_value(p, "k".into(), json!("w"), false)
    }),
    ("remove", |st| st.remove("k".into())),
    ("remove-at of the bound path", |st| {
        let p = here(st);
        trapped(st.remove_at(p, "k".into()))
    }),
    ("set-subject", |st| trapped(st.set_subject("k".into()))),
    ("set-bytes", |st| trapped(st.set_bytes("image/png".into(), vec![1, 2, 3]))),
    ("set-bytes-at of the bound path", |st| {
        let p = here(st);
        trapped(st.set_bytes_at(p, "image/png".into(), vec![1, 2, 3]))
    }),
    ("remove-bytes", |st| st.remove_bytes()),
    ("remove-bytes-at of the bound path", |st| {
        let p = here(st);
        trapped(st.remove_bytes_at(p))
    }),
];

/// Stored and the caller's, stored and hidden from the caller, and not stored.
type Stored = &'static [(&'static str, &'static str)];
const STATES: [(&str, Stored, bool); 3] = [
    ("existing", &[("$owner", "alice"), ("k", "v")], false),
    ("hidden", &[("$owner", "bob"), ("k", "v"), ("$policy", r#"{"read":["sub:bob"],"write":["sub:bob"]}"#)], false),
    ("absent", &[], true),
];

#[test]
fn every_write_to_a_bound_object_below_a_slot_is_refused_at_the_call() {
    let mut wrong = Vec::new();
    for atomic in [false, true] {
        for (name, op) in BOUND_OPS {
            for (state, stored, pending) in STATES {
                let f = fx(atomic);
                let mut st = f.alice();
                st.data = Some(bound(BOUND, BOUND, stored, pending));
                if !stored.is_empty() {
                    f.seed(BOUND, stored);
                }
                let got = outcome(op(&mut st));
                let d = st.data.as_ref().unwrap();
                let buffered = !d.wrote_instance.is_empty() || !d.wrote_shared.is_empty();
                if got != refusal() || buffered {
                    wrong.push(format!("{name} {state} atomic={atomic}: {got} (buffered={buffered})"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn the_write_scope_and_function_purity_still_answer_first() {
    let f = fx(false);
    f.seed_all();
    let mut st = f.alice();
    let scope = Arc::new(WriteScope::parse_value("\"ws/elsewhere\"").expect("a scope"));
    st.write_scope = Some(Arc::new(TreeWriteScope::new(scope, &st.principal)));
    assert_eq!(outcome(st.set_at_value(BOUND.into(), "k".into(), json!("w"), false)), format!("forbidden: {REFUSAL}"));
    st.write_scope = None;
    st.kind = VerbKind::Function;
    let got = outcome(st.set_at_value(BOUND.into(), "k".into(), json!("w"), false));
    assert!(got.starts_with("forbidden-side-effect:"), "{got}");
}

#[test]
fn a_shared_member_of_a_bound_object_below_a_slot_is_still_written() {
    for atomic in [false, true] {
        let f = fx(atomic);
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.granted_data = true;
        spec.data_properties = vec![PropertyDef {
            name: "cnt".into(),
            scope: PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        }];
        f.exec.register_native_verb("ws/secrets/one/{id}:run", spec, Arc::new(|_| Ok(Vec::new())));
        let mut st = f.alice();
        st.data = Some(bound("ws/secrets/one/o1", "ws/secrets/one/{id}", &[("$owner", "alice")], false));
        assert_eq!(outcome(st.set_value("cnt".into(), json!("1"), false)), "ok", "set atomic={atomic}");
        assert_eq!(outcome(st.remove("cnt".into())), "ok", "remove atomic={atomic}");
        assert_eq!(outcome(st.set_value("cnt".into(), json!("2"), false)), "ok");
        let d = st.data.take().unwrap();
        persist_object_data_checked(&f.exec.ctx, &d, &principal("alice"), atomic, None)
            .unwrap_or_else(|e| panic!("atomic={atomic}: the commit: {e:?}"));
    }
}

#[test]
fn delete_and_delete_at_below_a_slot_still_work() {
    for atomic in [false, true] {
        let f = fx(atomic);
        f.seed_all();
        let mut st = f.alice();
        // The bound frame first: a buffered delete-at is held on it until the commit.
        st.data = Some(bound(BOUND, BOUND, &[("$owner", "alice"), ("k", "v")], false));
        assert_eq!(outcome(st.delete_at_value("ws/secrets/one/a/b".into())), "ok", "delete-at atomic={atomic}");
        assert_eq!(outcome(st.delete()), "ok", "delete atomic={atomic}");
        let d = st.data.take().unwrap();
        persist_object_data_checked(&f.exec.ctx, &d, &principal("alice"), atomic, None).expect("commit");
        for t in [BOUND, "ws/secrets/one/a/b"] {
            assert!(f.store.get_attrs(t).unwrap().is_empty(), "{t} atomic={atomic}");
        }
    }
}

#[test]
fn a_host_row_below_a_slot_is_still_written() {
    let f = fx(false);
    f.exec
        .ctx
        .write_host_row(BOUND, &principal("alice"), attrs(&[("k", "v")]), None)
        .expect("a budget row holds no caller content");
    assert_eq!(f.store.get_attrs(BOUND).unwrap().get("k"), Some(&json!("v")));
}

#[test]
fn a_native_verbs_writes_below_a_slot_are_refused_like_a_guests() {
    let mut wrong = Vec::new();
    for atomic in [false, true] {
        let f = fx(atomic);
        f.seed_all();
        f.seed("ws/secrets/one/bound", &[("$owner", "alice"), ("k", "v")]);
        let out: Arc<Mutex<Vec<(String, String)>>> = Default::default();
        let o = out.clone();
        let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| {
            let note = |label: &str, r: std::result::Result<(), InvocationError>| {
                o.lock().unwrap().push((label.to_string(), outcome(r)));
            };
            let t = BOUND;
            note("set", ctx.set("k", "w"));
            note("set-value", ctx.set_value("k", &json!(2)));
            note("remove", ctx.remove("k"));
            note("set-subject", ctx.set_subject("k"));
            note("remove-bytes", ctx.remove_bytes());
            note("set-at", ctx.set_at(t, "k", "w"));
            note("set-value-at", ctx.set_value_at(t, "k", &json!(3)));
            note("remove-at", ctx.remove_at(t, "k"));
            note("set-subject-at", ctx.set_subject_at(t, "k"));
            note("remove-bytes-at", ctx.remove_bytes_at(t));
            Ok(Vec::new())
        });
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.granted_data = true;
        f.exec.register_native_verb("ws/secrets/one/{id}:go", spec, handler);
        f.exec
            .invoke("ws/secrets/one/bound:go", Some(VerbKind::Action), &principal("alice"), Vec::new())
            .expect("the verb runs");
        for (label, got) in out.lock().unwrap().iter() {
            if *got != refusal() {
                wrong.push(format!("{label} atomic={atomic}: {got}"));
            }
        }
        assert_eq!(out.lock().unwrap().len(), 10, "every write ran");
        for t in [BOUND, "ws/secrets/one/bound"] {
            if f.store.get_attrs(t).unwrap().get("k") != Some(&json!("v")) {
                wrong.push(format!("{t} atomic={atomic}: changed"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
