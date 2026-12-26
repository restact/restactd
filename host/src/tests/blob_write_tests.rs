//! restact#227: an uploaded verb writes the binary representation of an object with the `object`
//! interface's `set-bytes` / `set-bytes-at` (feature `object-binary-write`). Written before the
//! implementation, from the #227 design test plan (host unit tests 1-5,
//! 7, 8 and the in-process half of 6).
//!
//! Fixture. The verb under test is `examples/obj-probe` (a wasm component importing the real
//! `object` interface), deployed at `{root}/{id}:run` (action), `:frun` (function), `:nogrant`
//! (`object=deny`) and `:owner` (`runs_as=owner`). Its `multi` command runs several lines in one
//! invocation and renders a refused line as `ERR:<code>:<message>`, so one invocation can write,
//! read back, and trap. The store is wrapped twice: a [`FaultStore`] (to park an invocation
//! between a call and its commit) inside a counting wrapper that records every `put_blob` and every
//! attribute write, the `blob_read_tests` pattern. A refusal must reach the store with no
//! `put_blob` at all.
//!
//! A test that already held before the functions existed is marked "already holds - pins it".
//!
//! Storage quota: since restactd#183 (ADR-0152) the cap is the store's residency cap (charged to
//! the row's `$owner`), not an in-memory write meter; a worker enforces it through its own store
//! handle, so there is no fail-closed `unavailable` any more. The JS/Python runners, conformance
//! and the process-isolation black-box run are elsewhere.
//!
//! Run with `cargo test -p restactd blob_write` (needs `scripts/build-examples.sh` for obj-probe).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use crate::tests::BlobUnbounded;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::store::{
    Cursor, DeploymentRecord, GrantPatch, GrantRecord, MemStore, Query, QueryRow, RegistrationRecord, SecretRotation,
    Store,
};
use crate::telemetry::test_capture::CaptureLayer;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, backends_own_db, token, uniq, SECRET};
use crate::wasm_exec::{InvokeError, VerbKind, WasmtimeExecutor};

const PROBE_REL: &str = "../examples/obj-probe/target/wasm32-wasip1/release/obj_probe.wasm";
/// The default `RESTACT_MAX_BLOB_BYTES` (8 MiB). The tests never touch that process-global env.
const CAP: usize = 8 * 1024 * 1024;

const OPEN: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
const PUBLIC_READ: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;
/// Bob may write but not read.
const WRITE_ONLY: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;

fn have_probe() -> Option<Vec<u8>> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(PROBE_REL);
    match std::fs::read(&p) {
        Ok(b) => Some(b),
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "obj_probe.wasm");
            None
        }
    }
}

fn principal(sub: &str) -> Principal {
    Principal {
        subject: Some(sub.to_string()),
        scopes: vec![],
        roles: vec![],
        groups: vec![],
        claims: std::collections::BTreeMap::new(),
        sub_scope: None,
    }
}

// ---------------------------------------------------------------------------------------------
// The counting store
// ---------------------------------------------------------------------------------------------

/// A sha and the closure to run before its first read.
type GetHook = (String, Box<dyn FnOnce() + Send>);

/// Counts `put_blob` calls (and their shas) and attribute writes per path. Everything else
/// delegates.
struct CountingStore {
    inner: Arc<dyn Store>,
    puts: Mutex<Vec<String>>,
    writes: Mutex<HashMap<String, usize>>,
    /// Runs once, just before the first `get_blob` of the named sha (a read racing an overwrite).
    on_get_blob: Mutex<Option<GetHook>>,
    /// Blobs this wrapper reports absent though the store holds them: bytes lost out of band, under a
    /// reference the store committed (Rule C keeps the store itself from ever writing one).
    hidden: Mutex<std::collections::HashSet<String>>,
    /// Set: the next row write first drops every pin of this process on the store, as an expired pin or a
    /// racing reclaim would, so the unreferenced bytes are gone when the commit names them (Rule C).
    reclaim_before_commit: std::sync::atomic::AtomicBool,
    /// `release_blob_pins` calls that reached this wrapper.
    releases: std::sync::atomic::AtomicUsize,
    /// Runs once, just before the next row write: another writer landing between a verb's call and its commit.
    before_row_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl CountingStore {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            puts: Mutex::new(Vec::new()),
            writes: Mutex::new(HashMap::new()),
            on_get_blob: Mutex::new(None),
            hidden: Mutex::new(Default::default()),
            reclaim_before_commit: Default::default(),
            releases: Default::default(),
            before_row_write: Mutex::new(None),
        })
    }
    fn reclaim_before_next_commit(&self) {
        self.reclaim_before_commit.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn before_next_row_write(&self, f: impl FnOnce() + Send + 'static) {
        *self.before_row_write.lock().unwrap() = Some(Box::new(f));
    }
    fn run_row_write_hooks(&self) {
        let hook = self.before_row_write.lock().unwrap().take();
        if let Some(f) = hook {
            f();
        }
        if self.reclaim_before_commit.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.inner.release_blob_pins(crate::store::process_blob_scope(), None).expect("drop the pins");
        }
    }
    fn before_get_blob(&self, sha: &str, f: impl FnOnce() + Send + 'static) {
        *self.on_get_blob.lock().unwrap() = Some((sha.to_string(), Box::new(f)));
    }
    fn hide_blob(&self, sha: &str) {
        self.hidden.lock().unwrap().insert(sha.to_string());
    }
    fn pin_releases(&self) -> usize {
        self.releases.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn blob_puts(&self) -> usize {
        self.puts.lock().unwrap().len()
    }
    fn attr_writes(&self, path: &str) -> usize {
        self.writes.lock().unwrap().get(path).copied().unwrap_or(0)
    }
    fn bump(&self, p: &str) {
        *self.writes.lock().unwrap().entry(p.to_string()).or_insert(0) += 1;
    }
}

