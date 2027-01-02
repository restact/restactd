//! What a refused publish leaves behind and answers, and events that wait (ADR-0223 D6 to D9).
//!
//! `ops` deploys the application and owns the rooms, `mia` is a member, `mal` deploys code of their own. The cases run
//! in process on every store of `grants_tests::backends()` and in worker processes over an `FsStore`. The verbs are
//! JavaScript (one is Python), so without the runners a test skips, or fails under `RESTACT_REQUIRE_JS=1` and
//! `RESTACT_REQUIRE_PY=1`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::events::{Event, EventBus};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{Attrs, FsStore, Store};
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, Backend, Scratch, SECRET};
use crate::tests::replay_floor_tests::{Cur, Fx, Stream};
use crate::tests::require_artifact::{missing, Artifact};
use crate::wasm_exec::{InvocationError, NativeCtx, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const JS_RUNNER: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const PY_RUNNER: &str = "../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm";
const FEATURE: &str = "event-publish-policy";
/// The refusal a reader of the topic gets, as the verbs below report it.
const CLOSED: &str = "forbidden|may not publish to this topic";
/// Longer than any test runs, so a subscription fires at most once.
const LONG_GAP_MS: u64 = 600_000;
/// The wall limit of every verb here, so a held call has time for the change.
const WALL_MS: u64 = 30_000;
/// What `PAUSE` logs before the flag's path.
const PAUSED: &str = "paused at ";

/// Runs a JSON list of steps and answers one line per step: `ok`, what a composed verb returned, or
/// `<code>|<detail>` of the error it caught. `raw` publishes without catching.
const STEPS: &str = r#"
function fail(e) {
  var m = String((e && e.message) || e), p = m.split("\x01");
  return p.length > 3 ? p[2] + "|" + p[3] : m;
}
function step(o) {
  if (o.op === "publish") publish(o.topic, o.name, o.data);
  else if (o.op === "set") obj.set(o.key, o.value);
  else if (o.op === "setAt") obj.setAt(o.path, o.key, o.value);
  else if (o.op === "deleteAt") obj.deleteAt(o.path);
  else if (o.op === "compose") return compose(o.verb, o.input);
  else if (o.op === "flood") {
    var last = "ok", data = JSON.stringify({ x: "a".repeat(o.size) });
    for (var n = 0; n < o.count; n++) {
      try { publish(o.topic, o.name, data); last = "ok"; } catch (e) { last = fail(e); }
    }
    return last;
  }
  return "ok";
}
function invoke(i) {
  var ops = JSON.parse(i), out = [];
  for (var k = 0; k < ops.length; k++) {
    if (ops[k].op === "raw") { publish(ops[k].topic, ops[k].name, "{}"); out.push("ok"); continue; }
    try { out.push(step(ops[k])); } catch (e) { out.push(fail(e)); }
  }
  return JSON.stringify(out);
}
function handle(i) { return { status: 200, body: invoke(i) }; }
"#;

/// Says on the flag object named by the input that the call got here, and returns once the test lets it go on.
const MEET: &str = r#"
function invoke(i) {
  obj.setAt(i, "started", "1");
  while (String(obj.getAt(i, "go") || "") !== "1") {}
  return "met";
}
"#;

/// `MEET` for an HTTP verb under isolation, which composes functions only. A function may not write, so it says that the
/// call got here in the worker's log.
const PAUSE: &str = r#"
function invoke(i) {
  log("paused at " + i);
  while (String(obj.getAt(i, "go") || "") !== "1") {}
  return "met";
}
"#;

/// Notes the name of each event it is fired for.
const NOTE: &str = r#"
function invoke(i) {
  obj.set("seen", String(obj.get("seen") || "") + JSON.parse(i).event + ",");
  return "ok";
}
"#;

const PY_FORGE: &str = r#"
def invoke(i):
    p = i.split('|')
    try:
        publish(p[0], p[1], '{}')
        return 'ok'
    except Exception as e:
        return 'caught:' + str(e).replace(chr(1), '|')
"#;

// ---- steps ------------------------------------------------------------------------------------------

fn publish(topic: &str, name: &str) -> Value {
    publish_data(topic, name, "{}")
}

fn publish_data(topic: &str, name: &str, data: &str) -> Value {
    json!({"op": "publish", "topic": topic, "name": name, "data": data})
}

fn raw(topic: &str, name: &str) -> Value {
    json!({"op": "raw", "topic": topic, "name": name})
}

fn set(key: &str, value: &str) -> Value {
    json!({"op": "set", "key": key, "value": value})
}

fn set_at(path: &str, key: &str, value: &str) -> Value {
    json!({"op": "setAt", "path": path, "key": key, "value": value})
}

fn delete_at(path: &str) -> Value {
    json!({"op": "deleteAt", "path": path})
}

fn compose(verb: &str, input: &str) -> Value {
    json!({"op": "compose", "verb": verb, "input": input})
}

/// Enough publishes in one call to pass the invocation's event total.
fn flood(topic: &str) -> Value {
    let size = 60_000;
    let count = crate::events::ring_max_bytes() / size + 2;
    json!({"op": "flood", "topic": topic, "name": "flood", "size": size, "count": count})
}

/// An object body whose `$policy` has no `publish`, so the host's default list applies.
fn readable_by(read: &[&str]) -> Value {
    json!({"k": "v", "$policy": {"read": read, "write": ["owner"], "delete": ["owner"]}})
}

fn with_list(publish: &[&str]) -> Value {
    json!({"k": "v", "$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"], "publish": publish}})
}

// ---- rig --------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Cfg {
    inherit: bool,
    atomic: bool,
    events: bool,
    gap_ms: u64,
    /// Put a `FaultStore` in front of the in-process stores. A worker opens its own store, so it has none.
    fault: bool,
    py: bool,
    /// The host's default publish list, where a test sets another one.
    default: Option<&'static str>,
}

const PLAIN: Cfg =
    Cfg { inherit: false, atomic: false, events: true, gap_ms: 0, fault: false, py: false, default: None };

struct Out {
    status: StatusCode,
    text: String,
}

struct World {
    name: String,
    tag: String,
    process: bool,
    st: Arc<AppState>,
    bus: Arc<EventBus>,
    store: Arc<dyn Store>,
    fault: Option<Arc<FaultStore>>,
    gate: Arc<Gate>,
    /// What the workers write to stderr.
    log: Option<PathBuf>,
    _scratch: Option<Scratch>,
    _dir: Option<tempfile::TempDir>,
}

/// Holds the native function `pause`, by the flag it was called with, until the test releases it.
#[derive(Default)]
struct Gate {
    released: Mutex<HashMap<String, bool>>,
    changed: Condvar,
}

impl Gate {
    fn hold(&self, flag: &str) -> Result<Vec<u8>, InvocationError> {
        let mut flags = self.released.lock().unwrap();
        flags.insert(flag.to_string(), false);
        let limit = Duration::from_millis(WALL_MS);
        let (_flags, wait) = self.changed.wait_timeout_while(flags, limit, |f| !f[flag]).unwrap();
        if wait.timed_out() {
            return Err(InvocationError {
                code: "timeout".into(),
                message: "the test never let the call go on".into(),
            });
        }
        Ok(b"met".to_vec())
    }

