//! The deploy path holds the compile bounds (ADR-0164 D4): a scheduler of slots as leases with per-principal
//! queues, a deploy negative cache, the charge and its order, the request deadline and a dropped request reaching
//! the child, no wasm permit while waiting, and a cache hit never blocking a runtime worker.
//!
//! These tests name an API that does not exist yet, so the lib's test build is compile-red until it does.
//! The names, fixed here (the implementer may add fields and methods, never rename these):
//!
//! `crate::compile_cache::sched` (module `host/src/compile_cache/sched.rs`, or a file of the same name):
//! - `Scheduler::new(slots: usize, cpu_seconds: u32) -> Arc<Scheduler>` with `running() -> usize` and
//!   `waiting() -> usize` (deploy-class waiters, host-wide), and
//!   `async fn acquire(self: &Arc<Self>, key: &str, deadline: Option<Duration>) -> Result<Lease, Admission>`. `key`
//!   is the principal key `principal_inflight` uses (`"anonymous"` for every caller of an open host); `deadline` is
//!   the time left to the request's deadline (`None`: no deadline, the wait is at most the CPU limit).
//!   Dropping the returned future leaves the queue; dropping a `Lease` frees its slot.
//! - `Admission { kind: AdmissionKind, detail: String }` with `AdmissionKind { QueueFull, HostFull, NoSlot }` and
//!   `status() -> u16` (`429`, `503`, `503`) and `restact_code() -> &'static str` (`"quota"`, `"unavailable"`, ...).
//! - `NegativeCache::new()` with `record(&mut self, tuple: [u8; 32], class: Class, now: Instant)` and
//!   `lookup(&mut self, tuple: [u8; 32], now: Instant) -> bool`.
//! - `RequestDeadline(pub Instant)`: the request extension the timeout layer sets and the deploy reads.
//!
//! `WasmtimeExecutor` gains `set_compile_scheduler(&mut self, Arc<Scheduler>)` and, under `cfg(test)`,
//! `set_quotas_with_backend(&mut self, max_fuel: Option<u64>, backend: Arc<dyn QuotaStore>)` and
//! `set_compile_hit_pause(&mut self, Arc<HitPause>)`. `crate::compile_cache::HitPause` (`new() -> Arc<Self>`,
//! `hold()`, `release()`, `entered() -> usize`) counts every cache-hit open in the deploy's hit hop and, between
//! `hold()` and `release()`, parks it there. A new one does not park.
//!
//! Further `cfg(test)` seams for the slot and ordering cells (each parks or injects on the deploy path only):
//! - `crate::compile_cache::{StageGate, GateStage}`: `StageGate::new() -> Arc<Self>` (does not park), `hold()`,
//!   `release()`, `entered() -> usize`; `GateStage { AfterGrant, BeforeHandoff, DuringHandoff, InClosure }`.
//!   `AfterGrant` parks the driver after the lease is granted and before its cancel check and spawn; `BeforeHandoff`
//!   after an ok frame is read and before the hand-off starts; `DuringHandoff` inside the hand-off (the cache write)
//!   once it has started; `InClosure` inside the deploy's blocking closure after the charge is armed.
//!   `WasmtimeExecutor::set_compile_stage_gate(&mut self, GateStage, Arc<StageGate>)`.
//! - `WasmtimeExecutor::set_compile_panic_after_spawn(&mut self, Arc<AtomicBool>, StartCheck)`: while the flag is set
//!   the deploy's `DriveOptions` panic once `StartCheck` (`Fn(child pid) -> bool`) says the child has started, or
//!   after a bound with a message naming the unmet condition.
//! - `WasmtimeExecutor::set_compile_spawn_errno(&mut self, i32)`: the deploy's driver reports that errno (11, EAGAIN)
//!   as the spawn's failure instead of spawning.
//! - `WasmtimeExecutor::compile_scheduler() -> Arc<Scheduler>` is not needed: the test builds the `Scheduler` and
//!   installs it, and keeps its handle.
//!
//! The deploy path is driven through the real router with `CompileMode::Child`; the child is a wrapper script that
//! records each spawn, so the tests see the child's life from outside.
//!
//! Run with `cargo test -p restactd --lib compile_deploy`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::compile_cache::sched::{AdmissionKind, NegativeCache, RequestDeadline, Scheduler};
use crate::compile_cache::{CompileCacheConfig, GateStage, HitPause, StageGate};
use crate::compile_child::{ChildConfig, Class, CompileMode};
use crate::quota::QuotaStore;
use crate::store::MemStore;
use crate::tests::grants_tests::{token, uniq};
use crate::wasm_exec::WasmtimeExecutor;

// ------------------------------------------------------------------ scheduler (U9)

const KEY_A: &str = "sub:a";
const KEY_B: &str = "sub:b";

/// Acquire in a task, and report each grant, in order, with the key and a tag.
fn spawn_waiter(
    s: &Arc<Scheduler>,
    key: &str,
    tag: &'static str,
    grants: &Arc<Mutex<Vec<&'static str>>>,
    hold: Duration,
) -> tokio::task::JoinHandle<()> {
    let (s, key, grants) = (s.clone(), key.to_string(), grants.clone());
    tokio::spawn(async move {
        if let Ok(lease) = s.acquire(&key, Some(Duration::from_secs(60))).await {
            grants.lock().unwrap().push(tag);
            tokio::time::sleep(hold).await;
            drop(lease);
        }
    })
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(60)).await;
}

async fn t1b_u9_never_more_than_the_slots_run_at_once() {
    let s = Scheduler::new(2, 30);
    let (now, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mut tasks = Vec::new();
    for i in 0..8 {
        let (s, now, peak) = (s.clone(), now.clone(), peak.clone());
        tasks.push(tokio::spawn(async move {
            let lease = s.acquire(&format!("sub:k{i}"), Some(Duration::from_secs(60))).await.expect("a slot in time");
            let n = now.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(n, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(30)).await;
            now.fetch_sub(1, Ordering::SeqCst);
            drop(lease);
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    assert_eq!(peak.load(Ordering::SeqCst), 2, "two slots are used, never a third");
}

async fn t1b_u9_one_key_is_served_first_in_first_out() {
    let s = Scheduler::new(1, 30);
    let blocker = s.acquire(KEY_A, None).await.unwrap();
    let grants = Arc::new(Mutex::new(Vec::new()));
    let mut ts = Vec::new();
    for tag in ["a1", "a2", "a3"] {
        ts.push(spawn_waiter(&s, KEY_A, tag, &grants, Duration::ZERO));
        settle().await;
    }
    drop(blocker);
    for t in ts {
        t.await.unwrap();
    }
    assert_eq!(*grants.lock().unwrap(), ["a1", "a2", "a3"]);
}

async fn t1b_u9_keys_take_turns_round_robin() {
    let s = Scheduler::new(1, 30);
    let blocker = s.acquire("sub:z", None).await.unwrap();
    let grants = Arc::new(Mutex::new(Vec::new()));
    let mut ts = Vec::new();
    for (key, tag) in [(KEY_A, "A1"), (KEY_A, "A2"), (KEY_A, "A3"), (KEY_B, "B1"), (KEY_B, "B2")] {
        ts.push(spawn_waiter(&s, key, tag, &grants, Duration::ZERO));
        settle().await;
    }
    drop(blocker);
    for t in ts {
        t.await.unwrap();
    }
    assert_eq!(*grants.lock().unwrap(), ["A1", "B1", "A2", "B2", "A3"], "one turn each, not A's whole queue first");
}

async fn t1b_u9_the_ninth_waiter_of_a_key_is_429_and_the_sixty_fifth_host_wide_is_503() {
    let s = Scheduler::new(1, 30);
    let _blocker = s.acquire(KEY_A, None).await.unwrap();
    let mut held = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        held.push(tokio::spawn(async move { s.acquire(KEY_A, Some(Duration::from_secs(60))).await.map(|_| ()) }));
        settle().await;
    }
    let ninth = s.acquire(KEY_A, Some(Duration::from_secs(60))).await.err().expect("the 9th waiter is refused at once");
    assert_eq!((ninth.kind, ninth.status(), ninth.restact_code()), (AdmissionKind::QueueFull, 429, "quota"));
    // 7 more keys fill the host to 64 waiting; the 65th, on a key with room, is 503.
    for k in 0..7 {
        for _ in 0..8 {
            let s = s.clone();
            let key = format!("sub:fill{k}");
            held.push(tokio::spawn(async move { s.acquire(&key, Some(Duration::from_secs(60))).await.map(|_| ()) }));
        }
    }
    settle().await;
    assert_eq!(s.waiting(), 64);
    let host = s.acquire("sub:late", Some(Duration::from_secs(60))).await.err().expect("the 65th is refused");
    assert_eq!((host.kind, host.status(), host.restact_code()), (AdmissionKind::HostFull, 503, "unavailable"));
    for h in held {
        h.abort();
    }
}

#[test]
fn t1b_u9_more_served_keys_ninth_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        t1b_u9_never_more_than_the_slots_run_at_once,
        t1b_u9_one_key_is_served_first_in_first_out,
        t1b_u9_keys_take_turns_round_robin,
        t1b_u9_the_ninth_waiter_of_a_key_is_429_and_the_sixty_fifth_host_wide_is_503,
    );
}

async fn t1b_u9_with_two_slots_one_key_runs_two_while_eight_wait() {
    let s = Scheduler::new(2, 30);
    let l1 = s.acquire(KEY_A, None).await.unwrap();
    let l2 = s.acquire(KEY_A, None).await.unwrap();
    assert_eq!(s.running(), 2);
    let mut held = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        held.push(tokio::spawn(async move { s.acquire(KEY_A, Some(Duration::from_secs(60))).await.map(|_| ()) }));
        settle().await;
    }
    assert_eq!(s.waiting(), 8, "eight wait behind the two that run");
    let ninth = s.acquire(KEY_A, Some(Duration::from_secs(60))).await.err().expect("the 9th waiter is refused");
    assert_eq!(ninth.status(), 429);
    drop((l1, l2));
    for h in held {
        h.abort();
    }
}

async fn t1b_u9_every_anonymous_caller_shares_one_key_and_its_429_says_so() {
    let s = Scheduler::new(1, 30);
    let _blocker = s.acquire("anonymous", None).await.unwrap();
    let mut held = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        held.push(tokio::spawn(async move { s.acquire("anonymous", Some(Duration::from_secs(60))).await.map(|_| ()) }));
        settle().await;
    }
    let refused = s.acquire("anonymous", Some(Duration::from_secs(60))).await.err().expect("refused");
    assert_eq!(refused.status(), 429);
    assert!(refused.detail.contains("anonymous callers, who share one queue on this host"), "{}", refused.detail);
    let named = {
        let _b = s.acquire(KEY_B, None).await;
        refused.detail.clone()
    };
    assert!(
        !named.contains("too many compiles are waiting for this caller"),
        "the open-host wording, not the authenticated one"
    );
    for h in held {
        h.abort();
    }
}

async fn t1b_u9_a_waiter_past_the_deadline_minus_the_cpu_limit_is_503() {
    // A CPU limit far past the bound below, so a wait that ignores it cannot pass as a slow machine.
    let s = Scheduler::new(1, 30);
    let _blocker = s.acquire(KEY_A, None).await.unwrap();
    let start = Instant::now();
    let r = s.acquire(KEY_B, Some(Duration::from_millis(30_400))).await;
    let e = r.err().expect("no slot in time");
    assert_eq!((e.kind, e.status()), (AdmissionKind::NoSlot, 503));
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(300) && waited < CHILD_WAIT,
        "waits until deadline - cpu limit: {waited:?}"
    );
}

#[test]
fn t1b_u9_slots_every_waiter_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        t1b_u9_with_two_slots_one_key_runs_two_while_eight_wait,
        t1b_u9_every_anonymous_caller_shares_one_key_and_its_429_says_so,
        t1b_u9_a_waiter_past_the_deadline_minus_the_cpu_limit_is_503,
    );
}

async fn t1b_u9_a_free_slot_starts_at_once_whatever_the_deadline() {
    let s = Scheduler::new(1, 30);
    let start = Instant::now();
    let lease = s.acquire(KEY_A, Some(Duration::from_millis(50))).await.expect("a free slot is granted");
    assert!(start.elapsed() < Duration::from_millis(100));
    drop(lease);
}

async fn t1b_u9_without_a_deadline_the_wait_is_at_most_the_cpu_limit() {
    let s = Scheduler::new(1, 1);
    let _blocker = s.acquire(KEY_A, None).await.unwrap();
    let start = Instant::now();
    let e = s.acquire(KEY_B, None).await.err().expect("no slot in time");
    assert_eq!(e.status(), 503);
    assert!(
        start.elapsed() >= Duration::from_millis(900) && start.elapsed() < Duration::from_millis(2500),
        "{:?}",
        start.elapsed()
    );
}

async fn t1b_u9_a_dropped_waiter_leaves_its_queue() {
    let s = Scheduler::new(1, 30);
    let blocker = s.acquire(KEY_A, None).await.unwrap();
    let waiter = tokio::spawn({
        let s = s.clone();
        async move { s.acquire(KEY_B, Some(Duration::from_secs(60))).await.map(|_| ()) }
    });
    settle().await;
    assert_eq!(s.waiting(), 1);
    waiter.abort();
    let _ = waiter.await;
    settle().await;
    assert_eq!(s.waiting(), 0, "an aborted request frees its place");
    drop(blocker);
    let again = s.acquire(KEY_B, Some(Duration::from_secs(1))).await;
    assert!(again.is_ok(), "the slot did not go to the dropped waiter");
}

#[test]
fn t1b_u9_free_without_dropped_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        t1b_u9_a_free_slot_starts_at_once_whatever_the_deadline,
        t1b_u9_without_a_deadline_the_wait_is_at_most_the_cpu_limit,
        t1b_u9_a_dropped_waiter_leaves_its_queue,
    );
}

// ------------------------------------------------------------ negative cache (U10)

