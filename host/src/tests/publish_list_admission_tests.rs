//! Which publishes the `publish` list of an object's `$policy` admits (ADR-0223 D2 to D6): without a list, by a
//! principal entry, by a `code:` entry, by an entry object, and at a path where nothing is stored.
//!
//! Every case looks at the verb's answer and at what the topic's ring holds: an event that was kept although the verb
//! got an error is a failure too. Every table holds a publish that needs no list and is admitted, so a red run is not a
//! dead harness.
//!
//! The rigs are every store of `grants_tests::backends()` in process, and a filesystem store behind `ProcessExecutor`
//! with the real host binary as the worker. The verbs are JavaScript: without the runner artifact a test skips with a
//! note, and fails under `RESTACT_REQUIRE_JS=1`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::events::{Event, EventBus};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{now_unix, FsStore, Store};
use crate::tests::delegation_stamp_tests::host_binary;
use crate::tests::grants_exchange_tests::{ok, xchg, ACCESS_TYPE};
use crate::tests::grants_tests::{
    backends, call, code, create, token, token_with, uniq, Backend, Resp, Scratch, SECRET,
};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const DEFAULT_VAR: &str = "RESTACT_EVENT_PUBLISH_DEFAULT";
/// What a verb reads when the list refuses its publish and its principal may read the object (D8).
const REFUSED: &str = "forbidden|may not publish to this topic";
/// The topic every run publishes on last, open to everyone.
const END: &str = "end";

// ---- verb sources -----------------------------------------------------------------------------------

/// Publishes `name` on `topic`, both from its input, and returns "ok" or "code|detail". Its last publish is the same
/// name on `end`, a topic open to everyone: see [`Rig::kept`].
const SAY: &str = r#"function invoke(i){ var a=JSON.parse(i), r="ok";
  try { publish(a.topic, a.name, "{}"); }
  catch(e) { r=String(e.message).split("\x01").slice(2).join("|") || "error "+e.message; }
  publish(a.end, a.name, "{}"); return r; }"#;

/// As [`SAY`], after setting `speaker` on the bound object in the same call.
const TAKE: &str = r#"function invoke(i){ var a=JSON.parse(i), r="ok"; obj.set("speaker", a.speaker);
  try { publish(a.topic, a.name, "{}"); }
  catch(e) { r=String(e.message).split("\x01").slice(2).join("|") || "error "+e.message; }
  publish(a.end, a.name, "{}"); return r; }"#;

/// Publishes on every topic of a fixed list and last on the end topic, keeps the answers by topic on a mark object where
/// one is named, and returns them: a hook, a schedule and a subscription have no caller to answer.
const EACH: &str = r#"function invoke(i){ var t=@TOPICS@, mark=@MARK@, r={};
  for (var k=0; k<t.length; k++) {
    try { publish(t[k], @NAME@, "{}"); r[t[k]]="ok"; }
    catch(e) { r[t[k]]=String(e.message).split("\x01").slice(2).join("|") || "error "+e.message; }
  }
  publish(@END@, @NAME@, "{}");
  var out=JSON.stringify(r); if (mark) { obj.setAt(mark, "answers", out); } return out; }"#;

fn each_src(topics: &[String], end: &str, name: &str, mark: Option<&str>) -> String {
    EACH.replace("@TOPICS@", &json!(topics).to_string())
        .replace("@END@", &json!(end).to_string())
        .replace("@NAME@", &json!(name).to_string())
        .replace("@MARK@", &json!(mark).to_string())
}

/// Hands its input to one fixed verb and returns that verb's answer.
fn compose_src(route: &str) -> String {
    format!(r#"function invoke(i){{ return compose("{route}", i); }}"#)
}

/// [`SAY`] as other bytes, so a save changes the code.
fn say_again(label: &str) -> String {
    format!("{SAY}\n// {label}\n")
}

// ---- rig --------------------------------------------------------------------------------------------

#[derive(Default)]
struct Cfg {
    inherit: bool,
    /// The host's default list as its variable spells it, `{ops}` standing for the subject that deploys.
    default: Option<&'static str>,
}

/// Who sends a request. `open` sends it to the door without authentication over the same store and executor.
struct Person {
    sub: String,
    tok: Option<String>,
    open: bool,
}

impl Person {
    fn new(prefix: &str) -> Person {
        let sub = uniq(prefix);
        Person { tok: Some(token(&sub)), sub, open: false }
    }

    fn nobody(open: bool) -> Person {
        Person { sub: "anonymous".into(), tok: None, open }
    }
}

struct Rig {
    name: String,
    tag: String,
    st: Arc<AppState>,
    open: Arc<AppState>,
    bus: Arc<EventBus>,
    /// Deploys the application.
    ops: Person,
    /// Owns objects and code of their own.
    kim: Person,
    /// May deploy verbs and is named nowhere.
    mallory: Person,
    /// Carries a role, a group, a scope and a claim.
    member: Person,
    /// No credential, on the host with sign-in.
    visitor: Person,
    /// No credential, on the host without authentication.
    anon: Person,
    /// A native verb exists only in the process that registered it.
    native: bool,
    n: AtomicU64,
    /// The sweep clock only goes forward, so every sweep finds every schedule due.
    clock: AtomicU64,
    seq: AtomicU64,
    _scratch: Option<Scratch>,
    _dir: Option<tempfile::TempDir>,
}

fn runner_path() -> Option<String> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return Some(p.to_str().expect("utf8 path").to_string());
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but js-runner unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) js-runner unavailable");
    None
}

/// Percent-encodes the braces of a route pattern for a request target.
fn enc(route: &str) -> String {
    route.replace('{', "%7B").replace('}', "%7D")
}

