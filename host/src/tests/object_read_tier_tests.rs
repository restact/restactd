//! The object capability's read tier (Objects draft, "The read tier"): `object-data-read` covers
//! `get` and `get-at`, and every token that implies it or `object-data-access` is advertised with it.
//! This host always writes, so discovery carries `object-data-read` beside `object-data-access`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_tests::{token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

const READ: &str = "object-data-read";
const ACCESS: &str = "object-data-access";

async fn send(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ct: &str,
    body: Vec<u8>,
) -> (StatusCode, Value, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::from(body))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

fn state() -> Arc<AppState> {
    let st = build(Arc::new(crate::store::MemStore::new()), Cfg::default());
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn features(st: &Arc<AppState>, tok: &str) -> Vec<String> {
    let (s, v, text) = send(st, "GET", "/.well-known/restact", tok, "application/json", Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{text}");
    v["service"]["features"]
        .as_array()
        .expect("features")
        .iter()
        .map(|f| f.as_str().expect("token").to_string())
        .collect()
}

/// This host always writes, so it advertises the read token with the access token.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_advertises_the_read_token_with_the_access_token() {
    let st = state();
    let f = features(&st, &token("alice")).await;
    assert!(f.iter().any(|t| t == ACCESS), "control: this host advertises {ACCESS}");
    assert!(f.iter().any(|t| t == READ), "{ACCESS} implies {READ}: {f:?}");
}

/// A verb that requires the read tier deploys and runs; it is not answered `501`.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_requiring_the_read_tier_deploys_and_runs() {
    let st = state();
    let alice = token("alice");
    let route = format!("{}:probe", uniq("rtier"));
    let (s, _, text) = send(
        &st,
        "POST",
        &format!("/act/modules?verb={route}&kind=function&requires={READ}"),
        &alice,
        "application/wasm",
        crate::tests::link_at_deploy_tests::verb_component(""),
    )
    .await;
    assert_ne!(s, StatusCode::NOT_IMPLEMENTED, "{READ} is advertised, so the deploy is not refused: {text}");
    assert_eq!(s, StatusCode::CREATED, "{text}");
    let (s, _, text) = send(&st, "GET", &format!("/act/{route}"), &alice, "application/json", Vec::new()).await;
    assert_ne!(s, StatusCode::NOT_IMPLEMENTED, "the verb runs: {text}");
    assert_eq!(s, StatusCode::OK, "{text}");
}

/// Control for the test above: a token the host does not advertise is still `501`, so the deploy
/// test cannot pass by `requires` ceasing to be checked.
#[tokio::test(flavor = "multi_thread")]
async fn an_unadvertised_token_still_refuses_the_deploy() {
    let st = state();
    let route = format!("{}:probe", uniq("rtier"));
    let (s, v, text) = send(
        &st,
        "POST",
        &format!("/act/modules?verb={route}&kind=function&requires=object-data-read-nope"),
        &token("alice"),
        "application/wasm",
        crate::tests::link_at_deploy_tests::verb_component(""),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_IMPLEMENTED, "{text}");
    assert_eq!(v["restact_code"], "unsupported-feature", "{text}");
}

/// The x-restact schema lists the token, so a discovery document carrying it validates.
#[test]
fn the_x_restact_schema_lists_the_read_token() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema parses");
    let toks = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(toks.iter().any(|t| t == READ), "featureToken enum lacks {READ}");
    assert!(toks.iter().any(|t| t == ACCESS), "control: {ACCESS} is listed");
}

/// `query-select` is listed wherever `query` is (ADR-0071), under each configuration that changes the advertised set.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_lists_the_query_select_token_beside_query() {
    let cfgs = [
        Cfg::default(),
        Cfg { atomic: true, ..Cfg::default() },
        Cfg { off: true, ..Cfg::default() },
        Cfg { no_secret: true, ..Cfg::default() },
        Cfg { mcp: true, ..Cfg::default() },
    ];
    for (i, cfg) in cfgs.into_iter().enumerate() {
        let st = build(Arc::new(crate::store::MemStore::new()), cfg);
        let f = crate::discovery::advertised_features(&st);
        assert!(f.contains("verb-object-query"), "config {i}: control: {f:?}");
        assert!(f.contains("verb-object-query-select"), "config {i}: the selecting token is missing: {f:?}");
    }
}

/// `get-many-at` is listed wherever the read tier is (ADR-0237), under each configuration that changes the advertised
/// set.
#[tokio::test(flavor = "multi_thread")]
async fn discovery_lists_the_get_many_token_beside_the_read_token() {
    let cfgs = [
        Cfg::default(),
        Cfg { atomic: true, ..Cfg::default() },
        Cfg { off: true, ..Cfg::default() },
        Cfg { no_secret: true, ..Cfg::default() },
        Cfg { mcp: true, ..Cfg::default() },
    ];
    for (i, cfg) in cfgs.into_iter().enumerate() {
        let st = build(Arc::new(crate::store::MemStore::new()), cfg);
        let f = crate::discovery::advertised_features(&st);
        assert!(f.contains(READ), "config {i}: control: {f:?}");
        assert!(f.contains("object-get-many"), "config {i}: the token is missing: {f:?}");
    }
}

#[test]
fn the_x_restact_schema_lists_the_get_many_token() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema parses");
    let toks = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(toks.iter().any(|t| t == READ), "control: {READ} is listed");
    assert!(toks.iter().any(|t| t == "object-get-many"), "featureToken enum lacks object-get-many");
}

/// Every token that implies another is advertised only with it, under each configuration that
/// changes the advertised set (the Objects draft's read tier).
#[tokio::test(flavor = "multi_thread")]
async fn every_implied_token_is_advertised_with_the_token_that_implies_it() {
    const IMPLIES: &[(&str, &str)] = &[
        ("object-data-access", READ),
        ("object-self-path", READ),
        ("object-binary", READ),
        ("object-get-many", READ),
        ("verb-object-query", READ),
        ("verb-object-query-select", "verb-object-query"),
        ("object-cas", ACCESS),
        ("object-remove", ACCESS),
        ("object-set-subject", ACCESS),
        ("object-binary-write", ACCESS),
    ];
    let cfgs = [
        Cfg::default(),
        Cfg { atomic: true, ..Cfg::default() },
        Cfg { off: true, ..Cfg::default() },
        Cfg { no_secret: true, ..Cfg::default() },
        Cfg { mcp: true, ..Cfg::default() },
    ];
    for (i, cfg) in cfgs.into_iter().enumerate() {
        let st = build(Arc::new(crate::store::MemStore::new()), cfg);
        let f = crate::discovery::advertised_features(&st);
        let mut seen = 0;
        for (token, implied) in IMPLIES {
            if f.contains(*token) {
                seen += 1;
                assert!(f.contains(*implied), "config {i}: {token} is advertised without {implied}: {f:?}");
            }
        }
        assert!(seen > 0, "config {i}: control: some implying token is advertised");
    }
}