fn t1b_u10_negative_cache_keeps_refused_forever_memory_ten_minutes_and_never_cpu() {
    let mut c = NegativeCache::new();
    let t0 = Instant::now();
    let (r, m, p) = ([1u8; 32], [2u8; 32], [3u8; 32]);
    c.record(r, Class::Refused, t0);
    c.record(m, Class::Memory, t0);
    c.record(p, Class::Cpu, t0);
    let later = t0 + Duration::from_secs(600) + Duration::from_secs(1);
    assert!(c.lookup(r, t0) && c.lookup(r, later), "refused has no TTL");
    assert!(c.lookup(m, t0 + Duration::from_secs(599)), "memory lives ten minutes");
    assert!(!c.lookup(m, later), "memory expires");
    assert!(!c.lookup(p, t0), "cpu is never stored");
}

// ------------------------------------------------------------------ deploy rig

pub(crate) fn script(path: &Path, body: &str) {
    // A subprocess writes it: writing an executable in-process races other tests' forks (ETXTBSY).
    let st = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("printf '%s' \"$0\" > \"$1\" && chmod 755 \"$1\"")
        .arg(body)
        .arg(path)
        .status()
        .unwrap();
    assert!(st.success());
}

pub(crate) fn read_lines(p: &Path) -> usize {
    std::fs::read_to_string(p).map(|s| s.lines().count()).unwrap_or(0)
}

/// A child that runs until killed and records each spawn, and which earlier children are still not reaped.
fn sleeper_exe(dir: &Path) -> PathBuf {
    let exe = dir.join("sleeper.sh");
    let d = dir.display();
    script(
        &exe,
        &format!(
            "#!/bin/sh\nfor p in $(cat {d}/PIDS 2>/dev/null); do kill -0 $p 2>/dev/null && echo alive >> {d}/ALIVE; done\necho $$ >> {d}/PIDS\necho s >> {d}/COUNT\nexec sleep 30\n"
        ),
    );
    exe
}

/// Whether the child `pid` has written its `PIDS` line and the `COUNT` line after it, whichever deploy it served.
fn spawn_counted(dir: &Path, pid: u32) -> bool {
    pids(dir).iter().position(|p| *p == pid).is_some_and(|i| read_lines(&dir.join("COUNT")) > i)
}

/// `sleeper_exe` that is slow to reach its first write, as a child on a busy runner is; the earlier-child probe runs
/// before the delay, so a slot released before the reap is seen.
fn slow_start_sleeper_exe(dir: &Path) -> PathBuf {
    let exe = dir.join("slow-sleeper.sh");
    let d = dir.display();
    script(
        &exe,
        &format!(
            "#!/bin/sh\nfor p in $(cat {d}/PIDS 2>/dev/null); do kill -0 $p 2>/dev/null && echo alive >> {d}/ALIVE; done\nsleep 0.5\necho $$ >> {d}/PIDS\necho s >> {d}/COUNT\nexec sleep 30\n"
        ),
    );
    exe
}

/// The real child behind a spawn counter.
fn counting_exe(dir: &Path) -> PathBuf {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    let exe = dir.join("counting.sh");
    script(&exe, &format!("#!/bin/sh\necho s >> {d}/COUNT\nexec {r}\n", d = dir.display(), r = real.display()));
    exe
}

pub(crate) fn wat_unique(i: usize) -> Vec<u8> {
    // A real verb (it exports `invoke`), made unique by a constant in its driver.
    let w = crate::tests::invocation_memory_tests::verb_wat(0, 1, 0).replace(
        "      i32.const 0))\n  (core instance $d",
        &format!("      (drop (i32.const {i})) i32.const 0))\n  (core instance $d"),
    );
    wat::parse_str(&w).expect("wat")
}

/// One module of `n` funcref tables of 1,048,576 entries, one element each at the far end: past a 128 MiB ceiling.
fn tables(n: usize) -> Vec<u8> {
    let mut w = String::from("(component (core module (func $f)\n");
    for i in 0..n {
        w += &format!("(table $t{i} 1048576 funcref) (elem (table $t{i}) (i32.const 1048575) func $f)\n");
    }
    w += "))";
    wat::parse_str(&w).expect("wat")
}

struct Rig {
    st: Arc<AppState>,
    dir: tempfile::TempDir,
    sched: Arc<Scheduler>,
}

struct RigOpts {
    exe: fn(&Path) -> PathBuf,
    slots: usize,
    cpu_seconds: u32,
    cache: bool,
    fuel_cap: Option<u64>,
    memory_mb: u64,
    hit_pause: Option<Arc<HitPause>>,
    backend: Option<Arc<dyn QuotaStore>>,
    sched: Option<Arc<Scheduler>>,
    gates: Vec<(GateStage, Arc<StageGate>)>,
    panic_after_spawn: Option<Arc<AtomicBool>>,
    spawn_errno: Option<i32>,
    js: bool,
    store: Option<Arc<dyn crate::store::Store>>,
    operator: bool,
}

impl Default for RigOpts {
    fn default() -> Self {
        RigOpts {
            exe: sleeper_exe,
            slots: 1,
            // Under the 30 s request deadlines the cells use, so a waiter has `deadline - cpu` to wait.
            cpu_seconds: 2,
            cache: false,
            fuel_cap: None,
            memory_mb: 128,
            hit_pause: None,
            backend: None,
            sched: None,
            gates: Vec::new(),
            panic_after_spawn: None,
            spawn_errno: None,
            js: false,
            store: None,
            operator: false,
        }
    }
}

const JS_RUNNER: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn cache_cfg(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc");
    let lookup = move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.to_string_lossy().into_owned());
    CompileCacheConfig::resolve(lookup).expect("not fatal").expect("a fresh root enables the cache")
}

fn exec_for(dir: &Path, o: &RigOpts, count_limit: Option<usize>) -> WasmtimeExecutor {
    let store: Arc<dyn crate::store::Store> = o.store.clone().unwrap_or_else(|| Arc::new(MemStore::new()));
    let cfg = o.cache.then(|| cache_cfg(dir));
    let mut exec = WasmtimeExecutor::new_with_compile_cache(store, cfg).expect("executor");
    let child = ChildConfig::new((o.exe)(dir))
        .memory_mb(o.memory_mb)
        .cpu_seconds(o.cpu_seconds)
        .deadline(Duration::from_secs(120));
    exec.set_compile_mode(CompileMode::Child(child));
    exec.set_compile_scheduler(o.sched.clone().unwrap_or_else(|| Scheduler::new(o.slots, o.cpu_seconds)));
    for (stage, gate) in &o.gates {
        exec.set_compile_stage_gate(*stage, gate.clone());
    }
    if let Some(f) = &o.panic_after_spawn {
        let d = dir.to_path_buf();
        exec.set_compile_panic_after_spawn(f.clone(), Arc::new(move |pid| spawn_counted(&d, pid)));
    }
    if let Some(e) = o.spawn_errno {
        exec.set_compile_spawn_errno(e);
    }
    if o.js {
        let wasm =
            std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join(JS_RUNNER)).expect("the JS runner is built");
        exec.register_script_runtime("text/javascript", &wasm).expect("the runner registers through the child");
    }
    if let Some(n) = count_limit {
        exec.set_max_component_functions(n);
    }
    match (&o.backend, o.fuel_cap) {
        (Some(b), cap) => exec.set_quotas_with_backend(cap, b.clone()),
        (None, Some(cap)) => exec.set_quotas(Some(cap), None),
        _ => {}
    }
    if let Some(p) = &o.hit_pause {
        exec.set_compile_hit_pause(p.clone());
    }
    exec
}

fn rig(mut o: RigOpts) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let sched = o.sched.clone().unwrap_or_else(|| Scheduler::new(o.slots, o.cpu_seconds));
    o.sched = Some(sched.clone());
    let exec = exec_for(dir.path(), &o, None);
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(256));
    if o.operator {
        st.reset_policy = Some(vec![crate::policy::Subject::Sub("ops".to_string())]);
    }
    Rig { st: Arc::new(st), dir, sched }
}

pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
}

/// POST one module as `who`, with the request deadline the timeout layer would set.
async fn deploy(st: &Arc<AppState>, who: &str, bytes: &[u8], deadline: Option<Duration>) -> Reply {
    deploy_at(st, who, &format!("t1b{}:run", uniq("v").replace('-', "")), bytes, deadline).await
}

pub(crate) async fn deploy_at(
    st: &Arc<AppState>,
    who: &str,
    verb: &str,
    bytes: &[u8],
    deadline: Option<Duration>,
) -> Reply {
    let mut req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?verb={verb}&kind=action&wall_ms=30000"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    if let Some(d) = deadline {
        req.extensions_mut().insert(RequestDeadline(Instant::now() + d));
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Reply { status, headers, text: String::from_utf8_lossy(&b).into_owned() }
}

/// How many 20 ms looks a parked stub takes before it gives up: longer than the 120 s deadline the rigs give a child.
pub(crate) const PARK_LOOKS: u32 = 8_000;

/// A shell wait for `file` in `dir`, both quoted shell words. It ends the script with exit status 90 when `dir` is gone
/// or after `looks` looks, because a test that fails or is killed never writes the file.
pub(crate) fn wait_for_file(file: &str, dir: &str, looks: u32) -> String {
    format!(
        r#"looks=0
while [ ! -e {file} ]; do
  if [ ! -d {dir} ] || [ "$looks" -ge {looks} ]; then exit 90; fi
  looks=$((looks + 1))
  sleep 0.02
done"#
    )
}

/// The stub children's wait: parked while `gate.$n` exists in `$d` and `go.$n` does not (`wait_for_file`).
pub(crate) fn park(looks: u32) -> String {
    format!("if [ -e \"$d/gate.$n\" ]; then\n{}\nfi", wait_for_file(r#""$d/go.$n""#, r#""$d""#, looks))
}

pub(crate) fn pids(dir: &Path) -> Vec<u32> {
    std::fs::read_to_string(dir.join("PIDS"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

pub(crate) fn gone(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

pub(crate) async fn until(what: &str, within: Duration, mut f: impl FnMut() -> bool) {
    let end = Instant::now() + within;
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn exceeded(r: &Rig, who: &str) -> bool {
    r.st.exec.quota_exceeded(who).is_some()
}

/// A cap of two flat deploy charges (50M each): "charged once" is the third refusal, not the second.
const TWO_CHARGES: u64 = 100_000_000;

// ------------------------------------------------------- deadline and gone requests (U11, U18)

/// One generous wait for a child to spawn or be reaped: a loaded box needs seconds, and a child nothing reaps still outlasts it.
pub(crate) const CHILD_WAIT: Duration = Duration::from_secs(10);

/// The request deadline of the deadline cell: past the rig's slow pre-spawn work on a loaded box, and under the
/// 5 s wall backstop (twice the rig's 2 s CPU limit, plus one second), so the deadline is what ends the child.
pub(crate) const REQUEST_DEADLINE: Duration = Duration::from_secs(3);

/// The compile CPU limit for cells where only a kill (a dropped request, the deadline) may end the child: its wall
/// backstop (twice this, plus one second) outlasts `CHILD_WAIT`, so nothing else ends the child in time; it stays
/// well under a queued deploy's 30 s.
pub(crate) const SLOW_CPU: u32 = 10;

async fn t1b_u11_the_request_deadline_kills_the_child() {
    let r = rig(RigOpts::default());
    let st = r.st.clone();
    let body = wat_unique(1);
    // The outer timeout sits far past the deploy's own deadline, so it never races it. The 504 tells
    // the deadline kill from the 5 s wall backstop, which answers 503.
    let reply = tokio::time::timeout(CHILD_WAIT, deploy(&st, "alice", &body, Some(REQUEST_DEADLINE)))
        .await
        .expect("the deploy returned at its request deadline, so the deadline killed the child");
    assert_eq!(reply.status, StatusCode::GATEWAY_TIMEOUT, "{}", reply.text);
    until("the child spawned", CHILD_WAIT, || !pids(r.dir.path()).is_empty()).await;
    let pid = pids(r.dir.path())[0];
    until("no child after the deadline", CHILD_WAIT, || gone(pid)).await;
}

async fn t1b_u18_a_dropped_request_leaves_no_child() {
    let r = rig(RigOpts { cpu_seconds: SLOW_CPU, ..RigOpts::default() });
    let st = r.st.clone();
    let fut =
        tokio::spawn(async move { deploy(&st, "alice", &wat_unique(2), Some(Duration::from_secs(30))).await.status });
    until("the child spawned", CHILD_WAIT, || !pids(r.dir.path()).is_empty()).await;
    let pid = pids(r.dir.path())[0];
    fut.abort();
    let _ = fut.await;
    until("the child gone", CHILD_WAIT, || gone(pid)).await;
}

async fn t1b_u18_the_slot_is_not_reused_before_the_reap() {
    let r = rig(RigOpts { cpu_seconds: SLOW_CPU, ..RigOpts::default() });
    let (s1, s2) = (r.st.clone(), r.st.clone());
    let first =
        tokio::spawn(async move { deploy(&s1, "alice", &wat_unique(3), Some(Duration::from_secs(30))).await.status });
    until("the first child counted", CHILD_WAIT, || read_lines(&r.dir.path().join("COUNT")) == 1).await;
    let second =
        tokio::spawn(async move { deploy(&s2, "bob", &wat_unique(4), Some(Duration::from_secs(30))).await.status });
    until("the second deploy is queued", CHILD_WAIT, || r.sched.waiting() == 1).await;
    assert_eq!(
        read_lines(&r.dir.path().join("COUNT")),
        1,
        "the second deploy waits for the slot, it does not spawn beside the first"
    );
    first.abort();
    let _ = first.await;
    until("the second child spawned", CHILD_WAIT, || read_lines(&r.dir.path().join("COUNT")) == 2).await;
    assert_eq!(read_lines(&r.dir.path().join("ALIVE")), 0, "the first child was reaped before the second spawned");
    second.abort();
}

// ------------------------------------------------------------- no permit while waiting (U12)

async fn t1b_u12_a_waiting_deploy_holds_no_wasm_permit() {
    let r = rig(RigOpts::default());
    let (s1, s2) = (r.st.clone(), r.st.clone());
    let a =
        tokio::spawn(async move { deploy(&s1, "alice", &wat_unique(5), Some(Duration::from_secs(30))).await.status });
    until("the first child is counted", CHILD_WAIT, || read_lines(&r.dir.path().join("COUNT")) == 1).await;
    let b = tokio::spawn(async move { deploy(&s2, "bob", &wat_unique(6), Some(Duration::from_secs(30))).await.status });
    until("the second deploy is queued", CHILD_WAIT, || r.sched.waiting() == 1).await;
    assert_eq!(
        read_lines(&r.dir.path().join("COUNT")),
        1,
        "the second deploy is waiting, which is what this cell is about"
    );
    assert_eq!(
        r.st.wasm_limiter.available_permits(),
        256,
        "neither the running nor the waiting compile holds a wasm permit"
    );
    a.abort();
    b.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u11_request_dropped_slot_waiting_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u11_the_request_deadline_kills_the_child,
        t1b_u18_a_dropped_request_leaves_no_child,
        t1b_u18_the_slot_is_not_reused_before_the_reap,
        t1b_u12_a_waiting_deploy_holds_no_wasm_permit,
    );
}

// ----------------------------------------------------------- the charge and the order (U16)

async fn t1b_u16_a_refused_compile_is_charged_once_and_the_reply_is_400() {
    let r = rig(RigOpts { exe: counting_exe, fuel_cap: Some(TWO_CHARGES), ..RigOpts::default() });
    let body = tables(100);
    let first = deploy(&r.st, "alice", &body, Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::BAD_REQUEST, "{}", first.text);
    assert!(first.text.contains("RESTACT_COMPILE_MAX_MEMORY_MB"), "the detail names the limit: {}", first.text);
    assert!(!exceeded(&r, "alice"), "one charge of two so far: the debit is not doubled");
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 1, "the compile ran in a child");
    // The negative cache answers the same bytes, which is also charged, as the re-compile it stands for.
    let second = deploy(&r.st, "alice", &body, Some(Duration::from_secs(60))).await;
    assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.text);
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 1, "refused bytes spawn no second child (U10)");
    assert!(exceeded(&r, "alice"), "the negative-cache answer was charged once, so two charges reach the cap");
}

async fn t1b_u16_the_debit_lands_before_the_response() {
    let r = rig(RigOpts { exe: counting_exe, fuel_cap: Some(50_000_000), ..RigOpts::default() });
    let reply = deploy(&r.st, "alice", &tables(100), Some(Duration::from_secs(60))).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(exceeded(&r, "alice"), "a usage read right after the 400 includes the charge");
}

async fn t1b_u16_a_dropped_deploy_is_charged_once_when_its_child_ends() {
    let r = rig(RigOpts { fuel_cap: Some(TWO_CHARGES), cpu_seconds: SLOW_CPU, ..RigOpts::default() });
    for i in 0..2 {
        let st = r.st.clone();
        let f = tokio::spawn(async move {
            deploy(&st, "alice", &wat_unique(10 + i), Some(Duration::from_secs(30))).await.status
        });
        until("spawned", CHILD_WAIT, || pids(r.dir.path()).len() == i + 1).await;
        f.abort();
        let _ = f.await;
        let pid = pids(r.dir.path())[i];
        until("child gone", CHILD_WAIT, || gone(pid)).await;
        if i == 0 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!exceeded(&r, "alice"), "one dropped deploy is one charge, not two");
        }
    }
    until("the second charge", CHILD_WAIT, || exceeded(&r, "alice")).await;
}

async fn t1b_u16_an_over_quota_tenant_is_refused_before_any_compile() {
    let r = rig(RigOpts { fuel_cap: Some(1), ..RigOpts::default() });
    r.st.exec.quota_debit("alice", 10);
    let reply = deploy(&r.st, "alice", &wat_unique(20), Some(Duration::from_secs(5))).await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS, "{}", reply.text);
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 0, "no child, no cache lookup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u16_refused_debit_dropped_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u16_a_refused_compile_is_charged_once_and_the_reply_is_400,
        t1b_u16_the_debit_lands_before_the_response,
        t1b_u16_a_dropped_deploy_is_charged_once_when_its_child_ends,
        t1b_u16_an_over_quota_tenant_is_refused_before_any_compile,
    );
}

