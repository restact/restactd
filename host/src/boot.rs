//! Process environment to running backends: env checks, data-dir lock, coordinator and store selection.

use crate::*;

/// Spawns ALL of this node's PostgreSQL LISTEN loops once the `EventBus`, `Executor`,
/// and `RegState` exist (ADR-0050): cross-node event fan-out, deployment-registry
/// propagation, and registration (schedule/subscription) reconcile. One boxed closure
/// (it captures the PG transport once) so backend selection stays a single value, not
/// three parallel spawn handles + Arc clones (review M-F).
type ListenerSpawner = Box<dyn FnOnce(Arc<events::EventBus>, Arc<dyn Executor>, Arc<registrations::RegState>) + Send>;

/// The selected backends (ADR-0050): they must all AGREE on the same store, so one
/// function picks them together.
pub(crate) struct Backends {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) coordinator: Arc<dyn Coordinator>,
    pub(crate) shared: Arc<dyn SharedState>,
    pub(crate) quotas: Arc<Quotas>,
    /// Cross-node event transport (ADR-0050): `Some` on PostgreSQL (set on the
    /// `EventBus`); `None` in-process (local-only bus).
    pub(crate) event_transport: Option<Arc<dyn EventTransport>>,
    /// Spawns this node's PostgreSQL LISTEN loops (events + deployment + registration)
    /// once the bus / executor / RegState exist — PostgreSQL only, invoked once after
    /// backend selection + bootstrap.
    pub(crate) listeners: Option<ListenerSpawner>,
    /// The one-server-per-directory lock (restact#508, ADR-0125 D1); held for the process's
    /// life, `None` unless the store is a locked filesystem directory.
    pub(crate) data_dir_lock: Option<Arc<datadir_lock::DataDirLock>>,
}

/// The refusal for `RESTACT_DATABASE_URL` on a binary built without the `postgres` feature
/// (restact#477), without its `fatal: ` prefix. The server's boot and `restactd checkpoint` and
/// `restore` all word it this way.
pub(crate) const NO_POSTGRES_MESSAGE: &str = "RESTACT_DATABASE_URL is set but this binary was built without the `postgres` feature; use the `restactd-full` download or the `-full` image, or build with `--features postgres`, or unset RESTACT_DATABASE_URL";

/// Where snapshots go: `RESTACT_CHECKPOINT_DIR`, else `<data-dir>/snapshots` (an in-memory store
/// dumps under the temp dir, diagnostics only). The server and `restactd checkpoint` share it.
pub(crate) fn checkpoint_dir_setting(data_dir: Option<&str>) -> std::path::PathBuf {
    env_opt("RESTACT_CHECKPOINT_DIR").map(std::path::PathBuf::from).unwrap_or_else(|| match data_dir {
        Some(dir) => std::path::Path::new(dir).join("snapshots"),
        None => std::env::temp_dir().join("restact-snapshots"),
    })
}

/// A checkpoint directory under `<data-dir>/store/` is refused at boot: it would hold snapshots inside
/// the tree an isolation worker is granted, and a copy would include itself (#1512).
pub(crate) fn refuse_checkpoint_dir_under_store(
    data_dir: &str,
    checkpoint_dir: &std::path::Path,
) -> Result<(), BootError> {
    let data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| std::path::PathBuf::from(data_dir));
    if !crate::store::under_store_root(&crate::store::resolve_loose(checkpoint_dir), &data) {
        return Ok(());
    }
    let msg = format!(
        "RESTACT_CHECKPOINT_DIR {} lies inside the store directory of RESTACT_DATA_DIR {}; choose a directory outside {}/",
        datadir_lock::one_line(&checkpoint_dir.display().to_string()),
        datadir_lock::one_line(data_dir),
        crate::store::STORE_SUBDIR
    );
    tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {msg}");
    Err(BootError::refused(msg))
}

/// Select the durable store + the matching coordinator / shared-state / quota ledger
/// (ADR-0016, ADR-0050): a PostgreSQL URL → the shared, active-active-capable PG
/// backends over one `PgBackend` (requires the `postgres` feature; a binary built
/// without it refuses to start, restact#477); else a data dir → durable filesystem; else
/// in-memory (ephemeral); both with the single-node in-process backends. A bad DB URL is
/// fatal — silently falling back to a per-node store would split a cluster's state. A data dir that fails to
/// open (unwritable, or — ADR-0100 F-2 — a corrupt manifest) is
/// ALSO fatal, for the same reason: an operator who configured `RESTACT_DATA_DIR`
/// asked for durability, and falling back to `MemStore` would silently lose every
/// write at the next restart. An UNSET data dir keeps meaning ephemeral in-memory —
/// that path is unchanged.
pub(crate) fn open_backends(
    pg_url: Option<&str>,
    data_dir: Option<&str>,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
) -> Result<Backends, BootError> {
    #[cfg(feature = "postgres")]
    if let Some(url) = pg_url {
        if let Err(e) = pg::resync_interval() {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
        match pg::connect_with_caps(url, object_cap, storage_cap) {
            Ok(b) => {
                println!("store: postgresql (durable, active-active capable)");
                let transport = b.event_transport; // Arc<PgEventTransport>
                let transport_dyn: Arc<dyn EventTransport> = transport.clone();
                return Ok(Backends {
                    store: b.store,
                    coordinator: b.coordinator,
                    shared: b.shared,
                    quotas: b.quotas,
                    event_transport: Some(transport_dyn),
                    listeners: Some(Box::new(move |bus, exec, regs| {
                        transport.spawn_listener(bus);
                        transport.spawn_deployment_listener(exec);
                        transport.spawn_registration_listener(regs);
                    })),
                    data_dir_lock: None,
                });
            }
            // The database connected; the stripes' own seeding failed, which is not the URL's fault.
            Err(e) if e.get_ref().is_some_and(|i| i.is::<coordinator::RandomSourceError>()) => {
                return Err(fatal_random_source(&e));
            }
            Err(e) => {
                tracing::error!(
                    target: telemetry::facade::TARGET_BOOT,
                    "fatal: cannot connect to RESTACT_DATABASE_URL: {e}"
                );
                return Err(BootError::refused(format!("cannot connect to RESTACT_DATABASE_URL: {e}")));
            }
        }
    }
    #[cfg(not(feature = "postgres"))]
    if pg_url.is_some() {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: {NO_POSTGRES_MESSAGE}"
        );
        return Err(BootError::refused(NO_POSTGRES_MESSAGE));
    }
    // Whether the durable store really IS an `FsStore` over `data_dir`. Only that case
    // can want cross-process locks: a fallback to `MemStore` shares nothing between
    // processes, so there would be nothing for a file lock to protect.
    let mut fs_dir: Option<&str> = None;
    // Decided once, from the parsed environment, and handed to the data-directory lock and the
    // coordinator alike, so the two cannot disagree about process isolation.
    let cross_process = env_wants_cross_process_locks(data_dir);
    let data_dir_lock = data_dir.map(|dir| lock_data_dir(dir, cross_process)).transpose()?.flatten();
    let store: Arc<dyn Store> = match data_dir {
        Some(dir) => match refuse_old_layout(dir).map(|()| {
            FsStore::open_with_caps(crate::store::fs_store_root(std::path::Path::new(dir)), object_cap, storage_cap)
                .map(FsStore::with_folding)
        })? {
            Ok(s) => {
                // The replay log and the identity key are parent-only files at the data-directory root; a live
                // checkpoint carries the log and never the key.
                let s = s
                    .with_replay_log(std::path::Path::new(dir).join(crate::store::WEBHOOK_REPLAY_LOG))
                    .with_identity_key_dir(std::path::Path::new(dir).to_path_buf());
                println!("store: filesystem (durable) at {dir}");
                fs_dir = Some(dir);
                // The counts are derived: a crash or a killed worker can leave one too high, and
                // the file may be absent or stale (a restored checkpoint). Rebuild them from the
                // rows now, while the data-directory lock is held and before anything is served
                // or bootstrapped. Workers never recount; an offline command only when it finishes an interrupted reset.
                //
                // The blob reference counts and code flags are derived the same way and are rebuilt in
                // the same pass over the rows. The unreferenced blobs are deleted later, once the
                // bootstrap has registered the runners.
                if let Err(e) = s.rebuild_derived_state() {
                    return Err(fatal_cannot_open_data_dir(dir, &format_args!("cannot recount the object tally: {e}")));
                }
                Arc::new(s)
            }
            Err(e) => {
                return Err(fatal_cannot_open_data_dir(dir, &e));
            }
        },
        None => {
            println!("store: in-memory (ephemeral); set RESTACT_DATA_DIR to persist");
            Arc::new(MemStore::with_caps(object_cap, storage_cap))
        }
    };
    let coordinator = select_fs_coordinator(fs_dir, cross_process, false, store.clone())?;
    // The replay guard's store follows the store type: a file under the data directory on a filesystem
    // store, memory otherwise (ADR-0161 D21). A bad cap refuses boot.
    let replay_cfg = match webhook_replay::ReplayConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let clock = Arc::new(webhook_replay::SystemClock);
    let shared: Arc<dyn SharedState> = match fs_dir {
        Some(dir) => match InProcessSharedState::with_replay_fs(std::path::Path::new(dir), replay_cfg, clock) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                return Err(fatal_cannot_open_data_dir(dir, &format_args!("cannot open the webhook replay log: {e}")))
            }
        },
        None => Arc::new(InProcessSharedState::with_replay(replay_cfg, clock)),
    };
    let quotas = Arc::new(Quotas::from_env());
    Ok(Backends { store, coordinator, shared, quotas, event_transport: None, listeners: None, data_dir_lock })
}

