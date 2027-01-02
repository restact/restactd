//! The /act dispatcher: object listing, verb invocation, precondition refusals and accessor mapping.

use crate::ancestry_guard::AccessorChoice;
use crate::query_params::{builtin_refusal, property_refusal, request_only_refusal, ParsedQuery, QueryRefusal};
use crate::*;

/// The query names `GET /act` takes.
const LISTING_PARAMS: [&str; 6] = ["prefix", "pageSize", "pageToken", "filter", "readMask", "read_mask"];

/// The part of an object path's query refusal that needs no look at what is there, so every path answers
/// alike (ADR-0216). An event stream and a `?meta=` read take only their own names; anything else is
/// judged later, apart from `access_token` and `_` names.
fn object_query_refusal(stream: bool, facet: Option<&str>, query: &ParsedQuery) -> Option<QueryRefusal> {
    match (stream, facet) {
        (true, _) => builtin_refusal(
            &["scope", "after", "ephemeral"],
            "an event stream takes only scope, after and ephemeral",
            query,
        ),
        (false, Some("policy")) => builtin_refusal(&["meta", "raw"], "?meta=policy takes only meta and raw", query),
        (false, Some(_)) => builtin_refusal(&["meta"], "this ?meta= read takes only meta", query),
        (false, None) => request_only_refusal(query),
    }
}

/// `GET /act`: list the caller's readable objects (the noun collection; ADR-0028),
/// paginated via `?pageSize`/`?pageToken` (AIP-158) and optionally refined with
/// `?filter=key=value` (AIP-160) and `?readMask=a,b` (AIP-161) — ADR-0038 — and
/// `?prefix=<P/>` (empty or ending in `/`; feature `object-listing-prefix`, ADR-0028).
/// Mirrors the data-plane arm of `handle_act` — authenticate, then run the listing
/// (which does synchronous FsStore I/O) off the async runtime thread.
///
/// ADR-0100 B3: a standalone route (not nested under
/// `handle_act`), so — now that `http.server` is router-wide — it mints its
/// OWN `restact.auth` span here, matching `handle_act`'s pattern.
pub(crate) async fn list_objects_handler(
    state: State<Arc<AppState>>,
    params: Query<HashMap<String, String>>,
    raw_query: axum::extract::RawQuery,
    deadline: Option<axum::Extension<crate::compile_cache::sched::RequestDeadline>>,
    headers: HeaderMap,
) -> Response {
    use tracing::Instrument as _;
    let auth_span = telemetry::facade::auth_span();
    let deadline = deadline.map(|axum::Extension(d)| d.0);
    list_objects_handler_inner(state, params, raw_query, deadline, headers).instrument(auth_span).await
}

async fn list_objects_handler_inner(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    deadline: Option<std::time::Instant>,
    headers: HeaderMap,
) -> Response {
    // ADR-0109 D5: the listing is a read, allowed to a read-only grant.
    let (principal, _) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    // ADR-0100 C.8 (D8 (iii)): `GET /act`'s own deciding resolution.
    telemetry::decide_graft(headers.get("traceparent").and_then(|v| v.to_str().ok()), !principal.is_anonymous());
    // ADR-0092 D4/D5: the unscoped collection listing has no per-object prefix
    // to confine a sub-token to — refused outright (see `sub_tokens`'s module doc).
    if let Some(resp) = sub_tokens::deny_unscoped(&principal, "/act") {
        return resp;
    }
    let who = principal.label().to_string();
    // Refused before any value is read and before the read permit (ADR-0216).
    let query = ParsedQuery::parse(raw_query.as_deref().unwrap_or(""));
    let takes = "the listing takes prefix, pageSize, pageToken, filter and readMask";
    if let Some(r) = builtin_refusal(&LISTING_PARAMS, takes, &query) {
        let resp = http_util::query_param_problem("", &r);
        access_log("GET", "/act", &who, resp.status());
        return resp;
    }
    let page_size = params.get("pageSize").and_then(|s| s.parse::<usize>().ok());
    let page_token = params.get("pageToken").cloned();
    // One leading '/' is not part of the prefix, so the page token is bound to the value without it.
    let prefix = params.get("prefix").map(|p| crate::wasm_exec::without_leading_slash(p).to_string());
    // AIP-160 `filter=` and AIP-161 `readMask=` query refinement (ADR-0038).
    let filter = params.get("filter").cloned();
    // `read_mask` is an accepted alias. Two different values have no safe winner, so the request is refused.
    let read_mask = match (params.get("readMask"), params.get("read_mask")) {
        (Some(mask), Some(alias)) if mask != alias => {
            let detail = "readMask and read_mask differ; send one of them";
            let resp = problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), "");
            access_log("GET", "/act", &who, resp.status());
            return resp;
        }
        (mask, alias) => mask.or(alias).cloned(),
    };
    // ADR-0175: the read permit is taken before the hop and moves into the blocking task, so a dropped
    // request leaves it with the running read. `run_blocking_read` carries the span and the dispatch.
    let permit = match state.acquire_read(&principal, "").await {
        Ok(p) => p,
        Err(resp) => {
            access_log("GET", "/act", &who, resp.status());
            return resp;
        }
    };
    // A listing that returns or filters on values a rule covers is for one caller (ADR-0221 D11).
    let covered = (filter.is_some() || read_mask.is_some())
        && state.site_checks.as_deref().is_some_and(|c| c.reaches_listing(prefix.as_deref().unwrap_or("")));
    let st = state.clone();
    let mut resp = invoke::run_blocking_read(permit, move || {
        list_objects_op(
            &st,
            &principal,
            page_size,
            page_token.as_deref(),
            filter.as_deref(),
            read_mask.as_deref(),
            prefix.as_deref(),
            deadline,
        )
    })
    .await
    .unwrap_or_else(|j| {
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            crate::http_util::task_failed!(crate::telemetry::facade::TARGET_INVOKE, "object-listing", j).to_string(),
            "",
        )
    });
    if covered {
        keep_from_shared_caches(&mut resp);
    }
    access_log("GET", "/act", &who, resp.status());
    resp
}

/// Thin `HEAD` wrapper (L11): `/act/{*path}` registers `HEAD` alongside the
/// other methods so a plain in-scope GET-equivalent read is reachable by
/// HEAD too (including for a sub-token, whose confinement gate treats GET and
/// HEAD identically — see `sub_tokens::enforce_object_scope`). HEAD is
/// normalized to GET for the ENTIRE inner dispatch (every branch — data
/// plane, verb invocation, management, SSE negotiation, accessor dispatch —
/// stays byte-identical to a real GET), then the response body is stripped
/// here at the very end, mirroring ordinary HTTP HEAD semantics (RFC 9110
/// §9.3.2: "identical to GET except no response content"). A non-HEAD
/// request passes straight through unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_act(
    method: Method,
    state: State<Arc<AppState>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    params: Query<HashMap<String, String>>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
    deadline: Option<axum::Extension<crate::compile_cache::sched::RequestDeadline>>,
    write_scope: Option<axum::Extension<crate::write_scope::RequestWriteScope>>,
    http_util::RequestBody(body): http_util::RequestBody,
) -> Response {
    use tracing::Instrument as _;
    // A path the extractor cannot read (not valid UTF-8 once decoded) is the client's mistake: a problem
    // body, not the extractor's plain-text rejection, for every method alike.
    let path = match path {
        Ok(p) => p,
        Err(rejection) => return http_util::unreadable_path_problem("object path", &rejection),
    };
    // ADR-0187: a verb-property route has no rule for the field, so it is refused; the other two shapes read it, and
    // from here on their response echoes it (a 401, 403 or 404 included).
    let write_scope = write_scope.map(|e| e.0);
    if let Some(ws) = &write_scope {
        if act_shape(&path) == ActShape::Property {
            return crate::write_scope::refuse_route();
        }
        ws.applied();
    }
    let write_scope = write_scope.map(|ws| ws.scope);
    let is_head = method == Method::HEAD;
    let eff_method = if is_head { Method::GET } else { method };
    let covered = state.site_checks.as_deref().is_some_and(|checks| site_covered(checks, &path, &eff_method));
    // ADR-0100 D4: the ONE `restact.auth` span for this request, entered
    // around the whole dispatch (not just the `authenticate_request` call)
    // so it's the ambient parent for whatever `restact.invoke`/`restact.worker`
    // spans a downstream branch goes on to create — see `authenticate_request`'s
    // doc comment for why the span lives here and not in the shared function.
    let auth_span = telemetry::facade::auth_span();
    let mut marks = ResponseMarks::default();
    let deadline = deadline.map(|axum::Extension(d)| d);
    let cache_state = state.0.clone();
    let mut resp = handle_act_inner(
        eff_method,
        is_head,
        state,
        path,
        params,
        raw_query,
        uri,
        headers,
        deadline,
        write_scope,
        body,
        &mut marks,
    )
    .instrument(auth_span)
    .await;
    if covered {
        keep_from_shared_caches(&mut resp);
    }
    if let Some(compute) = marks.compute {
        compute.report(cache_state.clone(), deadline.map(|d| d.0), &mut resp).await;
    }
    if let Some(signed_in) = marks.object_read {
        data_plane::mark_object_read(&cache_state, &mut resp, signed_in);
    }
    if is_head {
        without_body(resp)
    } else {
        resp
    }
}

