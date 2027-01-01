//! restact#204: create-only deploy and verb policy writes are atomic ACROSS PostgreSQL nodes.
//!
//! Two nodes = two `connect_serialized` backends (own pools, own `PgCoordinator`) over one
//! database. No LISTEN loop runs, so a node's in-memory registry stays stale on purpose: every
//! decision must re-read the committed route under the cluster lock. In one test process both
//! nodes share the static `with_verb_key` map, so the two-node cells prove the RE-READ; the
//! advisory lock itself is pinned by `pg_vcr_verb_lock_is_cluster_wide` and
//! `pg_vcr_strict_management_write_waits_for_its_anchor`, which hold the key from a raw session.
//! Components are runner-free WAT, so this runs before the JS runner is built.
//! Skips without `RESTACT_DATABASE_URL`; fails under `RESTACT_TEST_REQUIRE_PG`.
// The feature gate lives here so `tests.rs` can declare the module with the exact `#[cfg(test)]` the
// ADR-0100 B.6 print-allowlist guard recognizes as test code.
#![cfg(feature = "postgres")]
// The PG_SHARED read guard is held across awaits on purpose (it only excludes the exclusive
// off-switch test), as in object_count_tests.
#![allow(clippy::await_holding_lock, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::Store;
use crate::tests::grants_tests::{token, uniq, PG_SHARED};
use crate::tests::link_at_deploy_tests::verb_component;

struct Node {
    st: Arc<AppState>,
    store: Arc<dyn Store>,
    backend: Arc<crate::pg::PgBackend>,
}

fn node(
    budget: crate::pg::test_support::Budget,
    url: &str,
    native: Option<(&str, &str)>,
    binding: crate::policy::ObjectBinding,
) -> Node {
    let pg = crate::pg::test_support::connect_in(budget, url).expect("connect the PostgreSQL test backend");
    let st = crate::tests::anchored_definitions_tests::shared_coordinator_state_on(
        pg.store.clone(),
        pg.coordinator.clone(),
        native,
        binding,
    );
    Node { st, store: pg.store.clone(), backend: crate::pg::test_support::node_of(&pg) }
}

/// Two nodes over one database, or `None` (skip) without a URL. Holds the shared PG guard.
fn two_nodes(native: Option<(&str, &str)>) -> Option<(std::sync::RwLockReadGuard<'static, ()>, Node, Node)> {
    two_nodes_bound(native, crate::policy::ObjectBinding::Implicit)
}

fn two_nodes_bound(
    native: Option<(&str, &str)>,
    binding: crate::policy::ObjectBinding,
) -> Option<(std::sync::RwLockReadGuard<'static, ()>, Node, Node)> {
    two_nodes_spare(native, binding, 0).map(|(g, a, b, _)| (g, a, b))
}

/// Like [`two_nodes_bound`], plus the budget for `spare` more nodes, reserved up front with the pair so a
/// test never waits for connection units while it already holds two nodes.
fn two_nodes_spare(
    native: Option<(&str, &str)>,
    binding: crate::policy::ObjectBinding,
    spare: u32,
) -> Option<(std::sync::RwLockReadGuard<'static, ()>, Node, Node, crate::pg::test_support::Budget)> {
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_vcr: RESTACT_DATABASE_URL unset");
            return None;
        }
    };
    let g = PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    use crate::pg::test_support as ts;
    let mut budget = ts::reserve((2 + spare) * ts::POOLS_WEIGHT);
    let a = node(budget.split(ts::POOLS_WEIGHT), &url, native, binding);
    let b = node(budget.split(ts::POOLS_WEIGHT), &url, native, binding);
    Some((g, a, b, budget))
}

/// One node plus `lockers` raw sessions, reserved in one call. Keep the returned `Scope` alive: it makes the
/// leftover budget the thread's allowance for `raw_conn`.
fn one_node_with_lockers(
    binding: crate::policy::ObjectBinding,
    lockers: u32,
) -> Option<(std::sync::RwLockReadGuard<'static, ()>, Node, crate::pg::test_support::Scope)> {
    let url = match std::env::var("RESTACT_DATABASE_URL") {
        Ok(u) if !u.is_empty() => u,
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP pg_vcr: RESTACT_DATABASE_URL unset");
            return None;
        }
    };
    let g = PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    use crate::pg::test_support as ts;
    let mut budget = ts::reserve(ts::POOLS_WEIGHT + lockers);
    let a = node(budget.split(ts::POOLS_WEIGHT), &url, None, binding);
    Some((g, a, ts::scope(budget)))
}

/// A unique object part (alphanumeric) for this run.
fn obj() -> String {
    let t: String = uniq("vcr").chars().filter(char::is_ascii_alphanumeric).collect();
    format!("vcr{}", t.to_lowercase())
}

fn route() -> String {
    format!("{}:go", obj())
}

async fn send(
    n: &Node,
    method: &str,
    uri: &str,
    tok: &str,
    ctype: Option<&str>,
    extra: &[(&str, &str)],
    body: Vec<u8>,
) -> (StatusCode, HeaderMap, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp =
        crate::grants::test_router(&n.st).oneshot(b.body(Body::from(body)).expect("request")).await.expect("response");
    let (status, h) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    (status, h, String::from_utf8_lossy(&bytes).to_string())
}

/// POST /act/modules for `route` with `bytes`; `create_only` adds `If-None-Match: *`.
async fn deploy(n: &Node, route: &str, tok: &str, create_only: bool, bytes: Vec<u8>) -> (StatusCode, String) {
    let inm: &[(&str, &str)] = if create_only { &[("if-none-match", "*")] } else { &[] };
    let (s, _, b) =
        send(n, "POST", &format!("/act/modules?verb={route}&kind=action"), tok, Some("application/wasm"), inm, bytes)
            .await;
    (s, b)
}

fn sha_of(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).expect("201 body is JSON")["sha256"]
        .as_str()
        .expect("sha256 in body")
        .to_string()
}

fn stored(n: &Node, route: &str) -> crate::store::DeploymentRecord {
    n.store.deployment(route).expect("store read").unwrap_or_else(|| panic!("no stored deployment for {route}"))
}

fn v1() -> Vec<u8> {
    verb_component("")
}
fn v2() -> Vec<u8> {
    verb_component("(core module)")
}

/// A component no other test deploys. Blobs are content-addressed and the database is shared, so a test that removes
/// its verb's blob must not use `v1()`: that sha is the code of every verb the other tests deploy from it.
fn unique_component() -> Vec<u8> {
    verb_component(&format!("(@custom \"fixture\" \"{}\")", obj()))
}

async fn policy_put(n: &Node, route: &str, tok: &str, if_match: Option<&str>, body: serde_json::Value) -> StatusCode {
    let im: Vec<(&str, &str)> = if_match.map(|e| vec![("if-match", e)]).unwrap_or_default();
    send(n, "PUT", &format!("/act/{route}/policy"), tok, Some("application/json"), &im, body.to_string().into_bytes())
        .await
        .0
}

