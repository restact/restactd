//! Security batch 1, cluster "principal": restact#285, #276, #275. Written FIRST
//! (TDD): the fix-pinning tests fail against the tree where the fix is absent; the
//! controls and regression guards (near-misses, fresh-birth, `client:` unchanged) pass both ways.
//!
//! * #285 -- the root-scope operator gate (`management::is_operator`) must refuse a
//!   DELEGATED request (ADR-0109 D7: host administration is not delegable). A write
//!   grant whose subject matches `RESTACT_ADMIN_RESET` must not deploy, replace,
//!   roll back, re-declare properties of, or delete a root-scope verb.
//! * #276 -- the subject `anonymous` is reserved: a credential carrying it is refused
//!   `401` on EVERY authentication path, unconditionally (not only while delegation is
//!   live, unlike `client:`), because an absent `$owner` resolves to "anonymous" and
//!   `Subject::Owner` would otherwise match it. Near-misses stay ordinary subjects.
//! * #275 -- `secret_mount_put` must not record an owner on an existing ownerless
//!   (legacy) mount slot (ADR-0111 D1: "No write records an owner on an existing
//!   ownerless object").
//!
//! The `sp285_` tests need the JS runner (they deploy JS accessors) and skip
//! loudly without it, or panic under `RESTACT_REQUIRE_JS=1`. Everything else runs
//! under plain `cargo test`. Every test name starts with `sp285_`, `sp276_` or
//! `sp275_`.