async fn t1b_u16_free_refusals_spawn_no_child_and_are_not_charged() {
    let r = rig(RigOpts { fuel_cap: Some(50_000_000), ..RigOpts::default() });
    // A malformed precondition, and a malformed verb name (a cheap static check).
    for (uri, extra) in [
        ("/act/modules?verb=t1b:pre&kind=action&wall_ms=30000", Some(("if-none-match", "\"x\""))),
        ("/act/modules?verb=NOT%20A%20VERB&kind=action&wall_ms=30000", None),
    ] {
        let mut b = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/wasm")
            .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")));
        if let Some((k, v)) = extra {
            b = b.header(k, v);
        }
        let resp = crate::build_router(r.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(wat_unique(30))).unwrap())
            .await
            .unwrap();
        assert!(resp.status().is_client_error(), "{uri}: {}", resp.status());
    }
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 0, "no child for a free refusal");
    assert!(!exceeded(&r, "alice"), "a free refusal is not charged");
}

async fn t1b_u16_an_admission_refusal_is_free_however_often_it_is_retried() {
    let r = rig(RigOpts { fuel_cap: Some(50_000_000), cpu_seconds: 2, ..RigOpts::default() });
    let verb = "t1b/owned:run";
    // Carol keeps the one slot busy with a compile that never answers.
    let s = r.st.clone();
    let busy =
        tokio::spawn(async move { deploy(&s, "carol", &wat_unique(40), Some(Duration::from_secs(30))).await.status });
    until("carol holds the slot", Duration::from_secs(5), || !pids(r.dir.path()).is_empty()).await;
    // Bob's deadline is under the CPU limit: no slot in time, 503, free.
    let late = deploy_at(&r.st, "bob", verb, &wat_unique(41), Some(Duration::from_millis(1500))).await;
    assert_eq!(late.status, StatusCode::SERVICE_UNAVAILABLE, "{}", late.text);
    assert!(late.headers.contains_key(header::RETRY_AFTER), "a 503 for no slot carries Retry-After");
    assert!(!exceeded(&r, "bob"), "contention is free: no compile ran for bob");
    // Another principal's slot-holding does not drain bob's quota however many times he retries.
    for i in 0..3 {
        let again = deploy_at(&r.st, "bob", verb, &wat_unique(42 + i), Some(Duration::from_millis(1500))).await;
        assert_eq!(again.status, StatusCode::SERVICE_UNAVAILABLE, "{}", again.text);
    }
    assert!(!exceeded(&r, "bob"), "retries through contention keep their fuel");
    busy.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn t1b_u16_the_debit_never_runs_on_a_runtime_worker() {
    // A backend whose debit blocks until a task on the SAME one-worker runtime signals it: a debit run inline
    // on the worker could never be signalled.
    struct Blocking {
        signal: Arc<AtomicBool>,
        debited: Arc<AtomicBool>,
    }
    impl QuotaStore for Blocking {
        fn usage(&self, _: &str, _: Option<u64>) -> (u64, u64) {
            (0, 0)
        }
        fn usage_many(&self, _: &[String], _: Option<u64>) -> std::collections::HashMap<String, (u64, u64)> {
            Default::default()
        }
        fn debit(&self, _: &str, _: u64, _: Option<u64>) {
            let end = Instant::now() + Duration::from_secs(10);
            while !self.signal.load(Ordering::SeqCst) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            self.debited.store(self.signal.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        fn reset(&self) {}
    }
    let (signal, debited) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
    let pause = HitPause::new();
    let r = rig(RigOpts {
        exe: counting_exe,
        cache: true,
        hit_pause: Some(pause.clone()),
        backend: Some(Arc::new(Blocking { signal: signal.clone(), debited: debited.clone() })),
        ..RigOpts::default()
    });
    // Warm the cache, then a hit armed by a deploy whose future is dropped after the hit's open: its charge is
    // handed off the worker.
    let body = wat_unique(50);
    assert_eq!(deploy(&r.st, "alice", &body, Some(Duration::from_secs(30))).await.status, StatusCode::CREATED);
    let before = pause.entered();
    let st = r.st.clone();
    let hit = tokio::spawn(async move { deploy(&st, "alice", &body, Some(Duration::from_secs(30))).await.status });
    until("the hit was opened", Duration::from_secs(5), || pause.entered() > before).await;
    hit.abort();
    let _ = hit.await;
    // This task runs on the one worker. It can only run, and so signal, if the debit is not on the worker.
    tokio::time::sleep(Duration::from_millis(100)).await;
    signal.store(true, Ordering::SeqCst);
    until("the debit ended", Duration::from_secs(3), || debited.load(Ordering::SeqCst)).await;
}

// ------------------------------------------------- the slot outlives the future (U18, the sub-cells)

pub(crate) fn cwasm_entries(dir: &Path) -> usize {
    fn walk(p: &Path, n: &mut usize) {
        for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(&path, n);
            } else if path.extension().is_some_and(|x| x == "cwasm") {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    walk(&dir.join("cc"), &mut n);
    n
}

async fn t1b_u18_a_drop_between_the_grant_and_the_spawn_spawns_nothing_and_the_slot_goes_to_the_next_waiter() {
    let gate = StageGate::new();
    gate.hold();
    let r = rig(RigOpts {
        fuel_cap: Some(50_000_000),
        gates: vec![(GateStage::AfterGrant, gate.clone())],
        ..RigOpts::default()
    });
    let s1 = r.st.clone();
    let first =
        tokio::spawn(async move { deploy(&s1, "alice", &wat_unique(70), Some(Duration::from_secs(30))).await.status });
    until("the first deploy holds the slot, parked before its spawn", Duration::from_secs(5), || gate.entered() == 1)
        .await;
    let s2 = r.st.clone();
    let second =
        tokio::spawn(async move { deploy(&s2, "bob", &wat_unique(71), Some(Duration::from_secs(30))).await.status });
    until("the second deploy is queued", CHILD_WAIT, || r.sched.waiting() == 1).await;
    assert_eq!(
        (r.sched.running(), r.sched.waiting()),
        (1, 1),
        "one slot held by the parked first deploy, the second waits"
    );
    first.abort();
    let _ = first.await;
    assert_eq!(r.sched.running(), 1, "the slot stays with the driver until it has seen the cancel");
    gate.release();
    until("the second deploy's child spawned", Duration::from_secs(5), || read_lines(&r.dir.path().join("COUNT")) == 1)
        .await;
    assert_eq!(r.sched.waiting(), 0, "the slot went to the next waiter");
    assert!(!exceeded(&r, "alice"), "nothing ran for the first deploy, so nothing is charged");
    second.abort();
    let _ = second.await;
    until("the slot is free", Duration::from_secs(2), || r.sched.running() == 0).await;
}

async fn t1b_u18_a_drop_before_an_ok_frames_hand_off_writes_no_cache_entry_and_returns_slot_and_charge() {
    let gate = StageGate::new();
    gate.hold();
    let r = rig(RigOpts {
        exe: counting_exe,
        cache: true,
        fuel_cap: Some(100_000_000),
        gates: vec![(GateStage::BeforeHandoff, gate.clone())],
        ..RigOpts::default()
    });
    let body = wat_unique(72);
    let st = r.st.clone();
    let b = body.clone();
    let first = tokio::spawn(async move { deploy(&st, "alice", &b, Some(Duration::from_secs(60))).await.status });
    until("the compile answered and the driver is parked before the hand-off", Duration::from_secs(20), || {
        gate.entered() == 1
    })
    .await;
    first.abort();
    let _ = first.await;
    gate.release();
    until("the slot is free", Duration::from_secs(3), || r.sched.running() == 0).await;
    assert_eq!(cwasm_entries(r.dir.path()), 0, "a cancelled request leaves no cache entry");
    assert!(!exceeded(&r, "alice"), "one child ran, one charge: below the two-charge cap");
    let again = deploy(&r.st, "alice", &body, Some(Duration::from_secs(60))).await;
    assert_eq!(again.status, StatusCode::CREATED, "{}", again.text);
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 2, "nothing was cached, so the second deploy compiled again");
    assert!(exceeded(&r, "alice"), "the cancelled compile was charged exactly once (two charges reach the cap)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u16_free_admission_drop_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u16_free_refusals_spawn_no_child_and_are_not_charged,
        t1b_u16_an_admission_refusal_is_free_however_often_it_is_retried,
        t1b_u18_a_drop_between_the_grant_and_the_spawn_spawns_nothing_and_the_slot_goes_to_the_next_waiter,
        t1b_u18_a_drop_before_an_ok_frames_hand_off_writes_no_cache_entry_and_returns_slot_and_charge,
    );
}

async fn t1b_u18_a_drop_during_the_hand_off_finishes_it_holds_the_slot_and_charges_once() {
    let gate = StageGate::new();
    gate.hold();
    let r = rig(RigOpts {
        exe: counting_exe,
        cache: true,
        fuel_cap: Some(100_000_000),
        gates: vec![(GateStage::DuringHandoff, gate.clone())],
        ..RigOpts::default()
    });
    let body = wat_unique(73);
    let st = r.st.clone();
    let b = body.clone();
    let first = tokio::spawn(async move { deploy(&st, "alice", &b, Some(Duration::from_secs(60))).await.status });
    until("the driver is inside the hand-off", Duration::from_secs(20), || gate.entered() == 1).await;
    first.abort();
    let _ = first.await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(r.sched.running(), 1, "the slot is held until the hand-off ends");
    gate.release();
    until("the slot is free", Duration::from_secs(3), || r.sched.running() == 0).await;
    assert_eq!(cwasm_entries(r.dir.path()), 1, "the hand-off finished: the entry is written");
    assert!(!exceeded(&r, "alice"), "charged once so far");
    let hit = deploy(&r.st, "alice", &body, Some(Duration::from_secs(60))).await;
    assert_eq!(hit.status, StatusCode::CREATED, "{}", hit.text);
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 1, "the second deploy is a cache hit");
    assert!(exceeded(&r, "alice"), "the dropped deploy was charged once, the hit once: two charges");
}

async fn t1b_u18_a_driver_panic_after_the_spawn_reaps_before_the_next_grant_and_charges_once() {
    driver_panic_after_the_spawn(sleeper_exe, 74).await;
}

/// A child slow to start is still counted before the injected panic kills it.
async fn t1b_u18_a_driver_panic_after_a_slow_starting_child_still_counts_the_spawn() {
    driver_panic_after_the_spawn(slow_start_sleeper_exe, 86).await;
}

async fn driver_panic_after_the_spawn(exe: fn(&Path) -> PathBuf, seed: usize) {
    let (gate, flag) = (StageGate::new(), Arc::new(AtomicBool::new(true)));
    gate.hold();
    let r = rig(RigOpts {
        exe,
        fuel_cap: Some(100_000_000),
        gates: vec![(GateStage::AfterGrant, gate.clone())],
        panic_after_spawn: Some(flag),
        ..RigOpts::default()
    });
    let (s1, s2) = (r.st.clone(), r.st.clone());
    let first =
        tokio::spawn(async move { deploy(&s1, "alice", &wat_unique(seed), Some(Duration::from_secs(30))).await });
    until("the first deploy holds the slot", CHILD_WAIT, || gate.entered() == 1).await;
    let second =
        tokio::spawn(async move { deploy(&s2, "bob", &wat_unique(seed + 1), Some(Duration::from_secs(30))).await });
    until("the second deploy is queued", CHILD_WAIT, || r.sched.waiting() == 1).await;
    gate.release();
    let first = first.await.unwrap();
    assert!(
        first.status.is_server_error(),
        "a driver panic is a server error, not a hang: {} {}",
        first.status,
        first.text
    );
    let first_pid = pids(r.dir.path()).first().copied();
    assert!(
        first_pid.is_some_and(|p| spawn_counted(r.dir.path(), p)),
        "the first child was killed before it was counted"
    );
    until("the second child spawned", CHILD_WAIT, || read_lines(&r.dir.path().join("COUNT")) == 2).await;
    assert_eq!(
        read_lines(&r.dir.path().join("ALIVE")),
        0,
        "the first child was reaped before the second was granted the slot"
    );
    let second = second.await.unwrap();
    assert!(second.status.is_server_error());
    until("the slot is free", Duration::from_secs(2), || r.sched.running() == 0).await;
    assert!(!exceeded(&r, "alice"), "the panicked compile was charged once, not twice");
}

async fn t1b_u16_a_spawn_that_fails_with_eagain_is_503_free_and_returns_the_slot() {
    let r = rig(RigOpts { fuel_cap: Some(50_000_000), spawn_errno: Some(11), ..RigOpts::default() });
    let reply = deploy(&r.st, "alice", &wat_unique(76), Some(Duration::from_secs(30))).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.text);
    assert!(reply.headers.contains_key(header::RETRY_AFTER));
    assert_eq!(read_lines(&r.dir.path().join("COUNT")), 0, "nothing ran");
    assert!(!exceeded(&r, "alice"), "a spawn that ran nothing is not charged");
    assert_eq!(r.sched.running(), 0, "the slot came back");
}

// --------------------------------------------- authorization answers before admission (U16, R2)

/// `alice` owns `verb`; the rig's compile runs in the real child.
async fn owned_verb(r: &Rig, verb: &str) {
    let reply = deploy_at(&r.st, "alice", verb, &wat_unique(80), Some(Duration::from_secs(60))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
}

async fn t1b_u16_a_non_writers_refused_compile_answers_403_not_400_and_is_charged() {
    let r = rig(RigOpts { exe: counting_exe, fuel_cap: Some(50_000_000), ..RigOpts::default() });
    owned_verb(&r, "t1b/own1:run").await;
    let reply = deploy_at(&r.st, "bob", "t1b/own1:run", &tables(100), Some(Duration::from_secs(60))).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "the authorization answer comes first: {}", reply.text);
    assert!(exceeded(&r, "bob"), "the compile ran, so the non-writer is charged");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u18_drop_driver_spawn_writers_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u18_a_drop_during_the_hand_off_finishes_it_holds_the_slot_and_charges_once,
        t1b_u18_a_driver_panic_after_the_spawn_reaps_before_the_next_grant_and_charges_once,
        t1b_u18_a_driver_panic_after_a_slow_starting_child_still_counts_the_spawn,
        t1b_u16_a_spawn_that_fails_with_eagain_is_503_free_and_returns_the_slot,
        t1b_u16_a_non_writers_refused_compile_answers_403_not_400_and_is_charged,
    );
}

