//! A native verb is not shadowed by an upload unless it opts in (ADR-0052 sub-decision 2, as amended).
//!
//! Two forms of shadowing are refused by default. A write at the native's own key (same pattern, same name) is
//! always refused, whatever the opt-in. A definition that resolution would prefer over the native on some path (a
//! deeper pattern, or one of the same depth with a literal at the first differing segment) is refused unless the
//! embedder registered the native with NativeVerbSpec::shadow(Shadow::Allow). Both refusals read only the route
//! and the registry, never the store, and never refuse a removal. A stored definition at a more specific route that
//! already wins when the host starts keeps winning, can be removed and cannot be replaced. A stored record at a
//! native's own key is dormant: the native answers, nothing lists the record, no write reaches it, and it is live
//! again on a host that does not register the native.
//!
//! The refusal cells need no built artifact; the cells that admit an upload need word_count.wasm and skip (or
//! fail under RESTACT_REQUIRE_DEMO=1) without it.
//!
//! One filter selects the file: cargo test -p restactd --lib native_shadow_tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::token;
use crate::wasm_exec::{NativeVerbSpec, StoreRole, VerbKind, WasmtimeExecutor};
use crate::Shadow;

const WC_REL: &str = "../examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
const NATIVE_KEY: &str = "the verb at this route is provided by the server and cannot be written";
const NATIVE_SHADOW: &str = "a server-provided verb covers this route";
/// What every native verb here answers, so a response says which definition ran.
const NATIVE_BODY: &str = "native";

/// A deny native (the default), an allow native, and a deny native with a literal in the middle.
const DENY: &str = "feed/{id}:tally";
const ALLOW: &str = "open/{id}:tally";
const MIX: &str = "mix/{id}/c:tally";

fn wc() -> Option<Vec<u8>> {
    let b = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(WC_REL)).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "word_count.wasm");
    }
    b
}

fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

struct R {
    status: StatusCode,
    text: String,
    json: Value,
}

