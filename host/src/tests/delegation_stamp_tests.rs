//! ADR-0109 D6 b and D6 c: registrations follow their grant, and code installed
//! under a delegation carries the elevated-code stamp.
//!
//! **How the tests observe anything.** Only over HTTP and the two sweep seams
//! (`registrations::fire_due_schedules`, `deliver_event`), never through a
//! stored field: the stamp and the registration's grant id are the implementer's
//! to name. The visible traces are the ones the ADR names: `meta.verb.boundVia`
//! (the actor id, never the grant id), `403` `delegation-bound`, and the side
//! effects of JavaScript verbs (a counter, a hook marker).
//!
//! **Every test has a control that passes today** (an ordinary-bearer or
//! no-grant copy of the same step), asserted BEFORE the delegated step, so a red
//! run names the missing D6 behaviour and not a broken harness.
//!
//! **Which router.** Every request goes through [`crate::grants::test_router`]
//! (recognition on). Every verb is a JavaScript source verb, so the
//! JS runner artifact is required (`make build-js-runner`); without it a test
//! skips loudly, and `RESTACT_REQUIRE_JS=1` makes that a hard failure (the
//! repo-wide convention).
//!
//! **Both backends.** Loops [`backends`] (mem, fs, PostgreSQL when
//! `RESTACT_DATABASE_URL` is set; scope that env to these tests, restact#255).
//! The registry's own store is the backend's store, so the registration record
//! and the stamp both go through it, and the `*_survive_a_reload` tests rebuild
//! the whole state from the same store.
//!
//! **Process isolation.** The `*_under_process_isolation` tests run the same
//! scenario cores with a [`ProcessExecutor`] over an `FsStore` and the real
//! `restactd` binary as the worker (the `process_exec.rs` pattern). Run just
//! them with `cargo test -p restactd --lib process_isolation`; the host
//! binary is rebuilt by the test (`cargo build --bin restactd`), as in
//! `process_exec::tests::host_binary`.
//!
//! **Pins where the ADR is silent** (the implementer follows them; escalate, do
//! not weaken): see `task-5-tests-report.md`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{backends, call, code, create, token, uniq, Resp, SECRET};
use crate::store::{now_unix, Store};
use crate::wasm_exec::WasmtimeExecutor;

/// [`backends`], optionally narrowed by `RESTACT_T5_BACKEND=mem|fs|postgres`
/// (a debugging aid: lets the PostgreSQL leg run alone).
fn bk() -> Vec<crate::tests::grants_tests::Backend> {
    let only = std::env::var("RESTACT_T5_BACKEND").unwrap_or_default();
    backends()
        .into_iter()
        .filter(|b| only.is_empty() || b.name == only)
        .collect()
}

// ---- the world --------------------------------------------------------------

const RUNNER: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

fn runner_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(RUNNER)
}

/// `true` when the JS runner artifact exists. Absent: a loud skip, or a panic
/// under `RESTACT_REQUIRE_JS=1` (http_tests.rs `require_js_or_skip`).
fn have_runner() -> bool {
    if runner_path().exists() {
        return true;
    }
    if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
        panic!("RESTACT_REQUIRE_JS=1 but js-runner unavailable (ADR-0109 D6 stamp tests)");
    }
    eprintln!("  (skip) js-runner unavailable");
    false
}

/// Finish a state: share the backend store with the grants API and the
/// registration registry (so a reload sees both), no min gap on subscriptions.
fn finish(st: Arc<AppState>, store: &Arc<dyn Store>) -> Arc<AppState> {
    crate::bootstrap::bootstrap_js_runner(&st, runner_path().to_str().expect("utf8 path"));
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.regs = Arc::new(crate::registrations::RegState::new(
        store.clone(),
        true,
        10,
        32,
        32,
        0,
    ));
    Arc::new(st)
}

struct W {
    st: Arc<AppState>,
    store: Arc<dyn Store>,
    /// Sweep clock and event sequence: strictly increasing, so every sweep finds
    /// every schedule due and every delivery is a fresh `(subscription, seq)`.
    clock: AtomicU64,
    seq: AtomicU64,
    _dir: Option<tempfile::TempDir>,
}

impl W {
    fn new(store: Arc<dyn Store>) -> Option<W> {
        if !have_runner() {
            return None;
        }
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let st =
            crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        Some(W::from(finish(st, &store), store, None))
    }

    fn from(st: Arc<AppState>, store: Arc<dyn Store>, dir: Option<tempfile::TempDir>) -> W {
        W {
            st,
            store,
            clock: AtomicU64::new(now_unix() + 1_000_000),
            seq: AtomicU64::new(1),
            _dir: dir,
        }
    }

    /// The same data, a NEW process image: a fresh executor and registry loaded
    /// from the same store.
    fn reload(&self) -> W {
        let exec = WasmtimeExecutor::new(self.store.clone()).expect("executor");
        let st =
            crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        W::from(finish(st, &self.store), self.store.clone(), None)
    }

    /// `RESTACT_ISOLATION=process`: a `ProcessExecutor` over an `FsStore`, the
    /// real host binary as the worker.
    fn process_isolated() -> Option<W> {
        if !have_runner() {
            return None;
        }
        let host = match host_binary() {
            Some(h) => h,
            None => {
                if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
                    panic!("RESTACT_REQUIRE_JS=1 but the restactd binary could not be built");
                }
                eprintln!("  (skip) restactd binary not built");
                return None;
            }
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
        let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        let mut pe = crate::process_exec::ProcessExecutor::new(
            inner,
            Some(dir.path().to_str().expect("utf8").to_string()),
        )
        .expect("process executor");
        pe.set_confinement(None);
        pe.with_test_compile_child();
        pe.set_exe(host);
        let st =
            crate::tests::http_tests::mk_state(Arc::new(pe), Some(SECRET.to_vec()), Default::default());
        Some(W::from(finish(st, &store), store, Some(dir)))
    }

    // ---- requests

    async fn req(&self, m: &str, uri: &str, tok: Option<&str>, body: Option<Value>) -> Resp {
        call(&self.st, m, uri, tok, body).await
    }

    /// A request whose body is JavaScript source.
    async fn src(&self, m: &str, uri: &str, tok: &str, source: &str) -> Resp {
        let rq = Request::builder()
            .method(m)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::CONTENT_TYPE, "text/javascript")
            .body(Body::from(source.to_string()))
            .expect("request");
        let resp = crate::grants::test_router(&self.st)
            .oneshot(rq)
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp {
            status,
            headers,
            text,
            json,
        }
    }

    /// A request whose body is raw bytes of media type `ct`.
    async fn raw(&self, m: &str, uri: &str, tok: &str, ct: &str, body: Vec<u8>) -> Resp {
        let rq = Request::builder()
            .method(m)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {tok}"))
            .header(header::CONTENT_TYPE, ct)
            .body(Body::from(body))
            .expect("request");
        let resp = crate::grants::test_router(&self.st)
            .oneshot(rq)
            .await
            .expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp {
            status,
            headers,
            text,
            json,
        }
    }

    /// `POST /v1/modules?verb=<route>&<extra>` with source `s`. Every verb here gets a
    /// generous explicit `wall_ms` (restact#342): none of these tests asserts timing, and
    /// the 2 s default budget also covers runner boot and store fsyncs,
    /// which a loaded CI runner can stretch into a spurious 504.
    async fn deploy(&self, tok: &str, route: &str, extra: &str, s: &str) -> Resp {
        self.src(
            "POST",
            &format!("/v1/modules?verb={route}&lang=text/javascript&wall_ms=30000&{extra}"),
            tok,
            s,
        )
        .await
    }

    async fn must_deploy(&self, tok: &str, route: &str, extra: &str, s: &str) {
        let r = self.deploy(tok, route, extra, s).await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "deploy {route} ({extra}): {}",
            r.text
        );
    }

    /// The object `name` (owner-only), created by `tok`.
    async fn obj(&self, tok: &str, name: &str) {
        let r = self
            .req(
                "PUT",
                &format!("/v1/{name}"),
                Some(tok),
                Some(json!({"seed": "1"})),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "setup {name}: {}", r.text);
    }

    /// An action invocation (`POST`).
    async fn hit(&self, tok: &str, route: &str) -> Resp {
        self.req("POST", &format!("/v1/{route}"), Some(tok), Some(json!({})))
            .await
    }

    async fn policy(&self, tok: &str, name: &str) -> Value {
        self.req("GET", &format!("/v1/{name}:act/policy"), Some(tok), None)
            .await
            .json
    }

    async fn meta(&self, tok: &str, route: &str) -> Resp {
        let r = self
            .req("GET", &format!("/v1/{route}/meta"), Some(tok), None)
            .await;
        assert_eq!(r.status, StatusCode::OK, "meta {route}: {}", r.text);
        r
    }

    /// `meta.verb.boundVia`, the stamp's visible trace (D6 c).
    async fn bound_via(&self, tok: &str, route: &str) -> Option<String> {
        self.meta(tok, route).await.json["verb"]["boundVia"]
            .as_str()
            .map(String::from)
    }

    /// A numeric attribute `k` on the object `name`, read as `tok` (0 when absent).
    async fn num(&self, tok: &str, name: &str, k: &str) -> u64 {
        let r = self
            .req("GET", &format!("/v1/{name}"), Some(tok), None)
            .await;
        if r.status != StatusCode::OK {
            return 0;
        }
        match &r.json[k] {
            Value::String(s) => s.parse().unwrap_or(0),
            Value::Number(n) => n.as_u64().unwrap_or(0),
            _ => 0,
        }
    }

    async fn text(&self, tok: &str, name: &str, k: &str) -> String {
        let r = self
            .req("GET", &format!("/v1/{name}"), Some(tok), None)
            .await;
        r.json[k].as_str().unwrap_or("").to_string()
    }

    // ---- grants

    /// A REAL delegated token (a real exchange): `subject_tok` grants `actor`,
    /// who exchanges. Returns (grant id, delegated token).
    async fn grant(&self, subject_tok: &str, actor: &str, read_only: bool) -> (String, String) {
        let g = create(
            &self.st,
            subject_tok,
            actor,
            json!({"read_only": read_only}),
        )
        .await;
        let id = g["id"].as_str().expect("grant id").to_string();
        let r = ok(xchg(&self.st, &id, &token(actor), ACCESS_TYPE).await);
        (
            id,
            r.json["access_token"]
                .as_str()
                .expect("access_token")
                .to_string(),
        )
    }

    async fn set_ro(&self, subject_tok: &str, gid: &str, ro: bool) {
        let r = self
            .req(
                "PATCH",
                &format!("/v1/tokens/grants/{gid}"),
                Some(subject_tok),
                Some(json!({"read_only": ro})),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "PATCH read_only={ro}: {}", r.text);
    }

    async fn kill(&self, subject_tok: &str, gid: &str) {
        let r = self
            .req(
                "DELETE",
                &format!("/v1/tokens/grants/{gid}"),
                Some(subject_tok),
                None,
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "DELETE grant: {}", r.text);
    }

    // ---- registrations

    async fn schedule(&self, tok: &str, target: &str) -> String {
        let r = self
            .req(
                "POST",
                "/v1/schedules",
                Some(tok),
                Some(json!({"target": target, "intervalSeconds": 10})),
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "schedule {target}: {}",
            r.text
        );
        r.json["id"].as_str().expect("schedule id").to_string()
    }

    async fn subscription(&self, tok: &str, topic: &str, target: &str) -> String {
        let r = self
            .req(
                "POST",
                "/v1/subscriptions",
                Some(tok),
                Some(json!({"topic": topic, "target": target})),
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::CREATED,
            "subscription {topic} -> {target}: {}",
            r.text
        );
        r.json["id"].as_str().expect("subscription id").to_string()
    }

    /// One schedule sweep with every schedule due.
    async fn sweep(&self) {
        let now = self.clock.fetch_add(100_000, Ordering::SeqCst) + 100_000;
        crate::registrations::fire_due_schedules(&self.st, now).await;
        self.st.regs.firings_idle().await;
    }

    /// One published event on `topic`, delivered to its subscriptions.
    async fn deliver(&self, topic: &str) {
        let ev = crate::events::Event {
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
            topic: topic.to_string(),
            name: "onChange".to_string(),
            data: "{}".to_string(),
            ..Default::default()
        };
        crate::registrations::deliver_event(&self.st, &ev).await;
        self.st.regs.firings_idle().await;
    }
}

// ---- verb sources -----------------------------------------------------------

/// Counts its runs in `n` on its own bound object.
const COUNT: &str = r#"function invoke(i){ var n=Number(obj.get("n")||"0")+1; obj.set("n",String(n)); return String(n); }"#;
/// A lifecycle hook: records the path of the object that fired it on the object
/// `mark` (unique per test: the PostgreSQL leg shares one database).
fn hook_src(mark: &str) -> String {
    format!(r#"function invoke(i){{ obj.setAt("{mark}","saw",obj.path()); return "ok"; }}"#)
}
/// Plain action, no side effect.
const PLAIN: &str = r#"function invoke(i){ return "plain"; }"#;
/// Reports the identity the frame acts as.
const WHO: &str = r#"function invoke(i){ return caller.subject()||"anon"; }"#;

fn version(label: &str) -> String {
    format!(r#"function invoke(i){{ return "{label}"; }}"#)
}

fn bound(r: &Resp, what: &str) {
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "{what}: want 403 delegation-bound, got {}: {}",
        r.status,
        r.text
    );
    assert_eq!(code(r), "delegation-bound", "{what}: {}", r.text);
}

fn is_ok(r: &Resp, what: &str) {
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{what}: want 200, got {}: {}",
        r.status,
        r.text
    );
}

