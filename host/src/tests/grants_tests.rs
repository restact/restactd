//! ADR-0109 D1/D2 — the delegation grants API (`/act/tokens/grants`).
//!
//! Written FIRST (TDD by dispatch order): every test here fails against a tree
//! without the grant store and the grants handlers.
//!
//! **How the routes are reached.** With delegation off, every grants route
//! answers `404` and every delegated token `401`. The grants routes are
//! therefore NOT on the ordinary router; the tests reach them through the
//! test-only constructor [`crate::grants::test_router`], which mounts the
//! grants routes over `state.store`. The delegation-off state itself is pinned
//! through the ORDINARY router (`crate::build_router`) in the `pr1_*` tests at
//! the bottom.
//!
//! **Both backends.** Every behaviour test loops [`backends`]: `MemStore`,
//! `FsStore`, and — under `--features postgres` — the PostgreSQL store named by
//! `RESTACT_DATABASE_URL` (plus `RESTACT_PG_ALLOW_PLAINTEXT=1` for a throwaway
//! server). This repo's PostgreSQL legs are live-server legs (`make
//! postgres-test`, CI's `postgres` job); with the feature on and no URL the PG
//! leg prints a loud SKIP, and `RESTACT_TEST_REQUIRE_PG=1` turns that into a
//! failure (the CI postgres job sets both).
//! Tests use unique subjects/ids, so a shared database needs no truncation.
//!
//! **Wire pins this file makes** (the ADR leaves them open; the implementer
//! follows them, never the reverse): the list body is
//! `{"grants":[…],"nextPageToken"?:…}` (`nextPageToken`/`pageSize`/`pageToken`
//! per draft §Collections); `created_at`/`expires_at` are unix seconds; the
//! grant's wire `actor` is `{"kind":"principal","sub":…}`; problem bodies carry
//! `restact_code` as everywhere else.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::store::{now_unix, FsStore, GrantActor, GrantRecord, GrantSnapshot, MemStore, Store};
use crate::wasm_exec::WasmtimeExecutor;

pub(crate) const SECRET: &[u8] = b"grants-tests-secret";
/// The ADR's default `grantTtl.maxSeconds` (D12): 30 days.
const GRANT_MAX_TTL: u64 = 2_592_000;

// ---- backends -----------------------------------------------------------

pub(crate) struct Backend {
    pub(crate) name: &'static str,
    pub(crate) store: Arc<dyn Store>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<PgGuard>,
    #[cfg(feature = "postgres")]
    pg: Option<Arc<crate::pg::PgBackend>>,
    /// Drops the database of a [`backends_own_db`] backend.
    #[cfg(feature = "postgres")]
    _own: Option<crate::pg::test_support::DropScratch>,
}

impl Backend {
    /// The store's directory, for the filesystem backend.
    pub(crate) fn dir(&self) -> Option<&std::path::Path> {
        self._dir.as_ref().map(tempfile::TempDir::path)
    }

    /// Removes every object whose path starts with `tag` when dropped, on a PostgreSQL backend: that
    /// database outlives the test and later suites list it, while the other stores die with it.
    pub(crate) fn scratch(&self, tag: &str) -> Scratch {
        self.scratch_also(tag, &[])
    }

    /// As [`scratch`](Self::scratch), also removing the exact out-of-tag paths `also`.
    pub(crate) fn scratch_also(&self, tag: &str, also: &[&str]) -> Scratch {
        Scratch {
            tag: tag.to_owned(),
            also: also.iter().map(|p| (*p).to_owned()).collect(),
            #[cfg(feature = "postgres")]
            pg: self.pg.clone(),
        }
    }
}

/// See [`Backend::scratch`]. The drop runs on a failing test too, and asserts nothing under the tag is left.
pub(crate) struct Scratch {
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    tag: String,
    #[cfg_attr(not(feature = "postgres"), allow(dead_code))]
    also: Vec<String>,
    #[cfg(feature = "postgres")]
    pg: Option<Arc<crate::pg::PgBackend>>,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        #[cfg(feature = "postgres")]
        if let Some(pg) = &self.pg {
            let r = crate::pg::test_support::remove_tagged(pg, &self.tag, &self.also);
            if !std::thread::panicking() {
                let (deleted, left) = r.expect("remove the test's rows");
                // A delete that matched nothing would leave the zero-left check vacuous.
                assert!(deleted > 0, "the cleanup under {:?} deleted no rows", self.tag);
                assert_eq!(left, 0, "rows under {:?} outlive the test", self.tag);
            }
        }
    }
}

/// The PostgreSQL leg shares ONE database across concurrently running tests, and
/// the off-switch boot revokes every stored grant (`delete_all_grants`). So each
/// test holds this lock shared while it uses the PostgreSQL backend, and the
/// off-boot test holds it exclusively: it can never delete another test's rows.
#[cfg(feature = "postgres")]
#[allow(dead_code)]
enum PgGuard {
    Shared(std::sync::RwLockReadGuard<'static, ()>),
    Exclusive(std::sync::RwLockWriteGuard<'static, ()>),
}
#[cfg(feature = "postgres")]
pub(crate) static PG_SHARED: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(crate) fn backends() -> Vec<Backend> {
    backends_with(false, 0).0
}

/// As [`backends`], but the PostgreSQL backend is held exclusively (for a test
/// that does something database-wide, such as an off-switch boot).
pub(crate) fn backends_exclusive() -> Vec<Backend> {
    backends_with(true, 0).0
}

/// As [`backends`], reserving `spare_nodes` more nodes' units with the first.
pub(crate) fn backends_with_spare(spare_nodes: u32) -> (Vec<Backend>, Spare) {
    backends_with(false, spare_nodes)
}

/// As [`backends_exclusive`], for a test that also opens `spare_nodes` more PostgreSQL nodes: the units for
/// all of them are reserved in one request, AFTER the exclusive lock is held (a test holding units while it
/// waits for the lock would deadlock against the readers that hold the lock and wait for units). The
/// spare units are returned for the extra nodes.
#[cfg(feature = "postgres")]
pub(crate) fn backends_exclusive_with_spare(
    spare_nodes: u32,
) -> (Vec<Backend>, Option<crate::pg::test_support::Budget>) {
    backends_with(true, spare_nodes)
}

#[cfg(feature = "postgres")]
pub(crate) type Spare = Option<crate::pg::test_support::Budget>;
#[cfg(not(feature = "postgres"))]
pub(crate) type Spare = Option<()>;

/// As [`backends`], but the PostgreSQL backend is a database of its own, dropped with it: for a test that
/// deploys a root-scope verb, which would answer for every object of the shared database, that reads listings
/// of the whole store, or that drops every blob pin of the process.
pub(crate) async fn backends_own_db() -> Vec<Backend> {
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut v = local_backends();
    #[cfg(feature = "postgres")]
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(url) if !url.is_empty() => {
            use crate::pg::test_support as ts;
            let mut all = ts::reserve(ts::POOLS_WEIGHT + 2);
            let (drop_unit, admin_unit) = (all.split(1), all.split(1));
            let (own_url, own) = {
                let _admin = ts::scope(admin_unit);
                ts::scratch_database(&url, "own", drop_unit).await
            };
            let pg = ts::connect_in(all, &own_url).expect("connect the PostgreSQL test backend");
            let node = ts::node_of(&pg);
            v.push(Backend {
                name: "postgres",
                store: pg.store,
                _dir: None,
                _pg: None,
                pg: Some(node),
                _own: Some(own),
            });
        }
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP postgres leg: RESTACT_DATABASE_URL unset");
        }
    }
    v
}

fn local_backends() -> Vec<Backend> {
    let mut v = vec![Backend {
        name: "mem",
        store: Arc::new(MemStore::new()),
        _dir: None,
        #[cfg(feature = "postgres")]
        _pg: None,
        #[cfg(feature = "postgres")]
        pg: None,
        #[cfg(feature = "postgres")]
        _own: None,
    }];
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = FsStore::open(dir.path()).expect("open FsStore");
    v.push(Backend {
        name: "fs",
        store: Arc::new(fs),
        _dir: Some(dir),
        #[cfg(feature = "postgres")]
        _pg: None,
        #[cfg(feature = "postgres")]
        pg: None,
        #[cfg(feature = "postgres")]
        _own: None,
    });
    v
}

fn backends_with(
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables))] exclusive: bool,
    #[cfg_attr(not(feature = "postgres"), allow(unused_variables))] spare_nodes: u32,
) -> (Vec<Backend>, Spare) {
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut spare: Spare = None;
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut v = local_backends();
    #[cfg(feature = "postgres")]
    {
        match std::env::var("RESTACT_DATABASE_URL") {
            Ok(url) if !url.is_empty() => {
                use crate::pg::test_support as ts;
                let guard = if exclusive {
                    PgGuard::Exclusive(PG_SHARED.write().unwrap_or_else(|e| e.into_inner()))
                } else {
                    PgGuard::Shared(PG_SHARED.read().unwrap_or_else(|e| e.into_inner()))
                };
                let mut all = ts::reserve((1 + spare_nodes) * ts::POOLS_WEIGHT);
                let pg =
                    ts::connect_in(all.split(ts::POOLS_WEIGHT), &url).expect("connect the PostgreSQL test backend");
                spare = Some(all);
                let node = crate::pg::test_support::node_of(&pg);
                v.push(Backend {
                    name: "postgres",
                    store: pg.store,
                    _dir: None,
                    _pg: Some(guard),
                    pg: Some(node),
                    _own: None,
                });
            }
            _ => {
                assert!(
                    std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                    "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
                );
                eprintln!("SKIP postgres leg of grants tests: RESTACT_DATABASE_URL unset");
            }
        }
    }
    (v, spare)
}

pub(crate) fn state_on(store: Arc<dyn Store>) -> Arc<AppState> {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    Arc::new(st)
}

