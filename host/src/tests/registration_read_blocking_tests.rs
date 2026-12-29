//! restact#1704: a registration's store READS must not park a runtime thread.
//!
//! Same shape as `registration_blocking_tests`: a runtime with one thread, a store whose reads hold
//! until an unrelated probe task releases them. A read on the runtime thread never lets the probe
//! run, so the held read sits out its whole hold and the cell fails with the stall named; a read on
//! the blocking pool lets the probe release it at once.
//!
//! Needs the JS runner (targets are JavaScript): skips with a note when absent, panics when
//! `RESTACT_REQUIRE_JS=1`. The cells run on the in-memory and the filesystem store.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::InProcessCoordinator;
use crate::quota::{QuotaStore, Quotas};
use crate::read_limiter::ReadLimiter;
use crate::registrations::RegState;
use crate::store::{FsStore, GrantPatch, GrantRecord, MemStore, RegistrationRecord, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::registration_blocking_tests::{fx, have_runner, raw, uniq, ReleaseOnDrop, LEGS};
use crate::wasm_exec::WasmtimeExecutor;

/// How long a held read waits for its probe. Long enough that a loaded box never trips it on a correct
/// host, short enough that a red run ends quickly.
const HOLD: Duration = Duration::from_secs(4);

/// One read the gate can hold.
enum Read<'a> {
    Attrs(&'a str),
    Grant,
    Usage,
}

/// Holds the armed reads. `hold == false` only counts them. After `release` every read passes.
pub(super) struct ReadGate {
    attrs_path: Mutex<Option<String>>,
    grants: AtomicBool,
    usage: AtomicBool,
    hold: AtomicBool,
    entered: AtomicUsize,
    timed_out: AtomicBool,
    released: Mutex<bool>,
    cv: Condvar,
    /// Called on the reading thread at each armed read.
    observer: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl ReadGate {
    fn new() -> Arc<Self> {
        Arc::new(ReadGate {
            attrs_path: Mutex::new(None),
            grants: AtomicBool::new(false),
            usage: AtomicBool::new(false),
            hold: AtomicBool::new(true),
            entered: AtomicUsize::new(0),
            timed_out: AtomicBool::new(false),
            released: Mutex::new(false),
            cv: Condvar::new(),
            observer: Mutex::new(None),
        })
    }

    /// Arm the attribute reads of one object path (the topic's readability and replay-floor reads).
    pub(super) fn arm_attrs(&self, path: &str, hold: bool) {
        *self.attrs_path.lock().unwrap() = Some(path.to_string());
        self.hold.store(hold, Ordering::SeqCst);
    }

    pub(super) fn observe(&self, f: impl Fn() + Send + 'static) {
        *self.observer.lock().unwrap() = Some(Box::new(f));
    }

    fn arm_grants(&self) {
        self.grants.store(true, Ordering::SeqCst);
    }

    fn arm_usage(&self) {
        self.usage.store(true, Ordering::SeqCst);
    }

    fn hit(&self, r: Read<'_>) {
        let armed = match r {
            Read::Attrs(p) => self.attrs_path.lock().unwrap().as_deref() == Some(p),
            Read::Grant => self.grants.load(Ordering::SeqCst),
            Read::Usage => self.usage.load(Ordering::SeqCst),
        };
        if !armed {
            return;
        }
        self.entered.fetch_add(1, Ordering::SeqCst);
        if let Some(f) = self.observer.lock().unwrap().as_ref() {
            f();
        }
        if !self.hold.load(Ordering::SeqCst) {
            return;
        }
        let g = self.released.lock().unwrap();
        let (_g, res) = self.cv.wait_timeout_while(g, HOLD, |released| !*released).unwrap();
        if res.timed_out() {
            self.timed_out.store(true, Ordering::SeqCst);
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }
}

/// Releases held reads on drop, so a failing cell never leaves a thread waiting out `HOLD`.
struct ReleaseReads(Arc<ReadGate>);
impl Drop for ReleaseReads {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The quota ledger's read goes through the gate; nothing is ever over quota.
struct GateQuota(Arc<ReadGate>);
impl QuotaStore for GateQuota {
    fn usage(&self, _tenant: &str, _window_secs: Option<u64>) -> (u64, u64) {
        self.0.hit(Read::Usage);
        (0, 0)
    }
    fn usage_many(
        &self,
        _tenants: &[String],
        _window_secs: Option<u64>,
    ) -> std::collections::HashMap<String, (u64, u64)> {
        Default::default()
    }
    fn debit(&self, _tenant: &str, _fuel: u64, _window_secs: Option<u64>) {}
    fn reset(&self) {}
}

/// A store whose attribute and grant reads pass through the [`ReadGate`].
struct ReadStore {
    inner: Arc<dyn Store>,
    gate: Arc<ReadGate>,
}

impl Store for ReadStore {
    fn put_registration(&self, r: &RegistrationRecord) -> std::io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)
    }
    fn discard_writer_temp(&self, pid: u32) -> std::io::Result<()> {
        self.inner.discard_writer_temp(pid)
    }
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn put_data_blob(&self, a: &str, b: &[u8], pin: &crate::store::BlobPin) -> std::io::Result<()> {
        self.inner.put_data_blob(a, b, pin)
    }
    fn release_blob_pins(&self, scope: &str, tree: Option<&str>) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.release_blob_pins(scope, tree)
    }
    fn recount_blob_refs(&self) -> std::io::Result<()> {
        self.inner.recount_blob_refs()
    }
    fn reclaim_unreferenced_blobs(&self) -> std::io::Result<crate::store::Reclaimed> {
        self.inner.reclaim_unreferenced_blobs()
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> std::io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
    }
    fn put_deployment(&self, r: &crate::store::DeploymentRecord) -> std::io::Result<()> {
        self.inner.put_deployment(r)
    }
    fn deployments(&self) -> std::io::Result<Vec<crate::store::DeploymentRecord>> {
        self.inner.deployments()
    }
    fn delete_deployment(&self, r: &str) -> std::io::Result<()> {
        self.inner.delete_deployment(r)
    }
    fn label(&self) -> &'static str {
        self.inner.label()
    }
    fn backend_tag(&self) -> &'static str {
        self.inner.backend_tag()
    }
    fn get_attrs(&self, p: &str) -> std::io::Result<crate::store::Attrs> {
        self.gate.hit(Read::Attrs(p));
        self.inner.get_attrs(p)
    }
    fn grant(&self, id: &str) -> std::io::Result<Option<GrantRecord>> {
        self.gate.hit(Read::Grant);
        self.inner.grant(id)
    }
    fn put_attrs(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        self.inner.put_attrs(p, a)
    }
    fn delete_attrs(&self, p: &str) -> std::io::Result<()> {
        self.inner.delete_attrs(p)
    }
    fn object_cap(&self) -> Option<u64> {
        self.inner.object_cap()
    }
    fn owner_object_count(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_object_count(o)
    }
    fn storage_cap(&self) -> Option<u64> {
        self.inner.storage_cap()
    }
    fn owner_stored_bytes(&self, o: &str) -> std::io::Result<u64> {
        self.inner.owner_stored_bytes(o)
    }
    fn put_attrs_owner_move(&self, p: &str, a: &crate::store::Attrs) -> std::io::Result<()> {
        self.inner.put_attrs_owner_move(p, a)
    }
    fn put_attrs_batch(&self, w: &[(String, crate::store::Attrs)]) -> std::io::Result<()> {
        self.inner.put_attrs_batch(w)
    }
    fn put_delete_batch(&self, w: &[(String, crate::store::Attrs)], d: &[String]) -> std::io::Result<()> {
        self.inner.put_delete_batch(w, d)
    }
    fn recount_owner_objects(&self) -> std::io::Result<()> {
        self.inner.recount_owner_objects()
    }
    fn list_objects(&self) -> std::io::Result<Vec<String>> {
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
    ) -> std::io::Result<crate::store::Probe> {
        self.inner.probe_foreign_descendant(prefix, owner, bound)
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn put_grant(&self, r: &GrantRecord) -> std::io::Result<()> {
        self.inner.put_grant(r)
    }
    fn create_grant_record(
        &self,
        r: &GrantRecord,
        now: u64,
        prune: usize,
        cap: usize,
    ) -> std::io::Result<Option<usize>> {
        self.inner.create_grant_record(r, now, prune, cap)
    }
    fn record_exchange(
        &self,
        id: &str,
        now: u64,
        r: Option<&crate::store::SecretRotation>,
    ) -> std::io::Result<Option<GrantRecord>> {
        self.inner.record_exchange(id, now, r)
    }
    fn consume_client_code(&self, h: &str) -> std::io::Result<Option<GrantRecord>> {
        self.inner.consume_client_code(h)
    }
    fn set_initial_secret(&self, id: &str, now: u64, h: &str) -> std::io::Result<bool> {
        self.inner.set_initial_secret(id, now, h)
    }
    fn patch_grant_fields(
        &self,
        id: &str,
        subject: &str,
        now: u64,
        p: &GrantPatch,
    ) -> std::io::Result<Option<GrantRecord>> {
        self.inner.patch_grant_fields(id, subject, now, p)
    }
    fn grants(&self) -> std::io::Result<Vec<GrantRecord>> {
        self.inner.grants()
    }
    fn delete_grant(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_grant(id)
    }
    fn grants_of_subject(&self, s: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.inner.grants_of_subject(s)
    }
    fn exchanged_grants_for_actor(&self, a: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.inner.exchanged_grants_for_actor(a)
    }
    fn grants_for_actor(&self, a: &str) -> std::io::Result<Vec<GrantRecord>> {
        self.inner.grants_for_actor(a)
    }
    fn wipe_all(&self) -> std::io::Result<()> {
        self.inner.wipe_all()
    }
    fn page_token_key(&self, fresh: &[u8; 32]) -> std::io::Result<zeroize::Zeroizing<[u8; 32]>> {
        self.inner.page_token_key(fresh)
    }
    fn load_page_token_key(&self) -> std::io::Result<Option<zeroize::Zeroizing<[u8; 32]>>> {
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
    fn checkpoint(&self, dest: &std::path::Path) -> std::io::Result<()> {
        self.inner.checkpoint(dest)
    }
}

pub(super) struct RFx {
    pub(super) st: Arc<AppState>,
    pub(super) exec: Arc<WasmtimeExecutor>,
    inner: Arc<dyn Store>,
    pub(super) gate: Arc<ReadGate>,
    pub(super) tok: String,
    _dir: Option<tempfile::TempDir>,
}

/// A host state whose store (and, when `gate_quota`, quota ledger) reads go through the gate.
/// `limiter` replaces the blocking-read limiter when given.
pub(super) fn rfx(leg: &str, runner: &str, limiter: Option<ReadLimiter>, gate_quota: bool) -> RFx {
    let (inner, dir): (Arc<dyn Store>, Option<tempfile::TempDir>) = match leg {
        "mem" => (Arc::new(MemStore::new()), None),
        _ => {
            let d = tempfile::tempdir().expect("tempdir");
            (Arc::new(FsStore::open(d.path()).expect("FsStore")), Some(d))
        }
    };
    let gate = ReadGate::new();
    let store: Arc<dyn Store> = Arc::new(ReadStore { inner: inner.clone(), gate: gate.clone() });
    let coord = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let quotas = if gate_quota {
        Arc::new(Quotas::for_test_with_backend(None, Arc::new(GateQuota(gate.clone()))))
    } else {
        Arc::new(Quotas::from_env())
    };
    let exec = Arc::new(
        WasmtimeExecutor::with_backends(store.clone(), coord.clone(), quotas, crate::wasm_exec::StoreRole::Server)
            .expect("executor"),
    );
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord;
    st.regs = Arc::new(RegState::new(store, true, 10, 32, 32, 1000));
    if let Some(l) = limiter {
        st.read_limiter = Arc::new(l);
    }
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    RFx { st: Arc::new(st), exec, inner, gate, tok: token("alice"), _dir: dir }
}

pub(super) async fn raw_h(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ct: Option<&str>,
    body: &str,
) -> (StatusCode, HeaderMap, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (s, h) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (s, h, String::from_utf8_lossy(&bytes).to_string())
}

async fn deploy_tick(st: &Arc<AppState>, tok: &str, root: &str) {
    let src = r#"function invoke(i){ return "1"; }"#;
    let (s, b) = raw(
        st,
        "POST",
        &format!("/act/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
        tok,
        Some("text/javascript"),
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b}");
}

async fn create_schedule(st: &Arc<AppState>, tok: &str, root: &str) -> String {
    let (s, b) = raw(
        st,
        "POST",
        "/act/schedules",
        tok,
        Some("application/json"),
        &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b}");
    serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string()
}

impl RFx {
    /// A deployed `tick` verb and a topic object, both written before any gate is armed.
    async fn with_topic(&self) -> (String, String) {
        let n = uniq();
        let (root, topic) = (format!("rd{n}"), format!("bellrd{n}/1"));
        deploy_tick(&self.st, &self.tok, &root).await;
        let (s, b) =
            raw(&self.st, "PUT", &format!("/act/{topic}"), &self.tok, Some("application/json"), r#"{"k":"v0"}"#).await;
        assert!(s.is_success(), "PUT {topic}: {b}");
        (root, topic)
    }

    async fn post_subscription(&self, root: &str, topic: &str) -> (StatusCode, HeaderMap, String) {
        raw_h(
            &self.st,
            "POST",
            "/act/subscriptions",
            &self.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
        )
        .await
    }

    fn event(topic: &str) -> crate::events::Event {
        let n = uniq();
        crate::events::Event {
            seq: (n % 1_000_000_000) as u64 + 1,
            topic: topic.into(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        }
    }
}

/// Run `op` while the armed gate holds a read, with an unrelated task on the same runtime that must
/// still get to run. Asserts the hold was reached (so a changed route or name cannot turn this into a
/// vacuous pass) and that the probe, not the timeout, released it.
async fn held<T: Send + 'static>(gate: &Arc<ReadGate>, what: &str, op: impl Future<Output = T> + Send + 'static) -> T {
    let _release = ReleaseReads(gate.clone());
    let started = Instant::now();
    let probe = tokio::spawn({
        let g = gate.clone();
        async move {
            // Released on entry, never on a timer: a timer could fire before the read is reached.
            let deadline = Instant::now() + HOLD + Duration::from_secs(1);
            while g.entered() == 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            g.release();
        }
    });
    let op = tokio::spawn(op);
    let out = tokio::time::timeout(Duration::from_secs(30), op)
        .await
        .unwrap_or_else(|_| panic!("{what}: the operation never finished"))
        .expect("operation task");
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .unwrap_or_else(|_| panic!("{what}: the probe never ran"))
        .expect("probe task");
    assert!(gate.entered() >= 1, "{what}: no read reached the hold (the intercept did not fire)");
    assert!(
        !gate.timed_out.load(Ordering::SeqCst),
        "{what}: unrelated task did not complete within {HOLD:?} while a store read was blocked (the read parked the runtime thread; elapsed {:?})",
        started.elapsed()
    );
    out
}

/// A limiter with one node permit and one anonymous share slot that gives up quickly.
fn one_permit_limiter() -> ReadLimiter {
    ReadLimiter::new(Some(1), Some(1), Duration::from_millis(200))
}

/// A: the topic-readability reads of a subscription create.
#[tokio::test]
async fn a_subscription_create_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, None, false);
        let (root, topic) = f.with_topic().await;
        f.gate.arm_attrs(&topic, true);
        let (st, tok, t2) = (f.st.clone(), f.tok.clone(), topic.clone());
        let (s, b) = held(&f.gate, &format!("[{leg}] subscription create"), async move {
            let (s, _, b) = raw_h(
                &st,
                "POST",
                "/act/subscriptions",
                &tok,
                Some("application/json"),
                &format!(r#"{{"target":"{root}:tick","topic":"{t2}","event":"onChange"}}"#),
            )
            .await;
            (s, b)
        })
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
    }
}

/// A: with every read permit taken, a create answers 503 before it reads anything; with the permit
/// back it is created.
#[tokio::test]
async fn a_subscription_create_with_the_read_limiter_full_is_refused_before_any_read() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, Some(one_permit_limiter()), false);
        let (root, topic) = f.with_topic().await;
        f.gate.arm_attrs(&topic, false);
        let permit = f.st.read_limiter.acquire_waiting(false).await;
        // Bounded: a create that waits for the held permit instead of refusing fails here, not by hanging.
        let (s, h, b) = tokio::time::timeout(Duration::from_secs(10), f.post_subscription(&root, &topic))
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the create waited for a read permit instead of answering 503"));
        assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE, "[{leg}] a create with no read permit free is 503: {b}");
        assert!(b.contains("unavailable"), "[{leg}] the problem is `unavailable`: {b}");
        assert_eq!(h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "[{leg}] Retry-After: 1");
        assert_eq!(f.gate.entered(), 0, "[{leg}] the topic was read although the create was refused");
        drop(permit);
        let (s, _, b) = f.post_subscription(&root, &topic).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] with a permit free the create succeeds: {b}");
        assert!(f.gate.entered() >= 1, "[{leg}] the create read the topic (the intercept fired)");
    }
}

