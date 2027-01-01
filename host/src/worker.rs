//! The RESTACT_WORKER subprocess side of process isolation.

use crate::site_checks::registry::SiteRegistry;
use crate::*;

/// Where the parent's store is, as handed over to the worker.
enum WorkerStore {
    #[cfg(feature = "postgres")]
    Postgres(String),
    Fs(String),
}

/// A worker handed no usable store location is a broken spawn and gives no reply, so this is checked apart from
/// opening the store, whose failures are answered unless the write locks cannot be set up.
fn worker_store_location() -> anyhow::Result<WorkerStore> {
    #[cfg(feature = "postgres")]
    if let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) {
        pg::check_url(&url)?;
        return Ok(WorkerStore::Postgres(url));
    }
    std::env::var("RESTACT_DATA_DIR")
        .map(WorkerStore::Fs)
        .map_err(|_| anyhow::anyhow!("worker requires RESTACT_DATA_DIR or RESTACT_DATABASE_URL"))
}

/// Build the executor a worker subprocess runs the verb tree on, over the SAME durable
/// backend the parent uses (ADR-0019 / ADR-0050 Phase 8). When `RESTACT_DATABASE_URL`
/// is set and this binary was built with the `postgres` feature, the worker shares the
/// parent's PostgreSQL database (a small migration-skipping pool — the parent already
/// migrated; no prune loop / event transport, since the parent owns those); otherwise
/// it opens an `FsStore` over `RESTACT_DATA_DIR`. The worker's quota ledger is always
/// the ephemeral default — `RESTACT_QUOTA_*` is stripped by the parent, which owns the
/// real ledger and debits the fuel the worker reports.
///
/// **The worker's coordinator is not the default one** (ADR-0072). `WasmtimeExecutor::new`
/// builds its own `InProcessCoordinator`, whose lock stripes are process-local — so a
/// worker built that way serializes its object writes against nothing, which is exactly
/// the defect this fix closes. It goes through `select_fs_coordinator` instead, the same
/// predicate the parent uses, so parent and workers contend on ONE set of locks. Note the
/// worker cannot see `RESTACT_ISOLATION` (`process_exec.rs` removes it before spawning),
/// which is why that predicate also keys on `RESTACT_WORKER`.
fn build_worker_executor(
    location: WorkerStore,
    hook_allowance: Option<Vec<quota::HookAllowance>>,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    wasi_limits: wasi_limits::WasiLimits,
    identity: crate::identity::IdentityConfig,
    loaded_bound: u64,
) -> anyhow::Result<WasmtimeExecutor> {
    let mut exec =
        open_worker_executor(location, hook_allowance, object_cap, storage_cap, wasi_limits, identity, loaded_bound)?;
    // A worker holds no cache key and compiles nothing; without a channel its loads answer `internal` (ADR-0180 D5).
    exec.require_artifact_channel();
    exec.install_publish_default(crate::policy::PublishList::default_from_env().map_err(anyhow::Error::msg)?);
    Ok(exec)
}

fn open_worker_executor(
    location: WorkerStore,
    hook_allowance: Option<Vec<quota::HookAllowance>>,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    wasi_limits: wasi_limits::WasiLimits,
    identity: crate::identity::IdentityConfig,
    loaded_bound: u64,
) -> anyhow::Result<WasmtimeExecutor> {
    tracing::debug!(target: crate::telemetry::facade::TARGET_BOOT, "loaded components: up to {loaded_bound} bytes per process");
    let store_open = phase_timing::worker("store_open");
    #[cfg_attr(not(feature = "postgres"), allow(clippy::infallible_destructuring_match))]
    let dir = match location {
        #[cfg(feature = "postgres")]
        WorkerStore::Postgres(url) => {
            let pg::PgWorkerBackends { store, coordinator } = pg::connect_worker(&url, object_cap, storage_cap)?;
            let quotas = Arc::new(Quotas::for_worker(hook_allowance));
            // ADR-0071 A4: a worker only LOADS the server's page-token key; it never creates one.
            let key = page_token::worker_key(store.as_ref())?;
            drop(store_open);
            return WasmtimeExecutor::with_backends_and_cache(
                store,
                coordinator,
                quotas,
                wasm_exec::StoreRole::IsolationWorker,
                None,
                key,
                identity,
                wasi_limits,
                loaded_bound,
            );
        }
        WorkerStore::Fs(dir) => dir,
    };
    let store: Arc<dyn Store> = Arc::new(FsStore::open_for_worker(
        crate::store::fs_store_root(std::path::Path::new(&dir)),
        object_cap,
        storage_cap,
    )?);
    let coordinator = select_fs_coordinator(
        Some(dir.as_str()),
        env_wants_cross_process_locks(Some(dir.as_str())),
        true,
        store.clone(),
    )?;
    let quotas = Arc::new(Quotas::for_worker(hook_allowance));
    let key = page_token::worker_key(store.as_ref())?;
    drop(store_open);
    WasmtimeExecutor::with_backends_and_cache(
        store,
        coordinator,
        quotas,
        wasm_exec::StoreRole::IsolationWorker,
        None,
        key,
        identity,
        wasi_limits,
        loaded_bound,
    )
}

