//! `get-many-at` (ADR-0237) answers each name as `get-at` does at the same path, from one read of the object and one
//! walk over its ancestors.
//!
//! The `pg_sf_` tests run the same cells over PostgreSQL. A worker process opens its own store, so the legs under
//! process isolation are in `scripts/cas-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::data::inherit_test_hooks::LimitOverride;
use super::http_isolation_tests::served;
use super::store_read_fault_tests::{frame, principal};
use super::*;
use crate::policy::{PropAcl, Subject};
use crate::request::{with_request, RequestContext};
use crate::store::{Attrs, FsStore, MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::write_scope::{with_invoke_write_scope, WriteScope};
use rest_act::plugin::object::Host as _;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

type Stores<'a> = &'a dyn Fn() -> Arc<dyn Store>;

const MAX_NAMES: usize = 2048;
/// A bound on inherited values that two values of `PART` bytes fit and three do not.
const SMALL_BOUND: usize = 10_000;
const PART: usize = 4_000;
/// A day, so that the wall decides only the cell about it.
const WALL_MS: u64 = 86_400_000;

struct Rig {
    exec: Arc<WasmtimeExecutor>,
    store: Arc<FaultStore>,
    root: String,
}

fn rig(inner: Arc<dyn Store>, props: Vec<PropertyDef>) -> Rig {
    rig_at(inner, props, false)
}

/// A rig whose verb at the root declares `props` for everything below it.
fn rig_at(inner: Arc<dyn Store>, props: Vec<PropertyDef>, atomic: bool) -> Rig {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
    // Unique per rig: the PostgreSQL cells share one database.
    let root = format!("gma{nanos:x}x{}", N.fetch_add(1, SeqCst));
    let store = FaultStore::new(inner);
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    let r = Rig { exec: Arc::new(exec), store, root };
    if !props.is_empty() {
        r.verb(&format!("{}:decl", r.root), VerbKind::Action, props, &[], |_| Ok(()));
    }
    r
}

fn mem() -> Arc<dyn Store> {
    Arc::new(MemStore::new())
}

fn prop(name: &str, scope: PropScope, inherit: bool, read: Subject, default: Option<Value>) -> PropertyDef {
    PropertyDef {
        name: name.into(),
        scope,
        final_: false,
        ty: None,
        default,
        max_bytes: None,
        inherit,
        acl: PropAcl { read: vec![read], write: vec![Subject::Public] },
    }
}

fn inherited(name: &str, read: Subject) -> PropertyDef {
    prop(name, PropScope::Instance, true, read, None)
}

fn shared(name: &str) -> PropertyDef {
    prop(name, PropScope::Shared, false, Subject::Public, None)
}

/// A record of alice's that `read` may read and anyone may write.
fn record(read: &[&str], values: &[(&str, Value)]) -> Attrs {
    let policy = json!({ "read": read, "write": ["public"], "delete": ["owner"] }).to_string();
    let mut attrs = Attrs::from([("$owner".to_string(), json!("alice")), ("$policy".to_string(), json!(policy))]);
    attrs.extend(values.iter().map(|(k, v)| (k.to_string(), v.clone())));
    attrs
}

fn part() -> Value {
    json!("x".repeat(PART))
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

/// Status, code and detail of the answer a trap of a read ends the invocation with.
fn refusal(e: wasmtime::Error) -> (u16, String, String) {
    let (status, code, detail, _) = served(classify_trap_inner(false, e));
    (status, code, detail)
}

impl Rig {
    fn put(&self, path: &str, attrs: &Attrs) {
        self.exec.ctx.store.put_attrs(path, attrs).expect("seed");
    }

    fn public(&self, path: &str, values: &[(&str, Value)]) {
        self.put(path, &record(&["public"], values));
    }

    /// The record that holds the `shared` values of `name`'s definition.
    fn shared_record(&self, path: &str, name: &str) -> String {
        let rule = self.exec.ctx.registry.resolve_property(path, name).expect("declared");
        format!("@shared/{}", rule.shared_path().expect("a shared rule"))
    }

    fn verb(
        &self,
        route: &str,
        kind: VerbKind,
        props: Vec<PropertyDef>,
        calls: &[&str],
        body: impl Fn(&mut NativeCtx) -> std::result::Result<(), InvocationError> + Send + Sync + 'static,
    ) {
        self.verb_walled(route, kind, WALL_MS, props, calls, body);
    }

    fn verb_walled(
        &self,
        route: &str,
        kind: VerbKind,
        wall_ms: u64,
        props: Vec<PropertyDef>,
        calls: &[&str],
        body: impl Fn(&mut NativeCtx) -> std::result::Result<(), InvocationError> + Send + Sync + 'static,
    ) {
        let mut spec = NativeVerbSpec::new(kind, Policy::default_for("alice"));
        spec.granted_data = true;
        spec.granted_compose = !calls.is_empty();
        spec.allowed_calls = calls.iter().map(|c| c.to_string()).collect();
        spec.limits.wall_clock_ms = wall_ms;
        spec.data_properties = props;
        let handler: NativeHandler = Arc::new(move |ctx: &mut NativeCtx| body(ctx).map(|()| Vec::new()));
        self.exec.register_native_verb(route, spec, handler);
    }

    fn call(&self, route: &str, who: &Principal) -> std::result::Result<(), InvokeError> {
        self.exec.invoke(route, None, who, Vec::new()).map(|_| ())
    }

    fn many(&self, who: &Principal, path: &str, names: &[&str]) -> wasmtime::Result<Vec<(String, PropertyValue)>> {
        self.many_in(&mut self.frame(who), path, strings(names))
    }

    fn many_in(
        &self,
        st: &mut HostState,
        path: &str,
        names: Vec<String>,
    ) -> wasmtime::Result<Vec<(String, PropertyValue)>> {
        st.get_many_at(path.to_string(), names)
    }

    fn frame(&self, who: &Principal) -> HostState {
        let mut st = frame(&self.exec, "alice");
        st.principal = who.clone();
        st.invoker = who.clone();
        st
    }

    /// What `get-at` answers name by name, as `get-many-at` lists it.
    fn one_by_one(&self, who: &Principal, path: &str, names: &[&str]) -> Vec<(String, PropertyValue)> {
        let mut st = self.frame(who);
        let names: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        names
            .into_iter()
            .filter_map(|n| {
                let v = st.get_at(path.to_string(), n.to_string()).unwrap_or_else(|e| panic!("get-at {n}: {e:?}"));
                v.map(|v| (n.to_string(), v))
            })
            .collect()
    }

    fn mark(&self) -> usize {
        self.store.get_attrs_log().len()
    }

    fn reads_since(&self, mark: usize, path: &str) -> usize {
        self.store.get_attrs_log()[mark..].iter().filter(|p| *p == path).count()
    }
}

fn names_of(got: &[(String, PropertyValue)]) -> Vec<&str> {
    got.iter().map(|(n, _)| n.as_str()).collect()
}

fn show(got: &[(String, PropertyValue)]) -> String {
    format!("{got:?}")
}

/// `get_value_at` name by name, as `NativeCtx::get_many_at` lists it.
fn native_one_by_one(
    ctx: &mut NativeCtx,
    path: &str,
    names: &[&str],
) -> std::result::Result<Vec<(String, Value)>, InvocationError> {
    let names: std::collections::BTreeSet<&str> = names.iter().copied().collect();
    let mut out = Vec::new();
    for n in names {
        if let Some(v) = ctx.get_value_at(path, n)? {
            out.push((n.to_string(), v));
        }
    }
    Ok(out)
}

// ---- the same answer as get-at ----

const TABLE: [&str; 18] = [
    "stored",
    "number",
    "list",
    "null",
    "binary",
    "default",
    "stored_default",
    "inherited",
    "own_inherited",
    "shared",
    "hidden",
    "hidden_default",
    "hidden_inherited",
    "hidden_shared",
    "$owner",
    "$policy",
    "@reserved",
    "nowhere",
];

fn table_props() -> Vec<PropertyDef> {
    let own = PropScope::Instance;
    vec![
        prop("default", own, true, Subject::Public, Some(json!("d"))),
        prop("stored_default", own, true, Subject::Public, Some(json!("d"))),
        inherited("inherited", Subject::Public),
        inherited("own_inherited", Subject::Public),
        shared("shared"),
        prop("hidden", own, false, Subject::Owner, None),
        prop("hidden_default", own, true, Subject::Owner, Some(json!("d"))),
        inherited("hidden_inherited", Subject::Owner),
        prop("hidden_shared", PropScope::Shared, false, Subject::Owner, None),
    ]
}

fn table_values() -> Vec<(&'static str, Value)> {
    vec![
        ("stored", json!("s")),
        ("number", json!(5)),
        ("list", json!([1, {"a": "b"}])),
        ("null", Value::Null),
        ("binary", json!({"$blob": "00", "ct": "text/plain", "size": 1})),
        ("stored_default", json!("s")),
        ("own_inherited", json!("s")),
        ("hidden", json!("s")),
    ]
}

/// The objects of the table: one anyone reads, one bob reads, one whose holder above is bob's to read, and one absent.
fn table_rig(inner: Arc<dyn Store>, atomic: bool) -> (Rig, Vec<String>) {
    let r = rig_at(inner, table_props(), atomic);
    let held = [("inherited", json!("h")), ("own_inherited", json!("h")), ("hidden_inherited", json!("h"))];
    let at = |rest: &str| format!("{}/{rest}", r.root);
    r.public(&r.root, &held);
    r.public(&at("open"), &table_values());
    r.put(&at("closed"), &record(&["owner", "sub:bob"], &table_values()));
    r.put(&at("above"), &record(&["owner", "sub:bob"], &held));
    r.public(&at("above/leaf"), &[("stored", json!("s"))]);
    let shared_values = ["shared", "hidden_shared"].map(|n| (n.to_string(), json!("sh")));
    r.put(&r.shared_record(&at("open"), "shared"), &Attrs::from(shared_values));
    let mut paths = ["open", "closed", "above/leaf", "absent", "closed/absent"].map(at).to_vec();
    paths.push(format!("no{}/absent", r.root));
    (r, paths)
}

fn callers() -> [(&'static str, Principal); 4] {
    [
        ("owner", principal("alice")),
        ("reader", principal("bob")),
        ("stranger", principal("carol")),
        ("anonymous", Principal::default()),
    ]
}

fn the_table_answers_as_get_at(stores: Stores) {
    for atomic in [false, true] {
        let (r, paths) = table_rig(stores(), atomic);
        let mut differ = Vec::new();
        for (who, caller) in callers() {
            for path in &paths {
                let want = r.one_by_one(&caller, path, &TABLE);
                let got = r.many(&caller, path, &TABLE).expect("get-many-at");
                if show(&got) != show(&want) {
                    differ.push(format!("{who} at {path}, atomic {atomic}: want {want:?}, got {got:?}"));
                }
            }
        }
        assert!(differ.is_empty(), "{}", differ.join("\n"));

        // The table holds a name of each outcome.
        let got = |who: &str, path: &str| r.many(&principal(who), path, &TABLE).expect("get-many-at");
        let (owner, stranger) = (got("alice", &paths[0]), got("carol", &paths[0]));
        for name in ["stored", "default", "inherited", "shared", "hidden", "hidden_shared"] {
            assert!(names_of(&owner).contains(&name), "the owner reads {name}: {owner:?}");
        }
        assert!(names_of(&stranger).contains(&"stored"), "{stranger:?}");
        for name in ["hidden", "hidden_default", "hidden_shared", "$owner", "$policy", "@reserved", "nowhere"] {
            assert!(!names_of(&stranger).contains(&name), "a stranger reads {name}: {stranger:?}");
        }
        for name in ["$owner", "$policy", "@reserved"] {
            assert!(!names_of(&owner).contains(&name), "the owner reads {name}: {owner:?}");
        }
        assert!(got("bob", &paths[1]).iter().any(|(n, _)| n == "stored"), "the reader reads the closed object");
        assert!(!got("carol", &paths[1]).iter().any(|(n, _)| n == "stored"), "a stranger does not");
    }
}

/// The same table from a verb bound to each object, which also reads its own one.
fn the_bound_table_answers_as_get_at(stores: Stores) {
    for atomic in [false, true] {
        let (r, paths) = table_rig(stores(), atomic);
        let compared = Arc::new(AtomicUsize::new(0));
        let (n, all) = (compared.clone(), paths.clone());
        r.verb(&format!("{}/{{id}}:cmp", r.root), VerbKind::Function, vec![], &[], move |ctx| {
            let own = ctx.object_path().to_string();
            for path in all.iter().chain([&own]) {
                let want = native_one_by_one(ctx, path, &TABLE)?;
                assert_eq!(ctx.get_many_at(path, &TABLE)?, want, "{path} from a verb on {own}");
                n.fetch_add(1, SeqCst);
            }
            Ok(())
        });
        for (who, caller) in callers() {
            for bound in ["open", "closed", "absent"] {
                let route = format!("{}/{bound}:cmp", r.root);
                r.call(&route, &caller).unwrap_or_else(|e| panic!("{who} at {bound}: {e:?}"));
            }
        }
        assert_eq!(compared.load(SeqCst), 4 * 3 * (paths.len() + 1), "every comparison ran");
    }
}

// ---- hidden equals absent ----

fn hidden_answers_as_absent(stores: Stores) {
    let (r, _) = table_rig(stores(), false);
    let carol = principal("carol");
    let at = |rest: &str| format!("{}/{rest}", r.root);
    // Names of each kind that a stranger may not read, on an object it may read and on one it may not.
    let hidden = r.many(&carol, &at("open"), &["hidden", "hidden_default", "hidden_inherited", "$policy"]);
    let absent = r.many(&carol, &at("open"), &["nowhere", "nowhere2", "nowhere3", "nowhere4"]);
    assert_eq!(show(&hidden.expect("hidden")), show(&absent.expect("absent")));
    let stored = ["stored", "number", "hidden"];
    let closed = r.many(&carol, &at("closed"), &stored).expect("a hidden object");
    let absent = r.many(&carol, &format!("no{}/absent", r.root), &stored).expect("an absent object");
    assert_eq!(show(&closed), show(&absent));
    assert!(closed.is_empty(), "{closed:?}");
    assert_eq!(r.many(&principal("bob"), &at("closed"), &["stored"]).expect("control").len(), 1);

    // Past the limit on names each fails with the same answer.
    let over: Vec<String> = (0..=MAX_NAMES).map(|i| format!("n{i}")).collect();
    let fail = |path: String| {
        refusal(r.many_in(&mut r.frame(&carol), &path, over.clone()).expect_err("more names than one call takes"))
    };
    let absent = fail(format!("no{}/absent", r.root));
    assert_eq!(absent.1, "invalid-input");
    for path in ["open", "closed", "absent"] {
        assert_eq!(fail(at(path)), absent, "{path}");
    }
}

/// Values past the size bound answer alike whether the caller may not read the object or it is not there.
fn a_hidden_object_over_the_bound_answers_as_absent(stores: Stores) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = chain(stores(), 3, Subject::Public, part());
    r.put(&leaf, &record(&["sub:bob"], &[("note", json!("n"))]));
    let (status, code, _) = refusal(r.many(&principal("bob"), &leaf, &PQR).expect_err("control: over the bound"));
    assert_eq!((status, code.as_str()), (507, "memory-limit"));
    let hidden = r.many(&principal("carol"), &leaf, &PQR).expect("a hidden object");
    assert!(hidden.is_empty(), "{:?}", names_of(&hidden));
}

// ---- one version ----

fn all_values_are_of_one_version(stores: Stores) {
    let names: Vec<String> = (0..50).map(|i| format!("n{i:02}")).collect();
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let version = |v: &str| record(&["public"], &asked.iter().map(|n| (*n, json!(v))).collect::<Vec<_>>());
    let bob = principal("bob");
    let values = |got: &[(String, PropertyValue)]| {
        assert_eq!(got.len(), names.len());
        got.iter().map(|(_, v)| format!("{v:?}")).collect::<std::collections::BTreeSet<_>>().len()
    };
    let armed = |r: &Rig, path: &str| {
        r.put(path, &version("v1"));
        let fired = Arc::new(AtomicBool::new(false));
        let (f, store, p, next) = (fired.clone(), r.exec.ctx.store.clone(), path.to_string(), version("v2"));
        r.store.after_next_get_attrs(
            path,
            Box::new(move || {
                store.put_attrs(&p, &next).expect("the change between two reads");
                f.store(true, SeqCst);
            }),
        );
        fired
    };

    let r = rig(stores(), vec![]);
    let path = format!("{}/o", r.root);
    let fired = armed(&r, &path);
    let mark = r.mark();
    let looped = r.one_by_one(&bob, &path, &asked);
    assert!(fired.load(SeqCst) && values(&looped) == 2, "control: one read for each name sees both versions");
    assert!(r.reads_since(mark, &path) >= names.len(), "control: the reads are counted");

    let fired = armed(&r, &path);
    let mark = r.mark();
    let got = r.many(&bob, &path, &asked).expect("get-many-at");
    assert!(fired.load(SeqCst), "the object changed after its first read");
    assert_eq!(values(&got), 1, "values of two versions: {got:?}");
    assert_eq!(r.reads_since(mark, &path), 1, "the object's record is read once");
}

// ---- own writes ----

const WRITTEN: [&str; 5] = ["kept", "changed", "removed", "subject", "added"];

fn own_writes_show_as_in_get_at(stores: Stores) {
    for atomic in [false, true] {
        let r = rig_at(stores(), vec![], atomic);
        let seeds = [("kept", json!("old")), ("changed", json!("old")), ("removed", json!("old"))];
        let (own, other) = (format!("{}/own", r.root), format!("{}/other", r.root));
        r.public(&own, &seeds);
        r.public(&other, &seeds);
        let ran = Arc::new(AtomicUsize::new(0));
        let (n, o) = (ran.clone(), other.clone());
        r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
            let own = ctx.object_path().to_string();
            for path in [&o, &own] {
                ctx.set_at(path, "changed", "new")?;
                ctx.set_at(path, "added", "new")?;
                ctx.remove_at(path, "removed")?;
                ctx.set_subject_at(path, "subject")?;
                let got = ctx.get_many_at(path, &WRITTEN)?;
                let at = format!("{path}, atomic {atomic}");
                assert_eq!(got, native_one_by_one(ctx, path, &WRITTEN)?, "{at}");
                let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
                assert_eq!(names, ["added", "changed", "kept", "subject"], "{at}");
                let value = |name: &str| got.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
                assert_eq!(value("changed"), Some(json!("new")), "{at}");
                assert_eq!(value("kept"), Some(json!("old")), "{at}");
                n.fetch_add(1, SeqCst);
            }
            Ok(())
        });
        r.call(&format!("{own}:go"), &principal("alice")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
        assert_eq!(ran.load(SeqCst), 2);
    }
}

/// A verb called by the one that wrote reads the written object as its own `get-at` does.
fn a_callers_writes_show_as_in_get_at(stores: Stores) {
    for atomic in [false, true] {
        let r = rig_at(stores(), vec![], atomic);
        let other = format!("{}/other", r.root);
        r.public(&other, &[("kept", json!("old")), ("changed", json!("old")), ("removed", json!("old"))]);
        r.public(&format!("{}/own", r.root), &[]);
        let ran = Arc::new(AtomicUsize::new(0));
        let (n, o) = (ran.clone(), other.clone());
        let child = format!("{}/child:read", r.root);
        r.verb(&child, VerbKind::Action, vec![], &[], move |ctx| {
            let want = native_one_by_one(ctx, &o, &WRITTEN)?;
            assert!(want.iter().any(|(n, _)| n == "kept"), "control: {want:?}");
            assert_eq!(ctx.get_many_at(&o, &WRITTEN)?, want, "atomic {atomic}");
            n.fetch_add(1, SeqCst);
            Ok(())
        });
        let (o, c) = (other.clone(), child.clone());
        r.verb(&format!("{}/own:go", r.root), VerbKind::Action, vec![], &[&child], move |ctx| {
            ctx.set_at(&o, "changed", "new")?;
            ctx.remove_at(&o, "removed")?;
            ctx.compose(&c, Vec::new()).map(|_| ())
        });
        r.call(&format!("{}/own:go", r.root), &principal("alice")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
        assert_eq!(ran.load(SeqCst), 1);
    }
}

// ---- the commit and the read set ----

/// A call that writes its definition's shared record after it read a shared value that has since changed ends alike
/// after either read.
fn a_changed_shared_value_ends_the_call_as_after_get_at(stores: Stores) {
    changed_shared_value(stores, false);
}

/// The same for a value only its owner reads, asked for by another caller.
fn a_changed_hidden_shared_value_is_treated_as_after_get_at(stores: Stores) {
    changed_shared_value(stores, true);
}

fn changed_shared_value(stores: Stores, hidden: bool) {
    let (read, who) = if hidden { (Subject::Owner, "bob") } else { (Subject::Public, "alice") };
    // The verb's own object, and another object of its definition.
    for (atomic, other) in [(false, false), (false, true), (true, false), (true, true)] {
        let ends = |many: bool, change: bool| {
            let r = rig_at(stores(), vec![], atomic);
            let own = format!("{}/own", r.root);
            r.public(&own, &[]);
            let asked = if other { format!("{}/other", r.root) } else { own.clone() };
            r.public(&asked, &[]);
            let record = format!("@shared/{}/{{id}}", r.root);
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (log, store, rec) = (seen.clone(), r.exec.ctx.store.clone(), record.clone());
            let count = prop("count", PropScope::Shared, false, read.clone(), None);
            let props = vec![count, shared("total")];
            r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, props, &[], move |ctx| {
                let got = if many {
                    ctx.get_many_at(&asked, &["count"])?
                } else {
                    native_one_by_one(ctx, &asked, &["count"])?
                };
                log.lock().unwrap().extend(got);
                if change {
                    store.put_attrs(&rec, &Attrs::from([("count".to_string(), json!("2"))])).expect("change");
                }
                ctx.set("total", "1")
            });
            assert_eq!(r.shared_record(&own, "count"), record);
            r.put(&record, &Attrs::from([("count".to_string(), json!("1"))]));
            let out = r.call(&format!("{own}:go"), &principal(who)).map_err(|e| {
                let (status, code, detail, _) = served(e);
                (status, code, detail)
            });
            let shown = if hidden { Vec::new() } else { vec![("count".to_string(), json!("1"))] };
            assert_eq!(*seen.lock().unwrap(), shown, "the value read");
            out
        };
        for many in [false, true] {
            assert_eq!(ends(many, false), Ok(()), "control: nothing changed, many {many}, {atomic} {other}");
        }
        let want = ends(false, true);
        if hidden {
            assert_eq!(want, Ok(()), "control: a value nobody gave is not compared");
        } else {
            assert!(matches!(&want, Err((_, code, _)) if code == "conflict"), "control: {want:?}");
        }
        assert_eq!(ends(true, true), want, "atomic {atomic}, another object {other}");
    }
}

/// A read that is repeated keeps no shared value of the attempt it drops, so a write of the shared record is not
/// refused for one.
fn a_repeated_read_keeps_the_shared_value_of_the_attempt_that_answers(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    for atomic in [false, true] {
        let own_prop = |read| prop("a", PropScope::Instance, false, read, None);
        let r = rig_at(stores(), vec![own_prop(Subject::Public)], atomic);
        let own = format!("{}/own", r.root);
        r.public(&own, &[]);
        let record = format!("@shared/{}/{{id}}", r.root);
        let (first, second) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (again, changed) = (first.clone(), second.clone());
        // Weak: a handler that held its own executor would keep the store's connections for good.
        let (exec, store, rec, asked, decl) = (
            Arc::downgrade(&r.exec),
            r.exec.ctx.store.clone(),
            record.clone(),
            own.clone(),
            format!("{}:decl", r.root),
        );
        let props = vec![shared("count"), shared("total")];
        r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, props, &[], move |ctx| {
            let (exec, store, rec) = (exec.upgrade().expect("executor"), store.clone(), rec.clone());
            let (again, changed) = (again.clone(), changed.clone());
            let (at, decl) = (asked.clone(), decl.clone());
            let redeclared = Box::new(move || {
                redeclare(&exec, &decl, vec![prop("a", PropScope::Instance, false, Subject::Owner, None)]);
                again.store(true, SeqCst);
                // Armed from inside the first, so the two run in this order.
                let change = Box::new(move || {
                    store.put_attrs(&rec, &Attrs::from([("count".to_string(), json!("2"))])).expect("change");
                    changed.store(true, SeqCst);
                });
                once_at(Point::BeforeStoreRead, &at, "", change);
            });
            once_at(Point::BeforeStoreRead, &asked, "", redeclared);
            let got = ctx.get_many_at(&asked, &["a", "count"])?;
            assert_eq!(got, vec![("count".to_string(), json!("2"))]);
            ctx.set("total", "1")
        });
        assert_eq!(r.shared_record(&own, "count"), record);
        r.put(&record, &Attrs::from([("count".to_string(), json!("1"))]));
        let out = r.call(&format!("{own}:go"), &principal("alice")).map(|_| ()).map_err(|e| {
            let (status, code, detail, _) = served(e);
            (status, code, detail)
        });
        assert!(first.load(SeqCst) && second.load(SeqCst), "the read was repeated, atomic {atomic}");
        assert_eq!(out, Ok(()), "atomic {atomic}");
    }
}

