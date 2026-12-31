//! The loaded-component cache seen from outside (ADR-0168): what a reload costs and where it queues (D6), and
//! whose account a load is charged to (D4).
//!
//! Every cell that needs a cold sha deploys through one executor and runs on a second one rehydrated over the
//! same store: in-process a deploy warms its entry and an eviction leaves a ghost, so only the second executor
//! has a sha with neither (a first use). The reload cells run the real compile child behind a stub that records
//! each spawn (`COUNT`) and the request it was sent (`in.<n>`), so the order the scheduler served compiles in is
//! visible from outside.
//!
//! The cache is read through `loaded_cache_tests::probe`, the one seam to adapt over the executor's stats accessor.
//!
//! Run with `cargo test -p restactd --lib loaded_reload`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::compile_cache::sched::Scheduler;
use crate::compile_cache::CompileCacheConfig;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::store::{sha256_hex, MemStore, Store};
use crate::tests::compile_deploy_tests::{call, deploy_at, read_lines, until, wat_unique, Reply};
use crate::tests::compile_lazy_tests::stub_exe;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::tests::tree_deadline_tests::chain_component;
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::loaded_cache_tests::{charge_of, probe};
use crate::wasm_exec::{DeployOptions, Limits, WasmtimeExecutor};

const CPU_SECONDS: u32 = 4;
/// The stub child's CPU limit; its wall backstop (2 * cpu + 1) must outlast the longest park a cell holds it in.
const CHILD_CPU_SECONDS: u32 = 5;
const BUSY: &str = "the host is busy compiling; retry later";

// ------------------------------------------------------------------------------------------ rig

fn opts(deployed_by: Option<&str>) -> DeployOptions {
    DeployOptions {
        limits: Limits { wall_clock_ms: 60_000, ..Limits::default() },
        grant_data: true,
        deployed_by: deployed_by.map(str::to_string),
        ..wait_opts()
    }
}

fn route(tag: &str) -> String {
    format!("lr{}{tag}:run", uniq("v").replace('-', ""))
}

fn cache_cfg(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc").to_string_lossy().into_owned();
    CompileCacheConfig::resolve(move |k| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone()))
        .expect("not fatal")
        .expect("a fresh root enables the cache")
}

/// Deploy `verbs` through a throwaway executor, so a later one over `store` finds them stored and cold.
fn seed(store: &Arc<dyn Store>, cache: Option<&CompileCacheConfig>, verbs: &[(&str, &[u8], Option<&str>)]) {
    let e = WasmtimeExecutor::new_with_compile_cache(store.clone(), cache.cloned()).expect("seed executor");
    for (r, bytes, by) in verbs {
        e.deploy(r, bytes, opts(*by)).unwrap_or_else(|err| panic!("seed deploy {r}: {err:?}"));
    }
}

/// A bound that holds one of these (equal-sized) components and never two.
fn bound_for_one(bytes: &[u8]) -> u64 {
    let sizing = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), None).expect("sizing executor");
    charge_of(&sizing, bytes) + 1
}

fn has(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A host just restarted over a store, compiling in the stub child behind a one-slot scheduler.
struct Cold {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    dir: tempfile::TempDir,
    sched: Arc<Scheduler>,
}

fn cold(store: Arc<dyn Store>, cache: Option<CompileCacheConfig>, bound: u64, fuel_cap: Option<u64>) -> Cold {
    let dir = tempfile::tempdir().unwrap();
    let mut exec = WasmtimeExecutor::new_with_loaded_bound(store, cache, bound).expect("executor");
    let child = ChildConfig::new(stub_exe(dir.path()))
        .memory_mb(128)
        .cpu_seconds(CHILD_CPU_SECONDS)
        .deadline(Duration::from_secs(120));
    exec.set_compile_mode(CompileMode::Child(child));
    let sched = Scheduler::new(1, CPU_SECONDS);
    exec.set_compile_scheduler(sched.clone());
    if let Some(cap) = fuel_cap {
        exec.set_quotas(Some(cap), None);
    }
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(256));
    Cold { st: Arc::new(st), exec, dir, sched }
}

impl Cold {
    fn spawned(&self) -> usize {
        read_lines(&self.dir.path().join("COUNT"))
    }

    fn flag(&self, name: &str) {
        std::fs::write(self.dir.path().join(name), "").unwrap();
    }

    /// The request the n-th child was sent. The stub records its pid only after reading the whole request, so
    /// wait for that (bounded) rather than read a file still being written.
    fn request(&self, n: usize) -> Vec<u8> {
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while read_lines(&self.dir.path().join("PIDS")) < n && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::read(self.dir.path().join(format!("in.{n}"))).unwrap_or_default()
    }

    /// The first child number in `from..=to` that was sent `bytes`.
    fn child_with(&self, bytes: &[u8], from: usize, to: usize) -> Option<usize> {
        (from..=to).find(|n| has(&self.request(*n), bytes))
    }

    async fn call_as(&self, who: &str, r: &str, deadline: Duration) -> Reply {
        call(&self.st, who, "POST", &format!("/act/{r}"), "application/octet-stream", Vec::new(), Some(deadline)).await
    }

    fn start_call(&self, who: &str, r: &str, deadline: Duration) -> tokio::task::JoinHandle<Reply> {
        let (st, who, r) = (self.st.clone(), who.to_string(), r.to_string());
        tokio::spawn(async move {
            call(&st, &who, "POST", &format!("/act/{r}"), "application/octet-stream", Vec::new(), Some(deadline)).await
        })
    }

    fn start_deploy(&self, who: &str, r: &str, bytes: Vec<u8>, deadline: Duration) -> tokio::task::JoinHandle<Reply> {
        let (st, who, r) = (self.st.clone(), who.to_string(), r.to_string());
        tokio::spawn(async move { deploy_at(&st, &who, &r, &bytes, Some(deadline)).await })
    }

    fn exceeded(&self, who: &str) -> bool {
        self.st.exec.quota_exceeded(who).is_some()
    }
}

fn ok(r: &Reply) -> bool {
    r.status.is_success()
}

// ------------------------------------------------------------------------------------------ a reload from disk

/// A reload from the disk cache opens the entry: no compile, no slot, however busy the compile slot is.
async fn w3_a_reload_from_disk_compiles_nothing_and_takes_no_slot() {
    let (a1, a2) = (wat_unique(301), wat_unique(302));
    let (ra1, ra2) = (route("a1"), route("a2"));
    let home = tempfile::tempdir().unwrap();
    let cfg = cache_cfg(home.path());
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    seed(&store, Some(&cfg), &[(&ra1, &a1, None), (&ra2, &a2, None)]);
    let h = cold(store, Some(cfg), bound_for_one(&a1), None);

    // Two verbs, room for one: the second first use evicts the first, which leaves a ghost.
    for r in [&ra1, &ra2] {
        let reply = h.call_as("alice", r, Duration::from_secs(30)).await;
        assert!(ok(&reply), "first use of {r}: {} {}", reply.status, reply.text);
    }
    assert!(probe::is_ghost(&h.exec, &sha256_hex(&a1)), "setup: the first verb was evicted and left a ghost");
    assert_eq!(h.spawned(), 0, "setup: the disk cache served both first uses");

    let (before, loads_before) = (h.exec.compile_cache_stats(), probe::load_stats(&h.exec));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let reply = h.call_as("alice", &ra1, Duration::from_secs(5)).await;
    assert!(
        ok(&reply),
        "a reload from disk needs no slot, so a held slot cannot stop it: {} {}",
        reply.status,
        reply.text
    );
    drop(slot);

    let (after, loads_after) = (h.exec.compile_cache_stats(), probe::load_stats(&h.exec));
    assert_eq!((after.hits, after.misses), (before.hits + 1, before.misses), "one more disk hit and no miss");
    assert_eq!(h.spawned(), 0, "the reload compiled nothing");
    assert_eq!(loads_after.reload_opens, loads_before.reload_opens + 1, "the stats count one reload open");
    assert_eq!(loads_after.reload_compiles, loads_before.reload_compiles, "and no reload compile");
}

