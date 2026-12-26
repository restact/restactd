//! Request header access for HTTP-shaped verbs (ADR-0161 D12, D13): a verb reads the request header
//! fields its record declares, trimmed and checked, and nothing else.
//!
//! The verb is `examples/http-probe` (its `header` op appends `request.header(name)`), registered as
//! `http_edge_tests` does; every cell drives the router the way a client does, on every store backend.
//! Deploy refuses a component that imports `request` until the handler token is advertised, so a record
//! that no deploy can produce (a stored `cookie`, a name the ceiling later dropped) is written straight
//! into the registry. The process-isolation leg is `scripts/http-verbs-test.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::http_probe::probe_bytes;
use axum::body::Body;
use axum::http::{header, HeaderValue, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::app_state::AppState;
use crate::http_verb::{EnvValues, HttpDecl, HttpVerbsConfig, IdentityHeader, Redirects};
use crate::tests::grants_tests::{backends, token, uniq, SECRET};

const SHA: &str = "http-request-test:probe";

struct Fix {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
}

/// The configuration the switch alone gives: the default ceiling, nothing from the environment.
fn switch_only() -> HttpVerbsConfig {
    let v = EnvValues { handlers: Some("on"), ..Default::default() };
    crate::http_verb::config_from_values(&v).expect("config").expect("the switch is on")
}

fn fix_with(store: Arc<dyn crate::store::Store>, cfg: HttpVerbsConfig) -> Fix {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let (component, _census) =
        crate::compile_cache::load_component(None, &exec.ctx.engine, &probe_bytes()).expect("the probe is a component");
    let ip = exec.ctx.linker.instantiate_pre(&component).expect("the host defines every import the probe uses");
    let pre: VerbPre =
        Arc::new(PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the probe implements the verb world"));
    exec.ctx.pre_cache.lock_safe().insert(SHA, pre, 0, &super::pre_cache::Key::Host);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.http_verbs = Some(cfg);
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    Fix { st, exec }
}

impl Fix {
    /// Register the probe as `route`, an HTTP verb of `kind` that declares `names` and may compose `calls`.
    /// The record is written as stored, so it need not pass the deploy checks.
    fn plant(&self, route: &str, kind: &str, names: &[&str], calls: &[&str]) {
        let (object, verb) = route.split_once(':').expect("object:verb");
        self.exec.ctx.registry.insert(
            object,
            verb,
            DeployedVerb {
                call_owners: Default::default(),
                declared: Default::default(),
                owner_authored: false,
                code_writer: crate::registry::CodeWriter::NotOwner,
                anonymous_code: false,
                sha256: SHA.to_string(),
                kind: if kind == "action" { VerbKind::Action } else { VerbKind::Function },
                limits: Limits::default(),
                imports: [
                    "rest-act:plugin/request@0.1.0",
                    "rest-act:plugin/response@0.1.0",
                    "rest-act:plugin/object@0.1.0",
                    "rest-act:plugin/compose@0.1.0",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
                allowed_calls: calls.iter().map(|s| s.to_string()).collect(),
                action_calls: Default::default(),
                policy: Policy::default_for("alice"),
                granted_compose: true,
                granted_data: true,
                granted_event: false,
                granted_llm: false,
                source_media_type: "application/wasm".into(),
                source_sha256: None,
                produces: None,
                description: None,
                requires: Vec::new(),
                http: Some(HttpDecl {
                    request_query: Vec::new(),
                    request_query_any: false,
                    request_headers: names.iter().map(|s| s.to_string()).collect(),
                    produces: vec!["text/plain".to_string()],
                    redirects: Redirects::None,
                    verify: None,
                }),
                schemas: Default::default(),
                data_properties: vec![],
                runs_as_owner: false,
                invoker_grant: false,
                invoker_via: Vec::new(),
                elevated: None,
                paused: false,
                code_fault: None,
                native: None,
            },
        );
    }
}

struct R {
    status: StatusCode,
    vary: String,
    text: String,
}

fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// POST (an action) or GET (a function, ops in `?input=`) with `headers` as raw values; a repeated name
/// is a repeated field line.
async fn call(f: &Fix, route: &str, method: &str, headers: &[(&str, &[u8])], ops: &[Value]) -> R {
    let script = serde_json::to_string(ops).unwrap();
    let (uri, body) = if method == "GET" {
        (format!("/act/{route}?input={}", enc(&script)), Body::empty())
    } else {
        (format!("/act/{route}"), Body::from(script))
    };
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")));
    for (k, v) in headers {
        b = b.header(*k, HeaderValue::from_bytes(v).expect("a header value the http crate carries"));
    }
    let resp =
        crate::build_router(f.st.clone(), Vec::new()).oneshot(b.body(body).expect("request")).await.expect("response");
    let status = resp.status();
    let vary = resp
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(", ")
        .to_ascii_lowercase();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    R { status, vary, text: String::from_utf8_lossy(&bytes).into_owned() }
}

/// The ops that answer `name=[<request.header(name)>]` as text.
fn peek(name: &str) -> Vec<Value> {
    vec![
        json!({"op": "set-content-type", "value": "text/plain"}),
        json!({"op": "body", "value": format!("{name}=[")}),
        json!({"op": "header", "name": name}),
        json!({"op": "body", "value": "]"}),
    ]
}

fn plain(r: &str) -> String {
    r.to_ascii_lowercase()
}

fn cfg_default() -> HttpVerbsConfig {
    switch_only()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declared_header_is_read_trimmed_and_an_absent_one_is_none() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:read", uniq("t15"));
        f.plant(&route, "action", &["x-github-event", "x-github-delivery"], &[]);
        let r = call(&f, &route, "POST", &[("x-github-event", b"  push \t")], &peek("x-github-event")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.text);
        assert_eq!(r.text, "x-github-event=[push]", "[{}] the value is trimmed", be.name);
        let r = call(&f, &route, "POST", &[], &peek("x-github-delivery")).await;
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{}] a declared name the request lacks is not an error: {}",
            be.name,
            r.text
        );
        assert_eq!(r.text, "x-github-delivery=[]", "[{}] absent reads none", be.name);
    }
}

