//! A write refused under a declared property's `acl` or `final` ends the verb's frame with that
//! refusal, whether or not the verb catches it (objects draft, "Declared Data Properties").
//! Native verbs and the `obj-remove-probe` component drive the `object` capability from a script
//! of one command per line, and go on after a refused one, which is what a catching verb does.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::Store;
use crate::tests::fault_store_tests::FaultStore;
use crate::tests::grants_tests::{backends, token, uniq, SECRET};
use crate::wasm_exec::{NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

/// Public read; bob (and the owner) may write.
pub(super) const OPEN: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"]}"#;
/// `OPEN` for a topic anyone may publish to.
const OPEN_TOPIC: &str =
    r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner","sub:bob"],"publish":["public"]}"#;
/// `OPEN` without bob's delete.
const SHUT: &str = r#"{"read":["public"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
pub(super) const OWNER_WRITES: &str = r#"{"read":["public"],"write":["owner"],"delete":["owner"]}"#;
pub(super) const OWNER_ONLY: &str = r#"{"read":["owner"],"write":["owner"],"delete":["owner"]}"#;

fn def(name: &str, scope: PropScope, final_: bool, write: Subject) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        scope,
        final_,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Public], write: vec![write] },
    }
}

/// `locked`/`slocked` admit no writer; `once`/`sonce`/`who` are write-once; `gated`/`sgated` admit whom `keeper` names;
/// `s*` are shared, and nobody reads `shid`.
fn declared() -> Vec<PropertyDef> {
    let nobody = || Subject::Sub("nobody".into());
    vec![
        def("locked", PropScope::Instance, false, nobody()),
        def("once", PropScope::Instance, true, Subject::Public),
        def("who", PropScope::Instance, true, Subject::Public),
        def("gated", PropScope::Instance, false, Subject::Prop("keeper".into())),
        def("sh", PropScope::Shared, false, Subject::Public),
        def("slocked", PropScope::Shared, false, nobody()),
        def("sonce", PropScope::Shared, true, Subject::Public),
        def("sgated", PropScope::Shared, false, Subject::Prop("keeper".into())),
        PropertyDef {
            acl: PropAcl { read: vec![nobody()], write: vec![Subject::Public] },
            ..def("shid", PropScope::Shared, false, Subject::Public)
        },
    ]
}

#[derive(Clone, Default)]
pub(super) struct Seen {
    lines: Arc<Mutex<Vec<String>>>,
    pub(super) runs: Arc<AtomicUsize>,
    /// For `shut`, which changes the store under the running call tree.
    store: Option<Arc<dyn Store>>,
    /// What the `mid` command does, once: a change made while the call is open.
    mid: Mid,
}

pub(super) type Mid = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

fn line<T>(r: Result<T, InvocationError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

fn interpreter(seen: Seen) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        seen.runs.fetch_add(1, Ordering::SeqCst);
        let input = String::from_utf8(ctx.input().to_vec()).unwrap();
        let mut out: Vec<String> = Vec::new();
        for l in input.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = l.split(' ').collect();
            let a = |i: usize| w.get(i).copied().unwrap_or("");
            let rest = |i: usize| w.get(i..).map(|r| r.join(" ")).unwrap_or_default();
            let res = match w[0] {
                "set" => line(ctx.set(a(1), a(2))),
                "setj" => line(ctx.set_value(a(1), &serde_json::from_str(a(2)).unwrap())),
                "setjat" => line(ctx.set_value_at(a(1), a(2), &serde_json::from_str(a(3)).unwrap())),
                "get" => ctx.get(a(1)).unwrap().unwrap_or_else(|| "<none>".into()),
                "big" => line(ctx.set(a(1), &"x".repeat(2 << 20))),
                "rm" => line(ctx.remove(a(1))),
                "getat" => ctx.get_at(a(1), a(2)).unwrap().unwrap_or_else(|| "<none>".into()),
                "setat" => line(ctx.set_at(a(1), a(2), a(3))),
                "upd" => line(ctx.update_at(a(1), a(2), a(3))),
                "rmat" => line(ctx.remove_at(a(1), a(2))),
                "subj" => line(ctx.set_subject(a(1))),
                "subjat" => line(ctx.set_subject_at(a(1), a(2))),
                "delat" => line(ctx.delete_at(a(1))),
                "del" => line(ctx.delete()),
                "pub" => line(ctx.publish(a(1), a(2), "{}")),
                "call" => match ctx.compose(a(1), rest(2).replace(";;", "\n").into_bytes()) {
                    Ok(b) => String::from_utf8_lossy(&b).replace('\n', ";;"),
                    Err(e) => line::<()>(Err(e)),
                },
                "sleep" => {
                    std::thread::sleep(std::time::Duration::from_millis(a(1).parse().unwrap()));
                    "ok".into()
                }
                "shut" => {
                    let store = seen.store.as_ref().unwrap();
                    let mut m = store.get_attrs(a(1)).unwrap();
                    m.insert("$policy".into(), SHUT.into());
                    store.put_attrs(a(1), &m).unwrap();
                    "ok".into()
                }
                "mid" => {
                    if let Some(f) = seen.mid.lock().unwrap().take() {
                        f();
                    }
                    "ok".into()
                }
                "raise" => {
                    return Err(InvocationError { code: a(1).into(), message: rest(2) });
                }
                other => panic!("unknown command {other}"),
            };
            seen.lines.lock().unwrap().push(format!("{l} => {res}"));
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    })
}

pub(super) struct Fx {
    pub(super) st: Arc<AppState>,
    exec: Arc<WasmtimeExecutor>,
    pub(super) seen: Seen,
    pub(super) root: String,
}

pub(super) struct Resp {
    pub(super) status: StatusCode,
    pub(super) headers: axum::http::HeaderMap,
    pub(super) body: String,
}

impl Resp {
    /// The `restact_code` of a problem body, or "" for a success.
    pub(super) fn code(&self) -> String {
        if self.status.is_success() {
            return String::new();
        }
        serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|v| v["restact_code"].as_str().map(String::from))
            .unwrap_or_default()
    }
    pub(super) fn is(&self, status: u16, code: &str) -> bool {
        self.status.as_u16() == status && self.code() == code
    }
}

impl Fx {
    pub(super) async fn new(store: Arc<dyn Store>, atomic: bool, runner: Option<&str>) -> Fx {
        Fx::build(store, atomic, false, runner).await
    }

    pub(super) async fn build(store: Arc<dyn Store>, atomic: bool, inheritance: bool, runner: Option<&str>) -> Fx {
        let mut exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        exec.set_atomic_invocation(atomic);
        exec.set_policy_inheritance(inheritance);
        let tag: String = uniq("rp").chars().filter(char::is_ascii_alphanumeric).collect::<String>().to_lowercase();
        let root = format!("rp{tag}");
        let seen = Seen { store: Some(store.clone()), ..Seen::default() };
        let spec = |props: Vec<PropertyDef>, wall_ms: u64| {
            let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            s.granted_data = true;
            s.granted_compose = true;
            s.granted_event = true;
            s.allowed_calls = ["*:run", "*:kid", "*:wrun"].into_iter().map(String::from).collect();
            s.limits.wall_clock_ms = wall_ms;
            s.data_properties = props;
            s
        };
        let route = |v: &str| format!("{root}/{{id}}:{v}");
        exec.register_native_verb(&route("run"), spec(declared(), 60_000), interpreter(seen.clone()));
        // A second verb of one object: a verb composing itself is a cycle.
        exec.register_native_verb(&route("kid"), spec(declared(), 60_000), interpreter(seen.clone()));
        exec.register_native_verb(&route("slow"), spec(Vec::new(), 1_000), interpreter(seen.clone()));
        // It declares nothing, so its frame starts with none of the shared state the other two declare.
        exec.register_native_verb(&route("bare"), spec(Vec::new(), 60_000), interpreter(seen.clone()));
        // A function, for an HTTP verb may compose no action.
        let mut change = NativeVerbSpec::new(VerbKind::Function, crate::policy::Policy::default_for("alice"));
        change.limits.wall_clock_ms = 60_000;
        exec.register_native_verb(&route("change"), change, interpreter(seen.clone()));
        let theirs = vec![def("theirs", PropScope::Shared, false, Subject::Public)];
        // Declared one level up, so it is not the shared state of any `{id}` verb.
        exec.register_native_verb(&format!("{root}:other"), spec(theirs, 60_000), interpreter(seen.clone()));
        let exec = Arc::new(exec);
        let st = crate::tests::http_tests::mk_state(exec.clone(), Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
        let st = Arc::new(st);
        crate::discovery::refresh_advertised_features(&st);
        if let Some(r) = runner {
            crate::bootstrap::bootstrap_js_runner(&st, r);
        }
        Fx { st, exec, seen, root }
    }

    pub(super) fn p(&self, rest: &str) -> String {
        format!("{}/{rest}", self.root)
    }

    /// The `run` verb for the objects of another folder, with no declaration.
    pub(super) fn run_below(&self, folder: &str) {
        let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
        spec.granted_data = true;
        spec.limits.wall_clock_ms = 60_000;
        self.exec.register_native_verb(&format!("{folder}/{{id}}:run"), spec, interpreter(self.seen.clone()));
    }

    /// Store an object owned by alice, past the declarations the data plane would enforce.
    pub(super) fn seed(&self, path: &str, members: Value, policy: &str) {
        let mut m: crate::store::Attrs =
            members.as_object().expect("object").iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        m.insert("$owner".into(), "alice".into());
        m.insert("$policy".into(), policy.into());
        self.st.store.put_attrs(path, &m).expect("seed");
    }

    /// The stored members without the host's `$` fields; empty when nothing is stored.
    pub(super) fn members(&self, path: &str) -> Value {
        let m = self.st.store.get_attrs(path).unwrap_or_default();
        Value::Object(m.into_iter().filter(|(k, _)| !k.starts_with('$')).collect())
    }

    pub(super) fn mid(&self, f: impl FnOnce() + Send + 'static) {
        *self.seen.mid.lock().unwrap() = Some(Box::new(f));
    }

    /// The record `{id}` verbs keep their shared values in.
    pub(super) fn shared_record(&self) -> String {
        format!("@shared/{}/{{id}}", self.root)
    }

    pub(super) async fn http(
        &self,
        method: &str,
        uri: &str,
        who: &str,
        extra: &[(&str, &str)],
        ctype: &str,
        body: &str,
    ) -> Resp {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", token(who)))
            .header(header::CONTENT_TYPE, ctype);
        for (k, v) in extra {
            b = b.header(*k, *v);
        }
        let resp = crate::grants::test_router(&self.st)
            .oneshot(b.body(Body::from(body.to_string())).expect("request"))
            .await
            .expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        Resp { status, headers, body: String::from_utf8_lossy(&bytes).to_string() }
    }

    pub(super) async fn run(&self, path: &str, verb: &str, ops: &str) -> Resp {
        self.run_as("bob", path, verb, &[], ops).await
    }

    pub(super) async fn run_as(&self, who: &str, path: &str, verb: &str, extra: &[(&str, &str)], ops: &str) -> Resp {
        self.http("POST", &format!("/act/{path}:{verb}"), who, extra, "text/plain", ops).await
    }

    /// What the verbs saw since the last call: one `<command> => <result>` per command.
    pub(super) fn take_lines(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lines.lock().unwrap())
    }