/// The answer of a `HEAD`, from the `GET`'s.
pub(crate) fn without_body(resp: Response) -> Response {
    use http_body::Body as _;
    let (mut parts, body) = resp.into_parts();
    // The length the GET would have had (RFC 9110 §9.3.2); axum would otherwise measure the emptied body.
    if let (Some(n), false, false) = (
        body.size_hint().exact(),
        parts.headers.contains_key(axum::http::header::CONTENT_LENGTH),
        crate::server::middleware::is_bodyless(parts.status),
    ) {
        parts.headers.insert(axum::http::header::CONTENT_LENGTH, n.into());
    }
    Response::from_parts(parts, Body::empty())
}

/// Whether a site check covers what `/act/{path}` addresses, whatever the request then gets (ADR-0221 D11).
fn site_covered(checks: &crate::site_checks::registry::SiteRegistry, path: &str, method: &Method) -> bool {
    let path = crate::registry::join_verb_alias(path);
    match act_shape(&path) {
        ActShape::Invoke => checks.covering(&path, false).is_some(),
        ActShape::Data => checks.marks_private(&path, accessor_for_method(method).map_or(&[], |(_, names)| names)),
        ActShape::Property => false,
    }
}

/// What a check accepted was accepted for one caller, so a shared cache must not hand it to another.
fn keep_from_shared_caches(resp: &mut Response) {
    use axum::http::{header::CACHE_CONTROL, HeaderValue};
    let mut directives =
        resp.headers().get_all(CACHE_CONTROL).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
    if !directives.any(|d| matches!(d.trim().to_ascii_lowercase().as_str(), "no-store" | "private")) {
        resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    }
}

/// The dispatcher's own route.
pub(crate) const ACT_ROUTE: &str = "/act/{*path}";

/// The noun of an item route (`/act/<noun>/{id}`) whose id starts with `:`. `/a/:x` is the route `/a:x`, so such a
/// request names a verb of the noun, not an item.
fn verb_alias_noun(req: &axum::extract::Request) -> Option<&str> {
    let matched = req.extensions().get::<axum::extract::MatchedPath>()?;
    let noun = matched.as_str().strip_prefix("/act/")?.strip_suffix("/{id}")?;
    let id = req.uri().path().strip_prefix("/act/")?.strip_prefix(noun)?.strip_prefix('/')?;
    (id.starts_with(':') || id.get(..3).is_some_and(|c| c.eq_ignore_ascii_case("%3a"))).then_some(noun)
}

/// The route that answers `req`: the one axum matched, or the dispatcher's for a verb alias at an item route.
pub(crate) fn answering_route(req: &axum::extract::Request) -> Option<&str> {
    if verb_alias_noun(req).is_some() {
        return Some(ACT_ROUTE);
    }
    req.extensions().get::<axum::extract::MatchedPath>().map(|m| m.as_str())
}

/// Add the item route `path` (`/act/<noun>/{id}`), which matches before the dispatcher's, and hand the dispatcher
/// every verb alias that reaches it. The hand-over wraps `items` from outside: inside it, axum would put the item
/// route's `Allow` on a verb's answer.
pub(crate) fn with_item_route(
    router: axum::Router<Arc<AppState>>,
    state: &Arc<AppState>,
    path: &str,
    items: axum::routing::MethodRouter<Arc<AppState>>,
) -> axum::Router<Arc<AppState>> {
    let alias = axum::middleware::from_fn_with_state(state.clone(), verb_alias_or_item);
    router.route_service(path, tower::Layer::layer(&alias, items.with_state(state.clone())))
}

async fn verb_alias_or_item(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::extract::{OriginalUri, RawQuery};
    let Some(noun) = verb_alias_noun(&req).map(str::to_string) else { return next.run(req).await };
    let dispatch = move |method: Method,
                         state: State<Arc<AppState>>,
                         id: Result<Path<String>, axum::extract::rejection::PathRejection>,
                         params: Query<HashMap<String, String>>,
                         raw_query: RawQuery,
                         uri: OriginalUri,
                         headers: HeaderMap,
                         deadline: Option<axum::Extension<crate::compile_cache::sched::RequestDeadline>>,
                         write_scope: Option<axum::Extension<crate::write_scope::RequestWriteScope>>,
                         body: http_util::RequestBody| {
        let path = id.map(|Path(id)| Path(format!("{noun}/{id}")));
        handle_act(method, state, path, params, raw_query, uri, headers, deadline, write_scope, body)
    };
    axum::handler::Handler::call(dispatch, req, state).await
}

/// How `/act/{*path}` reads a decoded tail; the one classification `handle_act` (the write-scope check) and
/// [`handle_act_inner`] (its branch) both follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActShape {
    /// A bare object path: the data plane (read, write, subscribe, accessor dispatch).
    Data,
    /// `<obj>:<verb>`: an invocation.
    Invoke,
    /// `<obj>:<verb>/<property>` (or a nested verb, which is refused): the management plane.
    Property,
}

pub(crate) fn act_shape(decoded: &str) -> ActShape {
    let path = crate::registry::join_verb_alias(decoded);
    match path.rsplit_once(':') {
        None => ActShape::Data,
        Some((obj, rest)) if obj.contains(':') || rest.contains('/') => ActShape::Property,
        Some(_) => ActShape::Invoke,
    }
}

/// What a canonical path (`a:x`, not `a/:x`) is refused with for its spelling alone, in the core draft's order: the
/// arguments of [`problem`]. `/act` and the `/mcp` call tools both ask it first. Nothing after the last `:` is judged,
/// and no detail repeats the path.
pub(crate) fn path_refusal(path: &str) -> Option<(StatusCode, &'static str, String, &str)> {
    let (obj, has_verb) = path.rsplit_once(':').map_or((path, false), |(o, _)| (o, true));
    let invalid = |detail: String| Some((StatusCode::BAD_REQUEST, "invalid-input", detail, ""));
    let dotted = |p: &str| p.split('/').any(|seg| seg == "." || seg == "..");
    // The second reading finds the `..` of `a/..:x:y`, which the first sees as the segment `..:x`.
    if dotted(obj) || path.split_once(':').is_some_and(|(first, _)| dotted(first)) {
        return invalid("object path has a '.' or '..' segment".into());
    }
    if obj.len() > MAX_OBJECT_PATH_BYTES {
        return invalid(path_cap_detail());
    }
    if has_verb && obj.split('/').any(|seg| seg.starts_with('@')) {
        return invalid("object path uses the reserved '@' namespace".into());
    }
    if obj.contains(':') {
        let detail = "nested verb-property addressing is not yet supported".into();
        return Some((StatusCode::NOT_IMPLEMENTED, "unsupported-feature", detail, path));
    }
    None
}

/// The bound `?meta=access` puts on `write`, `delete` and `manage` (ADR-0201): may this request's credential and
/// write scope change `path` at all. It asks the write paths' own predicates; `PUT` stands for any change.
pub(crate) fn access_bound_admits_change(
    state: &AppState,
    principal: &Principal,
    deleg: &Option<delegation::Delegation>,
    write_scope: Option<&crate::write_scope::WriteScope>,
    path: &str,
) -> bool {
    !state.is_anonymous_under_auth(principal)
        && delegation::deny_change(deleg, &Method::PUT, path).is_none()
        && write_scope.is_none_or(|ws| crate::write_scope::admits_write(ws, path))
}