/// B: the read gate of a subscription delivery.
#[tokio::test]
async fn a_subscription_delivery_gate_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, None, false);
        let (root, topic) = f.with_topic().await;
        let (s, _, b) = f.post_subscription(&root, &topic).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        f.gate.arm_attrs(&topic, true);
        let st = f.st.clone();
        let ev = RFx::event(&topic);
        let delivered = held(&f.gate, &format!("[{leg}] subscription delivery"), async move {
            let d = crate::registrations::deliver_event(&st, &ev).await;
            st.regs.firings_idle().await;
            d
        })
        .await;
        assert_eq!(delivered, 1, "[{leg}] the event was delivered");
    }
}

/// B: a delivery with every read permit taken waits for one: it is neither refused nor skipped.
#[tokio::test]
async fn a_subscription_delivery_waits_for_a_read_permit() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, Some(one_permit_limiter()), false);
        let (root, topic) = f.with_topic().await;
        let (s, _, b) = f.post_subscription(&root, &topic).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        f.gate.arm_attrs(&topic, false);
        let permit = f.st.read_limiter.acquire_waiting(false).await;
        let (st, ev) = (f.st.clone(), RFx::event(&topic));
        let delivery = tokio::spawn(async move {
            let d = crate::registrations::deliver_event(&st, &ev).await;
            st.regs.firings_idle().await;
            d
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            !delivery.is_finished(),
            "[{leg}] the delivery finished while every read permit was taken (it did not wait for one)"
        );
        assert_eq!(f.gate.entered(), 0, "[{leg}] the delivery read the topic before it held a permit");
        drop(permit);
        let delivered = tokio::time::timeout(Duration::from_secs(30), delivery)
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the delivery never finished after the permit came back"))
            .expect("delivery task");
        assert_eq!(delivered, 1, "[{leg}] the delivery went out once a permit was free");
        assert!(f.gate.entered() >= 1, "[{leg}] the delivery read the topic (the intercept fired)");
    }
}

