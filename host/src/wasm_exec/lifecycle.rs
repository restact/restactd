//! `WasmtimeExecutor` construction and store rehydration.
//!
//! Engine setup (fuel/epoch/memory hardening, the pooling allocator, the epoch
//! ticker), building the shared `ExecCtx`, rebuilding the in-memory verb index
//! from the durable store on startup, and the compile/introspect helpers the
//! upload pipeline and the loader share. Split out of the parent module; this is
//! an `impl WasmtimeExecutor` block over `super`'s items (`use super::*`).

use super::*;

impl WasmtimeExecutor {
    /// Build the executor over `store`, rebuilding the in-memory verb index
    /// from the store's persisted deployments (durable restart).
    pub fn new(store: Arc<dyn VerbStore>) -> Result<Self> {
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);
        config.consume_fuel(true);
        // Cross-process compile cache: a process-isolation worker (ADR-0019) is a
        // fresh process whose in-memory `pre_cache` is empty, so it would otherwise
        // recompile the ~900 KB QuickJS runner component on every request. The
        // on-disk cache lets workers (and a cold parent) deserialize instead.
        // Best-effort — skip silently if it can't initialize (perf-only).
        if let Ok(cache) = wasmtime::Cache::from_file(None) {
            config.cache(Some(cache));
        }
        // In-process runtime hardening (E-4, ADR-0018). Cross-tenant
        // address-space isolation (OS process / microVM) is a deferred Executor
        // backend; this bounds blast radius and resource exhaustion in-process.
        config.max_wasm_stack(1024 * 1024); // 1 MiB guest stack ceiling (bound recursion DoS)
        // Pooling allocator: pre-reserved, bounded instance/memory pools with
        // guard regions — DoS resistance + deterministic memory. Generous,
        // tunable limits; falls back to on-demand if the pool can't initialize.
        let mut pool = PoolingAllocationConfig::default();
        pool.total_component_instances(1000);
        pool.total_core_instances(1000);
        pool.total_memories(256);
        pool.total_tables(256);
        // MOD-D2: bound elements PER table (the ResourceLimiter caps dynamic growth
        // at the same value; this pre-reserves the pool slot to match).
        pool.table_elements(MAX_TABLE_ELEMENTS);
        pool.max_memory_size(128 * 1024 * 1024); // 128 MiB reservation per memory slot
        config.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        let engine = match Engine::new(&config) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("warning: pooling allocator unavailable ({e}); using on-demand");
                config.allocation_strategy(InstanceAllocationStrategy::OnDemand);
                Engine::new(&config)?
            }
        };

        let tick_ms = 10;
        {
            let engine = engine.clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(tick_ms));
                engine.increment_epoch();
            });
        }

        // Build the component linker ONCE (wasi + host + compose + object),
        // reused for every per-component InstancePre.
        let linker = Arc::new(build_linker(&engine)?);
        let ctx = ExecCtx {
            engine,
            linker,
            pre_cache: Arc::new(Mutex::new(HashMap::new())),
            registry: Arc::new(Registry::new()),
            store: store.clone(),
            locks: Arc::new(Mutex::new(HashMap::new())),
            tick_ms,
            script_runners: Arc::new(Mutex::new(HashMap::new())),
            source_cache: Arc::new(Mutex::new(HashMap::new())),
            quotas: Arc::new(Quotas::from_env()),
            // Opt-in durable event log (ADR-0039): persist a bounded global log so
            // SSE replay survives a restart. Off by default — events are ephemeral
            // push notifications and per-publish persistence is write-heavy.
            event_bus: Arc::new(
                if std::env::var("RESTACT_DURABLE_EVENTS").map(|v| v == "1" || v == "true").unwrap_or(false) {
                    crate::events::EventBus::with_store(store.clone())
                } else {
                    crate::events::EventBus::new()
                },
            ),
            // Lifecycle-hook firing (ADR-0035/0039), on unless RESTACT_LIFECYCLE_HOOKS
            // is off/0/false/no. Mirrors the AppState flag the discovery document
            // advertises, but lives here because firing happens in the engine.
            hooks_enabled: std::env::var("RESTACT_LIFECYCLE_HOOKS")
                .ok()
                .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
                .unwrap_or(true),
            // Event auto-publish (ADR-0039), on unless RESTACT_DISABLE_EVENTS is set.
            events_enabled: !std::env::var("RESTACT_DISABLE_EVENTS")
                .map(|v| v == "1" || v == "true")
                .unwrap_or(false),
            // Atomic-invocation consistency (ADR-0046): opt-in via
            // RESTACT_CONSISTENCY. The same env reaches the isolation worker (it
            // is not stripped at spawn), so both backends commit identically.
            atomic_invocation: consistency_from_env() == "atomic-invocation",
        };
        let exec = Self { ctx, store };
        exec.load_from_store();
        Ok(exec)
    }

    /// Rebuild the in-memory resolution index from the durable store.
    fn load_from_store(&self) {
        let recs = match self.store.deployments() {
            Ok(r) => r,
            Err(e) => {
                eprintln!("warning: could not read deployments from store: {e}");
                return;
            }
        };
        let mut loaded = 0;
        for rec in &recs {
            match self.store.get_blob(&rec.sha256) {
                Ok(Some(bytes)) => match self.index_record(rec, &bytes) {
                    Ok(()) => loaded += 1,
                    Err(e) => eprintln!("warning: skip '{}': {e:?}", rec.route),
                },
                Ok(None) => eprintln!("warning: blob {} missing for '{}'", rec.sha256, rec.route),
                Err(e) => eprintln!("warning: blob read failed for '{}': {e}", rec.route),
            }
        }
        // Reconstruct the source-language runtime registry (ADR-0024) from the
        // records: a process-isolation worker never runs bootstrap, and a restart
        // whose runner file is missing still has the runner blob in the store. So
        // any record carrying a source binding re-registers its runtime (the
        // record holds the runner's hash + imports).
        for rec in &recs {
            if rec.source_sha256.is_some() {
                self.ctx
                    .script_runners
                    .lock_safe()
                    .entry(rec.source_media_type.clone())
                    .or_insert_with(|| ScriptRuntime {
                        sha256: rec.sha256.clone(),
                        imports: rec.imports.clone(),
                    });
            }
        }
        if loaded > 0 {
            // stderr, not stdout: a `--worker` process writes only its response to stdout.
            eprintln!("restored {loaded} verb(s) from {}", self.store.label());
        }
    }

    /// Index stored bytes WITHOUT compiling (lazy; PERF-C2). Imports come from
    /// the record; only a record that predates persisted imports falls back to a
    /// one-time compile to recover them. The runnable component is compiled on
    /// first invocation.
    pub(crate) fn index_record(&self, rec: &DeploymentRecord, bytes: &[u8]) -> std::result::Result<(), DeployError> {
        // A record from before ADR-0024 retired the core-module path points at
        // core-module bytes (no source binding, not a component) — it would
        // 500-trap at invoke. Skip it at load with a clear message rather than
        // indexing a landmine that masquerades as healthy in discovery.
        if rec.source_sha256.is_none() && !looks_like_component(bytes) {
            return Err(DeployError::InvalidComponent(
                "uses the retired core-module execution path (pre-ADR-0024); re-deploy as wasm or text/javascript".into(),
            ));
        }
        let imports = if !rec.imports.is_empty() {
            rec.imports.clone()
        } else {
            // Backward compatibility: older manifests didn't persist imports.
            let (_code, imports) = self.compile_code(bytes)?;
            imports
        };
        let limits = Limits {
            fuel: rec.fuel,
            memory_bytes: rec.memory_bytes,
            wall_clock_ms: rec.wall_clock_ms,
        };
        let allowed_calls: HashSet<String> = rec.allowed_calls.iter().cloned().collect();
        // Lenient load: an unknown token → Subject::Never (denies, fail-closed).
        // An *empty* persisted action list stays empty → deny-all; that can only
        // arise from a corrupt/hand-edited record (the management write path
        // rejects an empty list), and denying beats defaulting open (read/execute
        // default to `public`, so re-defaulting an empty list would fail OPEN).
        // The owner can still recover via `PUT …/policy` since `write` persists
        // its own list (defaulting to `[owner]`).
        let policy = Policy {
            owner: rec.owner.clone(),
            read: parse_subjects(&rec.read),
            execute: parse_subjects(&rec.execute),
            write: parse_subjects(&rec.write),
        };
        let granted_compose = rec.granted_compose && declares_compose(&imports);
        let granted_data = rec.granted_data && declares_data(&imports);
        let granted_event = rec.granted_event && declares_event(&imports);
        let data_properties: Vec<PropertyDef> =
            rec.data_properties.iter().map(|p| p.to_def()).collect();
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
                source_media_type: rec.source_media_type.clone(),
                source_sha256: rec.source_sha256.clone(),
                produces: rec.produces.clone(),
                data_properties,
                runs_as_owner: rec.runs_as_owner,
            },
        );
        Ok(())
    }

    /// Compile (and validate) component bytes — the AOT step run once at upload.
    pub fn compile(&self, bytes: &[u8]) -> Result<Component> {
        Ok(Component::from_binary(&self.ctx.engine, bytes)?)
    }

    /// Compile uploaded bytes into a runnable component plus its import display
    /// ids. A non-component upload (e.g. a plain core module) fails here as
    /// `InvalidComponent` — `Component::from_binary` rejects it. Does NOT apply
    /// the import allow-list — callers run `check_imports`.
    pub(crate) fn compile_code(
        &self,
        bytes: &[u8],
    ) -> std::result::Result<(Component, Vec<String>), DeployError> {
        let component =
            self.compile(bytes).map_err(|e| DeployError::InvalidComponent(e.to_string()))?;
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
