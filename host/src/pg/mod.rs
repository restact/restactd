//! Optional PostgreSQL backend (ADR-0050): durable, cross-node shared state for
//! active-active horizontal scaling. Compiled only under the `postgres` feature, so
//! a default build gains zero new dependencies.
//!
//! [`PgStore`] implements the existing [`Store`](crate::store::Store) trait, so a
//! deployment that sets `RESTACT_DATABASE_URL` gets durable blobs / deployments /
//! object-state / registrations in Postgres with no other change. The cross-node
//! COORDINATION pieces — advisory-lock write commit + single-fire schedules
//! (`Coordinator`, Phase 5), idempotency/ops/quota rows (`SharedState`, Phase 6),
//! and event `LISTEN`/`NOTIFY` fan-out (Phase 7) — layer on over the same
//! [`PgBackend`].
//!
//! ## Async / sync bridge (the key design point)
//!
//! The `Store` trait is synchronous (`io::Result`), but `sqlx` is async. Rather
//! than thread async through the whole executor, the backend owns a DEDICATED
//! multi-threaded Tokio runtime and bridges via [`run_blocking`]: the calling
//! thread blocks on a sync channel while the dedicated runtime's own worker threads
//! drive the query. It never calls `block_on` on the current thread, so it does not panic
//! in any context the host calls a store from: startup (`load_from_store` / bootstrap /
//! `RegState`), a `spawn_blocking` hot-path thread, and the isolation worker's plain OS
//! thread. It does park the calling thread, so a runtime worker must not call it: the
//! registration writes (create, delete, the schedule claim, outcomes, the subscription
//! claim and the change notifies) run on the blocking pool.

/// The SQL expression for the event log's head: the newest retained seq, or the ledger's `trimmed_to` when that
/// is higher (an empty log after a reset or a full trim). Every place that starts at the head uses this one text.
macro_rules! log_head_sql {
    () => {
        "GREATEST(COALESCE((SELECT max(seq) FROM event_log), 0), (SELECT trimmed_to FROM event_log_ledger))"
    };
}

#[cfg(test)]
mod blob_bounded_tests;
#[cfg(test)]
mod blob_gc_tests;
mod coordinator;
mod events;
pub(crate) mod refused;
#[cfg(test)]
mod reset_lock_tests;
#[cfg(test)]
mod rt_claim_tests;
mod shared;
mod store;
#[cfg(test)]
pub(crate) use store::{read_trips, rows_beside, rules_asked, whole_rules};
#[cfg(test)]
pub(crate) mod test_support;

pub use coordinator::PgCoordinator;
pub use events::PgEventTransport;
pub use shared::{PgQuotaStore, PgSharedState};
#[cfg(test)]
pub(crate) use store::take_statement_sizes;
pub use store::PgStore;
#[cfg(test)]
pub(crate) use store::PATH_LOCK_CLASS;

use std::future::Future;
use std::io;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgSslMode};

/// Parse a `u64` env tunable, falling back to `default` (ADR-0050).
pub(crate) fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// Embedded schema migrations, run once at startup. sqlx guards concurrent migrators
/// with a Postgres advisory lock, so a cold cluster racing the first migration is
/// safe (one applies, the rest wait). Embedding needs no database at build time.
static MIGRATOR: Migrator = sqlx::migrate!("src/pg/migrations");

/// Map any driver error to the `io::Error` the `Store` trait speaks.
pub(crate) fn to_io<E: std::error::Error + Send + Sync + 'static>(e: E) -> io::Error {
    io::Error::other(e)
}

/// Whether the server itself answered that the statement failed, which undoes it. A `FATAL` ends the connection and can
/// follow a commit, and the connection errors (class 08) and `40003` say that the outcome is not known.
pub(crate) fn refused_by_the_database(e: &io::Error) -> bool {
    use sqlx::postgres::{PgDatabaseError, PgSeverity};
    let said =
        e.get_ref().and_then(|inner| inner.downcast_ref::<sqlx::Error>()).and_then(sqlx::Error::as_database_error);
    said.and_then(|d| d.try_downcast_ref::<PgDatabaseError>()).is_some_and(|d| {
        matches!(d.severity(), PgSeverity::Error) && !d.code().starts_with("08") && d.code() != "40003"
    })
}

/// The shared connection pools + dedicated runtime that every PG backend object
/// wraps (the store + coordinator + shared-state).
pub(crate) struct PgBackend {
    /// The dedicated runtime, kept alive for the backend's lifetime. Held in an
    /// `Option` so [`Drop`] can shut it down NON-blocking (`shutdown_background`):
    /// a `tokio::runtime::Runtime`'s default drop blocks (joins its worker threads),
    /// and this backend's `Arc` is itself dropped from WITHIN the main async runtime
    /// (at graceful shutdown, or on a connect failure) — where a blocking drop
    /// panics ("Cannot drop a runtime in a context where blocking is not allowed").
    rt: Option<tokio::runtime::Runtime>,
    /// A spawn handle for the runtime (cloneable, no drop hazard) — all task
    /// scheduling goes through this, never through `rt` directly.
    handle: tokio::runtime::Handle,
    /// Query pool — every store read/write + the schedule CAS.
    pool: sqlx::PgPool,
    /// A SEPARATE pool dedicated to `with_locks` advisory-lock holders. It MUST be
    /// distinct from `pool`: a lock holder parks on its connection while the write
    /// body runs, and contending holders block (on their connection) waiting for the
    /// lock — so if they drew from the query pool they would starve the body's own
    /// connection and DEADLOCK. With a separate pool the body's query connection is
    /// always available, so the lock winner always makes progress + releases.
    lock_pool: sqlx::PgPool,
    /// A small DEDICATED pool for the long-lived `LISTEN` connections (events +
    /// deployments + registrations). Each holds its connection open for the process
    /// lifetime; drawing them from `pool` would permanently pin query slots (review
    /// P-M2), so they get their own (lazy) pool — the catch-up SELECTs still use `pool`.
    listener_pool: sqlx::PgPool,
    /// Hard ceiling on how long [`block`](Self::block) parks the calling thread waiting
    /// for a query (review SEC-H2/P-H5): even with a server `statement_timeout`, a wedged
    /// dedicated runtime could otherwise pin a blocking-pool thread forever.
    op_timeout: Duration,
    /// The test connection budget this backend holds until it drops (restact#1166).
    #[cfg(test)]
    budget: std::sync::OnceLock<test_support::Budget>,
}

/// The per-pool connection caps of one backend.
#[derive(Clone, Copy)]
struct PoolSizes {
    query: u32,
    lock: u32,
    listener: u32,
}

impl PoolSizes {
    /// What a server uses: the env-tunable query and lock pools and a small listener pool.
    fn from_env() -> Self {
        Self {
            query: env_u64("RESTACT_PG_POOL_SIZE", 16).max(1) as u32,
            lock: env_u64("RESTACT_PG_LOCK_POOL_SIZE", 16).max(1) as u32,
            listener: 4,
        }
    }

    /// The isolation worker's: one lazy connection each for queries and locks.
    fn worker() -> Self {
        Self { query: 1, lock: 1, listener: 4 }
    }
}

