//! Requests made while a reset runs are refused or wait.
//!
//! The reset is paused inside the store wipe through [`FaultStore`], or a reader is held between two store reads
//! while the reset runs. Refused means `503 unavailable`, with `Retry-After` over HTTP and the reset's detail.
//! Tests named `new_*` send their requests during the pause; the others concern work already running or what
//! follows a reset. Mem, Fs, process isolation and, with `RESTACT_DATABASE_URL`, PostgreSQL.
//!
//! One filter selects the file: `cargo test -p restactd --lib reset_readiness_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{token, uniq, SECRET};
use crate::wasm_exec::{StoreRole, WasmtimeExecutor, LIST_FAULT_DETAIL};

const WC_REL: &str = "../examples/word-count/target/wasm32-wasip1/release/word_count.wasm";
/// The bound on everything that must finish.
pub(super) const ENDS: Duration = Duration::from_secs(60);
const RESET_DETAIL: &str = "the host is being reset; retry";

pub(super) fn word_count() -> Option<Vec<u8>> {
    let b = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(WC_REL)).ok();
    if b.is_none() {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "word_count.wasm");
    }
    b
}

pub(super) struct Req {
    method: &'static str,
    uri: String,
    who: Option<String>,
    headers: Vec<(&'static str, &'static str)>,
    pub(super) body: Vec<u8>,
}

pub(super) fn req(method: &'static str, uri: impl Into<String>, who: &str) -> Req {
    Req { method, uri: uri.into(), who: Some(who.to_string()), headers: Vec::new(), body: Vec::new() }
}

impl Req {
    pub(super) fn body(mut self, content_type: &'static str, body: impl Into<Vec<u8>>) -> Req {
        self.headers.push(("content-type", content_type));
        self.body = body.into();
        self
    }

    pub(super) fn header(mut self, name: &'static str, value: &'static str) -> Req {
        self.headers.push((name, value));
        self
    }
}

async fn respond(st: Arc<AppState>, mut r: Req) -> Response<Body> {
    let body = Body::from(std::mem::take(&mut r.body));
    respond_with(st, r, body).await
}

/// [`respond`] with `body` in place of the request's own bytes.
pub(super) async fn respond_with(st: Arc<AppState>, r: Req, body: Body) -> Response<Body> {
    let mut b = Request::builder().method(r.method).uri(r.uri).header(header::HOST, "localhost");
    if let Some(t) = r.who {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    for (name, value) in r.headers {
        b = b.header(name, value);
    }
    crate::grants::test_router(&st).oneshot(b.body(body).expect("request")).await.expect("response")
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) retry_after: bool,
    pub(super) text: String,
}

async fn send(st: Arc<AppState>, r: Req) -> Answer {
    answer(respond(st, r).await).await
}

pub(super) async fn answer(resp: Response<Body>) -> Answer {
    let status = resp.status();
    let retry_after = resp.headers().contains_key(header::RETRY_AFTER);
    let stream = resp.headers().get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes() == b"text/event-stream");
    // An open stream's body does not end, so only its head is taken.
    let text = if stream {
        String::new()
    } else {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        String::from_utf8_lossy(&bytes).to_string()
    };
    Answer { status, retry_after, text }
}

pub(super) async fn now(st: &Arc<AppState>, r: Req) -> Answer {
    tokio::time::timeout(ENDS, send(st.clone(), r)).await.expect("the request ends")
}

impl Answer {
    pub(super) fn refused(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE && self.retry_after && self.text.contains("unavailable")
    }

    fn refused_for_reset(&self) -> bool {
        self.refused() && self.text.contains(RESET_DETAIL)
    }
}

/// The subjects and the object root of one test; two PostgreSQL nodes share them.
#[derive(Clone)]
pub(super) struct Ids {
    pub(super) owner: String,
    pub(super) other: String,
    ops: String,
    pub(super) root: String,
}

impl Ids {
    pub(super) fn new() -> Ids {
        let tag: String = uniq("rr").chars().filter(char::is_ascii_alphanumeric).collect();
        Ids { owner: uniq("alice"), other: uniq("bob"), ops: uniq("ops"), root: tag.to_lowercase() }
    }
}

/// What a host is built over.
pub(super) struct Spec {
    pub(super) name: &'static str,
    pub(super) store: Arc<dyn Store>,
    /// `Some` runs the process-isolation executor over this data directory.
    pub(super) isolated: Option<std::path::PathBuf>,
    /// Policy inheritance, through the test seam rather than the process environment.
    pub(super) inherit: bool,
    /// Keep the event log on the host's store, as `RESTACT_DURABLE_EVENTS` does.
    pub(super) durable: bool,
}

/// The shared parts of one PostgreSQL node; a local store makes its own.
pub(super) struct Shared {
    coordinator: Arc<dyn crate::coordinator::Coordinator>,
    quotas: Arc<crate::quota::Quotas>,
    shared: Option<Arc<dyn crate::shared_state::SharedState>>,
}

/// One authenticated host.
pub(super) struct World {
    pub(super) name: &'static str,
    pub(super) st: Arc<AppState>,
    pub(super) fault: Arc<FaultStore>,
    pub(super) ids: Ids,
    pub(super) owner: String,
    pub(super) other: String,
    ops: String,
    pub(super) root: String,
    pub(super) wc: Vec<u8>,
    _dir: Option<tempfile::TempDir>,
    _snapshots: tempfile::TempDir,
}

impl World {
    /// A seeded host over `mem`, `fs` or `proc` (Fs under process isolation).
    pub(super) async fn new(name: &'static str, wc: &[u8]) -> World {
        Self::local(name, wc, false).await
    }

    async fn local(name: &'static str, wc: &[u8], inherit: bool) -> World {
        let dir = (name != "mem").then(|| tempfile::tempdir().expect("tempdir"));
        let store: Arc<dyn Store> = match &dir {
            Some(d) => Arc::new(FsStore::open(crate::store::fs_store_root(d.path())).expect("open FsStore")),
            None => Arc::new(MemStore::new()),
        };
        let isolated = (name == "proc").then(|| dir.as_ref().expect("a directory").path().to_path_buf());
        if isolated.is_some() {
            store.page_token_key(&[7u8; 32]).expect("page token key");
        }
        let mut w = Self::host(Spec { name, store, isolated, inherit, durable: false }, None, Ids::new(), wc);
        w._dir = dir;
        w.seed().await;
        w
    }