/// As [`state_on`], with the operator's `RESTACT_DELEGATION` switch OFF: the
/// state in which the ordinary router mounts and recognises nothing. This is what
/// the `pr1_*` tests below describe.
pub(crate) fn state_off(store: Arc<dyn Store>) -> Arc<AppState> {
    let st = state_on(store);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.delegation_enabled = false;
    Arc::new(st)
}

// ---- identities ---------------------------------------------------------

static SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn uniq(prefix: &str) -> String {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    // Padded: some tests compare two names of one length.
    format!("{prefix}-{t:x}-{n:06}")
}

pub(crate) fn token_with(sub: &str, extra: Value) -> String {
    let mut claims = json!({"sub": sub, "exp": 9_999_999_999u64});
    if let (Some(c), Some(e)) = (claims.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            c.insert(k.clone(), v.clone());
        }
    }
    crate::auth::mint_hs256(&claims, SECRET)
}

pub(crate) fn token(sub: &str) -> String {
    token_with(sub, json!({}))
}

// ---- requests -----------------------------------------------------------

pub(crate) struct Resp {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) text: String,
    pub(crate) json: Value,
}

pub(crate) async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    tok: Option<&str>,
    body: Option<Value>,
) -> Resp {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = tok {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let body = match body {
        Some(v) => {
            b = b.header(header::CONTENT_TYPE, "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let resp = router.oneshot(b.body(body).expect("request")).await.expect("response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(Value::Null);
    Resp { status, headers, text, json }
}

/// A request through the TEST constructor (the grants routes mounted).
pub(crate) async fn call(st: &Arc<AppState>, method: &str, uri: &str, tok: Option<&str>, body: Option<Value>) -> Resp {
    send(crate::grants::test_router(st), method, uri, tok, body).await
}

/// Assert the status FIRST (so a red run names the missing behaviour), then the
/// D2 wire rules every grants response obeys: `Cache-Control: no-store`, and no
/// `snapshot`, `secret_hash` or `code_challenge` anywhere in the body.
pub(crate) fn expect(r: Resp, status: StatusCode) -> Resp {
    assert_eq!(r.status, status, "unexpected status; body: {}", r.text);
    let cc = r.headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
    assert!(cc.contains("no-store"), "D2: every response carries Cache-Control: no-store, got {cc:?}");
    for banned in ["snapshot", "secret_hash", "code_challenge"] {
        assert!(!r.text.contains(banned), "D2: `{banned}` must never be on the wire: {}", r.text);
    }
    r
}

pub(crate) fn code(r: &Resp) -> &str {
    r.json["restact_code"].as_str().unwrap_or("")
}

/// Create a grant over the API as `tok` for principal actor `actor`.
pub(crate) async fn create(st: &Arc<AppState>, tok: &str, actor: &str, extra: Value) -> Value {
    let mut body = json!({"actor": actor});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    let r = expect(call(st, "POST", "/act/tokens/grants", Some(tok), Some(body)).await, StatusCode::CREATED);
    assert!(r.json["id"].is_string(), "{}", r.text);
    r.json
}

fn list_ids(v: &Value) -> Vec<String> {
    v["grants"]
        .as_array()
        .unwrap_or_else(|| panic!("list body must be {{\"grants\":[…]}}: {v}"))
        .iter()
        .filter_map(|g| g["id"].as_str().map(str::to_string))
        .collect()
}

/// A stored, live grant written straight to the store (bypassing the API).
pub(crate) fn rec(subject: &str, actor: &str) -> GrantRecord {
    let now = now_unix();
    GrantRecord {
        id: uniq("g"),
        subject: subject.to_string(),
        actor: GrantActor::Principal { sub: actor.to_string() },
        read_only: true,
        snapshot: GrantSnapshot::default(),
        created_at: now,
        expires_at: now + 3600,
        label: None,
        last_used_at: None,
        secret_hash: None,
        exchanged_at: None,
        pending_code: None,
        superseded_secrets: Vec::new(),
        prefixes: None,
    }
}

/// Mark a stored grant as exchanged by its actor (ADR-0109 E1):
/// the exchange route is separate, so tests seed the field the way the stored-prefixes
/// tests seed theirs.
pub(crate) fn mark_exchanged(store: &Arc<dyn Store>, id: &str) {
    let mut g = stored(store, id).expect("grant to mark exchanged");
    g.exchanged_at = Some(now_unix());
    store.put_grant(&g).expect("mark exchanged");
}

/// For the router tests: store the grant so the strongest form of the
/// assertion holds (a live, exactly-matching grant must still not make a
/// delegated token work). A store without grant support refuses with
/// `Unsupported`; tolerating exactly that keeps these tests about the router,
/// not about the store.
fn put_if_supported(store: &Arc<dyn Store>, r: &GrantRecord) {
    if let Err(e) = store.put_grant(r) {
        assert_eq!(e.kind(), std::io::ErrorKind::Unsupported, "put_grant: {e}");
    }
}

pub(crate) fn stored(store: &Arc<dyn Store>, id: &str) -> Option<GrantRecord> {
    store.grants().expect("store.grants()").into_iter().find(|g| g.id == id)
}

// =========================================================================
// The store contract, on every backend
// =========================================================================

/// The grant store round-trips a record on every backend: put, list, replace by
/// id, delete (and delete of an absent id is a no-op). Fails today because no
/// store implements grants. Pins the stored shape the API tests rely on.
fn grant_store_round_trips_a_record_on_every_backend() {
    for b in backends() {
        let n = b.name;
        let mut r = rec(&uniq("alice"), &uniq("bob"));
        r.label = Some("ci".into());
        r.snapshot = GrantSnapshot {
            roles: vec!["user".into()],
            groups: vec!["eng".into()],
            scopes: vec!["read".into()],
            claims: [("dept".to_string(), "eng".to_string())].into(),
        };
        b.store.put_grant(&r).unwrap_or_else(|e| panic!("[{n}] put_grant: {e}"));
        assert_eq!(stored(&b.store, &r.id).as_ref(), Some(&r), "[{n}] a stored grant reads back unchanged");

        let mut r2 = r.clone();
        r2.read_only = false;
        b.store.put_grant(&r2).unwrap_or_else(|e| panic!("[{n}] replace: {e}"));
        let all: Vec<_> = b.store.grants().expect("grants").into_iter().filter(|g| g.id == r.id).collect();
        assert_eq!(all, vec![r2], "[{n}] put with an existing id replaces, never duplicates");

        b.store.delete_grant(&r.id).unwrap_or_else(|e| panic!("[{n}] delete_grant: {e}"));
        assert!(stored(&b.store, &r.id).is_none(), "[{n}] deleted grant is gone");
        b.store.delete_grant(&r.id).unwrap_or_else(|e| panic!("[{n}] delete of an absent id is a no-op: {e}"));
    }
}

// =========================================================================
// AUTHZ/DELEG-GRANT-CRUD
// =========================================================================

/// DELEG-GRANT-CRUD: create 201, list contains it, get, PATCH, DELETE 204,
/// then get 404; no response carries `snapshot`/`secret_hash`/`code_challenge`
/// and every response is `no-store` (`expect` asserts both on every call).
async fn deleg_grant_crud() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);

        let before = now_unix();
        let g = create(&st, &at, &bob, json!({"label": "marvin"})).await;
        let id = g["id"].as_str().unwrap().to_string();
        assert!(id.len() >= 22, "[{n}] id carries >= 128 random bits (>= 22 base64url / 32 hex chars): {id}");
        assert_eq!(g["subject"], json!(alice), "[{n}]");
        assert_eq!(g["actor"], json!({"kind": "principal", "sub": bob}), "[{n}]");
        assert_eq!(g["read_only"], json!(true), "[{n}] read_only defaults to true when omitted");
        assert_eq!(g["label"], json!("marvin"), "[{n}]");
        let (c, e) = (g["created_at"].as_u64().unwrap(), g["expires_at"].as_u64().unwrap());
        assert!(c >= before && c <= now_unix() + 1, "[{n}] created_at is now (unix seconds)");
        assert!(e > c && e <= c + GRANT_MAX_TTL, "[{n}] expires_at in (created_at, created_at + max]");

        let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert!(list_ids(&list.json).contains(&id), "[{n}] the caller's list contains it: {}", list.text);

        let got = expect(call(&st, "GET", &format!("/act/tokens/grants/{id}"), Some(&at), None).await, StatusCode::OK);
        assert_eq!(got.json["id"], json!(id), "[{n}]");

        let patched = expect(
            call(
                &st,
                "PATCH",
                &format!("/act/tokens/grants/{id}"),
                Some(&at),
                Some(json!({"read_only": false, "label": "x"})),
            )
            .await,
            StatusCode::OK,
        );
        assert_eq!(patched.json["read_only"], json!(false), "[{n}]");
        assert_eq!(patched.json["label"], json!("x"), "[{n}]");
        assert_eq!(stored(&b.store, &id).map(|r| r.read_only), Some(false), "[{n}] the PATCH is persisted");

        let del = expect(
            call(&st, "DELETE", &format!("/act/tokens/grants/{id}"), Some(&at), None).await,
            StatusCode::NO_CONTENT,
        );
        assert!(del.text.is_empty(), "[{n}] 204 has no body");
        expect(call(&st, "GET", &format!("/act/tokens/grants/{id}"), Some(&at), None).await, StatusCode::NOT_FOUND);
        let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert!(!list_ids(&list.json).contains(&id), "[{n}] a revoked grant is not listed");
        // Again: 404 (D2).
        expect(call(&st, "DELETE", &format!("/act/tokens/grants/{id}"), Some(&at), None).await, StatusCode::NOT_FOUND);
        // ...and a revoked grant cannot be revived by PATCH.
        expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{id}"), Some(&at), Some(json!({"label": "z"}))).await,
            StatusCode::NOT_FOUND,
        );
    }
}

