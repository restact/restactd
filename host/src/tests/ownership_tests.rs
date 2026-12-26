//! ADR-0111 D1 (restact#254): ownership is fixed, on both planes.
//!
//! Every test loops over `grants_tests::backends()` (in-memory, filesystem, and
//! PostgreSQL when `RESTACT_DATABASE_URL` is set). Tests that need a JavaScript
//! verb skip with a note when the runner artifact is absent, and panic under
//! `RESTACT_REQUIRE_JS=1` (the `have_runner()` pattern, copied locally).
//!
//! Vacuity guard: a test that is intentionally green on `main` says so in its
//! doc comment as a **regression pin**; every other test fails on `main` at the
//! give-away step, which succeeds there.

#![allow(clippy::doc_lazy_continuation)]

use crate::store::AttrsExt;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::store::Store;
use crate::tests::grants_tests::{backends, send, state_on, token, uniq};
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
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

fn router(st: &Arc<AppState>) -> axum::Router {
    crate::grants::test_router(st)
}

/// Deploy a `text/javascript` source verb as `tok`; asserts 201. `wall_ms=30000`:
/// not a timing test; the 2 s default 504s on a loaded runner (restact#342).
async fn deploy_js(st: &Arc<AppState>, query: &str, tok: &str, src: &str) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{query}&lang=text/javascript&wall_ms=30000"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "text/javascript")
        .body(Body::from(src.to_string()))
        .unwrap();
    let resp = router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "deploy {query} failed: {}", String::from_utf8_lossy(&bytes));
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
) -> crate::tests::grants_tests::Resp {
    send(router(st), method, uri, tok, body).await
}

fn restact_code(r: &crate::tests::grants_tests::Resp) -> String {
    r.json.get("restact_code").and_then(|c| c.as_str()).unwrap_or("").to_string()
}

fn owner_of(r: &crate::tests::grants_tests::Resp) -> String {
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
    assert_eq!(r.status, StatusCode::CREATED, "create {path}: {}", r.text);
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

async fn verb_policy(st: &Arc<AppState>, route: &str, tok: &str) -> crate::tests::grants_tests::Resp {
    let r = call(st, "GET", &format!("/act/{route}/policy"), Some(tok), None).await;
    assert_eq!(r.status, StatusCode::OK, "GET {route}/policy: {}", r.text);
    r
}

const NOOP_JS: &str = r#"function invoke(i){ return "ok"; }"#;

// ---- object plane -----------------------------------------------------------

/// 1. The owner cannot give the object away.
async fn own_object_owner_cannot_give_away() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, &format!("/act/{o}/1"), &alice, json!({})).await;
        let r = call(&st, "PUT", &format!("/act/{o}/1"), Some(&alice), Some(json!({"$owner": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        assert_eq!(restact_code(&r), "forbidden", "[{}] {}", be.name, r.text);
        assert_eq!(object_owner(&st, &format!("/act/{o}/1"), &alice).await, "alice", "[{}]", be.name);
    }
}

/// 2. A refused give-away changes nothing else in the same write.
async fn own_object_refused_give_away_changes_nothing() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, &format!("/act/{o}/2"), &alice, json!({})).await;
        let r = call(&st, "PUT", &format!("/act/{o}/2"), Some(&alice), Some(json!({"k": "changed", "$owner": "bob"})))
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(object_k(&st, &format!("/act/{o}/2"), &alice).await, "v", "[{}] k must keep its old value", be.name);
        assert_eq!(object_owner(&st, &format!("/act/{o}/2"), &alice).await, "alice", "[{}]", be.name);
    }
}

/// 3. Restating the current owner is a no-op. Regression pin: green on `main`
/// (ADR-0111 D1 keeps it).
async fn own_object_restating_current_owner_is_a_noop() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, &format!("/act/{o}/3"), &alice, json!({})).await;
        let r =
            call(&st, "PUT", &format!("/act/{o}/3"), Some(&alice), Some(json!({"k": "v2", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.text);
        assert_eq!(object_k(&st, &format!("/act/{o}/3"), &alice).await, "v2", "[{}]", be.name);
        assert_eq!(object_owner(&st, &format!("/act/{o}/3"), &alice).await, "alice", "[{}]", be.name);
        // The existing trim still applies.
        let r =
            call(&st, "PUT", &format!("/act/{o}/3"), Some(&alice), Some(json!({"k": "v3", "$owner": " alice "}))).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] trimmed restate: {}", be.name, r.text);
        assert_eq!(object_k(&st, &format!("/act/{o}/3"), &alice).await, "v3", "[{}]", be.name);
        assert_eq!(object_owner(&st, &format!("/act/{o}/3"), &alice).await, "alice", "[{}]", be.name);
    }
}

/// 4. A non-owner write-manager is refused whatever value it sends. Regression
/// pin: green on `main`.
async fn own_object_non_owner_refused_whatever_value() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        create_obj(
            &st,
            &format!("/act/{o}/4"),
            &alice,
            json!({"$policy": {"read": ["public"], "write": ["owner", "sub:bob"]}}),
        )
        .await;
        for v in ["bob", "alice"] {
            let r = call(&st, "PUT", &format!("/act/{o}/4"), Some(&bob), Some(json!({"$owner": v}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] bob names {v}: {}", be.name, r.text);
        }
        assert_eq!(object_owner(&st, &format!("/act/{o}/4"), &alice).await, "alice", "[{}]", be.name);
    }
}

#[test]
fn own_object_owner_refused_restating_whatever_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        own_object_owner_cannot_give_away,
        own_object_refused_give_away_changes_nothing,
        own_object_restating_current_owner_is_a_noop,
        own_object_non_owner_refused_whatever_value,
    );
}

/// 5. An empty or non-string `$owner` is `400 invalid-input`. Regression pin:
/// green on `main`.
async fn own_object_empty_or_non_string_owner_is_400() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, &format!("/act/{o}/5"), &alice, json!({})).await;
        for bad in [json!(""), json!("  "), json!(1), json!(null), json!([])] {
            let r = call(&st, "PUT", &format!("/act/{o}/5"), Some(&alice), Some(json!({"$owner": bad.clone()}))).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] {bad}: {}", be.name, r.text);
            assert_eq!(restact_code(&r), "invalid-input", "[{}] {bad}: {}", be.name, r.text);
        }
    }
}