    /// A host with nothing seeded through it.
    pub(super) fn host(spec: Spec, shared: Option<Shared>, ids: Ids, wc: &[u8]) -> World {
        let fault = FaultStore::new(spec.store);
        let store: Arc<dyn Store> = fault.clone();
        let shared = shared.unwrap_or_else(|| Shared {
            coordinator: Arc::new(crate::coordinator::InProcessCoordinator::new(store.clone()).expect("coordinator")),
            quotas: Arc::new(crate::quota::Quotas::from_env()),
            shared: None,
        });
        let mut exec = WasmtimeExecutor::with_backends(
            store.clone(),
            shared.coordinator.clone(),
            shared.quotas,
            StoreRole::Server,
        )
        .expect("executor");
        exec.set_policy_inheritance(spec.inherit);
        if spec.durable {
            exec.set_event_bus(Arc::new(crate::events::EventBus::with_store(store.clone())));
        }
        let bus = exec.event_bus();
        let isolated = spec.isolated.is_some();
        let exec: Arc<dyn Executor> = match spec.isolated {
            Some(dir) => {
                let dir = dir.to_str().expect("utf-8 path").to_string();
                let mut pe = ProcessExecutor::new(exec, Some(dir)).expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
                Arc::new(pe)
            }
            None => Arc::new(exec),
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        // A shared store claims a delivery against its own registration row.
        st.regs = Arc::new(crate::registrations::RegState::new(store.clone(), true, 10, 32, 32, 0));
        st.store = store;
        st.coordinator = shared.coordinator;
        if let Some(s) = shared.shared {
            st.shared = s;
        }
        st.event_bus = bus;
        st.mcp_enabled = true;
        st.process_isolation = isolated;
        st.policy_inheritance = spec.inherit;
        let ops = [format!("sub:{}", ids.ops)];
        st.reset_policy = Some(crate::policy::parse_subjects(&ops));
        st.reown_policy = Some(crate::policy::parse_subjects(&ops));
        st.checkpoint_policy = Some(crate::policy::parse_subjects(&ops));
        let snapshots = tempfile::tempdir().expect("tempdir");
        st.checkpoint_dir = snapshots.path().to_path_buf();
        World {
            name: spec.name,
            st: Arc::new(st),
            fault,
            owner: token(&ids.owner),
            other: token(&ids.other),
            ops: token(&ids.ops),
            root: ids.root.clone(),
            ids,
            wc: wc.to_vec(),
            _dir: None,
            _snapshots: snapshots,
        }
    }

    pub(super) async fn seed(&self) {
        let r = now(&self.st, self.deploy(&self.root)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] deploy: {}", self.name, r.text);
        let r = now(&self.st, self.declare()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] declare: {}", self.name, r.text);
        let r = now(&self.st, self.put_object(&self.owner)).await;
        assert!(r.status.is_success(), "[{}] seed the object: {} {}", self.name, r.status, r.text);
        let r = now(&self.st, req("GET", self.object(), &self.other)).await;
        assert!(r.status == StatusCode::OK && r.text.contains("open"), "control read: {} {}", r.status, r.text);
        for uri in [self.masked(), self.filtered()] {
            let r = now(&self.st, req("GET", uri, &self.other)).await;
            assert!(r.text.contains(&self.path()), "[{}] control: the object is listed: {}", self.name, r.text);
        }
    }

    pub(super) fn path(&self) -> String {
        format!("{}/1", self.root)
    }

    fn blob_path(&self) -> String {
        format!("{}/blob", self.root)
    }

    pub(super) fn object(&self) -> String {
        format!("/act/{}", self.path())
    }

    fn masked(&self) -> String {
        format!("/act?prefix={}/&readMask=detail,note", self.root)
    }

    fn filtered(&self) -> String {
        format!("/act?prefix={}/&filter=note%3Dopen", self.root)
    }

    fn props(&self) -> String {
        format!("/act/{}/{{id}}:open/props", self.root)
    }

    fn deploy(&self, root: &str) -> Req {
        let uri = format!("/act/modules?verb={root}/{{id}}:open&kind=action&exec=public&wall_ms=30000");
        req("POST", uri, &self.owner).body("application/wasm", self.wc.clone())
    }

    fn declare(&self) -> Req {
        let props = r#"{"dataProperties":[{"name":"detail"}]}"#;
        req("PUT", self.props(), &self.owner).body("application/json", props)
    }

    fn put_object(&self, who: &str) -> Req {
        let body = json!({
            "detail": "d",
            "note": "open",
            "$policy": {"read": ["public"], "write": ["public"], "delete": ["owner"]},
        });
        req("PUT", self.object(), who).body("application/json", body.to_string())
    }

    fn mcp(&self, tool: &str, arguments: Value) -> Req {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}});
        req("POST", "/mcp", &self.other)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-11-25")
            .body("application/json", call.to_string())
    }

    pub(super) fn reset(&self) -> JoinHandle<Answer> {
        tokio::spawn(send(self.st.clone(), req("POST", "/admin/reset", &self.ops)))
    }

    /// Start a reset and hold it inside the store wipe.
    pub(super) async fn pause_reset(&self) -> Paused {
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        self.fault.before_next_wipe(Box::new(move || {
            let _ = reached_tx.send(());
            // Only the test ends the hold (a failing one drops the sender), so whatever answers before that
            // answered during the reset.
            let _ = held.recv();
        }));
        let reset = self.reset();
        tokio::time::timeout(ENDS, reached_rx).await.expect("the reset reaches the wipe").expect("the wipe hook ran");
        Paused { release, reset }
    }
}

pub(super) struct Paused {
    pub(super) release: std::sync::mpsc::Sender<()>,
    pub(super) reset: JoinHandle<Answer>,
}

impl Paused {
    async fn finish(self) {
        self.release.send(()).expect("the wipe is still held");
        let r = tokio::time::timeout(ENDS, self.reset).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::OK, "reset: {}", r.text);
    }
}

/// A request made during a pause: answered then, or still waiting.
struct Made {
    what: &'static str,
    early: Option<Answer>,
    waiting: Option<JoinHandle<Answer>>,
}

/// What `h` answered while the reset was still held, `None` if it waits for the reset. The hold ends only after
/// this returns, so a slow machine cannot turn one into the other below the [`ENDS`] bound.
async fn while_held<T>(h: &mut JoinHandle<T>) -> Option<T> {
    tokio::time::timeout(ENDS, h).await.ok().map(|a| a.expect("request task"))
}

async fn during(w: &World, what: &'static str, r: Req) -> Made {
    let mut h = tokio::spawn(send(w.st.clone(), r));
    let first = while_held(&mut h).await;
    let waiting = first.is_none().then_some(h);
    Made { what, early: first, waiting }
}

/// The MCP form of a refusal: the HTTP answer, or a tool error naming `unavailable`, with the reset's detail.
fn mcp_refused(a: &Answer) -> bool {
    let tool_error = serde_json::from_str::<Value>(&a.text).is_ok_and(|v| v["result"]["isError"] == true);
    let refused_tool =
        a.status == StatusCode::OK && tool_error && a.text.contains("unavailable") && a.text.contains(RESET_DETAIL);
    a.refused_for_reset() || refused_tool
}

/// Every request made during the pause must be refused at once; problems are collected so one run names them all.
async fn judge(w: &World, made: Vec<Made>, ok: fn(&Made, &Answer) -> bool, problems: &mut Vec<String>) {
    for mut m in made {
        match &m.early {
            None => problems.push(format!("[{}] {}: waited instead of being refused", w.name, m.what)),
            Some(a) if !ok(&m, a) => problems.push(format!(
                "[{}] {}: answered {} during the reset (Retry-After: {})",
                w.name, m.what, a.status, a.retry_after
            )),
            Some(_) => {}
        }
        if let Some(h) = m.waiting.take() {
            tokio::time::timeout(ENDS, h).await.expect("a waiting request ends").expect("task");
        }
    }
}