/// `ttl_seconds` is honoured when in range and CLAMPED (never refused) to
/// `grantTtl.maxSeconds`; PATCH resets `expires_at` from now. Kills: the POST
/// clamp, the PATCH clamp, PATCH not resetting from now.
async fn deleg_grant_ttl_is_honoured_clamped_and_reset_by_patch() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);

        let g = create(&st, &at, &bob, json!({"ttl_seconds": 60})).await;
        let (c, e) = (g["created_at"].as_u64().unwrap(), g["expires_at"].as_u64().unwrap());
        assert_eq!(e - c, 60, "[{n}] an in-range ttl_seconds is honoured exactly");

        let g = create(&st, &at, &bob, json!({"ttl_seconds": 4_000_000_000u64})).await;
        let (c, e) = (g["created_at"].as_u64().unwrap(), g["expires_at"].as_u64().unwrap());
        assert!(e - c <= GRANT_MAX_TTL, "[{n}] an over-max ttl is clamped to grantTtl.maxSeconds, got {}", e - c);
        assert!(e - c > 60, "[{n}] ...but still a long grant, not refused or shortened to nothing");
        let id = g["id"].as_str().unwrap();

        let p = expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{id}"), Some(&at), Some(json!({"ttl_seconds": 120}))).await,
            StatusCode::OK,
        );
        let now = now_unix();
        let e = p.json["expires_at"].as_u64().unwrap();
        assert!(
            e >= now + 115 && e <= now + 125,
            "[{n}] PATCH resets expires_at from NOW (+120), got {} vs now {now}",
            e
        );

        let p = expect(
            call(
                &st,
                "PATCH",
                &format!("/act/tokens/grants/{id}"),
                Some(&at),
                Some(json!({"ttl_seconds": 4_000_000_000u64})),
            )
            .await,
            StatusCode::OK,
        );
        let e = p.json["expires_at"].as_u64().unwrap();
        assert!(e <= now_unix() + GRANT_MAX_TTL, "[{n}] a PATCHed ttl is clamped too");
    }
}

/// D2: the list is the caller's own live grants, NEWEST FIRST, paginated by
/// `pageSize`/`pageToken` returning `nextPageToken` only while more remain.
/// Kills: wrong order, no pagination, a token that repeats or skips an item.
async fn deleg_grant_list_is_newest_first_and_paginated() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = uniq("alice");
        let at = token(&alice);
        let now = now_unix();
        let mut ids = Vec::new();
        for (i, age) in [300u64, 200, 100].iter().enumerate() {
            let mut r = rec(&alice, &uniq("bob"));
            r.created_at = now - age; // i = 0 oldest
            b.store.put_grant(&r).expect("put");
            ids.push((i, r.id));
        }
        let newest_first: Vec<String> = ids.iter().rev().map(|(_, id)| id.clone()).collect();

        let all = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert_eq!(list_ids(&all.json), newest_first, "[{n}] newest first");
        assert!(all.json.get("nextPageToken").is_none(), "[{n}] no nextPageToken when everything fit");

        let p1 = expect(call(&st, "GET", "/act/tokens/grants?pageSize=2", Some(&at), None).await, StatusCode::OK);
        assert_eq!(list_ids(&p1.json), newest_first[..2].to_vec(), "[{n}] page 1");
        let tok = p1.json["nextPageToken"]
            .as_str()
            .unwrap_or_else(|| panic!("[{n}] nextPageToken while more remain: {}", p1.text));
        let p2 = expect(
            call(&st, "GET", &format!("/act/tokens/grants?pageSize=2&pageToken={tok}"), Some(&at), None).await,
            StatusCode::OK,
        );
        assert_eq!(list_ids(&p2.json), newest_first[2..].to_vec(), "[{n}] page 2 resumes exactly after page 1");
        assert!(p2.json.get("nextPageToken").is_none(), "[{n}] the last page has no nextPageToken");
    }
}

/// D2: a stored grant that is expired is not listed, not gettable, not
/// patchable, not deletable (404 for all). A live control grant beside it IS
/// served, so a blanket 404 cannot pass. Kills the expiry check on every route.
async fn deleg_grant_expired_is_not_live_everywhere() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = uniq("alice");
        let at = token(&alice);
        let mut dead = rec(&alice, &uniq("bob"));
        dead.created_at = now_unix() - 7200;
        dead.expires_at = now_unix() - 10;
        let live = rec(&alice, &uniq("bob"));
        b.store.put_grant(&dead).expect("put");
        b.store.put_grant(&live).expect("put");

        let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert_eq!(list_ids(&list.json), vec![live.id.clone()], "[{n}] only the live grant is listed");
        expect(call(&st, "GET", &format!("/act/tokens/grants/{}", live.id), Some(&at), None).await, StatusCode::OK);
        let uri = format!("/act/tokens/grants/{}", dead.id);
        expect(call(&st, "GET", &uri, Some(&at), None).await, StatusCode::NOT_FOUND);
        expect(call(&st, "PATCH", &uri, Some(&at), Some(json!({"ttl_seconds": 600}))).await, StatusCode::NOT_FOUND);
        assert!(
            stored(&b.store, &dead.id).is_some_and(|r| r.expires_at < now_unix()),
            "[{n}] a PATCH never revives an expired grant"
        );
        expect(call(&st, "DELETE", &uri, Some(&at), None).await, StatusCode::NOT_FOUND);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_grant_crud_honoured_list_expired_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_grant_crud,
        deleg_grant_ttl_is_honoured_clamped_and_reset_by_patch,
        deleg_grant_list_is_newest_first_and_paginated,
        deleg_grant_expired_is_not_live_everywhere,
    );
}

// =========================================================================
// AUTHZ/DELEG-GRANT-NOT-YOURS
// =========================================================================

/// DELEG-GRANT-NOT-YOURS: a stranger's GET, PATCH and DELETE of alice's grant
/// are `404`, byte-identical in substance to the answer for an id that never
/// existed (no existence oracle), the grant is untouched afterwards, and the
/// stranger's list omits it. The ACTOR is not the subject: bob gets the same
/// `404` (only the subject manages a grant). Kills the ownership check on each
/// of GET, PATCH, DELETE and on list.
async fn deleg_grant_not_yours() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let g = create(&st, &token(&alice), &bob, json!({"read_only": true, "label": "mine"})).await;
        let id = g["id"].as_str().unwrap().to_string();
        let before = stored(&b.store, &id).expect("stored");
        let ghost = "deadbeefdeadbeefdeadbeefdeadbeef";

        let norm = |r: &Resp, id: &str| -> Value {
            let s = r.json.to_string().replace(id, "<id>");
            let mut v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
            if let Some(o) = v.as_object_mut() {
                o.remove("restact_verb");
            }
            v
        };

        // bob is the ACTOR of alice's live grant, so his PATCH is the D2 actor
        // rule's `403 delegation-bound`, not a `404` (tested in
        // `deleg_actor_of_a_live_grant_cannot_mint_or_renew`); his GET/DELETE
        // are the not-yours `404`.
        for (who, is_actor) in [(token(&carol), false), (token(&bob), true)] {
            for (method, body) in [
                ("GET", None),
                ("PATCH", Some(json!({"read_only": false, "label": "hijack", "ttl_seconds": 1}))),
                ("DELETE", None),
            ] {
                if is_actor && method == "PATCH" {
                    continue;
                }
                let theirs = expect(
                    call(&st, method, &format!("/act/tokens/grants/{id}"), Some(&who), body.clone()).await,
                    StatusCode::NOT_FOUND,
                );
                let absent = expect(
                    call(&st, method, &format!("/act/tokens/grants/{ghost}"), Some(&who), body).await,
                    StatusCode::NOT_FOUND,
                );
                assert_eq!(
                    norm(&theirs, &id),
                    norm(&absent, ghost),
                    "[{n}] {method}: not-yours must be indistinguishable from absent"
                );
            }
            let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&who), None).await, StatusCode::OK);
            assert!(!list_ids(&list.json).contains(&id), "[{n}] list is the caller's OWN grants only");
        }
        assert_eq!(stored(&b.store, &id), Some(before), "[{n}] the refused PATCH/DELETE changed nothing");
        expect(call(&st, "GET", &format!("/act/tokens/grants/{id}"), Some(&token(&alice)), None).await, StatusCode::OK);
    }
}

// =========================================================================
// AUTHZ/DELEG-GRANT-ANON
// =========================================================================

/// DELEG-GRANT-ANON: no credential, or a credential that does not verify, is
/// `401` on every route; nothing is created. Kills the anonymous refusal on each
/// route (a handler that forgets it would serve or create as "anonymous").
async fn deleg_grant_anon() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let g = create(&st, &token(&alice), &bob, json!({})).await;
        let id = g["id"].as_str().unwrap();
        let forged = crate::auth::mint_hs256(&json!({"sub": alice, "exp": 9_999_999_999u64}), b"some-other-secret");

        for tok in [None, Some(forged.as_str())] {
            for (method, uri, body) in [
                ("POST", "/act/tokens/grants".to_string(), Some(json!({"actor": bob}))),
                ("GET", "/act/tokens/grants".to_string(), None),
                ("GET", format!("/act/tokens/grants/{id}"), None),
                ("PATCH", format!("/act/tokens/grants/{id}"), Some(json!({"read_only": false}))),
                ("DELETE", format!("/act/tokens/grants/{id}"), None),
            ] {
                let r = expect(call(&st, method, &uri, tok, body).await, StatusCode::UNAUTHORIZED);
                assert!(
                    r.headers.contains_key(header::WWW_AUTHENTICATE),
                    "[{n}] {method} {uri}: a 401 carries a challenge"
                );
            }
        }
        let all = b.store.grants().expect("grants");
        assert_eq!(
            all.iter().filter(|g| g.subject == alice).count(),
            1,
            "[{n}] nothing was created or changed anonymously"
        );
        assert!(stored(&b.store, id).is_some_and(|r| r.read_only), "[{n}] the anonymous PATCH changed nothing");
    }
}

// =========================================================================
// AUTHZ/DELEG-GRANT-SELF-ACTOR
// =========================================================================