impl Store for CountingStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> io::Result<()> {
        self.puts.lock().unwrap().push(a.to_string());
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> io::Result<()> {
        self.puts.lock().unwrap().push(a.to_string());
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> io::Result<crate::store::Reclaimed> {
        self.releases.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.release_blob_pins(scope, tree)
    }
    fn discard_writer_temp(&self, pid: u32) -> io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn recount_blob_refs(&self) -> io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> io::Result<crate::store::BlobRead> {
        let hook = {
            let mut g = self.on_get_blob.lock().unwrap();
            if g.as_ref().is_some_and(|(s, _)| s == a) {
                g.take()
            } else {
                None
            }
        };
        if let Some((_, f)) = hook {
            f();
        }
        if self.hidden.lock().unwrap().contains(a) {
            return Ok(crate::store::BlobRead::Missing);
        }
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &DeploymentRecord) -> io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> io::Result<Vec<DeploymentRecord>> {
        self.inner.deployments()
    }
    fn deployment(&self, route: &str) -> io::Result<Option<DeploymentRecord>> {
        self.inner.deployment(route)
    }
    fn delete_deployment(&self, r: &str) -> io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> io::Result<crate::store::Attrs> {
        self.inner.get_attrs(p)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.run_row_write_hooks();
        self.bump(p);
        self.inner.put_attrs(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> io::Result<()> {
        self.run_row_write_hooks();
        for (p, _) in w {
            self.bump(p);
        }
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> io::Result<()> {
        self.run_row_write_hooks();
        for (p, _) in w {
            self.bump(p);
        }
        self.inner.put_delete_batch(w, d)
    }
    fn delete_attrs(&self, p: &str) -> io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> io::Result<()> {
        self.bump(p);
        self.inner.put_attrs_owner_move(p, a)
    }
    fn recount_owner_objects(&self) -> io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> io::Result<Vec<String>> {
        self.inner.list_objects()
    }
    fn object_children(
        &self,
        parent: &str,
        after: Option<&str>,
        limit: usize,
    ) -> std::io::Result<(Vec<String>, Option<String>)> {
        self.inner.object_children(parent, after, limit)
    }
    fn probe_foreign_descendant(
        &self,
        prefix: &str,
        owner: Option<&str>,
        bound: usize,
    ) -> io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn ordered_query_scans_prefix(&self) -> bool {
        self.inner.ordered_query_scans_prefix()
    }
    fn query(&self, q: &Query) -> io::Result<(Vec<QueryRow>, Option<Cursor>)> {
        self.inner.query(q)
    }
    fn put_registration(&self, r: &RegistrationRecord) -> io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(&self, r: &GrantRecord, now: u64, prune: usize, cap: usize) -> io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(&self, id: &str, now: u64, r: Option<&SecretRotation>) -> io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(&self, id: &str, subject: &str, now: u64, p: &GrantPatch) -> io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> io::Result<Vec<GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_page_token_key()
    }
    fn load_identity_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
        self.inner.load_identity_key()
    }
    fn put_identity_key(&self, key: &[u8; 32], replace: bool) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.put_identity_key(key, replace)
    }
    fn identity_key_id(&self) -> std::io::Result<Option<[u8; 32]>> {
        self.inner.identity_key_id()
    }
    fn put_identity_key_id(&self, id: &[u8; 32]) -> std::io::Result<()> {
        self.inner.put_identity_key_id(id)
    }
    fn identity_mode(&self) -> std::io::Result<Option<crate::identity::IdentityMode>> {
        self.inner.identity_mode()
    }
    fn put_identity_mode(&self, mode: crate::identity::IdentityMode) -> std::io::Result<()> {
        self.inner.put_identity_mode(mode)
    }
    fn checkpoint(&self, dest: &std::path::Path) -> io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

// ---------------------------------------------------------------------------------------------
// The fixture
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct Opts {
    atomic: bool,
    governed: bool,
    /// ADR-0094 connector prefix `ws/{ws}/connectors`.
    connector: bool,
    /// ADR-0087 secrets mount pattern `ws/{ws}/secrets/{name}`.
    secrets_mount: bool,
    /// Policy inheritance + the ancestor-creation guard.
    ancestry: bool,
    /// `alice` is the host operator (a root-scope verb deploys only for the operator).
    operator: bool,
    /// Replace the fixture's `alice`/`bob` token subjects (a shared PostgreSQL database keeps every owner's tally across tests).
    subjects: Option<(&'static str, &'static str)>,
}

struct Resp {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct Fx {
    st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    fault: Arc<FaultStore>,
    store: Arc<CountingStore>,
    root: String,
    alice: String,
    bob: String,
}

impl Fx {
    async fn new(wasm: &[u8], store: Arc<dyn Store>, o: Opts) -> Fx {
        let fault = FaultStore::new(store);
        let counting = CountingStore::new(fault.clone());
        let dynstore: Arc<dyn Store> = counting.clone();
        let mut exec = WasmtimeExecutor::new(dynstore.clone()).expect("executor");
        exec.set_atomic_invocation(o.atomic);
        exec.set_governed_creation(o.governed);
        if o.connector {
            exec.set_egress_connector_prefix(Some("ws/{ws}/connectors".to_string()));
        }
        if o.secrets_mount {
            exec.set_secrets_mount_pattern(Some("ws/{ws}/secrets/{name}".to_string()));
        }
        if o.ancestry {
            exec.set_policy_inheritance(true);
            exec.set_ancestry_guard(crate::ancestry_guard::AncestryGuard::Objects);
        }
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = dynstore;
        if o.operator {
            st.reset_policy = Some(crate::policy::parse_subjects(&["sub:alice".to_string()]));
        }
        if o.ancestry {
            st.policy_inheritance = true;
            st.ancestry_guard = true;
        }
        let st = Arc::new(st);
        let tag: String = uniq("bw").chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase();
        let fx = Fx {
            st,
            exec,
            fault,
            store: counting,
            root: format!("bw{tag}"),
            alice: token(o.subjects.map_or("alice", |s| s.0)),
            bob: token(o.subjects.map_or("bob", |s| s.1)),
        };
        fx.deploy(wasm, "run", "action", "&object=allow").await;
        fx.deploy(wasm, "frun", "function", "&object=allow").await;
        fx.deploy(wasm, "nogrant", "action", "&object=deny").await;
        fx.deploy(wasm, "owner", "action", "&object=allow&runs_as=owner").await;
        fx.must_put_json(&fx.alice, &fx.gate(), &format!(r#"{{"x":"1","$policy":{PUBLIC_READ}}}"#)).await;
        fx
    }

    async fn deploy(&self, wasm: &[u8], verb: &str, kind: &str, extra: &str) {
        let q = format!("verb={}/{{id}}:{verb}&kind={kind}&exec=public&wall_ms=30000{extra}", self.root);
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{q}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(wasm.to_vec()))
            .unwrap();
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            status,
            StatusCode::CREATED,
            "deploy obj-probe as {verb}: rebuild it with scripts/build-examples.sh ({})",
            String::from_utf8_lossy(&body)
        );
    }

    /// Deploy the probe as an UNBOUND (service-root) action `:{verb}`.
    async fn deploy_unbound(&self, wasm: &[u8], verb: &str) {
        let q = format!("verb=:{verb}&kind=action&exec=public&wall_ms=30000&object=allow");
        let req = Request::builder()
            .method("POST")
            .uri(format!("/act/modules?{q}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.alice))
            .header(header::CONTENT_TYPE, "application/wasm")
            .body(Body::from(wasm.to_vec()))
            .unwrap();
        let resp = crate::grants::test_router(&self.st).oneshot(req).await.expect("response");
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::CREATED, "deploy unbound {verb}: {}", String::from_utf8_lossy(&body));
    }

    fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }
    fn gate(&self) -> String {
        format!("{}g", self.root)
    }

    async fn http(&self, method: &str, path: &str, who: Option<&str>, ctype: Option<&str>, body: Vec<u8>) -> Resp {
        let mut b = Request::builder().method(method).uri(format!("/act/{path}"));
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if let Some(c) = ctype {
            b = b.header(header::CONTENT_TYPE, c);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body)).expect("request"))
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
        Resp { status, headers, body }
    }
    async fn put_json(&self, who: &str, path: &str, body: &str) -> Resp {
        self.http("PUT", path, Some(who), Some("application/json"), body.as_bytes().to_vec()).await
    }
    async fn must_put_json(&self, who: &str, path: &str, body: &str) {
        let r = self.put_json(who, path, body).await;
        assert!(
            matches!(r.status, StatusCode::CREATED | StatusCode::NO_CONTENT),
            "setup PUT {path}: {} {}",
            r.status,
            String::from_utf8_lossy(&r.body)
        );
    }
    /// A binary PUT, the data plane's side of every comparison.
    async fn put_bin(&self, who: &str, path: &str, ct: &str, bytes: &[u8]) -> Resp {
        self.http("PUT", path, Some(who), Some(ct), bytes.to_vec()).await
    }
    /// GET as `alice` or `bob` (by name; their tokens are the fixture's).
    async fn get(&self, who: &str, path: &str) -> Resp {
        let tok = if who == "alice" { self.alice.clone() } else { self.bob.clone() };
        self.http("GET", path, Some(&tok), None, Vec::new()).await
    }
    /// An object alice owns with this policy and these JSON members.
    async fn seed(&self, path: &str, members: Value, policy: &str) {
        let mut m = members;
        m["$policy"] = serde_json::from_str(policy).unwrap();
        self.must_put_json(&self.alice, path, &m.to_string()).await;
    }
    fn attrs(&self, path: &str) -> crate::store::Attrs {
        self.st.store.get_attrs(path).unwrap_or_default()
    }
    fn blob_present(&self, sha: &str) -> bool {
        self.st.store.blob_unbounded(sha).expect("get_blob").is_some()
    }
    fn blob_ref(&self, path: &str) -> Option<(String, String, Value)> {
        let a = self.attrs(path);
        let sha = a.get("$blob")?.as_str()?.to_string();
        let ct = a.get("$blob-type")?.as_str()?.to_string();
        Some((sha, ct, a.get("$blob-size")?.clone()))
    }

    fn try_run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Result<Vec<String>, InvokeError> {
        let kind = if verb == "frun" { VerbKind::Function } else { VerbKind::Action };
        let payload = format!("multi\n{ops}").into_bytes();
        let out = self.exec.invoke(&format!("{path}:{verb}"), Some(kind), &principal(who), payload)?;
        Ok(String::from_utf8_lossy(&out).lines().map(String::from).collect())
    }
    /// Run `ops` (one probe command per line); the invocation itself must succeed.
    fn run(&self, who: &str, verb: &str, path: &str, ops: &str) -> Vec<String> {
        self.try_run(who, verb, path, ops).unwrap_or_else(|e| panic!("invoke {path}:{verb} failed: {e:?}\nops:\n{ops}"))
    }
}

/// The code of an `ERR:<code>:<message>` line (empty for any other line).
fn code(line: &str) -> &str {
    line.strip_prefix("ERR:").and_then(|r| r.split(':').next()).unwrap_or("")
}

/// The data plane's HTTP status as the verb error code that means the same thing.
fn code_of_status(s: StatusCode) -> &'static str {
    match s.as_u16() {
        200..=299 => "ok",
        400 | 422 => "invalid-input",
        403 => "forbidden",
        404 => "not-found",
        409 => "ancestor-claim",
        413 => "object-too-large",
        429 => "quota",
        _ => "other",
    }
}

fn line_code(line: &str) -> String {
    if line == "ok" {
        "ok".to_string()
    } else {
        code(line).to_string()
    }
}

fn sha256(b: &[u8]) -> String {
    crate::store::sha256_hex(b)
}

// ---------------------------------------------------------------------------------------------
// 1. Refusals reach the store with no put_blob
// ---------------------------------------------------------------------------------------------

/// Every refusal answers its documented code and never reaches `put_blob`.
async fn sb1_refusals_carry_their_code_and_never_reach_put_blob() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts { secrets_mount: true, operator: true, ..Opts::default() }).await;
        let (home, other) = (fx.p("h1"), fx.p("h1-other"));
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        fx.seed(&other, json!({"a":"1"}), OPEN).await;
        let before_attrs = (fx.attrs(&home), fx.attrs(&other));
        // (label, verb, ops, expected code)
        let cases: Vec<(String, &str, String, &str)> = vec![
            ("no object grant, bound".into(), "nogrant", "setbytes text/plain x".into(), "forbidden"),
            ("no object grant, at".into(), "nogrant", format!("setbytesat {other} text/plain x"), "forbidden"),
            ("function, bound".into(), "frun", "setbytes text/plain x".into(), "forbidden-side-effect"),
            ("function, at".into(), "frun", format!("setbytesat {other} text/plain x"), "forbidden-side-effect"),
            ("nul in the path".into(), "run", "setbytesat a%00b text/plain x".into(), "invalid-input"),
            ("secrets mount path".into(), "run", "setbytesat ws/w1/secrets/k image/png x".into(), "invalid-input"),
            ("control character in the type".into(), "run", "setbytes text/plain%01x x".into(), "invalid-input"),
            ("tab in the type".into(), "run", "setbytes text/plain%09x x".into(), "invalid-input"),
            ("comma list".into(), "run", "setbytes text/plain,text/html x".into(), "invalid-input"),
            ("no slash".into(), "run", "setbytes plain x".into(), "invalid-input"),
            ("non-ASCII parameter".into(), "run", "setbytes image/png;x=%C3%A9 x".into(), "invalid-input"),
            (
                "non-ASCII parameter at".into(),
                "run",
                format!("setbytesat {other} image/png;x=%C3%A9 x"),
                "invalid-input",
            ),
            ("json".into(), "run", "setbytes application/json x".into(), "invalid-input"),
            (
                "json with a parameter".into(),
                "run",
                "setbytes application/json;charset=utf-8 x".into(),
                "invalid-input",
            ),
            ("json, any case".into(), "run", "setbytes Application/JSON x".into(), "invalid-input"),
            ("+json".into(), "run", "setbytes application/vnd.api+json x".into(), "invalid-input"),
            ("+json at".into(), "run", format!("setbytesat {other} application/ld+json x"), "invalid-input"),
            ("one byte over the cap".into(), "run", format!("setbytesn text/plain {}", CAP + 1), "object-too-large"),
        ];
        for (label, verb, ops, want) in cases {
            let puts = fx.store.blob_puts();
            let out = fx.run("bob", verb, &home, &ops);
            assert_eq!(out.len(), 1, "[{n}] {label}: {out:?}");
            assert_eq!(code(&out[0]), want, "[{n}] {label}: {out:?}");
            assert_eq!(fx.store.blob_puts(), puts, "[{n}] {label}: a refusal must not reach put_blob");
        }
        assert_eq!((fx.attrs(&home), fx.attrs(&other)), before_attrs, "[{n}] nothing was written");
        // An unbound (service-root) verb has no bound object: `set-bytes` is `forbidden`, as `set` is.
        fx.deploy_unbound(&wasm, "unb").await;
        let puts = fx.store.blob_puts();
        let out = fx.run("bob", "unb", "", "setbytes text/plain x");
        assert_eq!(out.len(), 1, "[{n}] unbound: {out:?}");
        assert_eq!(code(&out[0]), "forbidden", "[{n}] an unbound verb's set-bytes: {out:?}");
        assert_eq!(fx.store.blob_puts(), puts, "[{n}] the unbound refusal did not reach put_blob");
        // The `@` namespace: refused exactly as `set-at` refuses it (the code is the funnel's).
        let puts = fx.store.blob_puts();
        let out = fx.run("bob", "run", &home, "setatj @shared/x k 1\nsetbytesat @shared/x text/plain x");
        assert_ne!(out[0], "ok", "[{n}] control: set-at refuses the @ namespace: {out:?}");
        assert_eq!(
            out[1],
            out[0].replace("set-at", "set-bytes-at"),
            "[{n}] set-bytes-at answers as set-at does: {out:?}"
        );
        assert_eq!(fx.store.blob_puts(), puts, "[{n}] the @ refusal did not reach put_blob");
    }
}