/// Concurrent reloads of one evicted sha open its disk entry once: the open stays single-flighted (ADR-0168 D6).
async fn w3_concurrent_reloads_of_an_evicted_sha_open_the_disk_entry_once() {
    let (a1, a2) = (wat_unique(321), wat_unique(322));
    let (ra1, ra2) = (route("a1"), route("a2"));
    let home = tempfile::tempdir().unwrap();
    let cfg = cache_cfg(home.path());
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    seed(&store, Some(&cfg), &[(&ra1, &a1, None), (&ra2, &a2, None)]);
    let h = cold(store, Some(cfg), bound_for_one(&a1), None);
    for r in [&ra1, &ra2] {
        let reply = h.call_as("alice", r, Duration::from_secs(30)).await;
        assert!(ok(&reply), "first use of {r}: {} {}", reply.status, reply.text);
    }
    assert!(probe::is_ghost(&h.exec, &sha256_hex(&a1)), "setup: the first verb was evicted and left a ghost");

    let (before, loads_before) = (h.exec.compile_cache_stats(), probe::load_stats(&h.exec));
    let calls: Vec<_> = (0..8).map(|i| h.start_call(&format!("u{i}"), &ra1, Duration::from_secs(30))).collect();
    for c in calls {
        let r = c.await.unwrap();
        assert!(ok(&r), "a concurrent reload is served: {} {}", r.status, r.text);
    }
    let (after, loads_after) = (h.exec.compile_cache_stats(), probe::load_stats(&h.exec));
    assert_eq!(after.hits, before.hits + 1, "the disk entry was opened once for all eight callers");
    assert_eq!(loads_after.reload_opens, loads_before.reload_opens + 1, "one reload open is counted");
    assert_eq!(h.spawned(), 0, "nothing compiled");
}

// ------------------------------------------------------------------------------------------ a reload compile's ring turn

/// The compile cells' fixture: key A's two verbs (the second evicts the first, so the first's next load is a
/// reload), key C's verb never loaded on this host, and the bytes B will deploy. The disk cache is off.
struct Reload {
    h: Cold,
    ra1: String,
    rc: String,
    a1: Vec<u8>,
    b: Vec<u8>,
    c: Vec<u8>,
    n0: usize,
}

async fn reload_fixture(seed_base: usize) -> Reload {
    let (a1, a2, c, b) =
        (wat_unique(seed_base), wat_unique(seed_base + 1), wat_unique(seed_base + 2), wat_unique(seed_base + 3));
    let (ra1, ra2, rc) = (route("a1"), route("a2"), route("c"));
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    seed(&store, None, &[(&ra1, &a1, None), (&ra2, &a2, None), (&rc, &c, None)]);
    // Below a deploy's flat charge (50M): a compile charged to a quota would exceed it.
    let h = cold(store, None, bound_for_one(&a1), Some(49_000_000));
    for r in [&ra1, &ra2] {
        let reply = h.call_as("alice", r, Duration::from_secs(60)).await;
        assert!(ok(&reply), "setup: first use of {r}: {} {}", reply.status, reply.text);
    }
    let a1_sha = sha256_hex(&a1);
    assert!(probe::is_ghost(&h.exec, &a1_sha), "setup: a1 was evicted, so its next load is a reload");
    let n0 = h.spawned();
    assert_eq!(n0, 2, "setup: both first uses compiled in the child");
    Reload { h, ra1, rc, a1, b, c, n0 }
}

/// With the slot held, B's deploy queues, then A's reload, then C's first use. The slot frees: C goes first
/// (a first use is served ahead of the ring), then B (the ring said B was next), then A's reload.
async fn w4_a_reload_compile_takes_a_ring_turn_behind_a_queued_deploy_and_a_first_use_goes_ahead() {
    let Reload { h, ra1, rc, a1, b, c, n0 } = reload_fixture(401).await;
    let loads = probe::load_stats(&h.exec);
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");

    let deploy_b = h.start_deploy("bob", &route("b"), b.clone(), Duration::from_secs(60));
    until("B's deploy queues in the ring", Duration::from_secs(5), || h.sched.waiting() == 1).await;
    let reload_a = h.start_call("alice", &ra1, Duration::from_secs(60));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let first_use_c = h.start_call("carol", &rc, Duration::from_secs(60));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.spawned(), n0, "nothing compiles while the slot is held");
    drop(slot);

    for (what, r) in [
        ("B's deploy", deploy_b.await.unwrap()),
        ("A's reload", reload_a.await.unwrap()),
        ("C's first use", first_use_c.await.unwrap()),
    ] {
        assert!(r.status.is_success(), "{what}: {} {}", r.status, r.text);
    }
    assert_eq!(h.spawned(), n0 + 3, "three compiles ran after the slot freed");
    let order = |bytes: &[u8]| h.child_with(bytes, n0 + 1, n0 + 3);
    assert_eq!(order(&c), Some(n0 + 1), "C's first use is served ahead of every queued compile");
    assert_eq!(order(&b), Some(n0 + 2), "B's deploy, ahead of A's reload in the ring, takes the next turn");
    assert_eq!(order(&a1), Some(n0 + 3), "A's reload compiles last: it takes a ring turn, not the priority class");

    let after = probe::load_stats(&h.exec);
    assert_eq!(after.first_loads, loads.first_loads + 1, "C's load is one first load");
    assert_eq!(after.priority_compiles, loads.priority_compiles + 1, "compiled in the priority class");
    assert_eq!(after.reload_compiles, loads.reload_compiles + 1, "A's load is one reload compile");
    assert!(!h.exceeded("alice") && !h.exceeded("carol"), "a load is charged to no quota");
}

