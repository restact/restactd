//! A credential that fails verification at `POST /mcp` is the HTTP refusal `/act` would give,
//! decided before the message is read (ADR-0212). Every cell drives the real router.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::oidc::{JwksError, JwksProvider, KeyStep, OidcConfig, OidcVerifier, StaticJwksProvider};
use crate::policy::{Policy, Subject};
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{mark_exchanged, rec, token, uniq, SECRET};
use crate::tests::sec_principal_tests::OidcKey;
use crate::wasm_exec::{NativeVerbSpec, VerbKind, WasmtimeExecutor};

/// A facet-enabled state over `store`, adjusted by `set`. `own:act` is alice's alone.
fn state_over(store: Arc<dyn Store>, jwt: bool, set: impl FnOnce(&mut AppState)) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let owned = Policy {
        owner: "alice".into(),
        read: vec![Subject::Public],
        execute: vec![Subject::Owner],
        write: vec![Subject::Owner],
    };
    exec.register_native_verb(
        "own:act",
        NativeVerbSpec::new(VerbKind::Action, owned),
        Arc::new(|_| Ok(b"{}".to_vec())),
    );
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), jwt.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = true;
    st.store = store;
    set(&mut st);
    Arc::new(st)
}

fn state(set: impl FnOnce(&mut AppState)) -> Arc<AppState> {
    state_over(Arc::new(MemStore::new()), true, set)
}

fn verifier(jwks: Arc<dyn JwksProvider>) -> Option<Arc<OidcVerifier>> {
    let cfg = OidcConfig {
        issuer: "https://issuer.test/".into(),
        jwks_url: "https://issuer.test/unused".into(),
        audience: "restact-test".into(),
        header: OidcConfig::default_header(),
        subject_claim: OidcConfig::default_subject_claim(),
        ttl_secs: 300,
        roles_claim: None,
        groups_claim: None,
    };
    Some(Arc::new(OidcVerifier::new(&cfg, jwks)))
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

async fn send(app: axum::Router, method: &str, bearer: Option<&str>, fields: &[(&str, &str)], body: String) -> Answer {
    let mut b = Request::builder()
        .method(method)
        .uri("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header("mcp-protocol-version", "2025-11-25");
    if !fields.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        b = b.header(header::HOST, "localhost");
    }
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in fields {
        b = b.header(*k, *v);
    }
    let resp = app.oneshot(b.body(Body::from(body)).unwrap()).await.expect("response");
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Answer { status: parts.status, headers: parts.headers, text, json }
}

fn router(st: &Arc<AppState>) -> axum::Router {
    crate::build_router(st.clone(), Vec::new())
}

fn message(method: &str, params: Value) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()
}

fn call(tool: &str, args: Value) -> String {
    message("tools/call", json!({"name": tool, "arguments": args}))
}

fn list_verbs() -> String {
    call("list_verbs", json!({}))
}

