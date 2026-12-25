//! restact#609: once `DELETE /act/schedules/{id}` answers 204, the schedule never fires again, in
//! memory, in the store, or after a restart.
//!
//! Two races. A schedule deleted while its firing is QUEUED: the sweep claims both due schedules
//! before any firing runs, and the first firing's object write lock (the coordinator's `with_locks`) is the hold
//! point where a wrapper DELETEs the other, already claimed, schedule over the real HTTP handler;
//! the run-time presence re-check in `fire` must keep its target from running. And a schedule
//! deleted (or reset away) BEFORE ITS CLAIM: a `#[cfg(test)]` hook in the sweep, awaited between
//! two claims outside every lock, does the delete or the reset, and the claim-time presence
//! re-check must skip the schedule with no row written.
//!
//! Needs the JS runner (target verbs are JavaScript): skips with a note when absent, panics when
//! `RESTACT_REQUIRE_JS=1`. The PostgreSQL leg runs when `RESTACT_DATABASE_URL` is set.
//!
//! The reset test covers the same rule for the operator reset: once it returns, nothing that
//! existed before it fires again or comes back on a restart. The registry's store handle is a
//! wrapper that parks the reset after its last row delete, so the sweep's next claim lands in the
//! gap before the live table is cleared.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::registrations::RegState;
use crate::store::{FsStore, GrantPatch, GrantRecord, MemStore, RegistrationRecord, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::wasm_exec::{InvokeError, WasmtimeExecutor};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn have_runner() -> Option<String> {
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

/// Delegates to a real coordinator. Remembers which schedule was claimed first (the one that fires first); once armed, the
/// first object write lock (`with_locks`) taken after a claim deletes the OTHER schedule over HTTP (the hold point).
struct HoldCoord {
    inner: Arc<dyn Coordinator>,
    state: OnceLock<Weak<AppState>>,
    token: String,
    ids: Mutex<Vec<String>>,
    last_claimed: Mutex<Option<String>>,
    /// Every claim won, in order.
    claims: Mutex<Vec<String>>,
    armed: AtomicBool,
    /// Calls to the sweep hook so far, and what the second one does.
    sweep_calls: AtomicUsize,
    sweep_action: Mutex<Option<SweepAction>>,
    /// The id the hook deleted and the status its DELETE answered.
    deleted: Mutex<Option<(String, StatusCode)>>,
    release: Mutex<Option<Sender<()>>>,
    reset_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// What the sweep hook does on its second call, before the sweep claims that schedule.
enum SweepAction {
    /// DELETE the schedule about to be claimed.
    Delete,
    /// Run the registry reset to its park point.
    Reset(ResetPlan),
}

struct ResetPlan {
    parked: Receiver<()>,
    release: Sender<()>,
}

impl HoldCoord {
    /// The sweep hook: on its second call (the first schedule is claimed and queued; this one is
    /// not yet claimed) run the armed action.
    async fn on_sweep(self: Arc<Self>, id: String) {
        if self.sweep_calls.fetch_add(1, Ordering::SeqCst) != 1 {
            return;
        }
        let Some(action) = self.sweep_action.lock().unwrap().take() else { return };
        let st = self.state.get().and_then(Weak::upgrade).expect("state wired");
        // The first firing runs to its end first, so the second claim is the only thing left to race.
        st.regs.firings_idle().await;
        match action {
            SweepAction::Delete => {
                let status = self.delete_over_http(st, &id);
                *self.deleted.lock().unwrap() = Some((id, status));
            }
            SweepAction::Reset(plan) => {
                *self.release.lock().unwrap() = Some(plan.release);
                let st2 = st.clone();
                *self.reset_thread.lock().unwrap() = Some(std::thread::spawn(move || st2.regs.clear()));
                plan.parked
                    .recv_timeout(Duration::from_secs(10))
                    .expect("the reset reached its park after the last row delete");
                // The sweep's claim now blocks on the writer mutex the parked reset holds; let the reset
                // go once it has had time to get there.
                let rel = self.release.lock().unwrap().take();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    if let Some(tx) = rel {
                        tx.send(()).ok();
                    }
                });
            }
        }
    }

    fn delete_over_http(&self, st: Arc<AppState>, victim: &str) -> StatusCode {
        let tok = self.token.clone();
        let uri = format!("/act/schedules/{victim}");
        // Own thread + runtime: the caller may be on a current-thread runtime.
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let req = Request::builder()
                    .method("DELETE")
                    .uri(uri)
                    .header(header::AUTHORIZATION, format!("Bearer {tok}"))
                    .body(Body::empty())
                    .unwrap();
                crate::build_router(st, Vec::new()).oneshot(req).await.unwrap().status()
            })
        })
        .join()
        .expect("delete thread")
    }

    fn hold(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(claimed) = self.last_claimed.lock().unwrap().clone() else { return };
        let Some(victim) = self.ids.lock().unwrap().iter().find(|i| **i != claimed).cloned() else { return };
        // The sweep claims on the blocking pool and yields between claims, so the first firing can
        // reach this point before the victim's claim: wait for it, or the DELETE lands before the claim.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !self.claims.lock().unwrap().contains(&victim) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let st = self.state.get().and_then(Weak::upgrade).expect("state wired");
        let status = self.delete_over_http(st, &victim);
        *self.deleted.lock().unwrap() = Some((victim, status));
    }
}

