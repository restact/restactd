//! HTTP-shaped verbs, the configuration half (ADR-0161 D1, D2, D4-D7): the two switches, the
//! request-header ceiling and its fixed deny, the redirect origins, the deployment record's `http`
//! member, the token-dependent deploy parameters and their refusals.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::http_verb::{
    config_from_values, fixed_deny, EnvValues, HttpDecl, HttpVerbsConfig, IdentityHeader, Redirects, ENV_HANDLERS,
    ENV_REDIRECT_ORIGINS, ENV_REQUEST_HEADERS, ENV_WEBHOOK,
};
use crate::management::{deploy_params, DEPLOY_PARAMS};
use crate::store::{DeploymentRecord, Store};
use crate::tests::grants_tests::{backends, token, uniq};
use crate::tests::sec_principal_tests::{build, Cfg};

/// The phrase the draft fixes for a request header outside the ceiling or on the deny.
const NOT_ALLOWED: &str = "not in this server's request-header allowlist";

// ---- environment parse --------------------------------------------------------------------

fn on() -> EnvValues<'static> {
    EnvValues { handlers: Some("1"), ..Default::default() }
}

fn cfg(v: &EnvValues<'_>) -> HttpVerbsConfig {
    config_from_values(v).expect("parses").expect("the switch is on, so the config exists")
}

fn the_handlers_switch_defaults_on_and_webhook_needs_secrets() {
    assert!(config_from_values(&EnvValues::default()).expect("parses").is_some());
    let cfg =
        config_from_values(&EnvValues { secrets_in_service: true, ..Default::default() }).expect("parses").expect("on");
    assert!(cfg.webhooks.is_some());
}

fn the_handlers_switch_reads_the_shared_boolean_forms() {
    for v in ["1", "true", "on", "yes", " TRUE ", "On"] {
        let got = config_from_values(&EnvValues { handlers: Some(v), ..Default::default() });
        assert!(got.expect("parses").is_some(), "{v:?} is on");
    }
    for v in ["0", "false", "off", "no"] {
        let got = config_from_values(&EnvValues { handlers: Some(v), ..Default::default() });
        assert!(got.expect("parses").is_none(), "{v:?} is off");
    }
}

fn a_bad_boolean_refuses_boot_naming_the_variable() {
    for bad in ["maybe", "", "2", "enabled"] {
        let e = config_from_values(&EnvValues { handlers: Some(bad), ..Default::default() })
            .expect_err(&format!("{ENV_HANDLERS}={bad:?} must refuse"));
        assert!(e.contains(ENV_HANDLERS), "names the variable: {e}");
        // A bad webhook switch refuses whatever the first switch says.
        for handlers in [Some("1"), Some("0"), None] {
            let e = config_from_values(&EnvValues { handlers, webhook: Some(bad), ..Default::default() })
                .expect_err(&format!("{ENV_WEBHOOK}={bad:?} must refuse"));
            assert!(e.contains(ENV_WEBHOOK), "names the variable: {e}");
        }
    }
}

/// The reference host's default ceiling (draft, "Reference-host defaults"; ADR-0161 D12).
const DEFAULT_CEILING: [&str; 14] = [
    "accept",
    "accept-language",
    "content-type",
    "x-hub-signature-256",
    "x-github-event",
    "x-github-delivery",
    "x-github-hook-id",
    "stripe-signature",
    "x-slack-signature",
    "x-slack-request-timestamp",
    "x-slack-retry-num",
    "webhook-id",
    "webhook-timestamp",
    "webhook-signature",
];

fn switched_on_alone_has_the_default_ceiling_and_no_origins_or_webhooks() {
    let c = cfg(&on());
    let mut got: Vec<&str> = c.ceiling.iter().map(String::as_str).collect();
    got.sort_unstable();
    let mut want = DEFAULT_CEILING.to_vec();
    want.sort_unstable();
    assert_eq!(got, want, "the draft's default list, nothing else");
    for left_out in ["user-agent", "referer", "x-forwarded-for", "forwarded", "x-real-ip"] {
        assert!(!c.ceiling.iter().any(|n| n == left_out), "{left_out} is not a default");
    }
    assert!(c.redirect_origins.is_empty());
    assert!(c.webhooks.is_none());
}

#[test]
fn the_handlers_switch_reads_boolean_alone_cases() {
    crate::tests::test_support::run_cases!(
        the_handlers_switch_defaults_on_and_webhook_needs_secrets,
        the_handlers_switch_reads_the_shared_boolean_forms,
        a_bad_boolean_refuses_boot_naming_the_variable,
        switched_on_alone_has_the_default_ceiling_and_no_origins_or_webhooks,
    );
}

fn webhooks_exist_only_when_both_switches_are_on_and_secrets_are_configured() {
    let mk = |handlers, webhook, secrets_in_service| EnvValues {
        handlers,
        webhook,
        secrets_in_service,
        ..Default::default()
    };
    let got = |v: EnvValues<'_>| config_from_values(&v).expect("parses");
    assert!(got(mk(Some("1"), Some("1"), true)).expect("on").webhooks.is_some());
    // Having no secrets is not an error: the token is just not advertised.
    assert!(got(mk(Some("1"), Some("1"), false)).expect("on").webhooks.is_none());
    assert!(got(mk(Some("1"), Some("0"), true)).expect("on").webhooks.is_none());
    // Unset is on.
    assert!(got(mk(Some("1"), None, true)).expect("on").webhooks.is_some());
    assert!(got(mk(Some("1"), None, false)).expect("on").webhooks.is_none());
    // Webhooks without the first switch leave no configuration at all.
    assert!(got(mk(Some("0"), Some("1"), true)).is_none());
    // The first switch unset is on, so the second still decides.
    assert!(got(mk(None, Some("1"), true)).expect("on").webhooks.is_some());
}

fn the_ceiling_is_lowercased_exact_names_in_order() {
    let c = cfg(&EnvValues { request_headers: Some("X-Event-Type, x-delivery-id ,X-Hook-Version"), ..on() });
    // The variable adds to the defaults; its own names keep their order after them.
    let tail = &c.ceiling[c.ceiling.len() - 3..];
    assert_eq!(tail, ["x-event-type", "x-delivery-id", "x-hook-version"]);
    assert!(DEFAULT_CEILING.iter().all(|d| c.ceiling.iter().any(|n| n == d)), "the defaults stay: {:?}", c.ceiling);
    assert_eq!(c.ceiling.len(), DEFAULT_CEILING.len() + 3, "no extra or repeated entry: {:?}", c.ceiling);
}

fn a_default_name_in_the_variable_changes_nothing() {
    let plain = cfg(&on());
    let c = cfg(&EnvValues { request_headers: Some("Accept, x-one,content-type"), ..on() });
    assert_eq!(c.ceiling.len(), plain.ceiling.len() + 1, "only x-one is new: {:?}", c.ceiling);
    assert_eq!(c.ceiling.iter().filter(|n| *n == "accept").count(), 1, "{:?}", c.ceiling);
    assert!(c.ceiling.iter().any(|n| n == "x-one"));
}

