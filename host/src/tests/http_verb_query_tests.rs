//! Declared query parameters, the HTTP-level half (restactd#2206): the core refusal that holds on every host,
//! the `request_query` deployment parameter, its stored form, discovery and OpenAPI, and the token that rides the
//! HTTP-handler switch. Cells that rely on a refusal also run a control that must succeed, so a refusal is the
//! parameter's and not the fixture's.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::{HttpDecl, HttpVerbsConfig};
use crate::store::DeploymentRecord;
use crate::tests::grants_tests::{token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

struct R {
    status: StatusCode,
    json: Value,
    text: String,
}

fn state(http: Option<HttpVerbsConfig>) -> Arc<AppState> {
    let st = build(Arc::new(crate::store::MemStore::new()), Cfg::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = http;
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

fn on() -> Arc<AppState> {
    state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)))
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, ct: &str, body: Vec<u8>) -> R {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, ct)
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .body(Body::from(body))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    R { status, json: serde_json::from_str(&text).unwrap_or(Value::Null), text }
}

async fn deploy(st: &Arc<AppState>, query: &str) -> R {
    let wasm = crate::tests::link_at_deploy_tests::verb_component("");
    call(st, "POST", &format!("/act/modules?{query}"), "application/wasm", wasm).await
}

fn record(st: &Arc<AppState>, route: &str) -> Option<DeploymentRecord> {
    st.store.deployments().expect("deployments").into_iter().find(|r| r.route == route)
}

fn names(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("expected an array, got {v}"))
        .iter()
        .map(|s| s.as_str().expect("string").to_string())
        .collect()
}

fn warnings(r: &R) -> String {
    r.json["warnings"].to_string()
}

// ---- the core refusal, on every host -------------------------------------------------------------

/// `access_token` and `_` names are refused before the route is resolved, so an unrouted path answers 400, and
/// the refusal names the parameter as a problem `errors[]` source.
async fn request_only_names_are_refused_before_resolution_on_every_host() {
    for (label, st) in [("handlers on", on()), ("handlers off", state(None))] {
        for (q, param) in [
            ("access_token=sekrit", "access_token"),
            ("a=1&_x=2", "_x"),
            ("%5Fx=1", "_x"),
            ("access%5Ftoken=sekrit", "access_token"),
        ] {
            for method in ["GET", "POST"] {
                let uri = format!("/act/{}:nosuch?{q}", uniq("q1"));
                let r = call(&st, method, &uri, "application/json", b"{}".to_vec()).await;
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{label}] {method} {uri}: {}", r.text);
                assert_eq!(r.json["restact_code"], "invalid-input", "[{label}] {}", r.text);
                assert_eq!(r.json["errors"][0]["source"]["parameter"], param, "[{label}] {}", r.text);
                assert!(!r.text.contains("sekrit"), "[{label}] the credential is never echoed: {}", r.text);
            }
        }
        // E1 tells the client where a credential goes.
        let r = call(&st, "GET", &format!("/act/{}:nosuch?access_token=x", uniq("q1")), "application/json", Vec::new())
            .await;
        assert!(r.text.contains("Authorization header"), "[{label}] {}", r.text);
        assert!(r.text.contains("never in the URL"), "[{label}] {}", r.text);
    }
}

/// Control and ordering guard: a name that depends on the verb is not refused for a route that does not exist,
/// so a caller learns nothing of a verb's declarations from a route it may not reach.
async fn a_verb_dependent_name_does_not_pre_empt_the_route_answer() {
    let st = on();
    let plain = call(&st, "GET", &format!("/act/{}:nosuch", uniq("q2")), "application/json", Vec::new()).await;
    let with = call(&st, "GET", &format!("/act/{}:nosuch?zz=1", uniq("q2")), "application/json", Vec::new()).await;
    assert_eq!(plain.status, with.status, "{} / {}", plain.text, with.text);
    assert_ne!(with.status, StatusCode::BAD_REQUEST, "{}", with.text);
}

// ---- deployment -------------------------------------------------------------------------------

