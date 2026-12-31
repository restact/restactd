//! restactd#183 (ADR-0152): the per-owner storage residency quota at the data plane and the
//! embedding API. The store layer (tally, typed refusal, race) is `store::` and `pg::store::`
//! tests; this file covers what the host does with the store's `storage` refusal and where it
//! asks first. The verb tier (`set-bytes` charged to the row's owner, `runs_as=owner`) is in
//! `blob_write_tests`; the boot refusals and the worker hand-over are
//! `host/tests/storage_quota_183.rs`.
//!
//! Every test loops Mem, Fs and (under `--features postgres` with `RESTACT_DATABASE_URL`)
//! PostgreSQL stores, each opened with `with_caps(None, Some(cap))`. PostgreSQL shares one database
//! across tests, so every principal and path carries a unique tag.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::policy::ObjectBinding;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::tests::http_tests::mk_state_bound;
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

pub(crate) struct Be {
    pub(crate) name: &'static str,
    pub(crate) store: Arc<dyn Store>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

#[cfg(feature = "postgres")]
fn pg_store(cap: Option<u64>) -> Option<Arc<dyn Store>> {
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|s| !s.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg of storage_quota_tests: RESTACT_DATABASE_URL unset");
        return None;
    };
    let backend = crate::pg::test_support::backend(&url).expect("connect the PostgreSQL test backend");
    Some(Arc::new(crate::pg::PgStore::from_backend_with_caps(backend, None, cap)))
}

/// Mem, Fs and (when configured) PostgreSQL stores, each with the storage cap `cap`.
pub(crate) fn backends(cap: u64) -> Vec<Be> {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open_with_caps(dir.path(), None, Some(cap)).expect("open FsStore");
    #[allow(unused_mut)]
    let mut v = vec![
        Be {
            name: "mem",
            store: Arc::new(MemStore::with_caps(None, Some(cap))),
            _dir: None,
            #[cfg(feature = "postgres")]
            _pg: None,
        },
        Be {
            name: "fs",
            store: Arc::new(fs),
            _dir: Some(dir),
            #[cfg(feature = "postgres")]
            _pg: None,
        },
    ];
    #[cfg(feature = "postgres")]
    // The lock comes before the connection units, as in `grants_tests::backends`: the other order can deadlock.
    let guard = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    #[cfg(feature = "postgres")]
    if let Some(store) = pg_store(Some(cap)) {
        v.push(Be { name: "postgres", store, _dir: None, _pg: Some(guard) });
    }
    // RESTACT_SQ_ONLY=postgres (or mem, fs) runs one backend, to see a single leg on its own.
    if let Ok(only) = std::env::var("RESTACT_SQ_ONLY") {
        v.retain(|b| b.name == only);
    }
    v
}

struct Host {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
}

fn host(store: Arc<dyn Store>) -> Host {
    let exec = Arc::new(WasmtimeExecutor::new(store.clone()).expect("executor"));
    let st = mk_state_bound(
        exec.clone() as Arc<dyn Executor>,
        Some(SECRET.to_vec()),
        Default::default(),
        ObjectBinding::Implicit,
    );
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Host { st: Arc::new(st), exec }
}

struct R {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
    json: Value,
}

