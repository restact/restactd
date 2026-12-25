//! restact#1695: a registration's store write must not park a runtime thread.
//!
//! Every cell runs on a runtime with one thread (or two, for the cap race) and wraps the registry's
//! store in one whose `put_registration` / `delete_registration` hold until a probe releases them.
//! The probe is an unrelated task that waits until a write is provably held and then releases it. A
//! write that parks the runtime thread can never let the probe run, so it sits out its whole hold and
//! the cell fails with the stall named; a write on the blocking pool lets the probe release it at once.
//!
//! Needs the JS runner (targets are JavaScript): skips with a note when absent, panics when
//! `RESTACT_REQUIRE_JS=1`. The cells run on the in-memory and the filesystem store.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::InProcessCoordinator;
use crate::registrations::RegState;
use crate::store::{FsStore, GrantPatch, GrantRecord, MemStore, RegistrationRecord, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::WasmtimeExecutor;

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// How long a held write waits for its probe. Long enough that a loaded box never trips it on a
/// correct host, short enough that a red run ends quickly.
const HOLD: Duration = Duration::from_secs(4);

pub(super) fn have_runner() -> Option<String> {
    let p = std::env::var("RESTACT_JS_RUNNER_WASM")
        .ok()
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL));
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}", p.display());
    }
    eprintln!("  (skip) js-runner unavailable");
    None
}

/// Holds registration writes while armed. The first `skip` writes pass, the next `blocks` wait for
/// `release` (or `HOLD`); later writes pass. It also counts every write, in lock order, and records
/// where each `put_registration` fell, for the cells that count writes ahead of a caller.
pub(super) struct Gate {
    delay_ms: AtomicUsize,
    armed: AtomicBool,
    skip: AtomicUsize,
    blocks: AtomicUsize,
    entered: AtomicUsize,
    timed_out: AtomicBool,
    released: Mutex<bool>,
    cv: Condvar,
    /// Registration writes that have reached the store, in the order they held the registry lock.
    writes: AtomicUsize,
    /// Each `put_registration`'s owner (creates, claims and firing outcomes) and how many writes reached
    /// the store before it.
    puts: Mutex<Vec<(String, usize)>>,
}

impl Gate {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Gate {
            delay_ms: AtomicUsize::new(0),
            armed: AtomicBool::new(false),
            skip: AtomicUsize::new(0),
            blocks: AtomicUsize::new(0),
            entered: AtomicUsize::new(0),
            timed_out: AtomicBool::new(false),
            released: Mutex::new(false),
            cv: Condvar::new(),
            writes: AtomicUsize::new(0),
            puts: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn arm(&self, skip: usize, blocks: usize) {
        self.skip.store(skip, Ordering::SeqCst);
        self.blocks.store(blocks, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    /// Every registration write sleeps this long (0 = none), armed or not.
    pub(super) fn set_delay(&self, d: Duration) {
        self.delay_ms.store(d.as_millis() as usize, Ordering::SeqCst);
    }

    fn hit(&self) {
        let d = self.delay_ms.load(Ordering::SeqCst);
        if d > 0 {
            std::thread::sleep(Duration::from_millis(d as u64));
        }
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        if self.skip.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            return;
        }
        if self.blocks.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_err() {
            return;
        }
        self.entered.fetch_add(1, Ordering::SeqCst);
        let g = self.released.lock().unwrap();
        let (_g, res) = self.cv.wait_timeout_while(g, HOLD, |released| !*released).unwrap();
        if res.timed_out() {
            self.timed_out.store(true, Ordering::SeqCst);
        }
    }

    pub(super) fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }

    pub(super) fn entered(&self) -> usize {
        self.entered.load(Ordering::SeqCst)
    }

    /// Counts a write that reached the store; a `put_registration` (owner set) also records its place.
    fn note(&self, owner: Option<&str>) {
        let n = self.writes.fetch_add(1, Ordering::SeqCst);
        if let Some(o) = owner {
            self.puts.lock().unwrap().push((o.to_string(), n));
        }
    }

