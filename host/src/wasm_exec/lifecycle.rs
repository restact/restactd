//! `WasmtimeExecutor` construction and store rehydration.
//!
//! Engine setup (fuel/epoch/memory hardening, the pooling allocator, the epoch
//! ticker), building the shared `ExecCtx`, rebuilding the in-memory verb index
//! from the durable store on startup, and the compile/introspect helpers the
//! upload pipeline and the loader share. Split out of the parent module; this is
//! an `impl WasmtimeExecutor` block over `super`'s items (`use super::*`).

use super::*;

use super::component_count::{check_component_count, DEFAULT_MAX_COMPONENT_FUNCTIONS};
#[cfg(test)]
use super::component_count::{count_compiled_units, CompileUnits, MAX_COMPONENT_INSTANCES};
#[cfg(test)]
use crate::coordinator::InProcessCoordinator;
use crate::wasi_limits::WasiLimits;

/// Who is building the executor. Only the `Server` process, once at boot before it serves,
/// checks the stored deployment key layout and refuses to boot on a non-canonical row; a
/// `Worker` (the tests', `audit`'s and the LLM path's executor) and an `IsolationWorker` (the
/// process-isolation re-exec, `worker.rs`) read the store the server already checked. Passed
/// explicitly, never read from the environment, so the two paths cannot diverge by a global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreRole {
    Server,
    Worker,
    /// The process-isolation re-exec's role (`worker.rs` alone): its restore reads no code, and the call
    /// checks the code it runs (restactd#1816).
    IsolationWorker,
}

/// The unit tests' shared ADR-0119 disk cache, resolved once per test process under the checkout's
/// own `target/` directory (created 0700 by the test user; a bad directory just turns it off).
/// Without it every `ProcessExecutor` test would cold-compile its components in a debug-built
/// worker, which wasmtime's old per-user cache used to hide, and every `new`/`with_backends`
/// executor would cold-compile the script runners on rehydration (#871). Entries are content-addressed and
/// verified, so sharing them across tests and runs cannot change an outcome. Tests that assert on
/// the cache build their own with [`WasmtimeExecutor::new_with_compile_cache`].
#[cfg(test)]
fn test_shared_cache() -> Option<crate::compile_cache::CompileCacheConfig> {
    static CACHE: std::sync::OnceLock<Option<crate::compile_cache::CompileCacheConfig>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/test-compile-cache").to_string();
            crate::compile_cache::CompileCacheConfig::resolve(move |k| {
                (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.clone())
            })
            .ok()
            .flatten()
        })
        .clone()
}

