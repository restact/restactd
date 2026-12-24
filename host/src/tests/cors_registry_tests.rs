//! The CORS allow and expose lists follow the REST:ACT CORS Header Fields registry (ADR-0213).

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request};
use axum::routing::get;
use tower::ServiceExt;

const ORIGIN: &str = "http://localhost:8090";

/// `registries/cors-header-fields.md` at restact/restact commit bff40dbe7: (field, binding token; `None` is every).
const REQUEST_ROWS: &[(&str, Option<&str>)] = &[
    ("authorization", None),
    ("content-type", None),
    ("if-match", None),
    ("if-none-match", None),
    ("idempotency-key", None),
    ("prefer", None),
    ("restact-write-scope", Some("invocation-write-scope")),
    ("last-event-id", Some("event-subscriptions")),
    ("mcp-protocol-version", Some("mcp-facet")),
];
const RESPONSE_ROWS: &[(&str, Option<&str>)] = &[
    ("etag", None),
    ("location", None),
    ("retry-after", None),
    ("link", None),
    ("allow", None),
    ("www-authenticate", None),
    ("restact-write-scope", Some("invocation-write-scope")),
    ("restact-read-set", Some("targeted-invalidation")),
    ("restact-read-set-coarse", Some("targeted-invalidation")),
    ("content-disposition", Some("verb-http-handler")),
    ("restact-webhook-replay", Some("webhook-verification")),
];
/// Exposed on every host beyond the registry's binding: the host's own field, and `Content-Disposition`, which it
/// sends on script-capable blobs and verb output whatever it advertises.
const EXTRA_RESPONSE: &[&str] = &["restact-warning", "content-disposition"];
/// Allowed beyond the registry's rows: MCP revision `2026-07-28` requires both on a request to `/mcp`.
const EXTRA_REQUEST: &[(&str, Option<&str>)] = &[("mcp-method", Some("mcp-facet")), ("mcp-name", Some("mcp-facet"))];
const TOKENS: &[&str] = &[
    "invocation-write-scope",
    "event-subscriptions",
    "targeted-invalidation",
    "verb-http-handler",
    "webhook-verification",
    "mcp-facet",
];

/// A feature set that binds every row, for the layer's other tests.
pub(crate) fn every_token() -> BTreeSet<String> {
    features(TOKENS)
}

fn bound(rows: &[(&str, Option<&str>)], features: &BTreeSet<String>) -> BTreeSet<String> {
    rows.iter().filter(|(_, t)| t.is_none_or(|t| features.contains(t))).map(|(f, _)| (*f).to_string()).collect()
}

fn features(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|t| (*t).to_string()).collect()
}

fn list(h: &HeaderMap, name: header::HeaderName) -> BTreeSet<String> {
    h.get_all(name)
        .iter()
        .flat_map(|v| v.to_str().expect("ascii").split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect()
}

/// The preflight answer's and a plain GET's headers from the layer built for `features`.
async fn answers(allow: &str, features: &BTreeSet<String>) -> (HeaderMap, HeaderMap) {
    let layer = crate::cors_layer(
        &crate::origin_guard::CorsOrigins::parse(Some(allow)),
        None,
        crate::auth::TrustedHeaders::default(),
        None,
        features,
        &Default::default(),
    )
    .expect("CORS on");
    let app = axum::Router::new().route("/act", get(|| async { "ok" })).layer(layer);
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/act")
        .header(header::ORIGIN, ORIGIN)
        .header("access-control-request-method", "PUT")
        .body(Body::empty())
        .expect("preflight");
    let simple = Request::builder().uri("/act").header(header::ORIGIN, ORIGIN).body(Body::empty()).expect("get");
    let p = app.clone().oneshot(preflight).await.expect("preflight answer");
    let s = app.oneshot(simple).await.expect("get answer");
    (p.headers().clone(), s.headers().clone())
}

fn want_expose(f: &BTreeSet<String>) -> BTreeSet<String> {
    let mut w = bound(RESPONSE_ROWS, f);
    w.extend(EXTRA_RESPONSE.iter().map(|s| (*s).to_string()));
    w
}

fn want_allow(f: &BTreeSet<String>) -> BTreeSet<String> {
    let mut w = bound(REQUEST_ROWS, f);
    w.extend(bound(EXTRA_REQUEST, f));
    w
}

async fn assert_lists(f: &BTreeSet<String>) {
    let (preflight, simple) = answers(ORIGIN, f).await;
    assert_eq!(list(&preflight, header::ACCESS_CONTROL_ALLOW_HEADERS), want_allow(f), "allow, features {f:?}");
    assert_eq!(list(&simple, header::ACCESS_CONTROL_EXPOSE_HEADERS), want_expose(f), "expose, features {f:?}");
}

#[tokio::test]
async fn the_lists_for_every_token_are_the_registry_rows() {
    assert_lists(&features(TOKENS)).await;
}

#[tokio::test]
async fn a_token_row_is_listed_only_while_its_token_is_advertised() {
    assert_lists(&features(&[])).await;
    for absent in TOKENS {
        let rest: Vec<&str> = TOKENS.iter().copied().filter(|t| t != absent).collect();
        assert_lists(&features(&rest)).await;
    }
}

#[tokio::test]
async fn content_disposition_is_exposed_without_the_http_handlers_token() {
    let (_, simple) = answers(ORIGIN, &features(&[])).await;
    let exposed = list(&simple, header::ACCESS_CONTROL_EXPOSE_HEADERS);
    assert!(exposed.contains("content-disposition"), "{exposed:?}");
}

#[tokio::test]
async fn preflight_names_head_and_never_a_wildcard_or_credentials() {
    for allow in [ORIGIN, "*"] {
        let (preflight, simple) = answers(allow, &features(TOKENS)).await;
        let methods = list(&preflight, header::ACCESS_CONTROL_ALLOW_METHODS);
        for m in ["get", "head", "post", "put", "patch", "delete", "options"] {
            assert!(methods.contains(m), "[{allow}] allow-methods lacks {m}: {methods:?}");
        }
        for h in [&preflight, &simple] {
            assert!(h.get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS).is_none(), "[{allow}] credentials");
            for name in [header::ACCESS_CONTROL_ALLOW_HEADERS, header::ACCESS_CONTROL_EXPOSE_HEADERS] {
                assert!(!list(h, name).contains("*"), "[{allow}] wildcard list");
            }
        }
    }
}