fn http_refused(m: &Made, a: &Answer) -> bool {
    // A HEAD answer has no body to carry the code or the detail.
    if m.what == "HEAD object" {
        a.status == StatusCode::SERVICE_UNAVAILABLE && a.retry_after
    } else {
        a.refused_for_reset()
    }
}

fn none(problems: Vec<String>) {
    assert!(problems.is_empty(), "requests during a reset:\n{}", problems.join("\n"));
}

/// Hold the next reader of `path` right after its store read. Dropping the sender releases it.
fn hold_after_read(w: &World, path: &str) -> (tokio::sync::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    w.fault.after_next_get_attrs(
        path,
        Box::new(move || {
            let _ = reached_tx.send(());
            let _ = held.recv_timeout(ENDS);
        }),
    );
    (reached_rx, release)
}

/// Run a whole reset while a request is held after its read of `path`; the request's answer once released.
async fn held_across_reset(w: &World, path: &str, r: Req) -> Answer {
    let (reached, release) = hold_after_read(w, path);
    let held = tokio::spawn(send(w.st.clone(), r));
    tokio::time::timeout(ENDS, reached).await.expect("the request reads the row").expect("read hook ran");

    // The reset may finish now, or wait for the reader.
    let mut reset = w.reset();
    let early = tokio::time::timeout(Duration::from_secs(20), &mut reset).await.ok();
    release.send(()).expect("the request is still held");
    let a = tokio::time::timeout(ENDS, held).await.expect("the request ends").expect("request task");
    let r = match early {
        Some(r) => r,
        None => tokio::time::timeout(ENDS, reset).await.expect("the reset ends"),
    }
    .expect("reset task");
    assert_eq!(r.status, StatusCode::OK, "[{}] reset: {}", w.name, r.text);
    a
}

fn expect_refused(w: &World, what: &str, a: &Answer, problems: &mut Vec<String>) {
    if !a.refused() {
        problems.push(format!("[{}] {what}: {} (Retry-After: {}), not refused", w.name, a.status, a.retry_after));
    }
}

/// A read that was already running when the reset began.
fn expect_refused_for_reset(w: &World, what: &str, a: &Answer, problems: &mut Vec<String>) {
    if !a.refused_for_reset() {
        problems.push(format!("[{}] {what}: {} (Retry-After: {}): {}", w.name, a.status, a.retry_after, a.text));
    }
}

async fn new_listings(w: &World, problems: &mut Vec<String>) {
    let paused = w.pause_reset().await;
    let made = vec![
        during(w, "listing with readMask", req("GET", w.masked(), &w.other)).await,
        during(w, "listing with filter", req("GET", w.filtered(), &w.other)).await,
    ];
    paused.finish().await;
    judge(w, made, http_refused, problems).await;
}

