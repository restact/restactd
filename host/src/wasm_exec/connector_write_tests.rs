//! No verb writes a connector (ADR-0094): every object write call to a path under the connector prefix is refused with one
//! fixed answer, decided from the path before anything stored there is read, and the commit asks again. A `shared`
//! member, an event and a write outside the prefix are not judged by it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::store_read_fault_tests::{frame, principal};
use super::write_scope_site_tests::bound;
use super::*;
use crate::egress::{CONNECTOR_BIRTH_UNGOVERNED, CONNECTOR_VERB_WRITE_DETAIL};
use crate::policy::{Policy, PropAcl, Subject};
use crate::store::MemStore;
use crate::tests::fault_store_tests::FaultStore;
use rest_act::plugin::event::Host as _;
use rest_act::plugin::object::Host as _;
use serde_json::json;

type Outcome = std::result::Result<(), InvocationError>;
type Call = fn(&mut HostState, &str) -> Outcome;
type Buffer = fn(&mut ObjData);

const MINE: &str = "ws/1/connectors/api";
const HIDDEN: &str = "ws/1/connectors/theirs";
const ABSENT: &str = "ws/1/connectors/new";
const PLAIN: &str = "ws/1/plain/api";
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

struct Fx {
    store: Arc<FaultStore>,
    exec: Arc<WasmtimeExecutor>,
}

fn record(owner: &str) -> crate::store::Attrs {
    [("$owner", owner), ("$policy", OWNER_ONLY), ("destination", "https://api.example")]
        .map(|(k, v)| (k.to_string(), json!(v)))
        .into()
}

/// Alice's connector, bob's, and an object of alice's outside the prefix.
fn fx(atomic: bool) -> Fx {
    let store = FaultStore::new(Arc::new(MemStore::new()));
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
    for (path, owner) in [(MINE, "alice"), (HIDDEN, "bob"), (PLAIN, "alice")] {
        store.put_attrs(path, &record(owner)).expect("seed");
    }
    Fx { store, exec: Arc::new(exec) }
}

impl Fx {
    /// A frame running as alice, bound to `path` as it is stored.
    fn alice_at(&self, path: &str) -> HostState {
        let mut st = frame(&self.exec, "alice");
        let stored = self.store.get_attrs(path).unwrap();
        let pairs: Vec<(&str, &str)> = stored.iter().map(|(k, v)| (k.as_str(), v.as_str().unwrap())).collect();
        st.data = Some(bound(path, path, &pairs, stored.is_empty()));
        st
    }

    fn unchanged(&self, what: &str) {
        assert_eq!(self.store.get_attrs(MINE).unwrap(), record("alice"), "{what}: the caller's connector");
        assert_eq!(self.store.get_attrs(HIDDEN).unwrap(), record("bob"), "{what}: another owner's connector");
        assert!(self.store.get_attrs(ABSENT).unwrap().is_empty(), "{what}: nothing was created");
    }
}

fn refused(r: Outcome, what: &str) {
    match r {
        Err(e) => {
            assert_eq!(
                (e.code.as_str(), e.message.as_str()),
                (CONNECTOR_BIRTH_UNGOVERNED, CONNECTOR_VERB_WRITE_DETAIL),
                "{what}"
            )
        }
        Ok(()) => panic!("{what}: the write went through"),
    }
}

/// Every call that writes the object it names.
const BY_PATH: [(&str, Call); 10] = [
    ("set-at", |st, t| st.set_at_value(t.into(), "destination".into(), json!("w"), false)),
    ("set-at-if", |st, t| {
        st.set_at_if_value(t.into(), "destination".into(), json!("w"), Some(json!("https://api.example")))
    }),
    ("update-at", |st, t| st.write_at(t.into(), "destination".into(), json!("w"), PropWrite::Update)),
    ("update-at-if", |st, t| {
        let expected = Some(json!("https://api.example"));
        st.swap_at(t.into(), "destination".into(), expected, Swap::Update { value: json!("w"), compare: None })
    }),
    ("remove-at", |st, t| st.remove_at(t.into(), "destination".into()).unwrap()),
    ("remove-at-if", |st, t| {
        let expected = Some(PropertyValue::Text("https://api.example".into()));
        st.remove_at_if(t.into(), "destination".into(), expected, None).unwrap()
    }),
    ("set-bytes-at", |st, t| st.set_bytes_at(t.into(), "image/png".into(), vec![1, 2, 3]).unwrap()),
    ("remove-bytes-at", |st, t| st.remove_bytes_at(t.into()).unwrap()),
    ("set-subject-at", |st, t| st.set_subject_at(t.into(), "destination".into()).unwrap()),
    ("delete-at", |st, t| st.delete_at(t.into()).unwrap()),
];