impl Drop for PgBackend {
    fn drop(&mut self) {
        // Non-blocking shutdown so dropping the backend (inside the main async
        // runtime, at shutdown) never panics on a blocking runtime drop.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}

impl PgBackend {
    /// Connect to `url`, build the dedicated runtime, and run migrations. Safe to
    /// call from an async context: it bridges via [`run_blocking`] (never `block_on`
    /// on the caller), and on failure shuts the runtime down non-blocking.
    fn connect_sized(url: &str, sizes: PoolSizes) -> io::Result<Arc<Self>> {
        // Headroom for the concurrent load the parent drives: each object write runs
        // an advisory-lock holder + its query tasks, and every publish adds an
        // INSERT/NOTIFY + the LISTEN loop's catch-up SELECT (ADR-0050). Pool sizes are
        // env-tunable (review P-C2/SEC-M5: the lock pool bounds concurrent object
        // writes, so a low fixed cap is a silent write-throughput ceiling).
        let threads = env_u64("RESTACT_PG_RUNTIME_THREADS", 4).max(1) as usize;
        Self::connect_inner(url, threads, sizes, true, false)
    }

    /// Connect a MINIMAL backend for the process-isolation worker (ADR-0050 Phase 8):
    /// a per-invocation subprocess that runs ONE verb tree and exits. SKIPS migrations
    /// (the parent applied them) and uses a SINGLE LAZY connection per pool (review
    /// P-C1): a worker that opened eager pools would multiply connections by
    /// `RESTACT_MAX_WASM_INFLIGHT` and exhaust Postgres' `max_connections`; lazy means
    /// the connection is opened on first use and a verb that never touches the store
    /// opens none. (The worker sets no event transport — it captures events and the
    /// parent republishes — so [`connect_worker`] builds only the store + coordinator.)
    pub(crate) fn connect_worker(url: &str) -> io::Result<Arc<Self>> {
        Self::connect_inner(url, 1, PoolSizes::worker(), false, true)
    }

    /// Shared connect path: build the dedicated runtime, connect the query + lock pools,
    /// and optionally run migrations. Applies the connection policy (fail-safe TLS +
    /// `statement_timeout`, [`connect_options`]). Safe to call from any context — async
    /// reactor, `spawn_blocking` thread, or the worker's plain OS thread — because it
    /// bridges via [`run_blocking`] and never `block_on`s the caller; on failure it shuts
    /// the runtime down non-blocking.
    fn connect_inner(
        url: &str,
        worker_threads: usize,
        sizes: PoolSizes,
        migrate: bool,
        lazy: bool,
    ) -> io::Result<Arc<Self>> {
        // A malformed URL / disallowed TLS mode is a CONFIG error — fail fast (before the
        // runtime is even built), never retried.
        let opts = connect_options(url)?;
        let acquire = Duration::from_millis(env_u64("RESTACT_PG_ACQUIRE_TIMEOUT_MS", 10_000).max(1));
        let op_timeout = Duration::from_millis(crate::pg_op_timeout_ms_from_env().max(1));
        // The eager connect retries a TRANSIENT failure (review 4B-H4: a slow/restarting/
        // failing-over DB would otherwise crash-loop the pod), so give run_blocking a
        // generous setup budget covering the retry schedule. The lazy worker pool opens
        // nothing here, so it keeps the normal op timeout.
        let setup_timeout =
            if lazy { op_timeout } else { Duration::from_secs(env_u64("RESTACT_PG_CONNECT_TIMEOUT_SECS", 180).max(1)) };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(worker_threads)
            .enable_all()
            .thread_name("restact-pg")
            .build()?;
        let handle = rt.handle().clone();
        let result = run_blocking(&handle, setup_timeout, async move {
            // The lock pool is separate (see the field doc) so advisory-lock holders
            // never starve query connections. `acquire_timeout` bounds pool exhaustion
            // (review SEC-H2): the 17th concurrent writer fails fast instead of parking.
            let mk = |conns: u32| PgPoolOptions::new().max_connections(conns).acquire_timeout(acquire);
            let pool = if lazy {
                mk(sizes.query).connect_lazy_with(opts.clone())
            } else {
                connect_pool_with_retry(mk(sizes.query), opts.clone(), "query").await?
            };
            if migrate {
                MIGRATOR.run(&pool).await.map_err(to_io)?;
            }
            let lock_pool = if lazy {
                mk(sizes.lock).connect_lazy_with(opts.clone())
            } else {
                connect_pool_with_retry(mk(sizes.lock), opts.clone(), "lock").await?
            };
            // LISTEN connections live on their own LAZY pool (review P-M2): a slot opens
            // only when a listener connects, never pinning a query slot. Lazy even on the
            // parent so it can't fail the eager connect; the LISTEN loops retry anyway.
            let listener_pool = mk(sizes.listener).connect_lazy_with(opts);
            Ok((pool, lock_pool, listener_pool))
        });
        match result {
            Ok((pool, lock_pool, listener_pool)) => Ok(Arc::new(Self {
                rt: Some(rt),
                handle,
                pool,
                lock_pool,
                listener_pool,
                op_timeout,
                #[cfg(test)]
                budget: std::sync::OnceLock::new(),
            })),
            Err(e) => {
                // Don't block-drop `rt` in this async context (it would panic).
                rt.shutdown_background();
                Err(e)
            }
        }
    }

    /// Hold `budget` for this backend's life; the first call wins.
    #[cfg(test)]
    pub(crate) fn attach_budget(&self, budget: test_support::Budget) {
        let _ = self.budget.set(budget);
    }

    /// Units this backend holds.
    #[cfg(test)]
    pub(crate) fn budget_units(&self) -> u32 {
        self.budget.get().map_or(0, |b| b.units())
    }

    /// A cloneable handle to the query pool (cheap — `PgPool` is an `Arc` inside).
    pub(crate) fn pool(&self) -> sqlx::PgPool {
        self.pool.clone()
    }

    /// A cloneable handle to the dedicated advisory-lock pool (`with_locks`).
    pub(crate) fn lock_pool(&self) -> sqlx::PgPool {
        self.lock_pool.clone()
    }

    /// A cloneable handle to the dedicated LISTEN-connection pool (review P-M2).
    pub(crate) fn listener_pool(&self) -> sqlx::PgPool {
        self.listener_pool.clone()
    }

    /// The per-op deadline (`RESTACT_PG_OP_TIMEOUT_MS`). [`block`](Self::block) applies
    /// it automatically; `PgCoordinator::with_locks` reads it directly to bound its
    /// hand-rolled advisory-lock-acquire wait, which does not go through `block`.
    pub(crate) fn op_timeout(&self) -> Duration {
        self.op_timeout
    }

    /// Run `fut` on the dedicated runtime, blocking the calling thread on its
    /// `io::Result`.
    pub(crate) fn block<T, F>(&self, fut: F) -> io::Result<T>
    where
        F: Future<Output = io::Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        run_blocking(&self.handle, self.op_timeout, fut)
    }

    /// Spawn a fire-and-forget task on the dedicated runtime (the advisory-lock
    /// holder in `PgCoordinator::with_locks` — it must outlive the spawning call,
    /// parking on a connection while the sync body runs).
    pub(crate) fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.handle.spawn(fut);
    }
}

/// The PostgreSQL backends, all over ONE shared [`PgBackend`] (one runtime + pools):
/// the [`Store`](crate::store::Store), the [`Coordinator`](crate::coordinator::Coordinator)
/// (write locks + schedule claims), the [`SharedState`](crate::shared_state::SharedState)
/// (idempotency + async ops), and the [`Quotas`](crate::quota::Quotas) cross-node
/// ledger. They must agree — the coordinator's advisory locks guard the store's writes
/// — so they are built together.
pub struct PgBackends {
    pub store: Arc<dyn crate::store::Store>,
    pub coordinator: Arc<dyn crate::coordinator::Coordinator>,
    pub shared: Arc<dyn crate::shared_state::SharedState>,
    pub quotas: Arc<crate::quota::Quotas>,
    /// The cross-node event transport (ADR-0050) — set on the `EventBus` + used to
    /// spawn the per-node LISTEN loop (kept concrete so the caller can do both).
    pub event_transport: Arc<PgEventTransport>,
}