async fn running_listing(w: &World, problems: &mut Vec<String>) {
    let a = held_across_reset(w, &w.path(), req("GET", w.masked(), &w.other)).await;
    expect_refused_for_reset(w, "running listing", &a, problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_listings_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        new_listings(&w, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_listings_are_refused_under_process_isolation() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    let w = World::new("proc", &wc).await;
    new_listings(&w, &mut problems).await;
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_listing_already_running_is_refused_under_process_isolation() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    let w = World::new("proc", &wc).await;
    running_listing(&w, &mut problems).await;
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_mcp_reads_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let list = json!({"prefix": format!("{}/", w.root)});
        let get = json!({"path": w.path()});
        let r = now(&w.st, w.mcp("list_objects", list.clone())).await;
        assert!(r.status == StatusCode::OK && r.text.contains(&w.path()), "control list_objects: {}", r.text);
        let r = now(&w.st, w.mcp("get_object", get.clone())).await;
        assert!(r.status == StatusCode::OK && r.text.contains("open"), "control get_object: {}", r.text);
        let paused = w.pause_reset().await;
        let made = vec![
            during(&w, "mcp list_objects", w.mcp("list_objects", list)).await,
            during(&w, "mcp get_object", w.mcp("get_object", get)).await,
        ];
        paused.finish().await;
        judge(&w, made, |_, a| mcp_refused(a), &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_object_requests_and_deploys_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let paused = w.pause_reset().await;
        let put = req("PUT", w.object(), &w.other).body("application/json", r#"{"note":"x"}"#);
        let made = vec![
            during(&w, "GET object", req("GET", w.object(), &w.other)).await,
            during(&w, "HEAD object", req("HEAD", w.object(), &w.other)).await,
            during(&w, "PUT object", put).await,
            during(&w, "DELETE object", req("DELETE", w.object(), &w.owner)).await,
            during(&w, "deploy", w.deploy(&format!("{}b", w.root))).await,
        ];
        paused.finish().await;
        judge(&w, made, http_refused, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_meta_requests_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let meta = format!("{}?meta=access", w.object());
        let a = now(&w.st, req("GET", meta.clone(), &w.other)).await;
        assert_eq!(a.status, StatusCode::OK, "[{name}] control: {}", a.text);
        let paused = w.pause_reset().await;
        let made = vec![during(&w, "GET ?meta", req("GET", meta, &w.other)).await];
        paused.finish().await;
        judge(&w, made, http_refused, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_property_and_verb_requests_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let call = format!("{}:open", w.object());
        let calling = req("POST", call.clone(), &w.other).body("text/plain", "a b");
        for r in [req("GET", w.props(), &w.owner), calling] {
            let a = now(&w.st, r).await;
            assert_eq!(a.status, StatusCode::OK, "[{name}] control: {}", a.text);
        }
        let paused = w.pause_reset().await;
        let made = vec![
            during(&w, "GET :verb/props", req("GET", w.props(), &w.owner)).await,
            during(&w, "PUT :verb/props", w.declare()).await,
            // A webhook delivery is admitted as this call is, by resolving the deployment.
            during(&w, "POST verb", req("POST", call, &w.other).body("text/plain", "a b")).await,
        ];
        paused.finish().await;
        judge(&w, made, http_refused, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn probes_and_discovery_keep_answering() {
    let Some(wc) = word_count() else { return };
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let paused = w.pause_reset().await;
        for uri in ["/healthz", "/readyz", "/.well-known/restact", "/openapi.json"] {
            let a = now(&w.st, req("GET", uri, &w.other)).await;
            assert_eq!(a.status, StatusCode::OK, "[{name}] {uri} during a reset: {}", a.text);
        }
        paused.finish().await;
    }
}

fn subscribe(w: &World) -> Req {
    req("GET", w.object(), &w.other).header("accept", "text/event-stream")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_subscribes_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let open = tokio::time::timeout(ENDS, respond(w.st.clone(), subscribe(&w))).await.expect("subscribe");
        assert_eq!(open.status(), StatusCode::OK, "[{name}] control subscribe");
        drop(open);

        let paused = w.pause_reset().await;
        // Only the head and, for a refusal, the body: an open stream's body does not end.
        let mut h = tokio::spawn(respond(w.st.clone(), subscribe(&w)));
        match while_held(&mut h).await {
            Some(r) => {
                let status = r.status();
                let retry_after = r.headers().contains_key(header::RETRY_AFTER);
                let text = if status == StatusCode::OK {
                    String::new()
                } else {
                    let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.expect("body");
                    String::from_utf8_lossy(&bytes).to_string()
                };
                let a = Answer { status, retry_after, text };
                if !a.refused_for_reset() {
                    problems.push(format!("[{name}] subscribe: answered {status} during the reset"));
                }
                paused.finish().await;
            }
            None => {
                problems.push(format!("[{name}] subscribe: waited instead of being refused"));
                paused.finish().await;
                tokio::time::timeout(ENDS, h).await.expect("a waiting subscribe ends").expect("task");
            }
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_custom_http_route_requests_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let mut builder = crate::HostBuilder::new().register_route(
            "GET",
            "/probe/ok",
            Arc::new(|_rc: crate::RouteContext| Ok(crate::RouteResponse::json(b"{}".to_vec()))),
        );
        let app = crate::build_router(w.st.clone(), builder.take_routes());
        let get = || Request::builder().uri("/probe/ok").header(header::HOST, "localhost").body(Body::empty());
        let open = app.clone().oneshot(get().expect("request")).await.expect("response");
        assert_eq!(open.status(), StatusCode::OK, "[{name}] control");

        let paused = w.pause_reset().await;
        let request = app.oneshot(get().expect("request"));
        let mut h = tokio::spawn(request);
        let r = while_held(&mut h).await.expect("answered during the reset").expect("response");
        let status = r.status();
        let retry_after = r.headers().contains_key(header::RETRY_AFTER);
        let bytes = axum::body::to_bytes(r.into_body(), usize::MAX).await.expect("body");
        let a = Answer { status, retry_after, text: String::from_utf8_lossy(&bytes).to_string() };
        if !a.refused_for_reset() {
            problems.push(format!("[{name}] custom route: answered {status} during the reset"));
        }
        paused.finish().await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_checkpoint_and_reown_requests_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let reown = |dry_run: bool| {
            let body = json!({"from": w.ids.owner, "to": w.ids.other, "path": w.path(), "dryRun": dry_run});
            req("POST", "/admin/reown", &w.ops).body("application/json", body.to_string())
        };
        let a = now(&w.st, reown(true)).await;
        assert_eq!(a.status, StatusCode::OK, "[{name}] control reown: {}", a.text);

        let paused = w.pause_reset().await;
        let made = vec![
            during(&w, "checkpoint", req("POST", "/admin/checkpoint", &w.ops)).await,
            during(&w, "reown", reown(false)).await,
        ];
        let second = now(&w.st, req("POST", "/admin/reset", &w.ops)).await;
        assert_eq!(second.status, StatusCode::CONFLICT, "[{name}] a second reset: {}", second.text);
        paused.finish().await;
        judge(&w, made, http_refused, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_listing_already_running_when_the_reset_starts() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        running_listing(&w, &mut problems).await;
    }
    none(problems);
}

// ---- policy inheritance: a reader held between a row and its ancestor's row ----------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn inherited_policy_reads_already_running_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        for what in ["running listing", "running ?meta=access", "running subscribe"] {
            let w = World::local(name, &wc, true).await;
            let parent =
                json!({"$policy": {"read": ["public"], "write": ["public"], "delete": ["owner"], "inherit": true}});
            let kid = format!("{}/kid", w.root);
            for (uri, body) in [(format!("/act/{}", w.root), parent), (format!("/act/{kid}"), json!({"note": "open"}))]
            {
                let r = now(&w.st, req("PUT", uri, &w.owner).body("application/json", body.to_string())).await;
                assert!(r.status.is_success(), "[{name}] seed: {} {}", r.status, r.text);
            }
            let request = || match what {
                "running listing" => req("GET", w.masked(), &w.other),
                "running ?meta=access" => req("GET", format!("/act/{kid}?meta=access"), &w.other),
                _ => req("GET", format!("/act/{kid}"), &w.other).header("accept", "text/event-stream"),
            };
            let r = now(&w.st, request()).await;
            assert_eq!(r.status, StatusCode::OK, "[{name}] control {what}: {}", r.text);
            let a = held_across_reset(&w, &kid, request()).await;
            expect_refused_for_reset(&w, what, &a, &mut problems);
        }
    }
    none(problems);
}

// ---- reads an embedder makes through RouteExecutor --------------------------------------------------------

/// One `RouteExecutor` read; `Err` holds the error code and message.
type CustomRead = fn(&crate::RouteExecutor, &str, &Principal) -> Result<(), String>;

/// The reads, each with the last segment of the row it is held on and whether it may wait.
const CUSTOM_READS: [(&str, &str, bool, CustomRead); 3] = [
    ("object_get", "1", true, |re, root, p| match re.object_get(&format!("{root}/1"), p) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{}: {}", e.code, e.message)),
    }),
    ("object_get_blob", "blob", true, |re, root, p| match re.object_get_blob(&format!("{root}/blob"), p) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("{}: {}", e.code, e.message)),
    }),
    ("query_objects", "1", false, |re, root, p| {
        query_outcome(re.query_objects(&format!("{root}/"), None, false, None, 10, None, p))
    }),
];

/// A query's refusal as the other reads report theirs; any other error stays itself.
fn query_outcome<T>(r: Result<T, crate::PageTokenError>) -> Result<(), String> {
    match r {
        Ok(_) => Ok(()),
        Err(crate::PageTokenError::Unready(detail)) => Err(format!("unavailable: {detail}")),
        Err(e) => Err(format!("query error: {e:?}")),
    }
}

fn read_refused(r: &Result<(), String>) -> bool {
    r.as_ref().is_err_and(|e| e.starts_with("unavailable") && e.contains(RESET_DETAIL))
}

fn start_read(w: &World, read: CustomRead) -> JoinHandle<Result<(), String>> {
    let mut who = Principal::anonymous();
    who.subject = Some(w.ids.other.clone());
    let re = crate::RouteExecutor::new(&w.st, who.clone());
    let root = w.root.clone();
    tokio::task::spawn_blocking(move || read(&re, &root, &who))
}

async fn custom_world(name: &'static str, wc: &[u8]) -> World {
    let w = World::new(name, wc).await;
    let put = req("PUT", format!("/act/{}", w.blob_path()), &w.owner).body("text/plain", "bytes");
    let r = now(&w.st, put).await;
    assert!(r.status.is_success(), "[{name}] seed the blob: {} {}", r.status, r.text);
    for (what, _, _, read) in CUSTOM_READS {
        let r = tokio::time::timeout(ENDS, start_read(&w, read)).await.expect("ends").expect("task");
        assert_eq!(r, Ok(()), "[{name}] control {what}");
    }
    w
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn executor_reads_made_during_a_reset_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = custom_world(name, &wc).await;
        let paused = w.pause_reset().await;
        let mut waiting = Vec::new();
        for (what, _, may_wait, read) in CUSTOM_READS {
            let mut h = start_read(&w, read);
            match while_held(&mut h).await {
                Some(r) => {
                    if !read_refused(&r) {
                        problems.push(format!("[{name}] {what} during the reset: not refused ({r:?})"));
                    }
                }
                None => {
                    if !may_wait {
                        problems.push(format!("[{name}] {what}: waited instead of being refused"));
                    }
                    waiting.push(h);
                }
            }
        }
        paused.finish().await;
        for h in waiting {
            let _ = tokio::time::timeout(ENDS, h).await.expect("a waiting read ends").expect("task");
        }
    }
    none(problems);
}

/// Run a whole reset while an executor read is held after its read of `row`; the read's result once released.
async fn read_across_reset(w: &World, row: &str, read: CustomRead) -> Result<(), String> {
    let (reached, release) = hold_after_read(w, &format!("{}/{row}", w.root));
    let running = start_read(w, read);
    tokio::time::timeout(ENDS, reached).await.expect("the read reaches the store").expect("read hook ran");
    let mut reset = w.reset();
    let early = tokio::time::timeout(Duration::from_secs(20), &mut reset).await.ok();
    release.send(()).expect("the read is still held");
    let r = tokio::time::timeout(ENDS, running).await.expect("the read ends").expect("task");
    let done = match early {
        Some(d) => d,
        None => tokio::time::timeout(ENDS, reset).await.expect("the reset ends"),
    }
    .expect("reset task");
    assert_eq!(done.status, StatusCode::OK, "[{}] reset: {}", w.name, done.text);
    r
}

/// A query ordered by a member whose read ACL needs the row, so every row is placed one at a time.
fn ordered_query(re: &crate::RouteExecutor, root: &str, p: &Principal) -> Result<(), String> {
    query_outcome(re.query_objects(&format!("{root}/"), Some("rank"), false, None, 10, None, p))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_ordered_query_already_running_is_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let props =
            r#"{"dataProperties":[{"name":"detail"},{"name":"rank","acl":{"read":["owner"],"write":["public"]}}]}"#;
        let r = now(&w.st, req("PUT", w.props(), &w.owner).body("application/json", props)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] declare: {}", r.text);
        let r = tokio::time::timeout(ENDS, start_read(&w, ordered_query)).await.expect("ends").expect("task");
        assert_eq!(r, Ok(()), "[{name}] control ordered query");
        let r = read_across_reset(&w, "1", ordered_query).await;
        if !read_refused(&r) {
            problems.push(format!("[{name}] running ordered query: not refused ({r:?})"));
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_listing_already_running_is_refused_with_no_read_limit() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let mut w = World::new(name, &wc).await;
        let st = Arc::get_mut(&mut w.st).expect("no request holds the state");
        st.read_limiter = Arc::new(crate::read_limiter::ReadLimiter::off());
        running_listing(&w, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn executor_reads_already_running_are_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        for (what, row, _, read) in CUSTOM_READS {
            let w = custom_world(name, &wc).await;
            let r = read_across_reset(&w, row, read).await;
            if !read_refused(&r) {
                problems.push(format!("[{name}] running {what}: not refused ({r:?})"));
            }
        }
    }
    none(problems);
}

// ---- the event rings ------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn requests_are_still_refused_when_the_event_rings_are_cleared() {
    let Some(wc) = word_count() else { return };
    let w = World::new("mem", &wc).await;
    let seen = Arc::new(std::sync::Mutex::new(None));
    let (exec, saw) = (w.st.exec.clone(), seen.clone());
    w.st.event_bus.before_next_reset(move || *saw.lock().expect("seen") = Some(exec.restore_refusal().is_some()));
    let r = finished_reset(&w).await;
    assert_eq!(r.status, StatusCode::OK, "reset: {}", r.text);
    assert_eq!(*seen.lock().expect("seen"), Some(true), "the rings are cleared before requests are admitted again");
    assert!(w.st.exec.restore_refusal().is_none(), "the reset ends the refusal");
}

// ---- after a reset that failed -------------------------------------------------------------------

async fn finished_reset(w: &World) -> Answer {
    tokio::time::timeout(ENDS, w.reset()).await.expect("the reset ends").expect("reset task")
}

/// A later reset succeeds, and the host serves writes and reads again.
async fn recovers(w: &World, what: &str) {
    w.fault.heal();
    let r = finished_reset(w).await;
    assert_eq!(r.status, StatusCode::OK, "[{}] {what}: the next reset: {}", w.name, r.text);
    let r = now(&w.st, w.put_object(&w.owner)).await;
    assert!(r.status.is_success(), "[{}] {what}: a write works again: {} {}", w.name, r.status, r.text);
    let r = now(&w.st, req("GET", w.object(), &w.owner)).await;
    assert_eq!(r.status, StatusCode::OK, "[{}] {what}: a read works again: {}", w.name, r.text);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_failed_wipe_then_a_successful_reset() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        for list_readable in [true, false] {
            let w = World::new(name, &wc).await;
            let what = if list_readable { "list readable" } else { "list unreadable" };
            w.fault.fail_wipe();
            if !list_readable {
                w.fault.fail_deployments();
            }
            let r = finished_reset(&w).await;
            assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] {what}: {}", r.text);
            let wanted = if list_readable { 1 } else { 2 };
            assert!(w.fault.injected() >= wanted, "[{name}] {what}: the store faults fired");
            for uri in [w.masked(), w.object()] {
                let a = now(&w.st, req("GET", uri, &w.other)).await;
                if list_readable {
                    assert_eq!(a.status, StatusCode::OK, "[{name}] {what}: {}", a.text);
                } else {
                    expect_refused(&w, what, &a, &mut problems);
                    assert!(!a.refused() || a.text.contains(LIST_FAULT_DETAIL), "[{name}] {what}: {}", a.text);
                }
            }
            recovers(&w, what).await;
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn verb_management_after_a_failed_reset_with_no_list_is_refused() {
    let Some(wc) = word_count() else { return };
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        // Past the router's guard, as a request is that it let in before the reset.
        let read = |prop: &str| {
            let mut who = Principal::anonymous();
            who.subject = Some(w.ids.owner.clone());
            let route = format!("{}/{{id}}:open", w.root);
            let get = axum::http::Method::GET;
            let none = axum::http::HeaderMap::new();
            crate::management::property_op(&w.st, &route, prop, &get, &who, &None, &none, Default::default(), None)
        };
        assert_eq!(read("policy").status(), StatusCode::OK, "[{name}] control");
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        let r = finished_reset(&w).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}]: {}", r.text);
        for prop in ["policy", "code"] {
            let a = read(prop);
            assert_eq!(a.status(), StatusCode::SERVICE_UNAVAILABLE, "[{name}] {prop}");
            assert!(a.headers().contains_key(header::RETRY_AFTER), "[{name}] {prop}");
        }
        recovers(&w, "no list").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn new_listing_during_the_reindex_after_a_failed_wipe_is_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        w.fault.fail_wipe();
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        w.fault.after_next_deployments_snapshot(Box::new(move || {
            let _ = reached_tx.send(());
            let _ = held.recv();
        }));
        let reset = w.reset();
        tokio::time::timeout(ENDS, reached_rx).await.expect("the reindex reads the list").expect("hook ran");
        let made = during(&w, "listing during the reindex", req("GET", w.masked(), &w.other)).await;
        release.send(()).expect("the reindex is still held");
        let r = tokio::time::timeout(ENDS, reset).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] {}", r.text);
        assert!(w.fault.injected() >= 1, "[{name}] the wipe fault fired");
        // Either refusal detail will do here: the wipe has already failed.
        judge(&w, vec![made], |_, a| a.refused(), &mut problems).await;
        recovers(&w, "after the reindex").await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_panic_inside_the_wipe_refuses_until_a_successful_reset() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        w.fault.before_next_wipe(Box::new(move || {
            let _ = reached_tx.send(());
            panic!("injected wipe panic");
        }));
        let r = finished_reset(&w).await;
        tokio::time::timeout(ENDS, reached_rx).await.expect("the wipe ran").expect("the wipe hook ran");
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] {}", r.text);
        let a = now(&w.st, req("GET", w.masked(), &w.other)).await;
        expect_refused(&w, "listing after the panic", &a, &mut problems);
        assert!(!a.refused() || a.text.contains(LIST_FAULT_DETAIL), "[{name}] after the panic: {}", a.text);
        recovers(&w, "after a panic").await;
    }
    none(problems);
}

