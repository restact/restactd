//! The loaded-component cache in the executor (ADR-0168): eviction frees, removal drops with a ghost, a reset
//! keeps only pins, and a script runner's registration pins. Real components against the real disk cache.
//!
//! These cells live beside the executor, not under `host/src/tests/`, because they read `ExecCtx::pre_cache`,
//! which is private to this module tree. Every read of it goes through [`probe`], the one seam to adapt when the
//! field's type changes.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::component_charge::{component_charge, CensusPolicy};
use super::*;
use crate::auth::Principal;
use crate::compile_cache::CompileCacheConfig;
use crate::policy::Policy;
use crate::store::MemStore;
use crate::tests::require_artifact::{missing, Artifact};

/// Reads of `ExecCtx::pre_cache`: the one seam over the cache's accessors.
pub(crate) mod probe {
    use super::*;

    pub(super) fn value(e: &WasmtimeExecutor, sha: &str) -> Option<VerbPre> {
        let mut c = e.ctx.pre_cache.lock_safe();
        if c.contains(sha) {
            c.get(sha)
        } else {
            None
        }
    }
    pub fn contains(e: &WasmtimeExecutor, sha: &str) -> bool {
        e.ctx.pre_cache.lock_safe().contains(sha)
    }
    pub fn is_ghost(e: &WasmtimeExecutor, sha: &str) -> bool {
        e.ctx.pre_cache.lock_safe().is_ghost(sha)
    }
    pub fn ghost_count(e: &WasmtimeExecutor) -> usize {
        e.ctx.pre_cache.lock_safe().ghost_count()
    }
    pub fn weak_count(e: &WasmtimeExecutor) -> usize {
        e.ctx.pre_cache.lock_safe().weak_count()
    }
    /// Bytes charged to unpinned entries.
    pub fn retained_bytes(e: &WasmtimeExecutor) -> u64 {
        e.ctx.pre_cache.lock_safe().retained_bytes()
    }
    pub fn pinned_bytes(e: &WasmtimeExecutor) -> u64 {
        e.ctx.pre_cache.lock_safe().pinned_bytes()
    }
    pub fn is_pinned(e: &WasmtimeExecutor, sha: &str) -> bool {
        e.ctx.pre_cache.lock_safe().is_pinned(sha)
    }
    /// The key an entry is charged to, as `principal:<subject>`, `anonymous` or `host`; `None` for a non-entry.
    pub fn key_of(e: &WasmtimeExecutor, sha: &str) -> Option<String> {
        use crate::wasm_exec::pre_cache::Key;
        e.ctx.pre_cache.lock_safe().key_of(sha).map(|k| match k {
            Key::Principal(s) => format!("principal:{s}"),
            Key::Anonymous => "anonymous".to_string(),
            Key::Host => "host".to_string(),
        })
    }

    /// How the executor's loads were served (ADR-0168 D8).
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
    pub struct LoadStats {
        pub first_loads: u64,
        pub priority_compiles: u64,
        pub reload_opens: u64,
        pub reload_compiles: u64,
        pub revives: u64,
        pub evictions: u64,
    }
    pub fn load_stats(e: &WasmtimeExecutor) -> LoadStats {
        let s = e.loaded_stats();
        LoadStats {
            first_loads: s.first_loads,
            priority_compiles: s.priority_compiles,
            reload_opens: s.reload_opens,
            reload_compiles: s.reload_compiles,
            revives: s.revives,
            evictions: s.evictions,
        }
    }
}

fn repo_file(rel: &str) -> Option<Vec<u8>> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.join(rel)).ok()
}

fn examples() -> Option<(Vec<u8>, Vec<u8>)> {
    let demo = repo_file("examples/demo/target/wasm32-wasip1/release/demo.wasm");
    let wc = repo_file("examples/word-count/target/wasm32-wasip1/release/word_count.wasm");
    if demo.is_none() || wc.is_none() {
        missing(Artifact::Demo, "demo.wasm / word_count.wasm");
        return None;
    }
    Some((demo?, wc?))
}