/// The kind the parent requires of the root verb. Text that is no kind refuses the request, so no verb runs unchecked.
fn required_from_wire(required: Option<&str>) -> Result<Option<VerbKind>, InvokeError> {
    let unread = || InvokeError::Internal("the request's required kind could not be read".to_string());
    required.map(|k| VerbKind::parse(k).ok_or_else(unread)).transpose()
}

/// Runs the invocation inside a request context and reports whether it marked its outcome unknown, so the
/// reply can tell the parent (ADR-0161 D21). `edge` is the parent's: what only its HTTP edge knows.
pub(crate) fn run_with_request_marks<R>(edge: request::EdgeMarks, f: impl FnOnce() -> R) -> (R, RequestMarks) {
    let mut ctx = request::RequestContext::new("", Vec::new());
    ctx.bare_read = edge.bare_read;
    ctx.operator_unchosen = edge.operator_unchosen;
    let ctx = Arc::new(ctx);
    let r = request::with_request(ctx.clone(), f);
    let marks = RequestMarks {
        unknown_outcome: ctx.unknown_outcome(),
        store_fault: ctx.store_fault(),
        property_refused: ctx.property_refused(),
        measured_caller_owned: ctx.measured_fuel.get().map(|m| m.caller_owned),
    };
    (r, marks)
}

/// [`run_with_request_marks`] reduced to the unknown-outcome flag, for the tests that pin only it.
#[cfg(test)]
pub(crate) fn run_in_request_context<R>(f: impl FnOnce() -> R) -> (R, bool) {
    let (r, marks) = run_with_request_marks(Default::default(), f);
    (r, marks.unknown_outcome)
}

/// What the host recorded on the request while the worker ran it.
pub(crate) struct RequestMarks {
    pub unknown_outcome: bool,
    /// The root route whose stored code the fence check refused, with the fault.
    pub store_fault: Option<(String, crate::registry::CodeFault)>,
    pub property_refused: bool,
    pub measured_caller_owned: Option<bool>,
}

/// The store fault a reply names, from typed, host-set state only: a restore that could not list the deployments,
/// else the fence check refusing the root frame's own route.
fn reply_store_fault(
    restore_fault: bool,
    mark: Option<(String, crate::registry::CodeFault)>,
    root: &str,
    refused: bool,
) -> Option<process_exec::StoreFaultKind> {
    if restore_fault {
        return Some(process_exec::StoreFaultKind::ListError);
    }
    mark.filter(|(route, _)| route == root && refused).map(|(_, f)| f.into())
}

/// The debug-only seam that makes a worker describe itself on stderr right after it applied (or skipped) its
/// confinement: `<path>[:<path>...]`, each path read and reported, `PARENT_ENVIRON` standing for
/// `/proc/<ppid>/environ`. A release build never reads it.
#[cfg(debug_assertions)]
pub(crate) const TEST_PROBE_VAR: &str = "RESTACT_TEST_WORKER_PROBE";

/// Why a worker will not run its request unconfined or orphaned. Every refusal is written to stderr (stdout carries
/// only the response) and ends the worker before it reads a verb or opens the store.
fn refuse_worker(msg: String) -> anyhow::Error {
    eprintln!("{msg}");
    anyhow::Error::from(crate::BootError::refused(msg))
}

/// How many threads this process has, from the kernel's task list.
#[cfg(target_os = "linux")]
fn thread_count() -> std::io::Result<usize> {
    Ok(std::fs::read_dir("/proc/self/task")?.count())
}

/// The first thing a worker does with its parsed request (ADR-0177, ADR-0125 D1), before any thread, runtime or
/// store exists:
///
/// 1. The process that spawned it must still be alive. `PR_SET_PDEATHSIG` was set at start; this closes
///    the window where the parent died before that, so no worker outlives the server and writes after a new server
///    took the directory. The signal follows the parent's *spawning thread*: the parent spawns from the thread that
///    serves the request and waits for the worker (kill, then reap, on every early exit), so a worker that ever
///    outlives that thread dies with it, which is what is wanted.
/// 2. It applies the plan the parent resolved. Under `Apply` a plan that cannot be applied is a refusal, never an
///    unconfined run: `best-effort` decides at boot, not per worker.
fn confine_worker(req: &process_exec::WireRequest) -> anyhow::Result<()> {
    use crate::confine::WireConfinement;
    #[cfg(target_os = "linux")]
    if !crate::confine::spawner_alive(req.parent_pid) {
        return Err(refuse_worker("worker: the server that spawned this worker has exited".to_string()));
    }
    match &req.confinement {
        WireConfinement::Undecided => {
            return Err(refuse_worker(format!(
                "worker: the request carries no confinement decision; {} must be handed over by the server",
                crate::confine::VARIABLE
            )));
        }
        WireConfinement::Skip => {}
        WireConfinement::Apply(plan) => {
            let fail = |why: String| {
                refuse_worker(format!("worker: refusing to serve unconfined ({}): {why}", crate::confine::VARIABLE))
            };
            // A sibling thread keeps no domain, so the plan is applied only while this is the one thread.
            #[cfg(target_os = "linux")]
            match thread_count() {
                Ok(1) => {}
                Ok(n) => {
                    return Err(fail(format!(
                        "{n} threads are running; the confinement applies only to a single-threaded process"
                    )))
                }
                Err(e) => return Err(fail(format!("cannot count the threads: {e}"))),
            }
            if crate::confine::test_seam() == Some(crate::confine::TestSeam::WorkerApply) {
                return Err(fail("the apply was made to fail (test seam)".to_string()));
            }
            plan.apply().map_err(fail)?;
        }
    }
    #[cfg(debug_assertions)]
    print_test_probe();
    Ok(())
}