/// Exactly the cap succeeds and is stored byte-identical; control for the refusal above.
async fn sb1_exactly_the_cap_is_stored() {
    let Some(wasm) = have_probe() else { return };
    let b = backends().into_iter().next().unwrap();
    let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
    let home = fx.p("cap");
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    let puts = fx.store.blob_puts();
    let out = fx.run("bob", "run", &home, &format!("setbytesn application/octet-stream {CAP}"));
    assert_eq!(out, ["ok"], "a write of exactly the cap is stored");
    assert_eq!(fx.store.blob_puts(), puts + 1, "the write reached put_blob once");
    let want: Vec<u8> = vec![0xAB; CAP];
    let r = fx.get("alice", &home).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body == want, "the GET serves exactly the bytes the verb wrote ({} bytes)", r.body.len());
}

/// The residency storage quota (ADR-0152, the store's cap) refuses before the write (`quota`, no
/// put_blob), and the bytes a refused write would have added are never charged.
async fn sb1_the_storage_quota_refuses_before_put_blob() {
    let Some(wasm) = have_probe() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::with_caps(None, Some(100)));
    let fx = Fx::new(&wasm, store, Opts::default()).await;
    let (home, other) = (fx.p("q1"), fx.p("q1-other"));
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    fx.seed(&other, json!({"a":"1"}), OPEN).await;
    let sixty = "a".repeat(60);
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {sixty}"));
    assert_eq!(out, ["ok"], "control: the first 60 bytes fit under the 100-byte cap");
    let puts = fx.store.blob_puts();
    let out = fx.run(
        "bob",
        "run",
        &home,
        &format!("setbytes text/plain {}\nsetbytesat {other} text/plain {}", "b".repeat(101), "c".repeat(41)),
    );
    assert_eq!(code(&out[0]), "quota", "bound: {out:?}");
    assert_eq!(code(&out[1]), "quota", "at: {out:?}");
    assert_eq!(fx.store.blob_puts(), puts, "a quota refusal must not reach put_blob");
    assert!(fx.blob_ref(&other).is_none(), "nothing was written to the other object");
    assert_eq!(
        fx.st.store.owner_stored_bytes("alice").unwrap(),
        60,
        "residency: the 60 held bytes are the row owner's, refused writes add nothing"
    );
    // Residency, not a lifetime meter: rewriting the same object never trips, however often.
    for i in 0..5u8 {
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!("setbytes text/plain {}", char::from(b'a' + i).to_string().repeat(60)),
        );
        assert_eq!(out, ["ok"], "overwrite {i} of a 60-byte object under a 100-byte cap");
    }
}

/// ADR-0152 D2: an owner over its cap (here by a reown) can always shrink or rewrite at the same
/// size through a verb; only growth is refused.
async fn sb1_an_owner_over_the_cap_may_shrink_and_rewrite_at_the_same_size() {
    let Some(wasm) = have_probe() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::with_caps(None, Some(100)));
    let fx = Fx::new(&wasm, store, Opts::default()).await;
    let (home, moved) = (fx.p("ov-home"), fx.p("ov-moved"));
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "a".repeat(60)));
    assert_eq!(out, ["ok"], "control: alice's row holds 60 bytes");
    assert_eq!(
        fx.put_bin(&fx.bob, &moved, "text/plain", &[b'm'; 80]).await.status,
        StatusCode::CREATED,
        "control: bob's own 80 bytes"
    );
    let mut a = fx.attrs(&moved);
    a.insert("$owner".to_string(), "alice".into());
    a.insert("$policy".to_string(), fx.attrs(&home)["$policy"].clone());
    fx.st.store.put_attrs_owner_move(&moved, &a).expect("a reown ignores the cap");
    assert_eq!(fx.st.store.owner_stored_bytes("alice").unwrap(), 140, "alice is over her cap by the reown");
    // Separate invocations: within one, the second rewrite of a staged path is a rise (ADR-0152 D3).
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "b".repeat(50)));
    assert_eq!(out, ["ok"], "bound: a shrink is admitted over the cap: {out:?}");
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "c".repeat(50)));
    assert_eq!(out, ["ok"], "bound: a same-size rewrite is admitted over the cap: {out:?}");
    let out = fx.run(
        "bob",
        "run",
        &home,
        &format!("setbytesat {moved} text/plain {}\nsetbytesat {moved} text/plain {}", "d".repeat(50), "e".repeat(50)),
    );
    assert_eq!(out, ["ok", "ok"], "at: a shrink and then a same-size rewrite are admitted over the cap: {out:?}");
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "f".repeat(51)));
    assert_eq!(code(&out[0]), "quota", "growth over the cap is still refused: {out:?}");
}

#[test]
fn sb1_refusals_carry_stored_storage_owner_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb1_refusals_carry_their_code_and_never_reach_put_blob,
        sb1_exactly_the_cap_is_stored,
        sb1_the_storage_quota_refuses_before_put_blob,
        sb1_an_owner_over_the_cap_may_shrink_and_rewrite_at_the_same_size,
    );
}

// ---------------------------------------------------------------------------------------------
// 2. What is stored
// ---------------------------------------------------------------------------------------------

/// The reference a verb writes is the one a binary PUT of the same bytes writes; the empty type
/// is `application/octet-stream`; `$owner` is stamped on a create only; JSON properties survive.
async fn sb2_the_stored_reference_equals_a_binary_puts() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let (reference, existing, created, empty) = (fx.p("ref"), fx.p("existing"), fx.p("created"), fx.p("empty"));
        let text = format!("set-bytes-{}", uniq("t"));
        // Control: the data plane's binary PUT of the same bytes.
        assert_eq!(
            fx.put_bin(&fx.alice, &reference, "image/png", text.as_bytes()).await.status,
            StatusCode::CREATED,
            "[{n}] control PUT"
        );
        let (psha, pct_, psize) = fx.blob_ref(&reference).expect("[control] a binary PUT stores a reference");
        assert_eq!(psha, sha256(text.as_bytes()), "[{n}] control: the reference is the content hash");

        fx.seed(&existing, json!({"a":"1"}), OPEN).await;
        let owner_before = fx.attrs(&existing).get("$owner").cloned();
        let out = fx.run(
            "bob",
            "run",
            &existing,
            &format!("setbytes image/png {text}\nsetbytesat {created} image/png {text}\nsetbytesat {empty} - {text}"),
        );
        assert_eq!(out, ["ok", "ok", "ok"], "[{n}] {out:?}");
        for path in [&existing, &created] {
            let (sha, ct, size) = fx.blob_ref(path).unwrap_or_else(|| panic!("[{n}] {path}: no $blob stored"));
            assert_eq!(
                (sha, ct, size),
                (psha.clone(), pct_.clone(), psize.clone()),
                "[{n}] {path}: the reference equals a binary PUT's"
            );
            // Each is read by its owner: bob owns what his call created.
            let reader = if path == &created { "bob" } else { "alice" };
            let r = fx.get(reader, path).await;
            assert_eq!(r.status, StatusCode::OK, "[{n}]");
            assert_eq!(r.body, text.as_bytes(), "[{n}] {path}: the GET serves the bytes");
            assert_eq!(
                r.headers.get(header::CONTENT_TYPE).map(|v| v.to_str().unwrap()),
                Some("image/png"),
                "[{n}] {path}"
            );
            // ADR-0148 (restactd#252): a tag is keyed and bound to its path, so it is no longer the
            // content hash and cannot be compared across paths. At ONE path, a verb write and a
            // binary PUT of the same bytes and type (same owner, same policy) leave one tag.
            let verb_tag = r.headers.get(header::ETAG).cloned().unwrap_or_else(|| panic!("[{n}] {path}: no ETag"));
            assert_eq!(
                fx.put_bin(&fx.bob, path, "image/png", text.as_bytes()).await.status.as_u16() / 100,
                2,
                "[{n}] {path}: control PUT"
            );
            let reader = if path == &created { "bob" } else { "alice" };
            assert_eq!(
                fx.get(reader, path).await.headers.get(header::ETAG),
                Some(&verb_tag),
                "[{n}] {path}: the verb's write and a PUT of the same bytes and type leave one tag"
            );
        }
        assert_eq!(
            fx.blob_ref(&empty).expect("empty-type write").1,
            "application/octet-stream",
            "[{n}] the empty type is stored as octet-stream"
        );
        // JSON properties survive; ownership is recorded on create only.
        assert_eq!(fx.attrs(&existing).get("a"), Some(&json!("1")), "[{n}] the JSON property survives");
        assert_eq!(
            fx.attrs(&existing).get("$owner"),
            owner_before.as_ref(),
            "[{n}] the owner of an existing object is unchanged"
        );
        assert_eq!(fx.attrs(&created).get("$owner"), Some(&json!("bob")), "[{n}] a create stamps the writer as owner");
        // Provenance is stamped on a create.
        let prov = fx.get("bob", &format!("{created}?meta=provenance")).await;
        assert_eq!(prov.status, StatusCode::OK, "[{n}]");
        let prov: Value = serde_json::from_slice(&prov.body).expect("provenance json");
        assert!(!prov["updated"].is_null(), "[{n}] provenance is stamped: {prov}");
        let control_prov: Value =
            serde_json::from_slice(&fx.get("alice", &format!("{reference}?meta=provenance")).await.body).expect("json");
        assert!(!control_prov["updated"].is_null(), "[{n}] control: a binary PUT stamps provenance");
    }
}

// ---------------------------------------------------------------------------------------------
// 3. Authorization: the same table through the data plane and through the verb
// ---------------------------------------------------------------------------------------------