impl Coordinator for HoldCoord {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        self.inner.lock_for(key)
    }
    fn stripe_of(&self, key: &str) -> usize {
        self.inner.stripe_of(key)
    }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.hold();
        self.inner.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<Option<u64>> {
        let won = self.inner.claim_schedule(rec, prev)?;
        if won.is_some() {
            // The FIRST claim: claims precede firings, and the first claimed is the one firing
            // (and holding its object write lock) when the hold point runs, so the victim is the other.
            self.last_claimed.lock().unwrap().get_or_insert_with(|| rec.id.clone());
            self.claims.lock().unwrap().push(rec.id.clone());
            if let Some(tx) = self.release.lock().unwrap().take() {
                tx.send(()).ok();
            }
        }
        Ok(won)
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool {
        self.inner.claim_subscription_fire(id, seq)
    }
    fn notify_registry_change(&self, route: &str) {
        self.inner.notify_registry_change(route)
    }
    fn notify_registration_change(&self) {
        self.inner.notify_registration_change()
    }
}

/// A store handle for the registry that parks a caller after its Nth `delete_registration`
/// (once armed), until released or a timeout passes. The timeout keeps a correct implementation,
/// where the park holds the writer mutex the sweep needs, from deadlocking the test.
struct ParkStore {
    inner: Arc<dyn Store>,
    remaining: AtomicUsize,
    parked: Mutex<Option<Sender<()>>>,
    release: Mutex<Option<Receiver<()>>>,
    /// Park the next `registrations()` read AFTER it has read, before it returns.
    read_parked: Mutex<Option<Sender<()>>>,
    read_release: Mutex<Option<Receiver<()>>>,
}

impl ParkStore {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(ParkStore {
            inner,
            remaining: AtomicUsize::new(usize::MAX),
            parked: Mutex::new(None),
            release: Mutex::new(None),
            read_parked: Mutex::new(None),
            read_release: Mutex::new(None),
        })
    }

    /// Park after `n` more deletes; returns the signal that the park was reached and the releaser.
    fn arm(&self, n: usize) -> (Receiver<()>, Sender<()>) {
        let (ptx, prx) = channel();
        let (rtx, rrx) = channel();
        *self.parked.lock().unwrap() = Some(ptx);
        *self.release.lock().unwrap() = Some(rrx);
        self.remaining.store(n, Ordering::SeqCst);
        (prx, rtx)
    }

    /// Park the next registrations read once it has read the rows; returns the signal that the
    /// read is parked and the releaser.
    fn arm_read(&self) -> (Receiver<()>, Sender<()>) {
        let (ptx, prx) = channel();
        let (rtx, rrx) = channel();
        *self.read_parked.lock().unwrap() = Some(ptx);
        *self.read_release.lock().unwrap() = Some(rrx);
        (prx, rtx)
    }

    fn after_delete(&self) {
        let left = self.remaining.load(Ordering::SeqCst);
        if left == usize::MAX {
            return;
        }
        self.remaining.store(if left <= 1 { usize::MAX } else { left - 1 }, Ordering::SeqCst);
        if left > 1 {
            return;
        }
        if let Some(tx) = self.parked.lock().unwrap().take() {
            tx.send(()).ok();
        }
        let rx = self.release.lock().unwrap().take();
        if let Some(rx) = rx {
            rx.recv_timeout(Duration::from_secs(3)).ok();
        }
    }
}