async fn req(st: &Arc<AppState>, method: &str, path: &str, who: &str, ctype: Option<&str>, body: Vec<u8>) -> R {
    let mut b = Request::builder()
        .method(method)
        .uri(format!("/act/{path}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", token(who)));
    if let Some(c) = ctype {
        b = b.header(header::CONTENT_TYPE, c);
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

/// A binary PUT of `n` bytes of `fill`.
async fn put_bin(st: &Arc<AppState>, who: &str, path: &str, n: usize, fill: u8) -> R {
    req(st, "PUT", path, who, Some("application/octet-stream"), vec![fill; n]).await
}

async fn put_json(st: &Arc<AppState>, who: &str, path: &str, body: &str) -> R {
    req(st, "PUT", path, who, Some("application/json"), body.as_bytes().to_vec()).await
}

async fn delete(st: &Arc<AppState>, who: &str, path: &str) -> R {
    req(st, "DELETE", path, who, None, Vec::new()).await
}

/// The refusal: `429`, code `quota`, a detail naming storage, no `Retry-After`.
#[track_caller]
fn assert_storage_quota(r: &R, ctx: &str) {
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{ctx}: want 429 quota, got {}: {}", r.status, r.text);
    assert_eq!(r.json["restact_code"], "quota", "{ctx}: {}", r.text);
    let detail = r.json["detail"].as_str().unwrap_or("");
    assert!(detail.contains("storage"), "{ctx}: the detail names the storage dimension: {detail:?}");
    assert!(
        r.headers.get(header::RETRY_AFTER).is_none(),
        "{ctx}: stored bytes do not expire, so no Retry-After: {:?}",
        r.headers
    );
}

#[track_caller]
fn assert_stored(r: &R, ctx: &str) {
    assert!(
        matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT | StatusCode::OK),
        "{ctx}: want a stored write, got {}: {}",
        r.status,
        r.text
    );
}

fn tag() -> String {
    uniq("sq").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn held(st: &Arc<AppState>, owner: &str) -> u64 {
    st.store.owner_stored_bytes(owner).expect("owner_stored_bytes")
}

fn exists(st: &Arc<AppState>, path: &str) -> bool {
    !st.store.get_attrs(path).expect("get_attrs").is_empty()
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: BTreeMap::new(),
        sub_scope: None,
        seeding: Default::default(),
    }
}

/// H1: a binary PUT that would take its owner past the cap is `429 quota`, stores nothing and
/// leaves an overwritten row exactly as it was.
#[tokio::test(flavor = "multi_thread")]
async fn h1_a_binary_put_past_the_cap_is_429_quota_and_changes_nothing() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let alice = format!("alice{t}");
        let (p1, p2) = (format!("{t}/one"), format!("{t}/two"));
        assert_stored(&put_bin(&h.st, &alice, &p1, 60, b'a').await, &format!("[{n}] control: 60 of 100"));
        assert_eq!(held(&h.st, &alice), 60, "[{n}] the store tallies the stored bytes");
        // A creation past the cap.
        let r = put_bin(&h.st, &alice, &p2, 60, b'b').await;
        assert_storage_quota(&r, &format!("[{n}] a creation past the cap"));
        assert!(!exists(&h.st, &p2), "[{n}] nothing was stored");
        // An overwrite that would raise the owner past the cap.
        let before = h.st.store.get_attrs(&p1).unwrap();
        let r = put_bin(&h.st, &alice, &p1, 101, b'c').await;
        assert_storage_quota(&r, &format!("[{n}] an overwrite past the cap"));
        assert_eq!(h.st.store.get_attrs(&p1).unwrap(), before, "[{n}] the row is unchanged");
        assert_eq!(held(&h.st, &alice), 60, "[{n}] the tally is unchanged");
        // Exactly the cap is admitted (control for the arithmetic).
        assert_stored(&put_bin(&h.st, &alice, &p2, 40, b'd').await, &format!("[{n}] exactly the cap is admitted"));
        assert_eq!(held(&h.st, &alice), 100, "[{n}]");
    }
}

/// H2 (already holds, pins it): overwriting one object again and again under the cap never trips;
/// the meter this replaces charged every write and did.
#[tokio::test(flavor = "multi_thread")]
async fn h2_overwriting_one_object_repeatedly_under_the_cap_never_trips() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let alice = format!("alice{t}");
        let p = format!("{t}/obj");
        for i in 0..12u8 {
            assert_stored(&put_bin(&h.st, &alice, &p, 60, b'a' + i).await, &format!("[{n}] overwrite {i}"));
            assert_eq!(held(&h.st, &alice), 60, "[{n}] one object of 60 bytes is held after write {i}");
        }
    }
}

/// H2b (ADR-0152 D2): an owner over the cap (here by a reown) may shrink and rewrite at the same
/// size, never grow.
#[tokio::test(flavor = "multi_thread")]
async fn h2b_an_owner_over_the_cap_may_shrink_and_rewrite_at_the_same_size() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let (alice, bob) = (format!("alice{t}"), format!("bob{t}"));
        let (p1, p3) = (format!("{t}/one"), format!("{t}/three"));
        assert_stored(&put_bin(&h.st, &alice, &p1, 60, b'a').await, &format!("[{n}] alice's 60"));
        assert_stored(&put_bin(&h.st, &bob, &p3, 80, b'b').await, &format!("[{n}] bob's 80"));
        let mut a = h.st.store.get_attrs(&p3).expect("get_attrs");
        a.insert("$owner".to_string(), alice.clone().into());
        h.st.store.put_attrs_owner_move(&p3, &a).expect("a reown ignores the cap");
        assert_eq!(held(&h.st, &alice), 140, "[{n}] over the cap by the reown");
        assert_stored(&put_bin(&h.st, &alice, &p3, 50, b'c').await, &format!("[{n}] a shrink over the cap"));
        assert_stored(&put_bin(&h.st, &alice, &p3, 50, b'd').await, &format!("[{n}] a same-size rewrite over the cap"));
        assert_storage_quota(&put_bin(&h.st, &alice, &p3, 51, b'e').await, &format!("[{n}] growth over the cap"));
    }
}