/// 6. An authenticated creating write that carries `$owner` is `403` and creates
/// nothing. Regression pin: green on `main`.
async fn own_object_authenticated_create_with_owner_is_403() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        let r =
            call(&st, "PUT", &format!("/act/{o}/new"), Some(&alice), Some(json!({"k": "v", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        let g = call(&st, "GET", &format!("/act/{o}/new"), Some(&alice), None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{}] nothing may be created: {}", be.name, g.text);
    }
}

/// 7. On an anonymous-open host a creating write may restate `anonymous` but can
/// no longer assign a real subject. Red on `main`: the first write is `204`.
async fn own_object_anonymous_create_cannot_assign_owner() {
    for be in backends() {
        let o = uniq("o");
        let st = anon_state_on(be.store.clone());
        let r = call(&st, "PUT", &format!("/act/{o}/anon1"), None, Some(json!({"k": "v", "$owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] assigning alice: {}", be.name, r.text);
        let g = call(&st, "GET", &format!("/act/{o}/anon1"), None, None).await;
        assert_eq!(g.status, StatusCode::NOT_FOUND, "[{}] nothing may be created: {}", be.name, g.text);
        let r =
            call(&st, "PUT", &format!("/act/{o}/anon2"), None, Some(json!({"k": "v", "$owner": "anonymous"}))).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] restating anonymous: {}", be.name, r.text);
    }
}

/// 8. A `client:` subject is refused as an object owner (#254 sequence 3, object
/// half).
async fn own_object_client_subject_refused() {
    for be in backends() {
        let o = uniq("o");
        let st = state_on(be.store.clone());
        let alice = token("alice");
        create_obj(&st, &format!("/act/{o}/8"), &alice, json!({})).await;
        let r = call(&st, "PUT", &format!("/act/{o}/8"), Some(&alice), Some(json!({"$owner": "client:abc123"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(object_owner(&st, &format!("/act/{o}/8"), &alice).await, "alice", "[{}]", be.name);
    }
}

#[test]
fn own_object_empty_authenticated_anonymous_client_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        own_object_empty_or_non_string_owner_is_400,
        own_object_authenticated_create_with_owner_is_403,
        own_object_anonymous_create_cannot_assign_owner,
        own_object_client_subject_refused,
    );
}

// ---- verb plane -------------------------------------------------------------

/// 9. A policy body naming a different owner is `403` and applies nothing.
async fn own_verb_policy_owner_differs_is_403_and_nothing_applies() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let x = uniq("x");
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, &format!("verb={x}/1:v&kind=action&exec=owner"), &alice, NOOP_JS).await;
        let before = verb_policy(&st, &format!("{x}/1:v"), &alice).await;
        let r = call(
            &st,
            "PUT",
            &format!("/act/{x}/1:v/policy"),
            Some(&alice),
            Some(json!({"owner": "bob", "execute": "public"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(restact_code(&r), "forbidden", "[{}] {}", be.name, r.text);
        let after = verb_policy(&st, &format!("{x}/1:v"), &alice).await;
        assert_eq!(owner_of(&after), "alice", "[{}]", be.name);
        assert_eq!(after.json, before.json, "[{}] nothing in the body may apply", be.name);
    }
}

/// 10. A policy body restating the current owner is a no-op for the owner member
/// and the rest of the body applies; GET-then-PUT round-trips. Regression pin:
/// green on `main`.
async fn own_verb_policy_owner_equal_is_noop() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let x = uniq("x");
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, &format!("verb={x}/10:v&kind=action&exec=owner"), &alice, NOOP_JS).await;
        let r = call(
            &st,
            "PUT",
            &format!("/act/{x}/10:v/policy"),
            Some(&alice),
            Some(json!({"owner": "alice", "execute": "public"})),
        )
        .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.text);
        let got = verb_policy(&st, &format!("{x}/10:v"), &alice).await;
        assert_eq!(owner_of(&got), "alice", "[{}]", be.name);
        assert_eq!(got.json["execute"], json!("public"), "[{}] execute must change: {}", be.name, got.text);
        // GET-then-PUT: the exact body round-trips.
        let r = call(&st, "PUT", &format!("/act/{x}/10:v/policy"), Some(&alice), Some(got.json.clone())).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] round trip: {}", be.name, r.text);
        assert_eq!(verb_policy(&st, &format!("{x}/10:v"), &alice).await.json, got.json, "[{}]", be.name);
    }
}

/// 11. A present-but-non-string `owner` is `400 invalid-input` and the policy is
/// unchanged. Red on `main`: it is silently ignored (`204`).
async fn own_verb_policy_owner_non_string_is_400() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let x = uniq("x");
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, &format!("verb={x}/11:v&kind=action&exec=owner"), &alice, NOOP_JS).await;
        let before = verb_policy(&st, &format!("{x}/11:v"), &alice).await;
        for bad in [json!(null), json!(1), json!([]), json!({})] {
            let r = call(
                &st,
                "PUT",
                &format!("/act/{x}/11:v/policy"),
                Some(&alice),
                Some(json!({"owner": bad.clone(), "execute": "public"})),
            )
            .await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] owner={bad}: {}", be.name, r.text);
            assert_eq!(restact_code(&r), "invalid-input", "[{}] owner={bad}: {}", be.name, r.text);
            assert_eq!(
                verb_policy(&st, &format!("{x}/11:v"), &alice).await.json,
                before.json,
                "[{}] owner={bad}: policy must be unchanged",
                be.name
            );
        }
    }
}

/// 12. The owner comparison is exact: no trimming, no case folding.
async fn own_verb_policy_owner_compare_is_exact() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let x = uniq("x");
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, &format!("verb={x}/12:v&kind=action&exec=owner"), &alice, NOOP_JS).await;
        for v in [" alice", "Alice"] {
            let r = call(&st, "PUT", &format!("/act/{x}/12:v/policy"), Some(&alice), Some(json!({"owner": v}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] owner={v:?}: {}", be.name, r.text);
        }
        assert_eq!(owner_of(&verb_policy(&st, &format!("{x}/12:v"), &alice).await), "alice", "[{}]", be.name);
    }
}

#[test]
fn own_verb_policy_owner_differs_equal_string_compare_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        own_verb_policy_owner_differs_is_403_and_nothing_applies,
        own_verb_policy_owner_equal_is_noop,
        own_verb_policy_owner_non_string_is_400,
        own_verb_policy_owner_compare_is_exact,
    );
}

/// 13. A `client:` subject is refused as a verb owner (#254 sequence 3, verb half).
async fn own_verb_client_subject_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let x = uniq("x");
        let st = js_state_on(be.store.clone());
        let alice = token("alice");
        deploy_js(&st, &format!("verb={x}/13:v&kind=action&exec=owner"), &alice, NOOP_JS).await;
        let r =
            call(&st, "PUT", &format!("/act/{x}/13:v/policy"), Some(&alice), Some(json!({"owner": "client:abc123"})))
                .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(owner_of(&verb_policy(&st, &format!("{x}/13:v"), &alice).await), "alice", "[{}]", be.name);
    }
}

// ---- the #254 sequences (JS runner required) --------------------------------

/// 14. Variant A: Bob's `runs_as=owner` verb cannot be given to Alice, and a
/// third party's invoke still runs as Bob.
async fn own_254_variant_a_runs_as_owner_give_away_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let bobw = uniq("bobw");
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(
            &st,
            &format!("verb={bobw}:act&kind=action&runs_as=owner&exec=public"),
            &bob,
            r#"function invoke(i){ return caller.subject() || "anon"; }"#,
        )
        .await;
        let r = call(&st, "PUT", &format!("/act/{bobw}:act/policy"), Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        // The "third party" is Alice: the verb still reports its deployer.
        let (s, body) = raw(&st, "POST", &format!("/act/{bobw}:act"), &alice, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {body}", be.name);
        let pw = |o: &str, c: &str| crate::tests::test_support::pw(be.store.as_ref(), o, c);
        assert!(
            body.contains(&pw("bob", "bob")) && !body.contains(&pw("bob", "alice")),
            "[{}] runs as bob (as bob's verb names him), never alice: {body}",
            be.name
        );
    }
}

/// 15. Variant B: Bob's lifecycle hook cannot be given to Alice.
async fn own_254_variant_b_hook_give_away_refused() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let bobw = uniq("bobw");
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(&st, &format!("verb={bobw}/{{id}}:onCreate&kind=action"), &bob, NOOP_JS).await;
        let route = &format!("{bobw}/%7Bid%7D:onCreate");
        let r = call(&st, "PUT", &format!("/act/{route}/policy"), Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] give-away: {}", be.name, r.text);
        assert_eq!(owner_of(&verb_policy(&st, route, &bob).await), "bob", "[{}]", be.name);
        // Alice holds no `manage` on it.
        let g = call(&st, "GET", &format!("/act/{route}/policy"), Some(&alice), None).await;
        assert!(
            g.status == StatusCode::FORBIDDEN || g.status == StatusCode::NOT_FOUND,
            "[{}] alice must not read the policy: {} {}",
            be.name,
            g.status,
            g.text
        );
    }
}

#[test]
fn own_verb_client_variant_hook_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        own_verb_client_subject_refused,
        own_254_variant_a_runs_as_owner_give_away_refused,
        own_254_variant_b_hook_give_away_refused,
    );
}