use crate::store::AttrsExt;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_exchange_tests::{xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, create, token, uniq, Resp, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

// ---- shared plumbing --------------------------------------------------------

async fn raw(router: axum::Router, req: Request<Body>) -> Resp {
    let resp = router.oneshot(req).await.expect("response");
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// A request through `router` with an optional bearer, extra headers and a typed body.
pub(crate) async fn rq(
    router: axum::Router,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    ct: Option<&str>,
    body: &str,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (k, v) in hs {
        b = b.header(*k, *v);
    }
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    raw(router, b.body(Body::from(body.to_string())).expect("request")).await
}

// =========================================================================
// #285 -- the root-scope operator gate refuses a delegated request
// =========================================================================

fn runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

fn have_runner() -> bool {
    if runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable (restact#285 tests)");
    }
    eprintln!("  (skip) js-runner unavailable");
    false
}

/// Auth-on, JS-capable state whose operator (`RESTACT_ADMIN_RESET`) is `sub:ops`.
fn op_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = crate::tests::grants_tests::state_on(store);
    crate::bootstrap::bootstrap_js_runner(&st, runner_path().to_str().expect("utf8 path"));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.reset_policy = Some(crate::policy::parse_subjects(&["sub:ops".to_string()]));
    Arc::new(st)
}

/// A REAL delegated token whose SUBJECT is the operator `ops` and whose actor is `bob`,
/// on a WRITE grant (so the read-only rule of D5 is out of the way): ops creates the
/// grant, bob exchanges it.
async fn ops_delegated_write_token(st: &Arc<AppState>) -> String {
    let g = create(st, &token("ops"), "bob", json!({"read_only": false})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let r = xchg(st, &id, &token("bob"), ACCESS_TYPE).await;
    assert_eq!(r.status, StatusCode::OK, "exchange: {}", r.text);
    r.json["access_token"].as_str().expect("access_token").to_string()
}

const SRC_A: &str = r#"function invoke(i){ return "A"; }"#;
const SRC_B: &str = r#"function invoke(i){ return "B"; }"#;
const SRC_EVIL: &str = r#"function invoke(i){ return "EVIL"; }"#;

async fn js(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, src: &str) -> Resp {
    rq(crate::grants::test_router(st), method, uri, Some(tok), &[], Some("text/javascript"), src).await
}

async fn jsn(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: &str) -> Resp {
    rq(crate::grants::test_router(st), method, uri, Some(tok), &[], Some("application/json"), body).await
}

/// A refusal of the delegated request: `403`, and the ordinary-forbidden or the
/// delegation-bound code (ADR-0109 D7 answers `delegation-bound` on the surfaces it
/// refuses outright; either is a refusal that names no operator matcher).
fn refused(r: &Resp, what: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}: want 403, got {}: {}", r.status, r.text);
    let c = r.json["restact_code"].as_str().unwrap_or("");
    assert!(c == "delegation-bound" || c == "forbidden", "{what}: unexpected code {c:?}: {}", r.text);
    assert!(!r.text.contains("ops"), "{what}: the refusal must not echo the operator matcher: {}", r.text);
}

/// Deploy a root accessor or hook: the operator's own bearer may (control), a
/// delegated token whose subject is the operator may NOT, for every root-scope
/// spelling, and nothing is registered by a refused attempt.
/// Red today: `is_operator` sees only a principal, and a delegated principal carries
/// the grant subject's identity with no `sub_scope`, so it passes as the operator.
async fn sp285_a_delegated_operator_cannot_deploy_at_root_scope() {
    if !have_runner() {
        return;
    }
    for b in backends() {
        let n = b.name;
        let st = op_state(b.store.clone());
        // Control: the operator's own bearer deploys a root accessor (so a red run is
        // the delegation gap and not a broken harness).
        let c = js(
            &st,
            "POST",
            "/act/modules?verb=:list&lang=text/javascript&kind=function&exec=public",
            &token("ops"),
            SRC_A,
        )
        .await;
        assert_eq!(c.status, StatusCode::CREATED, "[{n}] control: operator deploy: {}", c.text);
        // Control: the delegated token IS live and does act as ops (a data write succeeds).
        let dt = ops_delegated_write_token(&st).await;
        let obj = uniq("ws");
        let w = jsn(&st, "PUT", &format!("/act/{obj}"), &dt, r#"{"k":"v"}"#).await;
        assert_eq!(w.status, StatusCode::CREATED, "[{n}] control: the write grant writes data: {}", w.text);

        for (verb, kind) in [
            (":get", "function"),
            ("%7Bid%7D:get", "function"),
            (":onCreate", "action"),
            ("%7Bid%7D/x:onCreate", "action"),
        ] {
            let r = js(
                &st,
                "POST",
                &format!("/act/modules?verb={verb}&lang=text/javascript&kind={kind}&exec=public"),
                &dt,
                SRC_EVIL,
            )
            .await;
            refused(&r, &format!("[{n}] delegated deploy of {verb}"));
        }
        let leaked: Vec<String> = st
            .store
            .deployments()
            .expect("deployments")
            .into_iter()
            .map(|d| d.route)
            .filter(|r| r.ends_with(":get") || r.ends_with(":onCreate"))
            .collect();
        assert!(leaked.is_empty(), "[{n}] a refused delegated deploy still registered {leaked:?}");
    }
}

/// `PUT :verb/code`, `POST :verb/rollback` and `PUT :verb/props` on a root verb the
/// operator owns: the delegated token (the owner's subject, write grant) is refused
/// and nothing changes; afterwards the operator's own bearer can still do each.
async fn sp285_a_delegated_operator_cannot_replace_roll_back_or_declare_props_at_root_scope() {
    if !have_runner() {
        return;
    }
    for b in backends() {
        let n = b.name;
        let st = op_state(b.store.clone());
        let ops = token("ops");
        let c = js(&st, "POST", "/act/modules?verb=:list&lang=text/javascript&kind=function&exec=public", &ops, SRC_A)
            .await;
        assert_eq!(c.status, StatusCode::CREATED, "[{n}] setup v1: {}", c.text);
        let c = js(&st, "PUT", "/act/:list/code", &ops, SRC_B).await;
        assert!(c.status.is_success(), "[{n}] control: operator PUT :code: {} {}", c.status, c.text);
        let h = call(&st, "GET", "/act/:list/history", Some(&ops), None).await;
        let entry = h.json["history"][0].clone();
        assert!(entry["sha256"].is_string(), "[{n}] setup: the superseded version is in the history: {}", h.text);
        let mut rb = json!({"sha256": entry["sha256"]});
        for k in ["sourceSha256", "sourceMediaType"] {
            if !entry[k].is_null() {
                rb[k] = entry[k].clone();
            }
        }
        let before_src = st.exec.verb_source(":list").expect("source").0;
        let before_props = format!("{:?}", st.exec.verb_props(":list"));

        let dt = ops_delegated_write_token(&st).await;
        let r = js(&st, "PUT", "/act/:list/code", &dt, SRC_EVIL).await;
        refused(&r, &format!("[{n}] delegated PUT :list/code"));
        let r = jsn(&st, "POST", "/act/:list/rollback", &dt, &rb.to_string()).await;
        refused(&r, &format!("[{n}] delegated POST :list/rollback"));
        let r = jsn(
            &st,
            "PUT",
            "/act/:list/props",
            &dt,
            r#"{"dataProperties":[{"name":"p","acl":{"read":["public"],"write":["public"]}}]}"#,
        )
        .await;
        refused(&r, &format!("[{n}] delegated PUT :list/props"));
        assert_eq!(
            st.exec.verb_source(":list").expect("source").0,
            before_src,
            "[{n}] a refused delegated request changed the code"
        );
        assert_eq!(
            format!("{:?}", st.exec.verb_props(":list")),
            before_props,
            "[{n}] a refused delegated request changed the props"
        );

        // The operator's own bearer is unaffected.
        let r = jsn(&st, "POST", "/act/:list/rollback", &ops, &rb.to_string()).await;
        assert!(r.status.is_success(), "[{n}] control: operator rollback: {} {}", r.status, r.text);
        let r = jsn(
            &st,
            "PUT",
            "/act/:list/props",
            &ops,
            r#"{"dataProperties":[{"name":"p","acl":{"read":["public"],"write":["public"]}}]}"#,
        )
        .await;
        assert!(r.status.is_success(), "[{n}] control: operator root props: {} {}", r.status, r.text);
    }
}

/// The operator root `DELETE` skips the verb's own `manage`/write check and the binding
/// gate, so it is the operator privilege alone. The verb is owned by carol, so the
/// delegated token (subject ops) has no ordinary right to it; the operator's own bearer
/// removes it (control), the delegated one does not.
async fn sp285_a_delegated_operator_cannot_delete_a_root_verb() {
    if !have_runner() {
        return;
    }
    for b in backends() {
        let n = b.name;
        let st = op_state(b.store.clone());
        for route in [":set", ":create"] {
            st.exec
                .deploy_source(
                    route,
                    SRC_A.as_bytes(),
                    crate::wasm_exec::DeployOptions {
                        http: None,
                        kind: crate::wasm_exec::VerbKind::Action,
                        limits: crate::wasm_exec::Limits::default(),
                        allowed_calls: Default::default(),
                        source_media_type: "text/javascript".to_string(),
                        policy: crate::policy::Policy {
                            owner: "carol".to_string(),
                            read: vec![crate::policy::Subject::Owner],
                            execute: vec![crate::policy::Subject::Public],
                            write: vec![crate::policy::Subject::Owner],
                        },
                        grant_compose: false,
                        grant_data: true,
                        grant_event: true,
                        grant_llm: false,
                        produces: None,
                        description: None,
                        requires: Vec::new(),
                        schemas: Default::default(),
                        runs_as_owner: false,
                        invoker_grant: false,
                        paused: false,
                        deployed_by: Some("carol".to_string()),
                        stamp: Default::default(),
                    },
                )
                .unwrap_or_else(|e| panic!("[{n}] plant {route}: {e}"));
            assert!(st.exec.verb_policy(route).is_some(), "[{n}] the plant is registered");
        }
        let dt = ops_delegated_write_token(&st).await;
        let r = call(&st, "DELETE", "/act/:set/code", Some(&dt), None).await;
        assert!(
            matches!(r.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
            "[{n}] delegated root DELETE: want a refusal, got {}: {}",
            r.status,
            r.text
        );
        assert!(st.exec.verb_policy(":set").is_some(), "[{n}] the delegated DELETE removed a root verb");
        // Control: the operator's own bearer removes the other one.
        let r = call(&st, "DELETE", "/act/:create/code", Some(&token("ops")), None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] control: operator root DELETE: {}", r.text);
        assert!(st.exec.verb_policy(":create").is_none(), "[{n}] control: the operator's DELETE removed it");
    }
}

// =========================================================================
// #276 -- the subject `anonymous` is reserved on every authentication path
// =========================================================================

/// An ES256 key minted at RUNTIME (nothing committed): its JWKS and a signer for tokens
/// (issuer `https://issuer.test/`, audience `restact-test`, `kid` `sp-ec-1`).
pub(crate) struct OidcKey {
    pub(crate) jwks: String,
    pub(crate) kid: String,
    enc: jsonwebtoken::EncodingKey,
}

impl OidcKey {
    pub(crate) fn generate() -> Self {
        Self::generate_with_kid("sp-ec-1")
    }

    pub(crate) fn generate_with_kid(kid: &str) -> Self {
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("keypair");
        let raw = rcgen::PublicKeyData::der_bytes(&kp).to_vec(); // 0x04 || x || y
        assert_eq!(raw.len(), 65, "uncompressed P-256 point");
        let b64 = |b: &[u8]| base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, b);
        let jwks = json!({"keys": [{"kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": kid,
            "x": b64(&raw[1..33]), "y": b64(&raw[33..65])}]})
        .to_string();
        let enc = jsonwebtoken::EncodingKey::from_ec_der(&kp.serialize_der());
        OidcKey { jwks, kid: kid.to_string(), enc }
    }

    pub(crate) fn token(&self, sub: &str) -> String {
        self.token_with(sub, json!({}))
    }

    /// As [`OidcKey::token`], with `extra` claims merged over the defaults (e.g. a different `aud`).
    pub(crate) fn token_with(&self, sub: &str, extra: Value) -> String {
        let mut h = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        h.kid = Some(self.kid.clone());
        let now = crate::store::now_unix();
        let mut claims = json!({"sub": sub, "iss": "https://issuer.test/", "aud": "restact-test", "exp": now + 600, "nbf": now - 60, "iat": now});
        for (k, v) in extra.as_object().expect("extra claims object") {
            claims[k] = v.clone();
        }
        jsonwebtoken::encode(&h, &claims, &self.enc).expect("sign")
    }
}

#[derive(Default)]
pub(crate) struct Cfg {
    pub(crate) oidc: Option<String>,
    /// `RESTACT_DELEGATION=off`: the `client:` reservation is NOT live; `anonymous` still is.
    pub(crate) off: bool,
    /// No JWT secret configured (a trusted-header-only host).
    pub(crate) no_secret: bool,
    pub(crate) trusted: crate::auth::TrustedHeaders,
    pub(crate) mcp: bool,
    /// `RESTACT_RESERVED_SUBJECT_PREFIXES` and `RESTACT_EXTERNAL_SUBJECT_ALLOW`, fed through the real parsers.
    pub(crate) reserved_prefixes: &'static str,
    pub(crate) external_allow: &'static str,
    /// `RESTACT_CONSISTENCY=atomic-invocation`, set on the executor so no process-wide env is touched.
    pub(crate) atomic: bool,
}

pub(crate) fn build(store: Arc<dyn Store>, cfg: Cfg) -> Arc<AppState> {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(cfg.atomic);
    let secret = (!cfg.no_secret).then(|| SECRET.to_vec());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), secret, cfg.trusted);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    if let Some(jwks) = &cfg.oidc {
        let c = crate::oidc::OidcConfig {
            issuer: "https://issuer.test/".into(),
            jwks_url: "https://issuer.test/unused".into(),
            audience: "restact-test".into(),
            header: crate::oidc::OidcConfig::default_header(),
            subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
            ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
        };
        let provider = Arc::new(crate::oidc::StaticJwksProvider::from_jwks_json(jwks));
        st.oidc = Some(Arc::new(crate::oidc::OidcVerifier::new(&c, provider)));
    }
    st.store = store;
    st.delegation_enabled = !cfg.off;
    st.mcp_enabled = cfg.mcp;
    st.subject_rules = crate::auth::SubjectRules {
        prefixes: crate::auth::parse_reserved_prefixes(Some(cfg.reserved_prefixes)).expect("prefixes"),
        allow: crate::auth::parse_external_allow(Some(cfg.external_allow)).expect("allow"),
    };
    Arc::new(st)
}