impl WasmtimeExecutor {
    /// Build the executor over `store` with the default single-PROCESS coordinator.
    ///
    /// **Tests only** (ADR-0072). It used to also be how the isolation worker was
    /// built, and that was the defect: the coordinator it constructs here is an
    /// `InProcessCoordinator`, whose lock stripes cannot span processes, so a worker's
    /// object writes were serialized against nothing. `build_worker_executor` now goes
    /// through [`with_backends_and_cache`](Self::with_backends_and_cache) with the coordinator
    /// `select_fs_coordinator` picks, and every remaining caller of this constructor is
    /// a unit test running wholly in one process (`http_tests`,
    /// `wasm_exec::data::tests`, `process_exec::tests`), where process-local locks are
    /// exactly right. `#[cfg(test)]` makes that compiler-enforced, so the unlocked
    /// worker cannot be reintroduced by a stray call.
    #[cfg(test)]
    pub fn new(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
        )
    }

    /// Tests only: [`new`](Self::new) with explicit WASI and table caps.
    #[cfg(test)]
    pub fn new_with_wasi_limits(store: Arc<dyn VerbStore>, limits: WasiLimits) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            limits,
            component_charge::default_bound(),
        )
    }

    /// Tests only: like [`new`](Self::new) with an explicit ADR-0119 disk cache (`None` = off).
    #[cfg(test)]
    pub fn new_with_compile_cache(
        store: Arc<dyn VerbStore>,
        cache: Option<crate::compile_cache::CompileCacheConfig>,
    ) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            cache,
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
        )
    }

    /// Tests only: [`new_with_compile_cache`](Self::new_with_compile_cache) with the loaded-component bound
    /// set to `bound` bytes, below the boot floor.
    #[cfg(test)]
    pub fn new_with_loaded_bound(
        store: Arc<dyn VerbStore>,
        cache: Option<crate::compile_cache::CompileCacheConfig>,
        bound: u64,
    ) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            cache,
            key,
            identity,
            WasiLimits::default(),
            bound,
        )
    }

    /// Build the executor over `store`, using `coordinator` for write-lock + schedule
    /// coordination and `quotas` for the per-tenant ledger (ADR-0050) — the parent
    /// injects the PostgreSQL backends here when clustered and shares the same `Arc`s
    /// with `AppState`. Rebuilds the in-memory verb index from the store's persisted
    /// deployments (durable restart). Uses the unit tests' shared disk cache (`test_shared_cache`).
    #[cfg(test)]
    pub fn with_backends(
        store: Arc<dyn VerbStore>,
        coordinator: Arc<dyn Coordinator>,
        quotas: Arc<Quotas>,
        role: StoreRole,
    ) -> Result<Self> {
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            role,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
        )
    }

    /// `with_backends` with an explicit ADR-0119 disk cache (production passes its own), which must exist
    /// before the store rehydrates because rehydration compiles the script runners.
    #[allow(clippy::too_many_arguments)]
    pub fn with_backends_and_cache(
        store: Arc<dyn VerbStore>,
        coordinator: Arc<dyn Coordinator>,
        quotas: Arc<Quotas>,
        role: StoreRole,
        compile_cache: Option<crate::compile_cache::CompileCacheConfig>,
        page_token_key: PageTokenKey,
        identity: crate::identity::IdentityConfig,
        wasi_limits: WasiLimits,
        loaded_bound: u64,
    ) -> Result<Self> {
        Self::build(
            store,
            coordinator,
            quotas,
            role,
            compile_cache,
            page_token_key,
            identity,
            wasi_limits,
            loaded_bound,
            |limits: &WasiLimits| Self::default_engine(role, limits),
        )
    }

    /// Tests only: [`new`](Self::new) over an engine whose pooling allocator holds exactly one
    /// component instance and one linear memory (both probe components define one memory), so
    /// sequential invocations must reuse that slot. Core instances and tables are those of
    /// `TEST_POOL_FRAMES` (a component links several of each); every other limit is production's. A pool that cannot be built is an error, never the on-demand fallback.
    #[cfg(test)]
    pub fn new_single_slot_pool(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::build(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
            Self::single_slot_engine,
        )
    }

    /// Tests only: [`new`](Self::new) over an engine on the on-demand allocator, the fallback the
    /// host takes when the pool cannot be reserved at startup (restact#1041).
    #[cfg(test)]
    pub fn new_on_demand(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::build(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
            |_: &WasiLimits| Self::on_demand_engine(),
        )
    }

    /// Tests only: [`new`](Self::new) over an engine of its own whose pool holds `frames` ordinary frames.
    #[cfg(test)]
    pub(super) fn new_with_pool(store: Arc<dyn VerbStore>, frames: u32) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::build(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
            |limits: &WasiLimits| Self::pooled_engine(limits, PoolSlots::for_frames(frames)),
        )
    }

    /// Tests only: [`new`](Self::new) with a dedicated engine (bypassing the shared test engine) so
    /// engine-lifetime tests can observe the pooling allocator and ticker thread dropping with the executor.
    #[cfg(test)]
    pub(super) fn new_fresh_engine(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> =
            Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        let identity = crate::identity::IdentityConfig::for_store(store.as_ref())?;
        Self::build(
            store,
            coordinator,
            quotas,
            StoreRole::Worker,
            test_shared_cache(),
            key,
            identity,
            WasiLimits::default(),
            component_charge::default_bound(),
            Self::production_engine,
        )
    }

    /// The engine the executor serves on. An isolation worker runs one call tree and exits, so it reserves no
    /// pool: building and dropping one costs milliseconds whatever its size, and every per-store limit is held
    /// by the store's own limiter. Everyone else serves on the production pool, except that the unit tests
    /// share one process-wide engine whenever they ask for the stock limits.
    fn default_engine(role: StoreRole, wasi_limits: &WasiLimits) -> Result<EngineParts> {
        if role == StoreRole::IsolationWorker {
            return Self::on_demand_engine();
        }
        #[cfg(test)]
        {
            if wasi_limits.table_elements == WasiLimits::default().table_elements
                && max_verb_memory_bytes() == DEFAULT_MAX_VERB_MEMORY_BYTES
            {
                return Self::test_shared_engine();
            }
            // Many of these run side by side, and full-size pools would together pass the address space.
            Self::pooled_engine(wasi_limits, PoolSlots::for_frames(TEST_POOL_FRAMES))
        }
        #[cfg(not(test))]
        Self::production_engine(wasi_limits)
    }

    /// An engine over `pool`, or over the on-demand allocator when `pool` is `None`.
    fn new_engine(pool: Option<PoolingAllocationConfig>) -> Result<Engine> {
        let mut config = engine_config();
        // The compiled-component cache is the host's own (ADR-0119): wasmtime's cache is
        // never configured, so no per-user wasmtime configuration file can feed this engine
        // native code. `compile_cache` in `build` seals and verifies every entry.
        config.allocation_strategy(match pool {
            Some(pool) => InstanceAllocationStrategy::Pooling(pool),
            None => InstanceAllocationStrategy::OnDemand,
        });
        Ok(Engine::new(&config)?)
    }

    /// Starts the epoch ticker for `engine` and builds the component linker ONCE (wasi + host + compose +
    /// object), reused for every per-component `InstancePre`.
    fn start_engine(engine: Engine, slots: Option<PoolSlots>) -> Result<EngineParts> {
        // Weak, so dropping the executor frees the engine and its pool reservation, and the
        // ticker ends (restact#828).
        let weak = engine.weak();
        let clock = Arc::new(EpochClock::new());
        let ticker = Arc::clone(&clock);
        std::thread::spawn(move || {
            let mut wait = EPOCH_TICK;
            loop {
                std::thread::sleep(wait);
                let Some(engine) = weak.upgrade() else { break };
                wait = ticker.catch_up(ticker.start.elapsed(), || engine.increment_epoch());
            }
        });
        let linker = Arc::new(build_linker(&engine)?);
        Ok((engine, linker, clock, slots))
    }

    /// The serving engine. In-process runtime hardening (E-4, ADR-0018): cross-tenant address-space
    /// isolation (OS process / microVM) is a deferred Executor backend; the pooling allocator bounds blast
    /// radius and resource exhaustion in-process, and falls back to on-demand if the pool can't initialize.
    fn production_engine(wasi_limits: &WasiLimits) -> Result<EngineParts> {
        let inflight = std::env::var("RESTACT_MAX_WASM_INFLIGHT").ok();
        Self::pooled_engine(wasi_limits, PoolSlots::for_inflight(inflight.as_deref()))
    }

    /// An engine over a pool of `slots`, or the on-demand allocator when the pool cannot be reserved.
    fn pooled_engine(wasi_limits: &WasiLimits, slots: PoolSlots) -> Result<EngineParts> {
        let pool = pooling_config(wasi_limits.table_elements, max_verb_memory_bytes(), slots);
        let (engine, slots) = match Self::new_engine(Some(pool)) {
            Ok(e) => (e, Some(slots)),
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: pooling allocator unavailable ({e}); using on-demand"
                );
                (Self::new_engine(None)?, None)
            }
        };
        Self::start_engine(engine, slots)
    }

    /// Tests only: an engine over a small pool whose memories hold at most `max_memory` bytes.
    #[cfg(test)]
    pub(crate) fn small_pool_engine(max_memory: usize) -> Engine {
        let pool = pooling_config(WasiLimits::default().table_elements, max_memory, PoolSlots::for_frames(8));
        Self::new_engine(Some(pool)).expect("a small pool fits")
    }

    /// Tests only: an engine whose pool holds exactly one component instance and one memory in total.
    #[cfg(test)]
    fn single_slot_engine(wasi_limits: &WasiLimits) -> Result<EngineParts> {
        let slots = PoolSlots::for_frames(TEST_POOL_FRAMES);
        let mut pool = pooling_config(wasi_limits.table_elements, max_verb_memory_bytes(), slots);
        pool.total_component_instances(1);
        // The memory pool is sharded per thread, so one component slot alone does not
        // force a shared memory slot; one memory in total does.
        pool.total_memories(1);
        let engine = Self::new_engine(Some(pool))
            .map_err(|e| anyhow::anyhow!("single-slot pooling allocator unavailable: {e}"))?;
        Self::start_engine(engine, Some(PoolSlots { component_instances: 1, memories: 1, ..slots }))
    }

    /// An engine on the on-demand allocator. An artifact the pooled engine made opens in it, and the reverse.
    fn on_demand_engine() -> Result<EngineParts> {
        Self::start_engine(Self::new_engine(None)?, None)
    }

    /// Tests only: the one engine every stock-limit test executor in the process shares, so the pool is
    /// reserved and the linker built once. Built from [`pooling_config`] like the serving engine, with the
    /// slot counts multiplied by [`shared_pool_scale`]: the tests run side by side on this one pool, so it
    /// holds many production pools' worth of slots instead of one host's. A test that asserts on the pool's
    /// limits or on slot reuse builds its own engine ([`single_slot_engine`], `new_fresh_engine`) and is
    /// unaffected by its siblings.
    #[cfg(test)]
    fn test_shared_engine() -> Result<EngineParts> {
        type SharedEngine = std::result::Result<EngineParts, String>;
        static SHARED: std::sync::OnceLock<SharedEngine> = std::sync::OnceLock::new();
        let res = SHARED.get_or_init(|| {
            let scale = shared_pool_scale();
            let slots = PoolSlots::for_frames(PoolSlots::for_inflight(None).memories * scale);
            let pool = pooling_config(WasiLimits::default().table_elements, DEFAULT_MAX_VERB_MEMORY_BYTES, slots);
            let (engine, slots) = match Self::new_engine(Some(pool)) {
                Ok(e) => (e, Some(slots)),
                Err(e) => {
                    eprintln!("test engine: a pool of {scale}x the production slots could not be reserved ({e}); the shared engine is on-demand, so pool-limit behaviour is not exercised");
                    (Self::new_engine(None).map_err(|e| e.to_string())?, None)
                }
            };
            Self::start_engine(engine, slots).map_err(|e| e.to_string())
        });
        match res {
            Ok((e, l, c, slots)) => Ok((e.clone(), Arc::clone(l), Arc::clone(c), *slots)),
            Err(msg) => Err(anyhow::anyhow!("{msg}")),
        }
    }

    /// Builds the executor. `make_engine` supplies the engine and linker once the `engine_init` phase has begun.
    #[allow(clippy::too_many_arguments)]
    fn build(
        store: Arc<dyn VerbStore>,
        coordinator: Arc<dyn Coordinator>,
        quotas: Arc<Quotas>,
        role: StoreRole,
        compile_cache: Option<crate::compile_cache::CompileCacheConfig>,
        page_token_key: PageTokenKey,
        identity: crate::identity::IdentityConfig,
        wasi_limits: WasiLimits,
        loaded_bound: u64,
        make_engine: impl FnOnce(&WasiLimits) -> Result<EngineParts>,
    ) -> Result<Self> {
        let engine_init = matches!(role, StoreRole::Worker | StoreRole::IsolationWorker)
            .then(|| crate::phase_timing::worker("engine_init"));
        let tick_ms = EPOCH_TICK_MS;
        let (engine, linker, epoch, slots) = make_engine(&wasi_limits)?;
        let compile_cache = compile_cache.map(|c| Arc::new(crate::compile_cache::CompileCache::for_engine(c, &engine)));
        drop(engine_init);
        let ctx = ExecCtx {
            engine,
            wasi_limits,
            max_verb_memory: max_verb_memory_bytes(),
            max_component_functions: DEFAULT_MAX_COMPONENT_FUNCTIONS,
            compile_mode: crate::compile_child::CompileMode::InProcess,
            compile_cache,
            compile_sched: None,
            compile_negative: Arc::new(Mutex::new(crate::compile_cache::sched::NegativeCache::new())),
            census: Default::default(),
            lazy_negative: Arc::new(Mutex::new(crate::compile_cache::sched::LazyNegativeCache::new())),
            lazy_flights: Arc::new(crate::compile_cache::lazy::Flights::default()),
            artifact: None,
            artifact_only: false,
            compile_parallel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            seams: Arc::new(crate::compile_cache::TestSeams::default()),
            page_token_key: Arc::new(page_token_key),
            identity: Arc::new(identity),
            linker,
            epoch,
            pool_shares: Arc::new(super::pool_share::PoolShares::new(slots)),
            // The anonymous share follows whether authentication is configured, which the cache learns where the
            // invoking key is carried to the load; the constructor has only the bound.
            pre_cache: Arc::new(Mutex::new(super::pre_cache::PreCache::new(loaded_bound, false))),
            unlinkable: Arc::new(Mutex::new(HashMap::new())),
            unlinkable_logged: Arc::new(Mutex::new(HashSet::new())),
            unlinkable_reports: Arc::new(Mutex::new(Vec::new())),
            runner_imports: Arc::new(Mutex::new(HashMap::new())),
            advertised: Arc::new(Mutex::new(None)),
            registry: Arc::new(Registry::new()),
            store: store.clone(),
            // ADR-0050: the injected coordinator (single-node by default; the
            // PostgreSQL backend swaps in a clustered impl).
            coordinator,
            tick_ms,
            validate_wall_ms: super::frame::DEFAULT_SOURCE_VALIDATE_WALL_MS,
            script_runners: Arc::new(Mutex::new(HashMap::new())),
            withdrawn_runtimes: Arc::new(Mutex::new(HashSet::new())),
            source_cache: Arc::new(Mutex::new(HashMap::new())),
            code_checks: (role == StoreRole::IsolationWorker).then(|| Arc::new(Mutex::new(BlobMemo::new()))),
            quotas,
            // ADR-0100 D6: `RESTACT_GUEST_LOG_CEILING_PER_SEC` /
            // `_RATE_PER_SEC` / `_BURST` / `_MAX_BYTES`, read fresh per
            // executor — mirrors `quotas` immediately above. A
            // `RESTACT_ISOLATION=process` worker builds its OWN `ExecCtx` (and
            // so its own limiter) at spawn, which is the ADR's documented
            // residual (d): the ceiling then bounds one invocation, not the
            // process.
            guest_log_limiter: Arc::new(crate::guest_log::GuestLogLimiter::from_env()),
            // Opt-in durable event log (ADR-0039): persist a bounded global log so
            // SSE replay survives a restart. Off by default — events are ephemeral
            // push notifications and per-publish persistence is write-heavy.
            event_bus: Arc::new(
                // A worker or a command never opens the durable log: only the serving parent writes its record.
                if role == StoreRole::Server
                    && std::env::var("RESTACT_DURABLE_EVENTS").map(|v| v == "1" || v == "true").unwrap_or(false)
                {
                    crate::events::EventBus::with_store(store.clone())
                } else {
                    crate::events::EventBus::new()
                },
            ),
            // ADR-0109 D12: a parent's `serve()` overrides this with its computed
            // liveness; a `RESTACT_ISOLATION=process` worker gets that value
            // explicitly as `RESTACT_DELEGATION=on|off` from its parent's spawn.
            // Fails CLOSED: an unparseable value reads as off.
            delegation_enabled: crate::grants::parse_delegation_switch(
                std::env::var("RESTACT_DELEGATION").ok().as_deref(),
            )
            .unwrap_or(false),
            // Lifecycle-hook firing (ADR-0035/0039), on unless RESTACT_LIFECYCLE_HOOKS
            // is off/0/false/no. Mirrors the AppState flag the discovery document
            // advertises, but lives here because firing happens in the engine.
            warm_on_deploy: true,
            hooks_enabled: std::env::var("RESTACT_LIFECYCLE_HOOKS")
                .ok()
                .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
                .unwrap_or(true),
            // Event auto-publish (ADR-0039), on unless RESTACT_DISABLE_EVENTS is set.
            events_enabled: crate::events_enabled(),
            publish_default: std::sync::Arc::new(crate::policy::PublishList::builtin()),
            // Atomic-invocation consistency (ADR-0046): opt-in via
            // RESTACT_CONSISTENCY. The variable is on the worker allowlist, so both
            // backends commit identically.
            atomic_invocation: consistency_from_env() == "atomic-invocation",
            // Prefix-inherited object policy (ADR-0062), opt-in via
            // RESTACT_POLICY_INHERITANCE=1/true. Off by default → the policy
            // resolver never walks ancestors, so every object-plane gate is
            // byte-identical to today. The variable is on the worker allowlist, so
            // parent and worker resolve identically.
            policy_inheritance: policy_inheritance_from_env(),
            // Governed creation (ADR-0085), opt-in via RESTACT_GOVERNED_CREATION
            // =1/true. Off by default → check_creation_gate's ungoverned branch is
            // unconditional first-writer-owns, byte-identical to before this ADR.
            // The variable is on the worker allowlist.
            governed_creation: governed_creation_from_env(),
            // ADR-0085 D8, on the worker allowlist. A server has refused a bad value at boot before this.
            creation_allow: crate::policy::allow_list_or_nobody(
                "RESTACT_CREATION_ALLOW",
                std::env::var_os("RESTACT_CREATION_ALLOW").as_deref(),
            ),
            trusted_authors: crate::policy::trusted_authors_or_nobody(
                std::env::var_os("RESTACT_TRUSTED_AUTHORS").as_deref(),
            ),
            // The ancestor-creation guard (restact#292): a server overrides this with its
            // computed value; an isolation worker sets the one its parent handed it
            // (`run_worker`). The constructor reads no environment variable for it.
            ancestry_guard: crate::ancestry_guard::AncestryGuard::Off,
            object_binding: crate::policy::ObjectBinding::Strict,
            object_delete_supported: true,
            site_checks: None,
            verb_cap: None,
            egress_connector_prefix: crate::egress::connector_prefix_from_env(),
            secrets_backend: None,
            secret_lookup: None,
            // ADR-0095: not set here — mirrors `secrets_backend`
            // immediately above; wired in by `set_egress_config` once
            // `serve()`'s boot interlock has produced it.
            egress: None,
        };
        let exec = Self { ctx, store };
        let restore = matches!(role, StoreRole::Worker | StoreRole::IsolationWorker)
            .then(|| crate::phase_timing::worker("registry_restore"));
        exec.load_from_store(role)?;
        drop(restore);
        BLOB_READ.emit_worker("registry_blob_read");
        Ok(exec)
    }

    /// Writes the worker's invoke-time code-check reads as one phase line (#1816: an isolation worker reads a
    /// record's code when it runs, not at restore).
    pub(crate) fn emit_code_check_reads() {
        BLOB_READ.emit_worker("code_check_read");
    }

    /// The refusal every request gets while the registry may not describe the store: a reset's clear and wipe
    /// (ADR-0047), on a worker whose restore could not list the deployments (the client's retry starts a fresh worker),
    /// or on a node whose failed reset could not list what was left (its next reconcile lifts it).
    pub(crate) fn restore_refusal(&self) -> Option<InvokeError> {
        self.ctx.registry.unready().map(InvokeError::from)
    }

    /// See [`Executor::lookup_note`](crate::executors::Executor::lookup_note).
    pub(crate) fn lookup_note(&self) -> u64 {
        self.ctx.registry.note()
    }

    /// See [`Executor::miss_refusal`](crate::executors::Executor::miss_refusal).
    pub(crate) fn miss_refusal(&self, note: u64) -> Option<InvokeError> {
        let why = self.ctx.registry.since(note)?;
        // Ready then and now, so no rebuild is running: a reload dropped a verb, or a rebuild has come and gone.
        Some(if self.ctx.registry.ready_since(note) {
            InvokeError::Busy { detail: CHANGED_DETAIL.to_string(), retry_after_secs: 1 }
        } else {
            why.into()
        })
    }

    /// [`restore_refusal`](Self::restore_refusal) as a `Result`, for the object primitives that can carry it.
    pub(crate) fn refuse_unknown_registry(&self) -> std::result::Result<(), InvokeError> {
        self.restore_refusal().map_or(Ok(()), Err)
    }

    /// The resolved connector prefix, which the connector rules check. A worker's environment holds no egress
    /// setting, so the parent hands it over in the request.
    pub(crate) fn worker_hand_over(&self) -> Option<String> {
        self.ctx.egress_connector_prefix.clone()
    }

    /// Install what [`worker_hand_over`](Self::worker_hand_over) gave, replacing whatever the worker's own environment
    /// yielded, so both backends decide a verb's writes the same way.
    pub(crate) fn adopt_worker_hand_over(&mut self, connector_prefix: Option<String>) {
        self.ctx.egress_connector_prefix = connector_prefix;
    }

    /// Rebuild the in-memory resolution index from the durable store. Each record goes
    /// through [`index_one`](Self::index_one) (blob → index → source-runtime register), the
    /// same per-record path the cross-node reload uses (review M-B).
    fn load_from_store(&self, role: StoreRole) -> Result<()> {
        let mut list = matches!(role, StoreRole::Worker | StoreRole::IsolationWorker)
            .then(|| crate::phase_timing::worker("registry_list"));
        let recs = match self.store.deployments() {
            Ok(r) => r,
            // An empty registry would apply no declaration, so no role serves from it (ADR-0016). A server
            // refuses to boot; a worker must still reply, so it records the fault and refuses each request.
            Err(e) if role == StoreRole::Server => {
                anyhow::bail!("refusing to boot: could not read the deployments from the store: {e}")
            }
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: could not read deployments from store: {e}"
                );
                self.ctx.registry.set_list_unread(true);
                return Ok(());
            }
        };
        if let Some(l) = list.as_mut() {
            l.note(format_args!("records={}", recs.len()));
        }
        drop(list);
        if role == StoreRole::Server {
            Self::check_route_layout(&recs)?;
        }
        let mut blobs = BlobMemo::new();
        let loaded = recs.iter().filter(|rec| self.index_one(rec, &mut blobs, true)).count();
        // What the restore did read is not read again by the first call that runs it.
        if let Some(checks) = &self.ctx.code_checks {
            checks.lock_safe().0.extend(blobs.0);
        }
        if loaded > 0 {
            // A `tracing` event on stderr (conditional on `RESTACT_LOG`), never
            // stdout: a `--worker` process writes only its response to stdout.
            tracing::info!(
                target: crate::telemetry::facade::TARGET_WASM,
                "restored {loaded} verb(s) from {}", self.store.label()
            );
        }
        Ok(())
    }

    /// Rebuild the registry from whatever a failed wipe left in the store, fencing records whose code is gone. When
    /// the list cannot be read either, nothing is known about what the store holds, so the node refuses requests
    /// ([`restore_refusal`](Self::restore_refusal)) until a reconcile reads it. The caller holds the reconcile guard and
    /// passes its floor, so a deploy that lands during the read is not overwritten by an older record.
    pub(crate) fn reindex_after_failed_wipe(&self, floor: u64) {
        match self.store.deployments() {
            Ok(recs) => {
                let mut blobs = BlobMemo::new();
                for rec in &recs {
                    self.ctx.registry.with_floor(floor, || self.index_one(rec, &mut blobs, true));
                }
            }
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: could not read deployments after a failed store wipe: {e}"
                );
                self.ctx.registry.set_list_unread(true);
            }
        }
    }

    /// The server's boot check on the stored key layout: every deployment row must already
    /// be keyed by its canonical route (the registry key, the discovery spelling). A row
    /// under any other spelling (a renamed wildcard, an empty segment, a leading slash on a
    /// root verb), alone or beside its canonical twin, refuses the boot. The store is only
    /// read: nothing is re-keyed, merged or deleted, so the operator decides what to do
    /// with the rows. A worker holds the same store the server already checked, so it does
    /// not repeat this.
    fn check_route_layout(recs: &[DeploymentRecord]) -> Result<()> {
        // The boot path prints this error (anyhow's `Error: refusing to boot ...`), so it is not logged here as well.
        const SHOWN: usize = 20;
        let mut bad: Vec<String> = recs
            .iter()
            .filter_map(|rec| {
                let canonical = crate::registry::canonical_route(&rec.route);
                (canonical != rec.route).then(|| {
                    format!(
                        "'{}' (canonical form '{}')",
                        crate::egress::escape_field(&rec.route),
                        crate::egress::escape_field(&canonical)
                    )
                })
            })
            .collect();
        if bad.is_empty() {
            return Ok(());
        }
        bad.sort();
        let more = bad.len().saturating_sub(SHOWN);
        bad.truncate(SHOWN);
        let tail = if more > 0 { format!(" and {more} more") } else { String::new() };
        anyhow::bail!(
            "refusing to boot: the store holds deployments under non-canonical routes: {}{tail}. \
             The data directory predates the canonical key layout; no deployment row was changed. \
             Redeploy its verbs on a fresh data directory",
            bad.join(", ")
        )
    }

    /// Reload ONE route's registry entry from the durable store (ADR-0050 cross-node
    /// control-plane sync). A peer node that deploys / removes / re-policies a verb
    /// `pg_notify`s `restact_deployments` with the route; this node's deployment LISTEN
    /// loop calls this so its in-memory registry converges. Re-index if a record
    /// exists; drop the exact `(path, verb)` entry if the peer removed it. Best-effort —
    /// a transient store error is logged, not fatal.
    // Driven by the PostgreSQL deployment listener; unused in a default build.
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub fn reload_route(&self, route: &str) {
        // ADR-0100 D10: `route` is a PEER's `pg_notify` payload, so every log site escapes it.
        match self.refresh_route(route) {
            Ok(()) => self.ctx.registry.warned_clear(&format!("reload:{route}")),
            Err(e) if is_unloadable(&e) => {
                // Permanent until repaired, so say it once per route (as `index_one` does), not on every NOTIFY.
                if self.ctx.registry.warn_first(format!("reload:{route}")) {
                    let route = crate::egress::escape_field(route);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: registry reload: the stored record for '{route}' could not be loaded: {e}"
                    );
                }
            }
            Err(e) => {
                let route = crate::egress::escape_field(route);
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_GUEST_WASM,
                    "warning: registry reload of '{route}' failed to read store: {e}"
                );
            }
        }
    }

    /// [`reload_route`](Self::reload_route) returning the store error (restact#204): re-read ONE
    /// route under the reconcile mutex, with a floor. For a caller holding no cluster lock.
    pub fn refresh_route(&self, route: &str) -> std::io::Result<()> {
        // Reconciles run one at a time; the floor is taken before the store read, so anything
        // this node writes or removes after it is newer than the read.
        let (_reconcile, floor) = self.ctx.registry.begin_reconcile();
        self.refresh_one(route, floor)
    }

    /// Re-read ONE route the caller holds the cluster lock on (`verb:K`, plus the anchor under a
    /// coupled binding), WITHOUT the reconcile mutex or a floor (restact#1177). Sound because no
    /// writer can change K's row while the caller holds the lock, so this read is the newest value
    /// any concurrent reconcile can read: the stored row is applied unconditionally (a fresh
    /// stamp), and a removal tombstones while a reconcile runs, so an older snapshot cannot undo
    /// either. A floor here would be unsafe: a reconcile could insert K's stale record after our
    /// mark and our insert would then skip.
    pub fn refresh_held(&self, route: &str) -> std::io::Result<()> {
        self.refresh_held_repairing(route, &crate::executors::no_repair)
    }

    /// [`refresh_held`](Self::refresh_held), also fencing a record whose code is lost when `may_repair`
    /// admits the request, so the write's own gates decide it (ADR-0155 D4).
    pub(crate) fn refresh_held_repairing(
        &self,
        route: &str,
        may_repair: crate::executors::MayRepair<'_>,
    ) -> std::io::Result<()> {
        match self.store.deployment(&crate::registry::canonical_route(route))? {
            Some(rec) => {
                let mut blobs = BlobMemo::new();
                // A write is decided against a fence (ADR-0016): one this node already holds for this code, or one
                // for lost code the request may repair. Any other unloadable record fails the write closed.
                let (object_path, verb) = split_route(&rec.route);
                if !self.index_one(&rec, &mut blobs, false) {
                    let verdict = blobs.cached(&rec.sha256);
                    // Lost is absent or failing verification, never a read that may work next time.
                    let lost = matches!(verdict, Some(Ok(None) | Err(BlobFault { permanent: true, .. })));
                    if !self.ctx.registry.is_fenced_at(object_path, verb, &rec.sha256) && !(lost && may_repair(&rec)) {
                        return Err(Self::unloadable(&rec, &blobs));
                    }
                    // Fenced from the record just read, so the gates judge the stored policy.
                    self.fence(&rec, verdict.and_then(|v| v.err()).map_or(CodeFault::Missing, |e| e.code_fault()));
                }
            }
            None => {
                let (object_path, verb) = split_route(route);
                let (_, gone) = self.ctx.registry.remove_exact_gone(object_path, verb);
                self.ctx.drop_unreferenced(gone);
            }
        }
        Ok(())
    }

    /// Re-read from the store EVERY definition of `route`'s verb that could resolve for the path
    /// (the route itself, wildcard and root definitions), and drop each local match the store no
    /// longer has, so an instance-path write decides against the definition the STORE resolves,
    /// not this node's stale registry (restact#1167). For a caller holding NO cluster lock (it may
    /// wait on the reconcile mutex behind `reload_all`, #1177). The caller skips it when the exact
    /// key is stored, since that is the most specific definition.
    ///
    /// Cost: any authenticated caller can reach this before authorization. The range scans run
    /// BEFORE this node's reconcile mutex is taken, so a slow scan never blocks LISTEN reloads; the
    /// mutex is held only for the per-candidate single-row reads and applies. The first-segment scan
    /// grows with that subtree's route count.
    pub fn refresh_definitions(&self, route: &str) -> std::io::Result<()> {
        let (object_path, verb) = split_route(route);
        let first = crate::registry::split_segments(object_path).first().copied();
        let mut routes: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        // Exact prefixes only (`c1/`, `c1:`, never the bare `c1`, which would list `c10:go`): the first
        // segment, `{id}` for the leading-wildcard definitions, and `:` for the root verbs.
        let mut prefixes = vec![":".to_string()];
        for seg in first.into_iter().chain(first.map(|_| "{id}")) {
            prefixes.extend([format!("{seg}/"), format!("{seg}:")]);
        }
        for prefix in prefixes {
            routes.extend(
                self.store
                    .deployment_routes(&prefix, Some(verb))?
                    .into_iter()
                    .filter(|r| crate::registry::route_could_resolve(r, object_path)),
            );
        }
        // The store scans above ran WITHOUT the reconcile mutex (restact#1197). Routes are only a
        // candidate list; take the mutex and floor now, before the per-candidate store reads, so each
        // applied record is still ordered against `reload_all`. The LOCAL candidates are sampled only
        // after the mutex: a reconcile can insert a peer's definition that the peer has since deleted
        // (absent from the scan), and it must be re-read here to be dropped. Only a route a peer ADDS
        // between the scan and the mutex is missed, like a definition created during the lock wait (#1196).
        let (_reconcile, floor) = self.ctx.registry.begin_reconcile();
        routes.extend(self.ctx.registry.matching_routes(object_path, verb));
        // Refresh every candidate; a failure only matters if that candidate could be the one that resolves.
        let mut failed: Vec<(&String, std::io::Error)> = Vec::new();
        for r in &routes {
            if let Err(e) = self.refresh_one(r, floor) {
                failed.push((r, e));
            }
        }
        if failed.is_empty()
            || !self.ctx.registry.failed_could_outrank(object_path, verb, failed.iter().map(|(r, _)| r.as_str()))
        {
            return Ok(());
        }
        // The error of a candidate that could be the resolved one, not merely the first in set order.
        let at = failed
            .iter()
            .position(|(r, _)| self.ctx.registry.failed_could_outrank(object_path, verb, std::iter::once(r.as_str())));
        Err(failed.swap_remove(at.unwrap_or(0)).1)
    }

    /// The error for a present record this node could not turn into a registry entry. A blob READ
    /// error is a plain error (a retry can heal it, like any store read); an absent blob or a record
    /// that fails to index is [`UnloadableRecord`], permanent until it is repaired.
    fn unloadable(rec: &DeploymentRecord, blobs: &BlobMemo) -> std::io::Error {
        match blobs.0.get(&rec.sha256) {
            Some(Err(e)) if !e.permanent => std::io::Error::other(format!("blob read failed: {}", e.text)),
            _ => std::io::Error::other(UnloadableRecord(
                "the stored deployment could not be loaded on this node".to_string(),
            )),
        }
    }

    /// Test seam: index `rec` the way a reconcile that took `floor` would (a stale snapshot).
    #[cfg(test)]
    pub(crate) fn reconcile_insert_at_floor(&self, rec: &DeploymentRecord, floor: u64) -> bool {
        self.ctx.registry.with_floor(floor, || self.index_one(rec, &mut BlobMemo::new(), false))
    }

    /// Read, index and verify ONE route under an already-held reconcile guard and its `floor`.
    fn refresh_one(&self, route: &str, floor: u64) -> std::io::Result<()> {
        // Indexed single-row fetch (review P-H1): a per-route reload must not full-table-
        // scan `deployments` once per node per deploy.
        let rec = self.store.deployment(&crate::registry::canonical_route(route))?;
        match rec {
            Some(rec) => {
                let mut blobs = BlobMemo::new();
                let indexed = self.ctx.registry.with_floor(floor, || self.index_one(&rec, &mut blobs, false));
                // A present record this node could not turn into a registry entry (blob read
                // error, blob absent, unloadable or retired component) must not read as "no such
                // route" or keep a stale entry: the caller would create-over it or let another
                // principal own it. Fail closed (restact#204). `index_one` answers true on a
                // legitimate floor skip (a newer local write), so that is not a failure.
                if !indexed {
                    return Err(Self::unloadable(&rec, &blobs));
                }
            }
            None => {
                // Removed on the peer → drop locally (exact pattern, not an ancestor walk).
                let (object_path, verb) = split_route(route);
                let (_, gone) = self.ctx.registry.remove_exact_unless_newer_gone(object_path, verb, floor);
                self.ctx.drop_unreferenced(gone);
            }
        }
        Ok(())
    }

    /// Full registry reconcile from the durable store (ADR-0050): re-index every stored
    /// deployment and DROP any in-memory entry the store no longer has. Run by the
    /// deployment listener on each (re)connect and periodically, so a NOTIFY missed
    /// during a disconnect can't leave a route permanently stale (the control-plane
    /// analogue of the event catch-up drain).
    ///
    /// Reconciles are serialized, so a snapshot is never older than an earlier reconcile's
    /// result. Read-your-writes: the snapshot is older than anything this node writes or removes
    /// while the reconcile runs. An entry written after the snapshot began (see
    /// `Registry::mark`) is neither replaced nor dropped, a removal made after it is not undone
    /// (the registry keeps a tombstone until the next reconcile), and a drop candidate is
    /// re-checked against the store. A verb that is in the store is never dropped.
    /// Per tick this reads the deployments table once, plus one indexed single-row read per
    /// registry entry the snapshot lacks, plus each distinct changed code blob once, however many
    /// records point at it (a record whose registered code is unchanged reads none).
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    pub fn reload_all(&self) {
        let (reconcile, floor) = self.ctx.registry.begin_reconcile();
        let recs = match self.store.deployments() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: registry reconcile failed to read store: {e}"
                );
                return;
            }
        };
        let want: HashSet<String> = recs.iter().map(|r| r.route.clone()).collect();
        // Drop entries the store no longer carries (a peer removed them during a gap), each
        // re-checked against the store with an indexed single-row read first.
        // Dormant uploads too: their property declarations stay in force until they are dropped.
        let mut removing = false;
        for route in self.ctx.registry.uploaded_routes() {
            let (object_path, verb) = split_route(&route);
            if want.contains(&route) {
                continue;
            }
            match self.store.deployment(&crate::registry::canonical_route(&route)) {
                Ok(None) => {
                    // A peer's reset removes declarations here: a read that overlaps it is refused (ADR-0047).
                    if !std::mem::replace(&mut removing, true) {
                        self.ctx.registry.note_removal(&reconcile);
                    }
                    let (_, gone) = self.ctx.registry.remove_exact_unless_newer_gone(object_path, verb, floor);
                    self.ctx.drop_unreferenced(gone);
                }
                Ok(Some(_)) => {}
                Err(e) => {
                    let route = crate::egress::escape_field(&route);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_WASM,
                        "warning: registry reconcile kept '{route}': store re-check failed: {e}"
                    );
                }
            }
        }
        let mut blobs = BlobMemo::new();
        for rec in &recs {
            self.ctx.registry.with_floor(floor, || self.index_one(rec, &mut blobs, true));
        }
        // Every stored record is indexed again, so this also answers a refusal raised by an unreadable list.
        self.ctx.registry.set_list_unread(false);
    }

    /// Record, for a component verb, a stored import naming an interface the host no longer
    /// defines. The stored import NAMES alone show it; no compile is needed.
    fn note_if_unlinkable(&self, rec: &DeploymentRecord) {
        if rec.source_sha256.is_none() {
            if let Some(import) = undefined_host_interface(&rec.imports) {
                self.ctx.note_unlinkable_at_boot(&rec.sha256, &rec.route, &import);
            }
        }
    }

    /// Index a single deployment record into the registry: read its blob (unless the registered
    /// entry already runs this code, which needs no read), index it, and
    /// (for a source-language verb) ensure its interpreter runtime is registered. The
    /// per-record core shared by startup ([`load_from_store`](Self::load_from_store)) AND
    /// the cross-node reload paths, so they can't drift (review M-B). Returns whether a
    /// verb was indexed (for the startup count). With `fence`, a record whose code cannot be read is kept as a
    /// fenced entry ([`fence`](Self::fence)); the single-route refreshes pass `false` and decide what a
    /// failure means.
    fn index_one(&self, rec: &DeploymentRecord, blobs: &mut BlobMemo, fence: bool) -> bool {
        // A script verb runs on its record's runner, so that runner's entry is pinned even when the
        // runner is withdrawn or another build is registered now (ADR-0172 D5).
        if rec.source_sha256.is_some() {
            self.ctx.pin_runner(&rec.sha256);
        }
        // ADR-0100 D10: `rec.route` is the
        // DEPLOYER's own route (F-1 proved a `%0A`-bearing one deploys with
        // 201) -- escaped once for all three rehydration warnings below.
        let route_esc = crate::egress::escape_field(&rec.route);
        let warn_key = format!("{}|{}", rec.route, rec.sha256);
        // A record whose registered entry already runs this code needs no blob read: the code
        // was read and checked when that entry was indexed, and only the record's other fields
        // (policy, limits, properties) can differ.
        let (object_path, verb) = split_route(&rec.route);
        // #1092: a hook-named FUNCTION can only come from before the deploy-time kind rule. Load it
        // (discovery publishes it as an ordinary verb) but say it should be redeployed.
        if is_hook_name(verb)
            && rec.kind == VerbKind::Function
            && self.ctx.registry.warn_first(format!("{warn_key}|hook-fn"))
        {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: '{route_esc}' is a lifecycle hook name deployed as a function; it must be redeployed as an action"
            );
        }
        let same_code = self.ctx.registry.uploaded_sha(object_path, verb).as_deref() == Some(rec.sha256.as_str());
        // An isolation worker whose record states the kind indexes it unread; the call that runs the code
        // reads it (restactd#1816). A record without the kind is read as on every other node.
        let kind_known = self.ctx.code_checks.is_some() && (rec.component || rec.source_sha256.is_some());
        let indexed = if same_code || kind_known {
            let ok = self.index_record_checked(rec, true).is_ok();
            if ok {
                self.note_if_unlinkable(rec);
            }
            ok
        } else {
            match blobs.get(self.store.as_ref(), &rec.sha256) {
                Ok(Some(is_component)) => match self.index_record_checked(rec, is_component) {
                    Ok(()) => {
                        // The stored import NAMES alone show a removed interface; no compile needed.
                        self.note_if_unlinkable(rec);
                        true
                    }
                    Err(e) => {
                        if self.ctx.registry.warn_first(warn_key.clone()) {
                            tracing::warn!(
                                target: crate::telemetry::facade::TARGET_GUEST_WASM,
                                "warning: skip '{}': {e:?}", route_esc
                            );
                        }
                        false
                    }
                },
                Ok(None) => {
                    if self.ctx.registry.warn_first(warn_key.clone()) {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_GUEST_WASM,
                            "warning: blob {} missing for '{}'", rec.sha256, route_esc
                        );
                    }
                    if fence {
                        self.fence(rec, CodeFault::Missing);
                    }
                    false
                }
                Err(e) => {
                    if self.ctx.registry.warn_first(warn_key.clone()) {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_GUEST_WASM,
                            "warning: blob read failed for '{}': {e}", route_esc
                        );
                    }
                    if fence {
                        self.fence(rec, e.code_fault());
                    }
                    false
                }
            }
        };
        if indexed {
            self.ctx.registry.warned_clear(&warn_key);
        }
        // A source verb's runtime is registered by every node at startup, but re-affirm it
        // from the record (idempotent) so a reload is self-contained (a process-isolation
        // worker never runs bootstrap; a restart whose runner file is gone still has the
        // runner blob in the store).
        if rec.source_sha256.is_some() && !self.ctx.withdrawn_runtimes.lock_safe().contains(&rec.source_media_type) {
            self.ctx
                .script_runners
                .lock_safe()
                .entry(rec.source_media_type.clone())
                .or_insert_with(|| ScriptRuntime { sha256: rec.sha256.clone(), imports: rec.imports.clone() });
        }
        indexed
    }

    /// A record whose code cannot be read keeps its place in the registry, so its property declarations,
    /// policy, rank and paused flag still apply and it still shadows what it shadowed; invoking it answers
    /// 503 (ADR-0016). It replaces any held entry, so the record's current declarations apply and superseded
    /// code stops running; an entry already running this record's code never reaches here (`index_one` skips the
    /// blob read for it).
    fn fence(&self, rec: &DeploymentRecord, fault: CodeFault) {
        self.insert_record(rec, Some(fault));
    }

    /// Index stored bytes WITHOUT compiling (lazy; PERF-C2). Imports come from
    /// the record, which is authoritative. The runnable component is compiled on
    /// first invocation.
    pub(crate) fn index_record(&self, rec: &DeploymentRecord, bytes: &[u8]) -> std::result::Result<(), DeployError> {
        self.index_record_checked(rec, looks_like_component(bytes))
    }

    /// [`index_record`](Self::index_record) with the per-blob component verdict supplied by
    /// the caller, so a load that indexes many records sharing one blob checks it once.
    fn index_record_checked(&self, rec: &DeploymentRecord, is_component: bool) -> std::result::Result<(), DeployError> {
        // A record from before ADR-0024 retired the core-module path points at
        // core-module bytes (no source binding, not a component) — it would
        // 500-trap at invoke. Skip it at load with a clear message rather than
        // indexing a landmine that masquerades as healthy in discovery.
        if rec.source_sha256.is_none() && !is_component {
            return Err(DeployError::InvalidComponent(
                "uses the retired core-module execution path; re-deploy as wasm or text/javascript".into(),
            ));
        }
        self.insert_record(rec, None);
        Ok(())
    }

    /// Insert `rec` as a registry entry: runnable, or fenced when `code_fault` is set.
    fn insert_record(&self, rec: &DeploymentRecord, code_fault: Option<CodeFault>) {
        // The persisted manifest is authoritative: an empty list means the verb imports
        // nothing, so indexing never compiles.
        let imports = rec.imports.clone();
        let limits = Limits { fuel: rec.fuel, memory_bytes: rec.memory_bytes, wall_clock_ms: rec.wall_clock_ms };
        let allowed_calls: HashSet<String> = rec.allowed_calls.iter().cloned().collect();
        // Kinds are read, never recomputed, so every node and backend enforce the recorded ones; an
        // undeclared name is ignored and a function loads none (ADR-0043).
        let action_calls: HashSet<String> = if rec.kind == VerbKind::Action {
            rec.action_calls.iter().filter(|c| allowed_calls.contains(*c)).cloned().collect()
        } else {
            HashSet::new()
        };
        let call_owners: std::collections::BTreeMap<String, String> = rec
            .call_owners
            .iter()
            .filter(|(c, _)| allowed_calls.contains(*c))
            .map(|(c, o)| (c.clone(), o.clone()))
            .collect();
        let policy = rec.policy();
        let held = held_grants(rec);
        let ScriptGrants { compose: granted_compose, object: granted_data, event: granted_event, llm: granted_llm } =
            effective_grants(rec);
        // ADR-0111 F5: `$`-prefixed names are host-reserved; the management API
        // refuses new declarations of them, and a legacy stored one is dropped
        // here (inert) so it can never govern a data-plane write.
        let data_properties: Vec<std::sync::Arc<PropertyDef>> = rec
            .data_properties
            .iter()
            .filter(|p| {
                let reserved = crate::wasm_exec::props::is_reserved_property(&p.name);
                if reserved {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_GUEST_WASM,
                        "warning: dropping legacy declaration of reserved property '{}' on route '{}' (names beginning with '$' or '@' are host-reserved)",
                        crate::egress::escape_field(&p.name),
                        crate::egress::escape_field(&rec.route)
                    );
                }
                !reserved
            })
            .map(|p| std::sync::Arc::new(p.to_def()))
            .collect();
        let (object_path, verb) = split_route(&rec.route);
        let gone = self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: rec.sha256.clone(),
                kind: rec.kind,
                limits,
                imports,
                allowed_calls,
                action_calls,
                call_owners,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                granted_llm,
                declared: DeclaredGrants {
                    compose: rec.granted_compose,
                    data: rec.granted_data,
                    event: rec.granted_event,
                    llm: rec.granted_llm,
                    held,
                    settled: rec.grants_held.is_some(),
                },
                http: rec.http.clone(),
                source_media_type: rec.source_media_type.clone(),
                source_sha256: rec.source_sha256.clone(),
                produces: rec.produces.clone(),
                description: rec.description.clone(),
                // The union of the stored tokens and the shape's, so a record written without the stamp is refused too.
                requires: crate::http_verb::stamped(&rec.requires, rec.http.as_ref()),
                schemas: crate::registry::VerbSchemas {
                    input: rec.input_schema.clone().map(Into::into),
                    output: rec.output_schema.clone().map(Into::into),
                },
                data_properties,
                runs_as_owner: rec.runs_as_owner,
                invoker_grant: rec.invoker_grant,
                invoker_via: rec.invoker_via.clone(),
                elevated: rec.delegation.stamp.clone(),
                paused: rec.paused,
                owner_authored: rec.owner_authored(),
                code_writer: rec.code_writer(),
                anonymous_code: rec.anonymous_code(),
                code_fault,
                native: None,
            },
        );
        self.ctx.drop_unreferenced(gone);
    }

    /// Compile component bytes without the charge ceiling, for tests and probes that measure what the ceiling
    /// would refuse. The upload path is [`Self::compile_code`], which holds the compile to it.
    #[cfg(test)]
    pub fn compile(&self, bytes: &[u8]) -> Result<Component> {
        let unbounded =
            crate::wasm_exec::component_charge::CensusPolicy { ceiling: u64::MAX, ..self.ctx.census.clone() };
        crate::compile_cache::load_component_under(
            &unbounded,
            &crate::compile_child::CompileMode::InProcess,
            self.ctx.compile_cache.as_deref(),
            &self.ctx.engine,
            bytes,
        )
        .map(|(component, _census)| component)
        .map_err(|f| anyhow::anyhow!("{}", f.detail))
    }

    /// This executor's compile-cache counters (ADR-0119); all zero with the disk cache off.
    #[cfg(test)]
    pub fn compile_cache_stats(&self) -> crate::compile_cache::CompileCacheStats {
        self.ctx.compile_cache.as_ref().map(|c| c.stats()).unwrap_or_default()
    }

    /// What the loaded-component cache holds and how its loads were served (ADR-0168 D8).
    #[cfg(test)]
    pub(crate) fn loaded_stats(&self) -> super::pre_cache::CacheStats {
        self.ctx.pre_cache.lock_safe().stats()
    }

    /// A reader of the bytes the pinned runners hold, for the boot line printed once they are registered.
    pub(crate) fn pinned_bytes_reader(&self) -> impl Fn() -> u64 + Send + Sync + 'static {
        let cache = self.ctx.pre_cache.clone();
        move || cache.lock_safe().stats().pinned_bytes
    }

    /// The accounts' shares of the instance pool, which the boot sets once it has read the caps on concurrent calls.
    pub(crate) fn pool_shares(&self) -> Arc<super::pool_share::PoolShares> {
        self.ctx.pool_shares.clone()
    }

    /// Whether any authentication is configured: the anonymous key's share of the loaded-component bound.
    pub(crate) fn set_loaded_auth(&self, auth: bool) {
        self.ctx.pre_cache.lock_safe().set_auth(auth);
    }

    /// The embedder's site checks; `serve()` passes the registry it built at boot (ADR-0221).
    pub(crate) fn set_site_checks(&mut self, site_checks: Option<Arc<crate::site_checks::registry::SiteRegistry>>) {
        self.ctx.site_checks = site_checks;
    }

    /// The context a preparation reads through, for the parent of an isolation worker.
    pub(crate) fn site_ctx(&self) -> ExecCtx {
        self.ctx.clone()
    }

    pub(crate) fn site_checks(&self) -> Option<Arc<crate::site_checks::registry::SiteRegistry>> {
        self.ctx.site_checks.clone()
    }

    /// The most a loaded component may be charged on this host.
    pub(crate) fn census_ceiling(&self) -> u64 {
        self.ctx.census.ceiling
    }

    /// The fingerprint of this executor's engine, which a compile child's artifact must carry to open here.
    pub(crate) fn engine_fingerprint(&self) -> restact_cwasm::Fingerprint {
        restact_cwasm::Fingerprint::of(&self.ctx.engine)
    }

    /// The switch boot flips on for its own compiles and off before it serves.
    pub(crate) fn compile_parallel_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.ctx.compile_parallel.clone()
    }

    /// The compile-cache root, when the disk cache is on.
    pub(crate) fn compile_cache_root(&self) -> Option<std::path::PathBuf> {
        self.ctx.compile_cache.as_ref().map(|c| c.config().root().to_path_buf())
    }

    /// Turn eviction off and probe the bound lock, until the boot pass (ADR-0172 D5). The server takes
    /// it before the bootstrap, which registers runners and seeds examples whose entries must not be
    /// evicted by their own writes.
    pub(crate) fn hold_compile_cache(&self) -> Option<crate::compile_cache::CacheHold> {
        self.ctx.compile_cache.as_ref().map(|c| crate::compile_cache::CacheHold::new(c.clone()))
    }

    /// The disk cache, so a test can reach its bound seams.
    #[cfg(test)]
    pub(crate) fn compile_cache_for_test(&self) -> Option<Arc<crate::compile_cache::CompileCache>> {
        self.ctx.compile_cache.clone()
    }

    /// The boot pass (ADR-0172 D6), which consumes the hold. Server process only, never a worker.
    #[cfg(test)]
    pub(crate) fn boot_compile_cache_pass(&self, hold: Option<crate::compile_cache::CacheHold>) {
        if let Some(h) = hold {
            h.boot_pass();
        }
    }

    #[cfg(test)]
    pub(crate) fn compile_cache_handle(&self) -> Option<Arc<crate::compile_cache::CompileCache>> {
        self.ctx.compile_cache.clone()
    }

    /// Compile uploaded bytes into a runnable component plus its import display
    /// ids. A non-component upload (e.g. a plain core module) fails here as
    /// `InvalidComponent` — `Component::from_binary` rejects it. Does NOT apply
    /// the import allow-list — callers run `check_imports`.
    pub(crate) fn compile_code(&self, bytes: &[u8]) -> std::result::Result<(Component, Vec<String>, u64), DeployError> {
        self.compile_runner_code(bytes).map_err(|e| e.error)
    }

    /// [`compile_code`](Self::compile_code) for a trusted runner: the failure also carries the compile limit that
    /// ended the compile, so the boot line can name it.
    pub(crate) fn compile_runner_code(
        &self,
        bytes: &[u8],
    ) -> std::result::Result<(Component, Vec<String>, u64), RunnerRegisterError> {
        // A worker, with or without its artifact channel, never compiles (ADR-0180 D5).
        if self.ctx.artifact.is_some() || self.ctx.artifact_only {
            return Err(DeployError::Internal("a worker does not compile".into()).into());
        }
        let (component, census) = match &self.ctx.compile_mode {
            crate::compile_child::CompileMode::InProcess => {
                // Compile memory grows with function count, so refuse before compiling (ADR-0082).
                check_component_count(bytes, self.ctx.max_component_functions)
                    .map_err(|(_, e)| e)
                    .map_err(|e| DeployError::invalid_component("", &e))?;
                self.ctx.load_component(bytes).map_err(|f| {
                    crate::compile_cache::log_charge_refusal(
                        "deploy",
                        self.ctx.census.ceiling,
                        || crate::store::sha256_hex(bytes),
                        &f,
                    );
                    DeployError::invalid_component("", &f.detail)
                })?
            }
            // The child counts and compiles, so this process parses none of the upload.
            mode @ crate::compile_child::CompileMode::Child(_) => {
                let mode = mode.with_count_limit(Some(self.ctx.max_component_functions)).with_parallel(
                    self.ctx.compile_parallel.load(std::sync::atomic::Ordering::Relaxed)
                        || crate::compile_child::reseed_threads_active(),
                );
                crate::compile_cache::load_component_under(
                    &self.ctx.census,
                    &mode,
                    self.ctx.compile_cache.as_deref(),
                    &self.ctx.engine,
                    bytes,
                )
                .map_err(|f| {
                    crate::compile_cache::log_charge_refusal(
                        "deploy",
                        self.ctx.census.ceiling,
                        || crate::store::sha256_hex(bytes),
                        &f,
                    );
                    let limit = f.limit;
                    RunnerRegisterError { limit, error: deploy_error_of(f) }
                })?
            }
        };
        let imports = self.import_names(&component);
        let charge = component_charge::component_charge(&component, &census);
        Ok((component, imports, charge))
    }

    /// The interface ids a component imports (e.g. `wasi:sockets/tcp@0.2.6`).
    pub fn import_names(&self, component: &Component) -> Vec<String> {
        component.component_type().imports(&self.ctx.engine).map(|(name, _item)| name.to_string()).collect()
    }
}

