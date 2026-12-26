//! Embedder-registered HTTP routes (ADR-0052): RouteContext and its executor handle.

use crate::*;

/// A safe read/query/invoke view of the execution backend for a custom route handler
/// (ADR-0052 Phase 2). Deliberately a NARROW facade: it surfaces the principal-gated
/// data-plane + query + verb-invocation methods, and **not** the `Executor`
/// control-plane methods (`reset`/`remove`/`set_policy`/`replace_code`/…) the `/act` HTTP
/// plane gates — so a custom route can't reach them by construction. Every
/// method takes an explicit `&Principal`: there is no ambient authority, and the handler
/// resolves identity itself (e.g. from a verified HTTP signature, or `Principal::anonymous`
/// for a public read). The in-flight slot is billed to the request's caller; the call and
/// fuel quotas are billed to the `&Principal` a method is given; stored blob bytes are charged by
/// the store to the row's `$owner` (ADR-0152). To charge
/// the request's caller, pass [`RouteContext::caller`].
#[derive(Clone)]
pub struct RouteExecutor {
    inner: Arc<dyn Executor>,
    // The in-flight limiters every guest-running method takes, so an embedder route is bounded
    // like a built-in one.
    state: Arc<AppState>,
    // The request's own principal, which the per-principal slot is billed to (ADR-0144 D1);
    // the `principal` a method takes is only the authority the work runs as.
    requester: Principal,
}

/// An embedder's error: the code and detail the HTTP plane answers with, not the sub-verb
/// wording a composing guest sees.
fn route_error(e: wasm_exec::InvokeError) -> InvocationError {
    let (_, code, message) = http_util::invoke_error_parts(e);
    InvocationError { code, message }
}

/// The data plane's `invalid-input` for a path no client can address.
fn check_addressable(path: &str) -> Result<(), InvocationError> {
    if is_addressable_object_path(path) {
        Ok(())
    } else {
        Err(InvocationError {
            code: "invalid-input".into(),
            message: if path.len() > MAX_OBJECT_PATH_BYTES {
                path_cap_detail()
            } else {
                "object path is empty or uses the reserved '@' namespace".into()
            },
        })
    }
}

impl RouteExecutor {
    pub(crate) fn new(state: &Arc<AppState>, requester: Principal) -> Self {
        Self { inner: state.exec.clone(), state: state.clone(), requester }
    }