async fn pg_vcr_create_only_sequential() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    let (sa, ba) = deploy(&a, &route, &alice, true, v1()).await;
    assert_eq!(sa, StatusCode::CREATED, "{ba}");
    let (sb, bb) = deploy(&b, &route, &alice, true, v2()).await;
    assert_eq!(
        sb,
        StatusCode::PRECONDITION_FAILED,
        "node B answered from its stale registry, not the committed route: {bb}"
    );
    assert_eq!(stored(&a, &route).sha256, sha_of(&ba), "the refused create-only must change nothing");
}

async fn pg_vcr_create_only_concurrent() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let alice = token("alice");
    for i in 0..8 {
        let r = format!("{}x{i}:go", obj());
        let ((sa, ba), (sb, bb)) = tokio::join!(deploy(&a, &r, &alice, true, v1()), deploy(&b, &r, &alice, true, v2()));
        let mut got = [sa, sb];
        got.sort();
        assert_eq!(
            got,
            [StatusCode::CREATED, StatusCode::PRECONDITION_FAILED],
            "route {r}: exactly one 201 and one 412 ({ba} / {bb})"
        );
        let winner = if sa == StatusCode::CREATED { sha_of(&ba) } else { sha_of(&bb) };
        assert_eq!(stored(&a, &r).sha256, winner, "route {r}: the stored code is the winner's");
    }
}

async fn pg_vcr_policy_put_keeps_peer_reupload() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    b.st.exec.reload_route(&route); // B now holds v1 and keeps it: no LISTEN loop runs
    let (s, body) = deploy(&a, &route, &alice, false, v2()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    assert_eq!(policy_put(&b, &route, &alice, None, json!({"execute": "public"})).await, StatusCode::NO_CONTENT);
    let rec = stored(&a, &route);
    assert_eq!(
        rec.sha256,
        sha_of(&body),
        "B's policy write re-persisted the code B last saw and dropped A's re-upload"
    );
    assert!(rec.execute.iter().any(|e| e == "public"), "the policy write itself applied: {:?}", rec.execute);
}

async fn pg_vcr_reupload_keeps_peer_policy() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    b.st.exec.reload_route(&route);
    assert_eq!(policy_put(&b, &route, &alice, None, json!({"execute": "public"})).await, StatusCode::NO_CONTENT);
    let (s, body) = deploy(&a, &route, &alice, false, v2()).await; // owner re-upload keeps the policy (D3)
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let rec = stored(&a, &route);
    assert_eq!(rec.sha256, sha_of(&body));
    assert!(
        rec.execute.iter().any(|e| e == "public"),
        "A kept the policy it last saw and dropped B's write: {:?}",
        rec.execute
    );
}

async fn pg_vcr_stale_if_match_refused() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    b.st.exec.reload_route(&route);
    let (s, h, t) = send(&b, "GET", &format!("/act/{route}/policy"), &alice, None, &[], vec![]).await;
    assert_eq!(s, StatusCode::OK, "{t}");
    let e1 = h.get(header::ETAG).expect("policy ETag").to_str().unwrap().to_string();
    assert_eq!(policy_put(&a, &route, &alice, None, json!({"execute": "public"})).await, StatusCode::NO_CONTENT);
    let s = policy_put(&b, &route, &alice, Some(&e1), json!({"execute": "owner"})).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "B compared If-Match with its stale local policy tag");
}

async fn pg_vcr_plain_post_cannot_take_peer_route() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice, bob) = (route(), token("alice"), token("bob"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    let (s, body) = deploy(&b, &route, &bob, false, v2()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "B treated A's fresh route as free: {body}");
    assert_eq!(stored(&a, &route).owner, "alice", "the stored owner must stay alice");
}

/// POST /act/modules under `If-Match: tag`, with `extra` query parameters.
async fn deploy_if(n: &Node, route: &str, tok: &str, tag: &str, extra: &str, bytes: Vec<u8>) -> (StatusCode, String) {
    let uri = format!("/act/modules?verb={route}&kind=action{extra}");
    let (s, _, b) = send(n, "POST", &uri, tok, Some("application/wasm"), &[("if-match", tag)], bytes).await;
    (s, b)
}

fn deployment_tag(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body).expect("201 body is JSON")["deploymentTag"]
        .as_str()
        .unwrap_or_else(|| panic!("no deploymentTag: {body}"))
        .to_string()
}

async fn pg_vcr_if_match_compares_the_committed_deployment() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    let (s, body) = deploy(&a, &route, &alice, false, v1()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let old = deployment_tag(&body);
    b.st.exec.reload_route(&route); // B keeps this definition: no LISTEN loop runs
    let (s, body) = deploy_if(&a, &route, &alice, &old, "&fuel=2000000", v1()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let (new, sha) = (deployment_tag(&body), stored(&a, &route).sha256);
    let (s, body) = deploy_if(&b, &route, &alice, &old, "", v2()).await;
    assert_eq!(s, StatusCode::PRECONDITION_FAILED, "B compared with its stale definition: {body}");
    assert_eq!(stored(&a, &route).sha256, sha, "the refused deploy wrote");
    let (s, body) = deploy_if(&b, &route, &alice, &new, "", v2()).await;
    assert_eq!(s, StatusCode::CREATED, "B refused the committed tag: {body}");
}

async fn pg_vcr_if_match_concurrent() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let alice = token("alice");
    for i in 0..8 {
        let r = format!("{}y{i}:go", obj());
        let (s, body) = deploy(&a, &r, &alice, false, v1()).await;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        let tag = deployment_tag(&body);
        let ((sa, ba), (sb, bb)) = tokio::join!(
            deploy_if(&a, &r, &alice, &tag, "&fuel=2000000", v1()),
            deploy_if(&b, &r, &alice, &tag, "&fuel=3000000", v2())
        );
        let mut got = [sa, sb];
        got.sort();
        assert_eq!(
            got,
            [StatusCode::CREATED, StatusCode::PRECONDITION_FAILED],
            "route {r}: exactly one 201 and one 412 ({ba} / {bb})"
        );
        let winner = if sa == StatusCode::CREATED { sha_of(&ba) } else { sha_of(&bb) };
        assert_eq!(stored(&a, &r).sha256, winner, "route {r}: the stored code is the winner's");
    }
}

/// A native default is never dropped by the route refresh, and its key takes no write.
async fn pg_vcr_native_default_survives_refresh() {
    let r = route();
    let Some((_g, _a, b)) = two_nodes(Some((&r, "alice"))) else { return };
    let alice = token("alice");
    let (s, body) = deploy(&b, &r, &alice, true, v1()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "a native's key takes no write: {body}");
    assert!(body.contains("provided by the server"), "the native-key refusal: {body}");
    let (s, _, t) = send(&b, "GET", &format!("/act/{r}"), &alice, None, &[], vec![]).await;
    assert_eq!(s, StatusCode::OK, "the native default must still resolve: {t}");
}

/// Coupled binding: the deploy takes the anchor's object lock AND the verb key in one `with_locks`
/// call on PgCoordinator; one create-only wins and the backing object is untouched.
async fn pg_vcr_strict_create_only_two_keys() {
    let Some((_g, a, b)) = two_nodes_bound(None, crate::policy::ObjectBinding::Strict) else { return };
    let alice = token("alice");
    let o = obj();
    put_json(&a, &o, "alice").await;
    let r = format!("{o}:go");
    let ((sa, ba), (sb, bb)) = tokio::join!(deploy(&a, &r, &alice, true, v1()), deploy(&b, &r, &alice, true, v2()));
    let mut got = [sa, sb];
    got.sort();
    assert_eq!(
        got,
        [StatusCode::CREATED, StatusCode::PRECONDITION_FAILED],
        "exactly one 201 and one 412 ({ba} / {bb})"
    );
    assert!(
        a.store.list_objects().expect("list objects").iter().any(|p| p.trim_matches('/') == o),
        "the backing object still exists"
    );
}

