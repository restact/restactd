//! "What a read sees" (Objects draft): `get` and `get-at` answer from the object as the invocation's own
//! earlier writes leave it, committed or not.
//!
//! Each cell runs the stored `examples/http-probe-gated` as a plain action over deployment records, in process
//! on the memory and filesystem stores and in a real worker process on the filesystem store (a worker cannot
//! share a memory store). Failures are collected over the matrix, so one red leg does not hide the next. The
//! worker legs run the built `restactd`: rebuild it after a host change.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_isolation_tests::worker_script;
use super::http_probe::gated_probe_bytes;
use super::*;
use crate::executors::Executor;
use crate::store::{Attrs, FsStore, MemStore, Store};
use serde_json::{json, Value};

const COND: &str = "conditional";
const ATOMIC: &str = "atomic-invocation";
const BOTH: [&str; 2] = [COND, ATOMIC];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Leg {
    Mem,
    Fs,
    Worker,
}

const LEGS: [Leg; 3] = [Leg::Mem, Leg::Fs, Leg::Worker];

fn who(s: &str) -> Principal {
    Principal { subject: Some(s.into()), ..Default::default() }
}

struct Rig {
    exec: Arc<dyn Executor>,
    store: Arc<dyn Store>,
    sha: String,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new(leg: Leg, level: &str) -> Rig {
        Rig::capped(leg, level, None, None)
    }

    /// `new` over a store holding these per-owner caps; a worker is handed them by its parent.
    fn capped(leg: Leg, level: &str, objects: Option<u64>, bytes_held: Option<u64>) -> Rig {
        Rig::build(leg, level, objects, bytes_held, false)
    }

    /// `capped`, with a marked ancestor `$policy` governing what is below it when `governed`.
    fn build(leg: Leg, level: &str, objects: Option<u64>, bytes_held: Option<u64>, governed: bool) -> Rig {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = match leg {
            Leg::Mem => Arc::new(MemStore::with_caps(objects, bytes_held)),
            _ => Arc::new(
                FsStore::open_with_caps(crate::store::fs_store_root(dir.path()), objects, bytes_held).expect("store"),
            ),
        };
        store.page_token_key(&[7u8; 32]).expect("page-token key");
        let bytes = gated_probe_bytes();
        let sha = crate::store::sha256_hex(&bytes);
        store.put_blob(&sha, &bytes).expect("probe blob");
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_atomic_invocation(level == ATOMIC);
        inner.set_policy_inheritance(governed);
        let exec: Arc<dyn Executor> = if leg == Leg::Worker {
            let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().into()))
                .expect("process executor");
            pe.set_confinement(None);
            pe.with_test_compile_child();
            let script = worker_script(dir.path(), level, None, None);
            if governed {
                let body = std::fs::read_to_string(&script).expect("worker script");
                let on = "RESTACT_POLICY_INHERITANCE=1\nexport RESTACT_POLICY_INHERITANCE\nexec '";
                std::fs::write(&script, body.replacen("exec '", on, 1)).expect("worker script");
            }
            pe.set_exe(script);
            Arc::new(pe)
        } else {
            Arc::new(inner)
        };
        // For the HTTP frame cell; a worker takes the set from the request.
        exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from([
            crate::http_verb::TOKEN_HANDLERS.to_string()
        ])));
        Rig { exec, store, sha, _dir: dir }
    }

    /// Deploy the probe as alice's action `route`, declaring `props` on its object.
    fn put(&self, route: &str, props: &[Value]) {
        self.put_with(route, props, json!({}));
    }

    /// `put` with these record fields over the usual ones.
    fn put_with(&self, route: &str, props: &[Value], over: Value) {
        let mut rec = json!({
            "route": route, "kind": "action", "sha256": self.sha,
            "fuel": 200_000_000u64, "memory_bytes": 32 * 1024 * 1024, "wall_clock_ms": 30_000,
            "imports": [
                "rest-act:plugin/request@0.1.0",
                "rest-act:plugin/response@0.1.0",
                "rest-act:plugin/object@0.1.0",
                "rest-act:plugin/compose@0.1.0",
                "rest-act:plugin/event@0.1.0",
            ],
            "owner": "alice", "read": ["owner"], "write": ["owner"], "execute": ["owner"],
            "data_properties": props,
        });
        rec.as_object_mut().unwrap().extend(over.as_object().expect("fields").clone());
        let rec: crate::store::DeploymentRecord = serde_json::from_value(rec).expect("a deployment record");
        self.store.put_deployment(&rec).expect("store the record");
        self.exec.reload_route(route);
    }

    /// Store `path` as `owner`'s with exactly these members.
    fn seed_as(&self, path: &str, owner: &str, members: Value) {
        let mut a: Attrs = members.as_object().expect("members").clone().into_iter().collect();
        a.insert("$owner".into(), json!(owner));
        self.store.put_attrs(path, &a).expect("seed");
    }

    fn seed(&self, path: &str, members: Value) {
        self.seed_as(path, "alice", members);
    }

    fn stored(&self, path: &str, name: &str) -> Value {
        self.store.get_attrs(path).expect("read").get(name).cloned().unwrap_or(Value::Null)
    }

    fn run(&self, route: &str, ops: &[Value]) -> Result<String, InvokeError> {
        self.exec
            .invoke(route, None, &who("alice"), serde_json::to_vec(ops).unwrap())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}

/// The failures of one test's matrix.
#[derive(Default)]
struct Fails(Vec<String>);

impl Fails {
    fn eq<T: PartialEq + std::fmt::Debug>(&mut self, at: &str, what: &str, got: T, want: T) {
        if got != want {
            self.0.push(format!("{at}: {what}: got {got:?}, want {want:?}"));
        }
    }

    /// The call's output, which must be exactly `want`.
    fn out(&mut self, at: &str, got: Result<String, InvokeError>, want: &str) {
        self.eq(at, "output", got.map_err(|e| format!("{e:?}")), Ok(want.to_string()));
    }

    fn done(self) {
        assert!(self.0.is_empty(), "{} failure(s):\n{}", self.0.len(), self.0.join("\n"));
    }
}

