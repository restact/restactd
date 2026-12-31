//! An isolation worker loads the object index before the verb's clock starts, so the load, which grows with the
//! store, is not paid from `wall_ms`. The executor here runs over a worker's store handle, as in a worker process,
//! and over a server's as the control. A call that reaches the index unprepared logs a warning.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::policy::Policy;
use crate::store::{Attrs, FsStore, INDEX_LOAD_DELAY};
use crate::tests::link_at_deploy_tests::opts;
use crate::tests::test_support::logged;
use serde_json::json;
use std::time::{Duration, Instant};

const WALL_MS: u64 = 1_000;
const LOAD: Duration = Duration::from_millis(2_500);
const FIRST_USE: &str = "a worker read the object index at its first use";

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn native(
    handler: impl Fn(&mut NativeCtx) -> Result<Vec<u8>, InvocationError> + Send + Sync + 'static,
) -> NativeHandler {
    Arc::new(handler)
}

fn spec(kind: VerbKind, data: bool, calls: &[&str]) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(kind, Policy::default_for("alice"));
    s.limits.wall_clock_ms = WALL_MS;
    s.granted_data = data;
    s.granted_compose = !calls.is_empty();
    s.allowed_calls.extend(calls.iter().map(|c| c.to_string()));
    s
}

/// The verbs of these tests on `exec`. Uploads are stored once, by the server's executor; natives are registered in
/// every process.
fn register(exec: &WasmtimeExecutor) {
    let set_at =
        |path: &'static str| native(move |c: &mut NativeCtx| c.set_at(path, "by", "native").map(|()| b"ok".to_vec()));
    exec.register_native_verb("w/{id}:nset", spec(VerbKind::Action, true, &[]), set_at("w/n"));
    exec.register_native_verb(
        "w/{id}:nkid",
        spec(VerbKind::Action, true, &["*:kid"]),
        native(|c| c.compose("w/2:kid", b"setat w/c a v".to_vec())),
    );
    exec.register_native_verb(
        "w/{id}:nqry",
        spec(VerbKind::Action, false, &[]),
        native(|c| c.query("w/", None, false, None, 10, None).map(|(rows, _)| rows.len().to_string().into_bytes())),
    );
    // Runs as a hook of the writes under `hooked/`.
    exec.register_native_verb("hooked/{id}:onChange", spec(VerbKind::Action, true, &[]), set_at("w/h"));
}

fn deploy(exec: &WasmtimeExecutor, wasm: &[u8]) {
    let put = |route: &str, kind: VerbKind, data: bool, calls: &[&str]| {
        let mut o = opts(kind, !calls.is_empty(), data);
        o.limits.wall_clock_ms = WALL_MS;
        // The wall ends a spin, never the fuel.
        o.limits.fuel = 1_000_000_000_000;
        o.policy = Policy::default_for("alice");
        o.allowed_calls.extend(calls.iter().map(|c| c.to_string()));
        exec.deploy(route, wasm, o).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
    };
    put("w/{id}:act", VerbKind::Action, true, &["*:kid", "*:nset"]);
    put("w/{id}:kid", VerbKind::Action, true, &[]);
    put("w/{id}:spin", VerbKind::Action, true, &[]);
    put("w/{id}:fun", VerbKind::Function, true, &[]);
    put("w/{id}:caller", VerbKind::Action, false, &["*:nqry"]);
    put("w/{id}:bare", VerbKind::Action, false, &[]);
}

struct Rig {
    dir: tempfile::TempDir,
    server: WasmtimeExecutor,
}

impl Rig {
    fn new() -> Option<Rig> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm");
        let Ok(wasm) = std::fs::read(path) else {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
            return None;
        };
        let dir = tempfile::tempdir().unwrap();
        let server = WasmtimeExecutor::new(Arc::new(FsStore::open(dir.path()).unwrap())).unwrap();
        register(&server);
        deploy(&server, &wasm);
        for path in ["w/1", "w/2", "w/c", "w/n", "w/h", "hooked/1"] {
            let attrs = Attrs::from([("a".to_string(), json!("old"))]);
            server.object_put(path, &alice(), attrs, None).unwrap_or_else(|e| panic!("seed {path}: {e:?}"));
        }
        Some(Rig { dir, server })
    }

    /// A worker's store over the same directory, and an executor on it that has run nothing.
    fn worker(&self) -> (Arc<FsStore>, WasmtimeExecutor) {
        let store = Arc::new(FsStore::open_for_worker(self.dir.path(), None, None).unwrap());
        let exec = WasmtimeExecutor::new(store.clone()).unwrap();
        register(&exec);
        assert_eq!(store.index_bytes().0, 0, "starting read the index");
        (store, exec)
    }

    fn stored(&self, path: &str, key: &str) -> Option<String> {
        self.server.object_get(path, &alice()).and_then(|a| a.get(key).and_then(|v| v.as_str().map(str::to_string)))
    }
}

/// Runs `f` with a worker's index load slowed past every limit used here.
fn slowed<T>(f: impl FnOnce() -> T) -> (T, Vec<(String, String)>) {
    INDEX_LOAD_DELAY.set(LOAD);
    let out = logged(f);
    INDEX_LOAD_DELAY.set(Duration::ZERO);
    out
}