/// #1169: under a coupled binding reown takes the anchor's cluster lock, like every other management write.
async fn pg_vcr_reown_waits_for_the_anchor_lock() {
    use crate::reown::{reown_verb_record, Env, MoveVerb, Progress, RecordMove, ReownRequest};
    struct Mover<'a>(&'a dyn Store);
    impl MoveVerb for Mover<'_> {
        fn move_verb(
            &self,
            route: &str,
            from: &str,
            to: &str,
        ) -> Option<Result<crate::executors::ReownVerbOutcome, crate::wasm_exec::DeployError>> {
            match reown_verb_record(self.0, route, from, to) {
                RecordMove::NotSelected => None,
                RecordMove::Refused(e) | RecordMove::Uncertain(e) => Some(Err(e)),
                RecordMove::Moved { outcome, .. } => Some(Ok(outcome)),
            }
        }
    }
    let Some((_g, a, b)) = two_nodes_bound(None, crate::policy::ObjectBinding::Strict) else { return };
    let anchor = format!("ws/{}", obj());
    let route = format!("{anchor}:go");
    let mut rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": route, "kind": "action", "sha256": "", "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
    }))
    .expect("record");
    rec.owner = "bob".into();
    rec.sha256 = crate::store::sha256_hex(route.as_bytes());
    a.store.put_blob(&rec.sha256, route.as_bytes()).expect("blob");
    a.store.put_deployment(&rec).expect("deployment");

    let (held_tx, held_rx) = std::sync::mpsc::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let (a_co, anchor2) = (a.st.coordinator.clone(), anchor.clone());
    let holder = std::thread::spawn(move || {
        a_co.with_locks(&[anchor2.as_str()], &mut || {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(std::time::Duration::from_secs(30));
            Ok(())
        })
        .expect("hold the anchor on node A");
    });
    held_rx.recv().expect("node A holds the anchor");

    let (b_store, b_co, path) = (b.store.clone(), b.st.coordinator.clone(), anchor.clone());
    let mover_thread = std::thread::spawn(move || {
        let mover = Mover(b_store.as_ref());
        let env = Env {
            store: b_store.as_ref(),
            coordinator: b_co.as_ref(),
            verbs: &mover,
            updated_by: "op",
            lock_anchors: true,
            mark: crate::replay_floor::MarkSource::None,
        };
        let req = ReownRequest::new("bob", "alice", &path, true, false).expect("request");
        crate::reown::run(&env, &req, &mut Progress::default(), &mut |_| Ok(())).expect("reown");
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(stored(&a, &route).owner, "bob", "reown on node B moved the verb while node A held the anchor lock");
    release_tx.send(()).unwrap();
    holder.join().expect("holder");
    mover_thread.join().expect("reown finishes after the release");
    assert_eq!(stored(&a, &route).owner, "alice");
}

/// #1167: an instance-path write authorizes against the definition the STORE resolves, not this node's stale registry.
async fn pg_vcr_instance_write_sees_peer_specific_definition() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (o, alice, bob) = (obj(), token("alice"), token("bob"));
    let generic = format!("{o}/{{id}}:go");
    assert_eq!(deploy(&a, &generic, &alice, false, v1()).await.0, StatusCode::CREATED);
    assert_eq!(policy_put(&a, &generic, &alice, None, json!({"write": ["sub:bob"]})).await, StatusCode::NO_CONTENT);
    b.st.exec.reload_route(&generic); // B holds the generic definition and nothing more
    assert_eq!(deploy(&a, &format!("{o}/{{id}}/b/{{id}}:go"), &alice, false, v1()).await.0, StatusCode::CREATED); // owner-only
    let (s, _, body) =
        send(&b, "PUT", &format!("/act/{o}/x/b/y:go/code"), &bob, Some("application/wasm"), &[], v1()).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "B authorized against its stale generic definition: {body}");
    assert!(
        b.store.deployment(&format!("{o}/x/b/y:go")).expect("store read").is_none(),
        "a refused write must store nothing"
    );
}

// ---- restact#1168: property declarations are checked against the store, under a per-pattern lock ----

async fn props_put(n: &Node, route: &str, tok: &str) -> (StatusCode, String) {
    let (s, _, b) = send(
        n,
        "PUT",
        &format!("/act/{route}/props"),
        tok,
        Some("application/json"),
        &[],
        br#"{"dataProperties":[{"name":"count"}]}"#.to_vec(),
    )
    .await;
    (s, b)
}

/// `o:a` and `o:b` deployed through A, both loaded on B (no declaration yet).
async fn two_verbs(a: &Node, b: &Node, o: &str, tok: &str) {
    for v in ["a", "b"] {
        let r = format!("{o}:{v}");
        assert_eq!(deploy(a, &r, tok, false, v1()).await.0, StatusCode::CREATED);
        b.st.exec.reload_route(&r);
    }
}

fn declared(n: &Node, o: &str) -> usize {
    ["a", "b"].iter().map(|v| stored(n, &format!("{o}:{v}")).data_properties.len()).sum()
}

async fn pg_vcr_props_conflict_across_nodes() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let alice = token("alice");
    // Sequential: B's registry is stale (no LISTEN loop), the store holds A's declaration.
    let o = obj();
    two_verbs(&a, &b, &o, &alice).await;
    let (s, body) = props_put(&a, &format!("{o}:a"), &alice).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let (s, body) = props_put(&b, &format!("{o}:b"), &alice).await;
    assert_eq!(s, StatusCode::CONFLICT, "node B checked its stale registry, not the stored declarations: {body}");
    assert_eq!(declared(&a, &o), 1, "the refused declaration must store nothing");
    // Concurrent: exactly one of two simultaneous declarations commits.
    for i in 0..8 {
        let o = format!("{}p{i}", obj());
        two_verbs(&a, &b, &o, &alice).await;
        let (ra, rb) = (format!("{o}:a"), format!("{o}:b"));
        let ((sa, ba), (sb, bb)) = tokio::join!(props_put(&a, &ra, &alice), props_put(&b, &rb, &alice));
        let mut got = [sa, sb];
        got.sort();
        assert_eq!(
            got,
            [StatusCode::NO_CONTENT, StatusCode::CONFLICT],
            "object {o}: exactly one 204 and one 409 ({ba} / {bb})"
        );
        assert_eq!(declared(&a, &o), 1, "object {o}: the store declares count once");
    }
}

