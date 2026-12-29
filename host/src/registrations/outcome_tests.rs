//! restact#1002: a schedule or subscription records its last firing outcome.
//!
//! The record renders three host-written, read-only members (`lastOutcome` ok|error|skipped,
//! `lastError {code, at}`, `consecutiveFailures`) and, for a schedule only, a computed
//! `nextFireAt`. These tests read them off `GET /act/schedules/{id}` and
//! `GET /act/subscriptions/{id}`, the contract, and drive firings through `fire_due_schedules`
//! and `deliver_event` with native-verb (and one wasm trap) targets and `firings_idle()`.
//!
//! The one internal seam they name is `registrations::record_outcome` (see `record_outcome`
//! below): the pool serialises one owner's firings, so an out-of-order finish can only be
//! produced by calling the recording step directly.
//!
//! Records are built from JSON, never as struct literals, so the tests name no new
//! `RegistrationRecord` field and double as the "an older file loads" check.
//! Registrations are owned by `anonymous`: with no auth configured that is the caller `GET`
//! sees, and the registrant the firings run as.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{Policy, Subject};
use crate::registrations::RegState;
use crate::store::{FsStore, GrantPatch, GrantRecord, MemStore, RegistrationRecord, Store};
use crate::wasm_exec::{DeployOptions, Limits, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

const OWNER: &str = "anonymous";
/// A guest message and a guest code that must appear nowhere in a record.
const GUEST_MSG: &str = "GUEST-SECRET-MSG-7f3a91";
const GUEST_CODE: &str = "widget-sold-out-7f3a91";

// ---- fixtures ---------------------------------------------------------------------------

struct CountingStore {
    inner: Arc<dyn Store>,
    puts: AtomicUsize,
    /// While set, the shared-row presence read fails.
    present_err: AtomicBool,
}

impl CountingStore {
    fn new(inner: Arc<dyn Store>) -> Arc<Self> {
        Arc::new(CountingStore { inner, puts: AtomicUsize::new(0), present_err: AtomicBool::new(false) })
    }
    fn puts(&self) -> usize {
        self.puts.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct Probe {
    runs: AtomicUsize,
    /// Names of the targets that started, in order.
    started: Mutex<Vec<String>>,
    /// When set, the native target fails with this (code, message).
    err: Mutex<Option<(String, String)>>,
    /// While false, a gated target blocks (capped so a failing test cannot hang).
    gate_open: AtomicBool,
}

struct Fx {
    probe: Arc<Probe>,
    exec: Arc<WasmtimeExecutor>,
    st: Arc<AppState>,
    store: Arc<CountingStore>,
    n: usize,
}

impl Drop for Fx {
    fn drop(&mut self) {
        self.probe.gate_open.store(true, Ordering::SeqCst);
    }
}

fn public_action_policy() -> Policy {
    Policy {
        owner: "outc".to_string(),
        read: vec![Subject::Public],
        execute: vec![Subject::Public],
        write: vec![Subject::Owner],
    }
}

fn state_over(exec: Arc<WasmtimeExecutor>, regs_store: Arc<dyn Store>) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
    let regs = Arc::new(RegState::new(regs_store, true, 1, 1000, 1000, 0));
    crate::tests::http_tests::with_regs(st, regs)
}

impl Fx {
    fn new() -> Self {
        Self::over(Arc::new(MemStore::new()), None)
    }
    /// `inner` backs the registry; `max_calls` is the per-tenant call quota.
    fn over(inner: Arc<dyn Store>, max_calls: Option<u64>) -> Self {
        let mut exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
        if max_calls.is_some() {
            exec.set_quotas(None, max_calls);
        }
        let exec = Arc::new(exec);
        let store = CountingStore::new(inner);
        let st = state_over(exec.clone(), store.clone());
        Self { probe: Arc::new(Probe::default()), exec, st, store, n: 0 }
    }

    /// A native action `outc/<name>:act` that counts its runs, fails while `probe.err` is set and
    /// (when `gated`) blocks until the gate opens.
    fn target(&self, name: &str, gated: bool) -> String {
        let route = format!("outc/{name}:act");
        let probe = self.probe.clone();
        let who = name.to_string();
        self.exec.register_native_verb(
            &route,
            NativeVerbSpec::new(VerbKind::Action, public_action_policy()),
            Arc::new(move |_ctx| {
                probe.runs.fetch_add(1, Ordering::SeqCst);
                probe.started.lock().unwrap().push(who.clone());
                if gated {
                    let cap = Instant::now() + Duration::from_secs(15);
                    while !probe.gate_open.load(Ordering::SeqCst) && Instant::now() < cap {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                match probe.err.lock().unwrap().clone() {
                    Some((code, message)) => Err(InvocationError { code, message }),
                    None => Ok(Vec::new()),
                }
            }),
        );
        route
    }

    /// A wasm action at `route` whose `invoke` executes `unreachable` (a real trap) or returns ok.
    fn wasm_target(&self, route: &str, trap: bool) {
        let body = if trap { "unreachable" } else { "i32.const 0" };
        // `realloc` hands out room at 1024, so the input the host copies in never lands on the result
        // record at 0 (which has to stay zero for `invoke` to return `ok(empty)`).
        let wat = crate::tests::link_at_deploy_tests::INVOKE_EXPORT
            .replace(
                r#"(param i32 i32 i32 i32) (result i32) i32.const 0)"#,
                r#"(param i32 i32 i32 i32) (result i32) i32.const 1024)"#,
            )
            .replace(
                r#"(func (export "invoke") (param i32 i32) (result i32) i32.const 0)"#,
                &format!(r#"(func (export "invoke") (param i32 i32) (result i32) {body})"#),
            );
        let bytes = wat::parse_str(format!("(component {wat})")).expect("fixture is valid WAT");
        let opts = DeployOptions {
            http: None,
            kind: VerbKind::Action,
            limits: Limits::default(),
            allowed_calls: std::collections::HashSet::new(),
            source_media_type: "application/wasm".to_string(),
            policy: public_action_policy(),
            grant_compose: false,
            grant_data: false,
            grant_event: false,
            grant_llm: false,
            produces: None,
            description: None,
            requires: Vec::new(),
            schemas: Default::default(),
            runs_as_owner: false,
            invoker_grant: false,
            paused: false,
            deployed_by: None,
            stamp: Default::default(),
        };
        self.exec.deploy(route, &bytes, opts).expect("deploy wasm target");
    }

    /// Insert a registration built from JSON (so no new record field is named here).
    fn add_json(&mut self, kind: &str, target: &str, topic: Option<&str>, extra: Value) -> String {
        self.n += 1;
        let id = format!("{}-{}-outc", if kind == "schedule" { "sch" } else { "sub" }, self.n);
        let mut v = json!({
            "id": id, "kind": kind, "owner": OWNER, "target": target,
            "created_at_unix": 0, "last_fired_unix": 0,
        });
        if kind == "schedule" {
            v["interval_seconds"] = json!(10);
        }
        if let Some(t) = topic {
            v["topic"] = json!(t);
        }
        for (k, val) in extra.as_object().cloned().unwrap_or_default() {
            v[&k] = val;
        }
        let rec: RegistrationRecord = serde_json::from_value(v).expect("record from json");
        self.st.regs.store.put_registration(&rec).expect("persist");
        self.st.regs.test_insert(rec);
        id
    }
    fn schedule(&mut self, target: &str) -> String {
        self.add_json("schedule", target, None, json!({}))
    }
    fn subscription(&mut self, target: &str, topic: &str) -> String {
        self.add_json("subscription", target, Some(topic), json!({}))
    }

    async fn sweep_at(&self, now: u64) -> usize {
        let n = crate::registrations::fire_due_schedules(&self.st, now).await;
        self.st.regs.firings_idle().await;
        n
    }
    async fn deliver(&self, topic: &str, seq: u64) -> usize {
        let ev = crate::events::Event {
            seq,
            topic: topic.to_string(),
            name: "onChange".into(),
            data: "{}".into(),
            ..Default::default()
        };
        let n = crate::registrations::deliver_event(&self.st, &ev).await;
        self.st.regs.firings_idle().await;
        n
    }

    async fn get(&self, kind: &str, id: &str) -> Value {
        get_json(&self.st, kind, id).await
    }
}

async fn http(st: &Arc<AppState>, method: Method, uri: &str, body: Option<&str>) -> (StatusCode, Vec<u8>) {
    let mut b = Request::builder().method(method).uri(uri).header("host", "localhost");
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    let req = b.body(Body::from(body.unwrap_or("").to_string())).unwrap();
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

fn noun(kind: &str) -> &'static str {
    if kind == "schedule" {
        "schedules"
    } else {
        "subscriptions"
    }
}

async fn get_json(st: &Arc<AppState>, kind: &str, id: &str) -> Value {
    let (s, b) = http(st, Method::GET, &format!("/act/{}/{id}", noun(kind)), None).await;
    assert_eq!(s, StatusCode::OK, "GET {id}: {}", String::from_utf8_lossy(&b));
    serde_json::from_slice(&b).expect("json")
}

/// The failure count as rendered: a record that has never failed may omit it or show 0.
fn failures(v: &Value) -> u64 {
    v.get("consecutiveFailures").map(|n| n.as_u64().expect("consecutiveFailures is a number")).unwrap_or(0)
}

#[track_caller]
fn assert_error(v: &Value, code: &str, failures_now: u64) {
    assert_eq!(v["lastOutcome"], "error", "{v}");
    assert_eq!(v["lastError"]["code"], code, "{v}");
    assert_eq!(failures(v), failures_now, "{v}");
}

fn json_text(v: &Value) -> String {
    serde_json::to_string(v).unwrap()
}

/// The seam the out-of-order cells need, named here once so an implementer can see the shape:
/// apply one firing's outcome to registration `id` (a no-op, never an insert, when the
/// registration is gone). `started_at` is the firing's start (claim) time in unix seconds,
/// `outcome` is `"ok"`, `"error"` or `"skipped"`, `code` is the reserved code for the latter two.
fn record_outcome(st: &Arc<AppState>, id: &str, started_at: u64, outcome: &str, code: Option<&str>) {
    crate::registrations::record_outcome(st, id, started_at, outcome, code);
}

// ---- 1, 2: a trap is an error, a fix is ok ------------------------------------------------

#[tokio::test]
async fn a_trapping_schedule_target_is_an_error_trap_with_a_counting_streak_then_ok_resets_it() {
    let mut fx = Fx::new();
    fx.wasm_target("outc/trapper:act", true);
    let id = fx.schedule("outc/trapper:act");

    let v = fx.get("schedule", &id).await;
    assert!(v.get("lastOutcome").is_none() && v.get("lastError").is_none(), "never fired, so nothing recorded: {v}");

    assert_eq!(fx.sweep_at(1000).await, 1);
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "trap", 1);
    assert_eq!(v["lastError"]["at"], 1000, "at is the firing's start (the sweep's claim time): {v}");

    assert_eq!(fx.sweep_at(1020).await, 1);
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "trap", 2);
    assert_eq!(v["lastError"]["at"], 1020, "{v}");

    fx.wasm_target("outc/trapper:act", false);
    assert_eq!(fx.sweep_at(1040).await, 1);
    let v = fx.get("schedule", &id).await;
    assert_eq!(v["lastOutcome"], "ok", "{v}");
    assert_eq!(v["consecutiveFailures"], 0, "ok resets the streak and the member is present: {v}");
}

#[tokio::test]
async fn a_trapping_subscription_target_is_an_error_trap_then_ok_resets_it() {
    let mut fx = Fx::new();
    fx.wasm_target("outc/subtrap:act", true);
    let topic = "@host/outc-trap";
    let id = fx.subscription("outc/subtrap:act", topic);

    assert_eq!(fx.deliver(topic, 1).await, 1);
    assert_error(&fx.get("subscription", &id).await, "trap", 1);
    assert_eq!(fx.deliver(topic, 2).await, 1);
    let v = fx.get("subscription", &id).await;
    assert_error(&v, "trap", 2);
    let at = v["lastError"]["at"].as_u64().expect("at");
    let now = crate::store::now_unix();
    assert!(at <= now && now - at < 60, "at is the delivery's start, a unix time near now: {v}");

    fx.wasm_target("outc/subtrap:act", false);
    assert_eq!(fx.deliver(topic, 3).await, 1);
    let v = fx.get("subscription", &id).await;
    assert_eq!(v["lastOutcome"], "ok", "{v}");
    assert_eq!(v["consecutiveFailures"], 0, "{v}");
    assert!(v.get("nextFireAt").is_none(), "only a schedule has a next firing: {v}");
}

// ---- 3: the code vocabulary is fixed, and no text is stored ------------------------------

#[tokio::test]
async fn a_guests_own_code_is_stored_as_application_error_and_its_text_is_stored_nowhere() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = Fx::over(Arc::new(FsStore::open(dir.path()).unwrap()), None);
    let t = fx.target("custom", false);
    *fx.probe.err.lock().unwrap() = Some((GUEST_CODE.into(), GUEST_MSG.into()));
    let sch = fx.schedule(&t);
    let topic = "@host/outc-custom";
    let sub = fx.subscription(&t, topic);

    fx.sweep_at(1000).await;
    fx.deliver(topic, 1).await;
    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 2, "both firings reached the target");
    for (kind, id) in [("schedule", &sch), ("subscription", &sub)] {
        let v = fx.get(kind, id).await;
        assert_error(&v, "application-error", 1);
        for (what, text) in [
            ("the rendered JSON", json_text(&v)),
            (
                "the list",
                String::from_utf8(http(&fx.st, Method::GET, &format!("/act/{}", noun(kind)), None).await.1).unwrap(),
            ),
        ] {
            assert!(
                !text.contains(GUEST_MSG) && !text.contains(GUEST_CODE),
                "{kind}: the guest's text reached {what}: {text}"
            );
        }
    }
    let file = std::fs::read_to_string(dir.path().join("registrations.json")).unwrap();
    assert!(file.contains("application-error"), "the outcome is persisted: {file}");
    assert!(
        !file.contains(GUEST_MSG) && !file.contains(GUEST_CODE),
        "the guest's text reached registrations.json: {file}"
    );
}

/// A script that throws is recorded under the host's `script-error`, with no text (ADR-0214).
#[tokio::test]
async fn a_throwing_script_target_is_recorded_as_script_error_with_no_text() {
    let runner = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if !runner.exists() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Js, "js_runner.wasm");
        return;
    }
    let mut fx = Fx::new();
    crate::bootstrap::bootstrap_js_runner(&fx.st, &runner.to_string_lossy());
    crate::discovery::refresh_advertised_features(&fx.st);
    let uri = "/act/modules?verb=outc/script:act&kind=action&lang=text/javascript&exec=public&wall_ms=30000";
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "text/javascript")
        .body(Body::from(format!("function invoke(i){{ throw new Error(\"{GUEST_MSG}\"); }}")))
        .unwrap();
    let resp = crate::build_router(fx.st.clone(), Vec::new()).oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED, "deploy");
    let sch = fx.schedule("outc/script:act");
    let topic = "@host/outc-script";
    let sub = fx.subscription("outc/script:act", topic);

    assert_eq!(fx.sweep_at(1000).await, 1);
    assert_eq!(fx.deliver(topic, 1).await, 1);
    for (kind, id) in [("schedule", &sch), ("subscription", &sub)] {
        let v = fx.get(kind, id).await;
        assert_error(&v, "script-error", 1);
        let mut members: Vec<&str> =
            v["lastError"].as_object().expect("lastError").keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["at", "code"], "{v}");
        assert!(!json_text(&v).contains(GUEST_MSG), "{v}");
    }
}

