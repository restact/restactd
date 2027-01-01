//! ADR-0109 D8's `client:` subject reservation.
//! Written FIRST (TDD): every refusal test fails against the tree where no
//! authentication path refuses the prefix.
//!
//! The rule (ADR-0109 D8, "The actor id is random"): "On a server advertising this
//! token [`delegated-client-actors`], no ordinary credential whose subject begins with
//! `client:` authenticates (`401`). That keeps a principal from posing as a client
//! actor in `actor()` and provenance."
//!
//! **Every ordinary authentication path** is exercised, each through the STOCK router
//! (`crate::build_router`, whose recognition is `grants::delegation_live`, the same
//! predicate that advertises the token): the HS256 bearer, the path-scoped sub-token
//! (an HS256 bearer with `aud` = the sub-token audience), the trusted forwarded-identity
//! header, the OIDC-verified token, and the MCP facet (which runs the same chain).
//!
//! **Advertising follows liveness** (the ADR text implies it: the rule is "on a server
//! advertising this token", and the token is advertised exactly when delegation is
//! live): with `RESTACT_DELEGATION=off`, or with no JWT secret, the token is not
//! advertised and the prefix is an ordinary subject again.
//!
//! No test here needs the JS runner (no guest module runs), so they run under plain
//! `cargo test -p restactd` (the `host-tests` step) and under the postgres step's whole-lib run.
//! Every test name starts with `d8cs_`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{backends, token, uniq, Resp, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

/// A fixed ES256 key's JWKS and two tokens signed by it (issuer `https://issuer.test/`,
/// audience `restact-test`, `kid` `d8-ec-1`, valid 2001-09 to 2033-05): one for subject
/// `client:abc123`, one for `alice@example.com`. The private key was discarded.
const OIDC_JWKS: &str = r#"{"keys":[{"kty":"EC","x":"EktD446_7QpJxzFyL6boARR17m72dJ475N5a1RO97cU","y":"4tCreEilxe-ymcsJvWKFBhmkV5iBSlw1YAwyhdNl2Ao","crv":"P-256","kid":"d8-ec-1","alg":"ES256","use":"sig"}]}"#;
const OIDC_CLIENT_TOKEN: &str = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6ImQ4LWVjLTEifQ.eyJzdWIiOiJjbGllbnQ6YWJjMTIzIiwiaXNzIjoiaHR0cHM6Ly9pc3N1ZXIudGVzdC8iLCJhdWQiOiJyZXN0YWN0LXRlc3QiLCJleHAiOjIwMDAwMDAwMDAsIm5iZiI6MTAwMDAwMDAwMCwiaWF0IjoxMDAwMDAwMDAwfQ.xWJNjer2UleVekZiHnn8bqRHUCIXeor92ujZxgJJhJZblSDNpN0VYufqeu-riGvyX6iQ0HNMhHPpJZiaqmIlWw";
const OIDC_ALICE_TOKEN: &str = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6ImQ4LWVjLTEifQ.eyJzdWIiOiJhbGljZUBleGFtcGxlLmNvbSIsImlzcyI6Imh0dHBzOi8vaXNzdWVyLnRlc3QvIiwiYXVkIjoicmVzdGFjdC10ZXN0IiwiZXhwIjoyMDAwMDAwMDAwLCJuYmYiOjEwMDAwMDAwMDAsImlhdCI6MTAwMDAwMDAwMH0.RUw0dHR_D5Ong2rA2cOw4ux77-hzwde784cgsL7z71k4fPE6zjCPSZHiy9nL27IwR__4WFQVVh_cAOMCF2QkXA";

// ---- state ------------------------------------------------------------------

#[derive(Default)]
struct Cfg {
    /// `false` = `RESTACT_DELEGATION=off`.
    off: bool,
    /// `true` = no JWT secret configured.
    no_secret: bool,
    trusted: crate::auth::TrustedHeaders,
    oidc: bool,
    mcp: bool,
    /// `RESTACT_EXTERNAL_SUBJECT_ALLOW`, fed through the real parser. These tests pin the
    /// `client:` reservation, so the external-source legs relax the colon rule to keep it
    /// from refusing `client:abc123` first.
    external_allow: &'static str,
}