/// A declaration overlapping one only the database holds is judged against it: a `shared` one is
/// refused, the same owner's instance one is stored with the warning, and the history lists the other.
async fn pg_vcr_overlapping_declaration_is_decided_from_the_database() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (alice, o) = (token("alice"), obj());
    let (literal, wild) = (format!("{o}/x:a"), format!("{o}/%7Bid%7D:b"));
    let (stored_literal, stored_wild) = (literal.clone(), format!("{o}/{{id}}:b"));
    for route in [&literal, &wild] {
        assert_eq!(deploy(&a, route, &alice, false, v1()).await.0, StatusCode::CREATED);
    }
    b.st.exec.reload_route(&stored_literal);
    b.st.exec.reload_route(&stored_wild);
    let (s, body) = props_put(&a, &literal, &alice).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");

    let shared = br#"{"dataProperties":[{"name":"count","scope":"shared"}]}"#.to_vec();
    let uri = format!("/act/{wild}/props");
    let (s, _, body) = send(&b, "PUT", &uri, &alice, Some("application/json"), &[], shared).await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert!(stored(&a, &stored_wild).data_properties.is_empty(), "the refused declaration stores nothing");

    let instance = br#"{"dataProperties":[{"name":"count"}]}"#.to_vec();
    let (s, headers, body) = send(&b, "PUT", &uri, &alice, Some("application/json"), &[], instance).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let warnings: Vec<_> = headers.get_all("restact-warning").iter().filter_map(|v| v.to_str().ok()).collect();
    assert_eq!(warnings, ["property-overlap"]);
    assert_eq!(stored(&a, &stored_wild).data_properties.len(), 1);

    let (s, _, body) = send(&b, "GET", &format!("/act/{wild}/history"), &alice, None, &[], Vec::new()).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let got: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        got["propertyOverlaps"],
        json!([{"name": "count", "kind": "same-level", "route": stored_literal}]),
        "{body}"
    );
}

/// The declaration read yields the listed, kept records and no other, past one batch of them, and
/// fails on one of those it cannot parse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_declarations_are_read_for_the_matching_routes_only() {
    crate::pg::identity_key_tests::with_scratch("pg_vcr_declarations", |url| {
        let store = crate::pg::identity_key_tests::node(&url);
        // A record is stored only over code the store holds.
        let code = b"code";
        let sha = crate::store::sha256_hex(code);
        store.put_blob(&sha, code).expect("blob");
        let put = |route: &str| {
            let rec = serde_json::from_value(json!({
                "route": route, "kind": "action", "sha256": sha, "fuel": 1, "memory_bytes": 1,
                "wall_clock_ms": 1, "owner": "alice", "data_properties": [{"name": "count"}],
            }));
            store.put_deployment(&rec.expect("record")).expect("store");
        };
        // Rewrites one row's record to `to`, a SQL expression over it, leaving its route listed.
        let spoil = |route: &str, to: &str| {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    let mut c = crate::pg::test_support::raw_connect(&url).await.expect("scratch connection");
                    sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE deployments SET record = {to} WHERE route = $1")))
                        .bind(route)
                        .execute(&mut c)
                        .await
                        .expect("spoil the record");
                });
            });
        };
        let bare = "jsonb_build_object('route', route)";
        let read = |prefixes: &[&str], keep: &dyn Fn(&str) -> bool| -> std::io::Result<Vec<String>> {
            let prefixes: Vec<String> = prefixes.iter().map(|p| (*p).to_string()).collect();
            let mut routes = Vec::new();
            store.visit_declarations(&prefixes, keep, &mut |d| {
                assert_eq!((d.policy.owner.as_str(), d.declared.len()), ("alice", 1), "{}", d.route);
                routes.push(d.route);
            })?;
            routes.sort();
            Ok(routes)
        };

        let many: Vec<String> = (0..150).map(|i| format!("t/{{id}}:m{i:03}")).collect();
        for route in many.iter().map(String::as_str).chain(["{id}/{id}:w", "t/y:skip", "t:short", "u/x:n"]) {
            put(route);
        }
        let mut want = many.clone();
        want.push("{id}/{id}:w".to_string());
        want.sort();
        let keep = |r: &str| !r.ends_with(":skip");
        assert_eq!(read(&["t/", "{id}/"], &keep).expect("read"), want);
        let ends = |r: &str| r.ends_with(":w") || r.ends_with(":short");
        assert_eq!(read(&[], &ends).expect("read with no prefix"), ["t:short", "{id}/{id}:w"]);

        // What is read of a record is what the other stores give of it.
        let rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
            "route": "v/x:a", "kind": "action", "sha256": sha, "fuel": 1, "memory_bytes": 1, "wall_clock_ms": 1,
            "owner": "alice", "read": ["owner", "sub:bob", "unknown"],
            "data_properties": [{"name": "b", "scope": "shared", "default": [1]}, {"name": "a"}],
        }))
        .expect("record");
        store.put_deployment(&rec).expect("store");
        let summary = |d: &crate::store::StoredDeclarations| {
            let declared: Vec<_> = d.declared.iter().map(|p| (p.name.clone(), p.scope.clone())).collect();
            (d.route.clone(), format!("{:?}", d.policy), declared)
        };
        let mut got = Vec::new();
        store.visit_declarations(&["v/".to_string()], &|_| true, &mut |d| got.push(summary(&d))).expect("read");
        assert_eq!(got, [summary(&rec.into())]);

        spoil("u/x:n", bare);
        spoil("t/y:skip", bare);
        assert_eq!(read(&["t/", "{id}/"], &keep).expect("a record not asked for is not read"), want);
        // Each row lacks, or misshapes, one thing the read needs.
        let unreadable = [
            bare,
            "'[]'::jsonb",
            "'null'::jsonb",
            "'\"text\"'::jsonb",
            "record - 'owner'",
            "record - 'read'",
            "record - 'data_properties'",
            "jsonb_set(record, '{read}', '1')",
            "jsonb_set(record, '{data_properties}', '{}')",
            "jsonb_set(record, '{data_properties}', '[\"count\"]')",
            "jsonb_set(record, '{data_properties}', '[[\"count\", \"instance\"]]')",
            "jsonb_set(record, '{data_properties,0,name}', '1')",
            "record #- '{data_properties,0,name}'",
            "record #- '{data_properties,0,scope}'",
        ];
        for (i, to) in unreadable.into_iter().enumerate() {
            let route = format!("t/{{id}}:m{:03}", 100 + i);
            spoil(&route, to);
            for prefixes in [&["t/", "{id}/"][..], &[]] {
                let e = read(prefixes, &|r| r == route).expect_err(to);
                assert_eq!(e.to_string(), "invalid deployments record (schema mismatch)", "{to}");
            }
        }
    })
    .await;
}

// ---- restact#204: a stale peer's management write is decided on the stored row, and the verb's
// cluster lock is a real advisory lock other sessions contend on ----

fn db_url() -> String {
    std::env::var("RESTACT_DATABASE_URL").expect("RESTACT_DATABASE_URL (checked by two_nodes)")
}

/// A raw session counted against the budget `one_node_with_lockers` reserved; needs its `Scope` open.
async fn raw_conn() -> sqlx::PgConnection {
    crate::pg::test_support::raw_connect(&db_url()).await.expect("raw connection")
}