#[derive(Default)]
struct ResponseMarks {
    /// A read of a bare object, holding whether its caller is signed in.
    object_read: Option<bool>,
    compute: Option<ComputeRequest>,
}

enum ComputeRequest {
    Owner,
    Operator,
    Delegated(Box<Principal>, delegation::Delegation),
}

/// A comma in a quoted value is data, including when the value contains an escaped quote.
fn prefers(headers: &HeaderMap, preference: &[u8]) -> bool {
    headers.get_all("prefer").iter().any(|field| {
        let (mut quoted, mut escaped) = (false, false);
        field
            .as_bytes()
            .split(|&b| {
                if escaped {
                    escaped = false;
                } else if quoted && b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    quoted = !quoted;
                } else if !quoted && b == b',' {
                    return true;
                }
                false
            })
            .any(|part| {
                // RFC 7240 lets respond-async ignore unknown parameters. Compute requires a bare token.
                let token = if preference == b"respond-async" {
                    part.split(|&b| b == b';').next().unwrap_or_default()
                } else {
                    part
                };
                token.trim_ascii().eq_ignore_ascii_case(preference)
            })
    })
}

/// A timed-out store read must still count against both limits (ADR-0175, ADR-0214).
async fn compute_check(
    state: &AppState,
    principal: &Principal,
    stop: std::time::Instant,
    check: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    if std::time::Instant::now() >= stop {
        return false;
    }
    let run = async {
        let Ok(slot) = state.principal_inflight.try_slot(state, principal) else { return false };
        let Ok(permit) = state.acquire_read(principal, "").await else { return false };
        invoke::run_blocking_read(permit, move || {
            let _slot = slot;
            check()
        })
        .await
        .unwrap_or(false)
    };
    tokio::time::timeout_at(stop.into(), run).await.unwrap_or(false) && std::time::Instant::now() < stop
}

impl ComputeRequest {
    fn from_headers(
        state: &AppState,
        headers: &HeaderMap,
        principal: &Principal,
        deleg: &Option<delegation::Delegation>,
    ) -> Option<Self> {
        if principal.is_anonymous() || principal.sub_scope.is_some() || !prefers(headers, b"restact-compute-units") {
            return None;
        }
        if let Some(grant) = deleg {
            return (!grant.read_only).then(|| Self::Delegated(Box::new(principal.clone()), grant.clone()));
        }
        Some(if ancestry_guard::is_operator_request(state, principal, false) { Self::Operator } else { Self::Owner })
    }

