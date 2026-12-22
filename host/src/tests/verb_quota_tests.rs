//! The per-owner deployed-verb cap `RESTACT_QUOTA_VERBS` (restactd#988, the #988 slice that follows
//! ADR-0129's `RESTACT_QUOTA_OBJECTS`), over the HTTP management plane.
//!
//! The rules under test:
//! - a deploy that CREATES a route (no `DeploymentRecord` at its canonical route) is refused with
//!   `429`, the code `quota`, a detail naming verbs and no `Retry-After` when the new record's owner
//!   already owns at least the cap many records; nothing is stored;
//! - a replace (`POST /act/modules` over an existing route, `PUT :verb/code`), a rollback, and a
//!   policy or props write on an existing record are never refused, and a delete frees a slot;
//! - the count is per owner (bob is unaffected by alice), and wasm and script verbs count together;
//! - every creation entry is checked: `POST /act/modules` for wasm and for script source (also with
//!   `If-None-Match: *`), and `PUT :verb/code` and `PUT :verb/policy` at an instance path of a
//!   wildcard definition, which shadow-write a NEW record at the concrete route (`:props` never
//!   creates: it is a 404 without a stored record);
//! - boot deploys (`bootstrap.rs`) are exempt, so a tiny cap never stops a host booting with its
//!   example content;
//! - the value parses by the `RESTACT_QUOTA_OBJECTS` rules and an unusable one names the variable.
//!
//! Each test runs on Mem and Fs stores. The script cells need the js-runner artifact: they skip with
//! a note when it is absent and panic under `RESTACT_REQUIRE_JS=1`. The process-isolation run of the
//! same behaviour is the `verbs` leg of `scripts/quota-test.sh` (deploys run in the parent, so a
//! worker needs nothing, but both backends are proven there).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::anchored_definitions_tests::have_runner;
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::http_tests::mk_state;
use crate::tests::link_at_deploy_tests::verb_component;
use crate::wasm_exec::WasmtimeExecutor;

const JS_A: &str = "function invoke(i){ return 'a'; }";
const JS_B: &str = "function invoke(i){ return 'b'; }";

fn stores() -> Vec<(&'static str, Arc<dyn Store>, Option<tempfile::TempDir>)> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    vec![("mem", Arc::new(MemStore::new()), None), ("fs", Arc::new(fs), Some(dir))]
}

/// An auth-on host over `store` whose deployed-verb cap is `cap`, with the JS tier when `runner` is given.
fn state(store: Arc<dyn Store>, cap: Option<u64>, runner: Option<&str>) -> Arc<AppState> {
    state_with(store, cap, runner, |_| {})
}

/// [`state`], with `setup` run on the executor before it is shared (to register a native verb).
fn state_with(
    store: Arc<dyn Store>,
    cap: Option<u64>,
    runner: Option<&str>,
    setup: impl FnOnce(&WasmtimeExecutor),
) -> Arc<AppState> {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_verb_cap(cap);
    setup(&exec);
    let st = mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    let st = Arc::new(st);
    if let Some(r) = runner {
        crate::bootstrap::bootstrap_js_runner(&st, r);
    }
    st
}

struct R {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    who: &str,
    ctype: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> R {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp =
        crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, headers, text, json }
}

/// `POST /act/modules` of a wasm component (a different `variant` is different bytes: a real code change).
async fn deploy_wasm(st: &Arc<AppState>, who: &str, route: &str, variant: bool, extra: &[(&str, &str)]) -> R {
    let bytes = verb_component(if variant { "(core module)" } else { "" });
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public");
    call(st, "POST", &uri, who, Some("application/wasm"), extra, bytes).await
}

/// `POST /act/modules` with no `exec` override (a non-owner replace of a native route refuses `exec`).
async fn upload_plain(st: &Arc<AppState>, who: &str, route: &str) -> R {
    call(
        st,
        "POST",
        &format!("/act/modules?verb={route}&kind=action"),
        who,
        Some("application/wasm"),
        &[],
        verb_component(""),
    )
    .await
}