    fn events(&self, path: &str) -> Vec<String> {
        let (replay, _rx) = self.exec.event_bus().subscribe(path, 0);
        replay
            .iter()
            .filter_map(|e| serde_json::from_str::<Value>(&e.data).ok().map(|v| (e, v)))
            .map(|(_, v)| v["event"].as_str().unwrap_or("published").to_string())
            .collect()
    }
}

/// Another writer's member, stored past every gate.
pub(super) fn poke(store: &Arc<dyn Store>, path: &str, name: &str, value: &str) {
    let mut m = store.get_attrs(path).expect("store read");
    m.insert(name.into(), value.into());
    store.put_attrs(path, &m).expect("poke");
}

/// A declaration saved while a call is open: `later`, undeclared until then, becomes shared.
fn share_later(exec: &WasmtimeExecutor, root: &str) {
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.data_properties = vec![def("later", PropScope::Shared, false, Subject::Public)];
    exec.register_native_verb(&format!("{root}/{{id}}:late"), spec, Arc::new(|_: &mut NativeCtx| Ok(Vec::new())));
}

/// `{id}:onDelete`, which records what it reads of `sh`.
fn on_delete_hook(fx: &Fx) {
    let seen = fx.seen.clone();
    let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    spec.granted_data = true;
    spec.data_properties = declared();
    let hook = move |ctx: &mut NativeCtx| {
        let sh = ctx.get("sh").expect("read").unwrap_or_else(|| "<none>".into());
        seen.lines.lock().unwrap().push(format!("hook sh={sh}"));
        Ok(Vec::new())
    };
    fx.exec.register_native_verb(&format!("{}/{{id}}:onDelete", fx.root), spec, Arc::new(hook));
}

pub(super) fn check(bad: &mut Vec<String>, ok: bool, what: impl FnOnce() -> String) {
    if !ok {
        bad.push(what());
    }
}

pub(super) fn none(bad: &[String]) {
    assert!(bad.is_empty(), "{} failures:\n{}", bad.len(), bad.join("\n"));
}

/// Every write a declared property can refuse: the verb sees the error and goes on, and the call
/// still answers that refusal.
async fn rp_each_declared_refusal_ends_the_call_though_the_verb_goes_on() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (home, other) = (fx.p("home"), fx.p("other"));
            let start = json!({"locked":"x","once":"v","k":"0"});
            let slot = fx.run(&home, "run", "set sonce first").await;
            assert_eq!(slot.status, StatusCode::OK, "setup: {}", slot.body);
            let cells: Vec<(String, u16, &str)> = vec![
                ("set locked z".into(), 403, "forbidden"),
                ("set once w".into(), 409, "property-final"),
                ("rm locked".into(), 403, "forbidden"),
                ("rm once".into(), 409, "property-final"),
                ("set slocked z".into(), 403, "forbidden"),
                ("set sonce again".into(), 409, "property-final"),
                (format!("setat {other} locked z"), 403, "forbidden"),
                (format!("setat {other} once w"), 409, "property-final"),
                (format!("rmat {other} locked"), 403, "forbidden"),
                (format!("rmat {other} once"), 409, "property-final"),
                (format!("setat {home} locked z"), 403, "forbidden"),
            ];
            for (op, status, code) in cells {
                let what = format!("[{} atomic={atomic}] {op}", b.name);
                fx.seed(&home, start.clone(), OPEN);
                fx.seed(&other, start.clone(), OPEN);
                fx.take_lines();
                let r = fx.run(&home, "run", &op).await;
                let lines = fx.take_lines();
                let saw = format!("{op} => ERR:{code}:");
                assert!(lines.iter().any(|l| l.starts_with(&saw)), "{what}: the verb was not refused: {lines:?}");
                check(&mut bad, r.is(status, code), || format!("{what}: answered {} {}", r.status, r.body));
                assert_eq!(fx.members(&home), start, "{what}: stored state");
                assert_eq!(fx.members(&other), start, "{what}: foreign state");
            }
        }
    }
    none(&bad);
}

/// `set-subject` and `set-subject-at` are property writes, so `final` ends the call for them too.
async fn rp_a_refused_subject_write_ends_the_call() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let (home, other) = (fx.p("home"), fx.p("other"));
        for op in ["subj who".to_string(), format!("subjat {other} who")] {
            let what = format!("[{}] {op}", b.name);
            fx.seed(&home, json!({"who":"v"}), OPEN);
            fx.seed(&other, json!({"who":"v"}), OPEN);
            fx.take_lines();
            // The verb's owner calls, so no disclosure consent is in play.
            let r = fx.run_as("alice", &home, "run", &[], &op).await;
            let lines = fx.take_lines();
            let saw = format!("{op} => ERR:property-final:");
            assert!(lines.iter().any(|l| l.starts_with(&saw)), "{what}: not refused as final: {lines:?} {}", r.body);
            check(&mut bad, r.is(409, "property-final"), || format!("{what}: answered {} {}", r.status, r.body));
        }
    }
    none(&bad);
}

/// The first refusal is the answer, whatever the verb does or returns afterwards.
async fn rp_the_first_refusal_is_the_answer() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let home = fx.p("home");
        for (ops, status, code) in [
            ("set locked z\nset once w", 403, "forbidden"),
            ("set once w\nset locked z", 409, "property-final"),
            ("set once w\nraise probe-failed boom", 409, "property-final"),
            ("set locked z\nraise not-found boom", 403, "forbidden"),
            ("set once w\nset $reserved z", 409, "property-final"),
        ] {
            fx.seed(&home, json!({"locked":"x","once":"v"}), OPEN);
            let r = fx.run(&home, "run", ops).await;
            check(&mut bad, r.is(status, code), || format!("[{}] {ops:?}: {} {}", b.name, r.status, r.body));
        }
    }
    none(&bad);
}

/// Uncommitted writes of the frame are dropped, made before or after the refusal, instance and shared.
async fn rp_the_frames_buffered_writes_are_dropped() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (home, fresh) = (fx.p("home"), fx.p("fresh"));
            let start = json!({"locked":"x","k":"0"});
            for (path, label) in [(&home, "existing"), (&fresh, "new")] {
                let what = format!("[{} atomic={atomic} {label}]", b.name);
                if label == "existing" {
                    fx.seed(path, start.clone(), OPEN);
                }
                let before = fx.members(path);
                let refuse = if label == "new" { "set slocked z" } else { "set locked z" };
                let ops = format!("set before 1\nset sh 1\nrm k\n{refuse}\nset after 2\nset sh 2");
                fx.run(path, "run", &ops).await;
                let after = fx.members(path);
                check(&mut bad, after == before, || format!("{what}: stored {after}"));
                let shared = fx.run(&home, "run", "get sh").await;
                check(&mut bad, shared.body == "<none>", || format!("{what}: shared state kept {:?}", shared.body));
            }
        }
    }
    none(&bad);
}