/// DELEG-GRANT-SELF-ACTOR: an actor equal to the subject is `400`
/// `invalid-input` and stores nothing. A different actor beside it succeeds
/// (so a blanket 400 cannot pass). Kills the self-actor check.
async fn deleg_grant_self_actor() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let r = expect(
            call(&st, "POST", "/act/tokens/grants", Some(&at), Some(json!({"actor": alice}))).await,
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(code(&r), "invalid-input", "[{n}] {}", r.text);
        assert!(b.store.grants().expect("grants").iter().all(|g| g.subject != alice), "[{n}] nothing stored");
        create(&st, &at, &bob, json!({})).await;
    }
}

// =========================================================================
// AUTHZ/DELEG-PREFIXES-REFUSED  (+ the stored-prefixes not-live case)
// =========================================================================

/// DELEG-PREFIXES-REFUSED: a `prefixes` member — a list, an empty list, `null`,
/// or any other value — is `400` `invalid-input` ("workspace prefixes are not
/// supported by this server") on POST and on PATCH, and creates or changes
/// nothing: a PATCH that also carries a legitimate change applies NEITHER.
/// Kills: the POST refusal, the PATCH refusal, a null/empty special-case
/// ("never accepted and left unenforced"), partial application.
async fn deleg_prefixes_refused() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let g = create(&st, &at, &bob, json!({"label": "orig"})).await;
        let id = g["id"].as_str().unwrap().to_string();
        let untouched = stored(&b.store, &id).expect("stored");
        let count = |s: &Arc<dyn Store>| s.grants().expect("grants").iter().filter(|g| g.subject == alice).count();

        for prefixes in [json!(["ws/1"]), json!([]), Value::Null, json!("ws/1"), json!({}), json!(false)] {
            let r = expect(
                call(&st, "POST", "/act/tokens/grants", Some(&at), Some(json!({"actor": bob, "prefixes": prefixes})))
                    .await,
                StatusCode::BAD_REQUEST,
            );
            assert_eq!(code(&r), "invalid-input", "[{n}] POST prefixes={prefixes}: {}", r.text);
            assert!(
                r.text.contains("workspace prefixes are not supported by this server"),
                "[{n}] the refusal names the reason: {}",
                r.text
            );
            assert_eq!(count(&b.store), 1, "[{n}] a refused POST created nothing (prefixes={prefixes})");

            let r = expect(
                call(
                    &st,
                    "PATCH",
                    &format!("/act/tokens/grants/{id}"),
                    Some(&at),
                    Some(json!({"read_only": false, "label": "changed", "prefixes": prefixes})),
                )
                .await,
                StatusCode::BAD_REQUEST,
            );
            assert_eq!(code(&r), "invalid-input", "[{n}] PATCH prefixes={prefixes}: {}", r.text);
            assert_eq!(
                stored(&b.store, &id),
                Some(untouched.clone()),
                "[{n}] a refused PATCH changed nothing (prefixes={prefixes})"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_grant_yours_anon_self_refused_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_grant_not_yours,
        deleg_grant_anon,
        deleg_grant_self_actor,
        deleg_prefixes_refused,
    );
}

/// D1: a STORED grant carrying `prefixes` (after a downgrade or a
/// restore) is NOT LIVE — absent for get/list/patch/delete — while the same
/// record without `prefixes` is served. Both a list and an empty list make it
/// not live. Kills the liveness check's `prefixes` clause on every grants route.
/// (The exchange and authentication legs are tested with those surfaces;
/// firing relies on the shared actor-binding check.)
async fn stored_prefixes_grant_is_not_live() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = uniq("alice");
        let at = token(&alice);
        let control = rec(&alice, &uniq("bob"));
        let mut with_list = rec(&alice, &uniq("bob"));
        with_list.prefixes = Some(json!(["ws/1"]));
        let mut with_empty = rec(&alice, &uniq("bob"));
        with_empty.prefixes = Some(json!([]));
        for r in [&control, &with_list, &with_empty] {
            b.store.put_grant(r).expect("put");
        }

        expect(call(&st, "GET", &format!("/act/tokens/grants/{}", control.id), Some(&at), None).await, StatusCode::OK);
        let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        assert_eq!(list_ids(&list.json), vec![control.id.clone()], "[{n}] only the prefix-free grant is listed");
        for dead in [&with_list, &with_empty] {
            let uri = format!("/act/tokens/grants/{}", dead.id);
            expect(call(&st, "GET", &uri, Some(&at), None).await, StatusCode::NOT_FOUND);
            expect(call(&st, "PATCH", &uri, Some(&at), Some(json!({"read_only": false}))).await, StatusCode::NOT_FOUND);
            assert_eq!(stored(&b.store, &dead.id).as_ref(), Some(dead), "[{n}] a PATCH never edits a not-live grant");
            expect(call(&st, "DELETE", &uri, Some(&at), None).await, StatusCode::NOT_FOUND);
        }
    }
}

// =========================================================================
// The snapshot (D1): captured at creation, re-captured at every PATCH, never
// on the wire, never wider than the presenting credential
// =========================================================================

/// D1: the snapshot is the creating credential's roles, groups, scopes and
/// scalar claims; every PATCH re-captures it from the PRESENTING credential
/// (replace, not merge — a narrower credential narrows it; a label-only PATCH
/// re-captures too). Nothing of the actor joins it. Observed in the store, since
/// it is never on the wire. Kills: no capture, capture from the wrong source,
/// merge instead of replace, no re-capture on a PATCH that changes no authority.
async fn deleg_snapshot_is_captured_and_recaptured() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let wide = token_with(
            &alice,
            json!({"roles": ["user", "admin"], "groups": ["eng", "oncall"], "scope": "read write", "dept": "eng"}),
        );
        let g = create(&st, &wide, &bob, json!({})).await;
        let id = g["id"].as_str().unwrap().to_string();

        let s = stored(&b.store, &id).expect("stored").snapshot;
        assert_eq!(s.roles, vec!["user", "admin"], "[{n}]");
        assert_eq!(s.groups, vec!["eng", "oncall"], "[{n}]");
        assert_eq!(s.scopes, vec!["read", "write"], "[{n}]");
        assert_eq!(s.claims.get("dept").map(String::as_str), Some("eng"), "[{n}]");
        assert!(
            !s.roles.iter().chain(&s.groups).any(|x| x.contains("bob")),
            "[{n}] nothing of the actor joins the snapshot"
        );

        // A label-only PATCH from a NARROWER credential re-captures (replaces).
        let narrow = token_with(&alice, json!({"roles": ["user"], "groups": [], "scope": "read"}));
        expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{id}"), Some(&narrow), Some(json!({"label": "again"})))
                .await,
            StatusCode::OK,
        );
        let s = stored(&b.store, &id).expect("stored").snapshot;
        assert_eq!(s.roles, vec!["user"], "[{n}] re-captured from the presenting credential, not merged");
        assert!(s.groups.is_empty(), "[{n}] a group the renewing credential lacks is gone");
        assert_eq!(s.scopes, vec!["read"], "[{n}]");
        assert!(!s.claims.contains_key("dept"), "[{n}] scalar claims are replaced too");
    }
}

/// D2: nothing secret reaches the wire even when the stored record holds it.
/// A record with a `secret_hash` and a snapshot full of sentinels is served by
/// GET, list and PATCH with neither key nor value present. Kills a handler that
/// serialises the stored record wholesale.
async fn deleg_stored_secrets_never_reach_the_wire() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let alice = uniq("alice");
        let at = token(&alice);
        let mut r = rec(&alice, &uniq("bob"));
        r.secret_hash = Some("SENTINEL-SECRET-HASH".into());
        r.snapshot = GrantSnapshot {
            roles: vec!["SENTINEL-ROLE".into()],
            groups: vec!["SENTINEL-GROUP".into()],
            scopes: vec!["SENTINEL-SCOPE".into()],
            claims: [("k".to_string(), "SENTINEL-CLAIM".to_string())].into(),
        };
        b.store.put_grant(&r).expect("put");
        let uri = format!("/act/tokens/grants/{}", r.id);
        let got = expect(call(&st, "GET", &uri, Some(&at), None).await, StatusCode::OK);
        let list = expect(call(&st, "GET", "/act/tokens/grants", Some(&at), None).await, StatusCode::OK);
        // PATCH re-captures the snapshot from alice's token; the SENTINELs are gone from the store
        // but a handler that echoed the stored record before the update would still leak them.
        let patched = expect(call(&st, "PATCH", &uri, Some(&at), Some(json!({"label": "p"}))).await, StatusCode::OK);
        for body in [&got.text, &list.text, &patched.text] {
            assert!(!body.contains("SENTINEL"), "[{n}] stored secret material leaked: {body}");
        }
    }
}

// =========================================================================
// D2 rules that need no later PR: sub-token callers, and the actor of a live
// grant (the "actor adds nothing" half of DELEG-ACTOR-NO-MINT)
// =========================================================================

/// D7/D2: a path-scoped sub-token is `403` `delegation-bound` on every grants
/// route, and cannot create or change anything. Kills the sub-token refusal on
/// each route (the sub-token's own `deny_unscoped` is not on this path).
async fn deleg_subtoken_caller_is_refused_on_the_grants_api() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let at = token(&alice);
        let g = create(&st, &at, &bob, json!({})).await;
        let id = g["id"].as_str().unwrap().to_string();
        let before = stored(&b.store, &id).expect("stored");

        let obj = uniq("ws");
        let put =
            send(crate::grants::test_router(&st), "PUT", &format!("/act/{obj}"), Some(&at), Some(json!({"name": "x"})))
                .await;
        assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);
        let m =
            send(crate::grants::test_router(&st), "POST", "/act/tokens/sub", Some(&at), Some(json!({"prefix": obj})))
                .await;
        assert_eq!(m.status, StatusCode::OK, "{}", m.text);
        let sub = m.json["token"].as_str().expect("sub-token").to_string();

        for (method, uri, body) in [
            ("POST", "/act/tokens/grants".to_string(), Some(json!({"actor": bob}))),
            ("GET", "/act/tokens/grants".to_string(), None),
            ("GET", format!("/act/tokens/grants/{id}"), None),
            ("PATCH", format!("/act/tokens/grants/{id}"), Some(json!({"read_only": false}))),
            ("DELETE", format!("/act/tokens/grants/{id}"), None),
        ] {
            let r = expect(call(&st, method, &uri, Some(&sub), body).await, StatusCode::FORBIDDEN);
            assert_eq!(code(&r), "delegation-bound", "[{n}] {method} {uri}: {}", r.text);
        }
        assert_eq!(stored(&b.store, &id), Some(before), "[{n}] the sub-token changed nothing");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_prefixes_grant_captured_secrets_caller_cases() {
    crate::tests::test_support::run_async_cases!(
        stored_prefixes_grant_is_not_live,
        deleg_snapshot_is_captured_and_recaptured,
        deleg_stored_secrets_never_reach_the_wire,
        deleg_subtoken_caller_is_refused_on_the_grants_api,
    );
}

