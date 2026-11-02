//! The public surface of the `restact` library crate's client core: what the MCP bridge
//! (`restact mcp`) imports once the code moved out of `mcp/` (#486, design cli.md 2.1 and T5).
//!
//! The tests are behaviour-neutral against `cli/src/mcp`: they pin what `host.rs`, `discovery.rs`,
//! `problem.rs`, the protocol half of `route.rs` and `Catalog::resolve_route_kind` do today.
//!
//! Items imported from `restact` (the implementer creates them; none of this may need rmcp):
//!   restact::host::{HostClient, Invocation, RequestOptions, CONDITIONAL_REQUESTS,
//!                   VERB_CONDITIONAL_REQUESTS}
//!   restact::discovery::{DiscoveryDoc, ServiceInfo, VerbKind}
//!   restact::problem::Problem            (from_http, summary, public fields; no into_tool_error)
//!   restact::route::{CatalogEntry, resolve_route_kind, RouteKind, route_matches_template, check_route}
//!   restact::testing::{MockHost, mock_router, json_reply, problem_reply, Reply, CapturedRequest}
//!       the bridge's `#[cfg(test)]` mock host from the old `mcp/src/host.rs`, moved into a plain
//!       `#[doc(hidden)] pub mod testing` so integration tests and the bridge's dev-dependency use it.
//!       `CapturedRequest` exposes `method`, `path`, `body` and `header(name)` publicly.
//!   `resolve_route_kind` becomes a free function over catalog entries because `Catalog` holds rmcp `Tool`s.

use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::host::{HostClient, Invocation, RequestOptions, CONDITIONAL_REQUESTS};
use restact::problem::Problem;
use restact::route::{
    check_route, resolve_route_kind, route_matches_template, CatalogEntry, RouteKind,
};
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
        route: route.to_string(),
        kind,
        wrapped_input: false,
        declared_output_schema: false,
    }
}

// --- HostClient::discover ----------------------------------------------------------------

#[tokio::test]
async fn discover_fetches_the_well_known_document_and_parses_it() {
    let host = discovery_host().await;
    let client = HostClient::new(&host.url, None).unwrap();
    let doc: DiscoveryDoc = client.with_bearer(None).discover().await.unwrap();

    let requests = host.requests();
    assert_eq!(requests.len(), 1, "exactly one discovery request");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/.well-known/restact");
    assert!(requests[0].header("authorization").is_none());

    assert_eq!(doc.service.version.as_deref(), Some("0.9.0"));
    assert!(doc.service.has_feature("object-listing"));
    assert!(!doc.service.has_feature("verb-object-query"));
    assert_eq!(doc.service.accepted_source_languages, ["application/wasm"]);
    assert_eq!(
        doc.service.extra.get("someFutureKey"),
        Some(&json!({"kept": true}))
    );
    assert_eq!(doc.verbs.len(), 2);
    assert_eq!(doc.verbs[0].route, "demo:shout");
    assert_eq!(doc.verbs[0].verb.kind, VerbKind::Function);
    assert_eq!(doc.verbs[1].verb.kind, VerbKind::Action);
    assert_eq!(doc.verbs[1].verb.runs_as.as_deref(), Some("caller"));
}

#[tokio::test]
async fn discover_tolerates_a_trailing_slash_on_the_base_url() {
    let host = discovery_host().await;
    let client = HostClient::new(&format!("{}/", host.url), None).unwrap();
    assert_eq!(client.base_url(), host.url);
    client.with_bearer(None).discover().await.unwrap();
    assert_eq!(host.requests()[0].path, "/.well-known/restact");
}

#[tokio::test]
async fn a_per_call_bearer_overrides_the_default_and_none_falls_back_to_it() {
    let host = discovery_host().await;
    let client = HostClient::new(&host.url, Some("env-token".into())).unwrap();
    client.with_bearer(None).discover().await.unwrap();
    client
        .with_bearer(Some("caller-token"))
        .discover()
        .await
        .unwrap();
    let requests = host.requests();
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer env-token")
    );
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer caller-token")
    );
}

#[tokio::test]
async fn a_failed_discovery_names_the_status_and_truncates_a_huge_body() {
    let host = mock_router(|_| {
        (
            500,
            "content-type: text/html\r\n".into(),
            "x".repeat(50_000).into_bytes(),
        )
    })
    .await;
    let client = HostClient::new(&host.url, None).unwrap();
    let err = client
        .with_bearer(None)
        .discover()
        .await
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("discovery failed: HTTP 500"), "{err}");
    assert!(
        err.len() < 1200,
        "body must be cut to the synthesized-detail limit, got {} bytes",
        err.len()
    );
}