async fn deploy_js(st: &Arc<AppState>, who: &str, route: &str, src: &str, extra: &[(&str, &str)]) -> R {
    let uri = format!("/act/modules?verb={route}&lang=text/javascript&kind=action&exec=public&wall_ms=30000");
    call(st, "POST", &uri, who, Some("text/javascript"), extra, src.as_bytes().to_vec()).await
}

async fn put_code_wasm(st: &Arc<AppState>, who: &str, route: &str, variant: bool) -> R {
    let bytes = verb_component(if variant { "(core module)" } else { "" });
    call(st, "PUT", &format!("/act/{route}/code"), who, Some("application/wasm"), &[], bytes).await
}

async fn put_code_js(st: &Arc<AppState>, who: &str, route: &str, src: &str) -> R {
    call(st, "PUT", &format!("/act/{route}/code"), who, Some("text/javascript"), &[], src.as_bytes().to_vec()).await
}

async fn get(st: &Arc<AppState>, who: &str, uri: &str) -> R {
    call(st, "GET", uri, who, None, &[], Vec::new()).await
}

async fn delete_verb(st: &Arc<AppState>, who: &str, route: &str) -> R {
    call(st, "DELETE", &format!("/act/{route}/code"), who, None, &[], Vec::new()).await
}

/// The refusal: `429`, the code `quota`, a detail naming verbs, no `Retry-After`, and nothing stored.
#[track_caller]
fn assert_verb_quota(st: &Arc<AppState>, r: &R, route: &str, ctx: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{ctx}: want 429 quota, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "quota", "{ctx}: {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or("");
    assert!(detail.contains("verb"), "{ctx}: the detail names the verbs dimension: {detail:?}");
    assert!(
        r.headers.get(header::RETRY_AFTER).is_none(),
        "{ctx}: waiting does not help, so no Retry-After: {:?}",
        r.headers
    );
    assert!(st.exec.verb_registration_at(route).is_none(), "{ctx}: a refused create stores nothing at {route}");
}

#[track_caller]
fn assert_created(r: &R, ctx: &str) {
    assert_eq!(r.status, StatusCode::CREATED, "{ctx}: want a created verb (201), got {}: {}", r.status, r.text);
}

#[track_caller]
fn assert_ok(r: &R, ctx: &str) {
    assert!(r.status.is_success(), "{ctx}: want success, got {}: {}", r.status, r.text);
}

// ---- the refusal ---------------------------------------------------------------------------

async fn vq_a_creation_past_the_cap_is_refused_429_quota_with_no_retry_after_and_stores_nothing() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] 1st"));
        assert_created(&deploy_wasm(&st, "alice", "q:a2", false, &[]).await, &format!("[{n}] 2nd"));
        let r = deploy_wasm(&st, "alice", "q:a3", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a3", &format!("[{n}] 3rd create at cap 2"));
        // The intercept fired for the right reason: the first two really are registered.
        assert!(
            st.exec.verb_registration_at("q:a1").is_some() && st.exec.verb_registration_at("q:a2").is_some(),
            "[{n}] the first two exist"
        );
    }
}

async fn vq_a_cap_of_zero_refuses_the_first_creation_and_no_cap_never_refuses() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(0), None);
        let r = deploy_wasm(&st, "alice", "q:z1", false, &[]).await;
        assert_verb_quota(&st, &r, "q:z1", &format!("[{n}] cap 0 refuses the first create"));
    }
    for (n, store, _d) in stores() {
        let st = state(store, None, None);
        for i in 0..6 {
            assert_created(
                &deploy_wasm(&st, "alice", &format!("q:u{i}"), false, &[]).await,
                &format!("[{n}] no cap, create {i}"),
            );
        }
    }
}