impl Store for ParkStore {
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
    fn put_registration(&self, r: &crate::store::RegistrationRecord) -> std::io::Result<()> {
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &crate::store::RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> {
        let rows = self.inner.registrations();
        if let Some(tx) = self.read_parked.lock().unwrap().take() {
            tx.send(()).ok();
            let rx = self.read_release.lock().unwrap().take();
            if let Some(rx) = rx {
                rx.recv_timeout(Duration::from_secs(10)).ok();
            }
        }
        rows
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)?;
        self.after_delete();
        Ok(())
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

struct Leg {
    name: &'static str,
    store: Arc<dyn Store>,
    inner: Arc<dyn Coordinator>,
    _dir: Option<tempfile::TempDir>,
    #[cfg(feature = "postgres")]
    _pg: Option<std::sync::RwLockReadGuard<'static, ()>>,
}

#[cfg(feature = "postgres")]
type NodeScope = Option<crate::pg::test_support::Scope>;
#[cfg(not(feature = "postgres"))]
type NodeScope = Option<()>;

fn legs() -> Vec<Leg> {
    legs_with(false).0
}

/// [`legs`] for a test that also opens a second PostgreSQL node: both nodes' connections are reserved at
/// once, after the shared lock is held (units held while waiting for the lock could deadlock against a
/// writer of it). Keep the returned scope alive for the test.
#[cfg(feature = "postgres")]
fn legs_two_nodes() -> (Vec<Leg>, NodeScope) {
    legs_with(true)
}

fn legs_with(#[cfg_attr(not(feature = "postgres"), allow(unused_variables))] two_nodes: bool) -> (Vec<Leg>, NodeScope) {
    #[cfg_attr(not(feature = "postgres"), allow(unused_mut))]
    let mut scope: NodeScope = None;
    let mut v = vec![Leg {
        name: "mem",
        store: Arc::new(MemStore::new()),
        inner: Arc::new(InProcessCoordinator::new(Arc::new(MemStore::new())).expect("coordinator")),
        _dir: None,
        #[cfg(feature = "postgres")]
        _pg: None,
    }];
    // The in-process coordinator persists a claim into ITS store: share it with the registry's.
    let mem: Arc<dyn Store> = Arc::new(MemStore::new());
    v[0].store = mem.clone();
    v[0].inner = Arc::new(InProcessCoordinator::new(mem).expect("coordinator"));
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).expect("FsStore"));
    v.push(Leg {
        name: "fs",
        store: fs.clone(),
        inner: Arc::new(InProcessCoordinator::new(fs).expect("coordinator")),
        _dir: Some(dir),
        #[cfg(feature = "postgres")]
        _pg: None,
    });
    #[cfg(feature = "postgres")]
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(url) if !url.is_empty() => {
            // Shared with the other suites' PostgreSQL legs: this test deletes only its own rows.
            let guard = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
            if two_nodes {
                scope = Some(crate::pg::test_support::scope_for(2, 0));
            }
            let pg = crate::pg::test_support::connect(&url).expect("connect the PostgreSQL test backend");
            v.push(Leg { name: "postgres", store: pg.store, inner: pg.coordinator, _dir: None, _pg: Some(guard) });
        }
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP postgres leg of the schedule-delete tests: RESTACT_DATABASE_URL unset");
        }
    }
    (v, scope)
}

