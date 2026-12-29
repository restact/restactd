//! The route table: router assembly, the fixed-route Allow lists and the readiness probe.

use crate::server::dispatch;
use crate::*;

/// The probe listener's router (ADR-0166): `/healthz` and `/readyz` only, the same handlers and
/// method answers as the main router, with a handler deadline since `/readyz` runs a store check.
pub(crate) fn build_probe_router(state: Arc<AppState>, handler_timeout: std::time::Duration) -> axum::Router {
    let probe_routes = |h: axum::routing::MethodRouter<Arc<AppState>>| {
        h.options(|| async { options_response(PROBE_METHODS) }).fallback(|| async { not_allowed(PROBE_METHODS) })
    };
    axum::Router::new()
        .route("/healthz", probe_routes(get(healthz)))
        .route("/readyz", probe_routes(get(readyz)))
        .with_state(state)
        // ADR-0187: a probe takes no write scope, so the field is refused `400` here as on any other route.
        .layer(axum::middleware::from_fn(crate::write_scope::gate_layer))
        .layer(axum::middleware::from_fn(bodyless_length_middleware))
        .layer(tower_http::timeout::TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, handler_timeout))
        // ADR-0165 D11: outermost, as in `serve()`.
        .layer(axum::middleware::from_fn(crate::unread_body::layer))
}

/// Build the application router and bind the shared state. Extracted from `main`
/// so the in-crate HTTP tests can drive the exact same route table + dispatch
/// via `ServiceExt::oneshot` without binding a socket. The outer hardening layers
/// (request timeout, global concurrency cap) wrap the value `main` gets back.
/// Readiness probe (ADR-0050 / review 4B-H3): 200 when the backing store is reachable,
/// 503 when it is not — so a load balancer / k8s readiness probe drains a node whose
/// PostgreSQL link is down instead of routing requests it would fail-open. The store ping
/// is synchronous (it bridges to sqlx), so run it off the reactor.
async fn readyz(State(state): State<Arc<AppState>>) -> Response {
    use futures_util::FutureExt as _;
    // A probe that arrives while a ping runs awaits it, so a probe flood holds one blocking thread
    // and one pool connection; the ping outlives any waiter that leaves.
    let ping = {
        let mut slot = state.ready_ping.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(running) if !running.done.load(std::sync::atomic::Ordering::SeqCst) => running.result.clone(),
            _ => {
                let store = state.store.clone();
                let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                // Set on drop, so a ping that panics still frees the slot for the next probe.
                struct Finished(Arc<std::sync::atomic::AtomicBool>);
                impl Drop for Finished {
                    fn drop(&mut self) {
                        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                let flag = Finished(done.clone());
                let fresh = async move {
                    let ran = tokio::task::spawn_blocking(move || {
                        let _finished = flag;
                        store.ping()
                    })
                    .await;
                    match ran {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(e)) => Err(Some(e.to_string())),
                        Err(_) => Err(None),
                    }
                }
                .boxed()
                .shared();
                *slot = Some(crate::app_state::ReadyPing { done, result: fresh.clone() });
                fresh
            }
        }
    };
    match ping.await {
        Ok(()) => (StatusCode::OK, "ready\n").into_response(),
        Err(Some(e)) => {
            tracing::warn!(
                target: telemetry::facade::LOG_READYZ,
                "{} store_unreachable err={e}",
                telemetry::facade::LOG_READYZ
            );
            problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "backing store is unreachable".into(), "")
        }
        Err(None) => problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "readiness check failed".into(), ""),
    }
}

/// Build the application router. Every path the host does not route answers the one 404 (ADR-0194).
pub(crate) fn build_router_with(state: Arc<AppState>, custom_routes: Vec<RouteSpec>) -> axum::Router {
    // ADR-0109 D12: the grants API, the exchange and recognition are mounted
    // exactly when the host advertises `delegated-tokens` (it can sign and the
    // operator has not switched delegation off): one predicate, so the
    // advertisement, the routes and authentication cannot disagree.
    let grants_live = grants::delegation_live(&state);
    build_router_assembled(state, custom_routes, grants_live)
}

/// #863: PostgreSQL cannot store U+0000, so a URL path naming it (`%00` is the only spelling of a
/// decoded U+0000 in a path) is refused on every method and route. Only the path, never the query:
/// verb input travels in `?input=`. The detail does not echo the path.
async fn nul_path_guard(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if req.uri().path().contains("%00") {
        return problem(StatusCode::BAD_REQUEST, "invalid-input", "a URL path may not contain U+0000".into(), "");
    }
    next.run(req).await
}