pub(crate) fn trusted_x_user() -> crate::auth::TrustedHeaders {
    crate::auth::TrustedHeaders { subject_header: Some("X-Forwarded-User".into()), ..Default::default() }
}

pub(crate) async fn stock(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    body: Option<Value>,
) -> Resp {
    let (ct, body) = match body {
        Some(v) => (Some("application/json"), v.to_string()),
        None => (None, String::new()),
    };
    rq(crate::build_router(st.clone(), Vec::new()), method, uri, tok, hs, ct, &body).await
}

/// `true` when the grants API is mounted (delegation live): the `GET /act/tokens/grants`
/// probe only exists then.
pub(crate) fn grants_mounted(st: &Arc<AppState>) -> bool {
    st.delegation_enabled && st.jwt_secret.is_some()
}

/// The three requests a posing principal makes (as in the `client:` suite): each must be
/// `401`, and none may have any effect.
pub(crate) async fn assert_probe_refused(st: &Arc<AppState>, tok: Option<&str>, hs: &[(&str, &str)], what: &str) {
    let obj = uniq("probe");
    if grants_mounted(st) {
        let g = stock(st, "GET", "/act/tokens/grants", tok, hs, None).await;
        assert_eq!(g.status, StatusCode::UNAUTHORIZED, "{what}: GET /act/tokens/grants: {}", g.text);
    }
    let p = stock(st, "PUT", &format!("/act/{obj}"), tok, hs, Some(json!({"k": "v"}))).await;
    assert_eq!(p.status, StatusCode::UNAUTHORIZED, "{what}: PUT: {}", p.text);
    let f = stock(st, "GET", &format!("/act/{obj}?meta=provenance"), tok, hs, None).await;
    assert_eq!(f.status, StatusCode::UNAUTHORIZED, "{what}: GET ?meta=provenance: {}", f.text);
}