/// A worker starts with a cleared environment, so a wrapper sets the host's default for it.
fn worker_with_default(dir: &Path, host: &Path, text: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("worker.sh");
    let body = format!("#!/bin/sh\n{DEFAULT_VAR}='{text}'\nexport {DEFAULT_VAR}\nexec '{}' \"$@\"\n", host.display());
    std::fs::write(&script, body).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn state(exec: Arc<dyn Executor>, store: &Arc<dyn Store>, signed_in: bool, inherit: bool) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, signed_in.then(|| SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store.clone();
    st.policy_inheritance = inherit;
    st.events_enabled = true;
    // No smallest gap between two deliveries, and nobody else's registrations.
    st.regs = Arc::new(crate::registrations::RegState::new(store.clone(), true, 10, 32, 32, 0));
    st.regs.test_clear();
    Arc::new(st)
}

/// The native twin of [`SAY`].
fn native_say() -> NativeHandler {
    Arc::new(|ctx: &mut NativeCtx| {
        let a: Value = serde_json::from_slice(ctx.input()).expect("json input");
        let said = match ctx.publish(a["topic"].as_str().unwrap(), a["name"].as_str().unwrap(), "{}") {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("{}|{}", e.code, e.message),
        };
        // Refused, the end topic stays empty and the case fails.
        let _ = ctx.publish(a["end"].as_str().unwrap(), a["name"].as_str().unwrap(), "{}");
        Ok(said.into_bytes())
    })
}

impl Rig {
    /// `worker` is the data directory and the host binary of the rig whose verbs run in a worker process.
    fn build(
        name: String,
        store: Arc<dyn Store>,
        runner: &str,
        cfg: &Cfg,
        worker: Option<(tempfile::TempDir, PathBuf)>,
    ) -> Rig {
        let tag = uniq("pa");
        let ops = Person::new("ops");
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        inner.set_policy_inheritance(cfg.inherit);
        inner.set_events_enabled(true);
        let default = cfg.default.map(|d| d.replace("{ops}", &ops.sub));
        if let Some(text) = &default {
            inner.set_publish_default(text).expect("the host's default is valid");
        }
        let bus = inner.event_bus();
        let native = worker.is_none();
        let mut dir = None;
        let exec: Arc<dyn Executor> = if let Some((d, host)) = worker {
            let data_dir = d.path().to_str().expect("utf8 path").to_string();
            let mut pe = ProcessExecutor::new(inner, Some(data_dir)).expect("process executor");
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_worker_env("RESTACT_POLICY_INHERITANCE", usize::from(cfg.inherit));
            pe.set_exe(match &default {
                Some(text) => worker_with_default(d.path(), &host, text),
                None => host,
            });
            dir = Some(d);
            Arc::new(pe)
        } else {
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for(&ops.sub));
            spec.granted_event = true;
            inner.register_native_verb(&format!("{tag}/native/{{id}}:say"), spec, native_say());
            Arc::new(inner)
        };
        let st = state(exec.clone(), &store, true, cfg.inherit);
        crate::bootstrap::bootstrap_js_runner(&st, runner);
        let open = state(exec, &store, false, cfg.inherit);
        let member = uniq("member");
        let claims = json!({"roles": ["editor"], "groups": ["team"], "scope": "rooms", "team": "red"});
        Rig {
            name,
            tag,
            st,
            open,
            bus,
            ops,
            kim: Person::new("kim"),
            mallory: Person::new("mallory"),
            member: Person { tok: Some(token_with(&member, claims)), sub: member, open: false },
            visitor: Person::nobody(false),
            anon: Person::nobody(true),
            native,
            n: AtomicU64::new(0),
            clock: AtomicU64::new(now_unix() + 1_000_000),
            seq: AtomicU64::new(1),
            _scratch: None,
            _dir: dir,
        }
    }

    fn at(&self, rest: &str) -> String {
        format!("{}/{rest}", self.tag)
    }

    fn next(&self) -> u64 {
        self.n.fetch_add(1, Ordering::Relaxed)
    }

    fn door(&self, who: &Person) -> &Arc<AppState> {
        if who.open {
            &self.open
        } else {
            &self.st
        }
    }

    async fn req(&self, who: &Person, method: &str, uri: &str, body: Option<Value>) -> Resp {
        call(self.door(who), method, uri, who.tok.as_deref(), body).await
    }

    /// A request whose body is JavaScript source.
    async fn src(&self, who: &Person, method: &str, uri: &str, source: &str) -> Resp {
        let mut b = Request::builder().method(method).uri(uri).header(header::CONTENT_TYPE, "text/javascript");
        if let Some(t) = &who.tok {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let rq = b.body(Body::from(source.to_string())).expect("request");
        let resp = crate::grants::test_router(self.door(who)).oneshot(rq).await.expect("response");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        let text = String::from_utf8_lossy(&bytes).to_string();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp { status, headers, text, json }
    }

    // ---- verbs

    /// An action anyone may run, granted `event`, so only the list stands between it and a topic.
    async fn deploy(&self, who: &Person, route: &str, extra: &str, source: &str) {
        let uri = format!(
            "/act/modules?verb={}&lang=text/javascript&wall_ms=30000&kind=action&event=allow&exec=public{extra}",
            enc(route)
        );
        let r = self.src(who, "POST", &uri, source).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup: deploy {route}: {}", self.name, r.text);
    }

    async fn save_code(&self, who: &Person, route: &str, source: &str) {
        let r = self.src(who, "PUT", &format!("/act/{}/code", enc(route)), source).await;
        assert!(r.status.is_success(), "[{}] setup: save {route}: {} {}", self.name, r.status, r.text);
    }

    async fn remove_verb(&self, who: &Person, route: &str) {
        let r = self.req(who, "DELETE", &format!("/act/{}/code", enc(route)), None).await;
        assert!(r.status.is_success(), "[{}] setup: remove {route}: {} {}", self.name, r.status, r.text);
    }

    /// `owner` lets `to` write the verb; the rest of its policy stays.
    async fn share_write(&self, owner: &Person, route: &str, to: &Person) {
        let uri = format!("/act/{}/policy", enc(route));
        let g = self.req(owner, "GET", &uri, None).await;
        assert_eq!(g.status, StatusCode::OK, "[{}] setup: policy of {route}: {}", self.name, g.text);
        let mut policy = g.json.clone();
        policy["write"] = json!(["owner", format!("sub:{}", to.sub)]);
        let r = self.req(owner, "PUT", &uri, Some(policy)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{}] setup: share {route}: {}", self.name, r.text);
    }

    fn reown(&self, route: &str, from: &Person, to: &Person) {
        let moved = self.st.exec.reown(route, &from.sub, &to.sub);
        assert!(matches!(moved, Some(Ok(_))), "[{}] setup: {route} moves to another owner", self.name);
    }

    /// `subject` acting through `actor`, who holds a delegated credential for them.
    async fn delegate(&self, subject: &Person, actor: &Person) -> Person {
        let (own, theirs) = (subject.tok.as_deref().expect("bearer"), actor.tok.as_deref().expect("bearer"));
        let g = create(&self.st, own, &actor.sub, json!({"read_only": false})).await;
        let r = ok(xchg(&self.st, g["id"].as_str().expect("grant id"), theirs, ACCESS_TYPE).await);
        let tok = r.json["access_token"].as_str().expect("access_token").to_string();
        Person { sub: subject.sub.clone(), tok: Some(tok), open: false }
    }

    // ---- objects

    async fn object(&self, who: &Person, path: &str, body: Value) {
        let r = self.req(who, "PUT", &format!("/act/{path}"), Some(body)).await;
        assert!(r.status.is_success(), "[{}] setup: PUT {path}: {} {}", self.name, r.status, r.text);
    }

    /// A readable object without a list.
    async fn plain(&self, who: &Person, rest: &str) -> Topic {
        let path = self.at(rest);
        self.object(who, &path, json!({"k": "v", "$policy": {"read": ["public"], "write": ["public"]}})).await;
        Topic { what: format!("{rest} without a list"), path: Some(path) }
    }

    /// A readable object with this list. One that is not stored is a failure of its own, and its cases are left out.
    async fn listed(&self, who: &Person, rest: &str, publish: Value, fails: &mut Vec<String>) -> Topic {
        self.listed_with(who, rest, json!({"k": "v"}), publish, fails).await
    }

    async fn listed_with(
        &self,
        who: &Person,
        rest: &str,
        mut body: Value,
        publish: Value,
        fails: &mut Vec<String>,
    ) -> Topic {
        let path = self.at(rest);
        let what = format!("{rest} with {publish}");
        body["$policy"] = json!({"read": ["public"], "write": ["public"], "publish": publish});
        let r = self.req(who, "PUT", &format!("/act/{path}"), Some(body)).await;
        if r.status.is_success() {
            return Topic { what, path: Some(path) };
        }
        fails.push(format!("[{}] {what}: the list is not stored: {} {}", self.name, r.status, r.text));
        Topic { what, path: None }
    }

    // ---- publishing

    fn holds(&self, topic: &str, name: &str) -> bool {
        self.bus.subscribe(topic, 0).0.iter().any(|e| e.name == name)
    }

    /// Whether the topic's ring holds the event of this name, looked at once the run's last publish is in: the parent
    /// takes over a worker's events in the order they were published, so nothing of that run is still to come. `None`
    /// when that last one never arrived, which says nothing about the topic.
    async fn kept(&self, topic: &str, name: &str) -> Option<bool> {
        let end = self.at(END);
        for _ in 0..100 {
            if self.holds(&end, name) {
                return Some(self.holds(topic, name));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        None
    }

    /// Runs `route` as `who` with an event name of its own; `more` joins the verb's input. Returns the answer and the
    /// name.
    async fn say(&self, who: &Person, route: &str, topic: &str, more: &Value) -> (String, String) {
        let name = format!("say-{}", self.next());
        let mut input = json!({"topic": topic, "name": name, "end": self.at(END)});
        for (k, v) in more.as_object().into_iter().flatten() {
            input[k.as_str()] = v.clone();
        }
        let r = self.req(who, "POST", &format!("/act/{route}"), Some(input)).await;
        let answer = if r.status == StatusCode::OK {
            r.text.trim().trim_matches('"').to_string()
        } else {
            format!("{} {}", r.status, code(&r))
        };
        (answer, name)
    }

    /// Compares one publish with what the list says, on both sides: the verb's answer and the ring.
    async fn check(&self, fails: &mut Vec<String>, what: &str, topic: &str, said: (&str, &str), admitted: bool) {
        let (answer, name) = said;
        let kept = self.kept(topic, name).await;
        let want = if admitted { "ok" } else { REFUSED };
        if answer != want || kept != Some(admitted) {
            let kept = kept.map_or("unknown, the run's last publish never arrived".to_string(), |k| k.to_string());
            fails.push(format!(
                "[{}] {what}: want {want:?} and kept={admitted}, got {answer:?} and kept={kept}",
                self.name
            ));
        }
    }

    /// `who` runs `route` once for each topic, with whether its list admits that.
    async fn judge(&self, fails: &mut Vec<String>, what: &str, who: &Person, route: &str, wants: &[(&Topic, bool)]) {
        for (topic, admitted) in wants {
            let Some(path) = &topic.path else { continue };
            let (answer, name) = self.say(who, route, path, &json!({})).await;
            let what = format!("{what}, on {}", topic.what);
            self.check(fails, &what, path, (answer.as_str(), name.as_str()), *admitted).await;
        }
    }

    // ---- the kinds of frame

    /// The answers a run left on its mark object.
    async fn marked(&self, who: &Person, mark: &str, frame: &str) -> Value {
        for _ in 0..200 {
            let r = self.req(who, "GET", &format!("/act/{mark}"), None).await;
            if let Some(text) = r.json["answers"].as_str() {
                return serde_json::from_str(text).expect("the answers are JSON");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("[{}] control: the {frame} left no answers", self.name)
    }

    /// `author`'s code publishes on every topic from each kind of frame. `runner` makes the call, calls the
    /// `runs_as=owner` verb and creates the hooked object. `author` deploys and registers with their own full
    /// credential, so ADR-0196 has nothing to refuse.
    async fn frames(&self, author: &Person, runner: &Person, topics: &[String]) -> Vec<Ran> {
        let base = self.at(&format!("frames-{}", self.next()));
        let named = |frame: &str| format!("by-{frame}-{}", self.next());
        let mark = |frame: &str| format!("{base}/mark-{frame}");
        let end = self.at(END);
        let mut out = Vec::new();

        for (frame, extra) in [("call", ""), ("owner-run", "&runs_as=owner")] {
            let name = named(frame);
            let verb = format!("{base}/{frame}:go");
            self.deploy(author, &verb, extra, &each_src(topics, &end, &name, None)).await;
            let r = self.req(runner, "POST", &format!("/act/{verb}"), Some(json!({}))).await;
            assert_eq!(r.status, StatusCode::OK, "[{}] control: the {frame} runs: {}", self.name, r.text);
            let answers = match &r.json {
                Value::String(s) => serde_json::from_str(s).expect("the answers are JSON"),
                other => other.clone(),
            };
            out.push(Ran { frame, name, answers });
        }

        for frame in ["hook", "schedule", "subscription"] {
            self.object(author, &mark(frame), json!({"k": "v"})).await;
        }

        let (name, at) = (named("hook"), mark("hook"));
        let source = each_src(topics, &end, &name, Some(at.as_str()));
        self.deploy(author, &format!("{base}/hooked/{{id}}:onCreate"), "", &source).await;
        // Readable by the hook's registrant, or the hook is skipped (ADR-0120 D8).
        self.object(runner, &format!("{base}/hooked/1"), json!({"k": "v", "$policy": {"read": ["public"]}})).await;
        let answers = self.marked(author, &at, "hook").await;
        out.push(Ran { frame: "hook", name, answers });

        let (name, at) = (named("schedule"), mark("schedule"));
        let verb = format!("{base}/timed:go");
        self.deploy(author, &verb, "", &each_src(topics, &end, &name, Some(at.as_str()))).await;
        let id = self.register(author, "/act/schedules", json!({"target": verb, "intervalSeconds": 10})).await;
        let now = self.clock.fetch_add(100_000, Ordering::SeqCst) + 100_000;
        crate::registrations::fire_due_schedules(&self.st, now).await;
        self.st.regs.firings_idle().await;
        let answers = self.marked(author, &at, "schedule").await;
        out.push(Ran { frame: "schedule", name, answers });
        self.unregister(author, &id).await;

        let (name, at) = (named("subscription"), mark("subscription"));
        let (verb, feed) = (format!("{base}/fed:go"), format!("{base}/feed"));
        self.object(author, &feed, json!({"k": "v"})).await;
        self.deploy(author, &verb, "", &each_src(topics, &end, &name, Some(at.as_str()))).await;
        let id = self.register(author, "/act/subscriptions", json!({"topic": feed, "target": verb})).await;
        let ev = Event {
            seq: self.seq.fetch_add(1, Ordering::SeqCst),
            topic: feed,
            name: "onChange".to_string(),
            data: "{}".to_string(),
            ..Default::default()
        };
        crate::registrations::deliver_event(&self.st, &ev).await;
        self.st.regs.firings_idle().await;
        let answers = self.marked(author, &at, "subscription").await;
        out.push(Ran { frame: "subscription", name, answers });
        self.unregister(author, &id).await;
        out
    }

    /// Creates a registration and returns its path.
    async fn register(&self, who: &Person, collection: &str, body: Value) -> String {
        let r = self.req(who, "POST", collection, Some(body)).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{}] setup: {collection}: {}", self.name, r.text);
        format!("{collection}/{}", r.json["id"].as_str().expect("registration id"))
    }

    async fn unregister(&self, who: &Person, path: &str) {
        let r = self.req(who, "DELETE", path, None).await;
        assert!(r.status.is_success(), "[{}] cleanup: {path}: {} {}", self.name, r.status, r.text);
    }

    /// Runs `author`'s code from every kind of frame and compares each topic with its case.
    async fn judge_frames(&self, fails: &mut Vec<String>, author: &Person, runner: &Person, cases: &[Case]) {
        let topics: Vec<String> = cases.iter().filter_map(|c| c.topic.path.clone()).collect();
        for ran in self.frames(author, runner, &topics).await {
            for c in cases {
                let admitted = if ran.frame == "call" { c.called } else { c.lent };
                let Some(path) = &c.topic.path else { continue };
                let answer = ran.answers[path.as_str()].as_str().unwrap_or("no answer");
                let what = format!("{} from the {}", c.topic.what, ran.frame);
                self.check(fails, &what, path, (answer, ran.name.as_str()), admitted).await;
            }
        }
    }
}

struct Topic {
    what: String,
    /// `None` where the list was not stored.
    path: Option<String>,
}

/// One run of a verb that publishes on many topics: the event name it used and its answers by topic.
struct Ran {
    frame: &'static str,
    name: String,
    answers: Value,
}

struct Case {
    topic: Topic,
    /// Admitted in a call the runner makes.
    called: bool,
    /// Admitted in the four frames that run as the author and carry the subject alone.
    lent: bool,
}

/// The rigs of a test, or `None` without the runner artifact. The backends are returned to be kept alive.
async fn rigs(cfg: &Cfg) -> Option<(Vec<Backend>, Vec<Rig>)> {
    let runner = runner_path()?;
    let stores = backends();
    let mut out = Vec::new();
    for b in &stores {
        let mut rig = Rig::build(format!("{} process=false", b.name), b.store.clone(), &runner, cfg, None);
        rig._scratch = Some(b.scratch(&rig.tag));
        out.push(rig);
    }
    match host_binary() {
        Some(host) => {
            let dir = tempfile::tempdir().expect("tempdir");
            let store: Arc<dyn Store> =
                Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("FsStore"));
            out.push(Rig::build("fs process=true".into(), store, &runner, cfg, Some((dir, host))));
        }
        None => {
            assert!(
                std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
                "RESTACT_REQUIRE_JS=1 but the restactd binary could not be built"
            );
            eprintln!("  (skip) restactd binary not built: no process rig");
        }
    }
    for r in &out {
        let policy = json!({"read": ["public"], "publish": ["public"]});
        r.object(&r.kim, &r.at(END), json!({"k": "v", "$policy": policy})).await;
    }
    Some((stores, out))
}

/// Fails once with every line collected.
fn report(fails: Vec<String>) {
    assert!(fails.is_empty(), "{} failed:\n  {}", fails.len(), fails.join("\n  "));
}

// ---- no list ----------------------------------------------------------------------------------------

/// Without a list the owner publishes through any verb they run, and the owner's code whoever runs it. An object with
/// its own `$policy` and no `publish` is no different.
#[tokio::test(flavor = "multi_thread")]
async fn without_a_list_only_the_owner_and_the_owners_code_publish() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let bare_path = r.at("bare");
        r.object(&r.ops, &bare_path, json!({"k": "v"})).await;
        let bare = Topic { what: "an object without $policy".into(), path: Some(bare_path) };
        let own = r.plain(&r.ops, "own").await;
        let (owners, strangers) = (r.at("ops/1:say"), r.at("mallory/1:say"));
        r.deploy(&r.ops, &owners, "", SAY).await;
        r.deploy(&r.mallory, &strangers, "", SAY).await;
        for (what, who, route, admitted) in [
            ("the owner runs their own verb", &r.ops, &owners, true),
            ("the owner runs a stranger's verb", &r.ops, &strangers, true),
            ("a stranger runs the owner's verb", &r.mallory, &owners, true),
            ("a visitor runs the owner's verb", &r.visitor, &owners, true),
            ("a stranger runs their own verb", &r.mallory, &strangers, false),
            ("another stranger runs that verb", &r.kim, &strangers, false),
            ("a visitor runs a stranger's verb", &r.visitor, &strangers, false),
        ] {
            r.judge(&mut fails, what, who, route, &[(&bare, admitted), (&own, admitted)]).await;
        }
    }
    report(fails);
}

// ---- principal entries ------------------------------------------------------------------------------

/// An entry of D2 is judged on the principal the frame runs as. A call carries the caller's roles, groups, scopes and
/// claims; a `runs_as=owner` frame, a hook, a schedule and a subscription carry a subject and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_principal_entry_is_judged_on_the_principal_the_frame_runs_as() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        // The author owns this one: every frame but the call is the owner, and the call runs the owner's code.
        let control = r.plain(&r.ops, "control").await;
        let mut cases = vec![Case { topic: control, called: true, lent: true }];
        let (member, ops) = (format!("sub:{}", r.member.sub), format!("sub:{}", r.ops.sub));
        for (rest, owner, entry, called, lent) in [
            ("public", &r.kim, "public", true, true),
            ("owner-caller", &r.member, "owner", true, false),
            ("owner-author", &r.ops, "owner", false, true),
            ("owner-other", &r.kim, "owner", false, false),
            ("sub-caller", &r.kim, member.as_str(), true, false),
            ("sub-author", &r.kim, ops.as_str(), false, true),
            ("sub-other", &r.kim, "sub:nobody", false, false),
            ("role", &r.kim, "role:editor", true, false),
            ("role-other", &r.kim, "role:admin", false, false),
            ("group", &r.kim, "group:team", true, false),
            ("group-other", &r.kim, "group:staff", false, false),
            ("scope", &r.kim, "scope:rooms", true, false),
            ("scope-other", &r.kim, "scope:files", false, false),
            ("claim", &r.kim, "claim:team=red", true, false),
            ("claim-other", &r.kim, "claim:team=blue", false, false),
        ] {
            let topic = r.listed(owner, rest, json!([entry]), &mut fails).await;
            cases.push(Case { topic, called, lent });
        }
        for (rest, speaker, called, lent) in [
            ("prop-caller", json!(r.member.sub), true, false),
            ("prop-author", json!(r.ops.sub), false, true),
            ("prop-other", json!("nobody"), false, false),
            ("prop-list-caller", json!(["nobody", r.member.sub]), true, false),
            ("prop-list-author", json!([r.ops.sub]), false, true),
            ("prop-list-other", json!(["nobody", 5, [r.member.sub]]), false, false),
        ] {
            let body = json!({"speaker": speaker});
            let topic = r.listed_with(&r.kim, rest, body, json!(["prop:speaker"]), &mut fails).await;
            cases.push(Case { topic, called, lent });
        }
        r.judge_frames(&mut fails, &r.ops, &r.member, &cases).await;
    }
    report(fails);
}