    /// The bounds a built-in request holds while guest code runs (ADR-0144 D1, D6): the
    /// requester's slot, then the global permit, waited for up to 5 s like source validation.
    /// The wait happens only on a multi-thread runtime (production, and where custom routes run on
    /// the blocking pool); otherwise the permit is taken without waiting.
    fn admit(&self) -> Result<(Option<principal_inflight::Slot>, invoke::InflightPermit), InvocationError> {
        let slot = self
            .state
            .principal_inflight
            .try_slot(&self.state, &self.requester)
            .map_err(|()| InvocationError { code: "quota".into(), message: principal_inflight::QUOTA_DETAIL.into() })?;
        let limiter = &self.state.wasm_limiter;
        let mut permit = invoke::try_acquire_wasm_permit(limiter);
        if permit.is_none() {
            // Custom routes run on the blocking pool under a multi-thread runtime, where
            // `block_in_place` allows the wait; any other runtime gets the no-wait answer.
            if let Ok(h) = tokio::runtime::Handle::try_current() {
                if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                    let wait = std::time::Duration::from_secs(5);
                    permit =
                        tokio::task::block_in_place(|| h.block_on(invoke::acquire_wasm_permit(limiter, Some(wait))));
                }
            }
        }
        match permit {
            Some(p) => Ok((slot, p)),
            None => {
                Err(InvocationError { code: "unavailable".into(), message: http_util::WASM_SATURATED_DETAIL.into() })
            }
        }
    }
    /// Read an object's representation — the caller-readable properties, ACL-gated. A store fault is
    /// an `Err` (`unavailable`); an absent or unreadable object is `Ok(None)`.
    pub fn object_get(
        &self,
        path: &str,
        principal: &Principal,
    ) -> Result<Option<crate::store::Attrs>, InvocationError> {
        self.inner.object_get_checked(path, principal).map_err(route_error)
    }
    /// Merge properties into an object's data, ACL/`final`-gated. `principal` pays one call
    /// against its `RESTACT_QUOTA_CALLS`, as a data-plane JSON `PUT` does; a refused write is not
    /// charged. A value may be any JSON type but a top-level `null`; one the number rule refuses (ADR-0136 D2), or a non-string `$` member, is `invalid-input`.
    /// A `$policy` is judged and stored as the data plane's: an invalid one is `invalid-input`, a valid one canonical.
    pub fn object_put(
        &self,
        path: &str,
        principal: &Principal,
        incoming: crate::store::Attrs,
    ) -> Result<bool, InvocationError> {
        check_addressable(path)?;
        // A write can fire a lifecycle hook, which is guest code.
        let _admitted = self.admit()?;
        // The passed principal pays the call quota, as on the data plane.
        let tenant = principal.label();
        if let Some(hit) = self.inner.quota_exceeded(tenant) {
            return Err(route_error(wasm_exec::InvokeError::Quota(hit)));
        }
        // Host-side embedding seam (RouteExecutor): unconditional writes only —
        // conditional `If-Match` is a client/data-plane concern (ADR-0061).
        let created = self.inner.object_put(path, principal, incoming, None).map_err(route_error)?;
        self.inner.quota_debit(tenant, 0);
        Ok(created)
    }
    /// Read an object's binary value `(content_type, bytes)`, ACL-gated.
    /// A store fault (`unavailable`) or a dangling or corrupt `$blob` reference (`internal`) is an
    /// `Err`; an absent or unreadable object is `Ok(None)`.
    pub fn object_get_blob(
        &self,
        path: &str,
        principal: &Principal,
    ) -> Result<Option<(String, Vec<u8>)>, InvocationError> {
        self.inner.object_get_blob_checked(path, principal).map_err(route_error)
    }
    /// Store an object's binary value (content-addressed blob + `$blob` ref), ACL-gated.
    /// `principal` pays one call; the stored bytes are charged to the row's `$owner` against
    /// `RESTACT_QUOTA_STORAGE_BYTES` (ADR-0152), as a data-plane blob `PUT` does. An over-cap write
    /// is refused `quota` and stores nothing.
    /// A non-empty `content_type` that is not exactly one ASCII media type (a comma list, no
    /// slash, inner whitespace, a non-ASCII character) or holds a control character is refused
    /// `invalid-input`; an empty one is stored as `application/octet-stream`.
    pub fn object_put_blob(
        &self,
        path: &str,
        principal: &Principal,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> Result<bool, InvocationError> {
        check_addressable(path)?;
        let _admitted = self.admit()?;
        // The same call pre-check as the data plane's blob PUT, billed to the passed principal; the
        // store charges the bytes to the row's owner. A request origin carries no creation exemption.
        let tenant = principal.label();
        if let Some(hit) = data_plane::blob_put_quota_hit(&*self.inner, tenant) {
            return Err(route_error(wasm_exec::InvokeError::Quota(hit)));
        }
        let created = self
            .inner
            .object_put_blob_origin(
                path,
                principal,
                content_type,
                bytes,
                None,
                crate::ancestry_guard::CreateOrigin::REQUEST,
            )
            .map_err(route_error)?;
        self.inner.quota_debit(tenant, 0);
        Ok(created)
    }
    /// An ordered, prefix-scoped, ACL-filtered object query (the Collections primitive).
    #[allow(clippy::too_many_arguments)]
    pub fn query_objects(
        &self,
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: usize,
        token: Option<&str>,
        principal: &Principal,
    ) -> Result<(Vec<crate::store::QueryObject>, Option<String>), crate::PageTokenError> {
        self.inner.query_objects(prefix, order_by, descending, predicate, limit, token, principal)
    }
    /// Invoke a verb (function/action) by route, AS `principal`; returns its output bytes.
    /// The route takes no leading slash (`"things/x:verb"`).
    /// Bounded like a built-in invocation (ADR-0144): the requester at its slot cap is refused
    /// `quota` at once; a host with no free permit after 5 s is refused `unavailable`. Map them
    /// to 429 and 503, each with `Retry-After`. Object writes are bounded the same way.
    pub fn invoke(
        &self,
        route: &str,
        required: Option<VerbKind>,
        principal: &Principal,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, InvocationError> {
        let (slot, permit) = self.admit()?;
        let _lent = invoke::lend([slot.as_ref().map(principal_inflight::Slot::share), permit.share()]);
        self.inner.invoke(route, required, principal, input).map_err(route_error)
    }
    /// The resolved verb's kind (function/action), or `None` if no verb resolves. While an operator reset runs,
    /// `None` does not show that the verb is not deployed.
    pub fn resolve_kind(&self, route: &str) -> Option<VerbKind> {
        self.inner.resolve_kind(route)
    }
}

/// The request a custom route handler sees (ADR-0052 Phase 2). A minimal,
/// axum-free view so an embedding crate's handler stays decoupled from the HTTP
/// framework: the method/path/query/headers/body plus a narrowed [`RouteExecutor`]
/// handle (so the route can read the data plane, query, or invoke verbs — but not reach
/// the control plane). The host authenticates the request first: a presented
/// credential that fails verification is answered `401` before the handler runs, and a request
/// with none runs as anonymous. Beyond that, auth is the handler's own concern (a federation
/// route verifies its HTTP signatures). **The one exception is
/// [`RouteContext::mediated_call`]** (ADR-0094): it resolves the principal ITSELF from
/// the headers below, through the host's identity chain, and takes no `Principal` — a
/// handler that could name one could spend any principal's credential.
/// `#[non_exhaustive]` — part of the 0.x embedding surface.
#[non_exhaustive]
pub struct RouteContext {
    /// The narrowed execution backend (read/query/invoke; see [`RouteExecutor`]).
    pub exec: RouteExecutor,
    /// The host's own shared state — PRIVATE, host-populated, and unreachable
    /// from an embedder (the struct is `#[non_exhaustive]` and has no
    /// constructor, so no downstream crate can build a `RouteContext` at all).
    /// [`RouteContext::mediated_call`] (ADR-0094) reaches the egress
    /// configuration through it.
    pub(crate) state: Arc<AppState>,
    /// The principal the host's identity chain resolved for THIS inbound
    /// request, before the handler ran (ADR-0094 A1). **`pub(crate)`, and it
    /// must stay that way**: `headers` below is `pub` and this context is handed
    /// to the handler BY VALUE, so a handler can append a trusted-identity
    /// header or swap the bearer at will — a `mediated_call` that re-derived its
    /// principal from `self.headers` would run as whoever the handler named,
    /// which is exactly the "any native route can spend any principal's
    /// credential" hole A1 exists to close. Resolved once, in
    /// `custom_route_handler`, from the REQUEST's own `parts.headers`; anonymous
    /// when the request carried no credential (a credential that fails
    /// verification is answered `401` before the handler runs).
    pub(crate) principal: Principal,
    /// The request method (`GET`/`POST`/…).
    pub method: String,
    /// The matched request path (e.g. `/.well-known/webfinger`).
    pub path: String,
    /// The raw query string after `?` (empty when absent).
    pub query: String,
    /// Request headers, names lowercased.
    pub headers: Vec<(String, String)>,
    /// The request body bytes (empty for a bodyless GET).
    pub body: Vec<u8>,
}

impl RouteContext {
    /// The caller the host verified for this request: anonymous when no credential was presented
    /// (a failing one never reaches the handler). Pass it to `RouteExecutor` to run, and be
    /// charged, as the request's caller.
    pub fn caller(&self) -> &Principal {
        &self.principal
    }
    /// A request header by (case-insensitive) name.
    pub fn header(&self, name: &str) -> Option<&str> {
        let n = name.to_ascii_lowercase();
        self.headers.iter().find(|(k, _)| *k == n).map(|(_, v)| v.as_str())
    }
}

/// A custom route handler's response (ADR-0052 Phase 2). `#[non_exhaustive]` — build it
/// with [`RouteResponse::ok`]/`json`/`status` + `with_header` rather than a struct literal
/// so the 0.x embedding surface can grow additively.
#[non_exhaustive]
pub struct RouteResponse {
    /// The HTTP status code.
    pub status: u16,
    /// The `Content-Type` value.
    pub content_type: String,
    /// The response body bytes.
    pub body: Vec<u8>,
    /// Extra response headers beyond `Content-Type`.
    pub headers: Vec<(String, String)>,
}

impl RouteResponse {
    /// A `200 OK` with an explicit content type.
    pub fn ok(content_type: impl Into<String>, body: Vec<u8>) -> Self {
        Self { status: 200, content_type: content_type.into(), body, headers: Vec::new() }
    }
    /// A `200 OK` JSON response.
    pub fn json(body: Vec<u8>) -> Self {
        Self::ok("application/json", body)
    }
    /// A bare status with a plain-text body.
    pub fn status(status: u16, msg: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_string(),
            body: msg.into().into_bytes(),
            headers: Vec::new(),
        }
    }
    /// Set the status on an already-built response (builder style) — used by
    /// the ADR-0094 demo route to answer with the refusal's own status while
    /// keeping a JSON body.
    ///
    /// `pub(crate)`, not `pub` (M4, fix round 2): nothing outside this crate
    /// needs it today — `configure_host`, its one caller, is in the same
    /// crate — and a demo-named method is not a shape to freeze into the
    /// permanent embedder-facing API on the strength of one internal use.
    pub(crate) fn with_status_for_demo(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    /// Add a response header (builder style).
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

/// The code of a custom route's error that names none the host can send.
const ROUTE_ERROR_CODE: &str = "route-error";

/// A handler error → an RFC 9457 problem response (ADR-0052 Phase 2). Lets a handler use
/// `?` for failures (a bad signature, a missing resource) and get a uniform
/// `application/problem+json` body instead of hand-building each error response.
#[non_exhaustive]
pub struct RouteError {
    /// The HTTP status code of the problem response.
    pub status: u16,
    /// The human-readable problem detail.
    pub detail: String,
    /// The `restact_code` to answer with. `None`, or a name the host does not send for a
    /// route (see [`RouteError::with_code`]), answers `route-error`.
    pub restact_code: Option<String>,
}

impl RouteError {
    /// A refusal with `status` and `detail`, and the code `route-error`.
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self { status, detail: detail.into(), restact_code: None }
    }

    /// Answer with a registered `restact_code`, such as `not-found`, that a client can act on (builder style). The
    /// status stays the one given to [`RouteError::new`]; use the one the code normally has. A name that is not
    /// registered answers `route-error`, and so do `application-error`, `cancelled` and `request-in-flight`, which only
    /// the host can state; the log then has a warning that names the route.
    pub fn with_code(mut self, restact_code: impl Into<String>) -> Self {
        self.restact_code = Some(restact_code.into());
        self
    }

    /// The code the host sends for the route registered as `route`. A name no registry holds tells a client nothing it
    /// can act on, so it is not sent; the log says so, since the mistake is the embedder's to fix.
    fn code(&self, route: &str) -> &'static str {
        let named = self.restact_code.as_deref().unwrap_or(ROUTE_ERROR_CODE);
        if let Some(code) = http_util::route_code(named) {
            return code;
        }
        if named != ROUTE_ERROR_CODE {
            let (route, named) = (crate::failure::log_safe(route), crate::failure::log_safe(named));
            tracing::warn!(
                target: telemetry::facade::TARGET_INVOKE,
                "warning: custom route {route} named a code the host does not send for a route, replaced by \
                 {ROUTE_ERROR_CODE}: {named}"
            );
        }
        ROUTE_ERROR_CODE
    }
}