/// Each row is run as a binary PUT by the caller and as `set-bytes-at` by the caller; the verb's
/// code must be the PUT's status, a refused row writes nothing, and a refused row never reaches
/// `put_blob`.
async fn sb3_the_verb_decides_as_a_binary_put_by_the_caller_does() {
    let Some(wasm) = have_probe() else { return };
    // (label, policy of the target or None for a free path, caller)
    let rows: [(&str, Option<&str>, &str); 7] = [
        ("owner writes", Some(OPEN), "alice"),
        ("a listed writer", Some(OPEN), "bob"),
        ("a reader without write", Some(PUBLIC_READ), "bob"),
        ("a non-reader without write", Some(OWNER_ONLY), "bob"),
        ("a writer who cannot read", Some(WRITE_ONLY), "bob"),
        ("a free path", None, "bob"),
        ("a free path, owner", None, "alice"),
    ];
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let home = fx.p("m-home");
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        // The data plane's side of the table first, on its own objects. This half holds today, so it
        // proves the fixture rows mean what their labels say before the verb is compared with them.
        let mut put_codes = Vec::new();
        for (i, (_, policy, who)) in rows.iter().enumerate() {
            let target = fx.p(&format!("m{i}-put"));
            if let Some(pol) = policy {
                fx.seed(&target, json!({"k":"v"}), pol).await;
            }
            let tok = if *who == "alice" { fx.alice.clone() } else { fx.bob.clone() };
            put_codes.push(code_of_status(fx.put_bin(&tok, &target, "image/png", b"matrix").await.status));
        }
        assert_eq!(
            put_codes[..3],
            ["ok", "ok", "forbidden"],
            "[{n}] control: the data plane's first rows: {put_codes:?}"
        );
        assert_eq!(put_codes[4..], ["ok", "ok", "ok"], "[{n}] control: and its last rows: {put_codes:?}");
        assert!(put_codes[3] != "ok", "[{n}] control: the data plane refuses a non-reader: {put_codes:?}");
        let mut refusals = 0;
        for (i, (label, policy, who)) in rows.iter().enumerate() {
            let via_verb = fx.p(&format!("m{i}-verb"));
            if let Some(pol) = policy {
                fx.seed(&via_verb, json!({"k":"v"}), pol).await;
            }
            let want = put_codes[i];
            let before = fx.attrs(&via_verb);
            let puts = fx.store.blob_puts();
            let out = fx.run(who, "run", &home, &format!("setbytesat {via_verb} image/png matrix"));
            assert_eq!(line_code(&out[0]), want, "[{n}] {label}: the verb answers as the PUT does: {out:?}");
            if want == "ok" {
                assert!(fx.blob_ref(&via_verb).is_some(), "[{n}] {label}: an allowed write is stored");
            } else {
                refusals += 1;
                assert_eq!(fx.attrs(&via_verb), before, "[{n}] {label}: a refusal writes nothing");
                assert_eq!(fx.store.blob_puts(), puts, "[{n}] {label}: a refusal does not reach put_blob");
                assert!(fx.blob_ref(&via_verb).is_none(), "[{n}] {label}");
            }
        }
        assert!(refusals >= 2, "[{n}] the table must contain refusals (else the comparison is vacuous)");
        // The refusal of a non-reader is the free-path answer: the same as the answer at a path with
        // nothing stored, whatever the object holds (no existence oracle).
        let hidden = fx.p("m-hidden");
        fx.seed(&hidden, json!({"k":"v"}), OWNER_ONLY).await;
        let out = fx.run("bob", "run", &home, &format!("setbytesat {hidden} image/png x"));
        // A free path bob may create answers a non-reader's write with `not-found`, as the data plane's
        // non-reader row does (http-api: "the creation rules' 403 or 404 where they refuse it, else 404").
        assert_eq!(line_code(&out[0]), put_codes[3], "[{n}] {out:?}");
    }
}

/// The authorization matrix over both consistency levels and both entry points: `set-bytes` of the
/// verb's own bound object (the target's `:run` verb) and `set-bytes-at` from a home verb. Each row
/// answers as the caller's binary PUT does; a refusal changes no attrs, makes no `put_blob` call
/// and leaves no reference; an allowed write is stored. Guards the bound gate in
/// `stage_bound_blob` and the foreign policy gate in `buffer_foreign_blob`.
async fn sb3_the_matrix_holds_at_both_levels_for_the_bound_and_the_at_entry() {
    let Some(wasm) = have_probe() else { return };
    let rows: [(&str, Option<&str>, &str); 7] = [
        ("owner writes", Some(OPEN), "alice"),
        ("a listed writer", Some(OPEN), "bob"),
        ("a reader without write", Some(PUBLIC_READ), "bob"),
        ("a non-reader without write", Some(OWNER_ONLY), "bob"),
        ("a writer who cannot read", Some(WRITE_ONLY), "bob"),
        ("a free path", None, "bob"),
        ("a free path, owner", None, "alice"),
    ];
    for atomic in [false, true] {
        for b in backends() {
            let n0 = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let home = fx.p("x-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            // Control: the data plane's side of the table.
            let mut put_codes = Vec::new();
            for (i, (_, policy, who)) in rows.iter().enumerate() {
                let target = fx.p(&format!("x{i}-put"));
                if let Some(pol) = policy {
                    fx.seed(&target, json!({"k":"v"}), pol).await;
                }
                let tok = if *who == "alice" { fx.alice.clone() } else { fx.bob.clone() };
                put_codes.push(code_of_status(fx.put_bin(&tok, &target, "image/png", b"matrix").await.status));
            }
            assert_eq!(put_codes[..3], ["ok", "ok", "forbidden"], "[{n0}] control: {put_codes:?}");
            assert!(put_codes[3] != "ok", "[{n0}] control: the data plane refuses a non-reader: {put_codes:?}");
            assert_eq!(put_codes[4..], ["ok", "ok", "ok"], "[{n0}] control: {put_codes:?}");
            for bound in [true, false] {
                let mut refusals = 0;
                for (i, (label, policy, who)) in rows.iter().enumerate() {
                    let entry = if bound { "bound" } else { "at" };
                    let n = format!("{n0} {entry}");
                    let target = fx.p(&format!("x{i}-{entry}"));
                    if let Some(pol) = policy {
                        fx.seed(&target, json!({"k":"v"}), pol).await;
                    }
                    let want = put_codes[i];
                    let before = fx.attrs(&target);
                    let puts = fx.store.blob_puts();
                    let out = if bound {
                        fx.run(who, "run", &target, "setbytes image/png matrix")
                    } else {
                        fx.run(who, "run", &home, &format!("setbytesat {target} image/png matrix"))
                    };
                    assert_eq!(out.len(), 1, "[{n}] {label}: one answer per command: {out:?}");
                    assert_eq!(line_code(&out[0]), want, "[{n}] {label}: the verb answers as the PUT does: {out:?}");
                    if want == "ok" {
                        assert!(fx.blob_ref(&target).is_some(), "[{n}] {label}: an allowed write is stored");
                    } else {
                        refusals += 1;
                        assert_eq!(fx.attrs(&target), before, "[{n}] {label}: a refusal writes nothing");
                        assert_eq!(fx.store.blob_puts(), puts, "[{n}] {label}: a refusal does not reach put_blob");
                        assert!(fx.blob_ref(&target).is_none(), "[{n}] {label}: no reference");
                    }
                }
                assert!(refusals >= 2, "[{n0}] bound={bound}: the table must contain refusals");
            }
        }
    }
}

/// A process-isolation worker (its store opened `open_for_worker` with the cap handed over)
/// enforces the residency cap itself: `set-bytes` and `set-bytes-at` answer `quota` past the cap and
/// never `unavailable` (the #227 fail-closed 503 is gone), and a write under the cap is stored.
async fn sb1_a_worker_under_a_storage_cap_enforces_it_with_no_503() {
    let Some(wasm) = have_probe() else { return };
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn Store> = Arc::new(crate::store::FsStore::open_for_worker(dir.path(), None, Some(100)).unwrap());
    let fx = Fx::new(&wasm, store, Opts::default()).await;
    let (home, other) = (fx.p("w-home"), fx.p("w-other"));
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    fx.seed(&other, json!({"a":"1"}), OPEN).await;
    let out = fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "a".repeat(60)));
    assert_eq!(out, ["ok"], "under the cap a worker's write is stored, not refused as unavailable");
    let puts = fx.store.blob_puts();
    let out = fx.run(
        "bob",
        "run",
        &home,
        &format!("setbytes text/plain {}\nsetbytesat {other} text/plain {}", "b".repeat(101), "c".repeat(41)),
    );
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(out.iter().all(|l| code(l) == "quota"), "both entries are refused with quota, not unavailable: {out:?}");
    assert_eq!(fx.store.blob_puts(), puts, "a refusal does not reach put_blob");
    assert!(fx.blob_ref(&other).is_none(), "nothing was written to the other object");
}

#[test]
fn sb2_the_stored_verb_matrix_worker_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb2_the_stored_reference_equals_a_binary_puts,
        sb3_the_verb_decides_as_a_binary_put_by_the_caller_does,
        sb3_the_matrix_holds_at_both_levels_for_the_bound_and_the_at_entry,
        sb1_a_worker_under_a_storage_cap_enforces_it_with_no_503,
    );
}

/// Governed creation: an ownerless legacy object, and a free path under no governing anchor, are
/// refused exactly as the binary PUT refuses them, at the call.
async fn sb3_the_governed_creation_gate_applies() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        let b = backends().into_iter().next().unwrap();
        let n = format!("{} atomic={atomic}", b.name);
        let fx = Fx::new(&wasm, b.store.clone(), Opts { governed: true, atomic, ..Opts::default() }).await;
        let (home, legacy, free) = (fx.p("g-home"), fx.p("g-legacy"), fx.p("g-free"));
        fx.seed(&home, json!({"k":"0"}), OPEN).await;
        let mut m = crate::store::Attrs::new();
        m.insert("a".to_string(), "1".into());
        fx.st.store.put_attrs(&legacy, &m).expect("ownerless seed");
        let want_legacy = code_of_status(fx.put_bin(&fx.bob, &legacy, "image/png", b"g").await.status);
        let want_free = code_of_status(fx.put_bin(&fx.bob, &free, "image/png", b"g").await.status);
        assert_eq!((want_legacy, want_free), ("forbidden", "forbidden"), "[{n}] control: the data plane refuses both");
        let puts = fx.store.blob_puts();
        let out =
            fx.run("bob", "run", &home, &format!("setbytesat {legacy} image/png g\nsetbytesat {free} image/png g"));
        assert_eq!(line_code(&out[0]), want_legacy, "[{n}] legacy: {out:?}");
        assert_eq!(line_code(&out[1]), want_free, "[{n}] free: {out:?}");
        assert_eq!(fx.store.blob_puts(), puts, "[{n}] a gate refusal does not reach put_blob");
        assert_eq!(fx.st.store.get_attrs(&legacy).unwrap(), m, "[{n}] nothing written");
    }
}

/// ADR-0094: an object under the connector prefix is born governed, which a blob write cannot be.
async fn sb3_the_connector_birth_rule_applies() {
    let Some(wasm) = have_probe() else { return };
    let b = backends().into_iter().next().unwrap();
    let fx = Fx::new(&wasm, b.store.clone(), Opts { connector: true, ..Opts::default() }).await;
    let (home, conn, plain) = (fx.p("c-home"), "ws/1/connectors/new".to_string(), fx.p("c-plain"));
    fx.seed(&home, json!({"k":"0"}), OPEN).await;
    let r = fx.put_bin(&fx.alice, &conn, "image/png", b"c").await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "control: the data plane refuses a binary birth under the connector prefix"
    );
    let want = "connector-birth-ungoverned";
    assert!(String::from_utf8_lossy(&r.body).contains(want), "control: the PUT's problem code is {want}");
    let puts = fx.store.blob_puts();
    let out = fx.run("alice", "run", &home, &format!("setbytesat {conn} image/png c\nsetbytesat {plain} image/png c"));
    assert_eq!(line_code(&out[0]), want, "the verb is refused as the PUT is: {out:?}");
    assert_eq!(out[1], "ok", "control: a path outside the prefix is written: {out:?}");
    assert_eq!(fx.store.blob_puts(), puts + 1, "only the allowed write reached put_blob");
    assert!(fx.blob_ref(&conn).is_none(), "nothing stored under the connector prefix");
}

