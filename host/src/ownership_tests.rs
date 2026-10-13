//! ADR-0111 D1 (restact#254): ownership is fixed, on both planes.
//!
//! Every test loops over `grants_tests::backends()` (in-memory, filesystem, and
//! PostgreSQL when `RESTACT_DATABASE_URL` is set). Tests that need a JavaScript
//! verb skip with a note when the runner artifact is absent, and panic under
//! `RESTACT_REQUIRE_JS=1` (U2's `have_runner()` pattern, copied locally).
//!
//! Vacuity guard: a test that is intentionally green on `main` says so in its
//! doc comment as a **regression pin**; every other test fails on `main` at the
//! give-away step, which succeeds there.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::grants_tests::{backends, send, state_on, token};
use crate::store::Store;
use crate::AppState;

// ---- fixtures -------------------------------------------------------------

fn js_runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
}

/// True when the JS runner artifact exists. Panics under `RESTACT_REQUIRE_JS=1`
/// when it does not, so a lane that requires JS can never pass vacuously.
fn have_runner() -> bool {
    if js_runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner.wasm unavailable");
    }
    eprintln!("  (skip) js-runner.wasm unavailable");
    false
}

/// A JS-capable, auth-on state over `store`.
fn js_state_on(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = state_on(store);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

/// As `state_on`, but with no JWT secret configured (anonymous-open host).
fn anon_state_on(store: Arc<dyn Store>) -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

fn router(st: &Arc<AppState>) -> axum::Router {
    crate::grants::test_router(st)
}

/// Deploy a `text/javascript` source verb as `tok`; asserts 201.
async fn deploy_js(st: &Arc<AppState>, query: &str, tok: &str, src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/modules?{query}&lang=text/javascript"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let resp = router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "deploy {query} failed: {}",
        String::from_utf8_lossy(&bytes)
    );
}

/// A request with an exact raw body (for malformed or non-JSON-typed bodies).
async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    body: Option<Value>,
) -> crate::grants_tests::Resp {
    send(router(st), method, uri, tok, body).await
}

fn restact_code(r: &crate::grants_tests::Resp) -> String {
    r.json.get("restact_code").and_then(|c| c.as_str()).unwrap_or("").to_string()
}

fn owner_of(r: &crate::grants_tests::Resp) -> String {
    r.json.get("owner").and_then(|c| c.as_str()).unwrap_or("<none>").to_string()
}

/// Create `path` as `tok` with `{"k":"v"}` plus `extra` members; asserts 204.
async fn create_obj(st: &Arc<AppState>, path: &str, tok: &str, extra: Value) {
    let mut body = json!({"k": "v"});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    let r = call(st, "PUT", path, Some(tok), Some(body)).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "create {path}: {}", r.text);
}