/// `prop:` reads the stored value: a verb cannot name its caller and publish in one call, and a call that names someone
/// else still publishes under the value it found.
#[tokio::test(flavor = "multi_thread")]
async fn a_prop_entry_reads_the_stored_value_and_not_one_set_in_the_call() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        r.deploy(&r.kim, &r.at("chair/{id}:take"), "", TAKE).await;
        let member = r.member.sub.as_str();
        // The member owns this one, so the publish needs no list.
        let control = r.at("chair/0");
        r.plain(&r.member, "chair/0").await;
        let (answer, name) =
            r.say(&r.member, &format!("{control}:take"), &control, &json!({"speaker": "nobody"})).await;
        let said = (answer.as_str(), name.as_str());
        r.check(&mut fails, "control: the verb runs and publishes", &control, said, true).await;

        for (rest, stored, set, first, second) in
            [("chair/1", "nobody", member, false, true), ("chair/2", member, "nobody", true, false)]
        {
            let body = json!({"speaker": stored});
            let topic = r.listed_with(&r.kim, rest, body, json!(["prop:speaker"]), &mut fails).await;
            let Some(path) = &topic.path else { continue };
            for (when, admitted) in [("in the call that sets it", first), ("in the next call", second)] {
                let (answer, name) = r.say(&r.member, &format!("{path}:take"), path, &json!({"speaker": set})).await;
                let what = format!("{rest}, {when}");
                r.check(&mut fails, &what, path, (answer.as_str(), name.as_str()), admitted).await;
            }
        }
    }
    report(fails);
}