#[tokio::test]
async fn a_reserved_code_a_guest_propagates_keeps_its_code() {
    let mut fx = Fx::new();
    let t = fx.target("reserved", false);
    *fx.probe.err.lock().unwrap() = Some(("forbidden".into(), GUEST_MSG.into()));
    let id = fx.schedule(&t);
    fx.sweep_at(1000).await;
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "forbidden", 1);
    assert!(!json_text(&v).contains(GUEST_MSG), "{v}");
}

// ---- 4: skipped --------------------------------------------------------------------------

#[tokio::test]
async fn an_over_quota_firing_is_skipped_quota_and_leaves_the_failure_count() {
    let mut fx = Fx::over(Arc::new(MemStore::new()), Some(1));
    fx.wasm_target("outc/quota:act", true);
    let id = fx.schedule("outc/quota:act");
    fx.sweep_at(1000).await;
    assert_error(&fx.get("schedule", &id).await, "trap", 1);

    fx.exec.quota_debit(OWNER, 0);
    assert!(fx.exec.quota_exceeded(OWNER).is_some(), "setup: the registrant is over quota");
    fx.sweep_at(1020).await;
    let v = fx.get("schedule", &id).await;
    assert_eq!(v["lastOutcome"], "skipped", "{v}");
    assert_eq!(v["lastError"]["code"], "quota", "{v}");
    assert_eq!(v["lastError"]["at"], 1020, "{v}");
    assert_eq!(failures(&v), 1, "skipped leaves the streak where it was: {v}");
    assert_eq!(fx.st.regs.firings_waiting(), 0, "neither a firing that ran nor a refused one is left in the count");
}