pub(crate) fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: HashSet::new(),
        source_media_type: "application/wasm".to_string(),
        policy: Policy::default_for("anonymous"),
        grant_compose: true,
        grant_data: true,
        grant_event: true,
        grant_llm: true,
        produces: Some("text/plain".to_string()),
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        stamp: Default::default(),
    }
}

fn cfg_in(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc").to_string_lossy().into_owned();
    CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone()))
        .expect("resolve is not fatal")
        .expect("a fresh private root enables the disk cache")
}

fn exec_over(store: Arc<dyn VerbStore>, cfg: &CompileCacheConfig) -> WasmtimeExecutor {
    WasmtimeExecutor::new_with_compile_cache(store, Some(cfg.clone())).expect("executor")
}

/// What the cache charges `bytes`: the loaded component's charge, as an insert takes it.
pub(crate) fn charge_of(e: &WasmtimeExecutor, bytes: &[u8]) -> u64 {
    let unbounded = CensusPolicy { ceiling: u64::MAX, ..e.ctx.census.clone() };
    let (component, census) = crate::compile_cache::load_component_under(
        &unbounded,
        &crate::compile_child::CompileMode::InProcess,
        e.ctx.compile_cache.as_deref(),
        &e.ctx.engine,
        bytes,
    )
    .expect("loads");
    component_charge(&component, &census)
}

fn call(e: &WasmtimeExecutor, route: &str) -> String {
    match e.invoke(route, None, &Principal::anonymous(), b"echo hi".to_vec()) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(err) => panic!("{route}: {err:?}"),
    }
}

fn disk_loads(e: &WasmtimeExecutor) -> u64 {
    let s = e.compile_cache_stats();
    s.hits + s.misses
}

// ------------------------------------------------------------------------------------------ eviction frees the pre

