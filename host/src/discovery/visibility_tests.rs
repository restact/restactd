//! ADR-0139: discovery, `/openapi.json` and the `/mcp` `list_verbs` tool list only the verbs a
//! caller may read or invoke (or owns); a bad credential is a `401`; responses vary on the identity
//! headers; invoking a verb the caller cannot see is still refused `401`/`403`, never answered as
//! absent.
//!
//! Every cell that goes through the executor runs on both backends (in-process, and the process
//! isolation executor, whose parent still builds discovery from its own registry). The fixtures
//! are deployed straight through `Executor::deploy` with explicit policies, so no example
//! artifact is needed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::executors::Executor;
use crate::policy::{Policy, Subject};
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::wasm_exec::{DeployOptions, Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const SECRET: &[u8] = b"visibility-tests-secret";

// ---- tokens ------------------------------------------------------------------------------

fn mint(payload: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;
    let h = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
    let p = URL_SAFE_NO_PAD.encode(payload);
    let mut mac = <Hmac<Sha256>>::new_from_slice(SECRET).unwrap();
    mac.update(format!("{h}.{p}").as_bytes());
    format!("{h}.{p}.{}", URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

fn tok(sub: &str) -> String {
    mint(&format!(r#"{{"sub":"{sub}","exp":9999999999}}"#))
}

fn expired() -> String {
    mint(r#"{"sub":"alice","exp":100}"#)
}

fn bad_signature() -> String {
    let t = tok("alice");
    let (head, last) = t.split_at(t.len() - 1);
    format!("{head}{}", if last == "A" { "B" } else { "A" })
}

// ---- fixtures ------------------------------------------------------------------------------

fn subjects(tokens: &[&str]) -> Vec<Subject> {
    tokens.iter().map(|t| Subject::parse_verb(t)).collect()
}

fn pol(owner: &str, read: &[&str], execute: &[&str]) -> Policy {
    Policy { owner: owner.to_string(), read: subjects(read), execute: subjects(execute), write: subjects(&["owner"]) }
}

fn opts(policy: Policy, calls: &[&str], paused: bool) -> DeployOptions {
    let policy_owner = policy.owner.clone();
    DeployOptions {
        http: None,
        kind: VerbKind::Action,
        limits: Limits::default(),
        allowed_calls: calls.iter().map(|c| c.to_string()).collect::<HashSet<_>>(),
        source_media_type: "application/wasm".to_string(),
        policy,
        grant_compose: !calls.is_empty(),
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        runs_as_owner: false,
        invoker_grant: false,
        paused,
        // The owner put every fixture's code and declarations in place, as the marker requires.
        deployed_by: (policy_owner != "anonymous").then_some(policy_owner),
        stamp: Default::default(),
    }
}

/// The core fixtures, all alice's. Routes are `vis:<name>` (object `vis`, verb `<name>`).
const CORE: [&str; 7] =
    ["vis:public", "vis:private", "vis:emptied", "vis:execonly", "vis:readonly", "vis:readers", "vis:edge"];

fn deploy_fixtures(exec: &dyn Executor, owner: &str, open: bool) {
    let comp = crate::tests::link_at_deploy_tests::verb_component("");
    let put = |route: &str, p: Policy, calls: &[&str], paused: bool| {
        exec.deploy(route, &comp, opts(p, calls, paused)).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
    };
    if open {
        // An anonymous-open host: the anonymous principal owns every upload, born owner-only.
        for r in CORE {
            put(r, Policy::owner_only(owner), &[], false);
        }
        return;
    }
    put("vis:public", pol(owner, &["public"], &["public"]), &[], false);
    // The private verb declares a schema, so a leak of its components would be visible.
    let mut private = opts(Policy::owner_only(owner), &[], false);
    private.schemas = crate::registry::VerbSchemas {
        input: Some(Arc::new(json!({"type": "object", "properties": {"hiddenSchemaField": {"type": "string"}}}))),
        output: None,
    };
    exec.deploy("vis:private", &comp, private).unwrap_or_else(|e| panic!("deploy vis:private: {e:?}"));
    // The owner emptied read and execute: the owner still lists it.
    put(
        "vis:emptied",
        Policy { owner: owner.into(), read: vec![], execute: vec![], write: subjects(&["owner"]) },
        &[],
        false,
    );
    put("vis:execonly", pol(owner, &["owner"], &["sub:dave"]), &[], false);
    put("vis:readonly", pol(owner, &["sub:erin"], &["owner"]), &[], false);
    put("vis:readers", pol(owner, &["owner"], &["readers:vis-acl"]), &[], false);
    // A public verb with a declared edge to the private one.
    put("vis:edge", pol(owner, &["public"], &["public"]), &["vis:private"], false);
    // A paused lifecycle hook lists exactly like an unpaused one.
    put("vis-h:onChange", pol(owner, &["public"], &["public"]), &[], true);
    put("vis-h:onCreate", pol(owner, &["public"], &["public"]), &[], false);
    put("vis-h:onDelete", Policy::owner_only(owner), &[], true);
    // A native and a stored owner-only upload at one route: one entry, the native's.
    put("vis-s:run", Policy::owner_only(owner), &[], false);
}

type Keep = Option<tempfile::TempDir>;

/// An executor on the named backend. `native` registers the shadowed native default and a native
/// composer that calls `vis:private` (the composer's handler runs only in-process).
fn make_exec(process: bool, native: bool) -> (Arc<dyn Executor>, Keep) {
    let (inner, dir): (WasmtimeExecutor, Keep) = if process {
        let dir = tempfile::tempdir().expect("tempdir");
        let fs = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("fs store"));
        fs.page_token_key(&[7u8; 32]).expect("page-token key");
        let store: Arc<dyn Store> = fs;
        (WasmtimeExecutor::new(store).expect("executor"), Some(dir))
    } else {
        (WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor"), None)
    };
    if native {
        let mut shadowed = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        shadowed.limits = Limits::default();
        inner.register_native_verb("vis-s:run", shadowed, Arc::new(|_| Ok(b"native".to_vec())));
        let mut composer = NativeVerbSpec::new(VerbKind::Action, Policy::default_for("alice"));
        composer.granted_compose = true;
        composer.allowed_calls = ["vis:private".to_string()].into_iter().collect();
        inner.register_native_verb(
            "vis-c:run",
            composer,
            Arc::new(|ctx| match ctx.compose("vis:private", Vec::new()) {
                Ok(b) => Ok(format!("ok:{}", String::from_utf8_lossy(&b)).into_bytes()),
                Err(e) => Ok(format!("ERR:{}:{}", e.code, e.message).into_bytes()),
            }),
        );
    }
    if let Some(d) = &dir {
        let mut pe =
            ProcessExecutor::new(inner, Some(d.path().to_str().unwrap().to_string())).expect("process executor");
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
        (Arc::new(pe), dir)
    } else {
        (Arc::new(inner), None)
    }
}

struct Cfg {
    jwt: bool,
    mcp: bool,
    trusted: crate::auth::TrustedHeaders,
    base: Option<Value>,
    /// The anonymous-open host: fixtures are owned by `anonymous` and no auth is configured.
    open: bool,
    /// `RESTACT_ADMIN_REOWN=sub:op`: an operator principal that does not own the fixtures.
    operator: bool,
    /// An OIDC verifier over this JWKS document, reading its token from the named header.
    oidc: Option<(String, &'static str)>,
}

impl Default for Cfg {
    fn default() -> Self {
        Cfg { jwt: true, mcp: false, trusted: Default::default(), base: None, open: false, operator: false, oidc: None }
    }
}

struct World {
    backend: &'static str,
    st: Arc<AppState>,
    _keep: Keep,
}

fn world(process: bool, cfg: Cfg) -> World {
    let (exec, keep) = make_exec(process, !cfg.open);
    let owner = if cfg.open { "anonymous" } else { "alice" };
    deploy_fixtures(exec.as_ref(), owner, cfg.open);
    let jwt = if cfg.jwt && !cfg.open { Some(SECRET.to_vec()) } else { None };
    let mut st = Arc::try_unwrap(crate::tests::http_tests::mk_state(exec, jwt, cfg.trusted))
        .unwrap_or_else(|_| panic!("state already shared"));
    st.mcp_enabled = cfg.mcp;
    st.openapi_base = cfg.base;
    if let Some((jwks, header)) = &cfg.oidc {
        let ocfg = crate::oidc::OidcConfig {
            issuer: "https://issuer.test/".into(),
            jwks_url: "https://issuer.test/unused".into(),
            audience: "restact-test".into(),
            header: header.to_string(),
            subject_claim: crate::oidc::OidcConfig::default_subject_claim(),
            ttl_secs: crate::oidc::DEFAULT_JWKS_TTL_SECS,
            roles_claim: None,
            groups_claim: None,
        };
        let provider = Arc::new(crate::oidc::StaticJwksProvider::from_jwks_json(jwks));
        st.oidc = Some(Arc::new(crate::oidc::OidcVerifier::new(&ocfg, provider)));
    }
    if cfg.operator {
        st.reown_policy = Some(crate::policy::parse_subjects(&["sub:op".to_string()]));
    }
    World { backend: if process { "process-isolation" } else { "in-process" }, st: Arc::new(st), _keep: keep }
}

fn backends() -> [bool; 2] {
    [false, true]
}

// ---- requests ------------------------------------------------------------------------------

impl World {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        bearer: Option<&str>,
        hdrs: &[(&str, &str)],
        body: &[u8],
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut b = Request::builder().method(method).uri(uri).header(header::HOST, "localhost");
        if let Some(t) = bearer {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if !body.is_empty() {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        for (k, v) in hdrs {
            b = b.header(*k, *v);
        }
        let resp = crate::build_router(self.st.clone(), Vec::new())
            .oneshot(b.body(Body::from(body.to_vec())).unwrap())
            .await
            .unwrap();
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, bytes)
    }

    async fn disc(&self, bearer: Option<&str>) -> (StatusCode, HeaderMap, Value) {
        let (s, h, b) = self.call("GET", "/.well-known/restact", bearer, &[], b"").await;
        (s, h, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    /// Every listed route, whatever its prefix.
    async fn all_routes(&self, bearer: Option<&str>) -> BTreeSet<String> {
        let (s, _, v) = self.disc(bearer).await;
        assert_eq!(s, StatusCode::OK, "{}: discovery: {v}", self.backend);
        v["verbs"].as_array().expect("verbs").iter().map(|e| e["route"].as_str().unwrap().to_string()).collect()
    }

    /// The `vis:` core fixtures a caller sees.
    async fn core(&self, bearer: Option<&str>) -> BTreeSet<String> {
        self.all_routes(bearer).await.into_iter().filter(|r| r.starts_with("vis:")).collect()
    }

    async fn openapi(&self, bearer: Option<&str>, inm: Option<&str>) -> (StatusCode, HeaderMap, Value) {
        let hdrs: Vec<(&str, &str)> = inm.map(|t| ("if-none-match", t)).into_iter().collect();
        let (s, h, b) = self.call("GET", "/openapi.json", bearer, &hdrs, b"").await;
        (s, h, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    async fn put_obj(&self, who: &str, path: &str, read: &[&str]) {
        let mut r = vec!["owner"];
        r.extend(read);
        let body = json!({"k": "v", "$policy": {"read": r, "write": ["owner"], "delete": ["owner"]}});
        let (s, _, b) =
            self.call("PUT", &format!("/act/{path}"), Some(&tok(who)), &[], body.to_string().as_bytes()).await;
        assert!(
            matches!(s, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "{}: PUT {path}: {s} {}",
            self.backend,
            String::from_utf8_lossy(&b)
        );
    }
}

fn set(routes: &[&str]) -> BTreeSet<String> {
    routes.iter().map(|r| r.to_string()).collect()
}

fn vary(h: &HeaderMap) -> String {
    h.get_all(header::VARY).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(",").to_ascii_lowercase()
}

fn paths(doc: &Value) -> BTreeSet<String> {
    doc["paths"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default()
}

// ---- check 1: discovery ------------------------------------------------------------------

/// Each principal lists exactly the verbs its policy admits for read or execute, plus its own.
async fn discovery_lists_each_principal_only_what_it_may_read_or_invoke() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let public = set(&["vis:public", "vis:edge"]);
        assert_eq!(w.core(None).await, public, "{b}: anonymous");
        assert_eq!(w.core(Some(&tok("bob"))).await, public, "{b}: bob, another user");
        assert_eq!(
            w.core(Some(&tok("alice"))).await,
            set(&CORE),
            "{b}: alice owns every verb, even the one she emptied"
        );
        let mut dave = public.clone();
        dave.insert("vis:execonly".into());
        assert_eq!(w.core(Some(&tok("dave"))).await, dave, "{b}: dave, execute-only, lists the verb he may invoke");
        let mut erin = public.clone();
        erin.insert("vis:readonly".into());
        assert_eq!(w.core(Some(&tok("erin"))).await, erin, "{b}: erin, read-only, lists the verb she may read");
    }
}

/// The `service` object is the same for every principal.
async fn discovery_service_object_is_identical_across_principals() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let (_, _, anon) = w.disc(None).await;
        for who in ["alice", "bob"] {
            let (_, _, v) = w.disc(Some(&tok(who))).await;
            assert_eq!(v["service"].to_string(), anon["service"].to_string(), "{}: service for {who}", w.backend);
        }
    }
}

/// `readers:<path>` is decided per request: admitted while the object's read admits carol, hidden
/// again the moment it does not.
async fn discovery_readers_matcher_follows_the_object_acl_per_request() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let carol = tok("carol");
        w.put_obj("alice", "vis-acl", &[]).await;
        assert!(!w.core(Some(&carol)).await.contains("vis:readers"), "{b}: carol is not yet admitted");
        w.put_obj("alice", "vis-acl", &["sub:carol"]).await;
        assert!(w.core(Some(&carol)).await.contains("vis:readers"), "{b}: carol is admitted by readers:vis-acl");
        w.put_obj("alice", "vis-acl", &[]).await;
        assert!(!w.core(Some(&carol)).await.contains("vis:readers"), "{b}: revoked at the next request");
    }
}

/// A bad credential is the identity chain's `401`, never a silent downgrade to anonymous.
async fn discovery_and_openapi_refuse_a_bad_credential_with_401() {
    for process in backends() {
        let w = world(process, Cfg::default());
        for (what, t) in [("bad signature", bad_signature()), ("expired", expired())] {
            let (s, _, v) = w.disc(Some(&t)).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{}: discovery with a {what} token: {v}", w.backend);
            let (s, _, v) = w.openapi(Some(&t), None).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{}: /openapi.json with a {what} token: {v}", w.backend);
        }
    }
}

/// A path-scoped sub-token reaches no verb route: `verbs` is empty, `service` is intact.
async fn a_sub_token_lists_no_verbs_but_keeps_the_service_object() {
    for process in backends() {
        let w = world(process, Cfg::default());
        w.put_obj("alice", "vis-ws/1", &[]).await;
        let (s, _, b) = w.call("POST", "/act/tokens/sub", Some(&tok("alice")), &[], br#"{"prefix":"vis-ws/1"}"#).await;
        assert_eq!(s, StatusCode::OK, "{}: mint: {}", w.backend, String::from_utf8_lossy(&b));
        let sub = serde_json::from_slice::<Value>(&b).unwrap()["token"].as_str().expect("token").to_string();
        let (s, _, v) = w.disc(Some(&sub)).await;
        assert_eq!(s, StatusCode::OK, "{}: {v}", w.backend);
        assert_eq!(v["verbs"], json!([]), "{}: a sub-token's authority reaches no verb route", w.backend);
        let (_, _, anon) = w.disc(None).await;
        assert_eq!(v["service"].to_string(), anon["service"].to_string(), "{}: service object", w.backend);
    }
}

/// On a host with no auth configured the anonymous principal owns every upload and sees all.
async fn an_anonymous_open_host_lists_everything() {
    for process in backends() {
        let w = world(process, Cfg { open: true, ..Default::default() });
        assert_eq!(w.core(None).await, set(&CORE), "{}: nothing changes on an open host", w.backend);
    }
}

/// A trusted-identity-header principal sees its own verbs like a bearer principal does.
async fn a_trusted_header_principal_lists_its_own_verbs() {
    let trusted = crate::auth::TrustedHeaders { subject_header: Some("x-vis-user".into()), ..Default::default() };
    let w = world(false, Cfg { trusted, ..Default::default() });
    async fn ids(w: &World, who: &str) -> BTreeSet<String> {
        let (s, _, b) = w.call("GET", "/.well-known/restact", None, &[("x-vis-user", who)], b"").await;
        assert_eq!(s, StatusCode::OK);
        let v: Value = serde_json::from_slice(&b).unwrap();
        v["verbs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["route"].as_str().unwrap().to_string())
            .filter(|r| r.starts_with("vis:"))
            .collect()
    }
    assert_eq!(ids(&w, "alice").await, set(&CORE), "the owner by trusted header");
    assert_eq!(ids(&w, "bob").await, set(&["vis:public", "vis:edge"]), "another user by trusted header");
}

// ---- check 2: /openapi.json --------------------------------------------------------------

#[tokio::test]
async fn check1_discovery_principal_filtering_and_auth() {
    crate::tests::test_support::run_async_cases!(
        discovery_lists_each_principal_only_what_it_may_read_or_invoke,
        discovery_service_object_is_identical_across_principals,
        discovery_readers_matcher_follows_the_object_acl_per_request,
        discovery_and_openapi_refuse_a_bad_credential_with_401,
        a_sub_token_lists_no_verbs_but_keeps_the_service_object,
        an_anonymous_open_host_lists_everything,
        a_trusted_header_principal_lists_its_own_verbs,
    );
}

/// `/openapi.json` documents the verbs the caller's discovery lists, and only those.
async fn openapi_paths_match_the_callers_discovery_routes() {
    for process in backends() {
        let w = world(process, Cfg::default());
        for who in [None, Some(tok("bob")), Some(tok("alice"))] {
            let t = who.as_deref();
            let (s, _, doc) = w.openapi(t, None).await;
            assert_eq!(s, StatusCode::OK, "{}", w.backend);
            let documented: BTreeSet<String> = paths(&doc).into_iter().filter(|p| p.starts_with("/act/vis:")).collect();
            let listed: BTreeSet<String> = w.core(t).await.into_iter().map(|r| format!("/act/{r}")).collect();
            assert_eq!(documented, listed, "{}: openapi paths vs discovery for {:?}", w.backend, t.map(|_| "a token"));
            // Discovery itself must be filtered, so the equality above is not vacuous.
            let private = documented.contains("/act/vis:private");
            assert_eq!(
                private,
                who.is_some() && t == Some(tok("alice").as_str()),
                "{}: only the owner's document carries the private verb",
                w.backend
            );
        }
    }
}

/// The strong `ETag` is a hash of the caller's own body, compared after filtering, so a tag from
/// one view never revalidates another.
async fn openapi_etag_is_per_view() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let alice = tok("alice");
        let (s, h, _) = w.openapi(Some(&alice), None).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        let alice_tag = h.get(header::ETAG).expect("alice etag").to_str().unwrap().to_string();
        let (_, h, _) = w.openapi(None, None).await;
        let anon_tag = h.get(header::ETAG).expect("anonymous etag").to_str().unwrap().to_string();
        assert_ne!(alice_tag, anon_tag, "{b}: alice's body lists verbs anonymous's does not");
        let (s, _, _) = w.openapi(None, Some(&alice_tag)).await;
        assert_eq!(s, StatusCode::OK, "{b}: alice's tag sent anonymously must not revalidate");
        let (s, _, _) = w.openapi(Some(&alice), Some(&alice_tag)).await;
        assert_eq!(s, StatusCode::NOT_MODIFIED, "{b}: her own tag revalidates");
    }
}

// ---- check 3: headers --------------------------------------------------------------------

/// Both endpoints answer every `200`, `304` and `401` with `Vary` naming the identity headers, and
/// mark a non-anonymous response `private`.
async fn responses_vary_on_the_identity_headers_and_are_private_for_a_caller() {
    let trusted = crate::auth::TrustedHeaders {
        subject_header: Some("x-vis-user".into()),
        roles_header: Some("x-vis-roles".into()),
        scopes_header: Some("x-vis-scopes".into()),
        groups_header: Some("x-vis-groups".into()),
    };
    let w = world(false, Cfg { trusted, ..Default::default() });
    let alice = tok("alice");
    let need = ["authorization", "x-vis-user", "x-vis-roles", "x-vis-scopes", "x-vis-groups"];
    let has_all = |what: &str, h: &HeaderMap| {
        let v = vary(h);
        for n in need {
            assert!(v.contains(n), "{what}: Vary must name {n}, got {v:?}");
        }
    };
    let (s, h, _) = w.disc(None).await;
    assert_eq!(s, StatusCode::OK);
    has_all("discovery 200 anonymous", &h);
    let (s, h, _) = w.disc(Some(&alice)).await;
    assert_eq!(s, StatusCode::OK);
    has_all("discovery 200 alice", &h);
    let cc = h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert!(cc.contains("private"), "discovery for a caller is private, got {cc:?}");
    let (_, h, _) = w.disc(None).await;
    let cc = h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(
        !cc.contains("private") && cc.contains("no-cache"),
        "the anonymous discovery response is shared-cacheable but revalidated, got {cc:?}"
    );
    let (s, h, _) = w.disc(Some(&bad_signature())).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    has_all("discovery 401", &h);

    let (s, h, _) = w.openapi(None, None).await;
    assert_eq!(s, StatusCode::OK);
    has_all("openapi 200 anonymous", &h);
    let (s, h, _) = w.openapi(Some(&alice), None).await;
    assert_eq!(s, StatusCode::OK);
    has_all("openapi 200 alice", &h);
    let tag = h.get(header::ETAG).unwrap().to_str().unwrap().to_string();
    let cc = h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    assert!(cc.contains("private"), "openapi for a caller is private, got {cc:?}");
    let (_, h, _) = w.openapi(None, None).await;
    let cc = h.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(!cc.contains("private"), "the anonymous openapi response stays cacheable, got {cc:?}");
    let (s, h, _) = w.openapi(Some(&alice), Some(&tag)).await;
    assert_eq!(s, StatusCode::NOT_MODIFIED);
    has_all("openapi 304", &h);
    let (s, h, _) = w.openapi(Some(&expired()), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    has_all("openapi 401", &h);
}

/// An OIDC token that fails verification (signed by a key the verifier does not trust) is a `401` on
/// both endpoints, never a degraded anonymous listing; a good one still lists.
async fn an_invalid_oidc_token_is_refused_on_discovery_and_openapi() {
    use crate::tests::sec_principal_tests::OidcKey;
    let trusted = OidcKey::generate();
    let stranger = OidcKey::generate();
    let w = world(false, Cfg { oidc: Some((trusted.jwks.clone(), "authorization")), ..Default::default() });
    let (s, _, _) = w.disc(Some(&trusted.token("alice"))).await;
    assert_eq!(s, StatusCode::OK, "control: a valid OIDC token is served");
    let (s, _, _) = w.openapi(Some(&trusted.token("alice")), None).await;
    assert_eq!(s, StatusCode::OK, "control: a valid OIDC token is served on openapi");
    let bad = stranger.token("alice");
    let (s, _, _) = w.disc(Some(&bad)).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "discovery with an untrusted OIDC token");
    let (s, _, _) = w.openapi(Some(&bad), None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED, "openapi with an untrusted OIDC token");
}

/// When the OIDC token comes from its own header, `Vary` names that header as well as `Authorization`.
async fn vary_names_a_separate_oidc_header() {
    use crate::tests::sec_principal_tests::OidcKey;
    let key = OidcKey::generate();
    let w = world(false, Cfg { oidc: Some((key.jwks.clone(), "x-vis-oidc")), ..Default::default() });
    let tk = key.token("alice");
    let (s, h, _) = w.call("GET", "/.well-known/restact", None, &[("x-vis-oidc", &tk)], b"").await;
    assert_eq!(s, StatusCode::OK);
    let v = vary(&h);
    assert!(v.contains("x-vis-oidc") && v.contains("authorization"), "discovery Vary: {v:?}");
    let (s, h, _) = w.call("GET", "/openapi.json", None, &[("x-vis-oidc", &tk)], b"").await;
    assert_eq!(s, StatusCode::OK);
    let v = vary(&h);
    assert!(v.contains("x-vis-oidc") && v.contains("authorization"), "openapi Vary: {v:?}");
}

// ---- check 4: the operator base ----------------------------------------------------------

#[tokio::test]
async fn check2_and_3_openapi_etag_vary_and_oidc() {
    crate::tests::test_support::run_async_cases!(
        openapi_paths_match_the_callers_discovery_routes,
        openapi_etag_is_per_view,
        responses_vary_on_the_identity_headers_and_are_private_for_a_caller,
        an_invalid_oidc_token_is_refused_on_discovery_and_openapi,
        vary_names_a_separate_oidc_header,
    );
}

fn base_doc() -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Operator base", "version": "1"},
        "paths": {"/act/vis:private": {"post": {"operationId": "operatorPrivate", "summary": "documented by the operator",
            "responses": {"200": {"description": "ok"}}}}},
    })
}

/// A hidden verb merges as one that is not deployed: its documented path stays exactly as
/// authored, with no live descriptor; the owner still gets the live `x-restact-verb`.
async fn base_merge_treats_a_hidden_verb_as_not_deployed() {
    for process in backends() {
        let w = world(process, Cfg { base: Some(base_doc()), ..Default::default() });
        let b = w.backend;
        let authored = base_doc()["paths"]["/act/vis:private"].clone();
        let (_, _, anon) = w.openapi(None, None).await;
        assert_eq!(
            anon["paths"]["/act/vis:private"], authored,
            "{b}: anonymous sees the path as the operator wrote it"
        );
        assert!(
            !anon.to_string().contains("hiddenSchemaField"),
            "{b}: a hidden verb's schema is not in components for anonymous: {anon}"
        );
        let (_, _, bob) = w.openapi(Some(&tok("bob")), None).await;
        assert_eq!(bob["paths"]["/act/vis:private"], authored, "{b}: bob too");
        assert!(!bob.to_string().contains("hiddenSchemaField"), "{b}: nor for bob");
        let (_, _, alice) = w.openapi(Some(&tok("alice")), None).await;
        let op = &alice["paths"]["/act/vis:private"]["post"];
        assert_eq!(op["operationId"], "operatorPrivate", "{b}: the operator's operation object is kept");
        assert!(op.get("x-restact-verb").is_some(), "{b}: alice gets the live x-restact-verb: {op}");
        assert!(
            alice.to_string().contains("hiddenSchemaField"),
            "{b}: the owner's document carries the verb's components: {alice}"
        );
    }
}

// ---- check 5: the facet ------------------------------------------------------------------

async fn mcp(w: &World, bearer: Option<&str>, body: Value) -> Value {
    let mut hdrs = vec![("accept", "application/json, text/event-stream"), ("mcp-protocol-version", "2025-11-25")];
    hdrs.push(("content-type", "application/json"));
    let (s, _, b) = w.call("POST", "/mcp", bearer, &hdrs, body.to_string().as_bytes()).await;
    assert_eq!(s, StatusCode::OK, "{}: /mcp: {}", w.backend, String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).unwrap_or(Value::Null)
}

fn call_body(id: i64, name: &str, args: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}})
}

/// `list_verbs` is the caller's inventory; `tools/list` is the same for everyone; `call_action`
/// on a hidden verb gets the HTTP plane's refusal.
async fn facet_list_verbs_is_the_callers_inventory() {
    for process in backends() {
        let w = world(process, Cfg { mcp: true, ..Default::default() });
        let b = w.backend;
        let routes = |v: &Value| -> BTreeSet<String> {
            v["result"]["structuredContent"]["verbs"]
                .as_array()
                .expect("verbs")
                .iter()
                .map(|e| e["route"].as_str().unwrap().to_string())
                .filter(|r| r.starts_with("vis:"))
                .collect()
        };
        let (alice, bob) = (tok("alice"), tok("bob"));
        let bob_list = mcp(&w, Some(&bob), call_body(1, "list_verbs", json!({}))).await;
        assert!(!routes(&bob_list).contains("vis:private"), "{b}: bob must not list alice's private verb: {bob_list}");
        assert_eq!(routes(&bob_list), set(&["vis:public", "vis:edge"]), "{b}: bob");
        let alice_list = mcp(&w, Some(&alice), call_body(2, "list_verbs", json!({}))).await;
        assert_eq!(routes(&alice_list), set(&CORE), "{b}: alice");

        let list = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}});
        let for_bob = mcp(&w, Some(&bob), list.clone()).await;
        let for_alice = mcp(&w, Some(&alice), list).await;
        assert!(for_bob["result"]["tools"].is_array(), "{b}: {for_bob}");
        assert_eq!(for_bob["result"], for_alice["result"], "{b}: tools/list is identical for every caller");

        let inv = mcp(&w, Some(&bob), call_body(4, "call_action", json!({"route": "vis:private"}))).await;
        assert_eq!(inv["result"]["isError"], true, "{b}: {inv}");
        assert_eq!(inv["result"]["structuredContent"]["status"], 403, "{b}: the HTTP plane's refusal: {inv}");
        assert_ne!(inv["result"]["structuredContent"]["restact_code"], "verb-not-deployed", "{b}: {inv}");
    }
}

