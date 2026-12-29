//! The serve loop: boot wiring, listeners, background tasks and graceful shutdown.

use crate::server::listen;
use crate::*;

/// Sets the flag when dropped: the boot count watches it so a stop never waits for the count.
struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

/// The async HTTP-server body: open backends, register extensions, bootstrap, build
/// the router, and serve until shutdown. Driven by [`run`].
pub(crate) async fn serve(
    mut builder: HostBuilder,
    lock_out: &mut Option<Arc<datadir_lock::DataDirLock>>,
) -> Result<(), BootError> {
    // First, before any worker or compile child exists (ADR-0178).
    boot::apply_parent_dumpable()?;
    // Governed-creation boot interlock (ADR-0085 D2): RESTACT_GOVERNED_CREATION=1
    // without RESTACT_POLICY_INHERITANCE=1 is refused at startup — fail-safe,
    // never half-on. Without inheritance, `nearest_marked_anchor` never resolves
    // (the ancestor walk is itself feature-gated), so EVERY create would be
    // "ungoverned" and — since verbs can never write `$policy` (ADR-0062 R2) —
    // every verb-driven create on the host would refuse. That is not a posture
    // anyone configures on purpose; it looks like protection and behaves like an
    // outage, so it never boots rather than run silently in that shape. This
    // check runs only in `serve()` and the audit command — never on the
    // `RESTACT_WORKER` re-exec path (`run` returns via `run_worker` before
    // `serve` is ever called), matching `open_backends`'s bad
    // `RESTACT_DATABASE_URL` fatal-exit precedent below, itself parent-only
    // for the same reason. (`select_fs_coordinator`'s own lock-establishment
    // failure is NOT parent-only the same way — it is ALSO reachable from
    // the `RESTACT_WORKER` re-exec path via `build_worker_executor`, so it
    // is not cited as a same-reason precedent here.)
    if governed_creation_refused() {
        return Err(BootError::refused("RESTACT_GOVERNED_CREATION=1 requires RESTACT_POLICY_INHERITANCE=1"));
    }
    // A custom route under `/act` would shadow the object plane, a native verb whose name is outside the grammar
    // could be named by no `calls` entry, and its bad `invokerVia` list is never read as a shorter one: refuse to
    // start.
    if let Err(e) = builder.check_routes().and_then(|()| builder.check_native_verbs()) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    // A site rule that would cover nothing is a fail-open (ADR-0221 D2). What this server serves is judged below.
    if let Err(e) = site_checks::registry::SiteRegistry::validate(&builder.site_checks, builder.site_check_time_ms) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    let required_tiers = match env_set(bootstrap::REQUIRE_SCRIPT_TIERS)
        .and_then(|raw| bootstrap::RequiredTiers::parse(raw.as_deref(), &builder.required_script_tiers))
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // ADR-0117 D1/D2: the Host allowlist and the non-loopback bind interlock. Early
    // (before bootstrap and the runner compile) so a misconfigured host fails fast;
    // parent-only, like every fatal check here (a worker returns through `run_worker`
    // before `serve`). The authoritative check on the bound address follows the bind.
    let host_allowlist =
        match origin_guard::HostAllowlist::parse(std::env::var("RESTACT_ALLOWED_HOSTS").ok().as_deref()) {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                return Err(BootError::refused(e));
            }
        };
    if host_allowlist.is_any() {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_ALLOWED_HOSTS=* turns the Host check off; this host is open to DNS rebinding");
    }
    let bind_setting = bind_setting();
    // restactd#998: the opt-out from the unauthenticated-bind refusal; a bad value refuses boot.
    let allow_unauthenticated_bind = match env_switch(origin_guard::ALLOW_UNAUTHENTICATED_BIND) {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    if let Ok(sa) = bind_setting.parse::<std::net::SocketAddr>() {
        if origin_guard::bind_requires_allowlist(&sa) && !host_allowlist.is_configured() {
            let line = origin_guard::bind_refusal(&bind_setting);
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
            return Err(BootError::refused(line));
        }
        // Early, by presence, over the variables the authentication parsers read: with none of them
        // set at all there is no authentication. One set to anything (empty included) is an intent
        // the parsers below either honour or refuse with their own message; the authoritative
        // check, on the parsed settings, follows the bind.
        let auth_set = AUTH_ENV.iter().any(|k| std::env::var_os(k).is_some());
        if origin_guard::unauthenticated_bind_refused(&sa, auth_set, allow_unauthenticated_bind) {
            let line = origin_guard::unauthenticated_bind_refusal(&bind_setting);
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
            return Err(BootError::refused(line));
        }
    }
    let cors_origins = origin_guard::CorsOrigins::parse(std::env::var("RESTACT_CORS_ALLOW_ORIGIN").ok().as_deref());
    if cors_origins.lists_null() {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_CORS_ALLOW_ORIGIN lists \"null\"; the opaque origin is never treated as listed by the cross-origin check");
    }
    // restactd#1863: the origin of an MCP resource uri; a malformed value refuses boot.
    let public_origin = match origin_guard::parse_public_origin(std::env::var_os("RESTACT_PUBLIC_ORIGIN").as_deref()) {
        Ok(o) => o,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // restactd#862: the route length bound; a bad value refuses boot before the store opens.
    let max_route_bytes =
        match crate::management::parse_max_route_bytes(std::env::var_os("RESTACT_MAX_ROUTE_BYTES").as_deref()) {
            Ok(n) => n,
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                return Err(BootError::refused(e));
            }
        };
    let max_component_functions = match crate::wasm_exec::parse_max_component_functions(
        std::env::var_os("RESTACT_MAX_COMPONENT_FUNCTIONS").as_deref(),
    ) {
        Ok(n) => n,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e.to_string()));
        }
    };
    // restact#1235: the WASI allocation caps and the table-element cap; a bad value refuses boot.
    let wasi_limits = match wasi_limits::WasiLimits::from_env() {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // restact#491 / ADR-0123: the operator's compile-only validation window; a bad value
    // refuses boot, with the other env checks, before the store opens.
    let source_validate_wall_ms = match wasm_exec::resolve_source_validate_wall_ms(
        std::env::var("RESTACT_SOURCE_VALIDATE_WALL_MS").ok().as_deref(),
        env_u64("RESTACT_MAX_VERB_WALL_MS", wasm_exec::DEFAULT_MAX_VERB_WALL_MS),
    ) {
        Ok(ms) => ms,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // Secrets backend selection + boot interlock (ADR-0087 D3): a misconfigured
    // RESTACT_SECRETS_URL/RESTACT_SECRETS_MOUNT (partial config, an
    // unreachable/unusable backend, or an OpenBao URL this binary can't yet
    // serve) is fatal here rather than discovered on first use — same posture
    // as `open_backends`'s bad RESTACT_DATABASE_URL below. Captured (not
    // discarded, unlike tranche (a)): wired into `wexec` below via
    // `set_secrets_backend`, once the executor exists, so the mediated mount
    // (D4, tranche c) can reach it.
    // An embedder's own lookup replaces it, so the two together are refused before the backend is opened.
    let secret_lookup = match builder.checked_secret_lookup(crate::secrets::built_in_configured()) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let secrets_backend = crate::secrets::open_secrets_backend_from_env()?;
    // What webhooks and connectors need: a value can be looked up, wherever it is kept.
    let secrets_in_service = secrets_backend.is_some() || secret_lookup.is_some();
    // One wrapped backend for the mount's writers and every reader, so a write on this node drops
    // the webhook key cache's entry (ADR-0161 D17); a worker never holds one.
    let (secrets_backend, webhook_keys) = match secrets_backend {
        Some(b) => {
            let (wrapped, cache) = crate::http_verb::webhook::keys::wrap_for_boot(b);
            (Some(wrapped), Some(cache))
        }
        None => (None, None),
    };
    if let Some(cache) = webhook_keys.clone() {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                cache.sweep(std::time::Instant::now());
            }
        });
    }
    // The per-owner object cap: a set-but-unusable value refuses boot, before the store opens.
    let object_cap = match quota::object_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // The per-owner stored-bytes cap (ADR-0152 D5): a set-but-unusable value refuses boot too.
    let storage_cap = match quota::storage_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // The per-owner deployed-verb cap: a set-but-unusable value refuses boot too.
    let verb_cap = match quota::verb_cap_from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // The signing secret is read ONCE, here, because delegation's liveness needs it:
    // `delegation_enabled` below is "the switch is not off AND the node can sign".
    // restact#415: a set-but-unusable secret or trusted-header setting refuses boot.
    let jwt_secret = match check_auth_env() {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let trusted_headers = auth::TrustedHeaders {
        subject_header: env_opt("RESTACT_TRUSTED_IDENTITY_HEADER"),
        roles_header: env_opt("RESTACT_TRUSTED_ROLES_HEADER"),
        scopes_header: env_opt("RESTACT_TRUSTED_SCOPES_HEADER"),
        groups_header: env_opt("RESTACT_TRUSTED_GROUPS_HEADER"),
    };
    let oidc_cfg = match build_oidc_config() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: OIDC configuration: {e}");
            return Err(BootError::refused(format!("OIDC configuration: {e}")));
        }
    };
    // ADR-0113: ONE auth predicate (shared with `AppState::auth_configured` and the reown parse).
    let auth_configured =
        policy::auth_configured(jwt_secret.is_some(), oidc_cfg.is_some(), trusted_headers.subject_header.is_some());
    // The operator allow lists (ADR-0085 D8, ADR-0045), judged before the store opens. The executor reads the
    // creation list itself, as a worker does.
    let creation_allow =
        allow_list_at_boot("RESTACT_CREATION_ALLOW", std::env::var_os("RESTACT_CREATION_ALLOW"), auth_configured)?;
    let registration_allow = allow_list_at_boot(
        "RESTACT_REGISTRATION_ALLOW",
        std::env::var_os("RESTACT_REGISTRATION_ALLOW"),
        auth_configured,
    )?;
    // ADR-0227 D1: judged with the allow lists. The executor reads the value itself, as a worker does.
    if let Err(e) = policy::parse_author_list(std::env::var_os("RESTACT_TRUSTED_AUTHORS").as_deref(), auth_configured) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    let data_dir = std::env::var("RESTACT_DATA_DIR").ok().filter(|s| !s.is_empty());
    let pg_url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty());
    let Backends { store, coordinator, shared, quotas, event_transport, listeners, data_dir_lock } =
        open_backends(pg_url.as_deref(), data_dir.as_deref(), object_cap, storage_cap)?;
    // Handed to `run` at once, so every exit from here on (an early `?` included) leaves the
    // directory locked until the runtime is gone.
    lock_out.clone_from(&data_dir_lock);
    // ADR-0225 D3: the refused subjects are read before anything listens or fires, and for the server's life.
    let _refused_reader = match refused_subjects::reader::source(pg_url.as_deref(), data_dir.as_deref()) {
        None => None,
        Some(source) => match refused_subjects::reader::start(source).await {
            Ok(watching) => Some(watching),
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                return Err(BootError::refused(e));
            }
        },
    };
    // ADR-0109 D12: `RESTACT_DELEGATION` fails closed. A bad value refuses boot;
    // `off` revokes every stored grant (in the shared store on a multi-node
    // backend) BEFORE the first request, and a revocation that cannot be
    // committed refuses boot. Parent-only, like the other boot interlocks: a
    // `RESTACT_WORKER` re-exec returns before `serve`.
    let jwt_max_ttl = match check_jwt_max_ttl_env() {
        Ok(cap) => cap,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    if jwt_max_ttl.is_none() && jwt_secret.is_some() {
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "warning: RESTACT_JWT_MAX_TTL_SECS is off; an HS256 token may carry any lifetime (exp is still required)"
        );
    }
    // restact#186: the sub-token mint switch; unset is on, a bad value refuses boot.
    let sub_tokens_enabled = match env_set("RESTACT_SUB_TOKENS")
        .and_then(|v| v.map_or(Ok(true), |v| parse_switch("RESTACT_SUB_TOKENS", &v)))
    {
        Ok(on) => on,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // RESTACT_DISABLE_EVENTS is read through `events_enabled()` everywhere; a value that is
    // not a boolean switch refuses boot, like every other switch.
    if let Err(e) = env_switch("RESTACT_DISABLE_EVENTS") {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    // The event byte bounds: a zero or non-numeric value refuses boot.
    if let Err(e) = events::check_event_bounds_env() {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    // The default publish list is checked with eventing disabled too, so a bad value never waits for the switch.
    let publish_default = match crate::policy::PublishList::default_from_env() {
        Ok(list) => list,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let delegation_switch_on = match grants::boot_delegation_switch_from_env(store.as_ref()) {
        Ok(on) => {
            if !on {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "delegation: switched off by RESTACT_DELEGATION; every stored grant was revoked, and switching it back on revives none"
                );
            }
            on
        }
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // ADR-0109 D12: delegation is live when the switch is not off AND signing is
    // possible ("enabled, when signing is possible"). Computed once; the
    // advertisement, the routes, recognition, the executor's stamp checks, the
    // registration firings and the worker processes all read this one value. A
    // node that cannot sign PAUSES delegated code (grants are untouched and live
    // again when it can sign); only the explicit `off` revokes.
    let delegation_enabled = delegation_switch_on && jwt_secret.is_some();
    // Quiet by default (an anonymous node is the common case); loud only when the
    // operator set the switch explicitly.
    if delegation_switch_on && !delegation_enabled && std::env::var_os("RESTACT_DELEGATION").is_some() {
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "delegation: no RESTACT_JWT_SECRET, so delegated tokens cannot be signed; delegated code is paused (stored grants are kept)"
        );
    }
    // The coordinator + quota ledger are shared (ADR-0050): the executor uses them for
    // write locks / metering, and the schedule loop (via AppState) claims through the
    // same coordinator — all over one backend. `shared` (idempotency + async ops) is
    // HTTP-layer only and lives in AppState.
    // ADR-0119 D2/D3: the verified compile cache, resolved once. A bad operator key file refuses
    // boot; a bad or missing root turns the disk cache off with a warning (it is an optimization), except under
    // RESTACT_ISOLATION=process, where it refuses boot too (ADR-0164).
    let compile_cache = match compile_cache::CompileCacheConfig::resolve(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: compile cache: {e}");
            return Err(BootError::refused(format!("compile cache: {e}")));
        }
    };
    // ADR-0168: the loaded-component bound, resolved once; an unusable value refuses boot.
    let loaded_bound =
        match wasm_exec::component_charge::resolve(|k| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned())) {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                return Err(BootError::refused(e));
            }
        };
    // ADR-0071 A4: the page-token key is created (insert-if-absent) HERE, once, at server boot,
    // before the executor is built; a bad key file is a fatal refusal, like a bad cache key.
    let page_token_key = match page_token::server_key(store.as_ref()) {
        Ok(k) => k,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // ADR-0173 D3: before the executor is built and before any bootstrap write.
    let identity = match boot_identity(store.as_ref()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let raw_binding = env_opt("RESTACT_OBJECT_BINDING");
    if let Some(msg) = policy::removed_binding_value(raw_binding.as_deref()) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {msg}");
        return Err(BootError::refused(msg));
    }
    // The resolver returns the mode AND why, so the boot lines below key on the reason, never on the raw string.
    let (object_binding, binding_reason) = policy::resolve_object_binding(raw_binding.as_deref(), auth_configured);
    // The ancestor-creation guard (restact#292): computed once, here, and handed to the
    // executor (and, through it, to every isolation worker).
    let ancestry_guard = ancestry_guard::AncestryGuard::from_config(auth_configured, object_binding.is_coupled());
    let mut wexec = WasmtimeExecutor::with_backends_and_cache(
        store.clone(),
        coordinator.clone(),
        quotas.clone(),
        wasm_exec::StoreRole::Server,
        compile_cache,
        page_token_key,
        identity,
        wasi_limits,
        loaded_bound,
    )?;
    let compile_hold = wexec.hold_compile_cache();
    wexec.set_loaded_auth(auth_configured);
    let pinned_bytes = wexec.pinned_bytes_reader();
    let compile_parallel = install_compile_ceiling(&mut wexec, builder.compile_child_exe.clone())?;
    wexec.set_max_component_functions(max_component_functions);
    wexec.set_delegation_enabled(delegation_enabled);
    wexec.set_ancestry_guard(ancestry_guard);
    wexec.set_object_binding(object_binding);
    wexec.set_verb_cap(verb_cap);
    wexec.install_publish_default(publish_default);
    wexec.set_source_validate_wall_ms(source_validate_wall_ms);
    // ADR-0087 D3/D4: wire the boot-verified backend into the engine so the
    // mediated mount (D4) can reach it — a worker's own executor never gets
    // this (`build_worker_executor` never calls it; a worker never serves the
    // HTTP data plane, so `secret_seal`/`secret_mount_delete` are
    // unreachable there in the first place).
    if let Some(backend) = secrets_backend.clone() {
        wexec.set_secrets_backend(backend);
    }
    if let Some(lookup) = secret_lookup.clone() {
        wexec.set_secret_lookup(lookup);
    }
    // Mediated outbound calls (ADR-0094 D8), read + interlocked HERE — moved up
    // from its original later position so the boot-verified config can
    // be wired into `wexec` (`set_egress_config`, mirroring `set_secrets_backend`
    // just above) BEFORE the executor is moved into the `Executor` arc below —
    // after that move it is no longer a concrete `WasmtimeExecutor` a setter can
    // reach. `RESTACT_EGRESS_ALLOW` unset → the feature does not exist and this
    // host is byte-identical to one built before the ADR; set WITHOUT
    // secrets in service, the ADR-0087 mount or an embedder's lookup (or without a
    // declared connector prefix) → refuses to start; set with both → the surface
    // exists and discovery advertises `mediated-egress`. Parent-only, like every other
    // fatal check in `serve` (a worker returns through `run_worker` first).
    let egress = crate::egress::egress_from_env(secrets_in_service)?;
    // HTTP-verb switches (ADR-0161 D1): a bad value refuses boot, like the egress interlock above.
    let http_verbs = match crate::http_verb::config_from_env(
        secrets_in_service,
        crate::http_verb::identity_headers(&trusted_headers, oidc_cfg.as_ref()),
    ) {
        Ok(c) => c,
        Err(e) => {
            let line = format!("fatal: {e}");
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
            return Err(BootError::refused(line));
        }
    };
    // ADR-0161 D1: the replay guard must outlive a restart, so verification is offered only on a store that keeps identities.
    // An operator's explicit `on` is refused; the unset default is not their setting, so the token is left out with one line.
    let mut http_verbs = http_verbs;
    if http_verbs.as_ref().is_some_and(|c| c.webhooks.is_some())
        && data_dir.is_none()
        && !(cfg!(feature = "postgres") && pg_url.is_some())
    {
        if crate::env_set(crate::http_verb::ENV_WEBHOOK).map_err(BootError::refused)?.is_some() {
            let msg = format!(
                "{} needs a durable store to keep accepted deliveries across restarts: set {}=off, or set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)",
                crate::http_verb::ENV_WEBHOOK,
                crate::http_verb::ENV_WEBHOOK
            );
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {msg}");
            return Err(BootError::refused(msg));
        }
        if let Some(c) = http_verbs.as_mut() {
            c.webhooks = None;
        }
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "warning: webhook verification needs a durable store, so it is not offered: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL (PostgreSQL)"
        );
    }
    crate::webhook_replay::warn_inert_caps(http_verbs.as_ref().is_some_and(|c| c.webhooks.is_some()));
    // One startup line echoing the resolved quota posture + a warning on an
    // unusable RESTACT_QUOTA_WINDOW_SECS (which would otherwise silently mean
    // "lifetime", the lockout the operator set it to escape) — ADR-0057.
    // The webhook account's caps are part of the line, so it is logged once verification is known (ADR-0161 D20).
    quotas.log_config(
        store.storage_cap(),
        store.object_cap(),
        http_verbs.as_ref().is_some_and(|c| c.webhooks.is_some()),
    );
    // ADR-0095: wire the SAME `EgressConfig` into the engine so
    // `host::llm::complete` can reach `egress::send` (D5/D6/D7) from inside a
    // verb invocation — a worker's own executor never gets this (mirrors
    // `set_secrets_backend`'s own comment: unreachable there, since `llm.complete`
    // refuses under a worker before this would ever be read, ADR-0095 D7).
    if let Some(cfg) = egress.clone() {
        wexec.set_egress_config(cfg);
    }
    // Register host extensions (native verbs; ADR-0052) before the executor is moved
    // into the `Executor` arc — the same builder the worker uses. The custom HTTP
    // routes are taken out here for the parent's router (the worker serves no HTTP).
    let custom_routes = builder.take_routes();
    builder.apply(&wexec);
    // The secrets mount's `seal` (ADR-0087), pinned over what the store already indexed.
    let request_timeout_ms = env_u64_strict("RESTACT_REQUEST_TIMEOUT_MS", wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS)
        .map_err(|e| {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            BootError::refused(e)
        })?;
    wexec.set_request_deadline_ms(request_timeout_ms);
    crate::secrets::warn_shadowed_seal(&wexec.pin_configured_secret_seal());
    // An embedder's own verb of the reserved name would never run, so the start is refused.
    if let Some(route) = wexec.registry().reserved_natives().first() {
        let line = format!(
            "fatal: the native verb {route} uses the name seal, which is reserved while RESTACT_SECRETS_MOUNT is set"
        );
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
        return Err(BootError::refused(line));
    }
    // ADR-0118 D11: the registry the boot line counts, taken here, before the executor moves.
    let precedence_registry = wexec.registry().clone();
    // The event bus (ADR-0039) is owned by the executor; grab a handle before
    // `wexec` is moved into the `Executor` arc so the SSE endpoint can tail the
    // same bus the in-process verbs publish to (and the host auto-publishes to).
    let event_bus = wexec.event_bus();
    // ADR-0050: wire the cross-node event transport onto the bus BEFORE bootstrap (so
    // bootstrap publishes are written to the shared event_log). No-op in-process. The
    // LISTEN loops are started later (after bootstrap + AppState), via `listeners`.
    if let Some(t) = &event_transport {
        event_bus.set_transport(t.clone());
    }

    // Isolation backend (ADR-0019): RESTACT_ISOLATION=process runs each invocation in
    // a worker subprocess. The worker reaches the verbs through a durable backend it
    // re-opens per request — a filesystem data dir, OR (ADR-0050 Phase 8) the same
    // PostgreSQL database as the parent (the worker inherits RESTACT_DATABASE_URL and
    // shares the backend, so its capability writes serialize cluster-wide for free).
    let pg_active = cfg!(feature = "postgres") && pg_url.is_some();
    let isolate = match std::env::var("RESTACT_ISOLATION") {
        Ok(v) if v == "process" => true,
        Err(std::env::VarError::NotPresent) => false,
        Ok(v) if v.is_empty() => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION is set but empty; set it to `process`, or unset it to run in-process"
            );
            return Err(BootError::refused(
                "RESTACT_ISOLATION is set but empty; set it to `process`, or unset it to run in-process",
            ));
        }
        Ok(v) => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION={v} is not a known value; set it to `process`, or unset it to run in-process"
            );
            return Err(BootError::refused(format!(
                "RESTACT_ISOLATION={v} is not a known value; set it to `process`, or unset it to run in-process"
            )));
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            tracing::error!(
                target: telemetry::facade::TARGET_BOOT,
                "fatal: RESTACT_ISOLATION is not valid UTF-8; set it to `process`, or unset it to run in-process"
            );
            return Err(BootError::refused(
                "RESTACT_ISOLATION is not valid UTF-8; set it to `process`, or unset it to run in-process",
            ));
        }
    };
    if isolate && data_dir.is_none() && !pg_active {
        tracing::error!(
            target: telemetry::facade::TARGET_BOOT,
            "fatal: RESTACT_ISOLATION=process needs a durable store: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL, or unset RESTACT_ISOLATION to run in-process"
        );
        return Err(BootError::refused("RESTACT_ISOLATION=process needs a durable store: set RESTACT_DATA_DIR or RESTACT_DATABASE_URL, or unset RESTACT_ISOLATION to run in-process"));
    }
    let process_isolation = isolate;
    let served = site_checks::registry::Served { process_isolation };
    let site_checks =
        site_checks::registry::SiteRegistry::build_timed(&builder.site_checks, served, builder.site_check_time_ms)
            .map_err(|e| {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                BootError::refused(e)
            })?;
    wexec.set_site_checks(site_checks.clone());
    // A junk value refuses boot in either executor mode; the mode only acts under process isolation.
    let confinement_mode = match std::env::var(confine::VARIABLE) {
        Ok(v) => confine::ConfinementMode::parse(Some(&v), process_isolation),
        Err(std::env::VarError::NotPresent) => confine::ConfinementMode::parse(None, process_isolation),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{} is not valid UTF-8", confine::VARIABLE)),
    }
    .map_err(|e| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        BootError::refused(e)
    })?;
    let exec: Arc<dyn Executor> = if process_isolation {
        println!("isolation: per-request worker process{}", if pg_active { ", postgresql-backed" } else { "" });
        telemetry::facade::set_isolation_posture("process");
        // Boot decides here; each worker applies the plan to itself before it runs anything (`worker.rs`).
        let plan = boot::plan_worker_confinement(
            confinement_mode,
            data_dir.as_deref(),
            if pg_active { pg_url.as_deref() } else { None },
            wexec.compile_cache_root(),
        )?;
        let worker_confinement = boot::confirm_worker_confinement(confinement_mode, plan)?;
        // `None` is how the parent says "I run the PostgreSQL backend" (restact#255): the
        // worker then inherits `RESTACT_DATABASE_URL`; with a directory it is stripped.
        let mut pe = process_exec::ProcessExecutor::for_boot(wexec, if pg_active { None } else { data_dir.clone() })?;
        pe.set_confinement(worker_confinement);
        Arc::new(pe)
    } else {
        telemetry::facade::set_isolation_posture("in-process");
        Arc::new(wexec)
    };

    // Auth: a configured HS256 secret enables bearer-JWT validation; otherwise
    // the host is anonymous-only (open), preserving the spike's behavior.
    println!(
        "auth: {}",
        if jwt_secret.is_some() { "HS256 bearer tokens" } else { "anonymous-only (set RESTACT_JWT_SECRET)" }
    );
    // Trusted forwarded identity (ADR-0026, Phase 1): a perimeter proxy that has
    // already authenticated the user forwards the identity in a header, consulted
    // ahead of the bearer path. Off unless the subject header name is set; the
    // value is trusted at face value (no signature), so only safe when restact is
    // exclusively reachable through that proxy.
    if let Some(h) = &trusted_headers.subject_header {
        println!(
            "auth: trusted identity header '{h}' enabled (Phase 1, no signature — \
             only safe behind a trusted proxy that sets/strips it)"
        );
    }
    // Generic OIDC / JWKS verification (ADR-0026 Phase 2): cryptographically
    // verify a forwarded RS256/ES256 bearer JWT against the issuer's JWKS,
    // consulted between the trusted header and the HS256 path. Enabled only when
    // issuer + JWKS URL + audience are all set (audience validation is
    // mandatory). A partial or unusable OIDC config refuses boot (fail closed,
    // restact#415): never a host with OIDC silently off.
    let oidc = oidc_cfg.map(|cfg| {
        // ADR-0100 D10: this boot banner printed the
        // configured issuer and JWKS URL verbatim on every successful OIDC
        // boot -- either can carry a `user:password@` userinfo (a loopback
        // `http://` JWKS URL is permitted for dev/test). Redact both before
        // they reach stdout; every other field here is a short fixed/operator
        // string with no credential shape.
        println!(
            "auth: OIDC/JWKS verification enabled (issuer '{}', aud '{}', header '{}', jwks '{}')",
            crate::telemetry::redact_url(&cfg.issuer),
            cfg.audience,
            cfg.header,
            crate::telemetry::redact_url(&cfg.jwks_url)
        );
        std::sync::Arc::new(oidc::OidcVerifier::from_config(&cfg))
    });
    // MOD-A2: the trusted forwarded-identity header is consulted FIRST and silently
    // wins over OIDC (and HS256). Warn when both are configured — a deployment that
    // expects OIDC to be authoritative would be quietly overridden by the unsigned,
    // spoofable header unless the perimeter proxy is the sole ingress.
    if trusted_headers.subject_header.is_some() && oidc.is_some() {
        tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "auth: WARNING — RESTACT_TRUSTED_IDENTITY_HEADER is consulted BEFORE OIDC and wins; the unsigned trusted header overrides the verified OIDC token. Only safe if the host is reachable solely via the proxy that sets/strips that header."
        );
    }
    // Reserved subjects from external identity sources (restact#325): the builder's
    // prefixes plus `RESTACT_RESERVED_SUBJECT_PREFIXES`, and the operator's relaxations of
    // the colon and whitespace rules. A bad value is fatal, never silently ignored.
    let subject_rules = {
        let rules = env_set("RESTACT_RESERVED_SUBJECT_PREFIXES")
            .and_then(|raw| {
                auth::parse_reserved_prefixes(raw.as_deref())
                    .map_err(|e| format!("RESTACT_RESERVED_SUBJECT_PREFIXES: {e}"))
            })
            .and_then(|env| auth::merge_reserved_prefixes(&builder.reserved_prefixes, env))
            .and_then(|prefixes| {
                env_set("RESTACT_EXTERNAL_SUBJECT_ALLOW")
                    .and_then(|raw| auth::parse_external_allow(raw.as_deref()))
                    .map(|allow| auth::SubjectRules { prefixes, allow })
            });
        match rules {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
                return Err(BootError::refused(e));
            }
        }
    };
    if let Some(line) = subject_rules.boot_line(oidc.is_some() || trusted_headers.subject_header.is_some()) {
        tracing::info!(target: telemetry::facade::TARGET_BOOT, "{line}");
    }
    // The optional remote MCP facet (ADR-0093 D1): off by default, a single env
    // gate mounts `/mcp` (`mcp_facet::mount`, called from `build_router` below)
    // and advertises the `mcp-facet` discovery token (`discovery.rs`) — both
    // read this SAME captured value so they can't drift from each other.
    let mcp_enabled = mcp_facet::enabled_from_env();
    println!("mcp facet: {}", if mcp_enabled { "on at /mcp" } else { "off (set RESTACT_MCP=1 to enable)" });
    // Object-binding policy (ADR-0030): whether deploying a verb on a not-yet-
    // existing object is a no-op (`implicit`) or is refused (`strict`).
    // Advertised in discovery; drives the deploy gate + DELETE cascade.
    match binding_reason {
        policy::BindingReason::Explicit if object_binding == ObjectBinding::Implicit && auth_configured => {
            // Stderr via tracing (worker stdout is sacred; this block is server-only).
            tracing::warn!(
                target: telemetry::facade::TARGET_BOOT,
                "warning: RESTACT_OBJECT_BINDING=implicit on a host with authentication configured: any caller can bind verbs, reserved accessors, lifecycle hooks and property declarations on objects it does not own; unset it to use the default strict. Under implicit binding the ancestor-creation guard does not check verb definitions"
            );
        }
        policy::BindingReason::UnrecognizedAnonymous | policy::BindingReason::UnrecognizedAuthenticated => {
            let raw = crate::egress::escape_field(raw_binding.as_deref().unwrap_or_default());
            if binding_reason == policy::BindingReason::UnrecognizedAuthenticated {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|strict); using strict (the default for an authenticated host)"
                );
            } else {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: RESTACT_OBJECT_BINDING='{raw}' is not recognized (expected implicit|strict); using implicit"
                );
            }
        }
        _ => {}
    }
    println!("object binding: {}", object_binding.as_str());
    // Accessor dispatch (ADR-0031): a bare-object CRUD request dispatches to a
    // defined accessor verb. On by default; `RESTACT_ACCESSOR_DISPATCH=off|0|false`
    // forces stored-data serving even when an accessor is deployed.
    let accessor_dispatch = env_opt("RESTACT_ACCESSOR_DISPATCH")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
        .unwrap_or(true);
    println!("accessor dispatch: {}", if accessor_dispatch { "on" } else { "off" });
    // Lifecycle hooks (ADR-0035/0039): a successful bare-object data-plane mutation
    // fires the object's `on{Create,Change,Delete}` hook verb (if deployed) under
    // registrant authority (the hook verb's owner, not the triggering caller) and
    // auto-publishes the event to the bus for SSE subscribers, best-effort and
    // depth-capped. On by default (inert until a hook is deployed);
    // `RESTACT_LIFECYCLE_HOOKS=off|0|false` disables server-initiated invocation.
    let lifecycle_hooks = env_opt("RESTACT_LIFECYCLE_HOOKS")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no"))
        .unwrap_or(true);
    println!("lifecycle hooks: {}", if lifecycle_hooks { "on" } else { "off" });
    // Operator clean-reset (ADR-0047): OFF unless RESTACT_ADMIN_RESET names the
    // subject matchers admitted to POST /admin/reset. Reuses the one canonical
    // matcher vocabulary; `owner`/`prop:` have no meaning here (there is no
    // resource context) and any unparseable token leaves the feature OFF —
    // fail-closed, never half-configured.
    let reset_policy = policy::parse_admin_matchers("RESTACT_ADMIN_RESET");
    match &reset_policy {
        Some(subs) => {
            println!("admin reset: on for [{}] (POST /admin/reset)", policy::render_subjects(subs).join(", "));
            // Only `sub:` entries hold host-wide (root-scope) authority; any other matcher
            // admits /admin/reset alone.
            if let Some(line) = crate::management::root_scope_operator_line(subs, auth_configured) {
                tracing::info!(target: telemetry::facade::TARGET_BOOT, "{line}");
            }
        }
        None => println!("admin reset: off (RESTACT_ADMIN_RESET unset or refused)"),
    }
    // Operator reown (ADR-0111 D3): OFF unless RESTACT_ADMIN_REOWN names `sub:` matchers only
    // (no `public`/`role:`/..., no `sub:anonymous`) AND authentication is configured. A
    // non-empty but refused value prints one boot `warning:` and leaves the route off.
    let reown_policy = {
        let raw = env_opt("RESTACT_ADMIN_REOWN");
        match policy::parse_reown_matchers(raw.as_deref(), auth_configured) {
            Ok(subs) => {
                println!(
                    "admin reown: on for [{}] (POST /admin/reown; X-Restact-Operator-Exempt for direct creates)",
                    policy::render_subjects(&subs).join(", ")
                );
                Some(subs)
            }
            Err(reason) => {
                println!("admin reown: off (RESTACT_ADMIN_REOWN unset or refused)");
                if let Some(raw) = raw.as_deref().filter(|r| !r.trim().is_empty()) {
                    let raw = crate::egress::escape_field(raw);
                    let reason = crate::egress::escape_field(&reason);
                    tracing::warn!(
                        target: crate::telemetry::facade::TARGET_BOOT,
                        "warning: RESTACT_ADMIN_REOWN='{raw}' refused: {reason}; the feature stays OFF"
                    );
                }
                None
            }
        }
    };
    if creation_allow.is_some() && !wasm_exec::policy_inheritance_from_env() {
        tracing::info!(
            target: telemetry::facade::TARGET_BOOT,
            "creation list: policy inheritance is off, so RESTACT_CREATION_ALLOW decides every creation"
        );
    }
    // Ahead of the guard line, so whoever has read that line has this one.
    if auth_configured {
        println!("objects: a new object is readable by its owner only; $policy.read shares it, and inherit [\"read\"] on a folder shares what is below it");
    }
    // The ancestor-creation guard's posture (restact#292), one line beside the binding and reown ones.
    if ancestry_guard.is_on() {
        let exemption = match &reown_policy {
            Some(subs) => format!("[{}] (RESTACT_ADMIN_REOWN)", policy::render_subjects(subs).join(", ")),
            None => "none (RESTACT_ADMIN_REOWN unset)".to_string(),
        };
        println!(
            "ancestor-creation guard: on ({} binding{}); operator exemption: {exemption}",
            object_binding.as_str(),
            if object_binding.is_coupled() { "" } else { ", objects only" },
        );
    } else {
        println!("ancestor-creation guard: off (no authentication configured)");
    }
    // Durable checkpoints (ADR-0048): the manual endpoint is gated like reset
    // (same matcher vocabulary, fail-closed); snapshots default to
    // `<data-dir>/snapshots` (an in-memory store dumps under the temp dir —
    // diagnostics only, nothing durable to snapshot).
    let checkpoint_policy = policy::parse_admin_matchers("RESTACT_ADMIN_CHECKPOINT");
    let checkpoint_dir = checkpoint_dir_setting(data_dir.as_deref());
    if let (Some(dir), false) = (data_dir.as_deref(), pg_active) {
        crate::boot::refuse_checkpoint_dir_under_store(dir, &checkpoint_dir)?;
    }
    // A copy cut off by an earlier run left `.partial-*` behind; none can be running yet. Only a
    // filesystem-store host owns its checkpoint directory (the data-dir lock makes it the sole
    // writer); an in-memory host dumps under a shared temp path and must not sweep it.
    if data_dir.is_some() && !pg_active {
        checkpoint::remove_stale_partials(&checkpoint_dir);
    }
    match &checkpoint_policy {
        Some(subs) => println!(
            "admin checkpoint: on for [{}] → {} (POST /admin/checkpoint)",
            policy::render_subjects(subs).join(", "),
            checkpoint_dir.display()
        ),
        None => println!("admin checkpoint: off (RESTACT_ADMIN_CHECKPOINT unset)"),
    }
    // Operator-supplied OpenAPI base document (ADR-0055): `/openapi.json` merges
    // it with the live generated parts on every request (openapi_doc.rs). Absent
    // → exactly today's fully-generated document. A bad path or a parse failure
    // is FATAL at startup, mirroring the RESTACT_DATABASE_URL convention — a
    // broken base is an operator configuration mistake, caught immediately
    // rather than silently ignored or serving a stale/partial document.
    let openapi_base = match env_opt("RESTACT_OPENAPI_SPEC") {
        Some(path) => {
            let doc = match openapi_doc::load_openapi_base(&path) {
                Ok(doc) => doc,
                Err(e) => {
                    tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: cannot load RESTACT_OPENAPI_SPEC={path}: {e:#}");
                    return Err(BootError::refused(format!("cannot load RESTACT_OPENAPI_SPEC={path}: {e:#}")));
                }
            };
            println!("openapi: merging operator base spec from {path}");
            Some(doc)
        }
        None => None,
    };
    // `egress` was computed earlier (moved up, see the comment there)
    // so it could be wired into `wexec` before the executor moved into the
    // `Executor` arc; used here unchanged for the `AppState` field below.
    let boot_fatal = |e: String| {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        BootError::refused(e)
    };
    let boot_count = |key: &str, default: u64| env_count_strict(key, default).map_err(boot_fatal);
    // 0 = unbounded; a cap of 0 or above u32::MAX makes `POST /admin/reset` refuse, since it cannot hold the budget.
    let wasm_permits = boot_count("RESTACT_MAX_WASM_INFLIGHT", 256)?;
    let max_inflight = boot_count("RESTACT_MAX_INFLIGHT", 256)?;
    let body_budget = body_budget::from_env().map_err(boot_fatal)?;
    match &body_budget {
        Some(b) => {
            tracing::info!(target: telemetry::facade::TARGET_BOOT, "request-body budget: {} bytes", b.cap());
            if request_timeout_ms == 0 {
                tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_REQUEST_TIMEOUT_MS=0 turns the body deadline off; a client that stops sending mid-body keeps its share of RESTACT_MAX_INFLIGHT_BODY_BYTES until it disconnects");
            }
        }
        None => {
            tracing::info!(target: telemetry::facade::TARGET_BOOT, "request-body budget: off");
            tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_INFLIGHT_BODY_BYTES is off; buffered request bodies are bounded only by RESTACT_MAX_INFLIGHT and RESTACT_REQUEST_TIMEOUT_MS, and by nothing when either is 0");
        }
    }
    let response_budget = response_budget::from_env().map_err(boot_fatal)?;
    match &response_budget {
        Some(b) => {
            tracing::info!(target: telemetry::facade::TARGET_BOOT, "response budget: {} bytes", b.cap_bytes());
            if max_inflight == 0 || request_timeout_ms == 0 {
                tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_INFLIGHT=0 or RESTACT_REQUEST_TIMEOUT_MS=0 leaves the wait unbounded; an unsafe request whose response does not fit waits without a bound");
            }
        }
        None => {
            tracing::info!(target: telemetry::facade::TARGET_BOOT, "response budget: off");
            tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_INFLIGHT_RESPONSE_BYTES is off; response bodies held for slow readers are bounded only by RESTACT_MAX_CONNECTIONS times the largest response");
        }
    }
    let anonymous_slots = server::inflight::slots_from_env(max_inflight).map_err(boot_fatal)?;
    // restact#1026: junk in either per-principal cap refuses boot.
    let principal_inflight = principal_inflight::from_env(wasm_permits).map_err(boot_fatal)?;
    // Junk in the registration-write cap refuses boot.
    let registration_write_cap = registrations::write_cap_from_env().map_err(boot_fatal)?;
    // ADR-0175: junk in either blocking-read variable refuses boot, even when the share would be inactive.
    let (read_limit, read_share) = read_limiter::from_env().map_err(boot_fatal)?;
    // ADR-0166: the connection cap and deadlines, and the open-file raise that backs the cap; all
    // before the listener binds.
    let sse_streams = boot_count("RESTACT_MAX_SSE_STREAMS", 256)?;
    let sse_shares = principal_inflight::streams_from_env(sse_streams).map_err(boot_fatal)?;
    let probe_addr = listen::probe_bind_from_env(&bind_setting).map_err(boot_fatal)?;
    let conn_limits = listen::limits_from_env(process_isolation, wasm_permits, max_inflight, sse_streams, probe_addr)
        .map_err(boot_fatal)?;
    let probe_send_buffer = conn_limits.send_buffer;
    let claim_capacity = shared.claim_capacity();
    // One watch stops both accept loops, ends the event streams and refuses requests that have not started.
    let (stop_tx, draining) = tokio::sync::watch::channel(false);
    let state = Arc::new(AppState {
        draining: draining.clone(),
        max_route_bytes,
        public_origin,
        host_allowlist,
        cors_origins: cors_origins.clone(),
        // ADR-0109 D12: the boot's resolved liveness (switch not off AND able to
        // sign), the same value the executor and the workers were given.
        delegation_enabled,
        exec,
        jwt_secret,
        jwt_max_ttl,
        trusted_headers,
        subject_rules,
        oidc,
        // HTTP-layer shared state (idempotency + async ops) behind the SharedState
        // seam (ADR-0050) — the PG-backed `shared` when clustered, else in-process.
        shared,
        // The SAME coordinator the executor uses (ADR-0050), so the schedule loop
        // claims a due schedule through the same backend (single-fire on PostgreSQL).
        coordinator,
        // The SAME store the executor + registrations use — held directly for the
        // `/readyz` probe and the discovery `admin-checkpoint` gate (ADR-0050).
        store: store.clone(),
        event_bus,
        // M2: bound concurrently-running wasm independently of the HTTP request.
        // Default 256 (≤ tokio's default 512-thread blocking pool); 0 → unbounded.
        wasm_limiter: Arc::new(tokio::sync::Semaphore::new(match wasm_permits {
            0 => tokio::sync::Semaphore::MAX_PERMITS,
            n => n,
        })),
        wasm_permits,
        reset_policy,
        reown_policy,
        checkpoint_policy,
        checkpoint_dir,
        checkpoint_seq: AtomicU64::new(0),
        admin_lock: crate::app_state::AdminLock::default(),
        reset_gate: Default::default(),
        openapi_base,
        // M5: bound concurrent SSE subscriptions (default 256; 0 → unbounded).
        sse_limiter: Arc::new(tokio::sync::Semaphore::new(match sse_streams {
            0 => tokio::sync::Semaphore::MAX_PERMITS,
            n => n,
        })),
        sse_shares: Arc::new(sse_shares),
        object_binding,
        accessor_dispatch,
        lifecycle_hooks,
        events_enabled: events_enabled(),
        process_isolation,
        // Prefix-inherited object policy (ADR-0062): the discovery advert, from the
        // same env source the engine's resolver reads, so they can't disagree.
        policy_inheritance: crate::wasm_exec::policy_inheritance_from_env(),
        // Governed creation (ADR-0085): the discovery advert, from the same env
        // source the engine's gate reads, so they can't disagree.
        governed_creation: crate::wasm_exec::governed_creation_from_env(),
        ancestry_guard: ancestry_guard.is_on(),
        // ADR-0087 D3/D7: the secrets mount pattern, from the SAME env source
        // the engine's `ExecCtx::secrets_mount_pattern` reads (and, transitively,
        // whether the boot-verified backend was actually opened above) — so
        // discovery's `secrets-management` token and the data plane's own mount
        // check can't drift from the engine or from each other.
        secrets_mount: crate::secrets::secrets_mount_pattern_from_env(),
        // Schedules/subscriptions (ADR-0045): registry reloaded from the SAME
        // store the executor persists to (`registrations.json` beside
        // `deployments.json`), bounds from env.
        regs: Arc::new(
            registrations::RegState::from_env(store.clone(), wasm_permits as u64)
                .with_write_cap(registration_write_cap)
                .with_allow(registration_allow),
        ),
        sub_token_mint_rate: sub_tokens::MintRateLimiter::new(),
        grant_write_rate: sub_tokens::MintRateLimiter::new(),
        sub_tokens_enabled,
        mcp_enabled,
        // ADR-0087 D3 / ADR-0094 D4: the SAME boot-verified backend handle the
        // engine got above, so the splice resolves through one backend and one
        // boot check — and only ever in this process.
        secrets_backend: secrets_backend.clone(),
        secret_lookup,
        webhook_keys,
        principal_inflight: Arc::new(principal_inflight),
        claim_limiter: Arc::new(claim_limiter::ClaimLimiter::new(claim_capacity)),
        accepted_ops: crate::accepted_ops::AcceptedOps::new(),
        read_limiter: Arc::new(read_limiter::ReadLimiter::new(read_limit, read_share, read_limiter::READ_WAIT)),
        body_budget,
        response_budget,
        ready_ping: Default::default(),
        // ADR-0094 D8: `None` unless the interlock above admitted the feature.
        // Discovery's token and `RouteContext::mediated_call` both read THIS
        // field, so the advert can never drift from the behavior.
        egress,
        http_verbs,
        site_checks,
    });

    // The install layout (release.md 5.1) is fixed for the process; say which one this is before
    // the startup wiring reads it through `BootPaths::from_env`.
    match install_layout::layout() {
        install_layout::Layout::Installed { share } => println!("layout: installed (share {})", share.display()),
        install_layout::Layout::Checkout { cwd, why } => {
            println!("layout: checkout (cwd {})", cwd.display());
            if let Some(why) = why {
                tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: install layout is checkout: {why}");
            }
        }
    }

    // Startup wiring (the JS/Python runners, then the `RESTACT_SEED_DIRS` seeds). The operator clean-reset
    // (ADR-0047) runs the same two steps, without the check on required tiers.
    if let Err(e) = bootstrap_all(&state, &required_tiers) {
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
        return Err(BootError::refused(e));
    }
    if let Some(cfg) = &state.http_verbs {
        crate::http_verb::request::warn_lowered_ceiling(&state.exec.descriptors(), &cfg.ceiling, &cfg.deny);
    }
    // ADR-0227 D7: after the seeds, so the count holds every stored verb.
    if let Some((line, routes)) =
        author_boot_line(state.exec.trusted_authors(), state.auth_configured(), &state.exec.descriptors())
    {
        tracing::info!(target: telemetry::facade::TARGET_BOOT, "{line}");
        for route in routes {
            tracing::info!(target: telemetry::facade::TARGET_BOOT, "  {route}");
        }
    }
    // The runners are registered and pinned: eviction turns on and the cache is brought under its cap
    // (ADR-0172 D5, D6).
    if let Some(hold) = compile_hold {
        hold.boot_pass();
    }
    tracing::info!(
        target: telemetry::facade::TARGET_BOOT,
        "loaded components: up to {loaded_bound} bytes per process; runners pinned: {} bytes",
        pinned_bytes()
    );
    // Boot's compiles are done: from here a child compiles on one thread.
    compile_parallel.store(false, std::sync::atomic::Ordering::Relaxed);

    // The runners are code blobs again now, so every stored blob that no row, deployment or runner
    // names is a leftover (an overwrite or crash before blobs were reclaimed, a snapshot's orphans).
    // No other process exists yet, hence no pin.
    match state.store.reclaim_unreferenced_blobs() {
        Ok(r) if r.blobs > 0 => tracing::info!(
            target: telemetry::facade::TARGET_BOOT,
            "reclaimed {} unreferenced blobs ({} bytes)",
            r.blobs,
            r.bytes
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            target: telemetry::facade::TARGET_BOOT,
            "warning: cannot reclaim unreferenced blobs: {e}"
        ),
    }

    // Cross-node sync (ADR-0050): start this node's PostgreSQL LISTEN loops — event
    // fan-out, deployment-registry propagation, and registration (schedule/subscription)
    // reconcile — so a publish/deploy/registration on any PEER node converges here. No-op
    // (absent) in-process. Started AFTER bootstrap so this node's own bootstrap writes
    // don't round-trip through it (each loop reconciles from the shared store on connect).
    if let Some(spawn_listeners) = listeners {
        spawn_listeners(state.event_bus.clone(), state.exec.clone(), state.regs.clone());
    }

    // Schedules + subscriptions firing loops (ADR-0045). The schedule timer
    // sweeps ~1s for due schedules (RESTACT_DISABLE_SCHEDULES kills it +
    // registration); subscription delivery tails the event bus's global tap
    // (killed with everything else by RESTACT_DISABLE_EVENTS). Each firing runs
    // through the Executor seam under the registrant's attenuated authority.
    if state.regs.schedules_enabled {
        println!("schedules: on (RESTACT_DISABLE_SCHEDULES=1 to disable)");
        registrations::spawn_schedule_loop(state.clone());
    } else {
        println!("schedules: off (RESTACT_DISABLE_SCHEDULES)");
    }
    if state.events_enabled {
        registrations::spawn_subscription_loop(state.clone());
    }
    // Replay-floor tombstones that can no longer withhold anything (ADR-0158 D4): swept at boot, then hourly.
    // Whether or not events are served, since a delete writes one either way.
    replay_floor::spawn_sweeper(state.store.clone(), state.event_bus.clone(), state.coordinator.clone());
    // Interval checkpoints (ADR-0048): inert unless
    // RESTACT_CHECKPOINT_INTERVAL_SECS is a positive integer.
    // Set right after the shutdown signal, so no interval tick starts a checkpoint once the host
    // is stopping (ADR-0125 D5).
    let (checkpoint_stop_tx, checkpoint_stop_rx) = tokio::sync::watch::channel(false);
    checkpoint::spawn_checkpoint_loop(state.clone(), checkpoint_stop_rx);

    // Captured BEFORE `state` moves into `build_router` below — `cors_layer`
    // needs both to fully verify a sub-token bearer (H2), the same source
    // `authenticate_request` itself reads.
    let cors_jwt_secret = state.jwt_secret.clone();
    let cors_jwt_max_ttl = state.jwt_max_ttl;
    let state_host_configured = state.host_allowlist.is_configured();
    let state_auth_configured = state.auth_configured();
    let admin_lock_for_shutdown = state.admin_lock.clone();
    let accepted_ops = state.accepted_ops.clone();
    let cors_trusted_headers = state.trusted_headers.clone();
    // Both read before `state` moves: the slot step classifies under the router's own delegation
    // answer, and the shares take the budget the state holds.
    let grants_live = grants::delegation_live(&state);
    let slot_state = state.clone();
    let cors_features = crate::discovery::advertised_features(&state);
    let cors_hosts = state.host_allowlist.clone();
    log_anonymous_shares(state_auth_configured, anonymous_slots, max_inflight, slot_state.body_budget.as_deref());
    log_read_limit(state_auth_configured, read_limit, read_share, wasm_permits);
    let probe_app =
        probe_addr.map(|_| crate::server::router::build_probe_router(state.clone(), std::time::Duration::from_secs(5)));
    let app = build_router_with(state, custom_routes);

    // Outer hardening layers (env-tunable; 0 disables). The concurrency cap is
    // applied outside the timeout so excess requests queue before any work; the timeout
    // bounds total client-visible request time (the in-process backend otherwise
    // relies solely on the per-verb epoch deadline). BP-M1.
    let app = if request_timeout_ms > 0 {
        // A custom timeout instead of tower_http's blanket one, so a long-lived SSE
        // subscribe (a bare-object GET with Accept: text/event-stream, ADR-0039) is
        // EXEMPT from the deadline — otherwise the outer timeout would cut it every
        // RESTACT_REQUEST_TIMEOUT_MS (a browser EventSource reconnects, but it
        // churns). The exemption is scoped to the actual subscribe path
        // (`is_sse_subscribe`, M2.1) so a verb invocation can't bypass the deadline
        // by spoofing the Accept header. Everything else is bounded (504 on elapse).
        let dur = std::time::Duration::from_millis(request_timeout_ms);
        // M2: only exempt the SSE subscribe path when eventing is actually ENABLED.
        // With `RESTACT_DISABLE_EVENTS` set, an `Accept: text/event-stream` GET falls
        // through to accessor/data-plane handling instead of a long-lived stream, so
        // it MUST stay bounded by the request timeout like any other request.
        let events_on = events_enabled();
        app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| async move {
                // restact#215(a): a HARD deadline on the whole request-body transfer, on
                // EVERY route including the SSE-subscribe shape that is exempt from the
                // timeout below (`handle_act` still buffers its body, so a trickled body
                // would otherwise hold a global concurrency permit indefinitely).
                // A cut body is flagged so the response is the 408 `timeout` problem, not the 400 of an
                // unreadable body.
                let body_cut = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let req = req.map({
                    let body_cut = body_cut.clone();
                    move |b| {
                        use http_body_util::BodyExt;
                        axum::body::Body::new(tower_http::timeout::DeadlineBody::new(dur, b).map_err(move |e| {
                            if e.is::<tower_http::timeout::TimeoutError>() {
                                body_cut.store(true, std::sync::atomic::Ordering::Relaxed);
                            }
                            e
                        }))
                    }
                });
                // The body deadline above still applies to an exempt route.
                let exempt_admin = admin_exempt_from_request_timeout(req.method(), req.uri().path());
                let mut req = req;
                if !(exempt_admin || (events_on && is_sse_subscribe(&req))) {
                    // The deploy sizes its wait for a compile slot and its child to what is left of this.
                    req.extensions_mut().insert(compile_cache::sched::RequestDeadline(std::time::Instant::now() + dur));
                }
                let mut outer_elapsed = false;
                let resp = if exempt_admin || (events_on && is_sse_subscribe(&req)) {
                    next.run(req).await
                } else {
                    match tokio::time::timeout(dur, next.run(req)).await {
                        Ok(resp) => resp,
                        Err(_) => {
                            outer_elapsed = true;
                            crate::http_util::deadline_problem()
                        }
                    }
                };
                // A body still arriving when the outer deadline also elapsed is still a body cut.
                if body_cut.load(std::sync::atomic::Ordering::Relaxed)
                    && (outer_elapsed || resp.status().is_client_error())
                {
                    return problem(
                        StatusCode::REQUEST_TIMEOUT,
                        "timeout",
                        "request body exceeded the deadline".into(),
                        "/act",
                    );
                }
                resp
            },
        ))
    } else {
        app
    };
    let app = if max_inflight > 0 {
        app.layer(server::inflight::layer(
            slot_state,
            server::inflight::InflightLimits { permits: max_inflight, anonymous: anonymous_slots },
            grants_live,
        ))
    } else {
        app.layer(axum::middleware::from_fn_with_state(draining, server::inflight::refuse_while_draining))
    };
    // Cross-Origin Resource Sharing (ADR-0041). OFF by default: with no
    // `RESTACT_CORS_ALLOW_ORIGIN` the host emits no CORS headers, preserving the
    // same-origin-only posture. Enable it ONLY when a browser client served from
    // another origin must call the API directly: the playground (examples/playground)
    // is one, so `make run` sets RESTACT_CORS_ALLOW_ORIGIN to its origins. Safe to enable
    // because the host authenticates with bearer tokens, not ambient cookies: we
    // never set `allow_credentials`, so no credentials are reflected and CORS
    // grants no new authority (an attacker page could already make these requests
    // from a non-browser client — CORS only governs whether a *browser* lets the
    // page read the response). `*` therefore stays legal.
    // Outside the deadline and slot layers, so their refusals carry the fields too and an answered preflight takes no
    // slot (ADR-0213).
    let cors =
        cors_layer(&cors_origins, cors_jwt_secret, cors_trusted_headers, cors_jwt_max_ttl, &cors_features, &cors_hosts);
    let app = if let Some(cors) = cors { app.layer(cors) } else { app };

    // ADR-0165 D11: outermost, so a response the layers above build themselves (the body-deadline
    // 408, the outer 504, a CORS preflight) announces the close of an unread body too.
    let app = app.layer(axum::middleware::from_fn(crate::unread_body::layer));
    // ADR-0187: outside the deadline and slot layers too, so a 504 built there after dispatch applied the scope still echoes it;
    // a 408 or a refusal before dispatch has applied none and carries none.
    let app = app.layer(axum::middleware::from_fn(crate::write_scope::echo_layer));

    // Bind address is configurable (default localhost-only, preserving the safe
    // default); set RESTACT_BIND=0.0.0.0:8080 to expose beyond localhost.
    let addr = bind_setting;
    // A host name that resolves to several addresses would bind only the first one that works and
    // skip the rest silently (restact#555), so it is refused; an IP literal resolves to one address.
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host(&addr).await?.collect();
    let bind_to = match single_bind_address(&addr, &resolved) {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    let listener = tokio::net::TcpListener::bind(bind_to).await?;
    // ADR-0117 D2, authoritative: the address actually bound (covers a name such as
    // `localhost:8080`), before the boot line and before serving.
    if origin_guard::bind_requires_allowlist(&listener.local_addr()?) && !state_host_configured {
        let line = origin_guard::bind_refusal(&addr);
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
        return Err(BootError::refused(line));
    }
    // restactd#998, authoritative: the address bound and the authentication the host parsed.
    if origin_guard::unauthenticated_bind_refused(
        &listener.local_addr()?,
        state_auth_configured,
        allow_unauthenticated_bind,
    ) {
        let line = origin_guard::unauthenticated_bind_refusal(&addr);
        tracing::error!(target: telemetry::facade::TARGET_BOOT, "{line}");
        return Err(BootError::refused(line));
    }
    if origin_guard::bind_requires_allowlist(&listener.local_addr()?) && !state_auth_configured {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "{}", origin_guard::unauthenticated_bind_warning(&listener.local_addr()?));
    }
    // Report the address the OS ACTUALLY bound, via
    // `listener.local_addr()`, never the configured `addr` string verbatim. For a canonical IP
    // literal with a fixed port (`127.0.0.1:8080`, `[::1]:8080`) the two print byte-identically
    // (pinned by `f_port_fixed_bind_boot_line_is_byte_identical_to_today`). A host name that
    // resolves to one address (`RESTACT_BIND=somehost:8080`) is bound as that address, and the line
    // prints that address; a name with several addresses is refused above. `<host>:0` asks the OS
    // for a port, so printing the literal `:0` back would be a port no caller could dial.
    let bound_addr = listener.local_addr()?;
    // A bind failure refuses to start, like the main bind. Bound before serving so a taken port is
    // found at boot.
    let probe_listener = match probe_addr {
        Some(a) => match tokio::net::TcpListener::bind(a).await {
            Ok(l) => Some(l),
            Err(e) => {
                let line = format!("RESTACT_PROBE_BIND {a} could not be bound: {e}; refusing to start");
                tracing::error!(target: telemetry::facade::TARGET_BOOT, "fatal: {line}");
                return Err(BootError::refused(line));
            }
        },
        None => None,
    };
    // ADR-0118 D11: one boot line when same-level pairs resolve differently since D8. The count
    // runs off the serving path, on a blocking thread, and prints when it finishes; the audit
    // (`restactd audit ancestry`) lists the pairs.
    // Dropped when `serve` returns, before the runtime is, so a stop never waits for the count.
    let count_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _stop_count = StopOnDrop(count_stop.clone());
    tokio::task::spawn_blocking(move || {
        if let Some(flipped) = precedence_registry.precedence_change_count(&count_stop) {
            if flipped > 0 {
                tracing::warn!(
                    target: telemetry::facade::TARGET_BOOT,
                    "warning: {flipped} same-level pattern pairs are won by the leftmost literal where literal count alone would tie or pick the other route; run restactd audit ancestry to list them"
                );
            }
            // Last, so a reader that sees it has seen the warning (the tests wait on it).
            tracing::debug!(target: telemetry::facade::TARGET_BOOT, "precedence count finished: {flipped}");
        }
    });
    println!("REST:ACT host on http://{bound_addr}");
    if let Some(lock) = &data_dir_lock {
        lock.mark_serving();
    }
    // `run` holds the lock past this function (see `lock_out`), so the directory stays locked until the
    // drain is over; the shutdown future holds a second handle only to rewrite the holder text.
    let stopping_lock = data_dir_lock.clone();
    // The loop attaches the peer address as connect info: the delegation token endpoints rate-limit
    // per source address (ADR-0109 D3), and the TCP peer is the only source this host trusts.
    let (first_signal, second_signal) = shutdown_signals();
    let hurry = listen::when_set(second_signal.clone());
    let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
    let (serving, served) = tokio::sync::oneshot::channel::<()>();
    let main_loop = listen::serve_with_limits(
        listener,
        app,
        listen::ConnLimits { drain: Some(drain_deadline(request_timeout_ms)), ..conn_limits },
        Arc::new(listen::ConnStats::default()),
        listen::when_stopped(stop_tx.subscribe()),
        listen::when_set(second_signal.clone()),
    );
    let probe_loop = match (probe_listener, probe_app) {
        (Some(l), Some(app)) => Some(listen::serve_with_limits(
            l,
            app,
            listen::probe_limits(probe_send_buffer),
            Arc::new(listen::ConnStats::default()),
            listen::when_stopped(stop_tx.subscribe()),
            listen::when_set(second_signal),
        )),
        _ => None,
    };
    let listeners =
        listen::serve_listeners(main_loop, probe_loop, stop_tx, listen::when_set(first_signal), move || {
            let _ = stopped_tx.send(tokio::time::Instant::now());
            let _ = checkpoint_stop_tx.send(true);
            if let Some(lock) = &stopping_lock {
                lock.mark_stopping();
            }
        });
    // Beside the connections' drain, not after it: a slow client must not extend the time in which operations start.
    let window =
        start_window(request_timeout_ms, env_u64("RESTACT_MAX_VERB_WALL_MS", wasm_exec::DEFAULT_MAX_VERB_WALL_MS));
    let wait_secs = drain_deadline(request_timeout_ms).as_millis().div_ceil(1000);
    let operations = async {
        let signalled = stopped.await.unwrap_or_else(|_| tokio::time::Instant::now());
        // A supervisor with a short grace period kills the host before the line below, so the first signal says it too.
        let waiting = accepted_ops.waiting();
        if waiting > 0 {
            tracing::warn!(target: telemetry::facade::TARGET_LIFECYCLE, "{waiting} accepted asynchronous operation(s) waiting to start at the stop; the host can need {wait_secs} s or more to run or settle them, and a host killed sooner can lose them");
        }
        let quiet = async {
            let _ = served.await;
        };
        // Logged when the door closes, not at the end: the process may be killed while a running operation is waited for.
        let closed_out = |unstarted: usize| {
            if unstarted > 0 {
                tracing::warn!(target: telemetry::facade::TARGET_LIFECYCLE, "{unstarted} accepted asynchronous operation(s) had not started at the stop and will not run; the host settles each as failed and releases its Idempotency-Key");
            }
        };
        accepted_ops.drain(signalled + window, hurry, quiet, closed_out).await
    };
    let (ended, ()) = tokio::join!(
        async {
            let ended = listeners.await;
            drop(serving);
            ended
        },
        operations
    );
    // ADR-0125 D5: a checkpoint task that is still copying finishes before the process exits. The
    // wait has no cap: the copy is blocking work the runtime waits for anyway.
    admin_lock_for_shutdown.wait_idle().await;
    println!("shutdown complete");
    match ended.faulted {
        Some(which) => Err(BootError::refused(format!("the {which} accept loop ended before shutdown"))),
        None => Ok(()),
    }
}

