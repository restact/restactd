//! `WasmtimeExecutor` construction and store rehydration.
//!
//! Engine setup (fuel/epoch/memory hardening, the pooling allocator, the epoch
//! ticker), building the shared `ExecCtx`, rebuilding the in-memory verb index
//! from the durable store on startup, and the compile/introspect helpers the
//! upload pipeline and the loader share. Split out of the parent module; this is
//! an `impl WasmtimeExecutor` block over `super`'s items (`use super::*`).

use super::*;

#[cfg(test)]
use crate::coordinator::InProcessCoordinator;
use crate::wasi_limits::WasiLimits;

/// Who is building the executor. Only the `Server` process, once at boot before it serves,
/// checks the stored deployment key layout and refuses to boot on a non-canonical row; a
/// `Worker` (process-isolation re-exec, `build_worker_executor`) reads the store the
/// server already checked. Passed explicitly, never read from the environment, so the two
/// paths cannot diverge by a global.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreRole {
    Server,
    Worker,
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
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        Self::with_backends_and_cache(store, coordinator, quotas, StoreRole::Worker, test_shared_cache(), key, WasiLimits::default())
    }

    /// Tests only: [`new`](Self::new) with explicit WASI and table caps.
    #[cfg(test)]
    pub fn new_with_wasi_limits(store: Arc<dyn VerbStore>, limits: WasiLimits) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        Self::with_backends_and_cache(store, coordinator, quotas, StoreRole::Worker, test_shared_cache(), key, limits)
    }

    /// Tests only: like [`new`](Self::new) with an explicit ADR-0119 disk cache (`None` = off).
    #[cfg(test)]
    pub fn new_with_compile_cache(
        store: Arc<dyn VerbStore>,
        cache: Option<crate::compile_cache::CompileCacheConfig>,
    ) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        Self::with_backends_and_cache(store, coordinator, quotas, StoreRole::Worker, cache, key, WasiLimits::default())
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
        Self::with_backends_and_cache(store, coordinator, quotas, role, test_shared_cache(), key, WasiLimits::default())
    }

    /// `with_backends` with an explicit ADR-0119 disk cache (production passes its own), which must exist
    /// before the store rehydrates because rehydration compiles the script runners.
    pub fn with_backends_and_cache(
        store: Arc<dyn VerbStore>,
        coordinator: Arc<dyn Coordinator>,
        quotas: Arc<Quotas>,
        role: StoreRole,
        compile_cache: Option<crate::compile_cache::CompileCacheConfig>,
        page_token_key: PageTokenKey,
        wasi_limits: WasiLimits,
    ) -> Result<Self> {
        Self::build(store, coordinator, quotas, role, compile_cache, page_token_key, wasi_limits, false, false)
    }

    /// Tests only: [`new`](Self::new) over an engine whose pooling allocator holds exactly one
    /// component instance and one linear memory (both probe components define one memory), so
    /// sequential invocations must reuse that slot. Core instance and table counts stay at their
    /// production values (a component links several core instances), as does every other
    /// limit. A pool that cannot be built is an error, never the on-demand fallback.
    #[cfg(test)]
    pub fn new_single_slot_pool(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        Self::build(store, coordinator, quotas, StoreRole::Worker, test_shared_cache(), key, WasiLimits::default(), true, false)
    }

    /// Tests only: [`new`](Self::new) over an engine on the on-demand allocator, the fallback the
    /// host takes when the pool cannot be reserved at startup (restact#1041).
    #[cfg(test)]
    pub fn new_on_demand(store: Arc<dyn VerbStore>) -> Result<Self> {
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
        let quotas = Arc::new(Quotas::from_env());
        let key = crate::page_token::server_key(store.as_ref())?;
        Self::build(store, coordinator, quotas, StoreRole::Worker, test_shared_cache(), key, WasiLimits::default(), false, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        store: Arc<dyn VerbStore>,
        coordinator: Arc<dyn Coordinator>,
        quotas: Arc<Quotas>,
        role: StoreRole,
        compile_cache: Option<crate::compile_cache::CompileCacheConfig>,
        page_token_key: PageTokenKey,
        wasi_limits: WasiLimits,
        #[cfg_attr(not(test), allow(unused_variables))] single_slot: bool,
        #[cfg_attr(not(test), allow(unused_variables))] on_demand: bool,
    ) -> Result<Self> {
        let mut config = engine_config();
        // The compiled-component cache is the host's own (ADR-0119): wasmtime's cache is
        // never configured, so no per-user wasmtime configuration file can feed this engine
        // native code. `compile_cache` below seals and verifies every entry.
        // In-process runtime hardening (E-4, ADR-0018). Cross-tenant
        // address-space isolation (OS process / microVM) is a deferred Executor
        // backend; this bounds blast radius and resource exhaustion in-process.
        // Pooling allocator: pre-reserved, bounded instance/memory pools with
        // guard regions — DoS resistance + deterministic memory. Generous,
        // tunable limits; falls back to on-demand if the pool can't initialize.
        let mut pool = PoolingAllocationConfig::default();
        pool.total_component_instances(1000);
        pool.total_core_instances(1000);
        pool.total_memories(256);
        pool.total_tables(256);
        // MOD-D2: the pool bounds each slot's elements per table; the ResourceLimiter
        // caps dynamic growth at the same table-element cap.
        pool.table_elements(wasi_limits.table_elements);
        #[cfg(test)]
        if single_slot {
            pool.total_component_instances(1);
            // The memory pool is sharded per thread, so one component slot alone does not
            // force a shared memory slot; one memory in total does.
            pool.total_memories(1);
        }
        // Per-slot memory reservation = the per-verb memory CEILING (the same
        // value the management plane clamps `?mem_mb=` to), so every grant the
        // upload plane can hand out is one the pool can actually back. A slot
        // below the ceiling let a guest's allocation trap INSIDE its granted
        // budget (an unaccountable 500 instead of a working verb). Reservation
        // is virtual address space, not resident memory; an over-large ceiling
        // that the pool can't reserve falls back to on-demand below.
        pool.max_memory_size(max_verb_memory_bytes());
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        #[cfg(test)]
        if on_demand {
            config.allocation_strategy(InstanceAllocationStrategy::OnDemand);
        }
        let engine = match Engine::new(&config) {
            Ok(e) => e,
            #[cfg(test)]
            Err(e) if single_slot => return Err(anyhow::anyhow!("single-slot pooling allocator unavailable: {e}")),
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: pooling allocator unavailable ({e}); using on-demand"
                );
                config.allocation_strategy(InstanceAllocationStrategy::OnDemand);
                Engine::new(&config)?
            }
        };

        let tick_ms = 10;
        {
            // Weak, so dropping the executor frees the engine and its pool reservation, and the
            // ticker ends (restact#828).
            let engine = engine.weak();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(tick_ms));
                let Some(engine) = engine.upgrade() else { break };
                engine.increment_epoch();
            });
        }

        // Build the component linker ONCE (wasi + host + compose + object),
        // reused for every per-component InstancePre.
        let linker = Arc::new(build_linker(&engine)?);
        let compile_cache = compile_cache.map(|c| Arc::new(crate::compile_cache::CompileCache::for_engine(c, &engine)));
        let ctx = ExecCtx {
            engine,
            wasi_limits,
            max_component_functions: DEFAULT_MAX_COMPONENT_FUNCTIONS,
            compile_mode: crate::compile_child::CompileMode::InProcess,
            compile_cache,
            compile_sched: None,
            compile_negative: Arc::new(Mutex::new(crate::compile_cache::sched::NegativeCache::new())),
            census: Default::default(),
            compile_parallel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            seams: Arc::new(crate::compile_cache::TestSeams::default()),
            page_token_key: Arc::new(page_token_key),
            linker,
            pre_cache: Arc::new(Mutex::new(HashMap::new())),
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
                    && std::env::var("RESTACT_DURABLE_EVENTS")
                        .map(|v| v == "1" || v == "true")
                        .unwrap_or(false)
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
            hooks_enabled: std::env::var("RESTACT_LIFECYCLE_HOOKS")
                .ok()
                .map(|v| {
                    !matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "off" | "0" | "false" | "no"
                    )
                })
                .unwrap_or(true),
            // Event auto-publish (ADR-0039), on unless RESTACT_DISABLE_EVENTS is set.
            events_enabled: crate::events_enabled(),
            // Atomic-invocation consistency (ADR-0046): opt-in via
            // RESTACT_CONSISTENCY. The same env reaches the isolation worker (it
            // is not stripped at spawn), so both backends commit identically.
            atomic_invocation: consistency_from_env() == "atomic-invocation",
            // Prefix-inherited object policy (ADR-0062), opt-in via
            // RESTACT_POLICY_INHERITANCE=1/true. Off by default → the policy
            // resolver never walks ancestors, so every object-plane gate is
            // byte-identical to today. The same env reaches the isolation worker
            // (not stripped at spawn), so parent and worker resolve identically.
            policy_inheritance: policy_inheritance_from_env(),
            // Governed creation (ADR-0085), opt-in via RESTACT_GOVERNED_CREATION
            // =1/true. Off by default → check_creation_gate's ungoverned branch is
            // unconditional first-writer-owns, byte-identical to before this ADR.
            // The same env reaches the isolation worker (not stripped at spawn).
            governed_creation: governed_creation_from_env(),
            // The ancestor-creation guard (restact#292): a server overrides this with its
            // computed value; an isolation worker sets the one its parent handed it
            // (`run_worker`). The constructor reads no environment variable for it.
            ancestry_guard: crate::ancestry_guard::AncestryGuard::Off,
            verb_cap: None,
            // ADR-0087 D3: the secrets mount PATTERN, read from the SAME env pair
            // (both-or-neither) in the parent and a RESTACT_ISOLATION=process
            // worker — mirrors `governed_creation` above. The backend handle
            // itself is NOT set here (it doesn't exist until `serve()`'s boot
            // interlock runs, after this constructor returns); see
            // `set_secrets_backend`.
            secrets_mount_pattern: crate::secrets::secrets_mount_pattern_from_env(),
            egress_connector_prefix: crate::egress::connector_prefix_from_env(),
            secrets_backend: None,
            // ADR-0095: not set here — mirrors `secrets_backend`
            // immediately above; wired in by `set_egress_config` once
            // `serve()`'s boot interlock has produced it.
            egress: None,
        };
        let exec = Self { ctx, store };
        exec.load_from_store(role)?;
        Ok(exec)
    }

    /// Rebuild the in-memory resolution index from the durable store. Each record goes
    /// through [`index_one`](Self::index_one) (blob → index → source-runtime register), the
    /// same per-record path the cross-node reload uses (review M-B).
    fn load_from_store(&self, role: StoreRole) -> Result<()> {
        let recs = match self.store.deployments() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_WASM,
                    "warning: could not read deployments from store: {e}"
                );
                return Ok(());
            }
        };
        if role == StoreRole::Server {
            Self::check_route_layout(&recs)?;
        }
        let mut blobs = BlobMemo::new();
        let loaded = recs.iter().filter(|rec| self.index_one(rec, &mut blobs)).count();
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
        match self.store.deployment(&crate::registry::canonical_route(route))? {
            Some(rec) => {
                let mut blobs = BlobMemo::new();
                if !self.index_one(&rec, &mut blobs) {
                    return Err(Self::unloadable(&rec, &blobs));
                }
            }
            None => {
                let (object_path, verb) = split_route(route);
                self.ctx.registry.remove_exact(object_path, verb);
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
        if failed.is_empty() || !self.ctx.registry.failed_could_outrank(object_path, verb, failed.iter().map(|(r, _)| r.as_str())) {
            return Ok(());
        }
        // The error of a candidate that could be the resolved one, not merely the first in set order.
        let at = failed.iter().position(|(r, _)| self.ctx.registry.failed_could_outrank(object_path, verb, std::iter::once(r.as_str())));
        Err(failed.swap_remove(at.unwrap_or(0)).1)
    }

    /// The error for a present record this node could not turn into a registry entry. A blob READ
    /// error is a plain error (a retry can heal it, like any store read); an absent blob or a record
    /// that fails to index is [`UnloadableRecord`], permanent until an operator repairs it.
    fn unloadable(rec: &DeploymentRecord, blobs: &BlobMemo) -> std::io::Error {
        match blobs.0.get(&rec.sha256) {
            Some(Err(e)) => std::io::Error::other(format!("blob read failed: {e}")),
            _ => std::io::Error::other(UnloadableRecord("the stored deployment could not be loaded on this node".to_string())),
        }
    }

    /// Test seam: index `rec` the way a reconcile that took `floor` would (a stale snapshot).
    #[cfg(test)]
    pub(crate) fn reconcile_insert_at_floor(&self, rec: &DeploymentRecord, floor: u64) -> bool {
        self.ctx.registry.with_floor(floor, || self.index_one(rec, &mut BlobMemo::new()))
    }

    /// Read, index and verify ONE route under an already-held reconcile guard and its `floor`.
    fn refresh_one(&self, route: &str, floor: u64) -> std::io::Result<()> {
        // Indexed single-row fetch (review P-H1): a per-route reload must not full-table-
        // scan `deployments` once per node per deploy.
        let rec = self.store.deployment(&crate::registry::canonical_route(route))?;
        match rec {
            Some(rec) => {
                let mut blobs = BlobMemo::new();
                let indexed = self.ctx.registry.with_floor(floor, || self.index_one(&rec, &mut blobs));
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
                self.ctx.registry.remove_exact_unless_newer(object_path, verb, floor);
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
        let (_reconcile, floor) = self.ctx.registry.begin_reconcile();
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
        for d in self.ctx.registry.descriptors() {
            let (object_path, verb) = split_route(&d.route);
            if want.contains(&d.route) || !self.ctx.registry.exists_exact_uploaded(object_path, verb) {
                continue; // in the store, or a native default (never stored)
            }
            match self.store.deployment(&crate::registry::canonical_route(&d.route)) {
                Ok(None) => {
                    self.ctx.registry.remove_exact_unless_newer(object_path, verb, floor);
                }
                Ok(Some(_)) => {}
                Err(e) => {
                    let route = crate::egress::escape_field(&d.route);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_WASM,
                        "warning: registry reconcile kept '{route}': store re-check failed: {e}"
                    );
                }
            }
        }
        let mut blobs = BlobMemo::new();
        for rec in &recs {
            self.ctx.registry.with_floor(floor, || self.index_one(rec, &mut blobs));
        }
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
    /// verb was indexed (for the startup count).
    fn index_one(&self, rec: &DeploymentRecord, blobs: &mut BlobMemo) -> bool {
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
        if is_hook_name(verb) && rec.kind == "function" && self.ctx.registry.warn_first(format!("{warn_key}|hook-fn")) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_WASM,
                "warning: '{route_esc}' is a lifecycle hook name deployed as a function; it must be redeployed as an action"
            );
        }
        let same_code = self.ctx.registry.uploaded_sha(object_path, verb).as_deref() == Some(rec.sha256.as_str());
        let indexed = if same_code {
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
                    false
                }
                Err(e) => {
                    if self.ctx.registry.warn_first(warn_key.clone()) {
                        tracing::warn!(
                            target: crate::telemetry::facade::TARGET_GUEST_WASM,
                            "warning: blob read failed for '{}': {e}", route_esc
                        );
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
        if rec.source_sha256.is_some()
            && !self.ctx.withdrawn_runtimes.lock_safe().contains(&rec.source_media_type)
        {
            self.ctx
                .script_runners
                .lock_safe()
                .entry(rec.source_media_type.clone())
                .or_insert_with(|| ScriptRuntime {
                    sha256: rec.sha256.clone(),
                    imports: rec.imports.clone(),
                });
        }
        indexed
    }

    /// Index stored bytes WITHOUT compiling (lazy; PERF-C2). Imports come from
    /// the record, which is authoritative. The runnable component is compiled on
    /// first invocation.
    pub(crate) fn index_record(
        &self,
        rec: &DeploymentRecord,
        bytes: &[u8],
    ) -> std::result::Result<(), DeployError> {
        self.index_record_checked(rec, looks_like_component(bytes))
    }

    /// [`index_record`](Self::index_record) with the per-blob component verdict supplied by
    /// the caller, so a load that indexes many records sharing one blob checks it once.
    fn index_record_checked(
        &self,
        rec: &DeploymentRecord,
        is_component: bool,
    ) -> std::result::Result<(), DeployError> {
        // A record from before ADR-0024 retired the core-module path points at
        // core-module bytes (no source binding, not a component) — it would
        // 500-trap at invoke. Skip it at load with a clear message rather than
        // indexing a landmine that masquerades as healthy in discovery.
        if rec.source_sha256.is_none() && !is_component {
            return Err(DeployError::InvalidComponent(
                "uses the retired core-module execution path; re-deploy as wasm or text/javascript".into(),
            ));
        }
        // The persisted manifest is authoritative: an empty list means the verb imports
        // nothing, so indexing never compiles.
        let imports = rec.imports.clone();
        let limits = Limits {
            fuel: rec.fuel,
            memory_bytes: rec.memory_bytes,
            wall_clock_ms: rec.wall_clock_ms,
        };
        let allowed_calls: HashSet<String> = rec.allowed_calls.iter().cloned().collect();
        let policy = rec.policy();
        let granted_compose = rec.granted_compose && declares_compose(&imports);
        let granted_data = rec.granted_data && declares_data(&imports);
        let granted_event = rec.granted_event && declares_event(&imports);
        let granted_llm = rec.granted_llm && declares_llm(&imports);
        // ADR-0111 F5: `$`-prefixed names are host-reserved; the management API
        // refuses new declarations of them, and a legacy stored one is dropped
        // here (inert) so it can never govern a data-plane write.
        let data_properties: Vec<PropertyDef> = rec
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
            .map(|p| p.to_def())
            .collect();
        let (object_path, verb) = split_route(&rec.route);
        self.ctx.registry.insert(
            object_path,
            verb,
            DeployedVerb {
                sha256: rec.sha256.clone(),
                kind: VerbKind::from_str(&rec.kind),
                limits,
                imports,
                allowed_calls,
                policy,
                granted_compose,
                granted_data,
                granted_event,
                granted_llm,
                http: rec.http.clone(),
                source_media_type: rec.source_media_type.clone(),
                source_sha256: rec.source_sha256.clone(),
                produces: rec.produces.clone(),
                description: rec.description.clone(),
                // The union of the stored tokens and the shape's, so a record written without the stamp is refused too.
                requires: crate::http_verb::stamped(&rec.requires, rec.http.as_ref()),
                schemas: crate::registry::VerbSchemas { input: rec.input_schema.clone().map(Into::into), output: rec.output_schema.clone().map(Into::into) },
                data_properties,
                runs_as_owner: rec.runs_as_owner,
                invoker_grant: rec.invoker_grant,
                elevated: rec.delegation.stamp.clone(),
                paused: rec.paused,
                native: None,
            },
        );
        Ok(())
    }

    /// Compile component bytes without the charge ceiling, for tests and probes that measure what the ceiling
    /// would refuse. The upload path is [`Self::compile_code`], which holds the compile to it.
    #[cfg(test)]
    pub fn compile(&self, bytes: &[u8]) -> Result<Component> {
        let unbounded = crate::wasm_exec::component_charge::CensusPolicy { ceiling: u64::MAX, ..self.ctx.census.clone() };
        crate::compile_cache::load_component_under(&unbounded, &crate::compile_child::CompileMode::InProcess, self.ctx.compile_cache.as_deref(), &self.ctx.engine, bytes)
            .map(|(component, _census)| component)
            .map_err(|f| anyhow::anyhow!("{}", f.detail))
    }

    /// This executor's compile-cache counters (ADR-0119); all zero with the disk cache off.
    #[cfg(test)]
    pub fn compile_cache_stats(&self) -> crate::compile_cache::CompileCacheStats {
        self.ctx.compile_cache.as_ref().map(|c| c.stats()).unwrap_or_default()
    }

    /// The fingerprint of this executor's engine, which a compile child's artifact must carry to open here.
    pub(crate) fn engine_fingerprint(&self) -> restact_cwasm::Fingerprint {
        restact_cwasm::Fingerprint::of(&self.ctx.engine)
    }

    /// The switch boot flips on for its own compiles and off before it serves.
    pub(crate) fn compile_parallel_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.ctx.compile_parallel.clone()
    }

    /// The cache root and key to hand a process-isolation worker over its stdin (ADR-0119 D3).
    pub(crate) fn compile_cache_for_worker(&self) -> Option<(String, zeroize::Zeroizing<String>)> {
        self.ctx.compile_cache.as_ref().map(|c| c.config().for_worker())
    }

    /// What a worker enforces with the parent: the cap, the pinned runners and whether the parent's
    /// lock probe failed (ADR-0172 D5).
    pub(crate) fn compile_cache_bound_for_worker(&self) -> Option<(u64, Vec<String>, bool)> {
        self.ctx.compile_cache.as_ref().map(|c| (c.config().max_bytes(), c.pins(), c.read_only()))
    }

    /// A worker's wire deadline, so its bound waits stop before the parent's kill (ADR-0172 D2).
    pub(crate) fn set_compile_cache_deadline(&self, unix_ms: u64) {
        if let Some(c) = &self.ctx.compile_cache {
            c.set_deadline(unix_ms);
        }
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
    pub(crate) fn compile_code(
        &self,
        bytes: &[u8],
    ) -> std::result::Result<(Component, Vec<String>), DeployError> {
        let component = match &self.ctx.compile_mode {
            crate::compile_child::CompileMode::InProcess => {
                // Compile memory grows with function count, so refuse before compiling (ADR-0082).
                count_functions_within(bytes, self.ctx.max_component_functions)
                    .map_err(|e| DeployError::invalid_component("", &e))?;
                self.ctx.load_component(bytes).map_err(|e| DeployError::invalid_component("", &e))?
            }
            // The child counts and compiles, so this process parses none of the upload.
            mode @ crate::compile_child::CompileMode::Child(_) => {
                let mode = mode
                    .with_count_limit(Some(self.ctx.max_component_functions))
                    .with_parallel(
                        self.ctx.compile_parallel.load(std::sync::atomic::Ordering::Relaxed) || crate::compile_child::reseed_threads_active(),
                    );
                crate::compile_cache::load_component_under(&self.ctx.census, &mode, self.ctx.compile_cache.as_deref(), &self.ctx.engine, bytes)
                    .map(|(component, _census)| component)
                    .map_err(deploy_error_of)?
            }
        };
        let imports = self.import_names(&component);
        Ok((component, imports))
    }

    /// The interface ids a component imports (e.g. `wasi:sockets/tcp@0.2.6`).
    pub fn import_names(&self, component: &Component) -> Vec<String> {
        component
            .component_type()
            .imports(&self.ctx.engine)
            .map(|(name, _item)| name.to_string())
            .collect()
    }
}

/// The deploy error a failed compile maps to, by the class's status.
pub(crate) fn deploy_error_of(f: crate::compile_child::CompileFailure) -> DeployError {
    match f.class.deploy_status() {
        400 => DeployError::invalid_component("", &f.detail),
        500 => DeployError::Internal(f.detail),
        _ => DeployError::Unavailable(f.detail),
    }
}

/// A refresh failure caused by a PRESENT record this node cannot load (an absent code blob, a retired
/// component): permanent until an operator repairs it, unlike a store read error.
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

/// The 503 detail for a failed registry refresh: no "retry" for a fault a retry cannot clear.
pub(crate) fn refresh_failure_detail(e: &std::io::Error) -> String {
    if is_unloadable(e) {
        "the stored verb cannot be loaded on this node; an operator must repair it".to_string()
    } else {
        "the verb registry could not be refreshed from the store; retry".to_string()
    }
}

/// Per-load memo of stored blobs: each distinct `sha256` is read from the store at most
/// once per load (startup, `reload_all`, a single-route reload) and its component verdict
/// computed once, so every route sharing a blob gets the same result and a load's cost
/// follows the number of distinct blobs rather than the number of verbs. Only the verdict
/// is kept, not the bytes. It lives for one load only, so a replaced blob is never served
/// stale.
struct BlobMemo(std::collections::HashMap<String, BlobRead>);

/// A blob read's outcome: whether it is a component, absent, or the read error text.
type BlobRead = std::result::Result<Option<bool>, String>;

impl BlobMemo {
    fn new() -> Self {
        Self(std::collections::HashMap::new())
    }

    /// Whether the blob is a component; `Ok(None)` when absent.
    fn get(&mut self, store: &dyn crate::store::Store, sha: &str) -> BlobRead {
        if let Some(hit) = self.0.get(sha) {
            return hit.clone();
        }
        let fresh = match store.get_blob(sha) {
            Ok(Some(b)) => Ok(Some(looks_like_component(&b))),
            Ok(None) => Ok(None),
            Err(e) => Err(e.to_string()),
        };
        self.0.insert(sha.to_string(), fresh.clone());
        fresh
    }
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
        fn int(lookup: &dyn Fn(&str) -> Option<String>, var: &str, lo: u64, hi: u64, def: u64) -> std::result::Result<u64, String> {
            let Some(v) = lookup(var) else { return Ok(def) };
            match v.parse::<u64>() {
                Ok(n) if (lo..=hi).contains(&n) && v.bytes().all(|b| b.is_ascii_digit()) => Ok(n),
                _ => Err(format!("{var}={v:?} is not an integer from {lo} to {hi}; set it in that range, or unset it for {def}")),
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

/// Boot default for `RESTACT_MAX_COMPONENT_FUNCTIONS` (ADR-0082).
pub(crate) const DEFAULT_MAX_COMPONENT_FUNCTIONS: usize = 50_000;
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

/// The most component instances one upload may flatten to, the root counting one. Wasmtime inlines the
/// component graph, so nested instantiation multiplies compile work (roughly with the square of the
/// instance count) in a way no per-definition count sees. Real components instantiate a handful of
/// nested components once each (ADR-0082).
pub(crate) const MAX_COMPONENT_INSTANCES: u64 = 2048;

/// What an upload will cost to compile, as `count_compiled_units` measures it.
#[derive(Debug, PartialEq, Eq)]
struct CompileUnits {
    /// Units against `RESTACT_MAX_COMPONENT_FUNCTIONS`.
    units: u64,
    /// Component instances after flattening, the root counting one.
    instances: u64,
}

/// Most type cost one signature is charged, so one huge type cannot make the walk itself costly.
const MAX_SIGNATURE_COST: u32 = 1 << 20;
/// Most graph steps all signature costings of one upload may take; past it every further signature is
/// charged `MAX_SIGNATURE_COST`.
const SIGNATURE_STEP_BUDGET: u64 = 20_000_000;

/// The weight of one canonical lift or lower: its two functions plus an eighth of the signature's cost,
/// which tracks the fused adapter's measured compile time (ADR-0082). Small signatures weigh 2.
fn entry_weight(signature_cost: u32) -> u64 {
    2 + u64::from(signature_cost) / 8
}

struct TypeNode {
    own: u32,
    edges: Box<[u32]>,
    /// No opaque type (`TypeGraph::leaf`) is reachable from this node.
    solid: bool,
    /// Summed `own` over this node and every distinct node reachable from it, capped.
    reach: u32,
}

/// Component-level types, costed once when declared (a type only refers to earlier ones).
struct TypeGraph {
    nodes: Vec<TypeNode>,
    seen: Vec<u32>,
    stamp: u32,
    steps: u64,
    /// The dearest function type declared so far, the cost of a function reached through an instance
    /// export, and the dearest self-contained type, the cost of an opaque one.
    max_func: u32,
    max_solid: u32,
}

impl TypeGraph {
    fn new() -> Self {
        TypeGraph { nodes: Vec::new(), seen: Vec::new(), stamp: 0, steps: 0, max_func: 0, max_solid: 0 }
    }

    fn add(&mut self, own: u32, edges: Vec<u32>, func: bool) -> u32 {
        let id = self.nodes.len() as u32;
        self.stamp = self.stamp.wrapping_add(1);
        self.seen.push(0);
        let mut total = u64::from(own);
        let mut stack: Vec<u32> = edges.clone();
        // Pushing an edge costs a step whether or not its target was seen, so duplicate edges cannot
        // make one walk cost more CPU than the budget allows.
        self.steps += edges.len() as u64;
        while let Some(n) = stack.pop() {
            let s = &mut self.seen[n as usize];
            if *s == self.stamp {
                continue;
            }
            *s = self.stamp;
            self.steps += 1;
            total += u64::from(self.nodes[n as usize].own);
            if total >= u64::from(MAX_SIGNATURE_COST) || self.steps > SIGNATURE_STEP_BUDGET {
                total = u64::from(MAX_SIGNATURE_COST);
                break;
            }
            self.steps += self.nodes[n as usize].edges.len() as u64;
            if self.steps > SIGNATURE_STEP_BUDGET {
                total = u64::from(MAX_SIGNATURE_COST);
                break;
            }
            stack.extend(self.nodes[n as usize].edges.iter().copied());
        }
        let reach = total.min(u64::from(MAX_SIGNATURE_COST)) as u32;
        let solid = edges.iter().all(|&e| self.nodes[e as usize].solid);
        if func {
            self.max_func = self.max_func.max(reach);
        }
        if solid {
            self.max_solid = self.max_solid.max(reach);
        }
        self.nodes.push(TypeNode { own, edges: edges.into_boxed_slice(), solid, reach });
        id
    }

    /// A type the walk cannot see into (an alias or an abstract import) is as dear as the dearest
    /// self-contained type so far.
    fn leaf(&mut self) -> u32 {
        let own = 1 + self.max_solid;
        let id = self.nodes.len() as u32;
        self.seen.push(0);
        self.nodes.push(TypeNode { own, edges: Box::new([]), solid: false, reach: own.min(MAX_SIGNATURE_COST) });
        id
    }

    fn cost(&self, id: Option<u32>, unresolved: u32) -> u32 {
        id.and_then(|i| self.nodes.get(i as usize)).map_or(unresolved, |n| n.reach)
    }
}

/// A component index-space entry for what a frame instantiates: the id of a nested definition.
type CompSlot = usize;

/// One component being parsed: the units of its own canonical entries and the weighted cost of
/// everything it instantiates, plus its component, type and function index spaces.
struct CompFrame {
    units: u64,
    instances: u64,
    comps: Vec<CompSlot>,
    types: Vec<u32>,
    funcs: Vec<Option<u32>>,
}

fn count_core_funcs(g: &wasmparser::RecGroup) -> u64 {
    g.types().filter(|t| matches!(t.composite_type.inner, wasmparser::CompositeInnerType::Func(_))).count() as u64
}

fn count_core_type(t: &wasmparser::CoreType<'_>, fixed: &mut u64) {
    use wasmparser::{CoreType, ModuleTypeDeclaration};
    match t {
        CoreType::Rec(g) => *fixed = fixed.saturating_add(count_core_funcs(g)),
        CoreType::Module(decls) => {
            for d in decls.iter() {
                if let ModuleTypeDeclaration::Type(g) = d {
                    *fixed = fixed.saturating_add(count_core_funcs(g));
                }
            }
        }
    }
}

fn val_edge(v: &wasmparser::ComponentValType, ids: &[u32], edges: &mut Vec<u32>) {
    if let wasmparser::ComponentValType::Type(i) = v {
        if let Some(&n) = ids.get(*i as usize) {
            edges.push(n);
        }
    }
}

/// Add one component type to `g` and return its node. An instance or component type is a node of its
/// declaration count; its own declarations are walked for their core function types and function types.
fn add_component_type(g: &mut TypeGraph, ids: &[u32], ct: &wasmparser::ComponentType<'_>, fixed: &mut u64) -> u32 {
    use wasmparser::{ComponentDefinedType as D, ComponentType as T, ComponentTypeDeclaration as C, InstanceTypeDeclaration as I};
    let mut edges = Vec::new();
    match ct {
        T::Defined(d) => {
            let own = match d {
                D::Primitive(_) => 1,
                D::Record(fs) => {
                    fs.iter().for_each(|(_, v)| val_edge(v, ids, &mut edges));
                    1 + fs.len()
                }
                D::Variant(cs) => {
                    cs.iter().filter_map(|c| c.ty.as_ref()).for_each(|v| val_edge(v, ids, &mut edges));
                    1 + cs.len()
                }
                D::List(v) | D::Option(v) | D::FixedLengthList(v, _) => {
                    val_edge(v, ids, &mut edges);
                    2
                }
                D::Map(k, v) => {
                    val_edge(k, ids, &mut edges);
                    val_edge(v, ids, &mut edges);
                    3
                }
                D::Tuple(ts) => {
                    ts.iter().for_each(|v| val_edge(v, ids, &mut edges));
                    1 + ts.len()
                }
                D::Flags(ns) | D::Enum(ns) => 1 + ns.len(),
                D::Result { ok, err } => {
                    ok.iter().chain(err.iter()).for_each(|v| val_edge(v, ids, &mut edges));
                    3
                }
                D::Own(i) | D::Borrow(i) => {
                    edges.extend(ids.get(*i as usize).copied());
                    2
                }
                D::Future(v) | D::Stream(v) => {
                    v.iter().for_each(|v| val_edge(v, ids, &mut edges));
                    2
                }
            };
            g.add(own.min(u32::MAX as usize) as u32, edges, false)
        }
        T::Func(f) => {
            f.params.iter().for_each(|(_, v)| val_edge(v, ids, &mut edges));
            f.result.iter().for_each(|v| val_edge(v, ids, &mut edges));
            let own = 1 + f.params.len() + usize::from(f.result.is_some());
            g.add(own as u32, edges, true)
        }
        T::Resource { .. } => g.add(1, edges, false),
        T::Component(decls) => {
            let mut local: Vec<u32> = Vec::new();
            for d in decls.iter() {
                match d {
                    C::CoreType(t) => count_core_type(t, fixed),
                    C::Type(t) => {
                        let n = add_component_type(g, &local, t, fixed);
                        local.push(n);
                    }
                    C::Alias(a) => decl_alias(g, &mut local, a),
                    C::Export { ty, .. } => decl_type_ref(g, &mut local, ty),
                    C::Import(i) => decl_type_ref(g, &mut local, &i.ty),
                }
            }
            g.add(1 + decls.len() as u32, edges, false)
        }
        T::Instance(decls) => {
            let mut local: Vec<u32> = Vec::new();
            for d in decls.iter() {
                match d {
                    I::CoreType(t) => count_core_type(t, fixed),
                    I::Type(t) => {
                        let n = add_component_type(g, &local, t, fixed);
                        local.push(n);
                    }
                    I::Alias(a) => decl_alias(g, &mut local, a),
                    I::Export { ty, .. } => decl_type_ref(g, &mut local, ty),
                }
            }
            g.add(1 + decls.len() as u32, edges, false)
        }
    }
}

/// An alias inside a type declaration adds a type only when it aliases one.
fn decl_alias(g: &mut TypeGraph, local: &mut Vec<u32>, a: &wasmparser::ComponentAlias<'_>) {
    use wasmparser::{ComponentAlias, ComponentExternalKind, ComponentOuterAliasKind};
    if matches!(
        a,
        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Type, .. } | ComponentAlias::Outer { kind: ComponentOuterAliasKind::Type, .. }
    ) {
        let n = g.leaf();
        local.push(n);
    }
}

/// An import or export inside a type declaration adds a type only when it is a type.
fn decl_type_ref(g: &mut TypeGraph, local: &mut Vec<u32>, ty: &wasmparser::ComponentTypeRef) {
    if let wasmparser::ComponentTypeRef::Type(b) = ty {
        let n = match b {
            wasmparser::TypeBounds::Eq(i) => local.get(*i as usize).copied(),
            _ => None,
        };
        let n = n.unwrap_or_else(|| g.leaf());
        local.push(n);
    }
}

/// Count what compiling `bytes` makes Cranelift build, or name the construct the host refuses to cost.
/// Core modules compile once however often they are instantiated, so each module's defined functions and
/// function types (a trampoline each, used or not; a rec group counts every member) and every core type
/// in a component, including those inside component type declarations, count once. Component-level work
/// counts once per flattened instantiation of the component holding it: a component's cost is its own
/// canonical entries plus the cost of each component it instantiates. Each lift and lower weighs
/// `entry_weight` of its function type. A component that is never instantiated still counts once. A
/// component-typed import or an instance-export alias of a component is refused, because the cost of what
/// it names cannot be known before compiling. Bytes that do not parse stop the count and are left for the
/// compile to refuse.
fn count_compiled_units(bytes: &[u8]) -> std::result::Result<CompileUnits, String> {
    use wasmparser::{
        CanonicalFunction, ComponentAlias, ComponentExternalKind, ComponentInstance, ComponentOuterAliasKind,
        ComponentTypeRef, Encoding, Parser, Payload,
    };
    let mut fixed = 0u64;
    let mut g = TypeGraph::new();
    // Per finished component definition: (units, instances, instantiated anywhere).
    let mut defs: Vec<(u64, u64, bool)> = Vec::new();
    // The open modules (`None`) and components (`Some`), innermost last.
    let mut stack: Vec<Option<CompFrame>> = Vec::new();
    let mut root = (0u64, 1u64);
    // `parse_all` descends into nested modules and components itself.
    for payload in Parser::new(0).parse_all(bytes) {
        let Ok(payload) = payload else { break };
        match payload {
            Payload::Version { encoding, .. } => stack.push(match encoding {
                Encoding::Component => Some(CompFrame { units: 0, instances: 1, comps: Vec::new(), types: Vec::new(), funcs: Vec::new() }),
                Encoding::Module => None,
            }),
            Payload::End(_) => {
                let Some(top) = stack.pop() else { break };
                if let Some(f) = top {
                    match stack.last_mut() {
                        Some(Some(parent)) => {
                            defs.push((f.units, f.instances, false));
                            parent.comps.push(defs.len() - 1);
                        }
                        _ => root = (f.units, f.instances),
                    }
                }
            }
            Payload::FunctionSection(r) => fixed = fixed.saturating_add(r.count() as u64),
            Payload::TypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    fixed = fixed.saturating_add(count_core_funcs(&t));
                }
            }
            Payload::CoreTypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    count_core_type(&t, &mut fixed);
                }
            }
            Payload::ComponentTypeSection(r) => {
                for t in r {
                    let Ok(t) = t else { break };
                    let Some(Some(f)) = stack.last_mut() else { continue };
                    let n = add_component_type(&mut g, &f.types, &t, &mut fixed);
                    f.types.push(n);
                }
            }
            Payload::ComponentCanonicalSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for c in r {
                    let Ok(c) = c else { break };
                    let w = match c {
                        CanonicalFunction::Lift { type_index, .. } => {
                            let ty = f.types.get(type_index as usize).copied();
                            f.funcs.push(ty);
                            entry_weight(g.cost(ty, g.max_func))
                        }
                        CanonicalFunction::Lower { func_index, .. } => {
                            let ty = f.funcs.get(func_index as usize).copied().flatten();
                            entry_weight(g.cost(ty, g.max_func))
                        }
                        _ => 2,
                    };
                    f.units = f.units.saturating_add(w);
                }
            }
            Payload::ComponentImportSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for i in r {
                    let Ok(i) = i else { break };
                    match i.ty {
                        ComponentTypeRef::Component(_) => {
                            return Err("component declares a component-typed import; define nested components inside the component".to_string())
                        }
                        ComponentTypeRef::Type(b) => {
                            let n = match b {
                                wasmparser::TypeBounds::Eq(t) => f.types.get(t as usize).copied(),
                                _ => None,
                            };
                            f.types.push(n.unwrap_or_else(|| g.leaf()));
                        }
                        ComponentTypeRef::Func(t) => f.funcs.push(f.types.get(t as usize).copied()),
                        _ => {}
                    }
                }
            }
            Payload::ComponentExportSection(r) => {
                let Some(Some(f)) = stack.last_mut() else { continue };
                for e in r {
                    let Ok(e) = e else { break };
                    match e.kind {
                        ComponentExternalKind::Component => {
                            if let Some(&c) = f.comps.get(e.index as usize) {
                                f.comps.push(c);
                            }
                        }
                        ComponentExternalKind::Type => {
                            let n = f.types.get(e.index as usize).copied().unwrap_or_else(|| g.leaf());
                            f.types.push(n);
                        }
                        ComponentExternalKind::Func => {
                            let t = f.funcs.get(e.index as usize).copied().flatten();
                            f.funcs.push(t);
                        }
                        _ => {}
                    }
                }
            }
            Payload::ComponentAliasSection(r) => {
                for al in r {
                    let Ok(al) = al else { break };
                    match al {
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Component, .. } => {
                            return Err("component aliases a component out of an instance; define nested components inside the component".to_string())
                        }
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Type, .. } => {
                            let n = g.leaf();
                            if let Some(Some(f)) = stack.last_mut() {
                                f.types.push(n);
                            }
                        }
                        ComponentAlias::InstanceExport { kind: ComponentExternalKind::Func, .. } => {
                            if let Some(Some(f)) = stack.last_mut() {
                                f.funcs.push(None);
                            }
                        }
                        ComponentAlias::Outer { kind: ComponentOuterAliasKind::Component, count, index } => {
                            let found = stack
                                .len()
                                .checked_sub(1 + count as usize)
                                .and_then(|d| stack.get(d))
                                .and_then(|f| f.as_ref())
                                .and_then(|f| f.comps.get(index as usize).copied());
                            if let (Some(c), Some(Some(f))) = (found, stack.last_mut()) {
                                f.comps.push(c);
                            }
                        }
                        ComponentAlias::Outer { kind: ComponentOuterAliasKind::Type, count, index } => {
                            let found = stack
                                .len()
                                .checked_sub(1 + count as usize)
                                .and_then(|d| stack.get(d))
                                .and_then(|f| f.as_ref())
                                .and_then(|f| f.types.get(index as usize).copied());
                            let n = found.unwrap_or_else(|| g.leaf());
                            if let Some(Some(f)) = stack.last_mut() {
                                f.types.push(n);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Payload::ComponentInstanceSection(r) => {
                for i in r {
                    let Ok(i) = i else { break };
                    let ComponentInstance::Instantiate { component_index, .. } = i else { continue };
                    let Some(Some(f)) = stack.last_mut() else { continue };
                    let Some(&id) = f.comps.get(component_index as usize) else { continue };
                    defs[id].2 = true;
                    f.units = f.units.saturating_add(defs[id].0);
                    f.instances = f.instances.saturating_add(defs[id].1);
                }
            }
            _ => {}
        }
    }
    // A definition nothing instantiates still counts once.
    let orphans = defs.iter().filter(|d| !d.2).fold(0u64, |a, d| a.saturating_add(d.0));
    Ok(CompileUnits { units: fixed.saturating_add(root.0).saturating_add(orphans), instances: root.1 })
}

/// Refuse a component whose flattened instance count passes `MAX_COMPONENT_INSTANCES` or whose
/// compiled-unit count passes `limit`, naming the whole total.
fn count_functions_within(bytes: &[u8], limit: usize) -> std::result::Result<(), String> {
    check_component_count(bytes, limit).map_err(|(_, e)| e)
}

/// [`count_functions_within`] saying which kind of refusal it is: `true` for a refused construct, `false`
/// for a count over a limit. The compile child runs it so the parent never parses upload bytes.
pub(crate) fn check_component_count(bytes: &[u8], limit: usize) -> std::result::Result<(), (bool, String)> {
    let c = count_compiled_units(bytes).map_err(|e| (true, e))?;
    if c.instances > MAX_COMPONENT_INSTANCES {
        return Err((false, format!("component instantiates {} nested component instances; the limit is {MAX_COMPONENT_INSTANCES}", c.instances)));
    }
    if c.units > limit as u64 {
        return Err((false, format!("component compiles {} functions, types and trampolines; the limit is {limit} (RESTACT_MAX_COMPONENT_FUNCTIONS)", c.units)));
    }
    Ok(())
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

    const LEAF: &str = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";

    /// A chain `depth` levels deep whose every level instantiates the one below twice; the leaf has two
    /// canonical entries (four units).
    fn chain(depth: usize) -> String {
        let mut w = format!("(component (component $m0 {LEAF})");
        for k in 1..=depth {
            w += &format!(" (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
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
        let e = count_functions_within(&wat::parse_str("(component (import \"c\" (component)))").expect("wat"), usize::MAX).expect_err("refused");
        assert!(e.contains("component-typed import"), "{e}");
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
        assert_eq!(units("(component (import \"f\" (func $f (param \"x\" string))) (core func (canon lower (func $f))))"), 2);
        // the weight is charged once per flattened instantiation
        let sized = format!("(component (component $l (type $r (record {})) (import \"f\" (func $f (param \"x\" $r))) (core func (canon lower (func $f)))) (instance (instantiate $l)) (instance (instantiate $l)))", fields(80));
        assert_eq!(count(&sized), CompileUnits { units: 24, instances: 3 });
    }

    /// Core function types declared inside component type declarations (every import's type lives
    /// there) are compiled like any other and count once each.
    #[test]
    fn core_types_in_component_type_declarations_count() {
        assert_eq!(units("(component (import \"x\" (instance (core type (module (type (func)) (type (func (param i32))))))))"), 2);
        assert_eq!(units("(component (type (component (core type (module (type (func)) (type (func (param i64))) (type (func (result i32))))))))"), 3);
        assert_eq!(units("(component (type (instance (type (instance (core type (module (type (func)))))))))"), 1);
    }

    #[test]
    fn the_instance_cap_refuses_and_names_both_numbers() {
        let at = wat::parse_str(chain(10)).expect("wat");
        assert_eq!(count_compiled_units(&at).expect("countable").instances, MAX_COMPONENT_INSTANCES);
        assert!(count_functions_within(&at, usize::MAX).is_ok());
        let over = wat::parse_str(chain(11)).expect("wat");
        let e = count_functions_within(&over, usize::MAX).expect_err("over");
        assert!(e.contains("instantiates 4096 nested component instances") && e.contains(&format!("the limit is {MAX_COMPONENT_INSTANCES}")), "{e}");
        // multiplicity pushes the units over a limit the raw definitions are far under
        let e = count_functions_within(&wat::parse_str(chain(5)).expect("wat"), 100).expect_err("units");
        assert!(e.contains("compiles 128 functions") && e.contains("limit is 100"), "{e}");
    }

    #[test]
    fn the_refusal_names_the_whole_total() {
        let wasm = wat::parse_str("(component (core module (type (func)) (type (func (param i32))) (type (func (param i64)))) (core module (type (func (result i32)))))").expect("wat");
        assert!(count_functions_within(&wasm, 4).is_ok());
        let e = count_functions_within(&wasm, 3).expect_err("over");
        assert!(e.contains("compiles 4 ") && e.contains("limit is 3") && e.contains("RESTACT_MAX_COMPONENT_FUNCTIONS"), "{e}");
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
    fn within<T: Send + 'static>(wait: std::time::Duration, f: impl FnOnce() -> T + Send + 'static) -> (T, std::time::Duration) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let out = f();
            let _ = tx.send((out, start.elapsed()));
        });
        rx.recv_timeout(wait).unwrap_or_else(|_| panic!("did not finish within {wait:?}: the type walk is not bounded by its step budget"))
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
        assert!(wasm.len() > 1_000_000 && wasm.len() < 2_000_000, "the fixture is the 1.5 MB shape: {} bytes", wasm.len());
        let (cpu, _) = within(std::time::Duration::from_secs(30), move || {
            let before = thread_cpu();
            let _ = count_functions_within(&wasm, DEFAULT_MAX_COMPONENT_FUNCTIONS);
            thread_cpu().saturating_sub(before)
        });
        assert!(cpu < WALK_CPU_BOUND, "the counter walked for {cpu:?} of CPU");
    }

    /// The same upload is refused end to end, and quickly: the counter's walk no longer decides how long the
    /// refusal takes. Wall time on a loaded runner, so the bound keeps a fivefold margin under the unfixed ~50 s.
    #[test]
    fn the_wide_tuple_chain_is_refused_at_deploy_within_the_budget() {
        let wasm = wide_chain_with_declarations(105, 10_000, 10_000);
        let exec = std::sync::Arc::new(WasmtimeExecutor::new(std::sync::Arc::new(crate::store::MemStore::new())).expect("executor"));
        let (res, took) = within(std::time::Duration::from_secs(30), move || exec.compile_code(&wasm).map(|_| ()).map_err(|e| e.to_string()));
        assert!(res.is_err(), "the upload must be refused");
        assert!(took < std::time::Duration::from_secs(10), "the refusal took {took:?}");
    }

    /// A dropped executor frees its engine and with it the pooling allocator's ~1 TB address-space
    /// reservation (restact#828).
    #[test]
    fn a_dropped_executor_frees_its_engine() {
        let exec = WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
        let weak = exec.ctx.engine.weak();
        drop(exec);
        let start = std::time::Instant::now();
        while weak.upgrade().is_some() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "the engine outlived its executor");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