fn matrix(levels: &[&'static str]) -> Vec<(Leg, &'static str)> {
    LEGS.iter().flat_map(|l| levels.iter().map(move |v| (*l, *v))).collect()
}

/// `value`, declared `inherit`.
fn inherited() -> Value {
    json!({"name": "value", "inherit": true, "acl": {}})
}

fn get() -> Value {
    json!({"op": "get"})
}
fn get_own() -> Value {
    json!({"op": "get-at"})
}
fn get_at(path: &str) -> Value {
    json!({"op": "get-at", "path": path})
}
fn set(v: &str) -> Value {
    json!({"op": "set", "value": v})
}
fn set_at(path: &str, v: &str) -> Value {
    json!({"op": "set-at", "path": path, "value": v})
}
fn cas_at(path: &str, v: &str, expected: &str) -> Value {
    json!({"op": "set-at-if", "path": path, "value": v, "expected": expected})
}
fn cas_own(v: &str, expected: &str) -> Value {
    json!({"op": "set-at-if", "value": v, "expected": expected})
}

/// Holder `t/h` stores `value = v1`; children `c` (bound) and `d` store nothing of it. The declaration on `c`
/// is on the running verb, or only on another verb of the same object, where `get` resolves it on first use.
/// `d` declares it too, for `get-at`.
fn holder_world(r: &Rig, by_self: bool, decl: Value) {
    r.seed("t/h", json!({"value": "v1"}));
    r.seed("t/h/c", json!({"own": "c"}));
    r.seed("t/h/d", json!({"own": "d"}));
    r.put("t/h/d:declares", std::slice::from_ref(&decl));
    if by_self {
        r.put("t/h/c:run", &[decl]);
    } else {
        r.put("t/h/c:run", &[]);
        r.put("t/h/c:declares", &[decl]);
    }
}

/// A write to the holder is what every later read of the inherited member sees. `first_get` memoises the
/// old value before the write; without it only the running verb's own declaration has seeded one.
fn holder_write(first_get: bool, levels: &[&'static str], write: fn() -> Value) {
    let mut f = Fails::default();
    for (leg, level) in matrix(levels) {
        for by_self in [true, false] {
            let at = format!("{leg:?}/{level}/declared_by_self={by_self}");
            let r = Rig::new(leg, level);
            holder_world(&r, by_self, inherited());
            let mut ops = Vec::new();
            let mut want = String::new();
            if first_get {
                ops.push(get());
                want.push_str("get=v1;");
            }
            ops.extend([write(), get(), get_own(), get_at("t/h/d")]);
            want.push_str("get=v2;at=v2;at=v2;");
            f.out(&at, r.run("t/h/c:run", &ops), &want);
            f.eq(&at, "stored holder", r.stored("t/h", "value"), json!("v2"));
        }
    }
    f.done();
}

#[test]
fn a_get_before_a_set_at_of_the_holder_does_not_pin_the_old_value() {
    holder_write(true, &BOTH, || set_at("t/h", "v2"));
}

#[test]
fn a_first_get_after_a_set_at_of_the_holder_reads_the_write() {
    holder_write(false, &BOTH, || set_at("t/h", "v2"));
}

// `set-at-if` is refused under `atomic-invocation`.
#[test]
fn a_get_before_a_set_at_if_of_the_holder_does_not_pin_the_old_value() {
    holder_write(true, &[COND], || cas_at("t/h", "v2", "v1"));
}

/// After `remove-at` of the holder's member the next holder, or the default, supplies it.
#[test]
fn a_remove_at_of_the_holder_falls_through_to_the_next_holder_or_the_default() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        for by_self in [true, false] {
            for next_holder in [true, false] {
                let at = format!("{leg:?}/{level}/declared_by_self={by_self}/next_holder={next_holder}");
                let r = Rig::new(leg, level);
                let mut decl = inherited();
                decl["default"] = json!("dflt");
                if next_holder {
                    r.seed("t/g", json!({"value": "v0"}));
                }
                r.seed("t/g/h", json!({"value": "v1", "own": "h"}));
                r.seed("t/g/h/c", json!({"own": "c"}));
                if by_self {
                    r.put("t/g/h/c:run", &[decl]);
                } else {
                    r.put("t/g/h/c:run", &[]);
                    r.put("t/g/h/c:declares", &[decl]);
                }
                let ops = [get(), json!({"op": "remove-at", "path": "t/g/h", "name": "value"}), get(), get_own()];
                let next = if next_holder { "v0" } else { "dflt" };
                f.out(&at, r.run("t/g/h/c:run", &ops), &format!("get=v1;get={next};at={next};"));
                f.eq(&at, "stored holder", r.stored("t/g/h", "value"), Value::Null);
            }
        }
    }
    f.done();
}

/// `t/g` stores `v1`; `t/g/m` does not exist and has two children, `c` (bound) and `d`.
fn nearer_world(r: &Rig) {
    r.seed("t/g", json!({"value": "v1"}));
    r.seed("t/g/m/c", json!({"own": "c"}));
    r.seed("t/g/m/d", json!({"own": "d"}));
    r.put("t/g/m/c:run", &[inherited()]);
    r.put("t/g/m/d:declares", &[inherited()]);
}

#[test]
fn a_nearer_holder_created_in_the_call_supplies_the_value() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        for first_get in [true, false] {
            let at = format!("{leg:?}/{level}/first_get={first_get}");
            let r = Rig::new(leg, level);
            nearer_world(&r);
            let mut ops = Vec::new();
            let mut want = String::new();
            if first_get {
                ops.push(get());
                want.push_str("get=v1;");
            }
            ops.extend([set_at("t/g/m", "v2"), get(), get_own(), get_at("t/g/m/d")]);
            want.push_str("get=v2;at=v2;at=v2;");
            f.out(&at, r.run("t/g/m/c:run", &ops), &want);
            f.eq(&at, "stored nearer holder", r.stored("t/g/m", "value"), json!("v2"));
        }
    }
    f.done();
}

/// Control: the buffered view a read takes is only a view; a trap still discards the write.
#[test]
fn a_trap_after_a_holder_write_leaves_the_holder_as_it_was() {
    let mut f = Fails::default();
    for (leg, _) in matrix(&[ATOMIC]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, ATOMIC);
        holder_world(&r, true, inherited());
        let got = r.run("t/h/c:run", &[get(), set_at("t/h", "v2"), get(), json!({"op": "trap"})]);
        f.eq(&at, "the call traps", got.is_err(), true);
        f.eq(&at, "stored holder", r.stored("t/h", "value"), json!("v1"));
    }
    f.done();
}

/// Bob's holder, which alice may write; bob alone may read `value` there. The call's own write to the
/// holder must not make `get` show what `get-at` of the holder refuses in the same call.
#[test]
fn a_write_to_a_holder_does_not_reveal_a_member_the_caller_may_not_read() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        for (written, value_writers) in [("other", vec!["owner"]), ("value", vec!["owner", "sub:alice"])] {
            for (by_self, first_get) in [(true, true), (true, false), (false, true), (false, false)] {
                let at = format!("{leg:?}/{level}/write={written}/self={by_self}/first_get={first_get}");
                let r = Rig::new(leg, level);
                // Through the data plane, which stores the `$policy` in its own form.
                let held = json!({
                    "value": "secret",
                    "$policy": r#"{"read":["owner","sub:alice"],"write":["owner","sub:alice"]}"#,
                });
                let held = held.as_object().expect("members").clone().into_iter().collect();
                r.exec.object_put("t/h", &who("bob"), held, None).expect("bob's holder");
                r.seed("t/h/c", json!({"own": "c"}));
                let decl =
                    json!({"name": "value", "inherit": true, "acl": {"read": ["owner"], "write": value_writers}});
                // Declared on the holder too, so a direct `get-at` of it is under the same ACL.
                r.put("t/h:declares", std::slice::from_ref(&decl));
                if by_self {
                    r.put("t/h/c:run", &[decl]);
                } else {
                    r.put("t/h/c:run", &[]);
                    r.put("t/h/c:declares", &[decl]);
                }
                let mut ops = Vec::new();
                let mut want = String::new();
                if first_get {
                    ops.push(get());
                    want.push_str("get=<none>;");
                }
                let write = json!({"op": "set-at", "path": "t/h", "name": written, "value": "mine"});
                ops.extend([write, get(), get_at("t/h"), get_own()]);
                want.push_str("get=<none>;at=<none>;at=<none>;");
                f.out(&at, r.run("t/h/c:run", &ops), &want);
                // The write itself was admitted, so the cell reached the state it is about.
                f.eq(&at, "stored write", r.stored("t/h", written), json!("mine"));
            }
        }
    }
    f.done();
}