/// The subject's tokens.
fn pair() -> (String, String, String, String) {
    let (alice, bob) = (uniq("alice"), uniq("bob"));
    let (at, bt) = (token(&alice), token(&bob));
    (alice, at, bob, bt)
}

// =========================================================================
// D6 b - registrations made under delegation follow their grant
// =========================================================================

/// DELEG-REGISTRATION. A schedule and a subscription created by a delegated
/// request both fire while the grant is live; both are skipped after
/// `PATCH read_only:true` (the target is an action) and after `DELETE`; both
/// fire again when the grant goes back to write (the skip is per firing, not a
/// deletion). The registration itself remains after the skip, and its subject
/// may delete it. Control first: the SAME registrations made with the subject's
/// own bearer keep firing, whatever any grant does.
async fn reg_follows_its_grant(w: &W) {
    let (alice, at, bob, _bt) = pair();
    let r1 = uniq("r1");
    w.obj(&at, &r1).await;
    w.must_deploy(&at, &format!("{r1}:tick"), "kind=action", COUNT)
        .await;

    // Control: an ordinary registration (own bearer, no grant) fires and stays firing.
    let own_s = w.schedule(&at, &format!("{r1}:tick")).await;
    w.sweep().await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        1,
        "control: an ordinary schedule fires"
    );
    w.req("DELETE", &format!("/v1/schedules/{own_s}"), Some(&at), None)
        .await;
    let own_u = w.subscription(&at, &r1, &format!("{r1}:tick")).await;
    w.deliver(&r1).await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        2,
        "control: an ordinary subscription fires"
    );
    w.req(
        "DELETE",
        &format!("/v1/subscriptions/{own_u}"),
        Some(&at),
        None,
    )
    .await;

    let (g, dt) = w.grant(&at, &bob, false).await;
    let sid = w.schedule(&dt, &format!("{r1}:tick")).await;
    let uid = w.subscription(&dt, &r1, &format!("{r1}:tick")).await;
    // Both belong to the subject (the delegated principal IS the subject).
    is_ok(
        &w.req("GET", &format!("/v1/schedules/{sid}"), Some(&at), None)
            .await,
        "the subject sees the schedule",
    );

    // Live write grant: both fire.
    w.sweep().await;
    assert_eq!(w.num(&at, &r1, "n").await, 3, "live: the schedule fires");
    w.deliver(&r1).await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        4,
        "live: the subscription fires"
    );

    // Read-only: the target is an action, so both are skipped.
    w.set_ro(&at, &g, true).await;
    w.sweep().await;
    w.deliver(&r1).await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        4,
        "read-only grant: schedule and subscription skipped"
    );

    // Back to write: they fire again.
    w.set_ro(&at, &g, false).await;
    w.sweep().await;
    w.deliver(&r1).await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        6,
        "write again: both fire again"
    );

    // Revoked: skipped for good, but the registrations remain and are deletable.
    w.kill(&at, &g).await;
    w.sweep().await;
    w.deliver(&r1).await;
    assert_eq!(
        w.num(&at, &r1, "n").await,
        6,
        "dead grant: schedule and subscription skipped"
    );
    is_ok(
        &w.req("GET", &format!("/v1/schedules/{sid}"), Some(&at), None)
            .await,
        "the schedule remains after the skip",
    );
    is_ok(
        &w.req("GET", &format!("/v1/subscriptions/{uid}"), Some(&at), None)
            .await,
        "the subscription remains after the skip",
    );
    assert_eq!(
        w.req("DELETE", &format!("/v1/schedules/{sid}"), Some(&at), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        w.req(
            "DELETE",
            &format!("/v1/subscriptions/{uid}"),
            Some(&at),
            None
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    let _ = alice;
}

async fn deleg_registration_follows_its_grant() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        reg_follows_its_grant(&w).await;
    }
}

/// The grant a registration stores is durable state (both backends): rebuild the
/// whole state from the same store and the skip still applies. Control: the
/// reloaded registration fires while the grant is live. Kills: a grant id held
/// only in the in-memory live map (a reloaded record then fires forever).
async fn deleg_registration_grant_survives_a_reload() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let r2 = uniq("r2");
        w.obj(&at, &r2).await;
        w.must_deploy(&at, &format!("{r2}:tick"), "kind=action", COUNT)
            .await;
        let (g, dt) = w.grant(&at, &bob, false).await;
        w.schedule(&dt, &format!("{r2}:tick")).await;
        w.subscription(&dt, &r2, &format!("{r2}:tick")).await;

        let w2 = w.reload();
        w2.sweep().await;
        w2.deliver(&r2).await;
        assert_eq!(
            w2.num(&at, &r2, "n").await,
            2,
            "[{n}] control: the reloaded registrations fire under a live grant"
        );
        w2.kill(&at, &g).await;
        w2.sweep().await;
        w2.deliver(&r2).await;
        assert_eq!(
            w2.num(&at, &r2, "n").await,
            2,
            "[{n}] the reloaded registrations remember their grant: skipped once it is dead"
        );
    }
}

/// A registration the ACTOR makes with its OWN credential records a grant only
/// when its target is stamped (D6 c). Against an unstamped target nothing is
/// recorded, so its firings never depend on any grant. Kills: recording a grant
/// for every registration of an actor (which would pause ordinary work).
async fn deleg_actor_registration_on_an_unstamped_target_records_no_grant() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (r3, bx) = (uniq("r3"), uniq("bx"));
        w.obj(&bt, &bx).await;
        // An ordinary action alice owns and bob may execute: it runs as the
        // registrant (bob) and counts on bob's own object.
        let src = format!(
            r#"function invoke(i){{ var n=Number(obj.getAt("{bx}","n")||"0")+1; obj.setAt("{bx}","n",String(n)); return String(n); }}"#
        );
        w.must_deploy(&at, &format!("{r3}:tick"), "kind=action&exec=public", &src)
            .await;
        let (g, _dt) = w.grant(&at, &bob, false).await;
        w.schedule(&bt, &format!("{r3}:tick")).await;
        w.sweep().await;
        assert_eq!(
            w.num(&bt, &bx, "n").await,
            1,
            "[{n}] control: bob's schedule fires"
        );
        w.kill(&at, &g).await;
        w.sweep().await;
        assert_eq!(
            w.num(&bt, &bx, "n").await,
            2,
            "[{n}] an unstamped target: the actor's own schedule is unaffected by the dead grant"
        );
    }
}

// =========================================================================
// D6 c - the elevated-code stamp: set, checked at three sites, cleared
// =========================================================================

/// DELEG-ELEVATED-DOOR (the ADR's case, composed of the three site pins below).
/// Under a write grant the delegated token deploys a `runs_as=owner` action
/// whose execute admits bob and an `onCreate` hook that writes a marker. Bob's
/// own bearer registers a schedule on the action. Live: bob invokes (200), the
/// hook fires, the schedule fires. Read-only and again after `DELETE`: bob's own
/// invocation is `403 delegation-bound`, alice's own write does not fire the hook,
/// bob's schedule is skipped; `meta` shows `boundVia` = bob. Back to write (before
/// the delete) everything runs again. After alice re-saves the ACTION's policy
/// unchanged: bob is `200` again, the schedule STAYS skipped (it recorded the
/// grant), and the hook stays paused (the re-save confirmed only the action).
async fn elevated_door(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let (door, hk, ctl, ctlhk) = (uniq("door"), uniq("hk"), uniq("ctl"), uniq("ch"));
    w.obj(&at, &door).await;
    w.obj(&at, &ctl).await;
    let (hm, cm) = (uniq("hookmark"), uniq("ctlmark"));
    w.obj(&at, &hm).await;
    w.obj(&at, &cm).await;

    // Control: alice's OWN elevated action and hook (no grant) are never paused.
    w.must_deploy(
        &at,
        &format!("{ctl}:act"),
        "kind=action&runs_as=owner&exec=public",
        COUNT,
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{ctlhk}/{{id}}:onCreate"),
        "kind=action",
        &hook_src(&cm),
    )
    .await;
    is_ok(
        &w.hit(&bt, &format!("{ctl}:act")).await,
        "control: bob invokes alice's own elevated action",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{ctlhk}/a"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &cm, "saw").await,
        format!("{ctlhk}/a"),
        "control: alice's own hook fires"
    );

    let (g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(
        &dt,
        &format!("{door}:act"),
        "kind=action&runs_as=owner&exec=public",
        COUNT,
    )
    .await;
    w.must_deploy(
        &dt,
        &format!("{hk}/{{id}}:onCreate"),
        "kind=action",
        &hook_src(&hm),
    )
    .await;
    assert_eq!(
        w.bound_via(&at, &format!("{door}:act")).await.as_deref(),
        Some(bob.as_str()),
        "meta shows boundVia = the actor"
    );
    assert_eq!(
        w.bound_via(&at, &format!("{ctl}:act")).await,
        None,
        "the control verb carries no stamp"
    );
    w.schedule(&bt, &format!("{door}:act")).await;

    // Live.
    is_ok(
        &w.hit(&bt, &format!("{door}:act")).await,
        "live: bob invokes the elevated action",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{hk}/a"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/a"),
        "live: the hook fires"
    );
    w.sweep().await;
    assert_eq!(
        w.num(&at, &door, "n").await,
        2,
        "live: bob's schedule fires (and so did his invocation)"
    );

    // Read-only: actions and hooks pause.
    w.set_ro(&at, &g, true).await;
    bound(
        &w.hit(&bt, &format!("{door}:act")).await,
        "read-only: bob's invocation",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{hk}/b"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/a"),
        "read-only: the hook is skipped"
    );
    w.sweep().await;
    assert_eq!(
        w.num(&at, &door, "n").await,
        2,
        "read-only: bob's schedule is skipped"
    );
    assert_eq!(
        w.bound_via(&at, &format!("{door}:act")).await.as_deref(),
        Some(bob.as_str())
    );
    // The control pair is untouched.
    is_ok(
        &w.hit(&bt, &format!("{ctl}:act")).await,
        "read-only: the control action",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{ctlhk}/b"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &cm, "saw").await,
        format!("{ctlhk}/b"),
        "read-only: the control hook still fires"
    );

    // Back to write: all of it runs again.
    w.set_ro(&at, &g, false).await;
    is_ok(
        &w.hit(&bt, &format!("{door}:act")).await,
        "write again: bob's invocation",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{hk}/c"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/c"),
        "write again: the hook fires"
    );
    w.sweep().await;
    assert_eq!(
        w.num(&at, &door, "n").await,
        4,
        "write again: the schedule fires"
    );

    // Revoked.
    w.kill(&at, &g).await;
    bound(
        &w.hit(&bt, &format!("{door}:act")).await,
        "revoked: bob's invocation",
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{hk}/d"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/c"),
        "revoked: the hook is skipped"
    );
    w.sweep().await;
    assert_eq!(
        w.num(&at, &door, "n").await,
        4,
        "revoked: bob's schedule is skipped"
    );
    assert_eq!(
        w.bound_via(&at, &format!("{door}:act")).await.as_deref(),
        Some(bob.as_str()),
        "boundVia stays until the re-save"
    );

    // alice's "keep this": an unchanged policy re-save, own bearer.
    let pol = w
        .req("GET", &format!("/v1/{door}:act/policy"), Some(&at), None)
        .await;
    assert_eq!(pol.status, StatusCode::OK, "{}", pol.text);
    let r = w
        .req(
            "PUT",
            &format!("/v1/{door}:act/policy"),
            Some(&at),
            Some(pol.json.clone()),
        )
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "re-save: {}", r.text);
    assert_eq!(
        w.bound_via(&at, &format!("{door}:act")).await,
        None,
        "re-save clears boundVia"
    );
    is_ok(
        &w.hit(&bt, &format!("{door}:act")).await,
        "after the re-save: bob's invocation",
    );
    w.sweep().await;
    assert_eq!(
        w.num(&at, &door, "n").await,
        5,
        "after the re-save: the actor's schedule STAYS skipped (it recorded the grant)"
    );
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{hk}/e"),
            Some(&at),
            Some(json!({"v": "1"}))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/c"),
        "after the re-save: the hook (not re-saved) stays paused"
    );
}

async fn deleg_elevated_door() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        elevated_door(&w).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_registration_follows_grant_unstamped_door_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_registration_follows_its_grant,
        deleg_registration_grant_survives_a_reload,
        deleg_actor_registration_on_an_unstamped_target_records_no_grant,
        deleg_elevated_door,
    );
}

async fn deleg_elevated_door_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    elevated_door(&w).await;
}