#[test]
fn w2_eviction_frees_the_pre_and_a_held_copy_is_reused() {
    let Some((demo, wc)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let sizing = exec_over(Arc::new(MemStore::new()), &cfg);
    // Fits either example alone, never both.
    let bound = charge_of(&sizing, &demo).max(charge_of(&sizing, &wc)) + 1;
    let a = sha_hex(&demo);

    // Nothing holds the evicted pre: it is freed and the weak map records nothing.
    let e = WasmtimeExecutor::new_with_loaded_bound(Arc::new(MemStore::new()), Some(cfg.clone()), bound).unwrap();
    e.deploy("w2a:echo", &demo, opts()).expect("deploy a");
    let weak = Arc::downgrade(&probe::value(&e, &a).expect("the deploy warmed a"));
    e.deploy("w2b:echo", &wc, opts()).expect("deploy b");
    assert!(!probe::contains(&e, &a), "b's insert evicts a under a bound that fits one");
    assert!(weak.upgrade().is_none(), "an evicted pre nobody holds is freed");
    assert_eq!(probe::weak_count(&e), 0, "a value nobody holds is not recorded in the weak map");
    assert!(probe::is_ghost(&e, &a), "an evicted sha leaves a ghost");

    // A call holds the evicted pre: the next load of that sha reuses it, opening and compiling nothing.
    let e = WasmtimeExecutor::new_with_loaded_bound(Arc::new(MemStore::new()), Some(cfg), bound).unwrap();
    e.deploy("w2a:echo", &demo, opts()).expect("deploy a");
    let held = probe::value(&e, &a).expect("the deploy warmed a");
    e.deploy("w2b:echo", &wc, opts()).expect("deploy b");
    assert!(!probe::contains(&e, &a), "a is evicted although a call still holds it");
    assert_eq!(probe::weak_count(&e), 1, "a held value is recorded in the weak map");
    let before = e.compile_cache_stats();
    assert!(call(&e, "w2a:echo").contains("hi"));
    assert!(Arc::ptr_eq(&held, &probe::value(&e, &a).expect("a is an entry again")), "the revive returns the held Arc");
    let after = e.compile_cache_stats();
    assert_eq!(
        (after.hits, after.misses, after.rejected),
        (before.hits, before.misses, before.rejected),
        "a revive opens and compiles nothing"
    );
}

// ------------------------------------------------------------------------------------------ deleting the routes of a sha

#[test]
fn w6_deleting_the_only_route_of_a_sha_drops_it_with_a_ghost_and_a_redeploy_warms_it() {
    let Some((demo, _)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let e = exec_over(Arc::new(MemStore::new()), &cfg_in(tmp.path()));
    let a = sha_hex(&demo);
    e.deploy("w6d:echo", &demo, opts()).expect("deploy");
    assert_eq!(probe::retained_bytes(&e), charge_of(&e, &demo), "an entry is charged its component charge");
    e.remove("w6d:echo").expect("deployed").expect("removed");
    assert!(!probe::contains(&e, &a), "the last route's removal drops the entry");
    assert!(probe::is_ghost(&e, &a), "and leaves a ghost");
    assert_eq!(probe::retained_bytes(&e), 0, "the charge goes with it");

    e.deploy("w6d:echo", &demo, opts()).expect("redeploy");
    assert!(probe::contains(&e, &a) && !probe::is_ghost(&e, &a), "a redeploy of the same bytes warms the entry again");
    let before = disk_loads(&e);
    assert!(call(&e, "w6d:echo").contains("hi"));
    assert_eq!(disk_loads(&e), before, "the next call is a hit: nothing is opened");
}

#[test]
fn w6_a_sha_on_two_routes_stays_until_the_last_is_deleted() {
    let Some((demo, _)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let e = exec_over(Arc::new(MemStore::new()), &cfg_in(tmp.path()));
    let a = sha_hex(&demo);
    e.deploy("w6x:echo", &demo, opts()).expect("deploy x");
    e.deploy("w6y:echo", &demo, opts()).expect("deploy y");
    e.remove("w6x:echo").expect("deployed").expect("removed");
    assert!(probe::contains(&e, &a) && !probe::is_ghost(&e, &a), "another route still references the sha");
    e.remove("w6y:echo").expect("deployed").expect("removed");
    assert!(!probe::contains(&e, &a) && probe::is_ghost(&e, &a), "the last route's removal drops it with a ghost");
}

#[test]
fn w6_a_code_replace_and_a_rollback_drop_the_sha_no_route_references() {
    let Some((demo, wc)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let e = exec_over(Arc::new(MemStore::new()), &cfg_in(tmp.path()));
    let (a, b) = (sha_hex(&demo), sha_hex(&wc));
    e.deploy("w6r:echo", &demo, opts()).expect("deploy");
    e.replace_code("w6r:echo", &wc, None, None, None).expect("deployed").expect("replaced");
    assert!(!probe::contains(&e, &a) && probe::is_ghost(&e, &a), "a replace drops the old sha");
    assert!(probe::contains(&e, &b), "and keeps the new one");
    e.rollback("w6r:echo", &a, None, None, None, None, None).expect("deployed").expect("rolled back");
    assert!(!probe::contains(&e, &b) && probe::is_ghost(&e, &b), "a rollback drops the sha it leaves");
}

/// A route another node removed, seen through `reload` (the LISTEN path) or `refresh_held`.
fn peer_removal(reload: impl Fn(&WasmtimeExecutor, &str)) {
    let Some((demo, _)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
    let node1 = exec_over(store.clone(), &cfg);
    node1.deploy("w6p:echo", &demo, opts()).expect("deploy");
    let node2 = exec_over(store, &cfg);
    let a = sha_hex(&demo);
    node2.remove("w6p:echo").expect("node 2 knows the route").expect("removed");
    assert!(probe::contains(&node1, &a), "node 1 has not heard yet");
    reload(&node1, "w6p:echo");
    assert!(
        !probe::contains(&node1, &a) && probe::is_ghost(&node1, &a),
        "a resync that removes the route drops the sha with a ghost"
    );
}

#[test]
fn w6_a_reload_that_removes_a_route_drops_its_sha() {
    peer_removal(|e, r| e.reload_route(r));
}

#[test]
fn w6_a_held_refresh_that_removes_a_route_drops_its_sha() {
    peer_removal(|e, r| e.refresh_held(r).expect("refresh"));
}

// ------------------------------------------------------------------------------------------ removal on every store

/// `wasm` made byte-distinct by a trailing custom section named `tag`: a store shared with other tests (the
/// PostgreSQL database) must not hold another route on the same sha.
fn unique_bytes(wasm: &[u8], tag: &str) -> Vec<u8> {
    let mut d = wasm.to_vec();
    let name = tag.as_bytes();
    d.extend_from_slice(&[0x00, (name.len() + 1) as u8, name.len() as u8]);
    d.extend_from_slice(name);
    d
}

fn tag() -> String {
    crate::tests::grants_tests::uniq("w6").replace('-', "")
}

/// The removal rules on mem, fs and (when `RESTACT_DATABASE_URL` is set) PostgreSQL.
#[test]
fn w6_removal_drops_the_sha_on_every_store() {
    let Some((demo, wc)) = examples() else { return };
    for b in crate::tests::grants_tests::backends() {
        let n = b.name;
        let (t, tmp) = (tag(), tempfile::tempdir().unwrap());
        let (da, db) = (unique_bytes(&demo, &format!("a{t}")), unique_bytes(&wc, &format!("b{t}")));
        let (a, bsha) = (sha_hex(&da), sha_hex(&db));
        let e = exec_over(b.store.clone(), &cfg_in(tmp.path()));

        // The only route of a sha: a delete drops it with a ghost, a redeploy warms it again.
        let r = format!("{t}d:echo");
        e.deploy(&r, &da, opts()).expect("deploy");
        e.remove(&r).expect("deployed").expect("removed");
        assert!(
            !probe::contains(&e, &a) && probe::is_ghost(&e, &a),
            "[{n}] the last route's removal drops the entry and leaves a ghost"
        );
        assert_eq!(probe::retained_bytes(&e), 0, "[{n}] the charge goes with it");
        e.deploy(&r, &da, opts()).expect("redeploy");
        assert!(
            probe::contains(&e, &a) && !probe::is_ghost(&e, &a),
            "[{n}] a redeploy of the same bytes warms the entry again"
        );
        e.remove(&r).expect("deployed").expect("removed");

        // One sha on two routes stays until the last is deleted.
        let (x, y) = (format!("{t}x:echo"), format!("{t}y:echo"));
        e.deploy(&x, &da, opts()).expect("deploy x");
        e.deploy(&y, &da, opts()).expect("deploy y");
        e.remove(&x).expect("deployed").expect("removed");
        assert!(probe::contains(&e, &a), "[{n}] another route still references the sha");
        e.remove(&y).expect("deployed").expect("removed");
        assert!(!probe::contains(&e, &a) && probe::is_ghost(&e, &a), "[{n}] the last route's removal drops it");

        // A code replace and a rollback drop the sha no route references.
        let r = format!("{t}r:echo");
        e.deploy(&r, &da, opts()).expect("deploy");
        e.replace_code(&r, &db, None, None, None).expect("deployed").expect("replaced");
        assert!(!probe::contains(&e, &a) && probe::is_ghost(&e, &a), "[{n}] a replace drops the old sha");
        e.rollback(&r, &a, None, None, None, None, None).expect("deployed").expect("rolled back");
        assert!(!probe::contains(&e, &bsha) && probe::is_ghost(&e, &bsha), "[{n}] a rollback drops the sha it leaves");
        e.remove(&r).expect("deployed").expect("removed");
    }
}

/// A route another node removed, seen through `reload_route` or `refresh_held`, on every store.
#[test]
fn w6_a_resync_that_removes_a_route_drops_its_sha_on_every_store() {
    let Some((demo, _)) = examples() else { return };
    for b in crate::tests::grants_tests::backends() {
        let n = b.name;
        for held in [false, true] {
            let (t, tmp) = (tag(), tempfile::tempdir().unwrap());
            let bytes = unique_bytes(&demo, &t);
            let a = sha_hex(&bytes);
            let cfg = cfg_in(tmp.path());
            let r = format!("{t}p:echo");
            let node1 = exec_over(b.store.clone(), &cfg);
            node1.deploy(&r, &bytes, opts()).expect("deploy");
            let node2 = exec_over(b.store.clone(), &cfg);
            node2.remove(&r).expect("node 2 knows the route").expect("removed");
            assert!(probe::contains(&node1, &a), "[{n}] node 1 has not heard yet");
            if held {
                node1.refresh_held(&r).expect("refresh");
            } else {
                node1.reload_route(&r);
            }
            assert!(
                !probe::contains(&node1, &a) && probe::is_ghost(&node1, &a),
                "[{n}] held={held}: a resync that removes the route drops the sha with a ghost"
            );
        }
    }
}

/// Two executors on one database stand for two nodes. Node 2 (disk cache off) loads a sha, node 1 deletes and
/// redeploys the same bytes, node 2 resyncs after each: its next call is a reload (a ghost), not a first use.
#[cfg(feature = "postgres")]
#[test]
fn w6_a_peer_delete_and_redeploy_makes_the_next_call_a_reload_not_a_first_use() {
    let Some((demo, _)) = examples() else { return };
    let (all, mut spare) = crate::tests::grants_tests::backends_with_spare(1);
    let Some(b) = all.into_iter().find(|b| b.name == "postgres") else { return };
    let url = std::env::var("RESTACT_DATABASE_URL").expect("the postgres backend is live");
    let node2_store: Arc<dyn VerbStore> =
        crate::pg::test_support::connect_in(spare.take().expect("units reserved with the backends"), &url)
            .expect("connect node 2")
            .store;
    let (t, tmp) = (tag(), tempfile::tempdir().unwrap());
    let bytes = unique_bytes(&demo, &t);
    let a = sha_hex(&bytes);
    let r = format!("{t}n:echo");
    let node1 = exec_over(b.store.clone(), &cfg_in(tmp.path()));
    node1.deploy(&r, &bytes, opts()).expect("node 1 deploys");
    let node2 = WasmtimeExecutor::new_with_compile_cache(node2_store, None).expect("node 2");
    assert!(call(&node2, &r).contains("hi"), "node 2 serves it: a first use");
    let loads = probe::load_stats(&node2);
    assert_eq!(loads.first_loads, 1, "node 2's first call is its one first load");

    node1.remove(&r).expect("deployed").expect("removed");
    node2.reload_route(&r);
    assert!(!probe::contains(&node2, &a) && probe::is_ghost(&node2, &a), "node 2's resync drops the sha with a ghost");
    node1.deploy(&r, &bytes, opts()).expect("node 1 redeploys the same bytes");
    node2.reload_route(&r);
    assert!(call(&node2, &r).contains("hi"), "node 2 serves it again");
    let after = probe::load_stats(&node2);
    assert_eq!(after.first_loads, 1, "the second load is not a first use: its sha has a ghost");
    assert_eq!(after.reload_compiles, 1, "it is a reload compile (node 2's disk cache is off)");
}

// ------------------------------------------------------------------------------------------ the reset

#[test]
fn w7_a_reset_leaves_no_unpinned_entry_and_no_ghost() {
    let Some((demo, wc)) = examples() else { return };
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cfg_in(tmp.path());
    let sizing = exec_over(Arc::new(MemStore::new()), &cfg);
    let bound = charge_of(&sizing, &demo).max(charge_of(&sizing, &wc)) + 1;
    let e = WasmtimeExecutor::new_with_loaded_bound(Arc::new(MemStore::new()), Some(cfg), bound).unwrap();
    let (a, b) = (sha_hex(&demo), sha_hex(&wc));
    e.deploy("w7a:echo", &demo, opts()).expect("deploy a");
    e.deploy("w7b:echo", &wc, opts()).expect("deploy b evicts a");
    assert!(probe::is_ghost(&e, &a), "the setup leaves a ghost");
    assert!(probe::contains(&e, &b) && probe::retained_bytes(&e) > 0, "and one charged entry");
    e.reset().expect("reset");
    assert!(!probe::contains(&e, &b), "a reset drops every unpinned entry");
    assert_eq!(probe::retained_bytes(&e), 0, "retained bytes are the pinned bytes, and none are pinned");
    assert_eq!(probe::ghost_count(&e), 0, "no ghost remains");
}

// ------------------------------------------------------------------------------------------ the real runners

fn runner(rel: &str, class: Artifact) -> Option<Vec<u8>> {
    let b = repo_file(rel);
    if b.is_none() {
        missing(class, rel);
    }
    b
}

/// A byte-distinct runner: a valid trailing custom section changes the sha and nothing else.
fn distinct(wasm: &[u8]) -> Vec<u8> {
    let mut d = wasm.to_vec();
    d.extend_from_slice(&[0x00, 0x02, 0x01, b'x']);
    d
}

fn runner_pins(media_type: &str, wasm: &[u8]) {
    let tmp = tempfile::tempdir().unwrap();
    let e = exec_over(Arc::new(MemStore::new()), &cfg_in(tmp.path()));
    let sha = e.register_script_runtime(media_type, wasm).expect("register");
    assert!(probe::is_pinned(&e, &sha), "{media_type}: registration pins the runner");
    assert!(probe::pinned_bytes(&e) > 0, "{media_type}: a pin is reported in pinned bytes");
    assert_eq!(probe::retained_bytes(&e), 0, "{media_type}: a pin is not counted in the bound");

    e.reset().expect("reset");
    assert!(probe::is_pinned(&e, &sha), "{media_type}: a reset keeps the pin");

    // A byte-distinct re-registration unpins the old sha: dropped, with a ghost.
    let pinned_before = probe::pinned_bytes(&e);
    let other = e.register_script_runtime(media_type, &distinct(wasm)).expect("re-register");
    assert_ne!(other, sha);
    assert!(probe::is_pinned(&e, &other), "{media_type}: the new runner is pinned");
    assert!(
        !probe::is_pinned(&e, &sha) && !probe::contains(&e, &sha),
        "{media_type}: the old sha is unpinned and dropped"
    );
    assert!(probe::is_ghost(&e, &sha), "{media_type}: dropped with a ghost");
    assert!(probe::pinned_bytes(&e) <= pinned_before + 1, "{media_type}: only one runner is pinned for the language");

    // Withdrawing the language unpins the runner too.
    e.withdraw_script_runtime(media_type);
    assert!(
        !probe::is_pinned(&e, &other) && !probe::contains(&e, &other),
        "{media_type}: withdraw drops the pinned runner"
    );
    assert!(probe::is_ghost(&e, &other), "{media_type}: with a ghost");
    assert_eq!(probe::pinned_bytes(&e), 0, "{media_type}: nothing stays pinned");
}

#[test]
fn u2_the_js_runner_is_pinned_by_registration_and_unpinned_by_re_registration_and_withdraw() {
    let Some(wasm) = runner("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm", Artifact::Js) else {
        return;
    };
    runner_pins("text/javascript", &wasm);
}

#[test]
fn u2_the_python_runner_is_pinned_by_registration_and_unpinned_by_re_registration_and_withdraw() {
    let Some(wasm) = runner("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm", Artifact::Py) else {
        return;
    };
    runner_pins("text/x-python", &wasm);
}