/// After the refusal no write, `compose` or publish of the frame takes effect. A foreign write made
/// before it stays at the default level and is dropped under atomic invocation.
async fn rp_nothing_takes_effect_after_the_refusal() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let [home, early, late, gone, child, grandchild, topic] =
                ["home", "early", "late", "gone", "child", "gc", "topic"].map(|n| fx.p(n));
            fx.seed(&home, json!({"locked":"x","k":"0"}), OPEN);
            for p in [&early, &late, &gone, &child, &grandchild] {
                fx.seed(p, json!({"k":"0"}), OPEN);
            }
            // Bob runs the verb and owns the topic, so only the earlier refusal can stop the publish.
            let bobs: crate::store::Attrs =
                [("k".to_string(), json!("0")), ("$owner".to_string(), json!("bob"))].into_iter().collect();
            fx.st.store.put_attrs(&topic, &bobs).expect("store the topic object");
            let after = [
                "set open 1".to_string(),
                "rm k".to_string(),
                format!("setat {late} k 1"),
                format!("rmat {late} k"),
                format!("delat {gone}"),
                format!("call {child}:run setat {grandchild} k 1"),
                format!("pub {topic} late"),
            ];
            let ops = format!("setat {early} k 1\nset locked z\n{}", after.join("\n"));
            fx.run(&home, "run", &ops).await;
            let lines = fx.take_lines();
            assert!(lines.iter().any(|l| l.starts_with("set locked z => ERR:forbidden:")), "{what}: {lines:?}");
            for op in &after {
                let refused = lines.iter().any(|l| l.starts_with(&format!("{op} => ERR:")));
                check(&mut bad, refused, || format!("{what}: not refused: {op}"));
            }
            let want_early = if atomic { "0" } else { "1" };
            let got = fx.members(&early);
            check(&mut bad, got == json!({"k":want_early}), || format!("{what}: earlier foreign write: {got}"));
            for (name, p) in [("late", &late), ("gone", &gone), ("grandchild", &grandchild)] {
                let got = fx.members(p);
                check(&mut bad, got == json!({"k":"0"}), || format!("{what}: {name} changed: {got}"));
            }
            let events = fx.events(&topic);
            check(&mut bad, events.is_empty(), || format!("{what}: published after the refusal: {events:?}"));
        }
    }
    none(&bad);
}

/// Only the refused frame ends: the parent gets the child's error, goes on and commits its own writes.
async fn rp_a_refused_child_does_not_end_its_parent() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (refuse, code) in [("set locked z", "forbidden"), ("set once w", "property-final")] {
                let what = format!("[{} atomic={atomic} {code}]", b.name);
                let fx = Fx::new(b.store.clone(), atomic, None).await;
                let (home, side) = (fx.p("home"), fx.p("side"));
                fx.seed(&home, json!({"locked":"x","once":"v"}), OPEN);
                fx.seed(&side, json!({"k":"0"}), OPEN);
                // The child writes the object its parent writes, and a foreign one.
                let child = format!("set child 1;;set mine child;;setat {side} k 1;;{refuse}");
                let ops = format!("set mine parent\ncall {home}:kid {child}\nset after 2");
                let r = fx.run(&home, "run", &ops).await;
                assert_eq!(r.status, StatusCode::OK, "{what}: the parent caught it: {}", r.body);
                let out: Vec<&str> = r.body.lines().collect();
                let got_error = out[1].starts_with(&format!("ERR:{code}:"));
                check(&mut bad, got_error, || format!("{what}: parent got {:?}", out[1]));
                let want = json!({"locked":"x","once":"v","mine":"parent","after":"2"});
                let got = fx.members(&home);
                check(&mut bad, got == want, || format!("{what}: home {got}"));
                let side_now = fx.members(&side);
                let want_side = json!({"k": if atomic { "0" } else { "1" }});
                check(&mut bad, side_now == want_side, || format!("{what}: child's foreign write: {side_now}"));
            }
        }
    }
    none(&bad);
}

/// Label, command, expected code and request headers.
type Cell<'a> = (&'a str, String, &'a str, &'a [(&'a str, &'a str)]);

/// Refusals that are not a declared property's `acl` or `final` stay catchable.
async fn rp_other_refusals_stay_catchable() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let [home, other, ro, hidden] = ["home", "other", "ro", "hidden"].map(|n| fx.p(n));
            let scope = format!("\"{home}\"");
            let scoped = [("Restact-Write-Scope", scope.as_str())];
            let no_header: [(&str, &str); 0] = [];
            let cells: Vec<Cell<'_>> = vec![
                ("object policy", format!("setat {ro} k z"), "forbidden", &no_header),
                ("object policy, declared name", format!("setat {ro} locked z"), "forbidden", &no_header),
                ("object policy, final name", format!("rmat {ro} once"), "forbidden", &no_header),
                ("reserved name", "set $reserved z".into(), "forbidden", &no_header),
                ("reserved name, foreign", format!("setat {other} $owner z"), "forbidden", &no_header),
                ("another verb's shared state", "set theirs z".into(), "forbidden", &no_header),
                ("size limit", "big k".into(), "object-too-large", &no_header),
                ("not-found", format!("rmat {hidden} locked"), "not-found", &no_header),
                ("not-found, final", format!("rmat {hidden} once"), "not-found", &no_header),
                ("write scope", format!("setat {other} locked z"), "", &scoped),
            ];
            for (label, op, code, headers) in cells {
                let what = format!("[{} atomic={atomic}] {label}", b.name);
                fx.seed(&home, json!({"k":"0"}), OPEN);
                fx.seed(&other, json!({"once":"v","locked":"x"}), OPEN);
                fx.seed(&ro, json!({"once":"v","locked":"x"}), OWNER_WRITES);
                fx.seed(&hidden, json!({"once":"v","locked":"x"}), OWNER_ONLY);
                let r = fx.run_as("bob", &home, "run", headers, &format!("{op}\nset kept 1")).await;
                let out: Vec<&str> = r.body.lines().collect();
                let ok = r.status == StatusCode::OK
                    && out.len() == 2
                    && out[0].starts_with(&format!("ERR:{code}"))
                    && out[1] == "ok";
                check(&mut bad, ok, || format!("{what}: {} {}", r.status, r.body));
                let got = fx.members(&home);
                check(&mut bad, got == json!({"k":"0","kept":"1"}), || format!("{what}: home {got}"));
            }
        }
    }
    none(&bad);
}

/// A foreign write of a declared property to an object the caller may not read is answered as at an empty path,
/// and that answer, a declared property's refusal, ends the call at both.
async fn rp_a_hidden_object_refuses_a_declared_property_as_an_empty_path_does() {
    const WRITE_ONLY: &str = r#"{"read":["owner"],"write":["owner","sub:bob"],"delete":["owner"]}"#;
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let [home, absent, hidden, blind] = ["home", "absent", "hidden", "blind"].map(|n| fx.p(n));
            let stored = json!({"once":"v","locked":"x"});
            fx.seed(&hidden, stored.clone(), OWNER_ONLY);
            fx.seed(&blind, stored.clone(), WRITE_ONLY);
            let mut answers = Vec::new();
            for path in [&absent, &hidden, &blind] {
                let what = format!("[{} atomic={atomic}] {path}", b.name);
                fx.seed(&home, json!({"k":"0"}), OPEN);
                fx.take_lines();
                let r = fx.run_as("bob", &home, "run", &[], &format!("setat {path} locked z\nset kept 1")).await;
                let lines = fx.take_lines();
                check(&mut bad, r.is(403, "forbidden"), || format!("{what}: {} {}", r.status, r.body));
                check(&mut bad, lines.len() == 2 && lines[1].contains("ERR:forbidden:"), || {
                    format!("{what}: the later write was not refused: {lines:?}")
                });
                let got = fx.members(&home);
                check(&mut bad, got == json!({"k":"0"}), || format!("{what}: home {got}"));
                let same = |s: String| s.replace(path.as_str(), "PATH");
                answers.push((same(r.body), lines.into_iter().map(same).collect::<Vec<_>>()));
            }
            check(&mut bad, answers.iter().all(|a| *a == answers[0]), || {
                format!("[{} atomic={atomic}] the answers differ: {answers:?}", b.name)
            });
            assert_eq!(fx.members(&absent), json!({}));
            assert_eq!(fx.members(&hidden), stored);
            assert_eq!(fx.members(&blind), stored);
        }
    }
    none(&bad);
}

/// A limit hit after the refusal still decides the outcome.
async fn rp_a_timeout_after_the_refusal_decides() {
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"locked":"x"}), OPEN);
        let r = fx.run(&home, "slow", "set before 1\nset locked z\nsleep 1500").await;
        let lines = fx.take_lines();
        assert!(lines.iter().any(|l| l.starts_with("set locked z => ERR:forbidden:")), "{lines:?}");
        assert!(r.is(504, "timeout"), "[{}] {} {}", b.name, r.status, r.body);
        assert_eq!(fx.members(&home), json!({"locked":"x"}), "[{}]", b.name);
    }
}

/// A keyed call stores the refusal as its outcome: a replay answers it without running the verb.
async fn rp_a_keyed_call_stores_the_refusal() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let home = fx.p("home");
        for (i, (op, status, code)) in
            [("set once w", 409, "property-final"), ("set locked z", 403, "forbidden")].into_iter().enumerate()
        {
            fx.seed(&home, json!({"locked":"x","once":"v"}), OPEN);
            let key = format!("\"{}-{i}\"", uniq("key"));
            let headers = [("Idempotency-Key", key.as_str())];
            let runs = fx.seen.runs.load(Ordering::SeqCst);
            let first = fx.run_as("bob", &home, "run", &headers, op).await;
            let again = fx.run_as("bob", &home, "run", &headers, op).await;
            assert_eq!(fx.seen.runs.load(Ordering::SeqCst), runs + 1, "[{}] {op}: the replay ran the verb", b.name);
            for (which, r) in [("first", &first), ("replay", &again)] {
                check(&mut bad, r.is(status, code), || format!("[{}] {op} {which}: {} {}", b.name, r.status, r.body));
            }
        }
    }
    none(&bad);
}

