//! The public surface of the `restact` library crate's client core: HostClient, discovery,
//! RFC 9457 Problem parsing, RequestOptions, safe-route checks, and canonical `resolve_route_kind`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::host::{HostClient, Invocation, RequestOptions, CONDITIONAL_REQUESTS, VERB_CONDITIONAL_REQUESTS};
use restact::problem::Problem;
use restact::route::{check_route, resolve_route_kind, route_matches_template, CatalogEntry, RouteKind};
use restact::testing::{json_reply, mock_router, problem_reply, MockHost};
use serde_json::{json, Value};
use std::time::Duration;

fn discovery_body() -> Value {
    json!({
        "service": {
            "version": "0.9.0",
            "features": ["object-listing", "data-plane", "conditional-requests"],
            "acceptedSourceLanguages": ["application/wasm"],
            "someFutureKey": {"kept": true}
        },
        "verbs": [
            {"route": "demo:shout", "verb": {"name": "shout", "kind": "function"}},
            {"route": "ws/{id}:rowCreate", "verb": {"name": "rowCreate", "kind": "action", "runsAs": "caller"}}
        ]
    })
}

async fn discovery_host() -> MockHost {
    mock_router(|req| {
        if req.path == "/.well-known/restact" {
            json_reply(200, &discovery_body())
        } else {
            problem_reply(404, "no such route")
        }
    })
    .await
}

fn entry(host: usize, route: &str, kind: VerbKind) -> CatalogEntry {
    CatalogEntry {
        host,
        route: route.into(),
        kind,
        wrapped_input: false,
        own_query: false,
        declared_output_schema: false,
    }
}

#[tokio::test]
async fn discover_parsing_trailing_slash_bearer_truncation_and_transport_error() {
    let host = discovery_host().await;
    let client = HostClient::new(&format!("{}/", host.url), None).unwrap();
    assert_eq!(client.base_url(), host.url);
    let doc: DiscoveryDoc = client.with_bearer(None).discover().await.unwrap();
    assert_eq!(doc.service.version.as_deref(), Some("0.9.0"));
    assert!(doc.service.has_feature("object-listing") && !doc.service.has_feature("verb-object-query"));
    assert_eq!(doc.service.accepted_source_languages, ["application/wasm"]);
    assert_eq!(doc.service.extra.get("someFutureKey"), Some(&json!({"kept": true})));
    assert_eq!(
        (
            doc.verbs.len(),
            doc.verbs[0].route.as_str(),
            doc.verbs[0].verb.kind,
            doc.verbs[1].verb.kind,
            doc.verbs[1].verb.runs_as.as_deref()
        ),
        (2, "demo:shout", VerbKind::Function, VerbKind::Action, Some("caller"))
    );

    let with_bearer = HostClient::new(&host.url, Some("env-token".into())).unwrap();
    with_bearer.with_bearer(None).discover().await.unwrap();
    with_bearer.with_bearer(Some("caller-token")).discover().await.unwrap();

    let reqs = host.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        (reqs[0].method.as_str(), reqs[0].path.as_str(), reqs[0].header("authorization")),
        ("GET", "/.well-known/restact", None)
    );
    assert_eq!(reqs[1].header("authorization"), Some("Bearer env-token"));
    assert_eq!(reqs[2].header("authorization"), Some("Bearer caller-token"));

    // Failed discovery truncates huge body; unreachable host is transport error.
    let err_host = mock_router(|_| (500, "content-type: text/html\r\n".into(), "x".repeat(50_000).into_bytes())).await;
    let err = HostClient::new(&err_host.url, None).unwrap().with_bearer(None).discover().await.unwrap_err().to_string();
    assert!(err.starts_with("discovery failed: HTTP 500") && err.len() < 1200, "{err}");

    let down = HostClient::with_timeout("http://127.0.0.1:1", None, Duration::from_secs(5)).unwrap();
    assert!(down.with_bearer(None).discover().await.is_err());
}