/// The control: the same requests as an ordinary subject all succeed.
pub(crate) async fn assert_probe_served(
    st: &Arc<AppState>,
    tok: Option<&str>,
    hs: &[(&str, &str)],
    subject: &str,
    what: &str,
) {
    let obj = uniq("probe");
    if grants_mounted(st) {
        let g = stock(st, "GET", "/act/tokens/grants", tok, hs, None).await;
        assert_eq!(g.status, StatusCode::OK, "{what}: GET /act/tokens/grants: {}", g.text);
    }
    let p = stock(st, "PUT", &format!("/act/{obj}"), tok, hs, Some(json!({"k": "v"}))).await;
    assert_eq!(p.status, StatusCode::CREATED, "{what}: PUT: {}", p.text);
    let f = stock(st, "GET", &format!("/act/{obj}?meta=provenance"), tok, hs, None).await;
    assert_eq!(f.status, StatusCode::OK, "{what}: provenance: {}", f.text);
    assert_eq!(f.json["created"]["subject"], json!(subject), "{what}: {}", f.text);
}

/// HS256: a bearer with `sub: "anonymous"` is `401` and has no effect; alice is the
/// control. The refusal body is byte-identical to the forged-signature `401` and does
/// not say why (no oracle for the reservation).
async fn sp276_hs256_anonymous_subject_is_refused_and_is_no_oracle() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let alice = uniq("alice");
        assert_probe_served(&st, Some(&token(&alice)), &[], &alice, &format!("[{n}] control")).await;
        assert_probe_refused(&st, Some(&token("anonymous")), &[], &format!("[{n}] hs256")).await;

        let now = crate::store::now_unix();
        let forged = crate::auth::mint_hs256(
            &json!({"sub": "alice", "exp": now + 600}),
            b"not-the-host-secret-0123456789abcdef",
        );
        let ordinary = stock(&st, "GET", "/act/tokens/grants", Some(&forged), &[], None).await;
        assert_eq!(ordinary.status, StatusCode::UNAUTHORIZED, "[{n}] control: {}", ordinary.text);
        let r = stock(&st, "GET", "/act/tokens/grants", Some(&token("anonymous")), &[], None).await;
        assert_eq!(r.text, ordinary.text, "[{n}] the refusal differs from the forged-signature 401");
        assert_eq!(r.json["restact_code"], json!("unauthorized"), "[{n}] {}", r.text);
        let low = r.text.to_lowercase();
        for leak in ["reserved", "anonymous"] {
            assert!(!low.contains(leak), "[{n}] the refusal reveals {leak:?}: {}", r.text);
        }
    }
}