    fn holds(&self, flag: &str) -> bool {
        self.released.lock().unwrap().contains_key(flag)
    }

    fn release(&self, flag: &str) {
        self.released.lock().unwrap().insert(flag.to_string(), true);
        self.changed.notify_all();
    }

    /// Registers `pause` below `tag`: `MEET` for an HTTP verb in process.
    fn register(self: &Arc<Self>, exec: &WasmtimeExecutor, tag: &str) {
        let mut spec = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("ops"));
        spec.limits.wall_clock_ms = WALL_MS;
        let gate = self.clone();
        let handler = move |c: &mut NativeCtx| gate.hold(&String::from_utf8_lossy(c.input()));
        exec.register_native_verb(&format!("{tag}/{{id}}:pause"), spec, Arc::new(handler));
    }
}

fn runner(rel: &str, class: Artifact) -> Option<PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    if !path.exists() {
        missing(class, rel);
        return None;
    }
    Some(path)
}

/// The built host as a worker with the settings `cfg` names, which the parent does not hold in its own environment. Its
/// stderr goes to `log`, where a test reads what a verb logged.
fn worker_script(dir: &Path, host: &Path, log: &Path, cfg: Cfg) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let consistency = if cfg.atomic { "atomic-invocation" } else { "conditional" };
    let mut vars = vec![("RESTACT_CONSISTENCY", consistency), ("RESTACT_LOG", "info")];
    if cfg.inherit {
        vars.push(("RESTACT_POLICY_INHERITANCE", "1"));
    }
    if !cfg.events {
        vars.push(("RESTACT_DISABLE_EVENTS", "1"));
    }
    if let Some(list) = cfg.default {
        vars.push(("RESTACT_EVENT_PUBLISH_DEFAULT", list));
    }
    let exports: String = vars.iter().map(|(k, v)| format!("{k}='{v}'\nexport {k}\n")).collect();
    let script = dir.join("worker.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{exports}exec '{}' \"$@\" 2>>'{}'\n", host.display(), log.display()))
        .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn executor(store: &Arc<dyn Store>, cfg: Cfg) -> WasmtimeExecutor {
    let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
    exec.set_policy_inheritance(cfg.inherit);
    exec.set_atomic_invocation(cfg.atomic);
    exec.set_events_enabled(cfg.events);
    if let Some(list) = cfg.default {
        exec.set_publish_default(list).expect("the host's default is valid");
    }
    exec
}

/// The state over `exec`, on the executor's own bus, with an empty registry and the script runners.
fn state(exec: Arc<dyn Executor>, bus: &Arc<EventBus>, store: &Arc<dyn Store>, cfg: Cfg) -> Option<Arc<AppState>> {
    let js = runner(JS_RUNNER, Artifact::Js)?;
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    crate::bootstrap::bootstrap_js_runner(&st, js.to_str().expect("utf8 path"));
    if cfg.py {
        if let Some(py) = runner(PY_RUNNER, Artifact::Py) {
            crate::bootstrap::bootstrap_py_runner(&st, py.to_str().expect("utf8 path"));
        }
    }
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.event_bus = bus.clone();
    st.policy_inheritance = cfg.inherit;
    st.events_enabled = cfg.events;
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
    st.regs = Arc::new(crate::registrations::RegState::new(store.clone(), true, 10, 32, 32, cfg.gap_ms));
    // A PostgreSQL store holds other tests' registrations.
    st.regs.test_clear();
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    Some(st)
}

/// One world per store, in process. The backends are returned to be kept alive.
async fn local(cfg: Cfg) -> Option<(Vec<Backend>, Vec<World>)> {
    let stores = backends();
    let mut out = Vec::new();
    for b in &stores {
        let fault = cfg.fault.then(|| FaultStore::new(b.store.clone()));
        let store: Arc<dyn Store> = match &fault {
            Some(f) => f.clone(),
            None => b.store.clone(),
        };
        let exec = executor(&store, cfg);
        let bus = exec.event_bus();
        let tag = uniq("pe");
        let gate = Arc::new(Gate::default());
        gate.register(&exec, &tag);
        let st = state(Arc::new(exec), &bus, &store, cfg)?;
        let w = World {
            name: b.name.to_string(),
            process: false,
            st,
            bus,
            store,
            fault,
            gate,
            log: None,
            _scratch: Some(b.scratch(&tag)),
            _dir: None,
            tag,
        };
        w.cast().await;
        out.push(w);
    }
    Some((stores, out))
}

/// A world whose verbs run in worker processes.
async fn isolated(cfg: Cfg) -> Option<World> {
    runner(JS_RUNNER, Artifact::Js)?;
    let Some(host) = crate::tests::delegation_stamp_tests::host_binary() else {
        missing(Artifact::Js, "the restactd binary");
        return None;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
    let inner = executor(&store, cfg);
    let bus = inner.event_bus();
    let root = dir.path().to_str().expect("utf8 path").to_string();
    let mut pe = ProcessExecutor::new(inner, Some(root)).expect("process executor");
    pe.set_confinement(None);
    pe.with_test_compile_child();
    let log = dir.path().join("worker.log");
    pe.set_exe(worker_script(dir.path(), &host, &log, cfg));
    let st = state(Arc::new(pe), &bus, &store, cfg)?;
    let w = World {
        name: "fs process".to_string(),
        tag: uniq("pe"),
        process: true,
        st,
        bus,
        store,
        fault: None,
        gate: Arc::default(),
        log: Some(log),
        _scratch: None,
        _dir: Some(dir),
    };
    w.cast().await;
    Some(w)
}

async fn worlds(cfg: Cfg) -> Option<(Vec<Backend>, Vec<World>)> {
    let (stores, mut out) = local(cfg).await?;
    out.extend(isolated(cfg).await);
    Some((stores, out))
}

async fn send(
    st: Arc<AppState>,
    method: &'static str,
    uri: String,
    who: String,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
) -> Out {
    let bearer = format!("Bearer {}", token(&who));
    let mut b = Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, bearer);
    for (k, v) in headers {
        b = b.header(k, v);
    }
    let req = b.body(Body::from(body)).expect("request");
    let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
    Out { status, text: String::from_utf8_lossy(&bytes).to_string() }
}

impl World {
    fn path(&self, rest: &str) -> String {
        format!("{}/{rest}", self.tag)
    }

    /// The verbs every test uses: the same steps deployed by `ops` and by `mal`, plain and as an HTTP verb.
    async fn cast(&self) {
        self.deploy("ops", "meet", "text/javascript", "", MEET).await;
        self.deploy("ops", "child", "text/javascript", "", STEPS).await;
        if self.process {
            self.deploy("ops", "pause", "text/javascript", "&kind=function", PAUSE).await;
        }
        // An HTTP verb composes functions only and declares no call pattern (ADR-0161 D7).
        let http_calls = format!("&http=true&calls={}", self.path("home:pause"));
        for (who, plain, http) in [("ops", "say", "httpsay"), ("mal", "forge", "httpforge")] {
            self.deploy(who, plain, "text/javascript", "&calls=*:child,*:meet", STEPS).await;
            self.deploy(who, http, "text/javascript", &http_calls, STEPS).await;
        }
    }