async fn t1b_u16_a_non_writers_admission_refusals_answer_403_not_429_or_503_and_are_not_charged() {
    // Each of alice and bob pays one legitimate setup charge, and the cap is exactly two: one wrong charge to
    // either of them trips it.
    let r = rig(RigOpts { exe: counting_exe, fuel_cap: Some(2 * 50_000_000), cpu_seconds: 2, ..RigOpts::default() });
    owned_verb(&r, "t1b/own2:run").await;
    let own = deploy_at(&r.st, "bob", "t1b/bobs:run", &wat_unique(79), Some(Duration::from_secs(60))).await;
    assert_eq!(own.status, StatusCode::CREATED, "{}", own.text);
    assert!(!exceeded(&r, "alice") && !exceeded(&r, "bob"), "one setup charge each is under the cap");
    let _held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
    // No slot before the deadline minus the CPU limit: 503 for a writer, 403 for a non-writer.
    let writer = deploy_at(&r.st, "alice", "t1b/own2:run", &wat_unique(81), Some(Duration::from_millis(1500))).await;
    assert_eq!(
        writer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the intercept fired: the slot is really unavailable: {}",
        writer.text
    );
    let late = deploy_at(&r.st, "bob", "t1b/own2:run", &wat_unique(82), Some(Duration::from_millis(1500))).await;
    assert_eq!(late.status, StatusCode::FORBIDDEN, "{}", late.text);
    // A full queue: 429 for a writer's fresh verb, 403 for a non-writer's replacement.
    let mut waiting = Vec::new();
    for i in 0..8 {
        let st = r.st.clone();
        waiting.push(tokio::spawn(async move {
            deploy(&st, "bob", &wat_unique(90 + i), Some(Duration::from_secs(60))).await.status
        }));
    }
    until("bob's queue is full", Duration::from_secs(5), || r.sched.waiting() == 8).await;
    let fresh = deploy(&r.st, "bob", &wat_unique(99), Some(Duration::from_secs(60))).await;
    assert_eq!(
        fresh.status,
        StatusCode::TOO_MANY_REQUESTS,
        "the intercept fired: the queue is really full: {}",
        fresh.text
    );
    let replace = deploy_at(&r.st, "bob", "t1b/own2:run", &wat_unique(98), Some(Duration::from_secs(60))).await;
    assert_eq!(replace.status, StatusCode::FORBIDDEN, "{}", replace.text);
    assert!(!exceeded(&r, "bob"), "no admission refusal is charged");
    for w in waiting {
        w.abort();
    }
    // Nothing was charged to alice either: her next deploy runs, and the one after it meets her cap.
    drop(_held);
    until("the queue is empty", Duration::from_secs(5), || r.sched.waiting() == 0).await;
    let next = deploy_at(&r.st, "alice", "t1b/own2:run", &wat_unique(83), Some(Duration::from_secs(60))).await;
    assert_eq!(next.status, StatusCode::CREATED, "alice was not charged for the refusals: {}", next.text);
    let over = deploy_at(&r.st, "alice", "t1b/own2:run", &wat_unique(84), Some(Duration::from_secs(60))).await;
    assert_eq!(over.status, StatusCode::TOO_MANY_REQUESTS, "{}", over.text);
}

// ------------------------------------------------- a `readers:` matcher whose store read failed (ADR-0108 D7)