// ---- check 6: edges ----------------------------------------------------------------------

/// A public verb's declared edge to a private verb stays in its descriptor, kind included.
async fn a_listed_verbs_edge_to_a_hidden_verb_stays_visible() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let (_, _, v) = w.disc(Some(&tok("bob"))).await;
        let edge =
            v["verbs"].as_array().unwrap().iter().find(|e| e["route"] == "vis:edge").expect("bob lists vis:edge");
        assert_eq!(
            edge["verb"]["callGraph"],
            json!([{"verb": "vis:private", "kind": "action"}]),
            "{}: {edge}",
            w.backend
        );
        // The edge does not leak the callee itself.
        assert!(!w.core(Some(&tok("bob"))).await.contains("vis:private"), "{}: the callee stays hidden", w.backend);
    }
}

// ---- check 8: invocation -----------------------------------------------------------------

#[tokio::test]
async fn check4_to_6_base_merge_facet_and_edges() {
    crate::tests::test_support::run_async_cases!(
        base_merge_treats_a_hidden_verb_as_not_deployed,
        facet_list_verbs_is_the_callers_inventory,
        a_listed_verbs_edge_to_a_hidden_verb_stays_visible,
    );
}

/// Hiding a verb from the list never turns its refusal into an absence.
async fn invoking_a_hidden_verb_is_refused_never_answered_as_absent() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let (s, _, body) = w.call("POST", "/act/vis:private", Some(&tok("bob")), &[], b"{}").await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}: bob: {text}");
        assert!(!text.contains("verb-not-deployed"), "{b}: {text}");
        let (s, _, body) = w.call("POST", "/act/vis:private", None, &[], b"{}").await;
        let text = String::from_utf8_lossy(&body);
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{b}: anonymous: {text}");
        assert!(!text.contains("verb-not-deployed"), "{b}: {text}");
        // Control: a route nothing is deployed at is still the absent-verb answer.
        let (s, _, body) = w.call("POST", "/act/vis:nothing", Some(&tok("alice")), &[], b"{}").await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{b}: {}", String::from_utf8_lossy(&body));
        assert!(
            String::from_utf8_lossy(&body).contains("verb-not-deployed"),
            "{b}: the absent route keeps its meaning"
        );
    }
}