/// The one `ChildConfig` this host compiles through: the resolved limits and the mode the variables name.
pub(crate) fn host_child_config(
    exe: std::path::PathBuf,
    memory_mb: u64,
    cpu_seconds: u32,
    get: impl Fn(&str) -> Option<String>,
) -> crate::compile_child::ChildConfig {
    crate::compile_child::ChildConfig::new(exe)
        .memory_mb(memory_mb)
        .cpu_seconds(cpu_seconds)
        .domain(compile_child_domain(get))
}

/// The domain of the compile child this host spawns itself (ADR-0177): the isolation and confinement variables
/// through `child_domain`. A junk value reads as unset here; boot refuses it a few lines later.
pub(crate) fn compile_child_domain(get: impl Fn(&str) -> Option<String>) -> crate::compile_child::ChildDomain {
    let isolation = get("RESTACT_ISOLATION").is_some_and(|v| v == "process");
    crate::compile_child::child_domain(isolation, get(confine::VARIABLE).as_deref())
}

/// ADR-0164 D2/D5: read the compile limits, probe the compile child, log the ceiling, and compile uploads in a
/// child under a scheduler from here on. Returns the switch that lets boot's own compiles use the child's threads.
fn install_compile_ceiling(
    wexec: &mut WasmtimeExecutor,
    child_exe: Option<std::path::PathBuf>,
) -> Result<Arc<std::sync::atomic::AtomicBool>, BootError> {
    use crate::compile_child::{probe, CompileMode, ProbeMode};
    const TARGET: &str = telemetry::facade::TARGET_BOOT;
    let limits = match wasm_exec::CompileLimits::parse(|k| std::env::var(k).ok()) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(target: TARGET, "fatal: {e}");
            return Err(BootError::refused(e));
        }
    };
    // A named binary is resolved once, so the probe and every spawn run the file the probe checked.
    let exe = match child_exe {
        Some(p) => match std::fs::canonicalize(&p) {
            Ok(c) => c,
            Err(e) => {
                let text = format!("HostBuilder::compile_child_exe {}: {e}", p.display());
                tracing::error!(target: TARGET, "fatal: {text}");
                return Err(BootError::refused(text));
            }
        },
        None => match boot::running_exe() {
            Ok(p) => p,
            Err(e) => {
                let text = format!("cannot find this binary to run the compile child: {e}");
                tracing::error!(target: TARGET, "fatal: {text}");
                return Err(BootError::refused(text));
            }
        },
    };
    let (loose, tight) = boot::bend_probes(probe(&exe, ProbeMode::Loose), probe(&exe, ProbeMode::Tight));
    let report = loose.clone().ok();
    let platform = boot::Platform::current();
    let memory = match boot::decide_compile_probe(
        loose,
        tight,
        limits.allow_unenforced,
        platform,
        &wexec.engine_fingerprint(),
    ) {
        boot::ProbeDecision::Refuse { text, .. } => {
            tracing::error!(target: TARGET, "fatal: {text}");
            return Err(BootError::refused(text));
        }
        boot::ProbeDecision::BootUnenforced { warning, boot_line, .. } => {
            tracing::error!(target: TARGET, "{warning}");
            boot_line
        }
        boot::ProbeDecision::Boot { note } => {
            if let Some(n) = &note {
                tracing::info!(target: TARGET, "compile ceiling: {n}");
            }
            if platform == boot::Platform::MacOs {
                "not enforced on this platform".to_string()
            } else {
                "enforced".to_string()
            }
        }
    };
    let cfg = host_child_config(exe, limits.memory_mb, limits.cpu_seconds, |k| std::env::var(k).ok());
    let domain = crate::compile_child::describe_domain(cfg.domain_mode(), confine::kernel_abi());
    let (baseline_mb, oom_applied) =
        report.map_or((0, false), |r| (r.baseline_kib.div_ceil(1024), r.oom_score_adj == 1000));
    tracing::info!(
        target: TARGET,
        "compile ceiling: memory={} MiB ({memory}) cpu={} s concurrency={} baseline={baseline_mb} MiB oom_score_adj={} child domain={domain}",
        limits.memory_mb,
        limits.cpu_seconds,
        limits.concurrency,
        if oom_applied { "applied" } else { "NOT applied" },
    );
    if !oom_applied {
        tracing::warn!(target: TARGET, "warning: the compile child could not lower its oom_score_adj; an out-of-memory kill may pick the host before a compile");
    }
    // The strict reader the rest of boot uses, so a malformed value refuses here with the same line.
    let request_timeout_ms = env_u64_strict("RESTACT_REQUEST_TIMEOUT_MS", wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS)
        .map_err(|e| {
            tracing::error!(target: TARGET, "fatal: {e}");
            BootError::refused(e)
        })?;
    if request_timeout_ms > 0 && request_timeout_ms < u64::from(limits.cpu_seconds) * 1000 {
        tracing::warn!(
            target: TARGET,
            "warning: RESTACT_REQUEST_TIMEOUT_MS={request_timeout_ms} is below RESTACT_COMPILE_CPU_SECONDS={}; a compile near its CPU limit is cut by the request deadline first",
            limits.cpu_seconds
        );
    }
    wexec.set_compile_mode(CompileMode::Child(cfg));
    wexec.set_compile_scheduler(compile_cache::sched::Scheduler::new(limits.concurrency as usize, limits.cpu_seconds));
    let parallel = wexec.compile_parallel_flag();
    parallel.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(parallel)
}