fn initialize() -> String {
    message(
        "initialize",
        json!({"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
    )
}

/// What is wrong with `a` as the HTTP refusal `(status, code)`; empty when nothing is.
fn refusal_faults(a: &Answer, status: StatusCode, code: &str) -> Vec<String> {
    let mut f = Vec::new();
    if a.status != status {
        f.push(format!("status {} want {status}: {}", a.status, a.text));
        return f;
    }
    let challenge = a.headers.get(header::WWW_AUTHENTICATE).and_then(|v| v.to_str().ok());
    if status == StatusCode::UNAUTHORIZED {
        if !challenge.is_some_and(|c| c.starts_with("Bearer")) {
            f.push(format!("WWW-Authenticate {challenge:?}"));
        }
    } else if challenge.is_some() {
        f.push(format!("a {status} carries WWW-Authenticate {challenge:?}"));
    }
    let ct = a.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    if ct != "application/problem+json" {
        f.push(format!("content type {ct:?}"));
    }
    if a.json.get("jsonrpc").is_some() || a.json["restact_code"] != code {
        f.push(format!("want a bare {code} problem: {}", a.text));
    }
    f
}

/// One refused `tools/call`.
async fn refused(out: &mut Vec<String>, what: &str, app: axum::Router, tok: &str, status: StatusCode) -> Answer {
    let code = match status {
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "internal",
    };
    let a = send(app, "POST", Some(tok), &[], list_verbs()).await;
    out.extend(refusal_faults(&a, status, code).into_iter().map(|f| format!("{what}: {f}")));
    a
}

/// The control of a cell: the same set-up admits a good credential.
async fn admitted(what: &str, app: axum::Router, tok: &str) {
    let a = send(app, "POST", Some(tok), &[], list_verbs()).await;
    assert_eq!((a.status, &a.json["result"]["isError"]), (StatusCode::OK, &json!(false)), "{what}: {}", a.text);
}

fn hs256(claims: Value) -> String {
    crate::auth::mint_hs256(&claims, SECRET)
}

fn now() -> u64 {
    crate::store::now_unix()
}

fn delegated(sub: &str, actor: &str, grant: &str) -> String {
    hs256(json!({"sub": sub, "aud": crate::auth::DELEGATED_AUD, "act": {"sub": actor}, "grant": grant,
        "iat": now(), "exp": now() + 600}))
}

const DENIED: StatusCode = StatusCode::UNAUTHORIZED;

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_with_a_failing_hs256_credential_is_the_http_401() {
    let mut out = Vec::new();
    let st = state(|s| s.jwt_max_ttl = Some(3600));
    admitted("control", router(&st), &hs256(json!({"sub": "alice", "exp": now() + 600}))).await;
    let exp = now() + 600;
    for (what, tok) in [
        ("malformed", "not.a.jwt".to_string()),
        (
            "wrong key",
            crate::auth::mint_hs256(&json!({"sub": "alice", "exp": exp}), b"another-key-of-some-length-000000"),
        ),
        ("expired", hs256(json!({"sub": "alice", "exp": now() - 600}))),
        ("no exp", hs256(json!({"sub": "alice"}))),
        ("exp past the cap", hs256(json!({"sub": "alice", "exp": now() + 90_000}))),
        ("sub-token without prefix", hs256(json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "exp": exp}))),
        ("subject anonymous", hs256(json!({"sub": "anonymous", "exp": exp}))),
        ("delegated, not recognised", delegated("alice", "bob", "g")),
    ] {
        let app = crate::build_router_assembled(st.clone(), Vec::new(), false);
        refused(&mut out, what, app, &tok, DENIED).await;
    }
    let no_key = state_over(Arc::new(MemStore::new()), false, |_| {});
    refused(&mut out, "no key configured", router(&no_key), &token("alice"), DENIED).await;
    assert!(out.is_empty(), "{}", out.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_with_a_failing_oidc_or_header_credential_is_the_http_401() {
    let mut out = Vec::new();
    let key = OidcKey::generate();
    let other = OidcKey::generate();
    let st = state_over(Arc::new(MemStore::new()), false, |s| {
        s.oidc = verifier(Arc::new(StaticJwksProvider::from_jwks_json(&key.jwks)));
    });
    admitted("oidc control", router(&st), &key.token("alice")).await;
    for (what, tok) in [
        ("bad signature", other.token("alice")),
        ("expired", key.token_with("alice", json!({"exp": now() - 600}))),
        ("wrong audience", key.token_with("alice", json!({"aud": "someone-else"}))),
        ("wrong issuer", key.token_with("alice", json!({"iss": "https://other.test/"}))),
        ("unknown kid", OidcKey::generate_with_kid("absent").token("alice")),
        ("delegated audience", key.token_with("alice", json!({"aud": ["restact-test", crate::auth::DELEGATED_AUD]}))),
        ("external subject with a colon", key.token("agent:ws")),
    ] {
        refused(&mut out, what, router(&st), &tok, DENIED).await;
    }

    let proxied = state(|s| {
        s.trusted_headers =
            crate::auth::TrustedHeaders { subject_header: Some("X-Forwarded-User".into()), ..Default::default() };
    });
    let fields = [("X-Forwarded-User", "proxy-user")];
    let ok = send(router(&proxied), "POST", Some(&token("alice")), &fields, list_verbs()).await;
    assert_eq!(ok.json["result"]["isError"], json!(false), "header control: {}", ok.text);
    let bad = delegated("alice", "bob", "g");
    let a = send(router(&proxied), "POST", Some(&bad), &fields, list_verbs()).await;
    out.extend(refusal_faults(&a, DENIED, "unauthorized").into_iter().map(|f| format!("header + delegated: {f}")));
    assert!(out.is_empty(), "{}", out.join("\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_under_a_grant_that_does_not_stand_is_the_http_401() {
    let mut out = Vec::new();
    let store: Arc<dyn Store> = Arc::new(MemStore::new());
    let st = state_over(store.clone(), true, |_| {});
    let app = || crate::grants::test_router(&st);
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let grant = |subject: &str, expired: bool| {
        let mut g = rec(subject, &bob);
        if expired {
            g.expires_at = now() - 1;
        }
        store.put_grant(&g).expect("grant");
        mark_exchanged(&store, &g.id);
        g.id
    };
    let live = grant(&alice, false);
    admitted("control", app(), &delegated(&alice, &bob, &live)).await;
    let no_claims = hs256(json!({"sub": alice, "aud": crate::auth::DELEGATED_AUD, "exp": now() + 600}));
    for (what, tok) in [
        ("no act or grant", no_claims),
        ("grant missing", delegated(&alice, &bob, "g-absent")),
        ("grant expired", delegated(&alice, &bob, &grant(&alice, true))),
        ("another actor", delegated(&alice, "mallory", &live)),
        ("another subject", delegated("mallory", &bob, &live)),
        ("grant of anonymous", delegated("anonymous", &bob, &grant("anonymous", false))),
    ] {
        refused(&mut out, what, app(), &tok, DENIED).await;
    }
    assert!(out.is_empty(), "{}", out.join("\n"));
}

/// A key source that is always busy, or that panics, as asked.
struct BadJwks {
    busy: bool,
    asked: Arc<AtomicUsize>,
}

impl JwksProvider for BadJwks {
    fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<jsonwebtoken::jwk::Jwk>, JwksError> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        panic!("injected key lookup panic");
    }
    fn begin(&self, _kid: &str, _now: u64) -> KeyStep {
        if self.busy {
            self.asked.fetch_add(1, Ordering::SeqCst);
            KeyStep::Busy
        } else {
            KeyStep::Blocking
        }
    }
}

/// A server that cannot decide says `503` or `500`, never that the credential is bad.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_the_server_cannot_authenticate_is_the_http_503_or_500() {
    let mut out = Vec::new();
    let key = OidcKey::generate();
    for (what, busy, status) in [
        ("keys busy", true, StatusCode::SERVICE_UNAVAILABLE),
        ("verification task failed", false, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let asked = Arc::new(AtomicUsize::new(0));
        let st = state_over(Arc::new(MemStore::new()), false, |s| {
            s.oidc = verifier(Arc::new(BadJwks { busy, asked: asked.clone() }));
        });
        let a = refused(&mut out, what, router(&st), &key.token("alice"), status).await;
        assert!(asked.load(Ordering::SeqCst) >= 1, "{what}: the key source was never asked");
        if busy && a.status == status && a.headers.get(header::RETRY_AFTER).map(|v| v.as_bytes()) != Some(b"1") {
            out.push(format!("{what}: Retry-After {:?}", a.headers.get(header::RETRY_AFTER)));
        }
    }
    for (what, panic, status) in [
        ("grant store error", false, StatusCode::SERVICE_UNAVAILABLE),
        ("grant read task failed", true, StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let store = FaultStore::new(Arc::new(MemStore::new()));
        let st = state_over(store.clone(), true, |_| {});
        store.fail_grant();
        if panic {
            store.panic_on_faults();
        }
        let tok = delegated("alice", "bob", "g");
        refused(&mut out, what, crate::grants::test_router(&st), &tok, status).await;
        assert!(store.injected() >= 1, "{what}: the grant read was never reached");
    }
    assert!(out.is_empty(), "{}", out.join("\n"));
}

/// Every `POST` is checked, whatever it carries. The MCP draft leaves this to the server, so only
/// this host is held to it.
#[tokio::test(flavor = "multi_thread")]
async fn every_post_with_a_failing_credential_is_the_http_401() {
    let st = state(|_| {});
    let mut out = Vec::new();
    for (what, body) in [
        ("initialize", initialize()),
        ("notifications/initialized", json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string()),
        ("ping", message("ping", json!({}))),
        ("tools/list", message("tools/list", json!({}))),
        ("unparseable body", "{nope".to_string()),
    ] {
        let a = send(router(&st), "POST", Some("not.a.jwt"), &[], body).await;
        out.extend(refusal_faults(&a, DENIED, "unauthorized").into_iter().map(|f| format!("{what}: {f}")));
    }
    assert!(out.is_empty(), "{}", out.join("\n"));
}

/// No credential and a sub-token both verify, and `GET`/`DELETE` say nothing about a caller.
#[tokio::test(flavor = "multi_thread")]
async fn what_verifies_or_is_not_a_post_is_not_refused_401() {
    let st = state(|_| {});
    let sub = hs256(json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "x/", "exp": now() + 600}));
    for (who, tok) in [("no credential", None), ("sub-token", Some(sub.as_str()))] {
        for (what, body) in [("initialize", initialize()), ("tools/list", message("tools/list", json!({})))] {
            let a = send(router(&st), "POST", tok, &[], body).await;
            assert_eq!(a.status, StatusCode::OK, "{who} {what}: {}", a.text);
        }
    }
    for method in ["GET", "DELETE"] {
        let a = send(router(&st), method, Some("not.a.jwt"), &[], String::new()).await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{method}: {}", a.text);
    }
}

/// The `Host` and `Origin` guards still answer first.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_and_origin_guards_answer_before_the_credential() {
    let st = state(|_| {});
    for (what, field) in [("Host", ("host", "evil.test")), ("Origin", ("origin", "http://evil.test"))] {
        let a = send(router(&st), "POST", Some("not.a.jwt"), &[field], list_verbs()).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{what}: {}", a.text);
    }
}

/// A failing credential is decided before the body is read or judged.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_credential_answers_before_the_body_and_the_write_scope() {
    let st = state(|_| {});
    let mut out = Vec::new();
    let big = "x".repeat(5 * 1024 * 1024);
    let length = big.len().to_string();
    let scope = crate::write_scope::FIELD;
    let in_function = call("call_function", json!({"route": "own:act"}));
    for (what, fields, body) in [
        ("over 4 MiB", vec![("content-length", length.as_str())], big.clone()),
        ("malformed write scope", vec![(scope, "/")], in_function),
        ("write scope on list_verbs", vec![(scope, "none")], list_verbs()),
        ("write scope on initialize", vec![(scope, "none")], initialize()),
    ] {
        let a = send(router(&st), "POST", Some("not.a.jwt"), &fields, body).await;
        out.extend(refusal_faults(&a, DENIED, "unauthorized").into_iter().map(|f| format!("{what}: {f}")));
        if a.headers.contains_key(scope) {
            out.push(format!("{what}: the response names a write scope the server never read"));
        }
    }
    assert!(out.is_empty(), "{}", out.join("\n"));
}