    async fn deploy(&self, who: &str, verb: &str, lang: &str, extra: &str, src: &str) {
        let r = self.try_deploy(who, verb, lang, extra, src).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] control: deploy {verb}: {}", self.name, r.text);
    }

    async fn try_deploy(&self, who: &str, verb: &str, lang: &str, extra: &str, src: &str) -> Out {
        let limits = format!("wall_ms={WALL_MS}&fuel=50000000000");
        let kind = if extra.contains("kind=") { "" } else { "&kind=action&event=allow" };
        let uri =
            format!("/act/modules?verb={}/%7Bid%7D:{verb}&lang={lang}&exec=public&{limits}{kind}{extra}", self.tag);
        let headers = vec![("content-type", lang.to_string())];
        send(self.st.clone(), "POST", uri, who.to_string(), headers, src.as_bytes().to_vec()).await
    }

    async fn put(&self, who: &str, path: &str, body: &Value) -> Out {
        let headers = vec![("content-type", "application/json".to_string())];
        let body = body.to_string().into_bytes();
        send(self.st.clone(), "PUT", format!("/act/{path}"), who.to_string(), headers, body).await
    }

    async fn must_put(&self, who: &str, path: &str, body: &Value) {
        let r = self.put(who, path, body).await;
        assert!(r.status.is_success(), "[{}] control: PUT {path}: {} {}", self.name, r.status, r.text);
    }

    /// Calls `verb` on `path` as `who`. The task owns what it needs, so a test can act while it runs.
    fn call(
        &self,
        who: &str,
        path: &str,
        verb: &str,
        scope: Option<&str>,
        body: String,
    ) -> tokio::task::JoinHandle<Out> {
        let mut headers = vec![("content-type", "text/plain".to_string())];
        if let Some(s) = scope {
            headers.push(("restact-write-scope", s.to_string()));
        }
        let uri = format!("/act/{path}:{verb}");
        tokio::spawn(send(self.st.clone(), "POST", uri, who.to_string(), headers, body.into_bytes()))
    }

    async fn run_on(&self, who: &str, path: &str, verb: &str, ops: Vec<Value>) -> Vec<String> {
        lines(self.call(who, path, verb, None, Value::from(ops).to_string()).await.expect("call"))
    }

    async fn run(&self, who: &str, verb: &str, ops: Vec<Value>) -> Vec<String> {
        self.run_on(who, &self.path("home"), verb, ops).await
    }

    /// Whether a call is held at `flag`: `meet` wrote to it, the native `pause` holds it, or `PAUSE` logged it.
    fn paused(&self, flag: &str) -> bool {
        let logged = || {
            let text = self.log.as_ref().and_then(|p| std::fs::read(p).ok()).unwrap_or_default();
            String::from_utf8_lossy(&text).contains(&format!("{PAUSED}{flag}"))
        };
        self.stored(flag).contains_key("started") || self.gate.holds(flag) || logged()
    }

    /// Runs `ops` and then holds the call until `change` is done, so the change lands while the call is in flight. The
    /// steps run in order, so what `ops` published was judged before the change.
    async fn held(
        &self,
        who: &str,
        path: &str,
        verb: &str,
        mut ops: Vec<Value>,
        change: impl Future<Output = ()>,
    ) -> Vec<String> {
        let flag = self.path(&uniq("flag"));
        self.must_put(who, &flag, &readable_by(&["public"])).await;
        let pause = if verb.starts_with("http") { "home:pause" } else { "home:meet" };
        ops.push(compose(&self.path(pause), &flag));
        let running = self.call(who, path, verb, None, Value::from(ops).to_string());
        // The verb's wall limit starts when it runs, so the wait before that is the call's own and has a wide bound.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let mut met = false;
        while !met && !running.is_finished() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
            met = self.paused(&flag);
        }
        if !met {
            let text =
                if running.is_finished() { running.await.expect("call").text } else { "still running".to_string() };
            panic!("[{}] control: {verb} never reached the meeting: {text}", self.name);
        }
        change.await;
        let in_flight = !running.is_finished();
        let mut attrs = self.stored(&flag);
        attrs.insert("go".to_string(), "1".into());
        self.store.put_attrs(&flag, &attrs).expect("store write");
        self.gate.release(&flag);
        assert!(in_flight, "[{}] control: {verb} still runs after the change", self.name);
        let out = lines(running.await.expect("call"));
        assert_eq!(out.last().map(String::as_str), Some("met"), "[{}] control: {verb} was held: {out:?}", self.name);
        out
    }

    fn stored(&self, path: &str) -> Attrs {
        self.store.get_attrs(path).expect("store read")
    }

    /// How many `onChange` events the server has kept on `topic`.
    fn changes(&self, topic: &str) -> usize {
        let (ring, _live) = self.bus.subscribe(topic, 0);
        ring.iter().filter(|e| e.name == "onChange").count()
    }

    /// What a reader who resumes `topic` after `cursor` is sent, up to an event whose data holds `until`.
    async fn replay(&self, topic: &str, cursor: u64, until: &str) -> Stream {
        let (alice, bob, op) = (token("alice"), token("bob"), token("op"));
        let fx = Fx { st: self.st.clone(), root: self.tag.clone(), alice, bob, op };
        fx.sse(&fx.bob, topic, Cur::After(cursor), until).await
    }

    /// The names of the retained events verbs published on `topic`.
    fn events(&self, topic: &str) -> Vec<String> {
        let (ring, _live) = self.bus.subscribe(topic, 0);
        ring.into_iter().map(|e| e.name.to_string()).filter(|n| !n.starts_with("on")).collect()
    }

    fn has(&self, topic: &str, name: &str) -> bool {
        self.events(topic).iter().any(|n| n == name)
    }

    /// Publishes an event of the test's own and returns its sequence number.
    fn tick(&self) -> u64 {
        self.bus.publish(&self.path("clock"), "tick", "{}").seq
    }

    async fn subscribe(&self, who: &str, topic: &str, target: &str) {
        let headers = vec![("content-type", "application/json".to_string())];
        let body = json!({"topic": topic, "target": target}).to_string().into_bytes();
        let uri = "/act/subscriptions".to_string();
        let r = send(self.st.clone(), "POST", uri, who.to_string(), headers, body).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] control: subscribe to {topic}: {}", self.name, r.text);
    }

    /// Hands the subscriptions what the bus sent since the last call, as the delivery loop does, and waits for the
    /// firings.
    async fn deliver(&self, tap: &mut tokio::sync::broadcast::Receiver<Event>) {
        let mut sent = Vec::new();
        while let Ok(ev) = tap.try_recv() {
            sent.push(ev);
        }
        for ev in &sent {
            crate::registrations::deliver_event(&self.st, ev).await;
        }
        self.st.regs.firings_idle().await;
    }
}

/// The step results of a call, or its status and body where it failed.
fn lines(out: Out) -> Vec<String> {
    match serde_json::from_str::<Vec<String>>(&out.text) {
        Ok(v) if out.status == StatusCode::OK => v,
        _ => vec![format!("{} {}", out.status.as_u16(), out.text)],
    }
}

fn first(lines: &[String]) -> &str {
    lines.first().map_or("", String::as_str)
}

