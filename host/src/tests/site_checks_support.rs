//! A host with site checks registered, shared by the `site_checks_*` tests.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::app_state::AppState;
use crate::http_verb::HttpVerbsConfig;
use crate::policy::Policy;
use crate::registrations::RegState;
use crate::site_checks::registry::{Served, SiteRegistry};
use crate::site_checks::{Hook, Scope, SiteKind, SiteResult, Skip};
use crate::store::{MemStore, Store};
use crate::tests::failure_detail_tests::{deploy, js_runner};
use crate::tests::grants_tests::{token, Resp, SECRET};
use crate::tests::http_verb_py_tests::py_runner;
use crate::tests::sec_principal_tests::stock;
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::{HostBuilder, InvocationError, Principal};

/// Every kind a check can leave out except errors.
pub(super) const UNSERVED: [Skip; 5] = [Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events];
/// For a check that is to judge stored objects: every other kind no hook can see yet.
pub(super) const JUDGES_OBJECTS: [Skip; 4] = [Skip::Listings, Skip::Responses, Skip::Actions, Skip::Events];
/// For a check that is to judge stored objects, listed ones included.
pub(super) const JUDGES_STORED: [Skip; 3] = [Skip::Responses, Skip::Actions, Skip::Events];
/// For a check that is to judge the events streams send.
pub(super) const JUDGES_EVENTS: [Skip; 4] = [Skip::Objects, Skip::Listings, Skip::Responses, Skip::Actions];
/// For a check that is to judge what HTTP verbs answer.
pub(super) const JUDGES_RESPONSES: [Skip; 4] = [Skip::Objects, Skip::Listings, Skip::Actions, Skip::Events];
pub(super) const REFUSED: &str = "the site's rules refused this result";
pub(super) const CHECK_FAILED: &str = "the server could not check this result";
pub(super) const TIMED_OUT: &str = "wall-clock deadline exceeded";
/// Appears in no response.
pub(super) const REV: &str = "rev-quokka-1";

/// What one hook call was shown.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    pub(super) kind: SiteKind,
    pub(super) bytes: Vec<u8>,
    pub(super) media_type: String,
    pub(super) value: Option<Value>,
    pub(super) strings: Option<Vec<String>>,
    pub(super) code: Option<String>,
    pub(super) message: Option<String>,
    pub(super) name: Option<String>,
    pub(super) status: Option<u16>,
    pub(super) headers: Option<Vec<(String, String)>>,
    pub(super) route: String,
    pub(super) caller: Principal,
    pub(super) deadline: Instant,
    pub(super) time_left: Duration,
}

impl Seen {
    fn of(r: &SiteResult<'_>) -> Self {
        Self {
            kind: r.kind(),
            bytes: r.bytes().to_vec(),
            media_type: r.media_type().to_string(),
            value: r.value().cloned(),
            strings: r.strings().map(|s| s.iter().map(|t| (*t).to_string()).collect()),
            code: r.code().map(str::to_string),
            message: r.message().map(str::to_string),
            name: r.name().map(str::to_string),
            status: r.status(),
            headers: r.headers().map(<[(String, String)]>::to_vec),
            route: r.route().to_string(),
            caller: r.caller().clone(),
            deadline: r.deadline(),
            time_left: r.deadline().saturating_duration_since(Instant::now()),
        }
    }

    pub(super) fn holds(&self, needle: &str) -> bool {
        String::from_utf8_lossy(&self.bytes).contains(needle)
    }
}

/// The calls of the hooks made from it.
#[derive(Clone, Default)]
pub(super) struct Log(Arc<Mutex<Vec<Seen>>>);

impl Log {
    pub(super) fn all(&self) -> Vec<Seen> {
        self.0.lock().unwrap().clone()
    }

    pub(super) fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    #[track_caller]
    pub(super) fn last(&self) -> Seen {
        self.all().pop().expect("the hook ran")
    }

    #[track_caller]
    pub(super) fn only(&self) -> Seen {
        let all = self.all();
        assert_eq!(all.len(), 1, "the hook ran once: {all:?}");
        self.last()
    }

    pub(super) fn record(&self, r: &SiteResult<'_>) -> Seen {
        let seen = Seen::of(r);
        self.0.lock().unwrap().push(seen.clone());
        seen
    }

