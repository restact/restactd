//! HTTP middleware: body-limit problems, the delegation-recognised task-local, request spans and CORS.

use crate::*;
use tower::util::MapRequest;

pub(crate) fn body_too_large_problem() -> Response {
    problem(StatusCode::PAYLOAD_TOO_LARGE, "payload-too-large", "request body is over the size limit".into(), "")
}

/// Rewrites a 413 that is not already a problem document (axum's `DefaultBodyLimit` rejection).
pub(crate) async fn body_limit_problem_middleware(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let resp = next.run(req).await;
    let is_problem = resp
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/problem+json"));
    if resp.status() == StatusCode::PAYLOAD_TOO_LARGE && !is_problem {
        let mut problem = body_too_large_problem();
        // A layer inside this one may have marked the answer, as the grants routes do with `no-store`.
        if let Some(cache) = resp.headers().get(axum::http::header::CACHE_CONTROL) {
            problem.headers_mut().insert(axum::http::header::CACHE_CONTROL, cache.clone());
        }
        return problem;
    }
    resp
}

/// A status whose response has no body, so an empty one says nothing about a length (RFC 9110 §8.6).
pub(crate) fn is_bodyless(status: StatusCode) -> bool {
    status.is_informational() || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
}

/// After every layer, axum gives a body of exact size a `Content-Length`, `0` on an empty `204` or `304`. So the body
/// of a bodyless status states no size; hyper adds none for those either. A `304` may state the `200`'s length, and a
/// `1xx` or `204` may state none.
pub(crate) async fn bodyless_length_middleware(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut resp = next.run(req).await;
    if !is_bodyless(resp.status()) {
        return resp;
    }
    if resp.status() != StatusCode::NOT_MODIFIED {
        resp.headers_mut().remove(axum::http::header::CONTENT_LENGTH);
    }
    resp.map(|_| axum::body::Body::new(UnsizedEmpty))
}

/// An empty body that does not say it is zero bytes long.
struct UnsizedEmpty;

impl http_body::Body for UnsizedEmpty {
    type Data = axum::body::Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        std::task::Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        true
    }
}

tokio::task_local! {
    /// ADR-0109 D4: whether the router serving this request recognises delegated
    /// tokens. Set by [`build_router_assembled`]'s layer; absent (outside any
    /// router, e.g. a direct call) reads as `false`, the refusing default.
    pub(crate) static DELEGATION_RECOGNISED: bool;
}

/// Does the router serving the current request recognise delegated tokens?
pub(crate) fn delegation_recognised() -> bool {
    DELEGATION_RECOGNISED.try_with(|v| *v).unwrap_or(false)
}

/// Run `fut` as a request served by a router whose recognition is `recognised`
/// (for a caller outside the router's own scope, such as the anonymous-share classifier).
pub(crate) async fn with_delegation_recognised<F: std::future::Future>(recognised: bool, fut: F) -> F::Output {
    DELEGATION_RECOGNISED.scope(recognised, fut).await
}

/// The `http.server` middleware span (ADR-0100 D4): method + matched route
/// template, `http.route` present only when [`axum::extract::MatchedPath`]
/// resolved (absent on an unmatched/fallback path — the `MatchedPath` docs'
/// own "Accessing `MatchedPath` via extensions" pattern, read BEFORE
/// `next.run` consumes the request). Status is recorded on the way out.
/// Bounds `http.request.method` to a fixed set for metric cardinality (D5) —
/// an arbitrary custom method string is folded into `"_OTHER"`, mirroring
/// the semconv guidance the span-side field already follows loosely.
fn http_method_label(m: &Method) -> &'static str {
    match *m {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::PATCH => "PATCH",
        Method::HEAD => "HEAD",
        Method::OPTIONS => "OPTIONS",
        Method::CONNECT => "CONNECT",
        Method::TRACE => "TRACE",
        _ => "_OTHER",
    }
}

