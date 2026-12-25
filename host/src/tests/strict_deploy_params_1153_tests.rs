//! restactd#1153: a deploy request carrying a parameter the server does not recognise is refused
//! `400 invalid-input` naming it, and nothing is deployed. A typo, or a parameter a newer protocol
//! adds (a `verify` this server lacks), would otherwise be a silent no-op that fails open.
//!
//! The deploy paths are `POST /act/modules?verb=...` (the only one that takes parameters) and
//! `PUT /act/<route>/code` (a redeploy, which takes none). The tests named `*_pin` already hold.
//!
//! Also here (restactd#1351): the grant parameters take only `allow` or `deny`.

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

fn wasm() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

/// An auth-configured state: M3 makes an anonymous deploy a 401.
fn auth_state(store: Arc<dyn Store>) -> Arc<AppState> {
    build(store, Cfg::default())
}

async fn deploy(st: &Arc<AppState>, tok: Option<&str>, query: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), tok, "application/wasm", wasm()).await
}

/// The verb's meta document: 200 when deployed, 404 when not. A pin below proves a real deploy
/// reads 200 here, so "not deployed" is never a vacuous 404.
async fn meta(st: &Arc<AppState>, tok: &str, route: &str) -> R {
    send(st, "GET", &format!("/act/{route}/meta"), Some(tok), "application/json", Vec::new()).await
}

/// The code validator `GET /act/<route>/code` serves; it changes when the deployed code does.
async fn code_etag(st: &Arc<AppState>, tok: &str, route: &str) -> String {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/act/{route}/code"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .body(Body::empty())
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::OK, "GET code");
    resp.headers().get(header::ETAG).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

fn assert_refused_naming(r: &R, what: &str, names: &[&str]) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: want 400, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{what}: problem code is invalid-input: {}", r.text);
    assert_eq!(r.json["type"], "about:blank", "{what}: the host's problem convention: {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or("");
    assert!(names.iter().any(|n| detail.contains(n)), "{what}: the detail names one of {names:?}: {}", r.text);
}

/// An unrecognised parameter is 400, names it, and deploys nothing.
async fn c1153_unknown_parameter_is_refused_and_deploys_nothing() {
    for be in backends() {
        let st = auth_state(be.store.clone());
        let alice = token("alice");
        let route = format!("{}:probe", uniq("s1153"));
        let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&frobnicate=1")).await;
        assert_refused_naming(&r, &format!("[{}] ?frobnicate=1", be.name), &["frobnicate"]);
        assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "[{}] nothing was deployed", be.name);
    }
}

/// A forward-looking parameter (#975's `verify`) is the case that fails open today.
async fn c1153_a_verify_parameter_is_refused_not_ignored() {
    let be = backends().remove(0);
    let st = auth_state(be.store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&verify=sig")).await;
    assert_refused_naming(&r, "?verify=sig", &["verify"]);
    assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "nothing was deployed");
}

/// A misspelt or wrongly cased known name is unknown: no fuzzy matching, no case folding.
async fn c1153_misspelt_known_parameter_is_refused() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    for (bad, extra) in
        [("run_as", "owner"), ("Runs_As", "owner"), ("Kind", "function"), ("wallms", "1000"), ("mem", "16")]
    {
        let route = format!("{}:probe", uniq("s1153"));
        let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&{bad}={extra}")).await;
        assert_refused_naming(&r, &format!("?{bad}={extra}"), &[bad]);
        assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "{bad}: nothing was deployed");
    }
}

/// Names are compared after percent-decoding, so an encoded unknown key is refused by its decoded
/// name and an encoded known key still reaches its reader. Dropping that value would deploy the
/// verb without its declaration, the fail-open this check closes.
async fn c1153_an_encoded_key_is_judged_by_its_decoded_name() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&%66robnicate=1")).await;
    assert_refused_naming(&r, "?%66robnicate=1", &["frobnicate"]);
    assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "nothing was deployed");

    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&%64escription=encoded1153")).await;
    assert!(r.status.is_success(), "an encoded known key is accepted: {} {}", r.status, r.text);
    let m = meta(&st, &alice, &route).await;
    assert!(m.text.contains("encoded1153"), "an encoded known key reaches its reader: {}", m.text);
}

/// An unknown name is refused whatever its value shape: empty, valueless, encoded.
async fn c1153_unknown_parameter_is_refused_with_any_value_shape() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    for q in ["frobnicate=", "frobnicate", "frobnicate=a%20b"] {
        let route = format!("{}:probe", uniq("s1153"));
        let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&{q}")).await;
        assert_refused_naming(&r, q, &["frobnicate"]);
    }
}