/// Alice's verb at `verb`, whose `write` list is `write`.
async fn readers_written_verb(r: &Rig, verb: &str, write: &str) {
    owned_verb(r, verb).await;
    let wait = Some(Duration::from_secs(60));
    let uri = format!("/act/{verb}/policy");
    let body = format!(r#"{{"write":{write}}}"#).into_bytes();
    let reply = call(&r.st, "alice", "PUT", &uri, "application/json", body, wait).await;
    assert!(reply.status.is_success(), "setup: the policy: {}", reply.text);
}

/// Alice's object at `path`, readable by `read`.
async fn readers_object(r: &Rig, path: &str, read: &str) {
    let body = format!(r#"{{"$policy":{{"read":{read},"write":["owner"],"delete":["owner"]}}}}"#).into_bytes();
    let wait = Some(Duration::from_secs(60));
    let reply = call(&r.st, "alice", "PUT", &format!("/act/{path}"), "application/json", body, wait).await;
    assert!(reply.status.is_success(), "setup: the readers object: {}", reply.text);
}

/// The two requests that replace a verb's code, as `(route name, method, URI)`.
fn replacing_writes(verb: &str) -> [(&'static str, &'static str, String); 2] {
    [
        ("deploy", "POST", format!("/act/modules?verb={verb}&kind=action&wall_ms=30000")),
        ("PUT code", "PUT", format!("/act/{verb}/code")),
    ]
}

/// A request with no credential.
async fn anonymous_call(st: &Arc<AppState>, method: &str, uri: &str, ct: &str, body: Vec<u8>) -> Reply {
    let mut req = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ct);
    req = req.header(header::HOST, "localhost");
    let mut req = req.body(Body::from(body)).unwrap();
    req.extensions_mut().insert(RequestDeadline(Instant::now() + Duration::from_secs(60)));
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Reply { status, headers, text: String::from_utf8_lossy(&b).into_owned() }
}

fn assert_undecided(what: &str, reply: &Reply) {
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{what}: {}", reply.text);
    assert!(reply.headers.contains_key("retry-after"), "{what}: {:?}", reply.headers);
    assert!(reply.text.contains("\"restact_code\":\"unavailable\""), "{what}: {}", reply.text);
}

fn reads_of_object(store: &crate::tests::fault_store_tests::FaultStore, path: &str) -> usize {
    store.recorded_reads().iter().filter(|(op, p, _)| *op == "get_attrs" && p == path).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacing_deploy_whose_readers_read_failed_is_503_and_changes_nothing() {
    let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let r = rig(RigOpts { exe: counting_exe, cpu_seconds: 30, store: Some(store.clone()), ..RigOpts::default() });
    let wait = Some(Duration::from_secs(60));
    readers_object(&r, "t2352dacl", r#"["public"]"#).await;
    readers_written_verb(&r, "t2352d/a:run", r#"["readers:t2352dacl"]"#).await;

    let spawned = || read_lines(&r.dir.path().join("COUNT"));
    let before = spawned();
    let healthy = deploy_at(&r.st, "bob", "t2352d/a:run", &wat_unique(91), wait).await;
    assert!(healthy.status.is_success(), "control: bob replaces the code: {}", healthy.text);
    assert_eq!(spawned(), before + 1, "the intercept fired: a replacement compiles in the counted child");
    let code_tag = || async {
        let reply = call(&r.st, "alice", "GET", "/act/t2352d/a:run/code", "application/wasm", Vec::new(), wait).await;
        assert_eq!(reply.status, StatusCode::OK, "the stored code: {}", reply.text);
        reply.headers.get("etag").expect("an entity tag").clone()
    };
    let stored = code_tag().await;

    store.fail_get_attrs("t2352dacl");
    let fired = store.injected();
    for (what, method, uri) in replacing_writes("t2352d/a:run") {
        let reply = call(&r.st, "bob", method, &uri, "application/wasm", wat_unique(92), wait).await;
        assert_undecided(what, &reply);
    }
    assert!(store.injected() > fired, "the fault was never hit");
    assert_eq!(code_tag().await, stored, "the stored code is unchanged");

    // Under authentication an anonymous write is refused before any policy is read.
    store.record_reads();
    let compiled = spawned();
    for (what, method, uri) in replacing_writes("t2352d/a:run") {
        let reply = anonymous_call(&r.st, method, &uri, "application/wasm", wat_unique(93)).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "anonymous {what}: {}", reply.text);
    }
    assert_eq!(reads_of_object(&store, "t2352dacl"), 0, "no read for an anonymous write under authentication");
    assert_eq!(spawned(), compiled, "nothing compiles for it");
}

/// Without authentication every caller is anonymous, and a write the gate will refuse compiles nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacing_deploy_whose_readers_read_failed_compiles_nothing_for_an_anonymous_caller() {
    let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let Rig { st, dir, sched } =
        rig(RigOpts { exe: counting_exe, cpu_seconds: 30, store: Some(store.clone()), ..RigOpts::default() });
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.jwt_secret = None;
    let r = Rig { st: Arc::new(st), dir, sched };

    for (verb, write) in [("t2352e/a:run", r#"["readers:t2352eacl"]"#), ("t2352e/b:run", r#"["readers:t2352egone"]"#)] {
        let uri = format!("/act/modules?verb={verb}&kind=action&wall_ms=30000");
        let born = anonymous_call(&r.st, "POST", &uri, "application/wasm", wat_unique(94)).await;
        assert_eq!(born.status, StatusCode::CREATED, "setup: {}", born.text);
        let body = format!(r#"{{"write":{write}}}"#).into_bytes();
        let set = anonymous_call(&r.st, "PUT", &format!("/act/{verb}/policy"), "application/json", body).await;
        assert!(set.status.is_success(), "setup: the policy: {}", set.text);
    }
    let acl = br#"{"$policy":{"read":["public"],"write":["public"],"delete":["public"]}}"#.to_vec();
    let put = anonymous_call(&r.st, "PUT", "/act/t2352eacl", "application/json", acl).await;
    assert!(put.status.is_success(), "setup: the readers object: {}", put.text);

    let spawned = || read_lines(&r.dir.path().join("COUNT"));
    let before = spawned();
    for (what, method, uri) in replacing_writes("t2352e/b:run") {
        let reply = anonymous_call(&r.st, method, &uri, "application/wasm", wat_unique(95)).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "refused {what}: {}", reply.text);
    }
    assert_eq!(spawned(), before, "nothing compiles for a refused write");

    store.fail_get_attrs("t2352eacl");
    let fired = store.injected();
    for (what, method, uri) in replacing_writes("t2352e/a:run") {
        let reply = anonymous_call(&r.st, method, &uri, "application/wasm", wat_unique(96)).await;
        assert_undecided(what, &reply);
    }
    assert!(store.injected() > fired, "the fault was never hit");
    assert_eq!(spawned(), before, "nothing compiles for a write that could not be decided");
}

/// Reads of the named object per request by a signed-in caller: one for the deploy route's gate, and two for
/// `PUT :verb/code`, which checks before it prepares the code and again at the gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacing_deploy_whose_readers_read_is_healthy_adds_no_store_read() {
    let store = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let r = rig(RigOpts { exe: counting_exe, cpu_seconds: 30, store: Some(store.clone()), ..RigOpts::default() });
    let wait = Some(Duration::from_secs(60));
    readers_object(&r, "t2352fopen", r#"["public"]"#).await;
    readers_object(&r, "t2352fshut", r#"["owner"]"#).await;

    let cells = [
        ("admitted by readers", r#"["readers:t2352fopen"]"#, "t2352fopen", true),
        ("refused by readers", r#"["readers:t2352fshut"]"#, "t2352fshut", false),
        ("readers admits before a later rule", r#"["readers:t2352fopen","sub:bob"]"#, "t2352fopen", true),
        ("readers refuses before a later rule", r#"["readers:t2352fshut","sub:bob"]"#, "t2352fshut", true),
    ];
    let mut seen = Vec::new();
    let mut want = Vec::new();
    for (i, (cell, write, object, admitted)) in cells.into_iter().enumerate() {
        let verb = format!("t2352f/{i}:run");
        readers_written_verb(&r, &verb, write).await;
        for (route, method, uri) in replacing_writes(&verb) {
            store.record_reads();
            let reply = call(&r.st, "bob", method, &uri, "application/wasm", wat_unique(100 + i), wait).await;
            seen.push((cell, route, reads_of_object(&store, object)));
            assert_eq!(reply.status.is_success(), admitted, "{cell}, {route}: {} {}", reply.status, reply.text);
            if !admitted {
                assert_eq!(reply.status, StatusCode::FORBIDDEN, "{cell}, {route}: {}", reply.text);
            }
            want.push((cell, route, if route == "PUT code" { 2 } else { 1 }));
        }
    }
    assert_eq!(seen, want);
}

// ------------------------------------------------- the size ceiling answers before any compile

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_a_code_put_over_the_module_ceiling_starts_no_compile() {
    let r = rig(RigOpts { exe: counting_exe, cpu_seconds: 30, ..RigOpts::default() });
    owned_verb(&r, "t1bbig/a:run").await;
    let spawned = || read_lines(&r.dir.path().join("COUNT"));
    let put = |body: Vec<u8>| {
        let st = r.st.clone();
        async move {
            let wait = Some(Duration::from_secs(60));
            call(&st, "alice", "PUT", "/act/t1bbig/a:run/code", "application/wasm", body, wait).await
        }
    };
    let before = spawned();
    let small = put(wat_unique(85)).await;
    assert_eq!(small.status, StatusCode::NO_CONTENT, "{}", small.text);
    assert_eq!(spawned(), before + 1, "the intercept fired: a replacement compiles in the counted child");
    let reply = put(vec![0; 10 * 1024 * 1024 + 1]).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", reply.text);
    assert_eq!(spawned(), before + 1, "no compile is started for an oversized upload");
}

// ------------------------------------------------- a source upload's charge (U16, the ledger cells)

fn js_rig(o: RigOpts) -> Option<Rig> {
    if !Path::new(env!("CARGO_MANIFEST_DIR")).join(JS_RUNNER).exists() {
        eprintln!("SKIP: js_runner.wasm not built");
        return None;
    }
    Some(rig(RigOpts { exe: counting_exe, js: true, cpu_seconds: 30, ..o }))
}

async fn deploy_js(st: &Arc<AppState>, who: &str, verb: &str) -> Reply {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?verb={verb}&kind=action&lang=text/javascript&wall_ms=30000"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .body(Body::from("export default () => 1"))
        .unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Reply { status, headers, text: String::from_utf8_lossy(&b).into_owned() }
}

async fn t1b_u16_a_source_upload_that_reaches_validation_is_charged_once() {
    let Some(r) = js_rig(RigOpts { fuel_cap: Some(100_000_000), ..RigOpts::default() }) else { return };
    let one = deploy_js(&r.st, "alice", "t1b/js1:run").await;
    assert_eq!(one.status, StatusCode::CREATED, "{}", one.text);
    assert!(!exceeded(&r, "alice"), "one upload is one charge, not the closure's ledger and the compile charge both");
    let two = deploy_js(&r.st, "alice", "t1b/js2:run").await;
    assert_eq!(two.status, StatusCode::CREATED, "{}", two.text);
    assert!(exceeded(&r, "alice"), "two uploads are two charges");
}

async fn t1b_u16_a_source_upload_dropped_during_validation_is_charged_once_when_the_closure_ends() {
    let gate = StageGate::new();
    gate.hold();
    let Some(r) = js_rig(RigOpts {
        fuel_cap: Some(100_000_000),
        gates: vec![(GateStage::InClosure, gate.clone())],
        ..RigOpts::default()
    }) else {
        return;
    };
    let st = r.st.clone();
    let first = tokio::spawn(async move { deploy_js(&st, "alice", "t1b/js3:run").await.status });
    until("the validation run is in the closure", Duration::from_secs(10), || gate.entered() == 1).await;
    first.abort();
    let _ = first.await;
    gate.release();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(!exceeded(&r, "alice"), "one charge for the dropped upload, not two");
    let next = deploy_js(&r.st, "alice", "t1b/js4:run").await;
    assert_eq!(next.status, StatusCode::CREATED, "{}", next.text);
    assert!(exceeded(&r, "alice"), "the dropped upload was charged exactly once: with the next one, two charges");
}

// ------------------------------------------------------- negative cache and the count (U10)

async fn t1b_u10_a_cached_sha_is_accepted_after_the_count_limit_is_lowered_and_spawns_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let o = RigOpts { exe: counting_exe, cache: true, ..RigOpts::default() };
    let body = wat_unique(61);
    let mk = |limit: Option<usize>| {
        let exec = exec_for(dir.path(), &o, limit);
        let st = crate::tests::http_tests::mk_state(
            Arc::new(exec),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        );
        Arc::new(Arc::try_unwrap(st).unwrap_or_else(|_| panic!("shared")))
    };
    let (open, lowered) = (mk(None), mk(Some(1)));
    assert_eq!(deploy(&open, "alice", &body, Some(Duration::from_secs(60))).await.status, StatusCode::CREATED);
    assert_eq!(read_lines(&dir.path().join("COUNT")), 1);
    let again = deploy(&lowered, "alice", &body, Some(Duration::from_secs(60))).await;
    assert_eq!(
        again.status,
        StatusCode::CREATED,
        "a hit compiles nothing, so the lowered count does not apply: {}",
        again.text
    );
    assert_eq!(read_lines(&dir.path().join("COUNT")), 1, "no child for a cache hit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u16_writers_source_upload_cached_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u16_a_non_writers_admission_refusals_answer_403_not_429_or_503_and_are_not_charged,
        t1b_u16_a_source_upload_that_reaches_validation_is_charged_once,
        t1b_u16_a_source_upload_dropped_during_validation_is_charged_once_when_the_closure_ends,
        t1b_u10_a_cached_sha_is_accepted_after_the_count_limit_is_lowered_and_spawns_no_child,
    );
}

// ------------------------------------------------------------- a cache hit never blocks a worker (U20)

async fn t1b_u20_parked_cache_hits_leave_the_runtime_free() {
    let pause = HitPause::new();
    let r = rig(RigOpts { exe: counting_exe, cache: true, hit_pause: Some(pause.clone()), ..RigOpts::default() });
    let body = wat_unique(60);
    assert_eq!(
        deploy(&r.st, "alice", &body, Some(Duration::from_secs(60))).await.status,
        StatusCode::CREATED,
        "warms the cache"
    );
    pause.hold();
    let before = pause.entered();
    let mut hits = Vec::new();
    for _ in 0..4 {
        let (st, b) = (r.st.clone(), body.clone());
        hits.push(tokio::spawn(async move { deploy(&st, "alice", &b, Some(Duration::from_secs(60))).await.status }));
    }
    until("all four hits are parked", Duration::from_secs(5), || pause.entered() >= before + 4).await;
    let start = Instant::now();
    tokio::spawn(async {}).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "a ping on the same runtime finishes while the hits are parked: {:?}",
        start.elapsed()
    );
    pause.release();
    for h in hits {
        assert_eq!(h.await.unwrap(), StatusCode::CREATED);
    }
}

// ------------------------------------------------------------------ isolation needs the cache (Q7)

fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| (*v).to_string())
}

fn t1b_q7_isolation_with_the_cache_off_is_a_boot_refusal_naming_both_variables() {
    let dir = tempfile::tempdir().unwrap();
    let blocked = dir.path().join("file");
    std::fs::write(&blocked, b"x").unwrap();
    let blocked = blocked.join("root"); // a root that cannot be created
    let blocked_s = blocked.to_string_lossy().into_owned();
    let cases: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("the cache set off", vec![("RESTACT_ISOLATION", "process"), ("RESTACT_COMPILE_CACHE_DIR", "off")]),
        ("no HOME and no XDG_CACHE_HOME", vec![("RESTACT_ISOLATION", "process")]),
        (
            "a root that cannot be created",
            vec![("RESTACT_ISOLATION", "process"), ("RESTACT_COMPILE_CACHE_DIR", blocked_s.as_str())],
        ),
    ];
    for (what, env) in cases {
        let e = CompileCacheConfig::resolve(lookup(&env)).err().unwrap_or_else(|| panic!("{what}: must refuse boot"));
        assert!(
            e.contains("RESTACT_ISOLATION") && e.contains("RESTACT_COMPILE_CACHE_DIR"),
            "{what}: names both variables: {e}"
        );
    }
}

fn t1b_q7_the_cache_off_without_isolation_still_boots_and_isolation_with_a_cache_still_boots() {
    assert!(CompileCacheConfig::resolve(lookup(&[("RESTACT_COMPILE_CACHE_DIR", "off")])).expect("not fatal").is_none());
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("cc").to_string_lossy().into_owned();
    let on = CompileCacheConfig::resolve(lookup(&[
        ("RESTACT_ISOLATION", "process"),
        ("RESTACT_COMPILE_CACHE_DIR", root.as_str()),
    ]));
    assert!(on.expect("not fatal").is_some());
}

#[test]
fn t1b_u10_negative_isolation_cache_cases() {
    crate::tests::test_support::run_cases!(
        t1b_u10_negative_cache_keeps_refused_forever_memory_ten_minutes_and_never_cpu,
        t1b_q7_isolation_with_the_cache_off_is_a_boot_refusal_naming_both_variables,
        t1b_q7_the_cache_off_without_isolation_still_boots_and_isolation_with_a_cache_still_boots,
    );
}

// ======================================================================= verb-property writes
//
// Code replace, rollback and a policy write on a Wasm verb resolve their compile the way a deploy does
// (ADR-0164 D4): a plan hop with no permit and no lock, the compile through the scheduler under the
// caller's key and the request deadline, then the permit and the locked commit. Every cell below drives the
// real router. They need no API beyond the seams above; each fails today because the write compiles
// inside its permit (or under its locks) and never through the scheduler.

/// The real child behind a spawn counter that counts each spawn; with `<dir>/SLOW` present it runs until killed.
/// The child checks its parent pid, so the wrapper must `exec` it.
fn probe_exe(dir: &Path) -> PathBuf {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    let exe = dir.join("probe.sh");
    let d = dir.display();
    script(
        &exe,
        &format!(
            "#!/bin/sh\necho s >> {d}/COUNT\nif [ -e {d}/SLOW ]; then echo $$ >> {d}/PIDS; exec sleep 30; fi\nexec {r}\n",
            r = real.display()
        ),
    );
    exe
}

fn spawns(r: &Rig) -> usize {
    read_lines(&r.dir.path().join("COUNT"))
}

fn vname() -> String {
    format!("t1c{}:run", uniq("v").replace('-', ""))
}

pub(crate) async fn call(
    st: &Arc<AppState>,
    who: &str,
    method: &str,
    uri: &str,
    ct: &str,
    body: Vec<u8>,
    deadline: Option<Duration>,
) -> Reply {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
        .body(Body::from(body))
        .unwrap();
    if let Some(d) = deadline {
        req.extensions_mut().insert(RequestDeadline(Instant::now() + d));
    }
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Reply { status, headers, text: String::from_utf8_lossy(&b).into_owned() }
}

const POLICY_BODY: &str = r#"{"write":["owner"]}"#;

#[derive(Clone, Copy, Debug)]
enum Write {
    Code,
    Rollback,
    Policy,
}

impl Write {
    const ALL: [Write; 3] = [Write::Code, Write::Rollback, Write::Policy];
}

/// `alice` owns `verb` with `a` as an earlier version and `b` live, so a rollback to `a` is possible.
async fn verb_with_history(r: &Rig, verb: &str, a: usize, b: usize) {
    let first = deploy_at(&r.st, "alice", verb, &wat_unique(a), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let second = call(
        &r.st,
        "alice",
        "PUT",
        &format!("/act/{verb}/code"),
        "application/wasm",
        wat_unique(b),
        Some(Duration::from_secs(60)),
    )
    .await;
    assert!(second.status.is_success(), "setup replace: {} {}", second.status, second.text);
}

/// The write itself: code replace uploads `wat_unique(fresh)`, a rollback names version `a`, a policy write sends a body.
async fn write(
    st: &Arc<AppState>,
    who: &str,
    w: Write,
    verb: &str,
    a: usize,
    fresh: usize,
    deadline: Option<Duration>,
) -> Reply {
    match w {
        Write::Code => {
            call(st, who, "PUT", &format!("/act/{verb}/code"), "application/wasm", wat_unique(fresh), deadline).await
        }
        Write::Rollback => {
            let sha = crate::store::sha256_hex(&wat_unique(a));
            call(
                st,
                who,
                "POST",
                &format!("/act/{verb}/rollback"),
                "application/json",
                format!(r#"{{"sha256":"{sha}"}}"#).into_bytes(),
                deadline,
            )
            .await
        }
        Write::Policy => {
            call(
                st,
                who,
                "PUT",
                &format!("/act/{verb}/policy"),
                "application/json",
                POLICY_BODY.as_bytes().to_vec(),
                deadline,
            )
            .await
        }
    }
}

/// Whether the verb's critical section is free right now (the key a write takes under its locks).
async fn verb_key_free(st: &Arc<AppState>, verb: &str) -> bool {
    let (st, verb) = (st.clone(), verb.to_string());
    let probe = tokio::task::spawn_blocking(move || {
        crate::management::verb_section(&*st.coordinator, None, &[], &verb, || ()).is_ok()
    });
    matches!(tokio::time::timeout(Duration::from_secs(1), probe).await, Ok(Ok(true)))
}

fn fault_rig(o: RigOpts) -> (Rig, Arc<crate::tests::fault_store_tests::FaultStore>) {
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    (rig(RigOpts { store: Some(fs.clone()), ..o }), fs)
}

async fn t1c_u17_a_property_write_waits_for_its_slot_holding_no_permit_no_lock_and_no_child_and_reads_no_blob() {
    for w in Write::ALL {
        let (r, fs) = fault_rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
        let verb = vname();
        verb_with_history(&r, &verb, 200, 201).await;
        let (base, blobs) = (spawns(&r), fs.blob_reads());
        let held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
        let (st, v) = (r.st.clone(), verb.clone());
        let pending =
            tokio::spawn(async move { write(&st, "alice", w, &v, 200, 202, Some(Duration::from_secs(60))).await });
        until(
            &format!("{w:?}: the write waits in the scheduler (it compiles outside its permit)"),
            Duration::from_secs(4),
            || r.sched.waiting() == 1,
        )
        .await;
        assert_eq!(spawns(&r), base, "{w:?}: no child while the slot is held by another");
        assert_eq!(r.st.wasm_limiter.available_permits(), 256, "{w:?}: a waiting write holds no wasm permit");
        assert!(
            verb_key_free(&r.st, &verb).await,
            "{w:?}: a waiting write holds neither the verb key nor the anchor's lock"
        );
        assert_eq!(fs.blob_reads(), blobs, "{w:?}: the stored blob is read only once the slot is granted");
        drop(held);
        let reply = pending.await.unwrap();
        assert!(reply.status.is_success(), "{w:?}: {} {}", reply.status, reply.text);
        assert_eq!(spawns(&r), base + 1, "{w:?}: exactly one compile ran for the write");
    }
}

async fn t1c_u17_no_property_write_compiles_under_the_verb_key() {
    // Another writer holds the verb key. A write whose compile ran under the lock could not start its child; one
    // that plans first compiles beside the holder and waits for the key only to commit.
    for w in Write::ALL {
        let r = rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
        let verb = vname();
        verb_with_history(&r, &verb, 210, 211).await;
        let base = spawns(&r);
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
        let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
        let (st, v) = (r.st.clone(), verb.clone());
        let holder = std::thread::spawn(move || {
            crate::management::verb_section(&*st.coordinator, None, &[], &v, || {
                in_tx.send(()).unwrap();
                let _ = hold_rx.recv_timeout(Duration::from_secs(60));
            })
            .unwrap();
        });
        in_rx.recv_timeout(Duration::from_secs(5)).expect("the holder took the verb key");
        let (st, v) = (r.st.clone(), verb.clone());
        let pending =
            tokio::spawn(async move { write(&st, "alice", w, &v, 210, 212, Some(Duration::from_secs(60))).await });
        until(
            &format!("{w:?}: the child spawned while another writer held the verb key"),
            Duration::from_secs(20),
            || spawns(&r) == base + 1,
        )
        .await;
        hold_tx.send(()).unwrap();
        holder.join().unwrap();
        let reply = pending.await.unwrap();
        assert!(reply.status.is_success(), "{w:?}: {} {}", reply.status, reply.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1b_u20_parked_property_write_cases() {
    crate::tests::test_support::run_async_cases!(
        t1b_u20_parked_cache_hits_leave_the_runtime_free,
        t1c_u17_a_property_write_waits_for_its_slot_holding_no_permit_no_lock_and_no_child_and_reads_no_blob,
        t1c_u17_no_property_write_compiles_under_the_verb_key,
    );
}

async fn t1c_u17_a_policy_write_on_a_cached_verb_takes_no_slot_and_reads_no_blob() {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache: true, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(220), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let (base, blobs) = (spawns(&r), fs.blob_reads());
    let _held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
    let reply = write(&r.st, "alice", Write::Policy, &verb, 0, 0, Some(Duration::from_secs(5))).await;
    assert!(
        reply.status.is_success(),
        "a cache hit needs no slot, so a held slot does not stop it: {} {}",
        reply.status,
        reply.text
    );
    assert_eq!(r.sched.waiting(), 0, "the write never queued");
    assert_eq!(spawns(&r), base, "no child");
    assert_eq!(fs.blob_reads(), blobs, "the plan names the bytes by digest and the cache hit opens them: no blob read");
}

async fn t1c_u17_a_registration_change_between_the_phases_reuses_the_carried_component() {
    // The test holds every wasm permit, so the write has compiled (plan phase) and waits for its permit.
    let r = rig(RigOpts { exe: probe_exe, cache: true, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(230), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let base = spawns(&r);
    let all = r.st.wasm_limiter.clone().acquire_many_owned(256).await.unwrap();
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(async move { write(&st, "alice", Write::Code, &v, 0, 231, Some(Duration::from_secs(60))).await });
    until("the write compiled before it has a permit", Duration::from_secs(20), || spawns(&r) == base + 1).await;
    until("its compile ended", Duration::from_secs(20), || r.sched.running() == 0).await;
    // The registration changes (same code, new policy) while the write has no permit and no lock.
    let mut new_policy = r.st.exec.verb_policy(&verb).expect("deployed");
    new_policy.read = vec![crate::policy::Subject::Public];
    r.st.exec
        .set_policy(&verb, new_policy, None, None)
        .expect("verb exists")
        .expect("the cached stored code is not recompiled");
    drop(all);
    let reply = pending.await.unwrap();
    assert!(
        reply.status.is_success(),
        "the carried component is reused for the same bytes: {} {}",
        reply.status,
        reply.text
    );
    assert_eq!(spawns(&r), base + 1, "no second compile: the commit reused the carried component");
}

async fn t1c_u17_a_rollback_whose_history_moved_between_the_phases_is_503_and_compiles_nothing_more() {
    let r = rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let verb = vname();
    verb_with_history(&r, &verb, 240, 241).await;
    let sha_a = crate::store::sha256_hex(&wat_unique(240));
    let base = spawns(&r);
    let all = r.st.wasm_limiter.clone().acquire_many_owned(256).await.unwrap();
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(
            async move { write(&st, "alice", Write::Rollback, &v, 240, 0, Some(Duration::from_secs(60))).await },
        );
    until("the rollback compiled before it has a permit", Duration::from_secs(20), || spawns(&r) == base + 1).await;
    until("its compile ended", Duration::from_secs(20), || r.sched.running() == 0).await;
    // Version A becomes the live code behind its back, so it is no longer an entry of the history.
    r.st.exec.rollback(&verb, &sha_a, None, None, None, None, None).expect("verb exists").expect("the direct rollback");
    let compiled = spawns(&r);
    drop(all);
    let reply = pending.await.unwrap();
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.text);
    assert!(
        reply.text.contains("the verb changed while this write was being prepared; retry"),
        "the fixed detail: {}",
        reply.text
    );
    assert!(reply.headers.contains_key(header::RETRY_AFTER), "a race 503 carries Retry-After");
    assert_eq!(spawns(&r), compiled, "the commit spawns no child under its locks");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u17_a_policy_registration_rollback_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u17_a_policy_write_on_a_cached_verb_takes_no_slot_and_reads_no_blob,
        t1c_u17_a_registration_change_between_the_phases_reuses_the_carried_component,
        t1c_u17_a_rollback_whose_history_moved_between_the_phases_is_503_and_compiles_nothing_more,
    );
}

async fn t1c_u17_a_policy_write_whose_stored_code_changed_between_the_phases_is_503() {
    let r = rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(250), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let all = r.st.wasm_limiter.clone().acquire_many_owned(256).await.unwrap();
    let base = spawns(&r);
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(async move { write(&st, "alice", Write::Policy, &v, 0, 0, Some(Duration::from_secs(60))).await });
    until("the policy write compiled before it has a permit", Duration::from_secs(20), || spawns(&r) == base + 1).await;
    until("its compile ended", Duration::from_secs(20), || r.sched.running() == 0).await;
    r.st.exec
        .replace_code(&verb, &wat_unique(251), None, None, None)
        .expect("verb exists")
        .expect("the direct replace");
    let compiled = spawns(&r);
    drop(all);
    let reply = pending.await.unwrap();
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{}", reply.text);
    assert!(
        reply.text.contains("the verb changed while this write was being prepared; retry"),
        "the fixed detail: {}",
        reply.text
    );
    assert_eq!(spawns(&r), compiled, "no compile under the locks");
}

async fn t1c_u17_a_rollback_whose_entry_was_pruned_while_it_waited_is_the_race_503_and_free() {
    // The entry leaves the history while the write waits for its slot (here: a direct rollback makes version A
    // the live code), and the blob is unreadable when the slot is granted. The grant only says "re-check"; the
    // commit finds no entry and answers the race.
    let (r, fs) =
        fault_rig(RigOpts { exe: probe_exe, fuel_cap: Some(3 * 50_000_000 + 50_000_000), ..RigOpts::default() });
    let verb = vname();
    verb_with_history(&r, &verb, 260, 261).await; // alice: two charges
    let sha_a = crate::store::sha256_hex(&wat_unique(260));
    let held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(
            async move { write(&st, "alice", Write::Rollback, &v, 260, 0, Some(Duration::from_secs(60))).await },
        );
    until("the rollback waits in the scheduler", Duration::from_secs(4), || r.sched.waiting() == 1).await;
    let (st, v, a) = (r.st.clone(), verb.clone(), sha_a.clone());
    tokio::task::spawn_blocking(move || {
        st.exec.rollback(&v, &a, None, None, None, None, None).expect("verb exists").expect("the direct rollback")
    })
    .await
    .unwrap();
    fs.hide_blob(&sha_a);
    let compiled = spawns(&r);
    drop(held);
    let reply = pending.await.unwrap();
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the entry is gone once the slot is granted: {}",
        reply.text
    );
    assert!(reply.text.contains("the verb changed while this write was being prepared; retry"), "{}", reply.text);
    assert_eq!(spawns(&r), compiled, "the refused write compiled nothing");
    // The cap was sized so that the two setup charges leave room for exactly two more: a free refusal adds none.
    assert!(!exceeded(&r, "alice"), "no compile ran, so the refusal is not charged");
    fs.heal();
    for i in 0..2 {
        let more = deploy_at(&r.st, "alice", &vname(), &wat_unique(262 + i), Some(Duration::from_secs(60))).await;
        assert_eq!(more.status, StatusCode::CREATED, "{}", more.text);
    }
    assert!(
        exceeded(&r, "alice"),
        "the cap is reached by the setup and these two deploys alone, so the refused rollback cost nothing"
    );
}

/// ADR-0089 D7: after a restore a history entry can name a blob that is gone, and that is a 409 whatever
/// the hint. A 503 would loop a client that honours Retry-After, and with a warm cache charge it each lap.
async fn gone_blob_is_409(cache: bool) {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache, ..RigOpts::default() });
    let verb = vname();
    verb_with_history(&r, &verb, 265, 266).await;
    fs.hide_blob(&crate::store::sha256_hex(&wat_unique(265)));
    for attempt in 1..=2 {
        let reply = write(&r.st, "alice", Write::Rollback, &verb, 265, 0, Some(Duration::from_secs(60))).await;
        assert_eq!(
            reply.status,
            StatusCode::CONFLICT,
            "cache={cache} attempt {attempt}: an intact history entry with a missing blob is D7's 409: {}",
            reply.text
        );
        assert!(
            !reply.headers.contains_key(header::RETRY_AFTER),
            "cache={cache} attempt {attempt}: a 409 does not invite a retry"
        );
        assert!(!reply.text.contains("retry"), "cache={cache} attempt {attempt}: no retry wording: {}", reply.text);
    }
    assert_eq!(r.sched.running(), 0, "nothing is left running");
}

/// A policy write on a verb whose own code blob is gone, with the record unchanged, is D7's 409 and not the
/// race 503: a retry cannot bring the blob back.
async fn t1c_u17_a_policy_write_on_a_verb_whose_blob_is_gone_under_an_unchanged_record_is_409() {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache: false, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(267), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    fs.hide_blob(&crate::store::sha256_hex(&wat_unique(267)));
    for attempt in 1..=2 {
        let reply = write(&r.st, "alice", Write::Policy, &verb, 0, 0, Some(Duration::from_secs(60))).await;
        assert_eq!(
            reply.status,
            StatusCode::CONFLICT,
            "attempt {attempt}: stored-code loss is D7's 409: {}",
            reply.text
        );
        assert!(!reply.headers.contains_key(header::RETRY_AFTER), "attempt {attempt}: a 409 does not invite a retry");
        assert!(!reply.text.contains("retry"), "attempt {attempt}: no retry wording: {}", reply.text);
    }
    assert_eq!(r.sched.running(), 0, "nothing is left running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u17_a_policy_rollback_write_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u17_a_policy_write_whose_stored_code_changed_between_the_phases_is_503,
        t1c_u17_a_rollback_whose_entry_was_pruned_while_it_waited_is_the_race_503_and_free,
        t1c_u17_a_policy_write_on_a_verb_whose_blob_is_gone_under_an_unchanged_record_is_409,
    );
}

/// The other side of the unchanged-record test: the plan found the code gone, but the record changed before
/// the grant, so this is the write's race (503 with Retry-After) and not stored-code loss.
async fn t1c_u17_a_policy_write_whose_record_changed_while_its_blob_was_gone_is_the_race_503() {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache: false, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(296), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(async move { write(&st, "alice", Write::Policy, &v, 0, 0, Some(Duration::from_secs(60))).await });
    until("the policy write waits in the scheduler", Duration::from_secs(4), || r.sched.waiting() == 1).await;
    fs.hide_blob(&crate::store::sha256_hex(&wat_unique(296)));
    r.st.exec
        .replace_code(&verb, &wat_unique(297), None, None, None)
        .expect("verb exists")
        .expect("the direct replace");
    // The new code is unreadable too, so only the planned-sha comparison tells this race from stored-code loss.
    fs.hide_blob(&crate::store::sha256_hex(&wat_unique(297)));
    drop(held);
    let reply = pending.await.unwrap();
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a changed record is a race, not stored-code loss: {}",
        reply.text
    );
    assert!(reply.headers.contains_key(header::RETRY_AFTER), "a race 503 carries Retry-After");
    assert!(reply.text.contains("the verb changed while this write was being prepared; retry"), "{}", reply.text);
    assert_eq!(r.sched.running(), 0, "nothing is left running");
}

/// A store read that errors is a fault the client may retry, so it is the 503 and not D7's 409, which is for a
/// successful read that shows the bytes gone.
async fn t1c_u17_a_policy_write_whose_blob_read_fails_under_an_unchanged_record_is_503() {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache: false, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(298), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    fs.fail_get_blob(&crate::store::sha256_hex(&wat_unique(298)));
    let reply = write(&r.st, "alice", Write::Policy, &verb, 0, 0, Some(Duration::from_secs(60))).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "a failed read is not stored-code loss: {}", reply.text);
    assert!(reply.headers.contains_key(header::RETRY_AFTER), "a retryable fault carries Retry-After");
    assert_eq!(r.sched.running(), 0, "nothing is left running");
    fs.heal();
}

/// Bytes that fail content-address verification are bytes gone (ADR-0089 D7): the 409, with no retry invited.
async fn t1c_u17_a_policy_write_whose_blob_fails_verification_under_an_unchanged_record_is_409() {
    let (r, fs) = fault_rig(RigOpts { exe: probe_exe, cache: false, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(299), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    fs.corrupt_get_blob(&crate::store::sha256_hex(&wat_unique(299)));
    for attempt in 1..=2 {
        let reply = write(&r.st, "alice", Write::Policy, &verb, 0, 0, Some(Duration::from_secs(60))).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "attempt {attempt}: corrupt bytes are gone: {}", reply.text);
        assert!(!reply.headers.contains_key(header::RETRY_AFTER), "attempt {attempt}: a 409 does not invite a retry");
    }
    assert_eq!(r.sched.running(), 0, "nothing is left running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u17_a_policy_record_blob_fails_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u17_a_policy_write_whose_record_changed_while_its_blob_was_gone_is_the_race_503,
        t1c_u17_a_policy_write_whose_blob_read_fails_under_an_unchanged_record_is_503,
        t1c_u17_a_policy_write_whose_blob_fails_verification_under_an_unchanged_record_is_409,
    );
}

async fn t1c_u17_a_rollback_whose_entry_is_present_but_whose_blob_is_gone_is_409_with_a_cold_cache() {
    gone_blob_is_409(false).await;
}

async fn t1c_u17_a_rollback_whose_entry_is_present_but_whose_blob_is_gone_is_409_with_a_warm_cache() {
    gone_blob_is_409(true).await;
}

async fn t1c_u17_an_unplanned_rollback_compiles_nothing_under_the_locks_when_its_target_enters_the_history() {
    // Cache off, so a compile in the commit would be an unleased child under the verb key. The rollback names B,
    // which is no history entry when it is planned (so it has no plan); two direct writes put B into the history
    // before its commit runs. It must answer the race, never compile B itself.
    let r = rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(268), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
    let (st, v) = (r.st.clone(), verb.clone());
    let holder = std::thread::spawn(move || {
        crate::management::verb_section(&*st.coordinator, None, &[], &v, || {
            in_tx.send(()).unwrap();
            let _ = hold_rx.recv_timeout(Duration::from_secs(60));
        })
        .unwrap();
    });
    in_rx.recv_timeout(Duration::from_secs(5)).expect("the holder took the verb key");
    let (st, v) = (r.st.clone(), verb.clone());
    let pending =
        tokio::spawn(
            async move { write(&st, "alice", Write::Rollback, &v, 269, 0, Some(Duration::from_secs(60))).await },
        );
    until("the rollback holds a wasm permit, past its plan and blocked on the key", Duration::from_secs(10), || {
        r.st.wasm_limiter.available_permits() == 255
    })
    .await;
    for i in [269usize, 274] {
        let (st, v) = (r.st.clone(), verb.clone());
        tokio::task::spawn_blocking(move || {
            st.exec
                .replace_code(&v, &wat_unique(i), None, None, None)
                .expect("verb exists")
                .expect("the direct replace")
        })
        .await
        .unwrap();
    }
    let compiled = spawns(&r);
    hold_tx.send(()).unwrap();
    holder.join().unwrap();
    let reply = pending.await.unwrap();
    assert_eq!(
        reply.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "the target entered the history after the plan: {}",
        reply.text
    );
    assert!(
        reply.text.contains("the verb changed while this write was being prepared; retry"),
        "the fixed detail: {}",
        reply.text
    );
    assert_eq!(spawns(&r), compiled, "the commit spawned no child under the object lock and the verb key");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u17_rollback_whose_unplanned_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u17_a_rollback_whose_entry_is_present_but_whose_blob_is_gone_is_409_with_a_cold_cache,
        t1c_u17_a_rollback_whose_entry_is_present_but_whose_blob_is_gone_is_409_with_a_warm_cache,
        t1c_u17_an_unplanned_rollback_compiles_nothing_under_the_locks_when_its_target_enters_the_history,
    );
}

async fn t1c_u17_a_write_refused_by_its_plan_gates_is_free_and_one_refused_after_its_compile_is_charged_once() {
    let r = rig(RigOpts { exe: probe_exe, fuel_cap: Some(2 * 50_000_000 + 50_000_000), ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(270), Some(Duration::from_secs(60))).await; // alice: one charge
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    // Bob may not write it: refused by the gates, no compile, no charge (control: it queues nothing).
    let base = spawns(&r);
    let refused = write(&r.st, "bob", Write::Code, &verb, 0, 271, Some(Duration::from_secs(30))).await;
    assert!(refused.status.is_client_error(), "{} {}", refused.status, refused.text);
    assert_eq!((spawns(&r), r.sched.waiting()), (base, 0), "a gate refusal spawns and queues nothing");
    // Alice's own write is refused after its compile (memory): one charge. The slot is held until the write
    // is seen waiting in the scheduler, so a write that bypasses it fails here.
    let held = r.sched.acquire("sub:carol", None).await.expect("a free slot");
    let (st, v) = (r.st.clone(), verb.clone());
    let heavy = tokio::spawn(async move {
        call(
            &st,
            "alice",
            "PUT",
            &format!("/act/{v}/code"),
            "application/wasm",
            tables(100),
            Some(Duration::from_secs(60)),
        )
        .await
    });
    until("the write waits in the scheduler", Duration::from_secs(4), || r.sched.waiting() == 1).await;
    drop(held);
    let reply = heavy.await.unwrap();
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text);
    assert!(reply.text.contains("RESTACT_COMPILE_MAX_MEMORY_MB"), "names the limit: {}", reply.text);
    assert!(
        !exceeded(&r, "alice") && !exceeded(&r, "bob"),
        "two charges of three so far: the refused write was charged once"
    );
    let more = deploy_at(&r.st, "alice", &vname(), &wat_unique(272), Some(Duration::from_secs(60))).await;
    assert_eq!(more.status, StatusCode::CREATED, "{}", more.text);
    assert!(
        exceeded(&r, "alice"),
        "setup, the refused write and this deploy are three charges, so the refused write was charged exactly once"
    );
}

async fn t1c_u17_a_refused_override_of_an_inherited_verb_compiles_nothing() {
    let r = rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let secs = Some(Duration::from_secs(60));
    // Bob may not read the first, and saving code cannot copy the second's authority even for its owner.
    let (hidden, elevated) = (vname(), vname());
    for (n, name, extra) in [(273, &hidden, ""), (274, &elevated, "&runs_as=owner")] {
        let (o, v) = name.split_once(':').expect("a route");
        let first = deploy_at(&r.st, "alice", &format!("{o}/%7Bid%7D:{v}{extra}"), &wat_unique(n), secs).await;
        assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    }
    let at = |name: &str| name.replacen(':', "/42:", 1);
    let base = spawns(&r);
    for (who, name, n, want) in
        [("bob", &hidden, 275, StatusCode::FORBIDDEN), ("alice", &elevated, 276, StatusCode::CONFLICT)]
    {
        let refused = write(&r.st, who, Write::Code, &at(name), 0, n, secs).await;
        assert_eq!(refused.status, want, "{who}: {}", refused.text);
        assert_eq!((spawns(&r), r.sched.waiting()), (base, 0), "{who}: a refused override spawns and queues nothing");
    }
    // Control: the same write by a caller it admits does compile.
    let made = write(&r.st, "alice", Write::Code, &at(&hidden), 0, 277, secs).await;
    assert_eq!(made.status, StatusCode::CREATED, "{}", made.text);
    assert_eq!(spawns(&r), base + 1, "an admitted override compiles once");
}

async fn t1c_u17_a_dropped_code_replace_leaves_no_child() {
    let r = rig(RigOpts { exe: probe_exe, cpu_seconds: SLOW_CPU, ..RigOpts::default() });
    let verb = vname();
    let first = deploy_at(&r.st, "alice", &verb, &wat_unique(280), Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text);
    std::fs::write(r.dir.path().join("SLOW"), b"").unwrap();
    let st = r.st.clone();
    let v = verb.clone();
    let put = tokio::spawn(async move {
        write(&st, "alice", Write::Code, &v, 0, 281, Some(Duration::from_secs(30))).await.status
    });
    until("the write's child spawned", Duration::from_secs(10), || !pids(r.dir.path()).is_empty()).await;
    let pid = pids(r.dir.path())[0];
    put.abort();
    let _ = put.await;
    until("the child gone", CHILD_WAIT, || gone(pid)).await;
}

async fn t1c_u17_a_rollback_to_a_sha_outside_this_verbs_history_opens_nothing_and_is_409() {
    // Negative: the target sha is the caller's. It selects a history entry and nothing else, so another verb's
    // cached or stored code is not reachable through it (no oracle, no compile at the caller's expense).
    let pause = HitPause::new();
    let (r, fs) = fault_rig(RigOpts {
        exe: probe_exe,
        cache: true,
        fuel_cap: Some(3 * 50_000_000),
        hit_pause: Some(pause.clone()),
        ..RigOpts::default()
    });
    let (mine, other) = (vname(), vname());
    verb_with_history(&r, &mine, 290, 291).await; // alice: two charges
    let bobs = deploy_at(&r.st, "bob", &other, &wat_unique(292), Some(Duration::from_secs(60))).await;
    assert_eq!(bobs.status, StatusCode::CREATED, "{}", bobs.text);
    let (base, blobs, hits) = (spawns(&r), fs.blob_reads(), pause.entered());
    let foreign = crate::store::sha256_hex(&wat_unique(292));
    let reply = call(
        &r.st,
        "alice",
        "POST",
        &format!("/act/{mine}/rollback"),
        "application/json",
        format!(r#"{{"sha256":"{foreign}"}}"#).into_bytes(),
        Some(Duration::from_secs(30)),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::CONFLICT,
        "today's conflict, with no signal about the other verb's code: {}",
        reply.text
    );
    assert_eq!(spawns(&r), base, "spawns nothing");
    assert_eq!(fs.blob_reads(), blobs, "reads no blob");
    assert_eq!(pause.entered(), hits, "opens no cache entry, though the foreign sha is cached");
    assert_eq!(r.sched.waiting(), 0);
    assert!(!exceeded(&r, "alice"), "not charged: two setup charges of a cap of three");
    let sentinel = deploy_at(&r.st, "alice", &vname(), &wat_unique(293), Some(Duration::from_secs(60))).await;
    assert_eq!(sentinel.status, StatusCode::CREATED, "{}", sentinel.text);
    assert!(exceeded(&r, "alice"), "the sentinel deploy is the third charge: the refused rollback cost nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u17_a_write_dropped_rollback_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u17_a_write_refused_by_its_plan_gates_is_free_and_one_refused_after_its_compile_is_charged_once,
        t1c_u17_a_refused_override_of_an_inherited_verb_compiles_nothing,
        t1c_u17_a_dropped_code_replace_leaves_no_child,
        t1c_u17_a_rollback_to_a_sha_outside_this_verbs_history_opens_nothing_and_is_409,
    );
}

async fn t1c_u20_a_policy_writes_cache_hit_never_blocks_a_runtime_worker() {
    let pause = HitPause::new();
    let r = rig(RigOpts { exe: probe_exe, cache: true, hit_pause: Some(pause.clone()), ..RigOpts::default() });
    let mut verbs = Vec::new();
    for _ in 0..4 {
        let v = vname();
        let d = deploy_at(&r.st, "alice", &v, &wat_unique(300), Some(Duration::from_secs(60))).await;
        assert_eq!(d.status, StatusCode::CREATED, "{}", d.text);
        verbs.push(v);
    }
    pause.hold();
    let before = pause.entered();
    let mut writes = Vec::new();
    for v in verbs {
        let st = r.st.clone();
        writes.push(tokio::spawn(async move {
            write(&st, "alice", Write::Policy, &v, 0, 0, Some(Duration::from_secs(60))).await.status
        }));
    }
    until("all four policy writes' cache hits are parked in the plan hop", Duration::from_secs(10), || {
        pause.entered() >= before + 4
    })
    .await;
    let start = Instant::now();
    tokio::spawn(async {}).await.unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(100),
        "a ping on the same runtime finishes while the hits are parked: {:?}",
        start.elapsed()
    );
    pause.release();
    for w in writes {
        assert!(w.await.unwrap().is_success());
    }
}

// ============================================================================ the operator reset
//
// The reset takes one priority lease after its quiesce and before its wipe, waits at most one wall backstop
// for it (`2 x CPU limit + 1 s`), answers 503 having changed nothing when it gets none, and holds the lease
// across the whole reseed so no deploy takes the slot between two built-ins (ADR-0164 D4, ADR-0047).

fn reset_rig(o: RigOpts) -> (Rig, Arc<crate::tests::fault_store_tests::FaultStore>) {
    fault_rig(RigOpts { operator: true, ..o })
}

async fn reset(st: &Arc<AppState>) -> Reply {
    call(st, "ops", "POST", "/admin/reset", "application/json", Vec::new(), None).await
}

async fn t1c_u19_the_lease_is_granted_after_the_quiesce_and_before_the_wipe() {
    let (r, fs) = reset_rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let (running, permits) = (Arc::new(AtomicUsize::new(99)), Arc::new(AtomicUsize::new(99)));
    {
        let (s, l, run, perm) = (r.sched.clone(), r.st.wasm_limiter.clone(), running.clone(), permits.clone());
        fs.before_next_wipe(Box::new(move || {
            run.store(s.running(), Ordering::SeqCst);
            perm.store(l.available_permits(), Ordering::SeqCst);
        }));
    }
    let reply = reset(&r.st).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(running.load(Ordering::SeqCst), 1, "a compile lease is already held when the first wipe call is made");
    assert_eq!(permits.load(Ordering::SeqCst), 0, "the quiesce permits are held across the wipe");
    assert_eq!(r.sched.running(), 0, "the lease is released when the reseed returns");
    assert_eq!(r.st.wasm_limiter.available_permits(), 256, "and so are the permits");
}

async fn t1c_u19_a_reset_waits_for_a_running_compile_then_wipes_ahead_of_a_deploy_queued_earlier() {
    let (r, fs) = reset_rig(RigOpts { exe: probe_exe, ..RigOpts::default() });
    let dir = r.dir.path().to_path_buf();
    let (wiped, spawns_at_wipe) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(99)));
    {
        let (w, n, d) = (wiped.clone(), spawns_at_wipe.clone(), dir.clone());
        fs.before_next_wipe(Box::new(move || {
            w.store(true, Ordering::SeqCst);
            n.store(read_lines(&d.join("COUNT")), Ordering::SeqCst);
        }));
    }
    let held = r.sched.acquire("sub:erin", None).await.expect("a free slot");
    let (st, cverb) = (r.st.clone(), vname());
    let cv = cverb.clone();
    let carol =
        tokio::spawn(
            async move { deploy_at(&st, "carol", &cv, &wat_unique(310), Some(Duration::from_secs(120))).await },
        );
    until("carol's deploy queued first", Duration::from_secs(5), || r.sched.waiting() == 1).await;
    let st = r.st.clone();
    let ops = tokio::spawn(async move { reset(&st).await });
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!wiped.load(Ordering::SeqCst), "the reset has not wiped while another compile holds the slot");
    assert!(!ops.is_finished(), "the reset waits for that compile");
    assert_eq!(r.st.wasm_limiter.available_permits(), 0, "the quiesce permits are held from before the lease wait");
    drop(held);
    let reply = ops.await.unwrap();
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(
        spawns_at_wipe.load(Ordering::SeqCst),
        0,
        "the reset was served before carol, who queued earlier: no child had spawned at the wipe"
    );
    let deployed = carol.await.unwrap();
    assert_eq!(deployed.status, StatusCode::CREATED, "carol's deploy runs after the reseed: {}", deployed.text);
    assert!(r.st.exec.verb_info(&cverb).is_some(), "and its verb survives the wipe it came after");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u20_policy_lease_reset_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u20_a_policy_writes_cache_hit_never_blocks_a_runtime_worker,
        t1c_u19_the_lease_is_granted_after_the_quiesce_and_before_the_wipe,
        t1c_u19_a_reset_waits_for_a_running_compile_then_wipes_ahead_of_a_deploy_queued_earlier,
    );
}

