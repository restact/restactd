//! restact#609: once `DELETE /v1/schedules/{id}` answers 204, the schedule never fires again, in
//! memory, in the store, or after a restart.
//!
//! The race is a delete that lands between a sweep's due-snapshot and a later schedule's claim.
//! The window is real: the sweep fires its due schedules one at a time and awaits each firing. The
//! test needs no production seam: two schedules are due together; the first one's target writes
//! its object, which takes a write lock through the coordinator, and that call is the hold point.
//! A coordinator wrapper uses it to DELETE the other (not yet claimed) schedule through the real
//! HTTP handler, then lets the firing finish.
//!
//! Needs the JS runner (target verbs are JavaScript): skips with a note when absent, panics when
//! `RESTACT_REQUIRE_JS=1`. The PostgreSQL leg runs when `RESTACT_DATABASE_URL` is set.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::coordinator::{Coordinator, InProcessCoordinator};
use crate::grants_tests::{token, SECRET};
use crate::registrations::RegState;
use crate::store::{FsStore, MemStore, RegistrationRecord, Store};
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

/// Delegates to a real coordinator. Remembers which schedule was claimed last; once armed, the
/// first write lock taken after a claim deletes the OTHER schedule over HTTP (the hold point).
struct HoldCoord {
    inner: Arc<dyn Coordinator>,
    state: OnceLock<Weak<AppState>>,
    token: String,
    ids: Mutex<Vec<String>>,
    last_claimed: Mutex<Option<String>>,
    armed: AtomicBool,
    /// The id the hook deleted and the status its DELETE answered.
    deleted: Mutex<Option<(String, StatusCode)>>,
}