async fn raw(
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

/// The sweeps run at `base + 10k`. Schedules are created after this is read and stamp
/// `last_fired` with the clock then, so the base sits well ahead of it: a clock second that
/// ticks over during setup (slow on Fs) must not leave a schedule short of due.
fn base_time() -> u64 {
    crate::store::now_unix() + 30
}

struct Fx {
    st: Arc<AppState>,
    coord: Arc<HoldCoord>,
    store: Arc<dyn Store>,
    tok: String,
}

fn fx(leg: &Leg, runner: &str) -> Fx {
    fx_with(leg, runner, leg.store.clone())
}

/// `regs_store` is the registry's own handle onto the leg's store.
fn fx_with(leg: &Leg, runner: &str, regs_store: Arc<dyn Store>) -> Fx {
    let tok = token("alice");
    let coord = Arc::new(HoldCoord {
        inner: leg.inner.clone(),
        state: OnceLock::new(),
        token: tok.clone(),
        ids: Mutex::new(Vec::new()),
        last_claimed: Mutex::new(None),
        claims: Mutex::new(Vec::new()),
        sweep_calls: AtomicUsize::new(0),
        sweep_action: Mutex::new(None),
        armed: AtomicBool::new(false),
        deleted: Mutex::new(None),
        release: Mutex::new(None),
        reset_thread: Mutex::new(None),
    });
    let exec = WasmtimeExecutor::with_backends(
        leg.store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = leg.store.clone();
    st.coordinator = coord.clone();
    st.regs = Arc::new(RegState::new(regs_store, true, 10, 32, 32, 1000));
    // A shared database may hold other suites' rows: leave them be, and fire only this test's.
    st.regs.test_clear();
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    let st = Arc::new(st);
    coord.state.set(Arc::downgrade(&st)).ok();
    Fx { st, coord, store: leg.store.clone(), tok }
}

impl Fx {
    /// A counting action `<root>:tick` and a schedule on it; returns the schedule id.
    async fn schedule(&self, root: &str) -> String {
        self.deploy_tick(root).await;
        self.post_schedule(root).await
    }

    async fn deploy_tick(&self, root: &str) {
        let src = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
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

    async fn post_schedule(&self, root: &str) -> String {
        let (s, b) = raw(
            &self.st,
            "POST",
            "/act/schedules",
            &self.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        self.coord.ids.lock().unwrap().push(id.clone());
        id
    }

    async fn count(&self, root: &str) -> Option<String> {
        let (s, b) = raw(&self.st, "GET", &format!("/act/{root}"), &self.tok, None, "").await;
        if s != StatusCode::OK {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(&b).ok()?["count"].as_str().map(str::to_string)
    }

    fn stored_ids(&self) -> Vec<String> {
        self.store.registrations().unwrap().into_iter().map(|r| r.id).collect()
    }
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    /// The first firing deletes the other schedule after the sweep claimed and queued both.
    Queued,
    /// A sweep hook deletes the other schedule between the two claims, before it is claimed.
    BeforeClaim,
}

const MODES: [Mode; 2] = [Mode::Queued, Mode::BeforeClaim];

/// Two schedules due together; one is deleted mid-sweep, as `mode` says. Returns the survivor's and
/// the victim's (schedule id, root) after the sweep, and how many firings the sweep enqueued.
/// Asserts the claim record: a queued victim was claimed (and its target must not run), an
/// unclaimed one never was.
async fn race(f: &Fx, t0: u64, mode: Mode) -> ((String, String), (String, String), usize) {
    // Fresh object roots per run: the PostgreSQL leg's objects outlive a test.
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let (ra, rb) = (format!("sda{n}"), format!("sdb{n}"));
    let a = f.schedule(&ra).await;
    let b = f.schedule(&rb).await;
    match mode {
        Mode::Queued => f.coord.armed.store(true, Ordering::SeqCst),
        Mode::BeforeClaim => {
            *f.coord.sweep_action.lock().unwrap() = Some(SweepAction::Delete);
            install_sweep_hook(f);
        }
    }
    let fired = crate::registrations::fire_due_schedules(&f.st, t0 + 10).await;
    f.st.regs.firings_idle().await;
    let (victim, status) =
        f.coord.deleted.lock().unwrap().clone().unwrap_or_else(|| panic!("[{mode:?}] the hold point did not fire"));
    assert_eq!(status, StatusCode::NO_CONTENT, "[{mode:?}] the DELETE during the sweep answers 204");
    let claims = f.coord.claims.lock().unwrap().clone();
    match mode {
        Mode::Queued => {
            assert!(claims.contains(&victim), "[{mode:?}] the victim was not claimed before its delete: {claims:?}");
            assert_eq!(fired, 2, "[{mode:?}] both schedules were claimed and queued");
        }
        Mode::BeforeClaim => {
            assert!(
                !claims.contains(&victim),
                "[{mode:?}] a schedule deleted before its claim was claimed: {claims:?}"
            );
            assert_eq!(fired, 1, "[{mode:?}] the sweep enqueued the deleted schedule");
        }
    }
    let (survivor, v_root, s_root) = if victim == a { (b, ra, rb) } else { (a, rb, ra) };
    ((survivor, s_root), (victim, v_root), fired)
}

/// Install the sweep hook that drives the coordinator's armed `SweepAction`.
fn install_sweep_hook(f: &Fx) {
    let coord = f.coord.clone();
    *f.st.regs.sweep_hook.lock().unwrap() = Some(Arc::new(move |id| {
        let c = coord.clone();
        Box::pin(async move { c.on_sweep(id).await })
    }));
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_is_not_restored_to_the_live_table() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        for mode in MODES {
            eprintln!("backend: {} mode: {mode:?}", leg.name);
            let f = fx(&leg, &runner);
            let t0 = base_time();
            let ((survivor, _), (victim, _), _) = race(&f, t0, mode).await;
            assert!(
                !f.st.regs.snapshot().contains_key(&victim),
                "[{}] the deleted schedule is back in the live table",
                leg.name
            );
            assert!(
                f.st.regs.snapshot().contains_key(&survivor),
                "[{}] control: the other schedule stays live",
                leg.name
            );
            let (s, _) = raw(&f.st, "GET", &format!("/act/schedules/{victim}"), &f.tok, None, "").await;
            assert_eq!(s, StatusCode::NOT_FOUND, "[{}] GET of the deleted schedule", leg.name);
        }
    }
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_leaves_no_row_in_the_store() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        for mode in MODES {
            eprintln!("backend: {} mode: {mode:?}", leg.name);
            let f = fx(&leg, &runner);
            let t0 = base_time();
            let ((survivor, _), (victim, _), _) = race(&f, t0, mode).await;
            let ids = f.stored_ids();
            assert!(
                !ids.contains(&victim),
                "[{}] the deleted schedule's row was written back to the store: {ids:?}",
                leg.name
            );
            assert!(ids.contains(&survivor), "[{}] control: the other schedule's row stays: {ids:?}", leg.name);
        }
    }
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_never_fires_again() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        for mode in MODES {
            eprintln!("backend: {} mode: {mode:?}", leg.name);
            let f = fx(&leg, &runner);
            let t0 = base_time();
            let ((_, s_root), (_, v_root), _fired) = race(&f, t0, mode).await;
            assert_eq!(f.count(&s_root).await.as_deref(), Some("1"), "[{}] control: the survivor fired once", leg.name);
            assert_eq!(
                f.count(&v_root).await,
                None,
                "[{}] the deleted schedule's target ran during the sweep",
                leg.name
            );
            for k in [20, 30, 40] {
                let n = crate::registrations::fire_due_schedules(&f.st, t0 + k).await;
                f.st.regs.firings_idle().await;
                assert_eq!(n, 1, "[{}] sweep at +{k}s: only the surviving schedule fires", leg.name);
            }
            assert_eq!(
                f.count(&v_root).await,
                None,
                "[{}] the deleted schedule's target ran on a later sweep",
                leg.name
            );
        }
    }
}

#[tokio::test]
async fn a_host_restarted_after_the_race_does_not_load_the_deleted_schedule() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        for mode in MODES {
            eprintln!("backend: {} mode: {mode:?}", leg.name);
            let f = fx(&leg, &runner);
            let t0 = base_time();
            let ((survivor, _), (victim, _), _) = race(&f, t0, mode).await;
            // A restart rebuilds the registry from the store, exactly as `RegState::from_env` does.
            let reloaded = RegState::new(leg.store.clone(), true, 10, 32, 32, 1000);
            let live = reloaded.snapshot();
            assert!(
                !live.contains_key(&victim),
                "[{}] a restarted host loaded the schedule that was deleted with 204",
                leg.name
            );
            assert!(live.contains_key(&survivor), "[{}] control: the other schedule survives a restart", leg.name);
        }
    }
}