/// A keyed call stores the refusal of its own frame only: a child's that the parent caught before failing on its
/// own is not stored, and an HTTP verb's releases the key like its every answer from 400 up (ADR-0161 D14).
async fn rp_a_keyed_call_stores_its_own_refusal_only() {
    let runner = have_runner();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, runner.as_deref()).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"once":"v"}), OPEN);
        let key = format!("\"{}\"", uniq("key"));
        let headers = [("Idempotency-Key", key.as_str())];
        let ops = format!("call {home}:kid set once w\nraise probe-failed boom");
        let runs = fx.seen.runs.load(Ordering::SeqCst);
        for which in ["first", "retry"] {
            let r = fx.run_as("bob", &home, "run", &headers, &ops).await;
            assert!(!r.status.is_success() && r.code() != "property-final", "[{}] {which}: {}", b.name, r.body);
        }
        assert_eq!(fx.seen.runs.load(Ordering::SeqCst), runs + 4, "[{}] the retry ran parent and child", b.name);

        if runner.is_none() {
            continue;
        }
        let src = r#"function invoke(i){ try{ obj.set("once","z"); }catch(e){} return "ran"; }"#;
        deploy_js(&fx, "once", "&http=true", src).await;
        let key = format!("\"{}\"", uniq("key"));
        let headers = [("Idempotency-Key", key.as_str())];
        let first = fx.run_as("bob", &home, "once", &headers, "").await;
        assert!(first.is(409, "property-final"), "[{}] http verb: {} {}", b.name, first.status, first.body);
        // Without a stored value the write passes, so a stored refusal would show here.
        fx.seed(&home, json!({}), OPEN);
        let again = fx.run_as("bob", &home, "once", &headers, "").await;
        assert_eq!((again.status, again.body.as_str()), (StatusCode::OK, "ran"), "[{}] the retry runs", b.name);
    }
}

/// A limit reached after a caught refusal is the answer, though a script reports it as an error of its own.
async fn rp_a_heap_limit_after_the_refusal_decides() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"once":"v"}), OPEN);
        let src = r#"function invoke(i){ try{ obj.set("once","z"); }catch(e){} var a=[]; for(;;){ a.push("x".repeat(1048576) + a.length); } }"#;
        deploy_js(&fx, "heap", "&fuel=10000000000", src).await;
        let r = fx.run_as("bob", &home, "heap", &[], "").await;
        assert!(r.is(507, "memory-limit"), "[{}] {} {}", b.name, r.status, r.body);
    }
}

/// A hook's refusal is not the caller's answer: a keyed call that then fails for another reason is not stored.
async fn rp_a_hooks_refusal_is_not_stored_for_the_caller() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        let (home, side) = (fx.p("home"), fx.p("side"));
        fx.seed(&home, json!({}), OPEN);
        fx.seed(&side, json!({}), OPEN);
        let src = r#"function invoke(i){ try{ obj.set("once","q"); }catch(e){} return "ran"; }"#;
        deploy_js(&fx, "onChange", "", src).await;
        // The child's commit fires the refused hook; the parent's delete, shut by then, is refused when it commits.
        let src = format!(
            r#"function invoke(i){{ obj.delete(); return compose("{side}:kid", "set once z\nshut {home}"); }}"#
        );
        deploy_js(&fx, "drop", "&calls=*:kid", &src).await;
        let key = format!("\"{}\"", uniq("key"));
        let headers = [("Idempotency-Key", key.as_str())];
        let first = fx.run_as("bob", &home, "drop", &headers, "").await;
        assert!(first.is(403, "forbidden"), "[{}] {} {}", b.name, first.status, first.body);
        let runs = fx.seen.runs.load(Ordering::SeqCst);
        // Open again, so the retry reaches the child.
        fx.seed(&home, json!({}), OPEN);
        fx.run_as("bob", &home, "drop", &headers, "").await;
        assert!(fx.seen.runs.load(Ordering::SeqCst) > runs, "[{}] the retry did not run the verb", b.name);
    }
}

fn built(rel: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

pub(super) fn have_runner() -> Option<String> {
    let p = built("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    if p.exists() {
        return Some(p.to_string_lossy().into_owned());
    }
    assert!(std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"), "js-runner not built");
    eprintln!("  (skip) js-runner unavailable");
    None
}

/// Count each object's hook runs on `<root>/hits`.
async fn hooks(fx: &Fx) {
    let hits = fx.p("hits");
    fx.seed(&hits, json!({}), r#"{"read":["public"],"write":["public"],"delete":["owner"]}"#);
    for (hook, prefix) in [("onChange", "h_"), ("onCreate", "c_"), ("onDelete", "d_")] {
        let src = format!(
            r#"function invoke(i){{ var e={{}}; try{{e=JSON.parse(i);}}catch(x){{}} var k="{prefix}"+String(e.object||"direct").replace(/[^A-Za-z0-9]/g,"_"); var n=Number(obj.getAt("{hits}",k)||"0")+1; obj.setAt("{hits}",k,String(n)); return "ran"; }}"#
        );
        deploy_js(fx, hook, "", &src).await;
    }
}

pub(super) async fn deploy_js(fx: &Fx, verb: &str, extra: &str, src: &str) {
    let q = format!(
        "verb={}/{{id}}:{verb}&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000{extra}",
        fx.root
    );
    let r = fx.http("POST", &format!("/act/modules?{q}"), "bob", &[], "text/javascript", src).await;
    assert_eq!(r.status, StatusCode::CREATED, "deploy {verb}: {}", r.body);
}

/// Change, create and delete events and hook runs of `path`.
fn traces(fx: &Fx, path: &str) -> (Vec<String>, [u64; 3]) {
    let hits = fx.members(&fx.p("hits"));
    let key = path.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    let n = |p: &str| hits[format!("{p}{key}")].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
    (fx.events(path), [n("h_"), n("c_"), n("d_")])
}

/// A dropped write publishes no event and runs no hook; the same write, not refused, does both.
async fn rp_dropped_writes_send_no_event_and_run_no_hook() {
    let Some(runner) = have_runner() else { return };
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, Some(&runner)).await;
            hooks(&fx).await;
            // The bound writes are buffered at both levels; the foreign ones under atomic invocation.
            let writes = |tag: &str| {
                let [own, changed, made, gone] = ["own", "chg", "new", "del"].map(|n| fx.p(&format!("{tag}-{n}")));
                fx.seed(&own, json!({"locked":"x","k":"0"}), OPEN);
                let mut ops = vec!["set k 1".to_string()];
                let mut paths = vec![own.clone()];
                if atomic {
                    fx.seed(&changed, json!({"k":"0"}), OPEN);
                    fx.seed(&gone, json!({"k":"0"}), OPEN);
                    ops.extend([format!("setat {changed} k 1"), format!("setat {made} k 1"), format!("delat {gone}")]);
                    paths.extend([changed, made, gone]);
                }
                (own, ops.join("\n"), paths)
            };
            let (own, ops, paths) = writes("ok");
            let r = fx.run(&own, "run", &ops).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: control: {}", r.body);
            for p in &paths {
                let (events, runs) = traces(&fx, p);
                assert!(!events.is_empty(), "{what}: control: no event for {p}");
                assert!(runs.iter().sum::<u64>() > 0, "{what}: control: no hook for {p}");
            }
            let (own, ops, paths) = writes("no");
            fx.run(&own, "run", &format!("{ops}\nset locked z")).await;
            for p in &paths {
                let (events, runs) = traces(&fx, p);
                check(&mut bad, events.is_empty() && runs == [0; 3], || format!("{what}: {p}: {events:?} {runs:?}"));
            }
        }
    }
    none(&bad);
}

/// An HTTP-shaped verb's events wait for the commit, so a refused frame publishes none of them.
async fn rp_an_http_verbs_buffered_events_are_not_sent() {
    let Some(runner) = have_runner() else { return };
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, Some(&runner)).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"locked":"x"}), OPEN);
        for (verb, name, refused) in [("pubok", "open", false), ("pubno", "locked", true)] {
            let topic = fx.p(&format!("topic-{verb}"));
            fx.seed(&topic, json!({"k":"0"}), OPEN_TOPIC);
            let src = format!(
                r#"function invoke(i){{ publish("{topic}","before","{{}}"); var saw="ok"; try{{ obj.set("{name}","z"); }}catch(e){{ saw="caught"; }} try{{ publish("{topic}","after","{{}}"); }}catch(e){{}} return saw; }}"#
            );
            deploy_js(&fx, verb, "&http=true&event=allow", &src).await;
            let r = fx.run(&home, verb, "").await;
            if refused {
                let events = fx.events(&topic);
                assert!(r.is(403, "forbidden") && events.is_empty(), "[{}] {} {} {events:?}", b.name, r.status, r.body);
            } else {
                assert_eq!((r.status, r.body.as_str()), (StatusCode::OK, "ok"), "[{}] control", b.name);
                assert_eq!(fx.events(&topic).len(), 2, "[{}] control: both events are sent", b.name);
            }
        }
    }
}

fn probe() -> Option<Vec<u8>> {
    let path = built("../examples/obj-remove-probe/target/wasm32-wasip1/release/obj_remove_probe.wasm");
    let wasm = std::fs::read(&path).ok();
    if wasm.is_none() {
        crate::tests::require_artifact::missing(
            crate::tests::require_artifact::Artifact::Demo,
            "obj_remove_probe.wasm",
        );
    }
    wasm
}

/// Deploy the probe component as the fixture's `:wrun`.
async fn deploy_probe(fx: &Fx, wasm: &[u8]) {
    let q = format!("verb={}/{{id}}:wrun&kind=action&exec=public&object=allow&wall_ms=30000", fx.root);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/act/modules?{q}"))
        .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(wasm.to_vec()))
        .unwrap();
    let resp = crate::grants::test_router(&fx.st).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::CREATED, "deploy the probe");
}