async fn lock_key(conn: &mut sqlx::PgConnection, key: &str) {
    sqlx::query("SELECT pg_advisory_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(conn)
        .await
        .expect("take the advisory lock");
}

async fn unlock_key(conn: &mut sqlx::PgConnection, key: &str) {
    sqlx::query_scalar::<_, bool>("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
        .bind(key)
        .fetch_one(conn)
        .await
        .expect("release the advisory lock");
}

async fn put_json(n: &Node, path: &str, who: &str) {
    let (s, _, b) =
        send(n, "PUT", &format!("/act/{path}"), &token(who), Some("application/json"), &[], br#"{"k":"v"}"#.to_vec())
            .await;
    assert_eq!(s, StatusCode::CREATED, "{who} creates {path}: {b}");
}

/// A verb deleted on A is not brought back by a policy, props, rollback or code write on B.
async fn pg_vcr_stale_peer_writes_do_not_resurrect_a_deleted_verb() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let alice = token("alice");
    for op in ["policy", "props", "rollback", "code"] {
        let r = format!("{}{op}:go", obj());
        let (s, body) = deploy(&a, &r, &alice, false, v1()).await;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        b.st.exec.reload_route(&r);
        let sha = sha_of(&body);
        let (s, _, body) = send(&a, "DELETE", &format!("/act/{r}/code"), &alice, None, &[], vec![]).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{op}] delete on A: {body}");
        let (s, _, body) = match op {
            "policy" => {
                send(
                    &b,
                    "PUT",
                    &format!("/act/{r}/policy"),
                    &alice,
                    Some("application/json"),
                    &[],
                    br#"{"execute":"owner"}"#.to_vec(),
                )
                .await
            }
            "props" => {
                let (s, b_) = props_put(&b, &r, &alice).await;
                (s, HeaderMap::new(), b_)
            }
            "rollback" => {
                send(
                    &b,
                    "POST",
                    &format!("/act/{r}/rollback"),
                    &alice,
                    Some("application/json"),
                    &[],
                    json!({"sha256": sha}).to_string().into_bytes(),
                )
                .await
            }
            _ => send(&b, "PUT", &format!("/act/{r}/code"), &alice, Some("application/wasm"), &[], v2()).await,
        };
        assert_eq!(s, StatusCode::NOT_FOUND, "[{op}] on the peer after the delete: {body}");
        assert!(a.store.deployment(&r).expect("store read").is_none(), "[{op}] the deleted verb was resurrected");
    }
}

/// After A reowns a verb, its former owner's writes on B are refused; the new owner's succeed.
async fn pg_vcr_stale_peer_former_owner_cannot_undo_a_reown() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice, carol) = (route(), token("alice"), token("carol"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    b.st.exec.reload_route(&route);
    assert!(a.st.exec.reown(&route, "alice", "carol").is_some_and(|r| r.is_ok()), "reown on A");
    assert_eq!(stored(&a, &route).owner, "carol");

    assert_eq!(policy_put(&b, &route, &alice, None, json!({"execute": "public"})).await, StatusCode::FORBIDDEN);
    let (s, _, body) = send(&b, "DELETE", &format!("/act/{route}/code"), &alice, None, &[], vec![]).await;
    assert_eq!(s, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(policy_put(&b, &route, &carol, None, json!({"execute": "public"})).await, StatusCode::NO_CONTENT);
    assert_eq!(stored(&a, &route).owner, "carol");
}

/// A policy write on B after a peer's change keeps the peer's change, and the PUT's ETag is the
/// committed row's.
async fn pg_vcr_policy_etag_is_the_committed_rows_and_keeps_the_peer_change() {
    let Some((_g, a, b, mut spare)) = two_nodes_spare(None, crate::policy::ObjectBinding::Implicit, 1) else { return };
    let (route, alice) = (route(), token("alice"));
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    b.st.exec.reload_route(&route);
    assert_eq!(
        policy_put(&a, &route, &alice, None, json!({"write": ["owner", "sub:bob"]})).await,
        StatusCode::NO_CONTENT
    );

    let (s, h, body) = send(
        &b,
        "PUT",
        &format!("/act/{route}/policy"),
        &alice,
        Some("application/json"),
        &[],
        br#"{"execute":"owner"}"#.to_vec(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    let put_tag = h.get(header::ETAG).expect("PUT ETag").to_str().unwrap().to_string();
    let c = node(
        spare.split(crate::pg::test_support::POOLS_WEIGHT),
        &db_url(),
        None,
        crate::policy::ObjectBinding::Implicit,
    );
    let (s, h, body) = send(&c, "GET", &format!("/act/{route}/policy"), &alice, None, &[], vec![]).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    assert!(body.contains("sub:bob"), "A's change survived B's write: {body}");
    assert_eq!(
        h.get(header::ETAG).expect("GET ETag").to_str().unwrap(),
        put_tag,
        "the PUT's tag is the committed row's"
    );
}

/// How long a management write or deploy gets to finish, once its lock is released or when no lock is
/// held against it. The cells prove the lock wait, not how fast the body (validation, compile) runs on a
/// loaded shared database; a write that never finishes still fails, after this bound.
const RELEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// A management write waits for the verb's cluster lock (every spelling of a wildcard route shares
/// the canonical key), and an unrelated advisory-lock key does not block it.
async fn pg_vcr_verb_lock_is_cluster_wide() {
    let Some((_g, a, _scope)) = one_node_with_lockers(crate::policy::ObjectBinding::Implicit, 1) else { return };
    let (alice, o) = (token("alice"), obj());
    let a = Arc::new(a);
    let defined = format!("{o}/{{id}}:go");
    assert_eq!(deploy(&a, &defined, &alice, false, v1()).await.0, StatusCode::CREATED);
    let mut conn = raw_conn().await;

    for (i, (spelled, what)) in
        [(defined.clone(), "the defined spelling"), (format!("{o}/{{k}}:go"), "another wildcard spelling")]
            .into_iter()
            .enumerate()
    {
        let key = format!("verb:{o}/{{}}:go");
        let before = serde_json::to_value(stored(&a, &defined)).unwrap();
        lock_key(&mut conn, &key).await;
        let w = {
            let (a, alice) = (a.clone(), alice.clone());
            tokio::spawn(async move {
                policy_put(&a, &spelled, &alice, None, json!({"execute": ["owner", format!("sub:u{i}")]})).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let blocked = !w.is_finished();
        assert_eq!(
            serde_json::to_value(stored(&a, &defined)).unwrap(),
            before,
            "the write committed while the lock was held ({what})"
        );
        unlock_key(&mut conn, &key).await;
        let s = tokio::time::timeout(RELEASE_WAIT, w)
            .await
            .unwrap_or_else(|_| panic!("the PUT policy through {what} finishes once released"))
            .unwrap();
        assert!(blocked, "a write through {what} must wait for the verb's cluster lock");
        assert_eq!(s, StatusCode::NO_CONTENT);
    }

    lock_key(&mut conn, &format!("verb:{o}/other:go")).await;
    let s = tokio::time::timeout(
        RELEASE_WAIT,
        policy_put(&a, &defined, &alice, None, json!({"execute": ["owner", "sub:bob"]})),
    )
    .await
    .expect("another verb's lock must not block this write");
    unlock_key(&mut conn, &format!("verb:{o}/other:go")).await;
    assert_eq!(s, StatusCode::NO_CONTENT);
}

/// Under a coupled mode a management write waits for its anchor object's lock, so it cannot
/// interleave with a DELETE of that object.
async fn pg_vcr_strict_management_write_waits_for_its_anchor() {
    let Some((_g, a, _scope)) = one_node_with_lockers(crate::policy::ObjectBinding::Strict, 1) else { return };
    let (alice, tag) = (token("alice"), obj());
    let a = Arc::new(a);
    let route = format!("{tag}:go");
    put_json(&a, &tag, "alice").await;
    assert_eq!(deploy(&a, &route, &alice, false, v1()).await.0, StatusCode::CREATED);
    let mut anchor = raw_conn().await;

    for op in ["PUT policy", "POST deploy"] {
        let before = serde_json::to_value(stored(&a, &route)).unwrap();
        lock_key(&mut anchor, &tag).await;
        let w = {
            let (a, route, alice) = (a.clone(), route.clone(), alice.clone());
            tokio::spawn(async move {
                if op == "PUT policy" {
                    policy_put(&a, &route, &alice, None, json!({"execute": ["owner", "sub:anch"]})).await
                } else {
                    deploy(&a, &route, &alice, false, v2()).await.0
                }
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let blocked = !w.is_finished();
        assert_eq!(
            serde_json::to_value(stored(&a, &route)).unwrap(),
            before,
            "[{op}] the write committed while the anchor was held"
        );
        unlock_key(&mut anchor, &tag).await;
        let s = tokio::time::timeout(RELEASE_WAIT, w)
            .await
            .unwrap_or_else(|_| panic!("[{op}] finishes once released"))
            .unwrap();
        assert!(blocked, "[{op}] a coupled-mode write must wait for its anchor's lock");
        assert!(s.is_success(), "[{op}] {s}");
    }
}

/// Removing a verb's code on one node waits for the declaration key of its path's segment count, held elsewhere.
async fn pg_vcr_code_delete_waits_for_the_declaration_key_across_nodes() {
    let Some((_g, a, b, spare)) = two_nodes_spare(None, crate::policy::ObjectBinding::Implicit, 1) else { return };
    let _scope = crate::pg::test_support::scope(spare);
    let (a, alice) = (Arc::new(a), token("alice"));
    // Eight segments, a count no other test declares at, so only this test holds the key.
    let route = format!("{}/a/b/c/d/e/f/{{id}}:go", obj());
    let (s, body) = deploy(&a, &route, &alice, false, unique_component()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");

    let mut other = raw_conn().await;
    lock_key(&mut other, "props:8").await;
    let w = {
        let (a, route, alice) = (a.clone(), route.clone(), alice.clone());
        tokio::spawn(async move {
            let (s, _, body) = send(&a, "DELETE", &format!("/act/{route}/code"), &alice, None, &[], vec![]).await;
            (s, body)
        })
    };
    let deadline = tokio::time::Instant::now() + RELEASE_WAIT;
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE NOT granted AND locktype = 'advisory' \
             AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
        )
        .fetch_one(&mut other)
        .await
        .expect("read pg_locks");
        if waiting > 0 {
            break;
        }
        assert!(!w.is_finished(), "the code delete answered while the key was held");
        assert!(tokio::time::Instant::now() < deadline, "the code delete never waited for the key");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(b.store.deployment(&route).expect("store read").is_some(), "removed while the key was held");

    unlock_key(&mut other, "props:8").await;
    let (s, body) = tokio::time::timeout(RELEASE_WAIT, w).await.expect("finishes once released").expect("join");
    assert_eq!(s, StatusCode::NO_CONTENT, "{body}");
    assert!(b.store.deployment(&route).expect("store read").is_none(), "the verb is gone");
}

/// A create-only deploy racing a DELETE of its anchor object, from two nodes: both finish, and a
/// definition never outlives the object it hangs from.
async fn pg_vcr_strict_create_only_races_a_delete_of_the_anchor() {
    let Some((_g, a, b)) = two_nodes_bound(None, crate::policy::ObjectBinding::Strict) else { return };
    let (a, b, alice) = (Arc::new(a), Arc::new(b), token("alice"));
    for round in 0..6 {
        let tag = format!("{}r{round}", obj());
        let route = format!("{tag}:go");
        put_json(&a, &tag, "alice").await;
        let d = {
            let (b, route, alice) = (b.clone(), route.clone(), alice.clone());
            tokio::spawn(async move { deploy(&b, &route, &alice, true, v1()).await.0 })
        };
        let x = {
            let (a, tag, alice) = (a.clone(), tag.clone(), alice.clone());
            tokio::spawn(async move { send(&a, "DELETE", &format!("/act/{tag}"), &alice, None, &[], vec![]).await.0 })
        };
        let bound = RELEASE_WAIT;
        let d = tokio::time::timeout(bound, d).await.expect("the create-only deploy finishes (no deadlock)").unwrap();
        let x = tokio::time::timeout(bound, x).await.expect("the DELETE finishes (no deadlock)").unwrap();
        assert_eq!(x, StatusCode::NO_CONTENT, "[{round}]");
        assert!(
            matches!(d, StatusCode::CREATED | StatusCode::CONFLICT | StatusCode::NOT_FOUND),
            "[{round}] deploy: {d}"
        );
        assert!(
            a.store.deployment(&route).expect("store read").is_none(),
            "[{round}] a definition outlived its anchor (deploy was {d})"
        );
    }
}

/// Under strict, a writer revoked on A cannot roll back from a stale B: rollback skips the
/// ancestor-ownership check, so only the stored policy can refuse it. A writer who may not read the
/// object is told it is absent.
async fn pg_vcr_strict_stale_peer_revoked_writer_rollback_refused() {
    let Some((_g, a, b)) = two_nodes_bound(None, crate::policy::ObjectBinding::Strict) else { return };
    let (alice, bob) = (token("alice"), token("bob"));
    let cases = [
        ("bob reads the object", json!(["owner", "sub:bob"]), StatusCode::FORBIDDEN, "forbidden"),
        ("bob does not read it", json!(["owner"]), StatusCode::CONFLICT, "object-binding"),
    ];
    for (case, read, want, want_code) in cases {
        let tag = obj();
        let route = format!("{tag}:go");
        let object = json!({"k": "v", "$policy": {"read": read, "write": ["owner"], "delete": ["owner"]}});
        let json_type = Some("application/json");
        let (s, _, body) =
            send(&a, "PUT", &format!("/act/{tag}"), &alice, json_type, &[], object.to_string().into_bytes()).await;
        assert_eq!(s, StatusCode::CREATED, "[{case}] {body}");
        let (s, body) = deploy(&a, &route, &alice, false, v1()).await;
        assert_eq!(s, StatusCode::CREATED, "[{case}] {body}");
        let first = sha_of(&body);
        assert!(deploy(&a, &route, &alice, false, v2()).await.0.is_success());
        assert_ne!(stored(&a, &route).sha256, first, "[{case}] the code changed");
        assert_eq!(
            policy_put(&a, &route, &alice, None, json!({"write": ["owner", "sub:bob"]})).await,
            StatusCode::NO_CONTENT
        );
        b.st.exec.reload_route(&route);
        assert_eq!(
            policy_put(&a, &route, &alice, None, json!({"write": ["owner"]})).await,
            StatusCode::NO_CONTENT,
            "[{case}] revoke on A"
        );
        let (_, _, stale) = send(&b, "GET", &format!("/act/{route}/policy"), &alice, None, &[], vec![]).await;
        assert!(stale.contains("sub:bob"), "[{case}] B still lists bob: {stale}");
        let before = serde_json::to_value(stored(&a, &route)).unwrap();

        let target = json!({"sha256": first}).to_string().into_bytes();
        let (s, _, body) = send(&b, "POST", &format!("/act/{route}/rollback"), &bob, json_type, &[], target).await;
        assert_eq!(s, want, "[{case}] bob's rollback after the revocation, strict: {body}");
        let problem: serde_json::Value = serde_json::from_str(&body).expect("a problem document");
        assert_eq!(problem["restact_code"], want_code, "[{case}] {body}");
        assert_eq!(
            serde_json::to_value(stored(&a, &route)).unwrap(),
            before,
            "[{case}] a refused rollback changed the row"
        );
    }
}

// ---- a verb whose stored code is gone (ADR-0016) ----------------------------------------------------

/// Remove a code blob from the shared database, as a lost backup or a manual cleanup would ([`unique_component`]).
fn drop_blob(n: &Node, sha: &str) {
    assert!(
        sha != crate::store::sha256_hex(&v1()) && sha != crate::store::sha256_hex(&v2()),
        "drop_blob on a shared fixture blob takes other tests' code (#1876)"
    );
    let pool = n.backend.pool();
    let sha = sha.to_string();
    n.backend
        .block(async move {
            sqlx::query("DELETE FROM blobs WHERE sha256 = $1")
                .bind(sha)
                .execute(&pool)
                .await
                .map_err(std::io::Error::other)?;
            Ok(())
        })
        .expect("delete the blob");
}

/// Deploy `route` as alice on `a`, remove its blob, and let `b` learn the record: a reconcile fences it.
/// Returns the removed blob's sha and bytes.
async fn fenced_on(a: &Node, b: &Node, route: &str) -> (String, Vec<u8>) {
    let code = unique_component();
    let (s, body) = deploy(a, route, &token("alice"), false, code.clone()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let sha = sha_of(&body);
    drop_blob(a, &sha);
    crate::executors::Executor::reload_all(b.st.exec.as_ref());
    let (s, _, t) = send(b, "POST", &format!("/act/{route}"), &token("alice"), None, &[], Vec::new()).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "control: the verb whose code is gone answers 503: {t}");
    (sha, code)
}

/// A verb deployed beforehand still takes a props write after a peer fixture fences its own verb (#1876).
async fn pg_vcr_a_fixture_removing_its_blob_leaves_another_verbs_props_write_alone() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let alice = token("alice");
    let bystander = format!("{}:a", obj());
    assert_eq!(deploy(&a, &bystander, &alice, false, v1()).await.0, StatusCode::CREATED);
    fenced_on(&a, &b, &route()).await;
    let (s, body) = props_put(&a, &bystander, &alice).await;
    assert_eq!(s, StatusCode::NO_CONTENT, "a props write on a verb whose own code was never removed: {body}");
}

async fn pg_vcr_fenced_verb_can_be_deleted_only_by_its_owner() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice, bob) = (route(), token("alice"), token("bob"));
    fenced_on(&a, &b, &route).await;
    let (s, _, t) = send(&b, "DELETE", &format!("/act/{route}/code"), &bob, None, &[], Vec::new()).await;
    assert!(!s.is_success(), "a non-owner deleted a fenced verb: {s} {t}");
    assert!(a.store.deployment(&route).unwrap().is_some(), "a refused delete removed the record");
    let (s, _, t) = send(&b, "DELETE", &format!("/act/{route}/code"), &alice, None, &[], Vec::new()).await;
    assert!(s.is_success(), "the owner could not delete a fenced verb on a multi-node store: {s} {t}");
    assert!(a.store.deployment(&route).unwrap().is_none(), "the record survived the owner's delete");
}

async fn pg_vcr_fenced_verb_can_be_redeployed_only_by_its_owner() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice, bob) = (route(), token("alice"), token("bob"));
    let (sha, _) = fenced_on(&a, &b, &route).await;
    let (s, t) = deploy(&b, &route, &bob, false, v2()).await;
    assert!(!s.is_success(), "a non-owner redeployed over a fenced verb: {s} {t}");
    assert_eq!(stored(&a, &route).sha256, sha, "a refused redeploy changed the record");
    let (s, t) = deploy(&b, &route, &alice, false, v2()).await;
    assert_eq!(s, StatusCode::CREATED, "the owner could not redeploy over a fenced verb on a multi-node store: {t}");
    let (s, _, t) = send(&b, "POST", &format!("/act/{route}"), &alice, None, &[], Vec::new()).await;
    assert!(s.is_success(), "the fence lifted with the redeploy, so the verb runs: {s} {t}");
}

/// A fenced verb on a reconcile once its code is readable again: the fence lifts with no redeploy.
async fn pg_vcr_fenced_verb_runs_again_when_the_next_reconcile_reads_its_code() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (route, alice) = (route(), token("alice"));
    let (sha, code) = fenced_on(&a, &b, &route).await;
    a.store.put_blob(&sha, &code).expect("restore the blob");
    crate::executors::Executor::reload_all(b.st.exec.as_ref());
    let (s, _, t) = send(&b, "POST", &format!("/act/{route}"), &alice, None, &[], Vec::new()).await;
    assert!(s.is_success(), "the reconcile did not lift the fence: {s} {t}");
}

/// A server that restarts while a blob is gone still applies the verb's declared property ACLs.
async fn pg_vcr_restarted_server_hides_a_declared_property_when_the_declaring_blob_is_gone() {
    let Some((_g, a, _b, mut budget)) = two_nodes_spare(None, crate::policy::ObjectBinding::Implicit, 1) else {
        return;
    };
    let (alice, bob, tag) = (token("alice"), token("bob"), obj());
    let route = format!("{tag}/%7Bid%7D:open");
    let (s, body) = deploy(&a, &route, &alice, false, unique_component()).await;
    assert_eq!(s, StatusCode::CREATED, "{body}");
    let props = json!({"dataProperties": [{"name": "secret", "acl": {"read": ["owner"], "write": ["owner"]}}]});
    let (s, _, t) = send(
        &a,
        "PUT",
        &format!("/act/{route}/props"),
        &alice,
        Some("application/json"),
        &[],
        props.to_string().into_bytes(),
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "declare: {t}");
    let obj_body = json!({"secret": "S3CRET-1769", "note": "open", "$policy": {"read": ["public"], "write": ["public"], "delete": ["owner"]}});
    let (s, _, t) = send(
        &a,
        "PUT",
        &format!("/act/{tag}/1"),
        &alice,
        Some("application/json"),
        &[],
        obj_body.to_string().into_bytes(),
    )
    .await;
    assert!(s.is_success(), "seed the object: {s} {t}");
    drop_blob(&a, &sha_of(&body));
    let url = std::env::var("RESTACT_DATABASE_URL").expect("the node pair already required the URL");
    let restarted =
        node(budget.split(crate::pg::test_support::POOLS_WEIGHT), &url, None, crate::policy::ObjectBinding::Implicit);
    let (s, _, t) = send(&restarted, "GET", &format!("/act/{tag}/1"), &bob, None, &[], Vec::new()).await;
    assert!(s.is_success() && t.contains("open"), "control: the object is readable: {s} {t}");
    assert!(
        !t.contains("S3CRET-1769"),
        "a restarted server served an owner-only property after the declaring blob went missing: {t}"
    );
    let (_, _, own) = send(&restarted, "GET", &format!("/act/{tag}/1"), &alice, None, &[], Vec::new()).await;
    assert!(own.contains("S3CRET-1769"), "control: the owner still reads it: {own}");
}

/// The owner redeploys or deletes through a node that never ran a reconcile, whether it holds no entry for the
/// verb or one for older code.
async fn pg_vcr_owner_repairs_lost_code_on_a_node_that_did_not_reconcile() {
    let Some((_g, a, b)) = two_nodes(None) else { return };
    let (alice, bob) = (token("alice"), token("bob"));
    for stale in [false, true] {
        for delete in [false, true] {
            let route = route();
            let label = format!("stale={stale} delete={delete}");
            let (s, t) = deploy(&a, &route, &alice, false, unique_component()).await;
            assert_eq!(s, StatusCode::CREATED, "{label}: {t}");
            let mut sha = sha_of(&t);
            if stale {
                b.st.exec.reload_route(&route);
                let (s, t) = deploy(&a, &route, &alice, false, unique_component()).await;
                assert_eq!(s, StatusCode::CREATED, "{label}: {t}");
                sha = sha_of(&t);
            }
            drop_blob(&a, &sha);
            let code = format!("/act/{route}/code");
            let (s, h, t) = send(&b, "DELETE", &code, &bob, None, &[], Vec::new()).await;
            assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "{label} bob: {t}");
            assert!(h.get(header::RETRY_AFTER).is_none(), "{label} bob: {t}");
            assert_eq!(stored(&a, &route).sha256, sha, "{label}: a refused delete changed the row");
            if delete {
                let (s, _, t) = send(&b, "DELETE", &code, &alice, None, &[], Vec::new()).await;
                assert_eq!(s, StatusCode::NO_CONTENT, "{label}: {t}");
                assert!(a.store.deployment(&route).unwrap().is_none(), "{label}: the row survived");
            } else {
                let (s, t) = deploy(&b, &route, &alice, false, v2()).await;
                assert_eq!(s, StatusCode::CREATED, "{label}: {t}");
                assert_eq!(stored(&a, &route).sha256, sha_of(&t), "{label}");
                let (s, _, t) = send(&b, "POST", &format!("/act/{route}"), &alice, None, &[], Vec::new()).await;
                assert_eq!(s, StatusCode::OK, "{label}: the new code runs on B: {t}");
            }
        }
    }
}

/// Overwrite a blob's bytes in the shared database ([`unique_component`] only).
fn damage_blob(n: &Node, sha: &str) {
    let pool = n.backend.pool();
    let sha = sha.to_string();
    n.backend
        .block(async move {
            sqlx::query("UPDATE blobs SET bytes = '\\x00'::bytea WHERE sha256 = $1")
                .bind(sha)
                .execute(&pool)
                .await
                .map_err(std::io::Error::other)?;
            Ok(())
        })
        .expect("damage the blob");
}

/// The same bytes uploaded again repair the damaged row, through the node that deployed them or a peer.
async fn pg_vcr_a_redeploy_of_the_same_bytes_repairs_damaged_code() {
    let Some((_g, a, b, mut budget)) = two_nodes_spare(None, crate::policy::ObjectBinding::Implicit, 1) else {
        return;
    };
    let alice = token("alice");
    let url = std::env::var("RESTACT_DATABASE_URL").expect("the node pair already required the URL");
    let fresh =
        node(budget.split(crate::pg::test_support::POOLS_WEIGHT), &url, None, crate::policy::ObjectBinding::Implicit);
    for (name, via) in [("same node", &a), ("peer", &b)] {
        let (route, code) = (route(), unique_component());
        let (s, t) = deploy(&a, &route, &alice, false, code.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{name}: {t}");
        let sha = sha_of(&t);
        damage_blob(&a, &sha);
        assert!(a.store.get_blob_bounded(&sha, 1 << 30).is_err(), "{name}: setup: the bytes are damaged");
        let (s, t) = deploy(via, &route, &alice, false, code.clone()).await;
        assert_eq!(s, StatusCode::CREATED, "{name}: {t}");
        assert!(
            matches!(a.store.get_blob_bounded(&sha, 1 << 30), Ok(crate::store::BlobRead::Found(b)) if b == code),
            "{name}: the stored code is still damaged"
        );
        crate::executors::Executor::reload_all(fresh.st.exec.as_ref());
        let (s, _, t) = send(&fresh, "POST", &format!("/act/{route}"), &alice, None, &[], Vec::new()).await;
        assert_eq!(s, StatusCode::OK, "{name}: the verb does not run after the repair: {t}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_lost_and_damaged_code_repair_cases() {
    crate::tests::test_support::run_async_cases!(
        pg_vcr_owner_repairs_lost_code_on_a_node_that_did_not_reconcile,
        pg_vcr_a_redeploy_of_the_same_bytes_repairs_damaged_code,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_create_only_and_policy_merge_cases() {
    crate::tests::test_support::run_async_cases!(
        pg_vcr_create_only_sequential,
        pg_vcr_create_only_concurrent,
        pg_vcr_policy_put_keeps_peer_reupload,
        pg_vcr_reupload_keeps_peer_policy,
        pg_vcr_stale_if_match_refused,
        pg_vcr_plain_post_cannot_take_peer_route,
        pg_vcr_if_match_compares_the_committed_deployment,
        pg_vcr_if_match_concurrent,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_refresh_strict_keys_and_reown_cases() {
    crate::tests::test_support::run_async_cases!(
        pg_vcr_native_default_survives_refresh,
        pg_vcr_strict_create_only_two_keys,
        pg_vcr_reown_waits_for_the_anchor_lock,
        pg_vcr_instance_write_sees_peer_specific_definition,
        pg_vcr_props_conflict_across_nodes,
        pg_vcr_overlapping_declaration_is_decided_from_the_database,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_stale_peer_and_cluster_lock_cases() {
    crate::tests::test_support::run_async_cases!(
        pg_vcr_stale_peer_writes_do_not_resurrect_a_deleted_verb,
        pg_vcr_stale_peer_former_owner_cannot_undo_a_reown,
        pg_vcr_policy_etag_is_the_committed_rows_and_keeps_the_peer_change,
        pg_vcr_verb_lock_is_cluster_wide,
        pg_vcr_strict_management_write_waits_for_its_anchor,
        pg_vcr_code_delete_waits_for_the_declaration_key_across_nodes,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pg_vcr_strict_races_and_fenced_verb_cases() {
    crate::tests::test_support::run_async_cases!(
        pg_vcr_strict_create_only_races_a_delete_of_the_anchor,
        pg_vcr_strict_stale_peer_revoked_writer_rollback_refused,
        pg_vcr_a_fixture_removing_its_blob_leaves_another_verbs_props_write_alone,
        pg_vcr_fenced_verb_can_be_deleted_only_by_its_owner,
        pg_vcr_fenced_verb_can_be_redeployed_only_by_its_owner,
        pg_vcr_fenced_verb_runs_again_when_the_next_reconcile_reads_its_code,
        pg_vcr_restarted_server_hides_a_declared_property_when_the_declaring_blob_is_gone,
    );
}