fn the_object_and_each_holder_join_the_read_set(stores: Stores) {
    let r = rig(stores(), PQR.map(|n| inherited(n, Subject::Public)).to_vec());
    let at = |rest: &str| format!("{}{rest}", r.root);
    r.public(&at(""), &[("p", json!("1")), ("q", json!("1"))]);
    r.public(&at("/a"), &[("r", json!("1"))]);
    r.public(&at("/a/b"), &[("note", json!("no value comes from here"))]);
    r.public(&at("/a/b/leaf"), &[("own", json!("1"))]);
    let asked = ["p", "q", "r", "own"];
    let leaf = at("/a/b/leaf");
    let bob = principal("bob");
    let read_set = |read: &dyn Fn() -> usize| {
        let ctx = Arc::new(RequestContext::new("GET", Vec::new()));
        assert_eq!(with_request(ctx.clone(), read), asked.len());
        let (paths, capped) = ctx.read_paths();
        assert!(!capped);
        paths
    };
    let want = read_set(&|| r.one_by_one(&bob, &leaf, &asked).len());
    let got = read_set(&|| r.many(&bob, &leaf, &asked).expect("get-many-at").len());
    assert_eq!(got, want, "the read set of get-at");
    assert_eq!(got, [at(""), at("/a"), leaf.clone()], "the object and the two holders");
}

// ---- names ----

fn names_are_counted_sorted_and_listed_once(stores: Stores) {
    let r = rig(stores(), vec![]);
    let path = format!("{}/o", r.root);
    let held = ["b", "a", "B", "aa", "é", "z", "1"];
    r.public(&path, &held.map(|n| (n, json!("v"))));
    let bob = principal("bob");
    let mut st = r.frame(&bob);

    let mark = r.mark();
    r.store.fail_get_attrs(&path);
    assert!(r.many_in(&mut st, &path, vec![]).expect("no names, so no read and no fault").is_empty());
    let over = [(0..=MAX_NAMES).map(|i| format!("n{i}")).collect::<Vec<_>>(), vec!["a".to_string(); MAX_NAMES + 1]];
    for names in over {
        let e = r.many_in(&mut st, &path, names).expect_err("one name too many");
        assert_eq!(refusal(e).1, "invalid-input");
    }
    assert_eq!(r.mark(), mark, "nothing was read");
    r.store.heal();

    let mut full: Vec<String> = (0..MAX_NAMES - 1).map(|i| format!("n{i}")).collect();
    full.push("a".to_string());
    assert_eq!(names_of(&r.many_in(&mut st, &path, full).expect("2048 names")), ["a"]);
    let same = vec!["a".to_string(); MAX_NAMES];
    assert_eq!(names_of(&r.many_in(&mut st, &path, same).expect("one name 2048 times")), ["a"]);

    let asked = ["z", "é", "a", "b", "1", "a", "B", "aa", "z"];
    let got = r.many(&bob, &path, &asked).expect("get-many-at");
    assert_eq!(names_of(&got), ["1", "B", "a", "aa", "b", "z", "é"], "byte order, each name once");
}

/// An object with as many properties as it can hold, close to the largest record, comes back whole.
fn a_full_object_comes_back_whole(stores: Stores) {
    let r = rig(stores(), vec![]);
    let path = format!("{}/full", r.root);
    let names: Vec<String> = (0..1024).map(|i| format!("n{i:04}")).collect();
    let values: Vec<(&str, Value)> =
        names.iter().enumerate().map(|(i, n)| (n.as_str(), json!(format!("{i}{}", "x".repeat(960))))).collect();
    r.public(&path, &values);
    let got = r.many_in(&mut r.frame(&principal("bob")), &path, names.clone()).expect("a full object");
    let want: Vec<(String, PropertyValue)> = values.iter().map(|(n, v)| (n.to_string(), value_out(v))).collect();
    assert_eq!(names_of(&got), names_of(&want));
    assert!(show(&got) == show(&want), "a value came back changed");
}

// ---- inherited values ----

const PQR: [&str; 3] = ["p", "q", "r"];

/// One holder for each of `p`, `q` and `r` above a leaf of `depth` more segments, farthest first.
fn chain(inner: Arc<dyn Store>, depth: usize, read_r: Subject, value: Value) -> (Rig, String) {
    let props = vec![inherited("p", Subject::Public), inherited("q", Subject::Public), inherited("r", read_r)];
    let r = rig(inner, props);
    for (i, name) in PQR.iter().enumerate() {
        r.public(&format!("{}{}", r.root, "/s".repeat(i)), &[(name, value.clone())]);
    }
    let leaf = format!("{}{}", r.root, "/s".repeat(depth.max(PQR.len())));
    r.public(&leaf, &[("note", json!("n"))]);
    (r, leaf)
}

fn one_walk_finds_every_inherited_value(stores: Stores) {
    let (r, leaf) = chain(stores(), 3, Subject::Public, json!("held"));
    let bob = principal("bob");
    let holders: Vec<String> = (0..3).map(|i| format!("{}{}", r.root, "/s".repeat(i))).collect();
    let mark = r.mark();
    assert_eq!(names_of(&r.one_by_one(&bob, &leaf, &PQR)), PQR);
    assert!(r.reads_since(mark, &holders[2]) >= 3, "control: a walk for each name reads the nearest holder each time");

    let mark = r.mark();
    let got = r.many(&bob, &leaf, &PQR).expect("get-many-at");
    assert_eq!(names_of(&got), PQR);
    for path in holders.iter().chain([&leaf]) {
        assert_eq!(r.reads_since(mark, path), 1, "reads of {path}");
    }
}

fn inherited_and_shared_values_have_one_bound(stores: Stores) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let bob = principal("bob");
    let refused = |what: &str, got: wasmtime::Result<Vec<(String, PropertyValue)>>, names: &[&str]| {
        let Err(e) = got else { panic!("{what}: served values past the bound") };
        let (status, code, detail) = refusal(e);
        assert_eq!((status, code.as_str()), (507, "memory-limit"), "{what}");
        for name in names {
            let named = detail.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == *name);
            assert!(!named, "{what}: the answer names {name}: {detail}");
        }
    };

    let (r, leaf) = chain(stores(), 3, Subject::Public, part());
    refused("three inherited values", r.many(&bob, &leaf, &PQR), &PQR);
    for name in PQR {
        assert_eq!(r.one_by_one(&bob, &leaf, &[name]).len(), 1, "control: {name} alone fits");
    }
    let got = r.many(&bob, &leaf, &["p", "q", "p", "q", "note"]).expect("two of them fit, however often named");
    assert_eq!(names_of(&got), ["note", "p", "q"]);

    // What the object itself stores has no bound here.
    let stored: Vec<(&str, Value)> = ["a", "b", "c", "d"].map(|n| (n, part())).to_vec();
    r.public(&leaf, &stored);
    let got = r.many(&bob, &leaf, &["a", "b", "c", "d", "p", "q"]).expect("stored values are not counted");
    assert_eq!(got.len(), 6);

    // A value that the caller may not read counts for nobody but those who may.
    let (r, leaf) = chain(stores(), 3, Subject::Owner, part());
    assert_eq!(names_of(&r.many(&bob, &leaf, &PQR).expect("the third value is hidden")), ["p", "q"]);
    refused("the owner reads all three", r.many(&principal("alice"), &leaf, &PQR), &PQR);

    // One inherited value and two shared ones.
    let props = vec![inherited("inh", Subject::Public), shared("sh1"), shared("sh2")];
    let r = rig(stores(), props);
    let leaf = format!("{}/leaf", r.root);
    r.public(&r.root, &[("inh", part())]);
    r.public(&leaf, &[]);
    let values = Attrs::from(["sh1", "sh2"].map(|n| (n.to_string(), part())));
    r.put(&r.shared_record(&leaf, "sh1"), &values);
    for two in [["inh", "sh1"], ["sh1", "sh2"]] {
        assert_eq!(names_of(&r.many(&bob, &leaf, &two).expect("two values fit")), two);
    }
    let all = ["inh", "sh1", "sh2"];
    refused("inherited and shared values together", r.many(&bob, &leaf, &all), &all);
}

// ---- shared values ----