/// SITE 1, the authority switch. Nothing but a direct request reaches the
/// stamped action (no hook, no registration): read-only and revoked both refuse
/// `403 delegation-bound`, for bob's own bearer. Kills: removing the stamp check
/// at the switch (`wasm_exec`'s `runs_as_owner` arm).
async fn site_switch(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let (sw, plain) = (uniq("sw"), uniq("pl"));
    w.obj(&at, &sw).await;
    // Control: an unstamped elevated action is invoked freely, grant or no grant.
    w.must_deploy(
        &at,
        &format!("{plain}:act"),
        "kind=action&runs_as=owner&exec=public",
        PLAIN,
    )
    .await;
    let (g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(
        &dt,
        &format!("{sw}:act"),
        "kind=action&runs_as=owner&exec=public",
        PLAIN,
    )
    .await;
    is_ok(&w.hit(&bt, &format!("{sw}:act")).await, "live");
    w.set_ro(&at, &g, true).await;
    bound(&w.hit(&bt, &format!("{sw}:act")).await, "read-only");
    is_ok(
        &w.hit(&bt, &format!("{plain}:act")).await,
        "read-only: the unstamped control",
    );
    w.kill(&at, &g).await;
    bound(&w.hit(&bt, &format!("{sw}:act")).await, "revoked");
    is_ok(
        &w.hit(&bt, &format!("{plain}:act")).await,
        "revoked: the unstamped control",
    );
}

async fn deleg_stamp_site_switch() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        site_switch(&w).await;
    }
}

/// SITE 2, hook firing. A stamped HOOK, nothing else: alice's writes fire it
/// while the grant is live and write; skipped (logged) while read-only; fire
/// again on write; skipped for good once revoked. Control: the same hook
/// deployed with alice's own bearer fires through all of it. Kills: removing the
/// stamp check at hook firing (`wasm_exec`'s lifecycle path).
async fn site_hook(w: &W) {
    let (_alice, at, bob, _bt) = pair();
    let (hk, ch) = (uniq("hk"), uniq("ch"));
    let (hm, cm) = (uniq("hookmark"), uniq("ctlmark"));
    w.obj(&at, &hm).await;
    w.obj(&at, &cm).await;
    w.must_deploy(
        &at,
        &format!("{ch}/{{id}}:onCreate"),
        "kind=action",
        &hook_src(&cm),
    )
    .await;
    let (g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(
        &dt,
        &format!("{hk}/{{id}}:onCreate"),
        "kind=action",
        &hook_src(&hm),
    )
    .await;
    let put = |p: String| {
        let at = at.clone();
        async move {
            assert_eq!(
                w.req(
                    "PUT",
                    &format!("/v1/{p}"),
                    Some(&at),
                    Some(json!({"v": "1"}))
                )
                .await
                .status,
                StatusCode::CREATED
            )
        }
    };
    put(format!("{ch}/1")).await;
    assert_eq!(
        w.text(&at, &cm, "saw").await,
        format!("{ch}/1"),
        "control: the unstamped hook fires"
    );
    put(format!("{hk}/1")).await;
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/1"),
        "live: fires"
    );
    w.set_ro(&at, &g, true).await;
    put(format!("{hk}/2")).await;
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/1"),
        "read-only: skipped"
    );
    w.set_ro(&at, &g, false).await;
    put(format!("{hk}/3")).await;
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/3"),
        "write again: fires"
    );
    w.kill(&at, &g).await;
    put(format!("{hk}/4")).await;
    assert_eq!(
        w.text(&at, &hm, "saw").await,
        format!("{hk}/3"),
        "revoked: skipped"
    );
    put(format!("{ch}/2")).await;
    assert_eq!(
        w.text(&at, &cm, "saw").await,
        format!("{ch}/2"),
        "control: the unstamped hook still fires"
    );
}

async fn deleg_stamp_site_hook_firing() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        site_hook(&w).await;
    }
}

async fn deleg_stamp_site_hook_firing_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    site_hook(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_elevated_door_site_hook_firing_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_elevated_door_under_process_isolation,
        deleg_stamp_site_switch,
        deleg_stamp_site_hook_firing,
        deleg_stamp_site_hook_firing_under_process_isolation,
    );
}

/// SITE 3, registration firing. The actor's own schedule on a stamped target
/// records the grant. After the grant dies and alice RE-SAVES the target (the
/// stamp is cleared, so the switch no longer refuses), the schedule is STILL
/// skipped, and only the registration-firing check can do that. Control: the
/// re-saved target runs for bob's invocation, and an unrelated schedule by the
/// actor on that target made AFTER the re-save (target no longer stamped) fires.
/// Kills: removing the recorded-grant check at registration firing.
async fn site_registration(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let rf = uniq("rf");
    w.obj(&at, &rf).await;
    let (g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(
        &dt,
        &format!("{rf}:act"),
        "kind=action&runs_as=owner&exec=public",
        COUNT,
    )
    .await;
    w.schedule(&bt, &format!("{rf}:act")).await;
    w.sweep().await;
    assert_eq!(w.num(&at, &rf, "n").await, 1, "live: fires");
    assert_eq!(
        w.bound_via(&at, &format!("{rf}:act")).await.as_deref(),
        Some(bob.as_str()),
        "stamped by the delegated deploy"
    );
    w.kill(&at, &g).await;
    let pol = w
        .req("GET", &format!("/v1/{rf}:act/policy"), Some(&at), None)
        .await;
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{rf}:act/policy"),
            Some(&at),
            Some(pol.json)
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        w.bound_via(&at, &format!("{rf}:act")).await,
        None,
        "re-saved: not stamped"
    );
    is_ok(
        &w.hit(&bt, &format!("{rf}:act")).await,
        "re-saved: the switch no longer refuses",
    );
    assert_eq!(w.num(&at, &rf, "n").await, 2);
    w.sweep().await;
    assert_eq!(
        w.num(&at, &rf, "n").await,
        2,
        "re-saved target, dead grant: the actor's recorded schedule is still skipped"
    );
    // A schedule made now (target unstamped) records nothing and fires.
    w.schedule(&bt, &format!("{rf}:act")).await;
    w.sweep().await;
    assert_eq!(
        w.num(&at, &rf, "n").await,
        3,
        "a schedule made after the re-save fires (only the old one is skipped)"
    );
}

async fn deleg_stamp_site_registration_firing() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        site_registration(&w).await;
    }
}

async fn deleg_stamp_site_registration_firing_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    site_registration(&w).await;
}

/// Stamped FUNCTIONS and composition hops (D6 c). Read-only pauses
/// stamped actions and hooks only: a stamped `runs_as=owner` function keeps
/// running for bob's `GET`, an anonymous `GET` and a composition hop. A DEAD
/// grant pauses it for all three: `403 delegation-bound` for the two requests,
/// and inside the hop the guest sees a policy denial (it catches and returns
/// "denied"). Control: the hop works before any stamp exists.
async fn function_and_hop(w: &W) {
    let (alice, at, bob, bt) = pair();
    // The function runs as its owner, so it reads `pw(alice, alice)` rather than her name.
    let alice_seen = crate::tests::test_support::pw(w.store.as_ref(), &alice, &alice);
    let (f, hop) = (uniq("fn"), uniq("hop"));
    w.must_deploy(
        &at,
        &format!("{f}:who"),
        "kind=function&exec=public&runs_as=owner",
        WHO,
    )
    .await;
    let hop_src = format!(
        r#"function invoke(i){{ try {{ return compose("{f}:who",""); }} catch(e) {{ return "denied"; }} }}"#
    );
    w.must_deploy(
        &at,
        &format!("{hop}:run"),
        &format!("kind=action&exec=owner&calls={f}:who"),
        &hop_src,
    )
    .await;
    let get = |tok: Option<String>| {
        let r = f.clone();
        async move {
            w.req("GET", &format!("/v1/{r}:who"), tok.as_deref(), None)
                .await
        }
    };
    // The function was deployed by alice's own bearer: no stamp. Control.
    assert_eq!(
        get(Some(bt.clone())).await.text,
        alice_seen,
        "control: unstamped, bob's GET"
    );
    assert_eq!(
        w.hit(&at, &format!("{hop}:run")).await.text,
        alice_seen,
        "control: the hop"
    );

    // Now alice's function is replaced under delegation: stamped.
    let (g, dt) = w.grant(&at, &bob, false).await;
    let r = w.src("PUT", &format!("/v1/{f}:who/code"), &dt, WHO).await;
    assert!(
        r.status.is_success(),
        "delegated code replacement: {}",
        r.text
    );
    assert_eq!(
        w.bound_via(&at, &format!("{f}:who")).await.as_deref(),
        Some(bob.as_str()),
        "the replacement stamped the function"
    );

    // Live and read-only: the function runs everywhere.
    for (label, ro) in [("live", false), ("read-only", true)] {
        w.set_ro(&at, &g, ro).await;
        let r = get(Some(bt.clone())).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (StatusCode::OK, alice_seen.as_str()),
            "{label}: bob's GET"
        );
        let r = get(None).await;
        assert_eq!(
            (r.status, r.text.as_str()),
            (StatusCode::OK, alice_seen.as_str()),
            "{label}: anonymous GET of a public function"
        );
        assert_eq!(
            w.hit(&at, &format!("{hop}:run")).await.text,
            alice_seen,
            "{label}: the hop"
        );
    }
    // Revoked: everything refuses.
    w.kill(&at, &g).await;
    bound(&get(Some(bt.clone())).await, "revoked: bob's GET");
    bound(&get(None).await, "revoked: anonymous GET");
    assert_eq!(
        w.hit(&at, &format!("{hop}:run")).await.text,
        "denied",
        "revoked: the hop sees a denial"
    );
}

async fn deleg_stamped_functions_pause_only_on_a_dead_grant() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        function_and_hop(&w).await;
    }
}

async fn deleg_stamped_functions_pause_only_on_a_dead_grant_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    function_and_hop(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_stamp_site_registration_functions_pause_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_stamp_site_registration_firing,
        deleg_stamp_site_registration_firing_under_process_isolation,
        deleg_stamped_functions_pause_only_on_a_dead_grant,
        deleg_stamped_functions_pause_only_on_a_dead_grant_under_process_isolation,
    );
}

// ---- DELEG-ELEVATED-DOOR-POLICY ------------------------------------------------

/// DELEG-ELEVATED-DOOR-POLICY. alice deploys a `runs_as=owner` action with her
/// own bearer whose execute does not admit bob (control: bob is `403 forbidden`,
/// not the delegation code). Under a write grant the delegated token writes ONLY
/// the verb's `policy`, to admit bob (a policy write is a stamping write, and it
/// is no deployment). `meta` shows `boundVia` = bob; bob is `200` while the grant
/// lives and `403 delegation-bound` after `DELETE`; after alice re-saves the
/// policy unchanged bob is `200` and `boundVia` is gone. Also: the same delegated
/// policy write on an ORDINARY verb stamps nothing (bob still runs it after the
/// grant ends).
async fn elevated_door_policy(w: &W) {
    let (_alice, at, bob, bt) = pair();
    let (dp, plain) = (uniq("dp"), uniq("dpp"));
    w.must_deploy(
        &at,
        &format!("{dp}:act"),
        "kind=action&runs_as=owner&exec=owner",
        PLAIN,
    )
    .await;
    w.must_deploy(
        &at,
        &format!("{plain}:act"),
        "kind=action&exec=owner",
        PLAIN,
    )
    .await;
    let r = w.hit(&bt, &format!("{dp}:act")).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "control: bob is not admitted: {}",
        r.text
    );
    assert_ne!(code(&r), "delegation-bound", "control: an ordinary refusal");
    // Control: alice's own policy write stamps nothing.
    assert_eq!(w.bound_via(&at, &format!("{dp}:act")).await, None);

    let (g, dt) = w.grant(&at, &bob, false).await;
    let admit = json!({"execute": ["owner", format!("sub:{bob}")]});
    let r = w
        .req(
            "PUT",
            &format!("/v1/{dp}:act/policy"),
            Some(&dt),
            Some(admit.clone()),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "delegated policy write: {}",
        r.text
    );
    let r = w
        .req(
            "PUT",
            &format!("/v1/{plain}:act/policy"),
            Some(&dt),
            Some(admit),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "delegated policy write, ordinary verb: {}",
        r.text
    );
    assert_eq!(
        w.bound_via(&at, &format!("{dp}:act")).await.as_deref(),
        Some(bob.as_str()),
        "policy write stamps the elevated verb"
    );
    assert_eq!(
        w.bound_via(&at, &format!("{plain}:act")).await,
        None,
        "an ordinary verb is never stamped (item 20)"
    );
    is_ok(&w.hit(&bt, &format!("{dp}:act")).await, "live: bob");
    w.kill(&at, &g).await;
    bound(&w.hit(&bt, &format!("{dp}:act")).await, "revoked: bob");
    is_ok(
        &w.hit(&bt, &format!("{plain}:act")).await,
        "revoked: the ordinary verb is unaffected",
    );
    let pol = w
        .req("GET", &format!("/v1/{dp}:act/policy"), Some(&at), None)
        .await;
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{dp}:act/policy"),
            Some(&at),
            Some(pol.json)
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        w.bound_via(&at, &format!("{dp}:act")).await,
        None,
        "re-save clears"
    );
    is_ok(
        &w.hit(&bt, &format!("{dp}:act")).await,
        "after the re-save: bob",
    );
}

async fn deleg_elevated_door_policy() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        elevated_door_policy(&w).await;
    }
}