    async fn report(self, state: Arc<AppState>, deadline: Option<std::time::Instant>, resp: &mut Response) {
        use crate::request::FuelAudience;
        use axum::http::{header::CACHE_CONTROL, HeaderValue};
        // HTTP verbs may redirect on success. A 304 ran the tree to check its validator too.
        if !(resp.status().is_success() || resp.status().is_redirection()) {
            return;
        }
        let Some(m) = resp.extensions_mut().remove::<crate::request::MeasuredFuel>() else { return };
        match (self, m.audience) {
            (Self::Operator, _) | (Self::Owner, FuelAudience::Owner) => {}
            (Self::Delegated(principal, grant), FuelAudience::Delegated(definitions)) if !definitions.is_empty() => {
                // ADR-0214 reads the store. The answer is settled, so give it time to leave even if a read stalls.
                use std::time::{Duration, Instant};
                let max = Instant::now() + Duration::from_secs(2);
                let stop = deadline.map_or(max, |d| max.min(d - Duration::from_millis(250)));
                let st = state.clone();
                let who = principal.clone();
                let allowed = compute_check(&state, &principal, stop, move || {
                    let grant = Some(grant);
                    definitions.iter().all(|(route, hash)| {
                        Instant::now() < stop && management::may_replace_code(&st, &who, &grant, route, hash, false)
                    })
                })
                .await;
                if !allowed {
                    return;
                }
            }
            _ => return,
        }
        let headers = resp.headers_mut();
        headers.insert("restact-compute-units", m.units.into());
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

/// Dispatcher for `/act/<obj>:<verb>[/<property>]`. A bare verb is invoked
/// (GET function / POST action); a `/<property>` tail (code/policy/meta) is the
/// management plane (GET/PUT/DELETE). OPTIONS reports the supported methods.
#[allow(clippy::too_many_arguments)]
async fn handle_act_inner(
    method: Method,
    is_head: bool,
    State(state): State<Arc<AppState>>,
    Path(path): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    raw_query: Option<String>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    deadline: Option<crate::compile_cache::sched::RequestDeadline>,
    write_scope: Option<Arc<crate::write_scope::WriteScope>>,
    body: Bytes,
    marks: &mut ResponseMarks,
) -> Response {
    // `/a/:x` is the route `/a:x`: rewritten first, so every later check and log sees one spelling.
    let path = crate::registry::join_verb_alias(&path).into_owned();
    // Before any other outcome: the 404 of an unknown verb, PATCH's 405, OPTIONS' 204.
    if let Some((status, code, detail, verb)) = path_refusal(&path) {
        return problem(status, code, detail, verb);
    }
    let (obj, rest) = match (act_shape(&path), path.rsplit_once(':')) {
        (ActShape::Invoke | ActShape::Property, Some(x)) => x,
        _ => {
            // No `:verb` → the bare object path is the data plane (the noun;
            // ADR-0023). With accessor dispatch (ADR-0031) a CRUD request may be
            // mediated by a defined accessor verb; otherwise GET reads the object's
            // stored representation, PUT stores it, etc.
            if method == Method::OPTIONS {
                return options_data_plane(&state, &path);
            }
            // An event stream sets its own caching fields.
            let wants_sse = method == Method::GET && wants_event_stream(&headers) && state.events_enabled;
            if method == Method::GET && !wants_sse {
                marks.object_read = Some(false);
            }
            let (principal, deleg) = match authenticate_request(&state, &headers).await {
                Ok(p) => p,
                Err(resp) => return resp,
            };
            if let Some(signed_in) = &mut marks.object_read {
                *signed_in = principal.subject.is_some();
            }
            // Read and logged before any later refusal, so every operator request that carries a choice is on record.
            let operator = ancestry_guard::is_operator_request(&state, &principal, deleg.is_some());
            marks.compute = ComputeRequest::from_headers(&state, &headers, &principal, &deleg);
            let choice = AccessorChoice::from_headers(&headers);
            if operator && choice != AccessorChoice::None {
                log_accessor_choice(choice, &method, &path, principal.label());
            }
            // ADR-0100 C.8 (D8 (iii)): the data plane's own deciding
            // resolution.
            telemetry::decide_graft(
                headers.get("traceparent").and_then(|v| v.to_str().ok()),
                !principal.is_anonymous(),
            );
            // A JSON body that repeats a member name is refused after authentication
            // (an anonymous mutation is a 401 first, body unparsed) and before any
            // authority or lookup decision.
            if method == Method::PUT {
                if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                    return resp;
                }
                if let Some(resp) = data_plane::refuse_repeated_member(&headers, &body, &path) {
                    return resp;
                }
            }
            // Classified up front (before the sub-token gate below needs
            // them) so ADR-0092 D4 can refuse SSE/`?meta=`
            // reads STRUCTURALLY rather than relying on the branches further
            // down to individually remember to check `sub_scope`.
            let wants_meta_facet = method == Method::GET && params.contains_key("meta");
            // ADR-0092 D4: a path-scoped sub-token's ENTIRE
            // authority is a direct GET/HEAD read of the stored
            // representation of an in-scope object — checked before anything
            // else can run. See `sub_tokens`'s module doc for the full
            // enforcement-scope rationale.
            if let Some(resp) =
                sub_tokens::enforce_object_scope(&principal, &method, &path, wants_sse, wants_meta_facet, &path)
            {
                return resp;
            }
            // ADR-0109 D5: a read-only grant admits only `GET`/`HEAD` here, decided
            // from the method and the grant alone, before policy, existence or the
            // anonymous-mutation rule, so the refusal is no existence oracle.
            if let Some(resp) = delegation::deny_change(&deleg, &method, &path) {
                return resp;
            }
            // ADR-0109 D7: a stream outlives revocation and its read gate runs once,
            // at subscribe, so SSE is refused under delegation whatever the grant.
            if wants_sse {
                if let Some(resp) = delegation::deny_surface(&deleg, &path) {
                    return resp;
                }
            }
            // M3: when auth is configured, an anonymous caller may not mutate.
            if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                return resp;
            }
            // ADR-0187: the request's own write is outside the scope. Decided from the path alone, after the gates above
            // and before any stored state is read, so an existing, an absent and an unreadable object answer alike,
            // and whether or not an accessor would then have served the request.
            if let Some(ws) =
                write_scope.as_deref().filter(|_| matches!(method, Method::PUT | Method::PATCH | Method::DELETE))
            {
                if let Some(resp) = crate::write_scope::refuse_own_write(ws, &path) {
                    access_log(method.as_str(), &format!("/act/{path}"), principal.label(), resp.status());
                    return resp;
                }
            }
            let mut query = ParsedQuery::parse(raw_query.as_deref().unwrap_or(""));
            // Only a DELETE takes `_cascade`; it leaves the query here, so no accessor sees it (ADR-0219).
            let cascade_param = match method {
                Method::DELETE => query.take_refuse_cascade(),
                _ => Ok(false),
            };
            let query = Arc::new(query);
            // The facet the meta branch below serves, so a repeated `meta` is judged by that value.
            let facet = params.get("meta").filter(|_| method == Method::GET);
            let bad_cascade = cascade_param.as_ref().err().cloned();
            if let Some(r) = bad_cascade.or_else(|| object_query_refusal(wants_sse, facet.map(String::as_str), &query))
            {
                let resp = http_util::query_param_problem(&path, &r);
                access_log(method.as_str(), &format!("/act/{path}"), principal.label(), resp.status());
                return resp;
            }
            if let Some(resp) = accessor_choice_refusal(operator, choice, &method, &path) {
                access_log(method.as_str(), &format!("/act/{path}"), principal.label(), resp.status());
                return resp;
            }
            // Event subscription (ADR-0039): a GET on the bare object path with
            // `Accept: text/event-stream` tails that topic's events over SSE
            // instead of returning the JSON representation — content negotiation
            // on the data-plane path. Read-ACL gated like the data-plane GET.
            // M5: only enter the SSE branch when eventing is enabled — the SAME flag
            // that gates the discovery `event-subscriptions` token and host
            // auto-publish. When disabled, a `text/event-stream` GET falls through to
            // the normal data-plane representation (the kill-switch is complete).
            if wants_sse {
                let last_id = last_event_id(&headers, &params);
                // ADR-0083 half 2: `?scope=subtree` opts this connection into
                // descendant deliveries too (the ancestor-walk mechanism). Any other
                // value (or absence) keeps today's exact-topic-only behavior —
                // byte-identical for a client that never sends the parameter.
                let subtree_scope = params.get("scope").map(String::as_str) == Some("subtree");
                // ADR-0233: only `1` opts in; any other value reads as absent.
                let ephemeral = params.get("ephemeral").map(String::as_str) == Some("1");
                let resp = sse_subscribe(
                    &state,
                    &path,
                    &principal,
                    last_id,
                    subtree_scope,
                    ephemeral,
                    Preconditions::any_header(&headers),
                    is_head,
                )
                .await;
                access_log("GET-SSE", &format!("/act/{path}"), principal.label(), resp.status());
                return resp;
            }
            let who = principal.label().to_string();
            // Object metadata channel (ADR-0031): `GET /act/<obj>?meta=<facet>` reads
            // object-level info kept OUT of the representation (today `?meta=policy`,
            // the manage-gated `$policy` read-back). Checked before accessor dispatch
            // so a deployed `:get` accessor can't shadow it, and so it never collides
            // with the `?input=` accessor convention. GET-only.
            if method == Method::GET {
                if let Some(facet) = params.get("meta") {
                    let st = state.clone();
                    let (p2, facet2) = (path.clone(), facet.clone());
                    // `?meta=policy&raw=1` returns the STORED policy (ADR-0034);
                    // default returns the effective (defaults-filled) policy.
                    let raw = params.get("raw").map(|v| matches!(v.as_str(), "1" | "true" | "yes")).unwrap_or(false);
                    let pre = Preconditions::from_headers_deferred(&headers);
                    let may_change = facet == "access"
                        && access_bound_admits_change(&state, &principal, &deleg, write_scope.as_deref(), &path);
                    // ADR-0175: the permit is taken before the hop; `run_blocking_read` carries the span.
                    let permit = match state.acquire_read(&principal, &path).await {
                        Ok(p) => p,
                        Err(resp) => {
                            access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                            return resp;
                        }
                    };
                    let resp = invoke::run_blocking_read(permit, move || {
                        meta_op(&st, &p2, &facet2, &principal, raw, may_change)
                    })
                    .await
                    .unwrap_or_else(|j| {
                        problem(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "internal",
                            crate::http_util::task_failed!(crate::telemetry::facade::TARGET_INVOKE, "meta", path, j)
                                .to_string(),
                            &path,
                        )
                    });
                    // The other facets have no entity-tag, so a tag list never matches and `*` sees
                    // them exist; a refused caller was already answered inside `meta_op`. `access` is
                    // no-store and takes no precondition (ADR-0201 D4).
                    let resp = if resp.status() == StatusCode::OK && facet != "access" {
                        match pre.evaluate_read(None) {
                            Ok(()) => resp,
                            Err(preconditions::ReadPrecondition::Invalid(m)) => {
                                problem(StatusCode::BAD_REQUEST, "invalid-input", m, &path)
                            }
                            Err(preconditions::ReadPrecondition::Failed) => problem(
                                StatusCode::PRECONDITION_FAILED,
                                "precondition-failed",
                                format!("If-Match did not match ?meta={facet} of /act/{path}"),
                                &path,
                            ),
                            Err(preconditions::ReadPrecondition::NotModified) => {
                                empty_response(StatusCode::NOT_MODIFIED)
                            }
                        }
                    } else {
                        resp
                    };
                    access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                    return resp;
                }
            }
            // Accessor dispatch (ADR-0031): if enabled AND a representation accessor
            // for this method resolves on the object (or an ancestor), invoke it
            // through the ordinary verb path — inheriting its policy, capabilities,
            // composition, budget, and idempotency. The accessor's own `execute`
            // policy governs (the object-level override). Dispatch fires only when an
            // accessor is actually deployed, so default deployments are unchanged.
            //
            // NEVER for a sub-scoped principal (ADR-0092 D4): dispatching to an
            // accessor is VERB invocation, which is refused for a sub-token
            // unconditionally — an in-scope GET always falls through to the raw
            // stored-representation read below instead.
            // An operator's `skip-accessor` goes to the stored engine without looking for one.
            if state.accessor_dispatch && principal.sub_scope.is_none() && choice != AccessorChoice::Skip {
                if let Some((kind, candidates)) = accessor_for_method(&method) {
                    // Try each candidate accessor in preference order; the first one
                    // DEPLOYED (ancestry walk) handles the request (ADR-0031/ADR-0037).
                    // GET prefers `:get` (the object's own representation) then `:list`
                    // (collection enumeration); PATCH prefers `:set` (partial/property
                    // write) then `:update` (full replace — back-compat). All candidates
                    // for a method share `kind`, so the response handling is uniform.
                    let note = invoke::lookup_note(&state);
                    let resolved = candidates.iter().enumerate().find_map(|(i, name)| {
                        let route = format!("{path}:{name}");
                        state.exec.resolve_kind(&route).map(|_| (i, route))
                    });
                    #[cfg(test)]
                    crate::tests::lookup_during_reset_tests::looked_up(&path);
                    // A candidate passed over is a miss too.
                    if resolved.as_ref().is_none_or(|(i, _)| *i > 0) {
                        if let Some(resp) = invoke::miss_response(&state, note, &path) {
                            access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                            return resp;
                        }
                    }
                    if let Some((_, route)) = resolved {
                        // An operator asks before writing through another's accessor. Unread facts ask too. The
                        // answer is only early: the frame asks again on the definition it runs.
                        let unchosen = operator && choice != AccessorChoice::Run && method != Method::GET;
                        let marks = crate::request::EdgeMarks { operator_unchosen: unchosen, bare_read: false };
                        if unchosen {
                            let trusted = state.exec.trusted_authors();
                            let ask = state.exec.verb_info(&route).is_none_or(|vi| {
                                crate::policy::operator_must_choose(trusted, &principal, &vi.author_facts())
                            });
                            if ask {
                                let resp = accessor_choice_required(&route);
                                access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                                return resp;
                            }
                        }
                        // A write an accessor serves can't honour a precondition (the
                        // accessor, not the host, decides what is stored), and a request
                        // that carries one must not be run as if it were unconditional:
                        // refuse it before the accessor runs. No store is read, so every
                        // backend and both executors agree.
                        if kind == VerbKind::Action && Preconditions::any_header(&headers) {
                            let resp = precondition_refused(&format!("/act/{path}"), &route);
                            access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                            return resp;
                        }
                        let resp = match kind {
                            VerbKind::Function => {
                                // Mirror the verb GET input rule: the body, or `?input=`, never both.
                                if params.contains_key("input") && !body.is_empty() {
                                    let resp = both_inputs_refused(&route);
                                    access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                                    return resp;
                                }
                                let input = match params.get("input") {
                                    Some(v) => Bytes::copy_from_slice(v.as_bytes()),
                                    None => body,
                                };
                                let pre = Preconditions::from_headers_deferred(&headers);
                                // An HTTP accessor sees the request's own method and answers with its own response (ADR-0161 D15).
                                match invoke::is_http_route(&state, &route) {
                                    Err(e) => http_util::invoke_error_to_problem(&route, e),
                                    Ok(true) => {
                                        invoke::invoke_http_function(
                                            &state,
                                            &route,
                                            crate::http_verb::frame::HttpEntry::accessor(method.as_str())
                                                .with_query(query.clone()),
                                            principal,
                                            input,
                                            pre,
                                            collect_request_headers(&headers, &deleg),
                                            deleg.clone(),
                                            write_scope.clone(),
                                            deadline.map(|d| d.0),
                                        )
                                        .await
                                    }
                                    Ok(false) => {
                                        invoke_op(
                                            &state,
                                            &route,
                                            VerbKind::Function,
                                            principal,
                                            input,
                                            pre,
                                            collect_request_headers(&headers, &deleg),
                                            deleg.clone(),
                                            write_scope.clone(),
                                            deadline.map(|d| d.0),
                                            query.clone(),
                                            crate::request::EdgeMarks { bare_read: true, ..marks },
                                        )
                                        .await
                                    }
                                }
                            }
                            VerbKind::Action => {
                                let idem = match invoke::idempotency_key(&headers, &route) {
                                    Ok(k) => k,
                                    Err(resp) => {
                                        access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                                        return *resp;
                                    }
                                };
                                match invoke::is_http_route(&state, &route) {
                                    Err(e) => http_util::invoke_error_to_problem(&route, e),
                                    Ok(true) => {
                                        invoke::invoke_http_action(
                                            &state,
                                            &route,
                                            crate::http_verb::frame::HttpEntry::accessor(method.as_str())
                                                .with_query(query.clone())
                                                .with_operator_unchosen(unchosen),
                                            principal,
                                            idem,
                                            body,
                                            collect_request_headers(&headers, &deleg),
                                            deleg.clone(),
                                            write_scope.clone(),
                                            deadline.map(|d| d.0),
                                        )
                                        .await
                                    }
                                    Ok(false) => {
                                        invoke_action(
                                            &state,
                                            &route,
                                            principal,
                                            idem,
                                            body,
                                            collect_request_headers(&headers, &deleg),
                                            deleg.clone(),
                                            write_scope.clone(),
                                            deadline.map(|d| d.0),
                                            query.clone(),
                                            marks,
                                        )
                                        .await
                                    }
                                }
                            }
                        };
                        let resp = accessor_undeployed_to_not_found(resp, &route);
                        access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                        // Returning HERE (an accessor served the CRUD request) means the
                        // data-plane mutation path (`data_plane_op` below, which fires
                        // `publish_write_event`/`fire_write_hook`/`on_object_delete`) is bypassed, so the HTTP
                        // request itself fires no lifecycle hook (ADR-0039). Hooks DO
                        // fire on an accessor's own `object.set`/`set-at` writes; the
                        // hook→write→hook recursion is bounded by `MAX_HOOK_DEPTH`.
                        return resp;
                    }
                }
            }
            // No accessor (or dispatch off): serve stored object data. The data
            // plane does synchronous store I/O; run it off the async runtime thread,
            // like the invoke handlers. Every method takes the ADR-0144 per-principal
            // slot and a wasm permit: a PUT/DELETE can fire a lifecycle-hook verb, and
            // a flood of slow reads would otherwise hold every permit.
            let st = state.clone();
            let delegated = deleg.is_some();
            let origin = ancestry_guard::operator_origin(&state, &headers, &principal, delegated);
            let actor = deleg.as_ref().map(|d| d.actor.clone());
            let (p2, m2) = (path.clone(), method.clone());
            // One parser for the data plane's `If-Match` / `If-None-Match`. A
            // malformed value is carried down and refused with a 400 only after
            // the caller's authority is established (RFC 9110 13.2.1), so a
            // caller without authority gets the 403/404 it would get anyway.
            let refuse_cascade = cascade_param.unwrap_or(false);
            let pre = if matches!(method, Method::GET | Method::HEAD | Method::PUT | Method::DELETE) {
                let mut pre = Preconditions::from_headers_deferred(&headers);
                pre.refuse_cascade = refuse_cascade;
                // These take no parameter at all. Carried with the headers, so the refusal waits for the
                // caller's authority and a hidden object answers as an absent one (ADR-0216).
                if let Some(r) = builtin_refusal(&[], "an object takes no query parameters", &query) {
                    pre.invalid = Some(r.detail);
                    pre.refused_parameter = Some(r.parameter);
                }
                pre
            } else {
                Preconditions::default()
            };
            // A repeated Content-Type is read first-wins by `HeaderMap::get`, so a filter
            // keyed on the last or joined value would see a different type than the host
            // acts on (#660). Refuse it here, after the same auth/M3/accessor steps.
            if method == Method::PUT && headers.get_all(CONTENT_TYPE).iter().count() > 1 {
                let resp = problem(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "invalid-input",
                    "the request carries more than one Content-Type; send exactly one".into(),
                    &path,
                );
                access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
                return resp;
            }
            let content_type = header_str(&headers, CONTENT_TYPE).map(String::from);
            // The slot moves into the blocking closure, so a dropped request keeps it
            // until the store read ends (ADR-0144).
            let slot = match state.principal_inflight.try_acquire(&state, &principal, &path) {
                Ok(s) => s,
                Err(r) => {
                    access_log(method.as_str(), &format!("/act/{path}"), &who, r.status());
                    return r;
                }
            };
            let resp = run_wasm_blocking(&state.wasm_limiter, move || {
                let _slot = slot;
                // ADR-0109 D9: the write's lifecycle events carry the actor.
                crate::wasm_exec::with_request_deadline(deadline.map(|d| d.0), || {
                    delegation::with_request_actor(actor, || {
                        data_plane_op(&st, &p2, &m2, &principal, body, pre, content_type, origin)
                    })
                })
            })
            .await
            .unwrap_or_else(|j| {
                problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(crate::telemetry::facade::TARGET_INVOKE, "data-plane", path, j)
                        .to_string(),
                    &path,
                )
            });
            access_log(method.as_str(), &format!("/act/{path}"), &who, resp.status());
            return resp;
        }
    };
    let (verb, property) = match rest.split_once('/') {
        Some((v, p)) => (v, Some(p.to_string())),
        None => (rest, None),
    };
    let route = format!("{obj}:{verb}");

    if method == Method::OPTIONS {
        return options_for(&state, &route, property.as_deref());
    }

    let (principal, deleg) = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    marks.compute = ComputeRequest::from_headers(&state, &headers, &principal, &deleg);
    // ADR-0100 C.8 (D8 (iii)): the verb/management arm's own deciding
    // resolution.
    telemetry::decide_graft(headers.get("traceparent").and_then(|v| v.to_str().ok()), !principal.is_anonymous());
    // ADR-0052: a write at a native verb's route, or one that would override it, is refused here, before the
    // body is parsed, the in-flight slot, the compile and the wasm permit, so it spends no quota. An anonymous
    // caller on an authenticated host is 401 first, as everywhere.
    if let Some(prop) = property.as_deref() {
        if let Some(resp) =
            management::native_property_refusal(&state, &principal, deleg.is_some(), &route, prop, &method)
        {
            // The sub-token and delegation refusals below decide on the credential alone and keep their codes.
            if let Some(r) = deny_anonymous_mutation(&state, &principal, &method)
                .or_else(|| sub_tokens::deny_unscoped(&principal, &route))
                .or_else(|| delegation::deny_change(&deleg, &method, &route))
            {
                return r;
            }
            return resp;
        }
    }
    // A JSON body that repeats a member name is refused after authentication (an
    // anonymous mutation is a 401 first, body unparsed) and before any authority or
    // lookup decision.
    if matches!(
        (property.as_deref(), &method),
        (Some("policy"), &Method::PUT) | (Some("props"), &Method::PUT) | (Some("rollback"), &Method::POST)
    ) {
        if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
            return resp;
        }
        if let Some(resp) = strict_json::repeat_refusal(&body, &route) {
            return resp;
        }
        // #863: U+0000 in a string or member name, likewise refused before any lookup.
        if let Some(resp) = strict_json::nul_refusal(&body, &route) {
            return resp;
        }
    }
    // ADR-0092 D4: a path-scoped sub-token has NO authority on
    // this arm at all — verb invocation (function via GET or action via
    // POST) and every management-plane property read/write
    // (`:verb/code|policy|props|history`) are refused unconditionally,
    // regardless of method. A v1 sub-token's only permitted operation is a
    // direct GET/HEAD on the BARE object path (the other arm of this
    // function, above) — `obj:verb...` is never that, even when `obj` is
    // itself in scope and the method is GET (closes C1/H3/L13/L14 — see
    // `sub_tokens`'s module doc for the full reasoning).
    if let Some(resp) = sub_tokens::deny_unscoped(&principal, &route) {
        return resp;
    }
    // ADR-0109 D5: a read-only grant admits only `GET` (HEAD arrives here as GET)
    // on this arm: a function invocation or a management-plane read. An action,
    // a `:verb/code|policy|props` write and a rollback are changes. Decided from
    // the method and the grant alone, before policy or existence.
    if let Some(resp) = delegation::deny_change(&deleg, &method, &route) {
        return resp;
    }
    // The 405 sites below (a wrong-method invocation, a method the property does
    // not support) all get the OPTIONS method set as `Allow`.
    let allow_prop = property.clone();
    // The query is decoded once. A property route reads it only to refuse it.
    let query = Arc::new(ParsedQuery::parse(raw_query.as_deref().unwrap_or("")));
    let resp = match property {
        Some(prop) => {
            // M3: a `:verb` management mutation (PUT/DELETE on code/policy/props) is
            // owner-gated, so an anonymous caller may not perform it when auth is
            // configured. Action INVOCATION (the `None` arm below) is execute-policy-
            // gated, so a public action may still be invoked anonymously.
            if let Some(resp) = deny_anonymous_mutation(&state, &principal, &method) {
                return resp;
            }
            // No property defines a parameter. Ignored, `_cascade` would let a DELETE of the code remove a verb for a
            // client that asked to keep it (ADR-0219).
            if let Some(r) = property_refusal(&query) {
                let r = if prop == "code" && method == Method::PUT { r.escaped() } else { r };
                return http_util::query_param_problem(&route, &r);
            }
            // The management plane can do CPU-bound wasm work (compile-only source
            // validation on PUT :code) and synchronous FsStore I/O; run it off the
            // async runtime thread like the data plane / invoke handlers (perf-F5).
            let st = state.clone();
            let (r2, pr, h2, m2, dg) =
                (route.clone(), principal.clone(), headers.clone(), method.clone(), deleg.clone());
            // ADR-0100 D4 "the one non-obvious wiring step" (see `invoke.rs`'s
            // `run_wasm_blocking` doc comment): carry both the span and the dispatch
            // across the thread hop, or `object_binding_gate`'s `restact.policy` span
            // (and the `restact.verb.*` management spans) minted inside `property_op`
            // are silently dropped by a thread-local-only subscriber.
            let carry_span = tracing::Span::current();
            let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
            // restact#491 / ADR-0123: the three writes that re-validate a source verb hold an
            // in-flight wasm permit like an invocation. It is taken HERE, before the blocking
            // task takes the per-verb lock, so the order (permit, then lock) matches
            // `POST /act/modules`; a bounded wait, then 503 + Retry-After.
            let validates = matches!(
                (prop.as_str(), &method),
                ("code", &Method::PUT) | ("policy", &Method::PUT) | ("rollback", &Method::POST)
            );
            let slot = if validates {
                match state.principal_inflight.try_acquire(&state, &principal, &route) {
                    Ok(s) => s,
                    Err(r) => return r,
                }
            } else {
                None
            };
            // ADR-0164 D4: a code replace, rollback or policy write on a component compiles under the
            // scheduler here, before the permit and any lock; the commit below carries the result.
            let charge = {
                let (exec, tenant) = (state.exec.clone(), principal.label().to_string());
                crate::compile_cache::ChargeHandle::new(move |fuel| exec.quota_debit(&tenant, fuel))
            };
            let planned = if validates {
                management::plan_property_write(
                    &state, &route, &prop, &method, &principal, &deleg, &headers, &body, deadline, &charge,
                )
                .await
            } else {
                None
            };
            let permit = if validates {
                match invoke::acquire_wasm_permit(&state.wasm_limiter, Some(std::time::Duration::from_secs(5))).await {
                    Some(p) => Some(p),
                    None => return http_util::wasm_saturated_problem(&route),
                }
            } else {
                None
            };
            // ADR-0175: a property read (`code`, `policy`, `meta`, `access`, `props`, `history`) takes a read permit
            // before the hop; the validating writes keep their wasm permit and other writes keep the bare hop.
            let read_permit = if !validates && method == Method::GET {
                match state.acquire_read(&principal, &route).await {
                    Ok(p) => Some(p),
                    Err(r) => return r,
                }
            } else {
                None
            };
            let run = move || {
                let _slot = slot;
                let mut charge = charge;
                charge.mark_inline();
                tracing::dispatcher::with_default(&carry_dispatch, || {
                    let _entered = carry_span.enter();
                    crate::wasm_exec::on_blocking_pool(|| {
                        property_op(&st, &r2, &prop, &m2, &pr, &dg, &h2, body, planned)
                    })
                })
            };
            let joined = match (permit, read_permit) {
                (Some(p), _) => invoke::run_with_permit(p, run).await,
                (None, Some(rp)) => invoke::run_blocking_read(rp, run).await,
                (None, None) => tokio::task::spawn_blocking(run).await,
            };
            joined.unwrap_or_else(|j| {
                problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(crate::telemetry::facade::TARGET_MGMT, "management", route, j)
                        .to_string(),
                    &route,
                )
            })
        }
        None => match method {
            Method::GET => {
                // `access_token` and a `_` name are refused whatever the verb is, so before it resolves.
                if let Some(r) = crate::query_params::request_only_refusal(&query) {
                    let resp = http_util::query_param_problem(&route, &r);
                    log_invocation_access("GET", &route, principal.label(), resp.status());
                    return resp;
                }
                // A function reads its input from the request body, but a browser
                // cannot attach a body to a GET (the Fetch standard forbids it).
                // The query `?input=…` carries it instead — and, being part of the
                // URL, it participates in the cache key, which is exactly right for
                // a safe/cacheable function (ADR-0021). A request carrying both is
                // refused: a body-derived response must not sit under a URL keyed
                // by `?input=`.
                if params.contains_key("input") && !body.is_empty() {
                    let resp = both_inputs_refused(&route);
                    log_invocation_access("GET", &route, principal.label(), resp.status());
                    return resp;
                }
                let input = match params.get("input") {
                    Some(v) => Bytes::copy_from_slice(v.as_bytes()),
                    None => body,
                };
                let pre = Preconditions::from_headers_deferred(&headers);
                // ADR-0100 D10: capture the subject before `principal` moves
                // into `invoke_op` below, so a `RESTACT_ACCESS_LOG_INVOCATIONS`
                // access line can still name who made the call.
                let who = principal.label().to_string();
                let http = match invoke::is_http_route(&state, &route) {
                    Ok(http) => http,
                    Err(e) => {
                        let resp = http_util::invoke_error_to_problem(&route, e);
                        log_invocation_access("GET", &route, &who, resp.status());
                        return resp;
                    }
                };
                #[cfg(test)]
                crate::tests::lookup_during_reset_tests::looked_up(&route);
                let resp = if http {
                    invoke::invoke_http_function(
                        &state,
                        &route,
                        invoke::route_entry(&state, "GET", &uri, &headers).with_query(query.clone()),
                        principal,
                        input,
                        pre,
                        collect_request_headers(&headers, &deleg),
                        deleg.clone(),
                        write_scope.clone(),
                        deadline.map(|d| d.0),
                    )
                    .await
                } else {
                    invoke_op(
                        &state,
                        &route,
                        VerbKind::Function,
                        principal,
                        input,
                        pre,
                        collect_request_headers(&headers, &deleg),
                        deleg.clone(),
                        write_scope.clone(),
                        deadline.map(|d| d.0),
                        query.clone(),
                        Default::default(),
                    )
                    .await
                };
                log_invocation_access("GET", &route, &who, resp.status());
                resp
            }
            Method::POST => {
                if let Some(r) = crate::query_params::request_only_refusal(&query) {
                    let resp = http_util::query_param_problem(&route, &r);
                    log_invocation_access("POST", &route, principal.label(), resp.status());
                    return resp;
                }
                // An action's writes are buffered and committed by the verb, not
                // checked against a stored tag, so a precondition on it can't be
                // honoured: refuse it rather than run the action unconditionally.
                if Preconditions::any_header(&headers) {
                    let note = invoke::lookup_note(&state);
                    match state.exec.resolve_kind(&route) {
                        Some(VerbKind::Action) => return precondition_refused(&format!("/act/{route}"), &route),
                        Some(VerbKind::Function) => {}
                        None => {
                            if let Some(resp) = invoke::miss_response(&state, note, &route) {
                                log_invocation_access("POST", &route, principal.label(), resp.status());
                                return resp;
                            }
                        }
                    }
                }
                // The cap is a validity check on the header, so it holds in async mode too.
                // A verify-gated route ignores the header (draft, "Idempotency-Key"), so a malformed one is no refusal.
                let ignore_key = match invoke::verify_gate(&state, &route) {
                    Ok(gate) => gate.is_some(),
                    Err(e) => {
                        let resp = http_util::invoke_error_to_problem(&route, e);
                        log_invocation_access("POST", &route, principal.label(), resp.status());
                        return resp;
                    }
                };
                let idem = match invoke::idempotency_key(&headers, &route) {
                    _ if ignore_key => None,
                    Ok(k) => k,
                    Err(resp) => {
                        log_invocation_access("POST", &route, principal.label(), resp.status());
                        return *resp;
                    }
                };
                // An HTTP verb answers with its own response, so `Prefer: respond-async` is ignored (ADR-0161 D14).
                let http = match invoke::is_http_route(&state, &route) {
                    Ok(http) => http,
                    Err(e) => {
                        let resp = http_util::invoke_error_to_problem(&route, e);
                        log_invocation_access("POST", &route, principal.label(), resp.status());
                        return resp;
                    }
                };
                #[cfg(test)]
                crate::tests::lookup_during_reset_tests::looked_up(&route);
                if http {
                    let who = principal.label().to_string();
                    let resp = invoke::invoke_http_action(
                        &state,
                        &route,
                        invoke::route_entry(&state, "POST", &uri, &headers).with_query(query.clone()),
                        principal,
                        idem,
                        body,
                        collect_request_headers(&headers, &deleg),
                        deleg.clone(),
                        write_scope.clone(),
                        deadline.map(|d| d.0),
                    )
                    .await;
                    log_invocation_access("POST", &route, &who, resp.status());
                    return with_allow_on_405(&state, &route, None, resp);
                }
                // F-4: `Prefer: respond-async` → 202 + operation resource.
                let want_async = prefers(&headers, b"respond-async");
                // Operations are owner-scoped by the caller's label, and every
                // anonymous caller shares "anonymous", so under configured auth an
                // anonymous caller's preference is ignored and the action runs
                // synchronously (like its Idempotency-Key, see `invoke_action`).
                let want_async = want_async && !state.is_anonymous_under_auth(&principal);
                if want_async {
                    // ADR-0100 D10 fix round (R4/I5): `start_async` returns
                    // before this branch could log — an async-accepted
                    // invocation must still emit exactly one `access` line,
                    // carrying the RESPONSE the caller received (202, or a
                    // quota/saturation refusal), same as a synchronous call.
                    let who = principal.label().to_string();
                    let resp = start_async(
                        &state,
                        &route,
                        principal,
                        body,
                        deleg.clone(),
                        write_scope.clone(),
                        idem,
                        query.clone(),
                    )
                    .await;
                    log_invocation_access("POST", &route, &who, resp.status());
                    return resp;
                }
                let who = principal.label().to_string();
                let resp = invoke_action(
                    &state,
                    &route,
                    principal,
                    idem,
                    body,
                    collect_request_headers(&headers, &deleg),
                    deleg.clone(),
                    write_scope.clone(),
                    deadline.map(|d| d.0),
                    query.clone(),
                    Default::default(),
                )
                .await;
                log_invocation_access("POST", &route, &who, resp.status());
                resp
            }
            // The status is the one every method gets here; the detail says nothing of the verb.
            Method::PUT => {
                let note = invoke::lookup_note(&state);
                let (status, code) = match state.exec.resolve_kind(&route) {
                    Some(_) => (StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed"),
                    None => match invoke::miss_response(&state, note, &route) {
                        Some(resp) => return resp,
                        None => (StatusCode::NOT_FOUND, "not-found"),
                    },
                };
                let detail =
                    "PUT on a verb's address does nothing: create a verb with POST /act/modules, and edit the \
                              code of one with PUT on its /code";
                problem(status, code, detail.into(), &route)
            }
            _ => problem(
                StatusCode::METHOD_NOT_ALLOWED,
                "method-not-allowed",
                "invoke with GET (function) or POST (action); manage code via :verb/code".into(),
                &route,
            ),
        },
    };
    with_allow_on_405(&state, &route, allow_prop.as_deref(), resp)
}