fn shared_values_of_one_definition_cost_one_read(stores: Stores) {
    let names: Vec<String> = (0..10).map(|i| format!("sh{i}")).collect();
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let r = rig(stores(), asked.iter().map(|n| shared(n)).collect());
    let leaf = format!("{}/leaf", r.root);
    r.public(&leaf, &[("note", json!("n"))]);
    let record = r.shared_record(&leaf, "sh0");
    r.put(&record, &names.iter().map(|n| (n.clone(), json!("v"))).collect());
    let bob = principal("bob");
    let mark = r.mark();
    assert_eq!(names_of(&r.one_by_one(&bob, &leaf, &asked)), asked);
    assert!(r.reads_since(mark, &record) >= 10, "control: the reads of the definition's record are counted");

    let mark = r.mark();
    assert_eq!(names_of(&r.many(&bob, &leaf, &asked).expect("get-many-at")), asked);
    assert_eq!(r.reads_since(mark, &record), 1, "reads of the definition's record");
    assert_eq!(r.reads_since(mark, &leaf), 1, "reads of the object");
}

const LEVELS: [&str; 3] = ["top", "deep", "deeper"];

/// A verb at each level declares one `shared` name, so the names of the leaf come from three records.
fn three_definitions(exec: &WasmtimeExecutor, root: &str) -> (String, Vec<String>) {
    let mut at = root.to_string();
    let mut records = Vec::new();
    for (depth, name) in LEVELS.iter().enumerate() {
        if depth > 0 {
            at = format!("{at}/{name}");
        }
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.data_properties = vec![shared(name)];
        let handler: NativeHandler = Arc::new(|_: &mut NativeCtx| Ok(Vec::new()));
        exec.register_native_verb(&format!("{at}:decl"), spec, handler);
    }
    let leaf = format!("{at}/leaf");
    exec.ctx.store.put_attrs(&leaf, &record(&["public"], &[("note", json!("n"))])).expect("seed");
    for name in LEVELS {
        let rule = exec.ctx.registry.resolve_property(&leaf, name).expect("declared");
        let shared = format!("@shared/{}", rule.shared_path().expect("a shared rule"));
        let values = Attrs::from([(name.to_string(), json!(format!("held at {name}")))]);
        exec.ctx.store.put_attrs(&shared, &values).expect("seed");
        records.push(shared);
    }
    (leaf, records)
}

fn shared_values_of_several_definitions_cost_one_read_each(stores: Stores) {
    let r = rig(stores(), vec![]);
    let (leaf, records) = three_definitions(&r.exec, &r.root);
    assert_eq!(records.iter().collect::<std::collections::BTreeSet<_>>().len(), 3, "control: {records:?}");
    let asked = ["deep", "deeper", "note", "top"];
    let bob = principal("bob");
    let looped = r.one_by_one(&bob, &leaf, &asked);
    assert_eq!(names_of(&looped), asked);

    let mark = r.mark();
    let got = r.many(&bob, &leaf, &asked).expect("get-many-at");
    assert_eq!(show(&got), show(&looped));
    for record in records.iter().chain([&leaf]) {
        assert_eq!(r.reads_since(mark, record), 1, "reads of {record}");
    }
}

// ---- the grant, the kind and the write scope ----

fn the_grant_decides_and_a_function_may_call(stores: Stores) {
    let r = rig(stores(), vec![]);
    let path = format!("{}/o", r.root);
    r.public(&path, &[("k", json!("v"))]);
    let bob = principal("bob");
    let mut st = r.frame(&bob);
    st.effective.data = false;
    st.own.data = false;
    let mark = r.mark();
    assert!(r.many_in(&mut st, &path, strings(&["k"])).expect("no grant, no error").is_empty());
    assert_eq!(r.mark(), mark, "nothing was read");

    let mut st = r.frame(&bob);
    st.kind = VerbKind::Function;
    assert_eq!(names_of(&r.many_in(&mut st, &path, strings(&["k"])).expect("a function reads")), ["k"]);

    let ran = Arc::new(AtomicBool::new(false));
    let (f, p) = (ran.clone(), path.clone());
    r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let write = ctx.set_at(&p, "k", "w").expect_err("control: the scope admits no write");
        assert_eq!(write.code, "forbidden");
        assert_eq!(ctx.get_many_at(&p, &["k"])?, [("k".to_string(), json!("v"))]);
        f.store(true, SeqCst);
        Ok(())
    });
    let none = Arc::new(WriteScope::parse_value("none").expect("a write scope"));
    with_invoke_write_scope(Some(none), || r.call(&format!("{path}:go"), &bob)).expect("the verb runs");
    assert!(ran.load(SeqCst));
}

// ---- errors ----

fn a_store_fault_at_any_record_ends_the_call(stores: Stores) {
    let mut props = PQR.map(|n| inherited(n, Subject::Public)).to_vec();
    props.push(shared("sh"));
    let r = rig(stores(), props);
    let leaf = format!("{}/leaf", r.root);
    r.public(&r.root, &[("p", json!("v"))]);
    r.public(&leaf, &[("note", json!("n"))]);
    let record = r.shared_record(&leaf, "sh");
    r.put(&record, &Attrs::from([("sh".to_string(), json!("v"))]));
    let asked = ["note", "p", "sh"];
    for path in [&leaf, &r.root, &record] {
        r.store.fail_get_attrs(path);
        let before = r.store.injected();
        let e = r.many(&principal("bob"), &leaf, &asked).expect_err("a store fault is no absent value");
        assert_eq!(refusal(e).0, 503, "{path}");
        assert!(r.store.injected() > before, "the fault at {path} was met");
        r.store.heal();
    }
    assert_eq!(names_of(&r.many(&principal("bob"), &leaf, &asked).expect("healed")), asked);
}

/// The wall is looked at between two ancestors, so a walk does not go on to the top after it.
#[test]
fn the_wall_ends_the_walk_between_two_ancestors() {
    let (r, leaf) = chain(mem(), 8, Subject::Public, json!("held"));
    let near = format!("{}{}", r.root, "/s".repeat(7));
    r.public(&near, &[("note", json!("n"))]);
    let bob = principal("bob");
    assert_eq!(names_of(&r.many(&bob, &leaf, &PQR).expect("control: no wall")), PQR);

    let mut st = r.frame(&bob);
    let wall = Instant::now() + Duration::from_secs(2);
    st.wall.deadline = Some(wall);
    let past = Arc::new(Mutex::new(None));
    let (at, store) = (past.clone(), r.store.clone());
    r.store.after_next_get_attrs(
        &near,
        Box::new(move || {
            std::thread::sleep(wall.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
            *at.lock().unwrap() = Some(store.get_attrs_log().len());
        }),
    );
    let out = r.many_in(&mut st, &leaf, strings(&PQR));
    let mark = past.lock().unwrap().expect("the nearest ancestor was read before the wall");
    let Err(e) = out else { panic!("the walk went on past the wall") };
    let ended = classify_trap_inner(false, e);
    assert!(matches!(ended, InvokeError::Timeout), "{ended:?}");
    let later = r.store.get_attrs_log()[mark..].to_vec();
    assert!(later.is_empty(), "read after the wall: {later:?}");
}

// ---- several definitions ----

/// A verb at each of `reads.len()` levels declares one `shared` name with that read rule. Gives the leaf, the
/// names and the record of each.
fn definitions(exec: &WasmtimeExecutor, root: &str, reads: &[Subject]) -> (String, Vec<String>, Vec<String>) {
    let mut at = root.to_string();
    let mut names = Vec::new();
    for (depth, read) in reads.iter().enumerate() {
        if depth > 0 {
            at = format!("{at}/l{depth}");
        }
        let name = format!("sh{depth:03}");
        let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        spec.data_properties = vec![prop(&name, PropScope::Shared, false, read.clone(), None)];
        let handler: NativeHandler = Arc::new(|_: &mut NativeCtx| Ok(Vec::new()));
        exec.register_native_verb(&format!("{at}:decl"), spec, handler);
        names.push(name);
    }
    let leaf = format!("{at}/leaf");
    exec.ctx.store.put_attrs(&leaf, &record(&["public"], &[("note", json!("n"))])).expect("seed");
    let records = names
        .iter()
        .map(|name| {
            let rule = exec.ctx.registry.resolve_property(&leaf, name).expect("declared");
            format!("@shared/{}", rule.shared_path().expect("a shared rule"))
        })
        .collect();
    (leaf, names, records)
}

/// What the object's record and one load of records may take, past the largest value and the bound.
const CHUNK: usize = 8 << 20;
const BIG: usize = 1 << 20;
const DEFINITIONS: usize = 24;

/// However many large records a call reads, it holds at once no more than the object's record, one chunk of
/// records and the values it may return.
fn large_shared_records_are_not_held_together(stores: Stores) {
    use super::data::inherit_test_hooks::{held_at_judgement, held_peak, reset_held};
    let _bound = LimitOverride::set(SMALL_BOUND);
    let r = rig(stores(), vec![]);
    let mut reads = vec![Subject::Owner; DEFINITIONS];
    reads[0] = Subject::Public;
    let (leaf, names, records) = definitions(&r.exec, &r.root, &reads);
    for (i, (name, record)) in names.iter().zip(&records).enumerate() {
        // The first value fits under the bound and is kept; each later one is past it.
        let value = if i == 0 { part() } else { json!("x".repeat(BIG)) };
        r.put(record, &Attrs::from([(name.clone(), value)]));
    }
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    // The object's record is small here.
    let most = 1024 + CHUNK + SMALL_BOUND;
    let within = |who: &str| {
        let peak = held_peak();
        assert!(peak >= BIG, "{who}: the gauge saw no large record, only {peak} bytes");
        assert!(peak <= most, "{who}: {peak} bytes held at once, at most {most}");
    };

    reset_held();
    let got = r.many(&principal("bob"), &leaf, &asked).expect("one public value");
    assert_eq!(names_of(&got), [asked[0]]);
    within("a reader of one value");

    reset_held();
    let e = r.many(&principal("alice"), &leaf, &asked).expect_err("the owner's values are past the bound");
    assert_eq!(refusal(e).1, "memory-limit");
    within("the owner");
    // Past the bound no value stays kept while the answer is judged.
    let held = held_at_judgement();
    assert!(held > 0 && held <= 1024, "{held} bytes held at the judgement of a read past the bound");
}

fn an_unreadable_record_among_several_ends_the_call(stores: Stores) {
    let r = rig(stores(), vec![]);
    let (leaf, records) = three_definitions(&r.exec, &r.root);
    let asked = ["deep", "deeper", "note", "top"];
    let bob = principal("bob");
    for record in &records {
        r.store.fail_get_attrs(record);
        let before = r.store.injected();
        let e = r.many(&bob, &leaf, &asked).expect_err("an unreadable record is no absent value");
        assert_eq!(refusal(e).0, 503, "{record}");
        assert!(r.store.injected() > before, "the fault at {record} was met");
        r.store.heal();
    }
    assert_eq!(names_of(&r.many(&bob, &leaf, &asked).expect("healed")), asked);
}

/// The object's record and a `shared` value it admits the reader to are of one moment.
fn the_row_and_the_shared_values_are_of_one_moment(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    for several in [false, true] {
        let r = rig(stores(), if several { vec![] } else { vec![shared("sh")] });
        let (leaf, records, asked) = if several {
            let (leaf, records) = three_definitions(&r.exec, &r.root);
            (leaf, records, strings(&LEVELS))
        } else {
            let leaf = format!("{}/leaf", r.root);
            let record = r.shared_record(&leaf, "sh");
            (leaf, vec![record], strings(&["sh"]))
        };
        let object = |editor: &str| record(&["owner", "prop:editor"], &[("editor", json!(editor))]);
        let values = |v: &str| asked.iter().map(|n| (n.clone(), json!(v))).collect::<Attrs>();
        r.put(&leaf, &object("bob"));
        for record in &records {
            r.put(record, &values("before"));
        }
        let asked_names: Vec<&str> = asked.iter().map(String::as_str).collect();
        let bob = principal("bob");
        let got = r.many(&bob, &leaf, &asked_names).expect("control");
        assert_eq!(got.len(), asked.len(), "control: the reader reads each: {got:?}");

        let fired = Arc::new(AtomicBool::new(false));
        let (f, ctx, path, narrowed) = (fired.clone(), r.exec.ctx.clone(), leaf.clone(), object("carol"));
        let (held_in, after) = (records.clone(), values("after"));
        let change = move || {
            let put = |keys: &[&str], key: &str, attrs: &Attrs| {
                let mut body = || {
                    ctx.store.put_attrs(key, attrs).expect("the change");
                    Ok(())
                };
                ctx.coordinator.with_locks(keys, &mut body).expect("the writer's locks");
            };
            put(&[&path], &path, &narrowed);
            for record in &held_in {
                let def = record.trim_start_matches("@shared/");
                put(&[&path, &crate::registry::shared_lock_key(def)], record, &after);
            }
            f.store(true, SeqCst);
        };
        once_at(Point::BetweenRowAndShared, &leaf, "", Box::new(change));
        let got = r.many(&bob, &leaf, &asked_names).expect("get-many-at");
        assert!(fired.load(SeqCst), "the change was made between the two reads, several {several}");
        assert!(!show(&got).contains("after"), "several {several}: {got:?}");
    }
}

fn hidden_shared_values_do_not_count(stores: Stores) {
    let _bound = LimitOverride::set(SMALL_BOUND);
    let r = rig(stores(), vec![]);
    let reads = [Subject::Public, Subject::Owner, Subject::Owner];
    let (leaf, names, records) = definitions(&r.exec, &r.root, &reads);
    for (name, record) in names.iter().zip(&records) {
        r.put(record, &Attrs::from([(name.clone(), part())]));
    }
    let asked: Vec<&str> = names.iter().map(String::as_str).collect();
    let got = r.many(&principal("bob"), &leaf, &asked).expect("two of the three are hidden");
    assert_eq!(names_of(&got), [asked[0]]);
    let e = r.many(&principal("alice"), &leaf, &asked).expect_err("control: the owner reads all three");
    assert_eq!(refusal(e).1, "memory-limit");
}

// ---- rules that change, and the call's own writes ----

/// A name whose rule narrows while the call walks the ancestors is answered by the narrowed rule.
fn a_rule_narrowed_during_the_read_is_obeyed(stores: Stores) {
    let props = |read: Subject| {
        vec![
            inherited("p", Subject::Public),
            prop("k", PropScope::Instance, false, read.clone(), None),
            prop("sh", PropScope::Shared, false, read, None),
        ]
    };
    let r = rig(stores(), props(Subject::Public));
    let leaf = format!("{}/leaf", r.root);
    r.public(&r.root, &[("p", json!("v"))]);
    r.public(&leaf, &[("k", json!("v"))]);
    r.put(&r.shared_record(&leaf, "sh"), &Attrs::from([("sh".to_string(), json!("v"))]));
    let bob = principal("bob");
    let asked = ["k", "p", "sh"];
    assert_eq!(names_of(&r.many(&bob, &leaf, &asked).expect("control")), asked);

    let fired = Arc::new(AtomicBool::new(false));
    let (f, exec, route, next) = (fired.clone(), r.exec.clone(), format!("{}:decl", r.root), props(Subject::Owner));
    r.store.after_next_get_attrs(
        &r.root,
        Box::new(move || {
            let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
            spec.data_properties = next;
            let handler: NativeHandler = Arc::new(|_: &mut NativeCtx| Ok(Vec::new()));
            exec.register_native_verb(&route, spec, handler);
            f.store(true, SeqCst);
        }),
    );
    let got = r.many(&bob, &leaf, &asked).expect("get-many-at");
    assert!(fired.load(SeqCst), "the rules narrowed during the read");
    assert_eq!(names_of(&got), ["p"]);
}

/// A `prop:` rule names its reader from the object as the call's own writes leave it, where `get-at` does.
fn prop_rules_see_the_calls_writes_as_in_get_at(stores: Stores) {
    let mut outcomes = std::collections::BTreeSet::new();
    let asked = ["editor", "secret", "sheet"];
    for atomic in [false, true] {
        for (before, after) in [("carol", "bob"), ("bob", "carol")] {
            let secret = prop("secret", PropScope::Instance, false, Subject::Prop("editor".into()), None);
            let sheet = prop("sheet", PropScope::Shared, false, Subject::Prop("editor".into()), None);
            let r = rig_at(stores(), vec![secret, sheet], atomic);
            let seeds = [("editor", json!(before)), ("secret", json!("s"))];
            let (own, other) = (format!("{}/own", r.root), format!("{}/other", r.root));
            r.public(&own, &seeds);
            r.public(&other, &seeds);
            let record = r.shared_record(&own, "sheet");
            r.put(&record, &Attrs::from([("sheet".to_string(), json!("v"))]));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let (log, o) = (seen.clone(), other.clone());
            r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
                let own = ctx.object_path().to_string();
                for path in [&o, &own] {
                    ctx.set_at(path, "editor", after)?;
                    let want = native_one_by_one(ctx, path, &asked)?;
                    assert_eq!(ctx.get_many_at(path, &asked)?, want, "{path}, {after}, {atomic}");
                    log.lock().unwrap().push(want.iter().any(|(name, _)| name == "sheet"));
                }
                Ok(())
            });
            r.call(&format!("{own}:go"), &principal("bob")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2, "both comparisons ran");
            outcomes.extend(seen.iter().copied());
        }
    }
    assert_eq!(outcomes, [false, true].into(), "control: the rule admits in one case and refuses in another");
}