/// A data directory holding the store's files at its top level, not under `store/`, is refused: never
/// migrated, never opened beside (#1512).
fn refuse_old_layout(dir: &str) -> Result<(), BootError> {
    match crate::store::old_layout_refusal(std::path::Path::new(dir)) {
        Some(msg) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {msg}");
            Err(BootError::refused(msg))
        }
        None => Ok(()),
    }
}

/// The fatal pair for a data directory that cannot be opened (ADR-0100 F-2). Used
/// for the store's own open and for the lock file's.
fn fatal_cannot_open_data_dir(dir: &str, e: &dyn std::fmt::Display) -> BootError {
    // ADR-0100 F-2: an operator who set
    // RESTACT_DATA_DIR asked for durability -- silently (or loudly)
    // falling back to an ephemeral MemStore would lose every write at
    // the next restart, which is data loss disguised as a working
    // server. FATAL for ANY FsStore::open failure (an unwritable dir, a
    // corrupt format.json, or a corrupt deployments.json/
    // registrations.json), matching the bad-RESTACT_DATABASE_URL
    // precedent above and the lock-establishment fatal pair below.
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cannot open RESTACT_DATA_DIR={dir}: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       RESTACT_DATA_DIR asks for a durable store; falling back to an ephemeral in-memory store would silently lose every write at the next restart. Refusing to start rather than run without the durability that was configured; fix the directory's permissions -- a corrupt manifest's own remediation is in the line above -- then restart."
    );
    BootError::refused(format!("cannot open RESTACT_DATA_DIR={dir}: {e}"))
}

/// Take the one-server-per-directory lock before the store opens (restact#508, ADR-0125 D1).
/// A lock file that cannot be opened is the same fatal as an unopenable data directory, and a
/// directory another process holds is fatal. The lock comes before the restore-marker check, so a
/// live restore reports "in use"; a marker found under the lock is an interrupted restore. Only a
/// filesystem that cannot lock warns, and under process isolation (`cross_process`) the
/// coordinator's probe then refuses the same filesystem. Under process isolation a non-directory
/// standing in `locks` is refused through the coordinator's own fatal pair; any other failure to create
/// it is the cannot-open pair. Parent-only: a worker
/// never calls this and holds no descriptor for the lock.
fn lock_data_dir(dir: &str, cross_process: bool) -> Result<Option<Arc<datadir_lock::DataDirLock>>, BootError> {
    let path = std::path::Path::new(dir);
    let held = match datadir_lock::acquire_server(path, &datadir_lock::FlockProbe) {
        Ok(datadir_lock::ServerLock::Held(lock)) => Some(lock),
        Ok(datadir_lock::ServerLock::Unlocked { warning }) => {
            tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: {warning}");
            None
        }
        // Under process isolation a `locks` directory that cannot be created is the
        // coordinator's own fatal, in its own words (ADR-0072).
        // Only a non-directory standing in `locks` goes there; any other failure (a permissions
        // problem) gets the cannot-open pair and its advice, in both modes.
        Err(datadir_lock::ServerRefusal::LocksDir(e))
            if cross_process
                && matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotADirectory) =>
        {
            let locks = path.join(coordinator::LOCK_SUBDIR);
            return Err(fatal_cross_process_locks(&coordinator::locks_dir_error(&locks, &e)));
        }
        Err(datadir_lock::ServerRefusal::LocksDir(e) | datadir_lock::ServerRefusal::Open(e)) => {
            return Err(fatal_cannot_open_data_dir(dir, &e))
        }
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    if datadir_lock::restore_marker_present(path) {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: data directory {} holds {}, an interrupted restore; finish or roll it back with `restactd restore --from {}` before starting the server",
            datadir_lock::one_line(&path.display().to_string()),
            datadir_lock::RESTORE_MARKER,
            datadir_lock::interrupted_restore_source(path)
        );
        return Err(BootError::refused(format!(
            "data directory {} holds {}, an interrupted restore; finish or roll it back with `restactd restore --from {}` before starting the server",
            datadir_lock::one_line(&path.display().to_string()),
            datadir_lock::RESTORE_MARKER,
            datadir_lock::interrupted_restore_source(path)
        )));
    }
    let Some(lock) = held else { return Ok(None) };
    Ok(Some(Arc::new(lock)))
}

/// Whether this process coordinates object writes with other processes over `data_dir`, read
/// from `RESTACT_ISOLATION` and `RESTACT_WORKER` (see [`wants_cross_process_locks`]).
pub(crate) fn env_wants_cross_process_locks(data_dir: Option<&str>) -> bool {
    let isolation = std::env::var("RESTACT_ISOLATION").ok();
    let worker = std::env::var("RESTACT_WORKER").ok();
    wants_cross_process_locks(isolation.as_deref(), worker.as_deref(), data_dir)
}

/// The fatal pair for cross-process object-write locks that cannot be established (ADR-0072).
fn fatal_cross_process_locks(e: &dyn std::fmt::Display) -> BootError {
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cannot establish cross-process object-write locks: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       RESTACT_ISOLATION=process runs each verb in a separate process, so object-write atomicity — including the advertised `atomic-conditional` / `object-cas` guarantees and the integrity of `$policy`, which degrades OPEN when its state file is torn — depends on these locks. Refusing to start rather than corrupt object state; unset RESTACT_ISOLATION, or use RESTACT_DATABASE_URL, to run without them."
    );
    BootError::refused(format!("cannot establish cross-process object-write locks: {e}"))
}

/// The OS random source failed while seeding the in-process lock stripes.
fn fatal_random_source(e: &dyn std::fmt::Display) -> BootError {
    tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
    BootError::refused(e)
}

/// The fatal pair for a missing or invalid `store/locks/stripe.key` under process isolation; the
/// remedy is the file's, not the isolation setting (ADR-0072).
fn fatal_stripe_seed(e: &dyn std::fmt::Display) -> BootError {
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "fatal: cross-process object-write locks need their stripe seed: {e}"
    );
    tracing::error!(
        target: telemetry::facade::TARGET_BOOT,
        "       The lock-stripe seed must be a 32-byte regular file owned by the server's user with an owner-only mode; a worker never creates it. Fix its mode or owner, or delete it while no restactd process on the data directory is running, and the next boot creates a new one."
    );
    BootError::refused(format!("cross-process object-write locks need their stripe seed: {e}"))
}