/// A trap after the refusal still decides the outcome.
async fn rp_a_trap_after_the_refusal_decides() {
    let Some(wasm) = probe() else { return };
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        deploy_probe(&fx, &wasm).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"once":"v"}), OPEN);
        let alone = fx.run(&home, "wrun", "trap").await;
        assert!(alone.is(500, "trap"), "[{}] control: {} {}", b.name, alone.status, alone.body);
        let r = fx.run(&home, "wrun", "set before 1\nset once w\ntrap").await;
        assert!(r.is(500, "trap"), "[{}] {} {}", b.name, r.status, r.body);
        assert_eq!(fx.members(&home), json!({"once":"v"}), "[{}]", b.name);
    }
}

/// A declared property refuses no binary write (their members are reserved), but after a refusal the frame's
/// binary writes are refused like any other.
async fn rp_no_binary_write_takes_effect_after_the_refusal() {
    let Some(wasm) = probe() else { return };
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            deploy_probe(&fx, &wasm).await;
            let [home, held, empty] = ["home", "held", "empty"].map(|n| fx.p(n));
            for p in [&home, &held, &empty] {
                fx.seed(p, json!({"once":"v"}), OPEN);
            }
            let setup = fx.run(&home, "wrun", &format!("setbat {held} text/plain old")).await;
            assert_eq!(setup.body, "ok", "{what}: setup {}", setup.status);
            let blob = |p: &str| fx.st.store.get_attrs(p).expect("attrs").get("$blob").cloned();
            let before = blob(&held);
            assert!(before.is_some(), "{what}: setup stored no bytes");
            let ops =
                format!("set once w\nsetb text/plain new\nsetbat {empty} text/plain new\nsetbat {held} text/plain new");
            for ops in [ops, format!("set once w\nrmbat {held}")] {
                let r = fx.run(&home, "wrun", &ops).await;
                check(&mut bad, r.is(409, "property-final"), || format!("{what} {ops:?}: {} {}", r.status, r.body));
                check(&mut bad, blob(&held) == before, || format!("{what} {ops:?}: held bytes changed"));
                check(&mut bad, blob(&empty).is_none() && blob(&home).is_none(), || format!("{what} {ops:?}: stored"));
            }
        }
    }
    none(&bad);
}

/// The same for a component: a refusal it goes on past, an error of its own, and as a child.
async fn rp_a_component_verbs_refusal_ends_its_frame() {
    let Some(wasm) = probe() else { return };
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            deploy_probe(&fx, &wasm).await;
            let (home, side) = (fx.p("home"), fx.p("side"));
            let start = json!({"locked":"x","once":"v","k":"0"});
            for (ops, status, code) in [
                ("set open 1\nset once w\nset after 2", 409, "property-final"),
                ("rm k\nrm locked\nfail", 403, "forbidden"),
                ("set locked z\nraise not-found boom", 403, "forbidden"),
            ] {
                fx.seed(&home, start.clone(), OPEN);
                let r = fx.run(&home, "wrun", ops).await;
                check(&mut bad, r.is(status, code), || format!("{what} {ops:?}: {} {}", r.status, r.body));
                let got = fx.members(&home);
                check(&mut bad, got == start, || format!("{what} {ops:?}: stored {got}"));
            }
            // `set-at-if`, on the bound object and a foreign one: a matching write is refused as final,
            // a mismatch stays catchable.
            // Atomic invocation does not admit `set-at-if`.
            if !atomic {
                for (ops, status, code) in [
                    (format!("setatif {home} once w v"), 409, "property-final"),
                    (format!("setatif {side} once w v"), 409, "property-final"),
                    (format!("setatif {side} locked w x"), 403, "forbidden"),
                ] {
                    fx.seed(&home, start.clone(), OPEN);
                    fx.seed(&side, start.clone(), OPEN);
                    let r = fx.run(&home, "wrun", &ops).await;
                    check(&mut bad, r.is(status, code), || format!("{what} {ops:?}: {} {}", r.status, r.body));
                    assert_eq!(fx.members(&side), start, "{what} {ops:?}");
                }
                fx.seed(&home, start.clone(), OPEN);
                fx.seed(&side, start.clone(), OPEN);
                let r = fx.run(&home, "wrun", &format!("setatif {side} k w nope\nset kept 1")).await;
                let caught = r.status == StatusCode::OK && r.body.starts_with("ERR:precondition-failed:");
                check(&mut bad, caught, || format!("{what} CAS mismatch: {} {}", r.status, r.body));
            }
            fx.seed(&home, start.clone(), OPEN);
            fx.seed(&side, json!({"k":"0"}), OPEN);
            let child = format!("set child 1;;setat {side} k 1;;set once w");
            // A native parent composing the component: the refusal stays in the child's frame.
            let r = fx.run(&home, "run", &format!("call {home}:wrun {child}\nset after 2")).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: the parent caught it: {}", r.body);
            check(&mut bad, r.body.starts_with("ERR:property-final:"), || format!("{what}: parent got {}", r.body));
            let mut want = start.clone();
            want["after"] = "2".into();
            let got = fx.members(&home);
            check(&mut bad, got == want, || format!("{what}: home {got}"));
            let want_side = json!({"k": if atomic { "0" } else { "1" }});
            let side_now = fx.members(&side);
            check(&mut bad, side_now == want_side, || format!("{what}: child's foreign write: {side_now}"));
        }
    }
    none(&bad);
}

/// A frame buffers a write, then composes a verb that commits first and makes a declared `final` or `acl` refuse
/// it. The refusal shows only when the frame commits, and it is still the answer.
async fn rp_a_declared_refusal_found_at_commit_ends_the_call() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            // What the frame writes, whether that is on the other object, what its child writes, and the refusal.
            let cells = [
                ("final", "set once parent", false, "set once child", 409, "property-final"),
                ("final removal", "rm once", false, "set once child", 409, "property-final"),
                ("final shared", "set sonce parent", false, "set sonce child", 409, "property-final"),
                ("final foreign", "once parent", true, "set once child", 409, "property-final"),
                ("acl", "set gated parent", false, "set keeper child", 403, "forbidden"),
                ("acl shared", "set sgated parent", false, "set keeper child", 403, "forbidden"),
                ("acl foreign", "gated parent", true, "set keeper child", 403, "forbidden"),
            ];
            for (label, write, foreign, child_write, status, code) in cells {
                // Below the atomic level a foreign write commits at its call, so nothing is left to refuse.
                if foreign && !atomic {
                    continue;
                }
                let what = format!("[{} atomic={atomic} {label}]", b.name);
                let fx = Fx::new(b.store.clone(), atomic, None).await;
                let (home, side) = (fx.p("home"), fx.p("side"));
                // `gated` admits the subject `keeper` names, which is the caller until the child writes it.
                let seed = json!({"k":"0","keeper":"bob"});
                fx.seed(&home, seed.clone(), OPEN);
                fx.seed(&side, seed.clone(), OPEN);
                let target = if foreign { &side } else { &home };
                let write = if foreign { format!("setat {side} {write}") } else { write.to_string() };
                let ops = format!("set mine 1\n{write}\ncall {target}:kid set child 1;;{child_write}\nset after 2");
                let r = fx.run(&home, "run", &ops).await;
                let lines = fx.take_lines();
                let accepted = lines.iter().filter(|l| l.ends_with("=> ok")).count();
                assert_eq!(accepted, 5, "{what}: every write is accepted at its call: {lines:?}");
                check(&mut bad, r.is(status, code), || format!("{what}: {} {}", r.status, r.body));
                // The child's own commit stays; nothing of the refused frame lands.
                let name = child_write.split(' ').nth(1).unwrap();
                let kept = fx.run(target, "run", &format!("get {name}")).await;
                check(&mut bad, kept.body == "child", || format!("{what}: {name} is now {:?}", kept.body));
                let mut want = seed.clone();
                want["child"] = json!("1");
                if name != "sonce" {
                    want[name] = json!("child");
                }
                let got = fx.members(target);
                check(&mut bad, got == want, || format!("{what}: stored {got}"));
                let shared = fx.run(&home, "run", "get sgated").await;
                check(&mut bad, shared.body == "<none>", || format!("{what}: sgated is now {:?}", shared.body));
                if foreign {
                    let got = fx.members(&home);
                    check(&mut bad, got == seed, || format!("{what}: home {got}"));
                }
            }
        }
    }
    none(&bad);
}

/// A verb that does not declare the shared write-once name itself is refused all the same, whether the value was
/// stored before the call or during it. Where the host finds it, at the call or at commit, does not matter.
async fn rp_a_shared_final_holds_for_a_verb_that_does_not_declare_it() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for write in ["set sonce second", "rm sonce"] {
                for during in [false, true] {
                    let what = format!("[{} atomic={atomic} {write} during={during}]", b.name);
                    let fx = Fx::new(b.store.clone(), atomic, None).await;
                    let home = fx.p("home");
                    fx.seed(&home, json!({"k":"0"}), OPEN);
                    let mut ops = format!("set mine 1\n{write}");
                    if during {
                        ops.push_str(&format!("\ncall {home}:kid set sonce first"));
                    } else {
                        let r = fx.run(&home, "run", "set sonce first").await;
                        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
                    }
                    let r = fx.run(&home, "bare", &ops).await;
                    check(&mut bad, r.is(409, "property-final"), || format!("{what}: {} {}", r.status, r.body));
                    let kept = fx.run(&home, "run", "get sonce").await;
                    check(&mut bad, kept.body == "first", || format!("{what}: sonce is now {:?}", kept.body));
                    let got = fx.members(&home);
                    check(&mut bad, got == json!({"k":"0"}), || format!("{what}: home {got}"));
                }
            }
        }
    }
    none(&bad);
}