// ---- the bound object and held writes ----

/// On the verb's own object, not stored yet, one walk finds all the inherited values.
fn the_bound_object_walks_its_ancestors_once(stores: Stores) {
    let (r, _) = chain(stores(), 3, Subject::Public, json!("held"));
    let holders: Vec<String> = (0..3).map(|i| format!("{}{}", r.root, "/s".repeat(i))).collect();
    let ran = Arc::new(AtomicBool::new(false));
    let (f, store, above) = (ran.clone(), r.store.clone(), holders.clone());
    let route = format!("{}/{{id}}:go", holders[2].clone() + "/s");
    r.verb(&route, VerbKind::Action, vec![], &[], move |ctx| {
        ctx.set("note", "w")?;
        let own = ctx.object_path().to_string();
        let mark = store.get_attrs_log().len();
        let got = ctx.get_many_at(&own, &PQR)?;
        let reads = store.get_attrs_log()[mark..].to_vec();
        assert_eq!(got.len(), PQR.len(), "{got:?}");
        for holder in &above {
            assert_eq!(reads.iter().filter(|p| *p == holder).count(), 1, "reads of {holder}: {reads:?}");
        }
        assert_eq!(got, native_one_by_one(ctx, &own, &PQR)?);
        f.store(true, SeqCst);
        Ok(())
    });
    r.call(&format!("{}/s/new:go", holders[2]), &principal("bob")).expect("the verb runs");
    assert!(ran.load(SeqCst));
}

/// The wall is looked at between two ancestors of the verb's own object too.
fn the_wall_ends_the_walk_of_the_bound_object(stores: Stores) {
    const WALL: Duration = Duration::from_secs(2);
    let (r, leaf) = chain(stores(), 3, Subject::Public, json!("held"));
    let near = format!("{}/s/s", r.root);
    let after_wall = Arc::new(Mutex::new(None));
    let (out, store, at) = (after_wall.clone(), r.store.clone(), near.clone());
    r.verb_walled(&format!("{leaf}/{{id}}:go"), VerbKind::Action, WALL.as_millis() as u64, vec![], &[], move |ctx| {
        let wall = Instant::now() + WALL;
        ctx.set("note", "w")?;
        let own = ctx.object_path().to_string();
        let past = Arc::new(Mutex::new(None));
        let (p, log) = (past.clone(), store.clone());
        store.after_next_get_attrs(
            &at,
            Box::new(move || {
                std::thread::sleep(wall.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
                *p.lock().unwrap() = Some(log.get_attrs_log().len());
            }),
        );
        let got = ctx.get_many_at(&own, &PQR);
        let mark = past.lock().unwrap().expect("the nearest holder was read before the wall");
        *out.lock().unwrap() = Some((got.is_err(), store.get_attrs_log()[mark..].to_vec()));
        got.map(drop)
    });
    let ended = r.call(&format!("{leaf}/new:go"), &principal("bob"));
    let (refused, later) = after_wall.lock().unwrap().take().expect("the verb ran");
    assert!(refused && later.is_empty(), "past the wall: refused {refused}, read {later:?}");
    assert!(matches!(ended, Err(InvokeError::Timeout)), "{ended:?}");
}

const FIFTY: usize = 50;

/// The reads of `target` that one `get-many-at` of `path` makes, in a call that first wrote `target`.
fn reads_of_a_written_object(r: &Rig, target: &str, path: &str, names: Vec<String>) -> usize {
    static N: AtomicUsize = AtomicUsize::new(0);
    let id = N.fetch_add(1, SeqCst);
    let count = Arc::new(AtomicUsize::new(usize::MAX));
    let (c, store, t, p) = (count.clone(), r.store.clone(), target.to_string(), path.to_string());
    let bound = format!("{}/v{id}", r.root);
    r.public(&bound, &[]);
    r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
        ctx.set_at(&t, "written", "w")?;
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mark = store.get_attrs_log().len();
        let got = ctx.get_many_at(&p, &names)?;
        assert!(got.is_empty(), "nothing here is this caller's to read: {got:?}");
        c.store(store.get_attrs_log()[mark..].iter().filter(|x| **x == t).count(), SeqCst);
        Ok(())
    });
    r.call(&format!("{bound}:go"), &principal("bob")).unwrap_or_else(|e| panic!("{e:?}"));
    assert_ne!(count.load(SeqCst), usize::MAX, "the verb read");
    count.load(SeqCst)
}

/// An object the call wrote and may not read is looked at as often for fifty names as for one.
fn a_written_object_is_compared_once_for_all_names(stores: Stores) {
    let r = rig_at(stores(), vec![], true);
    let target = format!("{}/closed", r.root);
    r.put(&target, &record(&["owner"], &[]));
    let names = |n: usize| (0..n).map(|i| format!("n{i:02}")).collect::<Vec<_>>();
    let one = reads_of_a_written_object(&r, &target, &target, names(1));
    let fifty = reads_of_a_written_object(&r, &target, &target, names(FIFTY));
    assert_eq!(fifty, one, "reads of the object for {FIFTY} names and for one");
}

/// The same for an ancestor the call wrote, which holds the inherited values asked for.
fn a_written_holder_is_compared_once_for_all_names(stores: Stores) {
    let names: Vec<String> = (0..FIFTY).map(|i| format!("n{i:02}")).collect();
    let props = names.iter().map(|n| inherited(n, Subject::Public)).collect();
    let r = rig_at(stores(), props, true);
    let values: Vec<(&str, Value)> = names.iter().map(|n| (n.as_str(), json!("h"))).collect();
    r.put(&r.root, &record(&["owner"], &values));
    let leaf = format!("{}/a/leaf", r.root);
    r.public(&leaf, &[]);
    let one = reads_of_a_written_object(&r, &r.root, &leaf, names[..1].to_vec());
    let fifty = reads_of_a_written_object(&r, &r.root, &leaf, names.clone());
    assert_eq!(fifty, one, "reads of the holder for {FIFTY} names and for one");
}

/// The wall is looked at between two `shared` records.
fn the_wall_ends_the_read_between_two_shared_records(stores: Stores) {
    let r = rig(stores(), vec![]);
    let (leaf, records) = three_definitions(&r.exec, &r.root);
    let asked = ["deep", "deeper", "top"];
    let bob = principal("bob");
    assert_eq!(names_of(&r.many(&bob, &leaf, &asked).expect("control: no wall")), asked);

    let mut st = r.frame(&bob);
    let wall = Instant::now() + Duration::from_secs(2);
    st.wall.deadline = Some(wall);
    let past = Arc::new(Mutex::new(None));
    let (at, store) = (past.clone(), r.store.clone());
    let first = records.iter().min().expect("records").clone();
    r.store.after_next_get_attrs(
        &first,
        Box::new(move || {
            std::thread::sleep(wall.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
            *at.lock().unwrap() = Some(store.get_attrs_log().len());
        }),
    );
    let out = r.many_in(&mut st, &leaf, strings(&asked));
    let mark = past.lock().unwrap().expect("the first record was read before the wall");
    let Err(e) = out else { panic!("the read went on past the wall") };
    assert!(matches!(classify_trap_inner(false, e), InvokeError::Timeout));
    let later = r.store.get_attrs_log()[mark..].to_vec();
    assert!(later.is_empty(), "read after the wall: {later:?}");
}

// ---- a stored bound object, and a row that changes under a long read ----

/// On a stored object, the verb's own buffered writes answer as in `get-at`, inherited and shared names included.
fn a_stored_bound_objects_writes_answer_as_in_get_at(stores: Stores) {
    const NAMES: [&str; 7] = ["added", "changed", "gone", "kept", "mine", "p", "s"];
    for atomic in [false, true] {
        let props = vec![inherited("p", Subject::Public), inherited("gone", Subject::Public), shared("s")];
        let r = rig_at(stores(), props, atomic);
        r.public(&r.root, &[("p", json!("held")), ("gone", json!("held"))]);
        let own = format!("{}/own", r.root);
        r.public(&own, &[("kept", json!("old")), ("changed", json!("old")), ("gone", json!("local"))]);
        r.put(&r.shared_record(&own, "s"), &Attrs::from([("s".to_string(), json!("of the declarer"))]));
        let ran = Arc::new(AtomicBool::new(false));
        let done = ran.clone();
        let route = format!("{}/{{id}}:go", r.root);
        r.verb(&route, VerbKind::Action, vec![shared("mine")], &[], move |ctx| {
            let own = ctx.object_path().to_string();
            let check = |ctx: &mut NativeCtx, after: &str| {
                let got = ctx.get_many_at(&own, &NAMES)?;
                assert_eq!(got, native_one_by_one(ctx, &own, &NAMES)?, "after {after}, atomic {atomic}");
                let mut got: std::collections::BTreeMap<String, Value> = got.into_iter().collect();
                got.retain(|name, _| name != "p" && name != "s" && name != "kept");
                Ok::<_, InvocationError>(got)
            };
            ctx.set("changed", "new")?;
            ctx.set("added", "new")?;
            ctx.set("mine", "new")?;
            let set = check(ctx, "a set")?;
            assert_eq!(set.get("gone"), Some(&json!("local")), "{set:?}");
            assert_eq!(set.get("changed"), Some(&json!("new")), "{set:?}");
            assert_eq!(set.get("mine"), Some(&json!("new")), "{set:?}");
            ctx.remove("gone")?;
            let removed = check(ctx, "a remove")?;
            assert_eq!(removed.get("gone"), Some(&json!("held")), "{removed:?}");
            ctx.delete()?;
            let deleted = check(ctx, "a delete")?;
            assert!(deleted.is_empty(), "{deleted:?}");
            done.store(true, SeqCst);
            Ok(())
        });
        r.call(&format!("{own}:go"), &principal("alice")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
        assert!(ran.load(SeqCst), "the verb ran, atomic {atomic}");
    }
}

/// With more shared records than one statement reads, a row that changes before the later ones is read again, and
/// the answer comes from the new row.
#[cfg(feature = "postgres")]
fn a_row_changed_before_the_later_records_is_read_again(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    for revoked in [false, true] {
        let r = rig(stores(), vec![]);
        let (leaf, names, records) = definitions(&r.exec, &r.root, &vec![Subject::Public; 100]);
        for (name, record) in names.iter().zip(&records) {
            r.put(record, &Attrs::from([(name.clone(), json!("held"))]));
        }
        let mut asked: Vec<&str> = names.iter().map(String::as_str).collect();
        asked.push("note");
        let bob = principal("bob");
        assert_eq!(r.many(&bob, &leaf, &asked).expect("control").len(), asked.len());

        let fired = Arc::new(AtomicBool::new(false));
        let (f, store, path) = (fired.clone(), r.exec.ctx.store.clone(), leaf.clone());
        let change = move || {
            let read = if revoked { "owner" } else { "public" };
            store.put_attrs(&path, &record(&[read], &[("note", json!("new"))])).expect("the change");
            f.store(true, SeqCst);
        };
        once_at(Point::BetweenRowAndShared, &leaf, "", Box::new(change));
        let got = r.many(&bob, &leaf, &asked).expect("get-many-at");
        assert!(fired.load(SeqCst), "the row was changed during the read");
        if revoked {
            assert!(got.is_empty(), "the new row does not admit the caller: {:?}", names_of(&got));
        } else {
            let note = got.iter().find(|(name, _)| name == "note").map(|(_, value)| value.clone());
            assert!(
                matches!(&note, Some(PropertyValue::Text(text)) if text == "new"),
                "the answer is from the new row"
            );
        }
    }
}

// ---- a written name that a rule reads by ----

fn by_editor(name: &str, inherit: bool) -> PropertyDef {
    prop(name, PropScope::Instance, inherit, Subject::Prop("editor".into()), None)
}

fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("n{i:02}")).collect()
}

const SEVERAL: usize = 20;

/// What one `get-many-at` of `path` by bob made of a call that first wrote `editor` at `target`.
struct AfterEditor {
    got: Vec<(String, Value)>,
    by_one: Vec<(String, Value)>,
    target_reads: usize,
}

/// `armed` runs after the first read of `target` that `get-many-at` makes.
fn read_after_editor(r: &Rig, target: &str, path: &str, armed: Option<Attrs>) -> AfterEditor {
    static N: AtomicUsize = AtomicUsize::new(0);
    let bound = format!("{}/v{}", r.root, N.fetch_add(1, SeqCst));
    r.public(&bound, &[]);
    let out = Arc::new(Mutex::new(None));
    let fired = Arc::new(AtomicBool::new(false));
    let (o, f, store, t, p) = (out.clone(), fired.clone(), r.store.clone(), target.to_string(), path.to_string());
    let change = armed.is_some();
    r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
        ctx.set_at(&t, "editor", "bob")?;
        let names = numbered(SEVERAL);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        if let Some(next) = armed.clone() {
            let (f, writer, at) = (f.clone(), store.clone(), t.clone());
            store.after_next_get_attrs(
                &t,
                Box::new(move || {
                    writer.put_attrs(&at, &next).expect("another writer's save");
                    f.store(true, SeqCst);
                }),
            );
        }
        let mark = store.get_attrs_log().len();
        let got = ctx.get_many_at(&p, &names)?;
        let target_reads = store.get_attrs_log()[mark..].iter().filter(|x| **x == t).count();
        let by_one = native_one_by_one(ctx, &p, &names)?;
        *o.lock().unwrap() = Some(AfterEditor { got, by_one, target_reads });
        Ok(())
    });
    r.call(&format!("{bound}:go"), &principal("bob")).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(fired.load(SeqCst), change, "the other writer saved during the read");
    let read = out.lock().unwrap().take().expect("the verb read");
    read
}

fn versioned(editor: &str, value: &str) -> Attrs {
    let mut values: Vec<(String, Value)> = numbered(SEVERAL).into_iter().map(|n| (n, json!(value))).collect();
    values.push(("editor".into(), json!(editor)));
    record(&["public"], &values.iter().map(|(n, v)| (n.as_str(), v.clone())).collect::<Vec<_>>())
}

/// The object and the path asked: one object, or a holder above the leaf that is read.
fn editor_rig(stores: Stores, held: bool) -> (Rig, String, String) {
    let props = numbered(SEVERAL).iter().map(|n| by_editor(n, held)).collect();
    let r = rig_at(stores(), props, true);
    if held {
        let leaf = format!("{}/a/leaf", r.root);
        r.public(&leaf, &[]);
        let root = r.root.clone();
        (r, root, leaf)
    } else {
        let x = format!("{}/x", r.root);
        (r, x.clone(), x)
    }
}

fn a_written_prop_name_compares_the_object_once(stores: Stores) {
    let (r, target, path) = editor_rig(stores, false);
    r.put(&target, &versioned("carol", "v1"));
    let read = read_after_editor(&r, &target, &path, None);
    assert_eq!(read.got.len(), SEVERAL, "the written editor reads each: {:?}", read.got);
    assert_eq!(read.got, read.by_one);
    assert_eq!(read.target_reads, 1, "reads of the object for {SEVERAL} names");
}

fn a_written_prop_name_compares_a_holder_once(stores: Stores) {
    let (r, target, path) = editor_rig(stores, true);
    r.put(&target, &versioned("carol", "v1"));
    let read = read_after_editor(&r, &target, &path, None);
    assert_eq!(read.got.len(), SEVERAL, "the written editor reads each: {:?}", read.got);
    assert_eq!(read.got, read.by_one);
    // The walk's read and one comparison.
    assert!(read.target_reads <= 2, "{} reads of the holder for {SEVERAL} names", read.target_reads);
}

/// Another writer's save during the read: every name answers from the version before it or the one after.
fn a_save_during_a_read_by_a_written_prop_name_gives_one_version(stores: Stores) {
    for held in [false, true] {
        let (r, target, path) = editor_rig(stores, held);
        r.put(&target, &versioned("bob", "v1"));
        let read = read_after_editor(&r, &target, &path, Some(versioned("bob", "v2")));
        assert_eq!(read.got.len(), SEVERAL, "held {held}: {:?}", read.got);
        let versions: std::collections::BTreeSet<String> = read.got.iter().map(|(_, v)| v.to_string()).collect();
        assert_eq!(versions.len(), 1, "held {held}: values of two versions: {:?}", read.got);
    }
}