/// Every call that writes the object the verb is bound to.
const BOUND: [(&str, Call); 6] = [
    ("set", |st, _| st.set_value("destination".into(), json!("w"), false)),
    ("remove", |st, _| st.remove("destination".into())),
    ("set-bytes", |st, _| st.set_bytes("image/png".into(), vec![1, 2, 3]).unwrap()),
    ("remove-bytes", |st, _| st.remove_bytes()),
    ("set-subject", |st, _| st.set_subject("destination".into()).unwrap()),
    ("delete", |st, _| st.delete()),
];

fn admitted(atomic: bool, name: &str) -> bool {
    // The atomic level refuses a compare-and-swap for every target (ADR-0046).
    !(atomic && matches!(name, "set-at-if" | "update-at-if" | "remove-at-if"))
}

#[test]
fn a_write_that_names_a_connector_is_refused_before_any_read() {
    for atomic in [false, true] {
        for (name, call) in BY_PATH.into_iter().filter(|(n, _)| admitted(atomic, n)) {
            let f = fx(atomic);
            let mut st = f.alice_at("home/1");
            let reads = f.store.get_attrs_log().len();
            for target in [MINE, HIDDEN, ABSENT] {
                refused(call(&mut st, target), &format!("{name} {target} atomic={atomic}"));
            }
            assert_eq!(f.store.get_attrs_log().len(), reads, "{name}: nothing is read at a refused target");
            assert!(st.data.as_ref().unwrap().foreign.is_empty(), "{name}: nothing was buffered");
            f.unchanged(name);
            call(&mut st, PLAIN).unwrap_or_else(|e| panic!("{name}: outside the prefix, atomic={atomic}: {e:?}"));
        }
    }
}

#[test]
fn a_write_of_the_bound_connector_is_refused_by_either_name() {
    for atomic in [false, true] {
        let calls = BOUND.into_iter().chain(BY_PATH.into_iter().filter(|(n, _)| admitted(atomic, n)));
        for (name, call) in calls {
            let f = fx(atomic);
            for target in [MINE, HIDDEN, ABSENT] {
                let mut st = f.alice_at(target);
                refused(call(&mut st, target), &format!("{name} on the bound {target} atomic={atomic}"));
                let d = st.data.as_ref().unwrap();
                assert!(d.wrote_instance.is_empty() && !d.deleted, "{name} {target}: nothing was buffered");
            }
            f.unchanged(name);
            let mut st = f.alice_at(PLAIN);
            call(&mut st, PLAIN).unwrap_or_else(|e| panic!("{name}: outside the prefix, atomic={atomic}: {e:?}"));
        }
    }
}

#[test]
fn the_commit_refuses_a_buffered_write_of_a_connector() {
    fn foreign(deleted: bool) -> ForeignBuf {
        ForeignBuf {
            attrs: record("alice"),
            stored: record("alice"),
            wrote: if deleted { HashSet::new() } else { HashSet::from(["destination".to_string()]) },
            pending_create: false,
            ancestry_checked: None,
            deleted,
            noted: u64::MAX,
            trail: Default::default(),
            compared: Default::default(),
        }
    }
    let cases: [(&str, &str, Buffer); 5] = [
        ("a bound write", MINE, |d| {
            d.instance_attrs.insert("destination".into(), json!("w"));
            d.wrote_instance.insert("destination".into());
        }),
        ("a bound delete", MINE, |d| d.deleted = true),
        ("a foreign write", "home/1", |d| {
            d.foreign.insert(MINE.into(), foreign(false));
        }),
        ("a foreign delete", "home/1", |d| {
            d.foreign.insert(MINE.into(), foreign(true));
        }),
        ("a staged blob", "home/1", |d| {
            d.blob_holds.insert(MINE.into(), ("alice".into(), 3, "sha".into()));
        }),
    ];
    for atomic in [false, true] {
        for (what, path, buffer) in cases {
            let f = fx(atomic);
            let mut st = f.alice_at(path);
            let d = st.data.as_mut().unwrap();
            buffer(d);
            let r = persist_object_data_checked(&f.exec.ctx, d, &principal("alice"), atomic, None);
            assert!(
                matches!(&r, Err(InvokeError::Refused { code, .. }) if code == CONNECTOR_BIRTH_UNGOVERNED),
                "{what}, atomic={atomic}: {r:?}"
            );
            f.unchanged(what);
        }
    }
}