async fn deleg_elevated_door_policy_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    elevated_door_policy(&w).await;
}

// ---- DELEG-ROLLBACK-RESTAMP -------------------------------------------------

/// The newest history entry's rollback body (its full hash triple).
async fn head_entry(w: &W, tok: &str, route: &str, idx: usize) -> (Value, Value) {
    let h = w
        .req("GET", &format!("/v1/{route}/history"), Some(tok), None)
        .await;
    assert_eq!(h.status, StatusCode::OK, "history {route}: {}", h.text);
    let e = h.json["history"][idx].clone();
    let mut body = json!({"sha256": e["sha256"]});
    if let Some(s) = e.get("sourceSha256") {
        body["sourceSha256"] = s.clone();
        body["sourceMediaType"] = e["sourceMediaType"].clone();
    }
    (body, h.json)
}

/// DELEG-ROLLBACK-RESTAMP. carol owns nothing: alice owns an ordinary action
/// (exec public) and gives carol `write`. Under carol's write grant to bob the
/// delegated token deploys version 2 (ordinary: not stamped). alice deploys
/// version 3 with `runs_as=owner`. The grant is deleted; alice (not that grant's
/// subject) rolls back to version 2: the rollback succeeds, keeps `runs_as=owner`,
/// `boundVia` = bob, bob's invocation is `403 delegation-bound`. No history or
/// `meta` representation carries a grant id. alice's unchanged policy re-save
/// clears it. The history records `deployedVia` = the actor beside `deployedBy` =
/// the subject (D9). Controls: the same sequence with carol's OWN bearer for
/// version 2 re-stamps nothing.
async fn rollback_restamp(w: &W) {
    let (alice, at, bob, bt) = pair();
    let carol = uniq("carol");
    let ct = token(&carol);
    let (rr, rc) = (uniq("rr"), uniq("rrc"));
    for r in [&rr, &rc] {
        w.must_deploy(
            &at,
            &format!("{r}:act"),
            "kind=action&exec=public",
            &version("one"),
        )
        .await;
        let p = w
            .req(
                "PUT",
                &format!("/v1/{r}:act/policy"),
                Some(&at),
                Some(json!({"write": ["owner", format!("sub:{carol}")]})),
            )
            .await;
        assert_eq!(p.status, StatusCode::NO_CONTENT, "{}", p.text);
    }
    // Control: carol's own (non-delegated) version 2.
    w.must_deploy(&ct, &format!("{rc}:act"), "kind=action", &version("two"))
        .await;
    w.must_deploy(
        &at,
        &format!("{rc}:act"),
        "kind=action&runs_as=owner&exec=public",
        &version("three"),
    )
    .await;
    let (body, _h) = head_entry(w, &at, &format!("{rc}:act"), 0).await;
    let r = w
        .req(
            "POST",
            &format!("/v1/{rc}:act/rollback"),
            Some(&at),
            Some(body),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "control rollback: {}",
        r.text
    );
    assert_eq!(
        w.bound_via(&at, &format!("{rc}:act")).await,
        None,
        "control: no grant behind the entry, no stamp"
    );
    is_ok(&w.hit(&bt, &format!("{rc}:act")).await, "control: bob");

    // The case.
    let (g, dt) = w.grant(&ct, &bob, false).await;
    w.must_deploy(&dt, &format!("{rr}:act"), "kind=action", &version("two"))
        .await;
    assert_eq!(
        w.bound_via(&at, &format!("{rr}:act")).await,
        None,
        "version 2 is an ordinary verb: no stamp"
    );
    w.must_deploy(
        &at,
        &format!("{rr}:act"),
        "kind=action&runs_as=owner&exec=public",
        &version("three"),
    )
    .await;
    assert_eq!(
        w.bound_via(&at, &format!("{rr}:act")).await,
        None,
        "alice's own version 3: no stamp"
    );
    let (body, hist) = head_entry(w, &at, &format!("{rr}:act"), 0).await;
    assert_eq!(
        hist["history"][0]["deployedVia"],
        json!(bob),
        "D9: the entry records the actor: {hist}"
    );
    assert_eq!(
        hist["history"][0]["deployedBy"],
        json!(carol),
        "D9: beside the subject: {hist}"
    );
    assert!(
        hist["history"][1].get("deployedVia").is_none(),
        "alice's own entry has no deployedVia: {hist}"
    );
    w.kill(&ct, &g).await;
    let r = w
        .req(
            "POST",
            &format!("/v1/{rr}:act/rollback"),
            Some(&at),
            Some(body),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "alice's rollback to version 2: {}",
        r.text
    );
    let meta = w.meta(&at, &format!("{rr}:act")).await;
    assert_eq!(
        meta.json["verb"]["runsAs"],
        json!("owner"),
        "rollback keeps runs_as=owner: {}",
        meta.text
    );
    assert_eq!(
        meta.json["verb"]["boundVia"],
        json!(bob),
        "the rollback re-stamped: {}",
        meta.text
    );
    bound(
        &w.hit(&bt, &format!("{rr}:act")).await,
        "bob after the re-stamping rollback",
    );
    for (what, text) in [
        ("meta", meta.text.clone()),
        (
            "history",
            w.req("GET", &format!("/v1/{rr}:act/history"), Some(&at), None)
                .await
                .text,
        ),
    ] {
        assert!(
            !text.contains(&g),
            "{what} must never carry a grant id: {text}"
        );
    }
    let pol = w
        .req("GET", &format!("/v1/{rr}:act/policy"), Some(&at), None)
        .await;
    assert_eq!(
        w.req(
            "PUT",
            &format!("/v1/{rr}:act/policy"),
            Some(&at),
            Some(pol.json)
        )
        .await
        .status,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        w.bound_via(&at, &format!("{rr}:act")).await,
        None,
        "the re-save clears it"
    );
    let r = w.hit(&bt, &format!("{rr}:act")).await;
    is_ok(&r, "bob after the re-save");
    assert_eq!(r.text, "two");
    let _ = alice;
}

async fn deleg_rollback_restamp() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        eprintln!("[{}]", b.name);
        rollback_restamp(&w).await;
    }
}

async fn deleg_rollback_restamp_under_process_isolation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    rollback_restamp(&w).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_elevated_door_policy_restamp_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_elevated_door_policy,
        deleg_elevated_door_policy_under_process_isolation,
        deleg_rollback_restamp,
        deleg_rollback_restamp_under_process_isolation,
    );
}

/// The exception: a rollback made with a non-delegated credential of THE GRANT'S
/// SUBJECT is her "keep this" and re-stamps nothing, even to an entry deployed
/// under that grant. (This one pins the rule: nothing stamps there.)
async fn deleg_rollback_by_the_subject_does_not_restamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let rs = uniq("rs");
        w.must_deploy(
            &at,
            &format!("{rs}:act"),
            "kind=action&exec=public",
            &version("one"),
        )
        .await;
        let (g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&dt, &format!("{rs}:act"), "kind=action", &version("two"))
            .await;
        w.must_deploy(
            &at,
            &format!("{rs}:act"),
            "kind=action&runs_as=owner&exec=public",
            &version("three"),
        )
        .await;
        w.kill(&at, &g).await;
        let (body, _) = head_entry(&w, &at, &format!("{rs}:act"), 0).await;
        let r = w
            .req(
                "POST",
                &format!("/v1/{rs}:act/rollback"),
                Some(&at),
                Some(body),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &format!("{rs}:act")).await,
            None,
            "[{n}] the subject's own rollback is her keep-this"
        );
        is_ok(
            &w.hit(&bt, &format!("{rs}:act")).await,
            &format!("[{n}] bob"),
        );
    }
}

// ---- mutation-check additions ----------------------------------------
// Each pins a branch the mutation pass found no original test could see.

/// The actor's-own-registration rule is the ACTOR's only: a THIRD principal's
/// schedule on a stamped target records no grant, so it fires once alice's
/// re-save clears the stamp, even though the grant is dead. (While stamped and
/// dead the switch refuses every caller, so only the post-re-save firing tells
/// "recorded the grant" from "did not".)
async fn deleg_a_third_principals_registration_on_a_stamped_target_records_no_grant() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ct = token(&carol);
        let tp = uniq("tp");
        w.obj(&at, &tp).await;
        let (g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{tp}:act"),
            "kind=action&runs_as=owner&exec=public",
            COUNT,
        )
        .await;
        w.schedule(&ct, &format!("{tp}:act")).await;
        w.kill(&at, &g).await;
        let pol = w
            .req("GET", &format!("/v1/{tp}:act/policy"), Some(&at), None)
            .await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{tp}:act/policy"),
                Some(&at),
                Some(pol.json)
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        w.sweep().await;
        assert_eq!(
            w.num(&at, &tp, "n").await,
            1,
            "[{n}] carol's schedule never followed bob's grant, so it fires"
        );
    }
}

/// A delegated write that leaves the verb NOT elevated keeps the earlier stamp
/// (a delegated write never clears; it only replaces the stamp when it stamps).
async fn deleg_a_delegated_non_elevating_write_keeps_the_stamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let k = uniq("ke");
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{k}:act"),
            "kind=action&runs_as=owner&exec=public",
            &version("one"),
        )
        .await;
        w.must_deploy(&dt, &format!("{k}:act"), "kind=action", &version("two"))
            .await;
        assert_eq!(
            w.bound_via(&at, &format!("{k}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] the later delegated, non-elevating write did not clear it"
        );
    }
}

/// A non-delegated rollback to an entry deployed under a grant stamps ONLY when
/// the result is elevated or a hook: rolling back to a plain version of a plain
/// verb leaves it unstamped.
async fn deleg_rollback_to_a_non_elevated_version_does_not_restamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let rn = uniq("rn");
        w.must_deploy(
            &at,
            &format!("{rn}:act"),
            "kind=action&exec=public",
            &version("one"),
        )
        .await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&dt, &format!("{rn}:act"), "kind=action", &version("two"))
            .await;
        w.must_deploy(
            &at,
            &format!("{rn}:act"),
            "kind=action&exec=public",
            &version("three"),
        )
        .await;
        let (body, _) = head_entry(&w, &at, &format!("{rn}:act"), 0).await;
        let r = w
            .req(
                "POST",
                &format!("/v1/{rn}:act/rollback"),
                Some(&at),
                Some(body),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &format!("{rn}:act")).await,
            None,
            "[{n}] a plain result is never stamped by a rollback"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_rollback_subject_third_delegated_elevated_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_rollback_by_the_subject_does_not_restamp,
        deleg_a_third_principals_registration_on_a_stamped_target_records_no_grant,
        deleg_a_delegated_non_elevating_write_keeps_the_stamp,
        deleg_rollback_to_a_non_elevated_version_does_not_restamp,
    );
}

/// A delegated write that leaves the code unchanged (an unchanged policy
/// re-save) does not claim the code: `deployedVia` stays absent.
async fn deleg_an_unchanged_delegated_policy_write_does_not_claim_the_code() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let up = uniq("up");
        w.must_deploy(
            &at,
            &format!("{up}:act"),
            "kind=action&exec=public",
            &version("one"),
        )
        .await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let pol = w
            .req("GET", &format!("/v1/{up}:act/policy"), Some(&dt), None)
            .await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{up}:act/policy"),
                Some(&dt),
                Some(pol.json)
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        let h = w
            .req("GET", &format!("/v1/{up}:act/history"), Some(&at), None)
            .await;
        assert!(
            h.json.get("deployedVia").is_none(),
            "[{n}] alice's code is not bob's: {}",
            h.text
        );
    }
}

// ---- review follow-ups -------------------------------------------------

/// alice owns `route`'s object and gives carol `write` on it.
async fn carol_may_write(w: &W, at: &str, route: &str, carol: &str) {
    let p = w
        .req(
            "PUT",
            &format!("/v1/{route}/policy"),
            Some(at),
            Some(json!({"write": ["owner", format!("sub:{carol}")]})),
        )
        .await;
    assert_eq!(p.status, StatusCode::NO_CONTENT, "{}", p.text);
}

/// M-1. The rollback re-stamp stamps only an ELEVATED result. alice owns a plain
/// verb, carol (the grant's subject) has write; bob's delegated version 2 is
/// plain, alice's version 3 is plain, alice (not the subject) rolls back to
/// version 2: still plain, so NO stamp.
async fn deleg_nonsubject_owner_rollback_of_a_plain_verb_does_not_restamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ct = token(&carol);
        let m1 = uniq("m1");
        let route = format!("{m1}:act");
        w.must_deploy(&at, &route, "kind=action&exec=public", &version("one"))
            .await;
        carol_may_write(&w, &at, &route, &carol).await;
        let (_g, dt) = w.grant(&ct, &bob, false).await;
        w.must_deploy(&dt, &route, "kind=action", &version("two"))
            .await;
        w.must_deploy(&at, &route, "kind=action&exec=public", &version("three"))
            .await;
        let (body, _) = head_entry(&w, &at, &route, 0).await;
        let r = w
            .req(
                "POST",
                &format!("/v1/{route}/rollback"),
                Some(&at),
                Some(body),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &route).await,
            None,
            "[{n}] a plain result is never stamped by a rollback"
        );
    }
}