#[tokio::test]
async fn an_unreachable_host_is_a_transport_error_not_a_problem() {
    let client =
        HostClient::with_timeout("http://127.0.0.1:1", None, Duration::from_secs(5)).unwrap();
    assert!(client.with_bearer(None).discover().await.is_err());
}

// --- invoke: the method mapping and the Problem channel ----------------------------------

#[tokio::test]
async fn a_function_is_a_get_and_an_action_is_a_post_with_the_json_body() {
    let host = mock_router(|_| json_reply(200, &json!({"ok": true}))).await;
    let client = HostClient::new(&host.url, None).unwrap();
    let call = client.with_bearer(None);

    let input = json!({"n": 1});
    match call
        .invoke("demo:shout", VerbKind::Function, Some(&input))
        .await
        .unwrap()
    {
        Invocation::Ok {
            status,
            body,
            is_json,
            ..
        } => {
            assert_eq!(status, 200);
            assert_eq!(body, json!({"ok": true}));
            assert!(is_json);
        }
        Invocation::Problem(p) => panic!("unexpected problem: {}", p.summary()),
    }
    match call
        .invoke("ws/a:rowCreate", VerbKind::Action, Some(&input))
        .await
        .unwrap()
    {
        Invocation::Ok { .. } => {}
        Invocation::Problem(p) => panic!("unexpected problem: {}", p.summary()),
    }

    let requests = host.requests();
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("GET", "/v1/demo:shout")
    );
    assert_eq!(
        (requests[1].method.as_str(), requests[1].path.as_str()),
        ("POST", "/v1/ws/a:rowCreate")
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&requests[1].body).unwrap(),
        input
    );
}

#[tokio::test]
async fn a_non_2xx_answer_is_an_invocation_problem_with_the_extension_members() {
    let host = mock_router(|_| {
        (
            429,
            "content-type: application/problem+json; charset=utf-8\r\n".into(),
            json!({"title": "CPU budget exhausted", "status": 429, "restact_code": "cpu-budget",
                   "restact_verb": ":summarize", "detail": "slow down"})
            .to_string()
            .into_bytes(),
        )
    })
    .await;
    let client = HostClient::new(&host.url, None).unwrap();
    match client
        .with_bearer(None)
        .invoke("demo:summarize", VerbKind::Action, None)
        .await
        .unwrap()
    {
        Invocation::Problem(p) => {
            assert_eq!(p.status, Some(429));
            assert_eq!(p.restact_code.as_deref(), Some("cpu-budget"));
            assert_eq!(p.restact_verb.as_deref(), Some(":summarize"));
        }
        Invocation::Ok { .. } => panic!("a 429 must not be Ok"),
    }
}

#[tokio::test]
async fn an_unsafe_route_never_reaches_the_wire() {
    let host = mock_router(|_| json_reply(200, &json!({}))).await;
    let client = HostClient::new(&host.url, None).unwrap();
    for route in ["demo/../admin:wipe", "a%2Fb:go", "a?b:go", "a#b:go"] {
        let _ = client
            .with_bearer(None)
            .invoke(route, VerbKind::Action, None)
            .await;
    }
    assert!(
        host.requests().is_empty(),
        "no unsafe route may be sent: {:?}",
        host.requests()
    );
}

// --- request options and feature gating --------------------------------------------------

#[test]
fn an_option_needing_an_unadvertised_feature_is_refused_never_dropped() {
    let options = RequestOptions {
        if_match: Some("\"v1\"".into()),
        ..RequestOptions::default()
    };
    assert!(!options.is_empty());
    let err = options
        .check_advertised(&[], &[CONDITIONAL_REQUESTS])
        .unwrap_err();
    assert!(err.contains("conditional-requests"), "{err}");
    assert!(err.contains("the write was not sent"), "{err}");
    options
        .check_advertised(&[CONDITIONAL_REQUESTS.to_string()], &[CONDITIONAL_REQUESTS])
        .unwrap();
    assert!(RequestOptions::default().is_empty());
}

// --- Problem (RFC 9457) parsing ----------------------------------------------------------

#[test]
fn problem_json_is_parsed_with_the_restact_extensions() {
    let body = br#"{"type":"https://restact.dev/p/budget","title":"CPU budget exhausted","status":429,
                    "detail":"out of fuel","restact_code":"cpu-budget","restact_verb":":summarize"}"#;
    let p = Problem::from_http(429, Some("application/problem+json"), body);
    assert_eq!(p.r#type.as_deref(), Some("https://restact.dev/p/budget"));
    assert_eq!(p.title.as_deref(), Some("CPU budget exhausted"));
    assert_eq!(p.status, Some(429));
    assert_eq!(p.restact_code.as_deref(), Some("cpu-budget"));
    assert_eq!(p.restact_verb.as_deref(), Some(":summarize"));
    assert_eq!(p.raw["detail"], "out of fuel");
    assert_eq!(p.summary(), "cpu-budget (HTTP 429): out of fuel");
}