/// Two schedules due together. The first is claimed, queued and fired; before the second is
/// claimed, a sweep hook runs the operator reset to its park point, after its last row delete and
/// before it clears the live table, so the second claim lands in that gap (blocked on the writer
/// mutex the parked reset holds). Returns both (id, root) pairs once the sweep and the reset have
/// both finished.
async fn reset_race(f: &Fx, regs_store: &Arc<ParkStore>, t0: u64) -> ((String, String), (String, String)) {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let (ra, rb) = (format!("sra{n}"), format!("srb{n}"));
    let a = f.schedule(&ra).await;
    let b = f.schedule(&rb).await;
    assert_eq!(f.st.regs.snapshot().len(), 2, "control: both schedules are live before the reset");
    let (parked, release) = regs_store.arm(2);
    *f.coord.sweep_action.lock().unwrap() = Some(SweepAction::Reset(ResetPlan { parked, release }));
    install_sweep_hook(f);
    let fired = crate::registrations::fire_due_schedules(&f.st, t0 + 10).await;
    f.st.regs.firings_idle().await;
    f.coord
        .reset_thread
        .lock()
        .unwrap()
        .take()
        .expect("the sweep hook ran the reset (the intercept fired)")
        .join()
        .expect("reset thread");
    assert_eq!(fired, 1, "the sweep enqueued the schedule the reset removed before its claim");
    assert_eq!(f.coord.claims.lock().unwrap().len(), 1, "the sweep claimed a schedule the reset had removed");
    ((a, ra), (b, rb))
}

#[tokio::test]
async fn a_schedule_claimed_while_a_reset_runs_does_not_come_back() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let parking = ParkStore::new(leg.store.clone());
        let f = fx_with(&leg, &runner, parking.clone());
        let t0 = base_time();
        let ((a, ra), (b, rb)) = reset_race(&f, &parking, t0).await;
        // Control: the sweep really was firing the schedules the reset removed.
        let (ca, cb) = (f.count(&ra).await, f.count(&rb).await);
        assert!(ca.is_some() || cb.is_some(), "[{}] control: a schedule fired before the reset returned", leg.name);
        // After the reset returned: nothing live, nothing stored, nothing that fires.
        assert!(f.st.regs.snapshot().is_empty(), "[{}] the live table is not empty after the reset", leg.name);
        let ids = f.stored_ids();
        assert!(!ids.contains(&a) && !ids.contains(&b), "[{}] a schedule row survived the reset: {ids:?}", leg.name);
        for k in [20, 30, 40] {
            let n = crate::registrations::fire_due_schedules(&f.st, t0 + k).await;
            f.st.regs.firings_idle().await;
            assert_eq!(n, 0, "[{}] sweep at +{k}s fired a schedule that existed before the reset", leg.name);
        }
        assert_eq!(
            (f.count(&ra).await, f.count(&rb).await),
            (ca, cb),
            "[{}] a pre-reset target ran after the reset",
            leg.name
        );
        // A restart rebuilds the registry from the store.
        let reloaded = RegState::new(leg.store.clone(), true, 10, 32, 32, 1000);
        let live = reloaded.snapshot();
        assert!(
            !live.contains_key(&a) && !live.contains_key(&b),
            "[{}] a restarted host loaded a schedule that was reset",
            leg.name
        );
    }
}

/// `fire` re-checks the live table once it holds its wasm permit. A schedule claimed by a sweep
/// that is then parked on the permit, and deleted (204) while it waits, must not run its target.
#[tokio::test]
async fn a_schedule_deleted_while_waiting_for_a_permit_does_not_fire() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let t0 = base_time();
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let root = format!("sdp{n}");
        let id = f.schedule(&root).await;
        // Take every wasm permit, as the admin reset does: the firing parks after its claim.
        let held =
            f.st.wasm_limiter
                .clone()
                .acquire_many_owned(f.st.wasm_limiter.available_permits() as u32)
                .await
                .expect("take all wasm permits");
        let sweep = tokio::spawn({
            let st = f.st.clone();
            async move { crate::registrations::fire_due_schedules(&st, t0 + 10).await }
        });
        // The claim is done once last_fired advanced; the task is then parked on the permit.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let claimed = f.st.regs.snapshot().get(&id).map(|r| r.last_fired_unix == t0 + 10).unwrap_or(false);
            if claimed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "[{}] the sweep never claimed the schedule (the intercept did not fire)",
                leg.name
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(f.st.regs.firings_pending(), "[{}] the firing was not parked on the permit", leg.name);
        let (s, b) = raw(&f.st, "DELETE", &format!("/act/schedules/{id}"), &f.tok, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{}] DELETE while the firing waits: {b}", leg.name);
        drop(held);
        tokio::time::timeout(Duration::from_secs(30), sweep)
            .await
            .expect("the sweep finishes once permits return")
            .expect("sweep task");
        tokio::time::timeout(Duration::from_secs(30), f.st.regs.firings_idle())
            .await
            .expect("the firing finishes once permits return");
        assert_eq!(
            f.count(&root).await,
            None,
            "[{}] the schedule deleted while waiting for a permit ran its target",
            leg.name
        );
    }
}