/// The ring wait follows the wait rule: A's reload, behind B's deploy, runs out of time and answers the busy 503.
async fn w4_a_reload_that_waits_behind_a_queued_deploy_past_its_wait_answers_busy() {
    let Reload { h, ra1, a1, b, n0, .. } = reload_fixture(411).await;
    h.flag(&format!("gate.{}", n0 + 1));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");

    let deploy_b = h.start_deploy("bob", &route("b"), b.clone(), Duration::from_secs(60));
    until("B's deploy queues in the ring", Duration::from_secs(5), || h.sched.waiting() == 1).await;
    // A wait of 2.5 seconds: half of the 5 second deadline.
    let reload_a = h.start_call("alice", &ra1, Duration::from_secs(CPU_SECONDS as u64 + 1));
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(slot);

    until("a compile child spawns", Duration::from_secs(5), || h.spawned() > n0).await;
    let next = h.request(n0 + 1);
    let r = reload_a.await.unwrap();
    // Released before any assertion, so a failure leaves no parked child behind.
    h.flag(&format!("go.{}", n0 + 1));
    let b_reply = deploy_b.await.unwrap();
    assert!(has(&next, &b), "the slot went to B's deploy, which the ring had ahead of A's reload");
    assert!(!has(&next, &a1), "not to A's reload");
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{} {}", r.status, r.text);
    assert_eq!(r.headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "{:?}", r.headers);
    assert!(r.text.contains(BUSY), "the existing busy detail: {}", r.text);
    assert_eq!(h.spawned(), n0 + 1, "A's reload never compiled");
    assert!(ok(&b_reply), "{} {}", b_reply.status, b_reply.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w3_a_reload_compile_waits_cases() {
    crate::tests::test_support::run_async_cases!(
        w3_a_reload_from_disk_compiles_nothing_and_takes_no_slot,
        w4_a_reload_compile_takes_a_ring_turn_behind_a_queued_deploy_and_a_first_use_goes_ahead,
        w4_a_reload_that_waits_behind_a_queued_deploy_past_its_wait_answers_busy,
    );
}

// ------------------------------------------------------------------------------------------ a key cycling its verbs

/// Key A's three verbs, room for one, called in a loop from four tasks: every call after the first round is a
/// reload that must compile (the disk cache is off). Key V's verb and the bytes B deploys are cold or new.
const STORM_VERBS: usize = 8;

struct Storm {
    h: Cold,
    stop: Arc<AtomicBool>,
    loops: Vec<tokio::task::JoinHandle<()>>,
    rv: String,
    v: Vec<u8>,
    b: Vec<u8>,
}

async fn storm(seed_base: usize) -> Storm {
    let verbs: Vec<(String, Vec<u8>)> =
        (0..STORM_VERBS).map(|i| (route(&format!("a{i}")), wat_unique(seed_base + i))).collect();
    let (rv, v, b) = (route("v"), wat_unique(seed_base + STORM_VERBS), wat_unique(seed_base + STORM_VERBS + 1));
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let mut all: Vec<(&str, &[u8], Option<&str>)> =
        verbs.iter().map(|(r, bytes)| (r.as_str(), bytes.as_slice(), None)).collect();
    all.push((&rv, &v, None));
    seed(&store, None, &all);
    let h = cold(store, None, bound_for_one(&verbs[0].1), None);
    for (r, _) in &verbs {
        let reply = h.call_as("alice", r, Duration::from_secs(60)).await;
        assert!(ok(&reply), "setup: first use of {r}: {} {}", reply.status, reply.text);
    }
    assert_eq!(h.spawned(), STORM_VERBS, "setup: A's first uses compiled");
    assert!(
        probe::is_ghost(&h.exec, &sha256_hex(&verbs[0].1)),
        "setup: the bound keeps one of A's verbs, so the others reload"
    );
    let stop = Arc::new(AtomicBool::new(false));
    // Each task starts at its own verb, so the reloads in flight are of distinct shas (one flight per sha).
    let loops = (0..STORM_VERBS)
        .map(|i| {
            let (st, stop, mut routes) =
                (h.st.clone(), stop.clone(), verbs.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>());
            routes.rotate_left(i);
            tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    for r in &routes {
                        call(
                            &st,
                            "alice",
                            "POST",
                            &format!("/act/{r}"),
                            "application/octet-stream",
                            Vec::new(),
                            Some(Duration::from_secs(60)),
                        )
                        .await;
                    }
                }
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    Storm { h, stop, loops, rv, v, b }
}

impl Storm {
    async fn end(self) -> Cold {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.loops {
            t.await.unwrap();
        }
        self.h
    }
}

async fn w5_a_key_cycling_its_verbs_does_not_starve_another_keys_deploy() {
    let s = storm(501).await;
    assert!(s.h.spawned() > 3, "the storm is running: A's reloads compile in the child");
    // Holding the one slot freezes A's compiles, so the count read once B is queued is exact.
    let slot = s.h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let deploy = s.h.start_deploy("bob", &route("b"), s.b.clone(), Duration::from_secs(12));
    nap(500).await;
    let n = s.h.spawned();
    drop(slot);
    let outcome = tokio::time::timeout(Duration::from_secs(10), deploy).await;
    let (b, h_) = (s.b.clone(), s.h.exec.clone());
    let cold_host = s.end().await;
    let reply = outcome.expect("B's deploy was starved: A's reloads held the compile slot for ten seconds").unwrap();
    assert!(ok(&reply), "{} {}", reply.status, reply.text);
    let total = cold_host.spawned();
    let j = cold_host.child_with(&b, n + 1, total).expect("B's deploy compiled in a child");
    assert!(j <= n + 2, "B's deploy ran within one of A's turns: {} compiles of A's ran ahead of it", j - n - 1);
    let _ = h_;
}

async fn w5_a_first_call_of_its_own_verb_is_served_ahead_of_another_keys_reloads() {
    let s = storm(521).await;
    let n = s.h.spawned();
    let loads = probe::load_stats(&s.h.exec);
    let first = s.h.call_as("vera", &s.rv, Duration::from_secs(20)).await;
    let (v, exec) = (s.v.clone(), s.h.exec.clone());
    let after = probe::load_stats(&exec);
    let h = s.end().await;
    assert!(ok(&first), "{} {}", first.status, first.text);
    let j = h.child_with(&v, n + 1, h.spawned()).expect("V's first use compiled in a child");
    assert!(
        j <= n + 2,
        "V's first use went ahead of A's queued reloads: {} compiles of A's ran ahead of it",
        j - n - 1
    );
    assert_eq!(after.first_loads, loads.first_loads + 1, "V's load is one first load");
    assert_eq!(after.priority_compiles, loads.priority_compiles + 1, "compiled in the priority class");
}

// ------------------------------------------------------------------------------------------ whose account a load is charged to

/// An in-process host with the disk cache off, over a store whose verbs were deployed by another executor.
fn world(store: Arc<dyn Store>, auth: bool) -> (Arc<AppState>, Arc<WasmtimeExecutor>) {
    let exec = Arc::new(WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("executor"));
    let st = crate::tests::http_tests::mk_state(exec.clone(), auth.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    (Arc::new(st), exec)
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: Default::default(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

async fn req(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    who: Option<&str>,
    ct: &str,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ct);
    if let Some(w) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {}", token(w)));
    }
    let resp =
        crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(body)).unwrap()).await.expect("response");
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&text).into_owned())
}

/// `sha`'s entry is charged to `want`.
fn charged_to(e: &WasmtimeExecutor, sha: &str, want: &str, what: &str) {
    assert!(
        probe::contains(e, sha),
        "{what}: the sha was never loaded, so the setup did not reach the load under test"
    );
    assert_eq!(probe::key_of(e, sha).as_deref(), Some(want), "{what}");
}

fn w8_a_deploy_charges_the_deployers_key() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let e = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
    let bytes = wat_unique(801);
    e.deploy(&route("d"), &bytes, opts(Some("alice"))).expect("deploy");
    charged_to(&e, &sha256_hex(&bytes), "principal:alice", "a deploy by alice");
}