// ---- code: entries ----------------------------------------------------------------------------------

/// What a stranger who may deploy verbs can try against `["code:owner"]` and against an entry that also names the verb.
#[tokio::test(flavor = "multi_thread")]
async fn a_strangers_code_never_matches_a_code_entry() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let say = r.at("rooms/{id}:say");
        let control = r.plain(&r.ops, "control").await;
        let any = r.listed(&r.ops, "any-code", json!(["code:owner"]), &mut fails).await;
        let one = r.listed(&r.ops, "one-verb", json!([{"code": "owner", "verb": say}]), &mut fails).await;
        r.deploy(&r.ops, &say, "", SAY).await;
        r.deploy(&r.ops, &r.at("relay/{id}:pass"), "", SAY).await;
        r.deploy(&r.mallory, &r.at("other/{id}:say"), "", SAY).await;
        r.deploy(&r.mallory, &r.at("rooms/66:say"), "", SAY).await;
        for (route, callee) in [("via/room:go", "rooms/1:say"), ("via/relay:go", "relay/1:pass")] {
            let callee = r.at(callee);
            r.deploy(&r.mallory, &r.at(route), &format!("&calls={callee}"), &compose_src(&callee)).await;
        }
        let theirs = r.at("other/1:say");
        r.deploy(&r.ops, &r.at("boss/plain:go"), &format!("&calls={theirs}"), &compose_src(&theirs)).await;
        // The edge names the stranger's verb, so ADR-0197 lets it run on the owner's authority.
        let extra = format!("&runs_as=owner&calls={theirs}");
        r.deploy(&r.ops, &r.at("boss/lent:go"), &extra, &compose_src(&theirs)).await;

        r.judge(&mut fails, "control: the owner's verb", &r.mallory, &r.at("rooms/1:say"), &[(&control, true)]).await;
        // The author decides; who runs the verb does not matter.
        for who in [&r.ops, &r.mallory, &r.visitor] {
            for (what, route, on_any, on_one) in [
                ("the named verb", "rooms/1:say", true, true),
                ("a verb of the same name elsewhere", "other/1:say", false, false),
                ("a definition that shadows the owner's", "rooms/66:say", false, false),
                ("a stranger's verb that calls the owner's", "via/room:go", true, true),
                ("a stranger's verb that calls another verb of the owner", "via/relay:go", true, false),
                ("another verb of the owner that relays", "relay/1:pass", true, false),
                ("the owner's verb that calls a stranger's", "boss/plain:go", false, false),
                ("the owner's runs_as=owner verb that calls a stranger's", "boss/lent:go", false, false),
            ] {
                r.judge(&mut fails, what, who, &r.at(route), &[(&any, on_any), (&one, on_one)]).await;
            }
        }

        // Their own frames of every other kind run as them, on code that is still theirs.
        let mine = r.plain(&r.mallory, "mallory-control").await;
        let cases = [
            Case { topic: mine, called: true, lent: true },
            Case { topic: any, called: false, lent: false },
            Case { topic: one, called: false, lent: false },
        ];
        r.judge_frames(&mut fails, &r.mallory, &r.mallory, &cases).await;
    }
    report(fails);
}