/// The deploy error a failed compile maps to, by the class's status.
pub(crate) fn deploy_error_of(f: crate::compile_child::CompileFailure) -> DeployError {
    match f.class.deploy_status() {
        400 => DeployError::invalid_component("", &f.detail),
        500 => DeployError::Internal(f.detail),
        _ => DeployError::Unavailable(f.detail, Retry::Invited),
    }
}

/// A refresh failure caused by a PRESENT record this node cannot load (an absent code blob, a retired
/// component): permanent until it is repaired, unlike a store read error.
#[derive(Debug)]
pub(crate) struct UnloadableRecord(pub String);

impl std::fmt::Display for UnloadableRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnloadableRecord {}

pub(crate) fn is_unloadable(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<UnloadableRecord>())
}

/// The 503 detail for a stored record this node cannot load.
const UNLOADABLE_DETAIL: &str = "the stored verb cannot be loaded on this node; an operator must repair it";

/// The refusal for a failed registry refresh: a record this node cannot load is lasting, a read error is not.
pub(crate) fn refresh_failure(e: &std::io::Error) -> InvokeError {
    if is_unloadable(e) {
        InvokeError::Unavailable(UNLOADABLE_DETAIL.to_string())
    } else {
        let detail = "the verb registry could not be refreshed from the store; retry".to_string();
        InvokeError::Busy { detail, retry_after_secs: 1 }
    }
}