#[tokio::test]
async fn invoke_method_mapping_problems_and_unsafe_routes() {
    let host = mock_router(|req| match req.path.as_str() {
        "/act/demo:summarize" => (
            429,
            "content-type: application/problem+json; charset=utf-8\r\n".into(),
            json!({"title": "CPU budget exhausted", "status": 429, "restact_code": "cpu-budget", "restact_verb": ":summarize", "detail": "slow down"}).to_string().into_bytes(),
        ),
        _ => json_reply(200, &json!({"ok": true})),
    }).await;
    let client = HostClient::new(&host.url, None).unwrap();
    let call = client.with_bearer(None);
    let input = json!({"n": 1});

    match call.invoke("demo:shout", VerbKind::Function, Some(&input)).await.unwrap() {
        Invocation::Ok { status, body, is_json, .. } => {
            assert_eq!((status, body, is_json), (200, json!({"ok": true}), true))
        }
        Invocation::Problem(p) => panic!("{}", p.summary()),
    }
    assert!(matches!(
        call.invoke("ws/a:rowCreate", VerbKind::Action, Some(&input)).await.unwrap(),
        Invocation::Ok { .. }
    ));
    match call.invoke("demo:summarize", VerbKind::Action, None).await.unwrap() {
        Invocation::Problem(p) => assert_eq!(
            (p.status, p.restact_code.as_deref(), p.restact_verb.as_deref()),
            (Some(429), Some("cpu-budget"), Some(":summarize"))
        ),
        Invocation::Ok { .. } => panic!("429 must be Problem"),
    }

    let sent_before = host.requests().len();
    for route in ["demo/../admin:wipe", "a%2Fb:go", "a?b:go", "a#b:go"] {
        assert!(call.invoke(route, VerbKind::Action, None).await.is_err(), "{route}");
    }
    let reqs = host.requests();
    assert_eq!(reqs.len(), sent_before, "unsafe routes never reach wire");
    assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("GET", "/act/demo:shout"));
    assert_eq!((reqs[1].method.as_str(), reqs[1].path.as_str()), ("POST", "/act/ws/a:rowCreate"));
    assert_eq!(serde_json::from_slice::<Value>(&reqs[1].body).unwrap(), input);
}