/// A bound object storing `value = v1`, and the probe on it.
fn bound_world(leg: Leg, level: &str) -> Rig {
    let r = Rig::new(leg, level);
    r.seed("t/o", json!({"value": "v1"}));
    r.put("t/o:run", &[]);
    r
}

#[test]
fn a_swap_on_the_bound_object_is_what_get_and_a_later_set_see() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = bound_world(leg, level);
        let ops = [get(), cas_own("v2", "v1"), get(), get_own()];
        f.out(&at, r.run("t/o:run", &ops), "get=v1;get=v2;at=v2;");
        f.eq(&at, "stored", r.stored("t/o", "value"), json!("v2"));

        // A value computed from the read is computed from the swapped one.
        let r = bound_world(leg, level);
        let ops = [cas_own("v2", "v1"), json!({"op": "set-from-get", "suffix": "x"}), get()];
        f.out(&at, r.run("t/o:run", &ops), "get=v2x;");
        f.eq(&at, "stored after set-from-get", r.stored("t/o", "value"), json!("v2x"));
    }
    f.done();
}

/// `get` answers the value as the store holds it, not as the guest spelled it.
#[test]
fn a_swapped_value_reads_back_normalised() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, level);
        r.seed("t/o", json!({"value": 1}));
        r.put("t/o:run", &[]);
        let ops = [json!({"op": "set-at-if", "value": 2.0, "expected": 1}), get(), get_own()];
        f.out(&at, r.run("t/o:run", &ops), "get=2;at=2;");
        f.eq(&at, "stored", r.stored("t/o", "value"), json!(2));
    }
    f.done();
}

/// Control: a refused swap leaves the loaded value.
#[test]
fn a_failed_swap_changes_nothing_get_sees() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = bound_world(leg, level);
        let out = r.run("t/o:run", &[cas_own("v2", "nope"), get()]).map_err(|e| format!("{e:?}"));
        let ok = matches!(&out, Ok(s) if s.starts_with("ERR:precondition-failed:") && s.ends_with(";get=v1;"));
        if !ok {
            f.0.push(format!("{at}: got {out:?}"));
        }
        f.eq(&at, "stored", r.stored("t/o", "value"), json!("v1"));
    }
    f.done();
}

/// A buffered `set` or `remove` of the same name is superseded by the later swap: neither shown nor committed
/// over it.
#[test]
fn a_swap_supersedes_an_earlier_buffered_write_of_the_same_name() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for (label, earlier) in [("set", set("x")), ("remove", json!({"op": "remove", "name": "value"}))] {
            let at = format!("{leg:?}/after {label}");
            let r = bound_world(leg, level);
            let ops = [earlier, cas_own("v2", "v1"), get(), get_own()];
            f.out(&at, r.run("t/o:run", &ops), "get=v2;at=v2;");
            f.eq(&at, "stored", r.stored("t/o", "value"), json!("v2"));
        }
    }
    f.done();
}

/// A held write of `name` and the value `get-at` shows after it.
fn held_writes(name: &str) -> [(&'static str, Value, Option<&'static str>); 2] {
    [
        ("set", json!({"op": "set", "name": name, "value": "x"}), Some("x")),
        ("remove", json!({"op": "remove", "name": name}), None),
    ]
}

/// The conditional write `op` of `value` on the bound object; an `expected` of none is left out.
fn conditional(op: &str, expected: Option<&str>, compare: Option<&str>) -> Value {
    let mut o = json!({"op": op, "name": "value"});
    if op != "remove-at-if" {
        o["value"] = json!("v2");
    }
    for (key, v) in [("expected", expected), ("compare", compare)] {
        if let Some(v) = v {
            o[key] = json!(v);
        }
    }
    o
}

/// A conditional write compares committed data: what `get-at` shows of a held write does not match, and the held
/// write is still stored at the end (#2950).
#[test]
fn a_conditional_write_does_not_compare_a_held_write_of_the_same_name() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for op in ["set-at-if", "update-at-if", "remove-at-if"] {
            for (label, held, seen) in held_writes("value") {
                let at = format!("{leg:?}/{op} after {label}");
                let r = bound_world(leg, level);
                let out = r.run("t/o:run", &[held, get_own(), conditional(op, seen, None), get_own()]);
                let shown = format!("at={};", seen.unwrap_or("<none>"));
                let ok = matches!(&out, Ok(s) if s.starts_with(&format!("{shown}ERR:precondition-failed:"))
                    && s.ends_with(&format!(";{shown}")) && s.matches("ERR:").count() == 1);
                if !ok {
                    f.0.push(format!("{at}: got {out:?}"));
                }
                f.eq(&at, "stored", r.stored("t/o", "value"), json!(seen));
            }
        }
    }
    f.done();
}

/// The same with `compare` on another name that is held: only its committed value matches.
#[test]
fn a_conditional_write_does_not_compare_a_held_write_of_another_name() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for (op, after) in [("update-at-if", json!("v2")), ("remove-at-if", Value::Null)] {
            for (label, held, seen) in held_writes("lock") {
                let at = format!("{leg:?}/{op} after {label}");
                let r = Rig::new(leg, level);
                r.seed("t/o", json!({"value": "v1", "lock": "a"}));
                r.put("t/o:run", &[]);
                let get_lock = json!({"op": "get-at", "name": "lock"});
                let refused = conditional(op, seen, Some("lock"));
                let admitted = conditional(op, Some("a"), Some("lock"));
                let out = r.run("t/o:run", &[held, get_lock, refused, get_own(), admitted, get_own()]);
                let shown = format!("at={};", seen.unwrap_or("<none>"));
                let end = format!(";at=v1;at={};", after.as_str().unwrap_or("<none>"));
                let ok = matches!(&out, Ok(s) if s.starts_with(&format!("{shown}ERR:precondition-failed:"))
                    && s.ends_with(&end) && s.matches("ERR:").count() == 1);
                if !ok {
                    f.0.push(format!("{at}: got {out:?}"));
                }
                f.eq(&at, "stored value", r.stored("t/o", "value"), after.clone());
                f.eq(&at, "stored lock", r.stored("t/o", "lock"), json!(seen));
            }
        }
    }
    f.done();
}

/// A swap that creates the bound object, then a `set` of another member: both are stored, under the caller.
#[test]
fn a_swap_that_creates_the_bound_object_is_read_and_kept_beside_a_later_set() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, level);
        r.put("t/o:run", &[]);
        let ops = [
            json!({"op": "set-at-if", "value": "v2"}),
            get(),
            get_own(),
            json!({"op": "set", "name": "q", "value": "w"}),
            get(),
        ];
        f.out(&at, r.run("t/o:run", &ops), "get=v2;at=v2;get=v2;");
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));
        f.eq(&at, "stored q", r.stored("t/o", "q"), json!("w"));
        f.eq(&at, "stored owner", r.stored("t/o", "$owner"), json!("alice"));
    }
    f.done();
}