async fn call(
    st: &Arc<AppState>,
    method: &str,
    path: &str,
    who: Option<&str>,
    ctype: Option<&str>,
    body: Vec<u8>,
) -> R {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    let resp =
        crate::grants::test_router(st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    R { status, text, json }
}

fn register(exec: &WasmtimeExecutor, route: &str, shadow: Option<Shadow>) {
    let policy = crate::policy::Policy {
        owner: "host".to_string(),
        read: vec![crate::policy::Subject::Public],
        execute: vec![crate::policy::Subject::Public],
        write: vec![crate::policy::Subject::Owner],
    };
    let mut spec = NativeVerbSpec::new(VerbKind::Action, policy);
    if let Some(s) = shadow {
        spec = spec.shadow(s);
    }
    exec.register_native_verb(route, spec, Arc::new(|_ctx| Ok(NATIVE_BODY.as_bytes().to_vec())));
}

struct Rig {
    st: Arc<AppState>,
    fault: Arc<FaultStore>,
    mem: Arc<dyn Store>,
}

/// An auth-on host over mem, read through a FaultStore so a test can prove a refusal made no store read.
fn rig_over(mem: Arc<dyn Store>, natives: &[(&str, Option<Shadow>)]) -> Rig {
    let fault = FaultStore::new(mem.clone());
    let fs: Arc<dyn Store> = fault.clone();
    let coord: Arc<dyn crate::coordinator::Coordinator> =
        Arc::new(crate::coordinator::InProcessCoordinator::new(fs.clone()).expect("coordinator"));
    let exec = Arc::new(
        WasmtimeExecutor::with_backends(
            fs.clone(),
            coord.clone(),
            Arc::new(crate::quota::Quotas::from_env()),
            StoreRole::Server,
        )
        .expect("executor"),
    );
    for (route, shadow) in natives {
        register(&exec, route, *shadow);
    }
    let st =
        crate::tests::http_tests::mk_state(exec, Some(crate::tests::grants_tests::SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = fs.clone();
    st.coordinator = coord;
    Rig { st: Arc::new(st), fault, mem }
}

fn rig() -> Rig {
    rig_over(Arc::new(MemStore::new()), &[(DENY, None), (ALLOW, Some(Shadow::Allow)), (MIX, Some(Shadow::Deny))])
}

fn upload_path(route: &str) -> String {
    format!("/act/modules?verb={}&kind=action&exec=public&wall_ms=30000", enc(route))
}

async fn upload(rig: &Rig, who: &str, route: &str, bytes: Vec<u8>) -> R {
    call(&rig.st, "POST", &upload_path(route), Some(who), Some("application/wasm"), bytes).await
}

/// Invoke a concrete "obj/path:verb" as alice and return the body, which says which definition answered.
async fn who_answers(rig: &Rig, concrete: &str) -> String {
    let r = call(&rig.st, "POST", &format!("/act/{concrete}"), Some(&token("alice")), None, b"one two three".to_vec())
        .await;
    assert_eq!(r.status, StatusCode::OK, "invoke {concrete}: {}", r.text);
    r.text
}

fn assert_forbidden(r: &R, detail: &str, what: &str) {
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{what}: expected 403, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "forbidden", "{what}: {}", r.text);
    assert_eq!(r.json["detail"], detail, "{what}: the detail is fixed and names no native route: {}", r.text);
}

fn stored_routes(rig: &Rig) -> Vec<String> {
    rig.fault.heal();
    rig.mem.deployments().expect("deployments").into_iter().map(|d| d.route).collect()
}

// ---- the opt-in ---------------------------------------------------------------------------

#[test]
fn native_shadow_defaults_to_deny() {
    assert_eq!(Shadow::default(), Shadow::Deny);
}

// ---- a write at the native key ------------------------------------------------------------

/// Every write that names the native key is refused, for the native's owner and a stranger alike, whether the
/// native allows shadowing or not, before the media type and the body, and without a store read.
async fn native_shadow_a_write_at_a_native_key_is_refused_whatever_the_opt_in() {
    for key in [DENY, ALLOW, MIX] {
        let rg = rig();
        for who in [token("alice"), token("host")] {
            // Every deployment read fails, so a handler that consults the store answers 503, not 403.
            rg.fault.fail_deployments();
            let reads = (rg.fault.deployment_reads(), rg.fault.route_scans());
            let e = enc(key);
            // The body and media type are wrong on purpose: the refusal comes first.
            for ctype in [None, Some("text/plain"), Some("application/wasm")] {
                let cases = [
                    (
                        "POST /act/modules",
                        call(&rg.st, "POST", &upload_path(key), Some(&who), ctype, b"junk".to_vec()).await,
                    ),
                    (
                        "PUT :verb/code",
                        call(&rg.st, "PUT", &format!("/act/{e}/code"), Some(&who), ctype, b"junk".to_vec()).await,
                    ),
                    (
                        "DELETE :verb/code",
                        call(&rg.st, "DELETE", &format!("/act/{e}/code"), Some(&who), ctype, Vec::new()).await,
                    ),
                    (
                        "PUT :verb/policy",
                        call(
                            &rg.st,
                            "PUT",
                            &format!("/act/{e}/policy"),
                            Some(&who),
                            ctype,
                            br#"{"execute":["public"]}"#.to_vec(),
                        )
                        .await,
                    ),
                    (
                        "PUT :verb/props",
                        call(
                            &rg.st,
                            "PUT",
                            &format!("/act/{e}/props"),
                            Some(&who),
                            ctype,
                            br#"{"dataProperties":[]}"#.to_vec(),
                        )
                        .await,
                    ),
                    (
                        "POST :verb/rollback",
                        call(
                            &rg.st,
                            "POST",
                            &format!("/act/{e}/rollback"),
                            Some(&who),
                            ctype,
                            br#"{"sha256":"x"}"#.to_vec(),
                        )
                        .await,
                    ),
                ];
                for (what, r) in &cases {
                    assert_forbidden(r, NATIVE_KEY, &format!("{key} {what} ctype={ctype:?}"));
                }
            }
            assert_eq!(
                (rg.fault.deployment_reads(), rg.fault.route_scans()),
                reads,
                "{key}: a refused native-key write read the store"
            );
        }
        assert!(stored_routes(&rg).is_empty(), "{key}: a refused write stored a record");
        let concrete = key.replace("{id}", "1");
        assert_eq!(who_answers(&rg, &concrete).await, NATIVE_BODY, "{key}: the native stopped answering");
    }
}

/// The anonymous refusal keeps its place ahead of the native-key one.
async fn native_shadow_anonymous_write_at_a_native_key_is_401_not_403() {
    let rg = rig();
    let r = call(&rg.st, "POST", &upload_path(DENY), None, Some("application/wasm"), b"junk".to_vec()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "anonymous POST: {}", r.text);
    let r = call(&rg.st, "DELETE", &format!("/act/{}/code", enc(DENY)), None, None, Vec::new()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "anonymous DELETE: {}", r.text);
}

// ---- a more specific definition under a deny native ---------------------------------------

/// (native key, shadowing route, what it is). Each would win over the native on some path.
fn shadowing() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        (DENY, "feed/{id}/sub:tally", "deeper, wildcard prefix"),
        (DENY, "feed/{id}/sub/{id}:tally", "deeper, two more segments"),
        (DENY, "feed/7/sub:tally", "deeper, literal where the native has {id}"),
        (DENY, "feed/7:tally", "same depth, earlier literal"),
        (MIX, "mix/x/{id}:tally", "same depth, a literal where the native has {id}, {id} where it has a literal"),
        (MIX, "mix/{id}/c/{id}:tally", "deeper than a native with a literal"),
        (MIX, "mix/x/c:tally", "same depth, literal where the native has {id}"),
    ]
}

