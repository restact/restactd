//! What a running verb's write answers when the declaration of the property changed during the call (ADR-0080).
//!
//! Every held case parks the invocation on a read of a gate object, so no case depends on timing. Tables run on
//! every store and report all their wrong answers at once, without printing what was written.

use std::hash::BuildHasher;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::policy::{PropAcl, PropScope, PropertyDef, Subject};
use crate::store::{AclRecord, Attrs, PropertyDefRecord};
use crate::tests::grants_tests::{backends, token};
use crate::tests::running_read_rules_tests::{assert_still_parked, open_rules, principal, Cfg, Fx, MEMBER};
use crate::wasm_exec::{InvokeError, NativeCtx, NativeHandler, NativeVerbSpec, VerbKind, WasmtimeExecutor};
use crate::InvocationError;

pub(super) const NEW: &str = "fixture-new-3";
const LEVELS: [bool; 2] = [false, true];

#[path = "running_write_rules_cas_tests.rs"]
mod cas;
#[path = "running_write_rules_isolation_tests.rs"]
mod isolation;
#[path = "property_max_bytes_commit_tests.rs"]
mod max_bytes;
#[path = "running_write_rules_more_tests.rs"]
mod more;
#[path = "running_write_rules_shared_tests.rs"]
mod shared;

pub(super) type Seen = Arc<Mutex<Vec<String>>>;

pub(super) fn line(r: Result<(), InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("ERR:{}:{}", e.code, e.message),
    }
}

/// The refusal a write meets at the call: `unavailable`, naming no property.
fn refused_at_call(l: &str) -> bool {
    l.starts_with("ERR:unavailable:") && !l.contains(MEMBER)
}

/// The refusal a call meets at its commit: `unavailable`, to be sent again in a second.
pub(super) fn refused_at_commit(r: &Result<(), InvokeError>) -> bool {
    matches!(r, Err(InvokeError::Busy { detail, retry_after_secs: 1 }) if !detail.contains(MEMBER))
}

/// One command per input line: `hold g`, `get n`, `set n v`, `subject n`, `setat p n v`, `update p n v`,
/// `remove n`, `delete`. Each answer is kept as it is made, so it is there when the commit then fails.
fn writer(seen: Seen) -> NativeHandler {
    Arc::new(move |ctx: &mut NativeCtx| {
        let input = String::from_utf8_lossy(ctx.input()).to_string();
        seen.lock().expect("answers").clear();
        for l in input.lines() {
            let w: Vec<&str> = l.split(' ').collect();
            let answer = match w[..] {
                ["hold", g] => line(ctx.get_at(g, "x").map(|_| ())),
                ["get", n] => line(ctx.get(n).map(|_| ())),
                ["set", n, v] => line(ctx.set(n, v)),
                ["update", p, n, v] => line(ctx.update_at(p, n, v)),
                ["subject", n] => line(ctx.set_subject(n)),
                ["setat", p, n, v] => line(ctx.set_at(p, n, v)),
                ["remove", n] => line(ctx.remove(n)),
                ["delete"] => line(ctx.delete()),
                _ => "ERR:unknown-command:".to_string(),
            };
            seen.lock().expect("answers").push(answer);
        }
        Ok(Vec::new())
    })
}

pub(super) fn action_spec(data_properties: Vec<PropertyDef>) -> NativeVerbSpec {
    let mut s = NativeVerbSpec::new(VerbKind::Action, crate::policy::Policy::default_for("alice"));
    s.granted_data = true;
    s.limits.wall_clock_ms = 60_000;
    s.data_properties = data_properties;
    s
}

pub(super) fn register_writer(exec: &WasmtimeExecutor, route: &str) -> Seen {
    let seen = Seen::default();
    exec.register_native_verb(route, action_spec(Vec::new()), writer(seen.clone()));
    seen
}

pub(super) fn native_prop(scope: PropScope) -> PropertyDef {
    PropertyDef {
        name: MEMBER.to_string(),
        scope,
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: PropAcl { read: vec![Subject::Owner], write: vec![Subject::Public] },
    }
}

pub(super) fn record(scope: &str, read: &[&str], write: &[&str]) -> PropertyDefRecord {
    let strings = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    PropertyDefRecord {
        name: MEMBER.to_string(),
        scope: scope.to_string(),
        final_: false,
        ty: None,
        default: None,
        max_bytes: None,
        inherit: false,
        acl: AclRecord { read: strings(read), write: strings(write) },
    }
}

pub(super) fn deploy_declarer(exec: &WasmtimeExecutor, route: &str) {
    let mut o = crate::tests::link_at_deploy_tests::opts(VerbKind::Action, false, false);
    o.policy = crate::policy::Policy::default_for("alice");
    o.deployed_by = Some("alice".to_string());
    exec.deploy(route, &crate::tests::link_at_deploy_tests::verb_component(""), o).expect("deploy the declaring verb");
}