impl HoldCoord {
    fn hold(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(claimed) = self.last_claimed.lock().unwrap().clone() else { return };
        let Some(victim) = self.ids.lock().unwrap().iter().find(|i| **i != claimed).cloned() else { return };
        let st = self.state.get().and_then(Weak::upgrade).expect("state wired");
        let tok = self.token.clone();
        let uri = format!("/v1/schedules/{victim}");
        // Own thread + runtime: this runs on a blocking-pool thread inside the sweep.
        let status = std::thread::spawn(move || {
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
        .expect("delete thread");
        *self.deleted.lock().unwrap() = Some((victim, status));
    }
}

impl Coordinator for HoldCoord {
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> { self.inner.lock_for(key) }
    fn with_locks(&self, keys: &[&str], body: &mut dyn FnMut() -> Result<(), InvokeError>) -> Result<(), InvokeError> {
        self.hold();
        self.inner.with_locks(keys, body)
    }
    fn claim_schedule(&self, rec: &RegistrationRecord, prev: u64) -> std::io::Result<bool> {
        let won = self.inner.claim_schedule(rec, prev)?;
        if won {
            *self.last_claimed.lock().unwrap() = Some(rec.id.clone());
        }
        Ok(won)
    }
    fn claim_subscription_fire(&self, id: &str, seq: u64) -> bool { self.inner.claim_subscription_fire(id, seq) }
    fn notify_registry_change(&self, route: &str) { self.inner.notify_registry_change(route) }
    fn notify_registration_change(&self) { self.inner.notify_registration_change() }
}

struct Leg {
    name: &'static str,
    store: Arc<dyn Store>,
    inner: Arc<dyn Coordinator>,
    _dir: Option<tempfile::TempDir>,
}

fn legs() -> Vec<Leg> {
    let mut v = vec![Leg {
        name: "mem",
        store: Arc::new(MemStore::new()),
        inner: Arc::new(InProcessCoordinator::new(Arc::new(MemStore::new()))),
        _dir: None,
    }];
    // The in-process coordinator persists a claim into ITS store: share it with the registry's.
    let mem: Arc<dyn Store> = Arc::new(MemStore::new());
    v[0].store = mem.clone();
    v[0].inner = Arc::new(InProcessCoordinator::new(mem));
    let dir = tempfile::tempdir().expect("tempdir");
    let fs: Arc<dyn Store> = Arc::new(FsStore::open(dir.path()).expect("FsStore"));
    v.push(Leg { name: "fs", store: fs.clone(), inner: Arc::new(InProcessCoordinator::new(fs)), _dir: Some(dir) });
    #[cfg(feature = "postgres")]
    match std::env::var("RESTACT_DATABASE_URL") {
        Ok(url) if !url.is_empty() => {
            let pg = crate::pg::connect(&url).expect("connect the PostgreSQL test backend");
            v.push(Leg { name: "postgres", store: pg.store, inner: pg.coordinator, _dir: None });
        }
        _ => {
            assert!(
                std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
                "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
            );
            eprintln!("SKIP postgres leg of the schedule-delete tests: RESTACT_DATABASE_URL unset");
        }
    }
    v
}

async fn raw(st: &Arc<AppState>, method: &str, uri: &str, tok: &str, ct: Option<&str>, body: &str) -> (StatusCode, String) {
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

/// The PostgreSQL leg shares one database across the tests, and `RegState::new` loads every
/// row in it: the tests take turns and each starts from an empty registration table.
static SERIAL: Mutex<()> = Mutex::new(());

struct Fx {
    _turn: std::sync::MutexGuard<'static, ()>,
    st: Arc<AppState>,
    coord: Arc<HoldCoord>,
    store: Arc<dyn Store>,
    tok: String,
}

fn fx(leg: &Leg, runner: &str) -> Fx {
    let turn = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for r in leg.store.registrations().expect("registrations") {
        leg.store.delete_registration(&r.id).expect("clear registrations");
    }
    let tok = token("alice");
    let coord = Arc::new(HoldCoord {
        inner: leg.inner.clone(),
        state: OnceLock::new(),
        token: tok.clone(),
        ids: Mutex::new(Vec::new()),
        last_claimed: Mutex::new(None),
        armed: AtomicBool::new(false),
        deleted: Mutex::new(None),
    });
    let exec = WasmtimeExecutor::with_backends(
        leg.store.clone(),
        coord.clone(),
        Arc::new(crate::quota::Quotas::from_env()),
        crate::wasm_exec::StoreRole::Server,
    )
    .expect("executor");
    let st = crate::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = leg.store.clone();
    st.coordinator = coord.clone();
    st.regs = Arc::new(RegState::new(leg.store.clone(), true, 10, 32, 32, 1000));
    crate::bootstrap::bootstrap_js_runner(&st, runner);
    let st = Arc::new(st);
    coord.state.set(Arc::downgrade(&st)).ok();
    Fx { _turn: turn, st, coord, store: leg.store.clone(), tok }
}

impl Fx {
    /// A counting action `<root>:tick` and a schedule on it; returns the schedule id.
    async fn schedule(&self, root: &str) -> String {
        let src = r#"function invoke(i){ var n = Number(obj.get("count")||"0")+1; obj.set("count", String(n)); return String(n); }"#;
        let (s, b) = raw(&self.st, "POST", &format!("/v1/modules?verb={root}:tick&kind=action&lang=text/javascript&wall_ms=30000"),
            &self.tok, Some("text/javascript"), src).await;
        assert_eq!(s, StatusCode::CREATED, "deploy {root}:tick: {b}");
        let (s, b) = raw(&self.st, "POST", "/v1/schedules", &self.tok, Some("application/json"),
            &format!(r#"{{"target":"{root}:tick","intervalSeconds":10}}"#)).await;
        assert_eq!(s, StatusCode::CREATED, "{b}");
        let id = serde_json::from_str::<serde_json::Value>(&b).unwrap()["id"].as_str().unwrap().to_string();
        self.coord.ids.lock().unwrap().push(id.clone());
        id
    }

    async fn count(&self, root: &str) -> Option<String> {
        let (s, b) = raw(&self.st, "GET", &format!("/v1/{root}"), &self.tok, None, "").await;
        if s != StatusCode::OK {
            return None;
        }
        serde_json::from_str::<serde_json::Value>(&b).ok()?["count"].as_str().map(str::to_string)
    }

    fn stored_ids(&self) -> Vec<String> {
        self.store.registrations().unwrap().into_iter().map(|r| r.id).collect()
    }
}

/// Two schedules due together; the one fired first deletes the other mid-sweep. Returns the
/// survivor's and the victim's (schedule id, root) after the sweep.
async fn race(f: &Fx, t0: u64) -> ((String, String), (String, String), usize) {
    // Fresh object roots per run: the PostgreSQL leg's objects outlive a test.
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let (ra, rb) = (format!("sda{n}"), format!("sdb{n}"));
    let a = f.schedule(&ra).await;
    let b = f.schedule(&rb).await;
    f.coord.armed.store(true, Ordering::SeqCst);
    let fired = crate::registrations::fire_due_schedules(&f.st, t0 + 10).await;
    let (victim, status) = f.coord.deleted.lock().unwrap().clone().expect("the hold point fired: a firing took a write lock and deleted the other schedule");
    assert_eq!(status, StatusCode::NO_CONTENT, "the DELETE during the sweep answers 204");
    let (survivor, v_root, s_root) = if victim == a { (b, ra, rb) } else { (a, rb, ra) };
    ((survivor, s_root), (victim, v_root), fired)
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_is_not_restored_to_the_live_table() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let t0 = base_time();
        let ((survivor, _), (victim, _), _) = race(&f, t0).await;
        assert!(!f.st.regs.live.read().unwrap().contains_key(&victim), "[{}] the deleted schedule is back in the live table", leg.name);
        assert!(f.st.regs.live.read().unwrap().contains_key(&survivor), "[{}] control: the other schedule stays live", leg.name);
        let (s, _) = raw(&f.st, "GET", &format!("/v1/schedules/{victim}"), &f.tok, None, "").await;
        assert_eq!(s, StatusCode::NOT_FOUND, "[{}] GET of the deleted schedule", leg.name);
    }
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_leaves_no_row_in_the_store() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let t0 = base_time();
        let ((survivor, _), (victim, _), _) = race(&f, t0).await;
        let ids = f.stored_ids();
        assert!(!ids.contains(&victim), "[{}] the deleted schedule's row was written back to the store: {ids:?}", leg.name);
        assert!(ids.contains(&survivor), "[{}] control: the other schedule's row stays: {ids:?}", leg.name);
    }
}

#[tokio::test]
async fn a_schedule_deleted_mid_sweep_never_fires_again() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let t0 = base_time();
        let ((_, s_root), (_, v_root), fired) = race(&f, t0).await;
        assert_eq!(fired, 1, "[{}] the sweep fired a schedule that was deleted (204) before its claim", leg.name);
        assert_eq!(f.count(&s_root).await.as_deref(), Some("1"), "[{}] control: the survivor fired once", leg.name);
        assert_eq!(f.count(&v_root).await, None, "[{}] the deleted schedule's target ran during the sweep", leg.name);
        for k in [20, 30, 40] {
            let n = crate::registrations::fire_due_schedules(&f.st, t0 + k).await;
            assert_eq!(n, 1, "[{}] sweep at +{k}s: only the surviving schedule fires", leg.name);
        }
        assert_eq!(f.count(&v_root).await, None, "[{}] the deleted schedule's target ran on a later sweep", leg.name);
    }
}

#[tokio::test]
async fn a_host_restarted_after_the_race_does_not_load_the_deleted_schedule() {
    let Some(runner) = have_runner() else { return };
    for leg in legs() {
        eprintln!("backend: {}", leg.name);
        let f = fx(&leg, &runner);
        let t0 = base_time();
        let ((survivor, _), (victim, _), _) = race(&f, t0).await;
        // A restart rebuilds the registry from the store, exactly as `RegState::from_env` does.
        let reloaded = RegState::new(leg.store.clone(), true, 10, 32, 32, 1000);
        let live = reloaded.live.read().unwrap();
        assert!(!live.contains_key(&victim), "[{}] a restarted host loaded the schedule that was deleted with 204", leg.name);
        assert!(live.contains_key(&survivor), "[{}] control: the other schedule survives a restart", leg.name);
    }
}