/// Connect the PostgreSQL backend (running migrations once) and build all the backends
/// over the shared connection backend, with the per-owner object and stored-bytes caps the store
/// enforces (`None`: no cap). Also starts the background prune loop. The event log's bounds come
/// from the environment; a bad value is an error, so the host does not start.
pub fn connect_with_caps(url: &str, object_cap: Option<u64>, storage_cap: Option<u64>) -> io::Result<PgBackends> {
    connect_inner(url, object_cap, storage_cap, event_log_bounds_from_env()?, PoolSizes::from_env())
}

fn connect_inner(
    url: &str,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    bounds: EventLogBounds,
    sizes: PoolSizes,
) -> io::Result<PgBackends> {
    let resync = resync_interval()?;
    let replay = crate::webhook_replay::ReplayConfig::from_env().map_err(io::Error::other)?;
    // Only the serving parent claims keys, and it refuses a malformed value at boot.
    let request_timeout_ms = env_u64("RESTACT_REQUEST_TIMEOUT_MS", crate::wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS);
    let backend = PgBackend::connect_sized(url, sizes)?;
    spawn_prune_loop(&backend, shared::idem_live_secs(replay.lease_secs, request_timeout_ms));
    // The log head at connect: this node's listener starts here, so it attempts only events committed after it
    // connected. A failed read fails the connect.
    let head = {
        let pool = backend.pool();
        backend.block(async move {
            sqlx::query_scalar::<_, i64>(concat!("SELECT ", log_head_sql!())).fetch_one(&pool).await.map_err(to_io)
        })?
    };
    Ok(PgBackends {
        store: Arc::new(PgStore::from_backend_with_caps(backend.clone(), object_cap, storage_cap)),
        coordinator: Arc::new(PgCoordinator::new(backend.clone())?),
        shared: Arc::new(PgSharedState::with_replay(backend.clone(), replay).with_request_timeout(request_timeout_ms)),
        quotas: Arc::new(crate::quota::Quotas::with_backend(Arc::new(PgQuotaStore::new(backend.clone())))),
        event_transport: Arc::new(PgEventTransport::new(backend, resync, bounds, head)),
    })
}

const EVENT_LOG_MAX_BYTES_VAR: &str = "RESTACT_PG_EVENT_LOG_MAX_BYTES";
const EVENT_LOG_CAP_VAR: &str = "RESTACT_PG_EVENT_LOG_CAP";
const DEFAULT_EVENT_LOG_CAP: u64 = 10_000;
/// The longest event name (`events::event_name_is_valid`), counted in the minimum byte bound.
const MAX_EVENT_NAME_BYTES: usize = 128;

/// The shared event log's bounds: the most bytes (counted as the ring counts them) and rows it holds.
/// Both are enforced on every insert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventLogBounds {
    pub max_bytes: u64,
    pub max_rows: u64,
}

fn parse_positive(var: &str, raw: &str) -> Result<u64, String> {
    let t = raw.trim();
    match t.parse::<u64>() {
        Ok(n) if n > 0 && n <= i64::MAX as u64 && !t.starts_with('+') => Ok(n),
        _ => Err(format!("{var} must be a positive whole number no larger than {}; got {raw:?}", i64::MAX)),
    }
}

/// Parse `RESTACT_PG_EVENT_LOG_MAX_BYTES` (default 64 MiB) and `RESTACT_PG_EVENT_LOG_CAP` (default 10 000
/// rows). Both are positive whole numbers; the byte bound may not be smaller than the largest event a verb
/// can publish (`max_data` of data, a longest topic and name, and the fixed charge), or the log could not
/// hold it. An error names the variable.
pub(crate) fn parse_event_log_bounds(
    max_bytes: Option<&str>,
    max_rows: Option<&str>,
    max_data: usize,
) -> Result<EventLogBounds, String> {
    let min_bytes =
        (crate::events::event_charge("", "", "") + max_data + crate::events::MAX_TOPIC_BYTES + MAX_EVENT_NAME_BYTES)
            as u64;
    let max_bytes = match max_bytes {
        None => crate::events::DEFAULT_EVENT_TOTAL_MAX_BYTES as u64,
        Some(raw) => parse_positive(EVENT_LOG_MAX_BYTES_VAR, raw)?,
    };
    if max_bytes < min_bytes {
        return Err(format!(
            "{EVENT_LOG_MAX_BYTES_VAR} is {max_bytes}, below {min_bytes}, the largest event a verb may publish at the current RESTACT_EVENT_MAX_DATA_BYTES"
        ));
    }
    let max_rows = match max_rows {
        None => DEFAULT_EVENT_LOG_CAP,
        Some(raw) => parse_positive(EVENT_LOG_CAP_VAR, raw)?,
    };
    Ok(EventLogBounds { max_bytes, max_rows })
}