/// M-2. A delegated wasm-bytes `PUT :code` on a `runs_as=owner` verb stamps it.
async fn deleg_stamp_is_set_by_a_wasm_code_replacement() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("wc"), uniq("wcc"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                &version("one"),
            )
            .await;
        }
        let wasm = crate::tests::link_at_deploy_tests::verb_component("(core module)");
        let (g, dt) = w.grant(&at, &bob, false).await;
        let r = w
            .raw(
                "PUT",
                &format!("/v1/{a}:act/code"),
                &dt,
                "application/wasm",
                wasm.clone(),
            )
            .await;
        assert!(
            r.status.is_success(),
            "[{n}] delegated wasm replacement: {}",
            r.text
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}]"
        );
        let r = w
            .raw(
                "PUT",
                &format!("/v1/{c}:act/code"),
                &at,
                "application/wasm",
                wasm,
            )
            .await;
        assert!(r.status.is_success(), "[{n}] control: {}", r.text);
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control: her own replacement stamps nothing"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
    }
}

/// M-3. A delegated `PUT :props` on a hook the OWNER deployed herself stamps it
/// (a hook is elevated by being a hook), so it stops firing once the grant dies.
async fn deleg_a_delegated_props_write_on_an_owner_hook_stamps_it() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let (hk, hm) = (uniq("ph"), uniq("phmark"));
        w.obj(&at, &hm).await;
        let hook = format!("{hk}/%7Bid%7D:onCreate");
        w.must_deploy(&at, &hook, "kind=action", &hook_src(&hm))
            .await;
        let (g, dt) = w.grant(&at, &bob, false).await;
        let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
        let r = w
            .req("PUT", &format!("/v1/{hook}/props"), Some(&dt), Some(props))
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &hook).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] stamped by the delegated props write"
        );
        w.kill(&at, &g).await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{hk}/1"),
                Some(&at),
                Some(json!({"v": "1"}))
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            w.text(&at, &hm, "saw").await,
            "",
            "[{n}] the stamped hook does not fire after the grant is dead"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_an_unchanged_owner_wasm_delegated_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_an_unchanged_delegated_policy_write_does_not_claim_the_code,
        deleg_nonsubject_owner_rollback_of_a_plain_verb_does_not_restamp,
        deleg_stamp_is_set_by_a_wasm_code_replacement,
        deleg_a_delegated_props_write_on_an_owner_hook_stamps_it,
    );
}

/// M-4. A grant that cannot be READ is dead: the switch is refused
/// `403 delegation-bound` and a recorded registration's firing is skipped.
async fn deleg_an_unreadable_grant_fails_closed() {
    use crate::tests::grants_exchange_tests::HookStore;
    use std::sync::atomic::Ordering as O;
    for b in bk() {
        let n = b.name;
        if !have_runner() {
            return;
        }
        let hs = HookStore::new(b.store.clone());
        let store: Arc<dyn Store> = hs.clone();
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        let st =
            crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let w = W::from(finish(st, &store), store, None);
        let (_alice, at, bob, bt) = pair();
        let fc = uniq("fc");
        w.obj(&at, &fc).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{fc}:act"),
            "kind=action&runs_as=owner&exec=public",
            COUNT,
        )
        .await;
        w.schedule(&bt, &format!("{fc}:act")).await;
        w.sweep().await;
        assert_eq!(w.num(&at, &fc, "n").await, 1, "[{n}] live: fires");
        hs.fail.store(true, O::SeqCst);
        bound(
            &w.hit(&bt, &format!("{fc}:act")).await,
            &format!("[{n}] switch"),
        );
        w.sweep().await;
        hs.fail.store(false, O::SeqCst);
        assert_eq!(
            w.num(&at, &fc, "n").await,
            1,
            "[{n}] unreadable grant: the firing was skipped"
        );
        is_ok(
            &w.hit(&bt, &format!("{fc}:act")).await,
            &format!("[{n}] readable again"),
        );
    }
}

/// M-5, rewritten for ADR-0111 (ownership is fixed; ADR-0111 D8 item 2). alice
/// owns a lifecycle hook, carol (the grant's subject) has write, bob's delegated
/// props write stamps it (a hook is elevated by being a hook). The property it
/// guards is unchanged: only a non-delegated write by the owner or the grant's
/// subject clears the stamp, and giving the verb away must not be a way to shed it. Before ADR-0111 alice's policy
/// write naming carol was accepted and cleared the stamp; now it is a `403`
/// (D1), so the give-away is refused with the stamp left in place, and alice's
/// UNCHANGED re-save (the path that still exists) clears it. A delegated write
/// never clears (control, in `deleg_a_delegated_write_never_clears_the_stamp`).
async fn deleg_a_refused_give_away_leaves_the_stamp_until_the_owner_resaves() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ct = token(&carol);
        let g5 = uniq("g5");
        let route = format!("{g5}/%7Bid%7D:onCreate");
        w.must_deploy(&at, &route, "kind=action", &version("one"))
            .await;
        carol_may_write(&w, &at, &route, &carol).await;
        let (_g, dt) = w.grant(&ct, &bob, false).await;
        let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
        let r = w
            .req("PUT", &format!("/v1/{route}/props"), Some(&dt), Some(props))
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &route).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] stamped"
        );
        let mut pol = w
            .req("GET", &format!("/v1/{route}/policy"), Some(&at), None)
            .await
            .json;
        let unchanged = pol.clone();
        pol["owner"] = json!(carol);
        let r = w
            .req("PUT", &format!("/v1/{route}/policy"), Some(&at), Some(pol))
            .await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "[{n}] the give-away is refused (ADR-0111 D1): {}",
            r.text
        );
        assert_eq!(
            w.bound_via(&at, &route).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] the refused give-away left the stamp in place"
        );
        // The unchanged re-save by the (still) owner is the path that clears it.
        let r = w
            .req(
                "PUT",
                &format!("/v1/{route}/policy"),
                Some(&at),
                Some(unchanged),
            )
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&at, &route).await,
            None,
            "[{n}] the owner's own unchanged re-save cleared it"
        );
    }
}

/// ADR-0111 D8 item 5. An operator `admin-reown` of a stamped verb clears
/// `elevatedUnderGrant`: the reown also turns `runs_as` off (and pauses a hook), so
/// the stamp would bind authority the verb no longer lends, and `boundVia` would
/// name the old owner's delegate on the new owner's verb. Kills: `reown` leaving
/// `rec.delegation.stamp` in place.
async fn deleg_an_operator_reown_clears_the_stamp() {
    for b in bk() {
        let n = b.name;
        if !have_runner() {
            return;
        }
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let st =
            crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let op = uniq("op");
        let st = crate::tests::http_tests::with_reown_policy(st, &[&format!("sub:{op}")]);
        let w = W::from(finish(st, &b.store), b.store.clone(), None);
        let (alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ow = uniq("rw");
        let route = format!("{ow}:act");
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&dt, &route, "kind=action&runs_as=owner&exec=public", WHO)
            .await;
        assert_eq!(
            w.bound_via(&at, &route).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] control: the delegated deploy stamped it"
        );
        let r = w
            .req(
                "POST",
                "/admin/reown",
                Some(&token(&op)),
                Some(json!({"from": alice, "to": carol, "path": ow})),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert_eq!(
            w.bound_via(&token(&carol), &route).await,
            None,
            "[{n}] the stamp does not survive the move to a new owner"
        );
    }
}

/// A `W` over `store` whose operator `op` may call `POST /admin/reown`.
fn reown_world(store: &Arc<dyn Store>, op: &str) -> W {
    let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let st = crate::tests::http_tests::with_reown_policy(st, &[&format!("sub:{op}")]);
    W::from(finish(st, store), store.clone(), None)
}

/// ADR-0111 D8 item 4 (restact#288 m3). A hook that `admin-reown` paused is resumed by a
/// DELEGATED owner code act, and that act is itself a stamping write: the hook fires again
/// bound by the grant that resumed it, and pauses again when that grant ends. Kills: a
/// delegated code act that leaves `paused` set; one that resumes the hook without stamping it
/// (the hook would then outlive the grant that resumed it).
async fn deleg_a_delegated_code_act_resumes_a_paused_hook_and_stamps_it() {
    for b in bk() {
        let n = b.name;
        if !have_runner() {
            return;
        }
        let op = uniq("op");
        let w = reown_world(&b.store, &op);
        let (alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ct = token(&carol);
        let (hk, hm) = (uniq("hk"), uniq("hm"));
        let route = format!("{hk}/{{id}}:onCreate");
        w.obj(&ct, &hm).await;
        w.must_deploy(&at, &route, "kind=action", &hook_src(&hm)).await;
        let r = w
            .req(
                "POST",
                "/admin/reown",
                Some(&token(&op)),
                Some(json!({"from": alice, "to": carol, "path": hk, "subtree": true})),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        // Precondition: the reown paused the hook, so a create under it does not fire it.
        let meta = w.meta(&ct, &route).await;
        assert_eq!(meta.json["verb"]["paused"], json!(true), "[{n}] precondition: paused: {}", meta.text);
        let put = |obj: String| {
            let (w, ct) = (&w, ct.clone());
            async move { w.req("PUT", &format!("/v1/{obj}"), Some(&ct), Some(json!({"k": "1"}))).await }
        };
        assert_eq!(put(format!("{hk}/a")).await.status, StatusCode::CREATED, "[{n}]");
        assert_eq!(w.text(&ct, &hm, "saw").await, "", "[{n}] precondition: a paused hook does not fire");

        // The delegated code act: bob, under carol's grant, redeploys the hook's code.
        let (g, dt) = w.grant(&ct, &bob, false).await;
        w.must_deploy(&dt, &route, "kind=action", &hook_src(&hm)).await;
        let meta = w.meta(&ct, &route).await;
        assert!(
            meta.json["verb"].get("paused").is_none(),
            "[{n}] the delegated code act resumed the hook: {}",
            meta.text
        );
        assert_eq!(
            w.bound_via(&ct, &route).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] and stamped it: the resumed hook is bound by the grant that resumed it"
        );
        assert_eq!(put(format!("{hk}/b")).await.status, StatusCode::CREATED, "[{n}]");
        assert_eq!(w.text(&ct, &hm, "saw").await, format!("{hk}/b"), "[{n}] the resumed hook fires");

        // The grant ends: the stamp pauses the hook again.
        w.kill(&ct, &g).await;
        assert_eq!(put(format!("{hk}/c")).await.status, StatusCode::CREATED, "[{n}]");
        assert_eq!(
            w.text(&ct, &hm, "saw").await,
            format!("{hk}/b"),
            "[{n}] once the grant ends the stamped hook does not fire again (last firing still hk/b)"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_an_unreadable_refused_operator_delegated_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_an_unreadable_grant_fails_closed,
        deleg_a_refused_give_away_leaves_the_stamp_until_the_owner_resaves,
        deleg_an_operator_reown_clears_the_stamp,
        deleg_a_delegated_code_act_resumes_a_paused_hook_and_stamps_it,
    );
}

/// ADR-0111 D8 item 5, rollback half (restact#288 m3). After `admin-reown` moves a stamped
/// verb, the new owner's rollback to a history entry that was deployed under the OLD owner's
/// grant must not bring `boundVia` back: the reown turned `runs_as` off, a rollback re-stamps
/// only an elevated result, and a `boundVia` naming `from`'s actor on `to`'s verb is exactly
/// what the reown's clearing exists to prevent. Kills: a rollback re-stamp that ignores the
/// post-reown record (re-applying the old grant to the new owner's verb).
async fn deleg_a_rollback_after_a_reown_does_not_restamp() {
    for b in bk() {
        let n = b.name;
        if !have_runner() {
            return;
        }
        let op = uniq("op");
        let w = reown_world(&b.store, &op);
        let (alice, at, bob, _bt) = pair();
        let carol = uniq("carol");
        let ct = token(&carol);
        let ow = uniq("rw");
        let route = format!("{ow}:act");
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&dt, &route, "kind=action&runs_as=owner&exec=public", &version("delegated"))
            .await;
        assert_eq!(
            w.bound_via(&at, &route).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] control: the delegated deploy stamped it"
        );
        let r = w
            .req(
                "POST",
                "/admin/reown",
                Some(&token(&op)),
                Some(json!({"from": alice, "to": carol, "path": ow})),
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "[{n}] {}", r.text);
        assert_eq!(w.bound_via(&ct, &route).await, None, "[{n}] the reown cleared the stamp");
        // carol supersedes the delegated version (pushing it into the history ring) ...
        w.must_deploy(&ct, &route, "kind=action&exec=public", &version("carols")).await;
        let (body, hist) = head_entry(&w, &ct, &route, 0).await;
        assert_eq!(
            hist["history"][0]["deployedVia"],
            json!(bob),
            "[{n}] precondition: the entry to roll back to was deployed under the old owner's grant: {hist}"
        );
        // ... and rolls back to it.
        let r = w.req("POST", &format!("/v1/{route}/rollback"), Some(&ct), Some(body)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] carol's rollback: {}", r.text);
        assert_eq!(
            w.bound_via(&ct, &route).await,
            None,
            "[{n}] the rollback must not re-stamp the new owner's verb with the old owner's grant"
        );
    }
}