async fn vq_the_count_is_per_owner_bob_is_unaffected_by_alice_at_her_cap() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] alice 1"));
        assert_created(&deploy_wasm(&st, "alice", "q:a2", false, &[]).await, &format!("[{n}] alice 2"));
        let r = deploy_wasm(&st, "alice", "q:a3", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a3", &format!("[{n}] alice at cap"));
        assert_created(&deploy_wasm(&st, "bob", "q:b1", false, &[]).await, &format!("[{n}] bob 1"));
        assert_created(&deploy_wasm(&st, "bob", "q:b2", false, &[]).await, &format!("[{n}] bob 2"));
        let r = deploy_wasm(&st, "bob", "q:b3", false, &[]).await;
        assert_verb_quota(&st, &r, "q:b3", &format!("[{n}] bob has his own cap"));
    }
}

// ---- what is never refused -----------------------------------------------------------------

async fn vq_at_the_cap_a_replace_a_rollback_and_policy_and_props_writes_are_not_refused() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] 1"));
        assert_created(&deploy_wasm(&st, "alice", "q:a2", false, &[]).await, &format!("[{n}] 2"));
        // Control: the cap is live (a create is refused) before the never-refused writes are judged.
        let r = deploy_wasm(&st, "alice", "q:a3", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a3", &format!("[{n}] control: at the cap"));

        let r = put_code_wasm(&st, "alice", "q:a1", true).await;
        assert_ok(&r, &format!("[{n}] PUT :verb/code replace at the cap"));
        let r = deploy_wasm(&st, "alice", "q:a2", true, &[]).await;
        assert_ok(&r, &format!("[{n}] POST /act/modules redeploy of an existing route at the cap"));

        let h = get(&st, "alice", "/act/q:a1/history").await;
        let entry = h.json["history"][0].clone();
        assert!(entry["sha256"].is_string(), "[{n}] setup: the superseded version is in the history: {}", h.text);
        let mut rb = json!({"sha256": entry["sha256"]});
        for k in ["sourceSha256", "sourceMediaType"] {
            if !entry[k].is_null() {
                rb[k] = entry[k].clone();
            }
        }
        let r = call(
            &st,
            "POST",
            "/act/q:a1/rollback",
            "alice",
            Some("application/json"),
            &[],
            rb.to_string().into_bytes(),
        )
        .await;
        assert_ok(&r, &format!("[{n}] rollback at the cap"));

        let pol = get(&st, "alice", "/act/q:a1/policy").await;
        assert_eq!(pol.status, StatusCode::OK, "[{n}] setup: read the policy: {}", pol.text);
        let r =
            call(&st, "PUT", "/act/q:a1/policy", "alice", Some("application/json"), &[], pol.text.clone().into_bytes())
                .await;
        assert_ok(&r, &format!("[{n}] policy write at the cap"));
        let r = call(
            &st,
            "PUT",
            "/act/q:a1/props",
            "alice",
            Some("application/json"),
            &[],
            br#"{"dataProperties":[{"name":"p","acl":{"read":["public"],"write":["public"]}}]}"#.to_vec(),
        )
        .await;
        assert_ok(&r, &format!("[{n}] props write at the cap"));
    }
}

async fn vq_deleting_a_verb_frees_a_slot_for_a_creation() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] 1"));
        assert_created(&deploy_wasm(&st, "alice", "q:a2", false, &[]).await, &format!("[{n}] 2"));
        let r = deploy_wasm(&st, "alice", "q:a3", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a3", &format!("[{n}] at the cap"));
        let r = delete_verb(&st, "alice", "q:a1").await;
        assert_ok(&r, &format!("[{n}] delete is never refused"));
        assert_created(&deploy_wasm(&st, "alice", "q:a3", false, &[]).await, &format!("[{n}] a create after a delete"));
        let r = deploy_wasm(&st, "alice", "q:a4", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a4", &format!("[{n}] back at the cap"));
    }
}

// ---- every creation entry ------------------------------------------------------------------