/// Per-load memo of stored blobs: each distinct `sha256` is read from the store at most
/// once per load (startup, `reload_all`, a single-route reload) and its component verdict
/// computed once, so every route sharing a blob gets the same result and a load's cost
/// follows the number of distinct blobs rather than the number of verbs. Only the verdict
/// is kept, not the bytes. A load's memo lives for that load only, so a replaced blob is never served
/// stale. An isolation worker also keeps one for its life (`ExecCtx::code_checks`); that is safe because
/// a worker serves a single request.
pub(super) struct BlobMemo(std::collections::HashMap<String, BlobVerdict>);

/// The worker's component-blob reads, reported as two phase lines: those while it restores the registry, then those
/// its invoke-time code checks make.
static BLOB_READ: crate::phase_timing::Accum = crate::phase_timing::Accum::new();

/// A blob read's outcome: whether it is a component, absent, or why the read failed.
pub(super) type BlobVerdict = std::result::Result<Option<bool>, BlobFault>;

/// A failed blob read. A permanent one (bytes that fail verification, or sit over the size ceiling) is repeated by
/// every retry, so it is answered like an absent blob rather than as a transient fault.
#[derive(Clone)]
pub(super) struct BlobFault {
    text: String,
    permanent: bool,
}

impl std::fmt::Display for BlobFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl BlobFault {
    pub(super) fn code_fault(&self) -> CodeFault {
        if self.permanent {
            CodeFault::Missing
        } else {
            CodeFault::ReadError
        }
    }
}