/// The ancestor-creation guard: creating a path whose descendants another owner holds is an
/// ancestor claim, as for the binary PUT.
async fn sb3_the_ancestor_claim_guard_applies() {
    let Some(wasm) = have_probe() else { return };
    let b = backends().into_iter().next().unwrap();
    let fx = Fx::new(&wasm, b.store.clone(), Opts { ancestry: true, ..Opts::default() }).await;
    let (home, claimed_put, claimed_verb) = (fx.p("a-home"), fx.p("a-x"), fx.p("a-y"));
    fx.seed(&home, json!({"k":"0"}), OPEN).await;
    fx.seed(&format!("{claimed_put}/child"), json!({"k":"1"}), OPEN).await;
    fx.seed(&format!("{claimed_verb}/child"), json!({"k":"1"}), OPEN).await;
    let want = code_of_status(fx.put_bin(&fx.bob, &claimed_put, "image/png", b"a").await.status);
    assert_eq!(want, "ancestor-claim", "control: the data plane answers an ancestor claim");
    let puts = fx.store.blob_puts();
    let out = fx.run("bob", "run", &home, &format!("setbytesat {claimed_verb} image/png a"));
    assert_eq!(line_code(&out[0]), "ancestor-claim", "{out:?}");
    assert_eq!(fx.store.blob_puts(), puts, "an ancestor claim does not reach put_blob");
    assert!(fx.blob_ref(&claimed_verb).is_none());
}

/// RESTACT_QUOTA_OBJECTS / the store's object cap: a creating write over the cap is `quota`.
async fn sb3_the_object_count_cap_applies_to_a_creating_write() {
    let Some(wasm) = have_probe() else { return };
    // Mem only: the cap is a property of the store the test opens.
    let store: Arc<dyn Store> = Arc::new(MemStore::with_object_cap(Some(3)));
    let fx = Fx::new(&wasm, store, Opts::default()).await;
    let home = fx.p("o-home");
    fx.seed(&home, json!({"k":"0"}), OPEN).await;
    // Control (holds today): the data plane's per-owner cap. Carol creates three objects, the fourth is 429.
    let carol = token("carol");
    let mut put_codes = Vec::new();
    for i in 0..4 {
        put_codes
            .push(code_of_status(fx.put_bin(&carol, &fx.p(&format!("o-put{i}")), "text/plain", b"x").await.status));
    }
    assert_eq!(put_codes, ["ok", "ok", "ok", "quota"], "control: the data plane refuses a create over the cap");
    // Bob creates through the verb: three fit, the fourth is over his cap.
    let mut codes = Vec::new();
    for i in 0..4 {
        let out = fx.run("bob", "run", &home, &format!("setbytesat {} text/plain x{i}", fx.p(&format!("o-new{i}"))));
        codes.push(line_code(&out[0]));
    }
    assert_eq!(codes, ["ok", "ok", "ok", "quota"], "the verb's creates are counted like the data plane's");
    assert!(fx.blob_ref(&fx.p("o-new3")).is_none(), "the refused create stored nothing");
}

/// A composed child's creating binary write counts the object its caller creates.
async fn sb3_the_object_count_cap_counts_the_callers_creation_for_a_composed_binary_write() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        // A target bob may not see answers like a free path.
        for (cap, hidden, want) in [(1, false, "quota"), (1, true, "quota"), (2, false, "ok")] {
            for op in ["setbytes", "setbytesat"] {
                let n = format!("atomic={atomic} cap={cap} hidden={hidden} {op}");
                let store: Arc<dyn Store> = Arc::new(MemStore::with_object_cap(Some(cap)));
                let fx = Fx::new(&wasm, store, Opts { atomic, ..Opts::default() }).await;
                let (home, kid, new) = (fx.p("c-home"), fx.p("c-kid"), fx.p("c-new"));
                fx.deploy(&wasm, "caller", "action", &format!("&object=allow&calls={kid}:run")).await;
                let (made, write) = match op {
                    "setbytes" => (&kid, "setbytes text/plain x".to_string()),
                    _ => (&new, format!("setbytesat {new} text/plain x")),
                };
                if hidden {
                    let attrs = [("k", "v"), ("$owner", "carol"), ("$policy", OWNER_ONLY)];
                    let attrs = attrs.map(|(k, v)| (k.to_string(), Value::from(v)));
                    fx.st.store.put_attrs(made, &crate::store::Attrs::from(attrs)).expect("seed the hidden object");
                }
                let puts = fx.store.blob_puts();
                let out = fx.run("bob", "caller", &home, &format!("set k v\ncall {kid}:run {write}"));
                assert_eq!([line_code(&out[0]), line_code(&out[1])], ["ok", want], "[{n}] {out:?}");
                assert_eq!(fx.blob_ref(made).is_some(), want == "ok", "[{n}] whether the binary write is stored");
                assert_eq!(fx.store.blob_puts() > puts, want == "ok", "[{n}] a refused write does not reach put_blob");
                assert_eq!(fx.st.store.owner_object_count("bob").unwrap(), cap, "[{n}] the caller's object is stored");
            }
        }
    }
}

#[test]
fn sb3_the_governed_connector_ancestor_object_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb3_the_governed_creation_gate_applies,
        sb3_the_connector_birth_rule_applies,
        sb3_the_ancestor_claim_guard_applies,
        sb3_the_object_count_cap_applies_to_a_creating_write,
        sb3_the_object_count_cap_counts_the_callers_creation_for_a_composed_binary_write,
    );
}

/// A composed child that lacks the `object` grant cannot write, even though its caller can
/// (attenuation down composition).
async fn sb3_a_composed_child_without_the_data_bit_cannot_write() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let (home, other) = (fx.p("k-home"), fx.p("k-other"));
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        fx.seed(&other, json!({"a":"1"}), OPEN).await;
        fx.deploy(&wasm, "caller", "action", &format!("&object=allow&calls={other}:nogrant,{other}:run")).await;
        let puts = fx.store.blob_puts();
        let out = fx.run(
            "bob",
            "caller",
            &home,
            &format!("call {other}:nogrant setbytes text/plain nope\ncall {other}:run setbytes text/plain yes"),
        );
        assert_eq!(code(&out[0]), "forbidden", "[{n}] the child without the grant is refused: {out:?}");
        assert!(out[1] == "ok", "[{n}] control: a child with the grant writes its bound object: {out:?}");
        assert_eq!(fx.store.blob_puts(), puts + 1, "[{n}] only the granted child reached put_blob");
        assert_eq!(fx.blob_ref(&other).map(|r| r.0), Some(sha256(b"yes")), "[{n}]");
    }
}

// ---------------------------------------------------------------------------------------------
// 4. Buffering
// ---------------------------------------------------------------------------------------------

/// E2: a trap after a bound set-bytes leaves the attributes unchanged, and the bytes it wrote through
/// are reclaimed when the invocation ends (#722).
async fn sb4_a_trap_discards_the_reference_and_the_blob() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let home = fx.p("t-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            let before = fx.attrs(&home);
            let text = format!("orphan-{}", uniq("o"));
            let puts = fx.store.blob_puts();
            let r = fx.try_run("bob", "run", &home, &format!("setbytes-trap text/plain {text}"));
            match r {
                Err(InvokeError::Guest { code, .. }) => assert_eq!(
                    code, "probe-trap",
                    "[{n}] the invocation ended in the probe's trap, not in a refusal of set-bytes"
                ),
                other => panic!("[{n}] expected the probe-trap guest error, got {other:?}"),
            }
            assert_eq!(
                fx.store.blob_puts(),
                puts + 1,
                "[{n}] the write-through reached the store, so the absence below is a reclaim"
            );
            assert_eq!(fx.attrs(&home), before, "[{n}] the trap discarded the reference");
            assert!(
                !fx.blob_present(&sha256(text.as_bytes())),
                "[{n}] the invocation's end reclaimed the trapped write's bytes"
            );
        }
    }
}

/// `set` and `set-bytes` on one object commit together, in one write.
async fn sb4_set_and_set_bytes_on_one_object_are_one_commit() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let home = fx.p("s-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            let writes = fx.store.attr_writes(&home);
            let out = fx.run("bob", "run", &home, "set a 2\nsetbytes text/plain both\nset b 3");
            assert_eq!(out, ["ok", "ok", "ok"], "[{n}] {out:?}");
            let a = fx.attrs(&home);
            assert_eq!(
                (a.get("a"), a.get("b")),
                (Some(&json!("2")), Some(&json!("3"))),
                "[{n}] the JSON writes landed: {a:?}"
            );
            assert_eq!(fx.blob_ref(&home).map(|r| r.0), Some(sha256(b"both")), "[{n}] and the reference");
            assert_eq!(
                fx.store.attr_writes(&home) - writes,
                1,
                "[{n}] one commit carries the JSON writes and the reference"
            );
        }
    }
}