    pub(super) fn hook(&self, accept: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> Hook {
        let log = self.clone();
        Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip(UNSERVED)
    }

    /// [`Log::hook`] that leaves stored objects to be judged.
    pub(super) fn object_hook(&self, accept: impl Fn(&Seen) -> bool + Send + Sync + 'static) -> Hook {
        let log = self.clone();
        Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip(JUDGES_OBJECTS)
    }
}

/// [`check_objects`] that judges events instead.
pub(super) fn check_events(
    b: HostBuilder,
    scope: Scope,
    log: &Log,
    accept: impl Fn(&Seen) -> bool + Send + Sync + 'static,
) -> HostBuilder {
    let log = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip(JUDGES_EVENTS);
    b.register_site_check(scope, REV, hook)
}

/// [`under`] that leaves HTTP answers to be judged.
pub(super) fn under_responses(
    path: &str,
    log: &Log,
    accept: impl Fn(&Seen) -> bool + Send + Sync + 'static,
) -> HostBuilder {
    let log = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip(JUDGES_RESPONSES);
    HostBuilder::new().register_site_check(Scope::under(path), REV, hook)
}

/// [`check_objects`] that also judges the rows of a listing.
pub(super) fn check_stored(
    b: HostBuilder,
    scope: Scope,
    log: &Log,
    accept: impl Fn(&Seen) -> bool + Send + Sync + 'static,
) -> HostBuilder {
    let log = log.clone();
    let hook = Hook::new(move |r: &SiteResult<'_>| accept(&log.record(r))).skip(JUDGES_STORED);
    b.register_site_check(scope, REV, hook)
}

pub(super) fn check_objects(
    b: HostBuilder,
    scope: Scope,
    log: &Log,
    accept: impl Fn(&Seen) -> bool + Send + Sync + 'static,
) -> HostBuilder {
    b.register_site_check(scope, REV, log.object_hook(accept))
}

/// Returns after the deadline it was given, and never waits longer than 20 s.
pub(super) fn outwait(deadline: Instant) {
    let cap = Instant::now() + Duration::from_secs(20);
    while Instant::now() <= deadline && Instant::now() < cap {
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn check(b: HostBuilder, scope: Scope, log: &Log, accept: fn(&Seen) -> bool) -> HostBuilder {
    b.register_site_check(scope, REV, log.hook(accept))
}

pub(super) fn under(path: &str, log: &Log, accept: fn(&Seen) -> bool) -> HostBuilder {
    check(HostBuilder::new(), Scope::under(path), log, accept)
}

pub(super) fn spec(kind: VerbKind) -> NativeVerbSpec {
    NativeVerbSpec::new(kind, Policy::default_for("alice"))
}

pub(super) fn produces(kind: VerbKind, media: &str) -> NativeVerbSpec {
    let mut s = spec(kind);
    s.produces = Some(media.to_string());
    s
}

/// A native verb that may compose `calls`.
pub(super) fn composing(kind: VerbKind, calls: &[&str]) -> NativeVerbSpec {
    let mut s = spec(kind);
    s.granted_compose = true;
    s.allowed_calls = calls.iter().map(|c| (*c).to_string()).collect();
    s
}

pub(super) fn answers(bytes: impl Into<Vec<u8>>) -> NativeHandler {
    let bytes = bytes.into();
    Arc::new(move |_: &mut NativeCtx| Ok(bytes.clone()))
}

pub(super) fn raises(code: &str, message: &str) -> NativeHandler {
    let (code, message) = (code.to_string(), message.to_string());
    Arc::new(move |_: &mut NativeCtx| Err(InvocationError { code: code.clone(), message: message.clone() }))
}

/// Composes `child` and returns what it gave, error included.
pub(super) fn passes_on(child: &'static str) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| ctx.compose(child, Vec::new()))
}

pub(super) struct Site {
    pub(super) st: Arc<AppState>,
    pub(super) exec: Arc<WasmtimeExecutor>,
}

pub(super) fn host(b: HostBuilder) -> Site {
    host_on(b, Arc::new(MemStore::new()))
}

/// Wired as `serve()` wires it: one registry on the executor and on the state.
pub(super) fn host_on(b: HostBuilder, store: Arc<dyn Store>) -> Site {
    host_with(b, store, |_| {})
}

/// [`host_on`] with the engine switches `set` turns on.
pub(super) fn host_with(b: HostBuilder, store: Arc<dyn Store>, set: impl FnOnce(&mut WasmtimeExecutor)) -> Site {
    host_tuned(b, store, set, |_| {})
}

/// [`host_with`] that may also change the server state before it is shared.
pub(super) fn host_tuned(
    b: HostBuilder,
    store: Arc<dyn Store>,
    set: impl FnOnce(&mut WasmtimeExecutor),
    set_state: impl FnOnce(&mut AppState),
) -> Site {
    let served = Served { events: true, process_isolation: false };
    let registry = SiteRegistry::build_timed(&b.site_checks, served, b.site_check_time_ms).expect("a valid list");
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    b.apply(&exec);
    exec.set_site_checks(registry.clone());
    set(&mut exec);
    let exec = Arc::new(exec);
    let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.regs = Arc::new(RegState::new(store.clone(), true, 1, 1000, 1000, 0));
    st.store = store;
    st.http_verbs = Some(HttpVerbsConfig::for_test(&[], &[], false));
    st.mcp_enabled = true;
    st.site_checks = registry;
    set_state(&mut st);
    let st = Arc::new(st);
    if let Some(js) = js_runner() {
        crate::bootstrap::bootstrap_js_runner(&st, &js);
    }
    if let Some(py) = py_runner() {
        crate::bootstrap::bootstrap_py_runner(&st, &py);
    }
    crate::discovery::refresh_advertised_features(&st);
    Site { st, exec }
}

/// How often the witness ran. A function cannot write, so this is how a test knows that a guest did.
#[derive(Clone, Default)]
pub(super) struct Witness(Arc<AtomicUsize>);

pub(super) const WITNESS: &str = "zz:ran";

impl Witness {
    pub(super) fn ran(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }

    pub(super) fn on(&self, b: HostBuilder) -> HostBuilder {
        let count = self.0.clone();
        let handler: NativeHandler = Arc::new(move |_: &mut NativeCtx| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(b"0".to_vec())
        });
        b.register_native_verb(WITNESS, spec(VerbKind::Function), handler)
    }
}

/// Runs the witness, then answers its input's bytes in brackets: what a guest was given shows in the answer.
pub(super) const JS_ECHO: &str = r#"function invoke(i){ compose("zz:ran"); return "[" + i + "]"; }"#;
pub(super) const PY_ECHO: &str =
    "def invoke(input):\n    compose(\"zz:ran\", \"\")\n    return \"[\" + input + \"]\"\n";
/// The query of a function that uses [`JS_ECHO`].
pub(super) const ECHOES: &str = "kind=function&calls=zz:ran";

/// Straight into the engine, as `alice`.
pub(super) fn invoke(site: &Site, route: &str, input: &str) -> Result<Vec<u8>, InvokeError> {
    let alice = Principal { subject: Some("alice".into()), ..Default::default() };
    site.exec.invoke(route, None, &alice, input.as_bytes().to_vec())
}

pub(super) async fn req(site: &Site, method: &str, uri: &str, hs: &[(&str, &str)], body: Option<Value>) -> Resp {
    stock(&site.st, method, uri, Some(&token("alice")), hs, body).await
}

pub(super) async fn get(site: &Site, route: &str) -> Resp {
    req(site, "GET", &format!("/act/{route}"), &[], None).await
}

pub(super) async fn post(site: &Site, route: &str) -> Resp {
    req(site, "POST", &format!("/act/{route}"), &[], Some(json!({}))).await
}

/// `extra` is the rest of the deploy query, `kind` included.
pub(super) async fn upload(site: &Site, route: &str, media: &str, extra: &str, body: Vec<u8>) {
    let lang = if media == "application/wasm" { String::new() } else { format!("&lang={media}") };
    let wall = if extra.contains("wall_ms=") { "" } else { "&wall_ms=30000" };
    let open = if extra.contains("exec=") { "" } else { "&exec=public" };
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(format!("/act/modules?verb={route}{open}&{extra}{lang}{wall}"))
        .header(axum::http::header::HOST, "localhost")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(axum::http::header::CONTENT_TYPE, media)
        .body(axum::body::Body::from(body))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(crate::build_router(site.st.clone(), Vec::new()), req).await.unwrap();
    let status = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::CREATED, "deploy {route}: {}", String::from_utf8_lossy(&text));
}

pub(super) async fn js(site: &Site, route: &str, extra: &str, src: &str) {
    upload(site, route, "text/javascript", extra, src.as_bytes().to_vec()).await;
}

/// An action, open to anyone, as `failure_detail_tests` deploys it.
pub(super) async fn js_action(site: &Site, route: &str, extra: &str, src: &str) {
    deploy(&site.st, &token("alice"), route, "text/javascript", extra, src.as_bytes().to_vec()).await;
}

/// A statement that throws the host-tagged error `code`, which the host's gate then judges.
pub(super) fn js_raise(code: &str, message: &str) -> String {
    format!(r#"throw new Error("\u{{1}}restact-host-error\u{{1}}{code}\u{{1}}{message}");"#)
}

#[track_caller]
pub(super) fn assert_problem(r: &Resp, status: StatusCode, code: &str, detail: &str) {
    assert_eq!(r.status, status, "{}", r.text);
    assert_eq!(r.json["restact_code"], code, "{}", r.text);
    assert_eq!(r.json["detail"], detail, "{}", r.text);
}

#[track_caller]
pub(super) fn assert_refused(r: &Resp) {
    assert_problem(r, StatusCode::UNPROCESSABLE_ENTITY, "result-refused", REFUSED);
}

/// Neither `marker` nor the revision is in the answer, header fields included.
#[track_caller]
pub(super) fn assert_absent(r: &Resp, marker: &str) {
    let whole = format!("{:?}\n{}", r.headers, r.text);
    for banned in [marker, REV] {
        assert!(!whole.contains(banned), "`{banned}` reached the caller: {whole}");
    }
}