fn build(store: Arc<dyn Store>, cfg: Cfg) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let secret = (!cfg.no_secret).then(|| SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), secret, cfg.trusted);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.delegation_enabled = !cfg.off;
    st.mcp_enabled = cfg.mcp;
    st.subject_rules.allow = crate::auth::parse_external_allow(Some(cfg.external_allow)).expect("allow");
    if cfg.oidc {
        let c = crate::oidc::OidcConfig {
            issuer: "https://issuer.test/".into(),
            jwks_url: "https://issuer.test/unused".into(),
            audience: "restact-test".into(),
            header: crate::oidc::OidcConfig::default_header(),
            subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
            ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
            roles_claim: None,
            groups_claim: None,
        };
        let provider = Arc::new(crate::oidc::StaticJwksProvider::from_jwks_json(OIDC_JWKS));
        st.oidc = Some(Arc::new(crate::oidc::OidcVerifier::new(&c, provider)));
    }
    Arc::new(st)
}

fn trusted_x_user() -> crate::auth::TrustedHeaders {
    crate::auth::TrustedHeaders { subject_header: Some("X-Forwarded-User".into()), ..Default::default() }
}

// ---- requests ---------------------------------------------------------------

async fn req(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    body: Option<Value>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in hs {
        b = b.header(*k, *v);
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp =
        crate::build_router(st.clone(), Vec::new()).oneshot(b.body(body).expect("request")).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

fn client_sub_token(sub: &str) -> String {
    token(sub)
}

/// The probe from the review: the three requests a posing principal makes. Each must
/// be `401` (the refusal), and none may have any effect.
async fn assert_probe_refused(st: &Arc<AppState>, tok: Option<&str>, hs: &[(&str, &str)], what: &str) {
    let obj = uniq("probe");
    let g = req(st, "GET", "/act/tokens/grants", tok, hs, None).await;
    assert_eq!(g.status, StatusCode::UNAUTHORIZED, "{what}: GET /act/tokens/grants: {}", g.text);
    let p = req(st, "PUT", &format!("/act/{obj}"), tok, hs, Some(json!({"k": "v"}))).await;
    assert_eq!(p.status, StatusCode::UNAUTHORIZED, "{what}: PUT: {}", p.text);
    let f = req(st, "GET", &format!("/act/{obj}?meta=provenance"), tok, hs, None).await;
    assert_eq!(f.status, StatusCode::UNAUTHORIZED, "{what}: GET ?meta=provenance: {}", f.text);
}

/// The control: the same three requests as an ordinary subject all succeed, and the
/// provenance facet records that subject.
async fn assert_probe_served(st: &Arc<AppState>, tok: Option<&str>, hs: &[(&str, &str)], subject: &str, what: &str) {
    let obj = uniq("probe");
    let g = req(st, "GET", "/act/tokens/grants", tok, hs, None).await;
    assert_eq!(g.status, StatusCode::OK, "{what}: GET /act/tokens/grants: {}", g.text);
    let p = req(st, "PUT", &format!("/act/{obj}"), tok, hs, Some(json!({"k": "v"}))).await;
    assert_eq!(p.status, StatusCode::CREATED, "{what}: PUT: {}", p.text);
    let f = req(st, "GET", &format!("/act/{obj}?meta=provenance"), tok, hs, None).await;
    assert_eq!(f.status, StatusCode::OK, "{what}: provenance: {}", f.text);
    assert_eq!(f.json["created"]["subject"], json!(subject), "{what}: {}", f.text);
}

async fn advertises(st: &Arc<AppState>) -> bool {
    let d = req(st, "GET", "/.well-known/restact", None, &[], None).await;
    d.json["service"]["features"].as_array().expect("features").iter().any(|f| f == "delegated-client-actors")
}

// =========================================================================
// the reproduction (HS256), on every backend
// =========================================================================

/// The review's probe: an HS256 bearer with `sub: "client:abc123"` on a host advertising
/// `delegated-client-actors` got 200 / 204 / provenance `client:abc123`. Now every one
/// is `401`. Controls first: alice's bearer gets all three, so a red run names the
/// missing reservation and not a broken harness.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_hs256_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        assert!(advertises(&st).await, "[{n}] the host under test advertises delegated-client-actors");
        let alice = uniq("alice");
        assert_probe_served(&st, Some(&token(&alice)), &[], &alice, &format!("[{n}] control")).await;
        assert_probe_refused(&st, Some(&client_sub_token("client:abc123")), &[], &format!("[{n}] hs256")).await;
    }
}