async fn vq_the_create_only_post_with_if_none_match_is_checked_too() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(1), None);
        assert_created(
            &deploy_wasm(&st, "alice", "q:a1", false, &[("if-none-match", "*")]).await,
            &format!("[{n}] 1st create-only"),
        );
        let r = deploy_wasm(&st, "alice", "q:a2", false, &[("if-none-match", "*")]).await;
        assert_verb_quota(&st, &r, "q:a2", &format!("[{n}] create-only at the cap"));
    }
}

async fn vq_script_source_creation_is_checked_and_script_and_wasm_verbs_count_together() {
    let Some(runner) = have_runner() else { return };
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), Some(&runner));
        assert_created(&deploy_js(&st, "alice", "q:j1", JS_A, &[]).await, &format!("[{n}] js 1"));
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] wasm 2"));
        let r = deploy_js(&st, "alice", "q:j2", JS_A, &[]).await;
        assert_verb_quota(&st, &r, "q:j2", &format!("[{n}] a script create past a mixed cap"));
        let r = deploy_wasm(&st, "alice", "q:a2", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a2", &format!("[{n}] a wasm create past a mixed cap"));
        // Script replaces at the cap: both entries, never refused.
        assert_ok(&deploy_js(&st, "alice", "q:j1", JS_B, &[]).await, &format!("[{n}] script redeploy at the cap"));
        assert_ok(
            &put_code_js(&st, "alice", "q:j1", JS_A).await,
            &format!("[{n}] PUT :verb/code source replace at the cap"),
        );
        let r = deploy_js(&st, "bob", "q:bj1", JS_A, &[]).await;
        assert_created(&r, &format!("[{n}] bob's script create is unaffected"));
    }
}

/// `PUT :verb/code` at an instance path of a wildcard definition shadow-writes a NEW registration at
/// the concrete route, so it is a creation entry (ADR-0108 D11; `management.rs` `property_op_inner`).
async fn vq_put_code_at_a_wildcard_instance_path_creates_a_registration_and_is_checked() {
    for (n, store, _d) in stores() {
        // Control, uncapped: the shadow write really creates a registration at the concrete route.
        let free = state(store.clone(), None, None);
        assert_created(
            &deploy_wasm(&free, "alice", "cap/{id}:v", false, &[]).await,
            &format!("[{n}] control: wildcard definition"),
        );
        let r = put_code_wasm(&free, "alice", "cap/7:v", true).await;
        assert_ok(&r, &format!("[{n}] control: the instance-path replace"));
        assert!(
            free.exec.verb_registration_at("cap/7:v").is_some(),
            "[{n}] control: it shadow-wrote a registration at the concrete route"
        );
    }
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "cap/{id}:v", false, &[]).await, &format!("[{n}] definition"));
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] 2nd"));
        let r = put_code_wasm(&st, "alice", "cap/7:v", true).await;
        assert_verb_quota(&st, &r, "cap/7:v", &format!("[{n}] a shadow-write creation at the cap"));
        // The definition itself is still replaceable at the cap.
        assert_ok(
            &put_code_wasm(&st, "alice", "cap/{id}:v", true).await,
            &format!("[{n}] replace of the definition at the cap"),
        );
    }
}