fn a_ceiling_with_a_non_token_or_a_pattern_refuses_boot() {
    for bad in ["*", "x-*", "x-a, *", "x foo", "x:y", "x-é", "x-a;x-b", "x(a)", "x\"a\""] {
        let e = config_from_values(&EnvValues { request_headers: Some(bad), ..on() })
            .expect_err(&format!("{bad:?} must refuse"));
        assert!(e.contains(ENV_REQUEST_HEADERS), "{bad:?}: names the variable: {e}");
    }
}

#[test]
fn webhooks_exist_both_lowercased_name_token_cases() {
    crate::tests::test_support::run_cases!(
        webhooks_exist_only_when_both_switches_are_on_and_secrets_are_configured,
        the_ceiling_is_lowercased_exact_names_in_order,
        a_default_name_in_the_variable_changes_nothing,
        a_ceiling_with_a_non_token_or_a_pattern_refuses_boot,
    );
}

fn a_ceiling_naming_a_fixed_deny_field_refuses_boot() {
    for bad in [
        "Authorization",
        "authorization",
        "proxy-authorization",
        "COOKIE",
        "cookie2",
        "x-forwarded-access-token",
        "X-Pomerium-Jwt-Assertion",
        "cf-access-jwt-assertion",
        "x-amzn-oidc-data",
        "x-forwarded-client-cert",
        "connection",
        "transfer-encoding",
        "upgrade",
        "te",
    ] {
        let e = config_from_values(&EnvValues { request_headers: Some(&format!("x-ok,{bad}")), ..on() })
            .expect_err(&format!("{bad:?} is on the deny"));
        assert!(e.contains(ENV_REQUEST_HEADERS), "{bad:?}: names the variable: {e}");
    }
}

fn the_configured_identity_headers_join_the_deny() {
    let trusted: Vec<IdentityHeader> = ["X-Forwarded-User", "X-Roles", "X-Groups", "X-Scopes"]
        .map(|n| IdentityHeader { name: n.to_string(), source: "RESTACT_TRUSTED_IDENTITY_HEADER" })
        .to_vec();
    for name in ["x-forwarded-user", "X-Roles", "x-GROUPS", "x-scopes"] {
        let v = EnvValues { request_headers: Some(name), identity: trusted.clone(), ..on() };
        let e = config_from_values(&v).expect_err(&format!("{name} carries identity here"));
        assert!(e.contains(ENV_REQUEST_HEADERS), "{name}: {e}");
    }
    // The same names are ordinary when this server reads no identity from them.
    let c = cfg(&EnvValues { request_headers: Some("x-forwarded-user"), ..on() });
    assert!(c.ceiling.iter().any(|n| n == "x-forwarded-user"), "{:?}", c.ceiling);
}

fn the_fixed_deny_holds_the_draft_list_the_configured_names_and_the_connection_fields() {
    let d =
        fixed_deny(&[IdentityHeader { name: "X-Auth-Subject".to_string(), source: "RESTACT_TRUSTED_IDENTITY_HEADER" }]);
    for n in [
        "authorization",
        "proxy-authorization",
        "cookie",
        "cookie2",
        "x-forwarded-access-token",
        "x-auth-request-access-token",
        "x-pomerium-jwt-assertion",
        "cf-access-jwt-assertion",
        "x-amzn-oidc-accesstoken",
        "x-amzn-oidc-data",
        "x-goog-iap-jwt-assertion",
        "x-ms-token-aad-access-token",
        "x-forwarded-client-cert",
        "x-client-cert",
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "x-auth-subject",
    ] {
        assert!(d.contains(n), "the fixed deny holds {n}: {d:?}");
    }
    assert!(!d.contains("x-event-type"), "an ordinary field is not denied");
}

fn redirect_origins_are_https_origins_as_the_url_crate_writes_them() {
    let c = cfg(&EnvValues {
        redirect_origins: Some("https://A.Example, https://b.example:443,https://c.example:8443"),
        ..on()
    });
    assert_eq!(c.redirect_origins, ["https://a.example", "https://b.example", "https://c.example:8443"]);
}

#[test]
fn a_ceiling_naming_identity_deny_https_cases() {
    crate::tests::test_support::run_cases!(
        a_ceiling_naming_a_fixed_deny_field_refuses_boot,
        the_configured_identity_headers_join_the_deny,
        the_fixed_deny_holds_the_draft_list_the_configured_names_and_the_connection_fields,
        redirect_origins_are_https_origins_as_the_url_crate_writes_them,
    );
}

fn a_redirect_origin_that_is_not_a_bare_https_origin_refuses_boot() {
    for bad in [
        "https://a.example/path",
        "http://a.example",
        "https://a.example?q=1",
        "https://a.example#f",
        "https://user@a.example",
        "*",
        "a.example",
        "https://*.example",
        "ftp://a.example",
        "https://",
    ] {
        let e = config_from_values(&EnvValues { redirect_origins: Some(bad), ..on() })
            .expect_err(&format!("{bad:?} must refuse"));
        assert!(e.contains(ENV_REDIRECT_ORIGINS), "{bad:?}: names the variable: {e}");
    }
}

// ---- deploy parameters --------------------------------------------------------------------

const CORE: &[&str] = &["verb", "kind", "exec", "description", "produces", "calls", "requires"];
const HTTP_PARAMS: &[&str] = &["http", "request_headers", "http_produces", "redirects"];
const WEBHOOK_PARAMS: &[&str] = &["verify", "verify_secret"];

fn names(st: &AppState) -> Vec<&'static str> {
    deploy_params(st)
}

fn the_parameter_list_follows_the_advertised_tokens() {
    let off = http_state(None);
    let http = http_state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)));
    let both = http_state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], true)));

    assert_eq!(names(&off), DEPLOY_PARAMS, "no token: the core list, nothing else");
    for p in CORE {
        assert!(names(&both).contains(p), "{p} stays in the list");
    }
    for p in HTTP_PARAMS {
        assert!(!names(&off).contains(p), "{p} is unknown without the token");
        assert!(names(&http).contains(p), "{p} is accepted under verb-http-handler");
    }
    for p in WEBHOOK_PARAMS {
        assert!(!names(&off).contains(p), "{p} is unknown without any token");
        assert!(!names(&http).contains(p), "{p} needs webhook-verification, not only verb-http-handler");
        assert!(names(&both).contains(p), "{p} is accepted under webhook-verification");
    }
}

/// Every `UploadParams` field must be in the list a server with every token accepts, or a
/// token-gated parameter would be refused as unknown.
fn deploy_params_cover_every_upload_params_field_with_every_token_on() {
    let src = include_str!("../management.rs");
    let start = src.find("pub(crate) struct UploadParams {").expect("struct");
    let body = &src[start..];
    let body = &body[..body.find("\n}\n").expect("end")];
    let fields: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("    "))
        .filter(|l| !l.starts_with(' ') && !l.starts_with("//"))
        .filter_map(|l| l.split_once(':').map(|(n, _)| n.trim()))
        .collect();
    assert!(fields.len() >= 15, "parsed the struct: {fields:?}");
    let all = http_state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], true)));
    let all = names(&all);
    for f in fields {
        assert!(all.contains(&f), "`{f}` is missing from the list with every token on");
    }
    // The four HTTP names are read either through the typed struct or from the raw query, and
    // either way they are in the list.
    for p in HTTP_PARAMS.iter().chain(WEBHOOK_PARAMS) {
        assert!(all.contains(p), "`{p}` is missing from the list with every token on");
    }
}