/// A racing change to the object's own `$policy` is not a declared property's refusal, but it ends the call too.
async fn rp_a_policy_refusal_at_commit_is_the_answer() {
    let mut bad = Vec::new();
    for b in backends() {
        let fx = Fx::new(b.store.clone(), false, None).await;
        let home = fx.p("home");
        fx.seed(&home, json!({"k":"0"}), OPEN);
        let (store, path) = (fx.st.store.clone(), home.clone());
        fx.mid(move || poke(&store, &path, "$policy", OWNER_WRITES));
        let r = fx.run(&home, "run", "set k 1\nmid").await;
        check(&mut bad, r.is(403, "forbidden"), || format!("[{}] {} {}", b.name, r.status, r.body));
        let got = fx.members(&home);
        check(&mut bad, got == json!({"k":"0"}), || format!("[{}] stored {got}", b.name));
    }
    none(&bad);
}

/// A `prop:` list is judged against what is stored, so a call that names itself in the property and then writes
/// the guarded one is refused at the write, with no other writer involved.
async fn rp_a_call_cannot_admit_itself_by_writing_the_named_property() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (guarded, stored) in [
                ("gated", json!({"k":"0"})),
                ("gated", json!({"k":"0","keeper":"alice"})),
                ("sgated", json!({"k":"0"})),
                ("sgated", json!({"k":"0","keeper":"alice"})),
            ] {
                let what = format!("[{} atomic={atomic} {guarded} stored={stored}]", b.name);
                let fx = Fx::new(b.store.clone(), atomic, None).await;
                let home = fx.p("home");
                fx.seed(&home, stored.clone(), OPEN);
                fx.take_lines();
                let r = fx.run(&home, "run", &format!("set keeper bob\nset {guarded} mine")).await;
                let lines = fx.take_lines();
                let admitted = lines.first().is_some_and(|l| l == "set keeper bob => ok");
                assert!(admitted, "{what}: the named property itself is open: {lines:?}");
                let saw = format!("set {guarded} mine => ERR:forbidden:");
                let refused = lines.get(1).is_some_and(|l| l.starts_with(&saw));
                check(&mut bad, refused, || format!("{what}: the call admitted it: {lines:?}"));
                check(&mut bad, r.is(403, "forbidden"), || format!("{what}: {} {}", r.status, r.body));
                let got = fx.members(&home);
                check(&mut bad, got == stored, || format!("{what}: stored {got}"));
                let shared = fx.run(&home, "run", "get sgated").await;
                check(&mut bad, shared.body == "<none>", || format!("{what}: sgated is now {:?}", shared.body));
            }
        }
    }
    none(&bad);
}

/// A verb that composed the frame refused at commit gets the refusal as an ordinary error and goes on.
async fn rp_a_parent_catches_a_childs_refusal_at_commit() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (home, side) = (fx.p("home"), fx.p("side"));
            fx.seed(&home, json!({"k":"0"}), OPEN);
            fx.seed(&side, json!({"k":"0"}), OPEN);
            let ops =
                format!("call {home}:kid set mine 1;;set once first;;call {home}:run set once second\nset after 2");
            let r = fx.run(&side, "run", &ops).await;
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
            check(&mut bad, r.body.starts_with("ERR:property-final:"), || format!("{what}: parent got {}", r.body));
            let got = fx.members(&home);
            check(&mut bad, got == json!({"k":"0","once":"second"}), || format!("{what}: home {got}"));
            let got = fx.members(&side);
            check(&mut bad, got == json!({"k":"0","after":"2"}), || format!("{what}: side {got}"));
        }
    }
    none(&bad);
}

/// A property's refusal is the answer before an object's own, whichever record is judged first.
async fn rp_an_objects_refusal_does_not_hide_a_propertys() {
    let mut bad = Vec::new();
    for b in backends() {
        for (dropped, refused) in [("a", "b"), ("b", "a")] {
            // How the first record is refused: the object's own `$policy`, or its size cap.
            for full in [false, true] {
                for (write, want) in [
                    ("gated", Some((403, "forbidden"))),
                    ("once", Some((409, "property-final"))),
                    ("later", Some((503, "unavailable"))),
                    ("free", None),
                ] {
                    let what = format!("[{} dropped={dropped} full={full} {write}]", b.name);
                    let fx = Fx::new(b.store.clone(), true, None).await;
                    let (x, y) = (fx.p(dropped), fx.p(refused));
                    fx.seed(&x, json!({}), OPEN);
                    fx.seed(&y, json!({"keeper":"bob"}), OPEN);
                    let (store, exec, root) = (fx.st.store.clone(), fx.exec.clone(), fx.root.clone());
                    let (x2, y2) = (x.clone(), y.clone());
                    fx.mid(move || {
                        if full {
                            poke(&store, &x2, "filler", &"f".repeat((1 << 20) - 300));
                        } else {
                            poke(&store, &x2, "$policy", OWNER_WRITES);
                        }
                        match write {
                            "gated" => poke(&store, &y2, "keeper", "alice"),
                            "once" => poke(&store, &y2, "once", "first"),
                            "later" => share_later(&exec, &root),
                            _ => {}
                        }
                    });
                    let note = "n".repeat(500);
                    let ops = format!("setat {x} note {note}\nsetat {y} {write} mine\nmid");
                    let r = fx.run(&fx.p("z"), "run", &ops).await;
                    let answered = match want {
                        Some((status, code)) => r.is(status, code),
                        None if full => r.is(413, "object-too-large"),
                        None => r.is(403, "forbidden"),
                    };
                    check(&mut bad, answered, || format!("{what}: {} {}", r.status, r.body));
                    let dropped_stored = fx.members(&x).get("note").is_some();
                    let other = fx.members(&y).get(write).cloned();
                    let kept = if write == "once" { Some(json!("first")) } else { None };
                    check(&mut bad, !dropped_stored && other == kept, || {
                        format!("{what}: stored note={dropped_stored} {write}={other:?}")
                    });
                }
            }
        }
    }
    none(&bad);
}

/// A name made shared after the commit resolved it answers `503`, never a silent drop.
async fn rp_a_scope_change_inside_the_commit_is_not_a_silent_drop() {
    let mut bad = Vec::new();
    for b in backends() {
        let fault = FaultStore::new(b.store.clone());
        let fx = Fx::build(fault.clone(), true, true, None).await;
        let (x, parent) = (fx.p("deep/x"), fx.p("deep"));
        fx.seed(&x, json!({}), OPEN);
        // `x` loses its own `$policy` mid-call, so only the commit walks to its parent, after it has resolved `later`.
        let (fault2, exec, root) = (fault.clone(), fx.exec.clone(), fx.root.clone());
        let saved = Arc::new(AtomicUsize::new(0));
        let saved2 = saved.clone();
        let (store, x2) = (fx.st.store.clone(), x.clone());
        fx.mid(move || {
            store.put_attrs(&x2, &crate::store::Attrs::new()).expect("strip");
            let save = move || {
                share_later(&exec, &root);
                saved2.fetch_add(1, Ordering::SeqCst);
            };
            fault2.after_next_get_attrs(&parent, Box::new(save));
        });
        let r = fx.run(&fx.p("z"), "run", &format!("setat {x} later mine\nmid")).await;
        assert_eq!(saved.load(Ordering::SeqCst), 1, "[{}] the declaration was never saved", b.name);
        check(&mut bad, r.is(503, "unavailable"), || format!("[{}] {} {}", b.name, r.status, r.body));
        let got = fx.members(&x);
        check(&mut bad, got == json!({}), || format!("[{}] stored {got}", b.name));
    }
    none(&bad);
}

/// A bound delete beside a shared write the commit refuses: nothing is deleted, hooked or announced.
async fn rp_a_delete_beside_a_refused_shared_write_does_nothing() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            on_delete_hook(&fx);
            let d = fx.p("d");
            fx.seed(&d, json!({"k":"0"}), OPEN);
            let (store, record) = (fx.st.store.clone(), fx.shared_record());
            fx.mid(move || poke(&store, &record, "sonce", "first"));
            fx.take_lines();
            let r = fx.run(&d, "run", "set sonce mine\ndel\nmid").await;
            check(&mut bad, r.is(409, "property-final"), || format!("{what}: {} {}", r.status, r.body));
            let got = fx.members(&d);
            check(&mut bad, got == json!({"k":"0"}), || format!("{what}: stored {got}"));
            let lines = fx.take_lines();
            check(&mut bad, !lines.iter().any(|l| l.starts_with("hook ")), || format!("{what}: {lines:?}"));
            let events = fx.events(&d);
            check(&mut bad, events.is_empty(), || format!("{what}: events {events:?}"));
        }
    }
    none(&bad);
}

/// A delete's own refusal comes before a refused shared write, so a caller who lost access is answered the same
/// whether the object is still there or another call removed it.
async fn rp_a_refused_delete_answers_before_a_refused_shared_write() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            for (during, status, code) in
                [("hidden", 409, "conflict"), ("gone", 409, "conflict"), ("shut", 403, "forbidden")]
            {
                let what = format!("[{} atomic={atomic} {during}]", b.name);
                let fx = Fx::new(b.store.clone(), atomic, None).await;
                on_delete_hook(&fx);
                let d = fx.p("d");
                fx.seed(&d, json!({"k":"0"}), OPEN);
                let (store, record, path) = (fx.st.store.clone(), fx.shared_record(), d.clone());
                fx.mid(move || {
                    poke(&store, &record, "sonce", "first");
                    match during {
                        "gone" => store.delete_attrs(&path).expect("delete"),
                        "hidden" => poke(&store, &path, "$policy", OWNER_ONLY),
                        _ => poke(&store, &path, "$policy", SHUT),
                    }
                });
                fx.take_lines();
                let r = fx.run(&d, "run", "set sh mine\nset sonce mine\ndel\nmid").await;
                check(&mut bad, r.is(status, code), || format!("{what}: {} {}", r.status, r.body));
                let shared = fx.st.store.get_attrs(&fx.shared_record()).expect("store read");
                let kept = shared.len() == 1 && shared.get("sonce").is_some_and(|v| v == "first");
                check(&mut bad, kept, || format!("{what}: shared {shared:?}"));
                let got = fx.members(&d);
                let want = if during == "gone" { json!({}) } else { json!({"k":"0"}) };
                check(&mut bad, got == want, || format!("{what}: stored {got}"));
                let lines = fx.take_lines();
                check(&mut bad, !lines.iter().any(|l| l.starts_with("hook ")), || format!("{what}: {lines:?}"));
                let events = fx.events(&d);
                check(&mut bad, events.is_empty(), || format!("{what}: events {events:?}"));
            }
        }
    }
    none(&bad);
}