#[tokio::test]
async fn a_firing_whose_delegation_is_dead_is_skipped_delegation_bound_and_never_runs() {
    let mut fx = Fx::new();
    let t = fx.target("deleg", false);
    let id = fx.add_json("schedule", &t, None, json!({ "grant": "no-such-grant" }));
    assert_eq!(fx.sweep_at(1000).await, 1);
    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 0, "a dead grant means the target never runs");
    let v = fx.get("schedule", &id).await;
    assert_eq!(v["lastOutcome"], "skipped", "{v}");
    assert_eq!(v["lastError"]["code"], "delegation-bound", "{v}");
    assert_eq!(failures(&v), 0, "{v}");
}

// ---- 5: the read gate is never recorded --------------------------------------------------

#[tokio::test]
async fn a_read_gate_refusal_leaves_the_record_and_the_file_byte_identical() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = Fx::over(Arc::new(FsStore::open(dir.path()).unwrap()), None);
    let t = fx.target("gate", false);
    // No object `ghost/thing` exists, so the registrant cannot read it (ADR-0110): a refusal.
    let topic = "ghost/thing";
    let fresh = fx.subscription(&t, topic);
    let touched = fx.subscription(&t, topic);
    record_outcome(&fx.st, &touched, 500, "error", Some("trap"));

    let ev = crate::events::Event {
        seq: 1,
        topic: topic.into(),
        name: "onChange".into(),
        data: "{}".into(),
        ..Default::default()
    };
    let rec = fx.st.regs.snapshot().get(&fresh).cloned().unwrap();
    assert!(super::delivery_gate_refusal(&fx.st, &rec, &ev).is_some(), "setup: the gate must refuse this delivery");

    let before = (fx.get("subscription", &fresh).await, fx.get("subscription", &touched).await);
    let file_before = std::fs::read(dir.path().join("registrations.json")).unwrap();
    assert!(before.1.get("lastOutcome").is_some(), "setup: the second record carries an outcome");

    assert_eq!(fx.deliver(topic, 1).await, 0, "a refused delivery fires nothing");
    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 0);
    let after = (fx.get("subscription", &fresh).await, fx.get("subscription", &touched).await);
    assert_eq!(before, after, "a refusal changed a record: it told the registrant an event fired");
    assert_eq!(
        file_before,
        std::fs::read(dir.path().join("registrations.json")).unwrap(),
        "a refusal rewrote the store"
    );
}