/// How long a stopping host waits for its connections, from the signal: the longest a request may run, and 5 s for its
/// answer to go out. With the request timeout off its default stands in (ADR-0166).
pub(crate) fn drain_deadline(request_timeout_ms: u64) -> std::time::Duration {
    let ms = if request_timeout_ms == 0 { wasm_exec::DEFAULT_REQUEST_TIMEOUT_MS } else { request_timeout_ms };
    std::time::Duration::from_millis(ms).saturating_add(std::time::Duration::from_secs(5))
}

/// How long after the first signal the host still starts accepted operations: one that starts by then can use the whole
/// wall-clock ceiling and still end within the drain deadline (ADR-0166).
pub(crate) fn start_window(request_timeout_ms: u64, max_verb_wall_ms: u64) -> std::time::Duration {
    drain_deadline(request_timeout_ms).saturating_sub(std::time::Duration::from_millis(max_verb_wall_ms))
}

/// Two watches, set on the first and on the second SIGINT (Ctrl-C) or SIGTERM (container stop, k8s rollout): the first
/// starts the drain, the second ends it. The handlers are in place on return and live in one task, so a signal between the
/// two is not lost.
fn shutdown_signals() -> (tokio::sync::watch::Receiver<bool>, tokio::sync::watch::Receiver<bool>) {
    let (first_tx, first) = tokio::sync::watch::channel(false);
    let (second_tx, second) = tokio::sync::watch::channel(false);
    let mut signals = StopSignals::install();
    tokio::spawn(async move {
        signals.next().await;
        tracing::info!(target: telemetry::facade::TARGET_LIFECYCLE, "shutdown signal received; draining in-flight requests");
        let _ = first_tx.send(true);
        signals.next().await;
        tracing::info!(target: telemetry::facade::TARGET_LIFECYCLE, "second shutdown signal received; closing the connections still open");
        let _ = second_tx.send(true);
    });
    (first, second)
}