/// A composed call to a hidden verb fails closed, as a refusal and not as an absent verb, so an
/// optional-call guard cannot skip it. (The composer is a native verb; native handlers are not
/// registered in the isolation worker, so this cell is in-process.)
async fn a_composed_call_to_a_hidden_verb_is_a_refusal_not_an_absence() {
    let w = world(false, Cfg::default());
    let (s, _, body) = w.call("POST", "/act/vis-c:run", Some(&tok("bob")), &[], b"").await;
    let text = String::from_utf8_lossy(&body).to_string();
    assert_eq!(s, StatusCode::OK, "the composer itself is public: {text}");
    assert!(
        text.starts_with("ERR:forbidden:"),
        "bob's composed call to alice's private verb is refused as forbidden: {text}"
    );
    assert!(!text.contains("verb-not-deployed"), "never reported as absent: {text}");
    let (s, _, body) = w.call("POST", "/act/vis-c:run", Some(&tok("alice")), &[], b"").await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        !String::from_utf8_lossy(&body).starts_with("ERR:"),
        "control: the owner's composed call is admitted: {}",
        String::from_utf8_lossy(&body)
    );
}

// ---- check 9: shadowing and pausing ------------------------------------------------------

/// A native and a stored owner-only upload at one route list as one entry, the native (the upload is
/// dormant): both callers see it as not theirs, and the native answers both, so the upload's owner-only
/// policy neither hides the route nor refuses bob.
async fn a_shadowed_native_and_its_upload_list_as_one_entry() {
    for process in backends() {
        let w = world(process, Cfg { mcp: true, ..Default::default() });
        let b = w.backend;
        let entries = |v: &Value| -> Vec<bool> {
            v["verbs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["route"] == "vis-s:run")
                .map(|e| e["ownedByCaller"].as_bool().unwrap())
                .collect()
        };
        let (_, _, bob) = w.disc(Some(&tok("bob"))).await;
        assert_eq!(entries(&bob), vec![false], "{b}: one entry for the route, the native");
        let facet = mcp(&w, Some(&tok("bob")), call_body(1, "list_verbs", json!({}))).await;
        assert_eq!(
            entries(&facet["result"]["structuredContent"]),
            vec![false],
            "{b}: list_verbs agrees with discovery: {facet}"
        );
        // The isolation worker here registers no native, so only the in-process cell can see the native answer.
        if !process {
            let (s, _, body) = w.call("POST", "/act/vis-s:run", Some(&tok("bob")), &[], b"{}").await;
            assert_eq!(s, StatusCode::OK, "{b}: the native answers bob: {}", String::from_utf8_lossy(&body));
            assert_eq!(&body[..], b"native", "{b}: the dormant upload does not answer");
        }
        let (_, _, alice) = w.disc(Some(&tok("alice"))).await;
        assert_eq!(
            entries(&alice),
            vec![false],
            "{b}: the native is not alice's even though she stored the dormant record"
        );
    }
}

/// A paused lifecycle hook lists like an unpaused one: pausing changes hook firing, not listing.
async fn a_paused_hook_lists_like_an_unpaused_one() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let hooks =
            |r: BTreeSet<String>| -> BTreeSet<String> { r.into_iter().filter(|x| x.starts_with("vis-h:")).collect() };
        assert_eq!(
            hooks(w.all_routes(Some(&tok("bob"))).await),
            set(&["vis-h:onChange", "vis-h:onCreate"]),
            "{}: bob: public hooks, paused or not; the private paused one hidden",
            w.backend
        );
        assert_eq!(
            hooks(w.all_routes(Some(&tok("alice"))).await),
            set(&["vis-h:onChange", "vis-h:onCreate", "vis-h:onDelete"]),
            "{}: alice",
            w.backend
        );
    }
}