// ---- 6: callers cannot set the fields ----------------------------------------------------

#[tokio::test]
async fn create_ignores_or_refuses_the_host_written_members_and_patch_is_not_a_route() {
    let fx = Fx::new();
    let t = fx.target("post", false);
    for kind in ["schedule", "subscription"] {
        let mut body = json!({
            "target": t,
            "lastOutcome": "error",
            "lastError": { "code": "trap", "at": 1 },
            "consecutiveFailures": 99,
            "nextFireAt": 1,
        });
        if kind == "schedule" {
            body["intervalSeconds"] = json!(60);
        } else {
            body["topic"] = json!("@host/outc-post");
        }
        let (s, b) = http(&fx.st, Method::POST, &format!("/act/{}", noun(kind)), Some(&body.to_string())).await;
        let text = String::from_utf8_lossy(&b).into_owned();
        if s.is_client_error() {
            let (_, list) = http(&fx.st, Method::GET, &format!("/act/{}", noun(kind)), None).await;
            assert!(!String::from_utf8_lossy(&list).contains("\"id\""), "{kind}: refused but created: {text}");
            continue;
        }
        assert_eq!(s, StatusCode::CREATED, "{kind}: {text}");
        let created: Value = serde_json::from_slice(&b).unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        for v in [created.clone(), fx.get(kind, &id).await] {
            assert!(
                v.get("lastOutcome").is_none() && v.get("lastError").is_none(),
                "{kind}: the caller set an outcome: {v}"
            );
            assert_eq!(failures(&v), 0, "{kind}: the caller set the failure count: {v}");
            assert_ne!(v.get("nextFireAt"), Some(&json!(1)), "{kind}: the caller set nextFireAt: {v}");
        }
        let rec = fx.st.regs.snapshot().get(&id).cloned().unwrap();
        let stored = serde_json::to_string(&rec).unwrap();
        assert!(!stored.contains("\"trap\""), "{kind}: the stored record took the caller's values: {stored}");
        assert_eq!(
            rec.outcome,
            crate::store::RegOutcome::default(),
            "{kind}: the stored outcome took the caller's values"
        );

        let before = fx.get(kind, &id).await;
        let patch =
            json!({ "lastOutcome": "error", "lastError": { "code": "trap", "at": 1 }, "consecutiveFailures": 99 });
        let (ps, _) = http(&fx.st, Method::PATCH, &format!("/act/{}/{id}", noun(kind)), Some(&patch.to_string())).await;
        assert!(ps.is_client_error(), "{kind}: PATCH answered {ps}");
        assert_eq!(before, fx.get(kind, &id).await, "{kind}: PATCH changed the record");
    }
}