fn live_names(live: &mut crate::events::LiveReceiver) -> Vec<String> {
    let mut names = Vec::new();
    while let Ok(ev) = live.try_recv() {
        names.push(ev.name.to_string());
    }
    names
}

/// Fails once with every line collected.
fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} failed:\n  {}", failures.len(), failures.join("\n  "));
}

fn check(bad: &mut Vec<String>, ok: bool, what: impl FnOnce() -> String) {
    if !ok {
        bad.push(what());
    }
}

// ---- an object the call creates ---------------------------------------------------------------------

/// D6: an object a frame is creating belongs to the frame's principal, for that frame only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_may_publish_to_an_object_it_creates_and_a_composed_child_may_not() {
    let mut bad = Vec::new();
    for atomic in [false, true] {
        let Some((_stores, all)) = worlds(Cfg { atomic, ..PLAIN }).await else { return };
        for w in &all {
            let at = format!("[{} atomic={atomic}]", w.name);
            let room = w.path("room");
            w.must_put("ops", &room, &readable_by(&["public"])).await;
            for (say, forge) in [("say", "forge"), ("httpsay", "httpforge")] {
                let bound = w.path(&format!("bound-{say}"));
                let got = w.run_on("mia", &bound, say, vec![set("k", "v"), publish(&bound, "note")]).await;
                assert_eq!(got, ["ok", "ok"], "{at} control: {say}: a bound set, then a publish");
                assert!(!w.stored(&bound).is_empty(), "{at} control: {say} stored the object");
                // An event sent before the save has no reader, so only the ones that wait are looked for.
                if w.process || atomic || say == "httpsay" {
                    assert!(w.has(&bound, "note"), "{at} control: {say} kept the event");
                }

                let other = w.path(&format!("other-{say}"));
                let got = w.run("mia", say, vec![set_at(&other, "k", "v"), publish(&other, "note")]).await;
                assert_eq!(got, ["ok", "ok"], "{at} control: {say}: a set-at, then a publish");
                assert!(!w.stored(&other).is_empty(), "{at} control: {say} stored the other object");

                // An HTTP verb composes functions only, and a function publishes nothing.
                if say == "say" {
                    let parent = w.path(&format!("parent-{say}"));
                    let child = compose(&w.path("home:child"), &json!([publish(&parent, "early")]).to_string());
                    let got = w.run_on("mia", &parent, say, vec![set("k", "v"), child.clone()]).await;
                    let refused = json!([CLOSED]).to_string();
                    check(&mut bad, got == ["ok", refused.as_str()], || {
                        format!("{at} {say}: a child published to its parent's unsaved object: {got:?}")
                    });
                    check(&mut bad, !w.has(&parent, "early"), || format!("{at} {say}: the child's event was kept"));
                    let got = w.run_on("mia", &parent, say, vec![child]).await;
                    assert_eq!(
                        got,
                        [r#"["ok"]"#],
                        "{at} control: {say}: the child publishes once the object is stored"
                    );
                }

                let got = w.run("mal", forge, vec![publish(&room, "forged")]).await;
                check(&mut bad, got == [CLOSED], || format!("{at} {forge}: a publish to another's room: {got:?}"));
                check(&mut bad, !w.has(&room, "forged"), || format!("{at} {forge}: the refused event was kept"));
            }
        }
    }
    report(bad);
}

/// An event that waited for the commit is not sent when that commit deletes its object. An HTTP verb's events wait at
/// both levels, a plain verb's at atomic-invocation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_held_event_of_an_object_the_same_call_deletes_is_not_sent() {
    for atomic in [false, true] {
        let Some((_stores, all)) = worlds(Cfg { atomic, ..PLAIN }).await else { return };
        for w in &all {
            for say in ["say", "httpsay"] {
                let at = format!("[{} atomic={atomic}] {say}", w.name);
                let (gone, kept) = (w.path(&format!("gone-{say}")), w.path(&format!("kept-{say}")));
                for p in [&gone, &kept] {
                    w.must_put("mia", p, &readable_by(&["public"])).await;
                }
                let (_ring, mut live) = w.bus.subscribe(&gone, 0);
                let ops = vec![publish(&gone, "note"), publish(&kept, "note"), delete_at(&gone)];
                assert_eq!(w.run("mia", say, ops).await, ["ok", "ok", "ok"], "{at}");
                assert!(w.stored(&gone).is_empty(), "{at} control: the object is deleted");
                assert!(w.has(&kept, "note"), "{at} control: the other object's event is sent");
                let want: &[&str] = if atomic || say == "httpsay" { &["onDelete"] } else { &["note", "onDelete"] };
                assert_eq!(live_names(&mut live), want, "{at}");
            }
        }
    }
}