/// The bounds from the environment; `Err` on a bad value.
pub(crate) fn event_log_bounds_from_env() -> io::Result<EventLogBounds> {
    let read = |var: &str| -> io::Result<Option<String>> {
        match std::env::var(var) {
            Ok(v) => Ok(Some(v)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{var} must be a positive whole number; the value is not UTF-8"),
            )),
        }
    };
    let (bytes, rows) = (read(EVENT_LOG_MAX_BYTES_VAR)?, read(EVENT_LOG_CAP_VAR)?);
    parse_event_log_bounds(bytes.as_deref(), rows.as_deref(), crate::events::max_event_data_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// The minimal PostgreSQL backends the process-isolation worker needs (ADR-0050
/// Phase 8): the [`Store`](crate::store::Store) + [`Coordinator`](crate::coordinator::Coordinator)
/// over a small, migration-skipping [`PgBackend`]. There is deliberately NO prune
/// loop (the parent runs it) and NO event transport (the worker captures events and
/// the parent republishes them to the real SSE bus), so the worker neither
/// double-publishes nor double-prunes.
pub struct PgWorkerBackends {
    pub store: Arc<dyn crate::store::Store>,
    pub coordinator: Arc<dyn crate::coordinator::Coordinator>,
}

/// Connect the minimal worker-side PostgreSQL backend (ADR-0050 Phase 8). The worker
/// shares the parent's database, so its `object.set`/`set-at` commits serialize
/// cluster-wide against the parent's data-plane writes through the same advisory locks
/// — strictly better than the FsStore worker's per-process locks. Skips migrations
/// (the parent applied them) and starts no prune loop / LISTEN loop.
pub fn connect_worker(url: &str, object_cap: Option<u64>, storage_cap: Option<u64>) -> io::Result<PgWorkerBackends> {
    let backend = PgBackend::connect_worker(url)?;
    Ok(PgWorkerBackends {
        store: Arc::new(PgStore::from_backend_with_caps(backend.clone(), object_cap, storage_cap)),
        coordinator: Arc::new(PgCoordinator::new(backend)?),
    })
}

/// Why `restactd reown` could not use the database (ADR-0131 D4, D8): a URL the server's rules
/// refuse (exit 2), a schema this build does not match (exit 2), or a connection or query failure
/// (exit 1). Every text has the URL's credentials removed.
pub enum ReownConnectError {
    Config(String),
    Schema(String),
    Io(String),
}

/// What `restactd reown` runs on: the worker backends, and the cluster's event sequence for the
/// authorization mark an owner move records (ADR-0158 D3).
pub struct PgReownBackends {
    pub store: Arc<dyn crate::store::Store>,
    pub coordinator: Arc<dyn crate::coordinator::Coordinator>,
    /// Reads the cluster's `(epoch, high-water)`; `None` when the sequence cannot be read.
    pub sequence: Arc<crate::replay_floor::SequenceMark>,
}

/// Connect as one more node for `restactd reown` (ADR-0131 D4): the worker connection (no
/// migrations, small lazy pools, no prune loop and no listener), after the schema check. The
/// command never migrates.
pub fn connect_reown(url: &str) -> Result<PgReownBackends, ReownConnectError> {
    let clean = |e: &dyn std::fmt::Display| crate::telemetry::redact_url_in(&e.to_string(), url).into_owned();
    // The server's TLS rule and URL parsing, before anything connects.
    connect_options(url).map_err(|e| ReownConnectError::Config(clean(&e)))?;
    let backend = PgBackend::connect_worker(url).map_err(|e| ReownConnectError::Io(clean(&e)))?;
    check_schema(&backend, url)?;
    let seq_backend = backend.clone();
    let coordinator = PgCoordinator::new(backend.clone()).map_err(|e| ReownConnectError::Io(e.to_string()))?;
    Ok(PgReownBackends {
        store: Arc::new(PgStore::from_backend_with_object_cap(backend, None)),
        coordinator: Arc::new(coordinator),
        sequence: Arc::new(move || events::sequence_mark(&seq_backend)),
    })
}

/// [`connect_worker`] for a read-only command (`restactd audit ancestry`): refuses, with
/// `InvalidData`, a database no restact node ever migrated (no `_sqlx_migrations` table), so the
/// caller can say "not a restact database" instead of surfacing a missing-relation error.
pub fn connect_audit(url: &str) -> io::Result<PgWorkerBackends> {
    let clean = |e: &dyn std::fmt::Display| crate::telemetry::redact_url_in(&e.to_string(), url).into_owned();
    // The server's TLS rule and URL parsing first: a refused URL is `InvalidInput` (a usage error).
    // Unlike `connect_reown` this does not require the schema to be complete, so an audit still
    // runs against a database an upgrade has not migrated yet.
    connect_options(url).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, clean(&e)))?;
    let backend = PgBackend::connect_worker(url).map_err(|e| io::Error::new(e.kind(), clean(&e)))?;
    let pool = backend.pool();
    let migrated: bool = backend
        .block(async move {
            sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&pool)
                .await
                .map_err(|e| io::Error::other(e.to_string()))
        })
        .map_err(|e| io::Error::new(e.kind(), clean(&e)))?;
    if !migrated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the database holds no restact schema (it was never migrated by a restactd node)",
        ));
    }
    Ok(PgWorkerBackends {
        store: Arc::new(PgStore::from_backend_with_object_cap(backend.clone(), None)),
        coordinator: Arc::new(PgCoordinator::new(backend)?),
    })
}

/// ADR-0131 D4: every applied migration is one this build knows, successful and with a matching
/// checksum, and every built-in migration is applied.
fn check_schema(backend: &PgBackend, url: &str) -> Result<(), ReownConnectError> {
    let pool = backend.pool();
    let applied: Vec<(i64, bool, Vec<u8>)> = backend
        .block(async move {
            let present: Option<String> = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
                .fetch_one(&pool)
                .await
                .map_err(to_io)?;
            if present.is_none() {
                return Ok(Vec::new());
            }
            sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations")
                .fetch_all(&pool)
                .await
                .map_err(to_io)
        })
        .map_err(|e| ReownConnectError::Io(crate::telemetry::redact_url_in(&e.to_string(), url).into_owned()))?;
    let built: std::collections::BTreeMap<i64, &[u8]> =
        MIGRATOR.iter().map(|m| (m.version, m.checksum.as_ref())).collect();
    let known = applied.iter().all(|(v, ok, sum)| *ok && built.get(v).is_some_and(|c| *c == sum.as_slice()));
    let complete = built.keys().all(|v| applied.iter().any(|(a, _, _)| a == v));
    if known && complete {
        return Ok(());
    }
    let at = |it: Option<i64>| it.map_or("none".to_string(), |v| v.to_string());
    Err(ReownConnectError::Schema(format!(
        "this restactd build does not match the database schema (database at {}, build at {}); run reown from the build the servers run",
        at(applied.iter().map(|(v, _, _)| *v).max()),
        at(built.keys().next_back().copied())
    )))
}

/// A fixed advisory-lock key so EXACTLY ONE node prunes per tick (review 4B-M3).
const PRUNE_LEADER_KEY: i64 = 0x7245_5354_4163_7401;

/// Spawn the background prune loop (ADR-0050) on the dedicated runtime. The PG
/// idempotency / operations tables have NO analogue
/// of the in-memory `BoundedMap`'s FIFO cap, so without periodic pruning they grow
/// without bound — the SEC-M1 unbounded-table DoS. A failed prune is logged and retried
/// next tick.
///
/// **Leader-elected** (review 4B-M3): each tick a node `pg_try_advisory_lock`s a fixed
/// key on ONE held connection; only the winner prunes (the rest skip), so the scan +
/// dead-tuple churn on the shared DB is paid once per interval, not once per node.
///
/// Bounds (env-tunable): `RESTACT_PG_PRUNE_INTERVAL_SECS` (default 300); idempotency
/// keys + SETTLED operations older than `RESTACT_PG_RETENTION_SECS` (default 3600) are
/// dropped (a pending key only once it is also past `idem_live_secs`), and an `onDelete` row's read set is cleared
/// once that old (ADR-0159). The event_log's rows are not pruned
/// here: every publish bounds them by bytes and rows (`restact_event_append`). A subscription's claim cursor is
/// one row that lives as long as the subscription.
fn spawn_prune_loop(backend: &PgBackend, idem_live_secs: u64) {
    let idem_live = idem_live_secs.min(i64::MAX as u64) as i64;
    let interval = Duration::from_secs(env_u64("RESTACT_PG_PRUNE_INTERVAL_SECS", 300).max(1));
    let retention = env_u64("RESTACT_PG_RETENTION_SECS", 3600) as i64;
    let pool = backend.pool();
    backend.spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            // One connection for the whole tick: the advisory lock is session-scoped, so
            // acquire + DELETEs + unlock MUST share it (else the lock leaks to a pooled
            // connection). A non-leader (`false`) just drops the connection and skips.
            let mut conn = match pool.acquire().await {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "{} acquire_failed err={e}",
                        crate::telemetry::facade::LOG_PG_PRUNE
                    );
                    continue;
                }
            };
            match sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                .bind(PRUNE_LEADER_KEY)
                .fetch_one(&mut *conn)
                .await
            {
                Ok(true) => {}
                Ok(false) => continue, // another node is the pruner this tick
                Err(e) => {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "{} lock_failed err={e}",
                        crate::telemetry::facade::LOG_PG_PRUNE
                    );
                    continue;
                }
            }
            prune_tick(&mut conn, crate::store::now_unix() as i64 - retention, idem_live).await;
            let _ = sqlx::query("SELECT pg_advisory_unlock($1)").bind(PRUNE_LEADER_KEY).execute(&mut *conn).await;
        }
    });
}