/// The reservation is the exact, case-sensitive string `anonymous`, compared as the
/// credential carries it: other subjects (including near-misses) stay ordinary.
async fn sp276_only_the_exact_subject_is_reserved() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        for sub in ["Anonymous", "ANONYMOUS", "anonymous ", " anonymous", "anonymous2", "anon", "anonymou"] {
            assert_probe_served(&st, Some(&token(sub)), &[], sub, &format!("[{n}] {sub:?}")).await;
        }
    }
}

/// Unlike `client:`, the reservation does not depend on delegation being live: with
/// `RESTACT_DELEGATION=off` and with no JWT secret (trusted header only) it still holds.
async fn sp276_the_reservation_holds_without_delegation() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { off: true, trusted: trusted_x_user(), ..Cfg::default() });
        assert_probe_served(&st, Some(&token("alice")), &[], "alice", &format!("[{n}] control (delegation off)")).await;
        assert_probe_refused(&st, Some(&token("anonymous")), &[], &format!("[{n}] hs256, delegation off")).await;
        assert_probe_refused(&st, None, &[("X-Forwarded-User", "anonymous")], &format!("[{n}] header, delegation off"))
            .await;

        let st = build(b.store.clone(), Cfg { no_secret: true, trusted: trusted_x_user(), ..Cfg::default() });
        assert_probe_served(
            &st,
            None,
            &[("X-Forwarded-User", "alice")],
            "alice",
            &format!("[{n}] control (no secret)"),
        )
        .await;
        assert_probe_refused(&st, None, &[("X-Forwarded-User", "anonymous")], &format!("[{n}] header, no secret"))
            .await;
    }
}

/// The path-scoped sub-token (an HS256 bearer whose `aud` is the sub-token audience) is
/// an ordinary credential too.
async fn sp276_sub_token_with_anonymous_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let now = crate::store::now_unix();
        let mk = |sub: &str| {
            crate::auth::mint_hs256(
                &json!({"sub": sub, "aud": crate::auth::SUBTOKEN_AUD, "prefix": "sp276/", "exp": now + 600}),
                SECRET,
            )
        };
        let ok = stock(&st, "GET", "/act/sp276/x", Some(&mk("alice")), &[], None).await;
        assert_ne!(ok.status, StatusCode::UNAUTHORIZED, "[{n}] control: {}", ok.text);
        let r = stock(&st, "GET", "/act/sp276/x", Some(&mk("anonymous")), &[], None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{n}] {}", r.text);
    }
}

/// The trusted forwarded-identity header (value trimmed, as for `client:`).
async fn sp276_trusted_header_anonymous_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { trusted: trusted_x_user(), ..Cfg::default() });
        assert_probe_served(&st, None, &[("X-Forwarded-User", "alice")], "alice", &format!("[{n}] control")).await;
        for v in ["anonymous", "  anonymous  "] {
            assert_probe_refused(&st, None, &[("X-Forwarded-User", v)], &format!("[{n}] header {v:?}")).await;
        }
        let r = stock(&st, "GET", "/act/tokens/grants", None, &[("X-Forwarded-User", "anonymous")], None).await;
        assert!(
            !r.text.to_lowercase().contains("bearer"),
            "[{n}] the trusted-header refusal mentions a bearer: {}",
            r.text
        );
        // Near-miss stays ordinary.
        assert_probe_served(&st, None, &[("X-Forwarded-User", "Anonymous")], "Anonymous", &format!("[{n}] near-miss"))
            .await;
    }
}