/// Park the invocation at its gate read (after its set-bytes call, before its commit) while the
/// object's policy changes under it. The commit re-runs the decision: at `conditional` the write
/// is dropped with a warning, at `atomic-invocation` the whole write set is discarded.
async fn sb4_a_policy_change_between_call_and_commit_drops_the_write() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        let b = backends().into_iter().next().unwrap();
        let n = format!("{} atomic={atomic}", b.name);
        let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
        let (home, other) = (fx.p("r-home"), fx.p("r-other"));
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        fx.seed(&other, json!({"a":"1"}), OPEN).await;
        let park = fx.fault.park_next_get_attrs(&fx.gate());
        let exec = fx.exec.clone();
        let route = format!("{home}:run");
        let payload = format!(
            "multi\nset b 9\nsetbytes text/plain raced\nsetbytesat {other} text/plain raced\ngetat {} x",
            fx.gate()
        )
        .into_bytes();
        let layer = CaptureLayer::new();
        let l2 = layer.clone();
        let th = std::thread::spawn(move || {
            let _g = tracing::subscriber::set_default(tracing_subscriber::registry().with(l2));
            exec.invoke(&route, Some(VerbKind::Action), &principal("bob"), payload)
        });
        assert!(
            park.wait_reached(std::time::Duration::from_secs(60)),
            "[{n}] the verb never reached its gate read: the hold did not fire, so the case would be vacuous"
        );
        // The policy change lands while the invocation is parked.
        fx.must_put_json(&fx.alice, &home, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)).await;
        fx.must_put_json(&fx.alice, &other, &format!(r#"{{"$policy":{OWNER_ONLY}}}"#)).await;
        park.release();
        let res = th.join().expect("invocation thread");
        let lines: Vec<String> = match &res {
            Ok(o) => String::from_utf8_lossy(o).lines().map(String::from).collect(),
            Err(_) => Vec::new(),
        };
        if !atomic {
            assert_eq!(&lines[..3], ["ok", "ok", "ok"], "[{n}] the calls themselves succeeded: {res:?}");
        }
        assert!(fx.blob_ref(&home).is_none(), "[{n}] the commit-time refusal dropped the bound reference");
        assert!(
            !fx.attrs(&home).contains_key("b"),
            "[{n}] and, being denied, the commit wrote nothing of this invocation to the bound object"
        );
        if atomic {
            assert!(
                fx.blob_ref(&other).is_none(),
                "[{n}] atomic discards the whole write set, the foreign reference too"
            );
            assert!(!fx.blob_present(&sha256(b"raced")), "[{n}] E2: the discarded set's bytes were reclaimed");
        } else {
            // The foreign write committed synchronously at the call, before the policy changed.
            assert_eq!(
                fx.blob_ref(&other).map(|r| r.0),
                Some(sha256(b"raced")),
                "[{n}] the synchronous foreign write had already committed"
            );
            let warned = layer.events().into_iter().any(|e| e.level == "WARN");
            assert!(warned, "[{n}] a dropped commit is logged at WARN");
        }
    }
}

#[test]
fn sb3_a_composed_trap_bytes_policy_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb3_a_composed_child_without_the_data_bit_cannot_write,
        sb4_a_trap_discards_the_reference_and_the_blob,
        sb4_set_and_set_bytes_on_one_object_are_one_commit,
        sb4_a_policy_change_between_call_and_commit_drops_the_write,
    );
}

/// At `conditional`, a foreign `set-bytes-at` commits at the call and survives a later trap; at
/// `atomic-invocation` it is buffered and discarded by the trap.
async fn sb4_a_foreign_write_commits_at_the_call_or_is_discarded_by_a_trap() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let (home, other) = (fx.p("f-home"), fx.p("f-other"));
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            fx.seed(&other, json!({"a":"1"}), OPEN).await;
            let before = fx.attrs(&other);
            let foreign = format!("foreign-{}", uniq("f"));
            let r = fx.try_run("bob", "run", &home, &format!("setbytesat-trap {other} text/plain {foreign}"));
            match r {
                Err(InvokeError::Guest { code, .. }) => assert_eq!(
                    code, "probe-trap",
                    "[{n}] the trap came from the probe: it was not a refused set-bytes-at"
                ),
                other => panic!("[{n}] expected the probe-trap guest error, got {other:?}"),
            }
            if atomic {
                assert_eq!(fx.attrs(&other), before, "[{n}] the buffered foreign write was discarded");
                assert!(
                    !fx.blob_present(&sha256(foreign.as_bytes())),
                    "[{n}] E2: and its bytes were reclaimed at the invocation's end"
                );
            } else {
                assert_eq!(
                    fx.blob_ref(&other).map(|r| r.0),
                    Some(sha256(foreign.as_bytes())),
                    "[{n}] the synchronous foreign write survived the trap"
                );
                assert!(fx.blob_present(&sha256(foreign.as_bytes())), "[{n}] and so did its bytes");
            }
        }
    }
}

/// Under `atomic-invocation` a foreign `set-bytes-at` counts toward the 32 distinct foreign
/// objects one invocation may write; the 33rd is refused.
async fn sb4_atomic_foreign_set_bytes_counts_toward_the_32_path_cap() {
    let Some(wasm) = have_probe() else { return };
    let b = backends().into_iter().next().unwrap();
    let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic: true, ..Opts::default() }).await;
    let home = fx.p("n-home");
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    let ops: Vec<String> = (0..33).map(|i| format!("setbytesat {} text/plain n{i}", fx.p(&format!("n-{i}")))).collect();
    let out = fx.run("bob", "run", &home, &ops.join("\n"));
    assert!(out[..32].iter().all(|l| l == "ok"), "the first 32 distinct paths are buffered: {out:?}");
    assert_eq!(
        code(&out[32]),
        "object-too-large",
        "the 33rd distinct foreign object is refused (as set-at refuses it): {out:?}"
    );
    for i in 0..32 {
        assert!(fx.blob_ref(&fx.p(&format!("n-{i}"))).is_some(), "path {i} committed with the invocation");
    }
}

// ---------------------------------------------------------------------------------------------
// 5. Read-your-writes
// ---------------------------------------------------------------------------------------------

/// `get-bytes` / `get-bytes-at` later in the same invocation read what the invocation wrote, at
/// both levels, for the bound object, the bound object by path, and another object.
async fn sb5_a_later_read_in_the_same_invocation_sees_the_write() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let (home, other) = (fx.p("w-home"), fx.p("w-other"));
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            fx.seed(&other, json!({"a":"1"}), OPEN).await;
            let out = fx.run(
                "bob",
                "run",
                &home,
                &format!("setbytes image/png mine\nbytestext\nbytesattext {home}\nsetbytesat {other} text/plain theirs\nbytesattext {other}\nsetbytes text/plain again\nbytestext"),
            );
            assert_eq!(
                out,
                [
                    "ok",
                    "type=image/png text=mine",
                    "type=image/png text=mine",
                    "ok",
                    "type=text/plain text=theirs",
                    "ok",
                    "type=text/plain text=again",
                ],
                "[{n}] the last write wins and every read sees it: {out:?}"
            );
        }
    }
}

/// The read gate still applies to the read-back: a caller who may write but not read gets `none`.
async fn sb5_the_read_gate_applies_to_the_read_back() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        let b = backends().into_iter().next().unwrap();
        let n = format!("{} atomic={atomic}", b.name);
        let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
        let (home, other) = (fx.p("rg-home"), fx.p("rg-other"));
        fx.seed(&home, json!({"a":"1"}), WRITE_ONLY).await;
        fx.seed(&other, json!({"a":"1"}), WRITE_ONLY).await;
        let out = fx.run(
            "bob",
            "run",
            &home,
            &format!(
                "setbytes text/plain secret\nbytestext\nsetbytesat {other} text/plain secret\nbytesattext {other}"
            ),
        );
        assert_eq!(out, ["ok", "<none>", "ok", "<none>"], "[{n}] bob wrote but may not read: {out:?}");
        assert!(fx.blob_ref(&home).is_some(), "[{n}] control: the write itself was stored");
    }
}

#[test]
fn sb4_a_foreign_bytes_later_read_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb4_a_foreign_write_commits_at_the_call_or_is_discarded_by_a_trap,
        sb4_atomic_foreign_set_bytes_counts_toward_the_32_path_cap,
        sb5_a_later_read_in_the_same_invocation_sees_the_write,
        sb5_the_read_gate_applies_to_the_read_back,
    );
}

// ---------------------------------------------------------------------------------------------
// 6. Storage quota (the in-process half)
// ---------------------------------------------------------------------------------------------

/// Residency (ADR-0152): the bytes a verb stores are charged to the row's `$owner`, never to the
/// caller as such. A verb run by bob on alice's object charges alice; a `runs_as=owner` verb
/// creating a new object charges the verb owner (alice) and not its caller (bob).
async fn sb6_stored_bytes_are_charged_to_the_rows_owner_and_a_runs_as_owner_create_charges_the_verb_owner() {
    let Some(wasm) = have_probe() else { return };
    let store: Arc<dyn Store> = Arc::new(MemStore::with_caps(None, Some(100)));
    let fx = Fx::new(&wasm, store, Opts::default()).await;
    let (home, owned, made) = (fx.p("d-home"), fx.p("d-owned"), fx.p("d-made"));
    fx.seed(&home, json!({"a":"1"}), OPEN).await;
    fx.seed(&owned, json!({"a":"1"}), OPEN).await;
    let held = |who: &str| fx.st.store.owner_stored_bytes(who).unwrap();
    // Bob writes 60 bytes into alice's object: alice holds them.
    assert_eq!(fx.run("bob", "run", &home, &format!("setbytes text/plain {}", "a".repeat(60))), ["ok"]);
    assert_eq!((held("alice"), held("bob")), (60, 0), "the row's owner is charged, the caller is not");
    // Bob's runs_as=owner verb creates a NEW object: the verb owner (alice) owns and pays for it.
    assert!(fx.attrs(&made).is_empty(), "control: the target does not exist yet");
    assert_eq!(fx.run("bob", "owner", &owned, &format!("setbytesat {made} text/plain {}", "b".repeat(30))), ["ok"]);
    assert_eq!(
        fx.attrs(&made).get("$owner").and_then(|v| v.as_str()),
        Some("alice"),
        "created under the verb owner's authority"
    );
    assert_eq!(
        (held("alice"), held("bob")),
        (90, 0),
        "the runs-as-owner create is charged to the owner, not the caller"
    );
    // Alice is at 90: 41 more bytes (30 -> 71 total on that row) is refused, charged to her though bob invoked it.
    let out = fx.run("bob", "owner", &owned, &format!("setbytesat {made} text/plain {}", "c".repeat(71)));
    assert_eq!(code(&out[0]), "quota", "alice's residency cap refuses the write: {out:?}");
    assert_eq!((held("alice"), held("bob")), (90, 0), "a refusal charges nothing");
    // Shrinking frees room: replacing 30 with 5 leaves 65 held, so a 40-byte row fits (100 = the cap).
    assert_eq!(fx.run("bob", "owner", &owned, &format!("setbytesat {made} text/plain {}", "d".repeat(5))), ["ok"]);
    assert_eq!(held("alice"), 65);
    assert_eq!(
        fx.run("bob", "owner", &owned, &format!("setbytesat {made} text/plain {}", "e".repeat(40))),
        ["ok"],
        "60 + 40 is exactly the cap"
    );
}

// ---------------------------------------------------------------------------------------------
// 7. B5 regression: set-bytes is the only verb path to `$blob`
// ---------------------------------------------------------------------------------------------