fn call(exec: &WasmtimeExecutor, route: &str, input: &str) -> Result<String, InvokeError> {
    exec.invoke(route, None, &alice(), input.as_bytes().to_vec()).map(|b| String::from_utf8(b).unwrap())
}

/// Every kind of frame that can reach the index, and what it leaves behind: (what, route, input, path, key, value).
type Reach = (&'static str, &'static str, &'static str, &'static str, &'static str, &'static str);
const REACHES: &[Reach] = &[
    ("a write of the bound object", "w/1:act", "set a new", "w/1", "a", "new"),
    ("a write of another object", "w/1:act", "setat w/2 a new", "w/2", "a", "new"),
    ("a creation", "w/1:act", "setat w/made a new", "w/made", "a", "new"),
    ("a deletion", "w/1:act", "delat w/c", "w/c", "a", ""),
    ("a query of a function", "w/1:fun", "qry w/ - 0 10", "w/1", "a", "old"),
    ("a composed child", "w/1:act", "call w/2:kid setat w/c a new", "w/c", "a", "new"),
    ("a composed native", "w/1:act", "call w/2:nset x", "w/n", "by", "native"),
    ("a native that queries, called by a verb without objects", "w/1:caller", "call w/2:nqry x", "w/1", "a", "old"),
    ("a native verb", "w/1:nset", "", "w/n", "by", "native"),
    ("a child of a native verb", "w/1:nkid", "", "w/c", "a", "v"),
    ("a lifecycle hook", "w/1:act", "setat hooked/1 a new", "w/h", "by", "native"),
];

#[test]
fn every_way_to_the_index_loads_it_before_the_verbs_clock() {
    let mut early = Vec::new();
    for (what, route, input, path, key, want) in REACHES {
        for worker in [false, true] {
            let Some(rig) = Rig::new() else { return };
            let of_worker = worker.then(|| rig.worker());
            let exec = of_worker.as_ref().map_or(&rig.server, |(_, exec)| exec);
            let (out, lines) = logged(|| call(exec, route, input));
            let out = out.unwrap_or_else(|e| panic!("{what}, worker={worker}: {e:?}"));
            if lines.iter().any(|(_, m)| m.contains(FIRST_USE)) {
                early.push(format!("{what}, worker={worker}"));
            }
            assert_eq!(rig.stored(path, key).unwrap_or_default(), *want, "{what}, worker={worker}: {out}");
        }
    }
    assert!(early.is_empty(), "the index was read while the verb ran: {early:#?}");
}

#[test]
fn a_write_outlives_a_load_longer_than_the_verbs_limit() {
    for worker in [false, true] {
        let Some(rig) = Rig::new() else { return };
        let of_worker = worker.then(|| rig.worker());
        let exec = of_worker.as_ref().map_or(&rig.server, |(_, exec)| exec);
        let (out, _) = slowed(|| call(exec, "w/1:act", "setat w/2 a new"));
        assert_eq!(out.unwrap_or_else(|e| panic!("worker={worker}: {e:?}")), "ok");
        assert_eq!(rig.stored("w/2", "a").as_deref(), Some("new"), "worker={worker}");
    }
}

#[test]
fn a_verb_without_objects_or_calls_leaves_the_index_unread() {
    let Some(rig) = Rig::new() else { return };
    let (store, exec) = rig.worker();
    // Each reaches the guest, which is refused what it asks for.
    for ask in ["multi\nsetat w/c a new", "multi\ncall w/2:nqry x"] {
        let said = call(&exec, "w/1:bare", ask).unwrap_or_else(|e| panic!("{ask}: {e:?}"));
        assert!(said.starts_with("ERR:"), "{ask}: {said}");
    }
    assert_eq!(store.index_bytes().0, 0);
    assert_eq!(rig.stored("w/c", "a").as_deref(), Some("old"));
}

#[test]
fn the_index_is_loaded_for_every_capability_that_can_need_it() {
    let none = CapSet { compose: false, data: false, event: false, llm: false };
    for (what, caps, calls, native, want) in [
        ("nothing", none, false, false, false),
        ("events", CapSet { event: true, ..none }, false, false, false),
        ("compose without a declared call", CapSet { compose: true, ..none }, false, false, false),
        ("a declared call without compose", none, true, false, false),
        ("a declared call", CapSet { compose: true, ..none }, true, false, true),
        ("objects", CapSet { data: true, ..none }, false, false, true),
        ("a model call, whose budget is stored", CapSet { llm: true, ..none }, false, false, true),
        ("a native", none, false, true, true),
    ] {
        assert_eq!(tree_may_use_index(caps, calls, native), want, "{what}");
    }
}

#[test]
fn a_verb_that_runs_too_long_is_stopped_at_its_limit_after_a_slow_load() {
    for worker in [false, true] {
        let Some(rig) = Rig::new() else { return };
        let of_worker = worker.then(|| rig.worker());
        let exec = of_worker.as_ref().map_or(&rig.server, |(_, exec)| exec);
        let started = Instant::now();
        let (out, _) = slowed(|| call(exec, "w/1:spin", "setbytes-spin text/plain x"));
        assert!(matches!(out, Err(InvokeError::Timeout)), "worker={worker}: {out:?}");
        let ran = started.elapsed().saturating_sub(if worker { LOAD } else { Duration::ZERO });
        assert!(ran < Duration::from_secs(20), "worker={worker}: stopped after {ran:?}");
    }
}