fn spec(owner: &str) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(VerbKind::Action, Policy::default_for(owner));
    s.granted_data = true;
    s.granted_compose = true;
    s
}

#[test]
fn a_shared_member_of_a_verb_under_the_prefix_is_written() {
    for atomic in [false, true] {
        let f = fx(atomic);
        let mut s = spec("alice");
        s.data_properties = vec![PropertyDef {
            name: "cnt".into(),
            scope: PropScope::Shared,
            final_: false,
            ty: None,
            default: None,
            max_bytes: None,
            inherit: false,
            acl: PropAcl { read: vec![Subject::Public], write: vec![Subject::Public] },
        }];
        f.exec.register_native_verb(
            "ws/{w}/connectors/{id}:count",
            s,
            Arc::new(|ctx: &mut NativeCtx| {
                ctx.set("cnt", "1")?;
                Ok(Vec::new())
            }),
        );
        f.exec
            .invoke("ws/1/connectors/api:count", Some(VerbKind::Action), &principal("alice"), Vec::new())
            .unwrap_or_else(|e| panic!("atomic={atomic}: {e:?}"));
        let home = crate::registry::canonical_route("ws/{w}/connectors/{id}:count");
        let shared = f.store.get_attrs(&format!("@shared/{}", home.split(':').next().unwrap())).unwrap();
        assert_eq!(shared.get("cnt"), Some(&json!("1")), "atomic={atomic}");
        f.unchanged("a shared write");
    }
}

#[test]
fn an_event_on_a_connectors_topic_is_published() {
    let f = fx(false);
    let mut st = f.alice_at("home/1");
    st.effective.event = true;
    st.publish(MINE.into(), "used".into(), "{}".into()).unwrap().expect("an event writes no object");
}

#[test]
fn an_embedders_write_makes_and_changes_a_connector() {
    for atomic in [false, true] {
        let f = fx(atomic);
        let alice = principal("alice");
        let to = |destination: &str| [("destination".to_string(), json!(destination))].into();
        f.exec.object_put(MINE, &alice, to("https://other.example"), None).expect("a change");
        assert_eq!(f.store.get_attrs(MINE).unwrap()["destination"], json!("https://other.example"), "atomic={atomic}");
        let mut born = record("alice");
        born.remove("$owner");
        assert!(f.exec.object_put(ABSENT, &alice, born, None).expect("a governed create"), "atomic={atomic}");
    }
}

/// A native verb, the verb it composes and a hook are frames like any other; one that catches the refusal gains nothing.
#[test]
fn native_composed_and_hook_frames_are_refused() {
    for atomic in [false, true] {
        let f = fx(atomic);
        let heard: Arc<Mutex<Vec<String>>> = Default::default();
        let writer = || -> NativeHandler {
            let heard = heard.clone();
            Arc::new(move |ctx: &mut NativeCtx| {
                for r in [ctx.set_at(MINE, "destination", "w"), ctx.remove_at(MINE, "destination")] {
                    heard.lock().unwrap().push(r.map_or_else(|e| e.code, |()| "ok".to_string()));
                }
                Ok(Vec::new())
            })
        };
        f.exec.register_native_verb("nv/{id}:go", spec("bob"), writer());
        f.exec.register_native_verb("hk/{id}:onChange", spec("alice"), writer());
        let mut parent = spec("bob");
        parent.allowed_calls.insert("*:go".to_string());
        f.exec.register_native_verb(
            "up/{id}:run",
            parent,
            Arc::new(|ctx: &mut NativeCtx| {
                ctx.compose("nv/1:go", Vec::new()).map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(Vec::new())
            }),
        );
        let alice = principal("alice");
        for route in ["nv/1:go", "up/1:run"] {
            f.exec
                .invoke(route, Some(VerbKind::Action), &alice, Vec::new())
                .unwrap_or_else(|e| panic!("{route}: {e:?}"));
            assert_eq!(*heard.lock().unwrap(), [CONNECTOR_BIRTH_UNGOVERNED; 2], "{route} atomic={atomic}");
            heard.lock().unwrap().clear();
        }
        for value in ["a", "b"] {
            f.exec.object_put("hk/1", &alice, [("k".to_string(), json!(value))].into(), None).expect("a direct write");
        }
        assert_eq!(*heard.lock().unwrap(), [CONNECTOR_BIRTH_UNGOVERNED; 2], "the hook ran once, atomic={atomic}");
        f.unchanged("native, composed and hook frames");
    }
}