/// Pick the coordinator for a **filesystem** (or in-memory) deployment: the cross-process
/// [`FileLockCoordinator`] when this process shares object writes with other processes
/// over `fs_dir`, else today's [`InProcessCoordinator`], byte-identical (ADR-0072).
///
/// Both selection sites call this — `open_backends` (the parent) and
/// `build_worker_executor` (the isolation worker) — so the two cannot disagree about which
/// locks are in force. That symmetry is the whole point: `process_exec.rs` strips
/// `RESTACT_ISOLATION` from the worker's environment, so keying only on that variable
/// would put the parent on file locks and every worker on process-local ones — i.e. no
/// shared lock at all, with no symptom until data is lost.
///
/// **A failure to establish the locks is FATAL**, matching the posture `open_backends`
/// already takes for a bad `RESTACT_DATABASE_URL` ("silently falling back to a per-node
/// store would split a cluster's state"). Withdrawing the `atomic-conditional` /
/// `object-cas` discovery tokens instead was considered and rejected: it fixes the
/// sentence, not the corruption; a worker serves no discovery, so it could not withdraw
/// anything and would run silently unlocked; and discovery is cached, so a mid-life
/// degradation is uncommunicable. See ADR-0072.
///
/// The PostgreSQL backend never reaches here (`open_backends` returns on that branch, and
/// `pg_advisory_lock` already spans processes and nodes). Diagnostics go to **stderr**:
/// this runs on the `RESTACT_WORKER` path too, where stdout carries only the response.
pub(crate) fn select_fs_coordinator(
    fs_dir: Option<&str>,
    wanted: bool,
    is_worker: bool,
    store: Arc<dyn Store>,
) -> Result<Arc<dyn Coordinator>, BootError> {
    match (wanted, fs_dir) {
        (true, Some(dir)) => {
            let path = std::path::Path::new(dir);
            // The worker only loads the server's stripe seed; the server creates it, at boot,
            // before any worker can be spawned.
            let opened = if is_worker {
                FileLockCoordinator::open_worker(path, store.clone())
            } else {
                FileLockCoordinator::open_server(path, store.clone())
            };
            match opened {
                Ok(c) => {
                    tracing::info!(
                        target: telemetry::facade::TARGET_BOOT,
                        "coordinator: cross-process advisory locks at {dir}/store/locks (process isolation over a filesystem store)"
                    );
                    Ok(Arc::new(c))
                }
                Err(e) if coordinator::is_seed_error(&e) => Err(fatal_stripe_seed(&e)),
                Err(e) => Err(fatal_cross_process_locks(&e)),
            }
        }
        _ => match InProcessCoordinator::new(store) {
            Ok(c) => Ok(Arc::new(c)),
            Err(e) => Err(fatal_random_source(&e)),
        },
    }
}

/// The governed-creation boot interlock (ADR-0085 D2), shared by the server and the audit command:
/// when `RESTACT_GOVERNED_CREATION=1` is set without `RESTACT_POLICY_INHERITANCE=1` it logs the
/// refusal and returns true; the caller refuses to start.
pub(crate) fn governed_creation_refused() -> bool {
    if !(wasm_exec::governed_creation_from_env() && !wasm_exec::policy_inheritance_from_env()) {
        return false;
    }
    tracing::error!(target: telemetry::facade::TARGET_BOOT, r#"fatal: RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1 — without it every create would be judged "ungoverned" and, since verbs can never write $policy, every verb-driven create would refuse; set RESTACT_POLICY_INHERITANCE=1 or unset RESTACT_GOVERNED_CREATION"#);
    true
}

/// An operator allow list as a server reads it at start (ADR-0085 D8, ADR-0045): a bad value logs a fatal line
/// naming the variable and refuses to start.
pub(crate) fn allow_list_at_boot(
    var: &str,
    raw: Option<std::ffi::OsString>,
    auth_configured: bool,
) -> Result<Option<Vec<policy::Subject>>, BootError> {
    policy::parse_allow_list(var, raw.as_deref(), auth_configured).map_err(|e| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        BootError::refused(e)
    })
}

/// The routes the boot line of `RESTACT_TRUSTED_AUTHORS` names.
const TRUSTED_BOOT_ROUTES: usize = 20;

/// What a server logs about `RESTACT_TRUSTED_AUTHORS` once its verbs are loaded (ADR-0227 D7): the line, then routes
/// the rule refuses to others. `None` when there is nothing to say.
pub(crate) fn author_boot_line(
    trusted: Option<&policy::TrustedAuthors>,
    auth_configured: bool,
    verbs: &[crate::registry::VerbInfo],
) -> Option<(String, Vec<String>)> {
    let Some(trusted) = trusted else {
        let unset = "trusted authors: everyone (RESTACT_TRUSTED_AUTHORS unset)";
        return auth_configured.then(|| (unset.to_string(), Vec::new()));
    };
    let refused: Vec<_> = verbs.iter().filter(|v| v.refused_to_others(trusted)).collect();
    let line = format!(
        "trusted authors: {}; {} stored verbs run only for their own authors",
        trusted.describe(),
        refused.len()
    );
    let routes =
        refused.iter().take(TRUSTED_BOOT_ROUTES).map(|v| crate::egress::escape_field(&v.route).into_owned()).collect();
    Some((line, routes))
}

/// The one address `RESTACT_BIND` resolves to, or the refusal text: none, or several (restact#555).
pub(crate) fn single_bind_address(
    setting: &str,
    resolved: &[std::net::SocketAddr],
) -> Result<std::net::SocketAddr, String> {
    match resolved {
        [one] => Ok(*one),
        [] => Err(format!("RESTACT_BIND={setting} resolves to no address")),
        many => Err(format!(
            "RESTACT_BIND={setting} resolves to {} addresses ({}); use an IP literal such as 127.0.0.1:PORT or [::1]:PORT",
            many.len(),
            many.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// `RESTACT_PG_OP_TIMEOUT_MS`, defaulting to the statement timeout plus five seconds.
pub(crate) fn pg_op_timeout_ms_from_env() -> u64 {
    env_u64("RESTACT_PG_OP_TIMEOUT_MS", env_u64("RESTACT_PG_STATEMENT_TIMEOUT_MS", 30_000).saturating_add(5_000))
}

/// Parse a `u64` env var, falling back to `default` if unset or unparseable.
pub(crate) fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// Parse a `u64` env var that refuses to start on a malformed value instead of falling back:
/// unset is `default`, a whole number (surrounding whitespace allowed) is itself.
pub(crate) fn env_u64_strict(key: &str, default: u64) -> Result<u64, String> {
    parse_u64_strict(key, std::env::var_os(key).map(|v| v.to_string_lossy().into_owned()).as_deref(), default)
}

pub(crate) fn parse_u64_strict(key: &str, raw: Option<&str>, default: u64) -> Result<u64, String> {
    let Some(raw) = raw else { return Ok(default) };
    let v = raw.trim();
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<u64>() {
            return Ok(n);
        }
    }
    Err(format!("{key}='{}' is not a whole number; refusing to start", crate::egress::escape_field(raw)))
}

/// A strict count that sizes a semaphore: above tokio's permit ceiling is a refusal, not a panic.
pub(crate) fn env_count_strict(key: &str, default: u64) -> Result<usize, String> {
    parse_count_strict(key, std::env::var_os(key).map(|v| v.to_string_lossy().into_owned()).as_deref(), default)
}

pub(crate) fn parse_count_strict(key: &str, raw: Option<&str>, default: u64) -> Result<usize, String> {
    let n = parse_u64_strict(key, raw, default)?;
    match usize::try_from(n) {
        Ok(n) if n <= tokio::sync::Semaphore::MAX_PERMITS => Ok(n),
        _ => Err(format!(
            "{key}={n} is above {}, the most permits a limit can hold; refusing to start",
            tokio::sync::Semaphore::MAX_PERMITS
        )),
    }
}

/// Is the boolean env var `key` truthy (`1`/`true`, case-insensitive)? The single source
/// of truth for the host's on/off flags, so they all parse identically.
pub(crate) fn env_bool(key: &str) -> bool {
    std::env::var(key)
        .map(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true"
        })
        .unwrap_or(false)
}

/// Is eventing enabled? The SAME flag (`RESTACT_DISABLE_EVENTS`) that suppresses the
/// discovery `event-subscriptions` token and host auto-publish; when disabled the
/// SSE endpoint is inert too (M5 — a complete kill-switch).
pub(crate) fn events_enabled() -> bool {
    // Boot refuses a value `parse_switch` rejects, so the fallback is never reached on a
    // serving host; every reader of this switch goes through here.
    !env_switch("RESTACT_DISABLE_EVENTS").unwrap_or(false)
}

/// Read an optional string env var, treating unset *or* empty as absent.
/// restactd#998: every variable whose presence `check_auth_env` or `build_oidc_config` takes as an
/// intent to configure authentication.
pub(crate) const AUTH_ENV: [&str; 13] = [
    "RESTACT_JWT_SECRET",
    "RESTACT_TRUSTED_IDENTITY_HEADER",
    "RESTACT_TRUSTED_ROLES_HEADER",
    "RESTACT_TRUSTED_SCOPES_HEADER",
    "RESTACT_TRUSTED_GROUPS_HEADER",
    "RESTACT_OIDC_ISSUER",
    "RESTACT_OIDC_JWKS_URL",
    "RESTACT_OIDC_AUDIENCE",
    "RESTACT_OIDC_JWT_HEADER",
    "RESTACT_OIDC_SUBJECT_CLAIM",
    "RESTACT_OIDC_ROLES_CLAIM",
    "RESTACT_OIDC_GROUPS_CLAIM",
    "RESTACT_OIDC_JWKS_TTL_SECS",
];

pub(crate) fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.is_empty())
}

