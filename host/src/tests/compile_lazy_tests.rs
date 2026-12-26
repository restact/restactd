//! A stored component's first use compiles in the memory-capped child, outside the `pre_cache` lock (ADR-0164 D3, D4).
//!
//! Every cell restarts a host over a store that already holds its verbs (a sync in-process deploy, the way a
//! boot indexes stored modules without compiling them), so the call under test is the first use of a cold sha.
//! The executor runs in `CompileMode::Child` with a stub child script that records each spawn (`COUNT`), the
//! request it was sent (`in.<n>`) and its pid (`PIDS`), then acts as the test files say:
//! - `gate.<n>` present: park until `go.<n>` appears, or until `park` gives up;
//! - `mode` or `mode.<n>` (the latter wins): `real` (default; the real child), `busy` (exit 3), `xcpu` (SIGXCPU),
//!   `abrt` (SIGABRT, the memory class), `refused` (a refusal frame) or `crash` (garbage on stdout, a failed hand-off).
//!
//! A cell that never sees its child spawned means the parent compiled the bytes itself, which is the gap.
//!
//! `LazyNegativeCache` in `compile_cache::sched`: `new()`, `record(tuple, Class, now)`, `record_ok(tuple)` and `lookup(tuple, now) -> bool`, a cache apart from the
//! deploy one.
//!
//! Run with `cargo test -p restactd --lib compile_lazy`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{header, StatusCode};

use crate::app_state::AppState;
use crate::compile_cache::sched::{LazyNegativeCache, Scheduler, MAX_WAITING_FIRST_USES};
use crate::compile_child::{ChildConfig, Class, CompileMode};
use crate::store::MemStore;
use crate::tests::compile_deploy_tests::{
    call, deploy_at, gone, park, pids, read_lines, script, until, wat_unique, Reply, CHILD_WAIT, PARK_LOOKS,
    REQUEST_DEADLINE, SLOW_CPU,
};
use crate::tests::grants_tests::uniq;
use crate::tests::tree_deadline_tests::chain_component;
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::{DeployOptions, Limits, VerbKind, WasmtimeExecutor};

const STORED_DETAIL: &str = "the stored component could not be compiled within this host's compile limits";
const CPU_SECONDS: u32 = 2;

// ------------------------------------------------------------------------------------------ rig

/// The stub compile child. It reads its whole request first, so the writer never sees EPIPE.
/// Its core limit is 1 byte, not 0: a piped `core_pattern` ignores 0 and still records each XCPU/ABRT
/// self-signal as a crash, while 1 makes the kernel skip the dump, as the real child's own limit does (ADR-0164).
/// `ulimit -c 0` is the fallback without `prlimit`.
pub(crate) fn stub_exe(dir: &Path) -> PathBuf {
    let real = crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds");
    let exe = dir.join("stub.sh");
    let d = dir.display();
    script(
        &exe,
        &format!(
            r#"#!/bin/sh
prlimit --pid $$ --core=1:1 2>/dev/null || ulimit -c 0
d={d}
n=$(( $(wc -l < $d/COUNT 2>/dev/null || echo 0) + 1 ))
echo s >> $d/COUNT
cat > $d/in.$n
echo $$ >> $d/PIDS
{park}
m=real
[ -e $d/mode ] && m=$(cat $d/mode)
[ -e $d/mode.$n ] && m=$(cat $d/mode.$n)
case $m in
  busy) exit 3;;
  xcpu) kill -s XCPU $$; sleep 5;;
  abrt) kill -s ABRT $$; sleep 5;;
  crash) echo junk; exit 0;;
  refused) printf 'RACR1\n\002\004\003\000bad'; exit 0;;
  *) exec {r} < $d/in.$n;;
esac
"#,
            r = real.display(),
            park = park(PARK_LOOKS)
        ),
    );
    exe
}

fn opts(wall_ms: u64, child: Option<&str>) -> DeployOptions {
    DeployOptions {
        limits: Limits { wall_clock_ms: wall_ms, ..Limits::default() },
        grant_compose: child.is_some(),
        allowed_calls: child.map(str::to_string).into_iter().collect(),
        ..wait_opts()
    }
}

/// A durable store holding deployed verbs, and the cache directory their deploy wrote.
struct Seed {
    store: Arc<dyn crate::store::Store>,
    home: tempfile::TempDir,
}

impl Seed {
    /// Deploy each `(route, bytes, compose child)` in-process, with the disk cache on or off.
    fn new(cache: bool, verbs: &[(&str, Vec<u8>, Option<&str>)]) -> Seed {
        Seed::over(Arc::new(MemStore::new()), cache, verbs)
    }

    fn over(store: Arc<dyn crate::store::Store>, cache: bool, verbs: &[(&str, Vec<u8>, Option<&str>)]) -> Seed {
        let home = tempfile::tempdir().unwrap();
        let cfg = cache.then(|| cache_cfg(home.path()));
        let exec = WasmtimeExecutor::new_with_compile_cache(store.clone(), cfg).expect("seed executor");
        for (route, bytes, child) in verbs {
            exec.deploy(route, bytes, opts(60_000, *child)).unwrap_or_else(|e| panic!("seed deploy {route}: {e:?}"));
        }
        Seed { store, home }
    }

    /// Remove the disk-cache entry for exactly these bytes, so its first use is a miss.
    fn evict(&self, bytes: &[u8]) {
        let name = format!("{}.cwasm", crate::store::sha256_hex(bytes));
        fn walk(p: &Path, name: &str, hit: &mut usize) {
            for e in std::fs::read_dir(p).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() {
                    walk(&path, name, hit);
                } else if path.file_name().is_some_and(|f| *f == *name) {
                    std::fs::remove_file(&path).unwrap();
                    *hit += 1;
                }
            }
        }
        let mut hit = 0;
        walk(&self.home.path().join("cc"), &name, &mut hit);
        assert_eq!(hit, 1, "the seed's deploy cached exactly one entry for these bytes");
    }

    fn entry_exists(&self, bytes: &[u8]) -> bool {
        let name = format!("{}.cwasm", crate::store::sha256_hex(bytes));
        fn walk(p: &Path, name: &str) -> bool {
            std::fs::read_dir(p).into_iter().flatten().flatten().any(|e| {
                if e.path().is_dir() {
                    walk(&e.path(), name)
                } else {
                    e.file_name() == *name
                }
            })
        }
        walk(&self.home.path().join("cc"), &name)
    }
}

fn cache_cfg(home: &Path) -> crate::compile_cache::CompileCacheConfig {
    let root = home.join("cc");
    let lookup = move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.to_string_lossy().into_owned());
    crate::compile_cache::CompileCacheConfig::resolve(lookup)
        .expect("not fatal")
        .expect("a fresh root enables the cache")
}

/// A host that has just restarted over a seed: nothing is in `pre_cache`.
struct Host {
    st: Arc<AppState>,
    dir: tempfile::TempDir,
    sched: Arc<Scheduler>,
    seed: Seed,
}

fn restart(seed: Seed, cache: bool) -> Host {
    restart_with(seed, cache, CPU_SECONDS, 128)
}