/// Two unknown parameters: refused, naming at least one.
async fn c1153_two_unknown_parameters_are_refused() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, Some(&alice), &format!("verb={route}&alpha=1&kind=action&beta=2")).await;
    assert_refused_naming(&r, "two unknowns", &["alpha", "beta"]);
    assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "nothing was deployed");
}

/// A refused redeploy leaves the previous version exactly as it was.
async fn c1153_refused_redeploy_leaves_the_previous_version() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let first = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&description=first-version")).await;
    assert_eq!(first.status, StatusCode::CREATED, "setup deploy: {}", first.text);
    let r =
        deploy(&st, Some(&alice), &format!("verb={route}&kind=action&description=second-version&frobnicate=1")).await;
    assert_refused_naming(&r, "redeploy with an unknown parameter", &["frobnicate"]);
    let m = meta(&st, &alice, &route).await;
    assert_eq!(m.status, StatusCode::OK, "{}", m.text);
    assert!(
        m.text.contains("first-version") && !m.text.contains("second-version"),
        "previous version unchanged: {}",
        m.text
    );
}

/// A redeploy through `PUT <route>/code` takes no parameters, so any is unknown. Judgment call
/// for the implementer: this path has an empty known set.
async fn c1153_put_code_redeploy_refuses_an_unknown_parameter() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let first = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&description=first-version")).await;
    assert_eq!(first.status, StatusCode::CREATED, "setup deploy: {}", first.text);
    let before = code_etag(&st, &alice, &route).await;
    let other = crate::tests::link_at_deploy_tests::verb_component("(core module)");
    let r =
        send(&st, "PUT", &format!("/act/{route}/code?frobnicate=1"), Some(&alice), "application/wasm", other.clone())
            .await;
    assert_refused_naming(&r, "PUT code ?frobnicate=1", &["frobnicate"]);
    let after = code_etag(&st, &alice, &route).await;
    assert_eq!(after, before, "the refused PUT left the deployed code untouched");
    let ok = send(&st, "PUT", &format!("/act/{route}/code"), Some(&alice), "application/wasm", other).await;
    assert!(ok.status.is_success(), "an unparameterised PUT still redeploys: {}", ok.text);
    assert_ne!(code_etag(&st, &alice, &route).await, before, "the validator moves when the code does");
}

/// Pin: every parameter the host accepts today still deploys, one deploy each and then all
/// together. Sourced from `UploadParams` plus the raw-query `description`, `input_schema`,
/// `output_schema` in host/src/management.rs.
async fn c1153_every_known_parameter_is_still_accepted_pin() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let schema = "%7B%22type%22%3A%22object%22%7D";
    let each: Vec<String> = vec![
        "kind=action".into(),
        "kind=function".into(),
        "exec=public".into(),
        "exec=owner".into(),
        "compose=deny".into(),
        "object=deny".into(),
        "event=deny".into(),
        "llm=deny".into(),
        "compose=allow".into(),
        "object=allow".into(),
        "event=allow".into(),
        "webhook=deny".into(),
        "produces=text/plain".into(),
        "calls=other:thing".into(),
        "fuel=1000000".into(),
        "mem_mb=16".into(),
        "wall_ms=1000".into(),
        "lang=application/wasm".into(),
        "runs_as=owner".into(),
        "runs_as=caller".into(),
        "invoker=1".into(),
        "description=a%20verb".into(),
        format!("input_schema={schema}"),
        format!("output_schema={schema}"),
    ];
    let all = format!(
        "kind=action&exec=public&compose=deny&object=deny&event=deny&llm=deny&produces=text/plain&calls=other:thing&fuel=1000000&mem_mb=16&wall_ms=1000&lang=application/wasm&runs_as=owner&invoker=1&description=a%20verb&input_schema={schema}&output_schema={schema}"
    );
    for q in each.into_iter().chain([all]) {
        let route = format!("{}:probe", uniq("s1153"));
        let kind = if q.starts_with("kind=") { "" } else { "&kind=action" };
        let r = deploy(&st, Some(&alice), &format!("verb={route}&{q}{kind}")).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::OK),
            "a known parameter must deploy: ?{q} -> {}: {}",
            r.status,
            r.text
        );
        assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::OK, "?{q}: deployed and readable");
    }
}