// ---- 7: Fs reopen and an old file ---------------------------------------------------------

#[tokio::test]
async fn an_fs_reopen_keeps_the_outcome_and_the_computed_next_fire_is_never_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = Fx::over(Arc::new(FsStore::open(dir.path()).unwrap()), None);
    fx.wasm_target("outc/reopen:act", true);
    let sch = fx.schedule("outc/reopen:act");
    let topic = "@host/outc-reopen";
    let sub = fx.subscription("outc/reopen:act", topic);
    fx.sweep_at(5000).await;
    fx.deliver(topic, 1).await;
    fx.deliver(topic, 2).await;
    let (a, b) = (fx.get("schedule", &sch).await, fx.get("subscription", &sub).await);
    assert_error(&a, "trap", 1);
    assert_error(&b, "trap", 2);
    assert_eq!(a["nextFireAt"], 5010, "{a}");

    let file = std::fs::read_to_string(dir.path().join("registrations.json")).unwrap();
    assert!(
        !file.to_lowercase().contains("next_fire") && !file.contains("nextFire"),
        "nextFireAt is computed, never stored: {file}"
    );

    drop(fx);
    let exec = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap());
    let st = state_over(exec, Arc::new(FsStore::open(dir.path()).unwrap()));
    assert_eq!(get_json(&st, "schedule", &sch).await, a, "the schedule's outcome survived a reopen");
    assert_eq!(get_json(&st, "subscription", &sub).await, b, "the subscription's outcome survived a reopen");
}