/// An operator request that names a choice, whatever becomes of it (ADR-0031).
fn log_accessor_choice(choice: AccessorChoice, method: &Method, path: &str, who: &str) {
    tracing::info!(
        target: telemetry::facade::TARGET_MGMT,
        "operator accessor choice: {} by {} on {method} '{}'",
        choice.entries(),
        crate::egress::escape_field(who),
        crate::egress::escape_field(path)
    );
}

/// The refusal an accessor choice earns on its own, decided before anything runs (ADR-0031): `skip-accessor` from
/// anyone but an operator, both values, or `skip-accessor` where there is no plain operation to go to.
fn accessor_choice_refusal(operator: bool, choice: AccessorChoice, method: &Method, path: &str) -> Option<Response> {
    let skips = matches!(choice, AccessorChoice::Skip | AccessorChoice::Both);
    if !operator {
        let detail = "skip-accessor is for an operator's own request";
        return skips.then(|| problem(StatusCode::FORBIDDEN, "forbidden", detail.to_string(), path));
    }
    let detail = match choice {
        AccessorChoice::Both => "send run-accessor or skip-accessor, not both",
        AccessorChoice::Skip if !matches!(*method, Method::PUT | Method::DELETE) => {
            "skip-accessor applies to PUT and DELETE only"
        }
        _ => return None,
    };
    Some(problem(StatusCode::BAD_REQUEST, "invalid-input", detail.to_string(), path))
}