/// Assemble the OIDC verifier config (ADR-0026 Phase 2) from `RESTACT_OIDC_*`.
/// `Ok(None)` (feature off) only when NO `RESTACT_OIDC_*` variable is set at all.
/// Setting any of them, even to an empty or whitespace value, is an intent to
/// configure OIDC, so the three required values (issuer, JWKS URL, audience:
/// audience validation is mandatory and never implied) must then all be
/// non-blank, the JWKS URL secure, the token header a legal header name, the roles
/// and groups claims ones that can be named, and the TTL a number. Anything else
/// is an `Err` (the host refuses to boot), never a host with OIDC silently off.
/// Messages name variables, never their values (apart from the already-redacted JWKS URL and the offending header name).
pub(crate) fn build_oidc_config() -> Result<Option<oidc::OidcConfig>, String> {
    const VARS: [&str; 8] = [
        "RESTACT_OIDC_ISSUER",
        "RESTACT_OIDC_JWKS_URL",
        "RESTACT_OIDC_AUDIENCE",
        "RESTACT_OIDC_JWT_HEADER",
        "RESTACT_OIDC_SUBJECT_CLAIM",
        "RESTACT_OIDC_ROLES_CLAIM",
        "RESTACT_OIDC_GROUPS_CLAIM",
        "RESTACT_OIDC_JWKS_TTL_SECS",
    ];
    let mut any_set = false;
    for k in VARS {
        any_set |= env_set(k)?.is_some();
    }
    if !any_set {
        return Ok(None); // feature off
    }
    let nonblank = |k: &str| -> Result<Option<String>, String> { Ok(env_set(k)?.filter(|v| !v.trim().is_empty())) };
    let issuer = nonblank("RESTACT_OIDC_ISSUER")?;
    let jwks_url = nonblank("RESTACT_OIDC_JWKS_URL")?;
    let audience = nonblank("RESTACT_OIDC_AUDIENCE")?;
    let (Some(issuer), Some(jwks_url), Some(audience)) = (issuer.clone(), jwks_url.clone(), audience.clone()) else {
        let missing: Vec<&str> = [
            ("RESTACT_OIDC_ISSUER", issuer.is_none()),
            ("RESTACT_OIDC_JWKS_URL", jwks_url.is_none()),
            ("RESTACT_OIDC_AUDIENCE", audience.is_none()),
        ]
        .iter()
        .filter(|(_, m)| *m)
        .map(|(k, _)| *k)
        .collect();
        return Err(format!(
            "need RESTACT_OIDC_ISSUER + RESTACT_OIDC_JWKS_URL + RESTACT_OIDC_AUDIENCE, missing {}",
            missing.join(", ")
        ));
    };
    // The JWKS is the crypto trust root: a plaintext fetch is MITM-able (an
    // on-path attacker substitutes signing keys and forges any token). Require
    // HTTPS, except explicit loopback for the dev/test harness.
    let Some(jwks_url) = secure_jwks_url(&jwks_url) else {
        // ADR-0100 D10: redact the URL (it may carry userinfo).
        let shown = crate::telemetry::redact_url(&jwks_url);
        return Err(format!(
            "RESTACT_OIDC_JWKS_URL must be https:// (or http://localhost for dev/test): a plaintext JWKS fetch is MITM-able and would substitute the crypto trust root (got '{shown}')"
        ));
    };
    // The token header must be a syntactically valid HTTP header name, or it
    // would silently never match and leave OIDC inert.
    let header = nonblank("RESTACT_OIDC_JWT_HEADER")?.unwrap_or_else(oidc::OidcConfig::default_header);
    if axum::http::HeaderName::try_from(header.to_ascii_lowercase()).is_err() {
        return Err(format!("RESTACT_OIDC_JWT_HEADER '{header}' is not a valid HTTP header name"));
    }
    let ttl_secs = match env_set("RESTACT_OIDC_JWKS_TTL_SECS")? {
        None => oidc::DEFAULT_JWKS_TTL_SECS,
        Some(v) => v
            .trim()
            .parse::<u64>()
            .map_err(|_| "RESTACT_OIDC_JWKS_TTL_SECS is not a whole number of seconds".to_string())?,
    };
    let subject_claim = nonblank("RESTACT_OIDC_SUBJECT_CLAIM")?.unwrap_or_else(oidc::OidcConfig::default_subject_claim);
    let claim = |k: &str| env_set(k)?.map(|v| oidc::ClaimName::parse(k, &v, &subject_claim)).transpose();
    let (roles_claim, groups_claim) = (claim("RESTACT_OIDC_ROLES_CLAIM")?, claim("RESTACT_OIDC_GROUPS_CLAIM")?);
    Ok(Some(oidc::OidcConfig {
        issuer,
        jwks_url,
        audience,
        header,
        subject_claim,
        ttl_secs,
        roles_claim,
        groups_claim,
    }))
}

/// Read an env var that may be set to anything, empty included: `Ok(None)` when
/// unset, `Err` naming the variable when it is not valid Unicode (restact#415:
/// `.ok()` would silently read that as unset).
pub(crate) fn env_set(key: &str) -> Result<Option<String>, String> {
    match std::env::var(key) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{key} is not valid Unicode")),
    }
}

/// Parse a boolean switch value: `1`/`true`/`on`/`yes` are true and
/// `0`/`false`/`off`/`no` are false (trimmed, case-insensitive). Anything else,
/// empty included, is an `Err` naming the variable.
pub(crate) fn parse_switch(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Ok(true),
        "0" | "false" | "off" | "no" => Ok(false),
        _ => Err(format!("{key} is not a boolean; use 1/true/on/yes or 0/false/off/no")),
    }
}

pub(crate) const PARENT_DUMPABLE: &str = "RESTACT_PARENT_DUMPABLE";

/// The serving parent turns itself non-dumpable under `RESTACT_ISOLATION=process`, before any worker or
/// compile child exists; `RESTACT_PARENT_DUMPABLE` set to a true value opts the host and its workers out
/// (ADR-0178). A bad value refuses boot in both modes.
pub(crate) fn apply_parent_dumpable() -> Result<(), BootError> {
    let keep_dumpable = env_switch(PARENT_DUMPABLE).map_err(|e| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        BootError::refused(e)
    })?;
    if std::env::var("RESTACT_ISOLATION").as_deref() != Ok("process") {
        return Ok(());
    }
    if keep_dumpable {
        #[cfg(target_os = "linux")]
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "warning: {PARENT_DUMPABLE} is set to a true value, so this process and its workers stay dumpable under RESTACT_ISOLATION=process; a worker that escapes its sandbox can read this process's environment and memory"
        );
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable) {
        let line = format!("could not mark the process non-dumpable under RESTACT_ISOLATION=process: {e}; set {PARENT_DUMPABLE}=1 to run dumpable");
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {line}");
        return Err(BootError::refused(line));
    }
    Ok(())
}

/// The worker-side hand-over of `RESTACT_PARENT_DUMPABLE`: the parent sets it on a worker only when it opted out.
pub(crate) const WORKER_DUMPABLE: &str = "RESTACT_WORKER_DUMPABLE";

/// A worker is non-dumpable before it reads its request, unless the parent handed over `WORKER_DUMPABLE=1`
/// (ADR-0178). Failure goes to stderr only: stdout carries just the response.
pub(crate) fn apply_worker_dumpable() -> Result<(), BootError> {
    if std::env::var(WORKER_DUMPABLE).as_deref() == Ok("1") {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Err(e) = rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable) {
        let line = format!("worker could not mark itself non-dumpable: {e}");
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {line}");
        return Err(BootError::refused(line));
    }
    Ok(())
}

/// Read a boolean switch env var: unset is false, a bad value is an `Err`.
pub(crate) fn env_switch(key: &str) -> Result<bool, String> {
    env_set(key)?.map_or(Ok(false), |v| parse_switch(key, &v))
}

/// restact#433: the minimum HS256 secret length in bytes (RFC 7518 section 3.2).
const HS256_MIN_SECRET_BYTES: usize = 32;

/// A well-known example value. It is public and passes the length floor, so a host or
/// `token mint` using it would sign with a secret anyone can read.
const DOCUMENTED_PLACEHOLDER_SECRET: &str = "replace-with-at-least-32-random-bytes";