/// With only the switch on, the default ceiling carries a webhook sender's fields: no variable is set.
#[tokio::test(flavor = "multi_thread")]
async fn with_only_the_switch_on_a_declared_stripe_signature_is_read() {
    for be in backends() {
        let f = fix_with(be.store.clone(), switch_only());
        let route = format!("{}/m:stripe", uniq("t15"));
        f.plant(&route, "action", &["stripe-signature"], &[]);
        let r = call(&f, &route, "POST", &[("stripe-signature", b"t=1,v1=abc")], &peek("stripe-signature")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.text);
        assert_eq!(r.text, "stripe-signature=[t=1,v1=abc]", "[{}]", be.name);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_undeclared_name_is_invalid_input_naming_request_headers_and_never_its_value() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:undeclared", uniq("t15"));
        f.plant(&route, "action", &["x-github-event"], &[]);
        let r = call(&f, &route, "POST", &[("accept", b"text/x-secret-accept")], &peek("accept")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] the probe reports the refusal in its body: {}", be.name, r.text);
        assert!(
            r.text.contains("ERR:invalid-input:") && r.text.contains("request_headers"),
            "[{}] {}",
            be.name,
            r.text
        );
        assert!(
            !r.text.contains("x-secret-accept"),
            "[{}] the request's value for an undeclared name never appears: {}",
            be.name,
            r.text
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn accept_and_accept_language_combine_across_lines_and_any_other_repeat_is_400() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:combine", uniq("t15"));
        f.plant(&route, "action", &["accept", "accept-language", "x-github-event"], &[]);
        let r =
            call(&f, &route, "POST", &[("accept", b"text/plain"), ("accept", b" text/x-t15 ")], &peek("accept")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.text);
        assert_eq!(
            r.text, "accept=[text/plain, text/x-t15]",
            "[{}] the lines join with a comma and a space, each trimmed",
            be.name
        );
        let r = call(
            &f,
            &route,
            "POST",
            &[("accept-language", b"en"), ("accept-language", b"fr;q=0.5")],
            &peek("accept-language"),
        )
        .await;
        assert_eq!(r.text, "accept-language=[en, fr;q=0.5]", "[{}]", be.name);
        let r = call(
            &f,
            &route,
            "POST",
            &[("x-github-event", b"push"), ("x-github-event", b"ping")],
            &peek("x-github-event"),
        )
        .await;
        assert_eq!(
            r.status,
            StatusCode::BAD_REQUEST,
            "[{}] a field on two lines is refused before the verb runs: {}",
            be.name,
            r.text
        );
        assert!(!r.text.contains("x-github-event=["), "[{}] the verb did not run: {}", be.name, r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_byte_outside_visible_ascii_in_a_declared_field_is_400_and_in_an_undeclared_one_is_ignored() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:bytes", uniq("t15"));
        f.plant(&route, "action", &["x-github-event"], &[]);
        let r = call(&f, &route, "POST", &[("x-github-event", b"pu\x80sh")], &peek("x-github-event")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] byte 0x80 in a declared field: {}", be.name, r.text);
        assert!(!r.text.contains("x-github-event=["), "[{}] the verb did not run: {}", be.name, r.text);
        // Control: the same byte in a field nobody declared is not read, so the request is served.
        let r =
            call(&f, &route, "POST", &[("x-other", b"a\x80b"), ("x-github-event", b"push")], &peek("x-github-event"))
                .await;
        assert_eq!(r.status, StatusCode::OK, "[{}] an undeclared field's bytes are ignored: {}", be.name, r.text);
        assert_eq!(r.text, "x-github-event=[push]", "[{}]", be.name);
    }
}

/// A record whose name the ceiling no longer holds (an operator dropped it across a restart) is 501.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_name_outside_the_ceiling_is_501_naming_the_field_and_the_variable() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:custom", uniq("t15"));
        f.plant(&route, "action", &["x-custom"], &[]);
        let r = call(&f, &route, "POST", &[("x-custom", b"v-secret")], &peek("x-custom")).await;
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] {}", be.name, r.text);
        assert!(
            r.text.contains("x-custom") && r.text.contains("RESTACT_VERB_HTTP_REQUEST_HEADERS"),
            "[{}] {}",
            be.name,
            r.text
        );
        assert!(
            !r.text.contains("v-secret") && !r.text.contains("x-custom=["),
            "[{}] the verb did not run: {}",
            be.name,
            r.text
        );
        // Control: the same name on the ceiling is read.
        let mut cfg = switch_only();
        std::sync::Arc::make_mut(&mut cfg.ceiling).push("x-custom".to_string());
        let f = fix_with(be.store.clone(), cfg);
        f.plant(&route, "action", &["x-custom"], &[]);
        let r = call(&f, &route, "POST", &[("x-custom", b"v-ok")], &peek("x-custom")).await;
        assert_eq!(r.text, "x-custom=[v-ok]", "[{}] control", be.name);
    }
}