async fn a_declaration_is_stored_deduped_in_order_with_the_star_apart() {
    let st = on();
    let route = format!("{}:decl", uniq("q3"));
    let r = deploy(&st, &format!("verb={route}&kind=function&http=true&request_query=%20tag%20,n,tag,*,*")).await;
    assert_eq!(r.status, StatusCode::CREATED, "control: {}", r.text);
    let http = record(&st, &route).expect("record").http.expect("an http declaration");
    let j = serde_json::to_value(&http).expect("serializes");
    assert_eq!(names(&j["request_query"]), ["tag", "n"], "trimmed, deduped, declared order, no star in the list: {j}");
    assert_eq!(j["request_query_any"], true, "{j}");

    let route = format!("{}:none", uniq("q3"));
    for q in ["http=true", "http=true&request_query="] {
        let r = deploy(&st, &format!("verb={route}&kind=function&{q}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{q}: {}", r.text);
        let j = serde_json::to_value(record(&st, &route).expect("record").http.expect("http")).expect("json");
        assert!(
            j.get("request_query").is_none() && j.get("request_query_any").is_none(),
            "{q}: a record that declares none serialises as before: {j}"
        );
    }
}

async fn each_invalid_declaration_is_refused_with_its_own_detail() {
    let st = on();
    // The control: a valid declaration deploys, so the refusals below are the declaration's.
    let ok = deploy(&st, &format!("verb={}:ctl&kind=function&http=true&request_query=tag", uniq("q4"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    let seventeen = (1..=17).map(|i| format!("p{i}")).collect::<Vec<_>>().join(",");
    let sixteen_and_star = format!("{},*", (1..=16).map(|i| format!("p{i}")).collect::<Vec<_>>().join(","));
    let ok =
        deploy(&st, &format!("verb={}:sixteen&kind=function&http=true&request_query={sixteen_and_star}", uniq("q4")))
            .await;
    assert_eq!(ok.status, StatusCode::CREATED, "16 names and the star deploy: {}", ok.text);
    let cases: Vec<(String, &str, String)> = vec![
        ("kind=function&request_query=tag".into(), "request_query", "without http=true".into()),
        (format!("kind=function&http=true&request_query={seventeen}"), "request_query", "more than 16".into()),
        ("kind=function&http=true&request_query=a,,b".into(), "request_query", "1 to 64 unreserved".into()),
        ("kind=function&http=true&request_query=a%20b".into(), "request_query", "1 to 64 unreserved".into()),
        (
            format!("kind=function&http=true&request_query={}", "k".repeat(65)),
            "request_query",
            "1 to 64 unreserved".into(),
        ),
        ("kind=function&http=true&request_query=input".into(), "request_query", "cannot be declared".into()),
        ("kind=function&http=true&request_query=access_token".into(), "request_query", "cannot be declared".into()),
        ("kind=function&http=true&request_query=_x".into(), "request_query", "cannot be declared".into()),
    ];
    for (q, param, want) in cases {
        let route = format!("{}:bad", uniq("q4"));
        let r = deploy(&st, &format!("verb={route}&{q}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{q}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "{q}: {}", r.text);
        let detail = r.json["detail"].as_str().unwrap_or("");
        assert!(detail.contains(param) && detail.contains(&want), "{q}: want '{param}' and '{want}': {}", r.text);
        assert!(record(&st, &route).is_none(), "{q}: nothing stored");
    }
}

/// An accessor verb cannot claim a name the server answers before it chooses an accessor.
async fn an_accessor_cannot_declare_a_pre_dispatch_name() {
    let st = on();
    let obj = uniq("q5");
    let ok = deploy(&st, &format!("verb={obj}/%7Bid%7D:update&kind=action&http=true&request_query=prefix,tag")).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: a listing name is allowed: {}", ok.text);
    for name in ["meta", "raw", "scope", "after", "ephemeral"] {
        let r = deploy(&st, &format!("verb={obj}/%7Bid%7D:set&kind=action&http=true&request_query={name}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}: {}", r.text);
        let detail = r.json["detail"].as_str().unwrap_or("");
        assert!(detail.contains(name) && detail.contains("accessor verb"), "{name}: {}", r.text);
    }
    // The same names are fine on a verb that is not an accessor.
    let r = deploy(&st, &format!("verb={}:plain&kind=function&http=true&request_query=meta", uniq("q5"))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
}

/// `ephemeral` belongs to an event stream: a verb call refuses it, and so does an accessor called by its name, with
/// events on and off.
async fn ephemeral_is_an_unknown_name_on_a_verb_and_on_an_accessor_name() {
    let mut off = Arc::try_unwrap(on()).unwrap_or_else(|_| panic!("state already shared"));
    off.events_enabled = false;
    for (label, st) in [("events on", on()), ("events off", Arc::new(off))] {
        let obj = uniq("q5e");
        for verb in ["update", "plain"] {
            let r = deploy(&st, &format!("verb={obj}/%7Bid%7D:{verb}&kind=action&http=true&request_query=tag")).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{label}] setup {verb}: {}", r.text);
            let uri = format!("/act/{obj}/1:{verb}");
            let ok = call(&st, "POST", &format!("{uri}?tag=1"), "application/json", b"{}".to_vec()).await;
            assert_ne!(ok.status, StatusCode::BAD_REQUEST, "[{label}] control: a declared name on {verb}: {}", ok.text);
            let r = call(&st, "POST", &format!("{uri}?ephemeral=1"), "application/json", b"{}".to_vec()).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{label}] {verb}: {}", r.text);
            assert_eq!(r.json["restact_code"], "invalid-input", "[{label}] {verb}: {}", r.text);
            assert_eq!(r.json["errors"][0]["source"]["parameter"], "ephemeral", "[{label}] {verb}: {}", r.text);
        }
        let q = format!("verb={obj}/%7Bid%7D:set&kind=action&http=true&request_query=ephemeral");
        let r = deploy(&st, &q).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{label}] an accessor cannot declare it: {}", r.text);
    }
}

/// The advisory for a text/html function whose declaration has no star: a shared link that gains a tracking
/// parameter would otherwise be refused.
async fn an_html_function_without_the_star_gets_the_advisory() {
    let st = on();
    let base = "kind=function&http=true&produces=text/html";
    let r = deploy(&st, &format!("verb={}:h1&{base}&request_query=tag", uniq("q6"))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert!(warnings(&r).contains("request_query holds no '*'"), "{}", r.text);
    let r = deploy(&st, &format!("verb={}:h2&{base}", uniq("q6"))).await;
    assert!(warnings(&r).contains("request_query holds no '*'"), "an absent declaration too: {}", r.text);
    let r = deploy(&st, &format!("verb={}:h3&{base}&request_query=tag,*", uniq("q6"))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    assert!(!warnings(&r).contains("request_query"), "the star silences it: {}", r.text);
    let r = deploy(&st, &format!("verb={}:h4&kind=action&http=true&produces=text/html", uniq("q6"))).await;
    assert!(!warnings(&r).contains("request_query"), "an action never gets it: {}", r.text);
    let r = deploy(&st, &format!("verb={}:h5&kind=function&http=true&produces=text/csv", uniq("q6"))).await;
    assert!(!warnings(&r).contains("request_query"), "a non-html function never gets it: {}", r.text);
}

/// A signature covers the body and not the query, so a verify-gated verb declares no query parameter. This is the
/// record-level check, so it also holds when verify joins a verb that already declares one.
#[test]
fn a_verify_gated_record_may_not_declare_query_parameters() {
    let verify = crate::http_verb::VerifyDecl {
        scheme: "github".into(),
        secret: "ws/1/secrets/s".into(),
        accepted_by: "alice".into(),
    };
    let mut h = HttpDecl { verify: Some(verify), ..Default::default() };
    let check = |h: &HttpDecl| {
        crate::http_verb::check_record("a:b", true, Some(h), &[], &[crate::policy::Subject::Public], "alice", false)
    };
    check(&h).expect("control: a verify-gated verb that declares none is valid");
    for (names, any) in [(vec!["tag".to_string()], false), (Vec::new(), true)] {
        (h.request_query, h.request_query_any) = (names, any);
        let e = check(&h).expect_err("a declared query parameter is refused");
        assert!(e.contains("request_query") && e.contains("verify-gated"), "{e}");
    }
}

// ---- the token ----------------------------------------------------------------------------------

fn features(st: &Arc<AppState>) -> Vec<String> {
    names(&crate::discovery::service_config_json(st)["features"])
}

/// verb-http-query rides the HTTP-handler switch: advertised exactly when verb-http-handler is, never alone.
fn the_token_is_advertised_exactly_with_the_http_handler_token() {
    let f = features(&on());
    assert!(f.contains(&"verb-http-handler".to_string()), "control: {f:?}");
    assert!(f.contains(&"verb-http-query".to_string()), "{f:?}");
    let f = features(&state(None));
    assert!(!f.contains(&"verb-http-handler".to_string()) && !f.contains(&"verb-http-query".to_string()), "{f:?}");
}

async fn with_the_switch_off_the_parameter_is_unknown_but_the_core_refusal_holds() {
    let st = state(None);
    let ok = deploy(&st, &format!("verb={}:ctl&kind=function", uniq("q7"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    let r = deploy(&st, &format!("verb={}:off&kind=function&request_query=tag", uniq("q7"))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    let d = r.json["detail"].as_str().unwrap_or("");
    assert!(
        d.contains("request_query") && d.contains("verb-http-query"),
        "the unknown-parameter sentence names the token: {}",
        r.text
    );
}

// ---- discovery and OpenAPI -----------------------------------------

fn find_route<'a>(v: &'a Value, route: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => {
            if m.get("route").and_then(Value::as_str) == Some(route) {
                if let Some(verb) = m.get("verb").filter(|d| d.get("httpVerb").is_some()) {
                    return Some(verb);
                }
            }
            m.values().find_map(|c| find_route(c, route))
        }
        Value::Array(a) => a.iter().find_map(|c| find_route(c, route)),
        _ => None,
    }
}

async fn discovery_lists_the_declared_names_then_the_star() {
    let st = on();
    let (a, b) = (format!("{}:dq", uniq("q8")), format!("{}:dn", uniq("q8")));
    assert_eq!(
        deploy(&st, &format!("verb={a}&kind=function&http=true&request_query=tag,n,*")).await.status,
        StatusCode::CREATED
    );
    assert_eq!(deploy(&st, &format!("verb={b}&kind=function&http=true")).await.status, StatusCode::CREATED);
    let d = call(&st, "GET", "/.well-known/restact", "application/json", Vec::new()).await;
    let da = find_route(&d.json, &a).unwrap_or_else(|| panic!("no descriptor for {a}: {}", d.text));
    assert_eq!(names(&da["httpVerb"]["requestQuery"]), ["tag", "n", "*"], "{da}");
    let db = find_route(&d.json, &b).expect("descriptor");
    assert_eq!(db["httpVerb"]["requestQuery"], serde_json::json!([]), "present, and empty, on every HTTP verb: {db}");
    // The verb's own meta carries the same member (it is built from the same renderer).
    let m = call(&st, "GET", &format!("/act/{a}/meta"), "application/json", Vec::new()).await;
    assert!(m.text.contains("\"requestQuery\""), "meta: {}", m.text);
}

async fn openapi_lists_a_query_parameter_per_declared_name_and_none_for_the_star() {
    let st = on();
    let route = format!("{}:oq", uniq("q9"));
    assert_eq!(
        deploy(&st, &format!("verb={route}&kind=function&http=true&request_query=tag,n,*&input_schema=%7B%22type%22%3A%22object%22%7D"))
            .await
            .status,
        StatusCode::CREATED
    );
    let doc = call(&st, "GET", "/openapi.json", "application/json", Vec::new()).await;
    let ops: Vec<&Value> = doc.json["paths"]
        .as_object()
        .expect("paths")
        .iter()
        .filter(|(k, _)| k.ends_with(":oq"))
        .flat_map(|(_, item)| item.as_object().expect("item").values())
        .collect();
    assert_eq!(ops.len(), 1, "{}", doc.json["paths"]);
    let params = ops[0]["parameters"].as_array().expect("parameters");
    let q: Vec<&str> = params
        .iter()
        .filter(|p| p["name"] != "input" && p["in"] == "query")
        .map(|p| p["name"].as_str().expect("n"))
        .collect();
    assert_eq!(q, ["tag", "n"], "no parameter for '*': {params:?}");
    for p in params.iter().filter(|p| p["in"] == "query" && p["name"] != "input") {
        assert_eq!(p["required"], false, "{p}");
        assert_eq!(p["schema"]["type"], "string", "{p}");
    }
    assert!(params.iter().any(|p| p["name"] == "input"), "a function keeps its input parameter: {params:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn declared_query_parameter_http_cases() {
    crate::tests::test_support::run_async_cases!(
        request_only_names_are_refused_before_resolution_on_every_host,
        a_verb_dependent_name_does_not_pre_empt_the_route_answer,
        a_declaration_is_stored_deduped_in_order_with_the_star_apart,
        each_invalid_declaration_is_refused_with_its_own_detail,
        an_accessor_cannot_declare_a_pre_dispatch_name,
        ephemeral_is_an_unknown_name_on_a_verb_and_on_an_accessor_name,
        an_html_function_without_the_star_gets_the_advisory,
        with_the_switch_off_the_parameter_is_unknown_but_the_core_refusal_holds,
        discovery_lists_the_declared_names_then_the_star,
        openapi_lists_a_query_parameter_per_declared_name_and_none_for_the_star,
    );
}

#[test]
fn declared_query_parameter_token_cases() {
    crate::tests::test_support::run_cases!(the_token_is_advertised_exactly_with_the_http_handler_token);
}

#[test]
fn a_record_that_declares_no_query_serialises_as_before() {
    let j = serde_json::to_value(HttpDecl::default()).expect("serializes");
    assert!(j.get("request_query").is_none() && j.get("request_query_any").is_none(), "{j}");
}