/// A `prop:` write matcher is decided on the member as the swap left it.
#[test]
fn a_set_the_swapped_matcher_member_admits_succeeds_at_the_call() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, level);
        r.seed("t/o", json!({"value": "v1", "editor": "bob"}));
        r.put("t/o:run", &[json!({"name": "value", "acl": {"write": ["prop:editor"]}})]);
        let swap = json!({"op": "set-at-if", "name": "editor", "value": "alice", "expected": "bob"});
        // The control: the matcher refuses alice while `editor` is bob, which ends that call.
        let early = r.run("t/o:run", &[set("early")]);
        if early.is_ok() {
            f.0.push(format!("{at}: the control was admitted: {early:?}"));
        }
        f.out(&at, r.run("t/o:run", &[swap, set("v2"), get()]), "get=v2;");
        f.eq(&at, "stored editor", r.stored("t/o", "editor"), json!("alice"));
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));
    }
    f.done();
}

fn swap_new() -> Value {
    json!({"op": "set-at-if", "value": "v2"})
}
fn bytes_own(fill: &str, n: usize) -> Value {
    json!({"op": "set-bytes-at", "path": "t/o", "content_type": "application/octet-stream", "data": fill.repeat(n)})
}
fn mark() -> Value {
    json!({"op": "body", "value": "|"})
}

/// Which of the writes, each followed by `mark`, the quota refused; any other answer is shown as it came.
fn refusals(out: &Result<String, InvokeError>) -> Vec<String> {
    match out {
        Ok(s) => s
            .split_terminator('|')
            .map(|p| match p {
                "" => "ok".into(),
                p if p.starts_with("ERR:quota:") && p.matches("ERR:").count() == 1 => "quota".into(),
                p => p.to_string(),
            })
            .collect(),
        Err(e) => vec![format!("{e:?}")],
    }
}

/// The storage cap is checked at the call on an object the call's own swap created, as on any other.
#[test]
fn the_storage_cap_holds_on_an_object_the_swap_created() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for swap in [true, false] {
            for (sizes, want) in [(vec![1500], vec!["quota"]), (vec![600, 600, 600], vec!["ok", "quota", "quota"])] {
                let at = format!("{leg:?}/swap={swap}/{sizes:?}");
                let r = Rig::capped(leg, level, None, Some(1000));
                r.put("t/o:run", &[]);
                let mut ops = Vec::new();
                if swap {
                    ops.push(swap_new());
                }
                for (fill, n) in ["a", "b", "c"].iter().zip(&sizes) {
                    ops.extend([bytes_own(fill, *n), mark()]);
                }
                f.eq(&at, "writes", refusals(&r.run("t/o:run", &ops)), want.iter().map(|s| s.to_string()).collect());
                let held = r.store.owner_stored_bytes("alice").expect("held");
                f.eq(&at, "held within the cap", held <= 1000, true);
            }
        }
    }
    f.done();
}

/// Bob creates the object, through his own owner-run verb, after the call loaded it as absent. The swap leaves it
/// bob's: the owner the later checks judge is the stored one, not the caller.
#[test]
fn a_swap_on_an_object_another_principal_created_keeps_its_owner() {
    let mut f = Fails::default();
    // The refused `q` ends its call, so the bytes write is read in a call without it.
    for ((leg, level), with_q) in matrix(&[COND]).into_iter().flat_map(|c| [(c, false), (c, true)]) {
        let at = format!("{leg:?} with_q={with_q}");
        let r = Rig::build(leg, level, None, Some(1000), true);
        // Bob's holdings leave little of his cap; alice holds nothing.
        // Only binary values count toward the storage cap.
        let blob = vec![b'x'; 800];
        let sha = crate::store::sha256_hex(&blob);
        r.store.put_blob(&sha, &blob).expect("bob's blob");
        let binary = json!({"$blob": sha, "$blob-type": "application/octet-stream", "$blob-size": 800});
        r.seed_as("t/held", "bob", binary);
        f.eq(&at, "bob's holdings", r.store.owner_stored_bytes("bob").expect("held"), 800);
        // Bob's anchor lets alice write below it; what he creates there is still his.
        let policy = r#"{"read":["sub:alice","sub:bob"],"write":["sub:alice","sub:bob"],"inherit":true}"#;
        let held = [("$policy".to_string(), json!(policy))].into_iter().collect();
        r.exec.object_put("t", &who("bob"), held, None).expect("bob's anchor");
        let decls = [
            json!({"name": "value", "acl": {"read": ["public"], "write": ["public"]}}),
            json!({"name": "q", "acl": {"write": ["owner"]}}),
        ];
        r.put_with("t/o:run", &decls, json!({"allowed_calls": ["t/o:kid"], "action_calls": ["t/o:kid"]}));
        r.put_with("t/o:kid", &decls, json!({"owner": "bob", "execute": ["public"], "runs_as_owner": true}));
        let create = serde_json::to_string(&json!([{"op": "set", "name": "made", "value": "b"}])).unwrap();
        let mut ops = vec![
            get(),
            json!({"op": "compose", "route": "t/o:kid", "input": create}),
            swap_new(),
            json!({"op": "body", "value": "|"}),
        ];
        if with_q {
            ops.push(json!({"op": "set", "name": "q", "value": "w"}));
            let out = r.run("t/o:run", &ops).map_err(|e| format!("{e:?}"));
            if !matches!(&out, Err(e) if e.contains("may not write property 'q'")) {
                f.0.push(format!("{at}: owner-only set, got {out:?}"));
            }
        } else {
            ops.extend([bytes_own("a", 500), mark()]);
            let out = r.run("t/o:run", &ops);
            let parts: Vec<String> = match &out {
                Ok(s) => s.split_terminator('|').map(str::to_string).collect(),
                Err(e) => vec![format!("{e:?}")],
            };
            f.eq(&at, "load and swap", parts.first().cloned().unwrap_or_default(), "get=<none>;".to_string());
            if !parts.get(1).is_some_and(|p| p.starts_with("ERR:quota:")) {
                f.0.push(format!("{at}: bob-charged write, got {out:?}"));
            }
        }
        f.eq(&at, "stored owner", r.stored("t/o", "$owner"), json!("bob"));
        f.eq(&at, "stored q", r.stored("t/o", "q"), Value::Null);
    }
    f.done();
}

/// The swap that takes the owner to the object cap made the object; a later `set` adds none.
#[test]
fn a_set_after_the_swap_that_filled_the_object_cap_is_admitted() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::capped(leg, level, Some(1), None);
        r.put("t/o:run", &[]);
        let ops = [swap_new(), json!({"op": "set", "name": "q", "value": "w"})];
        f.out(&at, r.run("t/o:run", &ops), "");
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));
        f.eq(&at, "stored q", r.stored("t/o", "q"), json!("w"));
    }
    f.done();
}

/// A create-if-absent swap of `path`, or of the bound object when `None`.
fn swap_absent(path: Option<&str>, name: &str) -> Value {
    let mut op = json!({"op": "set-at-if", "name": name, "value": "s"});
    if let Some(p) = path {
        op["path"] = json!(p);
    }
    op
}

impl Rig {
    fn objects(&self) -> u64 {
        self.store.owner_object_count("alice").expect("object count")
    }
}