/// A stored record naming a denied field (no deploy can produce one) is refused, and the refusal never
/// says which field: a deny name is not an oracle.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_cookie_is_501_and_the_detail_does_not_say_cookie() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:declared", uniq("t15"));
        f.plant(&route, "action", &["cookie"], &[]);
        let r = call(&f, &route, "POST", &[("cookie", b"session=s3cr3t")], &peek("cookie")).await;
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] {}", be.name, r.text);
        assert!(
            !plain(&r.text).contains("cookie"),
            "[{}] the detail does not name the denied field: {}",
            be.name,
            r.text
        );
        assert!(
            !r.text.contains("s3cr3t") && !r.text.contains("cookie=["),
            "[{}] the verb did not run: {}",
            be.name,
            r.text
        );
    }
}

/// The deny holds the OIDC token header, so a record naming it is refused and the verb never sees the token.
/// The server is configured here exactly as the boot resolves it for `RESTACT_OIDC_JWT_HEADER=X-Id-Token`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_oidc_token_header_is_501_and_the_verb_never_sees_the_token() {
    for be in backends() {
        let mut cfg = switch_only();
        cfg.deny = std::sync::Arc::new(crate::http_verb::fixed_deny(&[IdentityHeader {
            name: "X-Id-Token".into(),
            source: "RESTACT_OIDC_JWT_HEADER",
        }]));
        std::sync::Arc::make_mut(&mut cfg.ceiling).push("x-id-token".to_string());
        let f = fix_with(be.store.clone(), cfg);
        let route = format!("{}/m:idtoken", uniq("t15"));
        f.plant(&route, "action", &["x-id-token"], &[]);
        let r = call(&f, &route, "POST", &[("x-id-token", b"eyJ.tok.en")], &peek("x-id-token")).await;
        assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED, "[{}] {}", be.name, r.text);
        assert!(!plain(&r.text).contains("x-id-token") && !r.text.contains("eyJ"), "[{}] {}", be.name, r.text);
    }
}

