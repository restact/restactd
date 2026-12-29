//! ADR-0117: the router-wide Host allowlist (D1) and cross-origin request check (D3), driven
//! through the real router with `oneshot`.
//!
//! Every refusal assertion checks the status, the `application/problem+json` content type and the
//! `restact_code`, and that the body never echoes the refused `Host` or `Origin` value.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderValue, Request, StatusCode};
use tower::ServiceExt;

use crate::tests::http_tests::{fresh_state, with_allowed_hosts, with_cors_origins};
use crate::AppState;

/// A request builder step: (name, value) pairs appended verbatim (so a repeated name sends two
/// headers).
type Hdrs<'a> = &'a [(&'a str, &'a str)];

fn build(method: &str, uri: &str, hdrs: Hdrs<'_>, body: &str) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    for (n, v) in hdrs {
        b = b.header(*n, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn send(state: &Arc<AppState>, req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
    let resp = crate::build_router(state.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&bytes).to_string())
}

async fn status_of(state: &Arc<AppState>, method: &str, uri: &str, hdrs: Hdrs<'_>, body: &str) -> StatusCode {
    send(state, build(method, uri, hdrs, body)).await.0
}

/// Assert a problem+json refusal with `code`; the body must not echo any of `secrets`.
fn assert_refusal(
    got: &(StatusCode, axum::http::HeaderMap, String),
    status: StatusCode,
    code: &str,
    secrets: &[&str],
    what: &str,
) {
    let (s, h, b) = got;
    assert_eq!(*s, status, "{what}: status; body={b}");
    let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(
        ct.starts_with("application/problem+json"),
        "{what}: content-type must be problem+json, got {ct:?}; body={b}"
    );
    let v: serde_json::Value = serde_json::from_str(b).unwrap_or_else(|e| panic!("{what}: body not JSON ({e}): {b}"));
    assert_eq!(v["restact_code"], code, "{what}: restact_code; body={b}");
    for sec in secrets {
        assert!(!b.contains(sec), "{what}: body must not echo {sec:?}; body={b}");
    }
}

const JSON_CT: (&str, &str) = ("content-type", "application/json");

// ---- Group A: default posture (D1) --------------------------------------------------------------

async fn host_guard_refuses_forged_host() {
    let st = fresh_state();
    let r = send(&st, build("GET", "/act", &[("host", "evil.example")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], "GET /act forged Host");
    let r = send(&st, build("PUT", "/act/hg/x", &[("host", "evil.example"), JSON_CT], r#"{"a":"1"}"#)).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], "PUT forged Host");
    // No write happened.
    assert_eq!(
        status_of(&st, "GET", "/act/hg/x", &[], "").await,
        StatusCode::NOT_FOUND,
        "the refused PUT must have no side effect"
    );
}

async fn host_guard_admits_loopback_names_any_port() {
    let st = fresh_state();
    for h in ["localhost", "localhost:9180", "LOCALHOST:1", "127.0.0.1:1", "[::1]:8080"] {
        assert_eq!(
            status_of(&st, "GET", "/act", &[("host", h)], "").await,
            StatusCode::OK,
            "Host {h:?} must be admitted by default"
        );
    }
}

async fn host_guard_admits_request_without_host() {
    let st = fresh_state();
    assert_eq!(status_of(&st, "GET", "/act", &[], "").await, StatusCode::OK);
}

async fn host_guard_exempts_health_probes() {
    let st = fresh_state();
    for p in ["/healthz", "/readyz"] {
        assert_eq!(
            status_of(&st, "GET", p, &[("host", "10.1.2.3:8080")], "").await,
            StatusCode::OK,
            "{p} must answer for a probe addressed by IP"
        );
    }
    // The exemption is the exact path, not a prefix of the API.
    assert_eq!(
        status_of(&st, "GET", "/act", &[("host", "10.1.2.3:8080")], "").await,
        StatusCode::FORBIDDEN,
        "control: the same Host is refused off the probe paths"
    );
}

async fn host_guard_ip_literal_must_be_listed() {
    let st = fresh_state();
    for h in ["192.168.1.5:8080", "127.0.0.2"] {
        let r = send(&st, build("GET", "/act", &[("host", h)], "")).await;
        assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &[h], "unlisted IP literal");
    }
}

async fn host_guard_checks_request_target_authority() {
    let st = fresh_state();
    let r = send(&st, build("GET", "http://evil.example/act", &[("host", "localhost")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], "absolute-form target authority");
    let r = send(&st, build("GET", "http://localhost/act", &[("host", "evil.example")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], "forged Host with local target");
    // Control: both authorities local.
    assert_eq!(status_of(&st, "GET", "http://localhost/act", &[("host", "localhost")], "").await, StatusCode::OK);
}

async fn host_guard_rejects_malformed_host() {
    let st = fresh_state();
    // Two Host headers.
    let r = send(&st, build("GET", "/act", &[("host", "localhost"), ("host", "localhost")], "")).await;
    assert_refusal(&r, StatusCode::BAD_REQUEST, "invalid-input", &[], "two Host headers");
    // Userinfo.
    let r = send(&st, build("GET", "/act", &[("host", "a@localhost")], "")).await;
    assert_refusal(&r, StatusCode::BAD_REQUEST, "invalid-input", &["a@localhost"], "userinfo Host");
    // Non-UTF-8.
    let mut req = build("GET", "/act", &[], "");
    req.headers_mut().insert(header::HOST, HeaderValue::from_bytes(b"\xfflocalhost").unwrap());
    let r = send(&st, req).await;
    assert_refusal(&r, StatusCode::BAD_REQUEST, "invalid-input", &[], "non-UTF-8 Host");
}

async fn host_guard_refuses_trailing_dot() {
    let st = fresh_state();
    let r = send(&st, build("GET", "/act", &[("host", "localhost.")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["localhost."], "trailing-dot Host");
}

// ---- Group A: cross-origin (D3) ------------------------------------------------------------------

async fn cross_origin_refuses_cross_site_unsafe_requests() {
    let st = fresh_state();
    let evil = "http://evil.example";
    // A JSON PUT from another site.
    let r = send(
        &st,
        build(
            "PUT",
            "/act/co/x",
            &[("host", "localhost"), JSON_CT, ("origin", evil), ("sec-fetch-site", "cross-site")],
            r#"{"a":"1"}"#,
        ),
    )
    .await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &[evil, "evil.example"], "cross-site JSON PUT");
    assert_eq!(
        status_of(&st, "GET", "/act/co/x", &[("host", "localhost")], "").await,
        StatusCode::NOT_FOUND,
        "the refused PUT must not have written"
    );

    // A simple (text/plain) POST with an Origin and no Sec-Fetch-Site.
    let r = send(
        &st,
        build("POST", "/act/co/p:act", &[("host", "localhost"), ("content-type", "text/plain"), ("origin", evil)], "x"),
    )
    .await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], "text/plain cross-origin POST");

    // A DELETE marked same-site (sibling subdomain) is cross-origin; the object survives.
    assert!(
        status_of(&st, "PUT", "/act/co/keep", &[("host", "localhost"), JSON_CT], r#"{"k":"1"}"#).await.is_success(),
        "setup: seed an object with a plain (no Origin) request"
    );
    let r =
        send(&st, build("DELETE", "/act/co/keep", &[("host", "localhost"), ("sec-fetch-site", "same-site")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &[], "same-site DELETE");
    assert_eq!(
        status_of(&st, "GET", "/act/co/keep", &[("host", "localhost")], "").await,
        StatusCode::OK,
        "the refused DELETE must not have deleted"
    );

    // Origin: null (sandboxed iframe, redirects) is cross-origin.
    let r = send(&st, build("POST", "/act/co/p:act", &[("host", "localhost"), ("origin", "null")], "x")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &[], "Origin: null POST");
}

async fn cross_origin_admits_same_origin_and_non_browser() {
    let st = fresh_state();
    let cases: &[(&str, Hdrs<'_>)] = &[
        (
            "sec-fetch-site same-origin",
            &[("host", "localhost"), ("sec-fetch-site", "same-origin"), ("origin", "http://localhost")],
        ),
        ("sec-fetch-site none", &[("host", "localhost"), ("sec-fetch-site", "none")]),
        ("no origin, no sec-fetch-site", &[("host", "localhost")]),
        (
            "origin equals authority, no sec-fetch-site",
            &[("host", "localhost:8080"), ("origin", "http://localhost:8080")],
        ),
    ];
    for (i, (what, hs)) in cases.iter().enumerate() {
        let mut hdrs: Vec<(&str, &str)> = hs.to_vec();
        hdrs.push(JSON_CT);
        let s = status_of(&st, "PUT", &format!("/act/co/ok{i}"), &hdrs, r#"{"a":"1"}"#).await;
        assert!(s.is_success(), "{what}: write must succeed, got {s}");
        assert_eq!(
            status_of(&st, "GET", &format!("/act/co/ok{i}"), &[("host", "localhost")], "").await,
            StatusCode::OK,
            "{what}: write must be visible"
        );
    }
    // A different port is a different origin.
    let r = send(
        &st,
        build(
            "PUT",
            "/act/co/portdiff",
            &[("host", "localhost:8080"), ("origin", "http://localhost:9999"), JSON_CT],
            r#"{"a":"1"}"#,
        ),
    )
    .await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["9999"], "Origin port differs from Host port");
}

async fn cross_origin_ignores_safe_methods_off_mcp() {
    let st = fresh_state();
    assert_eq!(
        status_of(
            &st,
            "GET",
            "/act",
            &[("host", "localhost"), ("origin", "http://evil.example"), ("sec-fetch-site", "cross-site")],
            ""
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        status_of(&st, "GET", "/act", &[("host", "localhost"), ("origin", "null")], "").await,
        StatusCode::OK,
        "ADR-0092 D6: Origin: null reads are unchanged"
    );
}

// ---- Group B: configured lists ------------------------------------------------------------------

async fn host_guard_admits_listed_name() {
    let st = with_allowed_hosts(fresh_state(), &["api.example.com"]);
    for h in ["api.example.com:443", "API.EXAMPLE.COM", "localhost"] {
        assert_eq!(status_of(&st, "GET", "/act", &[("host", h)], "").await, StatusCode::OK, "Host {h:?}");
    }
    let r = send(&st, build("GET", "/act", &[("host", "other.example.com")], "")).await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["other.example.com"], "unlisted name");
}

async fn host_guard_star_disables_check() {
    let st = with_allowed_hosts(fresh_state(), &["*"]);
    assert_eq!(status_of(&st, "GET", "/act", &[("host", "evil.example")], "").await, StatusCode::OK);
    // ADR-0117 D1: a lone `*` turns the whole guard off, the 400 cases included.
    assert_eq!(status_of(&st, "GET", "/act", &[("host", "a@localhost")], "").await, StatusCode::OK);
}

async fn cross_origin_admits_listed_cors_origin() {
    let st = with_cors_origins(fresh_state(), "http://app.example");
    let ok = send(
        &st,
        build(
            "PUT",
            "/act/co/listed",
            &[("host", "localhost"), JSON_CT, ("origin", "http://app.example"), ("sec-fetch-site", "cross-site")],
            r#"{"a":"1"}"#,
        ),
    )
    .await;
    assert!(ok.0.is_success(), "listed origin must write, got {} {}", ok.0, ok.2);
    let r = send(
        &st,
        build(
            "PUT",
            "/act/co/unlisted",
            &[("host", "localhost"), JSON_CT, ("origin", "http://other.example"), ("sec-fetch-site", "cross-site")],
            r#"{"a":"1"}"#,
        ),
    )
    .await;
    assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["other.example"], "unlisted origin");
    assert_eq!(status_of(&st, "GET", "/act/co/unlisted", &[("host", "localhost")], "").await, StatusCode::NOT_FOUND);
}

/// True when the cross-origin guard (not auth, not routing) refused the request: a 403 whose
/// detail names `RESTACT_CORS_ALLOW_ORIGIN`.
fn guard_refused(r: &(StatusCode, axum::http::HeaderMap, String)) -> bool {
    r.0 == StatusCode::FORBIDDEN && r.2.contains("RESTACT_CORS_ALLOW_ORIGIN")
}

const XSITE: &[(&str, &str)] =
    &[("host", "localhost"), ("origin", "http://evil.example"), ("sec-fetch-site", "cross-site")];

fn xsite(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut v = XSITE.to_vec();
    v.extend_from_slice(extra);
    v
}

/// CORS `*` semantics (ADR-0117 D3), approved: a request that needed a preflight passes; a
/// simple request (what a form or `text/plain` fetch can send) is refused even under `*`.
async fn cross_origin_star_admits_preflighted_refuses_simple() {
    let st = with_cors_origins(fresh_state(), "*");

    // Not refused: JSON PUT, JSON POST, a DELETE method. Refused: Authorization on a simple request.
    let put = send(&st, build("PUT", "/act/co/star", &xsite(&[JSON_CT]), r#"{"a":"1"}"#)).await;
    assert!(put.0.is_success(), "JSON PUT under *: {} {}", put.0, put.2);
    let post = send(&st, build("POST", "/act/co/p:act", &xsite(&[JSON_CT]), "{}")).await;
    assert!(!guard_refused(&post), "JSON POST under *: {} {}", post.0, post.2);
    let del = send(&st, build("DELETE", "/act/co/star", &xsite(&[]), "")).await;
    assert!(!guard_refused(&del), "DELETE under * (needs a preflight): {} {}", del.0, del.2);
    let auth = send(
        &st,
        build("POST", "/act/co/p:act", &xsite(&[("content-type", "text/plain"), ("authorization", "Bearer x")]), "x"),
    )
    .await;
    assert!(guard_refused(&auth), "Authorization is not preflight proof (ADR-0117 D3): {} {}", auth.0, auth.2);
    let form_basic = send(
        &st,
        build(
            "POST",
            "/act/co/p:act",
            &xsite(&[("content-type", "application/x-www-form-urlencoded"), ("authorization", "Basic YWxpY2U6eA==")]),
            "a=1",
        ),
    )
    .await;
    assert!(guard_refused(&form_basic), "cross-site form POST with Basic under *: {} {}", form_basic.0, form_basic.2);

    // Refused: every simple-request shape.
    let simple: &[(&str, Vec<(&'static str, &'static str)>)] = &[
        ("text/plain", xsite(&[("content-type", "text/plain")])),
        ("Text/Plain; charset=utf-8", xsite(&[("content-type", "Text/Plain; charset=utf-8")])),
        ("multipart/form-data", xsite(&[("content-type", "multipart/form-data; boundary=x")])),
        ("urlencoded", xsite(&[("content-type", "application/x-www-form-urlencoded")])),
        ("no content-type", xsite(&[])),
        ("two content-types", xsite(&[("content-type", "application/json"), ("content-type", "text/plain")])),
    ];
    for (what, hs) in simple {
        let r = send(&st, build("POST", "/act/co/p:act", hs, "x")).await;
        assert_refusal(&r, StatusCode::FORBIDDEN, "forbidden", &["evil.example"], what);
        assert!(r.2.contains("RESTACT_CORS_ALLOW_ORIGIN"), "{what}: detail must name the knob: {}", r.2);
    }
}

#[test]
fn host_guard_all_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        host_guard_refuses_forged_host,
        host_guard_admits_loopback_names_any_port,
        host_guard_admits_request_without_host,
        host_guard_exempts_health_probes,
        host_guard_ip_literal_must_be_listed,
        host_guard_checks_request_target_authority,
        host_guard_rejects_malformed_host,
        host_guard_refuses_trailing_dot,
        host_guard_admits_listed_name,
        host_guard_star_disables_check,
    );
}

#[test]
fn cross_origin_guard_all_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        cross_origin_refuses_cross_site_unsafe_requests,
        cross_origin_admits_same_origin_and_non_browser,
        cross_origin_ignores_safe_methods_off_mcp,
        cross_origin_admits_listed_cors_origin,
        cross_origin_star_admits_preflighted_refuses_simple,
    );
}

/// restactd#1863: `RESTACT_PUBLIC_ORIGIN` is parsed the way restact-js's `publicOrigin` is: a trailing-dot host
/// is accepted, surrounding whitespace is not trimmed.
#[test]
fn public_origin_parse_matches_restact_js() {
    use crate::origin_guard::parse_public_origin;
    let p = |s: &str| parse_public_origin(Some(std::ffi::OsStr::new(s)));
    assert_eq!(p("https://api.example.com.").unwrap().as_deref(), Some("https://api.example.com."));
    assert_eq!(p("https://[::1]:8443").unwrap().as_deref(), Some("https://[::1]:8443"));
    assert_eq!(parse_public_origin(None).unwrap(), None);
    for bad in [
        " https://api.example.com",
        "https://api.example.com ",
        "\thttps://api.example.com",
        "https://api.example.com\n",
        "https://..",
        "https://*",
        "null",
        "https://0x7f.1",
        "https://127.1",
        "https://münchen.de",
        "https://a%2eb.example",
        "https://[::ffff:127.0.0.1]",
        "https://api.example.com..",
    ] {
        let e = p(bad).unwrap_err();
        assert!(e.contains("RESTACT_PUBLIC_ORIGIN"), "{bad:?}: {e}");
    }
    for ok in ["https://xn--mnchen-3ya.de", "https://[::ffff:7f00:1]"] {
        assert_eq!(p(ok).unwrap().as_deref(), Some(ok), "{ok}");
    }
}