// ---- the isolation executor --------------------------------------------------------------

/// `ProcessExecutor::descriptors()` carries the parent registry's policy, so the filter decides the
/// same on the isolation backend as in-process.
async fn the_process_executor_descriptors_carry_the_parents_policy() {
    let (a, b) = (world(false, Cfg::default()), world(true, Cfg::default()));
    for who in [None, Some(tok("bob")), Some(tok("dave")), Some(tok("alice"))] {
        let t = who.as_deref();
        assert_eq!(a.all_routes(t).await, b.all_routes(t).await, "the two backends list the same verbs");
    }
    assert!(
        !b.core(Some(&tok("bob"))).await.contains("vis:private"),
        "process-isolation hides alice's private verb from bob"
    );
}

// ---- delegated tokens and operators ------------------------------------------------------

#[tokio::test]
async fn check8_to_9_invocation_shadowing_pausing_and_isolation() {
    crate::tests::test_support::run_async_cases!(
        invoking_a_hidden_verb_is_refused_never_answered_as_absent,
        a_composed_call_to_a_hidden_verb_is_a_refusal_not_an_absence,
        a_shadowed_native_and_its_upload_list_as_one_entry,
        a_paused_hook_lists_like_an_unpaused_one,
        the_process_executor_descriptors_carry_the_parents_policy,
    );
}

/// A delegated token lists exactly what its grant's subject lists (ADR-0139 D1), read-only or
/// write: listing is a `GET` that performs no act, so neither the grant's bound nor its surface
/// narrows it, and the actor sees no more than the subject can reach.
async fn a_delegated_token_lists_what_its_subject_lists() {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    use crate::tests::grants_tests::create;
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let router = crate::grants::test_router(&w.st);
        for (subject, expected) in [("alice", set(&CORE)), ("bob", set(&["vis:public", "vis:edge"]))] {
            for read_only in [true, false] {
                let g = create(&w.st, &tok(subject), "gina", json!({"read_only": read_only})).await;
                let id = g["id"].as_str().expect("grant id").to_string();
                let x = ok(xchg(&w.st, &id, &tok("gina"), ACCESS_TYPE).await);
                let at = x.json["access_token"].as_str().expect("access_token").to_string();
                let req = Request::builder()
                    .method("GET")
                    .uri("/.well-known/restact")
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {at}"))
                    .body(Body::empty())
                    .unwrap();
                let resp = router.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{b}: delegated discovery for {subject}");
                let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
                let v: Value = serde_json::from_slice(&bytes).unwrap();
                let got: BTreeSet<String> = v["verbs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["route"].as_str().unwrap().to_string())
                    .filter(|r| r.starts_with("vis:"))
                    .collect();
                assert_eq!(
                    got, expected,
                    "{b}: a read_only={read_only} delegated token on {subject}'s grant lists {subject}'s set"
                );
            }
        }
    }
}

/// An operator who does not own a verb gets no bypass: it is not listed, as `meta` is not readable.
async fn an_operator_who_is_not_the_owner_does_not_list_an_owner_only_verb() {
    for process in backends() {
        let w = world(process, Cfg { operator: true, ..Default::default() });
        let b = w.backend;
        let op = tok("op");
        let (s, _, _) = w.call("GET", "/act/vis:private/meta", Some(&op), &[], b"").await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{b}: precondition: the operator cannot read the verb's meta");
        let listed = w.core(Some(&op)).await;
        assert!(
            !listed.contains("vis:private"),
            "{b}: the operator must not list alice's owner-only verb; got {listed:?}"
        );
        assert_eq!(listed, set(&["vis:public", "vis:edge"]), "{b}: the operator lists what policy admits");
    }
}

// ---- the ownership marker (restact#222, feature verb-owned-by-caller) ----------------------

#[tokio::test]
async fn delegated_tokens_and_operators_visibility() {
    crate::tests::test_support::run_async_cases!(
        a_delegated_token_lists_what_its_subject_lists,
        an_operator_who_is_not_the_owner_does_not_list_an_owner_only_verb,
    );
}

const OWNED_TOKEN: &str = "verb-owned-by-caller";

/// The marker for `route` in a discovery-shaped `verbs` array: `None` when the entry is absent or
/// carries no boolean.
fn owned(verbs: &Value, route: &str) -> Option<bool> {
    verbs.as_array()?.iter().find(|e| e["route"] == route)?["ownedByCaller"].as_bool()
}

/// Every entry of a discovery-shaped `verbs` array carries a boolean beside `route` and `verb`.
fn assert_every_entry_has_a_boolean(verbs: &Value, ctx: &str) {
    let arr = verbs.as_array().expect("verbs");
    assert!(!arr.is_empty(), "{ctx}: precondition: the listing is not empty");
    for e in arr {
        assert!(e["ownedByCaller"].is_boolean(), "{ctx}: {} carries no boolean ownedByCaller: {e}", e["route"]);
        assert!(
            e["verb"].get("ownedByCaller").is_none(),
            "{ctx}: the marker is on the entry, never inside the verb descriptor: {e}"
        );
    }
}

/// Alice's public template and bob's literal shadow of one object, plus an ancestor-route verb of
/// carol's: a caller must be told the right bit for each listed route.
fn deploy_shadow_fixtures(w: &World) {
    let comp = crate::tests::link_at_deploy_tests::verb_component("");
    let put = |route: &str, owner: &str| {
        w.st.exec
            .deploy(route, &comp, opts(pol(owner, &["public"], &["public"]), &[], false))
            .unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
    };
    put("docs/{id}:render", "alice");
    put("docs/b1:render", "bob");
    put("docs:index", "carol");
}

async fn the_owned_by_caller_token_is_advertised_to_every_caller() {
    for process in backends() {
        let w = world(process, Cfg::default());
        for who in [None, Some(tok("alice")), Some(tok("bob"))] {
            let (s, _, v) = w.disc(who.as_deref()).await;
            assert_eq!(s, StatusCode::OK, "{}", w.backend);
            let feats: Vec<&str> =
                v["service"]["features"].as_array().expect("features").iter().filter_map(|f| f.as_str()).collect();
            assert!(feats.contains(&OWNED_TOKEN), "{}: {OWNED_TOKEN} missing from {feats:?}", w.backend);
        }
    }
}

/// Honouring `Idempotency-Key` is always on, so the token is in every caller's discovery.
async fn the_idempotency_key_token_is_advertised_to_every_caller() {
    for process in backends() {
        let w = world(process, Cfg::default());
        for who in [None, Some(tok("alice"))] {
            let (s, _, v) = w.disc(who.as_deref()).await;
            assert_eq!(s, StatusCode::OK, "{}", w.backend);
            let feats: Vec<&str> =
                v["service"]["features"].as_array().expect("features").iter().filter_map(|f| f.as_str()).collect();
            assert!(feats.contains(&"idempotency-key"), "{}: idempotency-key missing from {feats:?}", w.backend);
        }
    }
}