/// The `503` of a redeclared property releases the Idempotency-Key: the same send runs again.
async fn rp_a_redeclared_answer_releases_the_key() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let x = fx.p("x");
            fx.seed(&x, json!({}), OPEN);
            let (exec, root) = (fx.exec.clone(), fx.root.clone());
            fx.mid(move || share_later(&exec, &root));
            let key = format!("\"again-{}\"", fx.root);
            let headers = [("Idempotency-Key", key.as_str())];
            let ops = "set later mine\nmid";
            let first = fx.run_as("bob", &x, "run", &headers, ops).await;
            check(&mut bad, first.is(503, "unavailable"), || format!("{what}: {} {}", first.status, first.body));
            let second = fx.run_as("bob", &x, "run", &headers, ops).await;
            let runs = fx.seen.runs.load(Ordering::SeqCst);
            let ran = second.status == StatusCode::OK && runs == 2;
            check(&mut bad, ran, || format!("{what}: {runs} runs, {} {}", second.status, second.body));
        }
    }
    none(&bad);
}

/// `onDelete` runs once the call's shared writes are stored, and reads the new value.
async fn rp_a_delete_hook_reads_the_shared_write() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            on_delete_hook(&fx);
            let d = fx.p("d");
            fx.seed(&d, json!({"k":"0"}), OPEN);
            poke(&fx.st.store, &fx.shared_record(), "sh", "old");
            fx.take_lines();
            let r = fx.run(&d, "run", "set sh new\ndel").await;
            check(&mut bad, r.status == StatusCode::OK, || format!("{what}: {} {}", r.status, r.body));
            let got = fx.members(&d);
            check(&mut bad, got == json!({}), || format!("{what}: stored {got}"));
            let lines = fx.take_lines();
            check(&mut bad, lines.last().is_some_and(|l| l == "hook sh=new"), || format!("{what}: {lines:?}"));
        }
    }
    none(&bad);
}

/// The shared put fails after the bound delete: `503`. Below the atomic level the delete stands, with its hook.
async fn rp_a_shared_put_that_fails_after_a_delete() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fault = FaultStore::new(b.store.clone());
            let fx = Fx::new(fault.clone(), atomic, None).await;
            on_delete_hook(&fx);
            let d = fx.p("d");
            fx.seed(&d, json!({"k":"0"}), OPEN);
            fault.fail_put_attrs(&fx.shared_record());
            fx.take_lines();
            let r = fx.run(&d, "run", "set sh new\ndel").await;
            check(&mut bad, r.is(503, "unavailable"), || format!("{what}: {} {}", r.status, r.body));
            let got = fx.members(&d);
            let want = if atomic { json!({"k":"0"}) } else { json!({}) };
            check(&mut bad, got == want, || format!("{what}: stored {got}"));
            let hooked = fx.take_lines().iter().any(|l| l.starts_with("hook "));
            let events = fx.events(&d);
            // The delete's boundary is on the bus before the batch, so a failed batch leaves it behind.
            let kept = hooked != atomic && events == ["onDelete"];
            check(&mut bad, kept, || format!("{what}: hook={hooked} events={events:?}"));
        }
    }
    none(&bad);
}

/// Two calls that each read a shared counter before either stores it: one of them must not answer success.
async fn rp_overlapping_calls_do_not_both_count() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = 60_000;
            spec.data_properties = declared();
            let both_read = std::sync::Barrier::new(2);
            let count = move |ctx: &mut NativeCtx| {
                let n = ctx.get("sh")?.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + 1;
                both_read.wait();
                ctx.set("sh", &n.to_string())?;
                Ok(n.to_string().into_bytes())
            };
            fx.exec.register_native_verb(&format!("{}/{{id}}:count", fx.root), spec, Arc::new(count));
            let (x, y) = (fx.p("x"), fx.p("y"));
            fx.seed(&x, json!({}), OPEN);
            fx.seed(&y, json!({}), OPEN);
            let (one, two) = tokio::join!(fx.run(&x, "count", ""), fx.run(&y, "count", ""));
            let ok = [&one, &two].iter().filter(|r| r.status == StatusCode::OK).count();
            check(&mut bad, ok == 1, || {
                format!("{what}: {ok} calls counted to 1: {} {:?}, {} {:?}", one.status, one.body, two.status, two.body)
            });
        }
    }
    none(&bad);
}

/// Sixty calls through two objects, each adding one: no two successes return the same number.
async fn rp_a_shared_counter_never_repeats_a_number() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Arc::new(Fx::new(b.store.clone(), atomic, None).await);
            let mut spec = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
            spec.granted_data = true;
            spec.limits.wall_clock_ms = 60_000;
            spec.data_properties = declared();
            let tick = |ctx: &mut NativeCtx| {
                let n = ctx.get("sh")?.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
                ctx.set("sh", &n.to_string())?;
                Ok(n.to_string().into_bytes())
            };
            fx.exec.register_native_verb(&format!("{}/{{id}}:tick", fx.root), spec, Arc::new(tick));
            for o in ["x", "y"] {
                fx.seed(&fx.p(o), json!({}), OPEN);
            }
            let mut calls = tokio::task::JoinSet::new();
            for i in 0..60 {
                let (fx, path) = (fx.clone(), fx.p(if i % 2 == 0 { "x" } else { "y" }));
                calls.spawn(async move { fx.run(&path, "tick", "").await });
            }
            let answers = calls.join_all().await;
            let numbers: Vec<&str> =
                answers.iter().filter(|r| r.status == StatusCode::OK).map(|r| r.body.as_str()).collect();
            let distinct: std::collections::BTreeSet<&str> = numbers.iter().copied().collect();
            check(&mut bad, !numbers.is_empty() && distinct.len() == numbers.len(), || {
                format!("[{} atomic={atomic}] {} successes, {} distinct numbers", b.name, numbers.len(), distinct.len())
            });
        }
    }
    none(&bad);
}

/// A value of the shared record changes while the call is open: the call is refused if it read that value and writes the
/// record, and then nothing of it is stored.
async fn rp_a_changed_shared_value_refuses_the_write() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (x, y, rec) = (fx.p("x"), fx.p("y"), fx.shared_record());
            // (the script, the value before, the value another call leaves, whether the call is refused)
            let mut cells: Vec<(String, Option<&str>, Option<&str>, bool)> = vec![
                ("get sh\nmid\nset sh 9".into(), Some("1"), Some("2"), true),
                ("get sh\nmid\nset sh 9".into(), None, Some("2"), true),
                ("get sh\nmid\nset sh 9".into(), Some("1"), None, true),
                ("get sh\nmid\nrm sh".into(), Some("1"), Some("2"), true),
                ("get sh\nmid\nset sonce 9".into(), Some("1"), Some("2"), true),
                ("get sh\nmid\nset k 7\nset sh 9".into(), Some("1"), Some("2"), true),
                ("get sh\nmid\nset sh 9\ndel".into(), Some("1"), Some("2"), true),
                (format!("getat {x} sh\nmid\nset sh 9"), Some("1"), Some("2"), true),
                (format!("getat {y} sh\nmid\nset sh 9"), Some("1"), Some("2"), true),
                (format!("getat {y} sh\nmid\nset sh 9"), None, Some("2"), true),
                (format!("get sh\nmid\ngetat {x} sh\nset sh 9"), Some("1"), Some("2"), true),
                (format!("mid\ngetat {x} sh\nget sh\nset sh 9"), Some("1"), Some("2"), true),
                (format!("mid\ngetat {x} sh\nset sh 9"), Some("1"), Some("2"), false),
                (format!("set sh 5\ngetat {y} sh\nmid\nset sh 9"), Some("1"), Some("2"), true),
                ("get sh\nmid\nset sh 9".into(), Some("1"), Some("1"), false),
                ("mid\nset sh 9".into(), Some("1"), Some("2"), false),
                ("set sh 5\nget sh\nmid\nset sh 9".into(), Some("1"), Some("2"), false),
                ("get sonce\nmid\nset sh 9".into(), Some("1"), Some("2"), false),
                ("get sh\nmid\nset k 7".into(), Some("1"), Some("2"), false),
            ];
            if atomic {
                cells.push((format!("get sh\nmid\nsetat {y} k 7\nset sh 9"), Some("1"), Some("2"), true));
            }
            for (ops, before, after, refused) in cells {
                let what = format!("[{} atomic={atomic}] {before:?} to {after:?}: {}", b.name, ops.replace('\n', "; "));
                for o in [&x, &y] {
                    fx.seed(o, json!({"k":"0"}), OPEN);
                }
                let put = |store: &Arc<dyn Store>, rec: &str, v: Option<&str>| {
                    let row = v.map(|v| ("sh".to_string(), Value::from(v))).into_iter().collect();
                    store.put_attrs(rec, &row).expect("the shared record");
                };
                put(&fx.st.store, &rec, before);
                let (store, key) = (fx.st.store.clone(), rec.clone());
                fx.mid(move || put(&store, &key, after));
                let events = fx.events(&x).len();
                let r = fx.run(&x, "run", &ops).await;
                if !refused {
                    check(&mut bad, r.status == StatusCode::OK, || format!("{what}: {} {}", r.status, r.body));
                    continue;
                }
                check(&mut bad, r.is(409, "conflict"), || format!("{what}: {} {}", r.status, r.body));
                let left = after.map_or(json!({}), |v| json!({ "sh": v }));
                let got = (fx.members(&rec), fx.members(&x), fx.members(&y));
                let want = (left, json!({"k":"0"}), json!({"k":"0"}));
                check(&mut bad, got == want, || format!("{what}: stored {got:?}"));
                check(&mut bad, fx.events(&x).len() == events, || format!("{what}: published {:?}", fx.events(&x)));
            }
        }
    }
    none(&bad);
}