/// The descriptor numbers this process holds, comma-separated, without the directory handle the listing itself opens.
#[cfg(debug_assertions)]
pub(crate) fn open_fds() -> String {
    let Ok(dir) = std::fs::read_dir("/proc/self/fd") else { return "?".into() };
    let mut fds: Vec<u32> = dir
        .filter_map(Result::ok)
        .filter(|e| !std::fs::read_link(e.path()).is_ok_and(|t| t.starts_with("/proc") && t.ends_with("fd")))
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .collect();
    fds.sort_unstable();
    fds.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// The debug-only line a child prints first (`<who> confinement probe: fds=...`) when [`TEST_PROBE_VAR`] is set, so a
/// test can see the descriptors it inherited.
#[cfg(debug_assertions)]
pub(crate) fn print_fds_probe(who: &str) {
    if std::env::var_os(TEST_PROBE_VAR).is_some() {
        eprintln!("{who} confinement probe: fds={}", open_fds());
    }
}

/// The debug-only self-description behind [`TEST_PROBE_VAR`]: one `worker confinement probe: ` line per fact.
#[cfg(debug_assertions)]
fn print_test_probe() {
    let Some(paths) = std::env::var_os(TEST_PROBE_VAR) else { return };
    const P: &str = "worker confinement probe:";
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status.lines().find_map(|l| l.strip_prefix(name)).map(|v| v.trim().to_string()).unwrap_or_else(|| "?".into())
    };
    eprintln!("{P} threads={}", field("Threads:"));
    eprintln!(
        "{P} oom_score_adj={}",
        std::fs::read_to_string("/proc/self/oom_score_adj")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".into())
    );
    eprintln!("{P} seccomp={}", field("Seccomp:"));
    eprintln!("{P} fds={}", open_fds());
    // Each attempt names something absent, so one the kernel lets through fails with ENOENT and this process goes on.
    // The new process fails at its working directory, before an exec whose own refusal would look the same. The failed
    // `exec` leaves SIGPIPE at its default, which only this debug probe does.
    #[cfg(target_os = "linux")]
    {
        use std::{io::ErrorKind, os::unix::process::CommandExt, process::Command};
        let class = |e: std::io::Error| match e.kind() {
            ErrorKind::NotFound => "allowed".to_string(),
            ErrorKind::PermissionDenied => "denied".to_string(),
            other => format!("{other:?}"),
        };
        let started = Command::new("/bin/true").current_dir("/nonexistent").status();
        eprintln!("{P} new_process={}", started.map_or_else(class, |_| "allowed".into()));
        eprintln!("{P} exec={}", class(Command::new("/nonexistent/program").exec()));
    }
    for path in paths.to_string_lossy().split(':').filter(|p| !p.is_empty()) {
        let target = if path == "PARENT_ENVIRON" {
            format!("/proc/{}/environ", crate::confine::parent_pid().unwrap_or(0))
        } else {
            path.to_string()
        };
        let allowed = std::fs::File::open(&target).and_then(|mut f| std::io::Read::read(&mut f, &mut [0u8; 1])).is_ok();
        eprintln!("{P} read {path}: {}", if allowed { "allowed" } else { "denied" });
    }
}

/// The reply of a worker whose own builder registers site checks: `500 internal`, with nothing run.
fn refuse_site_checks() -> anyhow::Result<()> {
    let why = "this server has site checks, which do not run in a worker process";
    tracing::error!(target: telemetry::facade::TARGET_WORKER, "{why}");
    let (status, code, detail) = invoke_error_parts(InvokeError::Internal(why.to_string()));
    let refusal = process_exec::WireResponse::refused(status.as_u16(), code, detail);
    send_reply(&serde_json::to_vec(&refusal)?)
}