/// restact#415: the shared-secret and trusted-header auth variables, checked as
/// one unit before any is used. A value that is set but unusable (non-Unicode, or
/// an empty/blank secret or identity header name) refuses boot, and so does a
/// roles/scopes/groups header without the identity header that gives it meaning.
/// Returns the HS256 secret.
pub(crate) fn check_auth_env() -> Result<Option<Vec<u8>>, String> {
    const SIBLINGS: [&str; 3] =
        ["RESTACT_TRUSTED_ROLES_HEADER", "RESTACT_TRUSTED_SCOPES_HEADER", "RESTACT_TRUSTED_GROUPS_HEADER"];
    let secret = env_set("RESTACT_JWT_SECRET")?;
    if secret.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err("RESTACT_JWT_SECRET is set but empty; unset it or give it a value".into());
    }
    if let Some(s) = secret.as_deref() {
        if s.len() < HS256_MIN_SECRET_BYTES {
            return Err(format!(
                "RESTACT_JWT_SECRET is too short: an HS256 secret must be at least {HS256_MIN_SECRET_BYTES} bytes (the hash output size); generate one with `openssl rand -base64 48`"
            ));
        }
    }
    if secret.as_deref().is_some_and(|s| s.trim() == DOCUMENTED_PLACEHOLDER_SECRET) {
        return Err("RESTACT_JWT_SECRET is a published example value, so anyone could sign tokens with it; generate one with `openssl rand -base64 48`".into());
    }
    let identity = env_set("RESTACT_TRUSTED_IDENTITY_HEADER")?;
    if identity.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err("RESTACT_TRUSTED_IDENTITY_HEADER is set but blank; unset it or name the header".into());
    }
    for k in SIBLINGS {
        if env_set(k)?.is_some() && identity.is_none() {
            return Err(format!(
                "{k} is set without RESTACT_TRUSTED_IDENTITY_HEADER, which gives it meaning; set both or neither"
            ));
        }
    }
    Ok(secret.map(String::into_bytes))
}

/// `RESTACT_JWT_MAX_TTL_SECS`, parsed once at boot, with or without a secret so a typo refuses
/// start before a secret is added. Not an authentication variable: it is absent from
/// [`AUTH_ENV`], so setting it alone never satisfies the unauthenticated-bind check.
pub(crate) fn check_jwt_max_ttl_env() -> Result<Option<u64>, String> {
    auth::parse_max_ttl(env_set(auth::MAX_TTL_VAR)?.as_deref())
}

/// Whether a JWKS URL is acceptable: `https://` always, or plaintext `http://`
/// only for explicit loopback (so the dev/test harness can serve JWKS locally
/// without TLS). A remote plaintext URL is refused — the JWKS is the trust root.
/// This checks the CONFIGURED url only — the first hop. It does not, and
/// cannot, re-check a URL the JWKS fetch is later redirected to; that is a
/// separate guard (`oidc.rs`'s agent pins `.redirects(0)` so no such second
/// hop exists to worry about — see its own doc comment).
///
/// Decided entirely by `url::Url::parse`. A hand-written string scan once did
/// this job and disagreed with `url::Url::parse` on what a URL's *authority* is
/// whenever the input carried a `#` fragment, a `?` query, or a literal `\`
/// before an `@`-delimited tail, so `http://evil.invalid#@127.0.0.1/` passed as
/// loopback-secure while the client dialed `evil.invalid` in the clear (a JWKS
/// MITM). Using the real parser closes that class for the first hop.
///
/// **Why the client dials a canonical string.** ureq 3 dials `http::Uri`'s
/// host, a different parser from `url::Url` with its own authority-splitting and
/// host-normalisation rules (`http://127.1/` and `http://0x7f.1/` are loopback
/// to `url` but unresolved names to `Uri`). So [`secure_jwks_url`] parses the
/// configured value ONCE with `url::Url` at boot, runs this check on that
/// value, and returns its `as_str()` serialization; that string is what the
/// provider dials and what error text is redacted against. The checked host and
/// the dialed host are then the same by construction, and anything `url` and
/// `Uri` would disagree on is already normalised away.
pub(crate) fn secure_jwks_url(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?; // unparseable → refused (fail-closed)
    let secure = match parsed.scheme() {
        "https" => true,
        "http" => parsed.host().is_some_and(|h| host_is_loopback(&h)),
        _ => false, // any other scheme (or none) → refused
    };
    secure.then(|| parsed.as_str().to_string())
}

/// The platform the compile probe's enforcement checks apply to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    MacOs,
}

impl Platform {
    pub(crate) fn current() -> Self {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::MacOs
        }
    }
}

/// Which boot probe check failed (ADR-0164 D2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeCheck {
    NotEnforced,
    CouldNotCommit,
    Fingerprint,
    NoAnswer,
    BrokenProbe,
}

impl std::fmt::Display for ProbeCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ProbeCheck::NotEnforced => "not enforced",
            ProbeCheck::CouldNotCommit => "could not commit",
            ProbeCheck::Fingerprint => "fingerprint",
            ProbeCheck::NoAnswer => "no answer",
            ProbeCheck::BrokenProbe => "broken probe",
        })
    }
}

const ALLOW_UNENFORCED: &str = "RESTACT_COMPILE_ALLOW_UNENFORCED";

/// What boot does with the two probe answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProbeDecision {
    /// Boot; `note` is one line for the boot log.
    Boot { note: Option<String> },
    /// Boot on the operator's override: `warning` goes out at error level, and `boot_line` is the
    /// parenthesis of the boot line's memory figure.
    BootUnenforced { check: ProbeCheck, warning: String, boot_line: String },
    /// Refuse to start; `text` is the fatal refusal.
    Refuse { check: ProbeCheck, text: String },
}

/// Decide the boot from the loose and tight probe children (ADR-0164 D2). Pure: the caller runs the
/// probes. The override covers only what a probe proved (*not enforced*, *could not commit*), never a broken probe.
pub(crate) fn decide_compile_probe(
    loose: Result<crate::compile_child::ProbeReport, crate::compile_child::ProbeError>,
    tight: Result<crate::compile_child::ProbeReport, crate::compile_child::ProbeError>,
    allow_unenforced: bool,
    platform: Platform,
    parent: &restact_cwasm::Fingerprint,
) -> ProbeDecision {
    let no_cover =
        if allow_unenforced { format!("; {ALLOW_UNENFORCED} does not cover this check") } else { String::new() };
    let refuse = |check: ProbeCheck, why: String| ProbeDecision::Refuse {
        text: format!("compile child probe failed ({check}): {why}{no_cover}"),
        check,
    };
    let (loose, tight) = match (loose, tight) {
        (Ok(l), Ok(t)) => (l, t),
        (Err(crate::compile_child::ProbeError::NoAnswer(e)), _)
        | (_, Err(crate::compile_child::ProbeError::NoAnswer(e))) => {
            return refuse(
                ProbeCheck::NoAnswer,
                format!("a probe child gave no answer ({e}); this binary cannot be re-executed as the compile child"),
            );
        }
    };
    if loose.fingerprint.as_ref() != Some(parent) {
        return refuse(
            ProbeCheck::Fingerprint,
            "the compile child's engine does not match this host's, so no artifact it makes would open".to_string(),
        );
    }
    if platform == Platform::MacOs {
        return ProbeDecision::Boot {
            note: Some("compile memory ceiling is not enforced on this platform".to_string()),
        };
    }
    if let Some(cause) =
        loose.unproven_cause().map(|c| ("loose", c)).or_else(|| tight.unproven_cause().map(|c| ("tight", c)))
    {
        return refuse(
            ProbeCheck::BrokenProbe,
            format!(
                "the {} probe proves nothing about the ceiling: {}; if that is not a fault of this platform, this build's probe is broken (loose: {}; tight: {})",
                cause.0,
                cause.1,
                loose.growth_summary(),
                tight.growth_summary()
            ),
        );
    }
    let failed = if !(loose.reserve_ok && loose.main_thread_ok && loose.second_thread_ok) {
        Some((
            ProbeCheck::CouldNotCommit,
            "the compile child could not commit 512 MiB beyond its baseline; check the overcommit settings and memory pressure",
        ))
    } else if tight.reserve_ok || tight.main_thread_ok || tight.second_thread_ok {
        Some((ProbeCheck::NotEnforced, "this kernel does not apply RLIMIT_DATA to the compile child's allocations"))
    } else {
        None
    };
    match failed {
        None => ProbeDecision::Boot {
            note: allow_unenforced.then(|| format!("{ALLOW_UNENFORCED} is set but unused: the compile memory ceiling is enforced")),
        },
        Some((check, why)) if allow_unenforced => ProbeDecision::BootUnenforced {
            warning: format!(
                "compile memory ceiling NOT ENFORCED ({check}): {why}; booting because {ALLOW_UNENFORCED} is set; one compile can use all of this host's memory"
            ),
            boot_line: format!("NOT ENFORCED: {check}; override set"),
            check,
        },
        Some((check, why)) => ProbeDecision::Refuse {
            text: format!(
                "compile memory ceiling check failed ({check}): {why}; set {ALLOW_UNENFORCED}=1 to boot anyway, at the cost that one compile can then use all of this host's memory"
            ),
            check,
        },
    }
}