/// An OIDC-verified token whose subject claim is `anonymous`; the control is a token
/// from the same (runtime-minted) key for another subject. The refusal body equals the
/// invalid-token 401.
async fn sp276_oidc_anonymous_subject_is_refused() {
    let key = OidcKey::generate();
    let (alice, anon) = (key.token("alice@example.com"), key.token("anonymous"));
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg { oidc: Some(key.jwks.clone()), ..Cfg::default() });
        assert_probe_served(&st, Some(&alice), &[], "alice@example.com", &format!("[{n}] control")).await;
        assert_probe_refused(&st, Some(&anon), &[], &format!("[{n}] oidc")).await;
        let mut damaged = alice.clone();
        let last = damaged.pop().unwrap();
        damaged.push(if last == 'A' { 'B' } else { 'A' });
        let ordinary = stock(&st, "GET", "/act/tokens/grants", Some(&damaged), &[], None).await;
        assert_eq!(ordinary.status, StatusCode::UNAUTHORIZED, "[{n}] oidc control: {}", ordinary.text);
        let r = stock(&st, "GET", "/act/tokens/grants", Some(&anon), &[], None).await;
        assert_eq!(r.text, ordinary.text, "[{n}] oidc refusal body differs from the invalid-token 401");
    }
}

/// The remote MCP facet runs the same identity chain.
async fn sp276_mcp_facet_anonymous_subject_is_refused() {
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
        let (s, h, t, r) = mcp(token("anonymous")).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "[{n}] {t}");
        assert!(h.contains_key(header::WWW_AUTHENTICATE), "[{n}] {h:?}");
        assert_eq!(r["restact_code"], json!("unauthorized"), "[{n}] {t}");
    }
}

/// The exchange's `actor_token` is verified through the same chain, so an `anonymous`
/// bearer cannot prove a principal actor. (If a grant naming `anonymous` as actor is
/// itself refused at creation, that is a refusal too and the exchange is never reached.)
async fn sp276_exchange_actor_token_with_anonymous_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = crate::tests::grants_tests::state_on(b.store.clone());
        let alice = token(&uniq("alice"));
        // Control: an ordinary actor exchanges fine.
        let bob = uniq("bob");
        let g = create(&st, &alice, &bob, json!({"read_only": true})).await;
        let ok = xchg(&st, g["id"].as_str().expect("id"), &token(&bob), ACCESS_TYPE).await;
        assert_eq!(ok.status, StatusCode::OK, "[{n}] control exchange: {}", ok.text);

        let g = call(
            &st,
            "POST",
            "/act/tokens/grants",
            Some(&alice),
            Some(json!({"actor": "anonymous", "read_only": true})),
        )
        .await;
        assert_eq!(g.status, StatusCode::CREATED, "[{n}] grant creation: {}", g.text);
        let gid = g.json["id"].as_str().expect("id");
        let r = xchg(&st, gid, &token("anonymous"), ACCESS_TYPE).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "[{n}] an anonymous bearer proved a principal actor: {}",
            r.text
        );
    }
}

/// A grant whose SUBJECT is `anonymous`, stored directly (the API would not mint one),
/// exchanged by its actor: the delegated request is `401`, byte-identical to a delegated
/// token whose grant is gone, and an ownerless object is unchanged.
async fn sp276_delegated_token_with_anonymous_grant_subject_is_refused() {
    for b in backends() {
        let n = b.name;
        let st = crate::tests::grants_tests::state_on(b.store.clone());
        let bob = uniq("bob");
        let mut g = crate::tests::grants_tests::rec("anonymous", &bob);
        g.read_only = false;
        b.store.put_grant(&g).expect("seed grant");
        let ex = xchg(&st, &g.id, &token(&bob), ACCESS_TYPE).await;
        assert_eq!(ex.status, StatusCode::OK, "[{n}] exchange: {}", ex.text);
        let tok = ex.json["access_token"].as_str().expect("access_token").to_string();

        let obj = uniq("legacy");
        let mut m = std::collections::BTreeMap::new();
        m.insert("k".to_string(), serde_json::Value::from("legacy".to_string()));
        st.store.put_attrs(&obj, &m).expect("seed ownerless");
        let put = stock(&st, "PUT", &format!("/act/{obj}"), Some(&tok), &[], Some(json!({"k": "taken"}))).await;
        assert_eq!(put.status, StatusCode::UNAUTHORIZED, "[{n}] {}", put.text);
        assert_eq!(st.store.get_attrs(&obj).expect("attrs"), m, "[{n}] the ownerless object changed");

        // Same body as an invalid delegation: the grant removed.
        b.store.delete_grant(&g.id).expect("delete grant");
        let gone = stock(&st, "PUT", &format!("/act/{obj}"), Some(&tok), &[], Some(json!({"k": "taken"}))).await;
        assert_eq!(gone.status, StatusCode::UNAUTHORIZED, "[{n}]");
        assert_eq!(put.text, gone.text, "[{n}] refusal differs from an invalid delegation");
    }
}