impl BlobMemo {
    fn new() -> Self {
        Self(std::collections::HashMap::new())
    }

    /// Whether the blob is a component; `Ok(None)` when absent.
    pub(super) fn get(&mut self, store: &dyn crate::store::Store, sha: &str) -> BlobVerdict {
        if let Some(hit) = self.cached(sha) {
            return hit;
        }
        let fresh = Self::read(store, sha);
        self.remember(sha, fresh.clone());
        fresh
    }

    /// The verdict already held for `sha`, if any.
    pub(super) fn cached(&self, sha: &str) -> Option<BlobVerdict> {
        self.0.get(sha).cloned()
    }

    /// One read of `sha` from `store`, kept apart from the memo so a caller can read without holding its lock.
    /// Timed for the worker's phase lines: a restore read counts toward `registry_blob_read`, an invoke-time code
    /// check toward `code_check_read`.
    pub(super) fn read(store: &dyn crate::store::Store, sha: &str) -> BlobVerdict {
        let started = crate::phase_timing::stamp();
        let read = crate::store::read_blob(store, sha, crate::store::BlobClass::Component);
        BLOB_READ.add(started, read.as_ref().ok().and_then(|b| b.as_ref()).map_or(0, |b| b.len() as u64));
        match read {
            Ok(Some(b)) => Ok(Some(looks_like_component(&b))),
            Ok(None) => Ok(None),
            Err(e) => Err(BlobFault { permanent: crate::store::is_blob_integrity_fault(&e), text: e.to_string() }),
        }
    }

