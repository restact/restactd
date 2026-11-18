//! A lazy compile that waited for a slot asks the disk again before it compiles, whichever process it runs in.
//! Under isolation an entry a worker wrote while the parent queued is loaded, not compiled a second time.
//!
//! Test seam the fix must keep: `Scheduler::priority_waiting` (cfg(test)), which says a lazy compile is parked
//! for its slot; the policy's `compiles` counter (cfg(test)), bumped before a child is spawned.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::compile_cache::lazy::{LazyCompiler, Negative};
use crate::compile_cache::sched::{LazyNegativeCache, Scheduler};
use crate::compile_cache::CompileCache;
use crate::compile_child::ChildConfig;
use crate::store::MemStore;
use crate::tests::compile_charge_ceiling_tests::{cache_in, cwasm_files, deploy_opts, padded_verb};
use crate::wasm_exec::component_charge::CensusPolicy;
use crate::wasm_exec::WasmtimeExecutor;

struct Rig {
    lazy: LazyCompiler,
    sched: Arc<Scheduler>,
    policy: CensusPolicy,
    writer: WasmtimeExecutor,
    cache_root: PathBuf,
    wasm: Vec<u8>,
    _dir: tempfile::TempDir,
}

/// A parent-style compiler (in-memory negative cache, as an isolation parent has) over a cache a second
/// executor, standing in for a worker, can write. The child's binary does not exist, so a compile that is
/// attempted counts and then fails to spawn instead of building anything.
fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cache_in(dir.path());
    let writer = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cfg.clone())).expect("executor");
    let wasm = padded_verb(0);
    // From a cache-less executor: compiling through `writer` would store the entry the cells need absent.
    let engine = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor").compile(&wasm).expect("compiles").engine().clone();
    let sched = Scheduler::new(1, 30);
    let policy = CensusPolicy::default();
    let lazy = LazyCompiler {
        cfg: ChildConfig::new(PathBuf::from("/nonexistent/restactd-compile-child")),
        policy: policy.clone(),
        engine: engine.clone(),
        cache: Some(Arc::new(CompileCache::for_engine(cfg.clone(), &engine))),
        sched: sched.clone(),
        negative: Negative::Memory(Arc::new(Mutex::new(LazyNegativeCache::new()))),
        seams: None,
    };
    Rig { lazy, sched, policy, writer, cache_root: cfg.root().to_path_buf(), wasm, _dir: dir }
}

/// Hold the only slot, park a lazy compile behind it, and run `while_waiting` before the slot is released.
fn compile_behind_a_held_slot(r: &Rig, while_waiting: impl FnOnce()) -> bool {
    let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let lease = rt.block_on(r.sched.acquire_lazy(None)).expect("the free slot is granted");
    let lazy = r.lazy.clone();
    let wasm = r.wasm.clone();
    let waiter = std::thread::spawn(move || lazy.compile(&wasm, None).map(|(_, _, _, opened, _)| opened));
    let until = Instant::now() + Duration::from_secs(30);
    while r.sched.priority_waiting() < 1 {
        assert!(Instant::now() < until, "the compile never parked for its slot");
        std::thread::yield_now();
    }
    while_waiting();
    drop(lease);
    waiter.join().expect("the compile thread").unwrap_or(false)
}

/// What the isolation parent must do: the entry appeared while it waited, so it opens it and compiles nothing.
#[test]
fn a_parent_compile_that_waited_for_a_slot_loads_the_entry_a_worker_wrote_meanwhile() {
    let r = rig();
    assert!(cwasm_files(&r.cache_root).is_empty(), "no entry yet, so the first look misses");
    let opened = compile_behind_a_held_slot(&r, || {
        r.writer.deploy("recheck:run", &r.wasm, deploy_opts()).expect("the worker's compile stores its entry");
        assert_eq!(cwasm_files(&r.cache_root).len(), 1, "the entry is on disk before the slot is released");
    });
    assert_eq!(r.policy.compiles.load(Ordering::SeqCst), 0, "the parent compiled an entry that was already on disk");
    assert!(opened, "the parent loaded the entry from disk");
}

/// Without the entry the same wait ends in a compile, so the cell above cannot pass by never compiling.
#[test]
fn a_parent_compile_that_waited_and_finds_no_entry_compiles() {
    let r = rig();
    let opened = compile_behind_a_held_slot(&r, || {});
    assert_eq!(r.policy.compiles.load(Ordering::SeqCst), 1, "no entry appeared, so the compile began");
    assert!(!opened);
}