#[test]
fn request_options_and_problem_rfc9457_parsing() {
    let options = RequestOptions { if_match: Some("\"v1\"".into()), ..RequestOptions::default() };
    assert!(!options.is_empty() && RequestOptions::default().is_empty());
    let err = options.check_advertised(&[], &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).unwrap_err();
    assert!(err.contains("conditional-requests") && err.contains("the write was not sent"), "{err}");
    options
        .check_advertised(&[CONDITIONAL_REQUESTS.into()], &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS)
        .unwrap();

    // Full RFC 9457 problem+json.
    let body = br#"{"type":"https://restact.dev/p/budget","title":"CPU budget exhausted","status":429,"detail":"out of fuel","restact_code":"cpu-budget","restact_verb":":summarize"}"#;
    let p = Problem::from_http(429, Some("application/problem+json"), body);
    assert_eq!(
        (p.r#type.as_deref(), p.title.as_deref(), p.status, p.restact_code.as_deref(), p.restact_verb.as_deref()),
        (
            Some("https://restact.dev/p/budget"),
            Some("CPU budget exhausted"),
            Some(429),
            Some("cpu-budget"),
            Some(":summarize")
        )
    );
    assert_eq!((&p.raw["detail"], p.summary().as_str()), (&json!("out of fuel"), "cpu-budget (HTTP 429): out of fuel"));

    // Content-type params, status fallback/override/absurd, non-problem & broken JSON synthesis, 1024-char cap, summary.
    let p = Problem::from_http(404, Some("application/problem+json; charset=utf-8"), br#"{"title":"not found"}"#);
    assert_eq!((p.title.as_deref(), p.status), (Some("not found"), Some(404)));
    assert_eq!(
        Problem::from_http(500, Some("application/problem+json"), br#"{"status":409,"title":"conflict"}"#).status,
        Some(409)
    );
    assert_eq!(
        Problem::from_http(500, Some("application/problem+json"), br#"{"status":99999,"title":"x"}"#).status,
        Some(500)
    );

    let p = Problem::from_http(500, Some("text/html"), b"<h1>stack trace</h1>");
    assert!(
        p.status == Some(500)
            && p.title.as_deref() == Some("HTTP 500")
            && p.detail.as_deref().unwrap().contains("stack trace")
            && p.restact_code.is_none()
    );
    assert_eq!(Problem::from_http(503, None, b"").title.as_deref(), Some("HTTP 503"));
    let p = Problem::from_http(502, Some("application/problem+json"), b"{not json");
    assert_eq!((p.status, p.title.as_deref()), (Some(502), Some("HTTP 502")));
    assert_eq!(
        Problem::from_http(500, Some("text/plain"), "é".repeat(5000).as_bytes())
            .detail
            .as_deref()
            .unwrap()
            .chars()
            .count(),
        1024
    );

    assert_eq!(
        Problem::from_http(403, Some("application/problem+json"), br#"{"title":"Forbidden","detail":"no"}"#).summary(),
        "Forbidden (HTTP 403): no"
    );
    let empty_sum = Problem::from_http(418, Some("application/problem+json"), b"{}").summary();
    assert_eq!(empty_sum, "unknown (HTTP 418): ");
    assert!(!empty_sum.contains("Some("));
}

#[test]
fn resolve_route_kind_precedence_conflicts_and_scoping() {
    let exact = [entry(0, "demo:shout", VerbKind::Function)];
    assert_eq!(resolve_route_kind(&exact, 0, "demo:shout"), RouteKind::Kind(VerbKind::Function));
    assert_eq!(resolve_route_kind(&exact, 0, "demo:missing"), RouteKind::NoMatch);

    let wild = [entry(0, "ws/{id}:rowCreate", VerbKind::Action)];
    assert_eq!(resolve_route_kind(&wild, 0, "ws/m11fixture:rowCreate"), RouteKind::Kind(VerbKind::Action));
    for miss in ["ws/m11fixture:rowDelete", "ws/m11fixture/extra:rowCreate", ":rowCreate"] {
        assert_eq!(resolve_route_kind(&wild, 0, miss), RouteKind::NoMatch, "{miss}");
    }

    // Exact beats template.
    assert_eq!(
        resolve_route_kind(
            &[entry(0, "ws/{id}:rowCreate", VerbKind::Action), entry(0, "ws/m11fixture:rowCreate", VerbKind::Function)],
            0,
            "ws/m11fixture:rowCreate"
        ),
        RouteKind::Kind(VerbKind::Function)
    );

    // Agreeing templates resolve; disagreeing follow leftmost literal.
    assert_eq!(
        resolve_route_kind(
            &[entry(0, "{a}/y:go", VerbKind::Action), entry(0, "x/{b}:go", VerbKind::Action)],
            0,
            "x/y:go"
        ),
        RouteKind::Kind(VerbKind::Action)
    );
    assert_eq!(
        resolve_route_kind(
            &[entry(0, "{a}/y:go", VerbKind::Function), entry(0, "x/{b}:go", VerbKind::Action)],
            0,
            "x/y:go"
        ),
        RouteKind::Kind(VerbKind::Action)
    );

    // Identically shaped disagreeing templates conflict in any order; higher-precedence template overrides; tie on new best conflicts; agreeing resolves.
    let (a, b) = (entry(0, "amb/{id}:go", VerbKind::Function), entry(0, "amb/{a}:go", VerbKind::Action));
    for entries in [[a.clone(), b.clone()], [b, a]] {
        assert!(matches!(resolve_route_kind(&entries, 0, "amb/x:go"), RouteKind::Conflict { .. }));
    }
    let (f, g, top) = (
        entry(0, "s/{i}/{j}:go", VerbKind::Function),
        entry(0, "s/{a}/{b}:go", VerbKind::Action),
        entry(0, "s/x/{k}:go", VerbKind::Action),
    );
    for entries in
        [[f.clone(), g.clone(), top.clone()], [top.clone(), f.clone(), g.clone()], [f.clone(), top.clone(), g.clone()]]
    {
        assert_eq!(resolve_route_kind(&entries, 0, "s/x/y:go"), RouteKind::Kind(VerbKind::Action));
    }
    assert!(matches!(
        resolve_route_kind(&[f, g, top, entry(0, "s/x/{m}:go", VerbKind::Function)], 0, "s/x/y:go"),
        RouteKind::Conflict { .. }
    ));
    assert_eq!(
        resolve_route_kind(
            &[entry(0, "amb/{id}:go", VerbKind::Action), entry(0, "amb/{a}:go", VerbKind::Action)],
            0,
            "amb/x:go"
        ),
        RouteKind::Kind(VerbKind::Action)
    );

    // Scoped per host.
    let multi = [entry(0, "demo:shout", VerbKind::Function), entry(1, "demo:shout", VerbKind::Action)];
    assert_eq!(resolve_route_kind(&multi, 0, "demo:shout"), RouteKind::Kind(VerbKind::Function));
    assert_eq!(resolve_route_kind(&multi, 1, "demo:shout"), RouteKind::Kind(VerbKind::Action));
    assert_eq!(resolve_route_kind(&multi, 7, "demo:shout"), RouteKind::NoMatch);

    // route_matches_template & check_route.
    assert!(route_matches_template("ws/m11fixture:rowCreate", "ws/{id}:rowCreate"));
    assert!(route_matches_template("demo:shout", "demo:shout"));
    assert!(!route_matches_template("ws/m11fixture:rowDelete", "ws/{id}:rowCreate"));
    assert!(!route_matches_template("ws/a/b:rowCreate", "ws/{id}:rowCreate"));

    for ok in ["demo:shout", "ws/{id}:rowCreate", ":bulkImport", "a/b.c_d~e-f:go-2"] {
        assert!(check_route(ok).is_ok(), "{ok}");
    }
    for bad in ["demo/../demo:x", "./x:go", "a%2Fb:go", "a?b:go", "a#b:go", "a b:go", "x:go/../y", "x:", "x:go:fast"] {
        assert!(check_route(bad).is_err(), "{bad}");
    }
}