/// A refused write has no effect: the object a `client:` bearer tried to PUT does not
/// exist afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_refused_write_creates_nothing() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let alice = token(&uniq("alice"));
        let obj = uniq("probe");
        let p = req(
            &st,
            "PUT",
            &format!("/act/{obj}"),
            Some(&client_sub_token("client:abc123")),
            &[],
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(p.status, StatusCode::UNAUTHORIZED, "[{n}] {}", p.text);
        let g = req(&st, "GET", &format!("/act/{obj}"), Some(&alice), &[], None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{n}] the refused write left an object: {}", g.text);
    }
}

/// D8's "reveals nothing": the refusal is the ordinary unauthenticated problem
/// (`401`, `application/problem+json`, code `unauthorized`), with the same members as
/// a forged-signature `401`, and a detail that does not say the prefix is reserved or
/// echo it.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_refusal_is_the_ordinary_unauthorized_problem() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let forged = format!("{}x", token("alice"));
        let ordinary = req(&st, "GET", "/act/tokens/grants", Some(&forged), &[], None).await;
        assert_eq!(ordinary.status, StatusCode::UNAUTHORIZED, "[{n}] control: {}", ordinary.text);
        let r = req(&st, "GET", "/act/tokens/grants", Some(&client_sub_token("client:abc123")), &[], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
        let ct = r.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(ct.starts_with("application/problem+json"), "[{n}] content-type {ct}");
        assert_eq!(r.json["restact_code"], json!("unauthorized"), "[{n}] {}", r.text);
        let keys = |v: &Value| v.as_object().map(|m| m.keys().cloned().collect::<std::collections::BTreeSet<_>>());
        assert_eq!(
            keys(&r.json),
            keys(&ordinary.json),
            "[{n}] the refusal has the ordinary problem's members: {}",
            r.text
        );
        let low = r.text.to_lowercase();
        for leak in ["reserved", "client:", "abc123", "prefix"] {
            assert!(!low.contains(leak), "[{n}] the refusal reveals {leak:?}: {}", r.text);
        }
    }
}

/// The reservation is the exact, case-sensitive prefix `client:`: the host only ever
/// emits that spelling, so other subjects are ordinary and stay served.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_only_the_exact_prefix_is_reserved() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        for sub in ["Client:abc", "xclient:abc", "client", "client-abc", "clients:abc"] {
            assert_probe_served(&st, Some(&token(sub)), &[], sub, &format!("[{n}] {sub}")).await;
        }
    }
}

/// The path-scoped sub-token path (an HS256 bearer whose `aud` is the sub-token
/// audience) is an ordinary credential too. The host never mints one for a `client:`
/// subject, but a signed one is refused all the same.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_sub_token_with_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let now = crate::store::now_unix();
        let mk = |sub: &str| {
            crate::auth::mint_hs256(
                &json!({"sub": sub, "aud": crate::auth::SUBTOKEN_AUD, "prefix": "d8cs/", "exp": now + 600}),
                SECRET,
            )
        };
        let ok = req(&st, "GET", "/act/d8cs/x", Some(&mk("alice")), &[], None).await;
        assert_ne!(
            ok.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] control: a sub-token for alice authenticates: {}",
            ok.text
        );
        let r = req(&st, "GET", "/act/d8cs/x", Some(&mk("client:abc123")), &[], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
    }
}

// =========================================================================
// the other authenticators
// =========================================================================

/// The trusted forwarded-identity header (ADR-0026): the proxy's value is taken at face
/// value, so it is an ordinary credential and the prefix is refused there too, also
/// with surrounding whitespace (the header value is trimmed).
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_trusted_header_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { trusted: trusted_x_user(), external_allow: "colon", ..Cfg::default() });
        assert_probe_served(&st, None, &[("X-Forwarded-User", "alice")], "alice", &format!("[{n}] control")).await;
        for v in ["client:abc123", "  client:abc123  "] {
            assert_probe_refused(&st, None, &[("X-Forwarded-User", v)], &format!("[{n}] header {v:?}")).await;
        }
    }
}

/// An OIDC-verified token (ADR-0026 Phase 2) whose subject claim begins `client:`.
/// The control is a token from the same key for another subject.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_oidc_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: true, external_allow: "colon", ..Cfg::default() });
        assert_probe_served(&st, Some(OIDC_ALICE_TOKEN), &[], "alice@example.com", &format!("[{n}] control")).await;
        assert_probe_refused(&st, Some(OIDC_CLIENT_TOKEN), &[], &format!("[{n}] oidc")).await;
    }
}