/// `403 forbidden` for an operator's object write that would run an accessor another owns or wrote. It names neither.
fn accessor_choice_required(route: &str) -> Response {
    problem(StatusCode::FORBIDDEN, "forbidden", crate::policy::accessor_choice_detail(route), route)
}

/// `400 invalid-input` for an `If-Match` / `If-None-Match` on a request whose
/// route can't evaluate it (an accessor-served write, a verb-route action).
fn precondition_refused(route: &str, instance: &str) -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-input",
        format!(
            "{route} does not accept If-Match or If-None-Match: the write is made by a verb, not checked against a stored ETag. Resend without the header"
        ),
        instance,
    )
}

/// `400 invalid-input` for a function request carrying both `?input=` and a body: a body-derived
/// response must not sit under a URL whose cache key is the `?input=` value.
fn both_inputs_refused(route: &str) -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-input",
        "a function request takes its input from the `input` query parameter or the request body, not both".to_string(),
        route,
    )
}

pub(crate) fn header_str(headers: &HeaderMap, name: axum::http::header::HeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// Snapshot the request headers (names lowercased) for the verb request context
/// (ADR-0052/0053): a native verb reads `Accept` for negotiation and, e.g.,
/// `Signature`/`Digest`/`Date` for federation. Non-UTF-8 header values are dropped.
pub(crate) fn collect_request_headers(
    headers: &HeaderMap,
    deleg: &Option<delegation::Delegation>,
) -> Vec<(String, String)> {
    headers
        .iter()
        // ADR-0109 D7: under delegation a verb is never handed the raw delegated
        // bearer to replay, so `Authorization` is withheld from the request
        // context (a native verb's `NativeCtx::header` reads only this).
        .filter(|(k, _)| deleg.is_none() || !delegation::withheld_header(k.as_str()))
        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str().to_ascii_lowercase(), s.to_string())))
        .collect()
}