/// A restart for a cell whose held compile only the cell or a request deadline may end: the child's own wall
/// backstop (twice its CPU limit, plus one second) is past `CHILD_WAIT`.
fn restart_deadline(seed: Seed, cache: bool) -> Host {
    restart_with(seed, cache, SLOW_CPU, 128)
}

fn restart_with(seed: Seed, cache: bool, cpu_s: u32, mem_mb: u64) -> Host {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cache.then(|| cache_cfg(seed.home.path()));
    let mut exec = WasmtimeExecutor::new_with_compile_cache(seed.store.clone(), cfg).expect("executor");
    let child =
        ChildConfig::new(stub_exe(dir.path())).memory_mb(mem_mb).cpu_seconds(cpu_s).deadline(Duration::from_secs(120));
    exec.set_compile_mode(CompileMode::Child(child));
    let sched = Scheduler::new(1, cpu_s);
    exec.set_compile_scheduler(sched.clone());
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(256));
    st.mcp_enabled = true;
    Host { st: Arc::new(st), dir, sched, seed }
}

impl Host {
    fn spawned(&self) -> usize {
        read_lines(&self.dir.path().join("COUNT"))
    }

    fn flag(&self, name: &str, body: &str) {
        std::fs::write(self.dir.path().join(name), body).unwrap();
    }

    /// The request the n-th child was sent.
    fn request(&self, n: usize) -> Vec<u8> {
        std::fs::read(self.dir.path().join(format!("in.{n}"))).unwrap_or_default()
    }

    async fn invoke(&self, route: &str, deadline: Option<Duration>) -> Reply {
        call(&self.st, "alice", "POST", &format!("/act/{route}"), "application/octet-stream", Vec::new(), deadline)
            .await
    }

    /// One `/mcp` `tools/call` of `call_action`, with the request deadline the timeout layer would set.
    async fn mcp_invoke(&self, route: &str, deadline: Duration) -> (StatusCode, String) {
        use tower::ServiceExt;
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "call_action", "arguments": {"route": route}}
        });
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .header(header::AUTHORIZATION, format!("Bearer {}", crate::tests::grants_tests::token("alice")))
            .body(axum::body::Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        req.extensions_mut().insert(crate::compile_cache::sched::RequestDeadline(Instant::now() + deadline));
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req).await.expect("response");
        let status = resp.status();
        let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&b).into_owned())
    }

    fn start(&self, route: &str, deadline: Option<Duration>) -> tokio::task::JoinHandle<(Reply, Duration)> {
        let (st, route) = (self.st.clone(), route.to_string());
        tokio::spawn(async move {
            let t = Instant::now();
            let r =
                call(&st, "alice", "POST", &format!("/act/{route}"), "application/octet-stream", Vec::new(), deadline)
                    .await;
            (r, t.elapsed())
        })
    }

    /// Wait for the n-th child to have been spawned; the cell's proof that the compile left the parent.
    async fn child_spawned(&self, n: usize, what: &str) {
        let c = self.dir.path().join("COUNT");
        until(
            &format!(
                "{what}: the compile child number {n} was never spawned (the parent compiled the stored bytes itself)"
            ),
            CHILD_WAIT,
            || read_lines(&c) >= n,
        )
        .await;
    }
}

/// A host that serves HTTP verbs (ADR-0161), over a seed whose verbs were deployed HTTP-shaped.
fn restart_http(seed: Seed) -> Host {
    let h = restart_deadline(seed, false);
    let Host { st, dir, sched, seed } = h;
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    // The executor refuses a verb that requires `verb-http-handler` until it learns the advertised set.
    crate::discovery::refresh_advertised_features(&st);
    Host { st, dir, sched, seed }
}

/// Deploy each `(route, bytes, kind)` in-process with an HTTP declaration, so the stored record is HTTP-shaped.
fn seed_http(store: Arc<dyn crate::store::Store>, verbs: &[(&str, Vec<u8>, VerbKind)]) -> Seed {
    let home = tempfile::tempdir().unwrap();
    let exec = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("seed executor");
    for (route, bytes, kind) in verbs {
        let o = DeployOptions { http: Some(crate::http_verb::HttpDecl::default()), kind: *kind, ..opts(60_000, None) };
        exec.deploy(route, bytes, o).unwrap_or_else(|e| panic!("seed deploy {route}: {e:?}"));
    }
    Seed { store, home }
}

fn route(tag: &str) -> String {
    format!("lz{}{tag}:run", uniq("v").replace('-', ""))
}

fn ok(r: &Reply) -> bool {
    r.status.is_success()
}

// ------------------------------------------------------------------ the compile leaves the parent

async fn a_stored_components_first_use_compiles_in_a_child_once() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(1), None)]);
    let h = restart(seed, false);
    let first = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert!(ok(&first), "{} {}", first.status, first.text);
    assert_eq!(h.spawned(), 1, "the first use compiled in a child, not in the parent");
    let again = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert!(ok(&again), "{} {}", again.status, again.text);
    assert_eq!(h.spawned(), 1, "the second use runs from memory and spawns nothing");
}

async fn a_stored_components_first_use_never_falls_back_to_compiling_in_the_parent() {
    // Every failing child must end the call: a parent that compiled the bytes itself would answer 200.
    for mode in ["busy", "abrt", "xcpu", "refused"] {
        let a = route("a");
        let seed = Seed::new(false, &[(&a, wat_unique(2), None)]);
        let h = restart(seed, false);
        h.flag("mode", mode);
        let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
        assert!(
            !ok(&r),
            "[{mode}] the parent compiled the stored bytes after the child failed: {} {}",
            r.status,
            r.text
        );
        assert_eq!(h.spawned(), 1, "[{mode}] one child, no retry in the parent");
    }
}

async fn a_stored_component_the_child_refuses_answers_500_internal_with_the_stored_detail_and_stores_nothing() {
    let a = route("a");
    let bytes = wat_unique(3);
    let seed = Seed::new(true, &[(&a, bytes.clone(), None)]);
    seed.evict(&bytes);
    let h = restart(seed, true);
    h.flag("mode", "refused");
    let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    assert!(r.text.contains("internal"), "restact_code is internal: {}", r.text);
    assert!(r.text.contains(STORED_DETAIL), "the fixed stored-component detail: {}", r.text);
    assert!(!r.headers.contains_key(header::RETRY_AFTER), "a refusal is not retryable");
    assert!(!h.seed.entry_exists(&bytes), "a refused compile writes no cache entry");
}

async fn a_stored_component_over_the_memory_ceiling_answers_500_internal_with_the_stored_detail() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(4), None)]);
    let h = restart(seed, false);
    h.flag("mode", "abrt");
    let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.text);
    assert!(r.text.contains("internal") && r.text.contains(STORED_DETAIL), "{}", r.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_components_first_component_cases() {
    crate::tests::test_support::run_async_cases!(
        a_stored_components_first_use_compiles_in_a_child_once,
        a_stored_components_first_use_never_falls_back_to_compiling_in_the_parent,
        a_stored_component_the_child_refuses_answers_500_internal_with_the_stored_detail_and_stores_nothing,
        a_stored_component_over_the_memory_ceiling_answers_500_internal_with_the_stored_detail,
    );
}

async fn a_stored_component_over_the_cpu_limit_answers_503_unavailable_with_retry_after() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(5), None)]);
    let h = restart(seed, false);
    h.flag("mode", "xcpu");
    let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.text.contains("unavailable"), "restact_code is unavailable: {}", r.text);
    assert!(r.headers.contains_key(header::RETRY_AFTER), "a cpu refusal tells the caller when to retry");
}