async fn object_owner(st: &Arc<AppState>, path: &str, tok: &str) -> String {
    let r = call(st, "GET", &format!("{path}?meta=policy"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "{path}?meta=policy: {}", r.text);
    owner_of(&r)
}

async fn object_k(st: &Arc<AppState>, path: &str, tok: &str) -> String {
    let r = call(st, "GET", path, Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "GET {path}: {}", r.text);
    r.json.get("k").and_then(|c| c.as_str()).unwrap_or("<none>").to_string()
}

async fn verb_policy(st: &Arc<AppState>, route: &str, tok: &str) -> crate::grants_tests::Resp {
    let r = call(st, "GET", &format!("/v1/{route}/policy"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "GET {route}/policy: {}", r.text);
    r
}

const NOOP_JS: &str = r#"function invoke(i){ return "ok"; }"#;

// ---- object plane -----------------------------------------------------------

/// 1. The owner cannot give the object away.
#[tokio::test]
async fn own_object_owner_cannot_give_away() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, "/v1/o/1", &alice, json!({})).await;
        let r = call(&st, "PUT", "/v1/o/1", Some(&alice), Some(json!({"$owner": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        assert_eq!(restact_code(&r), "forbidden", "[{}] {}", be.name, r.text);
        assert_eq!(object_owner(&st, "/v1/o/1", &alice).await, "alice", "[{}]", be.name);
    }
}

/// 2. A refused give-away changes nothing else in the same write.
#[tokio::test]
async fn own_object_refused_give_away_changes_nothing() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, "/v1/o/2", &alice, json!({})).await;
        let r = call(&st, "PUT", "/v1/o/2", Some(&alice), Some(json!({"k": "changed", "$owner": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(object_k(&st, "/v1/o/2", &alice).await, "v", "[{}] k must keep its old value", be.name);
        assert_eq!(object_owner(&st, "/v1/o/2", &alice).await, "alice", "[{}]", be.name);
    }
}

/// 3. Restating the current owner is a no-op. Regression pin: green on `main`
/// (ADR-0111 D1 keeps it).
#[tokio::test]
async fn own_object_restating_current_owner_is_a_noop() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, "/v1/o/3", &alice, json!({})).await;
        let r = call(&st, "PUT", "/v1/o/3", Some(&alice), Some(json!({"k": "v2", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.text);
        assert_eq!(object_k(&st, "/v1/o/3", &alice).await, "v2", "[{}]", be.name);
        assert_eq!(object_owner(&st, "/v1/o/3", &alice).await, "alice", "[{}]", be.name);
        // The existing trim still applies.
        let r = call(&st, "PUT", "/v1/o/3", Some(&alice), Some(json!({"k": "v3", "$owner": " alice "}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] trimmed restate: {}", be.name, r.text);
        assert_eq!(object_k(&st, "/v1/o/3", &alice).await, "v3", "[{}]", be.name);
        assert_eq!(object_owner(&st, "/v1/o/3", &alice).await, "alice", "[{}]", be.name);
    }
}

/// 4. A non-owner write-manager is refused whatever value it sends. Regression
/// pin: green on `main`.
#[tokio::test]
async fn own_object_non_owner_refused_whatever_value() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        create_obj(&st, "/v1/o/4", &alice, json!({"$policy": {"write": ["owner", "sub:bob"]}})).await;
        for v in ["bob", "alice"] {
            let r = call(&st, "PUT", "/v1/o/4", Some(&bob), Some(json!({"$owner": v}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] bob names {v}: {}", be.name, r.text);
        }
        assert_eq!(object_owner(&st, "/v1/o/4", &alice).await, "alice", "[{}]", be.name);
    }
}

/// 5. An empty or non-string `$owner` is `400 invalid-input`. Regression pin:
/// green on `main`.
#[tokio::test]
async fn own_object_empty_or_non_string_owner_is_400() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, "/v1/o/5", &alice, json!({})).await;
        for bad in [json!(""), json!("  "), json!(1), json!(null), json!([])] {
            let r = call(&st, "PUT", "/v1/o/5", Some(&alice), Some(json!({"$owner": bad.clone()}))).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {bad}: {}", be.name, r.text);
            assert_eq!(restact_code(&r), "invalid-input", "[{}] {bad}: {}", be.name, r.text);
        }
    }
}

/// 6. An authenticated creating write that carries `$owner` is `403` and creates
/// nothing. Regression pin: green on `main`.
#[tokio::test]
async fn own_object_authenticated_create_with_owner_is_403() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        let r = call(&st, "PUT", "/v1/o/new", Some(&alice), Some(json!({"k": "v", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        let g = call(&st, "GET", "/v1/o/new", Some(&alice), None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{}] nothing may be created: {}", be.name, g.text);
    }
}

/// 7. On an anonymous-open host a creating write may restate `anonymous` but can
/// no longer assign a real subject. Red on `main`: the first write is `204`.
#[tokio::test]
async fn own_object_anonymous_create_cannot_assign_owner() {
    for be in backends() {
        let st = anon_state_on(be.store.clone());
        let r = call(&st, "PUT", "/v1/o/anon1", None, Some(json!({"k": "v", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] assigning alice: {}", be.name, r.text);
        let g = call(&st, "GET", "/v1/o/anon1", None, None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{}] nothing may be created: {}", be.name, g.text);
        let r = call(&st, "PUT", "/v1/o/anon2", None, Some(json!({"k": "v", "$owner": "anonymous"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] restating anonymous: {}", be.name, r.text);
    }
}

/// 8. A `client:` subject is refused as an object owner (#254 sequence 3, object
/// half).
#[tokio::test]
async fn own_object_client_subject_refused() {
    for be in backends() {
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, "/v1/o/8", &alice, json!({})).await;
        let r = call(&st, "PUT", "/v1/o/8", Some(&alice), Some(json!({"$owner": "client:abc123"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(object_owner(&st, "/v1/o/8", &alice).await, "alice", "[{}]", be.name);
    }
}

// ---- verb plane -------------------------------------------------------------

/// 9. A policy body naming a different owner is `403` and applies nothing.
#[tokio::test]
async fn own_verb_policy_owner_differs_is_403_and_nothing_applies() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, "verb=x/1:v&kind=action&exec=owner", &alice, NOOP_JS).await;
        let before = verb_policy(&st, "x/1:v", &alice).await;
        let r = call(
            &st,
            "PUT",
            "/v1/x/1:v/policy",
            Some(&alice),
            Some(json!({"owner": "bob", "execute": "public"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(restact_code(&r), "forbidden", "[{}] {}", be.name, r.text);
        let after = verb_policy(&st, "x/1:v", &alice).await;
        assert_eq!(owner_of(&after), "alice", "[{}]", be.name);
        assert_eq!(after.json, before.json, "[{}] nothing in the body may apply", be.name);
    }
}

/// 10. A policy body restating the current owner is a no-op for the owner member
/// and the rest of the body applies; GET-then-PUT round-trips. Regression pin:
/// green on `main`.
#[tokio::test]
async fn own_verb_policy_owner_equal_is_noop() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, "verb=x/10:v&kind=action&exec=owner", &alice, NOOP_JS).await;
        let r = call(
            &st,
            "PUT",
            "/v1/x/10:v/policy",
            Some(&alice),
            Some(json!({"owner": "alice", "execute": "public"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.text);
        let got = verb_policy(&st, "x/10:v", &alice).await;
        assert_eq!(owner_of(&got), "alice", "[{}]", be.name);
        assert_eq!(got.json["execute"], json!("public"), "[{}] execute must change: {}", be.name, got.text);
        // GET-then-PUT: the exact body round-trips.
        let r = call(&st, "PUT", "/v1/x/10:v/policy", Some(&alice), Some(got.json.clone())).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] round trip: {}", be.name, r.text);
        assert_eq!(verb_policy(&st, "x/10:v", &alice).await.json, got.json, "[{}]", be.name);
    }
}

/// 11. A present-but-non-string `owner` is `400 invalid-input` and the policy is
/// unchanged. Red on `main`: it is silently ignored (`204`).
#[tokio::test]
async fn own_verb_policy_owner_non_string_is_400() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, "verb=x/11:v&kind=action&exec=owner", &alice, NOOP_JS).await;
        let before = verb_policy(&st, "x/11:v", &alice).await;
        for bad in [json!(null), json!(1), json!([]), json!({})] {
            let r = call(
                &st,
                "PUT",
                "/v1/x/11:v/policy",
                Some(&alice),
                Some(json!({"owner": bad.clone(), "execute": "public"})),
            )
            .await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] owner={bad}: {}", be.name, r.text);
            assert_eq!(restact_code(&r), "invalid-input", "[{}] owner={bad}: {}", be.name, r.text);
            assert_eq!(
                verb_policy(&st, "x/11:v", &alice).await.json,
                before.json,
                "[{}] owner={bad}: policy must be unchanged",
                be.name
            );
        }
    }
}

/// 12. The owner comparison is exact: no trimming, no case folding.
#[tokio::test]
async fn own_verb_policy_owner_compare_is_exact() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, "verb=x/12:v&kind=action&exec=owner", &alice, NOOP_JS).await;
        for v in [" alice", "Alice"] {
            let r = call(&st, "PUT", "/v1/x/12:v/policy", Some(&alice), Some(json!({"owner": v}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] owner={v:?}: {}", be.name, r.text);
        }
        assert_eq!(owner_of(&verb_policy(&st, "x/12:v", &alice).await), "alice", "[{}]", be.name);
    }
}

/// 13. A `client:` subject is refused as a verb owner (#254 sequence 3, verb half).
#[tokio::test]
async fn own_verb_client_subject_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, "verb=x/13:v&kind=action&exec=owner", &alice, NOOP_JS).await;
        let r = call(&st, "PUT", "/v1/x/13:v/policy", Some(&alice), Some(json!({"owner": "client:abc123"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(owner_of(&verb_policy(&st, "x/13:v", &alice).await), "alice", "[{}]", be.name);
    }
}

// ---- the #254 sequences (JS runner required) --------------------------------

/// 14. Variant A: Bob's `runs_as=owner` verb cannot be given to Alice, and a
/// third party's invoke still runs as Bob.
#[tokio::test]
async fn own_254_variant_a_runs_as_owner_give_away_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(
            &st,
            "verb=bobw:act&kind=action&runs_as=owner&exec=public",
            &bob,
            r#"function invoke(i){ return caller.subject() || "anon"; }"#,
        )
        .await;
        let r = call(&st, "PUT", "/v1/bobw:act/policy", Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        // The "third party" is Alice: the verb still reports its deployer.
        let (s, body) = raw(&st, "POST", "/v1/bobw:act", &alice, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {body}", be.name);
        assert!(body.contains("bob") && !body.contains("alice"), "[{}] runs as bob, never alice: {body}", be.name);
    }
}

/// 15. Variant B: Bob's lifecycle hook cannot be given to Alice.
#[tokio::test]
async fn own_254_variant_b_hook_give_away_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(&st, "verb=bobw/{id}:onCreate&kind=action", &bob, NOOP_JS).await;
        let route = "bobw/%7Bid%7D:onCreate";
        let r = call(&st, "PUT", &format!("/v1/{route}/policy"), Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        assert_eq!(owner_of(&verb_policy(&st, route, &bob).await), "bob", "[{}]", be.name);
        // Alice holds no `manage` on it.
        let g = call(&st, "GET", &format!("/v1/{route}/policy"), Some(&alice), None).await;
        assert!(
            g.status == StatusCode::FORBIDDEN || g.status == StatusCode::NOT_FOUND,
            "[{}] alice must not read the policy: {} {}",
            be.name,
            g.status,
            g.text
        );
    }
}

/// 16. The stamp-free core of P2: a `runs_as=owner` verb cannot change hands in
/// either direction, while an unchanged re-save by each owner is `204` and each
/// verb still runs as its deployer. (The delegated sequence is pinned by U2's
/// tests when they un-ignore, ADR-0111 D8 item 1.)
#[tokio::test]
async fn own_p2_core_owned_runs_as_verb_cannot_change_hands() {
    if !have_runner() {
        return;
    }
    let who = r#"function invoke(i){ return caller.subject() || "anon"; }"#;
    for be in backends() {
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(&st, "verb=aw/1:act&kind=action&runs_as=owner&exec=public", &alice, who).await;
        deploy_js(&st, "verb=bw/1:act&kind=action&runs_as=owner&exec=public", &bob, who).await;
        let r = call(&st, "PUT", "/v1/aw/1:act/policy", Some(&alice), Some(json!({"owner": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] alice gives away: {}", be.name, r.text);
        let r = call(&st, "PUT", "/v1/bw/1:act/policy", Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] bob gives away: {}", be.name, r.text);
        // An unchanged re-save by each owner is a 204.
        for (route, tok) in [("aw/1:act", &alice), ("bw/1:act", &bob)] {
            let cur = verb_policy(&st, route, tok).await;
            let r = call(&st, "PUT", &format!("/v1/{route}/policy"), Some(tok), Some(cur.json)).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] re-save {route}: {}", be.name, r.text);
        }
        // Each verb still runs as its deployer, whoever invokes it.
        let (s, b) = raw(&st, "POST", "/v1/aw/1:act", &bob, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {b}", be.name);
        assert!(b.contains("alice") && !b.contains("bob"), "[{}] aw runs as alice: {b}", be.name);
        let (s, b) = raw(&st, "POST", "/v1/bw/1:act", &alice, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {b}", be.name);
        assert!(b.contains("bob") && !b.contains("alice"), "[{}] bw runs as bob: {b}", be.name);
    }
}