/// The bound object's pending creation holds a slot, so a swap that would create one object too many is refused
/// at the call. The verb catches it, and what it was admitted to write is stored.
#[test]
fn a_swap_counts_the_pending_creation_of_the_bound_object_toward_the_object_cap() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        // With one slot the first swap is over the cap; with two, the second.
        for (cap, swaps, want) in [(1, vec!["t/x"], vec!["quota"]), (2, vec!["t/x", "t/y"], vec!["ok", "quota"])] {
            let at = format!("{leg:?}/cap={cap}");
            let r = Rig::capped(leg, level, Some(cap), None);
            r.put("t/o:run", &[]);
            let mut ops = vec![set("w")];
            for p in &swaps {
                ops.extend([swap_absent(Some(p), "value"), mark()]);
            }
            let out = r.run("t/o:run", &ops);
            f.eq(&at, "swaps", refusals(&out), want.iter().map(|s| s.to_string()).collect());
            f.eq(&at, "stored bound", r.stored("t/o", "value"), json!("w"));
            let refused = swaps.last().expect("a swap");
            f.eq(&at, "stored by the swap over the cap", r.stored(refused, "value"), Value::Null);
            f.eq(&at, "objects held", r.objects(), cap);
        }
    }
    f.done();
}

/// With room for both, the pending creation and the swap's are both admitted.
#[test]
fn a_swap_beside_a_pending_creation_is_admitted_when_both_fit_the_object_cap() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::capped(leg, level, Some(2), None);
        r.put("t/o:run", &[]);
        f.out(&at, r.run("t/o:run", &[set("w"), swap_absent(Some("t/x"), "value")]), "");
        f.eq(&at, "stored bound", r.stored("t/o", "value"), json!("w"));
        f.eq(&at, "stored swap", r.stored("t/x", "value"), json!("s"));
        f.eq(&at, "objects held", r.objects(), 2);
    }
    f.done();
}

/// A swap on a stored object creates nothing, at the cap or beside a pending creation that fills it.
#[test]
fn a_swap_on_a_stored_object_is_unaffected_by_the_object_cap() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for pending in [false, true] {
            let at = format!("{leg:?}/pending={pending}");
            let cap = if pending { 2 } else { 1 };
            let r = Rig::capped(leg, level, Some(cap), None);
            r.put("t/o:run", &[]);
            r.seed("t/e", json!({"value": "v1"}));
            f.eq(&at, "the seed is counted", r.objects(), 1);
            let mut ops = if pending { vec![set("w")] } else { Vec::new() };
            ops.push(cas_at("t/e", "v2", "v1"));
            f.out(&at, r.run("t/o:run", &ops), "");
            f.eq(&at, "stored swap", r.stored("t/e", "value"), json!("v2"));
            f.eq(&at, "objects held", r.objects(), cap);
        }
    }
    f.done();
}

/// A swap of the bound object creates the very object that is pending, so it is counted once: the last slot is
/// enough, with or without an earlier `set`, and however the path is named.
#[test]
fn a_swap_on_the_pending_bound_object_takes_the_last_slot_once() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for earlier in [true, false] {
            for path in [None, Some("t/o"), Some("/t/o")] {
                let at = format!("{leg:?}/earlier_set={earlier}/path={path:?}");
                let r = Rig::capped(leg, level, Some(1), None);
                r.put("t/o:run", &[]);
                let mut ops = if earlier { vec![set("w")] } else { Vec::new() };
                ops.push(swap_absent(path, "q"));
                f.out(&at, r.run("t/o:run", &ops), "");
                f.eq(&at, "stored q", r.stored("t/o", "q"), json!("s"));
                let value = if earlier { json!("w") } else { Value::Null };
                f.eq(&at, "stored value", r.stored("t/o", "value"), value);
                f.eq(&at, "objects held", r.objects(), 1);
            }
        }
    }
    f.done();
}

/// A bound object whose writes were all removed again will not be created, so it holds no slot.
#[test]
fn a_pending_bound_object_left_empty_holds_no_slot_against_a_swap() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::capped(leg, level, Some(1), None);
        r.put("t/o:run", &[]);
        let remove = json!({"op": "remove", "name": "value"});
        f.out(&at, r.run("t/o:run", &[set("w"), remove, swap_absent(Some("t/x"), "value")]), "");
        f.eq(&at, "stored bound", r.stored("t/o", "value"), Value::Null);
        f.eq(&at, "stored swap", r.stored("t/x", "value"), json!("s"));
        f.eq(&at, "objects held", r.objects(), 1);
    }
    f.done();
}

/// With a slot free beside the pending creation, a compare that does not match is still what fails the swap.
#[test]
fn a_failed_compare_beside_a_pending_creation_is_a_precondition_failure() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::capped(leg, level, Some(2), None);
        r.put("t/o:run", &[]);
        let out = r.run("t/o:run", &[set("w"), cas_at("t/x", "v", "nope"), mark()]).map_err(|e| format!("{e:?}"));
        let ok = matches!(&out, Ok(s) if s.starts_with("ERR:precondition-failed:") && s.matches("ERR:").count() == 1);
        if !ok {
            f.0.push(format!("{at}: got {out:?}"));
        }
        f.eq(&at, "stored bound", r.stored("t/o", "value"), json!("w"));
        f.eq(&at, "stored swap", r.stored("t/x", "value"), Value::Null);
        f.eq(&at, "objects held", r.objects(), 1);
    }
    f.done();
}

/// A write of `path` through `op`: `set-at`, `set-at-if` (create-if-absent) or `set-bytes-at`.
fn create_at(op: &str, path: &str) -> Value {
    match op {
        "set-at" => set_at(path, "s"),
        "set-at-if" => swap_absent(Some(path), "value"),
        _ => json!({"op": op, "path": path, "content_type": "application/octet-stream", "data": "s"}),
    }
}

/// An object the caller may not read answers a creating write as an empty path does, the object cap and the
/// bound object's pending creation included (ADR-0129 D4). With a slot free it stays `not-found`.
fn a_hidden_object_answers_as_an_empty_path(op: &str) {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        // (cap, whether the bound object is pending, whether no slot is free for a second object)
        for (cap, pending, full) in [(1, true, true), (1, false, false), (2, true, false)] {
            let at = format!("{leg:?}/{op}/cap={cap}/pending={pending}");
            let answer = |path: &str| {
                let r = Rig::capped(leg, level, Some(cap), None);
                r.put("t/o:run", &[]);
                let private = r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#;
                r.seed_as("t/hidden", "bob", json!({"k": "v", "$policy": private}));
                let mut ops = if pending { vec![set("w")] } else { Vec::new() };
                ops.extend([create_at(op, path), mark()]);
                let out = r.run("t/o:run", &ops).map_err(|e| format!("{e:?}"));
                let kept = (r.stored("t/hidden", "k"), r.stored("t/hidden", "value"), r.stored("t/hidden", "$blob"));
                let bound = r.stored("t/o", "value");
                (out.map(|s| s.replace(path, "PATH")), kept, bound)
            };
            let (hidden, kept, bound) = answer("t/hidden");
            f.eq(&at, "the hidden object is untouched", kept, (json!("v"), Value::Null, Value::Null));
            f.eq(&at, "stored bound", bound, if pending { json!("w") } else { Value::Null });
            let code = if full { "quota" } else { "not-found" };
            if !matches!(&hidden, Ok(s) if s.starts_with(&format!("ERR:{code}:"))) {
                f.0.push(format!("{at}: hidden object: want {code}, got {hidden:?}"));
            }
            if full {
                let (empty, _, _) = answer("t/empty");
                if !matches!(&empty, Ok(s) if s.starts_with("ERR:quota:")) {
                    f.0.push(format!("{at}: empty path: want quota, got {empty:?}"));
                }
                f.eq(&at, "hidden answers as the empty path", hidden, empty);
            }
        }
    }
    f.done();
}