async fn native_shadow_a_more_specific_definition_under_a_deny_native_is_refused() {
    for (native, route, what) in shadowing() {
        let rg = rig();
        rg.fault.fail_deployments();
        let reads = (rg.fault.deployment_reads(), rg.fault.route_scans());
        let e = enc(route);
        // Junk body and wrong media type: the refusal comes before both and reads only the route and the registry.
        for ctype in [None, Some("text/plain")] {
            let post = call(&rg.st, "POST", &upload_path(route), Some(&token("alice")), ctype, b"junk".to_vec()).await;
            assert_forbidden(&post, NATIVE_SHADOW, &format!("{what} ({route} over {native}) POST /act/modules"));
            let put =
                call(&rg.st, "PUT", &format!("/act/{e}/code"), Some(&token("alice")), ctype, b"junk".to_vec()).await;
            assert_forbidden(&put, NATIVE_SHADOW, &format!("{what} ({route} over {native}) PUT :verb/code"));
            // A rollback defines code at the route, and a policy write at a route with no definition of its own
            // creates one; both would shadow.
            let roll = call(
                &rg.st,
                "POST",
                &format!("/act/{e}/rollback"),
                Some(&token("alice")),
                ctype,
                br#"{"sha256":"x"}"#.to_vec(),
            )
            .await;
            assert_forbidden(&roll, NATIVE_SHADOW, &format!("{what} ({route} over {native}) POST :verb/rollback"));
            let pol = call(
                &rg.st,
                "PUT",
                &format!("/act/{e}/policy"),
                Some(&token("alice")),
                ctype,
                br#"{"execute":["public"]}"#.to_vec(),
            )
            .await;
            assert_forbidden(&pol, NATIVE_SHADOW, &format!("{what} ({route} over {native}) PUT :verb/policy"));
        }
        assert_eq!((rg.fault.deployment_reads(), rg.fault.route_scans()), reads, "{what}: the refusal read the store");
        assert!(stored_routes(&rg).is_empty(), "{what}: a refused definition was stored");
    }
}

/// The refusal does not depend on who asks.
async fn native_shadow_the_refusal_does_not_depend_on_who_asks() {
    let rg = rig();
    for who in [token("alice"), token("bob"), token("host")] {
        let r =
            call(&rg.st, "POST", &upload_path("feed/7:tally"), Some(&who), Some("application/wasm"), b"junk".to_vec())
                .await;
        assert_forbidden(&r, NATIVE_SHADOW, "any authenticated caller");
    }
}

/// A removal or an edit of an existing definition is never refused as a shadowing: whatever a delete or a props
/// write at a shadowing route answers (the route holds no definition here), it is not the shadowing refusal.
/// Removing a stored shadowing definition is pinned below.
async fn native_shadow_a_removal_at_a_shadowing_route_is_not_refused_as_shadowing() {
    let rg = rig();
    let r =
        call(&rg.st, "DELETE", &format!("/act/{}/code", enc("feed/7:tally")), Some(&token("alice")), None, Vec::new())
            .await;
    assert_ne!(r.json["detail"], NATIVE_SHADOW, "a removal was refused as a shadowing: {}", r.text);
    assert_ne!(r.json["detail"], NATIVE_KEY, "a removal was refused as a native-key write: {}", r.text);
    let r = call(
        &rg.st,
        "PUT",
        &format!("/act/{}/props", enc("feed/7:tally")),
        Some(&token("alice")),
        Some("application/json"),
        br#"{"dataProperties":[]}"#.to_vec(),
    )
    .await;
    assert_ne!(r.json["detail"], NATIVE_SHADOW, "a props write was refused as a shadowing: {}", r.text);
}

// ---- a definition that is not more specific, or not related, is unaffected -----------------