/// While the executor cannot say what the store holds (a reset's clear and wipe, ADR-0047, or with a registry that may
/// be empty over stored declarations, ADR-0016), every route that reads or writes object data or deployments answers
/// `503`, whatever door it comes through. The probes, discovery and the operator reset (the way out) stay open.
async fn restore_guard(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if matches!(req.uri().path(), "/healthz" | "/readyz" | "/.well-known/restact" | "/openapi.json" | "/admin/reset") {
        return next.run(req).await;
    }
    match state.exec.restore_refusal() {
        Some(e) => invoke_error_to_problem("", e),
        None => next.run(req).await,
    }
}

/// [`build_router_with`] plus the one switch the delegation PRs move: whether
/// the grants API (`/act/tokens/grants`, ADR-0109 D2) is mounted live or dark.
pub(crate) fn build_router_assembled(
    state: Arc<AppState>,
    custom_routes: Vec<RouteSpec>,
    grants_live: bool,
) -> axum::Router {
    let mut router = axum::Router::new()
        .route(
            "/healthz",
            get(healthz)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // Readiness (ADR-0050 / review 4B-H3): liveness `/healthz` answers OK while the
        // HTTP listener is up; `/readyz` additionally probes the store (a `SELECT 1` on
        // PostgreSQL), so an orchestrator drains a node whose DB link is down instead of
        // routing to one that would fail-open. In-memory/filesystem stores are always ready.
        .route(
            "/readyz",
            get(readyz)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        );
    // Path-scoped sub-token mint (ADR-0092 D2): a strictly-attenuated,
    // read-only, single-prefix-confined, short-lived credential minted from an
    // authenticated caller's own authority. A static route, like `/act/modules`
    // (it shadows an object literally named `tokens`), mounted unless the
    // operator set `RESTACT_SUB_TOKENS` off (restact#186). The switch gates
    // minting only; an issued sub-token still verifies.
    if state.sub_tokens_enabled {
        router = router.route(
            "/act/tokens/sub",
            post(sub_tokens::mint_sub_token)
                .options(sub_tokens::options_mint_sub_token)
                .fallback(sub_tokens::mint_not_allowed),
        );
    } else {
        // Off: the path stays reserved. Every method answers 404 here instead of
        // falling through to the `/act/{*path}` data plane, where a deployed
        // `tokens/...` accessor could capture a client's bearer posted to the
        // well-known mint path.
        router = router.route("/act/tokens/sub", axum::routing::any(not_found));
    }
    router = router
        .route(
            "/.well-known/restact",
            get(discovery)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // The generated OpenAPI 3.1 document for the live surface (ADR-0054),
        // advertised as `service.openapi`. Unauthenticated, like discovery.
        .route(
            "/openapi.json",
            get(openapi_doc::openapi_json)
                .options(|| async { options_response(PROBE_METHODS) })
                .fallback(|| async { not_allowed(PROBE_METHODS) }),
        )
        // The object collection (the noun; ADR-0028): `GET /act` lists the caller's
        // readable objects; `OPTIONS /act` advertises the methods. Distinct from
        // `/act/modules` and the `/act/{*path}` catch-all (which needs ≥1 segment),
        // so there's no route overlap.
        .route(
            "/act",
            get(list_objects_handler)
                .options(|| async { options_response(COLLECTION_METHODS) })
                .fallback(|| async { not_allowed(COLLECTION_METHODS) }),
        )
        .route(
            "/act/modules",
            post(upload_module)
                .options(|| async { options_response(MODULES_METHODS) })
                .fallback(|| async { not_allowed(MODULES_METHODS) }),
        )
        // Catch-all for `/act/<obj>:<verb>` (invocation: GET function / POST
        // action) and `/act/<obj>:<verb>/<property>` (the code/policy/meta
        // management plane: GET/PUT/DELETE). One dispatcher, by method + shape.
        .route(
            dispatch::ACT_ROUTE,
            get(handle_act)
                .head(handle_act)
                .post(handle_act)
                .put(handle_act)
                .patch(handle_act)
                .delete(handle_act)
                .options(handle_act),
        )
        // Asynchronous operation resources (AIP-151): poll with GET, cancel with DELETE.
        // Owner-scoped listing beside the item route (ADR-0049).
        .route(
            "/operations",
            get(invoke::list_operations)
                .options(|| async { options_response(OPS_COLLECTION_METHODS) })
                .fallback(|| async { not_allowed(OPS_COLLECTION_METHODS) }),
        )
        .route(
            "/operations/{id}",
            get(get_operation)
                .delete(cancel_operation)
                .options(|| async { options_response(OPS_ITEM_METHODS) })
                .fallback(|| async { not_allowed(OPS_ITEM_METHODS) }),
        )
        // Operator clean-reset (ADR-0047): opt-in via RESTACT_ADMIN_RESET; the
        // `off_gate` layer 404s every method when unconfigured (deny-by-default —
        // indistinguishable from no route, OPTIONS included).
        // The gate wraps the method router from outside (`route_service`): a layer inside it
        // would let axum stamp `Allow` on the 404, leaking the route while it is off.
        .route_service(
            "/admin/reset",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), admin::off_gate),
                post(admin::admin_reset)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    .with_state(state.clone()),
            ),
        )
        // Operator reown (ADR-0111): opt-in via RESTACT_ADMIN_REOWN; gated the same way.
        .route_service(
            "/admin/reown",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), admin_reown::off_gate),
                post(admin_reown::admin_reown)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    // The body cap applies only when the route is ON (the outer gate answers
                    // 404 first when it is off), so an oversized body is never buffered.
                    .layer(axum::extract::DefaultBodyLimit::max(admin_reown::MAX_BODY_BYTES))
                    .with_state(state.clone()),
            ),
        )
        // Durable checkpoint (ADR-0048): opt-in via RESTACT_ADMIN_CHECKPOINT; gated the same way.
        .route_service(
            "/admin/checkpoint",
            tower::Layer::layer(
                &axum::middleware::from_fn_with_state(state.clone(), checkpoint::off_gate),
                post(checkpoint::admin_checkpoint)
                    .options(|| async { options_response(ADMIN_METHODS) })
                    .fallback(|| async { not_allowed(ADMIN_METHODS) })
                    .with_state(state.clone()),
            ),
        )
        // Schedules + topic subscriptions as registered resources (ADR-0045):
        // owner-scoped collections, like the operations above. Static routes, so
        // they shadow objects literally named `schedules`/`subscriptions` (the
        // `modules` precedent).
        .route(
            "/act/schedules",
            post(registrations::create_schedule)
                .get(registrations::list_schedules)
                .options(registrations::options_collection)
                .fallback(registrations::collection_not_allowed),
        )
        .route(
            "/act/subscriptions",
            post(registrations::create_subscription)
                .get(registrations::list_subscriptions)
                .options(registrations::options_collection)
                .fallback(registrations::collection_not_allowed),
        );
    router = dispatch::with_item_route(
        router,
        &state,
        "/act/schedules/{id}",
        get(registrations::schedule_item)
            .delete(registrations::schedule_item)
            .options(registrations::options_item)
            .fallback(registrations::item_not_allowed),
    );
    router = dispatch::with_item_route(
        router,
        &state,
        "/act/subscriptions/{id}",
        get(registrations::subscription_item)
            .delete(registrations::subscription_item)
            .options(registrations::options_item)
            .fallback(registrations::item_not_allowed),
    );
    // ADR-0109 D12: the grants API and the exchange are reserved paths. Static
    // routes beside the `/act/{*path}` wildcard, like `/act/tokens/sub`, so an
    // object can never be created where they will live. Dark (every method,
    // `404`) until delegation is advertised.
    router = router.merge(if grants_live { grants::live_routes(&state) } else { grants::dark_routes(&state) });
    // Without a backend of the server's own there is no such resource, and the fallback answers (ADR-0087).
    if state.secrets_backend.is_some() {
        router = crate::server::secrets::mount(router);
    }
    // Every unrouted path, whatever the method, is the same 404 (ADR-0194 D2).
    router = router.fallback(not_found);
    // axum's body-limit rejection is a bare text 413; answer it as the problem document every
    // other request-size refusal is. Layered here, before the embedder routes and the MCP facet
    // exist, so their own 413 bodies are never rewritten.
    router = router.layer(axum::middleware::from_fn(body_limit_problem_middleware));
    // Custom routes (ADR-0052 Phase 2): the non-`/act` surfaces an embedder mounts via
    // `HostBuilder::register_route` (WebFinger, ActivityPub actor/inbox, …). Added
    // before DefaultBodyLimit + before state is baked in, so each sees the same
    // limits and the shared `AppState`. The stock host registers none (empty vec → no
    // change). A path that collides with a built-in route panics at build time (an
    // embedder error, surfaced loudly).
    for spec in custom_routes {
        let path = spec.path.clone();
        router = router.route(&path, custom_route_handler(spec));
    }
    // The optional remote MCP facet (ADR-0093): a no-op when `state.mcp_enabled`
    // is false (the default) — added at the same point as the custom routes
    // above, for the same reason (before DefaultBodyLimit + before state is
    // baked in, so it sees the same limits and the shared `AppState`).
    router = mcp_facet::mount(router, &state);
    router
        // ADR-0165 D8: innermost, so the guards below refuse first without touching the budget.
        .layer(axum::middleware::from_fn_with_state(state.clone(), crate::body_budget::layer))
        // ADR-0169 D2: directly outside it, so the request charge is back before a response waits for room.
        .layer(axum::middleware::from_fn_with_state(state.clone(), crate::response_budget::layer))
        // ADR-0187: a malformed or misplaced Restact-Write-Scope is refused here, outside the budgets (the gate's own 400
        // charges none) and inside the transport guards below (they keep precedence).
        .layer(axum::middleware::from_fn(crate::write_scope::gate_layer))
        // #863: innermost of the transport guards, so they keep precedence; refused before auth.
        .layer(axum::middleware::from_fn(nul_path_guard))
        .layer(axum::middleware::from_fn_with_state(state.clone(), restore_guard))
        // ADR-0117 D5: inside the `http.server` span (a refusal is traced), Host guard
        // first, then the cross-origin guard, then the handlers. Neither reads the body.
        .layer(axum::middleware::from_fn_with_state(state.clone(), origin_guard::cross_origin_guard))
        .layer(axum::middleware::from_fn_with_state(state.clone(), origin_guard::host_guard))
        // ADR-0100 D4: `http.server` is ROUTER-WIDE — "one
        // trace per inbound HTTP request" — applied here at the outermost
        // router (replacing the former `MethodRouter::layer` +
        // `fallback_service` pair scoped to `/act/{*path}` only), so every route this function registers (the static
        // management plane, `/operations/*`, custom embedder routes, the MCP
        // facet, the unmatched-path fallback, …) gets exactly one span, with
        // `http.route` present only for a route axum actually matched (the
        // `MatchedPath` request-extension is inserted by axum's routing
        // BEFORE a router-level `.layer()` runs — see `MatchedPath`'s own
        // "Accessing `MatchedPath` via extensions" doc example, which uses
        // this exact `Router::layer` position — so it's visible here despite
        // sitting outside any single `.route()` call).
        .layer(axum::middleware::from_fn(http_server_span_middleware))
        // ADR-0109 D4: recognition is a property of THIS router,
        // carried on the request's task and never on the shared `AppState`, so
        // two routers built from one state keep their own.
        .layer(axum::middleware::from_fn(move |req, next: axum::middleware::Next| {
            DELEGATION_RECOGNISED.scope(grants_live, next.run(req))
        }))
        // Allow request bodies up to the module cap (axum defaults to 2 MiB),
        // so the explicit MAX_MODULE_BYTES check is the effective gate and
        // legitimate multi-MiB modules upload + oversized ones get a clean 413.
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        // Router-wide, so no handler has to know which statuses take no length.
        .layer(axum::middleware::from_fn(bodyless_length_middleware))
        // ADR-0187: outermost, so every response to a scoped request that reached a reading route echoes the scope.
        .layer(axum::middleware::from_fn(crate::write_scope::echo_layer))
        .with_state(state)
}

/// The test entry point; `serve()` calls `build_router_with` directly.
#[cfg(test)]
pub(crate) fn build_router(state: Arc<AppState>, custom_routes: Vec<RouteSpec>) -> axum::Router {
    build_router_with(state, custom_routes)
}

// One method list per fixed route: OPTIONS and the 405 `Allow` both read it.
pub(crate) const COLLECTION_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const MODULES_METHODS: &[&str] = &["POST", "OPTIONS"];
const ADMIN_METHODS: &[&str] = &["POST", "OPTIONS"];
const PROBE_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const OPS_COLLECTION_METHODS: &[&str] = &["GET", "HEAD", "OPTIONS"];
const OPS_ITEM_METHODS: &[&str] = &["GET", "HEAD", "DELETE", "OPTIONS"];