/// The marker is the caller's own bit: true on what she deployed, false on what another principal
/// deployed, whatever the verb's policy lets her do with it.
async fn owner_is_true_and_every_other_principal_is_false() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let (_, _, alice) = w.disc(Some(&tok("alice"))).await;
        assert_every_entry_has_a_boolean(&alice["verbs"], b);
        for r in CORE {
            assert_eq!(owned(&alice["verbs"], r), Some(true), "{b}: alice deployed {r}");
        }
        let (_, _, bob) = w.disc(Some(&tok("bob"))).await;
        assert_every_entry_has_a_boolean(&bob["verbs"], b);
        for r in ["vis:public", "vis:edge"] {
            assert_eq!(owned(&bob["verbs"], r), Some(false), "{b}: bob lists {r} but alice deployed it");
        }
        // Execute- and read-only access is not ownership.
        let (_, _, dave) = w.disc(Some(&tok("dave"))).await;
        assert_eq!(
            owned(&dave["verbs"], "vis:execonly"),
            Some(false),
            "{b}: dave may execute vis:execonly, it is still alice's"
        );
        let (_, _, erin) = w.disc(Some(&tok("erin"))).await;
        assert_eq!(
            owned(&erin["verbs"], "vis:readonly"),
            Some(false),
            "{b}: erin may read vis:readonly, it is still alice's"
        );
    }
}

/// An operator holding the reown policy owns only what it deployed.
async fn an_operator_does_not_own_what_it_did_not_deploy() {
    for process in backends() {
        let w = world(process, Cfg { operator: true, ..Default::default() });
        let (_, _, op) = w.disc(Some(&tok("op"))).await;
        assert_every_entry_has_a_boolean(&op["verbs"], w.backend);
        assert_eq!(owned(&op["verbs"], "vis:public"), Some(false), "{}: the operator owns nothing here", w.backend);
    }
}

/// The anonymous principal is shared, so it owns nothing: false under authentication, and false on
/// an open host where it deployed every verb.
async fn anonymous_is_never_an_owner_even_on_an_open_host() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let (_, _, anon) = w.disc(None).await;
        assert_every_entry_has_a_boolean(&anon["verbs"], w.backend);
        assert!(
            anon["verbs"].as_array().unwrap().iter().all(|e| e["ownedByCaller"] == false),
            "{}: anonymous under auth: {anon}",
            w.backend
        );

        let open = world(process, Cfg { open: true, ..Default::default() });
        let (_, _, doc) = open.disc(None).await;
        let verbs = doc["verbs"].as_array().expect("verbs");
        assert!(
            verbs.iter().any(|e| e["route"] == "vis:private"),
            "{}: precondition: the open host lists the anonymous-owned verb",
            open.backend
        );
        assert_every_entry_has_a_boolean(&doc["verbs"], open.backend);
        for e in verbs {
            assert_eq!(
                e["ownedByCaller"], false,
                "{}: the anonymous principal owns {} on an open host, and still reads false",
                open.backend, e["route"]
            );
        }
    }
}

/// A delegated token is the grant's subject: alice's grant marks alice's verbs true, bob's marks
/// them false. A read-only grant does not change the bit, and the actor's own subject is not used.
#[tokio::test]
async fn a_delegated_token_reports_the_grants_subject() {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    use crate::tests::grants_tests::create;
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        // The actor is the owner of a verb of her own, so a presenter-based answer would show it.
        w.st.exec
            .deploy(
                "vis-g:own",
                &crate::tests::link_at_deploy_tests::verb_component(""),
                opts(pol("gina", &["public"], &["public"]), &[], false),
            )
            .expect("deploy gina's verb");
        let router = crate::grants::test_router(&w.st);
        for (subject, vis_public) in [("alice", true), ("bob", false)] {
            for read_only in [true, false] {
                let g = create(&w.st, &tok(subject), "gina", json!({"read_only": read_only})).await;
                let id = g["id"].as_str().expect("grant id").to_string();
                let x = ok(xchg(&w.st, &id, &tok("gina"), ACCESS_TYPE).await);
                let at = x.json["access_token"].as_str().expect("access_token").to_string();
                let req = Request::builder()
                    .method("GET")
                    .uri("/.well-known/restact")
                    .header(header::HOST, "localhost")
                    .header(header::AUTHORIZATION, format!("Bearer {at}"))
                    .body(Body::empty())
                    .unwrap();
                let resp = router.clone().oneshot(req).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{b}: delegated discovery for {subject}");
                let v: Value =
                    serde_json::from_slice(&axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap()).unwrap();
                assert_every_entry_has_a_boolean(&v["verbs"], b);
                assert_eq!(
                    owned(&v["verbs"], "vis:public"),
                    Some(vis_public),
                    "{b}: read_only={read_only} grant on {subject}: vis:public"
                );
                assert_eq!(
                    owned(&v["verbs"], "vis-g:own"),
                    Some(false),
                    "{b}: the actor's own verb is not the subject's (read_only={read_only}, subject {subject})"
                );
            }
        }
    }
}

/// The marker follows each listed route, a shadow included: bob's literal `docs/b1:render` and
/// alice's template `docs/{id}:render` are two entries, each with its own owner's bit, and the
/// server lists every definition it would run for the caller (so a client applying resolution
/// finds the selected one), an ancestor-route verb of a third principal included.
async fn a_shadow_and_its_template_each_carry_their_owners_bit() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        deploy_shadow_fixtures(&w);
        let cases = [
            ("alice", (true, false, false)),
            ("bob", (false, true, false)),
            ("carol", (false, false, true)),
            ("dave", (false, false, false)),
        ];
        for (who, (tpl, shadow, anc)) in cases {
            let (_, _, v) = w.disc(Some(&tok(who))).await;
            assert_every_entry_has_a_boolean(&v["verbs"], b);
            assert_eq!(owned(&v["verbs"], "docs/{id}:render"), Some(tpl), "{b}: {who}: the template is alice's");
            assert_eq!(owned(&v["verbs"], "docs/b1:render"), Some(shadow), "{b}: {who}: the shadow is bob's");
            assert_eq!(owned(&v["verbs"], "docs:index"), Some(anc), "{b}: {who}: the ancestor-route verb is carol's");
        }
        // Anonymous is shown the same listing and owns none of it.
        let (_, _, anon) = w.disc(None).await;
        for r in ["docs/{id}:render", "docs/b1:render", "docs:index"] {
            assert_eq!(owned(&anon["verbs"], r), Some(false), "{b}: anonymous lists {r} and does not own it");
        }
    }
}

/// At most one entry per route: with a native and a stored upload at one pattern, discovery and
/// the facet's `list_verbs` list the native (the definition that runs) once, not owned by the caller.
async fn a_route_holding_a_native_and_a_stored_upload_lists_once_as_the_native() {
    for process in backends() {
        let w = world(process, Cfg { mcp: true, ..Default::default() });
        let b = w.backend;
        let (_, _, disc) = w.disc(Some(&tok("alice"))).await;
        let facet = mcp(&w, Some(&tok("alice")), call_body(1, "list_verbs", json!({}))).await;
        for (what, verbs) in
            [("discovery", &disc["verbs"]), ("list_verbs", &facet["result"]["structuredContent"]["verbs"])]
        {
            let mut seen = BTreeSet::new();
            for e in verbs.as_array().expect("verbs") {
                assert!(
                    seen.insert(e["route"].as_str().unwrap().to_string()),
                    "{b}: {what} lists {} more than once",
                    e["route"]
                );
            }
            let hits: Vec<&Value> = verbs.as_array().unwrap().iter().filter(|e| e["route"] == "vis-s:run").collect();
            assert_eq!(hits.len(), 1, "{b}: {what}: one entry for vis-s:run: {hits:?}");
            assert_ne!(
                hits[0]["verb"]["sourceMediaType"], "application/wasm",
                "{b}: {what}: the native is the entry that runs"
            );
            assert_eq!(
                hits[0]["ownedByCaller"], false,
                "{b}: {what}: the dormant upload's owner does not own the native"
            );
        }
    }
}

/// An entry the caller may only execute is still listed (the MUST): every public definition is
/// listed to a caller that owns none of them.
async fn every_definition_a_caller_may_run_is_listed_with_a_marker() {
    for process in backends() {
        let w = world(process, Cfg::default());
        deploy_shadow_fixtures(&w);
        let routes = w.all_routes(Some(&tok("dave"))).await;
        for r in ["docs/{id}:render", "docs/b1:render", "docs:index", "vis:public", "vis:edge", "vis:execonly"] {
            assert!(routes.contains(r), "{}: dave may run {r} and it is not listed: {routes:?}", w.backend);
        }
    }
}

/// The marker is the entry's, not the descriptor's: `meta`, `/openapi.json` and an object
/// representation never carry it, for the owner or anyone else.
async fn meta_openapi_and_object_representations_never_carry_the_marker() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        w.put_obj("alice", "vis-ws/1", &["public"]).await;
        for who in [None, Some(tok("alice")), Some(tok("bob"))] {
            let t = who.as_deref();
            let (s, _, body) = w.call("GET", "/act/vis:public/meta", t, &[], b"").await;
            assert_eq!(s, StatusCode::OK, "{b}: meta: {}", String::from_utf8_lossy(&body));
            assert!(!String::from_utf8_lossy(&body).contains("ownedByCaller"), "{b}: meta carries the marker");

            let (s, _, body) = w.call("GET", "/openapi.json", t, &[], b"").await;
            assert_eq!(s, StatusCode::OK, "{b}: openapi");
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains("x-restact-verb"), "{b}: precondition: the document carries verb descriptors");
            assert!(!text.contains("ownedByCaller"), "{b}: /openapi.json carries the marker");

            let (s, _, body) = w.call("GET", "/act/vis-ws/1", t, &[], b"").await;
            assert_eq!(s, StatusCode::OK, "{b}: object GET: {}", String::from_utf8_lossy(&body));
            assert!(
                !String::from_utf8_lossy(&body).contains("ownedByCaller"),
                "{b}: an object representation carries the marker"
            );
        }
        // The descriptors discovery nests under each entry stay byte-identical for two callers.
        let (_, _, a) = w.disc(Some(&tok("alice"))).await;
        let (_, _, bo) = w.disc(Some(&tok("bob"))).await;
        let verb_of = |d: &Value, r: &str| {
            d["verbs"].as_array().unwrap().iter().find(|e| e["route"] == r).map(|e| e["verb"].to_string())
        };
        assert_eq!(
            verb_of(&a, "vis:public"),
            verb_of(&bo, "vis:public"),
            "{b}: the descriptor is the same for every caller"
        );
    }
}