/// A comparison kept from a `get-at` before another writer's save: the names that answer without reading by the
/// written name, and those that do, are of one version.
fn a_kept_comparison_and_a_later_save_give_one_version(stores: Stores) {
    for held in [false, true] {
        let mut props: Vec<PropertyDef> = numbered(SEVERAL).iter().map(|n| by_editor(n, held)).collect();
        props.push(prop("a", PropScope::Instance, held, Subject::Public, None));
        let r = rig_at(stores(), props, true);
        let target = if held { r.root.clone() } else { format!("{}/x", r.root) };
        let path = if held { format!("{}/a/leaf", r.root) } else { target.clone() };
        if held {
            r.public(&path, &[]);
        }
        let version = |value: &str| {
            let mut next = versioned("bob", value);
            next.insert("a".into(), json!(value));
            next
        };
        r.put(&target, &version("v1"));
        let bound = format!("{}/w", r.root);
        r.public(&bound, &[]);
        let ran = Arc::new(AtomicBool::new(false));
        let (done, writer, t, p, next) = (ran.clone(), r.store.clone(), target, path, version("v2"));
        r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
            ctx.set_at(&t, "editor", "bob")?;
            assert_eq!(ctx.get_at(&p, "a")?.as_deref(), Some("v1"));
            writer.put_attrs(&t, &next).expect("another writer's save");
            let mut names = numbered(SEVERAL);
            names.push("a".into());
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let got = ctx.get_many_at(&p, &names)?;
            assert_eq!(got.len(), names.len(), "held {held}: {got:?}");
            let versions: std::collections::BTreeSet<String> = got.iter().map(|(_, v)| v.to_string()).collect();
            assert_eq!(versions.len(), 1, "held {held}: values of two versions: {got:?}");
            done.store(true, SeqCst);
            Ok(())
        });
        r.call(&format!("{bound}:go"), &principal("bob")).unwrap_or_else(|e| panic!("held {held}: {e:?}"));
        assert!(ran.load(SeqCst));
    }
}

/// The wall is looked at between two names that a held object answers.
fn the_wall_ends_the_read_of_a_held_objects_names(stores: Stores) {
    const WALL: Duration = Duration::from_secs(2);
    let (r, x, _) = editor_rig(stores, false);
    r.put(&x, &versioned("carol", "v1"));
    let bound = format!("{}/w", r.root);
    r.public(&bound, &[]);
    let seen = Arc::new(Mutex::new(None));
    let (out, store, t) = (seen.clone(), r.store.clone(), x.clone());
    r.verb_walled(&format!("{bound}:go"), VerbKind::Action, WALL.as_millis() as u64, vec![], &[], move |ctx| {
        let wall = Instant::now() + WALL;
        ctx.set_at(&t, "editor", "bob")?;
        let names = numbered(SEVERAL);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let slept = Arc::new(AtomicBool::new(false));
        let s = slept.clone();
        store.after_next_get_attrs(
            &t,
            Box::new(move || {
                std::thread::sleep(wall.saturating_duration_since(Instant::now()) + Duration::from_millis(20));
                s.store(true, SeqCst);
            }),
        );
        let got = ctx.get_many_at(&t, &names);
        *out.lock().unwrap() = Some((slept.load(SeqCst), got.is_err()));
        got.map(drop)
    });
    let ended = r.call(&format!("{bound}:go"), &principal("bob"));
    let (slept, refused) = seen.lock().unwrap().take().expect("the verb ran");
    assert!(slept, "the object was read during the call");
    assert!(refused, "the names were answered past the wall");
    assert!(matches!(ended, Err(InvokeError::Timeout)), "{ended:?}");
}

// ---- names of the bound object that its copy no longer answers for ----

/// A stored object under `root/s`, which holds `names` locally and inherits each from the root.
fn local_and_inherited(stores: Stores, names: &[String]) -> (Rig, String) {
    let props = names.iter().map(|n| inherited(n, Subject::Public)).collect();
    let r = rig(stores(), props);
    let held: Vec<(&str, Value)> = names.iter().map(|n| (n.as_str(), json!("held"))).collect();
    r.public(&r.root, &held);
    r.public(&format!("{}/s", r.root), &[]);
    let own = format!("{}/s/own", r.root);
    (r, own)
}

fn reads_and_decisions(store: &FaultStore, layer: &crate::telemetry::test_capture::CaptureLayer) -> (usize, usize) {
    (store.get_attrs_log().len(), crate::tests::spans_tests::policy_spans(layer).len())
}

/// However many names the call removed from an object that another writer has changed, what shows in their place
/// is resolved once for them all.
fn removed_names_of_a_changed_object_are_resolved_once(stores: Stores) {
    let names = numbered(10);
    let (r, own) = local_and_inherited(stores, &names);
    let local: Vec<(&str, Value)> = names.iter().map(|n| (n.as_str(), json!("local"))).collect();
    r.public(&own, &local);
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let ran = Arc::new(AtomicBool::new(false));
    let (done, store, above, asked) =
        (ran.clone(), r.store.clone(), [r.root.clone(), format!("{}/s", r.root)], names.clone());
    let (writer, seed) = (r.exec.ctx.store.clone(), local.iter().map(|(n, v)| (*n, v.clone())).collect::<Vec<_>>());
    let mut next = record(&["public"], &seed);
    next.insert("other".into(), json!("changed"));
    r.verb(&format!("{}/s/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        let asked: Vec<&str> = asked.iter().map(String::as_str).collect();
        for name in &asked {
            ctx.remove(name)?;
        }
        writer.put_attrs(&own, &next).expect("another writer's save");
        assert_eq!(ctx.get("other")?.as_deref(), Some("changed"), "the copy no longer answers");
        let (mark, decided) = reads_and_decisions(&store, &layer);
        let got = ctx.get_many_at(&own, &asked)?;
        let reads = store.get_attrs_log()[mark..].to_vec();
        let decisions = reads_and_decisions(&store, &layer).1 - decided;
        assert_eq!(got.len(), asked.len(), "{got:?}");
        assert_eq!(got, native_one_by_one(ctx, &own, &asked)?);
        for path in &above {
            let count = reads.iter().filter(|p| *p == path).count();
            assert!(count <= 2, "{count} reads of {path}: {reads:?}");
        }
        assert!((1..=4).contains(&decisions), "{decisions} policy decisions");
        done.store(true, SeqCst);
        Ok(())
    });
    r.call(&format!("{own}:go"), &principal("alice")).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ran.load(SeqCst));
}

/// A removed inherited name beside an inherited one the call did not write: both answer as `get-at` does, each
/// ancestor is read at most twice and four policy decisions are made.
fn a_removed_and_an_unwritten_inherited_name_cost_two_walks(stores: Stores) {
    let names = strings(&["gone", "p"]);
    let (r, own) = local_and_inherited(stores, &names);
    r.public(&own, &[("gone", json!("local"))]);
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let ran = Arc::new(AtomicBool::new(false));
    let (done, store, above) = (ran.clone(), r.store.clone(), [r.root.clone(), format!("{}/s", r.root)]);
    r.verb(&format!("{}/s/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        ctx.remove("gone")?;
        let (mark, decided) = reads_and_decisions(&store, &layer);
        let got = ctx.get_many_at(&own, &["gone", "p"])?;
        let reads = store.get_attrs_log()[mark..].to_vec();
        let decisions = reads_and_decisions(&store, &layer).1 - decided;
        assert_eq!(got, native_one_by_one(ctx, &own, &["gone", "p"])?);
        assert_eq!(got.len(), 2, "{got:?}");
        for path in &above {
            let count = reads.iter().filter(|p| *p == path).count();
            assert!((1..=2).contains(&count), "{count} reads of {path}: {reads:?}");
        }
        assert_eq!(decisions, 4, "policy decisions");
        done.store(true, SeqCst);
        Ok(())
    });
    r.call(&format!("{own}:go"), &principal("alice")).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ran.load(SeqCst));
}

/// Another writer stores an object the call is creating while its ancestors are walked: the names answer as
/// `get-at` does from what is stored.
fn an_object_stored_during_the_walk_answers_from_the_store(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    let r = rig(stores(), vec![inherited("p", Subject::Public)]);
    r.public(&r.root, &[("p", json!("held"))]);
    let own = format!("{}/new", r.root);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, root) = (ran.clone(), r.exec.ctx.store.clone(), r.root.clone());
    r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        ctx.set("mine", "w")?;
        let fired = Arc::new(AtomicBool::new(false));
        let (f, store, at) = (fired.clone(), writer.clone(), own.clone());
        once_at(
            Point::AskAncestor,
            &root,
            "",
            Box::new(move || {
                store.put_attrs(&at, &record(&["public"], &[("p", json!("theirs"))])).expect("the other writer");
                f.store(true, SeqCst);
            }),
        );
        let got = ctx.get_many_at(&own, &["mine", "p"])?;
        assert!(fired.load(SeqCst), "the object was stored during the walk");
        let want = [("mine".to_string(), json!("w")), ("p".to_string(), json!("theirs"))];
        assert_eq!(got, want);
        assert_eq!(got, native_one_by_one(ctx, &own, &["mine", "p"])?);
        done.store(true, SeqCst);
        // The creation is refused at commit, which this cell does not judge.
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{own}:go"), &principal("alice"));
    assert!(ran.load(SeqCst), "the verb compared");
}

// ---- values held together ----

/// `p` and `q` inherited, and one `shared` name at each of two definitions above the leaf.
fn inherited_and_two_shared(stores: Stores) -> (Rig, String) {
    let r = rig(stores(), vec![inherited("p", Subject::Public), inherited("q", Subject::Public), shared("sha")]);
    r.verb(&format!("{}/l1:decl", r.root), VerbKind::Action, vec![shared("shb")], &[], |_| Ok(()));
    let leaf = format!("{}/l1/leaf", r.root);
    r.public(&r.root, &[("p", part()), ("q", part())]);
    r.public(&leaf, &[]);
    for name in ["sha", "shb"] {
        r.put(&r.shared_record(&leaf, name), &Attrs::from([(name.to_string(), part())]));
    }
    assert_ne!(r.shared_record(&leaf, "sha"), r.shared_record(&leaf, "shb"), "control: two records");
    (r, leaf)
}

fn inherited_and_shared_values_are_held_under_one_total(stores: Stores) {
    use super::data::inherit_test_hooks::{reset_values, values_peak};
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = inherited_and_two_shared(stores);
    reset_values();
    let asked = ["p", "q", "sha", "shb"];
    let e = r.many(&principal("bob"), &leaf, &asked).expect_err("four values are past the bound");
    assert_eq!(refusal(e).1, "memory-limit");
    let peak = values_peak();
    assert!(peak >= PART, "the gauge saw no value, only {peak} bytes");
    assert!(peak <= SMALL_BOUND, "{peak} bytes of values held together, at most {SMALL_BOUND}");
}

/// Two `shared` values that fit the bound are not held twice.
fn a_shared_value_is_held_once(stores: Stores) {
    use super::data::inherit_test_hooks::{reset_values, values_peak};
    let _bound = LimitOverride::set(SMALL_BOUND);
    let (r, leaf) = inherited_and_two_shared(stores);
    reset_values();
    let got = r.many(&principal("bob"), &leaf, &["sha", "shb"]).expect("two values fit");
    assert_eq!(names_of(&got), ["sha", "shb"]);
    let peak = values_peak();
    assert!(peak >= 2 * PART, "the gauge saw only {peak} bytes");
    assert!(peak <= SMALL_BOUND, "{peak} bytes held of two values of {PART}");
}

/// Records near the size of a statement's bound are asked for a few times each at most.
#[cfg(feature = "postgres")]
fn large_records_are_not_asked_for_over_and_over(stores: Stores) {
    use crate::pg::take_statement_sizes;
    const COUNT: usize = 100;
    let exec = Arc::new(WasmtimeExecutor::new(stores()).expect("executor"));
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
    let mut reads = vec![Subject::Owner; COUNT];
    reads[0] = Subject::Public;
    let (leaf, names, records) = definitions(&exec, &format!("gmaask{nanos:x}"), &reads);
    for (name, record) in names.iter().zip(&records) {
        exec.ctx.store.put_attrs(record, &Attrs::from([(name.clone(), json!("x".repeat(BIG)))])).expect("seed");
    }
    let mut st = frame(&exec, "alice");
    st.principal = principal("bob");
    take_statement_sizes();
    let got = st.get_many_at(leaf, names.clone()).expect("get-many-at");
    assert_eq!(names_of(&got), [names[0].as_str()]);
    let sizes = take_statement_sizes();
    let asked: usize = sizes.iter().sum();
    assert!(asked >= COUNT, "the statements were not seen: {sizes:?}");
    assert!(asked <= 3 * COUNT + 64, "{asked} records asked for to load {COUNT}: {sizes:?}");
}

/// A row that changes before the last record is read at each try without the lock is read under it.
#[cfg(feature = "postgres")]
fn a_row_that_keeps_changing_is_read_under_its_lock(
    stores: Stores,
    coordinator: Arc<dyn crate::coordinator::Coordinator>,
) {
    use super::data::inherit_test_hooks::{once_at, Point};
    struct Changes {
        exec: Arc<WasmtimeExecutor>,
        leaf: String,
        /// Per try: whether a second reader could take the object's lock.
        free: Arc<Mutex<Vec<bool>>>,
    }
    fn arm(c: Changes) {
        let path = c.leaf.clone();
        once_at(
            Point::BetweenRowAndShared,
            &path,
            "",
            Box::new(move || {
                let (coordinator, leaf) = (c.exec.ctx.coordinator.clone(), c.leaf.clone());
                // The first three tries expect a free lock, which a loaded machine may be slow to give; the
                // fourth expects it held and waits out its limit.
                let limit = match c.free.lock().unwrap().len() {
                    0..3 => Duration::from_secs(10),
                    _ => Duration::from_millis(200),
                };
                let other = std::thread::spawn(move || {
                    let soon = Some(Instant::now() + limit);
                    coordinator.read_settled(&leaf, soon, &mut || Ok(())).expect("the probe")
                });
                let tries = {
                    let mut free = c.free.lock().unwrap();
                    free.push(other.join().expect("probe"));
                    free.len()
                };
                if tries <= 3 {
                    let next = record(&["public"], &[("note", json!(format!("v{tries}")))]);
                    c.exec.ctx.store.put_attrs(&c.leaf, &next).expect("the change");
                    arm(c);
                }
            }),
        );
    }
    let mut r = rig(stores(), vec![]);
    Arc::get_mut(&mut r.exec).expect("the executor is not yet shared").set_coordinator(coordinator);
    let (leaf, names, records) = definitions(&r.exec, &r.root, &vec![Subject::Public; 100]);
    for (name, record) in names.iter().zip(&records) {
        r.put(record, &Attrs::from([(name.clone(), json!("held"))]));
    }
    let mut asked: Vec<&str> = names.iter().map(String::as_str).collect();
    asked.push("note");
    let free = Arc::new(Mutex::new(Vec::new()));
    arm(Changes { exec: r.exec.clone(), leaf: leaf.clone(), free: free.clone() });
    let got = r.many(&principal("bob"), &leaf, &asked).expect("get-many-at");
    assert_eq!(*free.lock().unwrap(), [true, true, true, false], "three tries without the lock, then one under it");
    assert_eq!(got.len(), asked.len());
    let note = got.iter().find(|(name, _)| name == "note").map(|(_, value)| value.clone());
    assert!(matches!(&note, Some(PropertyValue::Text(text)) if text == "v3"), "{note:?}");
}

/// A wait that is over before it starts takes nothing and starts no task for a lock.
#[cfg(feature = "postgres")]
fn a_passed_deadline_starts_no_lock_task(coordinator: Arc<dyn crate::coordinator::Coordinator>) {
    use super::data::inherit_test_hooks::holder_tasks;
    let mut ran = 0;
    let before = holder_tasks();
    let open = coordinator.read_settled("gmalock/o", None, &mut || {
        ran += 1;
        Ok(())
    });
    assert!(open.expect("control") && ran == 1 && holder_tasks() == before + 1, "control: a read starts one task");
    let passed = Some(Instant::now());
    let late = coordinator.read_settled("gmalock/o", passed, &mut || {
        ran += 1;
        Ok(())
    });
    assert!(!late.expect("a passed deadline is no error"), "nothing was held");
    assert_eq!(ran, 1, "the read did not run");
    assert_eq!(holder_tasks(), before + 1, "a task was started for a wait that was already over");
}

// ---- a redeclared name beside one that is not ----