async fn native_shadow_a_less_specific_or_unrelated_definition_is_admitted_and_the_native_still_wins() {
    let Some(w) = wc() else { return };
    // (route, a path that must still reach the native, a path that reaches the upload)
    let cases: [(&str, &str, &str); 6] = [
        // Shallower: the native is the more specific one on every path both match.
        ("feed:tally", "feed/1:tally", "feed:tally"),
        // Another verb name at a deeper pattern.
        ("feed/{id}/sub:other", "feed/1:tally", "feed/1/sub:other"),
        // A different object.
        ("feeds/7:tally", "feed/1:tally", "feeds/7:tally"),
        ("elsewhere/{id}/x:tally", "feed/1:tally", "elsewhere/1/x:tally"),
        // The native holds the literal at the first differing segment, so it still wins.
        ("mix/{id}/{id}:tally", "mix/1/c:tally", "mix/1/d:tally"),
        // The same pattern under another name is not a shadow of the native.
        ("feed/{id}:other", "feed/1:tally", "feed/1:other"),
    ];
    for (route, native_path, own_path) in cases {
        let rg = rig();
        let up = upload(&rg, &token("alice"), route, w.clone()).await;
        assert_eq!(up.status, StatusCode::CREATED, "{route}: {}", up.text);
        assert_eq!(who_answers(&rg, native_path).await, NATIVE_BODY, "{route} displaced the native on {native_path}");
        assert_ne!(who_answers(&rg, own_path).await, NATIVE_BODY, "{route} does not answer on {own_path}");
    }
}

// ---- an allow native admits a more specific definition and it wins ---------------------------

async fn native_shadow_an_allow_native_admits_a_more_specific_definition_and_it_wins() {
    let Some(w) = wc() else { return };
    for (route, wins_on, native_on) in [
        ("open/7:tally", "open/7:tally", "open/8:tally"),
        ("open/{id}/sub:tally", "open/1/sub:tally", "open/1:tally"),
        ("open/{id}/sub/{id}:tally", "open/1/sub/2:tally", "open/1:tally"),
    ] {
        let rg = rig();
        assert_eq!(who_answers(&rg, "open/7:tally").await, NATIVE_BODY, "control: the native answers first");
        let up = upload(&rg, &token("alice"), route, w.clone()).await;
        assert_eq!(up.status, StatusCode::CREATED, "{route}: an allow native must admit it: {}", up.text);
        assert_ne!(who_answers(&rg, wins_on).await, NATIVE_BODY, "{route} must win on {wins_on}");
        assert_eq!(
            who_answers(&rg, native_on).await,
            NATIVE_BODY,
            "{route} must not displace the native on {native_on}"
        );

        // Admitted under every other rule: the owner replaces it, a stranger may not, and a removal re-exposes the native.
        let again = upload(&rg, &token("alice"), route, w.clone()).await;
        assert!(again.status.is_success(), "{route}: its owner replaces it: {} {}", again.status, again.text);
        let stranger = upload(&rg, &token("bob"), route, w.clone()).await;
        assert!(!stranger.status.is_success(), "{route}: a stranger replaced it: {}", stranger.text);
        let del =
            call(&rg.st, "DELETE", &format!("/act/{}/code", enc(route)), Some(&token("alice")), None, Vec::new()).await;
        assert!(del.status.is_success(), "{route}: delete: {} {}", del.status, del.text);
        assert_eq!(who_answers(&rg, wins_on).await, NATIVE_BODY, "{route}: the native is back after the removal");
    }
}

/// The opt-in is per native: an allow native beside a deny one does not open the deny one.
async fn native_shadow_the_opt_in_is_per_native() {
    let Some(w) = wc() else { return };
    let rg = rig();
    let ok = upload(&rg, &token("alice"), "open/7:tally", w.clone()).await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text);
    let no = upload(&rg, &token("alice"), "feed/7:tally", w).await;
    assert_forbidden(&no, NATIVE_SHADOW, "the deny native beside an allow one");
}

// ---- a stored definition present at startup ---------------------------------------------------