/// `mia` creates an object and publishes to it, and `rival` stores the object before the call commits.
async fn overtaken(w: &World, verb: &str, bad: &mut Vec<String>) {
    // The same step by mia herself is the control: the stored record is hers, so the event goes out.
    for (rival, kept) in [("mia", true), ("zoe", false)] {
        let path = w.path(&format!("race-{verb}-{rival}"));
        // Written straight to the store, as another node would, without the replay mark that would withhold the event
        // by itself.
        let policy = json!({"read": ["public"], "write": ["public"], "delete": ["owner"]}).to_string();
        let row: Attrs = [("$owner", rival), ("$policy", policy.as_str()), ("k", "theirs")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .collect();
        let ops = vec![set("k", "v"), publish(&path, "note")];
        let store_first = async {
            assert!(w.stored(&path).is_empty(), "[{}] control: {verb} has not stored the object yet", w.name);
            w.store.put_attrs(&path, &row).expect("store write");
        };
        let got = w.held("mia", &path, verb, ops, store_first).await;
        assert_eq!(got, ["ok", "ok", "met"], "[{}] control: {verb}: the object was the call's own", w.name);
        assert_eq!(w.stored(&path)["$owner"], rival, "[{}] control: the stored record stands", w.name);
        if kept {
            assert!(w.has(&path, "note"), "[{}] control: {verb}: the event of an object {rival} owns", w.name);
        } else {
            check(bad, !w.has(&path, "note"), || {
                format!("[{}] {verb}: an event was kept on an object {rival} stored first", w.name)
            });
        }
    }
}

/// D6 and D9: the event waited for the commit, and the record stored by then decides.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_held_for_an_object_another_principal_stored_first_is_dropped() {
    let Some((_stores, all)) = local(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        overtaken(w, "httpsay", &mut bad).await;
    }
    report(bad);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_event_held_for_an_object_another_principal_stored_first_is_dropped_under_isolation() {
    let Some(w) = isolated(PLAIN).await else { return };
    let mut bad = Vec::new();
    for verb in ["say", "httpsay"] {
        overtaken(&w, verb, &mut bad).await;
    }
    report(bad);
}

// ---- no trace ---------------------------------------------------------------------------------------

/// D7: a refused publish leaves the ring, the sequence, live streams, subscriptions and their minimum gap as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_publish_leaves_no_trace() {
    let Some((_stores, all)) = worlds(Cfg { gap_ms: LONG_GAP_MS, ..PLAIN }).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let at = format!("[{}]", w.name);
        w.deploy("bob", "note", "text/javascript", "", NOTE).await;
        for (forge, say) in [("forge", "say"), ("httpforge", "httpsay")] {
            let room = w.path(&format!("room-{forge}"));
            let tally = w.path(&format!("tally-{forge}"));
            w.must_put("ops", &room, &readable_by(&["public"])).await;
            w.must_put("bob", &tally, &readable_by(&["public"])).await;
            w.subscribe("bob", &room, &format!("{tally}:note")).await;
            let seen = || w.stored(&tally).get("seen").and_then(Value::as_str).unwrap_or("").to_string();
            let mut tap = w.bus.tap_subscribe();
            let (_, mut live) = w.bus.subscribe(&room, 0);

            // An isolated run and an HTTP verb each take one number for the run itself (ADR-0158 D7, ADR-0161 D10), so
            // the measure is an idle run.
            let start = w.tick();
            assert_eq!(w.run("mal", forge, vec![]).await, Vec::<String>::new(), "{at} control: {forge} runs");
            let idle = w.tick() - start;
            // The second tick takes one too.
            let own = 1 + u64::from(w.process || forge == "httpforge");
            assert_eq!(idle, own, "{at} control: {forge}: what an idle run takes");

            let start = w.tick();
            let got = w.run("mal", forge, vec![publish(&room, "forged")]).await;
            let taken = w.tick() - start;
            check(&mut bad, got == [CLOSED], || format!("{at} {forge}: the answer: {got:?}"));
            check(&mut bad, taken == idle, || {
                format!("{at} {forge}: a refused event took sequence numbers: {taken}, an idle run {idle}")
            });
            check(&mut bad, w.events(&room).is_empty(), || format!("{at} {forge}: the ring: {:?}", w.events(&room)));
            let names = live_names(&mut live);
            check(&mut bad, names.is_empty(), || format!("{at} {forge}: a live stream was sent {names:?}"));
            w.deliver(&mut tap).await;
            check(&mut bad, seen().is_empty(), || format!("{at} {forge}: a subscription fired for {:?}", seen()));

            let start = w.tick();
            let got = w.run("mal", say, vec![publish(&room, "real")]).await;
            assert_eq!(got, ["ok"], "{at} control: {say}: the room owner's code publishes");
            assert_eq!(w.tick() - start, idle + 1, "{at} control: {say}: a kept event takes one sequence number");
            assert!(w.has(&room, "real"), "{at} control: {say}: the event is kept");
            assert!(live_names(&mut live).iter().any(|n| n == "real"), "{at} control: the stream is live");
            w.deliver(&mut tap).await;
            assert!(!seen().is_empty(), "{at} control: the subscription fires");
            check(&mut bad, seen() == "real,", || {
                format!("{at} {forge}: the refused event held up the next one: fired for {:?}", seen())
            });
        }
    }
    report(bad);
}

/// D7: a refused publish is not charged to the invocation's event total.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_publish_is_not_charged_to_the_event_total() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let (room, mine) = (w.path("room"), w.path("mine"));
        w.must_put("ops", &room, &readable_by(&["public"])).await;
        w.must_put("mal", &mine, &readable_by(&["public"])).await;
        for forge in ["forge", "httpforge"] {
            let got = w.run("mal", forge, vec![flood(&mine)]).await;
            assert!(
                first(&got).starts_with("payload-too-large|"),
                "[{}] control: {forge}: admitted events reach the total: {got:?}",
                w.name
            );
            let got = w.run("mal", forge, vec![flood(&room), publish(&mine, "after")]).await;
            check(&mut bad, got == [CLOSED, "ok"], || format!("[{}] {forge}: {got:?}", w.name));
            check(&mut bad, w.events(&room).is_empty(), || format!("[{}] {forge}: refused events were kept", w.name));
        }
    }
    report(bad);
}

// ---- answers ----------------------------------------------------------------------------------------

/// What `mal`'s own code is told about `topic`: caught in the verb, and as the response of a verb that does not catch
/// it. The topic's own path is blanked, so two topics can be compared.
async fn told(w: &World, forge: &str, topic: &str) -> (String, String) {
    let caught = w.run("mal", forge, vec![publish(topic, "forged")]).await;
    let ops = json!([raw(topic, "forged")]).to_string();
    let thrown = w.call("mal", &w.path("home"), forge, None, ops).await.expect("call");
    let blank = |s: &str| s.replace(topic, "<topic>");
    (blank(first(&caught)), format!("{} {}", thrown.status.as_u16(), blank(&thrown.text)))
}

/// D8: a reader is told it may not publish; a caller who may not read is told what an empty path answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_publish_tells_a_non_reader_only_what_an_empty_path_would() {
    let mut bad = Vec::new();
    for inherit in [false, true] {
        let Some((_stores, all)) = worlds(Cfg { inherit, ..PLAIN }).await else { return };
        for w in &all {
            let at = format!("[{} inherit={inherit}]", w.name);
            let anchor = |read: &str| {
                let policy = json!({"inherit": true, "read": [read], "write": ["owner"], "delete": ["owner"]});
                json!({ "$policy": policy })
            };
            // (what, hidden object, empty path, how the shared answer starts)
            let mut pairs = vec![("no anchor", w.path("h1"), w.path("h2"), "forbidden|")];
            w.must_put("ops", &w.path("h1"), &readable_by(&["owner"])).await;
            let mut readable = vec![w.path("room")];
            w.must_put("ops", &w.path("room"), &readable_by(&["public"])).await;
            if inherit {
                w.must_put("ops", &w.path("box"), &anchor("owner")).await;
                w.must_put("ops", &w.path("box/h1"), &json!({"k": "v"})).await;
                w.must_put("ops", &w.path("box/room"), &readable_by(&["public"])).await;
                w.must_put("ops", &w.path("hall"), &anchor("public")).await;
                w.must_put("ops", &w.path("hall/h1"), &readable_by(&["owner"])).await;
                pairs.push(("a closed anchor", w.path("box/h1"), w.path("box/h2"), "not-found|"));
                pairs.push(("a readable anchor", w.path("hall/h1"), w.path("hall/h2"), CLOSED));
                readable.push(w.path("box/room"));
            }
            for forge in ["forge", "httpforge"] {
                for topic in &readable {
                    let (caught, thrown) = told(w, forge, topic).await;
                    check(&mut bad, caught == CLOSED, || format!("{at} {forge}: a reader of {topic}: {caught}"));
                    let whole = thrown.starts_with("403 ") && thrown.contains("may not publish to this topic");
                    check(&mut bad, whole, || format!("{at} {forge}: a reader of {topic}: {thrown}"));
                    check(&mut bad, !w.has(topic, "forged"), || format!("{at} {forge}: {topic} kept the event"));
                }
                for (what, hidden, empty, start) in &pairs {
                    let (h, e) = (told(w, forge, hidden).await, told(w, forge, empty).await);
                    check(&mut bad, h == e, || format!("{at} {forge}: {what}: hidden {h:?}, empty {e:?}"));
                    check(&mut bad, h.0.starts_with(start), || format!("{at} {forge}: {what}: hidden: {}", h.0));
                    for topic in [hidden, empty] {
                        check(&mut bad, !w.has(topic, "forged"), || format!("{at} {forge}: {topic} kept the event"));
                    }
                }
            }
            for topic in readable.iter().chain(pairs.iter().map(|p| &p.1)) {
                let got = w.run("mia", "say", vec![publish(topic, "real")]).await;
                assert_eq!(got, ["ok"], "{at} control: the owner's code publishes to {topic}");
                assert!(w.has(topic, "real"), "{at} control: {topic} kept it");
            }
        }
    }
    report(bad);
}