#[test]
fn problem_content_type_parameters_are_ignored() {
    let p = Problem::from_http(
        404,
        Some("application/problem+json; charset=utf-8"),
        br#"{"title":"not found"}"#,
    );
    assert_eq!(p.title.as_deref(), Some("not found"));
    assert_eq!(
        p.status,
        Some(404),
        "status falls back to the HTTP status when the body omits it"
    );
}

#[test]
fn a_status_in_the_body_wins_and_an_absurd_one_falls_back() {
    let p = Problem::from_http(
        500,
        Some("application/problem+json"),
        br#"{"status":409,"title":"conflict"}"#,
    );
    assert_eq!(p.status, Some(409));
    let p = Problem::from_http(
        500,
        Some("application/problem+json"),
        br#"{"status":99999,"title":"x"}"#,
    );
    assert_eq!(p.status, Some(500));
}

#[test]
fn a_non_problem_body_is_synthesized() {
    let p = Problem::from_http(500, Some("text/html"), b"<h1>stack trace</h1>");
    assert_eq!(p.status, Some(500));
    assert_eq!(p.title.as_deref(), Some("HTTP 500"));
    assert!(p.detail.as_deref().unwrap().contains("stack trace"));
    assert_eq!(p.restact_code, None);
    let p = Problem::from_http(503, None, b"");
    assert_eq!(p.title.as_deref(), Some("HTTP 503"));
}

#[test]
fn a_problem_json_content_type_with_a_broken_body_is_synthesized_not_an_error() {
    let p = Problem::from_http(502, Some("application/problem+json"), b"{not json");
    assert_eq!(p.status, Some(502));
    assert_eq!(p.title.as_deref(), Some("HTTP 502"));
}

#[test]
fn a_synthesized_detail_is_cut_at_1024_characters() {
    let p = Problem::from_http(500, Some("text/plain"), "é".repeat(5000).as_bytes());
    assert_eq!(p.detail.as_deref().unwrap().chars().count(), 1024);
}

#[test]
fn summary_prefers_the_code_then_the_title_and_never_prints_debug_artifacts() {
    let p = Problem::from_http(
        403,
        Some("application/problem+json"),
        br#"{"title":"Forbidden","detail":"no"}"#,
    );
    assert_eq!(p.summary(), "Forbidden (HTTP 403): no");
    let p = Problem::from_http(418, Some("application/problem+json"), b"{}");
    assert_eq!(p.summary(), "unknown (HTTP 418): ");
    assert!(!p.summary().contains("Some("));
}

// --- resolve_route_kind ----------------------------------------------------------------------

#[test]
fn resolve_route_kind_resolves_an_exact_route() {
    let entries = [entry(0, "demo:shout", VerbKind::Function)];
    assert_eq!(
        resolve_route_kind(&entries, 0, "demo:shout"),
        RouteKind::Kind(VerbKind::Function)
    );
    assert_eq!(
        resolve_route_kind(&entries, 0, "demo:missing"),
        RouteKind::NoMatch
    );
}

#[test]
fn resolve_route_kind_matches_a_concrete_route_against_a_wildcard_template() {
    let entries = [entry(0, "ws/{id}:rowCreate", VerbKind::Action)];
    assert_eq!(
        resolve_route_kind(&entries, 0, "ws/m11fixture:rowCreate"),
        RouteKind::Kind(VerbKind::Action)
    );
    assert_eq!(
        resolve_route_kind(&entries, 0, "ws/m11fixture:rowDelete"),
        RouteKind::NoMatch,
        "different verb tail"
    );
    assert_eq!(
        resolve_route_kind(&entries, 0, "ws/m11fixture/extra:rowCreate"),
        RouteKind::NoMatch,
        "different segment count"
    );
    assert_eq!(
        resolve_route_kind(&entries, 0, ":rowCreate"),
        RouteKind::NoMatch,
        "an unbound route never matches a bound template"
    );
}

#[test]
fn resolve_route_kind_prefers_an_exact_entry_over_a_template() {
    let entries = [
        entry(0, "ws/{id}:rowCreate", VerbKind::Action),
        entry(0, "ws/m11fixture:rowCreate", VerbKind::Function),
    ];
    assert_eq!(
        resolve_route_kind(&entries, 0, "ws/m11fixture:rowCreate"),
        RouteKind::Kind(VerbKind::Function)
    );
}

