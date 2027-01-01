//! The instance pool holds every frame the in-flight cap admits, a worker's engine reserves none, and the limits
//! one frame's store has are the same on both allocators (restactd#2856).
use super::lifecycle::{PoolSlots, StoreRole};
use super::*;
use crate::auth::Principal;
use crate::store::{MemStore, Store as VerbStore};
use crate::tests::invocation_memory_tests::{table_verb, verb_wat};
use crate::tests::link_at_deploy_tests::opts;
use crate::tests::tree_deadline_tests::chain_component;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;

fn exec_as(role: StoreRole) -> WasmtimeExecutor {
    let store: Arc<dyn VerbStore> = Arc::new(MemStore::new());
    let coordinator = Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator"));
    WasmtimeExecutor::with_backends(store, coordinator, Arc::new(Quotas::from_env()), role).expect("executor")
}

fn pooled(exec: &WasmtimeExecutor) -> bool {
    exec.ctx.engine.pooling_allocator_metrics().is_some()
}

/// (allocator, executor): the server's and an isolation worker's.
fn allocators() -> [(&'static str, WasmtimeExecutor); 2] {
    let both = [("pool", exec_as(StoreRole::Server)), ("on-demand", exec_as(StoreRole::IsolationWorker))];
    assert!(pooled(&both[0].1), "the server serves on the pool");
    assert!(!pooled(&both[1].1), "a worker reserves no pool");
    both
}

#[test]
fn the_slots_cover_every_admitted_call_composed_to_the_full_depth() {
    let default = PoolSlots::for_inflight(None);
    for (raw, inflight) in [(None, 256), (Some("1"), 256), (Some("256"), 256), (Some("300"), 300), (Some("1024"), 1024)]
    {
        let slots = PoolSlots::for_inflight(raw);
        let frames = (inflight * MAX_DEPTH) as u32;
        // A store may link 1000 core instances, and an instance is only counted, so the pool never runs out of them.
        assert_eq!(slots.core_instances, frames * 1000, "{raw:?}: {slots:?}");
        assert_eq!(slots.component_instances, slots.core_instances, "{raw:?}: {slots:?}");
        assert!(slots.memories >= frames, "{raw:?}: {slots:?}");
        // The shape of the shipped runners and SDK verbs.
        assert!(slots.tables >= 2 * frames, "{raw:?}: {slots:?}");
    }
    let most = PoolSlots::for_inflight(Some("1024"));
    for raw in ["0", "1025", "18446744073709551615"] {
        assert_eq!(PoolSlots::for_inflight(Some(raw)), most, "{raw}: no cap, or one past the most, takes the most");
    }
    assert_eq!(PoolSlots::for_inflight(Some("many")), default, "the boot refuses a malformed cap elsewhere");
    // 4 GiB and a guard per memory: the most must leave room in a 47-bit address space.
    assert!(u64::from(most.memories) * (4 << 30) <= 1 << 45, "{most:?}");
}

/// The production pool of a default host is really reserved, and one account's share of it holds every call its cap
/// admits, composed to the full depth.
#[test]
fn concurrent_deeply_composed_calls_all_get_an_instance() {
    const CALLS: usize = 64;
    const WASM_FRAMES: usize = MAX_DEPTH - 1;
    let exec = Arc::new(WasmtimeExecutor::new_fresh_engine(Arc::new(MemStore::new())).expect("executor"));
    assert!(pooled(&exec), "a default host must not fall back to on-demand");
    exec.pool_shares().set_call_caps(Some(CALLS as u32), Some(128), true);
    let alice = Principal { subject: Some("alice".into()), ..Principal::default() };

    // The last frame waits until every call has reached it, so all the callers are alive at once.
    let arrived = Arc::new(AtomicUsize::new(0));
    let here = arrived.clone();
    let gave_up = Arc::new(AtomicBool::new(false));
    let alone = gave_up.clone();
    exec.register_native_verb(
        "deep/leaf:run",
        NativeVerbSpec::new(VerbKind::Action, Policy::default_for("anonymous")),
        Arc::new(move |_| {
            here.fetch_add(1, Ordering::SeqCst);
            let end = Instant::now() + Duration::from_secs(20);
            while here.load(Ordering::SeqCst) < CALLS {
                if Instant::now() >= end {
                    alone.store(true, Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(b"leaf".to_vec())
        }),
    );
    let route = |level: usize| match level {
        WASM_FRAMES => "deep/leaf:run".to_string(),
        n => format!("deep/l{n}:run"),
    };
    for level in (0..WASM_FRAMES).rev() {
        let child = route(level + 1);
        let mut o = opts(VerbKind::Action, true, false);
        o.limits.wall_clock_ms = 60_000;
        o.allowed_calls = [child.clone()].into();
        exec.deploy(&route(level), &chain_component(0, 0, Some(&child), false), o).expect("deploy");
    }
    let calls: Vec<_> = (0..CALLS)
        .map(|_| {
            let exec = exec.clone();
            let (root, alice) = (route(0), alice.clone());
            std::thread::spawn(move || exec.invoke(&root, Some(VerbKind::Action), &alice, Vec::new()))
        })
        .collect();
    let failed: Vec<_> = calls.into_iter().filter_map(|c| c.join().expect("no panic").err()).collect();
    assert!(failed.is_empty(), "{} of {CALLS} calls failed, the first with {:?}", failed.len(), failed.first());
    assert!(!gave_up.load(Ordering::SeqCst), "a call returned before all {CALLS} held their {WASM_FRAMES} instances");
}

/// The sealed artifact of one engine opens in the other, under the fingerprint both have.
#[test]
#[allow(clippy::disallowed_methods)] // compiles a fixture directly (ADR-0119 D1 pins production code)
fn an_artifact_of_either_engine_opens_in_the_other() {
    use restact_cwasm::{open, seal, CacheKey, Fingerprint};
    let [(_, server), (_, worker)] = allocators();
    let production = WasmtimeExecutor::new_fresh_engine(Arc::new(MemStore::new())).expect("executor");
    let engines = [&production.ctx.engine, &server.ctx.engine, &worker.ctx.engine];
    let fp = Fingerprint::of(engines[0]);
    let mut raw = [0; 32];
    getrandom::fill(&mut raw).expect("random source");
    let (key, digest) = (CacheKey::from_bytes(&raw).expect("key"), [1; 32]);
    let wasm = instances_verb(3);
    for from in engines {
        assert_eq!(Fingerprint::of(from), fp);
        let component = wasmtime::component::Component::new(from, &wasm).expect("compile");
        let entry = seal(&key, &fp, &digest, &component, |_| Ok::<_, String>(Vec::new())).expect("seal");
        for to in engines {
            open(to, &key, &fp, &digest, &entry, |_, _| Ok::<_, String>(())).expect("opens in every engine");
        }
    }
}

/// What one deployed fixture answers.
fn answer(exec: &WasmtimeExecutor, wasm: &[u8], memory_bytes: usize) -> std::result::Result<Vec<u8>, InvokeError> {
    let mut o = opts(VerbKind::Action, false, false);
    o.limits = Limits { memory_bytes, wall_clock_ms: 30_000, ..Limits::default() };
    exec.deploy("pool:probe", wasm, o).expect("deploy");
    exec.invoke("pool:probe", Some(VerbKind::Action), &Principal::anonymous(), Vec::new())
}

fn assert_count_refused(what: &str, r: std::result::Result<Vec<u8>, InvokeError>) {
    match r {
        Err(InvokeError::VerbFailed(f)) => {
            let text = f.log_text();
            assert!(text.contains("count too high"), "{what}: refused, but not by the store's limiter: {text}");
        }
        other => panic!("{what}: must be refused, got {other:?}"),
    }
}

/// `n` idle core instances and the driver's own.
fn instances_verb(n: usize) -> Vec<u8> {
    let extra = "(core instance (instantiate $idle))".repeat(n);
    let wat = verb_wat(0, 1, 0).replacen("(component", &format!("(component (core module $idle) {extra}"), 1);
    wat::parse_str(wat).expect("fixture is valid WAT")
}

/// One verb's store holds at most 256 memories, 256 tables and 1000 core instances, whatever the pool holds. Each
/// fixture's driver brings one memory and one instance of its own, and `n` of the fixture's.
#[test]
fn a_store_has_the_same_count_limits_on_both_allocators() {
    let memories = |n: usize| wat::parse_str(verb_wat(n, 0, 0)).expect("fixture is valid WAT");
    for (allocator, exec) in allocators() {
        for (what, at, past) in [
            ("memories", memories(255), memories(256)),
            ("tables", table_verb(256, 0), table_verb(257, 0)),
            ("instances", instances_verb(999), instances_verb(1000)),
        ] {
            let r = answer(&exec, &at, 64 * MIB);
            assert!(r.is_ok(), "{allocator}: {what} at the limit must run, got {r:?}");
            assert_count_refused(&format!("{allocator}: {what}"), answer(&exec, &past, 64 * MIB));
        }
    }
}

/// A record stored under a higher `RESTACT_MAX_VERB_MEMORY_MB` keeps its old limit, so the ceiling of now is applied
/// when the verb runs. The pool's slot size used to do that alone.
#[test]
fn a_verb_stored_under_a_higher_ceiling_is_held_to_the_current_one() {
    let grow = |mib: usize| wat::parse_str(verb_wat(1, 1, mib * 16)).expect("fixture is valid WAT");
    for (allocator, mut exec) in allocators() {
        exec.ctx.max_verb_memory = 16 * MIB;
        let r = answer(&exec, &grow(8), 64 * MIB);
        assert!(r.is_ok(), "{allocator}: within the ceiling, got {r:?}");
        let r = answer(&exec, &grow(24), 64 * MIB);
        assert!(matches!(r, Err(InvokeError::OutOfMemory)), "{allocator}: past the ceiling, got {r:?}");
    }
}