/// B1 (restact#254) - THE CORRECT END STATE (live since ADR-0111 fixed ownership). An
/// owner swap must not launder the D6 c stamp, however the host closes the hole.
/// The test asserts ONLY the end state: after the revoke, the agent-installed
/// action does not run as alice. A refusal (403/409) at any of the transfer
/// steps (a fix that refuses the transfer itself) leaves the stamp in place, so it
/// counts as closed. A #254 fix can therefore un-ignore this as written.
async fn owner_swap_end_state(resave: bool) {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (alice, at, bob, bt) = pair();
        let ow = uniq("ow");
        let route = format!("{ow}:act");
        let (g, dt) = w.grant(&at, &bob, false).await;
        // 1. the agent installs an elevated action under the grant.
        w.must_deploy(&dt, &route, "kind=action&runs_as=owner&exec=public", WHO)
            .await;
        let refused = |r: &Resp| matches!(r.status.as_u16(), 403 | 409);
        let policy_of = |tok: String| {
            let (w, route) = (&w, route.clone());
            async move {
                w.req("GET", &format!("/v1/{route}/policy"), Some(&tok), None)
                    .await
                    .json
            }
        };
        let mut closed = false;
        // 2. a delegated policy write gives the verb to bob (limit 18 allows it).
        let mut pol = policy_of(dt.clone()).await;
        pol["owner"] = json!(bob);
        let r = w
            .req("PUT", &format!("/v1/{route}/policy"), Some(&dt), Some(pol))
            .await;
        if refused(&r) {
            closed = true;
        } else {
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] step 2: {}", r.text);
            // 3. (the five-request variant) bob, now the owner, re-saves the
            //    policy unchanged.
            if resave {
                let pol = policy_of(bt.clone()).await;
                let r = w
                    .req("PUT", &format!("/v1/{route}/policy"), Some(&bt), Some(pol))
                    .await;
                if refused(&r) {
                    closed = true;
                } else {
                    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] step 3: {}", r.text);
                }
            }
            // 4. bob hands it back to alice without her consent (#254).
            if !closed {
                let mut back = policy_of(bt.clone()).await;
                back["owner"] = json!(alice);
                let r = w
                    .req("PUT", &format!("/v1/{route}/policy"), Some(&bt), Some(back))
                    .await;
                if refused(&r) {
                    closed = true;
                } else {
                    assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] step 4: {}", r.text);
                }
            }
        }
        // 5. alice revokes; whatever the transfer did, the code must not run as alice.
        w.kill(&at, &g).await;
        let r = w.hit(&bt, &route).await;
        assert!(
            r.status == StatusCode::FORBIDDEN && code(&r) == "delegation-bound"
                || !r.text.contains(&alice),
            "[{n}] LAUNDERED (transfer refused: {closed}): agent-installed code runs as alice \
             after the grant ended: {} {}",
            r.status,
            r.text
        );
    }
}

/// B1, the five-request sequence: install, give to bob, bob re-saves, bob hands
/// back, revoke.
async fn deleg_an_owner_swap_does_not_launder_the_stamp() {
    owner_swap_end_state(true).await;
}

/// B1, the four-request variant, without bob's re-save. Ownership is fixed
/// (ADR-0111), so the give-away at step 2 is already refused.
async fn deleg_an_owner_swap_without_a_resave_does_not_launder_the_stamp() {
    owner_swap_end_state(false).await;
}

/// D6 a / D9:
/// a lifecycle hook a delegated write triggers runs under the registrant's authority
/// AND carries the actor, so the writes that hook makes publish events with `subject` =
/// the registrant and `actor` = the delegated request's actor. Kills: the actor cleared
/// around `fire_hook` (the thread-local scope; the frame-carried record replaces
/// it). The depth-two chain and the provenance side are in `prov_hooks_and_hook_chains_*`.
async fn deleg_a_hooks_own_writes_carry_the_actor() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (alice, at, bob, _bt) = pair();
        let (p, q, rec) = (uniq("hp"), uniq("hq"), uniq("hrec"));
        w.obj(&at, &q).await;
        w.obj(&at, &rec).await;
        // Hook A (on the delegated PUT's object) writes q; hook B (on q) records
        // the event payload it receives for that write.
        w.must_deploy(
            &at,
            &format!("{p}/{{id}}:onCreate"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{q}","k","1"); return "ok"; }}"#),
        )
        .await;
        w.must_deploy(
            &at,
            &format!("{q}:onChange"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{rec}","ev",i); return "ok"; }}"#),
        )
        .await;
        // The same for a delegated DELETE: hook C (onDelete) writes q2, hook D records.
        let (q2, rec2) = (uniq("hq2"), uniq("hrec2"));
        w.obj(&at, &q2).await;
        w.obj(&at, &rec2).await;
        w.must_deploy(
            &at,
            &format!("{p}/{{id}}:onDelete"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{q2}","k","1"); return "ok"; }}"#),
        )
        .await;
        w.must_deploy(
            &at,
            &format!("{q2}:onChange"),
            "kind=action",
            &format!(r#"function invoke(i){{ obj.setAt("{rec2}","ev",i); return "ok"; }}"#),
        )
        .await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let r = w
            .req("PUT", &format!("/v1/{p}/a"), Some(&dt), Some(json!({"v": "1"})))
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] {}", r.text);
        let r = w
            .req("DELETE", &format!("/v1/{p}/a"), Some(&dt), None)
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", r.text);
        let ev2 = w.text(&at, &rec2, "ev").await;
        assert!(
            ev2.contains(&alice) && ev2.contains("actor") && ev2.contains(&bob),
            "[{n}] an onDelete hook's own write carries the actor (D6 a): {ev2:?}"
        );
        let ev = w.text(&at, &rec, "ev").await;
        assert!(
            ev.contains(&alice),
            "[{n}] the hook's write was published and recorded: {ev:?}"
        );
        assert!(
            ev.contains("actor") && ev.contains(&bob),
            "[{n}] a hook's own write carries the actor (D6 a): {ev}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_a_rollback_owner_swap_hooks_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_a_rollback_after_a_reown_does_not_restamp,
        deleg_an_owner_swap_does_not_launder_the_stamp,
        deleg_an_owner_swap_without_a_resave_does_not_launder_the_stamp,
        deleg_a_hooks_own_writes_carry_the_actor,
    );
}

// ---- one stamp-setting test per write kind ---------------------------------

/// Write kind: a DEPLOYMENT. A delegated deploy that leaves the verb
/// `runs_as=owner` stamps it; one that touches a lifecycle hook stamps it; an
/// ordinary action (neither) is NOT stamped and keeps working for bob after the
/// grant ends. Control: alice's own deploys of the same shapes stamp nothing.
async fn deleg_stamp_is_set_by_a_deployment() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (own, owned, plain, hk, hm) = (
            uniq("own"),
            uniq("dep"),
            uniq("plain"),
            uniq("hk"),
            uniq("hookmark"),
        );
        w.must_deploy(
            &at,
            &format!("{own}:act"),
            "kind=action&runs_as=owner&exec=public",
            PLAIN,
        )
        .await;
        assert_eq!(
            w.bound_via(&at, &format!("{own}:act")).await,
            None,
            "[{n}] control: own deploy, no stamp"
        );
        let (g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{owned}:act"),
            "kind=action&runs_as=owner&exec=public",
            PLAIN,
        )
        .await;
        w.must_deploy(
            &dt,
            &format!("{plain}:act"),
            "kind=action&exec=public",
            PLAIN,
        )
        .await;
        w.must_deploy(
            &dt,
            &format!("{hk}/{{id}}:onCreate"),
            "kind=action",
            &hook_src(&hm),
        )
        .await;
        assert_eq!(
            w.bound_via(&at, &format!("{owned}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] elevated deploy stamped"
        );
        assert_eq!(
            w.bound_via(&at, &format!("{plain}:act")).await,
            None,
            "[{n}] ordinary deploy not stamped"
        );
        // D9: the history names the actor beside the subject, and never a grant id.
        let h = w
            .req("GET", &format!("/v1/{owned}:act/history"), Some(&at), None)
            .await;
        assert_eq!(h.json["deployedVia"], json!(bob), "[{n}] {}", h.text);
        assert_eq!(
            h.json["deployedBy"].as_str().map(str::to_string),
            Some(h.json["owner"].as_str().unwrap_or("").to_string()),
            "[{n}]"
        );
        assert!(
            !h.text.contains(&g),
            "[{n}] history carries no grant id: {}",
            h.text
        );
        w.kill(&at, &g).await;
        bound(
            &w.hit(&bt, &format!("{owned}:act")).await,
            &format!("[{n}] elevated, grant dead"),
        );
        is_ok(
            &w.hit(&bt, &format!("{plain}:act")).await,
            &format!("[{n}] ordinary, grant dead"),
        );
        is_ok(
            &w.hit(&bt, &format!("{own}:act")).await,
            &format!("[{n}] control, grant dead"),
        );
        w.obj(&at, &hm).await;
        // Control: a hook alice deployed herself keeps firing after the grant ends.
        let (ch, cm) = (uniq("ch"), uniq("ctlmark"));
        w.obj(&at, &cm).await;
        w.must_deploy(
            &at,
            &format!("{ch}/{{id}}:onCreate"),
            "kind=action",
            &hook_src(&cm),
        )
        .await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{ch}/1"),
                Some(&at),
                Some(json!({"v": "1"}))
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            w.text(&at, &cm, "saw").await,
            format!("{ch}/1"),
            "[{n}] control: the unstamped hook fires"
        );
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{hk}/1"),
                Some(&at),
                Some(json!({"v": "1"}))
            )
            .await
            .status,
            StatusCode::CREATED
        );
        assert_eq!(
            w.text(&at, &hm, "saw").await,
            "",
            "[{n}] the stamped hook is paused"
        );
    }
}

/// Write kind: a CODE REPLACEMENT (`PUT :verb/code`). A delegated replacement of
/// alice's `runs_as=owner` verb stamps it. Control: alice's own replacement of a
/// sibling does not.
async fn deleg_stamp_is_set_by_a_code_replacement() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("cr"), uniq("crc"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                &version("one"),
            )
            .await;
        }
        assert!(w
            .src("PUT", &format!("/v1/{c}:act/code"), &at, &version("own"))
            .await
            .status
            .is_success());
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control"
        );
        let (g, dt) = w.grant(&at, &bob, false).await;
        let r = w
            .src("PUT", &format!("/v1/{a}:act/code"), &dt, &version("two"))
            .await;
        assert!(
            r.status.is_success(),
            "[{n}] delegated replacement: {}",
            r.text
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}]"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
        is_ok(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control"),
        );
    }
}

/// Write kind: a ROLLBACK. A delegated rollback of a `runs_as=owner` verb stamps
/// it (the rollback is itself a delegated write). Control: alice's own rollback.
async fn deleg_stamp_is_set_by_a_rollback() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("rb"), uniq("rbc"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                &version("one"),
            )
            .await;
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                &version("two"),
            )
            .await;
        }
        let (body, _) = head_entry(&w, &at, &format!("{c}:act"), 0).await;
        assert_eq!(
            w.req(
                "POST",
                &format!("/v1/{c}:act/rollback"),
                Some(&at),
                Some(body)
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control"
        );
        let (g, dt) = w.grant(&at, &bob, false).await;
        let (body, _) = head_entry(&w, &at, &format!("{a}:act"), 0).await;
        let r = w
            .req(
                "POST",
                &format!("/v1/{a}:act/rollback"),
                Some(&dt),
                Some(body),
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::NO_CONTENT,
            "[{n}] delegated rollback: {}",
            r.text
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}]"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
        is_ok(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control"),
        );
    }
}

/// Write kind: a `policy` write (also pinned in DELEG-ELEVATED-DOOR-POLICY, which
/// is the ADR's case). Here the OTHER direction: a delegated policy write that
/// changes nothing still stamps (the stamp follows the write, not the change).
async fn deleg_stamp_is_set_by_an_unchanged_policy_write() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("pw"), uniq("pwc"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                PLAIN,
            )
            .await;
        }
        let same = w
            .req("GET", &format!("/v1/{c}:act/policy"), Some(&at), None)
            .await
            .json;
        assert_eq!(
            w.req("PUT", &format!("/v1/{c}:act/policy"), Some(&at), Some(same))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control"
        );
        let (g, dt) = w.grant(&at, &bob, false).await;
        let same = w
            .req("GET", &format!("/v1/{a}:act/policy"), Some(&at), None)
            .await
            .json;
        assert_eq!(
            w.req("PUT", &format!("/v1/{a}:act/policy"), Some(&dt), Some(same))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}]"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
        is_ok(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control"),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_stamp_is_set_deployment_code_rollback_unchanged_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_stamp_is_set_by_a_deployment,
        deleg_stamp_is_set_by_a_code_replacement,
        deleg_stamp_is_set_by_a_rollback,
        deleg_stamp_is_set_by_an_unchanged_policy_write,
    );
}