// ---- a reset that reseeds ------------------------------------------------------------------------

const SEED_CHILD: &str = "RESTACT_TEST_RESET_SEED_CHILD";
const SEED_DONE: &str = "RESET-SEEDED-MARK";

/// `RESTACT_SEED_DIRS` is read from the process environment, so the reset runs in a child of this test binary.
#[test]
fn a_reset_with_a_seed_plan_succeeds() {
    if word_count().is_none() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = json!({"restact_seed": 1, "entries": [
        {"object": "seeded/1", "members": {"note": "seeded", "$policy": {"read": ["public"]}}},
    ]});
    std::fs::write(dir.path().join("restact-seed.json"), manifest.to_string()).expect("write the manifest");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", "tests::reset_readiness_tests::reset_seed_child", "--nocapture", "--test-threads=1"])
        .env(SEED_CHILD, "1")
        .env("RESTACT_SEED_DIRS", dir.path())
        .output()
        .expect("run the child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child: {:?}\n{text}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(SEED_DONE), "the child ran its body: {text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn reset_seed_child() {
    if std::env::var_os(SEED_CHILD).is_none() {
        return;
    }
    let wc = word_count().expect("word_count.wasm");
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        let r = finished_reset(&w).await;
        assert_eq!(r.status, StatusCode::OK, "[{name}] reset with a seed plan: {}", r.text);
        let r = now(&w.st, req("GET", "/act/seeded/1", &w.other)).await;
        assert!(r.status == StatusCode::OK && r.text.contains("seeded"), "[{name}] {} {}", r.status, r.text);
    }
    println!("{SEED_DONE}");
}

// ---- PostgreSQL ----------------------------------------------------------------------------------

/// Two nodes over one scratch database, seeded through the first. `None` without `RESTACT_DATABASE_URL`.
#[cfg(feature = "postgres")]
async fn pg_nodes(wc: &[u8]) -> Option<(crate::pg::test_support::DropScratch, World, World)> {
    pg_nodes_with(wc, false).await
}

#[cfg(feature = "postgres")]
async fn pg_nodes_with(wc: &[u8], inherit: bool) -> Option<(crate::pg::test_support::DropScratch, World, World)> {
    use crate::pg::test_support as ts;
    let Some(url) = std::env::var("RESTACT_DATABASE_URL").ok().filter(|u| !u.is_empty()) else {
        assert!(
            std::env::var("RESTACT_TEST_REQUIRE_PG").is_err(),
            "RESTACT_TEST_REQUIRE_PG is set but RESTACT_DATABASE_URL is not"
        );
        eprintln!("SKIP postgres leg: RESTACT_DATABASE_URL unset");
        return None;
    };
    let mut all = ts::reserve(2 * ts::POOLS_WEIGHT + 2);
    let (drop_unit, admin_unit) = (all.split(1), all.split(1));
    let (own_url, own) = {
        let _admin = ts::scope(admin_unit);
        ts::scratch_database(&url, "rr", drop_unit).await
    };
    let ids = Ids::new();
    let node = |budget| {
        let pg = ts::connect_in(budget, &own_url).expect("connect the PostgreSQL test backend");
        let shared = Shared { coordinator: pg.coordinator, quotas: pg.quotas, shared: Some(pg.shared) };
        let spec = Spec { name: "postgres", store: pg.store, isolated: None, inherit, durable: false };
        World::host(spec, Some(shared), ids.clone(), wc)
    };
    let a = node(all.split(ts::POOLS_WEIGHT));
    a.seed().await;
    let b = node(all);
    Some((own, a, b))
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_listing_held_on_the_resetting_node() {
    let Some(wc) = word_count() else { return };
    let Some((_own, a, _b)) = pg_nodes(&wc).await else { return };
    let mut problems = Vec::new();
    running_listing(&a, &mut problems).await;
    none(problems);
}

#[cfg(feature = "postgres")]
async fn reload(w: &World) {
    let exec = w.st.exec.clone();
    tokio::task::spawn_blocking(move || exec.reload_all()).await.expect("reload_all");
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_peer_listing_held_across_reload_all() {
    let Some(wc) = word_count() else { return };
    let Some((_own, a, b)) = pg_nodes(&wc).await else { return };
    let verb = format!("{}:open", b.path());
    assert!(b.st.exec.resolve_kind(&verb).is_some(), "control: the peer loaded the verb");

    let (reached, release) = hold_after_read(&b, &b.path());
    let held = tokio::spawn(send(b.st.clone(), req("GET", b.masked(), &b.other)));
    tokio::time::timeout(ENDS, reached).await.expect("the listing reads the row").expect("read hook ran");
    let r = finished_reset(&a).await;
    assert_eq!(r.status, StatusCode::OK, "reset: {}", r.text);
    reload(&b).await;
    assert!(b.st.exec.resolve_kind(&verb).is_none(), "the resync dropped the verb");
    release.send(()).expect("the listing is still held");
    let got = tokio::time::timeout(ENDS, held).await.expect("the listing ends").expect("listing task");
    let mut problems = Vec::new();
    expect_refused_for_reset(&b, "peer listing", &got, &mut problems);
    none(problems);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_resync_that_drops_nothing_refuses_nobody() {
    let Some(wc) = word_count() else { return };
    let Some((_own, _a, b)) = pg_nodes(&wc).await else { return };
    let (reached, release) = hold_after_read(&b, &b.path());
    let held = tokio::spawn(send(b.st.clone(), req("GET", b.masked(), &b.other)));
    tokio::time::timeout(ENDS, reached).await.expect("the listing reads the row").expect("read hook ran");
    reload(&b).await;
    release.send(()).expect("the listing is still held");
    let got = tokio::time::timeout(ENDS, held).await.expect("the listing ends").expect("listing task");
    assert!(got.status == StatusCode::OK && got.text.contains(&b.path()), "{} {}", got.status, got.text);
}

// ---- the readers: matcher on a verb's policy --------------------------------------------------------------

/// `GET :verb/policy` under a `readers:` rule on an object the marked anchor above it keeps to the owner, held
/// after that object's read while a reset runs.
async fn running_verb_policy_read(w: &World, problems: &mut Vec<String>) {
    let anchor = json!({"$policy": {"read": ["owner"], "write": ["owner"], "delete": ["owner"], "inherit": true}});
    let kid = format!("{}/kid", w.root);
    for (uri, body) in [(format!("/act/{}", w.root), anchor), (format!("/act/{kid}"), json!({"note": "open"}))] {
        let r = now(&w.st, req("PUT", uri, &w.owner).body("application/json", body.to_string())).await;
        assert!(r.status.is_success(), "[{}] seed: {} {}", w.name, r.status, r.text);
    }
    let uri = format!("/act/{}/{{id}}:open/policy", w.root);
    let rule = json!({"execute": ["public"], "read": [format!("readers:{kid}")]});
    let r = now(&w.st, req("PUT", uri.clone(), &w.owner).body("application/json", rule.to_string())).await;
    assert!(r.status.is_success(), "[{}] set the verb policy: {} {}", w.name, r.status, r.text);
    let r = now(&w.st, req("GET", uri.clone(), &w.owner)).await;
    assert_eq!(r.status, StatusCode::OK, "[{}] control: the object's reader: {}", w.name, r.text);
    let r = now(&w.st, req("GET", uri.clone(), &w.other)).await;
    assert!(
        matches!(r.status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "[{}] control: not a reader of the object: {} {}",
        w.name,
        r.status,
        r.text
    );
    let a = held_across_reset(w, &kid, req("GET", uri, &w.other)).await;
    expect_refused(w, "running GET :verb/policy", &a, problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_verb_policy_read_already_running_under_a_readers_rule_is_refused() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::local(name, &wc, true).await;
        running_verb_policy_read(&w, &mut problems).await;
    }
    none(problems);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_verb_policy_read_held_under_a_readers_rule() {
    let Some(wc) = word_count() else { return };
    let Some((_own, a, _b)) = pg_nodes_with(&wc, true).await else { return };
    let mut problems = Vec::new();
    running_verb_policy_read(&a, &mut problems).await;
    none(problems);
}

// ---- event replay and delivery: a reset between the read check and the floor ------------------------------

/// The store reads of the object's row so far.
fn row_reads(w: &World) -> usize {
    let path = w.path();
    w.fault.get_attrs_log().iter().filter(|p| **p == path).count()
}

/// Hold the next caller just before its `nth` store read of the object's row from now. Dropping the sender
/// releases it.
fn hold_before_row_read(w: &World, nth: usize) -> (tokio::sync::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    let hook = std::sync::Mutex::new(Some((reached_tx, held)));
    let seen = std::sync::atomic::AtomicUsize::new(0);
    let (fault, path) = (Arc::downgrade(&w.fault), w.path());
    w.fault.on_each_get_attrs(Some(Arc::new(move || {
        let Some(fault) = fault.upgrade() else { return };
        if fault.get_attrs_log().last() != Some(&path)
            || seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 != nth
        {
            return;
        }
        let armed = hook.lock().expect("hook").take();
        if let Some((reached, held)) = armed {
            let _ = reached.send(());
            let _ = held.recv_timeout(ENDS);
        }
    })));
    (reached_rx, release)
}

/// The object's retained events, oldest first.
fn retained(w: &World) -> Vec<crate::events::Event> {
    w.st.event_bus.subscribe_live(&w.path(), 0).expect("the retained events").replay
}

async fn write(w: &World, note: &str, readers: &str) {
    let body = json!({
        "note": note,
        "$policy": {"read": [readers], "write": ["public"], "delete": ["owner"]},
    });
    let r = now(&w.st, req("PUT", w.object(), &w.owner).body("application/json", body.to_string())).await;
    assert!(r.status.is_success(), "[{}] write: {} {}", w.name, r.status, r.text);
}

/// A write, then read access taken from the public and given back: what was published up to the narrowing
/// write is below the floor. Returns the sequence numbers below it and those above.
async fn history(w: &World) -> (Vec<u64>, Vec<u64>) {
    write(w, "before", "public").await;
    write(w, "narrowed", "owner").await;
    let below = retained(w).iter().map(|e| e.seq).collect::<Vec<_>>();
    write(w, "restored", "public").await;
    write(w, "after", "public").await;
    let above = retained(w).iter().map(|e| e.seq).filter(|s| !below.contains(s)).collect::<Vec<_>>();
    assert!(below.len() >= 3 && above.len() == 2, "[{}] events: {below:?} {above:?}", w.name);
    (below, above)
}

fn resume(w: &World, after: u64) -> Req {
    req("GET", format!("{}?after={after}", w.object()), &w.other).header("accept", "text/event-stream")
}

/// Read `body` until it holds `until` or ends.
async fn frames(body: Body, until: Option<&str>) -> String {
    use futures_util::StreamExt;
    let mut body = body.into_data_stream();
    let mut text = String::new();
    while until.is_none_or(|u| !text.contains(u)) {
        match tokio::time::timeout(ENDS, body.next()).await.expect("the stream sends or ends") {
            Some(chunk) => text.push_str(&String::from_utf8_lossy(&chunk.expect("chunk"))),
            None => break,
        }
    }
    text
}

fn id_line(seq: u64) -> String {
    format!("id: {seq}\n")
}

/// The control resume, without a reset: what the floor allows is sent and the rest is not. Returns how many
/// times it read the object's row.
async fn control_resume(w: &World, below: &[u64], above: &[u64]) -> usize {
    let reads = row_reads(w);
    let r = tokio::time::timeout(ENDS, respond(w.st.clone(), resume(w, below[0]))).await.expect("subscribe");
    let reads = row_reads(w) - reads;
    assert_eq!(r.status(), StatusCode::OK, "[{}] control resume", w.name);
    let text = frames(r.into_body(), Some(&id_line(above[1]))).await;
    assert!(above.iter().all(|s| text.contains(&id_line(*s))), "[{}] control: sent: {text}", w.name);
    assert!(!below.iter().any(|s| text.contains(&id_line(*s))), "[{}] control: withheld: {text}", w.name);
    assert!(text.contains("event: gap"), "[{}] control: the cut is told: {text}", w.name);
    assert!(reads >= 2, "[{}] control: the check and the floor read the row: {reads}", w.name);
    reads
}

/// Hold the next live subscribe once it has taken its retained events. Dropping the sender releases it.
fn hold_after_snapshot(w: &World) -> (tokio::sync::oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    w.st.event_bus.after_next_subscribe_live(move || {
        let _ = reached_tx.send(());
        let _ = held.recv_timeout(ENDS);
    });
    (reached_rx, release)
}

#[derive(Clone, Copy)]
enum ResumeHold {
    /// Before the last read of the row, which is the floor's.
    BeforeTheFloor,
    /// After the retained events are taken and before anything judges them.
    AfterTheSnapshot,
}

/// A resume held while a whole reset runs.
async fn resume_across_reset(w: &World, at: ResumeHold, problems: &mut Vec<String>) {
    let (below, above) = history(w).await;
    let reads = control_resume(w, &below, &above).await;

    let (what, (reached, release)) = match at {
        ResumeHold::BeforeTheFloor => ("reset between the read check and the floor", hold_before_row_read(w, reads)),
        ResumeHold::AfterTheSnapshot => {
            ("reset between the retained events and the read check", hold_after_snapshot(w))
        }
    };
    let held = tokio::spawn(respond(w.st.clone(), resume(w, below[0])));
    tokio::time::timeout(ENDS, reached).await.expect("the resume reaches the hold").expect("the hold ran");
    let r = finished_reset(w).await;
    assert_eq!(r.status, StatusCode::OK, "[{}] reset: {}", w.name, r.text);
    release.send(()).expect("the resume is still held");
    let r = tokio::time::timeout(ENDS, held).await.expect("the resume answers").expect("resume task");
    w.fault.on_each_get_attrs(None);

    let status = r.status();
    let retry_after = r.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()).map(str::to_string);
    let text = frames(r.into_body(), None).await;
    if status != StatusCode::SERVICE_UNAVAILABLE
        || retry_after.as_deref() != Some("1")
        || !text.contains("unavailable")
        || !text.contains(RESET_DETAIL)
        || text.contains("id: ")
    {
        let sent: Vec<&str> = text.lines().filter(|l| l.starts_with("id: ") || l.starts_with("event: ")).collect();
        problems.push(format!("[{}] {what}: {status} (Retry-After: {retry_after:?}), events sent: {sent:?}", w.name));
    }
}

async fn resumes(at: ResumeHold) {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        let w = World::new(name, &wc).await;
        resume_across_reset(&w, at, &mut problems).await;
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_resume_is_refused_when_a_reset_runs_between_its_check_and_the_floor() {
    resumes(ResumeHold::BeforeTheFloor).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_resume_is_refused_when_a_reset_runs_between_its_snapshot_and_the_check() {
    resumes(ResumeHold::AfterTheSnapshot).await;
}

#[cfg(feature = "postgres")]
async fn pg_resume(at: ResumeHold) {
    let Some(wc) = word_count() else { return };
    let Some((_own, a, _b)) = pg_nodes(&wc).await else { return };
    let mut problems = Vec::new();
    resume_across_reset(&a, at, &mut problems).await;
    none(problems);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_resume_held_between_check_and_floor() {
    pg_resume(ResumeHold::BeforeTheFloor).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_resume_held_between_snapshot_and_check() {
    pg_resume(ResumeHold::AfterTheSnapshot).await;
}

fn reader(w: &World) -> Principal {
    let mut who = Principal::anonymous();
    who.subject = Some(w.ids.other.clone());
    who
}

/// How many times one pass of the event read gate reads the object's row.
fn gate_reads(w: &World) -> usize {
    let newest = retained(w).pop().expect("an event");
    let reads = row_reads(w);
    let got = crate::registrations::event_read_gate(&*w.st.exec, &newest, &reader(w));
    assert_eq!(got, Ok(()), "[{}] control gate", w.name);
    let reads = row_reads(w) - reads;
    assert!(reads >= 2, "[{}] control: the check and the floor read the row: {reads}", w.name);
    reads
}

/// A live event that the floor withholds, gated by an open stream. With `reset`, a whole reset runs while the
/// gate is held before its floor read.
async fn live_event(w: &World, reset: bool, problems: &mut Vec<String>) {
    write(w, "opening", "public").await;
    let gate = gate_reads(w);
    let cursor = retained(w).pop().expect("an event").seq;
    let open = tokio::time::timeout(ENDS, respond(w.st.clone(), resume(w, cursor))).await.expect("subscribe");
    assert_eq!(open.status(), StatusCode::OK, "[{}] control subscribe", w.name);
    write(w, "before", "public").await;
    let withheld = retained(w).pop().expect("an event").seq;
    write(w, "narrowed", "owner").await;
    write(w, "restored", "public").await;
    let allowed = retained(w).pop().expect("an event").seq;

    let (reached, release) = hold_before_row_read(w, gate);
    let until = id_line(allowed);
    let body = open.into_body();
    let reading = tokio::spawn(async move { frames(body, Some(&until)).await });
    tokio::time::timeout(ENDS, reached).await.expect("the gate reaches the floor read").expect("read hook ran");
    if reset {
        let r = finished_reset(w).await;
        assert_eq!(r.status, StatusCode::OK, "[{}] reset: {}", w.name, r.text);
    }
    release.send(()).expect("the gate is still held");
    let text = tokio::time::timeout(ENDS, reading).await.expect("the stream sends").expect("reader task");
    w.fault.on_each_get_attrs(None);

    if reset {
        if text.contains("id: ") {
            let sent: Vec<&str> = text.lines().filter(|l| l.starts_with("id: ")).collect();
            problems.push(format!("[{}] live event held across a reset: sent {sent:?}", w.name));
        }
    } else {
        assert!(text.contains(&id_line(allowed)), "[{}] control: sent: {text}", w.name);
        assert!(!text.contains(&id_line(withheld)), "[{}] control: withheld: {text}", w.name);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_live_event_gated_across_a_reset_is_not_sent() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        live_event(&World::new(name, &wc).await, false, &mut problems).await;
        live_event(&World::new(name, &wc).await, true, &mut problems).await;
    }
    none(problems);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_live_event_gated_across_a_reset() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for reset in [false, true] {
        let Some((_own, a, _b)) = pg_nodes(&wc).await else { return };
        live_event(&a, reset, &mut problems).await;
    }
    none(problems);
}

/// A subscription delivery of an event the floor withholds. With `reset`, a whole reset runs while the delivery
/// is held before its floor read.
async fn delivery(w: &World, reset: bool, problems: &mut Vec<String>) {
    write(w, "opening", "public").await;
    let gate = gate_reads(w);
    let body = json!({"target": format!("{}:open", w.path()), "topic": w.path(), "event": "onChange"});
    let subscribe = req("POST", "/act/subscriptions", &w.other).body("application/json", body.to_string());
    let r = now(&w.st, subscribe).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{}] subscribe: {}", w.name, r.text);
    write(w, "before", "public").await;
    let withheld = retained(w).pop().expect("an event");
    write(w, "narrowed", "owner").await;
    write(w, "restored", "public").await;
    let allowed = retained(w).pop().expect("an event");

    if !reset {
        let n = crate::registrations::deliver_event(&w.st, &withheld).await;
        assert_eq!(n, 0, "[{}] control: the floor withholds it", w.name);
        let n = crate::registrations::deliver_event(&w.st, &allowed).await;
        assert_eq!(n, 1, "[{}] control: the floor allows it", w.name);
        w.st.regs.firings_idle().await;
        return;
    }
    let (reached, release) = hold_before_row_read(w, gate);
    let st = w.st.clone();
    let delivering = tokio::spawn(async move { crate::registrations::deliver_event(&st, &withheld).await });
    tokio::time::timeout(ENDS, reached).await.expect("the gate reaches the floor read").expect("read hook ran");
    let r = finished_reset(w).await;
    assert_eq!(r.status, StatusCode::OK, "[{}] reset: {}", w.name, r.text);
    release.send(()).expect("the delivery is still held");
    let n = tokio::time::timeout(ENDS, delivering).await.expect("the delivery ends").expect("delivery task");
    w.fault.on_each_get_attrs(None);
    w.st.regs.firings_idle().await;
    if n != 0 {
        problems.push(format!("[{}] delivery held across a reset: {n} subscription(s) got the event", w.name));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_delivery_gated_across_a_reset_delivers_nothing() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in ["mem", "fs"] {
        delivery(&World::new(name, &wc).await, false, &mut problems).await;
        delivery(&World::new(name, &wc).await, true, &mut problems).await;
    }
    none(problems);
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pg_reset_ready_delivery_gated_across_a_reset() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for reset in [false, true] {
        let Some((_own, a, _b)) = pg_nodes(&wc).await else { return };
        delivery(&a, reset, &mut problems).await;
    }
    none(problems);
}