/// One leader prune tick on the held connection: idempotency keys, settled operations and blob pins older than
/// `cutoff`, and the read set of every `onDelete` row that old. The event log's rows are bounded on every insert,
/// never here, and the subscription cursors are never pruned: a cursor lives as long as its subscription.
/// A pending key a request may still hold (no older than `idem_live`) stays whatever the retention, or a repeat
/// would run the action again (ADR-0050).
pub(crate) async fn prune_tick(conn: &mut sqlx::PgConnection, cutoff: i64, idem_live: i64) {
    prune(
        conn,
        "DELETE FROM idempotency WHERE ck = ANY(ARRAY(\
         SELECT ck FROM idempotency WHERE created_at < $1 \
         AND (state <> 'pending' OR extract(epoch FROM now())::bigint - created_at > $3) \
         LIMIT $2 FOR UPDATE SKIP LOCKED))",
        cutoff,
        Some(idem_live),
    )
    .await;
    // SKIP LOCKED: `op_create`'s eviction deletes settled rows of the same table, and the two must
    // neither wait on nor deadlock with each other; it skips only rows an eviction is deleting.
    prune(
        conn,
        "DELETE FROM operations WHERE id = ANY(ARRAY(\
         SELECT id FROM operations WHERE done AND created_at < $1 LIMIT $2 FOR UPDATE SKIP LOCKED))",
        cutoff,
        None,
    )
    .await;
    // The replay guard ages out on its own `retain_until` against the database's now(), so the leader's
    // cutoff, a different quantity, never decides it. A pending row goes only once its lease has lapsed too:
    // it is kept until its outcome, as on Mem and Fs.
    prune(
        conn,
        "DELETE FROM webhook_replay WHERE id = ANY(ARRAY(\
         SELECT id FROM webhook_replay WHERE retain_until < extract(epoch FROM now())::bigint \
         AND (state = 'accepted' OR COALESCE(lapse_at < now(), true)) \
         AND $1::bigint IS NOT NULL LIMIT $2 FOR UPDATE SKIP LOCKED))",
        cutoff,
        None,
    )
    .await;
    // The set is needed only until every node has drained its row; a row past the window keeps its place
    // in the log and loses the set (a late reader withholds it). SKIP LOCKED, so a tick never waits on an
    // append or a reader.
    prune(
        conn,
        "UPDATE event_log SET pre_delete_read = NULL WHERE seq = ANY(ARRAY(\
         SELECT seq FROM event_log WHERE pre_delete_read IS NOT NULL AND created_at < $1 LIMIT $2 FOR UPDATE SKIP LOCKED))",
        cutoff,
        None,
    )
    .await;
    // A pin outlives its holder when the node died or the release failed. An expired pin goes, and the blob it kept is
    // reclaimed if nothing else holds it; a commit that arrives later is refused (blob gone), never
    // left dangling.
    // The pins and the reclaim are one transaction, so a leader that dies or errs between them leaves the pins
    // for the next tick rather than an unpinned blob.
    match prune_expired_pins(conn, cutoff).await {
        Ok(Some(freed)) => crate::telemetry::facade::record_blob_reclaimed(
            "pg",
            crate::telemetry::facade::BlobReclaimPath::PinExpiry,
            &freed,
        ),
        Ok(None) => {}
        Err(e) => tracing::warn!(
            target: crate::telemetry::facade::TARGET_STORE_PG,
            "{} expire_failed sql=\"expire blob pins\" err={e}",
            crate::telemetry::facade::LOG_PG_PRUNE
        ),
    }
}

/// Delete the expired pins and reclaim what they kept in one transaction. `None` is a test kill point
/// ending the tick with the transaction open.
async fn prune_expired_pins(
    conn: &mut sqlx::PgConnection,
    cutoff: i64,
) -> Result<Option<crate::store::Reclaimed>, sqlx::Error> {
    let sel = store::PinSelector::Expired { cutoff };
    let seen = store::pinned_shas(&mut *conn, &sel).await?;
    if seen.is_empty() {
        return Ok(Some(crate::store::Reclaimed::default()));
    }
    let mut tx = sqlx::Connection::begin(conn).await?;
    let shas = store::delete_pins_in(&mut tx, &sel, &seen).await?;
    #[cfg(test)]
    if prune_kill_point(&mut tx).await {
        return Ok(None);
    }
    let freed = store::reclaim_unheld_blobs_in(&mut tx, shas).await?;
    tx.commit().await?;
    Ok(Some(freed))
}

/// The next `prune_tick` run on the connection with this backend pid ends after its expired pins are
/// deleted, as a SIGKILL would, once the closure has run (test-only). Keyed by pid so another test's
/// tick never takes it.
#[cfg(test)]
pub(crate) static PRUNE_KILL: PruneKillSlot = std::sync::Mutex::new(None);

#[cfg(test)]
type PruneKillSlot = std::sync::Mutex<Option<(i32, Box<dyn FnOnce() + Send>)>>;

#[cfg(test)]
async fn prune_kill_point(conn: &mut sqlx::PgConnection) -> bool {
    let Ok(pid) = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()").fetch_one(&mut *conn).await else {
        return false;
    };
    let armed = {
        let mut g = PRUNE_KILL.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|(p, _)| *p == pid) {
            g.take()
        } else {
            None
        }
    };
    match armed {
        Some((_, kill)) => {
            kill();
            true
        }
        None => false,
    }
}

/// Rows per prune statement: each batch is its own transaction, so it stays far under
/// `statement_timeout` and holds its rows only briefly.
pub(crate) const PRUNE_BATCH: i64 = 1000;

/// Batches per table per tick, so one tick is bounded (1000 x PRUNE_BATCH = 1M rows); a larger
/// backlog drains over the following ticks.
const PRUNE_MAX_BATCHES: usize = 1000;

/// Delete in batches of [`PRUNE_BATCH`] (`$1` cutoff, `$2` batch size, `$3` `extra` if any) on the leader's held connection
/// until a batch comes up short, the per-tick cap is hit, or one fails; a failure is logged, not
/// propagated. A short batch can mean rows another statement holds were skipped; the next tick takes them.
///
/// `sql` is `&'static str` deliberately, not `&str`: sqlx 0.9's `SqlSafeStr` bound
/// admits only literal SQL unless the caller wraps the string in `AssertSqlSafe`.
/// Every call site above passes a literal, so taking `&'static str` here satisfies
/// the bound WITHOUT asserting anything, and keeps a future caller from handing this
/// helper a runtime-built string without noticing.
async fn prune(conn: &mut sqlx::PgConnection, sql: &'static str, cutoff: i64, extra: Option<i64>) {
    for _ in 0..PRUNE_MAX_BATCHES {
        let mut query = sqlx::query(sql).bind(cutoff).bind(PRUNE_BATCH);
        if let Some(extra) = extra {
            query = query.bind(extra);
        }
        match query.execute(&mut *conn).await {
            Ok(done) if (done.rows_affected() as i64) < PRUNE_BATCH => return,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_STORE_PG,
                    "{} delete_failed sql={sql:?} err={e}",
                    crate::telemetry::facade::LOG_PG_PRUNE
                );
                return;
            }
        }
    }
}