/// Write kind: an OTHER verb-property write (`PUT :verb/props`). Stamps an
/// elevated verb; an ordinary verb is not stamped. Control: alice's own.
async fn deleg_stamp_is_set_by_a_property_write() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c, o) = (uniq("pr"), uniq("prc"), uniq("pro"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                PLAIN,
            )
            .await;
        }
        w.must_deploy(&at, &format!("{o}:act"), "kind=action&exec=public", PLAIN)
            .await;
        let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{c}:act/props"),
                Some(&at),
                Some(props.clone())
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control"
        );
        let (g, dt) = w.grant(&at, &bob, false).await;
        for r in [&a, &o] {
            let s = w
                .req(
                    "PUT",
                    &format!("/v1/{r}:act/props"),
                    Some(&dt),
                    Some(props.clone()),
                )
                .await
                .status;
            assert_eq!(
                s,
                StatusCode::NO_CONTENT,
                "[{n}] delegated props write on {r}"
            );
        }
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}]"
        );
        assert_eq!(
            w.bound_via(&at, &format!("{o}:act")).await,
            None,
            "[{n}] ordinary verb: not stamped"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
        is_ok(
            &w.hit(&bt, &format!("{o}:act")).await,
            &format!("[{n}] ordinary"),
        );
        is_ok(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control"),
        );
    }
}

/// The RE-STAMP: a stamp replaces any earlier stamp (D6 c). Two grants from alice
/// to bob; g1 stamps, then a delegated write under g2 replaces it. Ending g1 now
/// pauses nothing; ending g2 pauses. Kills: keeping the first stamp.
async fn deleg_a_later_delegated_write_replaces_the_stamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("rs2"), uniq("rs2c"));
        for r in [&a, &c] {
            w.must_deploy(
                &at,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                PLAIN,
            )
            .await;
        }
        let (g1, d1) = w.grant(&at, &bob, false).await;
        let (g2, d2) = w.grant(&at, &bob, false).await;
        // Control: with no re-stamp, ending the only stamping grant pauses it.
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{c}:act/policy"),
                Some(&d1),
                Some(w.policy(&at, &c).await)
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{a}:act/policy"),
                Some(&d1),
                Some(w.policy(&at, &a).await)
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{a}:act/policy"),
                Some(&d2),
                Some(w.policy(&at, &a).await)
            )
            .await
            .status,
            StatusCode::NO_CONTENT,
            "[{n}]"
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] stamped"
        );
        w.kill(&at, &g1).await;
        is_ok(
            &w.hit(&bt, &format!("{a}:act")).await,
            &format!("[{n}] the stamp is g2's now: g1 ending pauses nothing"),
        );
        bound(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control: stamped by g1 only"),
        );
        w.kill(&at, &g2).await;
        bound(
            &w.hit(&bt, &format!("{a}:act")).await,
            &format!("[{n}] g2 ending pauses it"),
        );
    }
}

/// The stamp is durable store state: rebuild everything from the same store and a
/// dead grant still pauses the verb (and a re-save still clears it). Kills: a
/// stamp held only in the in-memory registry.
async fn deleg_stamp_survives_a_reload() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let a = uniq("rl");
        let (g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{a}:act"),
            "kind=action&runs_as=owner&exec=public",
            PLAIN,
        )
        .await;
        let w2 = w.reload();
        is_ok(
            &w2.hit(&bt, &format!("{a}:act")).await,
            &format!("[{n}] control: reloaded, grant live"),
        );
        assert_eq!(
            w2.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] boundVia survives"
        );
        w2.kill(&at, &g).await;
        bound(
            &w2.hit(&bt, &format!("{a}:act")).await,
            &format!("[{n}] reloaded, grant dead"),
        );
    }
}

// ---- clearing --------------------------------------------------------------

/// Carol (write on alice's elevated verb) is the grant's subject; alice is the
/// verb's owner; dave also has write. The delegated write under carol's grant to
/// bob (a props write: `write` is enough) stamps. Clearing: only a non-delegated
/// stamping write by the SUBJECT (carol) or the OWNER (alice) clears; dave's
/// own props write does not. Each leg is a fresh verb.
async fn deleg_only_the_subject_or_the_owner_clears_the_stamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (carol, dave) = (uniq("carol"), uniq("dave"));
        let (ct, dt_) = (token(&carol), token(&dave));
        let props = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
        let stamp = |name: String| {
            let (at, ct, bt) = (at.clone(), ct.clone(), bt.clone());
            let (carol, dave, bob) = (carol.clone(), dave.clone(), bob.clone());
            let w = &w;
            async move {
                w.must_deploy(
                    &at,
                    &format!("{name}:act"),
                    "kind=action&runs_as=owner&exec=public",
                    PLAIN,
                )
                .await;
                let p = w.req("PUT", &format!("/v1/{name}:act/policy"), Some(&at), Some(json!({"write": ["owner", format!("sub:{carol}"), format!("sub:{dave}")]}))).await;
                assert_eq!(p.status, StatusCode::NO_CONTENT, "{}", p.text);
                let (g, dt) = w.grant(&ct, &bob, false).await;
                let pr = json!({"dataProperties": [{"name": "note", "acl": {"read": ["public"], "write": ["owner"]}}]});
                assert_eq!(
                    w.req("PUT", &format!("/v1/{name}:act/props"), Some(&dt), Some(pr))
                        .await
                        .status,
                    StatusCode::NO_CONTENT
                );
                assert_eq!(
                    w.bound_via(&at, &format!("{name}:act")).await.as_deref(),
                    Some(bob.as_str())
                );
                w.kill(&ct, &g).await;
                bound(
                    &w.hit(&bt, &format!("{name}:act")).await,
                    "stamped, grant dead",
                );
            }
        };
        // A third party's own write clears nothing.
        let t = uniq("third");
        stamp(t.clone()).await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{t}:act/props"),
                Some(&dt_),
                Some(props.clone())
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{t}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] a write by someone who is neither subject nor owner leaves the stamp"
        );
        bound(
            &w.hit(&bt, &format!("{t}:act")).await,
            &format!("[{n}] still paused"),
        );
        // The subject's own stamping write clears it.
        let s = uniq("subj");
        stamp(s.clone()).await;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{s}:act/props"),
                Some(&ct),
                Some(props.clone())
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{s}:act")).await,
            None,
            "[{n}] the subject's own write clears"
        );
        is_ok(
            &w.hit(&bt, &format!("{s}:act")).await,
            &format!("[{n}] subject cleared"),
        );
        // The owner's unchanged policy PUT clears it (owner is not the subject).
        let o = uniq("own");
        stamp(o.clone()).await;
        let same = w
            .req("GET", &format!("/v1/{o}:act/policy"), Some(&at), None)
            .await
            .json;
        assert_eq!(
            w.req("PUT", &format!("/v1/{o}:act/policy"), Some(&at), Some(same))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{o}:act")).await,
            None,
            "[{n}] the owner's re-save clears"
        );
        is_ok(
            &w.hit(&bt, &format!("{o}:act")).await,
            &format!("[{n}] owner cleared"),
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_stamp_property_later_survives_subject_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_stamp_is_set_by_a_property_write,
        deleg_a_later_delegated_write_replaces_the_stamp,
        deleg_stamp_survives_a_reload,
        deleg_only_the_subject_or_the_owner_clears_the_stamp,
    );
}

/// A DELEGATED write never clears: an unchanged policy re-save presented through
/// the very grant that stamped the verb leaves it stamped (and the grant's end
/// still pauses it), even though the principal is the subject and the owner.
/// Control: the same re-save with alice's own bearer clears (first).
async fn deleg_a_delegated_write_never_clears_the_stamp() {
    for b in bk() {
        let n = b.name;
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let (a, c) = (uniq("nc"), uniq("ncc"));
        let (g, dt) = w.grant(&at, &bob, false).await;
        for r in [&a, &c] {
            w.must_deploy(
                &dt,
                &format!("{r}:act"),
                "kind=action&runs_as=owner&exec=public",
                PLAIN,
            )
            .await;
        }
        let same = w
            .req("GET", &format!("/v1/{c}:act/policy"), Some(&at), None)
            .await
            .json;
        assert_eq!(
            w.req("PUT", &format!("/v1/{c}:act/policy"), Some(&at), Some(same))
                .await
                .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{c}:act")).await,
            None,
            "[{n}] control: her own re-save clears"
        );
        let same = w
            .req("GET", &format!("/v1/{a}:act/policy"), Some(&dt), None)
            .await
            .json;
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{a}:act/policy"),
                Some(&dt),
                Some(same.clone())
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.req(
                "PUT",
                &format!("/v1/{a}:act/props"),
                Some(&dt),
                Some(json!({"dataProperties": []}))
            )
            .await
            .status,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            w.bound_via(&at, &format!("{a}:act")).await.as_deref(),
            Some(bob.as_str()),
            "[{n}] delegated writes keep the stamp"
        );
        w.kill(&at, &g).await;
        bound(&w.hit(&bt, &format!("{a}:act")).await, &format!("[{n}]"));
        is_ok(
            &w.hit(&bt, &format!("{c}:act")).await,
            &format!("[{n}] control"),
        );
    }
}

// ---- the process worker's own view of the grant ------------------------------

/// Under `RESTACT_ISOLATION=process` the stamped action's switch happens inside a
/// worker that has its OWN store handle: a grant ended through the parent is dead
/// there on the very next invocation (no cached liveness in the worker). Control:
/// the invocation succeeds in the worker while the grant lives.
async fn deleg_stamp_check_reads_liveness_in_a_worker_per_invocation() {
    let Some(w) = W::process_isolated() else {
        return;
    };
    let (_alice, at, bob, bt) = pair();
    let a = uniq("wk");
    let (g, dt) = w.grant(&at, &bob, false).await;
    w.must_deploy(
        &dt,
        &format!("{a}:act"),
        "kind=action&runs_as=owner&exec=public",
        PLAIN,
    )
    .await;
    for _ in 0..2 {
        is_ok(&w.hit(&bt, &format!("{a}:act")).await, "worker, live");
    }
    w.kill(&at, &g).await;
    bound(
        &w.hit(&bt, &format!("{a}:act")).await,
        "worker, the next invocation after DELETE",
    );
}

// ---- host binary for the process worker (the process_exec.rs pattern) --------

/// `cargo build --bin restactd` once, then locate the binary. Copied from
/// `process_exec::tests::build_and_locate_host_binary` (that helper is private to
/// its module), minus the freshness diagnostic.
pub(crate) fn host_binary() -> Option<PathBuf> {
    static BUILT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()?
                .to_path_buf();
            let mut features: Vec<&str> = Vec::new();
            if cfg!(feature = "postgres") {
                features.push("postgres");
            }
            if cfg!(feature = "openbao") {
                features.push("openbao");
            }
            if cfg!(feature = "otel") {
                features.push("otel");
            }
            let mut cmd = std::process::Command::new(env!("CARGO"));
            // restact#411: cargo test's per-package env would flip ring's fingerprint.
            crate::tests::require_artifact::scrub_nested_cargo_env(&mut cmd);
            cmd.args(["build", "-p", "restactd", "--bin", "restactd"]);
            if !features.is_empty() {
                cmd.arg(format!("--features={}", features.join(",")));
            }
            match cmd.current_dir(&repo).status() {
                Ok(s) if s.success() => {}
                _ => return None,
            }
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(dir) = std::env::current_exe()
                .ok()
                .and_then(|e| e.parent()?.parent().map(PathBuf::from))
            {
                candidates.push(dir.join("restactd"));
            }
            candidates.push(repo.join("target/debug/restactd"));
            candidates.push(repo.join("target/release/restactd"));
            candidates.into_iter().find(|p| p.exists())
        })
        .clone()
}

// =========================================================================
// ADR-0109 D12 multi-node: "A node running off treats every grant as not live,
// even one another node created after that node booted. Mixed settings fail
// closed." One test per D6 b/c site (fix round 1, B1).
// =========================================================================

/// Node A: the SAME store as `on`, delegation switched OFF -- booted off before
/// the grant existed, so the boot revocation never saw it.
fn off_node(store: &Arc<dyn Store>) -> W {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_delegation_enabled(false);
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
    let st = finish(st, store);
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("shared"));
    st.delegation_enabled = false;
    W::from(Arc::new(st), store.clone(), None)
}

/// Site 1: the authority switch into a stamped `runs_as=owner` verb. The
/// stamp's grant is live in the shared store, written by node B.
async fn b1_an_off_node_refuses_the_authority_switch_for_a_peers_live_grant() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, bt) = pair();
        let sw = uniq("sw");
        w.obj(&at, &sw).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{sw}:act"),
            "kind=action&runs_as=owner&exec=public",
            COUNT,
        )
        .await;
        is_ok(&w.hit(&bt, &format!("{sw}:act")).await, "node B (on): live");
        let a = off_node(&w.store);
        bound(
            &a.hit(&bt, &format!("{sw}:act")).await,
            &format!("[{}] node A (off)", b.name),
        );
        // Control: node B is still serving it, so the refusal is the switch.
        is_ok(&w.hit(&bt, &format!("{sw}:act")).await, "node B still live");
    }
}