/// Only the root frame of a route entry sees the request: a composed child that declares the same name reads
/// none, while the parent reads the value (the control).
#[tokio::test(flavor = "multi_thread")]
async fn a_composed_child_declaring_the_same_name_reads_none() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let u = uniq("t15");
        let (parent, child) = (format!("{u}/m:parent"), format!("{u}-c/m:child"));
        f.plant(&child, "function", &["x-github-event"], &[]);
        f.plant(&parent, "action", &["x-github-event"], &[&child]);
        let child_ops = serde_json::to_string(&[
            json!({"op": "body", "value": "child=["}),
            json!({"op": "header", "name": "x-github-event"}),
            json!({"op": "body", "value": "]"}),
        ])
        .unwrap();
        let ops = vec![
            json!({"op": "set-content-type", "value": "text/plain"}),
            json!({"op": "body", "value": "parent=["}),
            json!({"op": "header", "name": "x-github-event"}),
            json!({"op": "body", "value": "]"}),
            json!({"op": "compose", "route": child, "input": child_ops}),
        ];
        let r = call(&f, &parent, "POST", &[("x-github-event", b"push")], &ops).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.text);
        assert!(r.text.contains("parent=[push]"), "[{}] control: the root frame reads the value: {}", be.name, r.text);
        assert!(r.text.contains("child=[]"), "[{}] the child reads none: {}", be.name, r.text);
        assert!(!r.text.contains("child=[push]") && !r.text.contains("ERR:"), "[{}] {}", be.name, r.text);
    }
}

/// A function's response is keyed on the names it declares, besides what it varies on today.
#[tokio::test(flavor = "multi_thread")]
async fn a_functions_response_varies_on_its_declared_names() {
    for be in backends() {
        let f = fix_with(be.store.clone(), cfg_default());
        let route = format!("{}/m:fn", uniq("t15"));
        f.plant(&route, "function", &["x-github-event", "accept"], &[]);
        let r = call(&f, &route, "GET", &[("x-github-event", b"push")], &peek("x-github-event")).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] {}", be.name, r.text);
        assert!(
            r.vary.contains("x-github-event") && r.vary.contains("accept"),
            "[{}] Vary names the declared fields: {:?}",
            be.name,
            r.vary
        );
        assert!(r.vary.contains("authorization"), "[{}] and still the identity: {:?}", be.name, r.vary);
        assert_eq!(r.text, "x-github-event=[push]", "[{}] the function read it", be.name);
    }
}