/// Already holds - pins it. `set`/`set-at` of a `$blob*` name stay refused, and the reference an
/// object holds is untouched.
async fn sb7_a_verb_still_cannot_write_the_blob_reference_properties() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let (home, other) = (fx.p("b5-home"), fx.p("b5-other"));
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            assert_eq!(
                fx.put_bin(&fx.alice, &other, "image/png", b"real").await.status,
                StatusCode::CREATED,
                "[{n}] setup"
            );
            let before = fx.attrs(&other);
            let fake = "e".repeat(64);
            let ops = format!(
                "set $blob {fake}\nset $blob-type text/evil\nset $blob-size 1\nsetat {other} $blob {fake}\nsetatj {other} $blob-type \"text/evil\"\nsetatj {other} $blob-size 1"
            );
            let out = fx.run("bob", "run", &home, &ops);
            assert_eq!(out.len(), 6, "[{n}] {out:?}");
            assert!(
                out.iter().all(|l| code(l) == "forbidden"),
                "[{n}] every write of a $blob* name is refused with forbidden: {out:?}"
            );
            assert_eq!(fx.attrs(&other), before, "[{n}] the stored reference is untouched");
            assert!(!fx.attrs(&home).contains_key("$blob"), "[{n}] and none was minted on the bound object");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 8. Discovery
// ---------------------------------------------------------------------------------------------

/// The token is advertised at both consistency levels, beside `object-binary`.
async fn sb8_discovery_advertises_object_binary_write() {
    let Some(wasm) = have_probe() else { return };
    let b = backends().into_iter().next().unwrap();
    for atomic in [false, true] {
        let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
        let req = Request::builder().method("GET").uri("/.well-known/restact").body(Body::empty()).unwrap();
        let resp = crate::grants::test_router(&fx.st).oneshot(req).await.unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let doc: Value = serde_json::from_slice(&bytes).expect("discovery json");
        let features: Vec<&str> =
            doc["service"]["features"].as_array().expect("features").iter().filter_map(|v| v.as_str()).collect();
        assert!(features.contains(&"object-binary"), "atomic={atomic}: fixture sanity: {features:?}");
        assert!(features.contains(&"object-binary-write"), "atomic={atomic}: features: {features:?}");
    }
}

#[test]
fn sb8_schema_declares_object_binary_write() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../openapi/x-restact-extension.schema.json")).expect("schema");
    let tokens = schema["$defs"]["featureToken"]["enum"].as_array().expect("featureToken enum");
    assert!(tokens.iter().any(|t| t == "object-binary-write"), "featureToken lacks object-binary-write");
}

// ---------------------------------------------------------------------------------------------
// 9. Reclaiming orphaned blobs (#722)
// ---------------------------------------------------------------------------------------------

/// E1: two set-bytes in one invocation commit the last one only; the first one's bytes are
/// reclaimed when the invocation ends. Bound and foreign entries, at both consistency levels.
async fn gc_e1_repeated_set_bytes_in_one_invocation_leaves_only_the_last_blob() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let (home, other) = (fx.p("e1-home"), fx.p("e1-other"));
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            fx.seed(&other, json!({"a":"1"}), OPEN).await;
            let t = uniq("e1");
            let (b1, b2, f1, f2) = (format!("b1-{t}"), format!("b2-{t}"), format!("f1-{t}"), format!("f2-{t}"));
            let out = fx.run(
                "bob",
                "run",
                &home,
                &format!("setbytes text/plain {b1}\nsetbytes text/plain {b2}\nsetbytesat {other} text/plain {f1}\nsetbytesat {other} text/plain {f2}"),
            );
            assert_eq!(out, ["ok", "ok", "ok", "ok"], "[{n}] {out:?}");
            assert_eq!(
                fx.blob_ref(&home).map(|r| r.0),
                Some(sha256(b2.as_bytes())),
                "[{n}] the last bound write is the reference"
            );
            assert_eq!(
                fx.blob_ref(&other).map(|r| r.0),
                Some(sha256(f2.as_bytes())),
                "[{n}] the last foreign write is the reference"
            );
            for (what, gone) in [("the first bound write", &b1), ("the first foreign write", &f1)] {
                assert!(!fx.blob_present(&sha256(gone.as_bytes())), "[{n}] {what} was reclaimed");
            }
            for (what, kept) in [("the last bound write", &b2), ("the last foreign write", &f2)] {
                assert!(fx.blob_present(&sha256(kept.as_bytes())), "[{n}] {what} is kept");
            }
            assert_eq!(fx.get("alice", &home).await.body, b2.as_bytes(), "[{n}] the GET serves the last bound write");
        }
    }
}

#[test]
fn sb6_stored_bytes_verb_advertises_repeated_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        sb6_stored_bytes_are_charged_to_the_rows_owner_and_a_runs_as_owner_create_charges_the_verb_owner,
        sb7_a_verb_still_cannot_write_the_blob_reference_properties,
        sb8_discovery_advertises_object_binary_write,
        gc_e1_repeated_set_bytes_in_one_invocation_leaves_only_the_last_blob,
    );
}

/// E3: a composed child commits at its own success (ADR-0046); a later trap in its parent drops
/// only the parent's own write. The child's blob stays, the parent's is reclaimed.
async fn gc_e3_a_committed_child_keeps_its_blob_when_the_parent_traps() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let (home, other) = (fx.p("e3-home"), fx.p("e3-other"));
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            fx.seed(&other, json!({"a":"1"}), OPEN).await;
            fx.deploy(&wasm, "caller", "action", &format!("&object=allow&calls={other}:run")).await;
            let t = uniq("e3");
            let (child, parent) = (format!("child-{t}"), format!("parent-{t}"));
            let r = fx.try_run(
                "bob",
                "caller",
                &home,
                &format!("call {other}:run setbytes text/plain {child}\nsetbytes text/plain {parent}\ntrap"),
            );
            match r {
                Err(InvokeError::Guest { code, .. }) => {
                    assert_eq!(code, "probe-trap", "[{n}] the parent ended in the probe's trap")
                }
                other => panic!("[{n}] expected the probe-trap guest error, got {other:?}"),
            }
            assert_eq!(
                fx.blob_ref(&other).map(|r| r.0),
                Some(sha256(child.as_bytes())),
                "[{n}] control: the child's reference committed"
            );
            assert!(fx.blob_present(&sha256(child.as_bytes())), "[{n}] the committed child's blob stays");
            assert_eq!(fx.get("alice", &other).await.body, child.as_bytes(), "[{n}] and is served");
            assert!(fx.blob_ref(&home).is_none(), "[{n}] control: the parent's own write was discarded");
            assert!(!fx.blob_present(&sha256(parent.as_bytes())), "[{n}] the parent's discarded write was reclaimed");
        }
    }
}

/// E4: a lifecycle hook is its own tree. The hook writes and ends while its caller is still
/// running; ending it reclaims the hook's own superseded write and leaves the caller's pending
/// write alone, which then commits and is served.
async fn gc_e4_a_hook_that_ends_first_does_not_release_its_callers_pins() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let (home, child) = (fx.p("e4-home"), fx.p("e4-child"));
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        // Fires for every new direct child of the root; the probe runs the new object's `hook-ops`.
        fx.deploy(&wasm, "onCreate", "action", "&object=allow").await;
        let t = uniq("e4");
        let (caller, h1, h2) = (format!("caller-{t}"), format!("h1-{t}"), format!("h2-{t}"));
        let out = fx.run(
            "alice",
            "run",
            &home,
            &format!("setbytes text/plain {caller}\nsetat {child} hook-ops setbytes text/plain {h1};;setbytes text/plain {h2}"),
        );
        assert_eq!(out, ["ok", "ok"], "[{n}] {out:?}");
        assert_eq!(
            fx.blob_ref(&child).map(|r| r.0),
            Some(sha256(h2.as_bytes())),
            "[{n}] the hook fired and committed its write (without this the case is vacuous)"
        );
        assert!(
            !fx.blob_present(&sha256(h1.as_bytes())),
            "[{n}] the hook's superseded write was reclaimed when the hook ended"
        );
        assert_eq!(
            fx.blob_ref(&home).map(|r| r.0),
            Some(sha256(caller.as_bytes())),
            "[{n}] the caller's write committed"
        );
        assert!(
            fx.blob_present(&sha256(caller.as_bytes())),
            "[{n}] the hook's end did not reclaim the caller's pending bytes"
        );
        assert_eq!(fx.get("alice", &home).await.body, caller.as_bytes(), "[{n}] and the caller's value is served");
    }
}

/// E6: a data-plane GET whose bytes were reclaimed between its attribute read and its blob read
/// re-resolves and serves the new value with the new type and ETag, never a 500. A reference
/// that no overwrite explains is still a 500.
async fn gc_e6_a_read_racing_an_overwrite_re_resolves() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let path = fx.p("e6-race");
        let t = uniq("e6");
        let (old, new) = (format!("old-{t}"), format!("new-{t}"));
        let old_sha = sha256(old.as_bytes());
        assert_eq!(
            fx.put_bin(&fx.alice, &path, "text/plain", old.as_bytes()).await.status,
            StatusCode::CREATED,
            "[{n}] setup PUT"
        );
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (base, p2, fired2, newb) = (b.store.clone(), path.clone(), fired.clone(), new.clone());
        fx.store.before_get_blob(&old_sha, move || {
            fired2.store(true, std::sync::atomic::Ordering::SeqCst);
            // The overwrite a concurrent writer completes between the reader's attribute read and its blob read.
            let pin = crate::store::BlobPin { scope: "e6".into(), tree: uniq("e6t") };
            base.put_data_blob(&sha256(newb.as_bytes()), newb.as_bytes(), &pin).expect("put the new blob");
            let mut a = base.get_attrs(&p2).expect("attrs");
            a.insert("$blob".into(), json!(sha256(newb.as_bytes())));
            a.insert("$blob-type".into(), json!("image/png"));
            a.insert("$blob-size".into(), json!(newb.len()));
            base.put_attrs(&p2, &a).expect("commit the overwrite");
            base.release_blob_pins(&pin.scope, Some(&pin.tree)).expect("release the writer's pin");
        });
        let r = fx.get("alice", &path).await;
        assert!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            "[{n}] the GET never read the old blob, so the race was not staged"
        );
        assert_eq!(
            r.status,
            StatusCode::OK,
            "[{n}] a re-resolved read, not a 500: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(r.body, new.as_bytes(), "[{n}] the GET serves the new bytes");
        assert_eq!(
            r.headers.get(header::CONTENT_TYPE).map(|v| v.to_str().unwrap()),
            Some("image/png"),
            "[{n}] with the new type"
        );
        // ADR-0148: the tag is keyed, not the sha; a plain GET after the race tags the new value.
        let settled = fx.get("alice", &path).await;
        assert!(r.headers.get(header::ETAG).is_some(), "[{n}] the re-resolved read carries a tag");
        assert_eq!(
            r.headers.get(header::ETAG),
            settled.headers.get(header::ETAG),
            "[{n}] and it is the new value's tag"
        );

        // A dangling reference that no overwrite explains: the attributes do not change, so it is a 500.
        // The bytes are lost out of band (hidden by the wrapper), not by a store write: Rule C (U6) refuses
        // a commit that names absent bytes, so the store itself can never plant one.
        let dangling = fx.p("e6-dangling");
        let real = format!("real-{t}");
        assert_eq!(
            fx.put_bin(&fx.alice, &dangling, "text/plain", real.as_bytes()).await.status,
            StatusCode::CREATED,
            "[{n}] setup PUT"
        );
        fx.store.hide_blob(&sha256(real.as_bytes()));
        let r = fx.get("alice", &dangling).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{n}] a genuinely dangling reference is still a 500");
    }
}