/// C: a firing that follows a grant reads the grant before its hop.
#[tokio::test]
async fn a_firing_grant_read_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, None, false);
        let root = format!("grt{}", uniq());
        deploy_tick(&f.st, &f.tok, &root).await;
        let id = create_schedule(&f.st, &f.tok, &root).await;
        // Follows a grant (a missing one reads as dead, which still reads the store).
        f.st.regs.test_update(&id, |r| r.grant = Some(format!("gr{}", uniq())));
        let t0 = crate::store::now_unix() + 30;
        f.gate.arm_grants();
        let st = f.st.clone();
        held(&f.gate, &format!("[{leg}] firing grant read"), async move {
            crate::registrations::fire_due_schedules(&st, t0 + 10).await;
            st.regs.firings_idle().await;
        })
        .await;
        assert!(f.inner.registrations().unwrap().iter().any(|r| r.id == id), "[{leg}] the schedule is still stored");
    }
}

/// C: a firing reads the registrant's quota ledger before its hop.
#[tokio::test]
async fn a_firing_quota_read_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, None, true);
        let root = format!("qta{}", uniq());
        deploy_tick(&f.st, &f.tok, &root).await;
        create_schedule(&f.st, &f.tok, &root).await;
        let t0 = crate::store::now_unix() + 30;
        f.gate.arm_usage();
        let st = f.st.clone();
        let fired = held(&f.gate, &format!("[{leg}] firing quota read"), async move {
            let n = crate::registrations::fire_due_schedules(&st, t0 + 10).await;
            st.regs.firings_idle().await;
            n
        })
        .await;
        assert_eq!(fired, 1, "[{leg}] the due schedule fired");
    }
}