/// A host restarted over a store that holds a definition shadowing a deny native keeps resolving it, lets its
/// owner remove it and refuses to replace it. The exact-key record is the same story at the native's own key,
/// where even the removal is a write at a native key and is refused.
async fn native_shadow_a_stored_shadowing_definition_keeps_winning_can_be_removed_and_cannot_be_replaced() {
    let Some(w) = wc() else { return };
    for route in ["feed/7:tally", "feed/{id}/sub:tally"] {
        let mem: Arc<dyn Store> = Arc::new(MemStore::new());
        // The first run has no native, so the upload is admitted.
        let first = rig_over(mem.clone(), &[]);
        let up = upload(&first, &token("alice"), route, w.clone()).await;
        assert_eq!(up.status, StatusCode::CREATED, "seed {route}: {}", up.text);

        // The second run registers a deny native and loads the stored record.
        let rg = rig_over(mem, &[(DENY, None)]);
        let concrete = route.replace("{id}", "7");
        assert_ne!(who_answers(&rg, &concrete).await, NATIVE_BODY, "{route}: the stored definition must keep winning");

        let replace = upload(&rg, &token("alice"), route, w.clone()).await;
        assert_forbidden(&replace, NATIVE_SHADOW, &format!("{route}: replacement by POST"));
        let put = call(
            &rg.st,
            "PUT",
            &format!("/act/{}/code", enc(route)),
            Some(&token("alice")),
            Some("application/wasm"),
            w.clone(),
        )
        .await;
        assert_forbidden(&put, NATIVE_SHADOW, &format!("{route}: replacement by PUT code"));
        assert_ne!(
            who_answers(&rg, &concrete).await,
            NATIVE_BODY,
            "{route}: a refused replacement displaced the record"
        );

        let pol = call(
            &rg.st,
            "PUT",
            &format!("/act/{}/policy", enc(route)),
            Some(&token("alice")),
            Some("application/json"),
            br#"{"execute":["public"]}"#.to_vec(),
        )
        .await;
        assert!(
            pol.status.is_success(),
            "{route}: its owner edits the policy of the record that already wins: {} {}",
            pol.status,
            pol.text
        );
        let del =
            call(&rg.st, "DELETE", &format!("/act/{}/code", enc(route)), Some(&token("alice")), None, Vec::new()).await;
        assert!(del.status.is_success(), "{route}: its owner removes it: {} {}", del.status, del.text);
        assert_eq!(who_answers(&rg, &concrete).await, NATIVE_BODY, "{route}: the native answers once it is gone");
        let again = upload(&rg, &token("alice"), route, w.clone()).await;
        assert_forbidden(&again, NATIVE_SHADOW, &format!("{route}: after the removal the shadow is refused again"));
    }
}

/// A policy write at an allow native's more specific route is not refused as a shadowing (the allow opt-in).
async fn native_shadow_an_allow_native_admits_a_policy_write_at_a_more_specific_route() {
    let rg = rig();
    let r = call(
        &rg.st,
        "PUT",
        &format!("/act/{}/policy", enc("open/7:tally")),
        Some(&token("alice")),
        Some("application/json"),
        br#"{"execute":["public"]}"#.to_vec(),
    )
    .await;
    assert_ne!(r.json["detail"], NATIVE_SHADOW, "{}", r.text);
}

/// A native has neither a component nor a source to lose, and one representation, so nothing varies on `Accept`.
#[tokio::test]
async fn native_shadow_a_natives_code_read_names_no_source() {
    let rg = rig_over(Arc::new(MemStore::new()), &[(DENY, None)]);
    let r = call(&rg.st, "GET", &format!("/act/{}/code", enc(DENY)), Some(&token("host")), None, Vec::new()).await;
    assert_eq!((r.status, r.json["detail"].as_str()), (StatusCode::NOT_FOUND, Some("no code stored")), "{}", r.text);
}