#[tokio::test]
async fn a_registrations_file_written_before_outcomes_existed_still_loads_and_then_records() {
    let dir = tempfile::tempdir().unwrap();
    let old = json!([
        { "id": "sch-1-old", "kind": "schedule", "owner": OWNER, "target": "outc/old:act",
          "interval_seconds": 30, "created_at_unix": 100, "last_fired_unix": 400 },
        { "id": "sub-2-old", "kind": "subscription", "owner": OWNER, "target": "outc/old:act",
          "topic": "@host/outc-old", "created_at_unix": 100, "last_fired_unix": 0 },
    ]);
    std::fs::write(dir.path().join("registrations.json"), old.to_string()).unwrap();
    let mut fx = Fx::over(Arc::new(FsStore::open(dir.path()).expect("an old registrations.json opens")), None);
    fx.n = 10;
    fx.wasm_target("outc/old:act", true);
    let v = fx.get("schedule", "sch-1-old").await;
    assert!(v.get("lastOutcome").is_none() && v.get("lastError").is_none() && failures(&v) == 0, "{v}");
    assert_eq!(v["lastFiredAt"], 400, "{v}");
    assert_eq!(v["nextFireAt"], 430, "nextFireAt = lastFiredAt + intervalSeconds: {v}");
    fx.sweep_at(1000).await;
    assert_error(&fx.get("schedule", "sch-1-old").await, "trap", 1);
}

// ---- 8: write on change only --------------------------------------------------------------

/// Registry writes one sweep (or delivery) caused.
async fn puts_during<F: std::future::Future<Output = usize>>(store: &CountingStore, f: F) -> usize {
    let before = store.puts();
    f.await;
    store.puts() - before
}

#[tokio::test]
async fn an_ok_streak_writes_nothing_and_a_change_writes() {
    for kind in ["schedule", "subscription"] {
        let mut fx = Fx::new();
        let t = fx.target("streak", false);
        let topic = "@host/outc-streak";
        let id = if kind == "schedule" { fx.schedule(&t) } else { fx.subscription(&t, topic) };
        let mut now = 1000;
        let mut seq = 0;
        macro_rules! fire {
            () => {{
                now += 20;
                seq += 1;
                if kind == "schedule" {
                    puts_during(&fx.store, fx.sweep_at(now)).await
                } else {
                    puts_during(&fx.store, fx.deliver(topic, seq)).await
                }
            }};
        }
        let _first = fire!(); // the first firing may write
        let (s1, s2, s3) = (fire!(), fire!(), fire!());
        assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 4, "{kind}: every firing ran");
        assert_eq!(fx.get(kind, &id).await["lastOutcome"], "ok");
        assert!(
            s1 == s2 && s2 == s3,
            "{kind}: an ok streak's firings wrote {s1}, {s2}, {s3} times: they must write the same, claim-only, amount"
        );

        *fx.probe.err.lock().unwrap() = Some((GUEST_CODE.into(), GUEST_MSG.into()));
        let e1 = fire!();
        let e2 = fire!();
        assert!(e1 > s3, "{kind}: the first error wrote nothing beyond an ok firing ({e1} vs {s3})");
        assert!(e2 > s3, "{kind}: an error writes every time, it is a change ({e2} vs {s3})");
        assert_error(&fx.get(kind, &id).await, "application-error", 2);

        *fx.probe.err.lock().unwrap() = None;
        let r1 = fire!();
        let r2 = fire!();
        assert!(r1 > s3, "{kind}: the first ok after an error wrote nothing ({r1} vs {s3})");
        assert_eq!(r2, s3, "{kind}: the second ok after an error wrote again ({r2} vs {s3})");
        let v = fx.get(kind, &id).await;
        assert_eq!((v["lastOutcome"].clone(), failures(&v)), (json!("ok"), 0), "{v}");
    }
}

// ---- 9: nextFireAt ------------------------------------------------------------------------

#[tokio::test]
async fn next_fire_at_is_last_fired_plus_the_interval_for_a_schedule_only() {
    let mut fx = Fx::new();
    let t = fx.target("next", false);
    let sch = fx.schedule(&t);
    fx.sweep_at(5000).await;
    let v = fx.get("schedule", &sch).await;
    assert_eq!(v["lastFiredAt"], 5000, "{v}");
    assert_eq!(v["nextFireAt"], 5010, "{v}");
    fx.sweep_at(5010).await;
    assert_eq!(fx.get("schedule", &sch).await["nextFireAt"], 5020);
    let (_, list) = http(&fx.st, Method::GET, "/act/schedules", None).await;
    let list: Value = serde_json::from_slice(&list).unwrap();
    assert_eq!(list["schedules"][0]["nextFireAt"], 5020, "the list renders the same member: {list}");
}

// ---- 10: out-of-order outcomes ------------------------------------------------------------

#[tokio::test]
async fn an_older_outcome_arriving_after_a_newer_one_does_not_overwrite_it() {
    let mut fx = Fx::new();
    let t = fx.target("order", false);
    let id = fx.schedule(&t);
    record_outcome(&fx.st, &id, 2000, "error", Some("trap"));
    assert_error(&fx.get("schedule", &id).await, "trap", 1);

    record_outcome(&fx.st, &id, 1000, "ok", None);
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "trap", 1);
    assert_eq!(v["lastError"]["at"], 2000, "a stale ok must not reset the streak or the time: {v}");
    record_outcome(&fx.st, &id, 1500, "error", Some("timeout"));
    assert_eq!(fx.get("schedule", &id).await, v, "a stale error changed the record");

    record_outcome(&fx.st, &id, 2000, "error", Some("timeout"));
    assert_error(&fx.get("schedule", &id).await, "timeout", 2);
    record_outcome(&fx.st, &id, 3000, "ok", None);
    let v = fx.get("schedule", &id).await;
    assert_eq!((v["lastOutcome"].clone(), failures(&v)), (json!("ok"), 0), "{v}");
}