/// Fails closed outside the router task-local too: `authenticate_request_inner` refuses
/// an `anonymous` bearer whether the router recognises delegation or not (the `client:`
/// reservation is conditional on that; this one is not).
async fn sp276_reservation_is_unconditional_inside_and_outside_the_task_local() {
    use axum::http::HeaderMap;
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        let hdr = |sub: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, format!("Bearer {}", token(sub)).parse().unwrap());
            h
        };
        assert!(crate::authenticate_request_inner(&st, &hdr("alice")).await.is_ok(), "[{n}] control");
        let outside = crate::authenticate_request_inner(&st, &hdr("anonymous")).await;
        assert!(outside.is_err(), "[{n}] authenticated outside the task-local");
        for rec in [false, true] {
            let r =
                crate::with_delegation_recognised(rec, crate::authenticate_request_inner(&st, &hdr("anonymous"))).await;
            assert_eq!(
                r.err().map(|r| r.status()),
                Some(StatusCode::UNAUTHORIZED),
                "[{n}] delegation_recognised={rec}"
            );
        }
    }
}

/// The reservation is a list/predicate, so #325 can add to it: nothing in these tests
/// requires it to be a single constant, but `client:` must keep behaving as before.
async fn sp276_the_client_prefix_reservation_is_unchanged() {
    for b in backends() {
        let n = b.name;
        let st = build(b.store.clone(), Cfg::default());
        assert_probe_refused(&st, Some(&token("client:abc123")), &[], &format!("[{n}] client: still refused")).await;
        let off = build(b.store.clone(), Cfg { off: true, ..Cfg::default() });
        let p = stock(
            &off,
            "PUT",
            &format!("/act/{}", uniq("probe")),
            Some(&token("client:abc123")),
            &[],
            Some(json!({"k": "v"})),
        )
        .await;
        assert_eq!(p.status, StatusCode::CREATED, "[{n}] client: stays ordinary when delegation is off: {}", p.text);
    }
}

// =========================================================================
// #275 -- secret_mount_put does not claim a legacy ownerless mount slot
// =========================================================================

const MOUNT_PATTERN: &str = "ws/{ws}/secrets/{name}";

struct Sink;
impl crate::secrets::SecretsBackend for Sink {
    fn put(&self, _key: &str, _value: &[u8]) -> std::io::Result<crate::secrets::SecretMeta> {
        Ok(crate::secrets::SecretMeta { version: 2, created_at_unix: 1_700_000_000, updated_at_unix: 1_700_000_100 })
    }
    fn meta(&self, _key: &str) -> std::io::Result<Option<crate::secrets::SecretMeta>> {
        Ok(None)
    }
    fn delete(&self, _key: &str) -> std::io::Result<()> {
        Ok(())
    }
    fn resolve(&self, _key: &str) -> std::io::Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(None)
    }
    fn ping(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn label(&self) -> &'static str {
        "mock (sec_principal_tests)"
    }
}

fn secrets_state(store: Arc<dyn Store>) -> Arc<AppState> {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_secrets_mount_pattern(Some(MOUNT_PATTERN.to_string()));
    exec.set_secrets_backend(Arc::new(Sink));
    exec.set_policy_inheritance(true);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.secrets_mount = Some(MOUNT_PATTERN.to_string());
    st.policy_inheritance = true;
    Arc::new(st)
}

fn seed(st: &Arc<AppState>, path: &str, owner: Option<&str>, policy: Option<&str>) {
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), serde_json::Value::from("legacy".to_string()));
    if let Some(o) = owner {
        m.insert("$owner".to_string(), serde_json::Value::from(o.to_string()));
    }
    if let Some(p) = policy {
        m.insert("$policy".to_string(), serde_json::Value::from(p.to_string()));
    }
    st.store.put_attrs(path, &m).expect("seed");
}

fn owner_of(st: &Arc<AppState>, path: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of("$owner").map(String::from)
}

const PUBLIC_WRITE: &str = r#"{"read":["public"],"write":["public"],"delete":["owner"],"inherit":false}"#;