pub(crate) async fn http_server_span_middleware(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use tracing::Instrument as _;
    let metric_start = std::time::Instant::now();
    let method = req.method().as_str();
    let method_label = http_method_label(req.method());
    let scheme = req.uri().scheme_str().unwrap_or("http");
    let scheme_label: &'static str = if scheme == "https" { "https" } else { "http" };
    // The raw `Host` header value is validated by
    // `telemetry::facade::server_address` (host[:port] grammar, ≤ 253 bytes)
    // BEFORE it ever reaches a span field — an unparsed/oversized/userinfo-
    // carrying Host header leaves `server.address` absent, never truncated
    // or recorded verbatim.
    let raw_host = req.headers().get(axum::http::header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let validated_address = telemetry::facade::server_address(raw_host);
    let matched_route = crate::server::dispatch::answering_route(&req);
    let span = telemetry::facade::http_server_span(method, scheme);
    if let Some(route) = matched_route {
        telemetry::facade::record_http_route(&span, route);
    }
    if let Some(address) = validated_address {
        telemetry::facade::record_server_address(&span, address);
    }
    // The duration point outlives the request, so the route is copied, but only for a metric that is exported.
    let metric_route = matched_route.filter(|_| telemetry::metrics::enabled()).map(str::to_string);
    // ADR-0100 review B2: `active`'s `Drop` is the ONLY thing that must run on
    // every exit path, including a client abort — when the peer disconnects
    // while this future is still awaiting `next.run(req).await`, hyper drops
    // the whole in-flight service future rather than letting it run to
    // completion, so any code written to run "after the `.await`" (the
    // pre-fix shape here) silently never executes. `active` is constructed
    // INSIDE the instrumented async block (so it is dropped when THAT
    // future is dropped, not merely when this outer fn returns) and released
    // explicitly on the normal-completion path; the ruling is explicit that
    // an aborted request records NO duration point (never a status-less one)
    // — `active`'s `Drop` decrements the gauge and stops, nothing else.
    async move {
        let mut active = HttpActiveGuard::new(method_label, Some(scheme_label));
        let resp = next.run(req).await;
        let status = resp.status();
        telemetry::facade::record_http_status(&tracing::Span::current(), status.as_u16());
        active.release();
        telemetry::facade::record_http_duration(
            method_label,
            metric_route.as_deref(),
            status,
            Some(scheme_label),
            metric_start.elapsed().as_secs_f64(),
        );
        resp
    }
    .instrument(span)
    .await
}

/// ADR-0100 review B2: `http.server.active_requests`'s `+1`/`-1` pairing,
/// made abort-safe with a drop guard — `Self::new` records `+1`; `release`
/// (the normal-completion path) records `-1` and marks itself done so `Drop`
/// is a no-op; a `Drop` that runs WITHOUT a prior `release` (the future was
/// cancelled mid-request) records the same `-1` and, deliberately, nothing
/// else — no duration point for a request that never finished.
struct HttpActiveGuard {
    method: &'static str,
    scheme: Option<&'static str>,
    released: bool,
}

impl HttpActiveGuard {
    fn new(method: &'static str, scheme: Option<&'static str>) -> Self {
        telemetry::facade::record_http_active(1, method, scheme);
        Self { method, scheme, released: false }
    }

    fn release(&mut self) {
        if !self.released {
            telemetry::facade::record_http_active(-1, self.method, self.scheme);
            self.released = true;
        }
    }
}

impl Drop for HttpActiveGuard {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum CorsList {
    Allow,
    Expose,
}

/// The REST:ACT CORS Header Fields registry (restact/restact, `registries/cors-header-fields.md`), the one source
/// of both lists (ADR-0213): (field, list, the feature token the row binds under; `None` binds every host).
/// The registry lets a server add fields: `restact-warning` is this host's own. `content-disposition` binds every
/// host, not its registry token: script-capable blobs and verb output carry it without that feature.
const CORS_FIELDS: &[(&str, CorsList, Option<&str>)] = &[
    ("authorization", CorsList::Allow, None),
    ("content-type", CorsList::Allow, None),
    ("if-match", CorsList::Allow, None),
    ("if-none-match", CorsList::Allow, None),
    ("idempotency-key", CorsList::Allow, None),
    ("prefer", CorsList::Allow, None),
    ("restact-want-compute", CorsList::Allow, Some("compute-used")),
    (crate::write_scope::FIELD, CorsList::Allow, Some("invocation-write-scope")),
    ("last-event-id", CorsList::Allow, Some("event-subscriptions")),
    ("mcp-protocol-version", CorsList::Allow, Some("mcp-facet")),
    ("mcp-method", CorsList::Allow, Some("mcp-facet")),
    ("mcp-name", CorsList::Allow, Some("mcp-facet")),
    ("etag", CorsList::Expose, None),
    ("location", CorsList::Expose, None),
    ("retry-after", CorsList::Expose, None),
    ("link", CorsList::Expose, None),
    ("allow", CorsList::Expose, None),
    ("www-authenticate", CorsList::Expose, None),
    (crate::write_scope::FIELD, CorsList::Expose, Some("invocation-write-scope")),
    ("restact-compute-used", CorsList::Expose, Some("compute-used")),
    ("restact-read-set", CorsList::Expose, Some("targeted-invalidation")),
    ("restact-read-set-coarse", CorsList::Expose, Some("targeted-invalidation")),
    ("content-disposition", CorsList::Expose, None),
    ("restact-webhook-replay", CorsList::Expose, Some(crate::http_verb::TOKEN_WEBHOOK)),
    ("restact-warning", CorsList::Expose, None),
];

fn cors_fields(list: CorsList, features: &std::collections::BTreeSet<String>) -> Vec<axum::http::HeaderName> {
    CORS_FIELDS
        .iter()
        .filter(|(_, l, token)| *l == list && token.is_none_or(|t| features.contains(t)))
        .map(|(field, ..)| axum::http::HeaderName::from_static(field))
        .collect()
}

type RequestMap = fn(axum::extract::Request) -> axum::extract::Request;

/// Marks an `OPTIONS` the CORS layer must not answer while it passes that layer.
#[derive(Clone, Copy)]
struct MaskedOptions;

// tower-http answers every `OPTIONS` as a preflight. One without `Origin` and `Access-Control-Request-Method` is
// discovery's, and one the `Host` guard refuses is that guard's (ADR-0213); both cross the CORS layer as `TRACE`.
fn mask_options(mut req: axum::extract::Request, hosts: &origin_guard::HostAllowlist) -> axum::extract::Request {
    use axum::http::header::{ACCESS_CONTROL_REQUEST_METHOD, ORIGIN};
    let preflight = req.headers().contains_key(ORIGIN) && req.headers().contains_key(ACCESS_CONTROL_REQUEST_METHOD);
    if req.method() == Method::OPTIONS && (!preflight || hosts.refusal(req.uri(), req.headers()).is_some()) {
        req.extensions_mut().insert(MaskedOptions);
        *req.method_mut() = Method::TRACE;
    }
    req
}

fn unmask_options(mut req: axum::extract::Request) -> axum::extract::Request {
    if req.extensions_mut().remove::<MaskedOptions>().is_some() {
        *req.method_mut() = Method::OPTIONS;
    }
    req
}

/// tower-http's CORS layer, answering only the preflights `mask_options` leaves to it.
#[derive(Clone)]
pub(crate) struct CorsStack<F>(tower_http::cors::CorsLayer, F);

impl<S, F: Clone> tower::Layer<S> for CorsStack<F> {
    type Service = MapRequest<tower_http::cors::Cors<MapRequest<S, RequestMap>>, F>;

    fn layer(&self, inner: S) -> Self::Service {
        let unmasked = MapRequest::new(inner, unmask_options as RequestMap);
        MapRequest::new(self.0.layer(unmasked), self.1.clone())
    }
}

/// Build the env-gated CORS layer (ADR-0041), or `None` when CORS is off.
///
/// Returns `None` (CORS disabled, same-origin-only) when `RESTACT_CORS_ALLOW_ORIGIN`
/// is unset or empty. When set:
/// - `*` → allow **any** origin (`Any`).
/// - one or more origins (comma-separated) → allow exactly those (each parsed to a
///   `HeaderValue`; unparseable entries are dropped). An all-unparseable list still
///   yields a layer that simply matches no origin.
///
/// A preflight is answered only for a `Host` that `hosts` permits.
/// The request and response header lists are the registry rows `features` binds. `allow_credentials` is
/// intentionally NEVER set: auth is by bearer token, not cookies, so no credentials are reflected — which is what
/// keeps `*` legal (the CORS spec forbids `*` together with credentials).
pub(crate) fn cors_layer(
    cors_origins: &origin_guard::CorsOrigins,
    jwt_secret: Option<Vec<u8>>,
    trusted_headers: auth::TrustedHeaders,
    jwt_max_ttl: Option<u64>,
    features: &std::collections::BTreeSet<String>,
    hosts: &origin_guard::HostAllowlist,
) -> Option<CorsStack<impl Fn(axum::extract::Request) -> axum::extract::Request + Clone + Send + Sync + 'static>> {
    use tower_http::cors::{AllowOrigin, CorsLayer};

    let origin = if matches!(cors_origins, origin_guard::CorsOrigins::Off) {
        return None;
    } else if matches!(cors_origins, origin_guard::CorsOrigins::Any) {
        // `*` already matches every origin including `null` (it is a literal
        // wildcard value, not a per-origin reflection — and never legal
        // alongside `allow_credentials`, which this layer never sets), so the
        // ADR-0092 D6 sub-token allowance needs no extra handling here.
        AllowOrigin::any()
    } else {
        // ADR-0092 D6: extend the operator's configured origin list with a
        // NARROW allowance for a path-scoped sub-token's `Origin: null`
        // cross-origin read (the opaque-origin sandboxIframe consumer,
        // ADR-0091) — WITHOUT requiring the operator to add "null" to
        // RESTACT_CORS_ALLOW_ORIGIN themselves (listing "null" is
        // pointless: ADR-0117 D3 never treats it as a listed origin). This predicate
        // only ever runs when the layer exists at all, i.e. when
        // RESTACT_CORS_ALLOW_ORIGIN is already configured to something (the
        // early `raw.is_empty()` return above is unchanged) — so a deployment
        // with CORS off entirely is byte-identical to before.
        let configured: Vec<HeaderValue> = match cors_origins {
            origin_guard::CorsOrigins::List(v) => v.clone(),
            _ => Vec::new(),
        };
        let secret = jwt_secret.clone();
        let trusted = trusted_headers.clone();
        AllowOrigin::predicate(move |origin_hdr, parts| {
            configured.iter().any(|o| o == origin_hdr)
                || sub_tokens::null_origin_allowed(origin_hdr, parts, secret.as_deref(), &trusted, jwt_max_ttl)
        })
    };

    let layer = CorsLayer::new()
        .allow_origin(origin)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(cors_fields(CorsList::Allow, features))
        .expose_headers(cors_fields(CorsList::Expose, features));
    // NB: no `.allow_credentials(true)` — see the call site in `run()`.

    let hosts = hosts.clone();
    Some(CorsStack(layer, move |req| mask_options(req, &hosts)))
}

#[cfg(test)]
mod cors_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    /// The lifetime cap reaches the null-origin check through `cors_layer`: an over-cap sub-token the
    /// real request would answer 401 gets no `Origin: null` allowance, and the same token does with the
    /// cap off.
    #[tokio::test]
    async fn cors_layer_hands_the_lifetime_cap_to_the_null_origin_check() {
        let secret = b"cors-cap-test-secret".to_vec();
        let now = crate::store::now_unix();
        let over_cap = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": now + 7200}),
            &secret,
        );
        let allowed = |cap: Option<u64>| {
            let layer = cors_layer(
                &origin_guard::CorsOrigins::parse(Some("http://localhost:8090")),
                Some(secret.clone()),
                auth::TrustedHeaders::default(),
                cap,
                &crate::tests::cors_registry_tests::every_token(),
                &Default::default(),
            )
            .expect("CORS on");
            let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);
            let req = Request::builder()
                .method("GET")
                .uri("/act")
                .header(header::ORIGIN, "null")
                .header(header::AUTHORIZATION, format!("Bearer {over_cap}"))
                .body(Body::empty())
                .unwrap();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_some()
            }
        };
        assert!(!allowed(Some(3600)).await, "an over-cap sub-token gets no null-origin allowance");
        assert!(allowed(None).await, "control: the same token with the cap off keeps it");
    }

    // tower-http would answer any `OPTIONS` as a preflight and discovery's `Allow` would never be produced.
    #[tokio::test]
    async fn only_a_preflight_is_answered_by_cors() {
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(Some("*")),
            None,
            auth::TrustedHeaders::default(),
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("CORS on");
        let router = get(|| async { "ok" }).options(|method: axum::http::Method| async move {
            (StatusCode::NO_CONTENT, [(header::ALLOW, method.to_string())])
        });
        let app = axum::Router::new().route("/act", router).layer(layer);
        let answer = |preflight: bool, origin: bool| {
            let mut req = Request::builder().method("OPTIONS").uri("/act");
            if origin {
                req = req.header(header::ORIGIN, "http://a.example");
            }
            if preflight {
                req = req.header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET");
            }
            app.clone().oneshot(req.body(Body::empty()).unwrap())
        };
        for origin in [false, true] {
            let resp = answer(false, origin).await.unwrap();
            assert_eq!(resp.status(), StatusCode::NO_CONTENT, "the router answers, origin {origin}");
            assert_eq!(resp.headers()[header::ALLOW], "OPTIONS", "the router sees the method the client sent");
            assert_eq!(resp.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        }
        let resp = answer(true, true).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "a preflight is answered by the layer");
        assert!(resp.headers().get(header::ALLOW).is_none());
    }

    // The `RESTACT_CORS_ALLOW_ORIGIN` value is a local here, so the process environment is
    // never touched and no other test can race it.
    #[test]
    fn cors_layer_env_gated() {
        // restact#1030: the value is a local, never the process environment, so a spawned
        // host or a parallel test cannot see it.
        let mut val: Option<String>;
        let no_trusted = || auth::TrustedHeaders::default();
        let cors_secret = b"cors-test-secret".to_vec();

        // 1. Unset → no layer.
        val = None;
        assert!(
            cors_layer(
                &origin_guard::CorsOrigins::parse(val.as_deref()),
                None,
                no_trusted(),
                None,
                &crate::tests::cors_registry_tests::every_token(),
                &Default::default()
            )
            .is_none(),
            "unset env var → CORS off"
        );

        // 2. Empty → still no layer.
        val = Some("  ".to_string());
        assert!(
            cors_layer(
                &origin_guard::CorsOrigins::parse(val.as_deref()),
                None,
                no_trusted(),
                None,
                &crate::tests::cors_registry_tests::every_token(),
                &Default::default()
            )
            .is_none(),
            "empty/whitespace env var → CORS off"
        );

        // 3. A specific origin → a layer that emits the allow-origin header on a
        //    preflight. Drive it through a tiny router via `oneshot`.
        val = Some("http://localhost:8090".to_string());
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(val.as_deref()),
            None,
            no_trusted(),
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("set env var → CORS on");
        let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/act")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        // tower-http auto-handles the preflight (200/204) and reflects the origin.
        assert!(
            resp.status() == StatusCode::OK || resp.status() == StatusCode::NO_CONTENT,
            "preflight handled, got {}",
            resp.status()
        );
        let allow_origin =
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
        assert_eq!(
            allow_origin.as_deref(),
            Some("http://localhost:8090"),
            "allow-origin reflects the configured origin"
        );

        // 4. `*` → wildcard allow-origin.
        val = Some("*".to_string());
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(val.as_deref()),
            None,
            no_trusted(),
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("`*` → CORS on");
        let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri("/act")
                    .header(header::ORIGIN, "http://anywhere.example")
                    .header("access-control-request-method", "POST")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        assert_eq!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()),
            Some("*"),
            "`*` → wildcard allow-origin"
        );

        // 5. ADR-0092 D6: an explicit origin list (NOT
        // `*`) still narrowly allows `Origin: null` for a GENUINE sub-token
        // read — declared at preflight (Access-Control-Request-Headers:
        // authorization + Access-Control-Request-Method: GET/HEAD) and, on
        // the actual request, only after FULL cryptographic verification
        // against the real configured secret — while an ORDINARY bearer, a
        // sub-token-SHAPED-but-wrongly-signed bearer, and a mutating method
        // all get NO allowance, and credentials are never reflected either
        // way (this layer never calls `.allow_credentials(true)`).
        val = Some("http://localhost:8090".to_string());
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(val.as_deref()),
            Some(cors_secret.clone()),
            no_trusted(),
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("set env var → CORS on");
        let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);

        // 5a. Preflight declaring an Authorization header + a GET follow-up,
        // from Origin: null.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("OPTIONS")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header("access-control-request-method", "GET")
                        .header("access-control-request-headers", "authorization")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert_eq!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()),
            Some("null"),
            "preflight declaring Authorization + GET from Origin: null is allowed"
        );
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(), "never reflects credentials");

        // 5a-neg. H2: a preflight declaring a MUTATING follow-up method gets
        // NO allowance — a v1 sub-token is read-only.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("OPTIONS")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header("access-control-request-method", "PUT")
                        .header("access-control-request-headers", "authorization")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a preflight declaring PUT from Origin: null must NOT be allowed"
        );

        // 5b. The actual request, carrying a GENUINELY-signed sub-token —
        // allowed, no credential reflection.
        let sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": 9999999999u64}),
            &cors_secret,
        );
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert_eq!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()),
            Some("null"),
            "an actual, genuinely-signed sub-token request from Origin: null is allowed"
        );
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none());

        // 5b-neg. H2 core fix: a token SHAPED like a sub-token (right `aud`/
        // `prefix`/`exp`) but signed with the WRONG key gets NO allowance —
        // the pre-fix version of this test minted 5b/5c's tokens with a key
        // CORS never checked at all, which is exactly the bug this closes.
        let bogus_signed = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "ws/1", "exp": 9999999999u64}),
            b"attacker-does-not-know-the-real-secret",
        );
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {bogus_signed}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a sub-token-SHAPED bearer signed with the WRONG key must NOT be allowed"
        );

        // 5c. An ORDINARY bearer (no sub-token aud), genuinely signed, from
        // Origin: null gets NO allowance — the allowance is sub-token-specific,
        // not a blanket null opening.
        let ordinary =
            crate::auth::mint_hs256(&serde_json::json!({"sub": "alice", "exp": 9999999999u64}), &cors_secret);
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {ordinary}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "an ordinary bearer from Origin: null is NOT allowed"
        );

        // 5c-neg. A mutating method on the actual request, even with a
        // genuine sub-token bearer, gets NO allowance.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "a PUT with a sub-token bearer from Origin: null is NOT allowed"
        );

        // 5d. `Origin: null` with no Authorization at all — not allowed either.
        let resp = rt.block_on(async {
            app.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // 5e. H2 residual fix: a layer built with a configured TRUSTED
        // forwarded-identity header refuses the allowance for a genuine
        // sub-token bearer when THIS request also carries that trusted
        // header — the real `authenticate_request` chain would serve it as
        // the ambient full-authority principal, ignoring the sub-token
        // bearer entirely, so CORS must not open the door for it either.
        let trusted = auth::TrustedHeaders { subject_header: Some("x-forwarded-user".into()), ..Default::default() };
        let layer2 = cors_layer(
            &origin_guard::CorsOrigins::parse(val.as_deref()),
            Some(cors_secret.clone()),
            trusted,
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("set env var → CORS on");
        let app2 = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer2);
        let resp = rt.block_on(async {
            app2.clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/act")
                        .header(header::ORIGIN, "null")
                        .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                        .header("x-forwarded-user", "ambient-admin")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
        });
        assert!(
            resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none(),
            "ambient trusted-header identity on this request must refuse the sub-token allowance"
        );
        // Sanity: the SAME layer, on a request WITHOUT the trusted header,
        // still allows the genuine sub-token bearer normally.
        let resp = rt.block_on(async {
            app2.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/act")
                    .header(header::ORIGIN, "null")
                    .header(header::AUTHORIZATION, format!("Bearer {sub_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        assert_eq!(resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok()), Some("null"));
    }

    /// A browser client reads the accessor advisory off a deploy or policy write, so it
    /// is listed in `Access-Control-Expose-Headers` beside the headers already exposed.
    #[test]
    fn expose_headers_list_the_accessor_advisory() {
        let layer = cors_layer(
            &origin_guard::CorsOrigins::parse(Some("http://localhost:8090")),
            None,
            auth::TrustedHeaders::default(),
            None,
            &crate::tests::cors_registry_tests::every_token(),
            &Default::default(),
        )
        .expect("CORS on");
        let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let resp = rt.block_on(async {
            app.oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/act")
                    .header(header::ORIGIN, "http://localhost:8090")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        });
        let exposed = resp
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        // Control: the layer is exposing headers at all.
        assert!(exposed.contains("etag") && exposed.contains("restact-read-set"), "{exposed}");
        assert!(exposed.contains("restact-warning"), "restact-warning must be exposed: {exposed}");
    }
}