/// The /mcp facet's `list_verbs` returns the same `verbs` as discovery for the same caller,
/// markers included, so the two cannot drift.
async fn facet_list_verbs_carries_the_marker_like_discovery() {
    for process in backends() {
        let w = world(process, Cfg { mcp: true, ..Default::default() });
        let b = w.backend;
        deploy_shadow_fixtures(&w);
        for (who, token) in [("alice", Some(tok("alice"))), ("bob", Some(tok("bob"))), ("anonymous", None)] {
            let (_, _, disc) = w.disc(token.as_deref()).await;
            let facet = mcp(&w, token.as_deref(), call_body(1, "list_verbs", json!({}))).await;
            let listed = &facet["result"]["structuredContent"]["verbs"];
            assert_every_entry_has_a_boolean(listed, &format!("{b}: facet for {who}"));
            assert_eq!(listed, &disc["verbs"], "{b}: {who}: list_verbs equals the discovery verbs");
        }
        let facet = mcp(&w, Some(&tok("bob")), call_body(2, "list_verbs", json!({}))).await;
        let v = &facet["result"]["structuredContent"]["verbs"];
        assert_eq!(owned(v, "docs/b1:render"), Some(true), "{b}: bob's shadow");
        assert_eq!(owned(v, "docs/{id}:render"), Some(false), "{b}: alice's template");
    }
}

/// An operator's own deployment of a root-scope verb is true for that operator and false for everyone else.
async fn an_operators_own_verb_is_true_only_for_that_operator() {
    for process in backends() {
        let w = world(process, Cfg { operator: true, ..Default::default() });
        let b = w.backend;
        w.st.exec
            .deploy(
                ":visOp",
                &crate::tests::link_at_deploy_tests::verb_component(""),
                opts(pol("op", &["public"], &["public"]), &[], false),
            )
            .expect("deploy the operator's verb");
        for (who, want) in [("op", true), ("alice", false), ("bob", false)] {
            let (_, _, v) = w.disc(Some(&tok(who))).await;
            assert_eq!(owned(&v["verbs"], ":visOp"), Some(want), "{b}: {who} on the operator's root-scope verb");
        }
    }
}

/// The bit is read from the stored owner at each request, so a reown moves it: the old owner reads
/// false at once, and the new owner true only once it has written the code, declarations and props itself.
async fn the_bit_follows_a_reown() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let b = w.backend;
        let (_, _, before) = w.disc(Some(&tok("alice"))).await;
        assert_eq!(owned(&before["verbs"], "vis:public"), Some(true), "{b}: precondition: alice owns it");
        let moved = w.st.exec.reown("vis:public", "alice", "carol");
        assert!(moved.is_some_and(|r| r.is_ok()), "{b}: reown applied");
        for who in ["alice", "carol", "bob"] {
            let (_, _, v) = w.disc(Some(&tok(who))).await;
            assert_eq!(
                owned(&v["verbs"], "vis:public"),
                Some(false),
                "{b}: {who} right after the reown, before carol wrote anything"
            );
        }
        let comp = crate::tests::link_at_deploy_tests::verb_component("");
        let mut redeploy = opts(pol("carol", &["public"], &["public"]), &[], false);
        redeploy.deployed_by = Some("carol".into());
        w.st.exec.deploy("vis:public", &comp, redeploy).expect("carol redeploys");
        let wrote = w.st.exec.set_properties("vis:public", vec![], Some("carol".into()), None);
        assert!(wrote.is_some_and(|r| r.is_ok()), "{b}: carol writes the props");
        for (who, want) in [("alice", false), ("carol", true), ("bob", false)] {
            let (_, _, v) = w.disc(Some(&tok(who))).await;
            assert_eq!(owned(&v["verbs"], "vis:public"), Some(want), "{b}: {who} once carol wrote everything");
        }
    }
}

/// A new executor on the same durable store reports the same bits: the marker rests on the stored
/// owner record, not on anything the first executor held in memory.
async fn a_restart_keeps_the_bit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = fs_store(dir.path());
    let first = WasmtimeExecutor::new(store.clone()).expect("executor");
    deploy_fixtures(&first, "alice", false);
    // Drop every handle, then reopen from disk, so nothing the first run held in memory survives.
    drop(first);
    drop(store);
    let second: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(fs_store(dir.path())).expect("restarted executor"));
    let st = Arc::try_unwrap(crate::tests::http_tests::mk_state(second, Some(SECRET.to_vec()), Default::default()))
        .unwrap_or_else(|_| panic!("state already shared"));
    let w = World { backend: "fs-restart", st: Arc::new(st), _keep: Some(dir) };
    for (who, want) in [("alice", true), ("bob", false)] {
        let (_, _, v) = w.disc(Some(&tok(who))).await;
        assert_eq!(owned(&v["verbs"], "vis:public"), Some(want), "{who} after a restart");
    }
}

/// An entry is exactly the route, the verb and the marker: no subject, pairwise or real.
async fn the_marker_names_no_principal() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let (_, _, v) = w.disc(Some(&tok("bob"))).await;
        for e in v["verbs"].as_array().unwrap() {
            let keys: BTreeSet<&str> = e.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                ["ownedByCaller", "route", "verb"].into_iter().collect(),
                "{}: an entry is exactly route, verb and the marker: {e}",
                w.backend
            );
        }
    }
}

/// The x-restact schema models the entry and the document, and enumerates the token.
#[test]
fn the_schema_declares_the_entry_the_document_and_the_token() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let defs = &schema["$defs"];
    assert!(
        defs["featureToken"]["enum"].as_array().expect("featureToken enum").iter().any(|t| t == OWNED_TOKEN),
        "featureToken lacks {OWNED_TOKEN}"
    );
    let entry = &defs["discoveryVerbEntry"];
    assert_eq!(entry["properties"]["ownedByCaller"]["type"], "boolean", "discoveryVerbEntry: {entry}");
    assert_eq!(entry["additionalProperties"], false, "discoveryVerbEntry is strict");
    let required: BTreeSet<&str> =
        entry["required"].as_array().expect("required").iter().filter_map(|r| r.as_str()).collect();
    assert_eq!(
        required,
        ["route", "verb"].into_iter().collect(),
        "an entry from a server without the token still validates"
    );
    assert!(defs["discoveryDocument"]["properties"]["verbs"].is_object(), "discoveryDocument models the verbs array");
    assert!(defs["verb"]["properties"].get("ownedByCaller").is_none(), "the descriptor never declares the marker");
}

// ---- who put the code and declarations in place (restact#222) ------------------------------

#[tokio::test]
async fn ownership_marker_features_and_principals() {
    crate::tests::test_support::run_async_cases!(
        the_owned_by_caller_token_is_advertised_to_every_caller,
        the_idempotency_key_token_is_advertised_to_every_caller,
        owner_is_true_and_every_other_principal_is_false,
        an_operator_does_not_own_what_it_did_not_deploy,
        anonymous_is_never_an_owner_even_on_an_open_host,
    );
}

#[tokio::test]
async fn ownership_marker_delegation_shadows_and_surfaces() {
    crate::tests::test_support::run_async_cases!(
        a_shadow_and_its_template_each_carry_their_owners_bit,
        a_route_holding_a_native_and_a_stored_upload_lists_once_as_the_native,
        every_definition_a_caller_may_run_is_listed_with_a_marker,
        meta_openapi_and_object_representations_never_carry_the_marker,
        facet_list_verbs_carries_the_marker_like_discovery,
    );
}

#[tokio::test]
async fn ownership_marker_operator_reown_restart_and_privacy() {
    crate::tests::test_support::run_async_cases!(
        an_operators_own_verb_is_true_only_for_that_operator,
        the_bit_follows_a_reown,
        a_restart_keeps_the_bit,
        the_marker_names_no_principal,
    );
}
//
// The marker is true only when the caller owns the definition AND the latest write that changed its
// code, and the latest write that set each of its declarations and props, were the owner's. Every
// step goes over HTTP so each write is made by the principal it authenticated as. A grantee holds
// `write` through the verb's policy; implicit binding (the mk_state default) lets it act on a verb
// at an unbound route.

/// A valid verb component distinct per `n` (n anonymous core modules), so a replacement changes the hash.
fn wasm_n(n: usize) -> Vec<u8> {
    crate::tests::link_at_deploy_tests::verb_component(&"(core module) ".repeat(n))
}

impl World {
    async fn send(&self, method: &str, uri: &str, who: &str, ct: &str, body: Vec<u8>) -> (StatusCode, String) {
        self.send_bearer(method, uri, &tok(who), ct, body).await
    }

    async fn send_bearer(
        &self,
        method: &str,
        uri: &str,
        bearer: &str,
        ct: &str,
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from(body))
            .unwrap();
        let resp = crate::build_router(self.st.clone(), Vec::new()).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    async fn must(&self, what: &str, r: (StatusCode, String)) -> String {
        assert!(r.0.is_success(), "{}: {what}: {} {}", self.backend, r.0, r.1);
        r.1
    }

    /// `POST /act/modules`: a deployment by `who`, which sets every declaration it makes.
    async fn deploy_as(&self, who: &str, route: &str, extra: &str, wasm: Vec<u8>) {
        // A non-owner redeploy may not restate policy, so only the owner sends the `exec` shorthand.
        let exec = if who == "bob" { "" } else { "&exec=public" };
        let uri = format!("/act/modules?verb={route}&kind=action{exec}&wall_ms=30000{extra}");
        let r = self.send("POST", &uri, who, "application/wasm", wasm).await;
        self.must(&format!("{who} deploys {route}{extra}"), r).await;
    }

    async fn put_code_as(&self, who: &str, route: &str, wasm: Vec<u8>) {
        let r = self.send("PUT", &format!("/act/{route}/code"), who, "application/wasm", wasm).await;
        self.must(&format!("{who} PUT {route}/code"), r).await;
    }

    async fn put_props_as(&self, who: &str, route: &str) {
        let body = json!({"dataProperties": [{"name": "p"}]}).to_string().into_bytes();
        let r = self.send("PUT", &format!("/act/{route}/props"), who, "application/json", body).await;
        self.must(&format!("{who} PUT {route}/props"), r).await;
    }