/// How long the reads of a held-write cell may take. Longer than the release delay plus a loaded box,
/// shorter than the write's own hold, so a read parked behind the write on the runtime thread fails.
const READ_BOUND: Duration = Duration::from_secs(3);

/// D: with a registration write held (it holds the writer mutex), a read of the live
/// table must leave the runtime free for a task that releases the write.
async fn read_behind_a_held_write(item: bool) {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        {
            let what = format!("[{leg}] {}", if item { "GET item" } else { "GET list" });
            let f = fx(leg, &runner, 32);
            let root = format!("hld{}", uniq());
            deploy_tick(&f.st, &f.tok, &root).await;
            let id = create_schedule(&f.st, &f.tok, &root).await;
            f.gate.arm(0, 1);
            let _release = ReleaseOnDrop(f.gate.clone());
            let create = tokio::spawn({
                let (st, tok, root) = (f.st.clone(), f.tok.clone(), root.clone());
                async move { create_schedule(&st, &tok, &root).await }
            });
            let deadline = Instant::now() + Duration::from_secs(10);
            while f.gate.entered() == 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            assert!(
                f.gate.entered() >= 1,
                "{what}: the registration write never reached the hold (the intercept did not fire)"
            );
            let started = Instant::now();
            let release = tokio::spawn({
                let g = f.gate.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    g.release();
                }
            });
            let uri = if item { format!("/act/schedules/{id}") } else { "/act/schedules".to_string() };
            let read = tokio::spawn({
                let (st, tok) = (f.st.clone(), f.tok.clone());
                async move { raw(&st, "GET", &uri, &tok, None, "").await }
            });
            let (s, b) = tokio::time::timeout(Duration::from_secs(30), read)
                .await
                .unwrap_or_else(|_| panic!("{what}: the read never finished"))
                .expect("read task");
            let took = started.elapsed();
            tokio::time::timeout(Duration::from_secs(5), release)
                .await
                .unwrap_or_else(|_| panic!("{what}: the releasing task never ran"))
                .expect("release task");
            tokio::time::timeout(Duration::from_secs(30), create)
                .await
                .unwrap_or_else(|_| panic!("{what}: the held create never finished"))
                .expect("create task");
            assert_eq!(s, StatusCode::OK, "{what}: {b}");
            assert!(
                took < READ_BOUND,
                "{what}: the read took {took:?} while a registration write was held, so it parked the runtime thread and the task that releases the write could not run"
            );
        }
    }
}