/// Order pin: authentication comes first. An anonymous caller on an authenticated host gets 401
/// whether or not the query is clean, and the 401 does not teach it which names are unknown.
async fn c1153_anonymous_gets_401_before_the_parameter_check_pin() {
    let st = auth_state(backends().remove(0).store.clone());
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, None, &format!("verb={route}&kind=action&frobnicate=1")).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    assert!(!r.text.contains("frobnicate"), "the 401 does not echo the unknown name: {}", r.text);
}

/// The same order when the typed extractor refuses the query (a number that is not one): still 401, no echo.
async fn c1153_anonymous_gets_401_before_an_unreadable_parameter_is_read_pin() {
    let st = auth_state(backends().remove(0).store.clone());
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, None, &format!("verb={route}&kind=action&frobnicate=1&fuel=x")).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.text);
    assert!(!r.text.contains("frobnicate"), "the 401 does not echo the unknown name: {}", r.text);
}

/// On an open host (no auth configured) the rule is the same.
async fn c1153_open_host_refuses_too() {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, None, &format!("verb={route}&kind=action&frobnicate=1")).await;
    assert_refused_naming(&r, "open host", &["frobnicate"]);
}

async fn refused_detail(query: &str) -> String {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&{query}")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
    r.json["detail"].as_str().unwrap_or("").to_string()
}

/// A control character in the echoed name is escaped, never raw.
async fn c1153_the_echoed_name_is_escaped() {
    let d = refused_detail("bad%01=1").await;
    assert!(d.contains(r"'bad\u{1}'"), "escaped in the detail: {d}");
    assert!(!d.contains('\u{1}'), "no raw control character: {d}");
}

/// A long name is clipped to 64 characters in the detail.
async fn c1153_the_echoed_name_is_clipped() {
    let d = refused_detail(&format!("{}=1", "x".repeat(200))).await;
    assert!(d.contains(&"x".repeat(64)), "the first 64 characters are named: {d}");
    assert!(!d.contains(&"x".repeat(65)), "no more than 64: {d}");
}

/// The detail lists exactly the accepted parameters.
async fn c1153_the_detail_lists_the_accepted_parameters() {
    let d = refused_detail("frobnicate=1").await;
    let want = format!("the parameters are {}", crate::management::DEPLOY_PARAMS.join(", "));
    assert!(d.ends_with(&want), "want a detail ending `{want}`: {d}");
}

/// A PUT of code takes no parameters, and says so.
async fn c1153_put_code_detail_says_it_takes_no_parameters() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:probe", uniq("s1153"));
    let first = deploy(&st, Some(&alice), &format!("verb={route}&kind=action")).await;
    assert_eq!(first.status, StatusCode::CREATED, "setup deploy: {}", first.text);
    let r =
        send(&st, "PUT", &format!("/act/{route}/code?frobnicate=1"), Some(&alice), "application/wasm", wasm()).await;
    let d = r.json["detail"].as_str().unwrap_or("");
    assert!(d.contains("'frobnicate'") && d.contains("takes no parameters"), "{d}");
}

// ---- the capability-grant parameters take allow or deny and nothing else -------------------------------