#[test]
fn resolve_route_kind_agreeing_templates_resolve_and_disagreeing_ones_follow_the_leftmost_literal()
{
    let agree = [
        entry(0, "{a}/y:go", VerbKind::Action),
        entry(0, "x/{b}:go", VerbKind::Action),
    ];
    assert_eq!(
        resolve_route_kind(&agree, 0, "x/y:go"),
        RouteKind::Kind(VerbKind::Action)
    );
    let disagree = [
        entry(0, "{a}/y:go", VerbKind::Function),
        entry(0, "x/{b}:go", VerbKind::Action),
    ];
    assert_eq!(
        resolve_route_kind(&disagree, 0, "x/y:go"),
        RouteKind::Kind(VerbKind::Action),
        "the template with the earlier literal decides, as the host's precedence does"
    );
}

#[test]
fn resolve_route_kind_identically_shaped_templates_that_disagree_refuse_in_any_order() {
    let a = entry(0, "amb/{id}:go", VerbKind::Function);
    let b = entry(0, "amb/{a}:go", VerbKind::Action);
    for entries in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
        assert!(
            matches!(
                resolve_route_kind(&entries, 0, "amb/x:go"),
                RouteKind::Conflict { .. }
            ),
            "neither template outranks the other: refuse, never let listing order decide"
        );
    }
    // A template that outranks the tied pair decides, wherever it is listed.
    let f = entry(0, "s/{i}/{j}:go", VerbKind::Function);
    let g = entry(0, "s/{a}/{b}:go", VerbKind::Action);
    let top = entry(0, "s/x/{k}:go", VerbKind::Action);
    for entries in [
        [f.clone(), g.clone(), top.clone()],
        [top.clone(), f.clone(), g.clone()],
        [f.clone(), top.clone(), g.clone()],
    ] {
        assert_eq!(
            resolve_route_kind(&entries, 0, "s/x/y:go"),
            RouteKind::Kind(VerbKind::Action)
        );
    }
    // A tie on the new best, after it replaced a lower tied pair, refuses too.
    let top_fn = entry(0, "s/x/{m}:go", VerbKind::Function);
    assert!(matches!(
        resolve_route_kind(&[f, g, top, top_fn], 0, "s/x/y:go"),
        RouteKind::Conflict { .. }
    ));
    let agree = [
        entry(0, "amb/{id}:go", VerbKind::Action),
        entry(0, "amb/{a}:go", VerbKind::Action),
    ];
    assert_eq!(
        resolve_route_kind(&agree, 0, "amb/x:go"),
        RouteKind::Kind(VerbKind::Action),
        "identically shaped templates that agree still resolve"
    );
}

#[test]
fn resolve_route_kind_is_scoped_to_the_given_host() {
    let entries = [
        entry(0, "demo:shout", VerbKind::Function),
        entry(1, "demo:shout", VerbKind::Action),
    ];
    assert_eq!(
        resolve_route_kind(&entries, 0, "demo:shout"),
        RouteKind::Kind(VerbKind::Function)
    );
    assert_eq!(
        resolve_route_kind(&entries, 1, "demo:shout"),
        RouteKind::Kind(VerbKind::Action)
    );
    assert_eq!(
        resolve_route_kind(&entries, 7, "demo:shout"),
        RouteKind::NoMatch
    );
}

#[test]
fn route_matches_template_is_segment_wise() {
    assert!(route_matches_template(
        "ws/m11fixture:rowCreate",
        "ws/{id}:rowCreate"
    ));
    assert!(
        route_matches_template("demo:shout", "demo:shout"),
        "a non-template candidate degrades to equality"
    );
    assert!(!route_matches_template(
        "ws/m11fixture:rowDelete",
        "ws/{id}:rowCreate"
    ));
    assert!(!route_matches_template(
        "ws/a/b:rowCreate",
        "ws/{id}:rowCreate"
    ));
}

// --- the safe-route check (protocol half of route.rs) ------------------------------------

#[test]
fn check_route_accepts_templates_and_refuses_anything_that_could_address_another_verb() {
    for ok in [
        "demo:shout",
        "ws/{id}:rowCreate",
        ":bulkImport",
        "a/b.c_d~e-f:go-2",
    ] {
        assert!(check_route(ok).is_ok(), "{ok} must be accepted");
    }
    for bad in [
        "demo/../demo:x",
        "./x:go",
        "a%2Fb:go",
        "a?b:go",
        "a#b:go",
        "a b:go",
        "x:go/../y",
        "x:",
        "x:go:fast",
    ] {
        assert!(check_route(bad).is_err(), "{bad} must be refused");
    }
}