/// ADR-0138 A3: the accessor resolved at the dispatch pre-check and was undeployed before the call
/// ran. The bare path named no verb, so the caller gets the data plane's `404 not-found`, never
/// `verb-not-deployed`.
fn accessor_undeployed_to_not_found(resp: Response, route: &str) -> Response {
    if resp.extensions().get::<http_util::VerbNotDeployedMarker>().is_some() {
        return problem(StatusCode::NOT_FOUND, "not-found", "not found".into(), route);
    }
    resp
}

/// The accessor names a bare-object `GET` dispatches to, in preference order.
pub(crate) const GET_ACCESSORS: &[&str] = &["get", "list"];

/// The representation accessors a bare-object HTTP method may dispatch to, in
/// **preference order**, plus the kind they share (ADR-0031 + ADR-0037, draft
/// §Active Properties). The first candidate actually deployed handles the request:
///
/// - `GET` → `get` (the object's own representation) then `list` (collection
///   enumeration) — both functions.
/// - `PUT` → `update` (full replace).
/// - `PATCH` → `set` (single-property / partial write) then `update` (full replace,
///   so a PATCH still reaches a `:update`-only object — back-compatible).
/// - `POST` → `create`; `DELETE` → `delete`.
///
/// Other methods have no accessor mapping. All candidates for a given method share
/// the returned `VerbKind`, so the caller's response handling is uniform.
fn accessor_for_method(method: &Method) -> Option<(VerbKind, &'static [&'static str])> {
    match *method {
        Method::GET => Some((VerbKind::Function, GET_ACCESSORS)),
        Method::PUT => Some((VerbKind::Action, &["update"])),
        Method::PATCH => Some((VerbKind::Action, &["set", "update"])),
        Method::POST => Some((VerbKind::Action, &["create"])),
        Method::DELETE => Some((VerbKind::Action, &["delete"])),
        _ => None,
    }
}