/// The parent's site checks, when the first frame names any, and the request, wiped on drop as it carries keys.
pub(crate) type FirstFrame = (Option<Arc<SiteRegistry>>, zeroize::Zeroizing<Vec<u8>>);

/// The first frame: an ordinary request, or one with the site checks the parent holds.
pub(crate) fn read_first_frame(r: &mut impl std::io::Read) -> anyhow::Result<FirstFrame> {
    let frame = frames::read_frame(r, |ty| match ty {
        frames::FrameType::Request => process_exec::WORKER_REQUEST_CAP,
        frames::FrameType::CheckedRequest => frames::site::CHECKED_REQUEST_CAP,
        _ => 0,
    })
    .map_err(|e| anyhow::anyhow!("read worker request: {e}"))?;
    match frame.ty {
        frames::FrameType::Request => Ok((None, zeroize::Zeroizing::new(frame.payload))),
        frames::FrameType::CheckedRequest => {
            let (scopes, time_ms, request) = frames::site::decode_checked_request(frame.payload)
                .map_err(|e| anyhow::anyhow!("read worker request: {e}"))?;
            let request = zeroize::Zeroizing::new(request);
            let checks =
                SiteRegistry::remote(&scopes, time_ms).map_err(|e| anyhow::anyhow!("read worker request: {e}"))?;
            Ok((Some(checks), request))
        }
        _ => anyhow::bail!("read worker request: the first frame is not a request"),
    }
}

/// Writes the worker's one reply.
fn send_reply(json: &[u8]) -> anyhow::Result<()> {
    frames::write_reply(json).map_err(|e| anyhow::anyhow!("write worker reply: {e}"))
}