/// H3: a delete frees the space; the same write that was refused is then admitted.
#[tokio::test(flavor = "multi_thread")]
async fn h3_a_delete_frees_the_space() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let alice = format!("alice{t}");
        let (p1, p2) = (format!("{t}/one"), format!("{t}/two"));
        assert_stored(&put_bin(&h.st, &alice, &p1, 60, b'a').await, &format!("[{n}] control"));
        assert_storage_quota(&put_bin(&h.st, &alice, &p2, 60, b'b').await, &format!("[{n}] refused while p1 is held"));
        let d = delete(&h.st, &alice, &p1).await;
        assert!(d.status.is_success(), "[{n}] delete: {} {}", d.status, d.text);
        assert_eq!(held(&h.st, &alice), 0, "[{n}] the bytes are reclaimed");
        assert_stored(&put_bin(&h.st, &alice, &p2, 60, b'b').await, &format!("[{n}] the refused write now fits"));
        assert_eq!(held(&h.st, &alice), 60, "[{n}]");
    }
}

/// H4: B writing into A's object under a grant is charged to A (the row's `$owner`), never to B;
/// A at A's cap refuses B's write.
#[tokio::test(flavor = "multi_thread")]
async fn h4_a_write_into_another_owners_object_is_charged_to_that_owner() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let (alice, bob) = (format!("alice{t}"), format!("bob{t}"));
        let (x, y) = (format!("{t}/x"), format!("{t}/y"));
        let policy = format!(r#"{{"read":["public"],"write":["owner","sub:{bob}"],"delete":["owner"]}}"#);
        assert_stored(
            &put_json(&h.st, &alice, &x, &format!(r#"{{"k":"v","$policy":{policy}}}"#)).await,
            &format!("[{n}] alice creates x"),
        );
        assert_stored(&put_bin(&h.st, &alice, &x, 40, b'a').await, &format!("[{n}] alice stores 40 bytes in x"));
        assert_stored(&put_bin(&h.st, &alice, &y, 50, b'y').await, &format!("[{n}] alice stores 50 in y"));
        assert_eq!(held(&h.st, &alice), 90, "[{n}]");
        // B replaces x's 40 bytes with 30: the delta lands on A.
        assert_stored(&put_bin(&h.st, &bob, &x, 30, b'b').await, &format!("[{n}] bob writes into alice's object"));
        assert_eq!(held(&h.st, &alice), 80, "[{n}] alice is charged for the row she owns");
        assert_eq!(held(&h.st, &bob), 0, "[{n}] bob is charged nothing");
        // A's headroom is 20 over x's 30: B's 51-byte write would put A at 50 + 51 > 100.
        let before = h.st.store.get_attrs(&x).unwrap();
        let r = put_bin(&h.st, &bob, &x, 51, b'c').await;
        assert_storage_quota(&r, &format!("[{n}] alice's cap refuses bob's write"));
        assert_eq!(h.st.store.get_attrs(&x).unwrap(), before, "[{n}] x is unchanged");
        assert_eq!(held(&h.st, &bob), 0, "[{n}] still nothing for bob");
        // Exactly A's remaining room is admitted, and still charged to A.
        assert_stored(&put_bin(&h.st, &bob, &x, 50, b'd').await, &format!("[{n}] up to alice's cap"));
        assert_eq!((held(&h.st, &alice), held(&h.st, &bob)), (100, 0), "[{n}]");
    }
}

/// H5: a binary write to an object the caller cannot see answers exactly as a write to an empty
/// path does, including the storage check charged to the CALLER, so `429` versus `404` reveals
/// nothing about the hidden object.
#[tokio::test(flavor = "multi_thread")]
async fn h5_a_hidden_object_answers_like_an_empty_path_at_the_callers_cap() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let (alice, bob) = (format!("alice{t}"), format!("bob{t}"));
        let (hidden, empty, third) = (format!("{t}/hidden"), format!("{t}/empty"), format!("{t}/third"));
        let private = BTreeMap::from([
            ("k".to_string(), Value::from("v")),
            ("$owner".to_string(), Value::from(alice.clone())),
            (
                "$policy".to_string(),
                Value::from(r#"{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}"#),
            ),
        ]);
        h.st.store.put_attrs(&hidden, &private).expect("seed the hidden object");
        assert_stored(&put_bin(&h.st, &bob, &format!("{t}/held"), 96, b'h').await, &format!("[{n}] bob holds 96"));
        // Below his cap the hidden object keeps its answer and the empty path is written.
        let r = put_bin(&h.st, &bob, &hidden, 4, b'x').await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] control: 404 while bob has room: {}", r.text);
        assert_stored(
            &put_bin(&h.st, &bob, &empty, 4, b'e').await,
            &format!("[{n}] control: the empty path is written"),
        );
        assert_eq!(held(&h.st, &bob), 100, "[{n}] bob is at his cap");
        // At bob's cap: both answer the same storage refusal.
        let hr = put_bin(&h.st, &bob, &hidden, 1, b'x').await;
        let er = put_bin(&h.st, &bob, &third, 1, b't').await;
        assert_storage_quota(&er, &format!("[{n}] an empty path at the cap"));
        assert_storage_quota(&hr, &format!("[{n}] a hidden object at the cap"));
        assert_eq!(hr.json["detail"], er.json["detail"], "[{n}] the same detail");
        assert_eq!(h.st.store.get_attrs(&hidden).unwrap(), private, "[{n}] the hidden object is untouched");
        assert_eq!(held(&h.st, &alice), 0, "[{n}] and alice is charged nothing");
    }
}