/// Code written through a `write` grant or with a delegated credential does not match until the owner writes the code
/// again, and neither does the code of whoever takes the route over. ADR-0196 still answers first for lent authority.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_entry_follows_who_wrote_the_current_code() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let say = r.at("rooms/{id}:say");
        let room = r.at("rooms/1:say");
        let control = r.plain(&r.ops, "control").await;
        let any = r.listed(&r.ops, "any-code", json!(["code:owner"]), &mut fails).await;
        let one = r.listed(&r.ops, "one-verb", json!([{"code": "owner", "verb": say}]), &mut fails).await;
        let (yes, no) = ([(&any, true), (&one, true)], [(&any, false), (&one, false)]);
        r.deploy(&r.ops, &say, "", SAY).await;
        let lent = r.at("lent:go");
        r.deploy(&r.ops, &lent, &format!("&runs_as=owner&calls={room}"), &compose_src(&room)).await;
        r.judge(&mut fails, "control: the owner's code", &r.mallory, &room, &[(&control, true)]).await;
        r.judge(&mut fails, "control: the same on lent authority", &r.mallory, &lent, &[(&control, true)]).await;
        r.judge(&mut fails, "the owner's code", &r.mallory, &room, &yes).await;

        r.share_write(&r.ops, &say, &r.mallory).await;
        r.save_code(&r.mallory, &say, &say_again("grantee")).await;
        r.judge(&mut fails, "code saved through a write grant", &r.mallory, &room, &no).await;
        let path = r.at("control");
        let (answer, name) = r.say(&r.mallory, &lent, &path, &json!({})).await;
        // The child never ran, so no last publish follows. The parent takes over a worker's events before it answers the
        // call, so the answer bounds the wait.
        let kept = r.holds(&path, &name);
        if answer != "503 Service Unavailable unavailable" || kept {
            fails.push(format!(
                "[{}] a grantee's code on lent authority: want 503 unavailable and nothing kept, got {answer:?} and kept={kept}",
                r.name
            ));
        }
        r.save_code(&r.ops, &say, &say_again("owner")).await;
        r.judge(&mut fails, "the owner saved the code after the grantee", &r.mallory, &room, &yes).await;

        let agent = r.delegate(&r.ops, &r.kim).await;
        r.save_code(&agent, &say, &say_again("agent")).await;
        r.judge(&mut fails, "code saved with a delegated credential", &r.mallory, &room, &no).await;
        r.save_code(&r.ops, &say, &say_again("owner again")).await;
        r.judge(&mut fails, "the owner saved the code after the agent", &r.mallory, &room, &yes).await;
        r.deploy(&agent, &say, "", &say_again("agent redeploy")).await;
        r.judge(&mut fails, "a redeploy with a delegated credential", &r.mallory, &room, &no).await;
        r.deploy(&r.ops, &say, "", SAY).await;
        r.judge(&mut fails, "a redeploy by the owner", &r.mallory, &room, &yes).await;

        r.remove_verb(&r.ops, &say).await;
        r.deploy(&r.mallory, &say, "", SAY).await;
        r.judge(&mut fails, "a stranger took the route over", &r.mallory, &room, &no).await;
    }
    report(fails);
}

/// A verb an operator moved matches neither owner until the new one writes the code.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_moved_to_another_owner_matches_once_that_owner_saves_it() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (say, desk) = (r.at("desk/{id}:say"), r.at("desk/1:say"));
        let control = r.plain(&r.kim, "control").await;
        let old = r.listed(&r.ops, "old-owner", json!(["code:owner"]), &mut fails).await;
        let new = r.listed(&r.kim, "new-owner", json!(["code:owner"]), &mut fails).await;
        r.deploy(&r.ops, &say, "", SAY).await;
        r.judge(&mut fails, "before the move", &r.mallory, &desk, &[(&old, true), (&new, false)]).await;
        r.reown(&say, &r.ops, &r.kim);
        r.judge(&mut fails, "control: the new owner runs it", &r.kim, &desk, &[(&control, true)]).await;
        r.judge(&mut fails, "after the move", &r.mallory, &desk, &[(&old, false), (&new, false)]).await;
        r.save_code(&r.kim, &say, &say_again("new owner")).await;
        r.judge(&mut fails, "the new owner saved it", &r.mallory, &desk, &[(&old, false), (&new, true)]).await;
    }
    report(fails);
}