/// A custom route handler: a synchronous function over a [`RouteContext`] returning a
/// [`RouteResponse`] or a [`RouteError`] (mapped to RFC 9457). It runs on the blocking
/// pool, so it may block (e.g. `NativeCtx::block_on` outbound HTTP) without starving the
/// async reactor.
pub type RouteHandler = Arc<dyn Fn(RouteContext) -> Result<RouteResponse, RouteError> + Send + Sync>;

/// One registered custom route (method + path + handler).
#[derive(Clone)]
pub(crate) struct RouteSpec {
    pub(crate) method: Method,
    pub(crate) path: String,
    pub(crate) handler: RouteHandler,
}

/// Build an axum [`MethodRouter`] that adapts a [`RouteHandler`] (ADR-0052 Phase 2): it
/// reads the request into a [`RouteContext`], runs the (synchronous, possibly blocking)
/// handler on the blocking pool, and maps its [`RouteResponse`] back to an HTTP response.
pub(crate) fn custom_route_handler(spec: RouteSpec) -> axum::routing::MethodRouter<Arc<AppState>> {
    use axum::routing::{on, MethodFilter};
    let RouteSpec { method, path, handler } = spec;
    // The path as registered, so a log line that names the route holds nothing of the request.
    let route: Arc<str> = format!("{method} {path}").into();
    // `register_route` only admits methods `MethodFilter` can express; the `GET` fallback
    // is therefore unreachable for registered routes (defensive, not a downgrade path).
    let filter = MethodFilter::try_from(method).unwrap_or(MethodFilter::GET);
    on(filter, move |State(state): State<Arc<AppState>>, req: axum::extract::Request| {
        let (handler, route) = (handler.clone(), route.clone());
        async move {
            let (parts, body) = req.into_parts();
            // A sub-token has no authority on any custom route (refused below,
            // before the handler runs), and a request that presents a credential
            // which fails verification is refused here with the same `401` body
            // `/act` answers. A request with no credential runs as anonymous. This
            // one resolution is also the principal `RouteContext::mediated_call`
            // spends.
            let (principal, deleg) = match authenticate_in_span(&state, &parts.headers).await {
                Ok(x) => x,
                Err(refusal) => {
                    // A bearer naming the delegated audience: a router that
                    // recognises delegation answers the surface refusal (`403`);
                    // one that does not answers the authentication refusal.
                    if bearer_token(&parts.headers).is_some_and(auth::names_delegated_aud) && delegation_recognised() {
                        return delegation::bound(parts.uri.path(), "a delegated token may not use this surface");
                    }
                    return refusal;
                }
            };
            // ADR-0100 C.8 (D8 (iv)): this IS the authorizing resolution
            // for every custom route — an adopted-or-linked traceparent here
            // covers the whole D8 surface for this site. A failed credential
            // never gets this far (refused above), so it neither parents nor
            // links.
            telemetry::decide_graft(
                parts.headers.get("traceparent").and_then(|v| v.to_str().ok()),
                !principal.is_anonymous(),
            );
            if let Some(resp) = sub_tokens::deny_unscoped(&principal, parts.uri.path()) {
                return resp;
            }
            // ADR-0109 D7: embedder custom routes are refused under delegation.
            // The host cannot know what a handler touches. The refusal keys on
            // the delegation record, never on the principal: an anonymous
            // principal carries no record, so the principal alone could not tell
            // a delegated caller.
            if let Some(resp) = delegation::deny_surface(&deleg, parts.uri.path()) {
                return resp;
            }
            // Bound the body read: a body that cannot be read whole is refused, not fed to the
            // handler as an empty request.
            let bytes = match axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
                Ok(b) => b,
                Err(e) if http_util::over_body_limit(&e) => return body_too_large_problem(),
                Err(_) => return http_util::unreadable_body_problem(),
            };
            let headers: Vec<(String, String)> = parts
                .headers
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_ascii_lowercase(), s.to_string())))
                .collect();
            let rc = RouteContext {
                exec: RouteExecutor::new(&state, principal.clone()),
                state: state.clone(),
                principal,
                method: parts.method.as_str().to_string(),
                path: parts.uri.path().to_string(),
                query: parts.uri.query().unwrap_or("").to_string(),
                headers,
                body: bytes.to_vec(),
            };
            // The handler runs on the blocking pool (it may `block_on`). A panic →
            // 500; a returned `Err(RouteError)` → an RFC 9457 problem.
            //
            // ADR-0100 D4: carries the calling task's span AND dispatch across
            // the `spawn_blocking` hop (see `invoke.rs::run_wasm_blocking`'s
            // longer comment on why both are needed) — an embedder's route
            // handler may reach `RouteContext::mediated_call`, which creates
            // `restact.egress.call`.
            let carry_span = tracing::Span::current();
            let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
            // A handler's writes and invokes can first-compile a stored component; the
            // request deadline bounds that wait like it does on the data plane.
            let deadline = parts.extensions.get::<crate::compile_cache::sched::RequestDeadline>().map(|d| d.0);
            let resp = match tokio::task::spawn_blocking(move || {
                tracing::dispatcher::with_default(&carry_dispatch, || {
                    let _entered = carry_span.enter();
                    crate::wasm_exec::on_blocking_pool(|| {
                        crate::wasm_exec::with_request_deadline(deadline, || handler(rc))
                    })
                })
            })
            .await
            {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                    let code = e.code(&route);
                    return crate::http_util::problem(status, code, e.detail, "");
                }
                Err(_) => RouteResponse::status(500, "route handler panicked"),
            };
            let mut builder = Response::builder()
                .status(StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
                .header(CONTENT_TYPE, resp.content_type);
            for (k, v) in resp.headers {
                builder = builder.header(k, v);
            }
            builder.body(Body::from(resp.body)).unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
        }
    })
}