/// D8: where the host's default would admit the publish at an empty path, a non-reader is told the object is not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_an_empty_path_would_not_give_reads_as_not_found() {
    let Some((_stores, all)) = worlds(Cfg { default: Some("public"), ..PLAIN }).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let (hidden, room, empty) = (w.path("hidden"), w.path("room"), w.path("empty"));
        let policy = json!({"read": ["owner"], "write": ["owner"], "delete": ["owner"], "publish": ["owner"]});
        w.must_put("ops", &hidden, &json!({"k": "v", "$policy": policy})).await;
        w.must_put("ops", &room, &with_list(&["owner"])).await;
        for forge in ["forge", "httpforge"] {
            let at = format!("[{}] {forge}", w.name);
            let got = w.run("mal", forge, vec![publish(&empty, "forged")]).await;
            assert_eq!(got, ["ok"], "{at} control: the default admits everyone at an empty path");
            let got = w.run("mal", forge, vec![publish(&hidden, "forged")]).await;
            check(&mut bad, first(&got).starts_with("not-found|"), || format!("{at}: a hidden object: {got:?}"));
            let got = w.run("mal", forge, vec![publish(&room, "forged")]).await;
            check(&mut bad, got == [CLOSED], || format!("{at}: a readable object: {got:?}"));
            for topic in [&hidden, &room] {
                check(&mut bad, !w.has(topic, "forged"), || format!("{at}: {topic} kept the event"));
            }
        }
        let got = w.run("ops", "say", vec![publish(&hidden, "real")]).await;
        assert_eq!(got, ["ok"], "[{}] control: the owner publishes to the hidden object", w.name);
        assert!(w.has(&hidden, "real"), "[{}] control: the event is kept", w.name);
    }
    report(bad);
}

/// D8: a list that cannot be read is neither open nor the default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_policy_that_cannot_be_judged_answers_unavailable() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let (room, broken) = (w.path("room"), w.path("broken"));
        w.must_put("ops", &room, &readable_by(&["public"])).await;
        let row: Attrs = [("$owner", "ops"), ("$policy", "{not json"), ("k", "v")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .collect();
        w.store.put_attrs(&broken, &row).expect("store write");
        for (who, verb) in [("mal", "forge"), ("mal", "httpforge"), ("ops", "say")] {
            let got = w.run(who, verb, vec![publish(&broken, "blind")]).await;
            check(&mut bad, first(&got).starts_with("unavailable|"), || {
                format!("[{}] {verb}: a malformed policy: {got:?}", w.name)
            });
        }
        check(&mut bad, !w.has(&broken, "blind"), || format!("[{}] a malformed policy let an event through", w.name));
        assert_eq!(w.run("mia", "say", vec![publish(&room, "real")]).await, ["ok"], "[{}] control", w.name);
        assert!(w.has(&room, "real"), "[{}] control: the event is kept", w.name);
    }
    report(bad);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_fault_at_the_check_answers_unavailable() {
    let Some((_stores, all)) = local(Cfg { fault: true, ..PLAIN }).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let fault = w.fault.as_ref().expect("a fault store");
        let room = w.path("room");
        w.must_put("ops", &room, &readable_by(&["public"])).await;
        for verb in ["say", "httpsay"] {
            let before = fault.injected();
            fault.fail_get_attrs(&room);
            let got = w.run("ops", verb, vec![publish(&room, "blind")]).await;
            let hit = fault.injected() > before;
            fault.heal();
            check(&mut bad, hit, || format!("[{}] {verb}: the publish did not read the topic's object", w.name));
            check(&mut bad, first(&got).starts_with("unavailable|"), || format!("[{}] {verb}: {got:?}", w.name));
            check(&mut bad, !w.has(&room, "blind"), || format!("[{}] {verb}: the event was kept", w.name));
            let got = w.run("ops", verb, vec![publish(&room, "real")]).await;
            assert_eq!(got, ["ok"], "[{}] control: {verb} publishes once the store answers", w.name);
        }
        assert!(w.has(&room, "real"), "[{}] control: the event is kept", w.name);
    }
    report(bad);
}

// ---- order ------------------------------------------------------------------------------------------

/// D7: the write scope, the topic and the name are judged before the list, and the list before the data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_list_is_judged_after_the_name_and_before_the_data() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let (room, mine) = (w.path("room"), w.path("mine"));
        w.must_put("ops", &room, &readable_by(&["public"])).await;
        w.must_put("mal", &mine, &readable_by(&["public"])).await;
        let big = format!(r#"{{"x":"{}"}}"#, "a".repeat(crate::events::max_event_data_bytes()));
        let out_of_scope = format!("forbidden|{}", crate::write_scope::REFUSAL);
        let inside = format!("\"{room}\"");
        for forge in ["forge", "httpforge"] {
            // Judged before the list, so a closed topic answers as an open one does.
            for (what, scope, step, start) in [
                ("no write scope", Some("none"), publish(&room, "forged"), out_of_scope.as_str()),
                ("a reserved name", None, publish(&room, "onChange"), "forbidden|this event name is reserved"),
                ("an empty name", None, publish(&room, ""), "invalid-input|"),
            ] {
                let ops = json!([step]).to_string();
                let got = lines(w.call("mal", &w.path("home"), forge, scope, ops).await.expect("call"));
                assert!(first(&got).starts_with(start), "[{}] control: {forge}: {what}: {got:?}", w.name);
            }
            for (what, scope, data, own) in [
                ("a topic in the write scope", Some(inside.as_str()), "{}", None),
                ("data that is no object", None, "[1]", Some("invalid-input|")),
                ("data that is too large", None, big.as_str(), Some("payload-too-large|")),
            ] {
                if let Some(start) = own {
                    let got = w.run("mal", forge, vec![publish_data(&mine, "note", data)]).await;
                    assert!(first(&got).starts_with(start), "[{}] control: {forge}: {what}: {got:?}", w.name);
                }
                let ops = json!([publish_data(&room, "forged", data)]).to_string();
                let got = lines(w.call("mal", &w.path("home"), forge, scope, ops).await.expect("call"));
                check(&mut bad, got == [CLOSED], || format!("[{}] {forge}: {what}: {got:?}", w.name));
            }
            check(&mut bad, w.events(&room).is_empty(), || format!("[{}] {forge}: the room kept an event", w.name));
            assert_eq!(w.run("mal", forge, vec![publish(&mine, "note")]).await, ["ok"], "[{}] control", w.name);
        }
        assert!(w.has(&mine, "note"), "[{}] control: the event is kept", w.name);
    }
    report(bad);
}

// ---- in flight --------------------------------------------------------------------------------------

