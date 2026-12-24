//! restactd#1159: the reference profile's `requires` deploy parameter declares the feature tokens a
//! verb needs; the server reflects them as `requiresFeatures` (discovery entry, `:meta`,
//! `/openapi.json`) and refuses a deploy naming a token it does not advertise (draft, Deployment
//! profile, "Required features").

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, ct: &str, body: Vec<u8>) -> R {
    let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, ct);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body)).expect("request"))
        .await
        .expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

fn comp_a() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

/// Different bytes from `comp_a`, so a replacement or rollback moves the live code.
fn comp_b() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("(core module)")
}

fn auth_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = build(store, Cfg::default());
    // Boot publishes the advertised set to the executor; discovery and invocation both read it.
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn deploy(st: &Arc<AppState>, tok: &str, query: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), Some(tok), "application/wasm", comp_a()).await
}

/// Two tokens every host advertises, so a test never depends on an optional feature being on.
const T1: &str = "data-plane";
const T2: &str = "code-management";

async fn get_json(st: &Arc<AppState>, tok: &str, uri: &str) -> Value {
    let r = send(st, "GET", uri, Some(tok), "application/json", Vec::new()).await;
    assert_eq!(r.status, StatusCode::OK, "GET {uri}: {}", r.text);
    r.json
}

/// `requiresFeatures` of the verb's descriptor on each surface: the discovery entry, `:meta`, and
/// the `/openapi.json` operation. `None` = the member is absent on that surface.
async fn surfaces(st: &Arc<AppState>, tok: &str, route: &str) -> [Option<BTreeSet<String>>; 3] {
    let disc = get_json(st, tok, "/.well-known/restact").await;
    let entry = disc["verbs"]
        .as_array()
        .expect("verbs")
        .iter()
        .find(|e| e["route"] == route)
        .cloned()
        .expect("verb in discovery");
    let meta = get_json(st, tok, &format!("/act/{route}/meta")).await;
    let oa = get_json(st, tok, "/openapi.json").await;
    let op = oa["paths"][format!("/act/{route}")]
        .as_object()
        .and_then(|m| m.values().find(|o| o.get("x-restact-verb").is_some()))
        .cloned()
        .expect("verb operation in /openapi.json");
    let pick = |v: &Value| {
        v.get("requiresFeatures").map(|a| {
            assert!(a.is_array(), "requiresFeatures is an array: {v}");
            a.as_array().unwrap().iter().map(|t| t.as_str().expect("token string").to_string()).collect::<BTreeSet<_>>()
        })
    };
    [pick(&entry["verb"]), pick(&meta["verb"]), pick(&op["x-restact-verb"])]
}

fn set(toks: &[&str]) -> Option<BTreeSet<String>> {
    Some(toks.iter().map(|t| t.to_string()).collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn r1159_requires_is_accepted_and_reflected_on_every_surface() {
    for be in backends() {
        let st = auth_state(be.store.clone());
        let alice = token("alice");
        let route = format!("{}:probe", uniq("r1159"));
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T1},{T2}")).await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "[{}] `requires` is a recognised deploy parameter: {}",
            be.name,
            r.text
        );
        let want = set(&[T1, T2]);
        assert_eq!(surfaces(&st, &alice, &route).await, [want.clone(), want.clone(), want], "[{}]", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn r1159_member_is_omitted_when_none_declared() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("r1159"));
    let r = deploy(&st, &alice, &format!("verb={route}&kind=function")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(surfaces(&st, &alice, &route).await, [None, None, None], "absent, never [] or null");
}

/// An empty value declares none: accepted, and the member is omitted (not `[]`).
#[tokio::test(flavor = "multi_thread")]
async fn r1159_empty_value_declares_none() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("r1159"));
    let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires=")).await;
    assert_eq!(r.status, StatusCode::CREATED, "empty `requires` is accepted: {}", r.text);
    assert_eq!(surfaces(&st, &alice, &route).await, [None, None, None]);
}

/// A token the server does not advertise is `501 unsupported-feature` naming it, and nothing deploys.
#[tokio::test(flavor = "multi_thread")]
async fn r1159_unadvertised_token_is_501_naming_it_and_deploys_nothing() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    // An invented token, and a defined one this host does not advertise unconfigured.
    for bad in ["x-no-such-feature", "mediated-egress"] {
        let route = format!("{}:probe", uniq("r1159"));
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T1},{bad}")).await;
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "{bad}: {}", r.text);
        assert_eq!(r.json["restact_code"], "unsupported-feature", "{bad}: {}", r.text);
        assert!(r.json["detail"].as_str().unwrap_or("").contains(bad), "{bad}: the detail names the token: {}", r.text);
        let m = send(&st, "GET", &format!("/act/{route}/meta"), Some(&alice), "application/json", Vec::new()).await;
        assert_eq!(m.status, StatusCode::NOT_FOUND, "{bad}: nothing was deployed");
    }
}