async fn a_busy_child_answers_503_with_retry_after_and_a_later_use_compiles_again() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(6), None)]);
    let h = restart(seed, false);
    h.flag("mode", "busy");
    let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert!(r.headers.contains_key(header::RETRY_AFTER));
    h.flag("mode", "real");
    let later = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert!(ok(&later), "busy is never remembered: {} {}", later.status, later.text);
    assert_eq!(h.spawned(), 2);
}

// ------------------------------------------------------------------------------------ the deadline

async fn the_request_deadline_kills_a_stored_components_compile_child() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(7), None)]);
    let h = restart_deadline(seed, false);
    h.flag("gate.1", "");
    let t = Instant::now();
    let r = h.invoke(&a, Some(REQUEST_DEADLINE)).await;
    let took = t.elapsed();
    assert_eq!(
        r.status,
        StatusCode::GATEWAY_TIMEOUT,
        "the compile is cut at the request deadline: {} {}",
        r.status,
        r.text
    );
    assert!(took < CHILD_WAIT, "answered at the deadline, not after the compile: {took:?}");
    assert_eq!(h.spawned(), 1);
    let pid = pids(h.dir.path())[0];
    until("the child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

async fn a_composed_calls_lazy_compile_ends_at_the_roots_deadline() {
    let (root, leaf) = (route("root"), route("leaf"));
    let (root_bytes, leaf_bytes) = (chain_component(0, 1, Some(&leaf), false), chain_component(0, 1, None, false));
    // Both cached, then the leaf's entry is removed: the root's first use is a hit, the leaf's a compile.
    let seed = Seed::new(true, &[(&leaf, leaf_bytes.clone(), None), (&root, root_bytes, Some(&leaf))]);
    seed.evict(&leaf_bytes);
    let h = restart_deadline(seed, true);
    h.flag("gate.1", "");
    let t = Instant::now();
    let r = h.invoke(&root, Some(REQUEST_DEADLINE)).await;
    let took = t.elapsed();
    assert!(
        !ok(&r),
        "the leaf's compile was cut at the root's deadline, not compiled by the parent: {} {}",
        r.status,
        r.text
    );
    assert!(took < CHILD_WAIT, "the whole call ended at the root's deadline: {took:?}");
    assert_eq!(h.spawned(), 1, "exactly the leaf was compiled, in a child");
    let pid = pids(h.dir.path())[0];
    until("the leaf's child gone after the root's deadline", CHILD_WAIT, || gone(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_component_child_deadline_calls_cases() {
    crate::tests::test_support::run_async_cases!(
        a_stored_component_over_the_cpu_limit_answers_503_unavailable_with_retry_after,
        a_busy_child_answers_503_with_retry_after_and_a_later_use_compiles_again,
        the_request_deadline_kills_a_stored_components_compile_child,
        a_composed_calls_lazy_compile_ends_at_the_roots_deadline,
    );
}

// -------------------------------------------------------------------------------- held bytes

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_first_use_reads_the_component_again_once_it_has_the_slot() {
    let a = route("a");
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let h = restart(Seed::over(fs.clone(), false, &[(&a, wat_unique(14), None)]), false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    let call = h.start(&a, Some(Duration::from_secs(60)));
    until("the first use to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
    let while_waiting = fs.blob_reads();
    drop(lease);
    let (r, _) = call.await.unwrap();
    assert!(ok(&r), "{} {}", r.status, r.text);
    let all = fs.blob_reads();
    assert!(all > while_waiting, "no read after the grant ({while_waiting} before, {all} in all): the bytes were held");
}

/// How a test takes a component away from a first use that is waiting for its slot.
pub(crate) type Fault = fn(&crate::tests::fault_store_tests::FaultStore, &str);

pub(crate) fn remove_blob(fs: &crate::tests::fault_store_tests::FaultStore, sha: &str) {
    fs.hide_blob(sha);
}

pub(crate) fn replace_blob(fs: &crate::tests::fault_store_tests::FaultStore, sha: &str) {
    fs.replace_blob(sha, wat_unique(99));
}

pub(crate) fn break_blob(fs: &crate::tests::fault_store_tests::FaultStore, sha: &str) {
    fs.fail_get_blob(sha);
}

/// Every waiting place is free: with the one slot held, a full set of first uses can still queue.
pub(crate) async fn assert_every_first_use_place_is_free(sched: &Arc<Scheduler>) {
    let held = sched.acquire_lazy(None).await.expect("the slot was given back");
    let waiting: Vec<_> = (0..MAX_WAITING_FIRST_USES)
        .map(|_| {
            let s = sched.clone();
            tokio::spawn(async move { s.acquire_lazy(Some(Duration::from_secs(600))).await.is_some() })
        })
        .collect();
    until("every first use to queue or be refused", CHILD_WAIT, || {
        sched.priority_waiters() == MAX_WAITING_FIRST_USES || waiting.iter().any(|w| w.is_finished())
    })
    .await;
    assert_eq!(sched.priority_waiters(), MAX_WAITING_FIRST_USES, "a waiting place was never freed");
    for w in waiting {
        w.abort();
        let _ = w.await;
    }
    drop(held);
}

/// The parts of a problem reply that say what happened.
fn problem(r: &Reply) -> (StatusCode, serde_json::Value, serde_json::Value) {
    let body: serde_json::Value = serde_json::from_str(&r.text).unwrap_or_default();
    (r.status, body["restact_code"].clone(), body["detail"].clone())
}

async fn a_component_gone_while_its_first_use_waits_answers_as_a_bad_blob_does_and_leaves_nothing() {
    // (what happens during the wait, the fault, the fault whose un-waited answer it must match)
    let cases: [(&str, Fault, Fault); 3] = [
        ("removed", remove_blob, remove_blob),
        ("replaced", replace_blob, remove_blob),
        ("unreadable", break_blob, break_blob),
    ];
    for (what, fault, like) in cases {
        let a = route("a");
        let bytes = wat_unique(17);
        let sha = crate::store::sha256_hex(&bytes);
        let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
        let seed = Seed::over(fs.clone(), true, &[(&a, bytes.clone(), None)]);
        seed.evict(&bytes);
        let h = restart_deadline(seed, true);
        like(&fs, &sha);
        let unwaited = h.invoke(&a, Some(Duration::from_secs(60))).await;
        assert!(!ok(&unwaited), "[{what}] {} {}", unwaited.status, unwaited.text);
        fs.heal();

        let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
        let call = h.start(&a, Some(Duration::from_secs(60)));
        until("the first use to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
        let fired = fs.injected();
        fault(&fs, &sha);
        drop(lease);
        let (r, _) = call.await.unwrap();
        assert!(fs.injected() > fired, "[{what}] the fault never reached a read");
        assert_eq!(problem(&r), problem(&unwaited), "[{what}] {}", r.text);
        assert_eq!(h.spawned(), 0, "[{what}] nothing is compiled");
        assert!(!h.seed.entry_exists(&bytes), "[{what}] no cache entry is stored");
        assert_eq!((h.sched.running(), h.sched.priority_waiters()), (0, 0), "[{what}] the slot is free");
        assert_every_first_use_place_is_free(&h.sched).await;

        fs.heal();
        let later = h.invoke(&a, Some(Duration::from_secs(60))).await;
        assert!(ok(&later), "[{what}] restored, the next use succeeds: {} {}", later.status, later.text);
        assert_eq!(h.spawned(), 1, "[{what}]");
    }
}

async fn two_callers_of_one_cold_component_take_one_waiting_place() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(18), None)]);
    let h = restart_deadline(seed, false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    let first = h.start(&a, Some(Duration::from_secs(60)));
    until("the first caller to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
    let second = h.start(&a, Some(REQUEST_DEADLINE));
    let mut most = 0;
    until("the second caller to give up", CHILD_WAIT, || {
        most = most.max(h.sched.priority_waiters());
        second.is_finished()
    })
    .await;
    let (s, took) = second.await.unwrap();
    assert_eq!(most, 1, "the second caller took a place of its own");
    // Behind a queued compile it gives up at half its time, as a caller with a place of its own would.
    assert_busy(&s);
    assert!(took >= REQUEST_DEADLINE / 4 && took < REQUEST_DEADLINE, "about half of {REQUEST_DEADLINE:?}: {took:?}");
    drop(lease);
    let (f, _) = first.await.unwrap();
    assert!(ok(&f), "{} {}", f.status, f.text);
    assert_eq!(h.spawned(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_use_that_waited_cases() {
    crate::tests::test_support::run_async_cases!(
        a_component_gone_while_its_first_use_waits_answers_as_a_bad_blob_does_and_leaves_nothing,
        two_callers_of_one_cold_component_take_one_waiting_place,
    );
}

// ----------------------------------------------------------------- callers that share one compile

/// ADR-0164 D4: the answer of a caller that stopped waiting for a slot.
fn assert_busy(r: &Reply) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "busy: {}", r.text);
    assert_eq!(r.headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "{}", r.text);
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

async fn a_sharer_that_outlives_the_queued_phase_waits_for_the_leaders_compile() {
    let a = route("a");
    let h = restart_deadline(Seed::new(false, &[(&a, wat_unique(19), None)]), false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    let first = h.start(&a, Some(secs(60)));
    until("the first caller to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
    let started = Instant::now();
    let second = h.start(&a, Some(secs(14)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    h.flag("gate.1", "");
    drop(lease);
    h.child_spawned(1, "the leader got the slot").await;
    // Past the sharer's give-up time of 7 s, short of its deadline.
    tokio::time::sleep(secs(8).saturating_sub(started.elapsed())).await;
    assert!(!second.is_finished(), "a sharer of a running compile waits to its deadline");
    h.flag("go.1", "");
    for call in [first, second] {
        let (r, _) = call.await.unwrap();
        assert!(ok(&r), "{} {}", r.status, r.text);
    }
    assert_eq!(h.spawned(), 1);
}

async fn a_sharer_that_takes_the_lead_keeps_its_first_give_up_time() {
    let a = route("a");
    let h = restart_deadline(Seed::new(false, &[(&a, wat_unique(20), None)]), false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    // The leader gives up at 6 s and the sharer at 9 s; half of what the sharer has left at 6 s would end at 12 s.
    let first = h.start(&a, Some(secs(12)));
    until("the first caller to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
    let second = h.start(&a, Some(secs(18)));
    let mut took_the_lead = false;
    until("the second caller to give up", secs(20), || {
        took_the_lead |= first.is_finished() && h.sched.priority_waiters() == 1;
        second.is_finished()
    })
    .await;
    assert_busy(&first.await.unwrap().0);
    let (s, took) = second.await.unwrap();
    assert!(took_the_lead, "the second caller never queued for the slot itself");
    assert_busy(&s);
    assert!(took >= secs(7) && took < Duration::from_millis(10_500), "9 s from its arrival: {took:?}");
    drop(lease);
}

async fn a_sharer_past_its_give_up_time_still_takes_a_free_slot() {
    let a = route("a");
    let h = restart_deadline(Seed::new(false, &[(&a, wat_unique(21), None)]), false);
    h.flag("gate.1", "");
    // The leader's compile ends on its deadline at 12 s, after the sharer's give-up time of 8 s.
    let first = h.start(&a, Some(secs(12)));
    h.child_spawned(1, "the leader").await;
    let second = h.start(&a, Some(secs(16)));
    let (f, _) = first.await.unwrap();
    assert_eq!(f.status, StatusCode::GATEWAY_TIMEOUT, "{}", f.text);
    let (s, took) = second.await.unwrap();
    assert!(took > secs(8), "the sharer led only after its give-up time: {took:?}");
    assert!(ok(&s), "a free slot is not a wait: {} {}", s.status, s.text);
    assert_eq!(h.spawned(), 2);
}

async fn a_sharer_past_its_give_up_time_answers_busy_as_soon_as_the_leader_queues() {
    let a = route("a");
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let h = restart_deadline(Seed::over(fs.clone(), false, &[(&a, wat_unique(22), None)]), false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    let (entered, at_read) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    fs.after_next_get_blob(Box::new(move || {
        entered.send(()).unwrap();
        let _ = released.recv_timeout(secs(30));
    }));
    let first = h.start(&a, Some(secs(60)));
    until("the leader to be reading", CHILD_WAIT, || at_read.try_recv().is_ok()).await;
    let second = h.start(&a, Some(secs(12)));
    // Past the sharer's give-up time of 6 s, with the leader not yet queued.
    tokio::time::sleep(secs(7)).await;
    assert!(!second.is_finished(), "a sharer of a compile that is not queued yet waits");
    release.send(()).unwrap();
    let (s, took) = second.await.unwrap();
    assert_busy(&s);
    assert!(took < secs(11), "at once, not at its deadline: {took:?}");
    drop(lease);
    let (f, _) = first.await.unwrap();
    assert!(ok(&f), "{} {}", f.status, f.text);
}

async fn a_waiting_sharer_holds_no_component_bytes() {
    let a = route("a");
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let h = restart_deadline(Seed::over(fs.clone(), false, &[(&a, wat_unique(23), None)]), false);
    let lease = h.sched.acquire_lazy(None).await.expect("the free slot");
    let before = fs.blob_reads();
    let first = h.start(&a, Some(secs(60)));
    until("the leader to wait for a slot", CHILD_WAIT, || h.sched.priority_waiters() == 1).await;
    let sharers: Vec<_> = (0..4).map(|_| h.start(&a, Some(secs(60)))).collect();
    tokio::time::sleep(secs(1)).await;
    assert!(sharers.iter().all(|s| !s.is_finished()), "control: the sharers are waiting");
    assert_eq!(fs.blob_reads() - before, 1, "only the leader has read the component");
    drop(lease);
    for call in std::iter::once(first).chain(sharers) {
        let (r, _) = call.await.unwrap();
        assert!(ok(&r), "{} {}", r.status, r.text);
    }
    assert_eq!(fs.blob_reads() - before, 2, "the leader's two reads, before and after its wait, are all");
    assert_eq!(h.spawned(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sharers_of_one_compile_cases() {
    crate::tests::test_support::run_async_cases!(
        a_sharer_that_outlives_the_queued_phase_waits_for_the_leaders_compile,
        a_sharer_that_takes_the_lead_keeps_its_first_give_up_time,
        a_sharer_past_its_give_up_time_still_takes_a_free_slot,
        a_sharer_past_its_give_up_time_answers_busy_as_soon_as_the_leader_queues,
        a_waiting_sharer_holds_no_component_bytes,
    );
}

// -------------------------------------------------------------------------------- single-flight

async fn a_cached_shas_first_use_returns_while_another_shas_compile_is_blocked() {
    let (a, b) = (route("a"), route("b"));
    let (a_bytes, b_bytes) = (wat_unique(11), wat_unique(12));
    let seed = Seed::new(true, &[(&a, a_bytes.clone(), None), (&b, b_bytes, None)]);
    seed.evict(&a_bytes);
    let h = restart_deadline(seed, true);
    h.flag("gate.1", "");
    let blocked = h.start(&a, Some(Duration::from_secs(60)));
    h.child_spawned(1, "sha A's first use").await;
    // A is held until `go.1`, so B answering at all shows it did not wait for A; the timeout only ends a hang.
    let other = tokio::time::timeout(CHILD_WAIT, h.invoke(&b, Some(Duration::from_secs(60))))
        .await
        .expect("B's first use waited behind A's compile");
    assert!(ok(&other), "{} {}", other.status, other.text);
    assert_eq!(h.spawned(), 1, "B was a cache hit: no second child");
    assert!(!blocked.is_finished(), "A is still compiling");
    h.flag("go.1", "");
    let (a_reply, _) = blocked.await.unwrap();
    assert!(ok(&a_reply), "{} {}", a_reply.status, a_reply.text);
}

async fn two_concurrent_first_uses_of_one_sha_run_one_child() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(13), None)]);
    let h = restart(seed, false);
    h.flag("gate.1", "");
    let first = h.start(&a, Some(Duration::from_secs(60)));
    h.child_spawned(1, "the first use").await;
    let second = h.start(&a, Some(Duration::from_secs(60)));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.spawned(), 1, "the second use waits for the first's compile");
    assert!(!second.is_finished());
    h.flag("go.1", "");
    for t in [first, second] {
        let (r, _) = t.await.unwrap();
        assert!(ok(&r), "{} {}", r.status, r.text);
    }
    assert_eq!(h.spawned(), 1, "one child served both");
}

async fn a_follower_shares_a_leaders_refused_memory_or_cpu_outcome() {
    for (mode, status) in [("refused", 500), ("abrt", 500), ("xcpu", 503)] {
        let a = route("a");
        let seed = Seed::new(false, &[(&a, wat_unique(14), None)]);
        let h = restart(seed, false);
        h.flag("gate.1", "");
        h.flag("mode.1", mode);
        let leader = h.start(&a, Some(Duration::from_secs(60)));
        h.child_spawned(1, &format!("[{mode}] the leader")).await;
        let follower = h.start(&a, Some(Duration::from_secs(60)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        h.flag("go.1", "");
        for (who, t) in [("leader", leader), ("follower", follower)] {
            let (r, _) = t.await.unwrap();
            assert_eq!(r.status.as_u16(), status, "[{mode}] the {who} got the shared outcome: {}", r.text);
        }
        assert_eq!(h.spawned(), 1, "[{mode}] the follower did not compile it again");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cached_shas_first_shares_cases() {
    crate::tests::test_support::run_async_cases!(
        a_cached_shas_first_use_returns_while_another_shas_compile_is_blocked,
        two_concurrent_first_uses_of_one_sha_run_one_child,
        a_follower_shares_a_leaders_refused_memory_or_cpu_outcome,
    );
}

async fn a_follower_whose_leader_ended_busy_compiles_for_itself() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(15), None)]);
    let h = restart(seed, false);
    h.flag("gate.1", "");
    h.flag("mode.1", "busy");
    let leader = h.start(&a, Some(Duration::from_secs(60)));
    h.child_spawned(1, "the leader").await;
    let follower = h.start(&a, Some(Duration::from_secs(60)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.flag("go.1", "");
    let (l, _) = leader.await.unwrap();
    assert_eq!(l.status, StatusCode::SERVICE_UNAVAILABLE, "the busy leader answers 503: {}", l.text);
    let (f, _) = follower.await.unwrap();
    assert!(ok(&f), "busy is not shared: the follower re-elects itself and compiles: {} {}", f.status, f.text);
    assert_eq!(h.spawned(), 2, "the follower ran its own child");
}

async fn a_follower_whose_leader_hit_its_own_deadline_compiles_within_its_own() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(16), None)]);
    let h = restart_deadline(seed, false);
    h.flag("gate.1", "");
    let leader = h.start(&a, Some(REQUEST_DEADLINE));
    h.child_spawned(1, "the leader").await;
    let follower = h.start(&a, Some(Duration::from_secs(30)));
    let (l, _) = leader.await.unwrap();
    assert_eq!(l.status, StatusCode::GATEWAY_TIMEOUT, "the leader is cut at its own deadline: {}", l.text);
    let (f, took) = follower.await.unwrap();
    assert!(ok(&f), "the leader's deadline is not the follower's: {} {}", f.status, f.text);
    assert!(took < Duration::from_secs(25), "inside its own deadline: {took:?}");
    assert_eq!(h.spawned(), 2, "the follower ran its own child");
}

// ----------------------------------------------------------------------- the lazy negative cache

async fn a_refused_or_memory_capped_stored_sha_costs_one_compile_and_other_shas_are_unaffected() {
    for mode in ["refused", "abrt"] {
        let (a, b) = (route("a"), route("b"));
        let seed = Seed::new(false, &[(&a, wat_unique(21), None), (&b, wat_unique(22), None)]);
        let h = restart(seed, false);
        h.flag("mode", mode);
        for i in 0..3 {
            let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
            assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{mode}] use {i}: {}", r.text);
            assert!(r.text.contains(STORED_DETAIL), "[{mode}] use {i}: {}", r.text);
        }
        assert_eq!(h.spawned(), 1, "[{mode}] the refusal is remembered: later uses spawn nothing");
        h.flag("mode", "real");
        let other = h.invoke(&b, Some(Duration::from_secs(60))).await;
        assert!(ok(&other), "[{mode}] the memory is per sha: {} {}", other.status, other.text);
        assert_eq!(h.spawned(), 2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_whose_leader_memory_cases() {
    crate::tests::test_support::run_async_cases!(
        a_follower_whose_leader_ended_busy_compiles_for_itself,
        a_follower_whose_leader_hit_its_own_deadline_compiles_within_its_own,
        a_refused_or_memory_capped_stored_sha_costs_one_compile_and_other_shas_are_unaffected,
    );
}

async fn a_cpu_refusal_is_remembered_only_after_two_in_a_row_and_then_for_at_most_a_minute() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(23), None)]);
    let h = restart(seed, false);
    h.flag("mode", "xcpu");
    for want in [1, 2] {
        let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
        assert_eq!(h.spawned(), want, "the first two cpu refusals each compile (load may pass)");
        if want == 2 {
            let secs: u64 = r
                .headers
                .get(header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .expect("Retry-After in seconds");
            assert!(
                (50..=60).contains(&secs),
                "the refusal that creates the entry answers with the entry's life, not 1: {secs}"
            );
        }
    }
    let third = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(third.status, StatusCode::SERVICE_UNAVAILABLE, "{}", third.text);
    assert_eq!(h.spawned(), 2, "two in a row are remembered: no third child");
    let secs: u64 = third
        .headers
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("Retry-After in seconds");
    assert!((1..=60).contains(&secs), "Retry-After is the entry's remaining life, at most 60 s: {secs}");
}

fn lazy_negative_cache_keeps_refused_and_memory_ten_minutes() {
    let t0 = Instant::now();
    for class in [Class::Refused, Class::Memory] {
        let mut c = LazyNegativeCache::new();
        let k = [7u8; 32];
        c.record(k, class, t0);
        assert!(c.lookup(k, t0), "{class:?} is stored at once");
        assert!(c.lookup(k, t0 + Duration::from_secs(599)), "{class:?} lives ten minutes");
        assert!(
            !c.lookup(k, t0 + Duration::from_secs(601)),
            "{class:?} expires after ten minutes (a lazy refusal is not for ever)"
        );
    }
}

fn lazy_negative_cache_stores_cpu_only_after_two_in_a_row_for_a_minute() {
    let t0 = Instant::now();
    let k = [9u8; 32];
    let mut c = LazyNegativeCache::new();
    c.record(k, Class::Cpu, t0);
    assert!(!c.lookup(k, t0), "one cpu refusal is not stored");
    let t1 = t0 + Duration::from_secs(5);
    c.record(k, Class::Cpu, t1);
    assert!(c.lookup(k, t1), "the second in a row is stored");
    assert!(c.lookup(k, t1 + Duration::from_secs(59)), "for 60 s");
    assert!(!c.lookup(k, t1 + Duration::from_secs(61)), "and no longer");
}

fn lazy_negative_cache_cpu_streak_resets_on_a_success_and_is_per_tuple() {
    let t0 = Instant::now();
    let (x, y) = ([1u8; 32], [2u8; 32]);
    let mut c = LazyNegativeCache::new();
    c.record(x, Class::Cpu, t0);
    c.record_ok(x);
    c.record(x, Class::Cpu, t0);
    assert!(!c.lookup(x, t0), "a success between two refusals breaks the streak");
    c.record(x, Class::Cpu, t0);
    c.record(y, Class::Cpu, t0);
    assert!(!c.lookup(y, t0), "another tuple's refusal does not extend x's streak");
}

fn lazy_negative_cache_cpu_streak_survives_load_outcomes() {
    let t0 = Instant::now();
    for between in [Class::Busy, Class::Deadline, Class::OomKilled, Class::Crash] {
        let k = [3u8; 32];
        let mut c = LazyNegativeCache::new();
        c.record(k, Class::Cpu, t0);
        c.record(k, between, t0);
        assert!(!c.lookup(k, t0), "{between:?} stores nothing");
        c.record(k, Class::Cpu, t0);
        assert!(c.lookup(k, t0), "{between:?} between two cpu refusals neither extends nor breaks the streak");
    }
}

#[test]
fn lazy_negative_cache_keeps_stores_streak_survives_cases() {
    crate::tests::test_support::run_cases!(
        lazy_negative_cache_keeps_refused_and_memory_ten_minutes,
        lazy_negative_cache_stores_cpu_only_after_two_in_a_row_for_a_minute,
        lazy_negative_cache_cpu_streak_resets_on_a_success_and_is_per_tuple,
        lazy_negative_cache_cpu_streak_survives_load_outcomes,
    );
}

fn lazy_negative_cache_cpu_streak_ends_on_a_refused_or_memory_entry() {
    let t0 = Instant::now();
    for between in [Class::Refused, Class::Memory] {
        let k = [5u8; 32];
        let mut c = LazyNegativeCache::new();
        c.record(k, Class::Cpu, t0);
        c.record(k, between, t0);
        assert!(c.lookup(k, t0));
        let later = t0 + Duration::from_secs(700);
        c.record(k, Class::Cpu, later);
        assert!(!c.lookup(k, later), "{between:?} ended the streak, so one cpu refusal after it is not stored");
    }
}

fn lazy_negative_cache_needs_a_fresh_streak_after_a_cpu_entry_expires() {
    let t0 = Instant::now();
    let k = [4u8; 32];
    let mut c = LazyNegativeCache::new();
    c.record(k, Class::Cpu, t0);
    c.record(k, Class::Cpu, t0);
    assert!(c.lookup(k, t0));
    let later = t0 + Duration::from_secs(62);
    assert!(!c.lookup(k, later), "the entry has expired");
    c.record(k, Class::Cpu, later);
    assert!(!c.lookup(k, later), "one cpu refusal after expiry is not stored again at once");
    c.record(k, Class::Cpu, later);
    assert!(c.lookup(k, later), "two in a row are");
}

fn lazy_negative_cache_never_stores_a_busy_deadline_oom_or_crash() {
    let t0 = Instant::now();
    let mut c = LazyNegativeCache::new();
    for (i, class) in [Class::Busy, Class::Deadline, Class::OomKilled, Class::Crash].into_iter().enumerate() {
        let k = [i as u8; 32];
        c.record(k, class, t0);
        c.record(k, class, t0);
        assert!(!c.lookup(k, t0), "{class:?} depends on load or is not about the bytes, so it is never remembered");
    }
}

#[test]
fn lazy_negative_cache_streak_needs_stores_cases() {
    crate::tests::test_support::run_cases!(
        lazy_negative_cache_cpu_streak_ends_on_a_refused_or_memory_entry,
        lazy_negative_cache_needs_a_fresh_streak_after_a_cpu_entry_expires,
        lazy_negative_cache_never_stores_a_busy_deadline_oom_or_crash,
    );
}

// ------------------------------------------------------------------------ deadlines, the log line, the negative cache's edges

async fn a_mcp_tool_calls_lazy_compile_ends_at_the_request_deadline() {
    let a = route("a");
    let seed = Seed::new(false, &[(&a, wat_unique(41), None)]);
    let h = restart_deadline(seed, false);
    h.flag("gate.1", "");
    let r = tokio::time::timeout(CHILD_WAIT, h.mcp_invoke(&a, REQUEST_DEADLINE)).await;
    h.flag("go.1", "");
    let (status, text) = r.expect("the /mcp call answered at the request deadline; its compile outlived the request");
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("isError") && text.contains("timeout"), "the tool call reports the timeout: {text}");
    assert_eq!(h.spawned(), 1);
    let pid = pids(h.dir.path())[0];
    until("the /mcp call's child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

async fn a_hook_fired_by_a_data_plane_write_compiles_within_the_requests_deadline() {
    let hook = format!("lzhk{}/{{id}}:onCreate", uniq("v").replace('-', ""));
    let object = hook.split('/').next().unwrap().to_string();
    let mut o = opts(60_000, None);
    o.policy = crate::policy::Policy::default_for("alice");
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let seed_exec = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("seed executor");
    seed_exec.deploy(&hook, &wat_unique(42), o).expect("seed the hook");
    // A padded component compiles slowly in a debug child, so the CPU and memory limits are not the refusal under test.
    let h = restart_with(Seed { store, home: tempfile::tempdir().unwrap() }, false, 60, 1024);
    h.flag("gate.1", "");
    let uri = format!("/act/{object}/o1");
    let put = call(&h.st, "alice", "PUT", &uri, "application/json", br#"{"k":"v"}"#.to_vec(), Some(REQUEST_DEADLINE));
    let r = tokio::time::timeout(CHILD_WAIT, put).await;
    h.flag("go.1", "");
    r.expect("the write answered at the request deadline; its hook's compile outlived the request");
    h.child_spawned(1, "the hook's first use").await;
    let pid = pids(h.dir.path())[0];
    until("the hook's child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cpu_refusal_tool_fired_cases() {
    crate::tests::test_support::run_async_cases!(
        a_cpu_refusal_is_remembered_only_after_two_in_a_row_and_then_for_at_most_a_minute,
        a_mcp_tool_calls_lazy_compile_ends_at_the_request_deadline,
        a_hook_fired_by_a_data_plane_write_compiles_within_the_requests_deadline,
    );
}

async fn a_refused_and_an_aborted_compile_each_log_one_line_with_the_status_and_no_caller_bytes() {
    use crate::telemetry::test_capture::CaptureLayer;
    use tracing_subscriber::layer::SubscriberExt;
    for (mode, status) in [("refused", "exit:"), ("abrt", "sig:6")] {
        let a = route("a");
        let bytes = wat_unique(43);
        let seed = Seed::new(false, &[(&a, bytes.clone(), None)]);
        let h = restart(seed, false);
        h.flag("mode", mode);
        crate::telemetry::test_capture::keep_callsite_registry_in_many_mode();
        let layer = CaptureLayer::new();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        tracing::callsite::rebuild_interest_cache();
        let r = h.invoke(&a, Some(Duration::from_secs(60))).await;
        drop(guard);
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{mode}] {}", r.text);
        let lines: Vec<String> = layer
            .events()
            .into_iter()
            .filter_map(|e| e.fields.get("message").cloned())
            .filter(|m| m.starts_with("compile refused:"))
            .collect();
        assert_eq!(lines.len(), 1, "[{mode}] one line per refused compile: {lines:?}");
        let line = &lines[0];
        let sha12 = &crate::store::sha256_hex(&bytes)[..12];
        let want_class = if mode == "refused" { "class=refused" } else { "class=memory" };
        for part in [
            want_class,
            "origin=lazy",
            &format!("sha256={sha12} "),
            "limit_mb=128",
            "cpu_s=2",
            "elapsed_ms=",
            &format!("status={status}"),
        ] {
            assert!(line.contains(part), "[{mode}] the line names `{part}`: {line}");
        }
        for caller in [a.as_str(), "alice", "bad"] {
            assert!(!line.contains(caller), "[{mode}] no caller or child bytes in the line (`{caller}`): {line}");
        }
    }
}

async fn a_remembered_refusal_does_no_blob_read() {
    let a = route("a");
    let fs = crate::tests::fault_store_tests::FaultStore::new(Arc::new(MemStore::new()));
    let seed = Seed::over(fs.clone(), false, &[(&a, wat_unique(44), None)]);
    let h = restart(seed, false);
    h.flag("mode", "refused");
    let first = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(first.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", first.text);
    let reads = fs.blob_reads();
    assert!(reads >= 1, "the first use read the blob");
    let again = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!(again.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", again.text);
    assert_eq!(fs.blob_reads(), reads, "the remembered refusal answered without loading the module");
    assert_eq!(h.spawned(), 1);
}

// ---------------------------------------------------------------------------------- the priority

async fn a_lazy_compile_is_served_before_a_deploy_that_queued_earlier() {
    let lazy = route("lazy");
    let (lazy_bytes, deploy_bytes, blocker_bytes) = (wat_unique(31), wat_unique(33), wat_unique(32));
    let seed = Seed::new(false, &[(&lazy, lazy_bytes.clone(), None)]);
    let h = restart_deadline(seed, false);
    // A deploy holds the one slot; a second deploy queues behind it; then a lazy first use queues.
    h.flag("gate.1", "");
    let st = h.st.clone();
    let holder = tokio::spawn(async move {
        deploy_at(&st, "alice", &route("hold"), &blocker_bytes, Some(Duration::from_secs(60))).await
    });
    h.child_spawned(1, "the deploy holding the slot").await;
    let st = h.st.clone();
    let queued = tokio::spawn(async move {
        deploy_at(&st, "bob", &route("queued"), &deploy_bytes, Some(Duration::from_secs(60))).await
    });
    until("the second deploy waits in the deploy queue", CHILD_WAIT, || h.sched.waiting() == 1).await;
    let lazy_call = h.start(&lazy, Some(Duration::from_secs(60)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(h.spawned(), 1, "both wait for the slot");
    h.flag("go.1", "");
    h.child_spawned(2, "the next compile after the slot freed").await;
    // The stub records its pid only after it has read the whole request.
    until("the second child has read its request", CHILD_WAIT, || pids(h.dir.path()).len() >= 2).await;
    let next = h.request(2);
    let has = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    assert!(has(&next, &lazy_bytes), "the slot went to the lazy compile first");
    assert!(!has(&next, &wat_unique(33)), "not to the deploy that queued earlier");
    for r in [holder.await.unwrap(), queued.await.unwrap()] {
        assert!(r.status.is_success() || r.status.is_client_error(), "{} {}", r.status, r.text);
    }
    let (l, _) = lazy_call.await.unwrap();
    assert!(ok(&l), "{} {}", l.status, l.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_aborted_refusal_compile_cases() {
    crate::tests::test_support::run_async_cases!(
        a_refused_and_an_aborted_compile_each_log_one_line_with_the_status_and_no_caller_bytes,
        a_remembered_refusal_does_no_blob_read,
        a_lazy_compile_is_served_before_a_deploy_that_queued_earlier,
    );
}

// ------------------------------------------------------------------------------ the stub itself

/// The deploy path already compiles in the child, so it shows the stub's modes mean what the cells above assume.
async fn the_stub_child_modes_classify_as_the_cells_expect() {
    let h = restart(Seed::new(false, &[]), false);
    for (i, (mode, status)) in
        [("real", 201), ("refused", 400), ("abrt", 400), ("xcpu", 400), ("busy", 503)].into_iter().enumerate()
    {
        h.flag("mode", mode);
        let r = deploy_at(&h.st, "alice", &route("d"), &wat_unique(900 + i), Some(Duration::from_secs(60))).await;
        assert_eq!(r.status.as_u16(), status, "[{mode}] {}", r.text);
    }
    assert_eq!(h.spawned(), 5);
}

// ------------------------------------------------------- an HTTP-shaped verb's compile ends at the deadline

/// The request deadline reaches the compile of an HTTP-shaped verb (ADR-0164 D4): the `:verb` POST and GET, a `/mcp`
/// action call and a data-plane PUT to an accessor. The accessor GET and the `/mcp` function call pass it the same way.
async fn an_http_actions_lazy_compile_ends_at_the_request_deadline() {
    let a = route("a");
    let seed = seed_http(Arc::new(MemStore::new()), &[(&a, wat_unique(51), VerbKind::Action)]);
    let h = restart_http(seed);
    assert!(crate::invoke::is_http_route(&h.st, &a).is_ok_and(|http| http), "the verb is served through the HTTP path");
    h.flag("gate.1", "");
    let r = tokio::time::timeout(CHILD_WAIT, h.invoke(&a, Some(REQUEST_DEADLINE))).await;
    h.flag("go.1", "");
    let r = r.expect("the call answered at the request deadline; the HTTP verb's compile outlived the request");
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{} {}", r.status, r.text);
    assert_eq!(h.spawned(), 1);
    let pid = pids(h.dir.path())[0];
    until("the child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

async fn an_http_functions_lazy_compile_ends_at_the_request_deadline() {
    let a = route("f");
    let seed = seed_http(Arc::new(MemStore::new()), &[(&a, wat_unique(52), VerbKind::Function)]);
    let h = restart_http(seed);
    assert!(crate::invoke::is_http_route(&h.st, &a).is_ok_and(|http| http), "the verb is served through the HTTP path");
    h.flag("gate.1", "");
    let uri = format!("/act/{a}");
    let get = call(&h.st, "alice", "GET", &uri, "application/octet-stream", Vec::new(), Some(REQUEST_DEADLINE));
    let r = tokio::time::timeout(CHILD_WAIT, get).await;
    h.flag("go.1", "");
    let r = r.expect("the call answered at the request deadline; the HTTP verb's compile outlived the request");
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{} {}", r.status, r.text);
    assert_eq!(h.spawned(), 1);
    let pid = pids(h.dir.path())[0];
    until("the child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stub_child_actions_functions_cases() {
    crate::tests::test_support::run_async_cases!(
        the_stub_child_modes_classify_as_the_cells_expect,
        an_http_actions_lazy_compile_ends_at_the_request_deadline,
        an_http_functions_lazy_compile_ends_at_the_request_deadline,
    );
}

async fn a_mcp_tool_calls_http_verb_lazy_compile_ends_at_the_request_deadline() {
    let a = route("a");
    let seed = seed_http(Arc::new(MemStore::new()), &[(&a, wat_unique(53), VerbKind::Action)]);
    let h = restart_http(seed);
    assert!(crate::invoke::is_http_route(&h.st, &a).is_ok_and(|http| http), "the verb is served through the HTTP path");
    h.flag("gate.1", "");
    let r = tokio::time::timeout(CHILD_WAIT, h.mcp_invoke(&a, REQUEST_DEADLINE)).await;
    h.flag("go.1", "");
    let (status, text) =
        r.expect("the /mcp call answered at the request deadline; the HTTP verb's compile outlived the request");
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("isError") && text.contains("timeout"), "the tool call reports the timeout: {text}");
    assert_eq!(h.spawned(), 1);
    let pid = pids(h.dir.path())[0];
    until("the /mcp call's child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

async fn a_put_dispatched_to_an_http_accessors_lazy_compile_ends_at_the_request_deadline() {
    let obj = format!("lzac{}", uniq("v").replace('-', ""));
    let accessor = format!("{obj}:update");
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    // The object exists before the accessor does, so this write is the data plane's own.
    let pre = crate::tests::http_tests::mk_state(
        Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor")),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let put =
        call(&pre, "alice", "PUT", &format!("/act/{obj}"), "application/json", br#"{"k":"0"}"#.to_vec(), None).await;
    assert_eq!(put.status, StatusCode::CREATED, "seed {obj}: {}", put.text);
    let seed = seed_http(store, &[(&accessor, wat_unique(54), VerbKind::Action)]);
    let h = restart_http(seed);
    assert!(
        crate::invoke::is_http_route(&h.st, &accessor).is_ok_and(|http| http),
        "the accessor is served through the HTTP path"
    );
    h.flag("gate.1", "");
    let uri = format!("/act/{obj}");
    let put = call(&h.st, "alice", "PUT", &uri, "application/json", br#"{"k":"9"}"#.to_vec(), Some(REQUEST_DEADLINE));
    let r = tokio::time::timeout(CHILD_WAIT, put).await;
    h.flag("go.1", "");
    let r = r.expect("the write answered at the request deadline; the accessor's compile outlived the request");
    assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{} {}", r.status, r.text);
    h.child_spawned(1, "the accessor's first use").await;
    let pid = pids(h.dir.path())[0];
    until("the accessor's child gone after the deadline", CHILD_WAIT, || gone(pid)).await;
}

// ------------------------------------------------------------------ the charge ceiling covers a first use

async fn a_first_use_over_the_charge_ceiling_is_refused_with_the_charge_detail_and_remembered() {
    use crate::tests::compile_charge_ceiling_tests::{d8_detail, padded_verb, PAD_UNDER};
    let a = route("a");
    let wasm = padded_verb(PAD_UNDER + 1);
    // Stored under a higher ceiling than the restarted host holds.
    let store: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut seeder = WasmtimeExecutor::new_with_compile_cache(store.clone(), None).expect("seed executor");
    seeder.set_charge_ceiling(4 * crate::wasm_exec::component_charge::CEILING);
    seeder.deploy(&a, &wasm, opts(60_000, None)).expect("accepted under the higher ceiling");
    // A padded component compiles slowly in a debug child, so the CPU and memory limits are not the refusal under test.
    let h = restart_with(Seed { store, home: tempfile::tempdir().unwrap() }, false, 60, 1024);
    let first = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert!(!ok(&first), "{} {}", first.status, first.text);
    assert!(first.text.contains(&d8_detail()), "the charge detail, not the stored-component one: {}", first.text);
    assert_eq!(h.spawned(), 1, "the compile ran in the child");
    let again = h.invoke(&a, Some(Duration::from_secs(60))).await;
    assert_eq!((again.status, again.text.contains(&d8_detail())), (first.status, true));
    assert_eq!(h.spawned(), 1, "the refusal is remembered: no second compile");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mcp_tool_dispatched_cases() {
    crate::tests::test_support::run_async_cases!(
        a_mcp_tool_calls_http_verb_lazy_compile_ends_at_the_request_deadline,
        a_put_dispatched_to_an_http_accessors_lazy_compile_ends_at_the_request_deadline,
        a_first_use_over_the_charge_ceiling_is_refused_with_the_charge_detail_and_remembered,
    );
}