/// Worker process (ADR-0019): read one request frame from stdin, run it in this
/// process against the shared durable store, write the response as one reply frame
/// to stdout (stdout carries ONLY frames, and the one reply — all diagnostics go to stderr). `builder`
/// carries the embedder's native verbs so they resolve here as in the parent.
pub(crate) fn run_worker(builder: &HostBuilder) -> anyhow::Result<()> {
    let mut total = phase_timing::worker("total");
    let read_request = phase_timing::worker("read_request");
    // The OOM killer takes a worker first, as it does the compile child. Written before the process turns
    // non-dumpable, since a non-dumpable process cannot write its own `oom_score_adj` (ADR-0177 D7, ADR-0178).
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/oom_score_adj", b"1000");
    // Non-dumpable before anything is read, stdin included (ADR-0178).
    boot::apply_worker_dumpable()?;

    // The ancestor-creation guard's switch comes from the parent only; a worker without it is a
    // broken spawn and refuses to start (stderr only: stdout carries the response).
    let ancestry_guard = ancestry_guard::AncestryGuard::for_worker(
        std::env::var("RESTACT_ANCESTRY_GUARD").ok().as_deref(),
    )
    .map_err(|m| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
        anyhow::Error::from(crate::BootError::refused(m))
    })?;

    // The object-binding mode a verb's delete reads comes from the parent only, resolved: a worker never
    // re-derives it from the authentication posture it cannot see.
    let object_binding = policy::ObjectBinding::for_worker(std::env::var("RESTACT_OBJECT_BINDING").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::Error::from(crate::BootError::refused(m))
        })?;

    // The object cap comes from the parent only, like the guard's switch: it is always handed over
    // (`off` or a number), so a worker without a usable value is a broken spawn.
    let object_cap = quota::cap_for_worker(
        "RESTACT_QUOTA_OBJECTS",
        "objects",
        std::env::var("RESTACT_QUOTA_OBJECTS").ok().as_deref(),
    )
    .map_err(|m| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
        anyhow::Error::from(crate::BootError::refused(m))
    })?;

    // The storage cap likewise (ADR-0152 D6): handed over always, a worker without it refuses to start.
    let storage_cap = quota::cap_for_worker(
        "RESTACT_QUOTA_STORAGE_BYTES",
        "bytes",
        std::env::var("RESTACT_QUOTA_STORAGE_BYTES").ok().as_deref(),
    )
    .map_err(|m| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
        anyhow::Error::from(crate::BootError::refused(m))
    })?;

    // The WASI and table caps come from the parent only, like the object cap: it always hands over all
    // six, so a worker without a usable value is a broken spawn.
    let wasi_limits = wasi_limits::WasiLimits::for_worker().map_err(|m| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
        anyhow::Error::from(crate::BootError::refused(m))
    })?;

    // Exactly one `request` or `checked request` frame, and nothing else: stdin stays open for the parent's answers,
    // so the worker cannot read to EOF. The cap is the parent's own constant; an oversize header exits before any allocation.
    // The request carries the artifact and identity keys. Only the final payload buffer is wiped on drop: the frame
    // reader's growth copies and stdin's buffer are not.
    let (checks, buf) = read_first_frame(&mut std::io::stdin().lock())?;
    let req: process_exec::WireRequest = serde_json::from_slice(&buf)?;
    drop(read_request);
    {
        let _confine = phase_timing::worker("confine");
        confine_worker(&req)?;
    }
    // An ordinary request names no check, so a build that registers one may run nothing (ADR-0229).
    if checks.is_none() && !builder.site_checks.is_empty() {
        return refuse_site_checks();
    }
    let store_location = worker_store_location()?;
    // Run all Wasmtime work on a plain OS thread, NOT a Tokio runtime thread:
    // wasmtime-wasi's sync shims `block_on` internally (e.g. a guest panic writing to
    // WASI stderr), which panics inside a tokio runtime. The builder is cloned in (the
    // handler Arcs are cheap to clone) so the worker can register the native verbs.
    let builder = builder.clone();
    std::thread::spawn(move || -> anyhow::Result<()> {
        // ADR-0100 C.8 (D9): held for the whole invocation so every span
        // this worker creates gets a real trace id for stderr correlation
        // — graft-aware via an inherited `TRACEPARENT` (pin 9), a fresh
        // local id when it was absent or malformed (pin 9b).
        let _worker_root = telemetry::enter_worker_root();
        // The parent's names, held even when empty, so the whole tree decides as the parent would (ADR-0225 D6).
        let _list = crate::refused_subjects::hold(crate::refused_subjects::Refused::from_names(
            req.refused_subjects.iter().cloned(),
        ));
        if let Some(ms) = req.deadline_unix_ms {
            wasm_exec::set_worker_deadline(ms);
        }
        if !req.blob_scope.is_empty() {
            store::set_worker_blob_scope(&req.blob_scope);
        }
        // ADR-0173 D8: the identity config comes from the request, never from the store or the environment. A
        // request without it leaves the worker keyless and not disclosing, so `subject()` traps.
        let identity = crate::identity::IdentityConfig {
            key: match req.identity_key_b64.as_ref() {
                None => None,
                // A key that does not decode to 32 bytes is a broken request, not a keyless one: refuse it.
                Some(k) => {
                    let raw = zeroize::Zeroizing::new(process_exec::unb64(k.as_str()));
                    let key = <[u8; 32]>::try_from(&raw[..])
                        .map_err(|_| anyhow::anyhow!("the request's identity key is not 32 bytes of base64"))?;
                    Some(zeroize::Zeroizing::new(key))
                }
            },
            disclose_real: req.identity_disclose_real,
            claims: req.identity_claims.clone(),
        };
        let executor_build = phase_timing::worker("executor_build");
        let built = build_worker_executor(
            store_location,
            req.hook_allowance.clone(),
            object_cap,
            storage_cap,
            wasi_limits,
            identity,
            req.loaded_components_max_bytes,
        );
        drop(executor_build);
        let mut exec = match built {
            Ok(exec) => exec,
            // Without the cross-process write locks a worker refuses to start (ADR-0072 D-2); the refusal is logged.
            Err(e) if e.is::<BootError>() => return Err(e),
            // No guest code has run, so the parent is told to have the call retried and nothing is left unknown.
            Err(e) => {
                let why = failure::log_safe(&format!("{e:#}"));
                tracing::error!(
                    target: telemetry::facade::TARGET_WORKER,
                    "the worker could not open the store or build its executor: {why}"
                );
                let refusal = process_exec::WireResponse::store_fault(process_exec::StoreFaultKind::ReadError);
                return send_reply(&serde_json::to_vec(&refusal)?);
            }
        };
        // ADR-0180 D2, D5: components come from the parent, opened under the per-boot key. The channel opens here,
        // after the request is read and the confinement applied. A key without a cap, or a cap without a key, is a
        // broken request: refusing it here ends the worker without a reply, where skipping it would run the verb
        // with no way to load anything.
        match (&req.artifact_key_b64, req.artifact_answer_cap) {
            (None, 0) => {
                // Nothing to ask, but the commit request (ADR-0185) and the reply still go through the channel.
                frames::open_stdio_channel(0);
            }
            (Some(k), cap) if cap > 0 => {
                let raw = zeroize::Zeroizing::new(process_exec::unb64(k.as_str()));
                if raw.len() != 32 {
                    anyhow::bail!("the request's artifact key is not 32 bytes of base64");
                }
                let boot_key = restact_cwasm::CacheKey::from_bytes(&raw)
                    .map_err(|e| anyhow::anyhow!("the request's artifact key: {e}"))?;
                frames::open_stdio_channel(cap);
                exec.set_artifact_channel(
                    boot_key,
                    Arc::new(move |sha: &str, fp: &restact_cwasm::Fingerprint| {
                        let hex: String = fp.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
                        // The parent waits by the smaller of this and its own deadline (ADR-0164 D4).
                        let left_ms = wasm_exec::lazy_time_left_ms();
                        let body = serde_json::json!({"sha": sha, "fp": hex, "left_ms": left_ms});
                        frames::ask(frames::QueryKind::Artifact, &body).inspect_err(|_| {
                            // A broken exchange has no usable position (ADR-0180 D4): end before the guest can see an
                            // error and write; the parent sees the frame error and answers `internal`.
                            eprintln!("restactd worker: the artifact channel failed; exiting");
                            std::process::exit(1);
                        })
                    }),
                );
            }
            _ => anyhow::bail!("the request's artifact channel is half open: it needs both a key and an answer cap"),
        }
        exec.set_ancestry_guard(ancestry_guard);
        exec.set_object_binding(object_binding);
        // The worker holds no egress setting; the parent's resolved prefix is the only source, so a verb's writes
        // meet the same born-governed rule as in process.
        exec.adopt_worker_hand_over(req.egress_connector_prefix.clone());
        if let Some(f) = &req.advertised_features {
            exec.set_advertised_features(Arc::new(f.iter().cloned().collect()));
        }
        // Native verbs (ADR-0052) are host code, not stored — register them in the
        // worker too (it re-runs the same binary + builder), so a native verb resolves
        // identically here and in the parent.
        builder.apply(&exec);
        // The parent's list, never this build's: the hooks run there.
        exec.set_site_checks(checks);
        // Capture events the verb publishes (guest event.publish or host
        // auto-publish during the invoke) so they can be forwarded to the parent's
        // SSE bus — the worker's own bus is ephemeral (ADR-0039).
        let bus = exec.event_bus();
        bus.start_capture();
        bus.set_parent_epoch(req.replay_epoch.clone());
        bus.set_parent_persists_history(req.parent_persists_history);
        let principal = Principal {
            subject: req.principal,
            scopes: req.scopes,
            roles: req.roles,
            groups: req.groups,
            claims: req.claims,
            // The sub-token enforcement gate (ADR-0092 D4) runs entirely at the
            // HTTP layer in the PARENT process, before a request ever reaches a
            // worker — so a request that got this far was already scope-checked
            // (or was never sub-scoped). The worker wire format carries no
            // `sub_scope` field, so it is always reconstructed as `None` here.
            // It DOES carry the delegation actor (`req.actor`, ADR-0109 D6 a), which
            // is not a field of `Principal` and rides the root frame instead.
            sub_scope: None,
            seeding: Default::default(),
        };
        let (required, required_refusal) = match required_from_wire(req.required.as_deref()) {
            Ok(r) => (r, None),
            Err(e) => (None, Some(e)),
        };
        let input = process_exec::unb64(&req.input_b64);
        // Meter without debiting: the worker's quota state is ephemeral, so it
        // reports consumed fuel and the parent debits the tenant (ADR-0019).
        // ADR-0109 D6 a: the root frame carries the actor the parent sent.
        let invoke_phase = phase_timing::worker("invoke");
        // ADR-0187: the caller's bound is rebuilt from the parent's text; text that is no scope refuses the request like a
        // failed restore does, so the verb never runs unbounded.
        let (scope, scope_refusal) = match write_scope::from_wire(req.write_scope.as_deref()) {
            Ok(s) => (s, None),
            Err(_) => (None, Some(InvokeError::Internal("the request's write scope could not be read".to_string()))),
        };
        let scope_refusal = required_refusal.or(scope_refusal);
        let edge = request::EdgeMarks { bare_read: req.bare_read, operator_unchosen: req.operator_unchosen };
        let ((result, consumed_fuel, ran_produces, http, superseded, restore_fault), marks) =
            run_with_request_marks(edge, || {
                delegation::with_invoke_actor(req.actor, || {
                    delegation::with_firing(req.firing, || {
                        delegation::with_firing_target_owner(req.firing_target_owner, || {
                            write_scope::with_invoke_write_scope(scope, || {
                                match (scope_refusal, exec.restore_refusal(), &req.http_entry) {
                                    (Some(e), _, _) => (Err(e), 0, None, None, false, false),
                                    // A restore that could not list the deployments holds an empty registry, so every request is refused
                                    // before the pin or any resolution (ADR-0016).
                                    (None, Some(e), _) => (Err(e), 0, None, None, false, true),
                                    (None, None, None) => {
                                        let (r, f, p) = exec.invoke_metered(&req.root, required, &principal, input);
                                        (r, f, p, None, false, false)
                                    }
                                    (None, None, Some(h)) => {
                                        // The pin is checked before any guest code: a record that changed since the parent resolved
                                        // it runs nothing and commits nothing (ADR-0161 D13).
                                        match process_exec::deployment_pin(&exec, &req.root) {
                                            Ok(p) if p.as_ref().map(|p| &p.digest) != h.pin.as_ref() => (
                                                Err(InvokeError::Superseded(String::new())),
                                                0,
                                                None,
                                                None,
                                                true,
                                                false,
                                            ),
                                            Err(e) => (Err(e), 0, None, None, false, false),
                                            Ok(_) => match http_verb::frame::HttpEntry::from_wire(
                                                &h.method, &h.kind, &h.fields,
                                            ) {
                                                Err(m) => (Err(InvokeError::Internal(m)), 0, None, None, false, false),
                                                Ok(entry) => {
                                                    let mut entry =
                                                        entry.with_declared_query(&h.query).with_target(&h.target);
                                                    if let Some(a) = &h.cost_account {
                                                        entry = entry.with_account(a.clone());
                                                    }
                                                    if h.mark.as_deref() == Some(process_exec::VERIFIED_MARK) {
                                                        entry = entry.with_verified();
                                                    }
                                                    let (r, f, p, http) = exec.invoke_metered_http(
                                                        &req.root,
                                                        required,
                                                        &principal,
                                                        input,
                                                        &entry,
                                                        h.redirect_origins.clone(),
                                                    );
                                                    (r, f, p, http, false, false)
                                                }
                                            },
                                        }
                                    }
                                }
                            })
                        })
                    })
                })
            });
        drop(invoke_phase);
        WasmtimeExecutor::emit_code_check_reads();
        let unknown_outcome = marks.unknown_outcome;
        let property_refused = marks.property_refused;
        let store_fault = reply_store_fault(restore_fault, marks.store_fault, &req.root, result.is_err());
        exec.judge_held_publishes();
        let events = bus.drain_captured();
        let pending_marks = bus.take_pending();
        let hook_usage = exec.take_hook_usage();
        // Classify NATIVELY, in-process, on the
        // fully-typed `result` — BEFORE it is flattened to a `code` string a
        // guest could otherwise steer — via the SAME `facade::invoke_outcome`
        // the parent's in-process backend uses. Computed on `&result` so
        // `result` is still available to move into the `match` below. This
        // is `facade::wire_tag_for`, the ONE
        // function both this call site and the oracle pin
        // (`b1_oracle_isolated_outcome_matches_in_process_for_every_native_
        // class`, `telemetry/facade.rs`) call, so the oracle actually pins
        // THIS call site rather than a copy of its logic.
        let outcome = telemetry::facade::wire_tag_for(&result);
        let mut resp = match result {
            Ok(out) => process_exec::WireResponse {
                ok: true,
                output_b64: Some(process_exec::b64(&out)),
                status: None,
                code: None,
                detail: None,
                consumed_fuel,
                measured_caller_owned: marks.measured_caller_owned,
                events,
                pending_marks,
                outcome: None,
                hook_usage,
                unlinkable: exec.take_unlinkable_reports(),
                ran_produces,
                http,
                superseded: false,
                unknown_outcome,
                property_refused: false,
                store_fault: None,
                busy_retry_after: None,
                failure: None,
            },
            Err(e) => {
                let unlinkable = exec.take_unlinkable_reports();
                // ADR-0214: taken from the typed value, before the error is flattened to strings.
                let failure = match &e {
                    InvokeError::VerbFailed(f) => Some(f.to_wire()),
                    _ => None,
                };
                let busy_retry_after = process_exec::busy_to_wire(&e);
                let (status, code, detail) = invoke_error_parts(e);
                // A guest picks both strings; the parent reads only a bounded reply.
                let code = process_exec::truncate_to(code, process_exec::WORKER_CODE_MAX_BYTES);
                let detail = process_exec::truncate_to(detail, process_exec::WORKER_DETAIL_MAX_BYTES);
                process_exec::WireResponse {
                    ok: false,
                    output_b64: None,
                    status: Some(status.as_u16()),
                    code: Some(code),
                    detail: Some(detail),
                    consumed_fuel,
                    measured_caller_owned: None,
                    events,
                    pending_marks,
                    outcome: Some(outcome),
                    hook_usage,
                    unlinkable,
                    ran_produces,
                    http: None,
                    superseded,
                    unknown_outcome,
                    property_refused,
                    store_fault,
                    busy_retry_after,
                    failure,
                }
            }
        };
        // The response goes out before anything is freed: a kill that lands after this point still finds the whole
        // response in the pipe. The parent waits for this process to end, so what is slow to free is left to the exit.
        let sent = {
            let _reply = phase_timing::worker("reply");
            process_exec::fit_reply(&mut resp, process_exec::reply_limit())
                .map_err(anyhow::Error::from)
                .and_then(|json| send_reply(&json))
        };
        exec.leave_to_process_exit();
        sent
    })
    .join()
    .map_err(|_| anyhow::anyhow!("worker execution thread panicked"))??;
    if total.is_on() {
        if let Some(kb) = phase_timing::peak_rss_kb() {
            total.note(format_args!("peak_rss_kb={kb}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{read_first_frame, reply_store_fault, required_from_wire, run_in_request_context};
    use crate::frames::site::{encode_checked_request, CoveredScope, HookType, ScopeKind};
    use crate::frames::{write_frame, FrameType};
    use crate::process_exec::StoreFaultKind;
    use crate::registry::CodeFault;
    use crate::wasm_exec::VerbKind;
    use crate::write_scope::from_wire;

    fn first_frame(ty: FrameType, payload: &[u8]) -> anyhow::Result<super::FirstFrame> {
        let mut sent = Vec::new();
        write_frame(&mut sent, ty, payload).unwrap();
        read_first_frame(&mut sent.as_slice())
    }

    fn checked(scopes: &[CoveredScope], time_ms: u32) -> anyhow::Result<super::FirstFrame> {
        let mut payload = encode_checked_request(scopes, time_ms, b"{}").unwrap();
        payload.extend_from_slice(b"{}");
        first_frame(FrameType::CheckedRequest, &payload)
    }

    fn covered() -> CoveredScope {
        CoveredScope { scope: ScopeKind::Under, at: "club".to_string(), hook: HookType::Check, skip: Vec::new() }
    }

    /// Only the two request frames start a worker, and only the checked one gives it site checks, all of them
    /// the parent's to run.
    #[test]
    fn the_first_frame_says_whether_the_parent_holds_site_checks() {
        let (checks, request) = first_frame(FrameType::Request, b"{}").unwrap();
        assert!(checks.is_none() && request.as_slice() == b"{}");
        let (checks, request) = checked(&[covered()], 0).unwrap();
        assert!(checks.is_some_and(|c| c.is_remote() && c.covering("club/a:pick", false).is_some()));
        assert_eq!(request.as_slice(), b"{}");
        for ty in [FrameType::Judge, FrameType::Answer, FrameType::Reply] {
            assert!(first_frame(ty, b"{}").is_err(), "{ty:?}");
        }
        assert!(checked(&[], 0).is_err(), "no scopes");
        assert!(checked(&[covered()], 30_001).is_err(), "more time than a registration may ask for");
    }

    /// An unlisted registry is reported as such, never as one verb's code, and the reverse.
    #[test]
    fn the_reply_tells_an_unlisted_registry_from_one_verbs_unread_code() {
        let mark = |fault| Some(("a:run".to_string(), fault));
        for (what, got, want) in [
            ("unlisted", reply_store_fault(true, None, "a:run", true), Some(StoreFaultKind::ListError)),
            (
                "unlisted with a mark",
                reply_store_fault(true, mark(CodeFault::Missing), "a:run", true),
                Some(StoreFaultKind::ListError),
            ),
            (
                "unread code",
                reply_store_fault(false, mark(CodeFault::ReadError), "a:run", true),
                Some(StoreFaultKind::ReadError),
            ),
            (
                "missing code",
                reply_store_fault(false, mark(CodeFault::Missing), "a:run", true),
                Some(StoreFaultKind::Missing),
            ),
            ("another route", reply_store_fault(false, mark(CodeFault::ReadError), "b:run", true), None),
            ("not refused", reply_store_fault(false, mark(CodeFault::ReadError), "a:run", false), None),
            ("no fault", reply_store_fault(false, None, "a:run", true), None),
        ] {
            assert_eq!(got, want, "{what}");
        }
    }

    /// The kind the parent requires is read by the one rule, so text that is no kind never becomes a check that passes.
    #[test]
    fn the_worker_reads_the_required_kind_and_refuses_one_it_cannot_read() {
        assert_eq!(required_from_wire(None).expect("no kind is fine"), None);
        assert_eq!(required_from_wire(Some("function")).expect("a kind"), Some(VerbKind::Function));
        assert_eq!(required_from_wire(Some("action")).expect("a kind"), Some(VerbKind::Action));
        for bad in ["", "Function", "actoin", "action "] {
            assert!(required_from_wire(Some(bad)).is_err(), "{bad:?} must be refused");
        }
    }

    /// ADR-0187: the worker rebuilds the scope from the parent's text, and a text it cannot read is a refusal (the
    /// caller asked for a bound, so the worker never runs the verb unbounded).
    #[test]
    fn the_worker_reads_the_scope_the_parent_sent_and_refuses_one_it_cannot_read() {
        assert!(from_wire(None).expect("no scope is fine").is_none());
        let s = from_wire(Some(r#""ws/1", "ws/2""#)).expect("a scope").expect("present");
        assert!(s.contains("ws/2/x") && s.contains("ws/1") && !s.contains("ws/3") && !s.contains("ws/10"));
        let n = from_wire(Some("none")).expect("none").expect("present");
        assert!(!n.contains("ws/1"));
        for bad in ["", " ", "garbage", r#""a/../b""#, r#"none, "a""#, r#""a";x=1"#, "\"\u{e9}\""] {
            assert!(from_wire(Some(bad)).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn a_mark_set_during_the_invocation_reaches_the_reply_flag() {
        let (_, marked) = run_in_request_context(crate::request::mark_unknown_outcome);
        assert!(marked, "a commit fault inside the worker must reach the reply");
        let (_, marked) = run_in_request_context(|| ());
        assert!(!marked, "an unmarked invocation reports a known outcome");
    }
}