/// Writes the declarations of the verb at `route`. A write that leaves none opens the closed ones first.
pub(super) fn set_props(exec: &WasmtimeExecutor, route: &str, props: Vec<PropertyDefRecord>) {
    if props.is_empty() {
        open_rules(exec, route);
    }
    let wrote = exec.set_properties(route, props, Some("alice".to_string()), None);
    assert!(matches!(wrote, Some(Ok(crate::executors::PropsWrite::Saved(_)))), "setup: write the declarations");
}

/// Declares MEMBER at `route`, readable by the owner, deploying a verb of alice's there first when there is none.
fn declare(fx: &Fx, route: &str, scope: &str) {
    if fx.st.store.deployment(route).expect("deployment read").is_none() {
        deploy_declarer(&fx.exec, route);
    }
    set_props(&fx.exec, route, vec![record(scope, &["owner"], &["public"])]);
}

fn keep(fx: &Fx) -> String {
    format!("{}/{{id}}:keep", fx.root)
}

fn shared_key(fx: &Fx) -> String {
    format!("@shared/{}/{{id}}", fx.root)
}

fn row(fx: &Fx, path: &str) -> Attrs {
    fx.st.store.get_attrs(path).expect("read")
}

/// Takes members off the stored row, past the data plane.
fn forget(fx: &Fx, path: &str, names: &[&str]) {
    let mut attrs = row(fx, path);
    for name in names {
        attrs.remove(*name);
    }
    fx.st.store.put_attrs(path, &attrs).expect("reset");
}

fn held_value(fx: &Fx) -> bool {
    row(fx, &fx.o()).contains_key(MEMBER) || row(fx, &shared_key(fx)).contains_key(MEMBER)
}

async fn delete_code(fx: &Fx, route: &str) {
    open_rules(&fx.exec, route);
    delete_code_as_declared(fx, route).await;
}

/// For a verb whose closed declarations another verb keeps.
async fn delete_code_as_declared(fx: &Fx, route: &str) {
    let (status, body) = fx.send("DELETE", &format!("{route}/code"), "application/json", "").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "remove the declaring verb: {body}");
}

/// Removes the verb that declares at the pattern.
async fn delete_code_at(fx: &Fx) {
    delete_code(fx, &keep(fx)).await;
}

/// The ways a declaration goes. A redeploy of an uploaded verb keeps its declarations, so that one is a native
/// registered again without them.
#[derive(Clone, Copy, Debug)]
enum How {
    CodeDelete,
    PropsWrite,
    Redeploy,
}

const HOWS: [How; 3] = [How::CodeDelete, How::PropsWrite, How::Redeploy];

fn declare_for(fx: &Fx, how: How, scope: &str) {
    match how {
        How::Redeploy => {
            let scope = if scope == "shared" { PropScope::Shared } else { PropScope::Instance };
            fx.exec.register_native_verb(&keep(fx), action_spec(vec![native_prop(scope)]), writer(Seen::default()));
        }
        _ => declare(fx, &keep(fx), scope),
    }
}

async fn remove_for(fx: &Fx, how: How) {
    match how {
        How::CodeDelete => delete_code(fx, &keep(fx)).await,
        How::PropsWrite => set_props(&fx.exec, &keep(fx), Vec::new()),
        How::Redeploy => {
            register_writer(&fx.exec, &keep(fx));
        }
    }
}

/// Invokes `route` as `who` on its own thread, runs `during` while it is parked at the gate, and returns how the
/// call ended.
pub(super) async fn parked<F, Fut>(
    fault: &crate::tests::fault_store_tests::FaultStore,
    exec: &Arc<WasmtimeExecutor>,
    gate: &str,
    who: &str,
    route: &str,
    input: &str,
    during: F,
) -> Result<(), InvokeError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let park = fault.park_next_get_attrs(gate);
    let exec = exec.clone();
    let (route, pr, input) = (route.to_string(), principal(who), input.as_bytes().to_vec());
    let th = std::thread::spawn(move || exec.invoke(&route, Some(VerbKind::Action), &pr, input).map(|_| ()));
    assert!(park.wait_reached(Duration::from_secs(60)), "the gate read never came, so the case would be vacuous");
    let since = Instant::now();
    during().await;
    assert_still_parked(since);
    park.release();
    th.join().expect("invocation thread")
}

/// [`parked`] for the `w` verb of the fixture's object, as alice.
async fn held<F, Fut>(fx: &Fx, input: &str, during: F) -> Result<(), InvokeError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let route = format!("{}:w", fx.o());
    parked(&fx.fault, &fx.exec, &fx.gate(), "alice", &route, input, during).await
}

async fn fixture(store: Arc<dyn crate::store::Store>, cfg: Cfg) -> (Fx, Seen) {
    let fx = Fx::new(store, cfg).await;
    fx.put(&fx.o(), json!({ "x": "1" })).await;
    let seen = register_writer(&fx.exec, &format!("{}/{{id}}:w", fx.root));
    (fx, seen)
}

fn answers(seen: &Seen) -> Vec<String> {
    seen.lock().expect("answers").clone()
}