/// Drive `fut` to completion on `rt`'s worker threads while blocking the CURRENT
/// thread on a sync channel, bounded by `timeout`. Never calls `block_on` on the
/// current thread, so it is panic-safe from an async reactor worker, a `spawn_blocking`
/// thread, OR a plain OS thread (the isolation worker). A channel error means the
/// spawned task panicked; a timeout means the dedicated runtime/DB is wedged — both are
/// surfaced as an io error rather than re-panicking or parking the thread forever
/// (review SEC-H2/P-H5: the server `statement_timeout` should normally fire first).
fn run_blocking<T, F>(handle: &tokio::runtime::Handle, timeout: Duration, fut: F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    handle.spawn(async move {
        // Cap the task itself: on timeout the future is dropped, so no task pins a pool connection
        // until the server's statement timeout. A statement the server already has runs on and may
        // still commit. The caller's `recv_timeout` below is a slightly later backstop.
        let r = match tokio::time::timeout(timeout, fut).await {
            Ok(r) => r,
            Err(_) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, "postgres operation exceeded RESTACT_PG_OP_TIMEOUT_MS"))
            }
        };
        let _ = tx.send(r);
    });
    // A hair longer than the task deadline so the task's own timeout fires first (a clean
    // error) and this only trips if the dedicated runtime itself is wedged.
    match rx.recv_timeout(timeout + Duration::from_secs(1)) {
        Ok(r) => r,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "postgres operation timed out (runtime or database wedged)"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("postgres task did not complete (worker panicked)"))
        }
    }
}

/// Eagerly connect a pool, retrying a TRANSIENT failure with bounded exponential backoff
/// (review 4B-H4): a DB that is up but slow to accept connections (a rolling Postgres
/// restart, a managed-DB failover, a cold instance, an orchestrator starting the host and
/// DB together) would otherwise crash-loop the node, since `open_backends` treats a connect
/// failure as fatal. A genuinely bad URL / disallowed TLS mode failed earlier in
/// [`connect_options`] (never reaching here), so this only retries reachability; a
/// persistent failure (e.g. bad auth) still surfaces after the bounded attempts. Tunable
/// via `RESTACT_PG_CONNECT_ATTEMPTS` (default 5).
async fn connect_pool_with_retry(
    pool_opts: PgPoolOptions,
    conn: PgConnectOptions,
    label: &str,
) -> io::Result<sqlx::PgPool> {
    let attempts = env_u64("RESTACT_PG_CONNECT_ATTEMPTS", 5).max(1);
    let mut delay = Duration::from_millis(500);
    let mut last = io::Error::other("postgres connect not attempted");
    for i in 1..=attempts {
        match pool_opts.clone().connect_with(conn.clone()).await {
            Ok(p) => return Ok(p),
            Err(e) => {
                last = to_io(e);
                if i < attempts {
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_STORE_PG,
                        "{} connect {label} attempt {i}/{attempts} failed ({last}); \
                         retrying in {delay:?}",
                        crate::telemetry::facade::LOG_PG
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(10));
                }
            }
        }
    }
    Err(last)
}

/// Default for `RESTACT_PG_RESYNC_INTERVAL_SECS`: one read of the deployments table per
/// node per minute, which bounds how long a node can serve a stale verb or policy.
const DEFAULT_RESYNC_INTERVAL_SECS: u64 = 60;

/// Largest accepted `RESTACT_PG_RESYNC_INTERVAL_SECS` (one day): a longer interval is no bound.
const MAX_RESYNC_INTERVAL_SECS: u64 = 86_400;

/// Parse `RESTACT_PG_RESYNC_INTERVAL_SECS`: whole seconds, 1 to 86400. There is no "off":
/// the periodic reconcile is what bounds convergence, so `0`, non-numbers and anything above
/// a day are refused.
pub fn resync_interval() -> io::Result<Duration> {
    match std::env::var("RESTACT_PG_RESYNC_INTERVAL_SECS") {
        Err(std::env::VarError::NotPresent) => parse_resync_interval(None),
        Err(e) => Err(io::Error::other(format!("RESTACT_PG_RESYNC_INTERVAL_SECS: {e}"))),
        Ok(v) => parse_resync_interval(Some(&v)),
    }
}

fn parse_resync_interval(raw: Option<&str>) -> io::Result<Duration> {
    match raw {
        None => Ok(Duration::from_secs(DEFAULT_RESYNC_INTERVAL_SECS)),
        Some(v) => match v.trim().parse::<u64>() {
            Ok(n) if (1..=MAX_RESYNC_INTERVAL_SECS).contains(&n) => Ok(Duration::from_secs(n)),
            _ => Err(io::Error::other(format!(
                "RESTACT_PG_RESYNC_INTERVAL_SECS must be a whole number of seconds from 1 to 86400 (got '{v}')"
            ))),
        },
    }
}

/// Parse `RESTACT_PG_ALLOW_PLAINTEXT` (restact#416): `1`/`true`/`on`/`yes` allow;
/// unset or `0`/`false`/`off`/`no` refuse; anything else is an error.
fn plaintext_optout() -> io::Result<bool> {
    crate::env_switch("RESTACT_PG_ALLOW_PLAINTEXT").map_err(io::Error::other)
}

/// Parse the DSN and apply the host connection policy (ADR-0050): fail-safe TLS — no
/// SILENT plaintext downgrade — plus a server-side `statement_timeout` and a `READ COMMITTED` pin.
///
/// TLS (review SEC-H1): cluster state (object data, the `$owner`/`$policy` ACL fields,
/// idempotency results) crosses this link, so we never transmit it in plaintext by
/// accident. If the DSN names no `sslmode`, default to `require` (encrypt; refuse a
/// plaintext-only server). The plaintext-permitting modes (`disable`/`allow`/`prefer`)
/// are refused unless `RESTACT_PG_ALLOW_PLAINTEXT` is true (`1`/`true`/`on`/`yes`) — the local-loopback / dev /
/// CI case (a throwaway `postgres:16` offers no TLS), where we then default to `prefer`
/// so the connection still succeeds. `require` encrypts but does NOT verify the server
/// certificate; `verify-full` (with a CA) is recommended for MITM protection.
///
/// `statement_timeout` (review SEC-H2/P-H5) bounds any single statement — a stuck body
/// write OR an advisory-lock acquire waiting too long on a contended key — so a wedged
/// operation can't pin a connection or stall a hot key cluster-wide forever.
///
/// Every connection runs `READ COMMITTED`, whatever the database or role defaults to: a
/// transaction that waited on an advisory lock must see the rows committed while it waited
/// (the per-owner operation cap, the registration caps, the grants paths), and a snapshot taken at the first
/// statement would hide them. The pin is a startup parameter, so it holds for every pool
/// and for the isolation worker, and `RESTACT_PG_STATEMENT_TIMEOUT_MS=0` drops only the timeout.
fn connect_options(url: &str) -> io::Result<PgConnectOptions> {
    let mut opts = url_options(url)?;
    if matches!(opts.get_ssl_mode(), PgSslMode::Require) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_STORE_PG,
            "warning: postgresql sslmode=require encrypts but does NOT verify the server \
             certificate; use sslmode=verify-full with a CA for MITM protection"
        );
    }
    opts = opts.options([("default_transaction_isolation", "read committed".to_string())]);
    let stmt_ms = env_u64("RESTACT_PG_STATEMENT_TIMEOUT_MS", 30_000);
    if stmt_ms > 0 {
        opts = opts.options([("statement_timeout", stmt_ms.to_string())]);
    }
    Ok(opts)
}

/// The URL's own rules, without connecting: a worker handed a URL they refuse was spawned wrong.
pub(crate) fn check_url(url: &str) -> io::Result<()> {
    url_options(url).map(drop)
}