/// A value that is not a comma-separated list of feature-token names is `400 invalid-input`, and
/// nothing deploys. (Checked before the advertised-token test, so an unknown token inside a
/// malformed list is still `400`.)
#[tokio::test(flavor = "multi_thread")]
async fn r1159_malformed_list_is_400_and_deploys_nothing() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    // Control: a well-formed list is accepted, so the refusals below are about the value, not an
    // unrecognised parameter name.
    let ok = deploy(&st, &alice, &format!("verb={}:probe&kind=function&requires={T1},{T2}", uniq("r1159"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text);
    for bad in [
        format!("{T1},,{T2}"),
        format!(",{T1}"),
        format!("{T1},"),
        ",".to_string(),
        "data%20plane".to_string(),
        "data-plane%3Bx".to_string(),
        "%22data-plane%22".to_string(),
        "x-unknown,,y".to_string(),
    ] {
        let route = format!("{}:probe", uniq("r1159"));
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={bad}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "requires={bad}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "requires={bad}: {}", r.text);
        assert!(!r.text.contains("unknown deploy parameter"), "requires={bad}: refused for its value: {}", r.text);
        let m = send(&st, "GET", &format!("/act/{route}/meta"), Some(&alice), "application/json", Vec::new()).await;
        assert_eq!(m.status, StatusCode::NOT_FOUND, "requires={bad}: nothing was deployed");
    }
}

/// The source-language deploy path reads the same parameter (skipped where the JS tier is absent).
#[tokio::test(flavor = "multi_thread")]
async fn r1159_requires_on_the_source_deploy_path() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let src = b"function invoke(i){ return \"ok\"; }".to_vec();
    let route = format!("{}:probe", uniq("r1159"));
    let r = send(
        &st,
        "POST",
        &format!("/act/modules?verb={route}&kind=function&lang=text/javascript&requires={T1}"),
        Some(&alice),
        "text/javascript",
        src.clone(),
    )
    .await;
    if r.status == StatusCode::UNSUPPORTED_MEDIA_TYPE {
        return;
    }
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(surfaces(&st, &alice, &route).await, [set(&[T1]), set(&[T1]), set(&[T1])]);
    let bad = format!("{}:probe", uniq("r1159"));
    let r = send(
        &st,
        "POST",
        &format!("/act/modules?verb={bad}&kind=function&lang=text/javascript&requires=x-no-such-feature"),
        Some(&alice),
        "text/javascript",
        src,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "{}", r.text);
}

/// `PUT :verb/code` and rollback replace the code alone and preserve the list; a deployment through
/// the profile re-declares it (an omitted `requires` clears it).
#[tokio::test(flavor = "multi_thread")]
async fn r1159_list_survives_put_code_and_rollback_and_a_profile_deploy_redeclares_it() {
    for be in backends() {
        let st = auth_state(be.store.clone());
        let alice = token("alice");
        let route = format!("{}:probe", uniq("r1159"));
        let n = be.name;

        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T1}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);

        // PUT :verb/code carries no parameters.
        let put = send(&st, "PUT", &format!("/act/{route}/code"), Some(&alice), "application/wasm", comp_b()).await;
        assert_eq!(put.status, StatusCode::NO_CONTENT, "[{n}] {}", put.text);
        assert_eq!(
            surfaces(&st, &alice, &route).await,
            [set(&[T1]), set(&[T1]), set(&[T1])],
            "[{n}] PUT :code preserves"
        );

        // Redeclare a different list, redeploy comp A (pushing comp B's triple to history), then
        // roll back to comp B: the CURRENT list stays.
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T2}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        assert_eq!(surfaces(&st, &alice, &route).await, [set(&[T2]), set(&[T2]), set(&[T2])], "[{n}] POST re-declares");
        let b_sha = crate::store::sha256_hex(&comp_b());
        let rb = send(
            &st,
            "POST",
            &format!("/act/{route}/rollback"),
            Some(&alice),
            "application/json",
            serde_json::json!({ "sha256": b_sha }).to_string().into_bytes(),
        )
        .await;
        assert_eq!(rb.status, StatusCode::NO_CONTENT, "[{n}] {}", rb.text);
        assert_eq!(
            surfaces(&st, &alice, &route).await,
            [set(&[T2]), set(&[T2]), set(&[T2])],
            "[{n}] rollback preserves"
        );

        // A profile deployment without `requires` declares none.
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        assert_eq!(surfaces(&st, &alice, &route).await, [None, None, None], "[{n}] an omitted `requires` clears");
    }
}