/// DELEG-ACTOR-NO-MINT (grants-API legs; its sub-token leg is conformance-only
/// here): while alice's grant to bob is live, bob's OWN bearer is `403`
/// `delegation-bound` on POST, and on PATCH of a grant bob made earlier; his GET
/// and DELETE of his own grants are unaffected; a stranger mints normally. Once
/// the grant is gone, expired, or carries `prefixes` (not live), its actor mints
/// again. Kills: the actor check on POST, on PATCH, its over-reach onto
/// GET/DELETE, and its liveness clause (revoked / expired / prefixes).
async fn deleg_actor_of_a_live_grant_cannot_mint_or_renew() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, carol, stranger) = (uniq("alice"), uniq("bob"), uniq("carol"), uniq("stranger"));
        let bt = token(&bob);
        // Bob mints a grant of his own BEFORE becoming an actor.
        let mine = create(&st, &bt, &carol, json!({})).await;
        let mine_id = mine["id"].as_str().unwrap().to_string();
        // Alice delegates to bob.
        let ag = create(&st, &token(&alice), &bob, json!({})).await;
        let ag_id = ag["id"].as_str().unwrap().to_string();
        // D7 binds an actor only once it has EXCHANGED the grant (E1).
        mark_exchanged(&b.store, &ag_id);

        let r = expect(
            call(&st, "POST", "/act/tokens/grants", Some(&bt), Some(json!({"actor": carol}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        let r = expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{mine_id}"), Some(&bt), Some(json!({"read_only": false})))
                .await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        assert_eq!(
            stored(&b.store, &mine_id).map(|g| g.read_only),
            Some(true),
            "[{n}] the refused PATCH changed nothing"
        );

        expect(call(&st, "GET", "/act/tokens/grants", Some(&bt), None).await, StatusCode::OK);
        expect(call(&st, "GET", &format!("/act/tokens/grants/{mine_id}"), Some(&bt), None).await, StatusCode::OK);
        // The stranger mints normally.
        create(&st, &token(&stranger), &carol, json!({})).await;
        // Revoking is always allowed.
        expect(
            call(&st, "DELETE", &format!("/act/tokens/grants/{mine_id}"), Some(&bt), None).await,
            StatusCode::NO_CONTENT,
        );

        // Alice revokes: bob is no longer an actor of a live grant.
        expect(
            call(&st, "DELETE", &format!("/act/tokens/grants/{ag_id}"), Some(&token(&alice)), None).await,
            StatusCode::NO_CONTENT,
        );
        create(&st, &bt, &carol, json!({})).await;

        // Expired and prefixes-carrying grants are not live, so they do not bind their actor.
        let (dead_actor, prefix_actor) = (uniq("exp"), uniq("pfx"));
        let mut expired = rec(&alice, &dead_actor);
        expired.created_at = now_unix() - 7200;
        expired.expires_at = now_unix() - 10;
        expired.exchanged_at = Some(now_unix() - 3600);
        let mut prefixed = rec(&alice, &prefix_actor);
        prefixed.prefixes = Some(json!(["ws/1"]));
        prefixed.exchanged_at = Some(now_unix());
        b.store.put_grant(&expired).expect("put");
        b.store.put_grant(&prefixed).expect("put");
        create(&st, &token(&dead_actor), &carol, json!({})).await;
        create(&st, &token(&prefix_actor), &carol, json!({})).await;
    }
}

// =========================================================================
// PR 1 state, through the ORDINARY router (no test constructor)
// =========================================================================

/// The "delegation switched off" state (the stock router mounts
/// and recognises exactly when delegation is advertised, so these two tests run
/// over `state_off`; `delegation_advert_tests` pins the on-state): every new route answers `404` on the
/// ordinary router for every caller (an authenticated owner, an anonymous one),
/// whatever the method, and creates nothing. Kills any route registered live on
/// the ordinary router in PR 1 (and keeps the `404` honest after the implementer
/// wires the test constructor).
async fn pr1_every_grants_route_is_404_on_the_ordinary_router() {
    for b in backends() {
        let n = b.name;
        let st = state_off(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let live = rec(&alice, &bob);
        put_if_supported(&b.store, &live);
        let at = token(&alice);
        let id = &live.id;
        for tok in [Some(at.as_str()), None] {
            for (method, uri, body) in [
                ("POST", "/act/tokens/grants".to_string(), Some(json!({"actor": bob}))),
                ("GET", "/act/tokens/grants".to_string(), None),
                ("GET", format!("/act/tokens/grants/{id}"), None),
                ("PATCH", format!("/act/tokens/grants/{id}"), Some(json!({"read_only": false}))),
                ("DELETE", format!("/act/tokens/grants/{id}"), None),
            ] {
                let r = send(crate::build_router(st.clone(), Vec::new()), method, &uri, tok, body).await;
                assert_eq!(
                    r.status,
                    StatusCode::NOT_FOUND,
                    "[{n}] PR 1: {method} {uri} must be 404 on the ordinary router: {}",
                    r.text
                );
            }
        }
        if let Ok(all) = b.store.grants() {
            let mine: Vec<_> = all.iter().filter(|g| g.subject == alice).collect();
            assert_eq!(mine.len(), 1, "[{n}] nothing created");
            assert_eq!((mine[0].read_only, mine[0].label.clone()), (true, None), "[{n}] and nothing changed");
        }
    }
}

/// PR 1 state: authentication refuses EVERY delegated token with `401` until
/// PR 2 advertises, even one that is correctly signed, names a live stored
/// grant, and matches it exactly (subject, actor, grant id): `aud` containing
/// `restact-delegated` (string or array form), `act.sub`, `grant`. A control
/// ordinary bearer on the same route is served. Kills a verifier that
/// recognises delegated tokens early, or that ignores the `aud` marker and so
/// would serve the token as alice's ordinary bearer.
async fn pr1_a_delegated_token_is_401_on_the_ordinary_router() {
    for b in backends() {
        let n = b.name;
        let st = state_off(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let live = rec(&alice, &bob);
        put_if_supported(&b.store, &live);
        // Exchanged, so the 401 below is the ORDINARY router's refusal (ADR-0109 D12:
        // recognition is on only for a router with the grants routes live), not the
        // D4 no-recorded-exchange 401.
        mark_exchanged(&b.store, &live.id);
        let at = token(&alice);
        let obj = uniq("ws");
        let put = send(
            crate::build_router(st.clone(), Vec::new()),
            "PUT",
            &format!("/act/{obj}"),
            Some(&at),
            Some(json!({"name": "x"})),
        )
        .await;
        assert_eq!(put.status, StatusCode::CREATED, "{}", put.text);

        let control =
            send(crate::build_router(st.clone(), Vec::new()), "GET", &format!("/act/{obj}"), Some(&at), None).await;
        assert_eq!(control.status, StatusCode::OK, "[{n}] control: the ordinary bearer is served: {}", control.text);

        for aud in [json!("restact-delegated"), json!(["other", "restact-delegated"])] {
            let delegated = crate::auth::mint_hs256(
                &json!({
                    "sub": alice, "aud": aud, "act": {"sub": bob}, "grant": live.id,
                    "iat": now_unix(), "exp": now_unix() + 600,
                }),
                SECRET,
            );
            for method in ["GET", "HEAD"] {
                let r = send(
                    crate::build_router(st.clone(), Vec::new()),
                    method,
                    &format!("/act/{obj}"),
                    Some(&delegated),
                    None,
                )
                .await;
                assert_eq!(
                    r.status,
                    StatusCode::UNAUTHORIZED,
                    "[{n}] PR 1: a delegated token (aud={aud}) is refused 401, never served as alice: {}",
                    r.text
                );
                // Positive control: the very same token IS recognised, as alice, by a
                // router assembled with the grants routes live.
                let live_r =
                    send(crate::grants::test_router(&st), method, &format!("/act/{obj}"), Some(&delegated), None).await;
                assert_eq!(
                    live_r.status,
                    StatusCode::OK,
                    "[{n}] D4 control: recognised on the live router (aud={aud}): {}",
                    live_r.text
                );
            }
        }
    }
}

// =========================================================================
// Fix round 1 (task-1-review): B1, I1, S2, M1, M3
// =========================================================================

/// B1: an exchange that read a grant, lost the race to a DELETE, and then writes
/// must NOT bring the revoked grant back. The interleaving is driven at the
/// store layer (deterministic): read, delete, conditional write. On every
/// backend the conditional write reports "absent" and recreates nothing; and on
/// a present grant it updates in place.
fn b1_record_exchange_never_resurrects_a_deleted_grant_on_every_backend() {
    for b in backends() {
        let n = b.name;
        let r = rec(&uniq("alice"), &uniq("bob"));
        b.store.put_grant(&r).unwrap_or_else(|e| panic!("[{n}] put: {e}"));

        // The exchange's read...
        assert!(stored(&b.store, &r.id).is_some(), "[{n}] present");
        // ...the racing DELETE (the revocation)...
        b.store.delete_grant(&r.id).unwrap_or_else(|e| panic!("[{n}] delete: {e}"));
        // ...and the exchange's write.
        let wrote =
            b.store.record_exchange(&r.id, now_unix(), None).unwrap_or_else(|e| panic!("[{n}] record_exchange: {e}"));
        assert!(wrote.is_none(), "[{n}] a write that lost the race to a DELETE must report absent");
        assert!(stored(&b.store, &r.id).is_none(), "[{n}] a revoked grant must stay revoked");

        // A present grant is updated in place.
        b.store.put_grant(&r).unwrap_or_else(|e| panic!("[{n}] re-put: {e}"));
        assert!(
            b.store.record_exchange(&r.id, now_unix(), None).unwrap_or_else(|e| panic!("[{n}] {e}")).is_some(),
            "[{n}]"
        );
        let g = stored(&b.store, &r.id).expect("present");
        assert!(g.last_used_at.is_some() && g.exchanged_at.is_some(), "[{n}] updated in place");
        b.store.delete_grant(&r.id).ok();
    }
}

/// I1: creating a grant lazily removes the subject's EXPIRED records, bounded
/// per write, never another subject's, never a live one, never the new one.
fn i1_create_prunes_only_the_subjects_expired_records_bounded_on_every_backend() {
    for b in backends() {
        let n = b.name;
        let (alice, other) = (uniq("alice"), uniq("carol"));
        let now = now_unix();
        let mut dead = Vec::new();
        for _ in 0..5 {
            let mut d = rec(&alice, &uniq("bob"));
            d.created_at = now - 100;
            d.expires_at = now - 10;
            b.store.put_grant(&d).unwrap();
            dead.push(d.id);
        }
        let live = rec(&alice, &uniq("bob"));
        b.store.put_grant(&live).unwrap();
        let mut others_dead = rec(&other, &uniq("bob"));
        others_dead.created_at = now - 100;
        others_dead.expires_at = now - 10;
        b.store.put_grant(&others_dead).unwrap();

        // Bounded: only 2 of the 5 dead go.
        let fresh = rec(&alice, &uniq("bob"));
        let removed = b
            .store
            .create_grant_record(&fresh, now, 2, 200)
            .unwrap_or_else(|e| panic!("[{n}] {e}"))
            .expect("under the cap");
        assert_eq!(removed, 2, "[{n}] the per-write bound is honoured");
        let left_dead = dead.iter().filter(|id| stored(&b.store, id).is_some()).count();
        assert_eq!(left_dead, 3, "[{n}] exactly the bound is pruned");
        // Unbounded enough: the rest go on the next write.
        let fresh2 = rec(&alice, &uniq("bob"));
        let removed = b
            .store
            .create_grant_record(&fresh2, now, 50, 200)
            .unwrap_or_else(|e| panic!("[{n}] {e}"))
            .expect("under the cap");
        assert_eq!(removed, 3, "[{n}]");
        assert!(dead.iter().all(|id| stored(&b.store, id).is_none()), "[{n}] all dead gone");
        for keep in [&live.id, &fresh.id, &fresh2.id, &others_dead.id] {
            assert!(stored(&b.store, keep).is_some(), "[{n}] live / new / other-subject records are kept");
        }
        for g in [&live.id, &fresh.id, &fresh2.id, &others_dead.id] {
            b.store.delete_grant(g).ok();
        }
    }
}

#[test]
fn grant_store_round_exchange_prunes_cases() {
    crate::tests::test_support::run_cases!(
        grant_store_round_trips_a_record_on_every_backend,
        b1_record_exchange_never_resurrects_a_deleted_grant_on_every_backend,
        i1_create_prunes_only_the_subjects_expired_records_bounded_on_every_backend,
    );
}

/// I1 over HTTP: a POST removes the caller's expired records.
async fn i1_post_removes_expired_records_over_http() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let mut d = rec(&alice, &bob);
        d.created_at = now_unix() - 100;
        d.expires_at = now_unix() - 10;
        b.store.put_grant(&d).unwrap();
        create(&st, &token(&alice), &bob, json!({})).await;
        assert!(stored(&b.store, &d.id).is_none(), "[{n}] the expired record was removed by the write");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_actor_live_grants_delegated_removes_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_actor_of_a_live_grant_cannot_mint_or_renew,
        pr1_every_grants_route_is_404_on_the_ordinary_router,
        pr1_a_delegated_token_is_401_on_the_ordinary_router,
        i1_post_removes_expired_records_over_http,
    );
}

/// S2: the reserved namespace holds on the ORDINARY router after percent
/// decoding: no object may be created at `tokens/grants`, beneath it, or at
/// `tokens/exchange`, however the path is spelled. The refusal is the same 404
/// the dark routes give. A neighbour (`tokens/grantsx`) is NOT reserved.
async fn s2_reserved_namespace_refuses_writes_on_the_ordinary_router() {
    for b in backends().into_iter().filter(|b| b.name != "postgres") {
        let n = b.name;
        let st = state_off(b.store.clone());
        let at = token(&uniq("alice"));
        for p in [
            "tokens/grants/a/b",
            "tokens/grants/a",
            "tokens/exchange/x",
            "tokens/%67rants",
            "tokens/grants%2Fx",
            "tokens/%65xchange",
            "tokens/%65xchange/x",
        ] {
            for method in ["PUT", "POST", "PATCH", "DELETE"] {
                let r = send(
                    crate::build_router(st.clone(), Vec::new()),
                    method,
                    &format!("/act/{p}"),
                    Some(&at),
                    Some(json!({"name": "x"})),
                )
                .await;
                assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] {method} /act/{p} must be 404: {}", r.text);
            }
            let r =
                send(crate::build_router(st.clone(), Vec::new()), "GET", &format!("/act/{p}"), Some(&at), None).await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "[{n}] nothing exists at /act/{p}: {}", r.text);
        }
        let ok = send(
            crate::build_router(st.clone(), Vec::new()),
            "PUT",
            "/act/tokens/grantsx",
            Some(&at),
            Some(json!({"name": "x"})),
        )
        .await;
        assert_eq!(ok.status, StatusCode::CREATED, "[{n}] a neighbouring name is not reserved: {}", ok.text);
    }
}