    /// Registration writes that have reached the store so far.
    pub(super) fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// How many writes reached the store before `owner`'s first record write at or after write `since`.
    pub(super) fn first_put_since(&self, owner: &str, since: usize) -> Option<usize> {
        self.puts.lock().unwrap().iter().find(|(o, n)| o == owner && *n >= since).map(|(_, n)| *n)
    }
}

/// Releases a held write on drop, so a failing cell never leaves a thread waiting out `HOLD`.
pub(super) struct ReleaseOnDrop(pub(super) Arc<Gate>);
impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A store whose registration writes pass through the [`Gate`].
struct BlockStore {
    inner: Arc<dyn Store>,
    gate: Arc<Gate>,
}

impl Store for BlockStore {
    fn put_registration(&self, r: &RegistrationRecord) -> std::io::Result<()> {
        self.gate.hit();
        self.gate.note(Some(&r.owner));
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.gate.hit();
        self.gate.note(Some(&r.owner));
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<RegistrationRecord>> {
        self.inner.registrations()
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.gate.hit();
        self.gate.note(None);
        self.inner.delete_registration(id)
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
    fn discard_writer_temp(&self, pid: u32) -> std::io::Result<()> {
        self.inner.discard_writer_temp(pid)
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
        self.inner.get_attrs(p)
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

pub(super) struct Fx {
    pub(super) st: Arc<AppState>,
    pub(super) inner: Arc<dyn Store>,
    pub(super) gate: Arc<Gate>,
    pub(super) tok: String,
    _dir: Option<tempfile::TempDir>,
}

/// A host state whose registry AND coordinator write through the gated store, so a schedule claim
/// (the coordinator's write) is held too.
pub(super) fn fx(leg: &str, runner: &str, max_schedules: usize) -> Fx {
    fx_with_cap(leg, runner, max_schedules, Some(4))
}

/// `fx` with the per-principal registration-write cap set (`None` = uncapped).
pub(super) fn fx_with_cap(leg: &str, runner: &str, max_schedules: usize, write_cap: Option<u32>) -> Fx {
    let (inner, dir): (Arc<dyn Store>, Option<tempfile::TempDir>) = match leg {
        "mem" => (Arc::new(MemStore::new()), None),
        _ => {
            let d = tempfile::tempdir().expect("tempdir");
            (Arc::new(FsStore::open(d.path()).expect("FsStore")), Some(d))
        }
    };
    let gate = Gate::new();
    let store: Arc<dyn Store> = Arc::new(BlockStore { inner: inner.clone(), gate: gate.clone() });
    let coord = Arc::new(InProcessCoordinator::new(store.clone()).expect("coordinator"));
    let exec = WasmtimeExecutor::with_backends(
        store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.coordinator = coord;
    st.regs = Arc::new(RegState::new(store, true, 10, max_schedules, 32, 1000).with_write_cap(write_cap));
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    Fx { st: Arc::new(st), inner, gate, tok: token("alice"), _dir: dir }
}

pub(super) async fn raw(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    tok: &str,
    ct: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {tok}"));
    if let Some(ct) = ct {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let s = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (s, String::from_utf8_lossy(&bytes).to_string())
}

pub(super) fn uniq() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

impl Fx {
    async fn deploy_tick(&self, root: &str) {
        let src = r#"function invoke(i){ return "1"; }"#;
        let (s, b) = raw(
            &self.st,
            "POST",
            &format!("/act/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
            &self.tok,
            Some("text/javascript"),
            src,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b}");
    }

    async fn post_schedule(&self, root: &str) -> (StatusCode, String) {
        raw(
            &self.st,
            "POST",
            "/act/schedules",
            &self.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
        )
        .await
    }

    /// Create a schedule before the gate is armed; returns its id.
    async fn schedule(&self, root: &str) -> String {
        self.deploy_tick(root).await;
        let (s, b) = self.post_schedule(root).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string()
    }

    pub(super) fn stored(&self, id: &str) -> Option<RegistrationRecord> {
        self.inner.registrations().unwrap().into_iter().find(|r| r.id == id)
    }
}

/// Run `op` while the armed gate holds a registration write, with an unrelated task on the same
/// runtime that must still get to run. Asserts the hold was reached (so a changed route or name
/// cannot turn this into a vacuous pass) and that the probe, not the timeout, released it.
async fn held<T: Send + 'static>(gate: &Arc<Gate>, what: &str, op: impl Future<Output = T> + Send + 'static) -> T {
    let _release = ReleaseOnDrop(gate.clone());
    let started = Instant::now();
    let probe = tokio::spawn({
        let g = gate.clone();
        async move {
            // Released on entry, never on a timer: a timer could fire before the write is reached
            // (the outcome cells run a verb first) and let a runtime-thread write through.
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
    assert!(gate.entered() >= 1, "{what}: no registration write reached the hold (the intercept did not fire)");
    assert!(
        !gate.timed_out.load(Ordering::SeqCst),
        "{what}: unrelated task did not complete within {HOLD:?} while a registration write was blocked (the write parked the runtime thread; elapsed {:?})",
        started.elapsed()
    );
    out
}

pub(super) const LEGS: [&str; 2] = ["mem", "fs"];

/// The schedule claim in `fire_due_schedules`: the coordinator's write, under the writer mutex.
#[tokio::test]
async fn a_schedule_claim_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let id = f.schedule(&format!("clm{}", uniq())).await;
        let t0 = crate::store::now_unix() + 30;
        f.gate.arm(0, 1);
        let st = f.st.clone();
        let fired = held(&f.gate, &format!("[{leg}] schedule claim"), async move {
            let n = crate::registrations::fire_due_schedules(&st, t0 + 10).await;
            st.regs.firings_idle().await;
            n
        })
        .await;
        assert_eq!(fired, 1, "[{leg}] the due schedule was claimed and fired");
        assert_eq!(
            f.stored(&id).expect("the schedule is stored").last_fired_unix,
            t0 + 10,
            "[{leg}] the claim persisted"
        );
        assert_eq!(f.st.regs.snapshot()[&id].last_fired_unix, t0 + 10, "[{leg}] the claim reached the live table");
    }
}

/// `record_outcome` from a schedule firing (the claim's write passes, the outcome's is held).
#[tokio::test]
async fn a_schedule_outcome_write_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let id = f.schedule(&format!("out{}", uniq())).await;
        let t0 = crate::store::now_unix() + 30;
        f.gate.arm(1, 1);
        let st = f.st.clone();
        held(&f.gate, &format!("[{leg}] schedule outcome"), async move {
            crate::registrations::fire_due_schedules(&st, t0 + 10).await;
            st.regs.firings_idle().await;
        })
        .await;
        assert!(f.stored(&id).expect("stored").outcome.last.is_some(), "[{leg}] the outcome was persisted");
        assert!(f.st.regs.snapshot()[&id].outcome.last.is_some(), "[{leg}] the outcome reached the live table");
    }
}

/// `record_outcome` from a subscription delivery (Fs and Mem write no claim, so the first write is the outcome).
#[tokio::test]
async fn a_subscription_outcome_write_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let n = uniq();
        let (root, topic) = (format!("sub{n}"), format!("bellsub{n}/1"));
        f.deploy_tick(&root).await;
        let (s, b) =
            raw(&f.st, "PUT", &format!("/act/{topic}"), &f.tok, Some("application/json"), r#"{"k":"v0"}"#).await;
        assert!(s.is_success(), "[{leg}] PUT {topic}: {b}");
        let (s, b) = raw(
            &f.st,
            "POST",
            "/act/subscriptions",
            &f.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        f.gate.arm(0, 1);
        let st = f.st.clone();
        let ev = crate::events::Event {
            seq: (n % 1_000_000_000) as u64 + 1,
            topic,
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        let delivered = held(&f.gate, &format!("[{leg}] subscription outcome"), async move {
            let d = crate::registrations::deliver_event(&st, &ev).await;
            st.regs.firings_idle().await;
            d
        })
        .await;
        assert_eq!(delivered, 1, "[{leg}] the event was delivered");
        assert!(f.stored(&id).expect("stored").outcome.last.is_some(), "[{leg}] the outcome was persisted");
    }
}

/// Registration create over HTTP.
#[tokio::test]
async fn a_registration_create_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let root = format!("crt{}", uniq());
        f.deploy_tick(&root).await;
        f.gate.arm(0, 1);
        let fx_st = f.st.clone();
        let tok = f.tok.clone();
        let (s, b) = held(&f.gate, &format!("[{leg}] create"), async move {
            raw(
                &fx_st,
                "POST",
                "/act/schedules",
                &tok,
                Some("application/json"),
                &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
            )
            .await
        })
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] {b}");
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        assert!(f.stored(&id).is_some(), "[{leg}] the created schedule is stored");
        assert!(f.st.regs.snapshot().contains_key(&id), "[{leg}] the created schedule is live");
    }
}

/// Registration DELETE over HTTP: the store delete runs under the writer mutex.
#[tokio::test]
async fn a_registration_delete_does_not_park_the_runtime() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        let f = fx(leg, &runner, 32);
        let id = f.schedule(&format!("del{}", uniq())).await;
        f.gate.arm(0, 1);
        let (st, tok, uri) = (f.st.clone(), f.tok.clone(), format!("/act/schedules/{id}"));
        let (s, b) =
            held(&f.gate, &format!("[{leg}] delete"), async move { raw(&st, "DELETE", &uri, &tok, None, "").await })
                .await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{leg}] {b}");
        assert!(f.stored(&id).is_none(), "[{leg}] the deleted schedule left the store");
        assert!(!f.st.regs.snapshot().contains_key(&id), "[{leg}] the deleted schedule left the live table");
    }
}

/// A principal one below its cap sends two creates at once; the first one's write is held while
/// the second checks the count. At most one may be created and the count may not pass the cap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_creates_at_the_cap_cannot_exceed_it() {
    let Some(runner) = have_runner() else { return };
    const CAP: usize = 2;
    for leg in LEGS {
        let f = fx(leg, &runner, CAP);
        let root = format!("cap{}", uniq());
        f.deploy_tick(&root).await;
        let (s, b) = f.post_schedule(&root).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] the first create: {b}");
        f.gate.arm(0, 1);
        let _release = ReleaseOnDrop(f.gate.clone());
        let create = |st: Arc<AppState>, tok: String, root: String| {
            tokio::spawn(async move {
                raw(
                    &st,
                    "POST",
                    "/act/schedules",
                    &tok,
                    Some("application/json"),
                    &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
                )
                .await
                .0
            })
        };
        let a = create(f.st.clone(), f.tok.clone(), root.clone());
        let deadline = Instant::now() + Duration::from_secs(3);
        while f.gate.entered() == 0 {
            assert!(
                Instant::now() < deadline,
                "[{leg}] the first create never reached its write (the intercept did not fire)"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut b = create(f.st.clone(), f.tok.clone(), root.clone());
        // The second create either finishes (refused, or on a regressed host created) before the
        // held write goes, or is still waiting behind it; either way the held write is then released.
        let early = tokio::time::timeout(Duration::from_millis(300), &mut b).await.ok();
        f.gate.release();
        let bound = Duration::from_secs(30);
        let sa = tokio::time::timeout(bound, a)
            .await
            .unwrap_or_else(|_| panic!("[{leg}] the first create never finished"))
            .unwrap();
        let sb = match early {
            Some(r) => r.unwrap(),
            None => tokio::time::timeout(bound, b)
                .await
                .unwrap_or_else(|_| panic!("[{leg}] the second create never finished"))
                .unwrap(),
        };
        let created = [sa, sb].iter().filter(|s| **s == StatusCode::CREATED).count();
        let live = f.st.regs.snapshot().values().filter(|r| r.kind == "schedule").count();
        let stored = f.inner.registrations().unwrap().len();
        assert!(created <= 1, "[{leg}] both concurrent creates succeeded at cap minus one: {sa} and {sb}");
        assert!(live <= CAP && stored <= CAP, "[{leg}] the cap of {CAP} was exceeded: live {live}, stored {stored}");
    }
}

/// A create at its owner's cap is refused from the snapshot, before the writer mutex: with a writer parked
/// holding it, a flood of refused creates must still be answered, and another tenant's read must still get
/// through. A refusal that took the writer mutex would queue behind the parked writer, so it would never answer.
// The held writer mutex is the cell: it stands for a writer parked in its store call on the same thread.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn creates_over_the_cap_never_wait_on_the_registry_writer() {
    let Some(runner) = have_runner() else { return };
    for leg in LEGS {
        // The write cap is off so the refusal tested is the per-owner count cap's.
        let f = fx_with_cap(leg, &runner, 1, None);
        let root = format!("ovr{}", uniq());
        f.deploy_tick(&root).await;
        let (s, b) = f.post_schedule(&root).await;
        assert_eq!(s, StatusCode::CREATED, "[{leg}] the create that fills the cap: {b}");
        let bound = Duration::from_secs(5);
        let writer = f.st.regs.test_hold_writer();
        let flood: Vec<_> = (0..4)
            .map(|_| {
                let (st, tok, root) = (f.st.clone(), f.tok.clone(), root.clone());
                tokio::spawn(async move {
                    raw(
                        &st,
                        "POST",
                        "/act/schedules",
                        &tok,
                        Some("application/json"),
                        &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
                    )
                    .await
                    .0
                })
            })
            .collect();
        for c in flood {
            let s = tokio::time::timeout(bound, c)
                .await
                .unwrap_or_else(|_| panic!("[{leg}] a create over the cap waited for the writer mutex"))
                .unwrap();
            assert_eq!(s, StatusCode::TOO_MANY_REQUESTS, "[{leg}] a create over the cap is refused");
        }
        let (s, b) = tokio::time::timeout(bound, raw(&f.st, "GET", "/act/schedules", &token("bob"), None, ""))
            .await
            .unwrap_or_else(|_| panic!("[{leg}] another tenant's read did not answer"));
        assert_eq!(s, StatusCode::OK, "[{leg}] {b}");
        drop(writer);
        assert_eq!(f.inner.registrations().unwrap().len(), 1, "[{leg}] the refusals stored nothing");
    }
}