type ProbeResult = Result<crate::compile_child::ProbeReport, crate::compile_child::ProbeError>;

/// Debug builds only: `RESTACT_TEST_COMPILE_PROBE_FAIL` bends the probe answers, so a black-box suite can reach
/// each refusal on a machine whose ceiling works. Absent from a release build.
#[cfg(debug_assertions)]
pub(crate) fn bend_probes(loose: ProbeResult, tight: ProbeResult) -> (ProbeResult, ProbeResult) {
    let Ok(which) = std::env::var("RESTACT_TEST_COMPILE_PROBE_FAIL") else { return (loose, tight) };
    let (mut loose, mut tight) = (loose, tight);
    match which.as_str() {
        "not-enforced" => {
            if let Ok(t) = tight.as_mut() {
                t.reserve_ok = true;
                t.main_thread_ok = true;
                t.second_thread_ok = true;
                t.reserve_growth_kib = crate::compile_child::PROBE_PROVEN_KIB;
                t.main_thread_growth_kib = crate::compile_child::PROBE_PROVEN_KIB;
                t.second_thread_growth_kib = crate::compile_child::PROBE_PROVEN_KIB;
            }
        }
        "broken-probe" => {
            if let Ok(t) = tight.as_mut() {
                t.reserve_ok = true;
                t.reserve_growth_kib = 0;
            }
        }
        "could-not-commit" => {
            if let Ok(l) = loose.as_mut() {
                l.reserve_ok = false;
            }
        }
        "fingerprint" => {
            if let Ok(l) = loose.as_mut() {
                l.fingerprint = Some(restact_cwasm::Fingerprint::from_bytes([0xAA; 32]));
            }
        }
        "no-answer" => loose = Err(crate::compile_child::ProbeError::NoAnswer("injected".to_string())),
        _ => {}
    }
    (loose, tight)
}

#[cfg(not(debug_assertions))]
pub(crate) fn bend_probes(loose: ProbeResult, tight: ProbeResult) -> (ProbeResult, ProbeResult) {
    (loose, tight)
}

/// What boot does with the confinement mode and the kernel's answer (ADR-0177).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfinementDecision {
    /// `off`: workers run unconfined, by the operator's choice.
    Off,
    /// `best-effort` on a kernel without Landlock: boot with this warning.
    Unconfined { warning: String },
    /// Boot, confining each worker with this ABI.
    Enforce { abi: u32 },
    /// Refuse to start with this text.
    Refuse { text: String },
}

/// Pure: the mode and the probed ABI decide. `required` on a kernel without Landlock fails closed.
pub(crate) fn decide_confinement(mode: confine::ConfinementMode, abi: Option<u32>) -> ConfinementDecision {
    use confine::{ConfinementMode, VARIABLE};
    let why = if cfg!(target_os = "linux") {
        "this kernel offers no Landlock (it is disabled, not built in, or blocked by a seccomp profile)"
    } else {
        "Landlock is available on Linux only"
    };
    match (mode, abi) {
        (ConfinementMode::Off, _) => ConfinementDecision::Off,
        (_, Some(abi)) => ConfinementDecision::Enforce { abi },
        (ConfinementMode::BestEffort, None) => ConfinementDecision::Unconfined {
            warning: format!("warning: worker confinement unavailable: {why}; {VARIABLE}=best-effort runs the workers unconfined"),
        },
        (ConfinementMode::Required, None) => ConfinementDecision::Refuse {
            text: format!("worker confinement unavailable: {why}; {VARIABLE}=required refuses to start without it; set {VARIABLE}=best-effort or off to run the workers unconfined"),
        },
    }
}

/// The kernel's Landlock ABI. In a debug build `RESTACT_TEST_CONFINEMENT_UNAVAILABLE=1` reports it absent (see
/// [`confine::test_seam`]), so a black-box suite can reach the refusal on a kernel that has it.
fn probe_landlock() -> Option<u32> {
    if confine::test_seam() == Some(confine::TestSeam::KernelAbsent) {
        return None;
    }
    confine::kernel_abi()
}

/// The directory a filesystem-store worker may read and write: the store's own subdirectory, so the host's files
/// beside it (the identity key, the data-directory lock, snapshots) lie outside every grant.
fn worker_fs_store_root(data_dir: &std::path::Path) -> std::path::PathBuf {
    crate::store::fs_store_root(data_dir)
}

/// Secret-bearing paths under the data directory that no worker may read from disk: the host identity key and its
/// id, whether or not they exist yet. The parent hands the key to a worker in memory; what must hold is that an
/// escaped worker cannot read these files. They sit beside the store subdirectory, outside the grant; boot refuses
/// if they ever lie beneath one.
fn worker_withheld_store_paths(data_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    vec![data_dir.join("identity.key"), data_dir.join("identity.key-id")]
}

fn absolute(p: &str) -> std::io::Result<std::path::PathBuf> {
    std::path::absolute(p)
}

/// The secret files the operator pointed the host at: the secrets backend's file and token, and an explicit
/// compile-cache key. The cache root itself is withheld through `PlanInputs::compile_cache_root`, which covers the
/// default key inside it.
fn operator_secret_paths() -> std::io::Result<Vec<std::path::PathBuf>> {
    let mut out = Vec::new();
    if let Some(p) = env_opt("RESTACT_SECRETS_TOKEN_FILE") {
        out.push(absolute(&p)?);
    }
    if let Some(u) = env_opt("RESTACT_SECRETS_URL") {
        if let Some(rest) = u.strip_prefix("file://").or_else(|| u.strip_prefix("file:")) {
            out.push(absolute(rest)?);
        }
    }
    if let Some(p) = env_opt("RESTACT_COMPILE_CACHE_KEY_FILE") {
        out.push(absolute(&p)?);
    }
    Ok(out)
}

/// The port and the read paths a PostgreSQL worker needs, from the URL and the libpq-style variables.
#[cfg(feature = "postgres")]
fn pg_confine_inputs(url: &str) -> Result<confine::StoreInputs, String> {
    use std::str::FromStr;
    let opts = sqlx::postgres::PgConnectOptions::from_str(url)
        .map_err(|_| "RESTACT_DATABASE_URL is not a valid PostgreSQL URL".to_string())?;
    let extra_read = pg_extra_read(url, opts.get_socket().map(|s| s.as_path()), pg_raw_env, passwd_home);
    Ok(confine::StoreInputs::Pg { port: opts.get_port(), extra_read })
}

/// What sqlx reads at connect time: the socket the URL names, the URL's TLS file parameters and the libpq
/// variables. TLS verifies against bundled roots, so there is no system trust store to list.
///
/// sqlx looks a password up in `~/.pgpass` (the home directory as `std::env::home_dir` finds it) only when neither
/// the URL nor `PGPASSWORD` carries one, and in `$PGPASSFILE` when that is non-empty. The default file is granted
/// only when neither is set. A non-empty `PGPASSFILE` is the only password file a worker reads: sqlx falling
/// back to `~/.pgpass` when it holds no matching entry is denied, so the file `PGPASSFILE` names must hold the
/// entry, and a worker is never granted every database's passwords.
/// `env` and `home` are the variable and home directory lookups, injected for tests.
#[cfg_attr(not(any(test, feature = "postgres")), allow(dead_code))]
pub(crate) fn pg_extra_read(
    url: &str,
    socket: Option<&std::path::Path>,
    env: impl Fn(&str) -> Option<String>,
    home: impl Fn() -> Option<std::path::PathBuf>,
) -> Vec<std::path::PathBuf> {
    let mut extra_read: Vec<std::path::PathBuf> = Vec::new();
    if let Some(sock) = socket {
        extra_read.push(sock.to_path_buf());
    }
    if let Ok(u) = url::Url::parse(url) {
        const KEYS: [&str; 7] = ["sslrootcert", "ssl-root-cert", "ssl-ca", "sslcert", "ssl-cert", "sslkey", "ssl-key"];
        for (k, v) in u.query_pairs() {
            if KEYS.contains(&k.as_ref()) && !v.is_empty() {
                extra_read.push(v.as_ref().into());
            }
        }
    }
    for var in ["PGSSLROOTCERT", "PGSSLCERT", "PGSSLKEY", "PGPASSFILE"] {
        if let Some(v) = env(var).filter(|v| !v.is_empty()) {
            extra_read.push(v.into());
        }
    }
    extra_read.extend(pg_default_passfile(url, &env, &home));
    extra_read.into_iter().map(|p| std::path::absolute(&p).unwrap_or(p)).collect()
}