    pub(super) fn remember(&mut self, sha: &str, verdict: BlobVerdict) {
        self.0.insert(sha.to_string(), verdict);
    }
}

/// Epoch tick of the engine's ticker thread.
const EPOCH_TICK_MS: u64 = 10;
const EPOCH_TICK: std::time::Duration = std::time::Duration::from_millis(EPOCH_TICK_MS);

fn nanos(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// An engine, its linker, the clock of its epoch and the slots of its pool, `None` for the on-demand allocator.
type EngineParts = (Engine, Arc<Linker<HostState>>, Arc<EpochClock>, Option<PoolSlots>);

/// Keeps the engine's epoch in step with elapsed time. A sleep can end late (macOS does this with short ones, and so
/// does any starved machine), so a wake adds every tick that has passed and not one.
pub(super) struct EpochClock {
    start: std::time::Instant,
    /// The time the epoch holds, a whole number of ticks.
    counted_ns: std::sync::atomic::AtomicU64,
}

impl EpochClock {
    /// The most ticks one wake adds (a minute), so the wake after a long pause of the process stays short. The time
    /// over it is dropped.
    const MAX_CATCH_UP: u64 = 60_000 / EPOCH_TICK_MS;

    fn new() -> Self {
        EpochClock { start: std::time::Instant::now(), counted_ns: Default::default() }
    }

    /// The whole ticks between what the epoch holds and `elapsed`, uncapped.
    fn behind(&self, elapsed: std::time::Duration) -> u64 {
        let counted = self.counted_ns.load(Ordering::Acquire);
        nanos(elapsed).saturating_sub(counted) / nanos(EPOCH_TICK)
    }

    /// Bring the epoch up to `elapsed`, one `step` a tick, and return how long to sleep until the next one is due.
    /// Only the ticker calls this. The ticks count as paid after the last step, so a call that starts in between
    /// can only get too many of them and never too few.
    fn catch_up(&self, elapsed: std::time::Duration, mut step: impl FnMut()) -> std::time::Duration {
        let behind = self.behind(elapsed);
        for _ in 0..behind.min(Self::MAX_CATCH_UP) {
            step();
        }
        let counted = self.counted_ns.load(Ordering::Relaxed) + behind * nanos(EPOCH_TICK);
        self.counted_ns.store(counted, Ordering::Release);
        std::time::Duration::from_nanos((counted + nanos(EPOCH_TICK)).saturating_sub(nanos(elapsed)))
    }

    fn owed_at(&self, elapsed: std::time::Duration) -> u64 {
        self.behind(elapsed).min(Self::MAX_CATCH_UP)
    }

    /// The ticks the next wake adds for time that is already over. A deadline counted from the epoch adds them, or
    /// the call would be stopped early by time from before its start.
    pub(super) fn owed(&self) -> u64 {
        self.owed_at(self.start.elapsed())
    }

    /// Tests only: a clock no ticker serves, `behind` late.
    #[cfg(test)]
    pub(super) fn overdue(behind: std::time::Duration) -> Self {
        let clock = Self::new();
        EpochClock { start: clock.start.checked_sub(behind).expect("the machine has been up that long"), ..clock }
    }
}

/// What one frame of an ordinary verb holds besides its one memory: its own table and the import shim's.
const FRAME_TABLES: u32 = 2;
/// The most invocations the pool is sized for. At `MAX_DEPTH` frames each their memories reserve about 32 TiB
/// of address space, a quarter of the 47 bits a process has. A higher `RESTACT_MAX_WASM_INFLIGHT`, or none,
/// can run out of slots when enough calls compose deeply at once.
const POOL_MAX_INFLIGHT: usize = 1024;
/// Tests only: the frames the pool of a single test's own engine holds.
#[cfg(test)]
const TEST_POOL_FRAMES: u32 = 256;
/// Tests only: production pools' worth of slots the tests' shared engine always reserves. No test needs more
/// than one production pool's slots (each test executor could own a full pool of its own), and
/// a call tree holds one memory per live frame, so a typical test holds a small fraction of one.
#[cfg(test)]
const SHARED_POOL_MIN_SCALE: u32 = 4;
/// Tests only: the most production pools' worth the shared engine reserves. The memory pool alone is then
/// 8 x 2048 slots of virtual address space (reserved, not resident), about half of the 47-bit limit.
#[cfg(test)]
const SHARED_POOL_MAX_SCALE: u32 = 8;

/// Tests only: the shared engine's multiplier. The floor holds for any thread count; when the harness is
/// asked for more than sixteen times the floor in threads (`RUST_TEST_THREADS` or `--test-threads`) it grows
/// to one pool per sixteen threads, up to the ceiling.
#[cfg(test)]
fn shared_pool_scale() -> u32 {
    let args: Vec<String> = std::env::args().collect();
    let from_args = args.iter().enumerate().find_map(|(i, a)| match a.strip_prefix("--test-threads") {
        Some("") => args.get(i + 1).and_then(|v| v.parse::<usize>().ok()),
        Some(rest) => rest.strip_prefix('=').and_then(|v| v.parse::<usize>().ok()),
        None => None,
    });
    let from_env = std::env::var("RUST_TEST_THREADS").ok().and_then(|v| v.parse::<usize>().ok());
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let threads = [from_args, from_env, Some(cores)].into_iter().flatten().max().unwrap_or(1);
    (threads.div_ceil(16) as u32).clamp(SHARED_POOL_MIN_SCALE, SHARED_POOL_MAX_SCALE)
}

/// How many of each slot the pool holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PoolSlots {
    pub(super) component_instances: u32,
    pub(super) core_instances: u32,
    pub(super) memories: u32,
    pub(super) tables: u32,
}

impl PoolSlots {
    /// Slots for `frames` verb frames alive at once.
    pub(super) fn for_frames(frames: u32) -> Self {
        // Wasmtime only counts live instances and reserves nothing for them, so the room is what the stores' own
        // limiters let as many frames create. It never runs out before the memories or the tables do.
        let instances = frames * STORE_CORE_INSTANCES as u32;
        PoolSlots {
            component_instances: instances,
            core_instances: instances,
            memories: frames,
            tables: frames * FRAME_TABLES,
        }
    }

    /// Slots for every call the in-flight cap admits, composed to the full depth: a caller keeps its instance
    /// while its callee runs, so one permit holds up to `MAX_DEPTH` frames. `raw` is the cap's own variable; its
    /// default is the floor, and `0` (no cap) takes the most. A malformed value refuses the boot elsewhere.
    pub(super) fn for_inflight(raw: Option<&str>) -> Self {
        let default = DEFAULT_MAX_WASM_INFLIGHT as usize;
        let inflight = match raw.map_or(default, |v| v.trim().parse::<usize>().unwrap_or(default)) {
            0 => POOL_MAX_INFLIGHT,
            n => n.clamp(default, POOL_MAX_INFLIGHT),
        };
        Self::for_frames((inflight * MAX_DEPTH) as u32)
    }
}