/// The room's list is narrowed while the call holds its events.
async fn narrowed_in_flight(w: &World, verb: &str, bad: &mut Vec<String>) {
    let at = format!("[{} {verb}]", w.name);
    let (room, other) = (w.path(&format!("room-{verb}")), w.path(&format!("other-{verb}")));
    w.must_put("ops", &other, &readable_by(&["public"])).await;
    let got = w.run("mia", verb, vec![publish(&other, "before")]).await;
    assert_eq!(got, ["ok"], "{at} control: the default list admits the owner's code");
    assert!(w.has(&other, "before"), "{at} control: the event is kept");
    let r = w.put("ops", &room, &with_list(&["code:owner"])).await;
    if !r.status.is_success() {
        bad.push(format!("{at} a policy with a publish list was not stored: {} {}", r.status, r.text));
        return;
    }
    let (_, mut live) = w.bus.subscribe(&room, 0);
    let ops = vec![publish(&room, "held"), publish(&other, "held")];
    let owner_only = with_list(&["owner"]);
    let got = w.held("mia", &w.path("home"), verb, ops, w.must_put("ops", &room, &owner_only)).await;
    assert_eq!(got, ["ok", "ok", "met"], "{at} control: both events were admitted at the call");
    assert!(w.has(&other, "held"), "{at} control: a topic no change touched keeps its event");
    check(bad, !w.has(&room, "held"), || format!("{at} the event held across the change was kept"));
    let names = live_names(&mut live);
    check(bad, !names.iter().any(|n| n == "held"), || format!("{at} a stream was sent the event: {names:?}"));
    let gaps = names.iter().filter(|n| *n == "gap").count();
    check(bad, gaps == 1, || format!("{at} {gaps} gaps on the stream: {names:?}"));
    let got = w.run("mia", verb, vec![publish(&room, "after")]).await;
    check(bad, got == [CLOSED], || format!("{at} the narrowed list: {got:?}"));
}

/// D9: a policy change withholds what an HTTP verb still holds, with one gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_narrowed_while_an_http_verb_holds_events_withholds_them() {
    let Some((_stores, all)) = local(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        narrowed_in_flight(w, "httpsay", &mut bad).await;
    }
    report(bad);
}

/// D9: the same for what a worker has queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_narrowed_while_a_worker_runs_withholds_its_events() {
    let Some(w) = isolated(PLAIN).await else { return };
    let mut bad = Vec::new();
    for verb in ["say", "httpsay"] {
        narrowed_in_flight(&w, verb, &mut bad).await;
    }
    report(bad);
}

/// D9: a property only `publish` names decides the next publish and withholds nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_property_only_the_publish_list_names_withholds_nothing() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        for verb in ["forge", "httpforge"] {
            let at = format!("[{} {verb}]", w.name);
            let room = w.path(&format!("room-{verb}"));
            let mut body = with_list(&["code:owner", "prop:speaker"]);
            body["speaker"] = "mia".into();
            w.must_put("ops", &room, &body).await;
            let start = w.tick();
            let (_, mut live) = w.bus.subscribe(&room, 0);
            // The verb is a stranger's, so only the property admits what mia publishes through it.
            let ops = vec![publish_data(&room, "held", r#"{"m":"HELD"}"#)];
            let next = json!({"speaker": "zoe"});
            let got = w.held("mia", &w.path("home"), verb, ops, w.must_put("ops", &room, &next)).await;
            assert_eq!(got, ["ok", "met"], "{at} control: the speaker was admitted at the call");
            let row = w.stored(&room);
            assert_eq!(row["speaker"], "zoe", "{at} control: the property changed");
            assert!(row["$policy"].to_string().contains("prop:speaker"), "{at} control: the list did not");

            let got = w.run("mia", verb, vec![publish(&room, "after")]).await;
            check(&mut bad, got == [CLOSED], || format!("{at} the next publish: {got:?}"));
            check(&mut bad, !w.has(&room, "after"), || format!("{at} the refused event was kept"));
            check(&mut bad, w.has(&room, "held"), || format!("{at} the event held across the change was dropped"));
            let names = live_names(&mut live);
            let whole = names.iter().any(|n| n == "held") && !names.iter().any(|n| n == "gap");
            check(&mut bad, whole, || format!("{at} the stream was sent {names:?}"));

            let last = publish_data(&room, "last", r#"{"m":"LAST"}"#);
            assert_eq!(w.run("mia", "say", vec![last]).await, ["ok"], "{at} control: the owner's code publishes");
            let replay = w.replay(&room, start, "LAST").await;
            assert!(replay.has("LAST"), "{at} control: the replay reaches the end: {}", replay.status);
            let whole = replay.has("HELD") && replay.gaps().is_empty();
            check(&mut bad, whole, || format!("{at} the replay is not whole: {}", replay.text));
        }
    }
    report(bad);
}

/// D9: the server's own events are not subject to the list, so a writer it refuses still causes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_servers_own_events_reach_a_topic_whose_list_refuses_the_writer() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let room = w.path("room");
        let policy = json!({"read": ["public"], "write": ["public"], "delete": ["owner"], "publish": ["owner"]});
        w.must_put("ops", &room, &json!({"k": "v", "$policy": policy})).await;
        let before = w.changes(&room);
        w.must_put("mal", &room, &json!({"k": "put"})).await;
        let kept = w.changes(&room) - before;
        check(&mut bad, kept == 1, || format!("[{}] a write by request: {kept} onChange events", w.name));
        for forge in ["forge", "httpforge"] {
            let at = format!("[{}] {forge}", w.name);
            let before = w.changes(&room);
            let got = w.run("mal", forge, vec![set_at(&room, "k", forge), publish(&room, "forged")]).await;
            assert_eq!(first(&got), "ok", "{at} control: the write is admitted: {got:?}");
            assert_eq!(w.stored(&room)["k"], forge, "{at} control: the write is stored");
            check(&mut bad, got == ["ok", CLOSED], || format!("{at}: the writer's own event: {got:?}"));
            check(&mut bad, !w.has(&room, "forged"), || format!("{at}: the writer's own event was kept"));
            let kept = w.changes(&room) - before;
            check(&mut bad, kept == 1, || format!("{at}: a write by a verb: {kept} onChange events"));
        }
    }
    report(bad);
}

// ---- eventing off -----------------------------------------------------------------------------------

/// D10: with eventing off there is no list to judge: no feature token, no verb that requires it, no store read, and a
/// publish that does nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_eventing_off_a_publish_judges_no_list() {
    let mut bad = Vec::new();
    for events in [true, false] {
        let Some((_stores, all)) = worlds(Cfg { events, fault: true, ..PLAIN }).await else { return };
        for w in &all {
            let at = format!("[{} events={events}]", w.name);
            let room = w.path("room");
            w.must_put("ops", &room, &readable_by(&["public"])).await;
            let listed = crate::discovery::advertised_features(&w.st).contains(FEATURE);
            check(&mut bad, listed == events, || format!("{at} the feature token is listed: {listed}"));
            let requires = format!("&requires={FEATURE}");
            let r = w.try_deploy("ops", "needs", "text/javascript", &requires, STEPS).await;
            let want = if events { StatusCode::CREATED } else { StatusCode::NOT_IMPLEMENTED };
            check(&mut bad, r.status == want, || format!("{at} a verb that requires it: {} {}", r.status, r.text));
            for forge in ["forge", "httpforge"] {
                let reads = || w.fault.as_ref().map_or(0, |f| f.get_attrs_log().iter().filter(|p| **p == room).count());
                let before = reads();
                let got = w.run("mal", forge, vec![publish(&room, "forged")]).await;
                let read = reads() - before;
                if events {
                    check(&mut bad, got == [CLOSED], || format!("{at} {forge}: {got:?}"));
                    check(&mut bad, w.fault.is_none() || read > 0, || format!("{at} {forge}: the list was not read"));
                } else {
                    check(&mut bad, got == ["ok"], || format!("{at} {forge}: {got:?}"));
                    check(&mut bad, read == 0, || format!("{at} {forge}: read the topic's object {read} times"));
                }
                check(&mut bad, !w.has(&room, "forged"), || format!("{at} {forge}: the event was kept"));
            }
            if events {
                assert_eq!(w.run("mia", "say", vec![publish(&room, "real")]).await, ["ok"], "{at} control");
                assert!(w.has(&room, "real"), "{at} control: the event is kept");
            }
        }
    }
    report(bad);
}