#[tokio::test]
async fn the_registration_list_behind_a_held_write_does_not_park_the_runtime() {
    read_behind_a_held_write(false).await;
}

#[tokio::test]
async fn a_registration_item_behind_a_held_write_does_not_park_the_runtime() {
    read_behind_a_held_write(true).await;
}

/// The target's execute policy names `readers:<acl>`, so the create's execute check reads the store.
/// Returns the acl path; the caller arms the gate on it afterwards.
async fn target_with_readers_policy(f: &RFx, root: &str) -> String {
    let acl = format!("aclrd{}", uniq());
    let (s, b) = raw(&f.st, "PUT", &format!("/act/{acl}"), &f.tok, Some("application/json"), r#"{"k":"v"}"#).await;
    assert!(s.is_success(), "PUT {acl}: {b}");
    let policy = format!(r#"{{"execute":["readers:{acl}","public"]}}"#);
    let (s, b) =
        raw(&f.st, "PUT", &format!("/act/{root}:tick/policy"), &f.tok, Some("application/json"), &policy).await;
    assert!(s.is_success(), "execute policy on {root}:tick: {s} {b}");
    acl
}

async fn post_schedule(st: &Arc<AppState>, tok: &str, root: &str) -> (StatusCode, HeaderMap, String) {
    raw_h(
        st,
        "POST",
        "/act/schedules",
        tok,
        Some("application/json"),
        &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
    )
    .await
}

/// I1: the execute check of a create reads `readers:` matchers; that read must leave the runtime free.
async fn create_execute_check_cell(schedule: bool) {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, None, false);
        let (root, topic) = f.with_topic().await;
        let acl = target_with_readers_policy(&f, &root).await;
        f.gate.arm_attrs(&acl, true);
        let (st, tok) = (f.st.clone(), f.tok.clone());
        let what = format!("[{leg}] {} create execute check", if schedule { "schedule" } else { "subscription" });
        let (s, b) = held(&f.gate, &what, async move {
            let (s, _, b) = if schedule {
                post_schedule(&st, &tok, &root).await
            } else {
                raw_h(
                    &st,
                    "POST",
                    "/act/subscriptions",
                    &tok,
                    Some("application/json"),
                    &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
                )
                .await
            };
            (s, b)
        })
        .await;
        assert_eq!(s, StatusCode::CREATED, "{what}: {b}");
    }
}