/// 16. The stamp-free core of P2: a `runs_as=owner` verb cannot change hands in
/// either direction, while an unchanged re-save by each owner is `204` and each
/// verb still runs as its deployer. (The delegated sequence is pinned in the delegation
/// tests, ADR-0111 D8 item 1.)
async fn own_p2_core_owned_runs_as_verb_cannot_change_hands() {
    if !have_runner() {
        return;
    }
    let who = r#"function invoke(i){ return caller.subject() || "anon"; }"#;
    for be in backends() {
        let (aw, bw) = (uniq("aw"), uniq("bw"));
        let st = js_state_on(be.store.clone());
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(&st, &format!("verb={aw}/1:act&kind=action&runs_as=owner&exec=public"), &alice, who).await;
        deploy_js(&st, &format!("verb={bw}/1:act&kind=action&runs_as=owner&exec=public"), &bob, who).await;
        let r = call(&st, "PUT", &format!("/act/{aw}/1:act/policy"), Some(&alice), Some(json!({"owner": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] alice gives away: {}", be.name, r.text);
        let r = call(&st, "PUT", &format!("/act/{bw}/1:act/policy"), Some(&bob), Some(json!({"owner": "alice"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] bob gives away: {}", be.name, r.text);
        // An unchanged re-save by each owner is a 204.
        for (route, tok) in [(&format!("{aw}/1:act"), &alice), (&format!("{bw}/1:act"), &bob)] {
            let cur = verb_policy(&st, route, tok).await;
            let r = call(&st, "PUT", &format!("/act/{route}/policy"), Some(tok), Some(cur.json)).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] re-save {route}: {}", be.name, r.text);
        }
        // Each verb still runs as its deployer, whoever invokes it.
        let (s, b) = raw(&st, "POST", &format!("/act/{aw}/1:act"), &bob, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {b}", be.name);
        let pw = |o: &str, c: &str| crate::tests::test_support::pw(be.store.as_ref(), o, c);
        assert!(
            b.contains(&pw("alice", "alice")) && !b.contains(&pw("alice", "bob")),
            "[{}] aw runs as alice: {b}",
            be.name
        );
        let (s, b) = raw(&st, "POST", &format!("/act/{bw}/1:act"), &alice, "").await;
        assert_eq!(s, StatusCode::OK, "[{}] {b}", be.name);
        assert!(b.contains(&pw("bob", "bob")) && !b.contains(&pw("bob", "alice")), "[{}] bw runs as bob: {b}", be.name);
    }
}

// ---- F1: a verb-created object has an owner; an ownerless one is never claimed -----
//
// restact#254 F1 (Task B review): a verb's bound `obj.set` creates an object with no
// `$owner`, and the next writer's merge then recorded THEM as owner. ADR-0111 D1 says no
// write changes ownership and an unowned object is owned by the anonymous identity, so
// (1) a verb-created object records an owner exactly as a foreign `set-at` does for the
// same frame, and (2) no write ever records an owner on an EXISTING ownerless object.
//
// Each test runs the verb-plane legs in both consistency modes (`atomic-invocation` off
// and on): the two commit paths are separate code (`persist_object_data` and
// `persist_atomic`). Legacy ownerless data is seeded straight into the store, since after
// the fix no request can produce it.

/// As `js_state_on`, with the executor's atomic-invocation mode chosen.
fn js_state_atomic(store: Arc<dyn Store>, atomic: bool) -> Arc<AppState> {
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

const TOUCH_JS: &str = r#"function invoke(i){ obj.set("k", "v"); return "ok"; }"#;

/// The stored `$owner` of `path`, read from the store (not the API), or None.
fn stored_owner(st: &Arc<AppState>, path: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of("$owner").map(String::from)
}

/// Seed `path` as legacy data: attributes but no `$owner`.
fn seed_ownerless(st: &Arc<AppState>, path: &str) {
    let mut m = std::collections::BTreeMap::new();
    m.insert("k".to_string(), serde_json::Value::from("legacy".to_string()));
    st.store.put_attrs(path, &m).expect("seed ownerless");
    assert_eq!(stored_owner(st, path), None, "fixture must be ownerless");
}

async fn invoke_as(st: &Arc<AppState>, route: &str, tok: &str) -> (StatusCode, String) {
    raw(st, "POST", &format!("/act/{route}"), tok, "").await
}

/// 17. An object CREATED by a verb's bound `obj.set` records the caller as owner, the
/// same principal a foreign `set-at` records for the same frame. Red on `main`: the bound
/// create stores no `$owner`.
async fn f1_bound_set_create_records_the_caller_as_owner() {
    if !have_runner() {
        return;
    }
    // A fresh store per (backend, mode) leg: the atomic leg must CREATE its objects.
    for atomic in [false, true] {
        for be in backends() {
            let (nn, sa) = (uniq("nn"), uniq("sa"));
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob) = (token("alice"), token("bob"));
            deploy_js(&st, &format!("verb={nn}/1:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
            deploy_js(
                &st,
                &format!("verb={sa}/1:touch&kind=action&exec=public"),
                &alice,
                &format!(r#"function invoke(i){{ obj.setAt("{nn}/2", "k", "v"); return "ok"; }}"#),
            )
            .await;
            assert_eq!(invoke_as(&st, &format!("{nn}/1:touch"), &bob).await.0, StatusCode::OK, "[{tag}] bound");
            assert_eq!(invoke_as(&st, &format!("{sa}/1:touch"), &bob).await.0, StatusCode::OK, "[{tag}] set-at");
            // Vacuity guard: both objects exist.
            assert!(!st.store.get_attrs(&format!("{nn}/1")).unwrap().is_empty(), "[{tag}] bound create stored nothing");
            assert!(
                !st.store.get_attrs(&format!("{nn}/2")).unwrap().is_empty(),
                "[{tag}] set-at create stored nothing"
            );
            assert_eq!(stored_owner(&st, &format!("{nn}/2")).as_deref(), Some("bob"), "[{tag}] set-at parity baseline");
            assert_eq!(
                stored_owner(&st, &format!("{nn}/1")).as_deref(),
                Some("bob"),
                "[{tag}] bound create must record the caller"
            );
        }
    }
}

/// 18. Under `runs_as=owner` the frame's principal is the deployer, so both a bound create
/// and a foreign `set-at` record the DEPLOYER, never the invoker. Red on `main`: the bound
/// create records nobody.
async fn f1_bound_set_create_under_runs_as_owner_records_the_deployer() {
    if !have_runner() {
        return;
    }
    // A fresh store per (backend, mode) leg: the atomic leg must CREATE its objects.
    for atomic in [false, true] {
        for be in backends() {
            let (nn, sa) = (uniq("nn"), uniq("sa"));
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob) = (token("alice"), token("bob"));
            deploy_js(&st, &format!("verb={nn}/1:touch&kind=action&runs_as=owner&exec=public"), &alice, TOUCH_JS).await;
            deploy_js(
                &st,
                &format!("verb={sa}/1:touch&kind=action&runs_as=owner&exec=public"),
                &alice,
                &format!(r#"function invoke(i){{ obj.setAt("{nn}/2", "k", "v"); return "ok"; }}"#),
            )
            .await;
            assert_eq!(invoke_as(&st, &format!("{nn}/1:touch"), &bob).await.0, StatusCode::OK, "[{tag}] bound");
            assert_eq!(invoke_as(&st, &format!("{sa}/1:touch"), &bob).await.0, StatusCode::OK, "[{tag}] set-at");
            assert!(!st.store.get_attrs(&format!("{nn}/1")).unwrap().is_empty(), "[{tag}] bound create stored nothing");
            assert_eq!(
                stored_owner(&st, &format!("{nn}/2")).as_deref(),
                Some("alice"),
                "[{tag}] set-at parity baseline"
            );
            assert_eq!(
                stored_owner(&st, &format!("{nn}/1")).as_deref(),
                Some("alice"),
                "[{tag}] bound create must record the deployer"
            );
        }
    }
}

#[test]
fn own_p2_core_create_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        own_p2_core_owned_runs_as_verb_cannot_change_hands,
        f1_bound_set_create_records_the_caller_as_owner,
        f1_bound_set_create_under_runs_as_owner_records_the_deployer,
    );
}

/// 19. A plain `PUT` to an EXISTING ownerless object never records the writer as owner
/// (the review's `rv_ownerless_object_claimed_by_plain_write`), and a later invoke of the
/// object's own verb by another principal still works. Red on `main`: Carol becomes owner.
async fn f1_plain_put_on_existing_ownerless_object_never_records_an_owner() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let nn = uniq("nn");
        for atomic in [false, true] {
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob, carol) = (token("alice"), token("bob"), token("carol"));
            deploy_js(&st, &format!("verb={nn}/3:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
            seed_ownerless(&st, &format!("{nn}/3"));
            // The give-away is still refused (unchanged behavior).
            let r = call(&st, "PUT", &format!("/act/{nn}/3"), Some(&carol), Some(json!({"$owner": "carol"}))).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "[{tag}] {}", r.text);
            // The plain write may or may not be admitted, but it must not be a server error
            // and must not record an owner.
            let r = call(&st, "PUT", &format!("/act/{nn}/3"), Some(&carol), Some(json!({"k": "mine"}))).await;
            assert!(!r.status.is_server_error(), "[{tag}] plain PUT: {} {}", r.status, r.text);
            assert_eq!(
                stored_owner(&st, &format!("{nn}/3")),
                None,
                "[{tag}] carol's plain PUT must not claim the object"
            );
            let (s, b) = invoke_as(&st, &format!("{nn}/3:touch"), &bob).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] bob must still invoke alice's verb: {b}");
            assert_eq!(object_k(&st, &format!("/act/{nn}/3"), &bob).await, "v", "[{tag}] the verb's write must land");
            assert_eq!(
                stored_owner(&st, &format!("{nn}/3")),
                None,
                "[{tag}] the verb's write must not claim it either"
            );
        }
    }
}

/// 20. A verb's foreign `set-at` onto an EXISTING ownerless object never records the verb's
/// principal (the review's `rv_ownerless_object_claimed_by_verb_set_at`); neither does a
/// bound `obj.set` onto one. Red on `main`: the foreign write stamps Carol.
async fn f1_verb_writes_on_existing_ownerless_object_never_record_an_owner() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let (nn, cm) = (uniq("nn"), uniq("cm"));
        for atomic in [false, true] {
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob, carol) = (token("alice"), token("bob"), token("carol"));
            deploy_js(&st, &format!("verb={nn}/4:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
            deploy_js(
                &st,
                &format!("verb={cm}/1:claim&kind=action&exec=public"),
                &carol,
                &format!(r#"function invoke(i){{ obj.setAt("{nn}/4", "k", "mine"); return "ok"; }}"#),
            )
            .await;
            seed_ownerless(&st, &format!("{nn}/4"));
            let (s, b) = invoke_as(&st, &format!("{cm}/1:claim"), &carol).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] carol's verb: {b}");
            // Vacuity guard: the foreign write actually landed.
            assert_eq!(st.store.get_attrs(&format!("{nn}/4")).unwrap().str_of("k"), Some("mine"), "[{tag}]");
            assert_eq!(stored_owner(&st, &format!("{nn}/4")), None, "[{tag}] carol's set-at must not claim the object");
            let (s, b) = invoke_as(&st, &format!("{nn}/4:touch"), &bob).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] bob must still invoke alice's verb: {b}");
            assert_eq!(st.store.get_attrs(&format!("{nn}/4")).unwrap().str_of("k"), Some("v"), "[{tag}]");
            assert_eq!(stored_owner(&st, &format!("{nn}/4")), None, "[{tag}] a bound write must not claim it either");
        }
    }
}

/// 21. The review's sequence end to end on a fresh object: Bob's invoke creates `nn/1` (Bob
/// owns it); Carol can neither seize it with a plain `PUT` nor with her own verb's `set-at`;
/// and Bob can still invoke Alice's verb afterwards. Red on `main`: Carol's writes succeed
/// and the object ends up Carol's.
async fn f1_review_seize_sequence_fails_on_a_verb_created_object() {
    if !have_runner() {
        return;
    }
    // A fresh store per (backend, mode) leg: the atomic leg must CREATE its objects.
    for atomic in [false, true] {
        for be in backends() {
            let (nn, cm) = (uniq("nn"), uniq("cm"));
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob, carol) = (token("alice"), token("bob"), token("carol"));
            deploy_js(&st, &format!("verb={nn}/1:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
            deploy_js(
                &st,
                &format!("verb={cm}/1:claim&kind=action&exec=public"),
                &carol,
                &format!(r#"function invoke(i){{ obj.setAt("{nn}/1", "k", "mine"); return "ok"; }}"#),
            )
            .await;
            assert_eq!(invoke_as(&st, &format!("{nn}/1:touch"), &bob).await.0, StatusCode::OK, "[{tag}]");
            assert!(!st.store.get_attrs(&format!("{nn}/1")).unwrap().is_empty(), "[{tag}] vacuity: object created");
            let r = call(&st, "PUT", &format!("/act/{nn}/1"), Some(&carol), Some(json!({"k": "mine"}))).await;
            assert!(r.status.is_client_error(), "[{tag}] carol's plain PUT must be refused: {} {}", r.status, r.text);
            let (s, b) = invoke_as(&st, &format!("{cm}/1:claim"), &carol).await;
            assert_ne!(s, StatusCode::OK, "[{tag}] carol's set-at must be refused: {b}");
            assert_eq!(st.store.get_attrs(&format!("{nn}/1")).unwrap().str_of("k"), Some("v"), "[{tag}]");
            assert_ne!(
                stored_owner(&st, &format!("{nn}/1")).as_deref(),
                Some("carol"),
                "[{tag}] carol must not own it"
            );
            let (s, b) = invoke_as(&st, &format!("{nn}/1:touch"), &bob).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] bob must still invoke alice's verb: {b}");
        }
    }
}

#[test]
fn f1_plain_existing_writes_seize_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        f1_plain_put_on_existing_ownerless_object_never_records_an_owner,
        f1_verb_writes_on_existing_ownerless_object_never_record_an_owner,
        f1_review_seize_sequence_fails_on_a_verb_created_object,
    );
}

// ---- F1 part 2: an ownerless object's `$policy` is owner-only, owner = anonymous ------
//
// ADR-0111: an unowned object "is owned by the anonymous identity". `check_object_write`
// used to skip the write gate entirely for an ownerless object, so any admitted writer
// could put `$policy.write=["owner"]` on legacy ownerless data and lock the rest out.
// Only the `$policy` write is gated here; ordinary data-member writes keep their
// first-writer semantics (test 19/20 pin that they are admitted and claim nothing).

/// 22. A non-anonymous caller's `$policy` write on an EXISTING ownerless object is refused
/// with 403 and nothing changes. Red before the fix: the write lands.
async fn f1_policy_write_on_ownerless_object_is_refused_for_a_named_caller() {
    for be in backends() {
        let nn = uniq("nn");
        let st = state_on(be.store.clone());
        let carol = token("carol");
        seed_ownerless(&st, &format!("{nn}/6"));
        let before = st.store.get_attrs(&format!("{nn}/6")).unwrap();
        let r = call(
            &st,
            "PUT",
            &format!("/act/{nn}/6"),
            Some(&carol),
            Some(json!({"$policy": {"write": ["owner"], "read": ["owner"]}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] {}", be.name, r.text);
        assert_eq!(st.store.get_attrs(&format!("{nn}/6")).unwrap(), before, "[{}] nothing may change", be.name);
        // The ordinary data-member write is unchanged: admitted, and claims nothing.
        let r = call(&st, "PUT", &format!("/act/{nn}/6"), Some(&carol), Some(json!({"k": "mine"}))).await;
        assert!(r.status.is_success(), "[{}] data write: {} {}", be.name, r.status, r.text);
        assert_eq!(stored_owner(&st, &format!("{nn}/6")), None, "[{}]", be.name);
        // Creation with a `$policy` (self-anchoring) is NOT an ownerless-object write.
        let r = call(
            &st,
            "PUT",
            &format!("/act/{nn}/7"),
            Some(&carol),
            Some(json!({"k": "v", "$policy": {"read": ["public"], "write": ["owner"]}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] creating write with $policy: {}", be.name, r.text);
        assert_eq!(stored_owner(&st, &format!("{nn}/7")).as_deref(), Some("carol"), "[{}]", be.name);
    }
}

/// 23. On an anonymous-open host the caller IS the anonymous identity, which owns an
/// ownerless object, so its `$policy` write is admitted.
async fn f1_policy_write_on_ownerless_object_is_admitted_for_the_anonymous_caller() {
    for be in backends() {
        let nn = uniq("nn");
        let st = anon_state_on(be.store.clone());
        seed_ownerless(&st, &format!("{nn}/8"));
        let r = call(
            &st,
            "PUT",
            &format!("/act/{nn}/8"),
            None,
            Some(json!({"$policy": {"read": ["public"], "write": ["owner"]}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] {}", be.name, r.text);
        assert!(
            st.store.get_attrs(&format!("{nn}/8")).unwrap().contains_key("$policy"),
            "[{}] policy recorded",
            be.name
        );
        assert_eq!(stored_owner(&st, &format!("{nn}/8")), None, "[{}] and still no owner recorded", be.name);
    }
}

/// 24. A BINARY `PUT` by a named caller on an EXISTING ownerless object lands the blob and
/// records no owner (the review's I2; restact#254 F1). Red when the
/// blob path stamps the caller on an existing ownerless object.
async fn f1_blob_put_on_existing_ownerless_object_never_records_an_owner() {
    for be in backends() {
        let nn = uniq("nn");
        let st = state_on(be.store.clone());
        let carol = token("carol");
        seed_ownerless(&st, &format!("{nn}/9"));
        let req = Request::builder()
            .method("PUT")
            .uri(format!("/act/{nn}/9"))
            .header(header::AUTHORIZATION, format!("Bearer {carol}"))
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .body(Body::from(vec![1u8, 2, 3]))
            .unwrap();
        let resp = router(&st).oneshot(req).await.expect("response");
        assert!(resp.status().is_success(), "[{}] blob PUT: {}", be.name, resp.status());
        let attrs = st.store.get_attrs(&format!("{nn}/9")).unwrap();
        assert!(attrs.contains_key("$blob"), "[{}] the blob must land (vacuity): {attrs:?}", be.name);
        assert_eq!(
            stored_owner(&st, &format!("{nn}/9")),
            None,
            "[{}] carol's blob PUT must not claim the object",
            be.name
        );
    }
}

#[test]
fn f1_policy_write_ownerless_existing_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        f1_policy_write_on_ownerless_object_is_refused_for_a_named_caller,
        f1_policy_write_on_ownerless_object_is_admitted_for_the_anonymous_caller,
        f1_blob_put_on_existing_ownerless_object_never_records_an_owner,
    );
}

/// 25. M6 (restact#254 F1 review, flipped by restact#276): a bearer whose `sub` is literally
/// "anonymous" used to verify, and the `$policy` owner-equality check then let it
/// re-policy an ownerless object (an absent owner resolves to the subject "anonymous",
/// ADR-0111).
/// The subject is now RESERVED: such a credential is refused `401` at authentication, so the
/// `$policy` write never reaches the object, which is unchanged. Control: another subject's
/// bearer authenticates (and is refused by the object's policy as a non-owner).
async fn f1_m6_bearer_with_sub_anonymous_is_refused() {
    for be in backends() {
        let nn = uniq("nn");
        let st = state_on(be.store.clone());
        seed_ownerless(&st, &format!("{nn}/10"));
        let before = st.store.get_attrs(&format!("{nn}/10")).unwrap();
        let c = call(
            &st,
            "PUT",
            &format!("/act/{nn}/10"),
            Some(&token("mallory")),
            Some(json!({"$policy": {"read": ["public"], "write": ["owner"]}})),
        )
        .await;
        assert_eq!(c.status, StatusCode::FORBIDDEN, "[{}] control: a non-owner's policy rewrite: {}", be.name, c.text);
        let r = call(
            &st,
            "PUT",
            &format!("/act/{nn}/10"),
            Some(&token("anonymous")),
            Some(json!({"$policy": {"read": ["public"], "write": ["owner"]}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "[{}] {}", be.name, r.text);
        assert_eq!(
            st.store.get_attrs(&format!("{nn}/10")).unwrap(),
            before,
            "[{}] the refused request changed the object",
            be.name
        );
    }
}

// ---- I-1 (whole-PR review of #283): legacy `$`-named property declarations ----------------
//
// F5 refuses NEW `$`-name declarations through `PUT .../props`, but a deployment record that
// already carries one (written before the upgrade) still governed data-plane writes of that
// reserved member: the declaration's ACL (default `write: owner`, resolved against the
// DECLARING VERB's owner) admitted a foreign caller's `$policy` rewrite of someone else's
// object, then the data write the old policy now allowed. a `$`-name is never
// resolved from a declaration, and such declarations are dropped when the registry loads.

fn seed_dollar_declarations(st: &Arc<AppState>, route: &str) {
    let rec = st.store.deployment(route).expect("read record").expect("deployment record");
    let mut v = serde_json::to_value(&rec).expect("record to json");
    v["data_properties"] = json!([
        {"name": "$policy", "scope": "instance", "acl": {"read": [], "write": []}},
        {"name": "$sys", "scope": "instance", "acl": {"read": [], "write": []}},
        {"name": "legit", "scope": "instance", "acl": {"read": [], "write": []}},
    ]);
    let rec: crate::store::DeploymentRecord = serde_json::from_value(v).expect("record from json");
    st.store.put_deployment(&rec).expect("seed legacy declarations");
}

/// Mallory (the declaring verb's owner) attacks alice's `lp/1` through a stored `$`-name
/// declaration. Red on the PR head: the `$policy` rewrite returns 204 (then the data write).
async fn assert_dollar_declarations_inert(st: &Arc<AppState>, lp: &str, tag: &str) {
    let (alice, mallory) = (token("alice"), token("mallory"));
    let before = st.store.get_attrs(&format!("{lp}/1")).unwrap();
    let r = call(
        st,
        "PUT",
        &format!("/act/{lp}/1"),
        Some(&mallory),
        Some(json!({"$policy": {"read": ["public"], "write": ["public"]}})),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "[{tag}] $policy rewrite via declaration: {}", r.text);
    let r = call(st, "PUT", &format!("/act/{lp}/1"), Some(&mallory), Some(json!({"k": "pwned"}))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "[{tag}] data write after refused policy rewrite: {}", r.text);
    // The second `$`-name is not resolved from its declaration either.
    let r = call(st, "PUT", &format!("/act/{lp}/1"), Some(&mallory), Some(json!({"$sys": "x"}))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{tag}] $sys via declaration: {}", r.text);
    assert_eq!(st.store.get_attrs(&format!("{lp}/1")).unwrap(), before, "[{tag}] nothing may change");
    // Alice's policy reads back unchanged, and alice still owns and can write her object.
    let r = call(st, "GET", &format!("/act/{lp}/1?meta=policy"), Some(&alice), None).await;
    assert_eq!(r.status, StatusCode::OK, "[{tag}] {}", r.text);
    assert_eq!(owner_of(&r), "alice", "[{tag}] {}", r.text);
    assert_eq!(r.json["write"], json!(["owner"]), "[{tag}] policy must read back unchanged: {}", r.text);
}

/// Legacy records carrying `$policy` / `$sys` declarations, seeded in the store (mem and fs;
/// postgres when `RESTACT_DATABASE_URL` is set), are inert after `reload_route` AND after a
/// fresh executor loads the registry from the store.
async fn i1_legacy_dollar_name_declarations_never_govern_data_writes() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let lp = uniq("lp");
        let st = js_state_on(be.store.clone());
        let (alice, mallory) = (token("alice"), token("mallory"));
        create_obj(&st, &format!("/act/{lp}/1"), &alice, json!({"$policy": {"read": ["public"], "write": ["owner"]}}))
            .await;
        deploy_js(&st, &format!("verb={lp}/{{id}}:v&kind=action&exec=public"), &mallory, NOOP_JS).await;
        // Control: the F5 API path stays closed, and mallory cannot rewrite alice's policy.
        let r = call(
            &st,
            "PUT",
            &format!("/act/{lp}/{{id}}:v/props"),
            Some(&mallory),
            Some(json!({"dataProperties": [{"name": "$policy"}]})),
        )
        .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{}] F5 control: {}", be.name, r.text);
        let r = call(
            &st,
            "PUT",
            &format!("/act/{lp}/1"),
            Some(&mallory),
            Some(json!({"$policy": {"read": ["public"], "write": ["public"]}})),
        )
        .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{}] control: {}", be.name, r.text);

        seed_dollar_declarations(&st, &format!("{lp}/{{id}}:v"));
        st.exec.reload_route(&format!("{lp}/{{id}}:v"));
        assert_dollar_declarations_inert(&st, &lp, &format!("{} reload_route", be.name)).await;

        // A fresh executor over the SAME store loads the registry from the seeded record.
        let st2 = js_state_on(be.store.clone());
        assert_dollar_declarations_inert(&st2, &lp, &format!("{} fresh load", be.name)).await;

        // REDEPLOY legs (re-review I-4): a redeploy re-inserts the stored record's
        // properties (`prior_props`) into the registry, bypassing the load-time drop.
        // Source path: mallory redeploys `lp/{id}:v`. Code path: a wasm verb `lp/{id}:w`
        // carrying the same legacy declarations is redeployed with different bytes.
        create_obj(&st, &format!("/act/{lp}/2"), &alice, json!({})).await;
        deploy_wasm(
            &st,
            &format!("verb={lp}/{{id}}:w&kind=action&exec=public"),
            &mallory,
            &crate::tests::link_at_deploy_tests::verb_component(""),
        )
        .await;
        seed_dollar_declarations(&st, &format!("{lp}/{{id}}:w"));
        st.exec.reload_route(&format!("{lp}/{{id}}:w"));
        deploy_js(&st, &format!("verb={lp}/{{id}}:v&kind=action&exec=public"), &mallory, NOOP_JS).await;
        assert_redeploy_inert(&st, &lp, &format!("{} source redeploy", be.name), &format!("{lp}/{{id}}:v")).await;
        deploy_wasm(
            &st,
            &format!("verb={lp}/{{id}}:w&kind=action&exec=public"),
            &mallory,
            &crate::tests::link_at_deploy_tests::verb_component("(core module)"),
        )
        .await;
        assert_redeploy_inert(&st, &lp, &format!("{} code redeploy", be.name), &format!("{lp}/{{id}}:w")).await;
    }
}

async fn deploy_wasm(st: &Arc<AppState>, query: &str, tok: &str, bytes: &[u8]) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{query}"))
        .header(header::AUTHORIZATION, format!("Bearer {tok}"))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(bytes.to_vec()))
        .unwrap();
    let resp = router(st).oneshot(req).await.expect("response");
    let status = resp.status();
    let b = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "deploy {query}: {}", String::from_utf8_lossy(&b));
}

fn collect_names(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if let Some(n) = m.get("name").and_then(|n| n.as_str()) {
                out.push(n.to_string());
            }
            m.values().for_each(|c| collect_names(c, out));
        }
        Value::Array(a) => a.iter().for_each(|c| collect_names(c, out)),
        _ => {}
    }
}

/// After a redeploy: the attack stays closed, no inherited `$policy` leaks into a
/// sibling's representation, and `GET .../props` lists no `$`-named declaration.
async fn assert_redeploy_inert(st: &Arc<AppState>, lp: &str, tag: &str, verb_route: &str) {
    assert_dollar_declarations_inert(st, lp, tag).await;
    let alice = token("alice");
    let r = call(st, "GET", &format!("/act/{lp}/2"), Some(&alice), None).await;
    assert_eq!(r.status, StatusCode::OK, "[{tag}] {}", r.text);
    assert!(
        r.json.get("$policy").is_none(),
        "[{tag}] a legacy $policy declaration must not be inherited into lp/2: {}",
        r.text
    );
    let r = call(st, "GET", &format!("/act/{verb_route}/props"), Some(&token("mallory")), None).await;
    assert_eq!(r.status, StatusCode::OK, "[{tag}] props: {}", r.text);
    let mut names = Vec::new();
    collect_names(&r.json, &mut names);
    assert!(
        names.iter().all(|n| !n.starts_with('$')),
        "[{tag}] GET props lists a $-named declaration {names:?}: {}",
        r.text
    );
}

// ---- restact#375: a data-member write to an ownerless object under a governed anchor --------
//
// `data_member_object_grant` admits any write to an object with no `$owner`. ADR-0111 says an
// unowned object is owned by `anonymous`, and ADR-0062 says a governing anchor's `$policy`
// governs the whole subtree absolutely, so an ownerless descendant of an anchor whose `write`
// admits only alice must refuse bob's data-member write. Legacy ownerless data is seeded
// straight into the store (after ADR-0111 no request can produce it).

/// An auth-on state over `store` with prefix-inherited policy (ADR-0062) enabled and the
/// JS runner loaded when present.
fn governed_state_on(store: Arc<dyn Store>) -> Arc<AppState> {
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(true);
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.policy_inheritance = true;
    let st = Arc::new(st);
    if js_runner_path().exists() {
        crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    }
    st
}

/// Seed the governed anchor `ws` (owned by alice, write admits only alice) and the
/// ownerless descendant `ws/x`.
fn seed_governed_ownerless(st: &Arc<AppState>, ws: &str) {
    let mut a = std::collections::BTreeMap::new();
    a.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
    a.insert(
        "$policy".to_string(),
        serde_json::Value::from(
            r#"{"read":["public"],"write":["sub:alice"],"delete":["owner"],"inherit":true}"#.to_string(),
        ),
    );
    st.store.put_attrs(ws, &a).expect("seed anchor");
    seed_ownerless(st, &format!("{ws}/x"));
}

fn k_of(st: &Arc<AppState>, path: &str) -> Option<String> {
    st.store.get_attrs(path).expect("get_attrs").str_of("k").map(String::from)
}

/// Data plane: bob's `PUT` of a data member onto the ownerless `ws/x` is refused and the
/// object is unchanged; alice's identical write is admitted (control).
async fn s375_data_plane_write_to_ownerless_object_honours_the_anchors_write_policy() {
    for be in backends() {
        let ws = uniq("ws");
        let n = be.name;
        let st = governed_state_on(be.store.clone());
        seed_governed_ownerless(&st, &ws);
        let (alice, bob) = (token("alice"), token("bob"));
        let before = st.store.get_attrs(&format!("{ws}/x")).unwrap();
        let r = call(&st, "PUT", &format!("/act/{ws}/x"), Some(&bob), Some(json!({"k": "bob"}))).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] bob's write must be refused: {}", r.text);
        assert_eq!(st.store.get_attrs(&format!("{ws}/x")).unwrap(), before, "[{n}] ws/x must be unchanged");
        let r = call(&st, "PUT", &format!("/act/{ws}/x"), Some(&alice), Some(json!({"k": "alice"}))).await;
        assert!(r.status.is_success(), "[{n}] control: alice's write: {} {}", r.status, r.text);
        assert_eq!(k_of(&st, &format!("{ws}/x")).as_deref(), Some("alice"), "[{n}] control: alice's write landed");
        assert_eq!(stored_owner(&st, &format!("{ws}/x")), None, "[{n}] and claimed nothing");
    }
}

#[test]
fn f1_m6_bearer_dollar_plane_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        f1_m6_bearer_with_sub_anonymous_is_refused,
        i1_legacy_dollar_name_declarations_never_govern_data_writes,
        s375_data_plane_write_to_ownerless_object_honours_the_anchors_write_policy,
    );
}