/// An exact-key record stored before the native was registered is dormant. The native answers at that key,
/// discovery lists the route once and as the native, no write path reaches the record, and it answers again once
/// the native is no longer registered.
async fn native_shadow_a_stored_exact_key_definition_is_dormant_and_takes_no_write() {
    let Some(w) = wc() else { return };
    let mem: Arc<dyn Store> = Arc::new(MemStore::new());
    let first = rig_over(mem.clone(), &[]);
    let up = upload(&first, &token("alice"), DENY, w.clone()).await;
    assert_eq!(up.status, StatusCode::CREATED, "seed: {}", up.text);

    let rg = rig_over(mem.clone(), &[(DENY, None)]);
    assert_eq!(who_answers(&rg, "feed/1:tally").await, NATIVE_BODY, "the native answers at its own key");
    let disc = call(&rg.st, "GET", "/.well-known/restact", Some(&token("alice")), None, Vec::new()).await;
    let listed: Vec<&Value> = disc.json["verbs"].as_array().unwrap().iter().filter(|v| v["route"] == DENY).collect();
    assert_eq!(listed.len(), 1, "the route lists once: {}", disc.text);
    assert_eq!(listed[0]["ownedByCaller"], false, "and as the native, not as alice's record: {}", disc.text);
    let e = enc(DENY);
    let cases = [
        ("POST", upload_path(DENY), Some("application/wasm"), w.clone()),
        ("PUT", format!("/act/{e}/code"), Some("application/wasm"), w.clone()),
        ("DELETE", format!("/act/{e}/code"), None, Vec::new()),
        ("PUT", format!("/act/{e}/policy"), Some("application/json"), br#"{"execute":["public"]}"#.to_vec()),
        ("PUT", format!("/act/{e}/props"), Some("application/json"), br#"{"dataProperties":[]}"#.to_vec()),
        ("POST", format!("/act/{e}/rollback"), Some("application/json"), br#"{"sha256":"x"}"#.to_vec()),
    ];
    for (m, p, c, b) in cases {
        let r = call(&rg.st, m, &p, Some(&token("alice")), c, b).await;
        assert_forbidden(&r, NATIVE_KEY, &format!("{m} {p}"));
    }
    assert_eq!(who_answers(&rg, "feed/1:tally").await, NATIVE_BODY, "a refused write displaced the native");
    assert_eq!(stored_routes(&rg).len(), 1, "the record is still stored");

    // No management read serves the record. The native's own write policy gates these, and none names the
    // record's owner or carries its sha, whoever asks.
    let sha = rg.mem.deployments().expect("deployments").into_iter().next().expect("the record").sha256;
    for who in ["host", "alice"] {
        for prop in ["history", "meta", "policy", "props", "code"] {
            let r = call(&rg.st, "GET", &format!("/act/{e}/{prop}"), Some(&token(who)), None, Vec::new()).await;
            assert!(!r.text.contains("alice"), "{who} GET :verb/{prop} names the record's owner: {}", r.text);
            assert!(!r.text.contains(&sha), "{who} GET :verb/{prop} carries the record's sha: {}", r.text);
        }
    }
    // Each read answers as the native does: the history is write-gated (the record's owner is refused, the
    // native's owner finds none), a native has no stored code, and it declares no properties.
    let r = call(&rg.st, "GET", &format!("/act/{e}/history"), Some(&token("alice")), None, Vec::new()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "alice GET :verb/history: {}", r.text);
    let r = call(&rg.st, "GET", &format!("/act/{e}/history"), Some(&token("host")), None, Vec::new()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "a native has no history: {}", r.text);
    for who in ["host", "alice"] {
        let r = call(&rg.st, "GET", &format!("/act/{e}/code"), Some(&token(who)), None, Vec::new()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{who}: a native has no stored code: {}", r.text);
        assert_eq!(r.json["detail"], "no code stored", "{who}: a native has no source to lose");
        let r = call(&rg.st, "GET", &format!("/act/{e}/props"), Some(&token(who)), None, Vec::new()).await;
        assert_eq!(r.status, StatusCode::OK, "{who} GET :verb/props: {}", r.text);
        assert_eq!(
            r.json["dataProperties"],
            serde_json::json!([]),
            "{who}: the native declares no properties: {}",
            r.text
        );
    }

    // A host that does not register the native serves the record again.
    let after = rig_over(mem, &[]);
    assert_ne!(who_answers(&after, "feed/1:tally").await, NATIVE_BODY, "the stored record is live again");
}

/// A property the dormant record declared owner-only stays declared after the native registers: a sibling verb's
/// props write naming it gets the same refusal as before.
async fn native_shadow_a_dormant_records_property_declaration_still_conflicts() {
    let Some(w) = wc() else { return };
    let mem: Arc<dyn Store> = Arc::new(MemStore::new());
    let first = rig_over(mem.clone(), &[]);
    for route in [DENY, "feed/{id}:other"] {
        let up = upload(&first, &token("alice"), route, w.clone()).await;
        assert_eq!(up.status, StatusCode::CREATED, "seed {route}: {}", up.text);
    }
    let decl = br#"{"dataProperties":[{"name":"secret","acl":{"read":["owner"],"write":["owner"]}}]}"#.to_vec();
    let put = call(
        &first.st,
        "PUT",
        &format!("/act/{}/props", enc(DENY)),
        Some(&token("alice")),
        Some("application/json"),
        decl.clone(),
    )
    .await;
    assert!(put.status.is_success(), "declare: {} {}", put.status, put.text);
    let sibling = format!("/act/{}/props", enc("feed/{id}:other"));
    let before = call(&first.st, "PUT", &sibling, Some(&token("alice")), Some("application/json"), decl.clone()).await;
    assert!(
        !before.status.is_success(),
        "control: a second verb may not redeclare the name: {} {}",
        before.status,
        before.text
    );

    let rg = rig_over(mem, &[(DENY, None)]);
    let after = call(&rg.st, "PUT", &sibling, Some(&token("alice")), Some("application/json"), decl).await;
    assert_eq!(
        (after.status, &after.json["detail"]),
        (before.status, &before.json["detail"]),
        "registering the native changed the answer: {}",
        after.text
    );
}

/// An operator reset wipes every stored definition but not the natives, so their keys stay closed to a deployment.
async fn native_shadow_a_reset_keeps_the_natives_and_their_refusals() {
    let rg = rig();
    rg.st.exec.reset().expect("reset");
    assert_eq!(who_answers(&rg, "feed/1:tally").await, NATIVE_BODY, "the native answers after a reset");
    let key = upload(&rg, &token("alice"), DENY, b"junk".to_vec()).await;
    assert_forbidden(&key, NATIVE_KEY, "a write at the native's key after a reset");
    let shadow = upload(&rg, &token("alice"), "feed/7:tally", b"junk".to_vec()).await;
    assert_forbidden(&shadow, NATIVE_SHADOW, "a shadowing write after a reset");
    assert!(stored_routes(&rg).is_empty(), "a refused write stored a record");
}

/// The property-plane refusal runs before the per-principal slot and the wasm permit: with both exhausted a write
/// at a native route is still 403, not 429 or 503, while the same write elsewhere meets the cap.
async fn native_shadow_the_property_plane_refusal_takes_no_slot_or_permit() {
    let mut rg = rig();
    {
        let st = Arc::get_mut(&mut rg.st).expect("sole owner");
        st.principal_inflight = Arc::new(crate::principal_inflight::PrincipalInflight::new(Some(1), None));
        st.wasm_limiter = Arc::new(tokio::sync::Semaphore::new(0));
    }
    let alice = crate::auth::Principal { subject: Some("alice".to_string()), ..Default::default() };
    let _held = rg.st.principal_inflight.try_acquire(&rg.st, &alice, DENY).expect("slot").expect("alice is capped");
    let ctl = call(
        &rg.st,
        "PUT",
        &format!("/act/{}/policy", enc("elsewhere/1:x")),
        Some(&token("alice")),
        Some("application/json"),
        br#"{"execute":["public"]}"#.to_vec(),
    )
    .await;
    assert_eq!(ctl.status, StatusCode::TOO_MANY_REQUESTS, "control: the cap is live: {}", ctl.text);

    for (route, detail) in [(DENY, NATIVE_KEY), ("feed/7:tally", NATIVE_SHADOW)] {
        let e = enc(route);
        let cases = [
            ("PUT", format!("/act/{e}/code"), "application/wasm", b"junk".to_vec()),
            ("PUT", format!("/act/{e}/policy"), "application/json", br#"{"execute":["public"]}"#.to_vec()),
            ("POST", format!("/act/{e}/rollback"), "application/json", br#"{"sha256":"x"}"#.to_vec()),
        ];
        for (m, p, c, b) in cases {
            let r = call(&rg.st, m, &p, Some(&token("alice")), Some(c), b).await;
            assert_forbidden(&r, detail, &format!("{m} {p} with the cap and the permits exhausted"));
        }
    }
}

/// A malformed body at a native route is the native refusal, not a body error: the refusal precedes the body checks.
async fn native_shadow_the_refusal_precedes_the_body_checks() {
    let rg = rig();
    let e = enc(DENY);
    let dup = br#"{"execute":["public"],"execute":["owner"]}"#.to_vec();
    let nul = br#"{"execute":["a\u0000"]}"#.to_vec();
    for body in [dup, nul] {
        for (m, p) in [
            ("PUT", format!("/act/{e}/policy")),
            ("PUT", format!("/act/{e}/props")),
            ("POST", format!("/act/{e}/rollback")),
        ] {
            let r = call(&rg.st, m, &p, Some(&token("alice")), Some("application/json"), body.clone()).await;
            assert_forbidden(&r, NATIVE_KEY, &format!("{m} {p} with a malformed body"));
        }
    }
}

/// The early refusal yields to the credential's own refusals: a path-scoped sub-token and a read-only delegated
/// token get their own codes at a native route, not the native's.
async fn native_shadow_a_sub_token_or_a_read_only_grant_keeps_its_own_refusal() {
    use crate::tests::grants_tests::{create, SECRET};
    let rg = rig();
    let now = crate::store::now_unix();
    let sub = crate::auth::mint_hs256(
        &serde_json::json!({"sub": "alice", "aud": crate::auth::SUBTOKEN_AUD, "prefix": "feed/", "iat": now, "exp": now + 600}),
        SECRET,
    );
    let g = create(&rg.st, &token("alice"), "bob", serde_json::json!({"read_only": true})).await;
    let id = g["id"].as_str().expect("grant id").to_string();
    let x = crate::tests::grants_exchange_tests::ok(
        crate::tests::grants_exchange_tests::xchg(
            &rg.st,
            &id,
            &token("bob"),
            crate::tests::grants_exchange_tests::ACCESS_TYPE,
        )
        .await,
    );
    let delegated = x.json["access_token"].as_str().expect("access_token").to_string();

    let r = call(
        &rg.st,
        "PUT",
        &format!("/act/{}/code", enc(DENY)),
        Some(&sub),
        Some("application/wasm"),
        b"junk".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "sub-token PUT code: {}", r.text);
    assert!(r.text.contains("path-scoped sub-token"), "the sub-token's own refusal, not the native's: {}", r.text);
    let r = call(
        &rg.st,
        "PUT",
        &format!("/act/{}/code", enc(DENY)),
        Some(&delegated),
        Some("application/wasm"),
        b"junk".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "read-only grant PUT code: {}", r.text);
    assert_eq!(r.json["restact_code"], "delegation-bound", "the grant's own refusal, not the native's: {}", r.text);
}

/// A query parameter on a native's property: a write keeps the native's refusal, a read is `400` like any verb's
/// (ADR-0219).
async fn native_shadow_a_parameter_on_a_natives_property_changes_only_the_reads() {
    let rg = rig();
    let alice = token("alice");
    let e = enc(DENY);
    let json = Some("application/json");
    for (m, prop, ctype, body) in [
        ("PUT", "code", Some("application/wasm"), "junk"),
        ("DELETE", "code", None, ""),
        ("PUT", "policy", json, r#"{"execute":["public"]}"#),
        ("PUT", "props", json, r#"{"dataProperties":[]}"#),
        ("POST", "rollback", json, r#"{"sha256":"x"}"#),
    ] {
        for q in ["_cascade=refuse", "zz=1", "access_token=x"] {
            let path = format!("/act/{e}/{prop}?{q}");
            let r = call(&rg.st, m, &path, Some(&alice), ctype, body.into()).await;
            assert_forbidden(&r, NATIVE_KEY, &format!("{m} {path}"));
        }
    }
    for at in [e.as_str(), "feed/1:tally"] {
        for prop in ["meta", "policy", "props"] {
            let path = format!("/act/{at}/{prop}");
            let r = call(&rg.st, "GET", &path, Some(&alice), None, Vec::new()).await;
            assert_eq!(r.status, StatusCode::OK, "control GET {path}: {}", r.text);
            for (q, name) in [("_cascade=refuse", "_cascade"), ("zz=1", "zz"), ("access_token=x", "access_token")] {
                let r = call(&rg.st, "GET", &format!("{path}?{q}"), Some(&alice), None, Vec::new()).await;
                assert_eq!(r.status, StatusCode::BAD_REQUEST, "GET {path}?{q}: {}", r.text);
                assert_eq!(r.json["errors"][0]["source"]["parameter"], name, "GET {path}?{q}: {}", r.text);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_shadow_deny_opt_in_and_specificity_cases() {
    crate::tests::test_support::run_async_cases!(
        native_shadow_a_write_at_a_native_key_is_refused_whatever_the_opt_in,
        native_shadow_anonymous_write_at_a_native_key_is_401_not_403,
        native_shadow_a_more_specific_definition_under_a_deny_native_is_refused,
        native_shadow_the_refusal_does_not_depend_on_who_asks,
        native_shadow_a_removal_at_a_shadowing_route_is_not_refused_as_shadowing,
        native_shadow_a_less_specific_or_unrelated_definition_is_admitted_and_the_native_still_wins,
        native_shadow_an_allow_native_admits_a_more_specific_definition_and_it_wins,
        native_shadow_the_opt_in_is_per_native,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_shadow_stored_dormant_reset_and_precedence_cases() {
    crate::tests::test_support::run_async_cases!(
        native_shadow_a_stored_shadowing_definition_keeps_winning_can_be_removed_and_cannot_be_replaced,
        native_shadow_an_allow_native_admits_a_policy_write_at_a_more_specific_route,
        native_shadow_a_stored_exact_key_definition_is_dormant_and_takes_no_write,
        native_shadow_a_dormant_records_property_declaration_still_conflicts,
        native_shadow_a_reset_keeps_the_natives_and_their_refusals,
        native_shadow_the_property_plane_refusal_takes_no_slot_or_permit,
        native_shadow_the_refusal_precedes_the_body_checks,
        native_shadow_a_sub_token_or_a_read_only_grant_keeps_its_own_refusal,
        native_shadow_a_parameter_on_a_natives_property_changes_only_the_reads,
    );
}