#[test]
fn a_redirect_origin_list_cover_cases() {
    crate::tests::test_support::run_cases!(
        a_redirect_origin_that_is_not_a_bare_https_origin_refuses_boot,
        the_parameter_list_follows_the_advertised_tokens,
        deploy_params_cover_every_upload_params_field_with_every_token_on,
    );
}

// ---- management ---------------------------------------------------------------------------

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

fn http_state(http: Option<HttpVerbsConfig>) -> Arc<AppState> {
    state_on(Arc::new(crate::store::MemStore::new()), http)
}

fn state_on(store: Arc<dyn Store>, http: Option<HttpVerbsConfig>) -> Arc<AppState> {
    let st = build(store, Cfg::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.http_verbs = http;
    Arc::new(st)
}

/// A ceiling of the 17 names `x-a`, `x-b` and `x-n01`..`x-n15`, so the 16-name bound is
/// reachable and one name more is not a ceiling refusal.
fn big_ceiling() -> Vec<String> {
    let mut v = vec!["x-a".to_string(), "x-b".to_string()];
    v.extend((1..=15).map(|i| format!("x-n{i:02}")));
    v
}

fn token_on() -> Arc<AppState> {
    token_on_store(Arc::new(crate::store::MemStore::new()))
}

fn token_on_store(store: Arc<dyn Store>) -> Arc<AppState> {
    let owned = big_ceiling();
    let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
    state_on(store, Some(HttpVerbsConfig::for_test(&refs, &["https://ok.example"], false)))
}

async fn send(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ct: &str, body: Vec<u8>) -> R {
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
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

fn wasm() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("")
}

async fn deploy(st: &Arc<AppState>, tok: &str, query: &str) -> R {
    send(st, "POST", &format!("/act/modules?{query}"), tok, "application/wasm", wasm()).await
}

async fn has_meta(st: &Arc<AppState>, tok: &str, route: &str) -> bool {
    let r = send(st, "GET", &format!("/act/{route}/meta"), tok, "application/json", Vec::new()).await;
    r.status == StatusCode::OK
}

fn record(st: &Arc<AppState>, route: &str) -> Option<DeploymentRecord> {
    st.store.deployments().expect("deployments").into_iter().find(|r| r.route == route)
}

/// A 400 naming `param`, deploying nothing.
async fn assert_refused(st: &Arc<AppState>, tok: &str, route: &str, query: &str, param: &str) -> R {
    let r = deploy(st, tok, &format!("verb={route}&{query}")).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{query}: want 400, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{query}: {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or("");
    assert!(detail.contains(param), "{query}: the detail names {param}: {}", r.text);
    assert!(!has_meta(st, tok, route).await, "{query}: nothing was deployed");
    assert!(record(st, route).is_none(), "{query}: no record was stored");
    r
}

async fn with_the_token_off_each_http_parameter_is_refused_as_unknown() {
    let st = http_state(None);
    let tok = token("alice");
    // The control: the same verb without the parameter deploys, so the refusals below are the
    // parameter's and not the fixture's.
    let ok = deploy(&st, &tok, &format!("verb={}:ctl&kind=function", uniq("t3"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    for (q, p) in [
        ("http=true", "http"),
        ("http=false", "http"),
        ("http=true&request_headers=x-a", "http"),
        ("request_headers=x-a", "request_headers"),
        ("http_produces=text/csv", "http_produces"),
        ("redirects=none", "redirects"),
        ("verify=sig", "verify"),
    ] {
        let route = format!("{}:off", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=function&{q}"), p).await;
    }
}

async fn verify_is_refused_while_only_the_http_token_is_on() {
    let st = http_state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)));
    let route = format!("{}:v", uniq("t3"));
    assert_refused(&st, &token("alice"), &route, "kind=action&http=true&verify=sig", "verify").await;
}

async fn a_declaration_is_stored_with_names_lowercased_in_order() {
    for be in backends() {
        let st = state_on(be.store.clone(), http_ceiling(&["x-a", "x-b"], &[]));
        let tok = token("alice");
        let route = format!("{}:decl", uniq("t3"));
        let q = "kind=function&http=true&request_headers=X-B,x-a&http_produces=text/csv,application/xml&redirects=same-origin";
        let r = deploy(&st, &tok, &format!("verb={route}&{q}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] {}", be.name, r.text);
        let http = record(&st, &route).expect("record").http.expect("an http declaration");
        assert_eq!(http.request_headers, ["x-b", "x-a"], "[{}]", be.name);
        assert_eq!(http.produces, ["text/csv", "application/xml"], "[{}]", be.name);
        assert_eq!(http.redirects, Redirects::SameOrigin, "[{}]", be.name);
    }
}

fn http_ceiling(ceiling: &[&str], origins: &[&str]) -> Option<HttpVerbsConfig> {
    Some(HttpVerbsConfig::for_test(ceiling, origins, false))
}

async fn http_false_and_no_parameter_record_no_declaration() {
    let st = token_on();
    let tok = token("alice");
    for (i, q) in ["kind=action", "kind=action&http=false"].iter().enumerate() {
        let route = format!("{}:n{i}", uniq("t3"));
        let r = deploy(&st, &tok, &format!("verb={route}&{q}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{q}: {}", r.text);
        assert!(record(&st, &route).expect("record").http.is_none(), "{q}: not an HTTP verb");
    }
}

async fn an_empty_request_headers_value_declares_none() {
    let st = token_on();
    let route = format!("{}:e", uniq("t3"));
    let r = deploy(&st, &token("alice"), &format!("verb={route}&kind=function&http=true&request_headers=")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let http = record(&st, &route).expect("record").http.expect("declared");
    assert!(http.request_headers.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn with_the_token_refused_stored_parameter_cases() {
    crate::tests::test_support::run_async_cases!(
        with_the_token_off_each_http_parameter_is_refused_as_unknown,
        verify_is_refused_while_only_the_http_token_is_on,
        a_declaration_is_stored_with_names_lowercased_in_order,
        http_false_and_no_parameter_record_no_declaration,
        an_empty_request_headers_value_declares_none,
    );
}

async fn the_other_parameters_without_http_true_are_refused() {
    let st = token_on();
    let tok = token("alice");
    for (q, p) in [
        ("request_headers=x-a", "request_headers"),
        ("http_produces=text/csv", "http_produces"),
        ("redirects=none", "redirects"),
        ("redirects=same-origin", "redirects"),
        ("http=false&request_headers=x-a", "request_headers"),
        ("http=false&http_produces=text/csv", "http_produces"),
        ("http=false&redirects=same-origin", "redirects"),
    ] {
        let route = format!("{}:w", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=function&{q}"), p).await;
    }
}

async fn http_takes_only_true_or_false() {
    let st = token_on();
    let tok = token("alice");
    let ok = deploy(&st, &tok, &format!("verb={}:okb&kind=function&http=true", uniq("t3"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    for bad in ["yes", "1", "TRUE", "", "maybe"] {
        let route = format!("{}:b", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=function&http={bad}"), "http").await;
    }
}

async fn at_most_sixteen_names_inside_the_ceiling() {
    let st = token_on();
    let tok = token("alice");
    let all = big_ceiling();
    let route = format!("{}:sixteen", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&request_headers={}", all[..16].join(",")))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "sixteen names fit: {}", r.text);
    let route = format!("{}:seventeen", uniq("t3"));
    assert_refused(
        &st,
        &tok,
        &route,
        &format!("kind=function&http=true&request_headers={}", all.join(",")),
        "request_headers",
    )
    .await;
}

async fn a_name_outside_the_ceiling_or_on_the_deny_is_refused_in_the_same_words() {
    let st = token_on();
    let tok = token("alice");
    let mut details = Vec::new();
    for name in ["x-unlisted", "Authorization", "cookie", "connection", "x-forwarded-access-token"] {
        let route = format!("{}:c", uniq("t3"));
        let r = assert_refused(
            &st,
            &tok,
            &route,
            &format!("kind=function&http=true&request_headers=x-a,{name}"),
            "request_headers",
        )
        .await;
        let d = r.json["detail"].as_str().unwrap_or("").to_string();
        assert!(d.contains(NOT_ALLOWED), "{name}: the shared detail: {d}");
        assert!(!d.to_ascii_lowercase().contains("deny"), "{name}: the refusal does not say which list held it: {d}");
        details.push((name, d));
    }
    // A deny name and an unlisted name read alike, so the refusal does not map the deny.
    let strip = |d: &str, n: &str| d.replace(n, "<n>");
    let base = strip(&details[0].1, details[0].0);
    for (n, d) in &details[1..] {
        assert_eq!(strip(d, n), base, "{n}: the same words as an unlisted name");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_other_parameters_true_sixteen_cases() {
    crate::tests::test_support::run_async_cases!(
        the_other_parameters_without_http_true_are_refused,
        http_takes_only_true_or_false,
        at_most_sixteen_names_inside_the_ceiling,
        a_name_outside_the_ceiling_or_on_the_deny_is_refused_in_the_same_words,
    );
}

async fn a_name_outside_a_narrow_ceiling_is_refused() {
    let st = http_state(Some(HttpVerbsConfig::for_test(&["x-a"], &[], false)));
    let ok =
        deploy(&st, &token("alice"), &format!("verb={}:in&kind=function&http=true&request_headers=x-a", uniq("t3")))
            .await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    let route = format!("{}:low", uniq("t3"));
    assert_refused(&st, &token("alice"), &route, "kind=function&http=true&request_headers=x-b", "request_headers")
        .await;
}

async fn http_produces_refuses_server_only_types_and_control_characters() {
    let st = token_on();
    let tok = token("alice");
    for bad in [
        "application/problem+json",
        "application/problem+xml",
        "text/event-stream",
        "Application/Problem+JSON",
        "text/csv,text/event-stream",
        "text/c%0Asv",
        "text/csv%00",
        "csv",
        "",
    ] {
        let route = format!("{}:p", uniq("t3"));
        let q = format!("kind=function&http=true&http_produces={bad}");
        // The empty value is a list with one empty member, not an absent list.
        assert_refused(&st, &tok, &route, &q, "http_produces").await;
    }
    let route = format!("{}:okp", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&http_produces=text/csv,application/xml"))
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "ordinary types are accepted: {}", r.text);
}

async fn redirects_takes_none_same_origin_or_listed_origins() {
    let st = token_on();
    let tok = token("alice");
    for (v, want) in [
        ("none", Redirects::None),
        ("same-origin", Redirects::SameOrigin),
        ("listed-origins", Redirects::ListedOrigins),
    ] {
        let route = format!("{}:r", uniq("t3"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&redirects={v}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{v}: {}", r.text);
        assert_eq!(record(&st, &route).expect("record").http.expect("declared").redirects, want, "{v}");
    }
    for bad in ["any", "Same-Origin", "same_origin", "", "*"] {
        let route = format!("{}:rb", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=function&http=true&redirects={bad}"), "redirects").await;
    }
}

async fn an_accessor_verb_may_not_redirect() {
    let st = token_on();
    let tok = token("alice");
    for (name, kind) in
        [("get", "function"), ("list", "function"), ("update", "action"), ("create", "action"), ("delete", "action")]
    {
        let base = uniq("t3");
        let route = format!("{base}/%7Bid%7D:{name}");
        // The control: the same accessor deploys with no HTTP declaration.
        let ok = deploy(&st, &tok, &format!("verb={route}&kind={kind}")).await;
        assert_eq!(ok.status, StatusCode::CREATED, "control {name}: {}", ok.text);
        for grant in ["same-origin", "listed-origins"] {
            let route = format!("{}/%7Bid%7D:{name}", uniq("t3"));
            assert_refused(&st, &tok, &route, &format!("kind={kind}&http=true&redirects={grant}"), "redirects").await;
        }
        // `none` and an ordinary name with a grant are not refused for this reason.
        let route = format!("{}/%7Bid%7D:{name}", uniq("t3"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind={kind}&http=true&redirects=none")).await;
        assert_eq!(r.status, StatusCode::CREATED, "{name} with redirects=none: {}", r.text);
    }
    let route = format!("{}:notaccessor", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&redirects=same-origin")).await;
    assert_eq!(r.status, StatusCode::CREATED, "a non-accessor name may redirect: {}", r.text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_outside_refuses_none_verb_cases() {
    crate::tests::test_support::run_async_cases!(
        a_name_outside_a_narrow_ceiling_is_refused,
        http_produces_refuses_server_only_types_and_control_characters,
        redirects_takes_none_same_origin_or_listed_origins,
        an_accessor_verb_may_not_redirect,
    );
}

async fn an_http_verb_may_not_declare_a_call_to_an_action_or_a_pattern() {
    let st = token_on();
    let tok = token("alice");
    let ns = uniq("cg");
    for (n, kind) in [("act", "action"), ("fun", "function")] {
        let r = deploy(&st, &tok, &format!("verb={ns}:{n}&kind={kind}")).await;
        assert_eq!(r.status, StatusCode::CREATED, "setup {n}: {}", r.text);
    }
    // The control: the same action-to-action graph is fine for a verb that is not an HTTP one.
    let r = deploy(&st, &tok, &format!("verb={ns}:plain&kind=action&calls={ns}:act")).await;
    assert_eq!(r.status, StatusCode::CREATED, "control: {}", r.text);

    for calls in [format!("{ns}:act"), format!("{ns}:fun,{ns}:act"), "*:accept".to_string()] {
        let route = format!("{ns}:h");
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&http=true&calls={calls}")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "calls={calls}: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-call-graph", "calls={calls}: {}", r.text);
        assert!(!has_meta(&st, &tok, &route).await, "calls={calls}: nothing was deployed");
    }
    // Functions compose.
    let r = deploy(&st, &tok, &format!("verb={ns}:hf&kind=function&http=true&calls={ns}:fun")).await;
    assert_eq!(r.status, StatusCode::CREATED, "an HTTP verb may call a function: {}", r.text);
}

// ---- the record ---------------------------------------------------------------------------

fn a_record_without_http_loads_as_none_and_none_is_not_written() {
    let old = serde_json::json!({
        "route": "r:v", "kind": "action", "sha256": "deadbeef",
        "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
    });
    let rec: DeploymentRecord = serde_json::from_value(old).expect("an old record loads");
    assert!(rec.http.is_none());
    let back = serde_json::to_value(&rec).expect("serializes");
    assert!(back.get("http").is_none(), "an unset declaration leaves the stored shape unchanged: {back}");
}

async fn the_record_round_trips_on_every_backend() {
    for be in backends() {
        let route = format!("{}:rt", uniq("t3rt"));
        // PostgreSQL refuses a record whose component blob is not stored.
        let blob = b"t3 record round trip".as_slice();
        let sha = crate::store::sha256_hex(blob);
        be.store.put_blob(&sha, blob).expect("blob");
        let mut plain: DeploymentRecord = serde_json::from_value(serde_json::json!({
            "route": route, "kind": "function", "sha256": sha,
            "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1
        }))
        .expect("old shape");
        be.store.put_deployment(&plain).expect("put");
        let got = be.store.deployments().expect("list").into_iter().find(|r| r.route == route).expect("stored");
        assert!(got.http.is_none(), "[{}] an old record has no declaration", be.name);

        plain.http = Some(HttpDecl {
            request_headers: vec!["x-a".into(), "x-b".into()],
            produces: vec!["text/csv".into()],
            redirects: Redirects::ListedOrigins,
            ..Default::default()
        });
        be.store.put_deployment(&plain).expect("put");
        let got = be.store.deployments().expect("list").into_iter().find(|r| r.route == route).expect("stored");
        assert_eq!(got.http, plain.http, "[{}] the declaration survives the store", be.name);

        plain.allowed_calls = vec!["rt:a".into(), "rt:b".into()];
        plain.action_calls = vec!["rt:b".into()];
        be.store.put_deployment(&plain).expect("put");
        let got = be.store.deployments().expect("list").into_iter().find(|r| r.route == route).expect("stored");
        assert_eq!(got.action_calls, plain.action_calls, "[{}] the recorded action edges survive the store", be.name);
    }
}

// ---- replacement ---------------------------------------------------------------------------

async fn http_deploy(st: &Arc<AppState>, tok: &str, route: &str) {
    let q = format!(
        "verb={route}&kind=function&http=true&request_headers=x-a&http_produces=text/csv&redirects=same-origin"
    );
    let r = deploy(st, tok, &q).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
}

fn other_code() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component("(core module)")
}

async fn replacing_the_code_keeps_the_declaration() {
    for be in backends() {
        let st = state_on(be.store.clone(), http_ceiling(&["x-a"], &[]));
        let tok = token("alice");
        let route = format!("{}:keep", uniq("t3"));
        http_deploy(&st, &tok, &route).await;
        let before = record(&st, &route).expect("record");
        assert!(before.http.is_some(), "[{}] setup declared it", be.name);

        let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", other_code()).await;
        assert!(r.status.is_success(), "[{}] replace: {} {}", be.name, r.status, r.text);
        let after = record(&st, &route).expect("record");
        assert_ne!(after.sha256, before.sha256, "[{}] the code was replaced", be.name);
        assert_eq!(after.http, before.http, "[{}] PUT :code keeps the declaration", be.name);
    }
}

async fn a_rollback_keeps_the_declaration() {
    let st = token_on();
    let tok = token("alice");
    let route = format!("{}:rb", uniq("t3"));
    let q = format!("verb={route}&kind=function&http=true&request_headers=x-a");
    let r = deploy(&st, &tok, &q).await;
    assert_eq!(r.status, StatusCode::CREATED, "setup: {}", r.text);
    let first = record(&st, &route).expect("record");
    let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", other_code()).await;
    assert!(r.status.is_success(), "replace: {}", r.text);

    let hist = send(&st, "GET", &format!("/act/{route}/history"), &tok, "application/json", Vec::new()).await;
    let sha = hist.json["history"][0]["sha256"].as_str().unwrap_or_default().to_string();
    assert_eq!(sha, first.sha256, "the history holds the first code: {}", hist.text);
    let body = serde_json::json!({ "sha256": sha }).to_string();
    let r = send(&st, "POST", &format!("/act/{route}/rollback"), &tok, "application/json", body.into_bytes()).await;
    assert!(r.status.is_success(), "rollback: {} {}", r.status, r.text);
    let after = record(&st, &route).expect("record");
    assert_eq!(after.sha256, first.sha256, "rolled back");
    assert_eq!(after.http, first.http, "a rollback keeps the declaration");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_http_verb_round_code_keeps_cases() {
    crate::tests::test_support::run_async_cases!(
        an_http_verb_may_not_declare_a_call_to_an_action_or_a_pattern,
        the_record_round_trips_on_every_backend,
        replacing_the_code_keeps_the_declaration,
        a_rollback_keeps_the_declaration,
    );
}

async fn a_profile_deployment_declares_http_again() {
    let st = token_on();
    let tok = token("alice");
    let route = format!("{}:redeclare", uniq("t3"));
    http_deploy(&st, &tok, &route).await;
    assert!(record(&st, &route).expect("record").http.is_some());

    // The same route through the profile with no HTTP parameters is no longer an HTTP verb.
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function")).await;
    assert!(r.status.is_success(), "redeploy: {} {}", r.status, r.text);
    assert!(record(&st, &route).expect("record").http.is_none(), "a profile deployment re-declares, and declared none");

    // And a re-declaration replaces the whole declaration, not part of it.
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&request_headers=x-b")).await;
    assert!(r.status.is_success(), "redeploy: {} {}", r.status, r.text);
    let http = record(&st, &route).expect("record").http.expect("declared");
    assert_eq!(http.request_headers, ["x-b"]);
    assert!(http.produces.is_empty(), "the earlier http_produces did not carry over");
    assert_eq!(http.redirects, Redirects::None, "the earlier redirects did not carry over");
}

// ---- review fixes: the identity-header deny, defaults, bounds ------------------------------

/// The default ceiling when a configured identity header equals one of its members: the member
/// leaves the ceiling (the operator never wrote it), while a ceiling entry the operator writes
/// for that name still refuses boot.
fn a_configured_identity_header_equal_to_a_default_name_leaves_the_ceiling() {
    let trusted =
        vec![IdentityHeader { name: "Accept-Language".to_string(), source: "RESTACT_TRUSTED_IDENTITY_HEADER" }];
    let c = cfg(&EnvValues { identity: trusted.clone(), ..on() });
    assert!(!c.ceiling.iter().any(|n| n == "accept-language"), "now an identity field: {:?}", c.ceiling);
    assert!(!c.allows_header("accept-language"));
    assert!(c.allows_header("accept"), "the other defaults stay");
    assert!(c.allows_header("content-type"));
    let e = config_from_values(&EnvValues { identity: trusted, request_headers: Some("accept-language"), ..on() })
        .expect_err("a ceiling entry that names an identity header refuses boot");
    assert!(e.contains(ENV_REQUEST_HEADERS), "{e}");
}

/// Run `f` with exactly these variables set among the four HTTP-verb ones, then
/// restore what was there.
fn with_env<T>(set: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
    let _g = crate::tests::test_support::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let keys = [ENV_HANDLERS, ENV_WEBHOOK, ENV_REQUEST_HEADERS, ENV_REDIRECT_ORIGINS];
    let saved: Vec<(&str, Option<String>)> = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    for k in &keys {
        std::env::remove_var(k);
    }
    for (k, v) in set {
        std::env::set_var(k, v);
    }
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    for (k, v) in saved {
        match v {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
    out.unwrap_or_else(|e| std::panic::resume_unwind(e))
}

/// One resolved authentication configuration per header the auth layer reads: each of the four
/// trusted-header fields and the OIDC token header. The helper takes the resolved types, so the
/// deny follows whatever authentication resolves rather than a list of variable names.
fn auth_cells() -> Vec<(&'static str, crate::auth::TrustedHeaders, Option<crate::oidc::OidcConfig>)> {
    use crate::auth::TrustedHeaders;
    let h = || Some("X-From-Auth".to_string());
    let oidc = |header: &str| crate::oidc::OidcConfig {
        issuer: "https://issuer.test/".into(),
        jwks_url: "https://issuer.test/unused".into(),
        audience: "restact-test".into(),
        header: header.to_ascii_lowercase(),
        subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
        ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
        roles_claim: None,
        groups_claim: None,
    };
    vec![
        ("subject_header", TrustedHeaders { subject_header: h(), ..Default::default() }, None),
        ("roles_header", TrustedHeaders { roles_header: h(), ..Default::default() }, None),
        ("scopes_header", TrustedHeaders { scopes_header: h(), ..Default::default() }, None),
        ("groups_header", TrustedHeaders { groups_header: h(), ..Default::default() }, None),
        ("oidc header", TrustedHeaders::default(), Some(oidc("X-From-Auth"))),
    ]
}

/// The names the auth layer reads identity from come out of the resolved configuration, and from
/// nowhere else: nothing configured gives none, and a name appears once.
fn the_identity_headers_come_from_the_resolved_auth_configuration() {
    use crate::http_verb::identity_headers;
    assert!(identity_headers(&crate::auth::TrustedHeaders::default(), None).is_empty(), "no auth, no names");
    for (cell, trusted, oidc) in auth_cells() {
        let ids = identity_headers(&trusted, oidc.as_ref());
        let got: Vec<String> = ids.iter().map(|n| n.name.to_ascii_lowercase()).collect();
        assert_eq!(got, ["x-from-auth"], "{cell}");
        let want = match cell {
            "subject_header" => "RESTACT_TRUSTED_IDENTITY_HEADER",
            "roles_header" => "RESTACT_TRUSTED_ROLES_HEADER",
            "scopes_header" => "RESTACT_TRUSTED_SCOPES_HEADER",
            "groups_header" => "RESTACT_TRUSTED_GROUPS_HEADER",
            _ => "RESTACT_OIDC_JWT_HEADER",
        };
        assert_eq!(ids[0].source, want, "{cell}: the variable that names it");
    }
    let all = crate::auth::TrustedHeaders {
        subject_header: Some("X-S".into()),
        roles_header: Some("X-R".into()),
        scopes_header: Some("X-C".into()),
        groups_header: Some("X-G".into()),
    };
    let oidc = auth_cells().pop().and_then(|c| c.2);
    let mut got: Vec<String> =
        identity_headers(&all, oidc.as_ref()).iter().map(|n| n.name.to_ascii_lowercase()).collect();
    got.sort();
    assert_eq!(got, ["x-c", "x-from-auth", "x-g", "x-r", "x-s"]);
}

#[test]
fn a_record_without_identity_headers_cases() {
    crate::tests::test_support::run_cases!(
        a_record_without_http_loads_as_none_and_none_is_not_written,
        a_configured_identity_header_equal_to_a_default_name_leaves_the_ceiling,
        the_identity_headers_come_from_the_resolved_auth_configuration,
    );
}

/// Each header the auth layer reads reaches the deny: a ceiling naming it refuses boot, and a
/// configuration without that entry denies it to deployments.
fn every_resolved_identity_header_reaches_the_fixed_deny_at_boot() {
    use crate::http_verb::identity_headers;
    let name = "x-from-auth";
    // The control: the same ceiling is fine while no auth configuration names the header.
    let ok = config_from_values(&EnvValues { request_headers: Some(name), ..on() });
    assert!(ok.expect("parses").is_some(), "control");
    for (cell, trusted, oidc) in auth_cells() {
        let ids = identity_headers(&trusted, oidc.as_ref());
        let e = config_from_values(&EnvValues { request_headers: Some(name), identity: ids.clone(), ..on() })
            .expect_err(&format!("{cell} names the header, so a ceiling holding it must refuse boot"));
        assert!(e.contains(ENV_REQUEST_HEADERS), "{cell}: {e}");
        let c = cfg(&EnvValues { identity: ids, ..on() });
        assert!(c.deny.contains(name), "{cell}: the deny holds the configured header: {:?}", c.deny);
        assert!(!c.allows_header(name), "{cell}: no deployment may declare it");
    }
}

fn the_switches_and_lists_are_read_from_their_own_variables() {
    let c = with_env(
        &[
            (ENV_HANDLERS, "1"),
            (ENV_WEBHOOK, "1"),
            (ENV_REQUEST_HEADERS, "x-one"),
            (ENV_REDIRECT_ORIGINS, "https://r.example"),
        ],
        || crate::http_verb::config_from_env(true, Vec::new()),
    )
    .expect("parses")
    .expect("on");
    assert!(c.ceiling.iter().any(|n| n == "x-one"));
    assert_eq!(c.redirect_origins, ["https://r.example"]);
    assert!(c.webhooks.is_some());
    assert_eq!(ENV_HANDLERS, "RESTACT_VERB_HTTP_HANDLERS");
    assert_eq!(ENV_WEBHOOK, "RESTACT_WEBHOOK_VERIFICATION");
    assert_eq!(ENV_REQUEST_HEADERS, "RESTACT_VERB_HTTP_REQUEST_HEADERS");
    assert_eq!(ENV_REDIRECT_ORIGINS, "RESTACT_VERB_HTTP_REDIRECT_ORIGINS");
    assert!(
        with_env(&[], || crate::http_verb::config_from_env(true, Vec::new())).expect("parses").is_some(),
        "unset is on"
    );
    assert!(with_env(&[(ENV_HANDLERS, "0")], || crate::http_verb::config_from_env(true, Vec::new()))
        .expect("parses")
        .is_none());
}

/// A deployment may not declare the header the OIDC token travels in, said in the shared words.
async fn a_declared_oidc_token_header_is_refused_like_an_unlisted_name() {
    let (_, trusted, oidc) = auth_cells().pop().expect("the oidc cell");
    let ids = crate::http_verb::identity_headers(&trusted, oidc.as_ref());
    let cfg = config_from_values(&EnvValues { request_headers: Some("x-a"), identity: ids, ..on() })
        .expect("parses")
        .expect("on");
    let st = http_state(Some(cfg));
    let tok = token("alice");
    let ok = deploy(&st, &tok, &format!("verb={}:okh&kind=function&http=true&request_headers=x-a", uniq("t3"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    let route = format!("{}:oidc", uniq("t3"));
    let r = assert_refused(&st, &tok, &route, "kind=function&http=true&request_headers=X-From-Auth", "request_headers")
        .await;
    assert!(r.json["detail"].as_str().unwrap_or("").contains(NOT_ALLOWED), "{}", r.text);
}

/// Every `UploadParams` field outside the token-gated names is a core parameter, so a gated name
/// cannot hide behind the all-tokens list.
fn every_ungated_upload_params_field_is_a_core_parameter() {
    let src = include_str!("../management.rs");
    let start = src.find("pub(crate) struct UploadParams {").expect("struct");
    let body = &src[start..];
    let body = &body[..body.find("\n}\n").expect("end")];
    let fields: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("    "))
        .filter(|l| !l.starts_with(' ') && !l.starts_with("//"))
        .filter_map(|l| l.split_once(':').map(|(n, _)| n.trim()))
        .collect();
    assert!(fields.len() >= 15, "parsed the struct: {fields:?}");
    for f in fields.iter().filter(|f| !HTTP_PARAMS.contains(f) && !WEBHOOK_PARAMS.contains(f)) {
        assert!(DEPLOY_PARAMS.contains(f), "`{f}` is missing from DEPLOY_PARAMS");
    }
}

#[test]
fn every_resolved_identity_lists_upload_cases() {
    crate::tests::test_support::run_cases!(
        every_resolved_identity_header_reaches_the_fixed_deny_at_boot,
        the_switches_and_lists_are_read_from_their_own_variables,
        every_ungated_upload_params_field_is_a_core_parameter,
    );
}

async fn an_http_verb_may_not_declare_a_server_only_produces_type() {
    let st = token_on();
    let tok = token("alice");
    // Encoded: a bare `+` in a query decodes to a space.
    for (i, bad) in [
        "application%2Fproblem%2Bjson",
        "application%2Fproblem%2Bxml",
        "text%2Fevent-stream",
        "Application%2FProblem%2BJSON",
        "text%2Fevent-stream%3B%20charset%3Dutf-8",
    ]
    .iter()
    .enumerate()
    {
        let route = format!("{}:sp{i}", uniq("t3"));
        let r = assert_refused(&st, &tok, &route, &format!("kind=function&http=true&produces={bad}"), "produces").await;
        assert!(!r.text.contains("http_produces"), "{bad}: names produces, not the http list: {}", r.text);
    }
    let route = format!("{}:okpr", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&produces=text%2Fcsv")).await;
    assert_eq!(r.status, StatusCode::CREATED, "an ordinary produces type deploys: {}", r.text);
}

async fn http_produces_is_bounded_like_the_other_declared_lists() {
    let st = token_on();
    let tok = token("alice");
    let list = |n: usize| (1..=n).map(|i| format!("text/t{i:02}")).collect::<Vec<_>>().join(",");
    let route = format!("{}:p16", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&http_produces={}", list(16))).await;
    assert_eq!(r.status, StatusCode::CREATED, "sixteen types fit: {}", r.text);
    let route = format!("{}:p17", uniq("t3"));
    assert_refused(&st, &tok, &route, &format!("kind=function&http=true&http_produces={}", list(17)), "http_produces")
        .await;

    // Each entry is bounded like `produces` (256 bytes).
    let entry = |n: usize| format!("text/{}", "a".repeat(n - 5));
    let route = format!("{}:e256", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=function&http=true&http_produces={}", entry(256))).await;
    assert_eq!(r.status, StatusCode::CREATED, "a 256-byte entry fits: {}", r.text);
    let route = format!("{}:e257", uniq("t3"));
    assert_refused(
        &st,
        &tok,
        &route,
        &format!("kind=function&http=true&http_produces={}", entry(257)),
        "http_produces",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_deployment_oidc_verb_bounded_cases() {
    crate::tests::test_support::run_async_cases!(
        a_profile_deployment_declares_http_again,
        a_declared_oidc_token_header_is_refused_like_an_unlisted_name,
        an_http_verb_may_not_declare_a_server_only_produces_type,
        http_produces_is_bounded_like_the_other_declared_lists,
    );
}

/// The stored declaration holds only values the response setter accepts as declared types, and
/// holds each once (`request_headers` de-duplicates the same way).
async fn http_produces_follows_the_setters_grammar_and_is_deduplicated() {
    let st = token_on();
    let tok = token("alice");
    for (i, bad) in [
        "text/csv;charset",
        "text/csv;",
        "text/csv;charset=",
        "text/c%09sv",
        "text/csv;charset=a%09b",
        "text/csv;=utf-8",
    ]
    .iter()
    .enumerate()
    {
        let decoded = bad.replace("%09", "\t");
        assert!(
            crate::http_verb::response::check_content_type(&decoded, &[decoded.as_str()]).is_err(),
            "{bad}: the setter refuses it, so a declaration must too"
        );
        let route = format!("{}:g{i}", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=function&http=true&http_produces={bad}"), "http_produces")
            .await;
    }
    let route = format!("{}:gok", uniq("t3"));
    let r = deploy(
        &st,
        &tok,
        &format!("verb={route}&kind=function&http=true&http_produces=text/csv;charset%3Dutf-8,text/xml,text/xml"),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    let http = record(&st, &route).expect("record").http.expect("declared");
    assert_eq!(http.produces, ["text/csv;charset=utf-8", "text/xml"], "parameters kept, duplicates once");
}

async fn an_accessor_set_verb_may_not_redirect() {
    let st = token_on();
    let tok = token("alice");
    let ok = deploy(&st, &tok, &format!("verb={}/%7Bid%7D:set&kind=action", uniq("t3"))).await;
    assert_eq!(ok.status, StatusCode::CREATED, "control: {}", ok.text);
    for grant in ["same-origin", "listed-origins"] {
        let route = format!("{}/%7Bid%7D:set", uniq("t3"));
        assert_refused(&st, &tok, &route, &format!("kind=action&http=true&redirects={grant}"), "redirects").await;
    }
    let route = format!("{}/%7Bid%7D:set", uniq("t3"));
    let r = deploy(&st, &tok, &format!("verb={route}&kind=action&http=true&redirects=none")).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
}

// ---- a policy write keeps the declaration -----------------------------------------------------

async fn rewrite_policy(st: &Arc<AppState>, tok: &str, route: &str) {
    let got = send(st, "GET", &format!("/act/{route}/policy"), tok, "application/json", Vec::new()).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text);
    let r =
        send(st, "PUT", &format!("/act/{route}/policy"), tok, "application/json", got.json.to_string().into_bytes())
            .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "policy write: {}", r.text);
}

async fn a_policy_write_keeps_the_declaration_of_a_wasm_verb() {
    for be in backends() {
        let st = state_on(be.store.clone(), http_ceiling(&["x-a"], &[]));
        let tok = token("alice");
        let route = format!("{}:pol", uniq("t3"));
        http_deploy(&st, &tok, &route).await;
        let before = record(&st, &route).expect("record").http.expect("declared");
        rewrite_policy(&st, &tok, &route).await;
        let after = record(&st, &route).expect("record");
        assert_eq!(after.http, Some(before), "[{}] PUT :policy keeps the declaration", be.name);
    }
}

async fn a_policy_write_keeps_the_declaration_of_a_script_verb() {
    let runner = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !runner.exists() {
        assert!(
            std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
            "RESTACT_REQUIRE_JS=1 but js-runner unavailable"
        );
        eprintln!("  (skip) js-runner unavailable");
        return;
    }
    for be in backends() {
        let st = crate::tests::grants_tests::state_on(be.store.clone());
        crate::bootstrap::bootstrap_js_runner(&st, runner.to_str().expect("utf8 path"));
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.http_verbs = http_ceiling(&["x-a"], &[]);
        let st = Arc::new(st);
        let tok = token("alice");
        let route = format!("{}:spol", uniq("t3"));
        let q = format!("verb={route}&lang=text/javascript&kind=function&http=true&request_headers=x-a&http_produces=text/csv&redirects=same-origin");
        let r = send(
            &st,
            "POST",
            &format!("/act/modules?{q}"),
            &tok,
            "text/javascript",
            b"function invoke(i){ return 'A'; }".to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup: {}", be.name, r.text);
        let before = record(&st, &route).expect("record").http.expect("declared");
        rewrite_policy(&st, &tok, &route).await;
        assert_eq!(
            record(&st, &route).expect("record").http,
            Some(before),
            "[{}] PUT :policy keeps a script verb's declaration",
            be.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn http_produces_follows_verb_write_keeps_cases() {
    crate::tests::test_support::run_async_cases!(
        http_produces_follows_the_setters_grammar_and_is_deduplicated,
        an_accessor_set_verb_may_not_redirect,
        a_policy_write_keeps_the_declaration_of_a_wasm_verb,
        a_policy_write_keeps_the_declaration_of_a_script_verb,
    );
}

// ---- a component that imports the HTTP interfaces never sits under a plain record ---------------

/// A state whose executor advertises `verb-http-handler`, so an HTTP import is granted rather than 403.
fn advertising(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = state_on(store, http_ceiling(&["x-a"], &[]));
    crate::discovery::refresh_advertised_features(&st);
    st
}

fn importing_response() -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component(r#"(import "rest-act:plugin/response@0.1.0" (instance))"#)
}

fn assert_refused_naming_http(r: &R, what: &str) {
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {}", r.text);
    assert_eq!(r.json["restact_code"], "invalid-input", "{what}: {}", r.text);
    assert!(r.json["detail"].as_str().unwrap_or("").contains("http"), "{what}: the detail names http: {}", r.text);
}

// The control is the same upload under `http=true`, so the refusal is the missing declaration.
async fn a_code_replacement_that_imports_response_without_http_is_refused() {
    for be in backends() {
        let st = advertising(be.store.clone());
        let tok = token("alice");
        let route = format!("{}:plainput", uniq("t3"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function")).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup: {}", be.name, r.text);
        let before = record(&st, &route).expect("record");
        assert!(before.http.is_none(), "[{}] setup is a plain record", be.name);

        let r = send(&st, "PUT", &format!("/act/{route}/code"), &tok, "application/wasm", importing_response()).await;
        assert_refused_naming_http(&r, &format!("[{}] PUT :code", be.name));
        let after = record(&st, &route).expect("record");
        assert_eq!(after.sha256, before.sha256, "[{}] the refused replacement changed nothing", be.name);

        let ctl = format!("{}:declared", uniq("t3"));
        let r = send(
            &st,
            "POST",
            &format!("/act/modules?verb={ctl}&kind=function&http=true"),
            &tok,
            "application/wasm",
            importing_response(),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "[{}] control: the same component deploys under http=true: {}",
            be.name,
            r.text
        );
    }
}

// A redeploy without `http` redeclares the record, so history still holds the HTTP component.
async fn a_rollback_to_http_code_under_a_plain_record_is_refused() {
    for be in backends() {
        let st = advertising(be.store.clone());
        let tok = token("alice");
        let route = format!("{}:plainrb", uniq("t3"));
        let r = send(
            &st,
            "POST",
            &format!("/act/modules?verb={route}&kind=function&http=true"),
            &tok,
            "application/wasm",
            importing_response(),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] v1: {}", be.name, r.text);
        let v1 = record(&st, &route).expect("record");
        assert!(v1.http.is_some(), "[{}] v1 is an HTTP verb", be.name);

        let r = deploy(&st, &tok, &format!("verb={route}&kind=function")).await;
        assert!(r.status.is_success(), "[{}] v2 redeclares without http: {} {}", be.name, r.status, r.text);
        let v2 = record(&st, &route).expect("record");
        assert!(v2.http.is_none(), "[{}] v2 is a plain record", be.name);
        assert_ne!(v2.sha256, v1.sha256, "[{}] v2 is other code", be.name);

        let hist = send(&st, "GET", &format!("/act/{route}/history"), &tok, "application/json", Vec::new()).await;
        assert!(
            hist.text.contains(&v1.sha256),
            "[{}] the history holds v1, so the rollback below is a real attempt: {}",
            be.name,
            hist.text
        );
        let body = serde_json::json!({ "sha256": v1.sha256 }).to_string();
        let r = send(&st, "POST", &format!("/act/{route}/rollback"), &tok, "application/json", body.into_bytes()).await;
        assert_refused_naming_http(&r, &format!("[{}] rollback", be.name));
        let after = record(&st, &route).expect("record");
        assert_eq!(after.sha256, v2.sha256, "[{}] the record is still v2", be.name);
        assert!(after.http.is_none(), "[{}] still plain", be.name);
    }
}

// ---- restact#279: only a function may answer with the presentation media type ----------------

/// The presentation media type, written as the deploy query carries it, in its plain form and in a form that differs
/// only in case and parameters: both name the type by type and subtype.
const UI_FORMS: [&str; 2] =
    ["application%2Fvnd.restact.ui%2Bjson", "Application%2FVnd.Restact.UI%2BJSON%3B%20charset%3Dutf-8"];

async fn an_action_declaring_the_ui_media_type_is_refused_naming_the_parameter() {
    for be in backends() {
        let st = token_on_store(be.store.clone());
        let tok = token("alice");
        for ui in UI_FORMS {
            let q = format!("kind=action&produces={ui}");
            assert_refused(&st, &tok, &format!("{}:a", uniq("t279")), &q, "produces").await;
            let q = format!("kind=action&http=true&http_produces=text/csv,{ui}");
            assert_refused(&st, &tok, &format!("{}:h", uniq("t279")), &q, "http_produces").await;
        }
        for q in [
            format!("kind=function&produces={}", UI_FORMS[1]),
            format!("kind=function&http=true&http_produces={}", UI_FORMS[0]),
            "kind=action&produces=application%2Fjson".to_string(),
        ] {
            let r = deploy(&st, &tok, &format!("verb={}:ok&{q}", uniq("t279"))).await;
            assert_eq!(r.status, StatusCode::CREATED, "{q}: {}", r.text);
        }
    }
}

async fn a_replacement_that_turns_a_view_into_an_action_is_refused() {
    for be in backends() {
        let st = token_on_store(be.store.clone());
        let tok = token("alice");
        let route = format!("{}:view", uniq("t279"));
        let r = deploy(&st, &tok, &format!("verb={route}&kind=function&produces={}", UI_FORMS[0])).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
        let r = deploy(&st, &tok, &format!("verb={route}&kind=action&produces={}", UI_FORMS[0])).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "{}", r.text);
        assert!(r.json["detail"].as_str().unwrap_or("").contains("produces"), "{}", r.text);
        let rec = record(&st, &route).expect("the function is still stored");
        assert_eq!(rec.kind.as_str(), "function", "the refused replacement changed nothing");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_code_replacement_http_declaring_turns_cases() {
    crate::tests::test_support::run_async_cases!(
        a_code_replacement_that_imports_response_without_http_is_refused,
        a_rollback_to_http_code_under_a_plain_record_is_refused,
        an_action_declaring_the_ui_media_type_is_refused_naming_the_parameter,
        a_replacement_that_turns_a_view_into_an_action_is_refused,
    );
}