/// M1: the fallback 405 on a live route carries `no-store` too.
async fn m1_fallback_405_on_live_routes_is_no_store() {
    let b = backends().into_iter().next().expect("a backend");
    let st = state_on(b.store.clone());
    let at = token(&uniq("alice"));
    for uri in ["/act/tokens/grants", "/act/tokens/grants/abc"] {
        let r = send(crate::grants::test_router(&st), "PUT", uri, Some(&at), Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "{uri}");
        let cc = r.headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(cc.contains("no-store"), "{uri}: 405 must be no-store, got {cc:?}");
    }
}

/// M3: `GrantRecord`'s `Debug` never prints the snapshot or the secret hash.
fn m3_grant_record_debug_redacts_secrets() {
    let mut r = rec("alice", "bob");
    r.secret_hash = Some("SECRETHASHVALUE".into());
    r.snapshot = GrantSnapshot {
        roles: vec!["ROLEVALUE".into()],
        groups: vec!["GROUPVALUE".into()],
        scopes: vec!["SCOPEVALUE".into()],
        claims: [("k".to_string(), "CLAIMVALUE".to_string())].into(),
    };
    let d = format!("{r:?}");
    for banned in ["SECRETHASHVALUE", "ROLEVALUE", "GROUPVALUE", "SCOPEVALUE", "CLAIMVALUE"] {
        assert!(!d.contains(banned), "Debug leaked {banned}: {d}");
    }
    assert!(d.contains("alice"), "Debug still names the grant: {d}");
}

/// B1 call-site guard: the handlers write a stored grant ONLY through the
/// field-scoped conditional updates (a `put_grant` upsert would resurrect a grant
/// a concurrent DELETE just revoked), and creation goes through
/// `create_grant_record`. The racing interleaving itself is pinned at the store
/// layer above; this pins that the handler uses it.
fn b1_handlers_never_upsert_a_grant() {
    let src = include_str!("../grants.rs");
    assert!(
        !src.contains(".put_grant("),
        "grants.rs must not upsert: use the field-scoped updates / create_grant_record"
    );
    assert!(src.contains(".patch_grant_fields("), "PATCH must write only its own fields, conditionally");
    assert!(!src.contains("update_grant_if_present"), "no whole-record read-modify-write exists (N3, X1)");
    assert!(src.contains(".record_exchange("), "the exchange must write only its own fields, conditionally (X1)");
    assert!(src.contains(".create_grant_record("), "POST must create (and prune) through the store");
}

// =========================================================================
// E1 (D7 binds an actor only once it has exchanged)
// =========================================================================