async fn t1c_u19_a_reset_with_no_slot_in_one_backstop_is_503_and_changes_nothing() {
    // A 1 s CPU limit makes the backstop 3 s.
    let (r, fs) = reset_rig(RigOpts { exe: probe_exe, cpu_seconds: 1, ..RigOpts::default() });
    let (verb, obj, blob) =
        (vname(), format!("t1cobj{}", uniq("o").replace('-', "")), format!("t1cblob{}", uniq("b").replace('-', "")));
    let d = deploy_at(&r.st, "alice", &verb, &wat_unique(320), Some(Duration::from_secs(60))).await;
    assert_eq!(d.status, StatusCode::CREATED, "{}", d.text);
    let put =
        call(&r.st, "alice", "PUT", &format!("/act/{obj}"), "application/json", br#"{"k":"v"}"#.to_vec(), None).await;
    assert!(put.status.is_success(), "{} {}", put.status, put.text);
    let bytes = b"\x00\x01not json\xff".to_vec();
    let put =
        call(&r.st, "alice", "PUT", &format!("/act/{blob}"), "application/octet-stream", bytes.clone(), None).await;
    assert!(put.status.is_success(), "{} {}", put.status, put.text);
    let wiped = Arc::new(AtomicBool::new(false));
    {
        let w = wiped.clone();
        fs.before_next_wipe(Box::new(move || w.store(true, Ordering::SeqCst)));
    }
    let base = spawns(&r);
    let held = r.sched.acquire("sub:erin", None).await.expect("a free slot");
    let start = Instant::now();
    let reply = reset(&r.st).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "no slot within the backstop: {}", reply.text);
    assert!(
        start.elapsed() >= Duration::from_millis(2500),
        "it waited about one backstop first: {:?}",
        start.elapsed()
    );
    assert!(
        reply.text.contains("the host is busy compiling; the reset changed nothing; run it again"),
        "D6's detail: {}",
        reply.text
    );
    assert!(reply.headers.contains_key(header::RETRY_AFTER), "carries Retry-After");
    assert!(!wiped.load(Ordering::SeqCst), "no wipe call was made");
    assert_eq!(spawns(&r), base, "nothing was spawned");
    assert!(r.st.exec.verb_info(&verb).is_some(), "the verb is still there");
    let got = call(&r.st, "alice", "GET", &format!("/act/{obj}"), "application/json", Vec::new(), None).await;
    assert!(
        got.status.is_success() && got.text.contains("\"v\""),
        "the object is still there: {} {}",
        got.status,
        got.text
    );
    let got = call(&r.st, "alice", "GET", &format!("/act/{blob}"), "application/json", Vec::new(), None).await;
    assert!(got.status.is_success() && got.text.as_bytes() != b"", "the blob is still there: {}", got.status);
    assert_eq!(r.st.wasm_limiter.available_permits(), 256, "the quiesce permits were released");
    drop(held);
    let again = reset(&r.st).await;
    assert_eq!(
        again.status,
        StatusCode::OK,
        "the admin lock was released too (not 409), and a free slot lets the reset run: {}",
        again.text
    );
    assert!(wiped.load(Ordering::SeqCst), "now it wipes");
}