// ---- an application's rooms, inboxes and subscribed verbs -------------------------------------------

/// A member's verb forges what the application's verbs say. It sees the refusal in JavaScript and in Python, and a
/// reader who replays the room finds nothing of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_members_verb_cannot_forge_a_rooms_events() {
    let Some((_stores, all)) = worlds(Cfg { py: true, ..PLAIN }).await else { return };
    let has_py = runner(PY_RUNNER, Artifact::Py).is_some();
    let mut bad = Vec::new();
    for w in &all {
        let at = format!("[{}]", w.name);
        let room = w.path("room");
        w.must_put("ops", &room, &readable_by(&["public"])).await;
        w.deploy("mia", "mine", "text/javascript", "", STEPS).await;
        if has_py {
            w.deploy("mia", "minepy", "text/x-python", "", PY_FORGE).await;
        }
        let start = w.tick();
        for name in ["message", "arrival"] {
            let got = w.run("mia", "mine", vec![publish_data(&room, name, r#"{"m":"FORGED"}"#)]).await;
            check(&mut bad, got == [CLOSED], || format!("{at} JavaScript forges {name}: {got:?}"));
            if has_py {
                let input = format!("{room}|{name}");
                let got = w.call("mia", &w.path("home"), "minepy", None, input).await.expect("call");
                let caught =
                    got.status == StatusCode::OK && got.text.starts_with("caught:") && got.text.contains(CLOSED);
                check(&mut bad, caught, || format!("{at} Python forges {name}: {} {}", got.status, got.text));
            }
        }
        let real = publish_data(&room, "message", r#"{"m":"REAL"}"#);
        assert_eq!(w.run("mia", "say", vec![real]).await, ["ok"], "{at} control: through the application's verb");
        let replay = w.replay(&room, start, "REAL").await;
        assert!(replay.text.contains("REAL"), "{at} control: the replay holds the real message: {}", replay.status);
        let kept = replay.text.matches("event: message").count() + replay.text.matches("event: arrival").count();
        check(&mut bad, kept == 1, || format!("{at} the replay holds {kept} events, not the real one alone"));
    }
    report(bad);
}

/// Another member's inbox is closed to a member's own code, which is not told more than that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_members_verb_cannot_put_a_message_in_anothers_inbox() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let inbox = w.path("inbox");
        w.must_put("ops", &inbox, &readable_by(&["sub:ann"])).await;
        w.deploy("mia", "mine", "text/javascript", "", STEPS).await;
        let got = w.run("mia", "mine", vec![publish(&inbox, "forged")]).await;
        check(&mut bad, first(&got).starts_with("forbidden|"), || format!("[{}] {got:?}", w.name));
        check(&mut bad, !w.has(&inbox, "forged"), || format!("[{}] the inbox kept the message", w.name));
        let got = w.run("mia", "say", vec![publish(&inbox, "letter")]).await;
        assert_eq!(got, ["ok"], "[{}] control: the application's verb delivers for the member", w.name);
        assert!(w.has(&inbox, "letter"), "[{}] control: the inbox keeps it", w.name);
    }
    report(bad);
}

/// A subscribed verb that repeats events with its owner's authority does not run for a forged one, and its next real
/// event is not held up by the minimum gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscribed_verb_does_not_repeat_a_forged_event() {
    let Some((_stores, all)) = worlds(Cfg { gap_ms: LONG_GAP_MS, ..PLAIN }).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let at = format!("[{}]", w.name);
        let (feed, wall) = (w.path("feed"), w.path("wall"));
        w.must_put("ops", &feed, &readable_by(&["public"])).await;
        w.must_put("ops", &wall, &readable_by(&["public"])).await;
        let repeat = format!(
            r#"function invoke(i) {{ publish("{wall}", "after-" + JSON.parse(i).event, "{{}}"); return "ok"; }}"#
        );
        w.deploy("ops", "repeat", "text/javascript", "", &repeat).await;
        w.deploy("mia", "mine", "text/javascript", "", STEPS).await;
        w.subscribe("ops", &feed, &format!("{feed}:repeat")).await;
        let mut tap = w.bus.tap_subscribe();

        let got = w.run("mia", "mine", vec![publish(&feed, "forged")]).await;
        check(&mut bad, got == [CLOSED], || format!("{at} the forged event: {got:?}"));
        w.deliver(&mut tap).await;
        check(&mut bad, w.events(&wall).is_empty(), || format!("{at} the verb repeated it: {:?}", w.events(&wall)));

        assert_eq!(w.run("mia", "say", vec![publish(&feed, "real")]).await, ["ok"], "{at} control: a real event");
        w.deliver(&mut tap).await;
        let got = w.events(&wall);
        assert!(!got.is_empty(), "{at} control: the subscribed verb runs");
        check(&mut bad, got == ["after-real"], || format!("{at} the wall holds {got:?}"));
    }
    report(bad);
}

/// An object made by an earlier request belongs to the member who made it, whoever wrote the verb that made it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_publishes_to_an_object_made_moments_before() {
    let Some((_stores, all)) = worlds(PLAIN).await else { return };
    let mut bad = Vec::new();
    for w in &all {
        let (by_put, by_verb) = (w.path("by-put"), w.path("by-verb"));
        w.must_put("mia", &by_put, &json!({"k": "v"})).await;
        let got = w.run("mia", "say", vec![set_at(&by_verb, "k", "v")]).await;
        assert_eq!(got, ["ok"], "[{}] control: the application's verb makes an object for mia", w.name);
        for topic in [&by_put, &by_verb] {
            for verb in ["say", "httpsay"] {
                let got = w.run("mia", verb, vec![publish(topic, "opened")]).await;
                assert_eq!(got, ["ok"], "[{}] control: {verb}: mia publishes to {topic}", w.name);
            }
            assert!(w.has(topic, "opened"), "[{}] control: {topic} keeps the event", w.name);
            let got = w.run("mal", "forge", vec![publish(topic, "forged")]).await;
            check(&mut bad, first(&got).starts_with("forbidden|"), || {
                format!("[{}] a stranger publishes to {topic}: {got:?}", w.name)
            });
            check(&mut bad, !w.has(topic, "forged"), || format!("[{}] {topic} kept the forged event", w.name));
        }
    }
    report(bad);
}