/// The remote MCP facet runs the same identity chain: a `client:` bearer gets the HTTP
/// `401` `unauthorized` problem, where alice's bearer gets a normal result.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_mcp_facet_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { mcp: true, ..Cfg::default() });
        let mcp = |tok: String| {
            let st = st.clone();
            async move {
                let r = Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25")
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::from(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_verbs", "arguments": {}}}).to_string()))
                    .unwrap();
                let resp = crate::build_router(st, Vec::new()).oneshot(r).await.expect("response");
                let (status, headers) = (resp.status(), resp.headers().clone());
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
                let text = String::from_utf8_lossy(&bytes).to_string();
                let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                (status, headers, text, json)
            }
        };
        let (_, _, t, c) = mcp(token("alice")).await;
        assert_eq!(c["result"]["isError"], json!(false), "[{n}] control: {t}");
        let (s, h, t, r) = mcp(token("client:abc123")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "[{n}] {t}");
        assert!(h.contains_key(header::WWW_AUTHENTICATE), "[{n}] {h:?}");
        assert_eq!(r["restact_code"], json!("unauthorized"), "[{n}] {t}");
    }
}

/// The exchange's `actor_token` is verified through the same chain, so a `client:`
/// bearer cannot be the proof of a principal actor either (it is the ordinary `401`
/// `invalid_grant`, not an exchange).
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_exchange_actor_token_with_client_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let alice = token(&uniq("alice"));
        let actor = "client:abc123";
        let g =
            req(&st, "POST", "/act/tokens/grants", Some(&alice), &[], Some(json!({"actor": actor, "read_only": true})))
                .await;
        // naming a `client:` principal actor stays accepted (it is
        // unusable, since its bearer is refused). Assert that, so the loop body can
        // never pass vacuously by skipping every iteration.
        assert_eq!(
            g.status,
            StatusCode::CREATED,
            "[{n}] a grant naming a client: principal actor is still created: {}",
            g.text
        );
        let gid = g.json["id"].as_str().unwrap_or_else(|| panic!("[{n}] the created grant has an id: {}", g.text));
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"),
                ("subject_token", gid),
                ("subject_token_type", "urn:restact:params:oauth:token-type:grant"),
                ("actor_token", &client_sub_token(actor)),
                ("actor_token_type", "urn:ietf:params:oauth:token-type:access_token"),
            ])
            .finish();
        let r = {
            let rq = Request::builder()
                .method("POST")
                .uri("/act/tokens/exchange")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap();
            let resp = crate::build_router(st.clone(), Vec::new()).oneshot(rq).await.expect("response");
            resp.status()
        };
        assert_eq!(r, StatusCode::UNAUTHORIZED, "[{n}] a client: bearer proved a principal actor");
    }
}

// =========================================================================
// the refusal is no oracle (m-2) and fails closed outside the router (m-7)
// =========================================================================

