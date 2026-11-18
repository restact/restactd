//! The RESTACT_WORKER subprocess side of process isolation.

use crate::*;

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
    compile_cache: Option<compile_cache::CompileCacheConfig>,
    hook_allowance: Option<Vec<quota::HookAllowance>>,
    object_cap: Option<u64>,
    storage_cap: Option<u64>,
    wasi_limits: wasi_limits::WasiLimits,
    identity: crate::identity::IdentityConfig,
) -> anyhow::Result<WasmtimeExecutor> {
    #[cfg(feature = "postgres")]
    if let Some(url) = std::env::var("RESTACT_DATABASE_URL")
        .ok()
        .filter(|s| !s.is_empty())
    {
        let pg::PgWorkerBackends { store, coordinator } = pg::connect_worker(&url, object_cap, storage_cap)?;
        let quotas = Arc::new(Quotas::for_worker(hook_allowance));
        // ADR-0071 A4: a worker only LOADS the server's page-token key; it never creates one.
        let key = page_token::worker_key(store.as_ref())?;
        return WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, compile_cache, key, identity, wasi_limits);
    }
    let dir = std::env::var("RESTACT_DATA_DIR").map_err(|_| {
        anyhow::anyhow!("worker requires RESTACT_DATA_DIR or RESTACT_DATABASE_URL")
    })?;
    let store: Arc<dyn Store> = Arc::new(FsStore::open_for_worker(crate::store::fs_store_root(std::path::Path::new(&dir)), object_cap, storage_cap)?);
    let coordinator = select_fs_coordinator(
        Some(dir.as_str()),
        env_wants_cross_process_locks(Some(dir.as_str())),
        true,
        store.clone(),
    )?;
    let quotas = Arc::new(Quotas::for_worker(hook_allowance));
    let key = page_token::worker_key(store.as_ref())?;
    WasmtimeExecutor::with_backends_and_cache(store, coordinator, quotas, wasm_exec::StoreRole::Worker, compile_cache, key, identity, wasi_limits)
}

/// The monotonic instant of a unix-epoch millisecond time; a past one is now.
fn instant_of_unix_ms(ms: u64) -> std::time::Instant {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    std::time::Instant::now() + std::time::Duration::from_millis(ms.saturating_sub(now_ms))
}

/// ADR-0164 D4, D5: a cache miss compiles in the memory-capped child, under the limits and pool the parent
/// handed over and never the worker's own environment, inside the parent instance's slot files, spawning the
/// binary the parent resolved. A hand-over the worker cannot install is refused: compiling in this process
/// would skip the memory cap.
fn install_worker_compile(exec: &mut WasmtimeExecutor, root: &std::path::Path, c: &process_exec::WireCompile) -> Result<(), String> {
    let Some(id) = c.instance.as_deref().filter(|i| compile_cache::instance::is_instance_id(i)) else {
        return Err("compile hand-over names no valid instance".into());
    };
    let cfg = compile_child::ChildConfig::new(c.exe.clone()).memory_mb(c.memory_mb).cpu_seconds(c.cpu_seconds).artifact_cap(c.artifact_cap);
    exec.set_compile_mode(compile_child::CompileMode::Child(cfg));
    let files = compile_cache::slots::SlotFiles::new(root.join("slots").join(id), c.slots);
    exec.set_compile_scheduler(compile_cache::sched::Scheduler::with_slot_files(c.slots, c.cpu_seconds, files));
    exec.set_lazy_markers(compile_cache::markers::Markers::open(root.join("refused").join(id)));
    Ok(())
}

/// Runs the invocation inside a request context and reports whether it marked its outcome unknown, so the
/// reply can tell the parent (ADR-0161 D21).
pub(crate) fn run_in_request_context<R>(f: impl FnOnce() -> R) -> (R, bool) {
    let ctx = Arc::new(request::RequestContext::new("", Vec::new()));
    let r = request::with_request(ctx.clone(), f);
    (r, ctx.unknown_outcome())
}