/// The subscription twin of the permit-wait test, on every store: a delivery parked on the wasm
/// permit and deleted (204) while it waits must not run its target.
#[tokio::test]
async fn a_subscription_deleted_while_waiting_for_a_permit_does_not_fire() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let (root, topic) = (format!("ssp{n}"), format!("bellsp{n}/1"));
        f.deploy_tick(&root).await;
        let (s, b) =
            raw(&f.st, "PUT", &format!("/act/{topic}"), &f.tok, Some("application/json"), r#"{"k":"v0"}"#).await;
        assert!(s.is_success(), "[{}] PUT {topic}: {b}", leg.name);
        let (s, b) = raw(
            &f.st,
            "POST",
            "/act/subscriptions",
            &f.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "[{}] {b}", leg.name);
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        let held =
            f.st.wasm_limiter
                .clone()
                .acquire_many_owned(f.st.wasm_limiter.available_permits() as u32)
                .await
                .expect("take all wasm permits");
        let ev = crate::events::Event {
            seq: (n % 1_000_000_000) as u64 + 1,
            topic: topic.clone(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        let delivery = tokio::spawn({
            let st = f.st.clone();
            async move { crate::registrations::deliver_event(&st, &ev).await }
        });
        // The delivery recorded its fire instant only after it won the claim: it is now parked on the permit.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !f.st.regs.sub_last_fired.lock().unwrap().contains_key(&id) {
            assert!(std::time::Instant::now() < deadline, "[{}] the delivery never reached its claim", leg.name);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(f.st.regs.firings_pending(), "[{}] the delivery was not parked on the permit", leg.name);
        let (s, b) = raw(&f.st, "DELETE", &format!("/act/subscriptions/{id}"), &f.tok, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "[{}] DELETE while the delivery waits: {b}", leg.name);
        drop(held);
        tokio::time::timeout(Duration::from_secs(30), delivery)
            .await
            .expect("the delivery finishes once permits return")
            .expect("delivery task");
        tokio::time::timeout(Duration::from_secs(30), f.st.regs.firings_idle())
            .await
            .expect("the firing finishes once permits return");
        assert_eq!(
            f.count(&root).await,
            None,
            "[{}] the subscription deleted while waiting for a permit ran its target",
            leg.name
        );
    }
}

/// A reload that has read the store, then a create that completes, then the reload's swap: the new
/// registration stays. The reload holds the writer mutex from before its read through its swap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reload_does_not_drop_a_registration_created_while_it_ran() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let park = ParkStore::new(leg.store.clone());
        let f = fx_with(&leg, &runner, park.clone());
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let root = format!("sdr{n}");
        f.deploy_tick(&root).await;
        let before = f.stored_ids().len();
        let (parked, release) = park.arm_read();
        let regs = f.st.regs.clone();
        let reload = std::thread::spawn(move || regs.reload_from_store());
        parked.recv_timeout(Duration::from_secs(10)).expect("the reload read the store and parked");
        let create = tokio::spawn({
            let st = f.st.clone();
            let tok = f.tok.clone();
            let body = format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#);
            async move { raw(&st, "POST", "/act/schedules", &tok, Some("application/json"), &body).await }
        });
        // Once the create has persisted, let the reload swap. A reload that holds the writer mutex
        // keeps the create's own publish waiting, so give the row a bounded time to appear.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while f.stored_ids().len() == before && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        release.send(()).ok();
        reload.join().expect("reload thread");
        let (s, b) = create.await.expect("create task");
        assert_eq!(s, StatusCode::CREATED, "[{}] {b}", leg.name);
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        f.coord.ids.lock().unwrap().push(id.clone());
        assert!(
            f.st.regs.snapshot().contains_key(&id),
            "[{}] a reload dropped the registration created while it ran",
            leg.name
        );
    }
}

// ---- two nodes on one PostgreSQL (restact#618, restact#595) ----------------------------------
//
// Node A serves the DELETE; node B is a second host on the same database whose in-memory table is
// only as fresh as its last reload. No listener runs in these tests, so B never hears of the
// change: what B does next can only come from what its firing path reads.