/// m-2: on every path that has a forged or invalid-credential `401`, the D8 refusal is
/// byte-identical to it, so the `detail` is no oracle for the reservation. On the
/// trusted-header path, where no bearer is sent, no `401` says "bearer".
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_refusal_body_is_byte_identical_to_the_forged_credential_401() {
    for b in backends() {
        let n = b.name;
        // HS256: a forged signature (alice's claims signed with another secret).
        let st = build(b.store.clone(), Cfg::default());
        let now = crate::store::now_unix();
        let forged = crate::auth::mint_hs256(
            &json!({"sub": "alice", "exp": now + 600}),
            b"not-the-host-secret-0123456789abcdef",
        );
        let ordinary = req(&st, "GET", "/act/tokens/grants", Some(&forged), &[], None).await;
        assert_eq!(ordinary.status, StatusCode::UNAUTHORIZED, "[{n}] control: {}", ordinary.text);
        assert!(
            ordinary.text.contains("signature mismatch"),
            "[{n}] control is a forged-signature 401: {}",
            ordinary.text
        );
        let r = req(&st, "GET", "/act/tokens/grants", Some(&client_sub_token("client:abc123")), &[], None).await;
        assert_eq!(r.text, ordinary.text, "[{n}] hs256 refusal body differs from the forged-signature 401");

        // OIDC: a token whose signature was damaged.
        let st = build(b.store.clone(), Cfg { oidc: true, external_allow: "colon", ..Cfg::default() });
        let mut damaged = OIDC_ALICE_TOKEN.to_string();
        let last = damaged.pop().unwrap();
        damaged.push(if last == 'A' { 'B' } else { 'A' });
        let ordinary = req(&st, "GET", "/act/tokens/grants", Some(&damaged), &[], None).await;
        assert_eq!(ordinary.status, StatusCode::UNAUTHORIZED, "[{n}] oidc control: {}", ordinary.text);
        let r = req(&st, "GET", "/act/tokens/grants", Some(OIDC_CLIENT_TOKEN), &[], None).await;
        assert_eq!(r.text, ordinary.text, "[{n}] oidc refusal body differs from the invalid-token 401");

        // Trusted header: no bearer was sent, so no refusal may speak of one.
        let st = build(b.store.clone(), Cfg { trusted: trusted_x_user(), external_allow: "colon", ..Cfg::default() });
        let r = req(&st, "GET", "/act/tokens/grants", None, &[("X-Forwarded-User", "client:abc123")], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
        assert!(
            !r.text.to_lowercase().contains("bearer"),
            "[{n}] the trusted-header refusal mentions a bearer: {}",
            r.text
        );
    }
}

/// m-7: the reservation fails CLOSED when the task-local is absent (an authenticating
/// call on a task spawned outside the router layer), where recognising a delegated token
/// stays refusing. A `client:` bearer is refused outside any scope; inside a scope of a
/// host that does not recognise delegation it is an ordinary subject; alice is served in
/// both.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_reservation_fails_closed_outside_the_router_task_local() {
    use axum::http::HeaderMap;
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let hdr = |sub: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, format!("Bearer {}", token(sub)).parse().unwrap());
            h
        };
        assert!(
            crate::authenticate_request_inner(&st, &hdr("alice")).await.is_ok(),
            "[{n}] control: alice outside the scope"
        );
        let outside = crate::authenticate_request_inner(&st, &hdr("client:abc123")).await;
        assert_eq!(
            outside.err().map(|r| r.status()),
            Some(StatusCode::UNAUTHORIZED),
            "[{n}] a client: bearer authenticated outside the task-local"
        );
        let off =
            crate::with_delegation_recognised(false, crate::authenticate_request_inner(&st, &hdr("client:abc123")))
                .await;
        assert!(off.is_ok(), "[{n}] inside a non-recognising router the prefix is an ordinary subject");
        let on = crate::with_delegation_recognised(true, crate::authenticate_request_inner(&st, &hdr("client:abc123")))
            .await;
        assert!(on.is_err(), "[{n}] inside a recognising router it is refused");
    }
}

// =========================================================================
// advertising follows liveness
// =========================================================================

/// `RESTACT_DELEGATION=off`: the token is not advertised and the prefix is an ordinary
/// subject (the rule is "on a server advertising this token").
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_delegation_off_does_not_reserve_the_prefix() {
    for b in backends() {
        let n = b.name;
        let st = build(
            b.store.clone(),
            Cfg { off: true, trusted: trusted_x_user(), external_allow: "colon", ..Cfg::default() },
        );
        assert!(!advertises(&st).await, "[{n}] off hosts do not advertise delegated-client-actors");
        let obj = uniq("probe");
        let p = req(
            &st,
            "PUT",
            &format!("/act/{obj}"),
            Some(&client_sub_token("client:abc123")),
            &[],
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(p.status, StatusCode::CREATED, "[{n}] {}", p.text);
        let f = req(
            &st,
            "GET",
            &format!("/act/{obj}?meta=provenance"),
            Some(&client_sub_token("client:abc123")),
            &[],
            None,
        )
        .await;
        assert_eq!(f.json["created"]["subject"], json!("client:abc123"), "[{n}] {}", f.text);
        let h = req(
            &st,
            "PUT",
            &format!("/act/{}", uniq("probe")),
            None,
            &[("X-Forwarded-User", "client:abc123")],
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(h.status, StatusCode::CREATED, "[{n}] trusted header: {}", h.text);
    }
}

/// No JWT secret: delegation cannot sign, so it is not live and not advertised; a
/// trusted-header `client:` subject is an ordinary one there.
#[tokio::test(flavor = "multi_thread")]
async fn d8cs_without_a_signing_secret_does_not_reserve_the_prefix() {
    for b in backends() {
        let n = b.name;
        let st = build(
            b.store.clone(),
            Cfg { no_secret: true, trusted: trusted_x_user(), external_allow: "colon", ..Cfg::default() },
        );
        assert!(!advertises(&st).await, "[{n}] a host with no secret does not advertise delegated-client-actors");
        let h = req(
            &st,
            "PUT",
            &format!("/act/{}", uniq("probe")),
            None,
            &[("X-Forwarded-User", "client:abc123")],
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(h.status, StatusCode::CREATED, "[{n}] {}", h.text);
    }
}