#[test]
fn gc_e3_committed_hook_read_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        gc_e3_a_committed_child_keeps_its_blob_when_the_parent_traps,
        gc_e4_a_hook_that_ends_first_does_not_release_its_callers_pins,
        gc_e6_a_read_racing_an_overwrite_re_resolves,
    );
}

/// ADR-0151 D4: a read that loses its race on every attempt gives up after three re-resolves and answers 503,
/// not a 500 and not a fourth try.
async fn gc_e6_a_read_that_keeps_losing_the_race_answers_503() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let path = fx.p("e6-bound");
        let t = uniq("e6b");
        let vals: Vec<String> = (0..5).map(|i| format!("v{i}-{t}")).collect();
        assert_eq!(
            fx.put_bin(&fx.alice, &path, "text/plain", vals[0].as_bytes()).await.status,
            StatusCode::CREATED,
            "[{n}] setup PUT"
        );
        // Each blob read first overwrites the object with the next value, which reclaims the one being read,
        // and arms the same overwrite for the value it just wrote.
        fn arm(
            store: Arc<CountingStore>,
            base: Arc<dyn Store>,
            path: String,
            vals: Vec<String>,
            i: usize,
            reads: Arc<std::sync::atomic::AtomicUsize>,
        ) {
            if i + 1 >= vals.len() {
                return;
            }
            let (s2, b2, p2, v2, r2) = (store.clone(), base.clone(), path.clone(), vals.clone(), reads.clone());
            store.before_get_blob(&sha256(vals[i].as_bytes()), move || {
                r2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let next = v2[i + 1].clone();
                let pin = crate::store::BlobPin { scope: "e6b".into(), tree: uniq("e6bt") };
                b2.put_data_blob(&sha256(next.as_bytes()), next.as_bytes(), &pin).expect("put the next blob");
                let mut a = b2.get_attrs(&p2).expect("attrs");
                a.insert("$blob".into(), json!(sha256(next.as_bytes())));
                a.insert("$blob-size".into(), json!(next.len()));
                b2.put_attrs(&p2, &a).expect("commit the overwrite");
                b2.release_blob_pins(&pin.scope, Some(&pin.tree)).expect("release the writer's pin");
                arm(s2, b2, p2, v2, i + 1, r2);
            });
        }
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        arm(fx.store.clone(), b.store.clone(), path.clone(), vals.clone(), 0, reads.clone());
        let r = fx.get("alice", &path).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{n}] three lost races answer 503: {}",
            String::from_utf8_lossy(&r.body)
        );
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 3, "[{n}] exactly three attempts");
    }
}

/// #722 OQ-2: a binary PUT whose bytes were reclaimed before its row committed answers 503, writes no
/// reference and leaves no blob. The same for `set-bytes` at its commit, at both consistency levels.
async fn gc_a_commit_refused_for_a_reclaimed_blob_answers_503() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        // The reclaim drops every pin of this process, so on a shared database it would hit other tests' writes.
        for b in backends_own_db().await {
            let n = format!("{} atomic={atomic}", b.name);
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let t = uniq("g503");

            let put = fx.p("g503-put");
            let bytes = format!("put-{t}");
            fx.store.reclaim_before_next_commit();
            let r = fx.put_bin(&fx.alice, &put, "text/plain", bytes.as_bytes()).await;
            assert_eq!(
                r.status,
                StatusCode::SERVICE_UNAVAILABLE,
                "[{n}] the binary PUT: {}",
                String::from_utf8_lossy(&r.body)
            );
            assert!(fx.blob_ref(&put).is_none(), "[{n}] no reference was committed by the refused PUT");
            assert!(!fx.blob_present(&sha256(bytes.as_bytes())), "[{n}] and no blob is left behind");

            let home = fx.p("g503-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            let text = format!("sb-{t}");
            fx.store.reclaim_before_next_commit();
            match fx.try_run("bob", "run", &home, &format!("setbytes text/plain {text}")) {
                Err(InvokeError::Unavailable(_)) => {}
                other => panic!("[{n}] set-bytes at its commit must be unavailable (503), got {other:?}"),
            }
            assert!(fx.blob_ref(&home).is_none(), "[{n}] no dangling reference");
            assert!(!fx.blob_present(&sha256(text.as_bytes())), "[{n}] and no blob is left behind");
        }
    }
}

/// A tree that wrote no bytes takes no pin, so its end makes no `release_blob_pins` call (a store round
/// trip on PostgreSQL); a tree that did write bytes releases once.
async fn gc_a_tree_that_pinned_nothing_does_not_release() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let home = fx.p("rel-home");
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        let before = fx.store.pin_releases();
        fx.run("bob", "run", &home, &format!("setat {home} k 1\nget {home}"));
        assert_eq!(fx.store.pin_releases(), before, "[{}] a JSON-only invocation makes no release call", b.name);
        fx.run("bob", "run", &home, "setbytes text/plain rel-bytes");
        assert_eq!(
            fx.store.pin_releases(),
            before + 1,
            "[{}] an invocation that wrote bytes releases its tree once",
            b.name
        );
    }
}

#[test]
fn gc_e6_read_commit_tree_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        gc_e6_a_read_that_keeps_losing_the_race_answers_503,
        gc_a_commit_refused_for_a_reclaimed_blob_answers_503,
        gc_a_tree_that_pinned_nothing_does_not_release,
    );
}

/// A read-back of a staged `set-bytes` whose blob was reclaimed (its pin expired) is retryable: 503, not
/// the damaged-value 500.
async fn gc_a_staged_read_of_a_reclaimed_blob_answers_503() {
    let Some(wasm) = have_probe() else { return };
    for b in backends() {
        let fx = Fx::new(&wasm, b.store.clone(), Opts::default()).await;
        let home = fx.p("staged-503");
        fx.seed(&home, json!({"a":"1"}), OPEN).await;
        let text = format!("staged-{}", uniq("s503"));
        fx.store.hide_blob(&sha256(text.as_bytes()));
        match fx.try_run("bob", "run", &home, &format!("setbytes text/plain {text}\nbytes")) {
            Err(InvokeError::Unavailable(_)) => {}
            Ok(lines) if lines.iter().any(|l| code(l) == "unavailable") => {}
            other => panic!("[{}] a staged read of a reclaimed blob must be unavailable (503), got {other:?}", b.name),
        }
    }
}

// restactd#183: the invocation tree's in-flight bytes (ADR-0152 D3).
#[path = "blob_write_inflight_tests.rs"]
mod inflight;

// ---------------------------------------------------------------------------------------------
// An object whose governing policy cannot be resolved
// ---------------------------------------------------------------------------------------------

/// A policy string a store edit can leave behind: not a policy document.
const BAD_POLICY: &str = r#"{"read":["public"],"deny":[]}"#;

/// Rewrite `path` straight in the store into one of three corrupt shapes.
fn corrupt(fx: &Fx, path: &str, shape: &str) {
    let mut a = fx.attrs(path);
    match shape {
        "bad-owner" => {
            a.insert("$owner".into(), json!(7));
        }
        "bad-policy" => {
            a.insert("$policy".into(), json!(BAD_POLICY));
        }
        _ => {
            a.remove("$owner");
            a.insert("$policy".into(), json!(BAD_POLICY));
        }
    }
    fx.st.store.put_attrs(path, &a).expect("corrupt");
}

/// `set-bytes` (bound) and `set-bytes-at` on an object whose `$owner` is not a string, whose own
/// `$policy` is unparseable, or which has no `$owner` and an unparseable own `$policy`, answer
/// `unavailable` to the owner and to a stranger at both consistency levels. Nothing lands and
/// `put_blob` is never reached; a JSON PUT on the same object is the control.
async fn set_bytes_on_an_unresolvable_policy_is_unavailable() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let home = fx.p("u-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            for shape in ["bad-owner", "bad-policy", "ownerless"] {
                let n = format!("{} atomic={atomic} {shape}", b.name);
                let target = fx.p(&format!("u-{shape}"));
                fx.seed(&target, json!({"k":"v"}), OPEN).await;
                corrupt(&fx, &target, shape);
                let before = fx.attrs(&target);
                let put = fx.put_json(&fx.bob, &target, r#"{"k":"w"}"#).await;
                assert_eq!(put.status, StatusCode::SERVICE_UNAVAILABLE, "[{n}] control: the JSON PUT is 503");
                for who in ["alice", "bob"] {
                    let puts = fx.store.blob_puts();
                    let bound = fx.run(who, "run", &target, "setbytes image/png x");
                    assert_eq!(line_code(&bound[0]), "unavailable", "[{n} {who}] set-bytes: {bound:?}");
                    let at = fx.run(who, "run", &home, &format!("setbytesat {target} image/png x"));
                    assert_eq!(line_code(&at[0]), "unavailable", "[{n} {who}] set-bytes-at: {at:?}");
                    assert_eq!(fx.attrs(&target), before, "[{n} {who}] nothing may land");
                    assert_eq!(fx.store.blob_puts(), puts, "[{n} {who}] put_blob is not reached");
                }
            }
        }
    }
}

/// The reserved delegation paths refuse `set-bytes-at` at both consistency levels, whether or not
/// the record at the path is corrupt, and nothing is created.
async fn set_bytes_at_on_a_reserved_delegation_path_is_forbidden() {
    let Some(wasm) = have_probe() else { return };
    for atomic in [false, true] {
        for b in backends() {
            let fx = Fx::new(&wasm, b.store.clone(), Opts { atomic, ..Opts::default() }).await;
            let home = fx.p("r-home");
            fx.seed(&home, json!({"a":"1"}), OPEN).await;
            for path in ["tokens/grants/a/b", "tokens/exchange/a/b"] {
                let n = format!("{} atomic={atomic} {path}", b.name);
                let puts = fx.store.blob_puts();
                let out = fx.run("alice", "run", &home, &format!("setbytesat {path} image/png x"));
                assert_eq!(line_code(&out[0]), "forbidden", "[{n}] {out:?}");
                assert!(fx.attrs(path).is_empty(), "[{n}] nothing may be created");
                assert_eq!(fx.store.blob_puts(), puts, "[{n}] put_blob is not reached");
            }
        }
    }
}

#[test]
fn gc_a_staged_unresolvable_reserved_cases() {
    crate::tests::test_support::run_isolated_async_cases!(
        unpaused;
        gc_a_staged_read_of_a_reclaimed_blob_answers_503,
        set_bytes_on_an_unresolvable_policy_is_unavailable,
        set_bytes_at_on_a_reserved_delegation_path_is_forbidden,
    );
}