/// A hidden object must not be a probe for the OWNER's headroom: bob, well under his own cap,
/// writing into a hidden object of alice's (who is at her cap) still sees the empty-path answer.
#[tokio::test(flavor = "multi_thread")]
async fn h5b_a_hidden_owners_cap_does_not_leak_to_the_caller() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let (alice, bob) = (format!("alice{t}"), format!("bob{t}"));
        let hidden = format!("{t}/hidden");
        assert_stored(
            &put_json(
                &h.st,
                &alice,
                &hidden,
                r#"{"k":"v","$policy":{"read":["owner"],"write":["owner"],"delete":["owner"],"inherit":false}}"#,
            )
            .await,
            &format!("[{n}] alice's private object"),
        );
        assert_stored(
            &put_bin(&h.st, &alice, &format!("{t}/fill"), 100, b'f').await,
            &format!("[{n}] alice is at her cap"),
        );
        let r = put_bin(&h.st, &bob, &hidden, 5, b'x').await;
        assert_eq!(
            r.status,
            StatusCode::NOT_FOUND,
            "[{n}] bob has room, so the hidden object answers 404, not alice's 429: {}",
            r.text
        );
    }
}

/// H15: the embedding API's `object_put_blob` is capped by the same rule (typed `quota`, storage).
#[tokio::test(flavor = "multi_thread")]
async fn h15_the_embedding_api_object_put_blob_is_capped() {
    for b in backends(100) {
        let n = b.name;
        let h = host(b.store.clone());
        let t = tag();
        let who = format!("alice{t}");
        let alice = principal(&who);
        let (p1, p2) = (format!("{t}/one"), format!("{t}/two"));
        let ct = "application/octet-stream";
        assert!(h.exec.object_put_blob(&p1, &alice, ct, vec![1; 60], None).expect("under the cap"), "[{n}] created");
        match h.exec.object_put_blob(&p2, &alice, ct, vec![2; 60], None) {
            Err(InvokeError::Quota(q)) => {
                assert_eq!(q.dimension, "storage", "[{n}]");
                assert_eq!(q.retry_after_secs, None, "[{n}]");
            }
            other => panic!("[{n}] want Quota(storage), got {other:?}"),
        }
        assert!(!exists(&h.st, &p2), "[{n}] nothing was stored");
        assert_eq!(held(&h.st, &who), 60, "[{n}] the tally is unchanged");
    }
}