/// A `:policy` write at a new instance path shadow-writes a NEW record (ADR-0108 D11): at the cap it
/// is refused 429 and stores nothing; a policy write on an existing route at the cap still succeeds.
/// A `:props` write at a new instance path never creates (it needs a stored record), so it is a 404
/// and never a 429.
async fn vq_policy_write_at_a_new_wildcard_instance_path_is_checked_and_props_is_a_404() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "cap/{id}:v", false, &[]).await, &format!("[{n}] definition"));
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] 2nd"));
        let pol = get(&st, "alice", "/act/cap/7:v/policy").await;
        assert_eq!(
            pol.status,
            StatusCode::OK,
            "[{n}] setup: the instance path resolves the definition's policy: {}",
            pol.text
        );
        let r = call(
            &st,
            "PUT",
            "/act/cap/7:v/policy",
            "alice",
            Some("application/json"),
            &[],
            pol.text.clone().into_bytes(),
        )
        .await;
        assert_verb_quota(&st, &r, "cap/7:v", &format!("[{n}] a policy shadow-write creation at the cap"));
        let r = call(
            &st,
            "PUT",
            "/act/cap/8:v/props",
            "alice",
            Some("application/json"),
            &[],
            br#"{"dataProperties":[{"name":"p","acl":{"read":["public"],"write":["public"]}}]}"#.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] props never creates a record, so never 429: {}", r.text);
        assert_eq!(r.json["restact_code"], "not-found", "[{n}] {}", r.text);
        // A policy write on an existing route at the cap still succeeds.
        let own = get(&st, "alice", "/act/q:a1/policy").await;
        let r =
            call(&st, "PUT", "/act/q:a1/policy", "alice", Some("application/json"), &[], own.text.clone().into_bytes())
                .await;
        assert_ok(&r, &format!("[{n}] policy write on an existing route at the cap"));
    }
}

/// A native's own route takes no upload (403, before any count), and an upload at a more specific route the
/// native allows is a creation: a fresh verb born under the uploader, so it is charged to the uploader (alice),
/// never to the native route's owner (carol).
async fn vq_a_shadow_upload_over_a_native_is_a_creation_charged_to_the_uploader() {
    use crate::policy::{Policy, Subject};
    use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind};
    let reg = |exec: &WasmtimeExecutor| {
        let handler: NativeHandler = Arc::new(|_ctx: &mut NativeCtx| Ok(Vec::new()));
        let mut pol = Policy::default_for("carol");
        pol.write = vec![Subject::Public];
        exec.register_native_verb(
            "nat/{id}:go",
            NativeVerbSpec::new(VerbKind::Action, pol).shadow(crate::Shadow::Allow),
            handler,
        );
    };
    for (n, store, _d) in stores() {
        let free = state_with(store, None, None, reg);
        let r = upload_plain(&free, "alice", "nat/%7Bid%7D:go").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] the native's own key is refused: {}", r.text);
        assert_created(
            &upload_plain(&free, "alice", "nat/7:go").await,
            &format!("[{n}] control: a more specific route is admitted"),
        );
    }
    for (n, store, _d) in stores() {
        // Carol is at her cap: it does not matter to alice's upload.
        let st = state_with(store, Some(1), None, reg);
        assert_created(&deploy_wasm(&st, "carol", "q:c1", false, &[]).await, &format!("[{n}] carol 1"));
        assert_created(
            &upload_plain(&st, "alice", "nat/7:go").await,
            &format!("[{n}] carol at her cap, alice under hers"),
        );
    }
    for (n, store, _d) in stores() {
        // Alice is at her cap: her upload is refused, whoever owns the native.
        let st = state_with(store, Some(1), None, reg);
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] alice 1"));
        let r = upload_plain(&st, "alice", "nat/7:go").await;
        assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "[{n}] alice at her cap: {}", r.text);
        assert_eq!(r.json["restact_code"], "quota", "[{n}] {}", r.text);
    }
}