/// Host code has no writer: a native verb matches no `code:` entry, whoever its policy names as owner, and publishes as
/// the principal that runs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_native_verb_matches_principal_entries_and_no_code_entry() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in rigs.iter().filter(|r| r.native) {
        let route = r.at("native/1:say");
        let entry = json!([{"code": "owner", "verb": r.at("native/{id}:say")}]);
        let plain = r.plain(&r.ops, "plain").await;
        let by_code = r.listed(&r.ops, "by-code", json!(["code:owner"]), &mut fails).await;
        let by_verb = r.listed(&r.ops, "by-verb", entry, &mut fails).await;
        let by_owner = r.listed(&r.ops, "by-owner", json!(["owner"]), &mut fails).await;
        for (what, who, owner) in
            [("a native verb the owner runs", &r.ops, true), ("a native verb a stranger runs", &r.mallory, false)]
        {
            let wants = [(&plain, owner), (&by_code, false), (&by_verb, false), (&by_owner, owner)];
            r.judge(&mut fails, what, who, &route, &wants).await;
        }
    }
    report(fails);
}

/// A verb the anonymous principal owns counts as written by its owner until a named principal replaces its code: on a
/// host without authentication `code:owner` admits what `owner` admits, and with sign-in it admits seeded verbs.
#[tokio::test(flavor = "multi_thread")]
async fn a_verb_without_a_recorded_writer_counts_as_its_owners() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (say, seeded) = (r.at("seeded/{id}:say"), r.at("seeded/1:say"));
        let theirs = r.at("mallory/1:say");
        let ops = json!([format!("code:sub:{}", r.ops.sub)]);
        let plain = r.plain(&r.anon, "plain").await;
        let by_code = r.listed(&r.anon, "by-code", json!(["code:owner"]), &mut fails).await;
        let by_owner = r.listed(&r.anon, "by-owner", json!(["owner"]), &mut fails).await;
        let by_name = r.listed(&r.anon, "by-name", ops, &mut fails).await;
        r.deploy(&r.anon, &say, "", SAY).await;
        r.deploy(&r.mallory, &theirs, "", SAY).await;

        let wants = [(&plain, true), (&by_code, true), (&by_owner, true), (&by_name, false)];
        r.judge(&mut fails, "a host without authentication", &r.anon, &seeded, &wants).await;
        let wants = [(&plain, true), (&by_code, true), (&by_owner, false), (&by_name, false)];
        r.judge(&mut fails, "a seeded verb a named caller runs", &r.mallory, &seeded, &wants).await;
        let wants = [(&plain, false), (&by_code, false), (&by_owner, false), (&by_name, false)];
        r.judge(&mut fails, "a named principal's own verb", &r.mallory, &theirs, &wants).await;
        // A visitor is the anonymous owner, which says nothing about whose code runs.
        let wants = [(&plain, true), (&by_code, false), (&by_owner, true), (&by_name, false)];
        r.judge(&mut fails, "a named principal's verb a visitor runs", &r.visitor, &theirs, &wants).await;

        r.share_write(&r.anon, &say, &r.kim).await;
        r.save_code(&r.kim, &say, &say_again("named")).await;
        let wants = [(&plain, false), (&by_code, false), (&by_owner, false), (&by_name, false)];
        r.judge(&mut fails, "a seeded verb whose code a named principal replaced", &r.mallory, &seeded, &wants).await;
    }
    report(fails);
}

// ---- entry objects ----------------------------------------------------------------------------------

/// An entry with a route names one definition, whatever its parameter is called and wherever it is inherited, and only
/// while its author owns it and wrote its code.
#[tokio::test(flavor = "multi_thread")]
async fn a_route_entry_names_one_definition_of_one_author() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (say, room) = (r.at("rooms/{id}:say"), r.at("rooms/1:say"));
        let (ops, kim) = (format!("sub:{}", r.ops.sub), format!("sub:{}", r.kim.sub));
        // The topics belong to somebody else, so nothing but the entry admits the verb.
        let control = r.plain(&r.member, "control").await;
        let named = r.listed(&r.member, "named", json!([{"code": ops, "verb": say}]), &mut fails).await;
        let respelt = json!([{"code": ops, "verb": r.at("rooms/{room}:say")}]);
        let respelt = r.listed(&r.member, "respelt", respelt, &mut fails).await;
        let alone = r.listed(&r.member, "code-alone", json!([format!("code:{ops}")]), &mut fails).await;
        let next = r.listed(&r.member, "next-owner", json!([{"code": kim, "verb": say}]), &mut fails).await;
        let matched = [(&named, true), (&respelt, true), (&alone, true), (&next, false)];
        let author_only = [(&named, false), (&respelt, false), (&alone, true), (&next, false)];
        let none = [(&named, false), (&respelt, false), (&alone, false), (&next, false)];
        let moved = [(&named, false), (&respelt, false), (&alone, false), (&next, true)];

        r.deploy(&r.ops, &say, "", SAY).await;
        r.judge(&mut fails, "control: the topic's owner runs it", &r.member, &room, &[(&control, true)]).await;
        r.judge(&mut fails, "the named verb", &r.mallory, &room, &matched).await;
        let child = r.at("rooms/1/notes:say");
        r.judge(&mut fails, "the named verb through a child that inherits it", &r.mallory, &child, &matched).await;

        let theirs = r.at("rooms/42:say");
        r.deploy(&r.mallory, &theirs, "", SAY).await;
        r.judge(&mut fails, "a stranger's verb at one room", &r.mallory, &theirs, &none).await;
        let own = r.at("rooms/43:say");
        r.deploy(&r.ops, &own, "", SAY).await;
        r.judge(&mut fails, "the author's own verb at one room", &r.mallory, &own, &author_only).await;

        r.deploy(&r.ops, &r.at("rooms/{room}:say"), "", &say_again("renamed")).await;
        r.judge(&mut fails, "the parameter has another name", &r.mallory, &room, &matched).await;
        r.save_code(&r.ops, &say, &say_again("new code")).await;
        r.judge(&mut fails, "the author saved new code", &r.mallory, &room, &matched).await;

        r.share_write(&r.ops, &say, &r.mallory).await;
        r.save_code(&r.mallory, &say, &say_again("grantee")).await;
        r.judge(&mut fails, "a grantee saved new code", &r.mallory, &room, &none).await;
        r.save_code(&r.ops, &say, &say_again("author")).await;
        r.judge(&mut fails, "the author saved it after the grantee", &r.mallory, &room, &matched).await;
        let agent = r.delegate(&r.ops, &r.kim).await;
        r.save_code(&agent, &say, &say_again("agent")).await;
        r.judge(&mut fails, "a delegated credential saved new code", &r.mallory, &room, &none).await;
        r.save_code(&r.ops, &say, &say_again("author again")).await;
        r.judge(&mut fails, "the author saved it after the agent", &r.mallory, &room, &matched).await;

        r.reown(&say, &r.ops, &r.kim);
        r.judge(&mut fails, "an operator moved the verb", &r.mallory, &room, &none).await;
        r.save_code(&r.kim, &say, &say_again("new owner")).await;
        r.judge(&mut fails, "the new owner saved it", &r.mallory, &room, &moved).await;
        r.remove_verb(&r.kim, &say).await;
        r.deploy(&r.mallory, &say, "", SAY).await;
        r.judge(&mut fails, "another person took the route", &r.mallory, &room, &none).await;
    }
    report(fails);
}