#[cfg(test)]
mod accessor_undeployed_tests {
    use super::*;
    use axum::http::StatusCode;

    async fn body_of(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec()
    }

    #[tokio::test]
    async fn an_absent_accessor_becomes_the_data_planes_not_found() {
        let marked = http_util::invoke_error_to_problem("r", wasm_exec::InvokeError::VerbNotDeployed);
        assert_eq!(marked.status(), StatusCode::NOT_FOUND);
        let out = accessor_undeployed_to_not_found(marked, "p/o");
        assert_eq!(out.status(), StatusCode::NOT_FOUND);
        let v: serde_json::Value = serde_json::from_slice(&body_of(out).await).expect("json");
        assert_eq!((v["restact_code"].as_str(), v["detail"].as_str()), (Some("not-found"), Some("not found")), "{v}");
    }

    #[tokio::test]
    async fn a_deployed_accessors_own_not_found_is_untouched_byte_for_byte() {
        for body in [
            // Its own `not-found`, and a body that merely mentions the absent-route code.
            http_util::invoke_error_to_problem(
                "r",
                wasm_exec::InvokeError::Guest { code: "not-found".into(), message: "mine".into() },
            ),
            http_util::problem(StatusCode::NOT_FOUND, "not-found", "restact_code verb-not-deployed".into(), "r"),
        ] {
            // Rebuild from the original parts so the response extensions (the marker) survive.
            let (parts, b) = body.into_parts();
            let bytes_in = axum::body::to_bytes(b, usize::MAX).await.expect("body").to_vec();
            let rebuilt = Response::from_parts(parts, Body::from(bytes_in.clone()));
            let out = accessor_undeployed_to_not_found(rebuilt, "p/o");
            assert_eq!(out.status(), StatusCode::NOT_FOUND);
            assert_eq!(body_of(out).await, bytes_in);
        }
    }

    #[tokio::test]
    async fn a_success_passes_through() {
        let out = accessor_undeployed_to_not_found(Response::new(Body::from("hello")), "p/o");
        assert_eq!(out.status(), StatusCode::OK);
        assert_eq!(body_of(out).await, b"hello");
    }

    /// The race this guards (an accessor undeployed between the dispatch pre-check and the call)
    /// is not driven through the router: that would need a full delegating `Executor` whose
    /// `resolve_kind` claims an undeployed accessor. The route is untested end to end; this pins
    /// only that the call site is the response of the bare-path accessor arm.
    #[test]
    fn the_bare_path_arm_applies_the_conversion() {
        let src = include_str!("dispatch.rs");
        // Two occurrences: the call site, and this literal.
        assert_eq!(src.matches("let resp = accessor_undeployed_to_not_found(resp, &route);").count(), 2);
    }
}

#[cfg(test)]
mod shared_cache_tests {
    use axum::http::{header::CACHE_CONTROL, HeaderValue};
    use axum::response::Response;

    fn after(values: &[&'static str]) -> Vec<String> {
        let mut resp = Response::new(axum::body::Body::empty());
        for v in values {
            resp.headers_mut().append(CACHE_CONTROL, HeaderValue::from_static(v));
        }
        super::keep_from_shared_caches(&mut resp);
        resp.headers().get_all(CACHE_CONTROL).iter().map(|v| v.to_str().unwrap().to_string()).collect()
    }

    #[test]
    fn what_a_shared_cache_may_keep_is_replaced() {
        for values in
            [&[][..], &["public"][..], &["public, max-age=60"][..], &["max-age=60"][..], &["public", "max-age=1"][..]]
        {
            assert_eq!(after(values), ["private, no-cache"], "{values:?}");
        }
    }

    #[test]
    fn private_and_no_store_are_left_alone() {
        for values in
            [&["private"][..], &["no-store"][..], &["Private, max-age=60"][..], &["max-age=0", "no-store"][..]]
        {
            assert_eq!(after(values), values, "{values:?}");
        }
    }
}

#[cfg(test)]
mod compute_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test]
    async fn a_delegated_compute_check_holds_both_limits_until_the_read_finishes() {
        let mut st = crate::tests::http_tests::fresh_state();
        let state = Arc::get_mut(&mut st).unwrap();
        state.principal_inflight = Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(1), None));
        state.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::new(Some(1), None, Duration::ZERO));
        let who = Principal { subject: Some("alice".into()), ..Default::default() };
        let stop = Instant::now() + Duration::from_secs(5);
        let slot = state.principal_inflight.try_slot(state, &who).unwrap();
        assert!(!compute_check(state, &who, stop, || true).await);
        drop(slot);
        let permit = state.acquire_read(&who, "").await.unwrap();
        assert!(!compute_check(state, &who, stop, || true).await);
        drop(permit);
        assert!(compute_check(state, &who, stop, || true).await);

        // A detached blocking read still owns its slots after the response has left.
        let (tx, rx) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let slow = compute_check(state, &who, Instant::now() + Duration::from_millis(500), move || {
            started.send(()).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            true
        });
        let (result, began) = tokio::join!(slow, ready);
        began.unwrap();
        assert!(!result);
        assert!(state.principal_inflight.try_slot(state, &who).is_err());
        assert!(state.acquire_read(&who, "").await.is_err());
        tx.send(()).unwrap();
    }
}