    /// Alice opens `write` to bob and nothing else.
    async fn grant_bob_write(&self, route: &str) {
        let body = json!({"write": ["owner", "sub:bob"]}).to_string().into_bytes();
        let r = self.send("PUT", &format!("/act/{route}/policy"), "alice", "application/json", body).await;
        self.must(&format!("alice grants bob write on {route}"), r).await;
    }

    /// The sha of the first history entry written by `by`.
    async fn history_sha_by(&self, route: &str, by: &str) -> String {
        let h = self
            .must(
                "history",
                self.send("GET", &format!("/act/{route}/history"), "alice", "application/json", Vec::new()).await,
            )
            .await;
        let v: Value = serde_json::from_str(&h).expect("history json");
        v["history"]
            .as_array()
            .expect("history array")
            .iter()
            .find(|e| e["deployedBy"] == by)
            .unwrap_or_else(|| panic!("{}: no history entry by {by}: {h}", self.backend))["sha256"]
            .as_str()
            .expect("sha256")
            .to_string()
    }

    async fn rollback_as(&self, who: &str, route: &str, sha: &str) {
        let body = json!({"sha256": sha}).to_string().into_bytes();
        let r = self.send("POST", &format!("/act/{route}/rollback"), who, "application/json", body).await;
        self.must(&format!("{who} rolls {route} back"), r).await;
    }

    /// `who`'s marker on `route`.
    async fn bit(&self, who: &str, route: &str) -> Option<bool> {
        let (_, _, v) = self.disc(Some(&tok(who))).await;
        owned(&v["verbs"], route)
    }

    async fn expect_bit(&self, who: &str, route: &str, want: bool, when: &str) {
        assert_eq!(self.bit(who, route).await, Some(want), "{}: {who} on {route} {when}", self.backend);
    }

    /// alice's verb, deployed and opened to bob; the caller asserts the starting bit.
    async fn alices_verb(&self, tag: &str, name: &str) -> String {
        let route = format!("{tag}{name}:act");
        self.deploy_as("alice", &route, "", wasm_n(0)).await;
        self.grant_bob_write(&route).await;
        self.expect_bit(
            "alice",
            &route,
            true,
            "after she deploys it and opens write to bob (policy is not a code or declaration write)",
        )
        .await;
        route
    }
}

/// A grantee's code replacement turns the owner's bit false; the owner's own write turns it back.
async fn code_replaced_by_a_grantee(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "code").await;
    w.put_code_as("bob", &r, wasm_n(1)).await;
    w.expect_bit("alice", &r, false, "after bob replaced the code").await;
    w.expect_bit("bob", &r, false, "bob does not own it").await;
    w.deploy_as("alice", &r, "", wasm_n(2)).await;
    w.expect_bit("alice", &r, true, "after she redeployed new code").await;
    // Every code write counts, even one that changes nothing: the record is who wrote last, not who changed last.
    w.put_code_as("bob", &r, wasm_n(2)).await;
    w.expect_bit("alice", &r, false, "after bob sent a byte-identical PUT :verb/code").await;
    w.put_code_as("alice", &r, wasm_n(2)).await;
    w.expect_bit("alice", &r, true, "after her own byte-identical PUT :verb/code").await;
    // Redeploying the bytes bob left in place is the owner putting code in place.
    w.put_code_as("bob", &r, wasm_n(5)).await;
    w.expect_bit("alice", &r, false, "after bob replaced the code once more").await;
    w.deploy_as("alice", &r, "", wasm_n(5)).await;
    w.expect_bit("alice", &r, true, "after she redeployed bob's identical bytes through POST /act/modules").await;
    // A code-only replacement by the owner also takes the code back; the declarations were always hers.
    w.put_code_as("bob", &r, wasm_n(3)).await;
    w.expect_bit("alice", &r, false, "after bob replaced the code again").await;
    w.put_code_as("alice", &r, wasm_n(4)).await;
    w.expect_bit("alice", &r, true, "after her own PUT :verb/code").await;
}

/// Bob re-registers alice's identical bytes with a wider declaration: the hash triple is unchanged,
/// and the member is still false. A code-only write by alice leaves his declaration in place.
async fn declarations_set_by_a_grantee(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "decl").await;
    w.deploy_as("bob", &r, "&calls=conf:other", wasm_n(0)).await;
    w.expect_bit("alice", &r, false, "after bob redeployed her bytes with a wider call graph").await;
    w.put_code_as("alice", &r, wasm_n(1)).await;
    w.expect_bit("alice", &r, false, "after her code-only write: bob's declaration is still the latest").await;
    w.deploy_as("alice", &r, "", wasm_n(1)).await;
    w.expect_bit("alice", &r, true, "after she redeployed and set every declaration herself").await;
    // A description is a declaration too.
    w.deploy_as("bob", &r, "&description=changed-by-bob", wasm_n(1)).await;
    w.expect_bit("alice", &r, false, "after bob changed only the description").await;
    w.deploy_as("alice", &r, "", wasm_n(1)).await;
    w.expect_bit("alice", &r, true, "after she redeployed again").await;
}

/// Data-property declarations count: bob's `PUT :verb/props` flips the bit, alice's own restores it.
async fn props_written_by_a_grantee(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "props").await;
    w.put_props_as("bob", &r).await;
    w.expect_bit("alice", &r, false, "after bob declared a data property").await;
    w.put_props_as("alice", &r).await;
    w.expect_bit("alice", &r, true, "after she wrote the props herself").await;
}

/// A props write counts whether or not it changes anything: bob re-sending the declarations alice already
/// holds turns her bit false, and her own identical write turns it true again.
async fn props_rewritten_unchanged_by_a_grantee(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "propsame").await;
    w.put_props_as("alice", &r).await;
    w.expect_bit("alice", &r, true, "after she wrote the props").await;
    w.put_props_as("bob", &r).await;
    w.expect_bit("alice", &r, false, "after bob wrote the same props again").await;
    w.put_props_as("alice", &r).await;
    w.expect_bit("alice", &r, true, "after her own identical write").await;
}

/// A rollback is a write by whoever requests it.
async fn rollbacks(w: &World, tag: &str) {
    // Bob rolls back to alice's own earlier version.
    let a = w.alices_verb(tag, "rba").await;
    w.put_code_as("alice", &a, wasm_n(1)).await;
    w.expect_bit("alice", &a, true, "after her second version").await;
    let alices_first = w.history_sha_by(&a, "alice").await;
    w.rollback_as("bob", &a, &alices_first).await;
    w.expect_bit("alice", &a, false, "after bob rolled back to her own first version").await;

    // Alice rolls back to a version bob wrote.
    let b = w.alices_verb(tag, "rbb").await;
    w.put_code_as("bob", &b, wasm_n(1)).await;
    w.put_code_as("alice", &b, wasm_n(2)).await;
    w.put_code_as("bob", &b, wasm_n(3)).await;
    w.expect_bit("alice", &b, false, "while bob's version is current").await;
    let bobs = w.history_sha_by(&b, "bob").await;
    w.rollback_as("alice", &b, &bobs).await;
    w.expect_bit("alice", &b, true, "after she chose bob's earlier version with a rollback of her own").await;
    // Any rollback by bob is bob's write, whichever version it restores.
    let alices = w.history_sha_by(&b, "alice").await;
    w.rollback_as("bob", &b, &alices).await;
    w.expect_bit("alice", &b, false, "after bob rolled back, even to a version alice wrote").await;
}

/// A policy write is not a change to what the verb does.
async fn policy_writes_do_not_count(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "pol").await;
    let body = json!({"execute": ["public"], "write": ["owner", "sub:bob", "sub:dave"]}).to_string().into_bytes();
    w.must(
        "alice rewrites the policy",
        w.send("PUT", &format!("/act/{r}/policy"), "alice", "application/json", body).await,
    )
    .await;
    w.expect_bit("alice", &r, true, "after she rewrote the policy").await;
    w.put_code_as("bob", &r, wasm_n(1)).await;
    w.expect_bit("alice", &r, false, "precondition: bob's write flips it").await;
    let body = json!({"execute": ["public"], "write": ["owner", "sub:bob"]}).to_string().into_bytes();
    w.must(
        "alice narrows the policy",
        w.send("PUT", &format!("/act/{r}/policy"), "alice", "application/json", body).await,
    )
    .await;
    w.expect_bit("alice", &r, false, "a policy write by the owner does not undo bob's code").await;
}

/// A reown does not make the new owner the writer: carol owns it and reads false until she puts the
/// code and declarations in place herself.
async fn reown_is_not_a_write(w: &World, tag: &str) {
    let r = w.alices_verb(tag, "own").await;
    let moved = w.st.exec.reown(&r, "alice", "carol");
    assert!(moved.is_some_and(|m| m.is_ok()), "{}: reown applied", w.backend);
    w.expect_bit("carol", &r, false, "right after the reown: the code and declarations are alice's").await;
    w.expect_bit("alice", &r, false, "alice no longer owns it").await;
    w.deploy_as("carol", &r, "", wasm_n(1)).await;
    w.put_props_as("carol", &r).await;
    w.expect_bit("carol", &r, true, "after she redeployed and wrote the props").await;
}

async fn all_scenarios(w: &World, tag: &str) {
    code_replaced_by_a_grantee(w, tag).await;
    declarations_set_by_a_grantee(w, tag).await;
    props_written_by_a_grantee(w, tag).await;
    props_rewritten_unchanged_by_a_grantee(w, tag).await;
    rollbacks(w, tag).await;
    policy_writes_do_not_count(w, tag).await;
    reown_is_not_a_write(w, tag).await;
}

/// A world over a store, with no fixtures: the verbs are the test's own.
fn world_on(store: Arc<dyn Store>, backend: &'static str, keep: Keep) -> World {
    let exec: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(store).expect("executor"));
    let st = Arc::try_unwrap(crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default()))
        .unwrap_or_else(|_| panic!("state already shared"));
    World { backend, st: Arc::new(st), _keep: keep }
}