/// Registers `route` again with `props`, as a redeploy does.
fn redeclare(exec: &WasmtimeExecutor, route: &str, props: Vec<PropertyDef>) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
    spec.data_properties = props;
    let handler: NativeHandler = Arc::new(|_: &mut NativeCtx| Ok(Vec::new()));
    exec.register_native_verb(route, spec, handler);
}

/// `a` and `b`, with another declaration of `b` only where `changed`.
fn a_and_b(changed: bool) -> Vec<PropertyDef> {
    let default = changed.then(|| json!("d"));
    vec![
        prop("a", PropScope::Instance, false, Subject::Public, None),
        prop("b", PropScope::Instance, false, Subject::Public, default),
    ]
}

/// One of two names is redeclared after a comparison was kept and before another writer's save: both answer from
/// one version, and a name the call wrote answers with what it wrote.
fn a_redeclared_name_and_its_neighbour_give_one_version(stores: Stores) {
    let r = rig_at(stores(), a_and_b(false), true);
    let x = format!("{}/x", r.root);
    r.public(&x, &[("a", json!("v1")), ("b", json!("v1"))]);
    let bound = format!("{}/w", r.root);
    r.public(&bound, &[]);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, exec, t, route) =
        (ran.clone(), r.exec.ctx.store.clone(), Arc::downgrade(&r.exec), x, format!("{}:decl", r.root));
    r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
        // Weak: a handler that held its own executor would keep the store's connections for good.
        let exec = exec.upgrade().expect("executor");
        ctx.set_at(&t, "mine", "w")?;
        assert_eq!(ctx.get_at(&t, "a")?.as_deref(), Some("v1"));
        redeclare(&exec, &route, a_and_b(true));
        let next = record(&["public"], &[("a", json!("v2")), ("b", json!("v2"))]);
        writer.put_attrs(&t, &next).expect("another writer's save");
        let got = ctx.get_many_at(&t, &["a", "b", "mine"])?;
        assert_eq!(got.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["a", "b", "mine"], "{got:?}");
        assert_eq!(got[2].1, json!("w"), "the written name");
        assert_eq!(got[0].1, got[1].1, "values of two versions: {got:?}");
        done.store(true, SeqCst);
        Ok(())
    });
    r.call(&format!("{bound}:go"), &principal("bob")).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(ran.load(SeqCst));
}

/// The same of an object the call is creating, stored by another writer while the read is under way: its unwritten
/// names answer all from the stored object or none does.
fn a_redeclared_name_of_a_created_object_answers_like_its_neighbour(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    // The inherited `p` has the read ask the ancestors, which is when the other writer comes.
    let declared = |changed| {
        let mut props = a_and_b(changed);
        props.push(inherited("p", Subject::Public));
        props
    };
    let r = rig(stores(), declared(false));
    r.public(&r.root, &[("p", json!("held"))]);
    let own = format!("{}/new", r.root);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, exec, route, root) =
        (ran.clone(), r.exec.ctx.store.clone(), Arc::downgrade(&r.exec), format!("{}:decl", r.root), r.root.clone());
    r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        ctx.set("mine", "w")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        let fired = Arc::new(AtomicBool::new(false));
        let exec = exec.upgrade().expect("executor");
        let (f, store, exec, route, at) = (fired.clone(), writer.clone(), exec.clone(), route.clone(), own.clone());
        once_at(
            Point::AskAncestor,
            &root,
            "",
            Box::new(move || {
                redeclare(&exec, &route, declared(true));
                let next = record(&["public"], &[("a", json!("theirs")), ("b", json!("theirs"))]);
                store.put_attrs(&at, &next).expect("the other writer");
                f.store(true, SeqCst);
            }),
        );
        let got = ctx.get_many_at(&own, &["a", "b", "mine", "p"])?;
        assert!(fired.load(SeqCst), "the object was stored during the read");
        let mine = ("mine".to_string(), json!("w"));
        assert!(got.contains(&mine), "the written name: {got:?}");
        let unwritten: Vec<&(String, Value)> = got.iter().filter(|(n, _)| n == "a" || n == "b").collect();
        let all_stored = unwritten.len() == 2 && unwritten.iter().all(|(_, v)| *v == json!("theirs"));
        assert!(unwritten.is_empty() || all_stored, "the unwritten names differ: {got:?}");
        done.store(true, SeqCst);
        // The creation is refused at commit, which this cell does not judge.
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{own}:go"), &principal("alice"));
    assert!(ran.load(SeqCst), "the verb compared");
}

// ---- two judged views of one object ----

fn inherited_values_of_two_views_are_held_under_one_bound(stores: Stores) {
    use super::data::inherit_test_hooks::{given_before_a_view, reset_values, values_peak};
    let (written, plain) = (["p1", "p2"], ["q1", "q2"]);
    let mut props: Vec<PropertyDef> = written.iter().map(|n| by_editor(n, true)).collect();
    props.extend(plain.iter().map(|n| inherited(n, Subject::Public)));
    let r = rig_at(stores(), props, true);
    let names: Vec<&str> = written.iter().chain(&plain).copied().collect();
    let mut held: Vec<(&str, Value)> = names.iter().map(|n| (*n, part())).collect();
    held.push(("editor", json!("bob")));
    r.public(&r.root, &held);
    let x = format!("{}/x", r.root);
    let mut local: Vec<(&str, Value)> = names.iter().map(|n| (*n, json!("old"))).collect();
    local.push(("editor", json!("carol")));
    r.public(&x, &local);
    let bound = format!("{}/w", r.root);
    r.public(&bound, &[]);
    let _bound = LimitOverride::set(SMALL_BOUND);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, t) = (ran.clone(), r.exec.ctx.store.clone(), x);
    r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
        ctx.set_at(&t, "editor", "bob")?;
        // Another writer takes the local values away, so each name is read from the store, through the ancestor.
        writer.put_attrs(&t, &record(&["public"], &[("editor", json!("carol"))])).expect("another writer's save");
        reset_values();
        let got = ctx.get_many_at(&t, &["p1", "p2", "q1", "q2"]);
        let (peak, before) = (values_peak(), given_before_a_view());
        let code = got.as_ref().err().map(|e| e.code.clone());
        assert_eq!(code.as_deref(), Some("memory-limit"), "{got:?}");
        assert!(before >= 2 * PART, "the gauge saw one view only: {before} bytes given before a view");
        assert!(peak >= 2 * PART, "the gauge saw only {peak} bytes");
        assert!(peak <= SMALL_BOUND + PART, "{peak} bytes held together, at most {}", SMALL_BOUND + PART);
        done.store(true, SeqCst);
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{bound}:go"), &principal("bob"));
    assert!(ran.load(SeqCst), "the verb compared");
}

// ---- a name that becomes `shared` during the read ----

fn a_removed_name_redeclared_shared_during_the_read_answers_as_get_at(stores: Stores) {
    use super::data::inherit_test_hooks::{once_at, Point};
    let names = strings(&["p"]);
    let (r, own) = local_and_inherited(stores, &names);
    r.public(&own, &[("p", json!("local"))]);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, exec, route) =
        (ran.clone(), r.exec.ctx.store.clone(), Arc::downgrade(&r.exec), format!("{}/s:more", r.root));
    r.verb(&format!("{}/s/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        ctx.remove("p")?;
        // Another writer changes the object, and a `get` sees it: the copy no longer answers for a removed name.
        writer
            .put_attrs(&own, &record(&["public"], &[("p", json!("local")), ("other", json!("changed"))]))
            .expect("another writer's save");
        assert_eq!(ctx.get("other")?.as_deref(), Some("changed"), "the copy no longer answers");
        let fired = Arc::new(AtomicBool::new(false));
        let exec = exec.upgrade().expect("executor");
        let (f, store, exec, route, at) = (fired.clone(), writer.clone(), exec.clone(), route.clone(), own.clone());
        once_at(
            Point::RemovedName,
            &own,
            "p",
            Box::new(move || {
                redeclare(&exec, &route, vec![shared("p")]);
                let rule = exec.ctx.registry.resolve_property(&at, "p").expect("declared");
                let record = format!("@shared/{}", rule.shared_path().expect("a shared rule"));
                store.put_attrs(&record, &Attrs::from([("p".to_string(), json!("shared"))])).expect("the value");
                f.store(true, SeqCst);
            }),
        );
        let got = ctx.get_many_at(&own, &["p"])?;
        assert!(fired.load(SeqCst), "the name was redeclared during the read");
        let by_one = native_one_by_one(ctx, &own, &["p"])?;
        assert_eq!(by_one, [("p".to_string(), json!("shared"))], "control: get-at");
        assert_eq!(got, by_one);
        done.store(true, SeqCst);
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{own}:go"), &principal("alice"));
    assert!(ran.load(SeqCst), "the verb compared");
}

// ---- values that would not show, beside a written name ----

/// Three inherited names whose holder values are together over the bound.
fn over_the_bound_rig(stores: Stores) -> (Rig, String) {
    let r = rig_at(stores(), ["p", "q", "u"].iter().map(|n| inherited(n, Subject::Public)).collect(), true);
    r.public(&r.root, &[("p", part()), ("q", part()), ("u", part())]);
    let x = format!("{}/x", r.root);
    r.public(&x, &[]);
    r.public(&format!("{}/w", r.root), &[]);
    (r, x)
}

/// A held object that has small values of its own by the time they are read answers them, whatever the ancestors
/// hold, beside a name the call wrote.
fn small_own_values_answer_beside_a_written_name(stores: Stores) {
    let (r, x) = over_the_bound_rig(stores);
    let bound = format!("{}/w", r.root);
    let _bound = LimitOverride::set(SMALL_BOUND);
    let ran = Arc::new(AtomicBool::new(false));
    let (done, writer, t) = (ran.clone(), r.exec.ctx.store.clone(), x);
    r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
        ctx.set_at(&t, "mine", "w")?;
        let own = record(&["public"], &[("p", json!("p1")), ("q", json!("q1")), ("u", json!("u1"))]);
        writer.put_attrs(&t, &own).expect("another writer's save");
        let names = ["mine", "p", "q", "u"];
        let by_one = native_one_by_one(ctx, &t, &names)?;
        assert_eq!(by_one.len(), names.len(), "control: get-at answers each: {by_one:?}");
        let got = ctx.get_many_at(&t, &names);
        let code = got.as_ref().err().map(|e| e.code.clone());
        assert_eq!(code, None, "get-at answers each name, so the read of all of them does too");
        assert_eq!(got?, by_one);
        done.store(true, SeqCst);
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{bound}:go"), &principal("bob"));
    assert!(ran.load(SeqCst), "the verb compared");
}

/// Inherited values that do show and are over the bound end the call, beside a written name too, whether or not
/// another writer saved the object.
fn shown_values_over_the_bound_end_the_call_beside_a_written_name(stores: Stores) {
    for saved in [false, true] {
        let (r, x) = over_the_bound_rig(stores);
        let bound = format!("{}/w", r.root);
        let _bound = LimitOverride::set(SMALL_BOUND);
        let ran = Arc::new(AtomicBool::new(false));
        let (done, writer, t) = (ran.clone(), r.exec.ctx.store.clone(), x);
        r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
            ctx.set_at(&t, "mine", "w")?;
            if saved {
                let next = record(&["public"], &[("other", json!("changed"))]);
                writer.put_attrs(&t, &next).expect("another writer's save");
            }
            let got = ctx.get_many_at(&t, &["mine", "p", "q", "u"]);
            let code = got.as_ref().err().map(|e| e.code.clone());
            assert_eq!(code.as_deref(), Some("memory-limit"), "saved {saved}: {got:?}");
            done.store(true, SeqCst);
            Err(InvocationError { code: "conflict".into(), message: "stop".into() })
        });
        let _ = r.call(&format!("{bound}:go"), &principal("bob"));
        assert!(ran.load(SeqCst), "the verb compared");
    }
}

// ---- names that change between `shared` and the object's own while an object is being created ----

/// `a` and `b`, each the object's own or one `shared` value of the root, the object's own `m` likewise, and an
/// inherited `p`, which has a read ask the ancestors.
fn own_or_shared(shared_names: &[&str]) -> Vec<PropertyDef> {
    let mut props: Vec<PropertyDef> = ["a", "b", "m"]
        .iter()
        .map(|&n| match shared_names.contains(&n) {
            true => shared(n),
            false => prop(n, PropScope::Instance, false, Subject::Public, None),
        })
        .collect();
    props.push(inherited("p", Subject::Public));
    props
}

/// What another writer stores at the object being created.
fn theirs(names: &[&str]) -> Attrs {
    let values: Vec<(&str, Value)> = names.iter().map(|n| (*n, json!("theirs"))).collect();
    record(&["public"], &values)
}

/// The values of `names`, which the call did not write where they are kept, all come from the stored object or none
/// of them is there.
fn assert_one_version(got: &[(String, Value)], names: &[&str]) {
    let there: Vec<&(String, Value)> = got.iter().filter(|(n, _)| names.contains(&n.as_str())).collect();
    let all_stored = there.len() == names.len() && there.iter().all(|(_, v)| *v == json!("theirs"));
    assert!(there.is_empty() || all_stored, "values of two versions: {got:?}");
}

/// Runs `body` as a verb on an object it is creating, under a root that holds `p`. `body` is given the executor,
/// the root and the object.
fn while_creating(
    stores: Stores,
    declared: Vec<PropertyDef>,
    body: impl Fn(&mut NativeCtx, &Arc<WasmtimeExecutor>, &str, &str) -> std::result::Result<(), InvocationError>
        + Send
        + Sync
        + 'static,
) {
    let r = rig(stores(), declared);
    r.public(&r.root, &[("p", json!("held"))]);
    let own = format!("{}/new", r.root);
    let ran = Arc::new(AtomicBool::new(false));
    // Weak: a handler that held its own executor would keep the store's connections for good.
    let (done, exec, root) = (ran.clone(), Arc::downgrade(&r.exec), r.root.clone());
    r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, vec![], &[], move |ctx| {
        let own = ctx.object_path().to_string();
        body(ctx, &exec.upgrade().expect("executor"), &root, &own)?;
        done.store(true, SeqCst);
        // The creation is refused at commit, which these cells do not judge.
        Err(InvocationError { code: "conflict".into(), message: "stop".into() })
    });
    let _ = r.call(&format!("{own}:go"), &principal("alice"));
    assert!(ran.load(SeqCst), "the verb compared");
}

/// Arms `act` at `point` for `path` and returns whether it has run.
fn arm_once(
    point: super::data::inherit_test_hooks::Point,
    path: &str,
    act: impl FnOnce() + Send + 'static,
) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    super::data::inherit_test_hooks::once_at(
        point,
        path,
        "",
        Box::new(move || {
            act();
            f.store(true, SeqCst);
        }),
    );
    fired
}

/// A `shared` name the call wrote is redeclared as the object's own during the read and another writer stores the
/// object: it and its unwritten neighbour answer from one version.
fn a_written_shared_name_that_became_own_answers_with_its_neighbour(stores: Stores) {
    use super::data::inherit_test_hooks::Point;
    while_creating(stores, own_or_shared(&[]), |ctx, exec, root, own| {
        let route = format!("{root}/{{id}}:s");
        redeclare(exec, &route, vec![shared("s")]);
        ctx.set("mine", "w")?;
        ctx.set("s", "kept")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        let (exec, store, at) = (exec.clone(), exec.ctx.store.clone(), own.to_string());
        let fired = arm_once(Point::AskAncestor, root, move || {
            redeclare(&exec, &route, vec![prop("s", PropScope::Instance, false, Subject::Public, None)]);
            store.put_attrs(&at, &theirs(&["a", "s"])).expect("the other writer");
        });
        let got = ctx.get_many_at(own, &["a", "mine", "p", "s"])?;
        assert!(fired.load(SeqCst), "the object was stored during the read");
        assert!(got.contains(&("mine".to_string(), json!("w"))), "the written name: {got:?}");
        assert_one_version(&got, &["a", "s"]);
        assert_eq!(got, native_one_by_one(ctx, own, &["a", "mine", "p", "s"])?, "as get-at");
        Ok(())
    });
}

/// The same where the name is redeclared before the read begins.
fn a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour(stores: Stores) {
    use super::data::inherit_test_hooks::Point;
    while_creating(stores, own_or_shared(&[]), |ctx, exec, root, own| {
        let route = format!("{root}/{{id}}:s");
        redeclare(exec, &route, vec![shared("s")]);
        ctx.set("mine", "w")?;
        ctx.set("s", "kept")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        redeclare(exec, &route, vec![prop("s", PropScope::Instance, false, Subject::Public, None)]);
        let (store, at) = (exec.ctx.store.clone(), own.to_string());
        let fired = arm_once(Point::AskAncestor, root, move || {
            store.put_attrs(&at, &theirs(&["a", "s"])).expect("the other writer");
        });
        let got = ctx.get_many_at(own, &["a", "mine", "p", "s"])?;
        assert!(fired.load(SeqCst), "the object was stored during the read");
        assert!(got.contains(&("mine".to_string(), json!("w"))), "the written name: {got:?}");
        assert_one_version(&got, &["a", "s"]);
        Ok(())
    });
}