#[cfg(unix)]
struct StopSignals {
    term: Option<tokio::signal::unix::Signal>,
    int: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl StopSignals {
    fn install() -> Self {
        use tokio::signal::unix::{signal, SignalKind};
        Self { term: signal(SignalKind::terminate()).ok(), int: signal(SignalKind::interrupt()).ok() }
    }

    async fn next(&mut self) {
        async fn one(signal: &mut Option<tokio::signal::unix::Signal>) {
            match signal {
                Some(s) => {
                    s.recv().await;
                }
                None => std::future::pending().await,
            }
        }
        tokio::select! {
            () = one(&mut self.term) => {}
            () = one(&mut self.int) => {}
        }
    }
}

#[cfg(not(unix))]
struct StopSignals;

#[cfg(not(unix))]
impl StopSignals {
    fn install() -> Self {
        Self
    }

    async fn next(&mut self) {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
pub(crate) use super::listen::apply_send_buffer;

/// The two operator routes the request timeout does not cut, so that the caller gets the real result (an SSE
/// subscribe is exempt separately). A checkpoint's copy can outlast the timeout (ADR-0125 D5). The reset waits for
/// its compile lease up to one backstop and then reseeds (ADR-0164 D4); a refused or timed-out wait answers 503 itself.
pub(crate) fn admin_exempt_from_request_timeout(method: &axum::http::Method, path: &str) -> bool {
    method == axum::http::Method::POST && matches!(path, "/admin/checkpoint" | "/admin/reset")
}

/// The identity key and settings a server boots with (ADR-0173 D3). Quiet unless the host discloses real
/// identities, or has just created the key.
fn boot_identity(store: &dyn Store) -> Result<identity::IdentityConfig, String> {
    // Settings first, so a bad one refuses before anything is written.
    let (disclose, claims) = identity::settings_from_env()?;
    let mut fresh = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut fresh[..]).map_err(|e| format!("identity key: no randomness: {e}"))?;
    let boot = identity::resolve_boot_key(store, disclose, &fresh)?;
    if boot.created {
        tracing::info!(target: telemetry::facade::TARGET_BOOT, "identity key: created");
    }
    if disclose {
        let keyless = match (&boot.key, store.identity_key_id()) {
            (Some(_), _) => "",
            (None, Ok(Some(_))) => " (the identity key is lost)",
            (None, _) => " (this store has no identity key)",
        };
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_IDENTITY_DISCLOSE_REAL is on; verbs see real caller identities{keyless}");
    }
    Ok(identity::IdentityConfig { key: boot.key, disclose_real: disclose, claims })
}

/// The `blocking reads:` boot line (ADR-0175), and the warnings for an unbounded or crowded blocking pool.
fn log_read_limit(authenticated: bool, limit: Option<usize>, share: Option<usize>, wasm_permits: usize) {
    /// Tokio's default blocking-thread ceiling, which the host's runtime keeps.
    const BLOCKING_THREADS: usize = 512;
    let Some(n) = limit else {
        tracing::info!(target: telemetry::facade::TARGET_BOOT, "blocking reads: off");
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_BLOCKING_READS is off; store reads for listings, metadata, discovery and the OpenAPI document are bounded only by the 512-thread blocking pool");
        return;
    };
    let share = match (authenticated, share) {
        (false, _) => "inactive (no authentication configured)".to_string(),
        (true, Some(s)) => format!("{s} of {n}"),
        (true, None) => "off".to_string(),
    };
    tracing::info!(target: telemetry::facade::TARGET_BOOT, "blocking reads: {n}; anonymous share: {share}");
    if wasm_permits == 0 || wasm_permits.saturating_add(n) >= BLOCKING_THREADS {
        tracing::warn!(target: telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_WASM_INFLIGHT plus RESTACT_MAX_BLOCKING_READS reaches the 512-thread blocking pool; other blocking work can queue behind them");
    }
}

/// The `anonymous shares:` boot line: each share against its parent, or `off` / `inactive`.
fn log_anonymous_shares(
    authenticated: bool,
    slots: Option<usize>,
    permits: usize,
    budget: Option<&body_budget::BodyBudget>,
) {
    let line = if !authenticated {
        "anonymous shares: inactive (no authentication configured)".to_string()
    } else {
        let requests = match (slots, permits) {
            (_, 0) => "inactive".to_string(),
            (Some(n), p) => format!("{n} of {p} requests"),
            (None, _) => "off".to_string(),
        };
        let bytes = match budget {
            None => "inactive".to_string(),
            Some(b) => match b.share_cap() {
                Some(n) => format!("{n} of {} request-body bytes", b.cap()),
                None => "off".to_string(),
            },
        };
        format!("anonymous shares: {requests}; {bytes}")
    };
    tracing::info!(target: telemetry::facade::TARGET_BOOT, "{line}");
}