/// The options `url` names, refused when they allow a plaintext connection without the opt-out.
fn url_options(url: &str) -> io::Result<PgConnectOptions> {
    let allow_plaintext = plaintext_optout()?;
    let mut opts = PgConnectOptions::from_str(url).map_err(to_io)?;
    if !url.contains("sslmode=") {
        opts = opts.ssl_mode(if allow_plaintext { PgSslMode::Prefer } else { PgSslMode::Require });
    }
    let mode = opts.get_ssl_mode();
    if matches!(mode, PgSslMode::Disable | PgSslMode::Allow | PgSslMode::Prefer) && !allow_plaintext {
        return Err(io::Error::other(
            "RESTACT_DATABASE_URL permits a plaintext/downgradeable TLS connection \
             (sslmode=disable|allow|prefer); set sslmode=require or verify-full, or set \
             RESTACT_PG_ALLOW_PLAINTEXT=1 to allow it (loopback/dev only)",
        ));
    }
    Ok(opts)
}

// The contract compares the budget's constants, which clippy reads as constant assertions.
#[cfg(test)]
#[allow(clippy::assertions_on_constants)]
mod budget_tests;

#[cfg(test)]
mod webhook_replay_tests;

#[cfg(test)]
mod idem_age_tests;

#[cfg(test)]
mod webhook_account_tests;

#[cfg(test)]
mod ephemeral_event_tests;
#[cfg(test)]
mod fenced_record_tests;