/// No decision or identity carries from one `POST` to the next, and each `POST` is authenticated
/// once, in a span beside the tool call's. One router stands for the client's connection: the
/// host closes a real HTTP/1.1 connection after a refusal that leaves the body unread.
async fn each_post_is_authenticated_once_and_on_its_own() {
    let st = state(|_| {});
    let app = router(&st);
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let act = || call("call_action", json!({"route": "own:act"}));
    let good = token("alice");
    let mut answers = Vec::new();
    for (seen, tok) in [Some(good.as_str()), Some("not.a.jwt"), None].into_iter().enumerate() {
        answers.push(send(app.clone(), "POST", tok, &[], act()).await);
        let auths = layer.spans_named(crate::telemetry::facade::SPAN_AUTH);
        assert_eq!(auths.len(), seen + 1, "one auth span per POST: {:?}", layer.spans());
        let servers = layer.spans_named("http.server");
        assert_eq!(
            auths[seen].parent,
            servers.last().map(|s| s.id),
            "the auth span is a child of its request's http.server: {:?}",
            layer.spans()
        );
    }
    let [good, bad, anon] = &answers[..] else { panic!("three answers") };
    assert_eq!(good.json["result"]["isError"], json!(false), "{}", good.text);
    assert_eq!(bad.status, DENIED, "{}", bad.text);
    assert_eq!(anon.status, StatusCode::OK, "{}", anon.text);
    assert_eq!(anon.json["result"]["isError"], json!(true), "{}", anon.text);
    assert_eq!(anon.json["result"]["structuredContent"]["status"], json!(401), "{}", anon.text);
}

#[test]
fn mcp_authentication_span_cases() {
    crate::tests::test_support::run_isolated_async_cases!(unpaused; each_post_is_authenticated_once_and_on_its_own);
}