#[tokio::test]
async fn a_set_after_the_declaration_went_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for scope in ["instance", "shared"] {
                for how in HOWS {
                    let n = format!("[{}] atomic={atomic} {scope} {how:?}", b.name);
                    let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                    declare_for(&fx, how, scope);
                    let o = fx.o();
                    let ops = format!(
                        "{}\nset {MEMBER} {NEW}\nsubject {MEMBER}\nsetat {o} {MEMBER} {NEW}\nset other kept",
                        fx.hold()
                    );
                    let out = held(&fx, &ops, || remove_for(&fx, how)).await;
                    let lines = answers(&seen);
                    assert_eq!(lines.len(), 5, "{n}: every command ran");
                    for (at, what) in [(1, "set"), (2, "set-subject"), (3, "set-at of the bound path")] {
                        if !refused_at_call(&lines[at]) {
                            wrong.push(format!("{n}: {what} is not refused at the call"));
                        }
                    }
                    if out.is_err() || lines[4] != "ok" || row(&fx, &o).get("other") != Some(&json!("kept")) {
                        wrong.push(format!("{n}: the call does not go on"));
                    }
                    if held_value(&fx) {
                        wrong.push(format!("{n}: the value is stored"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// Change events of the object, and runs of the pattern's onChange hook.
fn traces(fx: &Fx, hooks: &AtomicUsize) -> (usize, usize) {
    (fx.exec.event_bus().subscribe(&fx.o(), 0).0.len(), hooks.load(Ordering::SeqCst))
}

#[tokio::test]
async fn a_set_before_the_removal_is_refused_at_the_commit() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for scope in ["instance", "shared"] {
                for how in HOWS {
                    let n = format!("[{}] atomic={atomic} {scope} {how:?}", b.name);
                    let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                    declare_for(&fx, how, scope);
                    let hooks = Arc::new(AtomicUsize::new(0));
                    let count = hooks.clone();
                    fx.exec.register_native_verb(
                        &format!("{}/{{id}}:onChange", fx.root),
                        action_spec(Vec::new()),
                        Arc::new(move |_: &mut NativeCtx| {
                            count.fetch_add(1, Ordering::SeqCst);
                            Ok(Vec::new())
                        }),
                    );
                    let ops = format!("set note n\nset {MEMBER} {NEW}\n{}", fx.hold());

                    let before = traces(&fx, &hooks);
                    let control = held(&fx, &ops, || async {}).await;
                    assert!(control.is_ok(), "{n}: control: the call commits while the declaration stands");
                    let after = traces(&fx, &hooks);
                    assert!(after.0 > before.0 && after.1 > before.1, "{n}: control: an event and a hook run");
                    forget(&fx, &fx.o(), &["note", MEMBER]);
                    fx.st.store.delete_attrs(&shared_key(&fx)).expect("clear the shared state");

                    let (stored, before) = (row(&fx, &fx.o()), traces(&fx, &hooks));
                    let out = held(&fx, &ops, || remove_for(&fx, how)).await;
                    assert_eq!(answers(&seen), ["ok", "ok", "ok"], "{n}: the writes were made before the removal");
                    if !refused_at_commit(&out) {
                        wrong.push(format!("{n}: the commit is not refused"));
                    }
                    if row(&fx, &fx.o()) != stored || held_value(&fx) {
                        wrong.push(format!("{n}: something of the call is stored"));
                    }
                    if traces(&fx, &hooks) != before {
                        wrong.push(format!("{n}: an event or a hook run follows"));
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn earlier_writes_stay_only_at_the_conditional_level() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, _seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let p = format!("{}/p", fx.root);
            fx.put(&p, json!({ "x": "1" })).await;
            declare(&fx, &keep(&fx), "instance");
            let ops = format!("setat {p} note first\nset {MEMBER} {NEW}\n{}", fx.hold());
            let out = held(&fx, &ops, || delete_code_at(&fx)).await;
            if !refused_at_commit(&out) {
                wrong.push(format!("{n}: the commit is not refused"));
            }
            if row(&fx, &p).contains_key("note") == atomic {
                wrong.push(format!("{n}: the earlier write of another object"));
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// At the conditional level another object is loaded by the write itself, so it has no earlier declaration.
#[tokio::test]
async fn a_conditional_write_of_another_object_after_the_removal_is_stored() {
    for b in backends() {
        let n = b.name;
        let (fx, seen) = fixture(b.store.clone(), Cfg::default()).await;
        let p = format!("{}/p", fx.root);
        fx.put(&p, json!({ "x": "1" })).await;
        declare(&fx, &keep(&fx), "instance");
        let ops = format!("{}\nsetat {p} {MEMBER} {NEW}", fx.hold());
        let out = held(&fx, &ops, || delete_code_at(&fx)).await;
        assert!(out.is_ok() && answers(&seen)[1] == "ok", "[{n}] the write is admitted");
        assert!(row(&fx, &p).contains_key(MEMBER), "[{n}] and stored");
    }
}

/// At the atomic level a held object is judged from its own load.
#[tokio::test]
async fn a_held_object_is_judged_by_its_own_load() {
    let mut wrong = Vec::new();
    for b in backends() {
        let n = b.name;
        let (fx, seen) = fixture(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
        let (home, p) = (format!("{}/home", fx.root), format!("{}/p", fx.root));
        fx.put(&home, json!({ "x": "1" })).await;
        fx.put(&p, json!({ "x": "1" })).await;
        let route = format!("{home}:w");
        let (gate, hold) = (fx.gate(), fx.hold());
        let set = format!("setat {p} {MEMBER} {NEW}");
        // (name, commands, the line that is refused)
        let cases = [
            ("loaded before, written after", format!("setat {p} note n\n{hold}\n{set}"), Some(2)),
            ("loaded after", format!("{hold}\n{set}"), None),
        ];
        for (case, ops, refused) in cases {
            declare(&fx, &keep(&fx), "instance");
            forget(&fx, &p, &["note", MEMBER]);
            let out = parked(&fx.fault, &fx.exec, &gate, "alice", &route, &ops, || delete_code_at(&fx)).await;
            let lines = answers(&seen);
            let ok = out.is_ok()
                && match refused {
                    Some(at) => refused_at_call(&lines[at]) && !row(&fx, &p).contains_key(MEMBER),
                    None => lines.iter().all(|l| l == "ok") && row(&fx, &p).contains_key(MEMBER),
                };
            if !ok {
                wrong.push(format!("[{n}] {case}"));
            }
        }
        declare(&fx, &keep(&fx), "instance");
        forget(&fx, &p, &["note", MEMBER]);
        let ops = format!("{set}\n{hold}");
        let out = parked(&fx.fault, &fx.exec, &gate, "alice", &route, &ops, || delete_code_at(&fx)).await;
        assert_eq!(answers(&seen), ["ok", "ok"], "[{n}] written before the removal");
        if !refused_at_commit(&out) || row(&fx, &p).contains_key(MEMBER) {
            wrong.push(format!("[{n}] written before the removal"));
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// A POST or PATCH as alice on a thread of its own.
fn request(
    st: &Arc<AppState>,
    method: &'static str,
    uri: String,
    body: String,
    key: Option<&'static str>,
) -> std::thread::JoinHandle<(StatusCode, String)> {
    let st = st.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        rt.block_on(async move {
            let mut req = Request::builder()
                .method(method)
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {}", token("alice")))
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(k) = key {
                req = req.header("Idempotency-Key", k);
            }
            let req = req.body(Body::from(body)).expect("request");
            let resp = crate::grants::test_router(&st).oneshot(req).await.expect("response");
            let status = resp.status();
            if status == StatusCode::SERVICE_UNAVAILABLE {
                let after = resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok());
                assert_eq!(after, Some("1"), "a 503 says when to send again");
            }
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body");
            (status, String::from_utf8_lossy(&bytes).to_string())
        })
    })
}

/// Runs `during` while the request is parked at the gate.
async fn parked_request<F, Fut>(
    fx: &Fx,
    start: impl FnOnce() -> std::thread::JoinHandle<(StatusCode, String)>,
    during: F,
) -> (StatusCode, String)
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let park = fx.fault.park_next_get_attrs(&fx.gate());
    let th = start();
    assert!(park.wait_reached(Duration::from_secs(60)), "the gate read never came, so the case would be vacuous");
    let since = Instant::now();
    during().await;
    assert_still_parked(since);
    park.release();
    th.join().expect("request thread")
}

#[tokio::test]
async fn an_http_verb_judges_a_held_object_by_its_own_load() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            for loaded_before in [true, false] {
                let n = format!("[{}] atomic={atomic} loaded_before={loaded_before}", b.name);
                let fx = Fx::new(b.store.clone(), Cfg { atomic, http: true, ..Cfg::default() }).await;
                crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
                crate::discovery::refresh_advertised_features(&fx.st);
                let (home, p, gate) = (format!("{}/home", fx.root), format!("{}/p", fx.root), fx.gate());
                fx.put(&home, json!({ "x": "1" })).await;
                fx.put(&p, json!({ "x": "1" })).await;
                declare(&fx, &keep(&fx), "instance");
                let first = if loaded_before { format!(r#"obj.setAt("{p}","note","n");"#) } else { String::new() };
                let source = format!(
                    r#"function handle(i){{ {first} obj.getAt("{gate}","x"); var r="ok";
                        try {{ obj.setAt("{p}","{MEMBER}","{NEW}"); }} catch(e) {{ r=String(e && e.message); }}
                        return {{status:200, body:r}}; }}"#
                );
                let query = format!(
                    "modules?verb={}/{{id}}:peek&kind=action&exec=public&object=allow&http=true&lang=text/javascript&wall_ms=30000",
                    fx.root
                );
                let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
                assert_eq!(status, StatusCode::CREATED, "{n}: deploy the HTTP verb: {body}");
                let start = || request(&fx.st, "POST", format!("/act/{home}:peek"), "{}".into(), None);
                let (status, body) = parked_request(&fx, start, || delete_code_at(&fx)).await;
                assert_eq!(status, StatusCode::OK, "{n}: the verb answers");
                let stored = row(&fx, &p).contains_key(MEMBER);
                let ok = if loaded_before { body.contains("unavailable") && !stored } else { body == "ok" && stored };
                if !ok {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_composed_frame_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, _seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            declare(&fx, &keep(&fx), "instance");
            let ops = format!("{}\nset {MEMBER} {NEW}\nset other kept", fx.hold());
            let out = fx.held("alice", "outer", &ops, || delete_code_at(&fx)).await;
            if out[1] != "ERR:unavailable" || out[2] != "ok" || row(&fx, &fx.o()).contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_script_frame_is_refused() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    let mut wrong = Vec::new();
    for b in backends() {
        // `setAtIf` is not admitted at the atomic level.
        for (atomic, swap) in [(false, false), (true, false), (false, true)] {
            let n = format!("[{}] atomic={atomic} swap={swap}", b.name);
            let fx = Fx::new(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
            fx.put(&fx.o(), json!({ "x": "1" })).await;
            declare(&fx, &keep(&fx), "instance");
            let (o, gate) = (fx.o(), fx.gate());
            let write = if swap {
                format!(r#"obj.setAtIf("{o}","{MEMBER}","{NEW}")"#)
            } else {
                format!(r#"obj.set("{MEMBER}","{NEW}")"#)
            };
            let source = format!(
                r#"function invoke(i){{ obj.getAt("{gate}","x");
                    try {{ {write}; return "ok"; }} catch(e) {{ return String(e && e.message); }} }}"#
            );
            let query = format!(
                "modules?verb={}/{{id}}:js&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
                fx.root
            );
            let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
            assert_eq!(status, StatusCode::CREATED, "{n}: deploy the script verb: {body}");
            let out = fx.held("alice", "js", "", || delete_code_at(&fx)).await;
            if !out.join("\n").contains("unavailable") || row(&fx, &o).contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn an_accessor_frame_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        let n = b.name;
        let (fx, _seen) = fixture(b.store.clone(), Cfg::default()).await;
        declare(&fx, &keep(&fx), "instance");
        let seen = register_writer(&fx.exec, &format!("{}/{{id}}:set", fx.root));
        let body = format!("{}\nset {MEMBER} {NEW}", fx.hold());
        let start = || request(&fx.st, "PATCH", format!("/act/{}", fx.o()), body, None);
        let (status, text) = parked_request(&fx, start, || delete_code_at(&fx)).await;
        assert_eq!(status, StatusCode::OK, "[{n}] the accessor answers: {text}");
        let lines = answers(&seen);
        assert_eq!(lines.len(), 2, "[{n}] the accessor ran");
        if !refused_at_call(&lines[1]) || row(&fx, &fx.o()).contains_key(MEMBER) {
            wrong.push(n.to_string());
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_hook_frame_is_refused() {
    let mut wrong = Vec::new();
    for b in backends() {
        let n = b.name;
        let (fx, _seen) = fixture(b.store.clone(), Cfg::default()).await;
        declare(&fx, &keep(&fx), "instance");
        let seen = Seen::default();
        let (record, gate, ran) = (seen.clone(), fx.gate(), Arc::new(AtomicBool::new(false)));
        fx.exec.register_native_verb(
            &format!("{}/{{id}}:onChange", fx.root),
            action_spec(Vec::new()),
            Arc::new(move |ctx: &mut NativeCtx| {
                // Its own write fires it again.
                if !ran.swap(true, Ordering::SeqCst) {
                    ctx.get_at(&gate, "x")?;
                    let answer = line(ctx.set(MEMBER, NEW));
                    record.lock().expect("answers").push(answer);
                }
                Ok(Vec::new())
            }),
        );
        let body = json!({ "x": "2", "$policy": { "read": ["public"], "write": ["owner"], "delete": ["owner"] } });
        let start = || request(&fx.st, "PUT", format!("/act/{}", fx.o()), body.to_string(), None);
        let (status, text) = parked_request(&fx, start, || delete_code_at(&fx)).await;
        assert!(status.is_success(), "[{n}] the write that fires the hook: {status} {text}");
        let lines = answers(&seen);
        assert_eq!(lines.len(), 1, "[{n}] the hook ran");
        if !refused_at_call(&lines[0]) || row(&fx, &fx.o()).contains_key(MEMBER) {
            wrong.push(n.to_string());
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn the_key_can_be_sent_again() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, _seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            declare(&fx, &keep(&fx), "instance");
            let uri = format!("/act/{}:w", fx.o());
            let body = format!("set {MEMBER} {NEW}\n{}", fx.hold());
            let key = if atomic { "write-rules-key-atomic" } else { "write-rules-key" };
            let start = || request(&fx.st, "POST", uri.clone(), body.clone(), Some(key));
            let (status, text) = parked_request(&fx, start, || delete_code_at(&fx)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{n}: the first call: {text}");
            assert!(text.contains(r#""unavailable""#), "{n}: {text}");
            assert!(!row(&fx, &fx.o()).contains_key(MEMBER), "{n}: nothing is stored");
            let (status, text) = start().join().expect("request thread");
            assert_eq!(status, StatusCode::OK, "{n}: the same key runs again: {text}");
            assert!(row(&fx, &fx.o()).contains_key(MEMBER), "{n}: under the rules in force");
        }
    }
}

/// A name in the slot of MEMBER in the registry's test table of changed declarations.
fn name_in_the_same_slot(first: &str) -> String {
    let keys = std::hash::BuildHasherDefault::<std::collections::hash_map::DefaultHasher>::default();
    let slot = |name: &str| keys.hash_one((name, Some(first))) as usize % (1 << 16);
    let wanted = slot(MEMBER);
    (0..).map(|i| format!("c{i}")).find(|name| slot(name) == wanted).expect("a name in the slot")
}

#[derive(Clone, Copy, Debug)]
enum Kept {
    NeverDeclared,
    SharesASlot,
    Loosened,
    Reowned,
    Added,
    RemovedAndAddedByDelete,
    RemovedAndAddedByProps,
    RemovedInAnotherTree,
    RemovedForAnotherObject,
    AnotherVerbDeclares,
    AnotherLevelDeclares,
    AnotherNameRemoved,
    ValueRemoved,
}

#[tokio::test]
async fn what_is_not_refused() {
    use Kept::*;
    let mut wrong = Vec::new();
    for b in backends() {
        for case in [
            NeverDeclared,
            SharesASlot,
            Loosened,
            Reowned,
            Added,
            RemovedAndAddedByDelete,
            RemovedAndAddedByProps,
            RemovedInAnotherTree,
            RemovedForAnotherObject,
            AnotherVerbDeclares,
            AnotherLevelDeclares,
            AnotherNameRemoved,
            ValueRemoved,
        ] {
            for atomic in LEVELS {
                let n = format!("[{}] atomic={atomic} {case:?}", b.name);
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                let elsewhere = match case {
                    RemovedInAnotherTree => format!("{}x/{{id}}:keep", fx.root),
                    RemovedForAnotherObject => format!("{}/p:keep", fx.root),
                    _ => keep(&fx),
                };
                if !matches!(case, Added) {
                    declare(&fx, &elsewhere, "instance");
                }
                match case {
                    AnotherVerbDeclares => fx.exec.register_native_verb(
                        &format!("{}/{{id}}:keepn", fx.root),
                        action_spec(vec![native_prop(PropScope::Instance)]),
                        writer(Seen::default()),
                    ),
                    AnotherLevelDeclares => declare(&fx, &format!("{}:wide", fx.root), "instance"),
                    ValueRemoved => fx.put(&fx.o(), json!({ "x": "1", MEMBER: NEW })).await,
                    AnotherNameRemoved => set_props(
                        &fx.exec,
                        &elsewhere,
                        vec![
                            record("instance", &["owner"], &["public"]),
                            PropertyDefRecord {
                                name: "beside".to_string(),
                                ..record("instance", &["public"], &["public"])
                            },
                        ],
                    ),
                    _ => {}
                }
                let name = match case {
                    NeverDeclared => "other".to_string(),
                    SharesASlot => name_in_the_same_slot(&fx.root),
                    _ => MEMBER.to_string(),
                };
                let write = match case {
                    ValueRemoved => format!("remove {name}"),
                    _ => format!("set {name} {NEW}"),
                };
                let ops = format!("{}\n{write}", fx.hold());
                let out = held(&fx, &ops, || async {
                    let mark = fx.exec.registry().declaration_mark();
                    match case {
                        Loosened => set_props(&fx.exec, &elsewhere, vec![record("instance", &["public"], &["public"])]),
                        Reowned => {
                            assert!(matches!(fx.exec.reown(&elsewhere, "alice", "bob"), Some(Ok(_))), "{n}: reown")
                        }
                        Added => declare(&fx, &elsewhere, "instance"),
                        RemovedAndAddedByDelete => {
                            delete_code(&fx, &elsewhere).await;
                            declare(&fx, &elsewhere, "instance");
                        }
                        RemovedAndAddedByProps => {
                            set_props(&fx.exec, &elsewhere, Vec::new());
                            declare(&fx, &elsewhere, "instance");
                        }
                        AnotherVerbDeclares => delete_code_as_declared(&fx, &elsewhere).await,
                        AnotherNameRemoved => {
                            set_props(&fx.exec, &elsewhere, vec![record("instance", &["owner"], &["public"])])
                        }
                        _ => delete_code(&fx, &elsewhere).await,
                    }
                    if matches!(case, SharesASlot) {
                        let changed = fx.exec.registry().declaration_changed(&fx.o(), &name, mark);
                        assert!(changed, "{n}: the two names share a slot");
                    }
                })
                .await;
                let stored = row(&fx, &fx.o()).contains_key(&name);
                let admitted = out.is_ok() && answers(&seen).get(1).is_some_and(|l| l == "ok");
                if !admitted || stored == matches!(case, ValueRemoved) {
                    wrong.push(n);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

/// The place a removal counts from is noted before the object's row is read, the bound one's or a held one's.
#[tokio::test]
async fn a_removal_while_the_object_is_read_refuses_the_write() {
    let mut wrong = Vec::new();
    for b in backends() {
        // Another object's writes are held only at the atomic level.
        for (atomic, other) in [(false, false), (true, false), (true, true)] {
            let n = format!("[{}] atomic={atomic} other={other}", b.name);
            let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let path = if other { format!("{}/p", fx.root) } else { fx.o() };
            fx.put(&path, json!({ "x": "1" })).await;
            declare(&fx, &keep(&fx), "instance");
            let (reached_tx, reached) = std::sync::mpsc::channel();
            let (release, held_read) = std::sync::mpsc::channel::<()>();
            fx.fault.after_next_get_attrs(
                &path,
                Box::new(move || {
                    let _ = reached_tx.send(());
                    let _ = held_read.recv_timeout(Duration::from_secs(30));
                }),
            );
            let (exec, route) = (fx.exec.clone(), format!("{}:w", fx.o()));
            let write = if other { format!("setat {path}") } else { "set".to_string() };
            let input = format!("{write} {MEMBER} {NEW}").into_bytes();
            let th = std::thread::spawn(move || {
                exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), input).map(|_| ())
            });
            assert!(reached.recv_timeout(Duration::from_secs(60)).is_ok(), "{n}: the object was never read");
            let since = Instant::now();
            set_props(&fx.exec, &keep(&fx), Vec::new());
            assert_still_parked(since);
            release.send(()).expect("the read is still held");
            let out = th.join().expect("invocation thread");
            if out.is_err() || !refused_at_call(&answers(&seen)[0]) || row(&fx, &path).contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn the_log_line_of_a_refused_commit_escapes_the_property_name() {
    use tracing_subscriber::layer::SubscriberExt as _;
    const NAME: &str = "two\nlines";
    for (scope, says) in [(PropScope::Instance, "was removed during the call"), (PropScope::Shared, "declares")] {
        let fx = Fx::new(Arc::new(crate::store::MemStore::new()), Cfg::default()).await;
        fx.put(&fx.o(), json!({ "x": "1" })).await;
        let keepn = format!("{}/{{id}}:keepn", fx.root);
        let declared = PropertyDef { name: NAME.to_string(), ..native_prop(scope) };
        fx.exec.register_native_verb(&keepn, action_spec(vec![declared]), writer(Seen::default()));
        // The verb removes the declaration itself, so the whole call stays on this thread and its subscriber.
        let exec = Arc::downgrade(&fx.exec);
        fx.exec.register_native_verb(
            &format!("{}/{{id}}:w", fx.root),
            action_spec(Vec::new()),
            Arc::new(move |ctx: &mut NativeCtx| {
                ctx.set(NAME, NEW)?;
                let exec = exec.upgrade().expect("executor");
                exec.register_native_verb(&keepn, action_spec(Vec::new()), writer(Seen::default()));
                Ok(Vec::new())
            }),
        );
        let logs = crate::telemetry::test_capture::CaptureLayer::new();
        let out = {
            let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
            let route = format!("{}:w", fx.o());
            fx.exec.invoke(&route, Some(VerbKind::Action), &principal("alice"), Vec::new()).map(|_| ())
        };
        assert!(refused_at_commit(&out), "{scope:?}: the commit answers {out:?}");
        let lines: Vec<String> = logs
            .events()
            .into_iter()
            .filter_map(|e| e.fields.get("message").cloned())
            .filter(|m| m.contains("commit refused"))
            .collect();
        assert_eq!(lines.len(), 1, "{scope:?}: one line says the commit was refused");
        let line = &lines[0];
        assert!(line.contains(says) && !line.contains('\n') && line.contains("two\\x0alines"), "{scope:?}: {line:?}");
    }
}

/// A name declared only for a while during the call was removed since the object was loaded.
#[tokio::test]
async fn a_declaration_added_and_removed_during_the_call_refuses_the_write() {
    let mut wrong = Vec::new();
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let ops = format!("{}\nset {MEMBER} {NEW}", fx.hold());
            let out = held(&fx, &ops, || async {
                declare(&fx, &keep(&fx), "instance");
                delete_code_at(&fx).await;
            })
            .await;
            if out.is_err() || !refused_at_call(&answers(&seen)[1]) || row(&fx, &fx.o()).contains_key(MEMBER) {
                wrong.push(n);
            }
        }
    }
    assert!(wrong.is_empty(), "wrong answers: {wrong:#?}");
}

#[tokio::test]
async fn a_caller_without_the_grant_is_forbidden_with_and_without_a_removal() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
            let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
            let (status, body) =
                fx.send("PUT", &fx.o(), "application/json", &json!({ "x": "1", "$policy": policy }).to_string()).await;
            assert!(status.is_success(), "{n}: setup: {body}");
            declare(&fx, &keep(&fx), "instance");
            let ops = format!("{}\nset {MEMBER} {NEW}", fx.hold());
            let route = format!("{}:w", fx.o());
            let mut lines = Vec::new();
            for remove in [false, true] {
                let _ = parked(&fx.fault, &fx.exec, &fx.gate(), "bob", &route, &ops, || async {
                    if remove {
                        delete_code_at(&fx).await;
                    }
                })
                .await;
                lines.push(answers(&seen)[1].clone());
            }
            assert!(lines[0].starts_with("ERR:forbidden:"), "{n}: without a removal: {}", lines[0]);
            assert_eq!(lines[1], lines[0], "{n}: with a removal");
            assert!(!row(&fx, &fx.o()).contains_key(MEMBER), "{n}: nothing is stored");
        }
    }
}

/// Alice replaces the object under a policy only she may write by; bob may still read it.
async fn owner_only(fx: &Fx, path: &str) {
    let policy = json!({ "read": ["public"], "write": ["owner"], "delete": ["owner"] });
    let (status, body) =
        fx.send("PUT", path, "application/json", &json!({ "x": "1", "$policy": policy }).to_string()).await;
    assert!(status.is_success(), "setup PUT {path}: {status} {body}");
}

/// A caller the object's policy shuts out during the call gets one answer at the commit, whether or not the
/// declaration went too.
#[tokio::test]
async fn a_policy_closed_during_the_call_answers_before_a_removal() {
    for b in backends() {
        for atomic in LEVELS {
            let n = format!("[{}] atomic={atomic}", b.name);
            let mut ended = Vec::new();
            for remove in [false, true] {
                let (fx, seen) = fixture(b.store.clone(), Cfg { atomic, ..Cfg::default() }).await;
                declare(&fx, &keep(&fx), "instance");
                let ops = format!("set {MEMBER} {NEW}\n{}", fx.hold());
                let route = format!("{}:w", fx.o());
                let out = parked(&fx.fault, &fx.exec, &fx.gate(), "bob", &route, &ops, || async {
                    owner_only(&fx, &fx.o()).await;
                    if remove {
                        delete_code_at(&fx).await;
                    }
                })
                .await;
                assert_eq!(answers(&seen)[0], "ok", "{n}: the write was made while the policy admitted it");
                assert!(!refused_at_commit(&out), "{n} remove={remove}: the policy answers first: {out:?}");
                assert!(!row(&fx, &fx.o()).contains_key(MEMBER), "{n} remove={remove}: nothing is stored");
                ended.push(format!("{out:?}").replace(&fx.root, "ROOT"));
            }
            assert_eq!(ended[1], ended[0], "{n}: with a removal");
        }
    }
}

/// The swap of the bound object asks about a removal only for a caller whose write it would admit.
#[tokio::test]
async fn a_caller_without_the_grant_is_forbidden_to_swap_with_and_without_a_removal() {
    let Some(runner) = crate::tests::anchored_definitions_tests::have_runner() else { return };
    for b in backends() {
        let n = b.name;
        let fx = Fx::new(b.store.clone(), Cfg::default()).await;
        crate::bootstrap::bootstrap_js_runner(&fx.st, &runner);
        owner_only(&fx, &fx.o()).await;
        let (o, gate) = (fx.o(), fx.gate());
        let source = format!(
            r#"function invoke(i){{ obj.getAt("{gate}","x");
                try {{ obj.setAtIf("{o}","{MEMBER}","{NEW}"); return "ok"; }}
                catch(e) {{ return String(e && e.message); }} }}"#
        );
        let query = format!(
            "modules?verb={}/{{id}}:js&kind=action&exec=public&object=allow&lang=text/javascript&wall_ms=30000",
            fx.root
        );
        let (status, body) = fx.send("POST", &query, "text/javascript", &source).await;
        assert_eq!(status, StatusCode::CREATED, "[{n}] deploy the script verb: {body}");
        let mut answered = Vec::new();
        for remove in [false, true] {
            declare(&fx, &keep(&fx), "instance");
            let out = fx
                .held("bob", "js", "", || async {
                    if remove {
                        delete_code_at(&fx).await;
                    }
                })
                .await;
            answered.push(out.join("\n"));
        }
        assert!(answered[0].contains("forbidden"), "[{n}] without a removal: {}", answered[0]);
        assert_eq!(answered[1], answered[0], "[{n}] with a removal");
        assert!(!row(&fx, &o).contains_key(MEMBER), "[{n}] nothing is stored");
    }
}

/// A write of another object asks about a removal only after the gates have admitted the caller.
#[tokio::test]
async fn a_caller_without_the_grant_is_forbidden_at_another_object_with_and_without_a_removal() {
    for b in backends() {
        let n = b.name;
        let (fx, seen) = fixture(b.store.clone(), Cfg { atomic: true, ..Cfg::default() }).await;
        let p = format!("{}/p", fx.root);
        owner_only(&fx, &p).await;
        // The first write loads the copy the second one is judged on.
        let ops = format!("setat {p} note n\n{}\nsetat {p} {MEMBER} {NEW}", fx.hold());
        let route = format!("{}:w", fx.o());
        let mut answered = Vec::new();
        for remove in [false, true] {
            declare(&fx, &keep(&fx), "instance");
            let out = parked(&fx.fault, &fx.exec, &fx.gate(), "bob", &route, &ops, || async {
                if remove {
                    delete_code_at(&fx).await;
                }
            })
            .await;
            answered.push((answers(&seen)[2].clone(), format!("{out:?}")));
        }
        assert!(answered[0].0.starts_with("ERR:forbidden:"), "[{n}] without a removal: {}", answered[0].0);
        assert_eq!(answered[1], answered[0], "[{n}] with a removal");
        assert!(!row(&fx, &p).contains_key(MEMBER), "[{n}] nothing is stored");
    }
}