/// E1: a principal merely NAMED as the actor of a live grant is not bound: it
/// still creates, renews and revokes its own grants. Once it has exchanged the
/// grant it is bound (403 delegation-bound on POST and PATCH), and revocation or
/// expiry of that grant releases it. `exchanged_at` is never on the wire.
async fn e1_named_but_unexchanged_actor_is_not_bound_exchanged_is() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let (at, bt) = (token(&alice), token(&bob));
        let ag = create(&st, &at, &bob, json!({})).await; // alice names bob; bob has not exchanged
        let ag_id = ag["id"].as_str().unwrap().to_string();

        // Named, not bound: POST 201 and PATCH 200 with bob's own bearer.
        let mine = create(&st, &bt, &carol, json!({})).await;
        let mine_id = mine["id"].as_str().unwrap().to_string();
        let r = expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{mine_id}"), Some(&bt), Some(json!({"label": "ok"}))).await,
            StatusCode::OK,
        );
        assert!(!r.text.contains("exchanged"), "[{n}] exchanged_at is never on the wire: {}", r.text);

        // Bob exchanges alice's grant: now bound.
        mark_exchanged(&b.store, &ag_id);
        let r = expect(
            call(&st, "POST", "/act/tokens/grants", Some(&bt), Some(json!({"actor": carol}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        let r = expect(
            call(&st, "PATCH", &format!("/act/tokens/grants/{mine_id}"), Some(&bt), Some(json!({"label": "no"}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        let got =
            expect(call(&st, "GET", &format!("/act/tokens/grants/{ag_id}"), Some(&at), None).await, StatusCode::OK);
        assert!(!got.text.contains("exchanged"), "[{n}] the subject does not see exchanged_at either: {}", got.text);

        // Alice revokes: released.
        expect(
            call(&st, "DELETE", &format!("/act/tokens/grants/{ag_id}"), Some(&at), None).await,
            StatusCode::NO_CONTENT,
        );
        create(&st, &bt, &carol, json!({})).await;

        // An exchanged but EXPIRED grant does not bind either.
        let dead_actor = uniq("exp");
        let mut expired = rec(&alice, &dead_actor);
        expired.created_at = now_unix() - 7200;
        expired.expires_at = now_unix() - 10;
        expired.exchanged_at = Some(now_unix() - 3600);
        b.store.put_grant(&expired).expect("put");
        create(&st, &token(&dead_actor), &carol, json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn s2_reserved_namespace_live_unexchanged_cases() {
    crate::tests::test_support::run_async_cases!(
        s2_reserved_namespace_refuses_writes_on_the_ordinary_router,
        m1_fallback_405_on_live_routes_is_no_store,
        e1_named_but_unexchanged_actor_is_not_bound_exchanged_is,
    );
}

/// E1 shared predicate: only a LIVE, EXCHANGED grant binds its actor. The
/// sub-token refusal calls the same function.
fn e1_the_shared_predicate_needs_live_and_exchanged() {
    for b in backends() {
        let n = b.name;
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let now = now_unix();
        let named = rec(&alice, &bob);
        b.store.put_grant(&named).unwrap();
        assert!(crate::grants::binding_grants(b.store.as_ref(), &bob, now).unwrap().is_empty(), "[{n}] named only");
        // Each layer is pinned on its own: the record predicate and the store lookup.
        assert!(!named.binds_its_actor(now), "[{n}] record predicate: live but unexchanged");
        assert!(
            b.store.exchanged_grants_for_actor(&bob).unwrap().is_empty(),
            "[{n}] the lookup returns only exchanged grants"
        );
        assert_eq!(b.store.grants_for_actor(&bob).unwrap().len(), 1, "[{n}] named is still stored");
        let mut x = named.clone();
        x.exchanged_at = Some(now);
        b.store.put_grant(&x).unwrap();
        assert!(
            !crate::grants::binding_grants(b.store.as_ref(), &bob, now).unwrap().is_empty(),
            "[{n}] live and exchanged"
        );
        assert!(
            crate::grants::binding_grants(b.store.as_ref(), &bob, x.expires_at + 1).unwrap().is_empty(),
            "[{n}] expired releases"
        );
        b.store.delete_grant(&named.id).unwrap();
        assert!(
            crate::grants::binding_grants(b.store.as_ref(), &bob, now).unwrap().is_empty(),
            "[{n}] revoked releases"
        );
    }
}

#[test]
fn m3_grant_record_upsert_shared_cases() {
    crate::tests::test_support::run_cases!(
        m3_grant_record_debug_redacts_secrets,
        b1_handlers_never_upsert_a_grant,
        e1_the_shared_predicate_needs_live_and_exchanged,
    );
}

/// E1: `exchanged_at` is set once and never cleared: a PATCH that read the grant
/// before the exchange keeps the stored value, on every backend.
fn e1_patch_never_clears_exchanged_at() {
    for b in backends() {
        let n = b.name;
        let r = rec(&uniq("alice"), &uniq("bob"));
        b.store.put_grant(&r).unwrap();
        let stale = stored(&b.store, &r.id).unwrap(); // read before the exchange
        mark_exchanged(&b.store, &r.id);
        let patch = crate::store::GrantPatch {
            read_only: None,
            expires_at: None,
            label: Some(Some("late".into())),
            snapshot: stale.snapshot.clone(),
        };
        assert!(b.store.patch_grant_fields(&r.id, &stale.subject, now_unix(), &patch).unwrap().is_some(), "[{n}]");
        let now_stored = stored(&b.store, &r.id).unwrap();
        assert!(now_stored.exchanged_at.is_some(), "[{n}] a stale PATCH must not clear exchanged_at");
        assert_eq!(now_stored.label.as_deref(), Some("late"), "[{n}] the rest of the update applies");
        // The actor lookup (the PG column behind the narrowed index) must agree.
        let actor = match &r.actor {
            GrantActor::Principal { sub } => sub.clone(),
            GrantActor::Client { .. } => unreachable!("rec() names a principal actor"),
        };
        assert_eq!(
            b.store.exchanged_grants_for_actor(&actor).unwrap().len(),
            1,
            "[{n}] the lookup still sees the exchange after a stale update"
        );
        b.store.delete_grant(&r.id).ok();
    }
}

/// M4: the per-subject live cap is enforced inside the store's creating write
/// (atomically), on every backend; a refused write stores nothing.
fn m4_cap_is_enforced_atomically_in_the_store_on_every_backend() {
    for b in backends() {
        let n = b.name;
        let alice = uniq("alice");
        let now = now_unix();
        let ids: Vec<String> = (0..3)
            .map(|_| {
                let g = rec(&alice, &uniq("bob"));
                let ok = b.store.create_grant_record(&g, now, 10, 3).unwrap_or_else(|e| panic!("[{n}] {e}"));
                assert!(ok.is_some(), "[{n}] under the cap");
                g.id
            })
            .collect();
        let over = rec(&alice, &uniq("bob"));
        assert!(b.store.create_grant_record(&over, now, 10, 3).unwrap().is_none(), "[{n}] at the cap: refused");
        assert!(stored(&b.store, &over.id).is_none(), "[{n}] a refused creation stores nothing");
        // Another subject is unaffected, and revoking one frees a slot.
        let other = rec(&uniq("carol"), &uniq("bob"));
        assert!(b.store.create_grant_record(&other, now, 10, 3).unwrap().is_some(), "[{n}]");
        b.store.delete_grant(&ids[0]).unwrap();
        assert!(b.store.create_grant_record(&over, now, 10, 3).unwrap().is_some(), "[{n}] a freed slot admits");
    }
}

// =========================================================================
// Fix round 3: N3 (PATCH writes only its own fields)
// =========================================================================

/// N3: a PATCH that read the grant BEFORE an exchange wrote the exchange-owned
/// fields (`last_used_at`, the client secret hash, `exchanged_at`) must not write
/// them back. `patch_grant_fields` touches only `read_only`, `expires_at`,
/// `label` and `snapshot`, on every backend; it refuses a missing, expired or
/// not-the-subject's grant and writes nothing.
fn n3_patch_writes_only_its_own_fields_and_never_resurrects() {
    for b in backends() {
        let n = b.name;
        let (alice, bob) = (uniq("alice"), uniq("bob"));
        let r = rec(&alice, &bob);
        b.store.put_grant(&r).unwrap();
        // An exchange lands after the patcher's (conceptual) read.
        let mut ex = stored(&b.store, &r.id).unwrap();
        ex.exchanged_at = Some(now_unix());
        ex.last_used_at = Some(now_unix());
        ex.secret_hash = Some("rotated-hash".into());
        b.store.put_grant(&ex).unwrap();
        let patch = crate::store::GrantPatch {
            read_only: Some(false),
            expires_at: Some(r.expires_at + 5),
            label: Some(Some("late".into())),
            snapshot: crate::store::GrantSnapshot::default(),
        };
        let now = now_unix();
        let out = b.store.patch_grant_fields(&r.id, &alice, now, &patch).unwrap().expect("patched");
        assert_eq!(out.label.as_deref(), Some("late"), "[{n}]");
        let g = stored(&b.store, &r.id).unwrap();
        assert!(
            !g.read_only && g.expires_at == r.expires_at + 5 && g.label.as_deref() == Some("late"),
            "[{n}] own fields applied"
        );
        assert_eq!(g.secret_hash.as_deref(), Some("rotated-hash"), "[{n}] a PATCH must not undo a secret rotation");
        assert!(g.last_used_at.is_some() && g.exchanged_at.is_some(), "[{n}] exchange fields survive a PATCH");
        // Not the subject's, expired, and absent: None, nothing written.
        assert!(b.store.patch_grant_fields(&r.id, "mallory", now, &patch).unwrap().is_none(), "[{n}] not yours");
        assert!(
            b.store.patch_grant_fields(&r.id, &alice, g.expires_at + 1, &patch).unwrap().is_none(),
            "[{n}] expired"
        );
        b.store.delete_grant(&r.id).unwrap();
        assert!(b.store.patch_grant_fields(&r.id, &alice, now, &patch).unwrap().is_none(), "[{n}] revoked");
        assert!(stored(&b.store, &r.id).is_none(), "[{n}] never resurrected");
    }
}

// =========================================================================
// `restact_bound_by`: the actor's refusal names the grants that bind it
// =========================================================================

/// The host's documented bound on `restact_bound_by` entries.
const BOUND_BY_MAX: usize = 16;

/// An exchanged, live grant of `subject` naming `actor`, expiring at `expires_at`.
fn put_bound(store: &Arc<dyn Store>, subject: &str, actor: &str, id: &str, expires_at: u64) {
    let mut g = rec(subject, actor);
    g.id = id.to_string();
    g.expires_at = expires_at;
    g.exchanged_at = Some(now_unix());
    store.put_grant(&g).expect("put grant");
}

/// An object `tok` owns, so its sub-token mint is refused only for being bound.
async fn own_object(st: &Arc<AppState>, tok: &str) -> String {
    let obj = uniq("ws");
    let r = call(st, "PUT", &format!("/act/{obj}"), Some(tok), Some(json!({"name": "x"}))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text);
    obj
}

/// The three requests the actor refusal answers: grants POST and PATCH, and the sub-token mint.
/// Each is `403` `delegation-bound`, `no-store`, with the same `restact_bound_by`, which is returned.
async fn bound_by(st: &Arc<AppState>, tok: &str, patch_id: &str, obj: &str, n: &str) -> Vec<Value> {
    let mut seen: Option<Value> = None;
    for (method, uri, body) in [
        ("POST", "/act/tokens/grants".to_string(), json!({"actor": uniq("someone")})),
        ("PATCH", format!("/act/tokens/grants/{patch_id}"), json!({"label": "x"})),
        ("POST", "/act/tokens/sub".to_string(), json!({"prefix": obj})),
    ] {
        let r = expect(call(st, method, &uri, Some(tok), Some(body)).await, StatusCode::FORBIDDEN);
        assert_eq!(code(&r), "delegation-bound", "[{n}] {method} {uri}: {}", r.text);
        let list = r.json["restact_bound_by"].clone();
        assert!(list.is_array(), "[{n}] {method} {uri}: restact_bound_by must be an array: {}", r.text);
        if let Some(first) = &seen {
            assert_eq!(&list, first, "[{n}] {method} {uri}: every surface names the same grants");
        }
        seen = Some(list);
    }
    seen.and_then(|v| v.as_array().cloned()).expect("three refusals")
}

fn entry(id: &str, expires_at: u64) -> Value {
    json!({"id": id, "expires_at": expires_at})
}

async fn bound_by_names_the_one_grant_with_exactly_id_and_expiry() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, carol) = (uniq("alice"), uniq("bob"), uniq("carol"));
        let bt = token(&bob);
        let obj = own_object(&st, &bt).await;
        let mine = create(&st, &bt, &carol, json!({})).await["id"].as_str().unwrap().to_string();
        let ag = create(&st, &token(&alice), &bob, json!({"label": "private-label"})).await;
        let ag_id = ag["id"].as_str().unwrap().to_string();
        mark_exchanged(&b.store, &ag_id);

        let list = bound_by(&st, &bt, &mine, &obj, n).await;
        // Equality over the whole object: no subject, actor, label or read_only.
        assert_eq!(list, vec![entry(&ag_id, ag["expires_at"].as_u64().unwrap())], "[{n}]");

        // The subject revokes: the caller is free.
        expect(
            call(&st, "DELETE", &format!("/act/tokens/grants/{ag_id}"), Some(&token(&alice)), None).await,
            StatusCode::NO_CONTENT,
        );
        create(&st, &bt, &carol, json!({})).await;
        let m = call(&st, "POST", "/act/tokens/sub", Some(&bt), Some(json!({"prefix": obj}))).await;
        assert_eq!(m.status, StatusCode::OK, "[{n}] {}", m.text);
    }
}

async fn bound_by_is_ordered_latest_expiry_first_then_id() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let bob = uniq("bob");
        let bt = token(&bob);
        let obj = own_object(&st, &bt).await;
        let tag = uniq("g");
        let now = now_unix();
        // Stored in an order that is neither the expected one nor its reverse.
        for (suffix, ttl) in [("b", 200), ("d", 100), ("a", 100), ("c", 300)] {
            put_bound(&b.store, &uniq("alice"), &bob, &format!("{tag}-{suffix}"), now + 3600 + ttl);
        }
        let list = bound_by(&st, &bt, "no-such-grant", &obj, n).await;
        let want: Vec<Value> = [("c", 300), ("b", 200), ("a", 100), ("d", 100)]
            .iter()
            .map(|(s, ttl)| entry(&format!("{tag}-{s}"), now + 3600 + ttl))
            .collect();
        assert_eq!(list, want, "[{n}]");
    }
}

async fn bound_by_holds_at_most_sixteen_latest_entries() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let bob = uniq("bob");
        let bt = token(&bob);
        let obj = own_object(&st, &bt).await;
        let tag = uniq("g");
        let base = now_unix() + 3600;
        let id = |i: usize| format!("{tag}-{i:02}");
        // Expiry rises with id, against the stores' id order, so a cut made before the sort keeps the
        // wrong ones. 00 and 01 tie at the cut, so the id decides which one stays.
        let expiry = |i: usize| base + 100 * i.max(1) as u64;
        for i in (0..=BOUND_BY_MAX).rev() {
            put_bound(&b.store, &uniq("alice"), &bob, &id(i), expiry(i));
        }
        let list = bound_by(&st, &bt, "no-such-grant", &obj, n).await;
        let want: Vec<Value> = (2..=BOUND_BY_MAX).rev().chain([0]).map(|i| entry(&id(i), expiry(i))).collect();
        assert_eq!(list, want, "[{n}] {} live grants", BOUND_BY_MAX + 1);
    }
}

/// Every store returns grants in id order, so the tie-break needs rows that are not.
fn bound_by_ties_are_broken_by_id_whatever_order_the_rows_come_in() {
    let expires_at = now_unix() + 3600;
    let rows = ["c", "a", "d", "b"].map(|id| {
        let mut g = rec("alice", "bob");
        g.id = id.to_string();
        g.expires_at = expires_at;
        g
    });
    let got = serde_json::to_value(crate::grants::bound_by_entries(rows.to_vec())).expect("serialize");
    let want: Vec<Value> = ["a", "b", "c", "d"].iter().map(|id| entry(id, expires_at)).collect();
    assert_eq!(got, Value::Array(want));
}

#[test]
fn bound_by_order_cases() {
    crate::tests::test_support::run_cases!(bound_by_ties_are_broken_by_id_whatever_order_the_rows_come_in);
}

async fn bound_by_lists_only_the_callers_own_exchanged_live_grants() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, dave) = (uniq("alice"), uniq("bob"), uniq("dave"));
        let bt = token(&bob);
        let obj = own_object(&st, &bt).await;
        let now = now_unix();
        let binding = uniq("g-binding");
        put_bound(&b.store, &alice, &bob, &binding, now + 3600);

        let named = rec(&alice, &bob); // not exchanged
        let mut expired = rec(&alice, &bob);
        expired.created_at = now - 7200;
        expired.expires_at = now - 10;
        expired.exchanged_at = Some(now - 3600);
        let mut prefixed = rec(&alice, &bob);
        prefixed.prefixes = Some(json!(["ws/1"]));
        prefixed.exchanged_at = Some(now);
        let mut as_subject = rec(&bob, &dave); // bob is the subject
        as_subject.exchanged_at = Some(now);
        let mut others = rec(&alice, &dave); // another actor's
        others.exchanged_at = Some(now);
        let mut revoked = rec(&alice, &bob);
        revoked.exchanged_at = Some(now);
        for g in [&named, &expired, &prefixed, &as_subject, &others, &revoked] {
            b.store.put_grant(g).expect("put");
        }
        b.store.delete_grant(&revoked.id).expect("revoke");

        let list = bound_by(&st, &bt, &as_subject.id, &obj, n).await;
        assert_eq!(list, vec![entry(&binding, now + 3600)], "[{n}]");
    }
}