/// A composed verb of the same definition stores the shared value: `get` still answers from the parent's start, so the
/// parent's write is refused; `get-at` reads the stored value, so its write is kept.
async fn rp_a_composed_change_of_a_shared_value() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (x, y, rec) = (fx.p("x"), fx.p("y"), fx.shared_record());
            for (read, refused) in [("get sh".to_string(), true), (format!("getat {x} sh"), false)] {
                fx.seed(&x, json!({}), OPEN);
                fx.seed(&y, json!({}), OPEN);
                poke(&fx.st.store, &rec, "sh", "1");
                let r = fx.run(&x, "run", &format!("call {y}:kid set sh 2\n{read}\nset sh 3")).await;
                let what = format!("[{} atomic={atomic}] {read}: {} {}", b.name, r.status, r.body);
                check(&mut bad, if refused { r.is(409, "conflict") } else { r.status == StatusCode::OK }, || {
                    what.clone()
                });
                let want = json!({ "sh": if refused { "2" } else { "3" } });
                check(&mut bad, fx.members(&rec) == want, || format!("{what}: stored {}", fx.members(&rec)));
            }
        }
    }
    none(&bad);
}

/// A `get-at` of the bound path before its object is stored reads the shared value, which the commit compares.
async fn rp_a_shared_value_read_while_creating_is_compared() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (x, rec) = (fx.p("x"), fx.shared_record());
            poke(&fx.st.store, &rec, "sh", "1");
            let (store, key) = (fx.st.store.clone(), rec.clone());
            fx.mid(move || poke(&store, &key, "sh", "2"));
            let r = fx.run(&x, "run", &format!("getat {x} sh\nmid\nset sh 9")).await;
            let what = format!("[{} atomic={atomic}] {} {}", b.name, r.status, r.body);
            check(&mut bad, r.is(409, "conflict"), || what.clone());
            let got = fx.members(&rec);
            check(&mut bad, got == json!({ "sh": "2" }), || format!("{what}: stored {got}"));
        }
    }
    none(&bad);
}

/// A caller who may not read a shared value is not told by a refusal that it changed.
async fn rp_a_hidden_shared_value_refuses_nothing() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (x, y, rec) = (fx.p("x"), fx.p("y"), fx.shared_record());
            fx.seed(&y, json!({}), OPEN);
            for read in ["get shid".to_string(), format!("getat {x} shid"), format!("getat {y} shid")] {
                fx.seed(&x, json!({}), OPEN);
                poke(&fx.st.store, &rec, "shid", "1");
                let (store, key) = (fx.st.store.clone(), rec.clone());
                fx.mid(move || poke(&store, &key, "shid", "2"));
                let r = fx.run(&x, "run", &format!("{read}\nmid\nset sh 9")).await;
                let ok = r.status == StatusCode::OK && r.body.starts_with("<none>");
                check(&mut bad, ok, || format!("[{} atomic={atomic}] {read}: {} {}", b.name, r.status, r.body));
            }
        }
    }
    none(&bad);
}

/// A declared refusal answers before the conflict, and the conflict releases the call's `Idempotency-Key`.
async fn rp_a_shared_conflict_order_and_key() {
    let mut bad = Vec::new();
    for b in backends() {
        for atomic in [false, true] {
            let what = format!("[{} atomic={atomic}]", b.name);
            let fx = Fx::new(b.store.clone(), atomic, None).await;
            let (x, rec) = (fx.p("x"), fx.shared_record());
            fx.seed(&x, json!({}), OPEN);
            poke(&fx.st.store, &rec, "sh", "1");
            let (store, key) = (fx.st.store.clone(), rec.clone());
            fx.mid(move || poke(&store, &key, "sh", "2"));
            let idem = format!("\"shared-{}\"", fx.root);
            let headers = [("Idempotency-Key", idem.as_str())];
            let ops = "get sh\nmid\nset sh 9";
            let first = fx.run_as("bob", &x, "run", &headers, ops).await;
            check(&mut bad, first.is(409, "conflict"), || format!("{what}: {} {}", first.status, first.body));
            let second = fx.run_as("bob", &x, "run", &headers, ops).await;
            let ran = second.status == StatusCode::OK && fx.seen.runs.load(Ordering::SeqCst) == 2;
            check(&mut bad, ran, || format!("{what} again: {} {}", second.status, second.body));
            let (store, key) = (fx.st.store.clone(), rec.clone());
            fx.mid(move || {
                poke(&store, &key, "sh", "3");
                poke(&store, &key, "sonce", "theirs");
            });
            let r = fx.run(&x, "run", "get sh\nmid\nset sonce mine\nset sh 9").await;
            check(&mut bad, r.is(409, "property-final"), || format!("{what} order: {} {}", r.status, r.body));
        }
    }
    none(&bad);
}

macro_rules! cases {
    ($($name:ident => $case:ident,)+) => {
        $(
            #[test]
            fn $name() {
                crate::tests::test_support::run_isolated_async_cases!(unpaused; $case);
            }
        )+
    };
}

cases! {
    refused_property_write_each_path => rp_each_declared_refusal_ends_the_call_though_the_verb_goes_on,
    refused_property_write_subject => rp_a_refused_subject_write_ends_the_call,
    refused_property_write_first_wins => rp_the_first_refusal_is_the_answer,
    refused_property_write_drops_buffer => rp_the_frames_buffered_writes_are_dropped,
    refused_property_write_closes_the_frame => rp_nothing_takes_effect_after_the_refusal,
    refused_property_write_only_the_child_ends => rp_a_refused_child_does_not_end_its_parent,
    refused_property_write_other_refusals_stay_catchable => rp_other_refusals_stay_catchable,
    refused_property_write_hidden_as_absent => rp_a_hidden_object_refuses_a_declared_property_as_an_empty_path_does,
    refused_property_write_timeout_decides => rp_a_timeout_after_the_refusal_decides,
    refused_property_write_keyed_call => rp_a_keyed_call_stores_the_refusal,
    refused_property_write_keyed_own_only => rp_a_keyed_call_stores_its_own_refusal_only,
    refused_property_write_no_event_or_hook => rp_dropped_writes_send_no_event_and_run_no_hook,
    refused_property_write_http_events => rp_an_http_verbs_buffered_events_are_not_sent,
    refused_property_write_component => rp_a_component_verbs_refusal_ends_its_frame,
    refused_property_write_trap_decides => rp_a_trap_after_the_refusal_decides,
    refused_property_write_heap_limit_decides => rp_a_heap_limit_after_the_refusal_decides,
    refused_property_write_hook_not_stored => rp_a_hooks_refusal_is_not_stored_for_the_caller,
    refused_property_write_no_binary_write => rp_no_binary_write_takes_effect_after_the_refusal,
    refused_property_write_at_commit => rp_a_declared_refusal_found_at_commit_ends_the_call,
    refused_property_write_names_itself => rp_a_call_cannot_admit_itself_by_writing_the_named_property,
    refused_property_write_shared_undeclared => rp_a_shared_final_holds_for_a_verb_that_does_not_declare_it,
    refused_property_write_at_commit_policy_refuses => rp_a_policy_refusal_at_commit_is_the_answer,
    refused_property_write_at_commit_caught => rp_a_parent_catches_a_childs_refusal_at_commit,
    refused_property_write_at_commit_before_an_objects => rp_an_objects_refusal_does_not_hide_a_propertys,
    refused_property_write_at_commit_one_rule => rp_a_scope_change_inside_the_commit_is_not_a_silent_drop,
    refused_property_write_at_commit_delete => rp_a_delete_beside_a_refused_shared_write_does_nothing,
    refused_property_write_delete_answers_first => rp_a_refused_delete_answers_before_a_refused_shared_write,
    refused_property_write_at_commit_key => rp_a_redeclared_answer_releases_the_key,
    refused_property_write_delete_hook_order => rp_a_delete_hook_reads_the_shared_write,
    shared_update_two_callers => rp_overlapping_calls_do_not_both_count,
    shared_update_changed_value => rp_a_changed_shared_value_refuses_the_write,
    shared_update_composed => rp_a_composed_change_of_a_shared_value,
    shared_update_creating => rp_a_shared_value_read_while_creating_is_compared,
    shared_update_hidden_value => rp_a_hidden_shared_value_refuses_nothing,
    shared_update_order_and_key => rp_a_shared_conflict_order_and_key,
    shared_update_counter => rp_a_shared_counter_never_repeats_a_number,
    refused_property_write_delete_then_fault => rp_a_shared_put_that_fails_after_a_delete,
}