// ---- no outcome for a firing that was dropped or whose registration is gone ---------------

#[tokio::test]
async fn a_firing_whose_registration_was_deleted_while_queued_records_nothing_and_resurrects_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = Fx::over(Arc::new(FsStore::open(dir.path()).unwrap()), None);
    // Two gated targets of one owner: the lane runs one and queues the other, in an order the registry's
    // iteration decides, so the registration to delete is the one whose target has NOT started.
    let t1 = fx.target("first", true);
    let t2 = fx.target("second", true);
    let a = fx.schedule(&t1);
    let b = fx.schedule(&t2);
    let st = fx.st.clone();
    let h = tokio::spawn({
        let st = fx.st.clone();
        async move { crate::registrations::fire_due_schedules(&st, 1000).await }
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while fx.probe.started.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no gated target started");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(h.await.unwrap(), 2, "setup: both schedules were claimed, one is queued behind the running one");
    let running = fx.probe.started.lock().unwrap()[0].clone();
    let queued = if running == "first" { b.clone() } else { a.clone() };
    st.regs.test_remove(&queued);
    st.regs.store.delete_registration(&queued).unwrap();
    fx.probe.gate_open.store(true, Ordering::SeqCst);
    st.regs.firings_idle().await;

    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 1, "the deleted registration's firing ran");
    assert!(
        st.regs.store.registrations().unwrap().iter().all(|r| r.id != queued),
        "an outcome write resurrected the deleted registration"
    );
    assert!(st.regs.snapshot().get(&queued).is_none());
    record_outcome(&st, &queued, 9000, "error", Some("trap"));
    assert!(
        st.regs.store.registrations().unwrap().iter().all(|r| r.id != queued),
        "recording an outcome for a missing id inserted it"
    );
    assert!(!std::fs::read_to_string(dir.path().join("registrations.json")).unwrap().contains(&queued));
}

// ---- the registry store the counting cells wrap ---------------------------------------------

impl Store for CountingStore {
    fn put_blob(&self, a: &str, b: &[u8]) -> std::io::Result<()> {
        self.inner.put_blob(a, b)
    }
    fn get_blob_bounded(&self, a: &str, max: u64) -> std::io::Result<crate::store::BlobRead> {
        self.inner.get_blob_bounded(a, max)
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
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put_registration(r)
    }
    fn create_registration(&self, r: &crate::store::RegistrationRecord, cap: usize) -> std::io::Result<bool> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.create_registration(r, cap)
    }
    fn registrations(&self) -> std::io::Result<Vec<crate::store::RegistrationRecord>> {
        self.inner.registrations()
    }
    fn registration_present_shared(&self, id: &str) -> std::io::Result<Option<bool>> {
        if self.present_err.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("injected read failure"));
        }
        self.inner.registration_present_shared(id)
    }
    fn delete_registration(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete_registration(id)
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
// ---- review round 1: M3, M8 ----------------------------------------------------------------

/// The sweep's claim persists the whole record, so it must carry the LIVE outcome, not the stale
/// snapshot the sweep took. The hook lands an outcome between the snapshot and the claim; it is
/// dated after the sweep, so the firing's own result is ignored and only the claim's copy is left.
#[tokio::test]
async fn a_sweep_claim_carries_the_outcome_recorded_after_its_snapshot() {
    let mut fx = Fx::new();
    let t = fx.target("claimcopy", false);
    let id = fx.schedule(&t);
    let st = fx.st.clone();
    let hook_id = id.clone();
    *fx.st.regs.sweep_hook.lock().unwrap() = Some(Arc::new(move |_| {
        let (st, id) = (st.clone(), hook_id.clone());
        Box::pin(async move { record_outcome(&st, &id, 9_000, "error", Some("trap")) })
    }));
    assert_eq!(fx.sweep_at(1000).await, 1);
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "trap", 1);
    let stored = fx.store.inner.registrations().unwrap().into_iter().find(|r| r.id == id).unwrap();
    assert_eq!(stored.outcome.last.as_deref(), Some("error"), "the claim wrote back a stale outcome");
    assert_eq!(stored.outcome.consecutive_failures, 1);
}

#[tokio::test]
async fn an_unreadable_shared_row_is_an_internal_error_not_silence() {
    let mut fx = Fx::new();
    let t = fx.target("unreadable", false);
    let id = fx.schedule(&t);
    fx.store.present_err.store(true, Ordering::SeqCst);
    fx.sweep_at(1000).await;
    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 0, "the target must not run");
    assert_error(&fx.get("schedule", &id).await, "internal", 1);
}