#[test]
fn a_set_at_of_a_hidden_object_counts_the_pending_creation_as_an_empty_path_does() {
    a_hidden_object_answers_as_an_empty_path("set-at");
}

#[test]
fn a_swap_of_a_hidden_object_counts_the_pending_creation_as_an_empty_path_does() {
    a_hidden_object_answers_as_an_empty_path("set-at-if");
}

#[test]
fn a_binary_write_of_a_hidden_object_counts_the_pending_creation_as_an_empty_path_does() {
    a_hidden_object_answers_as_an_empty_path("set-bytes-at");
}

/// An object the swap created inherits like any stored one once the member is removed.
#[test]
fn a_remove_after_the_swap_that_created_the_object_falls_through_to_the_holder() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, level);
        r.seed("t/g", json!({"value": "v1"}));
        r.put("t/g/m:run", &[inherited()]);
        let ops = [swap_new(), get(), json!({"op": "remove", "name": "value"}), get(), get_own()];
        f.out(&at, r.run("t/g/m:run", &ops), "get=v2;get=v1;at=v1;");
        f.eq(&at, "stored", r.stored("t/g/m", "value"), Value::Null);
    }
    f.done();
}

/// The call changes who may read the holder's value by writing the member its `prop:` matcher names: `get` and
/// both forms of `get-at` answer alike, in either direction.
#[test]
fn a_matcher_member_written_on_the_holder_decides_every_later_read() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        for (from, to) in [("alice", "bob"), ("bob", "alice")] {
            for (by_self, first_get) in [(true, true), (true, false), (false, true), (false, false)] {
                let at = format!("{leg:?}/{level}/{from}->{to}/self={by_self}/first_get={first_get}");
                let r = Rig::new(leg, level);
                let decl = json!({"name": "value", "inherit": true,
                    "acl": {"read": ["prop:reader"], "write": ["owner"]}});
                holder_world(&r, by_self, decl.clone());
                r.seed("t/h", json!({"value": "v1", "reader": from}));
                r.put("t/h:declares", &[decl]);
                let shown = |who: &str| if who == "alice" { "v1" } else { "<none>" };
                let mut ops = Vec::new();
                let mut want = String::new();
                if first_get {
                    ops.push(get());
                    want.push_str(&format!("get={};", shown(from)));
                }
                let write = json!({"op": "set-at", "path": "t/h", "name": "reader", "value": to});
                ops.extend([write, get(), get_own(), get_at("t/h")]);
                let now = shown(to);
                want.push_str(&format!("get={now};at={now};at={now};"));
                f.out(&at, r.run("t/h/c:run", &ops), &want);
                f.eq(&at, "stored reader", r.stored("t/h", "reader"), json!(to));
            }
        }
    }
    f.done();
}

/// A later commit of the bound object does not put back what this frame buffered before its swap: the composed
/// child's newer swap stays.
#[test]
fn a_composed_childs_swap_after_the_roots_is_what_stays_stored() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        for (label, earlier) in [("set", set("x")), ("remove", json!({"op": "remove", "name": "value"}))] {
            let at = format!("{leg:?}/after {label}");
            let r = bound_world(leg, level);
            r.put_with("t/o:run", &[], json!({"allowed_calls": ["t/o:kid"], "action_calls": ["t/o:kid"]}));
            r.put("t/o:kid", &[]);
            let kid = serde_json::to_string(&json!([cas_own("v3", "v2")])).unwrap();
            let ops = [earlier, cas_own("v2", "v1"), json!({"op": "compose", "route": "t/o:kid", "input": kid})];
            f.out(&at, r.run("t/o:run", &ops), "");
            f.eq(&at, "stored", r.stored("t/o", "value"), json!("v3"));
        }
    }
    f.done();
}

/// A holder the call creates is owned by the caller, so an `owner` matcher reads it before it is committed.
#[test]
fn a_holder_the_call_created_is_read_as_the_callers_own() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        let at = format!("{leg:?}/{level}");
        let r = Rig::new(leg, level);
        nearer_world(&r);
        let decl = json!({"name": "value", "inherit": true, "acl": {"read": ["owner"], "write": ["owner"]}});
        for route in ["t/g/m/c:run", "t/g/m/d:declares", "t/g/m:declares"] {
            r.put(route, std::slice::from_ref(&decl));
        }
        let ops = [set_at("t/g/m", "v2"), get(), get_own(), get_at("t/g/m/d"), get_at("t/g/m")];
        f.out(&at, r.run("t/g/m/c:run", &ops), "get=v2;at=v2;at=v2;at=v2;");
        f.eq(&at, "stored owner", r.stored("t/g/m", "$owner"), json!("alice"));
    }
    f.done();
}

/// An HTTP frame holds its writes until it answers, at either level; its reads see them all the same, a subject
/// stored by `set-subject-at` included.
#[test]
fn a_holder_write_is_read_back_in_an_http_frame_and_after_set_subject_at() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&BOTH) {
        let subject = json!({"op": "set-subject-at", "path": "t/h", "name": "value"});
        for (label, write, new) in [("set-at", set_at("t/h", "v2"), "v2"), ("set-subject-at", subject, "alice")] {
            for (http, first_get) in [(true, true), (true, false), (false, true), (false, false)] {
                let at = format!("{leg:?}/{level}/{label}/http={http}/first_get={first_get}");
                let r = Rig::new(leg, level);
                holder_world(&r, true, inherited());
                if http {
                    r.put_with("t/h/c:run", &[inherited()], json!({"http": {}}));
                }
                let mut ops = Vec::new();
                let mut want = String::new();
                if http {
                    ops.push(json!({"op": "set-status", "value": 201}));
                }
                if first_get {
                    ops.push(get());
                    want.push_str("get=v1;");
                }
                ops.extend([write.clone(), get(), get_own(), get_at("t/h/d")]);
                want.push_str(&format!("get={new};at={new};at={new};"));
                let out = if http {
                    let input = serde_json::to_vec(&ops).unwrap();
                    let entry = crate::http_verb::frame_tests::entry("POST");
                    r.exec.invoke_http("t/h/c:run", None, &who("alice"), input, entry).map(|o| {
                        // Only an HTTP frame may set the status, so this shows which frame ran.
                        f.eq(&at, "status", o.status, 201);
                        String::from_utf8_lossy(&o.body).into_owned()
                    })
                } else {
                    r.run("t/h/c:run", &ops)
                };
                f.out(&at, out, &want);
                f.eq(&at, "stored holder", r.stored("t/h", "value"), json!(new));
            }
        }
    }
    f.done();
}

/// The swap that creates the object leaves the call's buffered writes in place: still read, and stored with it.
#[test]
fn a_creating_swap_keeps_what_the_call_had_buffered() {
    let mut f = Fails::default();
    for (leg, level) in matrix(&[COND]) {
        let at = format!("{leg:?}");
        let r = Rig::new(leg, level);
        r.put("t/o:run", &[]);
        let q = json!({"op": "set", "name": "q", "value": "w"});
        let ops = [q, swap_new(), json!({"op": "get", "name": "q"})];
        f.out(&at, r.run("t/o:run", &ops), "get=w;");
        f.eq(&at, "stored q", r.stored("t/o", "q"), json!("w"));
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));

        let at = format!("{leg:?}/bytes");
        let r = Rig::new(leg, level);
        r.put("t/o:run", &[]);
        f.out(&at, r.run("t/o:run", &[bytes_own("a", 5), swap_new()]), "");
        let sha = crate::store::sha256_hex(b"aaaaa");
        f.eq(&at, "stored blob", r.stored("t/o", "$blob"), json!(sha));
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));
    }
    f.done();
}