/// On an open host every caller is the one anonymous key; the deploy must not fall to the host's own key.
async fn w8_an_anonymous_deploy_on_an_open_host_charges_the_anonymous_key() {
    let (st, exec) = world(Arc::new(MemStore::new()), false);
    let bytes = wat_unique(802);
    let (status, text) = req(
        &st,
        "POST",
        &format!("/act/modules?verb={}&kind=action&wall_ms=30000", route("anon")),
        None,
        "application/wasm",
        bytes.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    charged_to(&exec, &sha256_hex(&bytes), "anonymous", "an anonymous deploy on an open host");
}

/// A rollback and a policy write re-run the stored code's load: on an open host each charges the anonymous key.
async fn w8_an_anonymous_rollback_and_policy_write_charge_the_anonymous_key() {
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    let (old, live, pol) = (wat_unique(806), wat_unique(807), wat_unique(808));
    let (rb, pr) = (route("rb"), route("pol"));
    seeder.deploy(&rb, &old, opts(Some("bob"))).expect("deploy v1");
    seeder.deploy(&rb, &live, opts(Some("bob"))).expect("deploy v2");
    seeder.deploy(&pr, &pol, opts(Some("bob"))).expect("deploy the policy verb");
    let (st, exec) = world(store, false);
    let body = format!(r#"{{"sha256":"{}"}}"#, sha256_hex(&old)).into_bytes();
    let (status, text) = req(&st, "POST", &format!("/act/{rb}/rollback"), None, "application/json", body).await;
    assert!(status.is_success(), "{status} {text}");
    charged_to(&exec, &sha256_hex(&old), "anonymous", "an anonymous rollback on an open host");
    let (status, text) =
        req(&st, "PUT", &format!("/act/{pr}/policy"), None, "application/json", br#"{"execute":["public"]}"#.to_vec())
            .await;
    assert!(status.is_success(), "{status} {text}");
    charged_to(&exec, &sha256_hex(&pol), "anonymous", "an anonymous policy write on an open host");
}

/// A deploy by a named caller still charges that caller over the same HTTP path (the control for the case above).
async fn w8_a_deploy_by_a_named_caller_over_http_charges_that_caller() {
    let (st, exec) = world(Arc::new(MemStore::new()), true);
    let bytes = wat_unique(803);
    let (status, text) = req(
        &st,
        "POST",
        &format!("/act/modules?verb={}&kind=action&wall_ms=30000", route("named")),
        Some("alice"),
        "application/wasm",
        bytes.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    charged_to(&exec, &sha256_hex(&bytes), "principal:alice", "a deploy by alice over HTTP");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w8_an_anonymous_rollback_deploy_cases() {
    crate::tests::test_support::run_async_cases!(
        w8_an_anonymous_deploy_on_an_open_host_charges_the_anonymous_key,
        w8_an_anonymous_rollback_and_policy_write_charge_the_anonymous_key,
        w8_a_deploy_by_a_named_caller_over_http_charges_that_caller,
    );
}

/// The root caller pays for the first call, also for a composed callee another principal deployed.
fn w8_a_first_call_charges_the_root_caller_also_for_a_composed_callee() {
    let (callee_route, root_route) = (route("callee"), route("root"));
    let (callee, root) = (chain_component(0, 1, None, false), chain_component(0, 1, Some(&callee_route), false));
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    seeder.deploy(&callee_route, &callee, opts(Some("bob"))).expect("deploy callee");
    seeder
        .deploy(
            &root_route,
            &root,
            DeployOptions { grant_compose: true, allowed_calls: [callee_route.clone()].into(), ..opts(Some("alice")) },
        )
        .expect("deploy root");

    let e = WasmtimeExecutor::new_with_compile_cache(store, None).unwrap();
    assert!(
        !probe::contains(&e, &sha256_hex(&root)) && !probe::contains(&e, &sha256_hex(&callee)),
        "setup: both shas are cold here"
    );
    e.invoke(&root_route, None, &principal("carol"), Vec::new()).expect("carol calls the root");
    charged_to(&e, &sha256_hex(&root), "principal:carol", "the root verb");
    charged_to(&e, &sha256_hex(&callee), "principal:carol", "the callee bob deployed");
}

/// A hit by another key leaves the entry where it is.
fn w8_a_hit_by_another_key_leaves_the_key_unchanged() {
    let bytes = wat_unique(805);
    let r = route("hit");
    let e = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), None).unwrap();
    e.deploy(&r, &bytes, opts(Some("bob"))).expect("deploy");
    e.invoke(&r, None, &principal("carol"), Vec::new()).expect("carol's call is a hit");
    charged_to(&e, &sha256_hex(&bytes), "principal:bob", "an entry bob loaded, hit by carol");
}

#[test]
fn w8_a_deploy_first_another_cases() {
    crate::tests::test_support::run_cases!(
        w8_a_deploy_charges_the_deployers_key,
        w8_a_first_call_charges_the_root_caller_also_for_a_composed_callee,
        w8_a_hit_by_another_key_leaves_the_key_unchanged,
    );
}

/// Two hooks per event, because the first write to an object is its create: whichever the host fires is the one
/// that must be charged, and at least one must fire.
fn hook_shas(seeder: &WasmtimeExecutor, root: &str, kinds: &[&str], base: usize) -> Vec<String> {
    kinds
        .iter()
        .enumerate()
        .map(|(i, kind)| {
            let bytes = wat_unique(base + i);
            seeder.deploy(&format!("{root}:{kind}"), &bytes, opts(Some("bob"))).expect("deploy the hook as bob");
            sha256_hex(&bytes)
        })
        .collect()
}

fn hooks_charged_to(e: &WasmtimeExecutor, shas: &[String], want: &str, what: &str) {
    let fired: Vec<&String> = shas.iter().filter(|s| probe::contains(e, s)).collect();
    assert!(!fired.is_empty(), "{what}: no hook ran, so the setup did not reach the load under test");
    for s in fired {
        assert_eq!(probe::key_of(e, s).as_deref(), Some(want), "{what}");
    }
}

fn root_tag() -> String {
    format!("lw{}", uniq("o").replace('-', ""))
}

/// A data-plane write that fires a hook another principal registered charges the writer, never the registrant.
async fn w8_a_put_firing_a_hook_registered_by_someone_else_charges_the_writer() {
    let root = root_tag();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    let shas = hook_shas(&seeder, &root, &["onCreate", "onChange"], 810);
    let (st, exec) = world(store, true);
    for n in 0..2 {
        // bob's hook runs only on an object bob may read.
        let (status, text) = req(
            &st,
            "PUT",
            &format!("/act/{root}/o1"),
            Some("carol"),
            "application/json",
            format!(r#"{{"n":{n},"$policy":{{"read":["public"]}}}}"#).into_bytes(),
        )
        .await;
        assert!(status.is_success(), "carol's PUT {n}: {status} {text}");
    }
    hooks_charged_to(&exec, &shas, "principal:carol", "the hook bob registered, fired by carol's PUT");
}

/// The same for a DELETE and its `onDelete` hook (a separate call site).
async fn w8_a_delete_firing_a_hook_registered_by_someone_else_charges_the_deleter() {
    let root = root_tag();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    let shas = hook_shas(&seeder, &root, &["onDelete"], 820);
    let (st, exec) = world(store, true);
    let (status, text) = req(
        &st,
        "PUT",
        &format!("/act/{root}/o1"),
        Some("carol"),
        "application/json",
        br#"{"n":1,"$policy":{"read":["public"]}}"#.to_vec(),
    )
    .await;
    assert!(status.is_success(), "carol's PUT: {status} {text}");
    assert!(!probe::contains(&exec, &shas[0]), "setup: the onDelete hook has not run before the DELETE");
    let (status, text) =
        req(&st, "DELETE", &format!("/act/{root}/o1"), Some("carol"), "application/json", Vec::new()).await;
    assert!(status.is_success(), "carol's DELETE: {status} {text}");
    hooks_charged_to(&exec, &shas, "principal:carol", "the onDelete hook bob registered, fired by carol's DELETE");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w8_a_firing_delete_cases() {
    crate::tests::test_support::run_async_cases!(
        w8_a_put_firing_a_hook_registered_by_someone_else_charges_the_writer,
        w8_a_delete_firing_a_hook_registered_by_someone_else_charges_the_deleter,
    );
}

/// A capability write inside a verb that fires a hook charges the tree's root caller.
async fn w8_a_capability_write_firing_a_hook_charges_the_root_caller() {
    let root = root_tag();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    // The verb binds to the object `<root>` and writes a property on it.
    let verb = chain_component(0, 1, None, true);
    seeder.deploy(&format!("{root}:run"), &verb, opts(Some("alice"))).expect("deploy the writing verb as alice");
    let shas = hook_shas(&seeder, &root, &["onCreate", "onChange"], 830);
    // The verb creates its object under carol; planted so that bob, the hook's registrant, reads it.
    let open = r#"{"read":["public"],"write":["public"]}"#;
    store.put_attrs(&root, &[("$policy".to_string(), serde_json::json!(open))].into()).expect("plant the policy");
    let (st, exec) = world(store, true);
    let (status, text) =
        req(&st, "POST", &format!("/act/{root}:run"), Some("carol"), "application/octet-stream", Vec::new()).await;
    assert!(status.is_success(), "carol's call: {status} {text}");
    charged_to(&exec, &sha256_hex(&verb), "principal:carol", "the writing verb");
    hooks_charged_to(&exec, &shas, "principal:carol", "the hook bob registered, fired by the verb's write under carol");
}

/// A schedule has no request: its call charges the principal who registered it.
async fn w8_a_schedules_call_charges_its_registrant() {
    let target = route("tick");
    let bytes = wat_unique(840);
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).unwrap();
    // Owned and written by alice: a firing runs only code its owner wrote (ADR-0196).
    let mut owned = opts(Some("alice"));
    owned.policy = crate::policy::Policy::default_for("alice");
    seeder.deploy(&target, &bytes, owned).expect("deploy the target as alice");
    let (st, exec) = world(store, true);
    let body = format!(r#"{{"target":"{target}","intervalSeconds":10}}"#).into_bytes();
    let (status, text) = req(&st, "POST", "/act/schedules", Some("carol"), "application/json", body).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    assert!(!probe::contains(&exec, &sha256_hex(&bytes)), "setup: nothing has fired yet");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(crate::registrations::fire_due_schedules(&st, now + 3600).await, 1, "the sweep fires the one schedule");
    let sha = sha256_hex(&bytes);
    until("the schedule's firing loads its target", Duration::from_secs(10), || probe::contains(&exec, &sha)).await;
    charged_to(&exec, &sha, "principal:carol", "a schedule carol registered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn w8_a_capability_schedules_cases() {
    crate::tests::test_support::run_async_cases!(
        w8_a_capability_write_firing_a_hook_charges_the_root_caller,
        w8_a_schedules_call_charges_its_registrant,
    );
}

/// Seeded content is host-initiated work: the host key, which is not a subject.
fn w8_seeded_examples_charge_the_host_key() {
    let demo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("examples/demo/target/wasm32-wasip1/release/demo.wasm");
    let Ok(bytes) = std::fs::read(&demo) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "demo.wasm");
        return;
    };
    let (st, exec) = world(Arc::new(MemStore::new()), false);
    crate::tests::test_support::seed_bundles(&st, &["examples"]);
    charged_to(&exec, &sha256_hex(&bytes), "host", "the seeded demo verbs");
}

// ------------------------------------------------------------------------------------------ one compile shared by several keys

/// The shared-compile fixture: `count` verbs key `alice` loads first (each evicts the one before, so all but the last are ghosts
/// and their next load is a reload that must compile, the disk cache being off), plus one pad verb that stays loaded.
struct Shared {
    h: Cold,
    r: Vec<String>,
    b: Vec<Vec<u8>>,
    n0: usize,
}

async fn shared_fixture(seed_base: usize, count: usize) -> Shared {
    shared_fixture_over(Arc::new(MemStore::new()), seed_base, count).await
}

/// [`shared_fixture`] over a store the cell watches or breaks.
async fn shared_fixture_over(store: Arc<dyn Store>, seed_base: usize, count: usize) -> Shared {
    let b: Vec<Vec<u8>> = (0..=count).map(|i| wat_unique(seed_base + i)).collect();
    let r: Vec<String> = (0..=count).map(|i| route(&format!("w{i}"))).collect();
    let all: Vec<(&str, &[u8], Option<&str>)> =
        r.iter().zip(&b).map(|(r, b)| (r.as_str(), b.as_slice(), None)).collect();
    seed(&store, None, &all);
    let h = cold(store, None, bound_for_one(&b[0]), None);
    for route in &r {
        let reply = h.call_as("alice", route, Duration::from_secs(60)).await;
        assert!(ok(&reply), "setup: first use of {route}: {} {}", reply.status, reply.text);
    }
    for (i, bytes) in b.iter().enumerate().take(count) {
        assert!(
            probe::is_ghost(&h.exec, &sha256_hex(bytes)),
            "setup: verb {i} was evicted, so its next load is a reload"
        );
    }
    let n0 = h.spawned();
    assert_eq!(n0, count + 1, "setup: every first use compiled in the child");
    Shared { h, r, b, n0 }
}

impl Cold {
    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }
}

async fn nap(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// A call's reply, failing the cell (not hanging it) when the call never answers.
async fn reply_of(t: tokio::task::JoinHandle<Reply>, what: &str) -> Reply {
    tokio::time::timeout(Duration::from_secs(40), t).await.unwrap_or_else(|_| panic!("{what} never answered")).unwrap()
}

const LONG: Duration = Duration::from_secs(60);

async fn w9_two_keys_missing_the_same_evicted_sha_share_one_compile() {
    let Shared { h, r, b, n0 } = shared_fixture(901, 1).await;
    let loads = probe::load_stats(&h.exec);
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let a = h.start_call("alice", &r[0], LONG);
    nap(200).await;
    let v = h.start_call("vera", &r[0], LONG);
    nap(300).await;
    drop(slot);
    let (a, v) = (reply_of(a, "alice's reload").await, reply_of(v, "vera's reload").await);
    assert!(ok(&a) && ok(&v), "{} {} / {} {}", a.status, a.text, v.status, v.text);
    assert_eq!(h.spawned(), n0 + 1, "one compile for the two waiters");
    assert!(has(&h.request(n0 + 1), &b[0]));
    assert_eq!(
        probe::load_stats(&h.exec).reload_compiles,
        loads.reload_compiles + 1,
        "the stats count one reload compile"
    );
}

/// Five callers of four keys wait on one evicted verb while the slot is held. Returns their replies once it is free,
/// with the component reads the store saw while they waited and in all.
async fn five_waiters(h: &Cold, fs: &FaultStore, route: &str, bytes: &[u8]) -> (Vec<Reply>, usize, usize) {
    let before = fs.blob_reads();
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let calls: Vec<_> = ["alice", "alice", "bob", "carol", "vera"].map(|who| h.start_call(who, route, LONG)).into();
    let sha = sha256_hex(bytes);
    until("the five callers wait for the reload", Duration::from_secs(10), || h.sched.reload_waiters(&sha) == 5).await;
    let waiting = fs.blob_reads() - before;
    drop(slot);
    let mut replies = Vec::new();
    for c in calls {
        replies.push(reply_of(c, "a waiter").await);
    }
    (replies, waiting, fs.blob_reads() - before)
}

/// The waiter that runs the compile reads the component, once it has the slot; the others read nothing.
async fn w10_waiters_on_one_reload_share_one_read_of_the_component() {
    let fs = FaultStore::new(Arc::new(MemStore::new()));
    let Shared { h, r, b, n0 } = shared_fixture_over(fs.clone(), 1001, 1).await;
    let (replies, waiting, reads) = five_waiters(&h, &fs, &r[0], &b[0]).await;
    for x in &replies {
        assert!(ok(x), "{} {}", x.status, x.text);
    }
    assert_eq!(waiting, 0, "no waiter reads the component before its turn");
    assert_eq!(reads, 1, "one read for the five waiters");
    assert_eq!(h.spawned(), n0 + 1, "and one compile");
}

/// A failed read is every waiter's answer, the one a lone caller gets, and is forgotten once given.
async fn w10_a_failed_shared_read_fails_every_waiter_and_is_not_kept() {
    type Arm = fn(&FaultStore, &str);
    let faults: [(&str, Arm); 4] = [
        ("unreadable", |fs, sha| fs.fail_get_blob(sha)),
        ("corrupt", |fs, sha| fs.corrupt_get_blob(sha)),
        ("missing", |fs, sha| fs.hide_blob(sha)),
        ("other bytes", |fs, sha| fs.replace_blob(sha, wat_unique(1099))),
    ];
    for (i, (what, arm)) in faults.into_iter().enumerate() {
        let fs = FaultStore::new(Arc::new(MemStore::new()));
        let Shared { h, r, b, n0 } = shared_fixture_over(fs.clone(), 1011 + 10 * i, 1).await;
        arm(&fs, &sha256_hex(&b[0]));
        let lone = h.call_as("alice", &r[0], LONG).await;
        assert!(lone.status.is_server_error(), "[{what}] {} {}", lone.status, lone.text);
        let (replies, waiting, reads) = five_waiters(&h, &fs, &r[0], &b[0]).await;
        for x in &replies {
            assert_eq!((x.status, &x.text), (lone.status, &lone.text), "[{what}] the answer a lone caller gets");
        }
        assert_eq!((waiting, reads), (0, 1), "[{what}] one failed read for the five waiters");
        assert_eq!(h.spawned(), n0, "[{what}] nothing was compiled");
        fs.heal();
        let healed = h.call_as("bob", &r[0], LONG).await;
        assert!(ok(&healed), "[{what}] the next call reads again: {} {}", healed.status, healed.text);
        assert_eq!(h.spawned(), n0 + 1, "[{what}]");
    }
}

/// A verified open of the disk entry is a reload's whole cost: the stored component is not read.
async fn w10_a_reload_from_disk_reads_no_component() {
    let (a1, a2) = (wat_unique(1041), wat_unique(1042));
    let (ra1, ra2) = (route("a1"), route("a2"));
    let home = tempfile::tempdir().unwrap();
    let cfg = cache_cfg(home.path());
    let fs = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = fs.clone();
    seed(&store, Some(&cfg), &[(&ra1, &a1, None), (&ra2, &a2, None)]);
    let h = cold(store, Some(cfg), bound_for_one(&a1), None);
    for r in [&ra1, &ra2] {
        let reply = h.call_as("alice", r, LONG).await;
        assert!(ok(&reply), "setup: first use of {r}: {} {}", reply.status, reply.text);
    }
    assert!(probe::is_ghost(&h.exec, &sha256_hex(&a1)), "setup: the first verb was evicted");
    let before = fs.blob_reads();
    let reply = h.call_as("alice", &ra1, LONG).await;
    assert!(ok(&reply), "{} {}", reply.status, reply.text);
    assert_eq!(fs.blob_reads() - before, 0, "the entry answered without the stored component");
    assert_eq!(h.spawned(), 0, "and nothing was compiled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w10_a_reload_reads_its_component_once_cases() {
    crate::tests::test_support::run_async_cases!(
        w10_waiters_on_one_reload_share_one_read_of_the_component,
        w10_a_failed_shared_read_fails_every_waiter_and_is_not_kept,
        w10_a_reload_from_disk_reads_no_component,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w3_concurrent_reloads_cycling_first_keys_cases() {
    crate::tests::test_support::run_async_cases!(
        w3_concurrent_reloads_of_an_evicted_sha_open_the_disk_entry_once,
        w5_a_key_cycling_its_verbs_does_not_starve_another_keys_deploy,
        w5_a_first_call_of_its_own_verb_is_served_ahead_of_another_keys_reloads,
        w9_two_keys_missing_the_same_evicted_sha_share_one_compile,
    );
}

/// The attack: A queues five reloads of its own, then calls V's evicted verb S (behind the five in A's FIFO); V calls S.
async fn w9_a_victim_reload_joined_by_a_long_queue_is_served_in_the_victims_own_next_turn() {
    let Shared { h, r, b, n0 } = shared_fixture(911, 6).await;
    let s = 5;
    // Compile n0+3 parks, so S's entry is still there to read once V's call is done.
    h.flag(&format!("gate.{}", n0 + 3));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let mut a: Vec<_> = Vec::new();
    for route in &r[..5] {
        a.push(h.start_call("alice", route, LONG));
        nap(150).await;
    }
    let a_s = h.start_call("alice", &r[s], LONG);
    nap(150).await;
    let v_s = h.start_call("vera", &r[s], LONG);
    nap(300).await;
    assert_eq!(h.spawned(), n0, "nothing compiles while the slot is held");
    drop(slot);

    let v = tokio::time::timeout(Duration::from_secs(20), v_s).await;
    let (second, key) = (h.child_with(&b[s], n0 + 1, n0 + 2), probe::key_of(&h.exec, &sha256_hex(&b[s])));
    h.flag(&format!("go.{}", n0 + 3));
    let v = v.expect("V's call did not complete within its own next turn: it waited behind A's five reloads").unwrap();
    assert!(ok(&v), "{} {}", v.status, v.text);
    assert_eq!(second, Some(n0 + 2), "S compiled in the second turn (A's first, then V's), ahead of A's other four");
    assert_eq!(key.as_deref(), Some("principal:vera"), "S is charged to V, whose turn ran it");
    for (i, t) in a.into_iter().enumerate() {
        let reply = reply_of(t, "one of A's reloads").await;
        assert!(ok(&reply), "A's reload {i}: {} {}", reply.status, reply.text);
    }
    assert!(ok(&reply_of(a_s, "A's call of S").await), "A's call of S got the outcome");
}

/// The reverse: A's turn reaches the item first, so S is A's, and V's turn goes to V's next queued item.
async fn w9_when_the_other_keys_turn_reaches_the_item_first_the_waiters_turn_is_not_spent() {
    let Shared { h, r, b, n0 } = shared_fixture(921, 2).await;
    let (s, x) = (0, 1);
    h.flag(&format!("gate.{}", n0 + 2));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let a_s = h.start_call("alice", &r[s], LONG);
    nap(200).await;
    let v_x = h.start_call("vera", &r[x], LONG);
    nap(200).await;
    let v_s = h.start_call("vera", &r[s], LONG);
    nap(300).await;
    drop(slot);

    until("V's turn serves its own X", Duration::from_secs(15), || h.spawned() == n0 + 2).await;
    until("V's call of S is done without a turn of its own", Duration::from_secs(15), || v_s.is_finished()).await;
    let key = probe::key_of(&h.exec, &sha256_hex(&b[s]));
    let order = (h.child_with(&b[s], n0 + 1, n0 + 2), h.child_with(&b[x], n0 + 1, n0 + 2));
    h.flag(&format!("go.{}", n0 + 2));
    assert_eq!(order, (Some(n0 + 1), Some(n0 + 2)), "S in A's turn, then X in V's, with no compile of S in V's turn");
    assert_eq!(key.as_deref(), Some("principal:alice"), "S is charged to A, whose turn ran it");
    for (what, t) in [("A's S", a_s), ("V's X", v_x), ("V's S", v_s)] {
        let reply = reply_of(t, what).await;
        assert!(ok(&reply), "{what}: {} {}", reply.status, reply.text);
    }
    assert_eq!(h.spawned(), n0 + 2, "two compiles in all");
}

/// One waiter giving up by the wait rule leaves the item for the others.
async fn w9_a_waiter_that_gives_up_leaves_the_item_for_the_others() {
    let Shared { h, r, n0, .. } = shared_fixture(931, 1).await;
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    // A wait of 2.5 seconds: half of the 5 second deadline.
    let a = h.start_call("alice", &r[0], Duration::from_secs(CPU_SECONDS as u64 + 1));
    nap(200).await;
    let v = h.start_call("vera", &r[0], LONG);
    let a = reply_of(a, "alice's reload").await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE, "alice ran out of wait: {} {}", a.status, a.text);
    drop(slot);
    let v = reply_of(v, "vera's reload").await;
    assert!(ok(&v), "the item stayed for vera: {} {}", v.status, v.text);
    assert_eq!(h.spawned(), n0 + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w9_a_victim_other_waiter_cases() {
    crate::tests::test_support::run_async_cases!(
        w9_a_victim_reload_joined_by_a_long_queue_is_served_in_the_victims_own_next_turn,
        w9_when_the_other_keys_turn_reaches_the_item_first_the_waiters_turn_is_not_spent,
        w9_a_waiter_that_gives_up_leaves_the_item_for_the_others,
    );
}

/// When every waiter of a key has given up, that key's FIFO no longer holds the item: A's turn goes to A's next item.
async fn w9_a_key_whose_every_waiter_gave_up_no_longer_queues_the_item() {
    let Shared { h, r, b, n0 } = shared_fixture(941, 2).await;
    let (s, y) = (0, 1);
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let a_s = h.start_call("alice", &r[s], Duration::from_secs(CPU_SECONDS as u64 + 1));
    nap(200).await;
    let a_y = h.start_call("alice", &r[y], LONG);
    nap(200).await;
    let v_s = h.start_call("vera", &r[s], LONG);
    let a_s = reply_of(a_s, "alice's call of S").await;
    assert_eq!(
        a_s.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "alice's only waiter on S ran out of wait: {} {}",
        a_s.status,
        a_s.text
    );
    drop(slot);
    let (a_y, v_s) = (reply_of(a_y, "alice's Y").await, reply_of(v_s, "vera's S").await);
    assert!(ok(&a_y) && ok(&v_s), "{} {} / {} {}", a_y.status, a_y.text, v_s.status, v_s.text);
    assert_eq!(h.child_with(&b[y], n0 + 1, n0 + 2), Some(n0 + 1), "A's turn went to A's own Y: S had left A's FIFO");
    assert_eq!(h.child_with(&b[s], n0 + 1, n0 + 2), Some(n0 + 2), "S compiled in V's turn");
    assert_eq!(probe::key_of(&h.exec, &sha256_hex(&b[s])).as_deref(), Some("principal:vera"));
}

/// Rule 1: a waiter picked to run the compile is not removed when its wait-rule time passes during the compile.
async fn w9_a_picked_waiter_outlives_its_wait_time_and_the_others_get_the_outcome() {
    let Shared { h, r, b, n0 } = shared_fixture(951, 1).await;
    h.flag(&format!("gate.{}", n0 + 1));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    // The wait is five seconds; the compile is parked for six, so the wait time passes while it runs.
    let a = h.start_call("alice", &r[0], Duration::from_secs(CPU_SECONDS as u64 + 5));
    nap(200).await;
    let v = h.start_call("vera", &r[0], LONG);
    nap(200).await;
    drop(slot);
    until("the compile child spawns", Duration::from_secs(5), || h.spawned() > n0).await;
    nap(6000).await;
    h.flag(&format!("go.{}", n0 + 1));
    let (a, v) = (reply_of(a, "alice's reload").await, reply_of(v, "vera's reload").await);
    assert!(ok(&a), "the picked waiter ran the compile to its end: {} {}", a.status, a.text);
    assert!(ok(&v), "the other waiter got the outcome: {} {}", v.status, v.text);
    assert_eq!(h.spawned(), n0 + 1);
    assert!(has(&h.request(n0 + 1), &b[0]));
    assert_eq!(
        probe::key_of(&h.exec, &sha256_hex(&b[0])).as_deref(),
        Some("principal:alice"),
        "charged to the turn's key"
    );
}

/// Rule 1 at the race: a hook holds the pick while the waiter's wait time passes. Exactly one wins, and nothing
/// is half done: the waiter either left (busy, no compile) or was picked (200, one compile).
async fn w9_a_pick_and_a_leave_at_the_same_moment_have_exactly_one_winner() {
    let Shared { h, r, n0, .. } = shared_fixture(961, 1).await;
    let fired = Arc::new(AtomicBool::new(false));
    let f = fired.clone();
    crate::compile_cache::sched::set_pick_hook(&h.sched, move || {
        f.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(3000));
    });
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    // A wait of half the deadline, which passes while the hook holds the pick.
    let a = h.start_call("alice", &r[0], Duration::from_secs(CPU_SECONDS as u64 + 1));
    nap(300).await;
    drop(slot);
    let a = reply_of(a, "alice's reload").await;
    assert!(fired.load(Ordering::SeqCst), "the pick hook never ran: the shared item's pick does not call it");
    let spawned = h.spawned();
    let won_by_pick = a.status.is_success() && spawned == n0 + 1;
    let won_by_leave = a.status == StatusCode::SERVICE_UNAVAILABLE && spawned == n0;
    assert!(
        won_by_pick || won_by_leave,
        "exactly one wins: {} {} with {} compiles after {n0}",
        a.status,
        a.text,
        spawned - n0
    );
    until("the scheduler is idle", Duration::from_secs(10), || h.sched.running() == 0 && h.sched.waiting() == 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w9_a_whose_picked_pick_cases() {
    crate::tests::test_support::run_async_cases!(
        w9_a_key_whose_every_waiter_gave_up_no_longer_queues_the_item,
        w9_a_picked_waiter_outlives_its_wait_time_and_the_others_get_the_outcome,
        w9_a_pick_and_a_leave_at_the_same_moment_have_exactly_one_winner,
    );
}

/// Rule 2: of one key's waiters, the one with more time left runs the compile, so the compile is not cut at the
/// shorter waiter's deadline.
async fn w9_the_waiter_with_more_time_left_runs_the_compile() {
    let Shared { h, r, n0, .. } = shared_fixture(971, 1).await;
    h.flag(&format!("gate.{}", n0 + 1));
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    let short = h.start_call("alice", &r[0], Duration::from_secs(6));
    nap(200).await;
    let long = h.start_call("alice", &r[0], LONG);
    nap(200).await;
    drop(slot);
    until("the compile child spawns", Duration::from_secs(5), || h.spawned() > n0).await;
    nap(7000).await; // past the short waiter's deadline
    h.flag(&format!("go.{}", n0 + 1));
    let (_short, long) = (reply_of(short, "the short waiter").await, reply_of(long, "the long waiter").await);
    assert!(ok(&long), "the compile was not cut at the short deadline: {} {}", long.status, long.text);
    assert_eq!(h.spawned(), n0 + 1, "one compile: it was not killed and redone");
}

/// Rules 3 and 4, for a failure that is not shared: A's turn runs S and fails; V keeps its place, and S is served in
/// V's own next turn, before V's later X. `mode` is a stub mode (a crash) or `deadline` (the runner's deadline ends
/// the compile while the child is parked).
async fn failed_turn(seed_base: usize, mode: &str) {
    let Shared { h, r, b, n0 } = shared_fixture(seed_base, 3).await;
    let (s, a2, x) = (0, 1, 2);
    let gate = mode == "deadline";
    if gate {
        h.flag(&format!("gate.{}", n0 + 1));
    } else {
        h.write(&format!("mode.{}", n0 + 1), mode);
    }
    let slot = h.sched.acquire("sub:holder", None).await.expect("the one slot");
    // Two waiters of A on S (the runner is the one with more time left), then A's own A2.
    let (d1, d2) = if gate {
        (Duration::from_secs(CPU_SECONDS as u64 + 2), Duration::from_secs(CPU_SECONDS as u64 + 3))
    } else {
        (Duration::from_secs(30), LONG)
    };
    let a1 = h.start_call("alice", &r[s], d1);
    nap(150).await;
    let a2w = h.start_call("alice", &r[s], d2);
    nap(150).await;
    let a_other = h.start_call("alice", &r[a2], LONG);
    nap(150).await;
    let v_s = h.start_call("vera", &r[s], LONG);
    nap(150).await;
    let v_x = h.start_call("vera", &r[x], LONG);
    nap(300).await;
    drop(slot);

    let v_s = reply_of(v_s, "V's call of S").await;
    let (a1, a2w) = (reply_of(a1, "A's first waiter").await, reply_of(a2w, "A's second waiter").await);
    assert!(ok(&v_s), "V's call completes: {} {}", v_s.status, v_s.text);
    let both = (has(&h.request(n0 + 1), &b[s]), has(&h.request(n0 + 2), &b[s]));
    assert_eq!(
        both,
        (true, true),
        "S compiled in A's turn, which failed, then again in the very next turn, which is V's"
    );
    if probe::contains(&h.exec, &sha256_hex(&b[s])) {
        assert_eq!(
            probe::key_of(&h.exec, &sha256_hex(&b[s])).as_deref(),
            Some("principal:vera"),
            "S is charged to V, not to A whose turn failed"
        );
    }
    if !gate {
        // The runner answers its own failure; the other waiter keeps waiting and gets V's compile.
        let fails = [&a1, &a2w].iter().filter(|r| !ok(r)).count();
        assert_eq!(fails, 1, "a crash is the runner's alone, not shared: {} / {}", a1.status, a2w.status);
    }
    let x = reply_of(v_x, "V's X").await;
    assert!(ok(&x), "{} {}", x.status, x.text);
    assert!(ok(&reply_of(a_other, "A's own").await));
}

async fn w9_a_crash_in_a_turn_shares_no_outcome_and_keeps_the_victims_place() {
    failed_turn(981, "crash").await;
}

async fn w9_a_deadline_end_of_the_runner_shares_no_outcome_and_keeps_the_victims_place() {
    failed_turn(991, "deadline").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn w9_the_waiter_crash_deadline_cases() {
    crate::tests::test_support::run_async_cases!(
        w9_the_waiter_with_more_time_left_runs_the_compile,
        w9_a_crash_in_a_turn_shares_no_outcome_and_keeps_the_victims_place,
        w9_a_deadline_end_of_the_runner_shares_no_outcome_and_keeps_the_victims_place,
    );
}

// ------------------------------------------------------------------------------------------ a worker bound below the floor

/// A worker's executor takes the bound from the wire request as given, with no floor, and a tree of three
/// components that together exceed it still answers right: the loads evict and reopen from the disk cache.
fn x3_a_worker_bound_below_the_floor_evicts_and_reopens_but_answers_right() {
    let (leaf_r, mid_r, root_r) = (route("leaf"), route("mid"), route("root"));
    let leaf = chain_component(0, 1, None, false);
    let mid = chain_component(0, 1, Some(&leaf_r), false);
    let root = chain_component(0, 1, Some(&mid_r), false);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_cfg(tmp.path());
    let deploy_all = |e: &WasmtimeExecutor| {
        e.deploy(&leaf_r, &leaf, opts(None)).expect("deploy leaf");
        e.deploy(
            &mid_r,
            &mid,
            DeployOptions { grant_compose: true, allowed_calls: [leaf_r.clone()].into(), ..opts(None) },
        )
        .expect("deploy mid");
        e.deploy(
            &root_r,
            &root,
            DeployOptions { grant_compose: true, allowed_calls: [mid_r.clone()].into(), ..opts(None) },
        )
        .expect("deploy root");
    };

    // The answer the same tree gives with room for all three.
    let roomy =
        WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cfg.clone())).expect("roomy executor");
    deploy_all(&roomy);
    let want = roomy.invoke(&root_r, None, &Principal::anonymous(), Vec::new()).expect("the tree runs unbounded");

    // Holds one component, never two; carried on the wire and read back through the worker's decode.
    let one = [&leaf, &mid, &root].iter().map(|b| charge_of(&roomy, b)).max().unwrap() + 1;
    let wire = format!(
        r#"{{"root":"o:v","input_b64":"","principal":null,"required":null,"scopes":[],"roles":[],"claims":{{}},"loaded_components_max_bytes":{one}}}"#
    );
    let decoded =
        serde_json::to_value(serde_json::from_str::<crate::process_exec::WireRequest>(&wire).expect("decodes"))
            .unwrap();
    let bound = decoded["loaded_components_max_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("the wire request has no loaded-component bound: {decoded}"));
    assert_eq!(bound, one, "the worker's bound is the wired one");

    let worker = WasmtimeExecutor::new_with_loaded_bound(Arc::new(MemStore::new()), Some(cfg), bound)
        .expect("worker-role executor");
    deploy_all(&worker);
    for round in 0..2 {
        let got = worker
            .invoke(&root_r, None, &Principal::anonymous(), Vec::new())
            .unwrap_or_else(|e| panic!("round {round}: {e:?}"));
        assert_eq!(got, want, "round {round}: the bounded tree answers as the unbounded one");
    }
    let s = probe::load_stats(&worker);
    assert!(s.evictions > 0, "three components do not fit one bound: {s:?}");
    assert!(s.reload_opens > 0, "an evicted component is reopened from the disk cache: {s:?}");
    assert_eq!(s.reload_compiles, 0, "never recompiled: {s:?}");
}

#[test]
fn w8_seeded_examples_worker_cases() {
    crate::tests::test_support::run_cases!(
        w8_seeded_examples_charge_the_host_key,
        x3_a_worker_bound_below_the_floor_evicts_and_reopens_but_answers_right,
    );
}