/// Worker process (ADR-0019): read one request from stdin, run it in this
/// process against the shared durable store, write the response to stdout
/// (stdout carries ONLY the response — all diagnostics go to stderr). `builder`
/// carries the embedder's native verbs so they resolve here as in the parent.
pub(crate) fn run_worker(builder: &HostBuilder) -> anyhow::Result<()> {
    use std::io::{Read, Write};

    // Non-dumpable before anything is read, stdin included (ADR-0178).
    boot::apply_worker_dumpable()?;

    // The ancestor-creation guard's switch comes from the parent only; a worker without it is a
    // broken spawn and refuses to start (stderr only: stdout carries the response).
    let ancestry_guard = ancestry_guard::AncestryGuard::for_worker(std::env::var("RESTACT_ANCESTRY_GUARD").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::Error::from(crate::BootError::refused(m))
        })?;

    // The object cap comes from the parent only, like the guard's switch: it is always handed over
    // (`off` or a number), so a worker without a usable value is a broken spawn.
    let object_cap = quota::cap_for_worker("RESTACT_QUOTA_OBJECTS", "objects", std::env::var("RESTACT_QUOTA_OBJECTS").ok().as_deref())
        .map_err(|m| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{m}");
            anyhow::Error::from(crate::BootError::refused(m))
        })?;

    // The storage cap likewise (ADR-0152 D6): handed over always, a worker without it refuses to start.
    let storage_cap = quota::cap_for_worker("RESTACT_QUOTA_STORAGE_BYTES", "bytes", std::env::var("RESTACT_QUOTA_STORAGE_BYTES").ok().as_deref())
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

    // The request carries the compile-cache key, so the raw stdin bytes are wiped on drop too.
    let mut buf = zeroize::Zeroizing::new(Vec::new());
    std::io::stdin().read_to_end(&mut buf)?;
    let req: process_exec::WireRequest = serde_json::from_slice(&buf)?;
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
        // ADR-0119 D3: root and key come from the parent's request, never from the environment.
        let compile_cache = match (&req.compile_cache_root, &req.compile_cache_key_b64) {
            (Some(root), Some(key)) => compile_cache::CompileCacheConfig::from_parent_with(
                root,
                key.as_str(),
                req.compile_cache_max_bytes,
                &req.compile_cache_pins,
                req.compile_cache_read_only,
            ),
            _ => None,
        };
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
                    let key = <[u8; 32]>::try_from(&raw[..]).map_err(|_| anyhow::anyhow!("the request's identity key is not 32 bytes of base64"))?;
                    Some(zeroize::Zeroizing::new(key))
                }
            },
            disclose_real: req.identity_disclose_real,
            claims: req.identity_claims.clone(),
        };
        let cache_root = compile_cache.as_ref().map(|c| c.root().to_path_buf());
        let mut exec = build_worker_executor(compile_cache, req.hook_allowance.clone(), object_cap, storage_cap, wasi_limits, identity)?;
        if let Some(c) = &req.compile {
            let root = cache_root.as_deref().ok_or_else(|| anyhow::anyhow!("compile hand-over without a compile-cache root"))?;
            install_worker_compile(&mut exec, root, c).map_err(|m| anyhow::anyhow!(m))?;
        }
        exec.set_ancestry_guard(ancestry_guard);
        // The worker holds neither the egress nor the secrets settings; the parent's resolved values are
        // the only source, so a verb's writes meet the same born-governed and mount rules as in process.
        exec.adopt_worker_hand_over(req.egress_connector_prefix.clone(), req.secrets_mount_pattern.clone());
        if let Some(ms) = req.deadline_unix_ms {
            exec.set_compile_cache_deadline(ms);
        }
        if let Some(f) = &req.advertised_features {
            exec.set_advertised_features(Arc::new(f.iter().cloned().collect()));
        }
        // Native verbs (ADR-0052) are host code, not stored — register them in the
        // worker too (it re-runs the same binary + builder), so a native verb resolves
        // identically here and in the parent.
        builder.apply(&exec);
        // Capture events the verb publishes (guest event.publish or host
        // auto-publish during the invoke) so they can be forwarded to the parent's
        // SSE bus — the worker's own bus is ephemeral (ADR-0039).
        let bus = exec.event_bus();
        bus.start_capture();
        bus.set_parent_epoch(req.replay_epoch.clone());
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
        };
        let required = req.required.as_deref().map(VerbKind::from_str);
        let input = process_exec::unb64(&req.input_b64);
        // Meter without debiting: the worker's quota state is ephemeral, so it
        // reports consumed fuel and the parent debits the tenant (ADR-0019).
        // ADR-0109 D6 a: the root frame carries the actor the parent sent.
        let request_deadline = req.compile.as_ref().and_then(|c| c.request_deadline_unix_ms).map(instant_of_unix_ms);
        let ((result, consumed_fuel, ran_produces, http, superseded), unknown_outcome) = run_in_request_context(|| delegation::with_invoke_actor(req.actor, || wasm_exec::with_request_deadline(request_deadline, || match &req.http_entry {
            None => {
                let (r, f, p) = exec.invoke_metered(&req.root, required, &principal, input);
                (r, f, p, None, false)
            }
            Some(h) => {
                // The pin is checked before any guest code: a record that changed since the parent resolved
                // it runs nothing and commits nothing (ADR-0161 D13).
                match process_exec::deployment_pin(&exec, &req.root) {
                    Ok(p) if p.as_ref().map(|p| &p.digest) != h.pin.as_ref() => (Err(InvokeError::Superseded(String::new())), 0, None, None, true),
                    Err(e) => (Err(e), 0, None, None, false),
                    Ok(_) => match http_verb::frame::HttpEntry::from_wire(&h.method, &h.kind, &h.fields) {
                        Err(m) => (Err(InvokeError::Internal(m)), 0, None, None, false),
                        Ok(mut entry) => {
                            if let Some(a) = &h.cost_account {
                                entry = entry.with_account(a.clone());
                            }
                            if h.mark.as_deref() == Some(process_exec::VERIFIED_MARK) {
                                entry = entry.with_verified();
                            }
                            let (r, f, p, http) = exec.invoke_metered_http(&req.root, required, &principal, input, &entry, h.redirect_origins.clone());
                            (r, f, p, http, false)
                        }
                    },
                }
            }
        })));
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
        let resp = match result {
            Ok(out) => process_exec::WireResponse {
                ok: true,
                output_b64: Some(process_exec::b64(&out)),
                status: None,
                code: None,
                detail: None,
                consumed_fuel,
                events,
                pending_marks,
                outcome: None,
                hook_usage,
                unlinkable: exec.take_unlinkable_reports(),
                ran_produces,
                http,
                superseded: false,
                unknown_outcome,
            },
            Err(e) => {
                let unlinkable = exec.take_unlinkable_reports();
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
                    events,
                    pending_marks,
                    outcome: Some(outcome),
                    hook_usage,
                    unlinkable,
                    ran_produces,
                    http: None,
                    superseded,
                    unknown_outcome,
                }
            }
        };
        // The response goes out before the executor and the telemetry guard are dropped, which
        // takes a noticeable part of the margin before the parent's kill; a kill that lands
        // after this point still finds the whole response in the pipe.
        let json = serde_json::to_vec(&resp)?;
        let mut out = std::io::stdout();
        out.write_all(&json)?;
        out.flush()?;
        Ok(())
    })
    .join()
    .map_err(|_| anyhow::anyhow!("worker execution thread panicked"))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::run_in_request_context;

    #[test]
    fn a_mark_set_during_the_invocation_reaches_the_reply_flag() {
        let (_, marked) = run_in_request_context(crate::request::mark_unknown_outcome);
        assert!(marked, "a commit fault inside the worker must reach the reply");
        let (_, marked) = run_in_request_context(|| ());
        assert!(!marked, "an unmarked invocation reports a known outcome");
    }
}