/// Holder `t/g/h` is bob's and stores `p`; `t/g` stores a farther one. Alice's call writes ANOTHER member of the
/// near holder, so the frame holds that whole row, then reads `p` through its bound object `t/g/h/c`. `setup`
/// puts the one gate on the near holder, closed or open to alice.
fn a_held_holder_is_gated(setup: fn(&Rig, bool) -> Value) {
    let mut f = Fails::default();
    for leg in LEGS {
        for (level, http) in [(ATOMIC, false), (ATOMIC, true), (COND, true)] {
            for (open, first_get, by_self) in
                [(false, false, true), (false, true, false), (true, false, true), (true, true, false)]
            {
                let at = format!("{leg:?}/{level}/http={http}/open={open}/first_get={first_get}/self={by_self}");
                let r = Rig::new(leg, level);
                r.seed("t/g", json!({"p": "far", "reader": "alice"}));
                r.seed("t/g/h/c", json!({"own": "c"}));
                let decl = setup(&r, open);
                let over = if http { json!({"http": {}}) } else { json!({}) };
                if by_self {
                    r.put_with("t/g/h/c:run", &[decl], over);
                } else {
                    r.put_with("t/g/h/c:run", &[], over);
                    r.put("t/g/h/c:declares", &[decl]);
                }
                let read = json!({"op": "get", "name": "p"});
                let shown = if open { "near" } else { "far" };
                let mut ops = Vec::new();
                let mut want = String::new();
                if first_get {
                    ops.push(read.clone());
                    want.push_str(&format!("get={shown};"));
                }
                ops.push(json!({"op": "set-at", "path": "t/g/h", "name": "other", "value": "mine"}));
                ops.extend([read, json!({"op": "get-at", "name": "p"})]);
                want.push_str(&format!("get={shown};at={shown};"));
                let out = if http {
                    ops.insert(0, json!({"op": "set-status", "value": 201}));
                    let input = serde_json::to_vec(&ops).unwrap();
                    let entry = crate::http_verb::frame_tests::entry("POST");
                    r.exec.invoke_http("t/g/h/c:run", None, &who("alice"), input, entry).map(|o| {
                        f.eq(&at, "status", o.status, 201);
                        String::from_utf8_lossy(&o.body).into_owned()
                    })
                } else {
                    r.run("t/g/h/c:run", &ops)
                };
                f.out(&at, out, &want);
                // The write was admitted, so the frame did hold the holder's row.
                f.eq(&at, "stored write", r.stored("t/g/h", "other"), json!("mine"));
            }
        }
    }
    f.done();
}

const ALICE_MAY_WRITE: &str = r#"{"read":["public"],"write":["sub:alice","sub:bob"]}"#;

fn plain_p() -> Value {
    json!({"name": "p", "inherit": true, "acl": {}})
}