#[tokio::test]
async fn a_subscription_create_execute_check_does_not_park_the_runtime() {
    create_execute_check_cell(false).await;
}

#[tokio::test]
async fn a_schedule_create_execute_check_does_not_park_the_runtime() {
    create_execute_check_cell(true).await;
}

/// I1: with every read permit taken, a schedule create is refused 503 before the execute check's read;
/// with the permit back it is created.
#[tokio::test]
async fn a_schedule_create_with_the_read_limiter_full_is_refused_before_any_read() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = rfx(leg, &runner, Some(one_permit_limiter()), false);
        let (root, _topic) = f.with_topic().await;
        let acl = target_with_readers_policy(&f, &root).await;
        f.gate.arm_attrs(&acl, false);
        let permit = f.st.read_limiter.acquire_waiting(false).await;
        let (s, h, b) = tokio::time::timeout(Duration::from_secs(10), post_schedule(&f.st, &f.tok, &root))
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the create waited for a read permit instead of answering 503"));
        assert_eq!(
            s,
            StatusCode::SERVICE_UNAVAILABLE,
            "[{leg}] a schedule create with no read permit free is 503: {b}"
        );
        assert!(b.contains("unavailable"), "[{leg}] the problem is `unavailable`: {b}");
        assert_eq!(h.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "[{leg}] Retry-After: 1");
        assert_eq!(f.gate.entered(), 0, "[{leg}] the execute check read `readers:` although the create was refused");
        drop(permit);
        let (s, _, b) = post_schedule(&f.st, &f.tok, &root).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] with a permit free the create succeeds: {b}");
        assert!(f.gate.entered() >= 1, "[{leg}] the create read the `readers:` object (the intercept fired)");
    }
}