/// A libpq variable as sqlx reads it (`var(..).ok()`): an empty value is `Some("")`, unlike `env_opt`.
#[cfg(feature = "postgres")]
fn pg_raw_env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// The home directory sqlx resolves `~/.pgpass` against: the same call, so the two cannot differ. `HOME` when it
/// is set and non-empty, else the passwd entry, so a service started without `HOME` still has one.
pub(crate) fn passwd_home() -> Option<std::path::PathBuf> {
    std::env::home_dir()
}

/// The default password file sqlx reads, `~/.pgpass`, when it applies: neither the URL, `PGPASSWORD` nor
/// `PGPASSFILE` carries a password source. The one resolver for both the worker's grant and the `PGPASSFILE` a
/// worker is handed, since a worker holds no `HOME` and so could not find the file itself. Presence is sqlx's:
/// an empty `PGPASSWORD` or an empty `password` parameter counts as a password, while an empty `PGPASSFILE`
/// names no file and sqlx moves on to the default one. `env` is the raw variable lookup (an empty value is
/// `Some("")`), `home` the home directory lookup.
pub(crate) fn pg_default_passfile(
    url: &str,
    env: &impl Fn(&str) -> Option<String>,
    home: &impl Fn() -> Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    let url_password =
        url::Url::parse(url).is_ok_and(|u| u.password().is_some() || u.query_pairs().any(|(k, _)| k == "password"));
    if env("PGPASSFILE").is_some_and(|f| !f.is_empty()) || env("PGPASSWORD").is_some() || url_password {
        return None;
    }
    let path = home()?.join(".pgpass");
    Some(std::path::absolute(&path).unwrap_or(path))
}

/// The inputs the plan is built from: the store's reach and every path no grant may cover.
pub(crate) fn worker_plan_inputs(
    abi: Option<u32>,
    data_dir: Option<&str>,
    pg_url: Option<&str>,
    compile_cache_root: Option<std::path::PathBuf>,
) -> Result<confine::PlanInputs, String> {
    let mut withheld =
        operator_secret_paths().map_err(|e| format!("worker confinement: cannot resolve a secret path: {e}"))?;
    let store = match (pg_url, data_dir) {
        #[cfg(feature = "postgres")]
        (Some(url), _) => pg_confine_inputs(url)?,
        (_, Some(dir)) => {
            let dir = absolute(dir).map_err(|e| format!("worker confinement: cannot resolve RESTACT_DATA_DIR: {e}"))?;
            withheld.extend(worker_withheld_store_paths(&dir));
            confine::StoreInputs::Fs { root: worker_fs_store_root(&dir) }
        }
        _ => confine::StoreInputs::Mem,
    };
    // `CompileCacheConfig::resolve` keeps a relative RESTACT_COMPILE_CACHE_DIR as written, and the plan needs absolute paths.
    let compile_cache_root = compile_cache_root
        .map(|r| {
            std::path::absolute(&r)
                .map_err(|e| format!("worker confinement: cannot resolve RESTACT_COMPILE_CACHE_DIR: {e}"))
        })
        .transpose()?;
    Ok(confine::PlanInputs { abi: abi.unwrap_or(1), store, compile_cache_root, withheld })
}

/// Under process isolation, decide whether the workers will be confined.
/// Builds the plan from the real configuration, refuses when a secret lies beneath a grant, probes the kernel and
/// applies the mode. Returns the plan the workers will apply
/// when the kernel offers Landlock; [`confirm_worker_confinement`] then proves it applies. The parent never
/// restricts itself; each worker does, in its own process.
pub(crate) fn plan_worker_confinement(
    mode: confine::ConfinementMode,
    data_dir: Option<&str>,
    pg_url: Option<&str>,
    compile_cache_root: Option<std::path::PathBuf>,
) -> Result<Option<confine::ConfinePlan>, BootError> {
    const TARGET: &str = telemetry::facade::TARGET_BOOT;
    let refuse = |text: String| {
        tracing::error!(target: TARGET, "fatal: {text}");
        BootError::refused(text)
    };
    if mode == confine::ConfinementMode::Off {
        tracing::warn!(
            target: TARGET,
            "warning: worker confinement: off ({}=off); an escaped worker keeps this server's file and network reach",
            confine::VARIABLE
        );
        return Ok(None);
    }
    let abi = probe_landlock();
    // D5 runs whether or not the kernel can enforce, so a secret placed under a grant is refused on every host.
    let plan = worker_plan_inputs(abi, data_dir, pg_url, compile_cache_root).map_err(refuse)?;
    let plan = confine::ConfinePlan::for_worker(&plan).map_err(|e| refuse(format!("worker confinement: {e}")))?;
    match decide_confinement(mode, abi) {
        ConfinementDecision::Off => Ok(None),
        ConfinementDecision::Refuse { text } => Err(refuse(text)),
        ConfinementDecision::Unconfined { warning } => {
            tracing::warn!(target: TARGET, "{warning}");
            Ok(None)
        }
        ConfinementDecision::Enforce { .. } => Ok(Some(plan)),
    }
}

/// What boot does with the result of applying the real plan in a child (I5). Pure so the modes are pinned without a
/// kernel: a plan that does not apply is the same fail-closed refusal as a kernel without Landlock under `required`,
/// and the same warning with unconfined workers under `best-effort`.
pub(crate) fn decide_after_probe(
    mode: confine::ConfinementMode,
    abi: u32,
    probed: Result<(), String>,
) -> ConfinementDecision {
    use confine::{ConfinementMode, VARIABLE};
    match (mode, probed) {
        (ConfinementMode::Off, _) => ConfinementDecision::Off,
        (_, Ok(())) => ConfinementDecision::Enforce { abi },
        (ConfinementMode::BestEffort, Err(why)) => ConfinementDecision::Unconfined {
            warning: format!("warning: worker confinement unavailable: {why}; {VARIABLE}=best-effort runs the workers unconfined"),
        },
        (ConfinementMode::Required, Err(why)) => ConfinementDecision::Refuse {
            text: format!("worker confinement unavailable: {why}; {VARIABLE}=required refuses to start without it; set {VARIABLE}=best-effort or off to run the workers unconfined"),
        },
    }
}

/// The program a worker, the confinement probe and the default compile child run: this one. On Linux it is the running image, not the file it was
/// started from, so an upgrade that replaces or removes that file never puts another build under a serving host.
pub(crate) fn running_exe() -> std::io::Result<std::path::PathBuf> {
    if cfg!(target_os = "linux") {
        Ok("/proc/self/exe".into())
    } else {
        std::env::current_exe()
    }
}

/// Prove the plan applies on this kernel by applying it in a child of this binary, which must report it fully
/// enforced with `no_new_privs` (a kernel can report Landlock and still refuse the ruleset). Returns the plan the
/// workers apply, or `None` when `best-effort` found it does not apply. Says what is on in the boot line.
pub(crate) fn confirm_worker_confinement(
    mode: confine::ConfinementMode,
    plan: Option<confine::ConfinePlan>,
) -> Result<Option<confine::ConfinePlan>, BootError> {
    const TARGET: &str = telemetry::facade::TARGET_BOOT;
    let Some(mut plan) = plan else { return Ok(None) };
    let probe = |plan: &confine::ConfinePlan| {
        running_exe()
            .map_err(|e| format!("cannot find this binary to run the boot probe: {e}"))
            .and_then(|exe| confine::probe_apply(&exe, plan))
    };
    let mut probed = probe(&plan);
    // The socket filter is the one part of the plan `best-effort` may drop on its own: Landlock keeps confining the
    // filesystem and TCP, and the warning says what stays open.
    if let (Err(why), confine::ConfinementMode::BestEffort, Some(_)) = (&probed, mode, plan.socket_filter) {
        let bare = plan.without_socket_filter();
        if probe(&bare).is_ok() {
            tracing::warn!(
                target: TARGET,
                "warning: worker confinement: the seccomp socket filter is unavailable ({why}); {}=best-effort runs the workers with Landlock and no socket filter, so a worker can still open UDP, MPTCP and SCTP sockets, start a process and run a program from memory",
                confine::VARIABLE
            );
            plan = bare;
            probed = Ok(());
        }
    }
    match decide_after_probe(mode, plan.abi, probed) {
        ConfinementDecision::Off => Ok(None),
        ConfinementDecision::Refuse { text } => {
            tracing::error!(target: TARGET, "fatal: {text}");
            Err(BootError::refused(text))
        }
        ConfinementDecision::Unconfined { warning } => {
            tracing::warn!(target: TARGET, "{warning}");
            Ok(None)
        }
        ConfinementDecision::Enforce { .. } => {
            tracing::info!(target: TARGET, "worker confinement: {} ({}={})", plan.describe(), confine::VARIABLE, mode.name());
            for line in plan.explain() {
                tracing::debug!(target: TARGET, "worker confinement grant: {line}");
            }
            Ok(Some(plan))
        }
    }
}