/// An auth-configured state with mediated egress on, over the backend's own store.
fn egress_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let cfg = match crate::egress::decide_egress_boot(
        Some("api.example.com:443"),
        Some("ws/{ws}/connectors"),
        false,
        true,
        Default::default(),
    ) {
        crate::egress::EgressBoot::On { config, .. } => config,
        other => panic!("expected the feature to configure, got {other:?}"),
    };
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_egress_config(cfg.clone());
    let st = crate::tests::http_tests::with_egress(
        crate::tests::http_tests::mk_state(
            Arc::new(exec),
            Some(crate::tests::grants_tests::SECRET.to_vec()),
            Default::default(),
        ),
        cfg,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

fn stored_record(st: &Arc<AppState>, route: &str) -> Option<Value> {
    st.store
        .deployments()
        .expect("deployments")
        .into_iter()
        .find(|r| r.route == route)
        .map(|r| serde_json::to_value(r).expect("record"))
}

/// A value other than `allow` or `deny` must not grant: `object=no` is refused, not read as a grant.
async fn the_grant_parameters_take_allow_or_deny_and_nothing_else() {
    for be in backends() {
        let st = auth_state(be.store.clone());
        let alice = token("alice");
        for (param, bad) in [
            ("object", "Deny"),
            ("compose", "false"),
            ("event", "1"),
            ("llm", "no"),
            ("object", ""),
            ("object", "deny%20"),
        ] {
            let route = format!("{}:strict", uniq("s1351"));
            let what = format!("[{}] {param}={bad}", be.name);
            let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&{param}={bad}")).await;
            assert_refused_naming(&r, &what, &[param]);
            assert!(
                r.json["detail"].as_str().unwrap_or("").contains("'allow' or 'deny'"),
                "{what}: states the rule: {}",
                r.text
            );
            assert_eq!(meta(&st, &alice, &route).await.status, StatusCode::NOT_FOUND, "{what}: nothing was deployed");
            assert!(stored_record(&st, &route).is_none(), "{what}: nothing was stored");
        }
        for (param, field) in [
            ("object", "granted_data"),
            ("compose", "granted_compose"),
            ("event", "granted_event"),
            ("llm", "granted_llm"),
        ] {
            for (ok, want) in [("allow", true), ("deny", false)] {
                let route = format!("{}:strictok", uniq("s1351"));
                // The component declares the capability, so the declared grant is also the effective one.
                let component = crate::tests::link_at_deploy_tests::verb_component(&format!(
                    r#"(import "rest-act:plugin/{param}@0.1.0" (instance))"#
                ));
                // `llm` is deployable only on a host configured for mediated egress.
                let llm_host = (param == "llm").then(|| egress_state(be.store.clone()));
                let st = llm_host.as_ref().unwrap_or(&st);
                let r = send(
                    st,
                    "POST",
                    &format!("/act/modules?verb={route}&kind=action&{param}={ok}"),
                    Some(&alice),
                    "application/wasm",
                    component,
                )
                .await;
                assert_eq!(r.status, StatusCode::CREATED, "[{}] {param}={ok}: {}", be.name, r.text);
                let rec = stored_record(st, &route).unwrap_or_else(|| panic!("[{}] {param}={ok} stored", be.name));
                assert_eq!(rec[field], Value::Bool(want), "[{}] {param}={ok} sets {field}: {rec}", be.name);
            }
        }
    }
}

/// The refusal quotes at most 64 characters of the value, escaped, so a hostile value cannot flood
/// or forge the problem detail.
async fn the_grant_refusal_detail_truncates_and_escapes_the_value() {
    let st = auth_state(backends().remove(0).store.clone());
    let alice = token("alice");
    let route = format!("{}:strict", uniq("s1351"));
    let long = "a".repeat(200);
    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&object={long}")).await;
    assert_refused_naming(&r, "200-char value", &["object"]);
    let d = r.json["detail"].as_str().unwrap_or("");
    assert!(d.contains(&"a".repeat(64)) && !d.contains(&"a".repeat(65)), "cut to 64 characters: {d}");

    let r = deploy(&st, Some(&alice), &format!("verb={route}&kind=action&llm=x%0Ay")).await;
    assert_refused_naming(&r, "control character", &["llm"]);
    let d = r.json["detail"].as_str().unwrap_or("");
    assert!(!d.contains('\n'), "the control character is escaped, not echoed raw: {d:?}");
    assert!(d.contains("x\\ny"), "the value is echoed escaped, not dropped: {d:?}");
    assert!(stored_record(&st, &route).is_none(), "nothing was stored");
}

#[tokio::test(flavor = "multi_thread")]
async fn c1153_unknown_misspelt_encoded_and_redeploy_param_refusals() {
    crate::tests::test_support::run_async_cases!(
        c1153_unknown_parameter_is_refused_and_deploys_nothing,
        c1153_a_verify_parameter_is_refused_not_ignored,
        c1153_misspelt_known_parameter_is_refused,
        c1153_an_encoded_key_is_judged_by_its_decoded_name,
        c1153_unknown_parameter_is_refused_with_any_value_shape,
        c1153_two_unknown_parameters_are_refused,
        c1153_refused_redeploy_leaves_the_previous_version,
        c1153_put_code_redeploy_refuses_an_unknown_parameter,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn c1153_known_params_auth_order_open_host_and_detail_format() {
    crate::tests::test_support::run_async_cases!(
        c1153_every_known_parameter_is_still_accepted_pin,
        c1153_anonymous_gets_401_before_the_parameter_check_pin,
        c1153_anonymous_gets_401_before_an_unreadable_parameter_is_read_pin,
        c1153_open_host_refuses_too,
        c1153_the_echoed_name_is_escaped,
        c1153_the_echoed_name_is_clipped,
        c1153_the_detail_lists_the_accepted_parameters,
        c1153_put_code_detail_says_it_takes_no_parameters,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn grant_parameters_allow_deny_and_refusal_detail() {
    crate::tests::test_support::run_async_cases!(
        the_grant_parameters_take_allow_or_deny_and_nothing_else,
        the_grant_refusal_detail_truncates_and_escapes_the_value,
    );
}