/// How long a sweep, a delivery or an unrelated request may take while a registry writer is parked.
/// Under the writer's own hold (`HOLD`) so a reader parked behind it fails instead of passing late.
const PROBE_LIMIT: Duration = Duration::from_secs(3);

/// Runs `fut` on the test's runtime and asserts it finished inside [`PROBE_LIMIT`]. The clock is read
/// after the fact too: a reader that parks the runtime's only thread stops the timeout from firing.
async fn within<T>(what: &str, fut: impl Future<Output = T>) -> T {
    let t = Instant::now();
    let out = tokio::time::timeout(PROBE_LIMIT, fut)
        .await
        .unwrap_or_else(|_| panic!("{what}: no answer within {PROBE_LIMIT:?} while a registry writer was parked"));
    assert!(
        t.elapsed() < PROBE_LIMIT,
        "{what}: took {:?} while a registry writer was parked (the reader waited for the writer's store write)",
        t.elapsed()
    );
    out
}

/// Waits until the gate holds a write, so the probes run while the registry writer is parked.
async fn until_held(gate: &Arc<crate::tests::registration_blocking_tests::Gate>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while gate.entered() == 0 {
        assert!(
            Instant::now() < deadline,
            "{what}: no registration write reached the hold (the intercept did not fire)"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// One schedule (not yet due), one subscription on a topic, and the topic, all written before any gate is armed.
async fn registry_with_both(f: &crate::tests::registration_blocking_tests::Fx) -> (String, String, String) {
    let n = uniq();
    let (root, topic) = (format!("snap{n}"), format!("bellsnap{n}/1"));
    deploy_tick(&f.st, &f.tok, &root).await;
    let (s, b) = raw(&f.st, "PUT", &format!("/act/{topic}"), &f.tok, Some("application/json"), r#"{"k":"v0"}"#).await;
    assert!(s.is_success(), "PUT {topic}: {b}");
    let (s, _, b) = raw_h(
        &f.st,
        "POST",
        "/act/subscriptions",
        &f.tok,
        Some("application/json"),
        &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "subscription create: {b}");
    let sched = create_schedule(&f.st, &f.tok, &root).await;
    (root, topic, sched)
}

fn snapshot_event(topic: &str) -> crate::events::Event {
    crate::events::Event {
        seq: (uniq() % 1_000_000_000) as u64 + 1,
        topic: topic.into(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    }
}

/// W1: a schedule create parked in its store write. The schedule loop's sweep, the subscription loop's
/// delivery and an unrelated request must all run meanwhile, and the create must still land once released.
#[tokio::test]
async fn registry_readers_run_while_a_create_is_parked_in_its_store_write() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let (root, topic, _sched) = registry_with_both(&f).await;
        f.gate.arm(0, 1);
        let release = ReleaseOnDrop(f.gate.clone());
        let (st, tok, r2) = (f.st.clone(), f.tok.clone(), root.clone());
        let create = tokio::spawn(async move { post_schedule(&st, &tok, &r2).await });
        until_held(&f.gate, &format!("[{leg}] create")).await;

        // Nothing is due at `now = 0`, so the sweep only reads the registry (a due schedule's claim is itself
        // a registry writer and queues behind the create under any fix).
        let swept =
            within(&format!("[{leg}] schedule sweep"), crate::registrations::fire_due_schedules(&f.st, 0)).await;
        assert_eq!(swept, 0, "[{leg}] nothing was due");
        let delivered = within(
            &format!("[{leg}] subscription delivery"),
            crate::registrations::deliver_event(&f.st, &snapshot_event(&topic)),
        )
        .await;
        assert_eq!(delivered, 1, "[{leg}] the delivery saw the stored subscription");
        let (s, _) = within(&format!("[{leg}] GET /healthz"), raw(&f.st, "GET", "/healthz", &f.tok, None, "")).await;
        assert_eq!(s, StatusCode::OK, "[{leg}] /healthz");
        assert!(
            !create.is_finished(),
            "[{leg}] the create answered while its store write was held (the hold ended early)"
        );

        release.0.release();
        let (s, _, b) = tokio::time::timeout(Duration::from_secs(30), create)
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the create never answered"))
            .expect("create task");
        assert_eq!(s, StatusCode::CREATED, "[{leg}] the parked create lands once released: {b}");
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        assert!(f.stored(&id).is_some(), "[{leg}] the created schedule is stored");
        f.st.regs.firings_idle().await;
    }
}

/// W3: a schedule claim parked in the coordinator's write. A subscription delivery must run meanwhile, and
/// the claim must still persist once released.
#[tokio::test]
async fn a_subscription_delivery_runs_while_a_schedule_claim_is_parked() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let (_root, topic, sched) = registry_with_both(&f).await;
        let t0 = crate::store::now_unix() + 30;
        f.gate.arm(0, 1);
        let release = ReleaseOnDrop(f.gate.clone());
        let st = f.st.clone();
        let sweep = tokio::spawn(async move {
            let n = crate::registrations::fire_due_schedules(&st, t0 + 10).await;
            st.regs.firings_idle().await;
            n
        });
        until_held(&f.gate, &format!("[{leg}] claim")).await;

        let delivered = within(
            &format!("[{leg}] subscription delivery"),
            crate::registrations::deliver_event(&f.st, &snapshot_event(&topic)),
        )
        .await;
        assert_eq!(delivered, 1, "[{leg}] the delivery saw the stored subscription");
        assert!(!sweep.is_finished(), "[{leg}] the sweep finished while its claim was held (the hold ended early)");

        release.0.release();
        let fired = tokio::time::timeout(Duration::from_secs(30), sweep)
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the sweep never finished"))
            .expect("sweep task");
        assert_eq!(fired, 1, "[{leg}] the due schedule was claimed and fired once released");
        assert_eq!(
            f.stored(&sched).expect("the schedule is stored").last_fired_unix,
            t0 + 10,
            "[{leg}] the claim persisted"
        );
    }
}