/// While the server does not advertise a token a deployed verb requires, it refuses to invoke the
/// verb. Two states share one executor (the deployed verbs) and differ only in whether eventing,
/// and so the `event-subscriptions` token, is on.
#[tokio::test(flavor = "multi_thread")]
async fn r1159_a_verb_whose_required_token_is_not_advertised_is_refused_at_invocation() {
    const TOK: &str = "event-subscriptions";
    let exec =
        Arc::new(crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor"));
    let on = crate::tests::http_tests::mk_state(exec.clone(), None, Default::default());
    let mut off = crate::tests::http_tests::mk_state(exec, None, Default::default());
    Arc::get_mut(&mut off).expect("sole owner").events_enabled = false;

    let route = format!("{}:probe", uniq("r1159"));
    let r = send(
        &on,
        "POST",
        &format!("/act/modules?verb={route}&kind=function&requires={TOK}"),
        None,
        "application/wasm",
        comp_a(),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let disc = send(&off, "GET", "/.well-known/restact", None, "application/json", Vec::new()).await;
    let feats = disc.json["service"]["features"]
        .as_array()
        .expect("features")
        .iter()
        .filter_map(|f| f.as_str())
        .collect::<Vec<_>>();
    assert!(!feats.contains(&TOK), "control: {TOK} is withdrawn on the second state");

    // Control: while advertised, the verb is not refused for a missing feature.
    crate::discovery::refresh_advertised_features(&on);
    let ok = send(&on, "GET", &format!("/act/{route}"), None, "application/json", Vec::new()).await;
    assert_ne!(ok.status, StatusCode::NOT_IMPLEMENTED, "{}", ok.text);
    crate::discovery::refresh_advertised_features(&off);
    let refused = send(&off, "GET", &format!("/act/{route}"), None, "application/json", Vec::new()).await;
    assert_eq!(refused.status, StatusCode::NOT_IMPLEMENTED, "{}", refused.text);
    assert_eq!(refused.json["restact_code"], "unsupported-feature", "{}", refused.text);
    assert!(refused.json["detail"].as_str().unwrap_or("").contains(TOK), "names the token: {}", refused.text);
}

/// At most 256 tokens; one more is `400`, and a repeated token counts each time it is supplied.
#[tokio::test(flavor = "multi_thread")]
async fn r1159_more_than_256_tokens_is_400_and_256_are_accepted() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let list = |n: usize| vec![T1; n].join(",");
    let ok = deploy(&st, &alice, &format!("verb={}:probe&kind=function&requires={}", uniq("r1159"), list(256))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text);
    let route = format!("{}:probe", uniq("r1159"));
    let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={}", list(257))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{}", r.text);
    let m = send(&st, "GET", &format!("/act/{route}/meta"), Some(&alice), "application/json", Vec::new()).await;
    assert_eq!(m.status, StatusCode::NOT_FOUND, "nothing was deployed");
}

/// A repeated `requires` key adds its values, and a duplicate token is stored once.
#[tokio::test(flavor = "multi_thread")]
async fn r1159_a_repeated_key_merges_and_duplicates_collapse() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("r1159"));
    let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T1}&requires={T2},{T1}")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert_eq!(surfaces(&st, &alice, &route).await, [set(&[T1, T2]), set(&[T1, T2]), set(&[T1, T2])]);
    let m = get_json(&st, &alice, &format!("/act/{route}/meta")).await;
    assert_eq!(m["verb"]["requiresFeatures"].as_array().map(Vec::len), Some(2), "{m}");
}

/// The list is stored with the deployment, so a host restarted over the same store still reflects
/// it.
#[tokio::test(flavor = "multi_thread")]
async fn r1159_list_survives_a_restart() {
    for b in backends() {
        let st = auth_state(b.store.clone());
        let alice = token("alice");
        let route = format!("{}:probe", uniq("r1159"));
        let r = deploy(&st, &alice, &format!("verb={route}&kind=function&requires={T1},{T2}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", b.name, r.text);
        let again = auth_state(b.store.clone());
        assert_eq!(
            surfaces(&again, &alice, &route).await,
            [set(&[T1, T2]), set(&[T1, T2]), set(&[T1, T2])],
            "[{}] reloaded",
            b.name
        );
    }
}