/// A write-grantee's `:code` shadow-write at a new instance path creates a record owned by the
/// DEFINITION's owner, so the owner's count decides, not the grantee's.
async fn vq_a_grantees_shadow_write_is_charged_to_the_definitions_owner() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "cap/{id}:v", false, &[]).await, &format!("[{n}] definition"));
        let pol = get(&st, "alice", "/act/cap/%7Bid%7D:v/policy").await;
        let mut body = pol.json.clone();
        body["write"] = json!(["owner", "sub:bob"]);
        let r = call(
            &st,
            "PUT",
            "/act/cap/%7Bid%7D:v/policy",
            "alice",
            Some("application/json"),
            &[],
            body.to_string().into_bytes(),
        )
        .await;
        assert_ok(&r, &format!("[{n}] setup: bob may write"));
        // Bob is under his own cap (0 records); alice (the owner) holds 1 and then 2.
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] alice 2nd"));
        let r = put_code_wasm(&st, "bob", "cap/7:v", true).await;
        assert_verb_quota(
            &st,
            &r,
            "cap/7:v",
            &format!("[{n}] bob's shadow-write is charged to alice, who is at the cap"),
        );
    }
    for (n, store, _d) in stores() {
        // The reverse: alice has room, bob is at his own cap; bob's shadow-write is allowed.
        let st = state(store, Some(2), None);
        assert_created(&deploy_wasm(&st, "alice", "cap/{id}:v", false, &[]).await, &format!("[{n}] definition"));
        let pol = get(&st, "alice", "/act/cap/%7Bid%7D:v/policy").await;
        let mut body = pol.json.clone();
        body["write"] = json!(["owner", "sub:bob"]);
        assert_ok(
            &call(
                &st,
                "PUT",
                "/act/cap/%7Bid%7D:v/policy",
                "alice",
                Some("application/json"),
                &[],
                body.to_string().into_bytes(),
            )
            .await,
            &format!("[{n}] setup"),
        );
        assert_created(&deploy_wasm(&st, "bob", "q:b1", false, &[]).await, &format!("[{n}] bob 1"));
        assert_created(&deploy_wasm(&st, "bob", "q:b2", false, &[]).await, &format!("[{n}] bob 2"));
        let r = put_code_wasm(&st, "bob", "cap/7:v", true).await;
        assert_ok(&r, &format!("[{n}] bob is at his own cap but the record is alice's: allowed"));
        assert!(st.exec.verb_registration_at("cap/7:v").is_some(), "[{n}] the shadow record exists");
    }
}

/// Every 403 precedes the 429: a write-grantee who may not replace a runs-as-owner verb's code gets
/// 403, not 429, while the owner is at the cap.
async fn vq_a_grantee_who_would_get_403_gets_403_not_429_when_the_owner_is_at_the_cap() {
    for (n, store, _d) in stores() {
        let st = state(store, Some(2), None);
        let uri = "/act/modules?verb=cap/{id}:ro&kind=action&exec=public&runs_as=owner";
        let r = call(&st, "POST", uri, "alice", Some("application/wasm"), &[], verb_component("")).await;
        assert_created(&r, &format!("[{n}] runs-as-owner definition"));
        let pol = get(&st, "alice", "/act/cap/%7Bid%7D:ro/policy").await;
        let mut body = pol.json.clone();
        body["write"] = json!(["owner", "sub:bob"]);
        assert_ok(
            &call(
                &st,
                "PUT",
                "/act/cap/%7Bid%7D:ro/policy",
                "alice",
                Some("application/json"),
                &[],
                body.to_string().into_bytes(),
            )
            .await,
            &format!("[{n}] setup"),
        );
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] alice at the cap"));
        let r = put_code_wasm(&st, "bob", "cap/7:ro", true).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{n}] the 403 comes first: {}", r.text);
    }
}

/// A count that cannot be read refuses the creation as a store fault (503 `unavailable`), never `quota`.
async fn vq_an_unreadable_count_is_a_store_fault_not_a_quota_refusal() {
    let fs = crate::tests::admin_reown_tests::FailStore::new(Arc::new(MemStore::new()));
    let st = state(fs.clone(), Some(5), None);
    assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, "setup");
    fs.fail_deployments(true);
    let r = deploy_wasm(&st, "alice", "q:a2", false, &[]).await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text);
    assert_eq!(r.json["restact_code"], "unavailable", "{}", r.text);
}

// ---- boot deploys are exempt ---------------------------------------------------------------