/// ADR-0111 D1: a value write to a legacy OWNERLESS slot whose own `$policy` admits the
/// writer must not record the writer as owner (it is a rotation of an existing object,
/// not a birth). Control: the same write on an OWNED slot leaves the owner alone (so a
/// red run is the claim and not a broken harness).
async fn sp275_a_mediated_value_write_does_not_claim_an_ownerless_slot() {
    for b in backends() {
        let n = b.name;
        let st = secrets_state(b.store.clone());
        let ws = uniq("w");
        let owned = format!("ws/{ws}/secrets/owned");
        let legacy = format!("ws/{ws}/secrets/legacy");
        seed(&st, &owned, Some("alice"), Some(PUBLIC_WRITE));
        seed(&st, &legacy, None, Some(PUBLIC_WRITE));
        assert_eq!(owner_of(&st, &legacy), None, "[{n}] the fixture is ownerless");

        let r =
            call(&st, "PUT", &format!("/act/{owned}"), Some(&token("carol")), Some(json!({"value": "s3cret"}))).await;
        assert_eq!(
            r.status,
            StatusCode::NO_CONTENT,
            "[{n}] control: a policy-admitted rotation of an owned slot: {}",
            r.text
        );
        assert_eq!(owner_of(&st, &owned).as_deref(), Some("alice"), "[{n}] control: the owner is unchanged");

        let r =
            call(&st, "PUT", &format!("/act/{legacy}"), Some(&token("carol")), Some(json!({"value": "s3cret"}))).await;
        assert!(!r.status.is_server_error(), "[{n}] {}: {}", r.status, r.text);
        assert_eq!(
            owner_of(&st, &legacy),
            None,
            "[{n}] carol's value write claimed the ownerless slot (status {})",
            r.status
        );
    }
}

/// The ungoverned, policy-less variant: a legacy slot with neither `$owner` nor
/// `$policy`. The write may be admitted or refused, but it must never record the
/// writer as the owner. (Expected fail-closed result: refused, because the owner-only
/// restamp of a policy-less slot belongs to the slot's own owner and it has none.)
async fn sp275_a_policy_less_ownerless_slot_is_not_claimed_either() {
    for b in backends() {
        let n = b.name;
        let st = secrets_state(b.store.clone());
        let ws = uniq("w");
        // carol owns a governing anchor, so her fill passes the write gates and reaches
        // the rule-2 owner check, which refuses (the slot has no owner to satisfy it).
        seed(
            &st,
            &format!("ws/{ws}"),
            Some("carol"),
            Some(r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":true}"#),
        );
        let legacy = format!("ws/{ws}/secrets/bare");
        seed(&st, &legacy, None, None);
        let r =
            call(&st, "PUT", &format!("/act/{legacy}"), Some(&token("carol")), Some(json!({"value": "s3cret"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] {}", r.text);
        assert!(r.text.contains("delete and recreate"), "[{n}] the refusal names the fix: {}", r.text);
        assert_eq!(
            owner_of(&st, &legacy),
            None,
            "[{n}] carol claimed a policy-less ownerless slot (status {})",
            r.status
        );
    }
}

/// A true birth still records its creator as the owner (the fix must not break creation).
async fn sp275_a_fresh_slot_is_still_born_owned() {
    for b in backends() {
        let n = b.name;
        let st = secrets_state(b.store.clone());
        let fresh = format!("ws/{}/secrets/fresh", uniq("w"));
        let r =
            call(&st, "PUT", &format!("/act/{fresh}"), Some(&token("carol")), Some(json!({"value": "s3cret"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        assert_eq!(owner_of(&st, &fresh).as_deref(), Some("carol"), "[{n}] a fresh slot records its creator");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sp285_delegated_operator_root_scope_refusals() {
    crate::tests::test_support::run_async_cases!(
        sp285_a_delegated_operator_cannot_deploy_at_root_scope,
        sp285_a_delegated_operator_cannot_replace_roll_back_or_declare_props_at_root_scope,
        sp285_a_delegated_operator_cannot_delete_a_root_verb,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sp276_anonymous_subject_reservation_across_all_carriers() {
    crate::tests::test_support::run_async_cases!(
        sp276_hs256_anonymous_subject_is_refused_and_is_no_oracle,
        sp276_only_the_exact_subject_is_reserved,
        sp276_the_reservation_holds_without_delegation,
        sp276_sub_token_with_anonymous_subject_is_refused,
        sp276_trusted_header_anonymous_subject_is_refused,
        sp276_oidc_anonymous_subject_is_refused,
        sp276_mcp_facet_anonymous_subject_is_refused,
        sp276_exchange_actor_token_with_anonymous_subject_is_refused,
        sp276_delegated_token_with_anonymous_grant_subject_is_refused,
        sp276_reservation_is_unconditional_inside_and_outside_the_task_local,
        sp276_the_client_prefix_reservation_is_unchanged,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sp275_mediated_value_write_ownerless_and_fresh_slot_cases() {
    crate::tests::test_support::run_async_cases!(
        sp275_a_mediated_value_write_does_not_claim_an_ownerless_slot,
        sp275_a_policy_less_ownerless_slot_is_not_claimed_either,
        sp275_a_fresh_slot_is_still_born_owned,
    );
}
