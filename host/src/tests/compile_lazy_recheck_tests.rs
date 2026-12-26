//! A lazy compile that waited for a slot asks the disk again before it compiles, whichever process it runs in.
//! Under isolation an entry a worker wrote while the parent queued is loaded, not compiled a second time.
//!
//! Test seams: `Scheduler::priority_waiting` (cfg(test)), which says a lazy compile is parked
//! for its slot; the policy's `compiles` counter (cfg(test)), bumped before a child is spawned.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::compile_cache::lazy::{LazyCompiler, Negative, Prepared, Reloaded};
use crate::compile_cache::sched::{LazyNegativeCache, Run, Scheduler};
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
    let writer =
        WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), Some(cfg.clone())).expect("executor");
    let wasm = padded_verb(0);
    // From a cache-less executor: compiling through `writer` would store the entry the cells need absent.
    let engine = WasmtimeExecutor::new(Arc::new(MemStore::new()))
        .expect("executor")
        .compile(&wasm)
        .expect("compiles")
        .engine()
        .clone();
    let sched = Scheduler::new(1, 30);
    let policy = CensusPolicy::default();
    let lazy = LazyCompiler {
        cfg: ChildConfig::new(PathBuf::from("/nonexistent/restactd-compile-child")),
        policy: policy.clone(),
        engine: engine.clone(),
        cache: Some(Arc::new(CompileCache::for_engine(cfg.clone(), &engine))),
        sched: sched.clone(),
        negative: Negative(Arc::new(Mutex::new(LazyNegativeCache::new()))),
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

/// What a lazy compile did when its caller sat on a runtime thread.
#[derive(Debug, PartialEq)]
enum OnRuntime {
    Built,
    Refused,
    Panicked,
    Hung,
}

/// Run `call` as a task on a runtime of the given shape (its thread is a runtime thread, as the boot path's is).
/// A thread that never returns is reported, not waited on.
fn on_runtime(multi: bool, call: impl FnOnce() -> bool + Send + 'static) -> OnRuntime {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = if multi {
            let mut b = tokio::runtime::Builder::new_multi_thread();
            b.worker_threads(2);
            b
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        let rt = b.enable_all().build().unwrap();
        let joined = rt.block_on(rt.spawn(async move { call() }));
        let _ = tx.send(match joined {
            Ok(true) => OnRuntime::Built,
            Ok(false) => OnRuntime::Refused,
            Err(_) => OnRuntime::Panicked,
        });
        // A hung runtime's drop would block, so a timed-out thread is left behind and never reaches here.
    });
    rx.recv_timeout(Duration::from_secs(30)).unwrap_or(OnRuntime::Hung)
}

/// A deploy on a runtime worker thread; a cold miss there must refuse or build, never panic.
#[test]
fn a_cold_lazy_compile_on_a_multi_thread_runtime_worker_does_not_panic() {
    let r = rig();
    let (lazy, wasm) = (r.lazy.clone(), r.wasm.clone());
    let got = on_runtime(true, move || lazy.compile(&wasm, None).is_ok());
    assert!(
        matches!(got, OnRuntime::Built | OnRuntime::Refused),
        "a cold lazy compile on a worker thread gave {got:?}"
    );
    assert_eq!(
        r.policy.compiles.load(Ordering::SeqCst),
        1,
        "the cold miss reached the compile, so the cell exercised the blocking wait"
    );
}

/// Boot runs the bootstrap deploys on the thread inside `Runtime::block_on`, not on a worker.
#[test]
fn a_cold_lazy_compile_inside_runtime_block_on_does_not_panic() {
    let r = rig();
    let (lazy, wasm) = (r.lazy.clone(), r.wasm.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async { lazy.compile(&wasm, None).is_ok() })
        }));
        let _ = tx.send(match got {
            Ok(true) => OnRuntime::Built,
            Ok(false) => OnRuntime::Refused,
            Err(_) => OnRuntime::Panicked,
        });
    });
    let got = rx.recv_timeout(Duration::from_secs(30)).unwrap_or(OnRuntime::Hung);
    assert!(
        matches!(got, OnRuntime::Built | OnRuntime::Refused),
        "a cold lazy compile inside Runtime::block_on gave {got:?}"
    );
    assert_eq!(
        r.policy.compiles.load(Ordering::SeqCst),
        1,
        "the cold miss reached the compile, so the cell exercised the blocking wait"
    );
}

/// A current-thread runtime cannot park its only thread on itself: an `Err` is fine, a panic or hang is not.
#[test]
fn a_cold_lazy_compile_on_a_current_thread_runtime_neither_panics_nor_hangs() {
    let r = rig();
    let (lazy, wasm) = (r.lazy.clone(), r.wasm.clone());
    let got = on_runtime(false, move || lazy.compile(&wasm, None).is_ok());
    assert!(
        matches!(got, OnRuntime::Built | OnRuntime::Refused),
        "a cold lazy compile on a current-thread runtime gave {got:?}"
    );
}

/// A reload of `wasm`, whose entry is not on disk.
fn reload(lazy: &LazyCompiler, wasm: &[u8]) -> (Reloaded, Option<Run>) {
    let Ok(Prepared::Compile(probe)) = lazy.open_reload(&Sha256::digest(wasm).into(), None) else {
        panic!("the cold reload found an entry or a refusal");
    };
    lazy.compile_reload(probe, None, "key-under-test", &|| false, &|| Ok(Some(wasm.to_vec())))
}

/// The reload path waits on the scheduler the same way.
#[test]
fn a_cold_lazy_reload_on_a_multi_thread_runtime_worker_does_not_panic() {
    let r = rig();
    let (lazy, wasm) = (r.lazy.clone(), r.wasm.clone());
    let got = on_runtime(true, move || {
        let (out, run) = reload(&lazy, &wasm);
        let built = matches!(out, Reloaded::Built(_));
        if let Some(run) = run {
            run.finish(None);
        }
        built
    });
    assert!(matches!(got, OnRuntime::Built | OnRuntime::Refused), "a cold lazy reload on a worker thread gave {got:?}");
}

/// The same reload on a current-thread runtime.
#[test]
fn a_cold_lazy_reload_on_a_current_thread_runtime_neither_panics_nor_hangs() {
    let r = rig();
    let (lazy, wasm) = (r.lazy.clone(), r.wasm.clone());
    let got = on_runtime(false, move || {
        let (out, run) = reload(&lazy, &wasm);
        let built = matches!(out, Reloaded::Built(_));
        if let Some(run) = run {
            run.finish(None);
        }
        built
    });
    assert!(
        matches!(got, OnRuntime::Built | OnRuntime::Refused),
        "a cold lazy reload on a current-thread runtime gave {got:?}"
    );
}

/// Off any runtime the same compile still refuses cleanly, so the cells above fail only for the runtime.
#[test]
fn a_cold_lazy_compile_off_any_runtime_refuses_cleanly() {
    let r = rig();
    assert!(r.lazy.compile(&r.wasm, None).is_err(), "the missing child binary refuses");
    assert_eq!(r.policy.compiles.load(Ordering::SeqCst), 1);
}