/// The pooling allocator's limits: pre-reserved, bounded instance and memory pools with guard regions, for
/// DoS resistance and deterministic memory. One definition for the serving engine and the tests' shared one.
fn pooling_config(table_elements: usize, max_memory: usize, slots: PoolSlots) -> PoolingAllocationConfig {
    let mut pool = PoolingAllocationConfig::default();
    pool.total_component_instances(slots.component_instances);
    pool.total_core_instances(slots.core_instances);
    pool.total_memories(slots.memories);
    pool.total_tables(slots.tables);
    // MOD-D2: the pool bounds each slot's elements per table; the ResourceLimiter
    // caps dynamic growth at the same table-element cap.
    pool.table_elements(table_elements);
    // What a memory may use of its slot = the per-verb memory CEILING (the same
    // value the management plane clamps `?mem_mb=` to), so every grant the
    // upload plane can hand out is one the pool can actually back. A slot
    // below the ceiling let a guest's allocation trap INSIDE its granted
    // budget (an unaccountable 500 instead of a working verb). The slot itself
    // reserves 4 GiB of address space and a guard whatever the ceiling; a
    // ceiling over 4 GiB does not fit, and the engine falls back to on-demand.
    pool.max_memory_size(max_memory);
    pool
}

/// The engine settings shared by the serving engine and the compile child's engine, so an artifact
/// either one makes opens in the other (the fingerprint test pins it). The allocation strategy and
/// parallel compilation are left to each caller: neither changes the artifact.
pub(crate) fn engine_config() -> Config {
    let mut config = Config::new();
    config.wasm_component_model(true);
    config.epoch_interruption(true);
    config.consume_fuel(true);
    // ADR-0082: pin the accepted wasm proposal surface. Wasmtime flips
    // proposals on by default as they stabilize upstream (46: component-
    // model-async; 47: gc + exception-handling), which would silently widen
    // what an UNTRUSTED upload may use. New proposals enter by decision
    // (flip + ADR + test), never by dependency bump. `wasm_gc(false)` alone
    // is not enough — function references are gc's prerequisite with their
    // own default, so both are pinned.
    config.wasm_gc(false);
    // Without this the engine still accepts externref tables; off, validation names "gc types".
    config.gc_support(false);
    config.wasm_function_references(false);
    config.wasm_exceptions(false);
    // Wasmtime 49 turned wide-arithmetic on by default; same rule.
    config.wasm_wide_arithmetic(false);
    // The host's linker/bindgen are fully synchronous; an async-lifted
    // component must be refused at validation, not fail strangely later.
    config.wasm_component_model_async(false);
    // Wasmtime 52 turned the component model's map type on by default; same rule.
    config.wasm_component_model_map(false);
    // Components cannot spawn threads, and a shared memory's growth is not seen
    // by the per-store limiter, so the threads proposal (shared memories,
    // atomics) is pinned off.
    config.wasm_threads(false);
    config.max_wasm_stack(1024 * 1024); // 1 MiB guest stack ceiling (bound recursion DoS)
                                        // At 16 MiB (wasmtime's default) one byte at each end of a memory buys a 16 MiB copy-on-write
                                        // image in compile memory and in the artifact. At 1 MiB a sparse memory costs at most 1 MiB, and
                                        // dense data still gets an image (ADR-0164). It is outside wasmtime's compatibility hash, so the
                                        // cwasm fingerprint folds it in.
    config.memory_guaranteed_dense_image_size(1 << 20);
    config
}

/// The compile child's limits (ADR-0164), read once at boot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompileLimits {
    /// Ceiling on one compile's committed private writable memory, in MiB (`RLIMIT_DATA`).
    pub memory_mb: u64,
    /// CPU time one compile may use, in seconds.
    pub cpu_seconds: u32,
    /// Compiles at once, host-wide.
    pub concurrency: u32,
    /// Boot on a platform whose ceiling the probe finds unenforced (`RESTACT_COMPILE_ALLOW_UNENFORCED`).
    pub allow_unenforced: bool,
}

impl Default for CompileLimits {
    fn default() -> Self {
        CompileLimits { memory_mb: 1024, cpu_seconds: 30, concurrency: 1, allow_unenforced: false }
    }
}

impl CompileLimits {
    /// Read the four variables through `lookup`. `Err` is the fatal boot text and names the variable.
    pub(crate) fn parse(lookup: impl Fn(&str) -> Option<String>) -> std::result::Result<Self, String> {
        fn int(
            lookup: &dyn Fn(&str) -> Option<String>,
            var: &str,
            lo: u64,
            hi: u64,
            def: u64,
        ) -> std::result::Result<u64, String> {
            let Some(v) = lookup(var) else { return Ok(def) };
            match v.parse::<u64>() {
                Ok(n) if (lo..=hi).contains(&n) && v.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
                _ => Err(format!(
                    "{var}={v:?} is not an integer from {lo} to {hi}; set it in that range, or unset it for {def}"
                )),
            }
        }
        let d = Self::default();
        let var = "RESTACT_COMPILE_ALLOW_UNENFORCED";
        let allow_unenforced = match lookup(var) {
            None => false,
            Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "on" | "yes" => true,
                "0" | "false" | "off" | "no" => false,
                _ => return Err(format!("{var}={v:?} is not a boolean; use 1, true, on or yes to set it, or 0, false, off or no, or unset it")),
            },
        };
        Ok(CompileLimits {
            memory_mb: int(&lookup, "RESTACT_COMPILE_MAX_MEMORY_MB", 128, 65_536, d.memory_mb)?,
            cpu_seconds: int(&lookup, "RESTACT_COMPILE_CPU_SECONDS", 1, 600, u64::from(d.cpu_seconds))? as u32,
            concurrency: int(&lookup, "RESTACT_COMPILE_CONCURRENCY", 1, 64, u64::from(d.concurrency))? as u32,
            allow_unenforced,
        })
    }
}

const MAX_COMPONENT_FUNCTIONS_CEILING: usize = 1_000_000;