#[cfg(test)]
pub(crate) mod identity_key_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::{connect_audit, connect_options, parse_resync_interval, run_blocking};
    use sqlx::postgres::PgSslMode;
    use std::io;
    use std::time::Duration;

    #[test]
    fn resync_interval_defaults_and_refuses_zero_and_junk() {
        assert_eq!(parse_resync_interval(None).unwrap(), Duration::from_secs(60));
        assert_eq!(parse_resync_interval(Some(" 5 ")).unwrap(), Duration::from_secs(5));
        assert_eq!(parse_resync_interval(Some("86400")).unwrap(), Duration::from_secs(86_400));
        for bad in ["0", "", "abc", "-1", "1.5", "86401", "18446744073709551615"] {
            let e = parse_resync_interval(Some(bad)).unwrap_err().to_string();
            assert!(e.contains("RESTACT_PG_RESYNC_INTERVAL_SECS"), "{bad}: {e}");
        }
    }

    // `connect_options` reads a process-global env var; serialize the tests that mutate it.
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Restores `RESTACT_PG_ALLOW_PLAINTEXT` to what it was when the test began, so a test that
    /// edits it does not strip the opt-out a database-backed test in the same run relies on.
    struct PlaintextEnvRestore(Option<std::ffi::OsString>);
    impl PlaintextEnvRestore {
        fn capture() -> Self {
            Self(std::env::var_os("RESTACT_PG_ALLOW_PLAINTEXT"))
        }
    }
    impl Drop for PlaintextEnvRestore {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", v),
                None => std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT"),
            }
        }
    }

    /// SEC-H1 regression guard: without the opt-out, the downgradeable TLS modes are
    /// REFUSED (the actual security control — the integration test only ever exercises the
    /// opt-out/permit path). Pure + DB-free, so it runs in the default `--features postgres`
    /// test run with no Postgres.
    #[test]
    fn connect_options_refuses_plaintext_without_optout() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = PlaintextEnvRestore::capture();
        std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT");
        for mode in ["disable", "allow", "prefer"] {
            let url = format!("postgres://u:p@h/db?sslmode={mode}");
            assert!(
                connect_options(&url).is_err(),
                "sslmode={mode} must be refused without RESTACT_PG_ALLOW_PLAINTEXT"
            );
        }
    }

    /// No `sslmode` defaults to `require` (encrypt, no silent plaintext); `verify-full` is
    /// always allowed; the loopback opt-out permits + defaults to `prefer`.
    #[test]
    fn connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = PlaintextEnvRestore::capture();
        std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT");
        for url in [
            "postgres://u:SENTINEL@h/db?sslmode=disable",
            "postgres://u:SENTINEL@h:notaport/db",
            "postgres://u:SENTINEL@h/db?sslmode=bogus",
        ] {
            let Err(e) = connect_audit(url) else { panic!("{url} was accepted") };
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{url}: {e}");
            assert!(!e.to_string().contains("SENTINEL"), "{e}");
        }
    }

    /// Restores the opt-out under `ENV_LOCK` when dropped (never declare it after a held guard).
    struct RestoreUnderLock(Option<PlaintextEnvRestore>);
    impl Drop for RestoreUnderLock {
        fn drop(&mut self) {
            let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            self.0.take();
        }
    }

    /// restact#1045: `connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret` removes
    /// the opt-out, so it must put back what it found. Every read and write of the variable is
    /// under `ENV_LOCK`, which is released only around the call under test (it takes the lock itself).
    #[test]
    fn the_connect_audit_test_restores_the_plaintext_optout() {
        let _restore = {
            let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let r = RestoreUnderLock(Some(PlaintextEnvRestore::capture()));
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "sentinel-1045");
            r
        };
        connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret();
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            std::env::var_os("RESTACT_PG_ALLOW_PLAINTEXT").as_deref(),
            Some(std::ffi::OsStr::new("sentinel-1045")),
            "the audit test left RESTACT_PG_ALLOW_PLAINTEXT removed"
        );
    }

    /// restact#1045: a panic in one ENV_LOCK holder must not cascade into the audit test. The audit
    /// test restores the variable under its own lock, so this test touches no environment.
    #[test]
    fn the_connect_audit_test_recovers_a_poisoned_env_lock() {
        let _ = std::thread::spawn(|| {
            let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            panic!("poison ENV_LOCK on purpose");
        })
        .join();
        assert!(ENV_LOCK.is_poisoned(), "the setup must poison the lock");
        let outcome = std::panic::catch_unwind(connect_audit_maps_a_refused_url_to_invalid_input_without_the_secret);
        ENV_LOCK.clear_poison();
        assert!(outcome.is_ok(), "the audit test panicked on a poisoned ENV_LOCK");
    }

    #[test]
    fn connect_options_default_require_then_optout_prefer() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = PlaintextEnvRestore::capture();
        std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT");
        let o = connect_options("postgres://u:p@h/db").expect("require default");
        assert!(matches!(o.get_ssl_mode(), PgSslMode::Require));
        assert!(connect_options("postgres://u:p@h/db?sslmode=verify-full").is_ok());
        std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
        let o = connect_options("postgres://u:p@h/db").expect("opt-out permits");
        assert!(matches!(o.get_ssl_mode(), PgSslMode::Prefer));
        std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT");
    }

    /// #1110: every connection carries `default_transaction_isolation=read committed` in its startup
    /// options next to `statement_timeout`, and the pin survives `RESTACT_PG_STATEMENT_TIMEOUT_MS=0`
    /// (which drops only the timeout). Kills: an options set that leaves the isolation to the server.
    #[test]
    fn connect_options_pin_read_committed_beside_statement_timeout() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = PlaintextEnvRestore::capture();
        std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", "1");
        let saved = std::env::var_os("RESTACT_PG_STATEMENT_TIMEOUT_MS");
        std::env::remove_var("RESTACT_PG_STATEMENT_TIMEOUT_MS");
        let both = connect_options("postgres://u:p@h/db").expect("options").get_options().map(str::to_string);
        std::env::set_var("RESTACT_PG_STATEMENT_TIMEOUT_MS", "0");
        let pin_only = connect_options("postgres://u:p@h/db").expect("options").get_options().map(str::to_string);
        match saved {
            Some(v) => std::env::set_var("RESTACT_PG_STATEMENT_TIMEOUT_MS", v),
            None => std::env::remove_var("RESTACT_PG_STATEMENT_TIMEOUT_MS"),
        }
        // Release the env lock before asserting, so a red assertion cannot poison it for the other tests.
        drop(_restore);
        drop(_g);
        let both = both.expect("startup options are set");
        assert!(both.contains("statement_timeout=30000"), "{both}");
        // sqlx backslash-escapes the space in the value.
        let pin = r"default_transaction_isolation=read\ committed";
        assert!(both.contains(pin), "{both}");
        let pin_only = pin_only.expect("the pin is set even with no statement timeout");
        assert!(pin_only.contains(pin) && !pin_only.contains("statement_timeout"), "{pin_only}");
    }

    /// restact#416: `RESTACT_PG_ALLOW_PLAINTEXT` is parsed, not merely present.
    /// `1`/`true`/`on`/`yes` (trimmed, case-insensitive) allow; `0`/`false`/`off`/`no`
    /// refuse like unset; any other value refuses with an error naming the variable.
    #[test]
    fn plaintext_optout_is_parsed_not_just_present() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = PlaintextEnvRestore::capture();
        let url = "postgres://u:p@h/db?sslmode=disable";
        for v in ["1", "true", "on", "yes", " TRUE ", "On", "YES"] {
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", v);
            assert!(connect_options(url).is_ok(), "{v:?} must allow plaintext");
        }
        for v in ["0", "false", "off", "no", " 0 ", "FALSE", "Off"] {
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", v);
            assert!(connect_options(url).is_err(), "{v:?} must refuse plaintext");
            let o = connect_options("postgres://u:p@h/db").expect("no sslmode defaults to require");
            assert!(matches!(o.get_ssl_mode(), PgSslMode::Require), "{v:?} must default to require");
        }
        for v in ["", "  ", "2", "enabled", "maybe", "tru"] {
            std::env::set_var("RESTACT_PG_ALLOW_PLAINTEXT", v);
            for u in [url, "postgres://u:p@h/db", "postgres://u:p@h/db?sslmode=verify-full"] {
                let e = connect_options(u).expect_err(&format!("{v:?} must refuse ({u})"));
                assert!(
                    e.to_string().contains("RESTACT_PG_ALLOW_PLAINTEXT"),
                    "{v:?}: the error names the variable: {e}"
                );
            }
        }
        std::env::remove_var("RESTACT_PG_ALLOW_PLAINTEXT");
    }

    const E_MIN: usize = 64 + 64 * 1024 + 1024 + 128; // the largest verb event at the default data cap

    /// restact#669: both bounds default (64 MiB, 10 000 rows) and parse as positive whole numbers.
    /// Kills a changed default and a parser that accepts a sign or a fraction.
    #[test]
    fn event_log_bounds_default_and_parse() {
        let d = super::parse_event_log_bounds(None, None, 64 * 1024).expect("defaults");
        assert_eq!((d.max_bytes, d.max_rows), (64 * 1024 * 1024, 10_000));
        let b = super::parse_event_log_bounds(Some("1048576"), Some("50"), 64 * 1024).expect("explicit");
        assert_eq!((b.max_bytes, b.max_rows), (1_048_576, 50));
        assert!(
            super::parse_event_log_bounds(Some(&E_MIN.to_string()), None, 64 * 1024).is_ok(),
            "exactly the largest event is allowed"
        );
    }

    /// restact#669: a zero, empty, signed, fractional or junk value is refused naming its variable, and so is a
    /// byte bound below the largest verb event (it could not hold one). Kills silently falling back on junk
    /// and `<` / `<=` at the minimum.
    #[test]
    fn event_log_bounds_refuse_bad_values_naming_the_variable() {
        for bad in ["0", "", "-1", "1.5", "+5", "junk", "99999999999999999999999"] {
            let e = super::parse_event_log_bounds(Some(bad), None, 64 * 1024).expect_err(&format!("max bytes {bad:?}"));
            assert!(e.contains("RESTACT_PG_EVENT_LOG_MAX_BYTES"), "{bad:?}: {e}");
            let e = super::parse_event_log_bounds(None, Some(bad), 64 * 1024).expect_err(&format!("cap {bad:?}"));
            assert!(e.contains("RESTACT_PG_EVENT_LOG_CAP"), "{bad:?}: {e}");
        }
        let e = super::parse_event_log_bounds(Some(&(E_MIN - 1).to_string()), None, 64 * 1024)
            .expect_err("below the largest event");
        assert!(e.contains("RESTACT_PG_EVENT_LOG_MAX_BYTES"), "{e}");
        // The minimum follows the configured data cap.
        assert!(super::parse_event_log_bounds(Some(&E_MIN.to_string()), None, 128 * 1024).is_err());
    }

    /// restact#669: a bound past i64::MAX is refused naming its variable. The log arithmetic and the SQL
    /// take bigints, and `as i64` would turn it negative, so every publish would delete every row.
    /// i64::MAX itself is allowed.
    #[test]
    fn event_log_bounds_refuse_a_value_above_i64_max() {
        let over = (i64::MAX as u64 + 1).to_string();
        let e = super::parse_event_log_bounds(Some(&over), None, 64 * 1024).expect_err("max bytes above i64::MAX");
        assert!(e.contains("RESTACT_PG_EVENT_LOG_MAX_BYTES"), "{e}");
        let e = super::parse_event_log_bounds(None, Some(&over), 64 * 1024).expect_err("cap above i64::MAX");
        assert!(e.contains("RESTACT_PG_EVENT_LOG_CAP"), "{e}");
        let max = i64::MAX.to_string();
        let b = super::parse_event_log_bounds(Some(&max), Some(&max), 64 * 1024).expect("i64::MAX is allowed");
        assert_eq!((b.max_bytes, b.max_rows), (i64::MAX as u64, i64::MAX as u64));
    }

    /// restact#669: the environment form refuses at boot (an `Err`, so the host does not start).
    #[test]
    fn event_log_bounds_from_env_refuses_a_bad_value() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for (var, val) in [
            ("RESTACT_PG_EVENT_LOG_CAP", "0"),
            ("RESTACT_PG_EVENT_LOG_CAP", "junk"),
            ("RESTACT_PG_EVENT_LOG_MAX_BYTES", "1000"),
        ] {
            let saved = std::env::var_os(var);
            std::env::set_var(var, val);
            let r = super::event_log_bounds_from_env();
            match saved {
                Some(v) => std::env::set_var(var, v),
                None => std::env::remove_var(var),
            }
            let e = r.expect_err(&format!("{var}={val} must be refused"));
            assert!(e.to_string().contains(var), "{e}");
        }
    }

    /// SEC-H2/P-H5 regression guard: a wedged future does not park the calling thread
    /// forever — `run_blocking` returns `TimedOut`. DB-free.
    #[test]
    fn run_blocking_times_out_on_a_wedged_future() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().expect("runtime");
        let handle = rt.handle().clone();
        let r: io::Result<()> = run_blocking(&handle, Duration::from_millis(50), async {
            std::future::pending::<()>().await;
            Ok(())
        });
        assert_eq!(r.expect_err("should time out").kind(), io::ErrorKind::TimedOut);
    }
}
