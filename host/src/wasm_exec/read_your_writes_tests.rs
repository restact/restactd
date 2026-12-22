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
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> = match leg {
            Leg::Mem => Arc::new(MemStore::new()),
            _ => Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store")),
        };
        store.page_token_key(&[7u8; 32]).expect("page-token key");
        let bytes = gated_probe_bytes();
        let sha = crate::store::sha256_hex(&bytes);
        store.put_blob(&sha, &bytes).expect("probe blob");
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_atomic_invocation(level == ATOMIC);
        let exec: Arc<dyn Executor> = if leg == Leg::Worker {
            let mut pe = crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().into()))
                .expect("process executor");
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(worker_script(dir.path(), level, None, None));
            Arc::new(pe)
        } else {
            Arc::new(inner)
        };
        Rig { exec, store, sha, _dir: dir }
    }

    /// Deploy the probe as alice's action `route`, declaring `props` on its object.
    fn put(&self, route: &str, props: &[Value]) {
        let rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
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
        }))
        .expect("a deployment record");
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
        let out = r.run("t/o:run", &[set("early"), swap, set("v2"), get()]).map_err(|e| format!("{e:?}"));
        // The first `set` is the control: the matcher refuses alice while `editor` is bob.
        let ok = matches!(&out, Ok(s) if s.starts_with("ERR:forbidden:") && s.matches("ERR:").count() == 1
            && s.ends_with(";get=v2;"));
        if !ok {
            f.0.push(format!("{at}: got {out:?}"));
        }
        f.eq(&at, "stored editor", r.stored("t/o", "editor"), json!("alice"));
        f.eq(&at, "stored value", r.stored("t/o", "value"), json!("v2"));
    }
    f.done();
}