/// The `principal` of an entry is judged as a principal entry is, in every kind of frame, and beside `code`: both have
/// to match.
#[tokio::test(flavor = "multi_thread")]
async fn a_principal_in_an_entry_narrows_the_code_in_every_kind_of_frame() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let control = r.plain(&r.ops, "control").await;
        let mut cases = vec![Case { topic: control, called: true, lent: true }];
        let (author, other) = (format!("sub:{}", r.ops.sub), format!("sub:{}", r.kim.sub));
        let member = format!("sub:{}", r.member.sub);
        for (rest, owner, wrote, principal, called, lent) in [
            ("public", &r.kim, &author, "public", true, true),
            ("public-other-code", &r.kim, &other, "public", false, false),
            ("owner-caller", &r.member, &author, "owner", true, false),
            ("owner-author", &r.ops, &author, "owner", false, true),
            ("sub-caller", &r.kim, &author, member.as_str(), true, false),
            ("sub-caller-other-code", &r.kim, &other, member.as_str(), false, false),
            ("sub-author", &r.kim, &author, author.as_str(), false, true),
            ("role", &r.kim, &author, "role:editor", true, false),
            ("group", &r.kim, &author, "group:team", true, false),
            ("group-other", &r.kim, &author, "group:staff", false, false),
            ("scope", &r.kim, &author, "scope:rooms", true, false),
            ("claim", &r.kim, &author, "claim:team=red", true, false),
        ] {
            let entry = json!([{"code": wrote, "principal": principal}]);
            let topic = r.listed(owner, rest, entry, &mut fails).await;
            cases.push(Case { topic, called, lent });
        }
        for (rest, speaker, called, lent) in [
            ("prop-caller", json!(r.member.sub), true, false),
            ("prop-author", json!(r.ops.sub), false, true),
            ("prop-list-caller", json!(["nobody", r.member.sub]), true, false),
        ] {
            let entry = json!([{"code": author, "principal": "prop:speaker"}]);
            let topic = r.listed_with(&r.kim, rest, json!({"speaker": speaker}), entry, &mut fails).await;
            cases.push(Case { topic, called, lent });
        }
        r.judge_frames(&mut fails, &r.ops, &r.member, &cases).await;
    }
    report(fails);
}

/// A board for one team: the application's code, run by someone in the group. Neither half is enough.
#[tokio::test(flavor = "multi_thread")]
async fn a_team_board_takes_the_applications_code_run_by_a_member() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (post, own) = (r.at("boards/1:post"), r.at("member/1:post"));
        let entry = json!([{"code": format!("sub:{}", r.ops.sub), "principal": "group:team"}]);
        let control = r.plain(&r.ops, "control").await;
        let board = r.listed(&r.ops, "board", entry, &mut fails).await;
        r.deploy(&r.ops, &r.at("boards/{id}:post"), "", SAY).await;
        r.deploy(&r.member, &own, "", SAY).await;
        r.judge(&mut fails, "control: the application's verb", &r.member, &post, &[(&control, true)]).await;
        for (what, who, route, admitted) in [
            ("a member through the application's verb", &r.member, &post, true),
            ("someone outside the team through it", &r.mallory, &post, false),
            ("the application's own subject through it", &r.ops, &post, false),
            ("a member through their own verb", &r.member, &own, false),
        ] {
            r.judge(&mut fails, what, who, route, &[(&board, admitted)]).await;
        }
    }
    report(fails);
}

// ---- nothing stored ---------------------------------------------------------------------------------

/// The verbs of the empty-path cases: one of ops, one of mallory and one the anonymous principal owns.
async fn three_verbs(r: &Rig) -> (String, String, String) {
    let (ops, mallory, open) = (r.at("ops/1:say"), r.at("mallory/1:say"), r.at("open/1:say"));
    r.deploy(&r.ops, &ops, "", SAY).await;
    r.deploy(&r.mallory, &mallory, "", SAY).await;
    r.deploy(&r.anon, &open, "", SAY).await;
    (ops, mallory, open)
}

/// A path where nothing is stored, below no anchor.
fn nothing(r: &Rig) -> Topic {
    Topic { what: "a path where nothing is stored".into(), path: Some(r.at("nothing/here")) }
}

/// A path without an object has no owner, so the built-in default admits nobody there, with or without
/// authentication. Below an anchor the owner is the anchor's.
#[tokio::test(flavor = "multi_thread")]
async fn where_nothing_is_stored_the_owner_is_the_anchors_or_nobody() {
    let Some((_stores, rigs)) = rigs(&Cfg { inherit: true, default: None }).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (ops, mallory, open) = three_verbs(r).await;
        let control = r.plain(&r.ops, "control").await;
        let open_control = r.plain(&r.anon, "open-control").await;
        let empty = nothing(r);
        r.judge(&mut fails, "control: sign-in", &r.ops, &ops, &[(&control, true)]).await;
        r.judge(&mut fails, "control: no authentication", &r.anon, &open, &[(&open_control, true)]).await;
        for (what, who, route) in [
            ("a principal runs their own verb", &r.ops, &ops),
            ("a stranger runs that verb", &r.mallory, &ops),
            ("a visitor runs a seeded verb", &r.visitor, &open),
            ("a host without authentication", &r.anon, &open),
        ] {
            r.judge(&mut fails, what, who, route, &[(&empty, false)]).await;
        }

        let mut policy = json!({"inherit": true, "read": ["public"], "write": ["public"], "delete": ["owner"]});
        r.object(&r.ops, &r.at("box"), json!({"k": "v", "$policy": policy})).await;
        let below = Topic { what: "an empty path below an anchor".into(), path: Some(r.at("box/none")) };
        for (what, who, route, admitted) in [
            ("the anchor's owner runs a stranger's verb", &r.ops, &mallory, true),
            ("a stranger runs the anchor owner's verb", &r.mallory, &ops, true),
            ("a stranger runs their own verb", &r.mallory, &mallory, false),
            ("a stranger runs a seeded verb", &r.mallory, &open, false),
            ("a host without authentication", &r.anon, &open, false),
        ] {
            r.judge(&mut fails, what, who, route, &[(&below, admitted)]).await;
        }

        policy["publish"] = json!([format!("sub:{}", r.kim.sub)]);
        let path = r.at("listed-box");
        let body = json!({"k": "v", "$policy": policy});
        let stored = r.req(&r.ops, "PUT", &format!("/act/{path}"), Some(body)).await;
        if !stored.status.is_success() {
            fails.push(format!("[{}] an anchor's list is not stored: {} {}", r.name, stored.status, stored.text));
            continue;
        }
        let below = Topic { what: "an empty path below an anchor's list".into(), path: Some(format!("{path}/none")) };
        r.judge(&mut fails, "a principal the list names", &r.kim, &mallory, &[(&below, true)]).await;
        r.judge(&mut fails, "the anchor's owner, not on it", &r.ops, &ops, &[(&below, false)]).await;
    }
    report(fails);
}