#[test]
fn a_held_holder_the_caller_may_not_read_is_skipped() {
    a_held_holder_is_gated(|r, open| {
        let readers = if open { r#"["sub:alice","sub:bob"]"# } else { r#"["sub:bob"]"# };
        let policy = format!(r#"{{"read":{readers},"write":["sub:alice","sub:bob"]}}"#);
        r.seed_as("t/g/h", "bob", json!({"p": "near", "$policy": policy}));
        plain_p()
    });
}

/// The child's declaration admits by a `prop:` member of the holder.
#[test]
fn a_held_holder_the_childs_declaration_refuses_is_skipped() {
    a_held_holder_is_gated(|r, open| {
        let reader = if open { "alice" } else { "bob" };
        r.seed_as("t/g/h", "bob", json!({"p": "near", "reader": reader, "$policy": ALICE_MAY_WRITE}));
        json!({"name": "p", "inherit": true, "acl": {"read": ["prop:reader"]}})
    });
}

/// The declaration in effect at the holder refuses, though the child's admits.
#[test]
fn a_held_holder_whose_own_member_acl_refuses_is_skipped() {
    a_held_holder_is_gated(|r, open| {
        r.seed_as("t/g/h", "bob", json!({"p": "near", "$policy": ALICE_MAY_WRITE}));
        let reader = if open { "sub:alice" } else { "sub:bob" };
        r.put("t/g/h:declares", &[json!({"name": "p", "acl": {"read": [reader]}})]);
        plain_p()
    });
}

// ---- an object the call deleted (ADR-0208) ------------------------------------------------------------

fn delete_own() -> Value {
    json!({"op": "delete"})
}
fn delete_at(path: &str) -> Value {
    json!({"op": "delete-at", "path": path})
}

/// The call's output as an HTTP verb or a plain action.
fn run_as(r: &Rig, f: &mut Fails, at: &str, route: &str, ops: &[Value], http: bool) -> Result<String, InvokeError> {
    if !http {
        return r.run(route, ops);
    }
    let mut ops = ops.to_vec();
    ops.insert(0, json!({"op": "set-status", "value": 201}));
    let entry = crate::http_verb::frame_tests::entry("POST");
    r.exec.invoke_http(route, None, &who("alice"), serde_json::to_vec(&ops).unwrap(), entry).map(|o| {
        f.eq(at, "status", o.status, 201);
        String::from_utf8_lossy(&o.body).into_owned()
    })
}

/// Holder `t/h` stores `value = v1` and `t` a farther `v0`; `t/h/c` and `t/h/d` store nothing of it. A pattern
/// route binds, so no definition is anchored at an object a call deletes.
fn deletable_world(r: &Rig, route: &str, http: bool) {
    r.seed("t", json!({"value": "v0"}));
    r.seed("t/h", json!({"value": "v1"}));
    r.seed("t/h/c", json!({"own": "c"}));
    r.seed("t/h/d", json!({"own": "d"}));
    let over = if http { json!({"http": {}}) } else { json!({}) };
    r.put_with(route, &[], over);
    r.put("t/h/c:declares", &[inherited()]);
    r.put("t/h/d:declares", &[inherited()]);
}

/// Every level, and every frame that holds its writes.
const HELD_AND_NOT: [(&str, bool); 4] = [(COND, false), (ATOMIC, false), (COND, true), (ATOMIC, true)];

#[test]
fn a_delete_at_of_the_holder_is_not_read_through() {
    let mut f = Fails::default();
    for leg in LEGS {
        for (level, http) in HELD_AND_NOT {
            for first_get in [false, true] {
                let at = format!("{leg:?}/{level}/http={http}/first_get={first_get}");
                let r = Rig::new(leg, level);
                deletable_world(&r, "t/{id}/{id}:run", http);
                let mut ops = Vec::new();
                let mut want = String::new();
                if first_get {
                    ops.push(get());
                    want.push_str("get=v1;");
                }
                ops.extend([delete_at("t/h"), get(), get_own(), get_at("t/h/d")]);
                want.push_str("get=v0;at=v0;at=v0;");
                let out = run_as(&r, &mut f, &at, "t/h/c:run", &ops, http);
                f.out(&at, out, &want);
                f.eq(&at, "holder gone", r.stored("t/h", "$owner"), Value::Null);
            }
        }
    }
    f.done();
}

/// A bound `delete` is held at every level, so the store still has the record while the call runs.
#[test]
fn a_held_delete_of_the_bound_holder_is_not_read_through() {
    let mut f = Fails::default();
    for leg in LEGS {
        for (level, http) in HELD_AND_NOT {
            for write_child in [false, true] {
                let at = format!("{leg:?}/{level}/http={http}/write_child={write_child}");
                let r = Rig::new(leg, level);
                deletable_world(&r, "t/{id}:run", http);
                let mut ops = vec![get_at("t/h/d")];
                if write_child {
                    // The frame then holds the child's row where writes commit together.
                    ops.push(json!({"op": "set-at", "path": "t/h/d", "name": "own", "value": "w"}));
                }
                ops.extend([delete_own(), get_at("t/h/d"), get_own()]);
                let out = run_as(&r, &mut f, &at, "t/h:run", &ops, http);
                f.out(&at, out, "at=v1;at=v0;at=<none>;");
                f.eq(&at, "holder gone", r.stored("t/h", "$owner"), Value::Null);
            }
        }
    }
    f.done();
}

/// Skipping a deleted holder reaches the next one only under its own checks.
#[test]
fn a_deleted_holder_does_not_reveal_a_farther_one_the_caller_may_not_read() {
    let mut f = Fails::default();
    for leg in LEGS {
        for (level, http) in HELD_AND_NOT {
            for bound_holder in [false, true] {
                let at = format!("{leg:?}/{level}/http={http}/bound_holder={bound_holder}");
                let r = Rig::new(leg, level);
                let (route, call) =
                    if bound_holder { ("t/{id}:run", "t/h:run") } else { ("t/{id}/{id}:run", "t/h/c:run") };
                deletable_world(&r, route, http);
                let policy = r#"{"read":["sub:bob"],"write":["sub:bob"]}"#;
                r.seed_as("t", "bob", json!({"value": "secret", "$policy": policy}));
                let delete = if bound_holder { delete_own() } else { delete_at("t/h") };
                let out = run_as(&r, &mut f, &at, call, &[delete, get_at("t/h/d")], http);
                f.out(&at, out, "at=<none>;");
            }
        }
    }
    f.done();
}

/// A path the call deleted stays closed to a swap, which never brings the object back. A swap is admitted only
/// below `atomic-invocation` and outside an HTTP frame.
#[test]
fn a_swap_after_a_delete_is_a_conflict_and_nothing_comes_back() {
    const CLOSED: &str = "ERR:conflict:the object was deleted earlier in this invocation;";
    let mut f = Fails::default();
    for leg in LEGS {
        let at = format!("{leg:?}/bound");
        let r = Rig::new(leg, COND);
        deletable_world(&r, "t/{id}:run", false);
        f.out(
            &at,
            r.run("t/h:run", &[delete_own(), cas_own("v2", "v1"), swap_new(), get()]),
            &format!("{CLOSED}{CLOSED}get=<none>;"),
        );
        f.eq(&at, "stored", r.stored("t/h", "$owner"), Value::Null);

        let at = format!("{leg:?}/other");
        let r = Rig::new(leg, COND);
        deletable_world(&r, "t/{id}/{id}:run", false);
        let again = json!({"op": "set-at-if", "path": "t/h", "value": "v2"});
        f.out(
            &at,
            r.run("t/h/c:run", &[delete_at("t/h"), cas_at("t/h", "v2", "v1"), again]),
            &format!("{CLOSED}{CLOSED}"),
        );
        f.eq(&at, "stored", r.stored("t/h", "$owner"), Value::Null);

        // The swap that creates the bound object makes it one the call can delete, and then it stays deleted.
        let at = format!("{leg:?}/created");
        let r = Rig::new(leg, COND);
        r.put("t/{id}:run", &[]);
        f.out(&at, r.run("t/o:run", &[swap_new(), delete_own(), get(), swap_new()]), &format!("get=<none>;{CLOSED}"));
        f.eq(&at, "stored", r.stored("t/o", "$owner"), Value::Null);

        // A pending create the call deletes is cancelled, and a swap does not revive it.
        let at = format!("{leg:?}/cancelled");
        let r = Rig::new(leg, COND);
        r.put("t/{id}:run", &[]);
        f.out(&at, r.run("t/o:run", &[set("a"), delete_own(), swap_new()]), CLOSED);
        f.eq(&at, "stored", r.stored("t/o", "$owner"), Value::Null);
    }
    f.done();
}

/// Authority first, then `final`, in a worker too: a writer who may not read the object is told the property is set,
/// and a caller who may neither write nor read it gets `not-found`.
#[test]
fn a_set_final_property_is_named_to_a_writer_who_may_not_read() {
    let mut f = Fails::default();
    let decl = json!({"name": "value", "final": true, "acl": {"read": ["public"], "write": ["public"]}});
    let ops = [
        json!({"op": "set", "value": "w"}),
        json!({"op": "remove", "name": "value"}),
        set_at("t/p", "w"),
        json!({"op": "remove-at", "path": "t/p", "name": "value"}),
        json!({"op": "update-at", "value": "w"}),
        json!({"op": "update-at", "path": "t/p", "value": "w"}),
        // The comparison a non-reader is withheld comes before `final`.
        json!({"op": "update-at-if", "path": "t/p", "value": "w", "expected": "v"}),
        json!({"op": "remove-at-if", "path": "t/p", "name": "value", "expected": "v"}),
    ];
    for (leg, level) in matrix(&BOTH) {
        for writer in [true, false] {
            for op in &ops {
                let at = format!("{leg:?}/{level}/writer={writer}/{op}");
                let r = Rig::new(leg, level);
                r.put_with("t/o:run", std::slice::from_ref(&decl), json!({"execute": ["public"]}));
                r.put("t/p:declares", std::slice::from_ref(&decl));
                let write = if writer { r#"["owner","sub:bob"]"# } else { r#"["owner"]"# };
                let policy = format!(r#"{{"read":["owner"],"write":{write},"delete":["owner"]}}"#);
                for path in ["t/o", "t/p"] {
                    r.seed(path, json!({"value": "v", "$policy": policy}));
                }
                let out = r.exec.invoke("t/o:run", None, &who("bob"), serde_json::to_vec(&[op]).unwrap());
                let swap = op["op"] == "update-at-if" || op["op"] == "remove-at-if";
                if swap && level == ATOMIC {
                    continue;
                }
                match out {
                    Err(InvokeError::PropertyFinal(_)) if writer && !swap => {}
                    Err(InvokeError::Remote { status: 409, ref code, .. })
                        if writer && !swap && code == "property-final" => {}
                    Ok(b) if writer && swap && b.starts_with(b"ERR:precondition-failed:") => {}
                    Ok(b) if !writer && b.starts_with(b"ERR:not-found:") => {}
                    other => f.0.push(format!("{at}: {:?}", other.map(|b| String::from_utf8_lossy(&b).into_owned()))),
                }
                let kept = (r.stored("t/o", "value"), r.stored("t/p", "value"));
                f.eq(&at, "nothing written", kept, (json!("v"), json!("v")));
            }
        }
    }
    f.done();
}