/// A PATCH on a grant the actor does not own answers the same refusal, and never names that grant.
async fn bound_by_on_a_patch_of_anothers_grant_never_names_it() {
    for b in backends() {
        let n = b.name;
        let st = state_on(b.store.clone());
        let (alice, bob, eve, frank) = (uniq("alice"), uniq("bob"), uniq("eve"), uniq("frank"));
        let ag = create(&st, &token(&alice), &bob, json!({})).await;
        let ag_id = ag["id"].as_str().unwrap().to_string();
        mark_exchanged(&b.store, &ag_id);
        let theirs = create(&st, &token(&eve), &frank, json!({})).await["id"].as_str().unwrap().to_string();
        mark_exchanged(&b.store, &theirs);

        let uri = format!("/act/tokens/grants/{theirs}");
        let r = expect(
            call(&st, "PATCH", &uri, Some(&token(&bob)), Some(json!({"read_only": false}))).await,
            StatusCode::FORBIDDEN,
        );
        assert_eq!(code(&r), "delegation-bound", "[{n}] {}", r.text);
        assert_eq!(
            r.json["restact_bound_by"],
            json!([entry(&ag_id, ag["expires_at"].as_u64().unwrap())]),
            "[{n}] {}",
            r.text
        );
        assert!(!r.text.contains(&theirs), "[{n}] another's grant id is on the wire: {}", r.text);
    }
}

/// Each server counts its own grant writes: a caller who used up the rate on one still writes on another.
#[tokio::test(flavor = "multi_thread")]
async fn the_grant_write_rate_is_counted_per_server() {
    let [a, b] = [(); 2].map(|()| state_on(Arc::new(MemStore::new())));
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let id = create(&a, &token(&alice), &bob, json!({})).await["id"].as_str().unwrap().to_string();
    let uri = format!("/act/tokens/grants/{id}");
    let mut last = None;
    for _ in 0..100 {
        let r = call(&a, "PATCH", &uri, Some(&token(&alice)), Some(json!({"read_only": true}))).await;
        let done = r.status != StatusCode::OK;
        last = Some(r);
        if done {
            break;
        }
    }
    let post = call(&a, "POST", "/act/tokens/grants", Some(&token(&alice)), Some(json!({"actor": bob}))).await;
    for r in [last.unwrap(), post] {
        let r = expect(r, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(code(&r), "quota", "{}", r.text);
        assert!(r.headers.contains_key(header::RETRY_AFTER), "a 429 carries Retry-After");
    }
    create(&b, &token(&alice), &bob, json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bound_by_actor_refusal_cases() {
    crate::tests::test_support::run_async_cases!(
        bound_by_names_the_one_grant_with_exactly_id_and_expiry,
        bound_by_is_ordered_latest_expiry_first_then_id,
        bound_by_holds_at_most_sixteen_latest_entries,
        bound_by_lists_only_the_callers_own_exchanged_live_grants,
        bound_by_on_a_patch_of_anothers_grant_never_names_it,
    );
}

#[test]
fn e1_patch_clears_enforced_writes_cases() {
    crate::tests::test_support::run_cases!(
        e1_patch_never_clears_exchanged_at,
        m4_cap_is_enforced_atomically_in_the_store_on_every_backend,
        n3_patch_writes_only_its_own_fields_and_never_resurrects,
    );
}