#[cfg(test)]
pub(crate) fn jwks_url_is_secure(url: &str) -> bool {
    secure_jwks_url(url).is_some()
}

/// The definition of "loopback" [`jwks_url_is_secure`] uses, factored out so
/// the ADR-0100 hardening OpenBao plaintext-to-non-loopback WARN
/// (`secrets.rs`'s `open_openbao_backend`, ADR-0100 D2) shares the
/// SAME `url::Url`-parsed definition rather than a second hand-rolled scan —
/// exactly the class of bug (a naive `/`-splitting check reading a smuggled
/// `#@127.0.0.1` fragment as the host) `jwks_url_is_secure`'s own doc comment
/// documents for the JWKS case. `url` already normalizes a domain host to
/// lowercase ASCII, so the literal comparison below is case-insensitive by
/// construction; a trailing-dot FQDN (`localhost.`) is a DIFFERENT domain
/// string and is refused here, not inferred as an alias via DNS.
pub(crate) fn host_is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => *d == "localhost",
        url::Host::Ipv4(addr) => addr.is_loopback(),
        url::Host::Ipv6(addr) => addr.is_loopback(),
    }
}

/// The executor `restactd audit ancestry` reads through (ADR-0124): the store opened as a worker
/// opens it, but with the in-process coordinator whatever isolation the environment names (so no
/// `locks/` directory is created), an in-memory page-token key (the audit mints and checks no page
/// token, so it never reads `page-token.key` or the `host_keys` row), no store directory
/// created and an interrupted wipe left as it is. The caller has already checked a filesystem root.
pub(crate) fn build_audit_executor() -> anyhow::Result<WasmtimeExecutor> {
    let key = page_token::ephemeral_key()?;
    // The audit invokes no verb, so it needs no identity key.
    let identity = crate::identity::IdentityConfig { key: None, disclose_real: false, claims: Vec::new() };
    let quotas = Arc::new(Quotas::for_worker(None));
    #[cfg(feature = "postgres")]
    if let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) {
        let pg::PgWorkerBackends { store, .. } = pg::connect_audit(&url)?;
        let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone())?);
        return WasmtimeExecutor::with_backends_and_cache(
            store,
            coordinator,
            quotas,
            wasm_exec::StoreRole::Worker,
            None,
            key,
            identity,
            wasi_limits::WasiLimits::default(),
            wasm_exec::component_charge::default_bound(),
        );
    }
    let dir = std::env::var("RESTACT_DATA_DIR")
        .map_err(|_| anyhow::anyhow!("the audit requires RESTACT_DATA_DIR or RESTACT_DATABASE_URL"))?;
    let root = crate::store::fs_store_root(std::path::Path::new(&dir));
    let store: Arc<dyn Store> = Arc::new(FsStore::open_for_inspection(root)?);
    let coordinator: Arc<dyn Coordinator> = Arc::new(InProcessCoordinator::new(store.clone())?);
    WasmtimeExecutor::with_backends_and_cache(
        store,
        coordinator,
        quotas,
        wasm_exec::StoreRole::Worker,
        None,
        key,
        identity,
        wasi_limits::WasiLimits::default(),
        wasm_exec::component_charge::default_bound(),
    )
}

/// The auth switches the audit computes from its own environment, through the server's own
/// parsing (ADR-0124 D1: a command may read the variables the server reads). `Err` is what the
/// server would refuse to boot on.
pub(crate) fn audit_guard_env() -> Result<(bool, ancestry_guard::AncestryGuard, policy::ObjectBinding), String> {
    let secret = check_auth_env()?;
    let oidc = build_oidc_config()?;
    let trusted = env_opt("RESTACT_TRUSTED_IDENTITY_HEADER").is_some();
    let auth = policy::auth_configured(secret.is_some(), oidc.is_some(), trusted);
    let raw_binding = env_opt("RESTACT_OBJECT_BINDING");
    if let Some(msg) = policy::removed_binding_value(raw_binding.as_deref()) {
        return Err(msg.to_string());
    }
    let (binding, _) = policy::resolve_object_binding(raw_binding.as_deref(), auth);
    let guard = ancestry_guard::AncestryGuard::from_config(auth, binding.is_coupled());
    Ok((auth, guard, binding))
}

/// `RESTACT_BIND`, or its loopback default. The server binds it and `restactd healthcheck` probes
/// it, so both read the one definition.
pub(crate) fn bind_setting() -> String {
    std::env::var("RESTACT_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string())
}

#[cfg(test)]
mod bind_address_tests {
    use super::single_bind_address;
    use std::net::SocketAddr;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn no_address_is_an_error() {
        let e = single_bind_address("nowhere.invalid:80", &[]).unwrap_err();
        assert!(e.contains("RESTACT_BIND") && e.contains("nowhere.invalid:80"), "{e}");
    }

    #[test]
    fn one_address_is_bound() {
        assert_eq!(single_bind_address("localhost:80", &[a("127.0.0.1:80")]).unwrap(), a("127.0.0.1:80"));
    }

    #[test]
    fn two_addresses_are_refused_naming_both_and_asking_for_a_literal() {
        let e = single_bind_address("localhost:80", &[a("127.0.0.1:80"), a("[::1]:80")]).unwrap_err();
        assert!(e.contains("RESTACT_BIND=localhost:80") && e.contains("2 addresses"), "{e}");
        assert!(e.contains("127.0.0.1:80") && e.contains("[::1]:80"), "{e}");
        assert!(e.contains("IP literal"), "{e}");
    }
}

#[cfg(test)]
mod trusted_boot_line_tests {
    use super::author_boot_line;
    use crate::policy::{parse_author_list, TrustedAuthors};
    use crate::registry::{Binding, CodeWriter, VerbInfo};

    /// A verb of `owner`'s, written by them, that holds `object`.
    fn verb(route: &str, name: &str, owner: &str) -> VerbInfo {
        VerbInfo {
            route: route.to_string(),
            name: name.to_string(),
            kind: crate::wasm_exec::VerbKind::Action,
            binding: Binding::Collection,
            imports: vec![],
            allowed_calls: vec![],
            action_calls: vec![],
            limits: crate::wasm_exec::Limits::default(),
            source_media_type: "application/wasm".to_string(),
            code_sha256: String::new(),
            granted_compose: false,
            granted_data: true,
            granted_event: false,
            granted_llm: false,
            http: None,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            data_properties: vec![],
            runs_as_owner: false,
            invoker_grant: false,
            elevated: None,
            policy: crate::policy::Policy::owner_only(owner),
            owner_authored: true,
            paused: false,
            code_writer: CodeWriter::OwnerFull,
            anonymous_code: false,
            native: false,
        }
    }

    fn list(value: &str) -> TrustedAuthors {
        parse_author_list(Some(value.as_ref()), true).expect("a list a server accepts").expect("set")
    }

    #[test]
    fn trusted_boot_line_counts_and_names_the_refused_verbs() {
        let mut computes = verb("b:sum", "sum", "bob");
        computes.granted_data = false;
        let verbs = [verb("a:run", "run", "alice"), verb("b:run", "run", "bob"), computes];
        let (line, routes) = author_boot_line(Some(&list("sub:alice,seeded")), true, &verbs).expect("a line");
        assert_eq!(line, "trusted authors: sub:alice, seeded; 1 stored verbs run only for their own authors");
        assert_eq!(routes, ["b:run"]);
    }

    #[test]
    fn trusted_boot_line_names_at_most_twenty_routes() {
        let verbs: Vec<VerbInfo> = (0..25).map(|i| verb(&format!("v{i}:run"), "run", "bob")).collect();
        let (line, routes) = author_boot_line(Some(&list("none")), true, &verbs).expect("a line");
        assert_eq!(line, "trusted authors: none; 25 stored verbs run only for their own authors");
        assert_eq!(routes.len(), 20);
    }

    #[test]
    fn trusted_boot_line_leaves_out_a_hook_name() {
        let verbs = [verb("b:onCreate", "onCreate", "bob")];
        let (line, routes) = author_boot_line(Some(&list("none")), true, &verbs).expect("a line");
        assert_eq!(line, "trusted authors: none; 0 stored verbs run only for their own authors");
        assert!(routes.is_empty(), "{routes:?}");
    }

    #[test]
    fn trusted_boot_line_says_that_unset_trusts_everyone() {
        let (line, routes) = author_boot_line(None, true, &[]).expect("a line");
        assert_eq!(line, "trusted authors: everyone (RESTACT_TRUSTED_AUTHORS unset)");
        assert!(routes.is_empty());
        assert_eq!(author_boot_line(None, false, &[]), None, "without authentication there is nothing to say");
    }
}