static RUNNER_ENV: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Puts the process environment variables the runner cells set back as they were, even on a panic.
struct EnvGuard(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl EnvGuard {
    fn set(vars: &[(&'static str, Option<&Path>)]) -> EnvGuard {
        let saved = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        for (k, v) in vars {
            match v {
                Some(p) => std::env::set_var(k, p),
                None => std::env::remove_var(k),
            }
        }
        EnvGuard(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(o) => std::env::set_var(k, o),
                None => std::env::remove_var(k),
            }
        }
    }
}

/// The runner variables and the lock that serialises them. Fields drop in declaration order, so the variables
/// are restored before the lock frees; the other way, the next cell sets them and this cell's restore unsets them.
struct RunnerEnv {
    _vars: EnvGuard,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

/// Both runner paths pointed at the built runners and seeding off, serialised against other cells
/// that do the same. `None` (a SKIP) only when a runner is unbuilt and `RESTACT_REQUIRE_JS` is not `1`.
async fn runner_env() -> Option<RunnerEnv> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let (js, py) = (
        root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
        root.join("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
    );
    if !js.exists() || !py.exists() {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but a runner is not built ({} / {})", js.display(), py.display());
        }
        eprintln!("SKIP: the runners are not built");
        return None;
    }
    let lock = RUNNER_ENV.lock().await;
    let vars = EnvGuard::set(&[
        ("RESTACT_JS_RUNNER_WASM", Some(js.as_path())),
        ("RESTACT_PY_RUNNER_WASM", Some(py.as_path())),
        ("RESTACT_SEED_DIRS", None),
    ]);
    Some(RunnerEnv { _vars: vars, _lock: lock })
}

async fn t1c_u19_the_reseed_compiles_every_builtin_under_one_lease_and_no_deploy_takes_the_slot_between_them() {
    let Some(_env) = runner_env().await else { return };
    // Neither runner is registered: both are cold, so the reseed compiles both through the child. The CPU limit
    // is generous (a debug build compiles a runner slowly), and a site that asked the scheduler for its own turn
    // would wait behind the reset's lease and fail busy.
    let (r, _fs) = reset_rig(RigOpts { exe: probe_exe, cpu_seconds: 120, memory_mb: 1024, ..RigOpts::default() });
    let st = r.st.clone();
    let ops = tokio::spawn(async move {
        let reply = reset(&st).await;
        (reply, std::time::SystemTime::now())
    });
    until("the reseed's first compile spawned", Duration::from_secs(60), || spawns(&r) >= 1).await;
    let (st, cverb) = (r.st.clone(), vname());
    let carol = tokio::spawn(async move {
        let reply = deploy_at(&st, "carol", &cverb, &wat_unique(330), Some(Duration::from_secs(600))).await;
        (reply, std::time::SystemTime::now())
    });
    let (reply, done) = tokio::time::timeout(Duration::from_secs(300), ops).await.expect("the reset ends").unwrap();
    let (deployed, carol_done) = carol.await.unwrap();
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    assert_eq!(deployed.status, StatusCode::CREATED, "{}", deployed.text);
    let langs = r.st.exec.script_languages();
    assert!(
        langs.iter().any(|l| l == "text/javascript") && langs.iter().any(|l| l == "text/x-python"),
        "both tiers are registered again: {langs:?}"
    );
    assert!(spawns(&r) >= 3, "both runners and carol's deploy compiled in the child: {}", spawns(&r));
    // A deploy that got a turn between two built-ins would finish before the reset does.
    assert!(carol_done >= done, "carol's deploy took the slot only after the reseed released it");
}

/// The real child behind a spawn counter that records the thread count it was given (`none` when it got none).
fn threads_exe(dir: &Path) -> PathBuf {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    let exe = dir.join("threads.sh");
    let d = dir.display();
    script(
        &exe,
        &format!(
            "#!/bin/sh\necho s >> {d}/COUNT\necho \"${{RAYON_NUM_THREADS:-none}}\" >> {d}/THREADS\nexec {r}\n",
            r = real.display()
        ),
    );
    exe
}

async fn t1c_u19_the_reseeds_compiles_run_at_the_parallel_thread_count_under_the_held_lease() {
    // D3 budgets the boot and reseed compiles at 4 threads; the lease the reseed holds is that budget's turn.
    // The rig's flag starts cleared, as a served host's does after boot.
    let Some(_env) = runner_env().await else { return };
    let (r, _fs) = reset_rig(RigOpts { exe: threads_exe, cpu_seconds: 120, memory_mb: 1024, ..RigOpts::default() });
    let reply = tokio::time::timeout(Duration::from_secs(300), reset(&r.st)).await.expect("the reset ends");
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);
    let threads = std::fs::read_to_string(r.dir.path().join("THREADS")).unwrap_or_default();
    let seen: Vec<&str> = threads.lines().collect();
    assert!(seen.len() >= 2, "both cold runners compiled in the child during the reseed: {seen:?}");
    assert!(
        seen.iter().all(|t| *t == "4"),
        "every reseed compile ran at the parallel thread count, not one thread: {seen:?}"
    );
    assert_eq!(r.sched.running(), 0, "the lease is released at the end");
    let after = deploy_at(&r.st, "carol", &vname(), &wat_unique(331), Some(Duration::from_secs(120))).await;
    assert_eq!(after.status, StatusCode::CREATED, "{}", after.text);
    let last =
        std::fs::read_to_string(r.dir.path().join("THREADS")).unwrap_or_default().lines().last().map(str::to_string);
    assert_eq!(last.as_deref(), Some("none"), "a request's compile after the reseed is back to one thread");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t1c_u19_reset_reseed_reseeds_cases() {
    crate::tests::test_support::run_async_cases!(
        t1c_u19_a_reset_with_no_slot_in_one_backstop_is_503_and_changes_nothing,
        t1c_u19_the_reseed_compiles_every_builtin_under_one_lease_and_no_deploy_takes_the_slot_between_them,
        t1c_u19_the_reseeds_compiles_run_at_the_parallel_thread_count_under_the_held_lease,
    );
}