/// Verb plane: bob's verb writes `ws/x` through a foreign `set-at` and through a bound
/// `set`; both are refused and the object is unchanged. Alice's verbs are the control.
async fn s375_verb_write_to_ownerless_object_honours_the_anchors_write_policy() {
    if !have_runner() {
        return;
    }
    for atomic in [false, true] {
        for be in backends() {
            let (bx, ws, ax) = (uniq("bx"), uniq("ws"), uniq("ax"));
            let tag = format!("{} atomic={atomic}", be.name);
            let mut exec = crate::wasm_exec::WasmtimeExecutor::new(be.store.clone()).expect("executor");
            exec.set_atomic_invocation(atomic);
            exec.set_policy_inheritance(true);
            let st = crate::tests::http_tests::mk_state(
                Arc::new(exec),
                Some(crate::tests::grants_tests::SECRET.to_vec()),
                Default::default(),
            );
            let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
            st.store = be.store.clone();
            st.policy_inheritance = true;
            let st = Arc::new(st);
            crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
            seed_governed_ownerless(&st, &ws);
            let (alice, bob) = (token("alice"), token("bob"));
            // Each verb is deployed by its caller so the verb itself is permitted.
            deploy_js(
                &st,
                &format!("verb={bx}/1:setat&kind=action&exec=public"),
                &bob,
                &format!(r#"function invoke(i){{ obj.setAt("{ws}/x", "k", "bob"); return "ok"; }}"#),
            )
            .await;
            deploy_js(
                &st,
                &format!("verb={ws}/x:touch&kind=action&exec=public"),
                &bob,
                r#"function invoke(i){ obj.set("k", "bob"); return "ok"; }"#,
            )
            .await;
            deploy_js(
                &st,
                &format!("verb={ax}/1:setat&kind=action&exec=public"),
                &alice,
                &format!(r#"function invoke(i){{ obj.setAt("{ws}/x", "k", "alice"); return "ok"; }}"#),
            )
            .await;
            let before = st.store.get_attrs(&format!("{ws}/x")).unwrap();
            let (s, b) = invoke_as(&st, &format!("{bx}/1:setat"), &bob).await;
            assert_ne!(s, StatusCode::OK, "[{tag}] bob's set-at must be refused: {b}");
            assert!(!s.is_server_error(), "[{tag}] set-at: {s} {b}");
            assert_eq!(st.store.get_attrs(&format!("{ws}/x")).unwrap(), before, "[{tag}] set-at changed ws/x");
            let (s, b) = invoke_as(&st, &format!("{ws}/x:touch"), &bob).await;
            assert_ne!(s, StatusCode::OK, "[{tag}] bob's bound set must be refused: {b}");
            assert!(!s.is_server_error(), "[{tag}] bound set: {s} {b}");
            assert_eq!(st.store.get_attrs(&format!("{ws}/x")).unwrap(), before, "[{tag}] bound set changed ws/x");
            let (s, b) = invoke_as(&st, &format!("{ax}/1:setat"), &alice).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] control: alice's set-at: {b}");
            assert_eq!(
                k_of(&st, &format!("{ws}/x")).as_deref(),
                Some("alice"),
                "[{tag}] control: alice's write landed"
            );
        }
    }
}

// ---- restact#375 (review round): the bound path itself, exact refusals, and edge cases ------

/// A governed state (policy inheritance on) with the bound-set path exercised under `atomic`
/// and optionally RESTACT_GOVERNED_CREATION.
fn gov_verb_state(store: Arc<dyn Store>, atomic: bool, governed_creation: bool) -> Arc<AppState> {
    let mut exec = crate::wasm_exec::WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_atomic_invocation(atomic);
    exec.set_policy_inheritance(true);
    exec.set_governed_creation(governed_creation);
    let st = crate::tests::http_tests::mk_state(
        Arc::new(exec),
        Some(crate::tests::grants_tests::SECRET.to_vec()),
        Default::default(),
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.policy_inheritance = true;
    let st = Arc::new(st);
    crate::bootstrap::bootstrap_js_runner(&st, js_runner_path().to_str().unwrap());
    st
}

/// Give the verb deployed at `route` a declared, public-write instance property `dk`.
fn declare_dk(st: &Arc<AppState>, route: &str) {
    let rec = st.store.deployment(route).expect("read record").expect("deployment record");
    let mut v = serde_json::to_value(&rec).expect("record to json");
    v["data_properties"] =
        json!([{"name": "dk", "scope": "instance", "acl": {"read": ["public"], "write": ["public"]}}]);
    let rec: crate::store::DeploymentRecord = serde_json::from_value(v).expect("record from json");
    st.store.put_deployment(&rec).expect("seed declaration");
    st.exec.reload_route(route);
}

fn seed_anchor(st: &Arc<AppState>, ws: &str, policy: &str) {
    let mut a = std::collections::BTreeMap::new();
    a.insert("$owner".to_string(), serde_json::Value::from("alice".to_string()));
    a.insert("$policy".to_string(), serde_json::Value::from(policy.to_string()));
    st.store.put_attrs(ws, &a).expect("seed anchor");
}

fn is_forbidden(s: StatusCode, b: &str) -> bool {
    s == StatusCode::FORBIDDEN && b.contains("\"restact_code\":\"forbidden\"")
}

/// The bound path, undeclared and declared members: bob is refused with exactly `403
/// forbidden` (no "forbidden: forbidden:" doubling, no "create"), alice's own bound write
/// lands and claims nothing. Every backend, both consistency modes.
async fn s375_bound_set_refusal_is_exact_and_the_allowed_caller_lands() {
    if !have_runner() {
        return;
    }
    for atomic in [false, true] {
        for be in backends() {
            let ws = uniq("ws");
            let tag = format!("{} atomic={atomic}", be.name);
            let st = gov_verb_state(be.store.clone(), atomic, false);
            seed_governed_ownerless(&st, &ws);
            let (alice, bob) = (token("alice"), token("bob"));
            for (route, member) in [(&format!("{ws}/{{id}}:undecl"), "k"), (&format!("{ws}/{{id}}:decl"), "dk")] {
                let src = format!(r#"function invoke(i){{ obj.set("{member}", "w"); return "ok"; }}"#);
                deploy_js(&st, &format!("verb={route}&kind=action&exec=public"), &alice, &src).await;
                if member == "dk" {
                    declare_dk(&st, route);
                }
                let name = route.replace("{id}", "x");
                let before = st.store.get_attrs(&format!("{ws}/x")).unwrap();
                let (s, b) = invoke_as(&st, &name, &bob).await;
                assert!(is_forbidden(s, &b), "[{tag}] bob {member}: {s} {b}");
                assert!(!b.contains("forbidden: forbidden") && !b.contains("create"), "[{tag}] message: {b}");
                assert_eq!(st.store.get_attrs(&format!("{ws}/x")).unwrap(), before, "[{tag}] {member} changed ws/x");
                let (s, b) = invoke_as(&st, &name, &alice).await;
                assert_eq!(s, StatusCode::OK, "[{tag}] alice {member}: {b}");
                assert_eq!(
                    st.store.get_attrs(&format!("{ws}/x")).unwrap().str_of(member),
                    Some("w"),
                    "[{tag}] alice's bound {member} must land"
                );
                assert_eq!(stored_owner(&st, &format!("{ws}/x")), None, "[{tag}] and claim nothing");
            }
        }
    }
}

/// The anchor's `owner` matcher is the ANCHOR's owner: with `write:["owner"]` on an anchor
/// alice owns, alice may write an ownerless descendant and bob may not.
async fn s375_owner_matcher_means_the_anchors_owner() {
    if !have_runner() {
        return;
    }
    for be in backends() {
        let ws = uniq("ws");
        let tag = be.name;
        let st = gov_verb_state(be.store.clone(), false, false);
        seed_anchor(&st, &ws, r#"{"read":["public"],"write":["owner"],"delete":["owner"],"inherit":true}"#);
        seed_ownerless(&st, &format!("{ws}/x"));
        let (alice, bob) = (token("alice"), token("bob"));
        deploy_js(&st, &format!("verb={ws}/{{id}}:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
        let (s, b) = invoke_as(&st, &format!("{ws}/x:touch"), &bob).await;
        assert!(is_forbidden(s, &b), "[{tag}] bob: {s} {b}");
        let (s, b) = invoke_as(&st, &format!("{ws}/x:touch"), &alice).await;
        assert_eq!(s, StatusCode::OK, "[{tag}] alice owns the anchor: {b}");
        assert_eq!(k_of(&st, &format!("{ws}/x")).as_deref(), Some("v"), "[{tag}]");
    }
}

#[test]
fn s375_verb_write_refusal_matcher_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s375_verb_write_to_ownerless_object_honours_the_anchors_write_policy,
        s375_bound_set_refusal_is_exact_and_the_allowed_caller_lands,
        s375_owner_matcher_means_the_anchors_owner,
    );
}

/// An anchor bob cannot even read: the data plane and the verb plane both answer 404 (a non-reader
/// is told what a path with nothing stored would tell them); the object is unchanged either way.
async fn s375_unreadable_anchor_refuses_the_bound_set_and_leaves_the_object_alone() {
    if !have_runner() {
        return;
    }
    for atomic in [false, true] {
        for be in backends() {
            let ws = uniq("ws");
            let tag = format!("{} atomic={atomic}", be.name);
            let st = gov_verb_state(be.store.clone(), atomic, false);
            seed_anchor(&st, &ws, r#"{"read":["sub:alice"],"write":["sub:alice"],"delete":["owner"],"inherit":true}"#);
            seed_ownerless(&st, &format!("{ws}/x"));
            let (alice, bob) = (token("alice"), token("bob"));
            deploy_js(&st, &format!("verb={ws}/{{id}}:touch&kind=action&exec=public"), &alice, TOUCH_JS).await;
            let before = st.store.get_attrs(&format!("{ws}/x")).unwrap();
            let r = call(&st, "PUT", &format!("/act/{ws}/x"), Some(&bob), Some(json!({"k": "bob"}))).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{tag}] data plane: {}", r.text);
            let (s, b) = invoke_as(&st, &format!("{ws}/x:touch"), &bob).await;
            assert!(
                s == StatusCode::NOT_FOUND && b.contains("\"restact_code\":\"not-found\""),
                "[{tag}] verb plane: {s} {b}"
            );
            assert_eq!(st.store.get_attrs(&format!("{ws}/x")).unwrap(), before, "[{tag}] changed ws/x");
        }
    }
}

/// RESTACT_GOVERNED_CREATION on, no anchor: the ownerless object is refused 403 on the data
/// plane and the bound path alike. With it off, both admit.
async fn s375_governed_creation_refuses_an_ownerless_write_with_no_anchor() {
    if !have_runner() {
        return;
    }
    for atomic in [false, true] {
        for gc in [true, false] {
            for be in backends() {
                let plain = uniq("plain");
                let tag = format!("{} atomic={atomic} governed_creation={gc}", be.name);
                let st = gov_verb_state(be.store.clone(), atomic, gc);
                seed_ownerless(&st, &format!("{plain}/x"));
                let bob = token("bob");
                deploy_js(&st, &format!("verb={plain}/{{id}}:touch&kind=action&exec=public"), &bob, TOUCH_JS).await;
                let r = call(&st, "PUT", &format!("/act/{plain}/x"), Some(&bob), Some(json!({"k": "bob"}))).await;
                let (s, b) = invoke_as(&st, &format!("{plain}/x:touch"), &bob).await;
                if gc {
                    assert_eq!(r.status, StatusCode::FORBIDDEN, "[{tag}] data plane: {}", r.text);
                    assert!(is_forbidden(s, &b), "[{tag}] bound: {s} {b}");
                    assert_eq!(k_of(&st, &format!("{plain}/x")).as_deref(), Some("legacy"), "[{tag}]");
                } else {
                    assert!(r.status.is_success(), "[{tag}] data plane: {}", r.text);
                    assert_eq!(s, StatusCode::OK, "[{tag}] bound: {b}");
                }
            }
        }
    }
}

// ---- restact#407: an inherited value is gated at the holding ancestor, on every store ----

/// RED on 758ce3b on every store and in both consistency modes: bob reads alice's
/// `read:[owner]` value through a child he creates or owns. Section B's HTTP tests run
/// the same flow on MemStore only; this one runs it on each backend.
async fn s407_inherited_value_gated_at_the_holder_on_every_store() {
    if !have_runner() {
        return;
    }
    let props = json!({"dataProperties": [
        {"name": "sec", "inherit": true, "acl": {"read": ["owner"], "write": ["owner"]}},
        {"name": "pub", "inherit": true, "acl": {"read": ["public"], "write": ["owner"]}},
    ]});
    for atomic in [false, true] {
        for be in backends() {
            let ih = uniq("ih");
            let tag = format!("{} atomic={atomic}", be.name);
            let st = js_state_atomic(be.store.clone(), atomic);
            let (alice, bob) = (token("alice"), token("bob"));
            deploy_js(&st, &format!("verb={ih}:decl&kind=action&exec=public"), &alice, NOOP_JS).await;
            let r = call(&st, "PUT", &format!("/act/{ih}:decl/props"), Some(&alice), Some(props.clone())).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{tag}] props: {}", r.text);
            // bob may read the holder, so only the property rule keeps `sec` from him.
            let body = json!({"sec": "S3CRET", "pub": "OPEN", "$policy": {"read": ["public"]}});
            let r = call(&st, "PUT", &format!("/act/{ih}"), Some(&alice), Some(body)).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{tag}] holder: {}", r.text);
            deploy_js(
                &st,
                &format!("verb={ih}/%7Bid%7D:rd&kind=action&exec=public"),
                &alice,
                r#"function invoke(i){ obj.set("note","x"); return String(obj.get("sec"))+"|"+String(obj.get("pub")); }"#,
            )
            .await;
            let r = call(&st, "PUT", &format!("/act/{ih}/%7Bid%7D:rd/props"), Some(&alice), Some(props.clone())).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{tag}] probe props: {}", r.text);

            let (s, b) = invoke_as(&st, &format!("{ih}/7:rd"), &bob).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] {b}");
            assert!(b.contains("OPEN"), "[{tag}] vacuity: {b}");
            assert!(!b.contains("S3CRET"), "[{tag}] bob read the holder's owner-only value: {b}");

            // No write first: an absent child inherits nothing and has no default.
            deploy_js(
                &st,
                &format!("verb={ih}/%7Bid%7D:nw&kind=action&exec=public"),
                &alice,
                r#"function invoke(i){ return String(obj.get("sec"))+"|"+String(obj.get("pub")); }"#,
            )
            .await;
            let (s, b) = invoke_as(&st, &format!("{ih}/10:nw"), &bob).await;
            assert_eq!(s, StatusCode::OK, "[{tag}] {b}");
            assert!(b.contains("undefined|undefined"), "[{tag}] absent child must inherit nothing: {b}");

            let r = call(&st, "PUT", &format!("/act/{ih}/8"), Some(&bob), Some(json!({"x": "1"}))).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{tag}] child: {}", r.text);
            let r = call(&st, "GET", &format!("/act/{ih}/8"), Some(&bob), None).await;
            assert_eq!(r.status, StatusCode::OK, "[{tag}] {}", r.text);
            assert!(r.text.contains("OPEN"), "[{tag}] vacuity: {}", r.text);
            assert!(!r.text.contains("S3CRET"), "[{tag}] owning the child unlocked the holder: {}", r.text);
        }
    }
}

#[test]
fn s375_unreadable_anchor_creation_value_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        s375_unreadable_anchor_refuses_the_bound_set_and_leaves_the_object_alone,
        s375_governed_creation_refuses_an_ownerless_write_with_no_anchor,
        s407_inherited_value_gated_at_the_holder_on_every_store,
    );
}