/// A second node on the leg's database, or None when no PostgreSQL is configured.
#[cfg(feature = "postgres")]
fn second_node(leg: &Leg, runner: &str, keep: &str) -> Option<Fx> {
    if leg.name != "postgres" {
        return None;
    }
    let url = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty())?;
    let pg = crate::pg::test_support::connect(&url).expect("connect node B to the PostgreSQL test backend");
    let leg_b = Leg { name: "postgres", store: pg.store, inner: pg.coordinator, _dir: None, _pg: None };
    let b = fx(&leg_b, runner);
    // B learns the shared deployments (the verb) and registrations the way a peer's reconcile does.
    b.st.exec.reload_all();
    b.st.regs.reload_from_store();
    // The database may hold other suites' registrations: B fires only this test's.
    b.st.regs.test_retain(|id| id == keep);
    Some(b)
}

/// A schedule that node B claimed, parked on B's wasm permit, is deleted (204) on node A. B must
/// not start the firing: the check made just before the invoke reads the shared store.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_schedule_deleted_on_a_peer_node_while_claimed_does_not_fire() {
    let Some(runner) = have_runner() else { return };
    let (all_legs, _two_nodes) = legs_two_nodes();
    for leg in all_legs {
        if leg.name != "postgres" {
            continue;
        }
        let a = fx(&leg, &runner);
        let t0 = base_time();
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let root = format!("sdn{n}");
        let id = a.schedule(&root).await;
        let b = second_node(&leg, &runner, &id).expect("node B");
        assert!(b.st.regs.snapshot().contains_key(&id), "control: node B holds the schedule A registered");
        // Park B's firing after its claim, as the single-node test does.
        let held =
            b.st.wasm_limiter
                .clone()
                .acquire_many_owned(b.st.wasm_limiter.available_permits() as u32)
                .await
                .expect("take all of B's wasm permits");
        let sweep = tokio::spawn({
            let st = b.st.clone();
            async move { crate::registrations::fire_due_schedules(&st, t0 + 10).await }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let claimed = b.st.regs.snapshot().get(&id).map(|r| r.last_fired_unix == t0 + 10).unwrap_or(false);
            if claimed {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "node B never claimed the schedule (the intercept did not fire)"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(b.st.regs.firings_pending(), "node B's firing was not parked on the permit");
        let (s, body) = raw(&a.st, "DELETE", &format!("/act/schedules/{id}"), &a.tok, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "DELETE on node A while B's firing waits: {body}");
        assert!(b.st.regs.snapshot().contains_key(&id), "control: B's table is still stale (no notice reached it)");
        drop(held);
        tokio::time::timeout(Duration::from_secs(30), sweep)
            .await
            .expect("B's sweep finishes once permits return")
            .expect("sweep task");
        tokio::time::timeout(Duration::from_secs(30), b.st.regs.firings_idle())
            .await
            .expect("B's firing finishes once permits return");
        assert_eq!(a.count(&root).await, None, "the schedule deleted on node A (204) ran its target on node B");
    }
}

/// A subscription removed on node A while node B still holds it: an event delivered on B after the
/// 204 must not run the target. B's claim only succeeds for a registration that still exists in the store.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_subscription_deleted_on_a_peer_node_does_not_fire() {
    let Some(runner) = have_runner() else { return };
    let (all_legs, _two_nodes) = legs_two_nodes();
    for leg in all_legs {
        if leg.name != "postgres" {
            continue;
        }
        let a = fx(&leg, &runner);
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let (root, topic) = (format!("ssn{n}"), format!("bellsn{n}/1"));
        let src = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
        let (s, b_) = raw(
            &a.st,
            "POST",
            &format!("/act/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
            &a.tok,
            Some("text/javascript"),
            src,
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b_}");
        let (s, b_) =
            raw(&a.st, "PUT", &format!("/act/{topic}"), &a.tok, Some("application/json"), r#"{"k":"v0"}"#).await;
        assert!(s.is_success(), "PUT {topic}: {b_}");
        let (s, b_) = raw(
            &a.st,
            "POST",
            "/act/subscriptions",
            &a.tok,
            Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{b_}");
        let id = serde_json::from_str::<serde_json::Value>(&b_).unwrap()["id"].as_str().unwrap().to_string();
        let b = second_node(&leg, &runner, &id).expect("node B");
        assert!(b.st.regs.snapshot().contains_key(&id), "control: node B holds the subscription A registered");
        let (s, body) = raw(&a.st, "DELETE", &format!("/act/subscriptions/{id}"), &a.tok, None, "").await;
        assert_eq!(s, StatusCode::NO_CONTENT, "DELETE on node A: {body}");
        assert!(b.st.regs.snapshot().contains_key(&id), "control: B's table is still stale (no notice reached it)");
        let ev = crate::events::Event {
            seq: (n % 1_000_000_000) as u64 + 1,
            topic: topic.clone(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        // The claim advances the cursor of a subscription that still exists, so a deleted one is refused
        // at the claim and node B never reaches the fire.
        assert_eq!(
            crate::registrations::deliver_event(&b.st, &ev).await,
            0,
            "node B's claim on the deleted subscription is refused"
        );
        b.st.regs.firings_idle().await;
        assert_eq!(a.count(&root).await, None, "the subscription deleted on node A (204) ran its target on node B");
    }
}

// ---- the deletion floor in the subscription claim (ADR-0156 D7) --------------------------------------

/// A node on the leg's database whose bus writes its events through the shared log, with no listener: what a
/// peer committed is not on this node's bus until something drains the log.
#[cfg(feature = "postgres")]
fn logged_node(url: &str, runner: &str) -> (Arc<AppState>, crate::pg::PgBackends) {
    let pg = crate::pg::test_support::connect(url).expect("connect a PostgreSQL test node");
    let exec = WasmtimeExecutor::with_backends(
        pg.store.clone(),
        pg.coordinator.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let bus = exec.event_bus();
    bus.set_transport(pg.event_transport.clone());
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = pg.store.clone();
    st.coordinator = pg.coordinator.clone();
    st.event_bus = bus;
    st.regs = Arc::new(RegState::new(pg.store.clone(), true, 10, 32, 32, 0));
    st.regs.test_clear();
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    (Arc::new(st), pg)
}

/// Node A deletes and re-creates a subscription's topic. Node B has not heard of the delete: its bus has no
/// floor for the topic. An event published before the delete is still decided without delivery on B, because
/// the claim consults the shared log; an event published after the re-create is delivered.
/// Kills: a claim that does not look at the log (B delivers the earlier incarnation's event); a claim that
/// refuses everything on a topic with an onDelete (the control fires nothing).
#[cfg(feature = "postgres")]
// The guard is the shared side of `PG_SHARED`, which only keeps the database-resetting suites out; nothing here takes the write side.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_subscription_event_from_before_a_delete_is_not_delivered_by_a_node_that_missed_the_delete() {
    let Some(runner) = have_runner() else { return };
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP the PostgreSQL subscription-floor test: RESTACT_DATABASE_URL unset");
        return;
    };
    let _shared = crate::tests::grants_tests::PG_SHARED.read().unwrap_or_else(|e| e.into_inner());
    let _scope = crate::pg::test_support::scope_for(2, 0);
    let (a, pg_a) = logged_node(&url, &runner);
    let tok = token("alice");
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let (root, topic) = (format!("ssf{n}"), format!("bellsf{n}/1"));
    let src = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
    let (s, b_) = raw(
        &a,
        "POST",
        &format!("/act/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
        &tok,
        Some("text/javascript"),
        src,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b_}");
    let (s, b_) = raw(&a, "PUT", &format!("/act/{topic}"), &tok, Some("application/json"), r#"{"k":"v0"}"#).await;
    assert!(s.is_success(), "PUT {topic}: {b_}");
    let (s, b_) = raw(
        &a,
        "POST",
        "/act/subscriptions",
        &tok,
        Some("application/json"),
        &format!(r#"{{"target":"{root}:tick","topic":"{topic}","event":"onChange"}}"#),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{b_}");
    let id = serde_json::from_str::<serde_json::Value>(&b_).unwrap()["id"].as_str().unwrap().to_string();

    // After the subscription, so its cursor is below this row; before the delete.
    let earlier = crate::events::EventTransport::publish(&*pg_a.event_transport, &topic, "onChange", "{}", None);
    assert!(earlier > 0, "setup: the earlier incarnation's event is in the log");
    let (s, b_) = raw(&a, "DELETE", &format!("/act/{topic}"), &tok, None, "").await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{b_}");
    let (s, b_) = raw(&a, "PUT", &format!("/act/{topic}"), &tok, Some("application/json"), r#"{"k":"again"}"#).await;
    assert_eq!(s, StatusCode::CREATED, "{b_}");
    let later = crate::events::EventTransport::publish(&*pg_a.event_transport, &topic, "onChange", "{}", None);
    assert!(later > earlier, "setup: the re-created object's event follows");

    let (b, _pg_b) = logged_node(&url, &runner);
    b.exec.reload_all();
    b.regs.reload_from_store();
    b.regs.test_retain(|rid| rid == id);
    assert!(b.regs.snapshot().contains_key(&id), "control: node B holds the subscription");
    assert_eq!(b.event_bus.deletion_floor(&topic), 0, "setup: node B's bus has not heard of the delete");
    let count = |st: &Arc<AppState>| {
        let st = st.clone();
        let (tok, root) = (tok.clone(), root.clone());
        async move {
            let (s, body) = raw(&st, "GET", &format!("/act/{root}"), &tok, None, "").await;
            if s != StatusCode::OK {
                return None;
            }
            serde_json::from_str::<serde_json::Value>(&body).ok()?["count"].as_str().map(str::to_string)
        }
    };

    let ev = |seq: u64| crate::events::Event {
        seq,
        topic: topic.clone(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    };
    assert_eq!(
        crate::registrations::deliver_event(&b, &ev(earlier)).await,
        0,
        "node B delivered an event from before the delete"
    );
    b.regs.firings_idle().await;
    assert_eq!(count(&b).await, None, "the earlier incarnation's event ran the target");

    assert_eq!(
        crate::registrations::deliver_event(&b, &ev(later)).await,
        1,
        "control: the re-created object's event is delivered"
    );
    b.regs.firings_idle().await;
    assert_eq!(count(&b).await.as_deref(), Some("1"), "control: and runs the target");
}