#[tokio::test]
async fn a_target_that_returns_quota_itself_is_an_invalid_input_error_that_counts() {
    // Only the host attests `quota` (ADR-0147), so a verb's own one is `invalid-input`: a counted error, not a skip.
    let mut fx = Fx::new();
    let t = fx.target("refusal", false);
    *fx.probe.err.lock().unwrap() = Some(("quota".into(), "m".into()));
    let id = fx.schedule(&t);
    fx.sweep_at(1000).await;
    assert_eq!(fx.probe.runs.load(Ordering::SeqCst), 1, "the target ran");
    let v = fx.get("schedule", &id).await;
    assert_error(&v, "invalid-input", 1);
}

/// `skipped` is a refusal before the target ran: the parent-side quota gate (`pre_run`) or a
/// host-honoured `delegation-bound`. A quota met while running, in-process or flattened to a
/// `Remote` by an isolation worker, is an error on both backends. (A guest cannot forge
/// `delegation-bound`; the host mints it, so this drives the classifier with the host's shapes.)
/// The in-process root quota gate marks its refusal `pre_run`; the registration classifier relies on it.
#[test]
fn the_in_process_root_quota_gate_marks_its_refusal_pre_run() {
    let fx = Fx::over(Arc::new(MemStore::new()), Some(0));
    fx.wasm_target("outc/gate:act", true);
    let err = crate::executors::Executor::invoke(
        &*fx.exec,
        "outc/gate:act",
        Some(VerbKind::Action),
        &crate::Principal::anonymous(),
        Vec::new(),
    )
    .expect_err("a zero calls cap refuses before anything runs");
    assert!(matches!(err, crate::wasm_exec::InvokeError::Quota(h) if h.pre_run), "got {err:?}");
}

#[test]
fn the_classifier_skips_only_pre_run_quota_and_delegation_bound() {
    use crate::wasm_exec::InvokeError as E;
    let hit = || crate::quota::QuotaHit {
        dimension: "calls",
        retry_after_secs: None,
        pre_run: false,
        webhook_account: false,
    };
    let gate = crate::quota::QuotaHit { pre_run: true, ..hit() };
    assert_eq!(super::outcome_of_error(E::Quota(gate)), ("skipped", "quota"));
    assert_eq!(super::outcome_of_error(E::Quota(hit())), ("error", "quota"), "a quota met while running counts");
    assert_eq!(super::outcome_of_error(E::Guest { code: "quota".into(), message: "m".into() }), ("error", "quota"));
    assert_eq!(
        super::outcome_of_error(E::Remote { status: 429, code: "quota".into(), detail: "d".into(), over_limit: false }),
        ("error", "quota")
    );
    assert_eq!(
        super::outcome_of_error(E::Guest { code: "delegation-bound".into(), message: "m".into() }),
        ("skipped", "delegation-bound")
    );
    assert_eq!(
        super::outcome_of_error(E::Remote {
            status: 403,
            code: "delegation-bound".into(),
            detail: "d".into(),
            over_limit: false
        }),
        ("skipped", "delegation-bound")
    );
    assert_eq!(super::outcome_of_error(E::Trap("t".into())), ("error", "trap"));
    assert_eq!(super::outcome_of_error(E::Forbidden("f".into())), ("error", "forbidden"));
}

/// A repeated identical skip writes nothing and keeps the first skip's time.
#[tokio::test]
async fn a_repeated_identical_skip_keeps_the_first_time_and_writes_nothing() {
    let mut fx = Fx::new();
    let t = fx.target("skiprun", false);
    let id = fx.schedule(&t);
    record_outcome(&fx.st, &id, 100, "skipped", Some("quota"));
    let puts = fx.store.puts();
    record_outcome(&fx.st, &id, 200, "skipped", Some("quota"));
    assert_eq!(fx.store.puts(), puts, "an identical skip must not write");
    assert_eq!(fx.get("schedule", &id).await["lastError"]["at"], 100);
    record_outcome(&fx.st, &id, 300, "skipped", Some("delegation-bound"));
    assert_eq!(fx.store.puts(), puts + 1, "a different skip writes");
}

/// A firing logs its failure once, from the firing itself; reading the outcome's code logs nothing.
#[test]
fn reading_a_firings_outcome_code_logs_no_second_line() {
    use tracing_subscriber::layer::SubscriberExt;
    let logs = crate::telemetry::test_capture::CaptureLayer::new();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
    tracing::callsite::rebuild_interest_cache();
    let fault = crate::wasm_exec::InvokeError::Trap("leak-twice".to_string());
    assert_eq!(crate::registrations::outcome_of_error(fault), ("error", "trap"));
    let lines: Vec<String> = logs.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect();
    assert!(lines.is_empty(), "a second line for one failure: {lines:?}");
}