/// A name that was `shared` when the read began is the object's own, and the object stored, before the store is
/// read: it and its neighbour answer from one version.
fn a_shared_name_that_became_own_answers_with_its_neighbour(stores: Stores) {
    use super::data::inherit_test_hooks::Point;
    while_creating(stores, own_or_shared(&["b"]), |ctx, exec, root, own| {
        ctx.set("mine", "w")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        let (exec, store, at, route) = (exec.clone(), exec.ctx.store.clone(), own.to_string(), format!("{root}:decl"));
        let fired = arm_once(Point::AskAncestor, root, move || {
            redeclare(&exec, &route, own_or_shared(&[]));
            store.put_attrs(&at, &theirs(&["a", "b"])).expect("the other writer");
        });
        let got = ctx.get_many_at(own, &["a", "b", "mine", "p"])?;
        assert!(fired.load(SeqCst), "the object was stored during the read");
        assert!(got.contains(&("mine".to_string(), json!("w"))), "the written name: {got:?}");
        assert_one_version(&got, &["a", "b"]);
        assert_eq!(got, native_one_by_one(ctx, own, &["a", "b", "mine", "p"])?, "as get-at");
        Ok(())
    });
}

/// A name that turns `shared` during the read is the object's own again, and the object stored, before the store is
/// read: it and its neighbour answer from one version.
fn a_name_redeclared_twice_answers_with_its_neighbour(stores: Stores) {
    use super::data::inherit_test_hooks::Point;
    while_creating(stores, own_or_shared(&[]), |ctx, exec, root, own| {
        ctx.set("mine", "w")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        let route = format!("{root}:decl");
        let (first, again) = (exec.clone(), route.clone());
        let turned = arm_once(Point::AskAncestor, root, move || redeclare(&first, &again, own_or_shared(&["b"])));
        let (second, store, at) = (exec.clone(), exec.ctx.store.clone(), own.to_string());
        let back = arm_once(Point::BeforeStoreRead, own, move || {
            redeclare(&second, &route, own_or_shared(&[]));
            store.put_attrs(&at, &theirs(&["a", "b"])).expect("the other writer");
        });
        let got = ctx.get_many_at(own, &["a", "b", "mine", "p"])?;
        assert!(turned.load(SeqCst) && back.load(SeqCst), "redeclared both ways during the read");
        assert!(got.contains(&("mine".to_string(), json!("w"))), "the written name: {got:?}");
        assert_one_version(&got, &["a", "b"]);
        assert_eq!(got, native_one_by_one(ctx, own, &["a", "b", "mine", "p"])?, "as get-at");
        Ok(())
    });
}

/// The same of a name the call wrote: it answers with the call's value, as `get-at` does.
fn a_written_name_redeclared_twice_answers_with_the_calls_value(stores: Stores) {
    use super::data::inherit_test_hooks::Point;
    while_creating(stores, own_or_shared(&[]), |ctx, exec, root, own| {
        ctx.set("m", "w")?;
        assert_eq!(ctx.get("a")?, None, "nothing is stored yet");
        let route = format!("{root}:decl");
        let (first, again) = (exec.clone(), route.clone());
        let turned = arm_once(Point::AskAncestor, root, move || redeclare(&first, &again, own_or_shared(&["m"])));
        let (second, store, at) = (exec.clone(), exec.ctx.store.clone(), own.to_string());
        let back = arm_once(Point::BeforeStoreRead, own, move || {
            redeclare(&second, &route, own_or_shared(&[]));
            store.put_attrs(&at, &theirs(&["a", "m"])).expect("the other writer");
        });
        let got = ctx.get_many_at(own, &["a", "m", "p"])?;
        assert!(turned.load(SeqCst) && back.load(SeqCst), "redeclared both ways during the read");
        assert_eq!(ctx.get_at(own, "m")?.as_deref(), Some("w"), "control: get-at");
        assert!(got.contains(&("m".to_string(), json!("w"))), "the written name: {got:?}");
        assert_one_version(&got, &["a"]);
        assert_eq!(got, native_one_by_one(ctx, own, &["a", "m", "p"])?, "as get-at");
        Ok(())
    });
}

// ---- a limit on the size of a value ----

fn limited(max: u32, of: PropertyDef) -> PropertyDef {
    PropertyDef { max_bytes: std::num::NonZeroU32::new(max), ..of }
}

const LIMITED: [&str; 3] = ["inh", "own", "sh"];

/// An inherited, an own and a `shared` property of four bytes at most, and two objects that show `value` for each.
fn limited_rig(stores: Stores, atomic: bool, value: &str) -> (Rig, [String; 2]) {
    let props = vec![
        limited(4, inherited("inh", Subject::Public)),
        limited(4, prop("own", PropScope::Instance, false, Subject::Public, None)),
        limited(4, shared("sh")),
    ];
    let r = rig_at(stores(), props, atomic);
    let paths = [format!("{}/other", r.root), format!("{}/bound", r.root)];
    r.public(&r.root, &[("inh", json!(value))]);
    for path in &paths {
        r.public(path, &[("own", json!(value))]);
    }
    r.put(&r.shared_record(&paths[0], "sh"), &Attrs::from([("sh".to_string(), json!(value))]));
    (r, paths)
}

fn each_limited(value: &str) -> Vec<(String, Value)> {
    LIMITED.iter().map(|n| (n.to_string(), json!(value))).collect()
}

/// A value stored before the limit is given as it is.
fn a_stored_value_over_the_limit_answers_as_in_get_at(stores: Stores) {
    for atomic in [false, true] {
        let (r, paths) = limited_rig(stores, atomic, "long-value");
        let ran = Arc::new(AtomicUsize::new(0));
        let (n, asked) = (ran.clone(), paths.clone());
        r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Function, vec![], &[], move |ctx| {
            for path in &asked {
                let got = ctx.get_many_at(path, &LIMITED)?;
                assert_eq!(got, each_limited("long-value"), "{path}, atomic {atomic}");
                assert_eq!(got, native_one_by_one(ctx, path, &LIMITED)?, "{path}, atomic {atomic}");
                n.fetch_add(1, SeqCst);
            }
            Ok(())
        });
        r.call(&format!("{}:go", paths[1]), &principal("bob")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
        assert_eq!(ran.load(SeqCst), paths.len(), "both objects were read");
    }
}

/// A write refused for its size leaves what the call reads as it was, and one within the limit shows.
fn a_write_refused_for_its_size_does_not_show(stores: Stores) {
    for atomic in [false, true] {
        let (r, paths) = limited_rig(stores, atomic, "old");
        let ran = Arc::new(AtomicUsize::new(0));
        let (n, asked) = (ran.clone(), paths.clone());
        // Only a verb of the declaring definition writes a `shared` property, and only with `set`.
        let declared = vec![limited(4, shared("sh"))];
        r.verb(&format!("{}/{{id}}:go", r.root), VerbKind::Action, declared, &[], move |ctx| {
            let refused = ctx.set("sh", "abcde").expect_err("a value over the limit");
            assert_eq!(refused.code, "object-too-large", "sh, atomic {atomic}");
            for path in &asked {
                for name in ["inh", "own"] {
                    let refused = ctx.set_at(path, name, "abcde").expect_err("a value over the limit");
                    assert_eq!(refused.code, "object-too-large", "{path} {name}, atomic {atomic}");
                }
                let got = ctx.get_many_at(path, &LIMITED)?;
                assert_eq!(got, each_limited("old"), "{path}, atomic {atomic}");
                assert_eq!(got, native_one_by_one(ctx, path, &LIMITED)?, "{path}, atomic {atomic}");
                ctx.set_at(path, "own", "new")?;
                let got = ctx.get_many_at(path, &LIMITED)?;
                assert!(got.contains(&("own".to_string(), json!("new"))), "{path}, atomic {atomic}: {got:?}");
                assert_eq!(got, native_one_by_one(ctx, path, &LIMITED)?, "{path}, atomic {atomic}");
                n.fetch_add(1, SeqCst);
            }
            Ok(())
        });
        let record = r.shared_record(&paths[1], "sh");
        r.put(&record, &Attrs::from([("sh".to_string(), json!("old"))]));
        r.call(&format!("{}:go", paths[1]), &principal("bob")).unwrap_or_else(|e| panic!("atomic {atomic}: {e:?}"));
        assert_eq!(ran.load(SeqCst), paths.len(), "both objects were written");
        for path in &paths {
            let row = r.exec.ctx.store.get_attrs(path).expect("row");
            assert_eq!(row.get("own"), Some(&json!("new")), "{path}, atomic {atomic}");
            assert!(!row.contains_key("inh"), "{path}, atomic {atomic}: {row:?}");
        }
        let row = r.exec.ctx.store.get_attrs(&record).expect("row");
        assert_eq!(row.get("sh"), Some(&json!("old")), "atomic {atomic}");
    }
}

/// The call wrote the name a `prop:` read list compares, and a limit declared after it refuses that write at the
/// commit: who may read is judged by the stored value, where `get-at` does.
fn a_reader_written_over_a_new_limit_is_not_the_reader(stores: Stores) {
    for (held, limit) in [(false, None), (false, Some(2)), (true, None), (true, Some(2))] {
        let n = format!("held {held}, limit {limit:?}");
        let props = move |limit: Option<u32>| {
            let editor = prop("editor", PropScope::Instance, false, Subject::Public, None);
            let editor = limit.map_or(editor.clone(), |max| limited(max, editor));
            vec![editor, by_editor("secret", held)]
        };
        let r = rig_at(stores(), props(None), true);
        let target = if held { r.root.clone() } else { format!("{}/x", r.root) };
        let path = if held { format!("{}/a/leaf", r.root) } else { target.clone() };
        if held {
            r.public(&path, &[]);
        }
        r.public(&target, &[("editor", json!("carol")), ("secret", json!("s"))]);
        let bound = format!("{}/w", r.root);
        r.public(&bound, &[]);
        let ran = Arc::new(AtomicBool::new(false));
        let (done, exec, route, t, what) =
            (ran.clone(), Arc::downgrade(&r.exec), format!("{}:decl", r.root), target.clone(), n.clone());
        r.verb(&format!("{bound}:go"), VerbKind::Action, vec![], &[], move |ctx| {
            // Weak: a handler that held its own executor would keep the store's connections for good.
            let exec = exec.upgrade().expect("executor");
            assert!(ctx.get_many_at(&path, &["secret"])?.is_empty(), "{what}: not the reader yet");
            ctx.set_at(&t, "editor", "bob")?;
            if limit.is_some() {
                redeclare(&exec, &route, props(limit));
            }
            let got = ctx.get_many_at(&path, &["secret"])?;
            assert_eq!(got.len(), usize::from(limit.is_none()), "{what}: {got:?}");
            assert_eq!(got, native_one_by_one(ctx, &path, &["secret"])?, "{what}");
            done.store(true, SeqCst);
            Ok(())
        });
        let ended = r.call(&format!("{bound}:go"), &principal("bob")).map_err(|e| served(e).1);
        assert!(ran.load(SeqCst), "{n}: the verb ran to its end: {ended:?}");
        let want = if limit.is_some() { Err("object-too-large".to_string()) } else { Ok(()) };
        assert_eq!(ended, want, "{n}");
        let editor = r.exec.ctx.store.get_attrs(&target).expect("row").get("editor").cloned();
        assert_eq!(editor, Some(json!(if limit.is_some() { "carol" } else { "bob" })), "{n}");
    }
}

/// Runs each cell over the memory and the filesystem store.
macro_rules! local {
    ($($cell:ident => $mem:ident, $fs:ident;)*) => {$(
        #[test]
        fn $mem() {
            $cell(&mem);
        }

        #[test]
        fn $fs() {
            let dir = tempfile::tempdir().expect("tempdir");
            let n = AtomicUsize::new(0);
            $cell(&|| {
                let root = dir.path().join(n.fetch_add(1, SeqCst).to_string());
                Arc::new(FsStore::open(crate::store::fs_store_root(&root)).expect("store"))
            });
        }
    )*};
}