/// Site 3: a registration firing.
async fn b1_an_off_node_skips_a_peers_live_registration() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let sw = uniq("sw");
        w.obj(&at, &sw).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&at, &format!("{sw}:act"), "kind=action&exec=public", COUNT)
            .await;
        let _sid = w.schedule(&dt, &format!("{sw}:act")).await;
        let a = off_node(&w.store);
        let before = a.num(&at, &sw, "n").await;
        a.sweep().await;
        assert_eq!(
            a.num(&at, &sw, "n").await,
            before,
            "[{}] node A (off) fired a registration a peer's live grant made",
            b.name
        );
        // Control: node B's sweep fires the very same registration.
        w.sweep().await;
        assert!(
            w.num(&at, &sw, "n").await > before,
            "[{}] control: node B (on) must fire it",
            b.name
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleg_a_delegated_check_node_skips_cases() {
    crate::tests::test_support::run_async_cases!(
        deleg_a_delegated_write_never_clears_the_stamp,
        deleg_stamp_check_reads_liveness_in_a_worker_per_invocation,
        b1_an_off_node_refuses_the_authority_switch_for_a_peers_live_grant,
        b1_an_off_node_skips_a_peers_live_registration,
    );
}

/// Site 2: a stamped hook firing.
async fn b1_an_off_node_does_not_fire_a_peers_stamped_hook() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let (hk, hm) = (uniq("hk"), uniq("hm"));
        w.obj(&at, &hk).await;
        w.obj(&at, &hm).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(
            &dt,
            &format!("{hk}:onChange"),
            "kind=action",
            &hook_src(&hm),
        )
        .await;
        assert!(w.bound_via(&at, &format!("{hk}:onChange")).await.is_some());
        let a = off_node(&w.store);
        let r = a
            .req("PUT", &format!("/v1/{hk}"), Some(&at), Some(json!({"seed": "2"})))
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
        assert_eq!(
            a.text(&at, &hm, "saw").await,
            "",
            "[{}] node A (off) fired a stamped hook of a peer's live grant",
            b.name
        );
        // Control: the same write on node B fires it.
        let r = w
            .req("PUT", &format!("/v1/{hk}"), Some(&at), Some(json!({"seed": "3"})))
            .await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text);
        assert!(
            !w.text(&at, &hm, "saw").await.is_empty(),
            "[{}] control: node B (on) must fire the hook",
            b.name
        );
    }
}

// =========================================================================
// M1 (the actor restore guard) and M4 (invoke-level `restact.caller.kind`).
// =========================================================================

/// M1: a FAILED delegated write must not leave its actor on the blocking thread
/// for a later write that never enters `with_request_actor` (an owner's
/// verb-frame write). Alternates a failing delegated write with alice's own
/// action, whose frame write publishes an event; no event may carry an actor.
/// Mutation: `mem::forget(Restore(..))` in `with_request_actor` leaks it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m1_verb_frame_writes_never_inherit_a_failed_delegated_writes_actor() {
    for b in bk() {
        if !have_runner() {
            return;
        }
        let exec = WasmtimeExecutor::new(b.store.clone()).expect("executor");
        let bus = exec.event_bus();
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), Some(SECRET.to_vec()), Default::default());
        let w = W::from(finish(st, &b.store), b.store.clone(), None);
        let (_alice, at, bob, _bt) = pair();
        let cnt = uniq("cnt");
        w.obj(&at, &cnt).await;
        w.must_deploy(&at, &format!("{cnt}:act"), "kind=action", COUNT).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let router = crate::build_router(w.st.clone(), Vec::new());
        for _ in 0..40 {
            let rq = Request::builder()
                .method("PUT")
                .uri(format!("/v1/{}", uniq("bad")))
                .header(header::AUTHORIZATION, format!("Bearer {dt}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::IF_MATCH, "\"nope\"")
                .body(Body::from("{\"k\":\"v\"}"))
                .unwrap();
            let r = router.clone().oneshot(rq).await.unwrap();
            assert_ne!(r.status(), StatusCode::NO_CONTENT);
            let r = w.hit(&at, &format!("{cnt}:act")).await;
            is_ok(&r, "alice's own action");
        }
        let (replay, _rx) = bus.subscribe(&cnt, 0);
        assert!(!replay.is_empty(), "[{}] the frame writes publish events", b.name);
        for e in replay.iter() {
            let p: Value = serde_json::from_str(&e.data).unwrap_or(Value::Null);
            assert!(
                p.get("actor").is_none(),
                "[{}] an alice verb-frame write carried a delegated actor: {p}",
                b.name
            );
        }
    }
}

/// M4: `restact.caller.kind` is `delegated` on the INVOKE span of a delegated
/// request (and, since span and duration metric share one label, on the metric),
/// `user` for the same call on an ordinary bearer. Never an id.
async fn m4_the_invoke_span_of_a_delegated_request_is_labelled_delegated() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let cnt = uniq("cnt");
        w.obj(&at, &cnt).await;
        w.must_deploy(&at, &format!("{cnt}:act"), "kind=action", COUNT).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        let kind_of = |layer: &crate::telemetry::test_capture::CaptureLayer| {
            let v = layer.spans_named(crate::telemetry::facade::SPAN_INVOKE);
            assert_eq!(v.len(), 1, "one invoke span: {:?}", layer.spans());
            v[0].fields.get(crate::telemetry::facade::CALLER_KIND).cloned()
        };
        let (layer, _g1) = crate::tests::spans_tests::install_capture();
        is_ok(&w.hit(&at, &format!("{cnt}:act")).await, "ordinary");
        assert_eq!(kind_of(&layer).as_deref(), Some("user"), "control");
        drop(_g1);
        let (layer, _g2) = crate::tests::spans_tests::install_capture();
        is_ok(&w.hit(&dt, &format!("{cnt}:act")).await, "delegated");
        assert_eq!(kind_of(&layer).as_deref(), Some("delegated"), "[{}] D9", b.name);
    }
}

// =========================================================================
// Fix round 2: N1 (a node that cannot sign pauses), Minor 2 (label pins).
// =========================================================================

/// N1, site 3 in-crate: a node with NO signing secret (switch unset) over a
/// peer's live grant skips the registration firing -- D12 liveness is "the
/// switch is not off AND signing is possible". Site 1 and 2 read the executor's
/// flag, which `serve()` sets from the same computed value; the real-binary pin
/// is `host/tests/adr0109_delegation_nosign.rs`.
async fn n1_a_node_without_a_signing_secret_skips_a_peers_live_registration() {
    for b in bk() {
        let Some(w) = W::new(b.store.clone()) else {
            return;
        };
        let (_alice, at, bob, _bt) = pair();
        let sw = uniq("sw");
        w.obj(&at, &sw).await;
        let (_g, dt) = w.grant(&at, &bob, false).await;
        w.must_deploy(&at, &format!("{sw}:act"), "kind=action&exec=public", COUNT)
            .await;
        let _sid = w.schedule(&dt, &format!("{sw}:act")).await;
        let exec = WasmtimeExecutor::new(w.store.clone()).expect("executor");
        let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
        let c = W::from(finish(st, &w.store), w.store.clone(), None);
        // Counts are read through the signing node: node C cannot verify alice's token.
        let before = w.num(&at, &sw, "n").await;
        c.sweep().await;
        assert_eq!(
            w.num(&at, &sw, "n").await,
            before,
            "[{}] a node that cannot sign fired a peer's delegated registration",
            b.name
        );
        w.sweep().await;
        assert!(w.num(&at, &sw, "n").await > before, "[{}] control: the signing node fires it", b.name);
    }
}

/// Minor 2 / G9: the delegated flag must not outlive its invoke on the blocking
/// thread. 40 cycles of a delegated invoke followed by a schedule firing (a path
/// that never enters the scope): every schedule invoke span says `user`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m4_the_delegated_label_does_not_leak_onto_a_schedule_firing() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let Some(w) = W::new(store) else {
        return;
    };
    let (_alice, at, bob, _bt) = pair();
    let (cnt, sc) = (uniq("cnt"), uniq("sc"));
    w.obj(&at, &cnt).await;
    w.obj(&at, &sc).await;
    w.must_deploy(&at, &format!("{cnt}:act"), "kind=action", COUNT).await;
    w.must_deploy(&at, &format!("{sc}:act"), "kind=action", COUNT).await;
    let _sid = w.schedule(&at, &format!("{sc}:act")).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let (layer, _g1) = crate::tests::spans_tests::install_capture();
    for _ in 0..40 {
        is_ok(&w.hit(&dt, &format!("{cnt}:act")).await, "delegated");
        w.sweep().await;
    }
    let fired: Vec<_> = layer
        .spans_named(crate::telemetry::facade::SPAN_INVOKE)
        .into_iter()
        .filter(|s| s.fields.values().any(|v| v.contains(&sc)))
        .collect();
    assert!(!fired.is_empty(), "the schedule fired: {:?}", layer.spans());
    for s in fired {
        assert_eq!(
            s.fields.get(crate::telemetry::facade::CALLER_KIND).map(String::as_str),
            Some("user"),
            "a schedule firing inherited a delegated label: {:?}",
            s.fields
        );
    }
}

/// Minor 2 / G11: a composition hop of a delegated request is `delegated` too.
// restact#339: spans vanished because tracing-core cached `never` for a callsite first hit on a dispatcher-less thread; `install_capture` now keeps the registry in many-dispatcher mode.
#[tokio::test]
async fn m4_a_composed_hop_of_a_delegated_request_is_labelled_delegated() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let Some(w) = W::new(store) else {
        return;
    };
    let (_alice, at, bob, _bt) = pair();
    let (f, hop) = (uniq("fn"), uniq("hop"));
    w.must_deploy(&at, &format!("{f}:who"), "kind=function&exec=public", WHO).await;
    let hop_src = format!(r#"function invoke(i){{ return compose("{f}:who",""); }}"#);
    w.must_deploy(&at, &format!("{hop}:run"), &format!("kind=action&exec=public&calls={f}:who"), &hop_src)
        .await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    let (layer, _g1) = crate::tests::spans_tests::install_capture();
    is_ok(&w.hit(&dt, &format!("{hop}:run")).await, "delegated hop");
    let spans = layer.spans_named(crate::telemetry::facade::SPAN_INVOKE);
    assert!(spans.len() >= 2, "root + hop: {:?}", layer.spans());
    for s in &spans {
        assert_eq!(
            s.fields.get(crate::telemetry::facade::CALLER_KIND).map(String::as_str),
            Some("delegated"),
            "{:?}",
            s.fields
        );
    }
}

/// Minor 2 / G13: a deploy under delegation records the lifecycle metric with
/// `delegated`; an ordinary deploy records `user`.
async fn m4_a_delegated_deploy_records_the_lifecycle_metric_as_delegated() {
    let store: Arc<dyn Store> = Arc::new(crate::store::MemStore::new());
    let Some(w) = W::new(store) else {
        return;
    };
    let (_alice, at, bob, _bt) = pair();
    let o = uniq("o");
    w.obj(&at, &o).await;
    let (_g, dt) = w.grant(&at, &bob, false).await;
    // Records for this test's unique object, in order.
    let kinds = |verb: &str| -> Vec<&'static str> {
        crate::telemetry::facade::LIFECYCLE_CALLERS
            .lock()
            .unwrap()
            .iter()
            .filter(|(route, _)| route.contains(verb))
            .map(|(_, k)| *k)
            .collect()
    };
    w.must_deploy(&at, &format!("{o}:a"), "kind=action", PLAIN).await;
    assert_eq!(kinds(&format!("{o}:a")), vec!["user"], "control");
    w.must_deploy(&dt, &format!("{o}:b"), "kind=action", PLAIN).await;
    assert_eq!(kinds(&format!("{o}:b")), vec!["delegated"]);
    // The property-op site (a code replace here) carries it too.
    let r = w.src("PUT", &format!("/v1/{o}:b/code"), &dt, PLAIN).await;
    assert!(r.status.is_success(), "{} {}", r.status, r.text);
    assert_eq!(kinds(&format!("{o}:b")), vec!["delegated", "delegated"], "property-op lifecycle site");
}

#[tokio::test(flavor = "multi_thread")]
async fn b1_an_node_invoke_without_delegated_cases() {
    crate::tests::test_support::run_async_cases!(
        b1_an_off_node_does_not_fire_a_peers_stamped_hook,
        m4_the_invoke_span_of_a_delegated_request_is_labelled_delegated,
        n1_a_node_without_a_signing_secret_skips_a_peers_live_registration,
        m4_a_delegated_deploy_records_the_lifecycle_metric_as_delegated,
    );
}

// ADR-0109 D6 a / D9 frames / D10 provenance tests (child module).
#[path = "delegation_provenance_tests.rs"]
mod prov;

// ADR-0109 D11 `identity.actor()` tests (child module).
#[path = "delegation_actor_tests.rs"]
mod act;

// ADR-0173 pairwise caller identity (child module).
#[path = "identity_pairwise_tests.rs"]
mod idpw;

// ADR-0173 D10: no guest-visible engine detail names the caller (child module).
#[path = "refusal_detail_tests.rs"]
mod rdt;

// restact#266: a guest-returned `delegation-bound` needs a host-recorded refusal.
#[path = "delegation_bound_gate_tests.rs"]
mod d266;

// ADR-0188: the MCP facet admits a delegated token (child module).
#[path = "delegation_mcp_tests.rs"]
mod mcpd;

// restactd#2137: lent authority runs only code its owner wrote (child module).
#[path = "lent_authority_tests.rs"]
mod lent;

// restactd#737: a route that resolves to no verb answers `verb-not-deployed`; a verb that ran never passes it up.
#[path = "verb_not_deployed_tests.rs"]
mod vnd;