/// Parse `RESTACT_MAX_COMPONENT_FUNCTIONS`: unset = 50000; else a plain decimal integer in 1..=1000000.
pub(crate) fn parse_max_component_functions(v: Option<&std::ffi::OsStr>) -> std::result::Result<usize, String> {
    let Some(v) = v else { return Ok(DEFAULT_MAX_COMPONENT_FUNCTIONS) };
    let bad = |why: &str| {
        format!("RESTACT_MAX_COMPONENT_FUNCTIONS{why}; set it to an integer from 1 to {MAX_COMPONENT_FUNCTIONS_CEILING}, or unset it for {DEFAULT_MAX_COMPONENT_FUNCTIONS}")
    };
    let s = v.to_str().ok_or_else(|| bad(" is not valid UTF-8"))?;
    match s.parse::<usize>() {
        Ok(n) if (1..=MAX_COMPONENT_FUNCTIONS_CEILING).contains(&n) && s.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
        _ => Err(bad(&format!("={s} is not an integer from 1 to {MAX_COMPONENT_FUNCTIONS_CEILING}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(wat_src: &str) -> CompileUnits {
        count_compiled_units(&wat::parse_str(wat_src).expect("wat")).expect("countable")
    }

    fn units(wat_src: &str) -> usize {
        count(wat_src).units as usize
    }

    fn refusal(wat_src: &str) -> String {
        count_compiled_units(&wat::parse_str(wat_src).expect("wat")).expect_err("refused")
    }

    /// The compiled-unit count (ADR-0082): defined functions, function types and canonical entries,
    /// at every nesting level.
    #[test]
    fn counts_functions_types_and_canonical_entries() {
        // Explicit types keep the implicit `(func)` type wat would add out of the sums.
        let f = "(type $t (func))";
        // 1 type + 2 defined functions
        assert_eq!(units(&format!("(module {f} (func (type $t)) (func (type $t)))")), 3);
        // a nested component's modules count too
        assert_eq!(units(&format!("(component (component (core module {f} (func (type $t)) (func (type $t)))))")), 3);
        // types only: every function type counts, a rec group member each, struct types do not
        assert_eq!(units("(module (type (func)) (type (func (param i32))) (type (func (result i32))))"), 3);
        assert_eq!(units("(module (rec (type (func)) (type (func (param i32))) (type (struct))))"), 2);
        // imports are not compiled
        assert_eq!(units("(module (type $t (func)) (import \"m\" \"f\" (func (type $t))))"), 1);
        // a component's core type section, module-type declarations included
        assert_eq!(units("(component (core type (func (param i32))) (core type (module (type (func)) (type (func (param i64))))))"), 3);
        // two functions per canonical entry, nested components included
        let lower = "(import \"f\" (func $f)) (core func (canon lower (func $f))) (core func (canon lower (func $f)))";
        assert_eq!(units(&format!("(component {lower})")), 4);
        assert_eq!(units(&format!("(component (component {lower}) (component {lower}))")), 8);
    }

    const LEAF: &str =
        "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";

    /// A chain `depth` levels deep whose every level instantiates the one below twice; the leaf has two
    /// canonical entries (four units).
    fn chain(depth: usize) -> String {
        let mut w = format!("(component (component $m0 {LEAF})");
        for k in 1..=depth {
            w +=
                &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
        }
        w + &format!(" (instance (instantiate $m{depth})))")
    }

    /// Component-level work counts once per flattened instantiation (ADR-0082).
    #[test]
    fn nested_instantiation_multiplies_component_units() {
        // 8 leaves x 4 units; the root plus 2^(d+1)-1 instances below it
        assert_eq!(count(&chain(3)), CompileUnits { units: 32, instances: 16 });
        assert_eq!(count(&chain(4)), CompileUnits { units: 64, instances: 32 });
        // a component reached through an outer alias is costed like any other
        let aliased = format!("(component $root (component $l {LEAF}) (component $m (alias outer $root $l (component $lx)) (instance (instantiate $lx)) (instance (instantiate $lx))) (instance (instantiate $m)))");
        assert_eq!(count(&aliased), CompileUnits { units: 8, instances: 4 });
        // a definition nothing instantiates still counts once
        assert_eq!(count(&format!("(component (component {LEAF}))")).units, 4);
    }

    /// A component that imports a component, or aliases one out of an instance, is refused: wasmtime
    /// inlines whatever it is handed at each instantiation, so its cost cannot be known beforehand.
    #[test]
    fn component_typed_imports_and_instance_export_aliases_are_refused() {
        let imported = refusal("(component (import \"c\" (component $c)) (instance (instantiate $c)))");
        assert!(imported.contains("component-typed import"), "{imported}");
        let nested = refusal("(component (component (import \"c\" (component $c))))");
        assert!(nested.contains("component-typed import"), "{nested}");
        let aliased = refusal("(component (import \"i\" (instance $i (export \"c\" (component)))) (alias export $i \"c\" (component $c)) (instance (instantiate $c)))");
        assert!(aliased.contains("aliases a component out of an instance"), "{aliased}");
        let e =
            check_component_count(&wat::parse_str("(component (import \"c\" (component)))").expect("wat"), usize::MAX)
                .map_err(|(_, e)| e)
                .expect_err("refused");
        assert!(e.contains("component-typed import"), "{e}");
    }

    /// An outer alias whose count reaches past the enclosing components resolves to nothing, however large
    /// the count, so the walk neither wraps nor panics on a 32-bit build.
    #[test]
    fn an_outer_alias_past_the_stack_counts_as_nothing() {
        let plain = count("(component)");
        for depth in ["1", "7", "4294967295"] {
            let c = count(&format!("(component (alias outer {depth} 0 (component)) (alias outer {depth} 0 (type)))"));
            assert_eq!(c, plain, "depth {depth}");
        }
    }

    /// A lift or lower weighs its two functions plus an eighth of its function type's cost: the type's
    /// nodes and fields, each distinct type counted once however often it is named.
    #[test]
    fn signature_size_weights_lifts_and_lowers() {
        let fields = |n: usize| (0..n).map(|i| format!("(field \"f{i}\" u32)")).collect::<String>();
        // record 1+80 + func 1+1 = 83 -> 2 + 10
        let one = format!("(component (type $r (record {})) (import \"f\" (func $f (param \"x\" $r))) (core func (canon lower (func $f))))", fields(80));
        assert_eq!(units(&one), 12);
        // the same record named twice is one node: 81 + func 1+2 = 84 -> still 2 + 10
        let twice = format!("(component (type $r (record {})) (import \"f\" (func $f (param \"x\" $r) (param \"y\" $r))) (core func (canon lower (func $f))))", fields(80));
        assert_eq!(units(&twice), 12);
        // a record of records reaches every member
        let inner = (0..40).map(|i| format!("(type $r{i} (record {}))", fields(10))).collect::<String>();
        let outer = (0..40).map(|i| format!("(field \"g{i}\" $r{i})")).collect::<String>();
        let nested = format!("(component {inner} (type $o (record {outer})) (import \"f\" (func $f (param \"x\" $o))) (core func (canon lower (func $f))))");
        // 40 x 11 + 41 + func 2 = 483 -> 2 + 60
        assert_eq!(units(&nested), 62);
        // small signatures keep the flat two units
        assert_eq!(
            units("(component (import \"f\" (func $f (param \"x\" string))) (core func (canon lower (func $f))))"),
            2
        );
        // the weight is charged once per flattened instantiation
        let sized = format!("(component (component $l (type $r (record {})) (import \"f\" (func $f (param \"x\" $r))) (core func (canon lower (func $f)))) (instance (instantiate $l)) (instance (instantiate $l)))", fields(80));
        assert_eq!(count(&sized), CompileUnits { units: 24, instances: 3 });
    }

    /// Core function types declared inside component type declarations (every import's type lives
    /// there) are compiled like any other and count once each.
    #[test]
    fn core_types_in_component_type_declarations_count() {
        assert_eq!(
            units("(component (import \"x\" (instance (core type (module (type (func)) (type (func (param i32))))))))"),
            2
        );
        assert_eq!(units("(component (type (component (core type (module (type (func)) (type (func (param i64))) (type (func (result i32))))))))"), 3);
        assert_eq!(units("(component (type (instance (type (instance (core type (module (type (func)))))))))"), 1);
    }

    #[test]
    fn the_instance_cap_refuses_and_names_both_numbers() {
        let at = wat::parse_str(chain(10)).expect("wat");
        assert_eq!(count_compiled_units(&at).expect("countable").instances, MAX_COMPONENT_INSTANCES);
        assert!(check_component_count(&at, usize::MAX).map_err(|(_, e)| e).is_ok());
        let over = wat::parse_str(chain(11)).expect("wat");
        let e = check_component_count(&over, usize::MAX).map_err(|(_, e)| e).expect_err("over");
        assert!(
            e.contains("instantiates 4096 nested component instances")
                && e.contains(&format!("the limit is {MAX_COMPONENT_INSTANCES}")),
            "{e}"
        );
        // multiplicity pushes the units over a limit the raw definitions are far under
        let e =
            check_component_count(&wat::parse_str(chain(5)).expect("wat"), 100).map_err(|(_, e)| e).expect_err("units");
        assert!(e.contains("compiles 128 functions") && e.contains("limit is 100"), "{e}");
    }

    #[test]
    fn the_refusal_names_the_whole_total() {
        let wasm = wat::parse_str("(component (core module (type (func)) (type (func (param i32))) (type (func (param i64)))) (core module (type (func (result i32)))))").expect("wat");
        assert!(check_component_count(&wasm, 4).map_err(|(_, e)| e).is_ok());
        let e = check_component_count(&wasm, 3).map_err(|(_, e)| e).expect_err("over");
        assert!(
            e.contains("compiles 4 ") && e.contains("limit is 3") && e.contains("RESTACT_MAX_COMPONENT_FUNCTIONS"),
            "{e}"
        );
    }

    /// A deep chain of wide tuples with many type declarations over its top: every declaration walks the whole
    /// chain, and each node pushes all of its (duplicate) edges. 105 levels of 10,000 edges is the type limit's
    /// worst case for one walk.
    fn wide_chain_with_declarations(depth: usize, width: usize, declarations: usize) -> Vec<u8> {
        let mut w = String::from("(component\n(type $t0 (tuple u32))\n");
        for k in 1..=depth {
            w += &format!("(type $t{k} (tuple");
            for _ in 0..width {
                w += &format!(" $t{}", k - 1);
            }
            w += "))\n";
        }
        for _ in 0..declarations {
            w += &format!("(type (list $t{depth}))\n");
        }
        w += ")";
        wat::parse_str(&w).expect("wat")
    }

    /// Runs `f` on its own thread and fails the test, rather than hanging it, if it has not finished in `wait`.
    fn within<T: Send + 'static>(
        wait: std::time::Duration,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> (T, std::time::Duration) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let out = f();
            let _ = tx.send((out, start.elapsed()));
        });
        rx.recv_timeout(wait).unwrap_or_else(|_| {
            panic!("did not finish within {wait:?}: the type walk is not bounded by its step budget")
        })
    }

    /// The calling thread's CPU time; wall time off unix, where the bounds below are loosened to match.
    #[cfg(unix)]
    fn thread_cpu() -> std::time::Duration {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
        std::time::Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
    }
    #[cfg(not(unix))]
    fn thread_cpu() -> std::time::Duration {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }
    #[cfg(unix)]
    const WALK_CPU_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
    #[cfg(not(unix))]
    const WALK_CPU_BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// The step budget bounds the walk's CPU: pushing an edge costs a step whether or not its target was
    /// seen. Unfixed, this 1.5 MB upload holds a thread for about 50 s before the budget runs out. The bound is
    /// the walking thread's CPU time, which waiting does not inflate. A busy debug runner still slows the walk
    /// itself (1.3 s seen), so the bound keeps a tenfold margin under the unfixed figure. The 30 s guard only
    /// stops a hang.
    #[test]
    fn the_type_walk_over_wide_tuples_is_bounded_by_its_step_budget() {
        let wasm = wide_chain_with_declarations(105, 10_000, 10_000);
        assert!(
            wasm.len() > 1_000_000 && wasm.len() < 2_000_000,
            "the fixture is the 1.5 MB shape: {} bytes",
            wasm.len()
        );
        let (cpu, _) = within(std::time::Duration::from_secs(30), move || {
            let before = thread_cpu();
            let _ = check_component_count(&wasm, DEFAULT_MAX_COMPONENT_FUNCTIONS).map_err(|(_, e)| e);
            thread_cpu().saturating_sub(before)
        });
        assert!(cpu < WALK_CPU_BOUND, "the counter walked for {cpu:?} of CPU");
    }

    /// The same upload is refused end to end, and quickly: the counter's walk no longer decides how long the
    /// refusal takes. Wall time on a loaded runner, so the bound keeps a fivefold margin under the unfixed ~50 s.
    #[test]
    fn the_wide_tuple_chain_is_refused_at_deploy_within_the_budget() {
        let wasm = wide_chain_with_declarations(105, 10_000, 10_000);
        let exec = std::sync::Arc::new(
            WasmtimeExecutor::new(std::sync::Arc::new(crate::store::MemStore::new())).expect("executor"),
        );
        let (res, took) = within(std::time::Duration::from_secs(30), move || {
            exec.compile_code(&wasm).map(|_| ()).map_err(|e| e.to_string())
        });
        assert!(res.is_err(), "the upload must be refused");
        assert!(took < std::time::Duration::from_secs(10), "the refusal took {took:?}");
    }

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    /// The ticks a wake at `at` adds, and how long the ticker then sleeps.
    fn wake(clock: &EpochClock, at: std::time::Duration) -> (u64, std::time::Duration) {
        let mut ticks = 0;
        let wait = clock.catch_up(at, || ticks += 1);
        (ticks, wait)
    }

    #[test]
    fn a_late_wake_counts_every_tick_that_passed_and_carries_the_rest() {
        let clock = EpochClock::new();
        assert_eq!(wake(&clock, ms(10)), (1, ms(10)), "a wake on time is one tick");
        assert_eq!(wake(&clock, ms(135)), (12, ms(5)), "125 ms later: twelve ticks, and 5 ms carried");
        assert_eq!(wake(&clock, ms(140)), (1, ms(10)), "the carried 5 ms completes the next tick");
        assert_eq!(wake(&clock, ms(147)), (0, ms(3)), "a tick that is not over is not counted");
        assert_eq!(wake(&clock, ms(150)), (1, ms(10)));
    }

    #[test]
    fn a_pause_past_the_cap_is_dropped_not_paid_out_later() {
        let clock = EpochClock::new();
        let day = ms(86_400_000);
        assert_eq!(clock.owed_at(day), EpochClock::MAX_CATCH_UP, "a call that starts now waits for no more than comes");
        assert_eq!(wake(&clock, day + ms(4)), (EpochClock::MAX_CATCH_UP, ms(6)));
        assert_eq!(wake(&clock, day + ms(10)), (1, ms(10)), "the time over the cap is gone");
    }

    /// Ticks still owed are counted until the epoch holds them, so a call that starts during a catch-up never
    /// takes ticks from before its start for its own.
    #[test]
    fn a_tick_stays_owed_until_the_epoch_holds_it() {
        let clock = EpochClock::new();
        assert_eq!(clock.owed_at(ms(9)), 0);
        assert_eq!(clock.owed_at(ms(57)), 5);
        clock.catch_up(ms(57), || assert_eq!(clock.owed_at(ms(57)), 5, "owed while the epoch is being raised"));
        assert_eq!(clock.owed_at(ms(57)), 0, "and paid once it is");
    }

    /// Whenever a call starts and however late the ticker wakes, the epoch ends the call no more than one tick
    /// before its wall, and at the first wake after it.
    #[test]
    fn a_wall_ends_at_the_first_wake_after_it_and_never_a_tick_early() {
        let mut seed = 7_u64;
        let mut late = |most: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            std::time::Duration::from_micros((seed >> 33) % (most * 1_000))
        };
        for lateness in [1, 12, 400] {
            for wall_ticks in [1_u64, 5, 20] {
                for _ in 0..200 {
                    let clock = EpochClock::new();
                    let (mut epoch, mut now, mut wait) = (0_u64, ms(0), EPOCH_TICK);
                    let begins = late(3_000);
                    let mut end_at = None;
                    let wall = EPOCH_TICK * wall_ticks as u32;
                    loop {
                        let next = now + wait + late(lateness);
                        if end_at.is_none() && begins < next {
                            end_at = Some(epoch + wall_ticks + clock.owed_at(begins));
                        }
                        now = next;
                        wait = clock.catch_up(now, || epoch += 1);
                        if end_at.is_some_and(|end| epoch >= end) {
                            break;
                        }
                        let over = begins + wall;
                        assert!(
                            end_at.is_none() || now < over,
                            "a wake {:?} after the wall did not end it",
                            now - over
                        );
                    }
                    assert!(
                        now + EPOCH_TICK > begins + wall,
                        "began at {begins:?} with {wall:?}, ended at {now:?} (wakes up to {lateness} ms late)"
                    );
                }
            }
        }
    }

    /// A dropped executor frees its engine and with it the pooling allocator's ~8 TiB address-space
    /// reservation (restact#828).
    #[test]
    fn a_dropped_executor_frees_its_engine() {
        let exec = WasmtimeExecutor::new_fresh_engine(Arc::new(crate::store::MemStore::new())).expect("executor");
        let weak = exec.ctx.engine.weak();
        drop(exec);
        let start = std::time::Instant::now();
        while weak.upgrade().is_some() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "the engine outlived its executor");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