#[tokio::test]
async fn writer_attribution_grantee_writes_rollback_policy_and_reown() {
    for process in backends() {
        let w = world(process, Cfg::default());
        code_replaced_by_a_grantee(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        declarations_set_by_a_grantee(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        props_written_by_a_grantee(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        props_rewritten_unchanged_by_a_grantee(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        rollbacks(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        policy_writes_do_not_count(&w, &crate::tests::grants_tests::uniq("vo")).await;
        let w = world(process, Cfg::default());
        reown_is_not_a_write(&w, &crate::tests::grants_tests::uniq("vo")).await;
    }
}

/// The same scenarios over every store the host persists to (memory, filesystem, and PostgreSQL
/// when the feature and database are present), so the new records round-trip on each.
async fn the_writer_records_hold_on_every_store() {
    for b in crate::tests::grants_tests::backends() {
        let w = world_on(b.store.clone(), b.name, None);
        all_scenarios(&w, &crate::tests::grants_tests::uniq("vo")).await;
    }
}

fn fs_store(dir: &std::path::Path) -> Arc<dyn Store> {
    let fs = Arc::new(FsStore::open(crate::store::fs_store_root(dir)).expect("fs store"));
    fs.page_token_key(&[7u8; 32]).expect("page-token key");
    fs
}

/// A restart keeps the bit either way: a reopened store, not the same Arc, reports true for the owner's
/// own verb and false for the one bob changed.
async fn a_restart_keeps_the_writer_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (mine, his, theirs) = ("vorestartmine:act", "vorestartbob:act", "vorestartdecl:act");
    {
        let w = world_on(fs_store(dir.path()), "fs", None);
        for r in [mine, his, theirs] {
            w.deploy_as("alice", r, "", wasm_n(0)).await;
            w.grant_bob_write(r).await;
        }
        w.put_code_as("bob", his, wasm_n(1)).await;
        w.deploy_as("bob", theirs, "&calls=conf:other", wasm_n(0)).await;
        w.expect_bit("alice", mine, true, "before the restart").await;
        w.expect_bit("alice", his, false, "before the restart (bob's code)").await;
        w.expect_bit("alice", theirs, false, "before the restart (bob's declaration)").await;
    }
    let w = world_on(fs_store(dir.path()), "fs-restart", None);
    w.expect_bit("alice", mine, true, "after a restart").await;
    w.expect_bit("alice", his, false, "after a restart (bob's code)").await;
    w.expect_bit("alice", theirs, false, "after a restart (bob's declaration)").await;
}

/// A record that carries no declarations or props writer (installed by the host itself, or written
/// before the host kept them) is another principal's work: the owner reads false.
async fn a_record_with_no_declarations_or_props_writer_reads_false() {
    // Every field a record had before the writer records existed; anything else is stripped.
    const LEGACY: &[&str] = &[
        "route",
        "kind",
        "sha256",
        "fuel",
        "memory_bytes",
        "wall_clock_ms",
        "allowed_calls",
        "action_calls",
        "imports",
        "source_media_type",
        "created_at_unix",
        "owner",
        "read",
        "execute",
        "write",
        "granted_compose",
        "granted_data",
        "granted_event",
        "granted_llm",
        "http",
        "produces",
        "description",
        "requires",
        "input_schema",
        "output_schema",
        "source_sha256",
        "component",
        "data_properties",
        "runs_as_owner",
        "invoker_grant",
        "paused",
        "deployed_by",
        "first_deployed_at_unix",
        "code_deployed_at_unix",
        "history",
        "delegation",
    ];
    let dir = tempfile::tempdir().expect("tempdir");
    let route = "vooldrecord:act";
    {
        let w = world_on(fs_store(dir.path()), "fs", None);
        w.deploy_as("alice", route, "", wasm_n(0)).await;
        w.expect_bit("alice", route, true, "precondition: alice deployed it").await;
    }
    let manifest = crate::store::fs_store_root(dir.path()).join("deployments.json");
    let mut records: Vec<Value> =
        serde_json::from_slice(&std::fs::read(&manifest).expect("manifest")).expect("manifest json");
    let mut stripped = Vec::new();
    for rec in records.iter_mut().filter(|r| r["route"] == route) {
        let obj = rec.as_object_mut().expect("record object");
        let extra: Vec<String> = obj.keys().filter(|k| !LEGACY.contains(&k.as_str())).cloned().collect();
        for k in &extra {
            obj.remove(k);
        }
        stripped.extend(extra);
    }
    assert!(!stripped.is_empty(), "the record persists who set its declarations and props, beside deployed_by");
    std::fs::write(&manifest, serde_json::to_vec(&records).unwrap()).expect("rewrite manifest");
    let w = world_on(fs_store(dir.path()), "fs-old-record", None);
    w.expect_bit("alice", route, false, "on a record with no declarations or props writer").await;
}

/// A store read that fails on a write path is a refusal, never a creating write: otherwise a policy or
/// code write by the owner, landing during the fault, would record her as the writer of what a grantee put in place.
async fn a_failed_record_read_is_never_a_creating_write() {
    use crate::tests::fault_store_tests::FaultStore;
    for kind in ["policy", "code"] {
        let faulty = FaultStore::new(Arc::new(MemStore::new()));
        let store: Arc<dyn Store> = faulty.clone();
        let w = world_on(store, "mem-fault", None);
        let r = crate::tests::grants_tests::uniq(&format!("vofault{kind}"));
        let route = format!("{r}:act");
        w.deploy_as("alice", &route, "", wasm_n(0)).await;
        w.grant_bob_write(&route).await;
        w.put_code_as("bob", &route, wasm_n(1)).await;
        w.expect_bit("alice", &route, false, "after bob replaced the code").await;
        faulty.fail_deployment_read(&crate::registry::canonical_route(&route));
        let (status, body) = match kind {
            "policy" => {
                let b = json!({"execute": ["public"], "write": ["owner", "sub:bob"]}).to_string().into_bytes();
                w.send("PUT", &format!("/act/{route}/policy"), "alice", "application/json", b).await
            }
            _ => w.send("PUT", &format!("/act/{route}/code"), "alice", "application/wasm", wasm_n(2)).await,
        };
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{kind}: a failed read of the record refuses the write: {body}"
        );
        assert!(body.contains("unavailable"), "{kind}: {body}");
        faulty.heal();
        w.expect_bit("alice", &route, false, "after the refused write: nothing was recorded as hers").await;
    }
}

/// An access token that acts as `subject`, held by the actor gina (a grant the subject created for her).
async fn delegate_of(w: &World, subject: &str) -> String {
    use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
    let g = crate::tests::grants_tests::create(&w.st, &tok(subject), "gina", json!({"read_only": false})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = ok(xchg(&w.st, &id, &tok("gina"), ACCESS_TYPE).await);
    x.json["access_token"].as_str().expect("access_token").to_string()
}

/// A delegated token's write is its subject's: alice's delegate redeploying her verb is alice's write,
/// and bob's delegate doing the same is bob's.
#[tokio::test]
async fn a_delegated_write_is_the_grants_subjects() {
    for process in backends() {
        let w = world(process, Cfg::default());
        let r = w.alices_verb(&crate::tests::grants_tests::uniq("vo"), "deleg").await;
        let redeploy = |bearer: String, exec: &'static str, n: usize| {
            let uri = format!("/act/modules?verb={r}&kind=action{exec}&wall_ms=30000");
            let w = &w;
            async move { w.send_bearer("POST", &uri, &bearer, "application/wasm", wasm_n(n)).await }
        };
        let (alices, bobs) = (delegate_of(&w, "alice").await, delegate_of(&w, "bob").await);
        w.put_code_as("bob", &r, wasm_n(1)).await;
        w.expect_bit("alice", &r, false, "after bob replaced the code").await;
        let res = redeploy(alices, "&exec=public", 2).await;
        w.must("alice's delegate redeploys", res).await;
        w.expect_bit("alice", &r, true, "after her delegate redeployed it").await;
        let res = redeploy(bobs, "", 3).await;
        w.must("bob's delegate redeploys", res).await;
        w.expect_bit("alice", &r, false, "after bob's delegate redeployed it").await;
    }
}

fn js_runner() -> Option<String> {
    let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if p.exists() {
        return p.to_str().map(str::to_string);
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js_runner.wasm is unavailable");
    }
    eprintln!("  (skip) js_runner.wasm unavailable");
    None
}

const JS_A: &str = r#"function invoke(i){ return "a"; }"#;
const JS_B: &str = r#"function invoke(i){ return "b"; }"#;

/// The script tier records its writers like a component does: a grantee's code replacement turns the
/// bit false, the owner's policy write leaves it false, her own code write restores it, and a policy
/// write under a failed record read is refused.
async fn a_script_verbs_writers_follow_the_same_rule() {
    use crate::tests::fault_store_tests::FaultStore;
    let Some(runner) = js_runner() else { return };
    let faulty = FaultStore::new(Arc::new(MemStore::new()));
    let store: Arc<dyn Store> = faulty.clone();
    let w = world_on(store, "mem-js", None);
    crate::bootstrap::bootstrap_js_runner(&w.st, &runner);
    let route = format!("{}:act", crate::tests::grants_tests::uniq("vojs"));
    let deploy = format!("/act/modules?verb={route}&kind=action&exec=public&lang=text/javascript&wall_ms=30000");
    w.must("alice deploys the script", w.send("POST", &deploy, "alice", "text/javascript", JS_A.into()).await).await;
    w.grant_bob_write(&route).await;
    w.expect_bit("alice", &route, true, "after she deployed the script and opened write to bob").await;
    w.must(
        "bob replaces the script",
        w.send("PUT", &format!("/act/{route}/code"), "bob", "text/javascript", JS_B.into()).await,
    )
    .await;
    w.expect_bit("alice", &route, false, "after bob replaced the script").await;
    let policy = json!({"execute": ["public"], "write": ["owner", "sub:bob"]}).to_string().into_bytes();
    w.must(
        "alice rewrites the policy",
        w.send("PUT", &format!("/act/{route}/policy"), "alice", "application/json", policy.clone()).await,
    )
    .await;
    w.expect_bit("alice", &route, false, "after alice's policy write: it is not a code write").await;
    faulty.fail_deployment_read(&crate::registry::canonical_route(&route));
    let (status, body) = w.send("PUT", &format!("/act/{route}/policy"), "alice", "application/json", policy).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a failed read of the record refuses the script's policy write: {body}"
    );
    faulty.heal();
    w.expect_bit("alice", &route, false, "after the refused write").await;
    w.must(
        "alice puts the script back",
        w.send("PUT", &format!("/act/{route}/code"), "alice", "text/javascript", JS_A.into()).await,
    )
    .await;
    w.expect_bit("alice", &route, true, "after her own code write").await;
}

#[tokio::test]
async fn writer_attribution_stores_restart_legacy_and_faults() {
    crate::tests::test_support::run_async_cases!(
        the_writer_records_hold_on_every_store,
        a_restart_keeps_the_writer_records,
        a_record_with_no_declarations_or_props_writer_reads_false,
        a_failed_record_read_is_never_a_creating_write,
    );
}

#[tokio::test]
async fn writer_attribution_delegated_and_script_verbs() {
    crate::tests::test_support::run_async_cases!(a_script_verbs_writers_follow_the_same_rule,);
}