/// An anchor of ops, with this list or without one.
async fn anchor(r: &Rig, rest: &str, publish: Option<Value>) {
    let mut policy = json!({"inherit": true, "read": ["public"], "write": ["public"], "delete": ["owner"]});
    if let Some(list) = publish {
        policy["publish"] = list;
    }
    let path = r.at(rest);
    if r.st.policy_inheritance {
        r.object(&r.ops, &path, json!({"k": "v", "$policy": policy})).await;
        return;
    }
    // With folder rules off the mark is refused on a write; a stored one stays, so it is planted.
    let record = json!({"k": "v", "$policy": policy.to_string(), "$owner": r.ops.sub});
    let record: crate::store::Attrs = serde_json::from_value(record).expect("a record");
    r.st.store.put_attrs(&path, &record).expect("plant");
}

/// An object without a `$policy`.
async fn bare(r: &Rig, who: &Person, rest: &str) -> Topic {
    let path = r.at(rest);
    r.object(who, &path, json!({"k": "v"})).await;
    Topic { what: format!("{rest} without $policy"), path: Some(path) }
}

/// Below an anchor, an object without a `$policy` follows the anchor's record whole, its owner included; one with its
/// own takes nothing from the anchor, whose list it does not see.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_object_follows_its_anchors_record_or_its_own_and_never_a_mix() {
    let Some((_stores, rigs)) = rigs(&Cfg { inherit: true, default: None }).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (ops, mallory, _) = three_verbs(r).await;
        let kim = r.at("kim/1:say");
        r.deploy(&r.kim, &kim, "", SAY).await;
        anchor(r, "box", None).await;
        anchor(r, "listed-box", Some(json!([format!("sub:{}", r.kim.sub)]))).await;
        // Kim stores both children without a policy, so an owner taken from the child would admit her or her code.
        let child = bare(r, &r.kim, "box/child").await;
        let listed = bare(r, &r.kim, "listed-box/child").await;
        let own = r.plain(&r.ops, "listed-box/own").await;
        for (what, who, route, on_child, on_listed, on_own) in [
            ("kim runs her own verb", &r.kim, &kim, false, true, false),
            ("kim runs a stranger's verb", &r.kim, &mallory, false, true, false),
            ("a stranger runs kim's verb", &r.mallory, &kim, false, false, false),
            ("a stranger runs the anchor owner's verb", &r.mallory, &ops, true, false, true),
            ("the anchor's owner runs a stranger's verb", &r.ops, &mallory, true, false, true),
        ] {
            r.judge(&mut fails, what, who, route, &[(&child, on_child), (&listed, on_listed), (&own, on_own)]).await;
        }
    }
    report(fails);
}

/// Below an anchor, `prop:` in its list reads the anchor's own property, one name or a list, and never the child's.
#[tokio::test(flavor = "multi_thread")]
async fn a_prop_entry_of_an_anchor_reads_the_anchors_record() {
    let Some((_stores, rigs)) = rigs(&Cfg { inherit: true, default: None }).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (_, mallory, _) = three_verbs(r).await;
        for (rest, speaker) in [("name-box", json!(r.kim.sub)), ("list-box", json!(["nobody", r.kim.sub]))] {
            let policy = json!({"inherit": true, "read": ["public"], "write": ["public"], "delete": ["owner"],
                "publish": ["prop:speaker"]});
            r.object(&r.ops, &r.at(rest), json!({"speaker": speaker, "$policy": policy})).await;
            let child = r.at(&format!("{rest}/child"));
            r.object(&r.mallory, &child, json!({"speaker": [r.mallory.sub]})).await;
            let child = Topic { what: format!("{rest}/child, which names someone else"), path: Some(child) };
            let empty =
                Topic { what: format!("an empty path below {rest}"), path: Some(r.at(&format!("{rest}/none"))) };
            for (what, who, admitted) in
                [("whom the anchor names", &r.kim, true), ("whom only the child names", &r.mallory, false)]
            {
                r.judge(&mut fails, what, who, &mallory, &[(&child, admitted), (&empty, admitted)]).await;
            }
        }
    }
    report(fails);
}

/// With inheritance off no anchor governs: an object without a `$policy` has the host's default and its own owner, and
/// an empty path has none.
#[tokio::test(flavor = "multi_thread")]
async fn with_inheritance_off_an_anchors_list_reaches_nothing_below_it() {
    let Some((_stores, rigs)) = rigs(&Cfg::default()).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (ops, mallory, _) = three_verbs(r).await;
        anchor(r, "listed-box", Some(json!([format!("sub:{}", r.kim.sub)]))).await;
        let above = Topic { what: "the anchor itself".into(), path: Some(r.at("listed-box")) };
        let same = bare(r, &r.ops, "listed-box/ops").await;
        let other = bare(r, &r.member, "listed-box/member").await;
        let empty = Topic { what: "an empty path below it".into(), path: Some(r.at("listed-box/none")) };
        for (what, who, route, on_above, on_same, on_other) in [
            ("a principal the list names", &r.kim, &mallory, true, false, false),
            ("the anchor's owner", &r.ops, &mallory, false, true, false),
            ("the anchor owner's verb", &r.mallory, &ops, false, true, false),
            ("the other child's owner", &r.member, &mallory, false, false, true),
        ] {
            let wants = [(&above, on_above), (&same, on_same), (&other, on_other), (&empty, false)];
            r.judge(&mut fails, what, who, route, &wants).await;
        }
    }
    report(fails);
}

/// `public` in the host's default needs no owner, so it opens an empty path and every topic without a list. A list
/// still closes its own topic.
#[tokio::test(flavor = "multi_thread")]
async fn public_as_the_hosts_default_admits_everyone_where_nothing_is_stored() {
    let Some((_stores, rigs)) = rigs(&Cfg { inherit: false, default: Some("public") }).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (ops, mallory, open) = three_verbs(r).await;
        let empty = nothing(r);
        let plain = r.plain(&r.kim, "plain").await;
        let closed = r.listed(&r.kim, "closed", json!(["owner"]), &mut fails).await;
        for (what, who, route) in [
            ("a principal runs their own verb", &r.ops, &ops),
            ("a stranger runs theirs", &r.mallory, &mallory),
            ("a visitor runs a stranger's", &r.visitor, &mallory),
            ("a host without authentication", &r.anon, &open),
        ] {
            r.judge(&mut fails, what, who, route, &[(&empty, true), (&plain, true), (&closed, false)]).await;
        }
    }
    report(fails);
}

/// `code:sub:` in the host's default needs no owner either: that subject's code publishes at an empty path whoever runs
/// it, and nobody else's does. The variable replaces the built-in default, so an owner without a list is not admitted.
#[tokio::test(flavor = "multi_thread")]
async fn code_in_the_hosts_default_admits_that_authors_verbs_where_nothing_is_stored() {
    let Some((_stores, rigs)) = rigs(&Cfg { inherit: false, default: Some("code:sub:{ops}") }).await else { return };
    let mut fails = Vec::new();
    for r in &rigs {
        let (ops, mallory, open) = three_verbs(r).await;
        let empty = nothing(r);
        let plain = r.plain(&r.mallory, "plain").await;
        for (what, who, route, admitted) in [
            ("the author runs the verb", &r.ops, &ops, true),
            ("a stranger runs it", &r.mallory, &ops, true),
            ("a visitor runs it", &r.visitor, &ops, true),
            ("the author runs a stranger's verb", &r.ops, &mallory, false),
            ("a stranger runs their own", &r.mallory, &mallory, false),
            ("a host without authentication", &r.anon, &open, false),
        ] {
            r.judge(&mut fails, what, who, route, &[(&empty, admitted), (&plain, admitted)]).await;
        }
    }
    report(fails);
}