local! {
    a_stored_bound_objects_writes_answer_as_in_get_at =>
        a_stored_bound_objects_writes_answer_as_in_get_at_mem, a_stored_bound_objects_writes_answer_as_in_get_at_fs;
    the_table_answers_as_get_at => the_table_answers_as_get_at_mem, the_table_answers_as_get_at_fs;
    the_bound_table_answers_as_get_at => the_bound_table_answers_as_get_at_mem, the_bound_table_answers_as_get_at_fs;
    hidden_answers_as_absent => hidden_answers_as_absent_mem, hidden_answers_as_absent_fs;
    a_hidden_object_over_the_bound_answers_as_absent =>
        a_hidden_object_over_the_bound_answers_as_absent_mem, a_hidden_object_over_the_bound_answers_as_absent_fs;
    all_values_are_of_one_version => all_values_are_of_one_version_mem, all_values_are_of_one_version_fs;
    own_writes_show_as_in_get_at => own_writes_show_as_in_get_at_mem, own_writes_show_as_in_get_at_fs;
    a_callers_writes_show_as_in_get_at => a_callers_writes_show_as_in_get_at_mem, a_callers_writes_show_as_in_get_at_fs;
    a_repeated_read_keeps_the_shared_value_of_the_attempt_that_answers =>
        a_repeated_read_keeps_the_shared_value_of_the_attempt_that_answers_mem, a_repeated_read_keeps_the_shared_value_of_the_attempt_that_answers_fs;
    a_changed_shared_value_ends_the_call_as_after_get_at =>
        a_changed_shared_value_ends_the_call_as_after_get_at_mem,
        a_changed_shared_value_ends_the_call_as_after_get_at_fs;
    the_object_and_each_holder_join_the_read_set =>
        the_object_and_each_holder_join_the_read_set_mem, the_object_and_each_holder_join_the_read_set_fs;
    names_are_counted_sorted_and_listed_once =>
        names_are_counted_sorted_and_listed_once_mem, names_are_counted_sorted_and_listed_once_fs;
    a_full_object_comes_back_whole => a_full_object_comes_back_whole_mem, a_full_object_comes_back_whole_fs;
    one_walk_finds_every_inherited_value =>
        one_walk_finds_every_inherited_value_mem, one_walk_finds_every_inherited_value_fs;
    inherited_and_shared_values_have_one_bound =>
        inherited_and_shared_values_have_one_bound_mem, inherited_and_shared_values_have_one_bound_fs;
    shared_values_of_one_definition_cost_one_read =>
        shared_values_of_one_definition_cost_one_read_mem, shared_values_of_one_definition_cost_one_read_fs;
    shared_values_of_several_definitions_cost_one_read_each =>
        shared_values_of_several_definitions_cost_one_read_each_mem,
        shared_values_of_several_definitions_cost_one_read_each_fs;
    the_grant_decides_and_a_function_may_call =>
        the_grant_decides_and_a_function_may_call_mem, the_grant_decides_and_a_function_may_call_fs;
    a_store_fault_at_any_record_ends_the_call =>
        a_store_fault_at_any_record_ends_the_call_mem, a_store_fault_at_any_record_ends_the_call_fs;
    large_shared_records_are_not_held_together =>
        large_shared_records_are_not_held_together_mem, large_shared_records_are_not_held_together_fs;
    an_unreadable_record_among_several_ends_the_call =>
        an_unreadable_record_among_several_ends_the_call_mem, an_unreadable_record_among_several_ends_the_call_fs;
    the_row_and_the_shared_values_are_of_one_moment =>
        the_row_and_the_shared_values_are_of_one_moment_mem, the_row_and_the_shared_values_are_of_one_moment_fs;
    hidden_shared_values_do_not_count =>
        hidden_shared_values_do_not_count_mem, hidden_shared_values_do_not_count_fs;
    a_changed_hidden_shared_value_is_treated_as_after_get_at =>
        a_changed_hidden_shared_value_is_treated_as_after_get_at_mem,
        a_changed_hidden_shared_value_is_treated_as_after_get_at_fs;
    a_rule_narrowed_during_the_read_is_obeyed =>
        a_rule_narrowed_during_the_read_is_obeyed_mem, a_rule_narrowed_during_the_read_is_obeyed_fs;
    prop_rules_see_the_calls_writes_as_in_get_at =>
        prop_rules_see_the_calls_writes_as_in_get_at_mem, prop_rules_see_the_calls_writes_as_in_get_at_fs;
    the_bound_object_walks_its_ancestors_once =>
        the_bound_object_walks_its_ancestors_once_mem, the_bound_object_walks_its_ancestors_once_fs;
    the_wall_ends_the_walk_of_the_bound_object =>
        the_wall_ends_the_walk_of_the_bound_object_mem, the_wall_ends_the_walk_of_the_bound_object_fs;
    a_written_object_is_compared_once_for_all_names =>
        a_written_object_is_compared_once_for_all_names_mem, a_written_object_is_compared_once_for_all_names_fs;
    a_written_holder_is_compared_once_for_all_names =>
        a_written_holder_is_compared_once_for_all_names_mem, a_written_holder_is_compared_once_for_all_names_fs;
    the_wall_ends_the_read_between_two_shared_records =>
        the_wall_ends_the_read_between_two_shared_records_mem,
        the_wall_ends_the_read_between_two_shared_records_fs;
    a_written_prop_name_compares_the_object_once =>
        a_written_prop_name_compares_the_object_once_mem, a_written_prop_name_compares_the_object_once_fs;
    a_written_prop_name_compares_a_holder_once =>
        a_written_prop_name_compares_a_holder_once_mem, a_written_prop_name_compares_a_holder_once_fs;
    a_save_during_a_read_by_a_written_prop_name_gives_one_version =>
        a_save_during_a_read_by_a_written_prop_name_gives_one_version_mem, a_save_during_a_read_by_a_written_prop_name_gives_one_version_fs;
    the_wall_ends_the_read_of_a_held_objects_names =>
        the_wall_ends_the_read_of_a_held_objects_names_mem, the_wall_ends_the_read_of_a_held_objects_names_fs;
    a_kept_comparison_and_a_later_save_give_one_version =>
        a_kept_comparison_and_a_later_save_give_one_version_mem,
        a_kept_comparison_and_a_later_save_give_one_version_fs;
    removed_names_of_a_changed_object_are_resolved_once =>
        removed_names_of_a_changed_object_are_resolved_once_mem, removed_names_of_a_changed_object_are_resolved_once_fs;
    a_removed_and_an_unwritten_inherited_name_cost_two_walks =>
        a_removed_and_an_unwritten_inherited_name_cost_two_walks_mem, a_removed_and_an_unwritten_inherited_name_cost_two_walks_fs;
    an_object_stored_during_the_walk_answers_from_the_store =>
        an_object_stored_during_the_walk_answers_from_the_store_mem, an_object_stored_during_the_walk_answers_from_the_store_fs;
    inherited_and_shared_values_are_held_under_one_total =>
        inherited_and_shared_values_are_held_under_one_total_mem, inherited_and_shared_values_are_held_under_one_total_fs;
    a_shared_value_is_held_once =>
        a_shared_value_is_held_once_mem, a_shared_value_is_held_once_fs;
    a_redeclared_name_and_its_neighbour_give_one_version =>
        a_redeclared_name_and_its_neighbour_give_one_version_mem, a_redeclared_name_and_its_neighbour_give_one_version_fs;
    a_redeclared_name_of_a_created_object_answers_like_its_neighbour =>
        a_redeclared_name_of_a_created_object_answers_like_its_neighbour_mem, a_redeclared_name_of_a_created_object_answers_like_its_neighbour_fs;
    inherited_values_of_two_views_are_held_under_one_bound =>
        inherited_values_of_two_views_are_held_under_one_bound_mem, inherited_values_of_two_views_are_held_under_one_bound_fs;
    a_removed_name_redeclared_shared_during_the_read_answers_as_get_at =>
        a_removed_name_redeclared_shared_during_the_read_answers_as_get_at_mem, a_removed_name_redeclared_shared_during_the_read_answers_as_get_at_fs;
    small_own_values_answer_beside_a_written_name =>
        small_own_values_answer_beside_a_written_name_mem, small_own_values_answer_beside_a_written_name_fs;
    shown_values_over_the_bound_end_the_call_beside_a_written_name =>
        shown_values_over_the_bound_end_the_call_beside_a_written_name_mem, shown_values_over_the_bound_end_the_call_beside_a_written_name_fs;
    a_written_shared_name_that_became_own_answers_with_its_neighbour =>
        a_written_shared_name_that_became_own_answers_with_its_neighbour_mem, a_written_shared_name_that_became_own_answers_with_its_neighbour_fs;
    a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour =>
        a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour_mem,
        a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour_fs;
    a_shared_name_that_became_own_answers_with_its_neighbour =>
        a_shared_name_that_became_own_answers_with_its_neighbour_mem, a_shared_name_that_became_own_answers_with_its_neighbour_fs;
    a_name_redeclared_twice_answers_with_its_neighbour =>
        a_name_redeclared_twice_answers_with_its_neighbour_mem, a_name_redeclared_twice_answers_with_its_neighbour_fs;
    a_written_name_redeclared_twice_answers_with_the_calls_value =>
        a_written_name_redeclared_twice_answers_with_the_calls_value_mem, a_written_name_redeclared_twice_answers_with_the_calls_value_fs;
    a_stored_value_over_the_limit_answers_as_in_get_at =>
        a_stored_value_over_the_limit_answers_as_in_get_at_mem, a_stored_value_over_the_limit_answers_as_in_get_at_fs;
    a_write_refused_for_its_size_does_not_show =>
        a_write_refused_for_its_size_does_not_show_mem, a_write_refused_for_its_size_does_not_show_fs;
    a_reader_written_over_a_new_limit_is_not_the_reader =>
        a_reader_written_over_a_new_limit_is_not_the_reader_mem, a_reader_written_over_a_new_limit_is_not_the_reader_fs;
}

#[cfg(feature = "postgres")]
mod pg {
    use super::*;

    fn pg_stores() -> Option<impl Fn() -> Arc<dyn Store>> {
        crate::pg::test_support::scratch_stores("gma", "get_many_at_tests")
    }

    #[test]
    fn pg_sf_get_many_at_answers_as_get_at() {
        let Some(store) = pg_stores() else { return };
        the_table_answers_as_get_at(&store);
        the_bound_table_answers_as_get_at(&store);
        hidden_answers_as_absent(&store);
        a_hidden_object_over_the_bound_answers_as_absent(&store);
        own_writes_show_as_in_get_at(&store);
        a_callers_writes_show_as_in_get_at(&store);
    }

    #[test]
    fn pg_sf_get_many_at_reads_a_changed_row_again() {
        let Some(store) = pg_stores() else { return };
        a_row_changed_before_the_later_records_is_read_again(&store);
    }

    #[test]
    fn pg_sf_get_many_at_reads_each_record_once() {
        let Some(store) = pg_stores() else { return };
        all_values_are_of_one_version(&store);
        one_walk_finds_every_inherited_value(&store);
        shared_values_of_one_definition_cost_one_read(&store);
        shared_values_of_several_definitions_cost_one_read_each(&store);
        names_are_counted_sorted_and_listed_once(&store);
    }

    /// The other cells read through a wrapper that takes records one at a time; this one runs the store's own
    /// statement.
    #[test]
    fn pg_sf_get_many_at_reads_several_records_in_one_statement() {
        let Some(store) = pg_stores() else { return };
        let exec = Arc::new(WasmtimeExecutor::new(store()).expect("executor"));
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
        let (leaf, _) = three_definitions(&exec, &format!("gmaraw{nanos:x}"));
        let mut st = frame(&exec, "alice");
        let names = strings(&["deep", "deeper", "note", "top", "unset"]);
        let got = st.get_many_at(leaf.clone(), names.clone()).expect("get-many-at");
        assert_eq!(names_of(&got), ["deep", "deeper", "note", "top"]);
        let one_by_one: Vec<(String, PropertyValue)> = names
            .into_iter()
            .filter_map(|n| st.get_at(leaf.clone(), n.clone()).expect("get-at").map(|v| (n, v)))
            .collect();
        assert_eq!(show(&got), show(&one_by_one));
    }

    #[test]
    fn pg_sf_get_many_at_holds_one_chunk_of_records() {
        let Some(store) = pg_stores() else { return };
        large_shared_records_are_not_held_together(&store);
    }

    /// A writer that holds the object's lock does not keep the read waiting, however many definitions it reads.
    #[test]
    fn pg_sf_get_many_at_of_many_definitions_takes_no_lock() {
        let Some(store) = pg_stores() else { return };
        let mut waited = Vec::new();
        for count in [64, 100] {
            let exec = Arc::new(WasmtimeExecutor::new(store()).expect("executor"));
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock").as_nanos();
            let (leaf, names, records) =
                definitions(&exec, &format!("gmamany{nanos:x}"), &vec![Subject::Public; count]);
            for (name, record) in names.iter().zip(&records) {
                let values = Attrs::from([(name.clone(), json!(format!("held at {name}")))]);
                exec.ctx.store.put_attrs(record, &values).expect("seed");
            }
            let mut st = frame(&exec, "alice");
            let one_by_one: Vec<(String, PropertyValue)> = names
                .iter()
                .filter_map(|n| st.get_at(leaf.clone(), n.clone()).expect("get-at").map(|v| (n.clone(), v)))
                .collect();
            assert_eq!(one_by_one.len(), count, "control");

            let coordinator = exec.ctx.coordinator.clone();
            let (held, holding) = std::sync::mpsc::channel();
            let (done, finished) = std::sync::mpsc::channel::<()>();
            let (locked, path) = (coordinator.clone(), leaf.clone());
            let writer = std::thread::spawn(move || {
                let mut in_time = false;
                let mut body = || {
                    held.send(()).expect("the test waits");
                    in_time = finished.recv_timeout(Duration::from_secs(10)).is_ok();
                    Ok(())
                };
                locked.with_locks(&[&path], &mut body).expect("the writer's lock");
                in_time
            });
            holding.recv_timeout(Duration::from_secs(10)).expect("the writer holds the lock");
            let soon = Some(Instant::now() + Duration::from_millis(200));
            let taken = coordinator.read_settled(&leaf, soon, &mut || Ok(())).expect("control");
            assert!(!taken, "control: a read under the object's lock waits for this writer");

            let got = st.get_many_at(leaf.clone(), names.clone()).expect("get-many-at");
            let _ = done.send(());
            if !writer.join().expect("writer") {
                waited.push(count);
            }
            assert_eq!(show(&got), show(&one_by_one), "{count} definitions");
        }
        assert!(waited.is_empty(), "the read waited for the writer with this many definitions: {waited:?}");
    }

    #[test]
    fn pg_sf_get_many_at_held_writes_walls_and_rules() {
        let Some(store) = pg_stores() else { return };
        the_bound_object_walks_its_ancestors_once(&store);
        the_wall_ends_the_walk_of_the_bound_object(&store);
        a_written_object_is_compared_once_for_all_names(&store);
        a_written_holder_is_compared_once_for_all_names(&store);
    }

    #[test]
    fn pg_sf_get_many_at_and_a_limit_on_the_size_of_a_value() {
        let Some(store) = pg_stores() else { return };
        a_stored_value_over_the_limit_answers_as_in_get_at(&store);
        a_write_refused_for_its_size_does_not_show(&store);
        a_reader_written_over_a_new_limit_is_not_the_reader(&store);
    }

    #[test]
    fn pg_sf_get_many_at_faults_hidden_values_walls_and_rules() {
        let Some(store) = pg_stores() else { return };
        an_unreadable_record_among_several_ends_the_call(&store);
        hidden_shared_values_do_not_count(&store);
        a_changed_hidden_shared_value_is_treated_as_after_get_at(&store);
        a_rule_narrowed_during_the_read_is_obeyed(&store);
        prop_rules_see_the_calls_writes_as_in_get_at(&store);
        the_wall_ends_the_read_between_two_shared_records(&store);
    }

    /// One node over its own scratch database, with the PostgreSQL coordinator, which takes locks to read.
    fn pg_node() -> Option<(crate::pg::PgBackends, crate::pg::test_support::DropScratch)> {
        use crate::pg::test_support::{connect_in, reserve, scope, scratch_database, POOLS_WEIGHT};
        let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty())?;
        let mut all = reserve(POOLS_WEIGHT + 2);
        let (drop_unit, admin_unit) = (all.split(1), all.split(1));
        let (own_url, own) = {
            let _admin = scope(admin_unit);
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            rt.block_on(scratch_database(&url, "gmac", drop_unit))
        };
        Some((connect_in(all, &own_url).expect("connect the scratch database"), own))
    }

    #[test]
    fn pg_sf_get_many_at_compares_written_objects_once() {
        let Some(store) = pg_stores() else { return };
        a_written_prop_name_compares_the_object_once(&store);
        a_written_prop_name_compares_a_holder_once(&store);
        a_save_during_a_read_by_a_written_prop_name_gives_one_version(&store);
        the_wall_ends_the_read_of_a_held_objects_names(&store);
        a_kept_comparison_and_a_later_save_give_one_version(&store);
    }

    #[test]
    fn pg_sf_get_many_at_resolves_names_that_do_not_stand() {
        let Some(store) = pg_stores() else { return };
        removed_names_of_a_changed_object_are_resolved_once(&store);
        a_removed_and_an_unwritten_inherited_name_cost_two_walks(&store);
        an_object_stored_during_the_walk_answers_from_the_store(&store);
    }

    #[test]
    fn pg_sf_get_many_at_holds_values_once() {
        let Some(store) = pg_stores() else { return };
        inherited_and_shared_values_are_held_under_one_total(&store);
        a_shared_value_is_held_once(&store);
    }

    #[test]
    fn pg_sf_get_many_at_asks_for_large_records_a_few_times() {
        let Some(store) = pg_stores() else { return };
        large_records_are_not_asked_for_over_and_over(&store);
    }

    #[test]
    fn pg_sf_get_many_at_reads_under_the_lock_when_the_row_keeps_changing() {
        let Some((node, _own)) = pg_node() else { return };
        a_row_that_keeps_changing_is_read_under_its_lock(&|| node.store.clone(), node.coordinator.clone());
    }

    #[test]
    fn pg_sf_get_many_at_a_passed_deadline_starts_no_lock_task() {
        let Some((node, _own)) = pg_node() else { return };
        a_passed_deadline_starts_no_lock_task(node.coordinator.clone());
    }

    #[test]
    fn pg_sf_get_many_at_redeclared_names_give_one_version() {
        let Some(store) = pg_stores() else { return };
        a_redeclared_name_and_its_neighbour_give_one_version(&store);
    }

    #[test]
    fn pg_sf_get_many_at_redeclared_names_of_a_created_object_answer_alike() {
        let Some(store) = pg_stores() else { return };
        a_redeclared_name_of_a_created_object_answers_like_its_neighbour(&store);
    }

    #[test]
    fn pg_sf_get_many_at_two_views_share_one_bound() {
        let Some(store) = pg_stores() else { return };
        inherited_values_of_two_views_are_held_under_one_bound(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_name_that_became_shared_answers_as_get_at() {
        let Some(store) = pg_stores() else { return };
        a_removed_name_redeclared_shared_during_the_read_answers_as_get_at(&store);
    }

    #[test]
    fn pg_sf_get_many_at_small_own_values_answer_beside_a_written_name() {
        let Some(store) = pg_stores() else { return };
        small_own_values_answer_beside_a_written_name(&store);
    }

    #[test]
    fn pg_sf_get_many_at_shown_values_over_the_bound_end_the_call() {
        let Some(store) = pg_stores() else { return };
        shown_values_over_the_bound_end_the_call_beside_a_written_name(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_written_shared_name_that_became_own_answers_with_its_neighbour() {
        let Some(store) = pg_stores() else { return };
        a_written_shared_name_that_became_own_answers_with_its_neighbour(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour() {
        let Some(store) = pg_stores() else { return };
        a_written_shared_name_redeclared_before_the_read_answers_with_its_neighbour(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_shared_name_that_became_own_answers_with_its_neighbour() {
        let Some(store) = pg_stores() else { return };
        a_shared_name_that_became_own_answers_with_its_neighbour(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_name_redeclared_twice_answers_with_its_neighbour() {
        let Some(store) = pg_stores() else { return };
        a_name_redeclared_twice_answers_with_its_neighbour(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_written_name_redeclared_twice_answers_with_the_calls_value() {
        let Some(store) = pg_stores() else { return };
        a_written_name_redeclared_twice_answers_with_the_calls_value(&store);
    }

    #[test]
    fn pg_sf_get_many_at_a_repeated_read_keeps_one_shared_value() {
        let Some(store) = pg_stores() else { return };
        a_repeated_read_keeps_the_shared_value_of_the_attempt_that_answers(&store);
    }

    #[test]
    fn pg_sf_get_many_at_bounds_commit_and_faults() {
        let Some(store) = pg_stores() else { return };
        a_changed_shared_value_ends_the_call_as_after_get_at(&store);
        the_object_and_each_holder_join_the_read_set(&store);
        a_full_object_comes_back_whole(&store);
        inherited_and_shared_values_have_one_bound(&store);
        the_grant_decides_and_a_function_may_call(&store);
        a_store_fault_at_any_record_ends_the_call(&store);
    }
}