async fn vq_seed_deploys_are_exempt_so_a_tiny_cap_still_boots_with_seeded_content() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("demo.wasm"), verb_component("")).expect("write fixture");
    let manifest = serde_json::json!({"restact_seed": 1, "entries": [
        {"verb": "demo:run", "module": "demo.wasm", "calls": ["demo:other"], "compose": "allow"},
        {"verb": "demo:other", "module": "demo.wasm"},
    ]});
    std::fs::write(dir.path().join("restact-seed.json"), manifest.to_string()).expect("write manifest");
    for (n, store, _d) in stores() {
        let st = state(store, Some(1), None);
        let plan = crate::seed::plan(&crate::write_rules::WriteRules::from_state(&st), &[dir.path().to_path_buf()])
            .expect("the bundle plans");
        crate::seed::apply(&st, &plan).expect("a cap of 1 must not stop the seed deploys");
        assert!(
            st.exec.verb_registration_at("demo:run").is_some() && st.exec.verb_registration_at("demo:other").is_some(),
            "[{n}] both demo verbs deployed past a cap of 1"
        );
        // The intercept is live in the same state: the cap binds the HTTP plane (alice 1 ok, 2nd refused).
        assert_created(&deploy_wasm(&st, "alice", "q:a1", false, &[]).await, &format!("[{n}] alice 1 after boot"));
        let r = deploy_wasm(&st, "alice", "q:a2", false, &[]).await;
        assert_verb_quota(&st, &r, "q:a2", &format!("[{n}] the cap still binds the HTTP plane after boot"));
    }
}

// ---- the configuration ---------------------------------------------------------------------

#[test]
fn vq_the_cap_parser_reads_unset_empty_and_off_as_no_cap_and_numbers_as_the_cap() {
    use crate::quota::parse_verb_cap as p;
    assert_eq!(p(None), Ok(None), "unset is no cap");
    assert_eq!(p(Some("")), Ok(None), "empty is no cap");
    assert_eq!(p(Some("off")), Ok(None), "off is no cap");
    assert_eq!(p(Some("3")), Ok(Some(3)), "a whole number is the cap");
    assert_eq!(p(Some("0")), Ok(Some(0)), "zero is a cap of zero, not no cap");
    assert_eq!(p(Some("200")), Ok(Some(200)));
    for bad in ["-1", "abc", "10k", "1e4", "3.5", "OFF!", "on", "+3"] {
        let e = p(Some(bad)).expect_err(bad);
        assert!(e.contains("RESTACT_QUOTA_VERBS"), "the refusal for {bad:?} names the variable: {e}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn vq_cap_enforcement_per_owner_replace_and_delete_cases() {
    crate::tests::test_support::run_async_cases!(
        vq_a_creation_past_the_cap_is_refused_429_quota_with_no_retry_after_and_stores_nothing,
        vq_a_cap_of_zero_refuses_the_first_creation_and_no_cap_never_refuses,
        vq_the_count_is_per_owner_bob_is_unaffected_by_alice_at_her_cap,
        vq_at_the_cap_a_replace_a_rollback_and_policy_and_props_writes_are_not_refused,
        vq_deleting_a_verb_frees_a_slot_for_a_creation,
        vq_the_create_only_post_with_if_none_match_is_checked_too,
        vq_script_source_creation_is_checked_and_script_and_wasm_verbs_count_together,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vq_wildcard_shadow_precedence_fault_and_seed_cases() {
    crate::tests::test_support::run_async_cases!(
        vq_put_code_at_a_wildcard_instance_path_creates_a_registration_and_is_checked,
        vq_policy_write_at_a_new_wildcard_instance_path_is_checked_and_props_is_a_404,
        vq_a_shadow_upload_over_a_native_is_a_creation_charged_to_the_uploader,
        vq_a_grantees_shadow_write_is_charged_to_the_definitions_owner,
        vq_a_grantee_who_would_get_403_gets_403_not_429_when_the_owner_is_at_the_cap,
        vq_an_unreadable_count_is_a_store_fault_not_a_quota_refusal,
        vq_seed_deploys_are_exempt_so_a_tiny_cap_still_boots_with_seeded_content,
    );
}
