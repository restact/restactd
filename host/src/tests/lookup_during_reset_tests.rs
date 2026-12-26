//! A request whose verb look-up finds nothing while a reset or a rebuild is under way is answered
//! `503 unavailable` with `Retry-After` and does nothing. Mem, Fs and process isolation.
//!
//! One filter selects the file: `cargo test -p restactd --lib lookup_during_reset_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::auth::Principal;
use crate::tests::fault_store_tests::Park;
use crate::tests::reset_readiness_tests::{
    answer, now, req, respond_with, word_count, Answer, Paused, Req, World, ENDS,
};
use crate::tests::seed_apply_tests::{Probe, SpyExec, Stop};
use crate::wasm_exec::{LIST_FAULT_DETAIL, RESET_DETAIL};

const CHANGED_DETAIL: &str = "the deployed verbs changed while this request was answered; retry";

/// Waiting reports of a look-up, by path, so parallel tests do not see each other's requests.
static WATCHED: Mutex<Vec<(String, oneshot::Sender<()>)>> = Mutex::new(Vec::new());

/// Called by the dispatcher (under `#[cfg(test)]`) once it has looked up the verb a request at `path` needs.
pub(crate) fn looked_up(path: &str) {
    let mut watched = WATCHED.lock().unwrap();
    if let Some(i) = watched.iter().position(|(p, _)| p == path) {
        let _ = watched.swap_remove(i).1.send(());
    }
}

fn watch(path: &str) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    WATCHED.lock().unwrap().push((path.to_string(), tx));
    rx
}

/// A body whose bytes arrive when the test says; the receiver fires once the host asks for them.
fn held_body(bytes: Vec<u8>) -> (Body, oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (polled_tx, polled_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let stream = futures_util::stream::once(async move {
        let _ = polled_tx.send(());
        let _ = release_rx.await;
        Ok::<_, std::io::Error>(Bytes::from(bytes))
    });
    (Body::from_stream(stream), polled_rx, release_tx)
}

/// Either proves the look-up has run: it was reported (`None`), or the request was already answered.
async fn looked_or_answered(looked: &mut oneshot::Receiver<()>, held: &mut JoinHandle<Answer>) -> Option<Answer> {
    tokio::time::timeout(ENDS, async {
        tokio::select! {
            seen = looked => { seen.expect("the report"); None }
            a = held => Some(a.expect("request task")),
        }
    })
    .await
    .expect("the look-up runs while the reset is held")
}

/// A path no request reports, for [`across`] to wait for the answer itself while the wipe is held.
const ANSWER_ONLY: &str = "@answer-only";

/// The answer to `r`, whose look-up at `path` runs while a reset has the registry cleared.
async fn across(w: &World, path: &str, mut r: Req, wipe_fails: bool) -> Answer {
    if wipe_fails {
        w.fault.fail_wipe();
    }
    let (body, polled, release_body) = held_body(std::mem::take(&mut r.body));
    let mut looked = watch(path);
    let st = w.st.clone();
    let mut held = tokio::spawn(async move { answer(respond_with(st, r, body).await).await });
    tokio::time::timeout(ENDS, polled).await.expect("the request passes the router").expect("the body is read");
    let paused = w.pause_reset().await;
    release_body.send(()).expect("the body is still held");
    let early = looked_or_answered(&mut looked, &mut held).await;
    paused.release.send(()).expect("the wipe is still held");
    let reset = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
    let wanted = if wipe_fails { StatusCode::INTERNAL_SERVER_ERROR } else { StatusCode::OK };
    assert_eq!(reset.status, wanted, "[{}] reset: {}", w.name, reset.text);
    match early {
        Some(a) => a,
        None => tokio::time::timeout(ENDS, held).await.expect("the request ends").expect("request task"),
    }
}

fn expect_unavailable(w: &World, what: &str, a: &Answer, problems: &mut Vec<String>) {
    if !a.refused() {
        problems.push(format!("[{}] {what}: {} (Retry-After: {}): {}", w.name, a.status, a.retry_after, a.text));
    }
}

/// [`expect_unavailable`], with the detail that says why.
fn expect_refusal(w: &World, what: &str, a: &Answer, detail: &str, problems: &mut Vec<String>) {
    if !a.refused() || !a.text.contains(detail) {
        problems.push(format!("[{}] {what}: {} (Retry-After: {}): {}", w.name, a.status, a.retry_after, a.text));
    }
}

fn none(problems: Vec<String>) {
    assert!(problems.is_empty(), "requests whose look-up met a reset:\n{}", problems.join("\n"));
}

const BACKENDS: [&str; 3] = ["mem", "fs", "proc"];

async fn deploy(w: &World, verb: &str, params: &str) {
    let uri = format!("/act/modules?verb={}/{{id}}:{verb}&{params}&wall_ms=30000", w.root);
    let r = now(&w.st, req("POST", uri, &w.owner).body("application/wasm", w.wc.clone())).await;
    assert_eq!(r.status, StatusCode::CREATED, "[{}] deploy {verb}: {}", w.name, r.text);
}

/// An object anyone may read, write and delete, behind accessors only the owner may execute.
async fn guarded(name: &'static str, wc: &[u8]) -> World {
    let w = World::new(name, wc).await;
    let open = json!({"note": "open", "$policy": {"read": ["public"], "write": ["public"], "delete": ["public"]}});
    let r = now(&w.st, req("PUT", w.object(), &w.owner).body("application/json", open.to_string())).await;
    assert!(r.status.is_success(), "[{name}] object policy: {} {}", r.status, r.text);
    deploy(&w, "get", "kind=function&exec=owner").await;
    deploy(&w, "update", "kind=action&exec=owner").await;
    deploy(&w, "delete", "kind=action&exec=owner").await;
    w
}

fn accessor_request(w: &World, method: &'static str) -> Req {
    let r = req(method, w.object(), &w.other);
    if method == "PUT" {
        r.body("application/json", json!({"note": "changed"}).to_string())
    } else {
        r
    }
}

async fn accessor_meets_a_failed_wipe(method: &'static str) {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = guarded(name, &wc).await;
        let r = now(&w.st, accessor_request(&w, method)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "[{name}] control, the accessor refuses: {}", r.text);
        let before = w.st.store.get_attrs(&w.path()).expect("the object");
        let a = across(&w, &w.path(), accessor_request(&w, method), true).await;
        expect_unavailable(&w, method, &a, &mut problems);
        let after = w.st.store.get_attrs(&w.path()).expect("the object");
        if after != before {
            problems.push(format!("[{name}] {method}: the object changed"));
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_accessor_get_that_meets_a_failed_wipe_is_answered_503() {
    accessor_meets_a_failed_wipe("GET").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_accessor_put_that_meets_a_failed_wipe_is_answered_503_and_stores_nothing() {
    accessor_meets_a_failed_wipe("PUT").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_accessor_delete_that_meets_a_failed_wipe_is_answered_503_and_removes_nothing() {
    accessor_meets_a_failed_wipe("DELETE").await;
}

fn conditional_action(w: &World, verb: &str) -> Req {
    req("POST", format!("/act/{}:{verb}", w.path()), &w.other).header("if-match", "\"x\"").body("text/plain", "a b")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_action_with_if_match_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let r = now(&w.st, conditional_action(&w, "open")).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{name}] control, the precondition is refused: {}", r.text);
        let route = format!("{}:open", w.path());
        let a = across(&w, &route, conditional_action(&w, "open"), true).await;
        expect_unavailable(&w, "action with If-Match", &a, &mut problems);
    }
    none(problems);
}

fn enable_http(w: &mut World) {
    let st = Arc::get_mut(&mut w.st).expect("sole owner");
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&["x-a"], &[], false));
    crate::discovery::refresh_advertised_features(&w.st);
}

/// A host that serves HTTP-shaped verbs, with `verb` deployed as one.
async fn http_world(name: &'static str, wc: &[u8], verb: &str, params: &str) -> World {
    let mut w = World::new(name, wc).await;
    enable_http(&mut w);
    deploy(&w, verb, &format!("{params}&http=true")).await;
    let route = format!("{}:{verb}", w.path());
    let info = w.st.exec.verb_info(&route);
    assert!(info.is_some_and(|i| i.http.is_some()), "[{name}] control: {route} is an HTTP verb");
    w
}

async fn http_verb_meets_a_failed_wipe(method: &'static str, verb: &str, params: &str) {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = http_world(name, &wc, verb, params).await;
        let route = format!("{}:{verb}", w.path());
        let r = req(method, format!("/act/{route}"), &w.other);
        let a = across(&w, &route, r, true).await;
        expect_unavailable(&w, "HTTP-shaped verb", &a, &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_http_function_that_meets_a_failed_wipe_is_answered_503() {
    http_verb_meets_a_failed_wipe("GET", "page", "kind=function&exec=public").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_http_action_that_meets_a_failed_wipe_is_answered_503() {
    http_verb_meets_a_failed_wipe("POST", "form", "kind=action&exec=public").await;
}

/// Without a reset, or after one, a look-up that finds nothing answers as it always does.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_missing_verb_outside_a_reset_is_answered_404() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let r = now(&w.st, conditional_action(&w, "nothing")).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] missing action: {}", r.text);
        let r = now(&w.st, req("GET", format!("/act/{}:nothing", w.path()), &w.other)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] missing function: {}", r.text);

        let r = tokio::time::timeout(ENDS, w.reset()).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::OK, "[{name}] reset: {}", r.text);
        let r = now(&w.st, req("GET", w.object(), &w.other)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] object after the reset: {}", r.text);
        let r = now(&w.st, conditional_action(&w, "open")).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] verb after the reset: {}", r.text);
    }
}

// ---- the look-ups outside the two dispatch paths -----------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_put_on_a_verb_address_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let put = || req("PUT", format!("/act/{route}"), &w.other);
        let r = now(&w.st, put()).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "[{name}] control: {}", r.text);
        let a = across(&w, &route, put(), true).await;
        expect_unavailable(&w, "PUT on a verb address", &a, &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_options_on_an_object_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = guarded(name, &wc).await;
        let options = || req("OPTIONS", w.object(), &w.other);
        let r = now(&w.st, options()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] control: {}", r.text);
        let a = across(&w, &w.path(), options(), true).await;
        expect_unavailable(&w, "OPTIONS", &a, &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_schedule_create_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let body = json!({"target": route, "intervalSeconds": 3600}).to_string();
        let create = || req("POST", "/act/schedules", &w.owner).body("application/json", body.clone());
        let r = now(&w.st, create()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{name}] control: {}", r.text);
        let a = across(&w, &route, create(), true).await;
        expect_unavailable(&w, "schedule create", &a, &mut problems);
    }
    none(problems);
}

/// The facet answers a failed call with a tool error that carries the problem.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_tool_call_that_meets_a_failed_wipe_is_answered_unavailable() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "call_action", "arguments": {"route": route, "input": "a b"}}})
        .to_string();
        let tool_call = || {
            req("POST", "/mcp", &w.other)
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-11-25")
                .body("application/json", call.clone())
        };
        let r = now(&w.st, tool_call()).await;
        assert!(r.status == StatusCode::OK && !r.text.contains("unavailable"), "[{name}] control: {}", r.text);
        let a = across(&w, &route, tool_call(), true).await;
        if !a.text.contains("unavailable") {
            problems.push(format!("[{name}] tool call: {}: {}", a.status, a.text));
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_subscription_create_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let body = json!({"target": route, "topic": w.path()}).to_string();
        let create = || req("POST", "/act/subscriptions", &w.owner).body("application/json", body.clone());
        let r = now(&w.st, create()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{name}] control: {}", r.text);
        let a = across(&w, &route, create(), true).await;
        expect_unavailable(&w, "subscription create", &a, &mut problems);
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_options_on_a_verb_address_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let options = || req("OPTIONS", format!("/act/{route}"), &w.other);
        let r = now(&w.st, options()).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] control: {}", r.text);
        let a = across(&w, &route, options(), true).await;
        expect_unavailable(&w, "OPTIONS on a verb address", &a, &mut problems);
    }
    none(problems);
}

/// A write's share of the reset gate is not a reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_missing_verb_beside_a_write_that_shares_the_reset_gate_is_answered_as_always() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let share = w.st.reset_gate.try_share().expect("a free gate");
        let r = now(&w.st, req("GET", format!("/act/{}:nothing", w.path()), &w.other)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] a missing verb: {}", r.text);
        let r = now(&w.st, req("GET", w.object(), &w.other)).await;
        assert_eq!(r.status, StatusCode::OK, "[{name}] an object with no accessor: {}", r.text);
        let r = now(&w.st, req("OPTIONS", w.object(), &w.other)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] OPTIONS: {}", r.text);
        drop(share);
    }
}

// ---- a reset whose seed plan brings data back ---------------------------------------------------

const SEED_CHILD: &str = "RESTACT_TEST_LOOKUP_SEED_CHILD";
const SEED_DONE: &str = "lookup-seed-child-done";

/// `RESTACT_SEED_DIRS` is read from the process environment, so a seeded reset runs in a child of this test binary.
fn in_a_seeded_child(child: &str) {
    if word_count().is_none() {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let test = format!("tests::lookup_during_reset_tests::{child}");
    let out = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", test.as_str(), "--nocapture", "--test-threads=1"])
        .env(SEED_CHILD, dir.path())
        .env("RESTACT_SEED_DIRS", dir.path())
        .output()
        .expect("run the child");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "child: {:?}\n{text}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    assert!(text.contains(SEED_DONE), "the child ran its body: {text}");
}

/// The child's seed directory, holding the module; `None` in the parent run.
fn seed_dir(wc: &[u8]) -> Option<std::path::PathBuf> {
    let dir = std::env::var_os(SEED_CHILD).map(std::path::PathBuf::from)?;
    std::fs::write(dir.join("w.wasm"), wc).expect("write the module");
    Some(dir)
}

fn write_seeds(dir: &std::path::Path, entries: serde_json::Value) {
    let manifest = json!({"restact_seed": 1, "entries": entries});
    std::fs::write(dir.join("restact-seed.json"), manifest.to_string()).expect("write the manifest");
}

/// The entry that brings the world's object back, readable by anyone.
fn object_entry(w: &World) -> serde_json::Value {
    json!({"object": w.path(), "members": {"note": "seeded", "$policy": {"read": ["public"], "write": ["public"]}}})
}

/// The path of a second seeded object, whose write holds the seed step after the entries before it.
fn second(w: &World) -> String {
    format!("{}/2", w.root)
}

/// Start a reset and wait until its seed step reaches `park`.
async fn parked_reset(w: &World, park: &Arc<Park>) -> JoinHandle<Answer> {
    let reset = w.reset();
    let p = park.clone();
    let reached = tokio::task::spawn_blocking(move || p.wait_reached(ENDS)).await.expect("wait");
    assert!(reached, "[{}] the seed step reaches the held write", w.name);
    reset
}

async fn ends(reset: JoinHandle<Answer>) -> Answer {
    tokio::time::timeout(ENDS, reset).await.expect("the reset ends").expect("reset task")
}

/// The answer to `r`, whose look-up at the object runs while the seed step is held.
async fn during_the_seed_step(w: &World, r: Req, park: Arc<Park>, reset: JoinHandle<Answer>) -> Answer {
    let mut looked = watch(&w.path());
    let st = w.st.clone();
    let mut held = tokio::spawn(async move { now(&st, r).await });
    let early = looked_or_answered(&mut looked, &mut held).await;
    park.release();
    let reset = ends(reset).await;
    assert_eq!(reset.status, StatusCode::OK, "[{}] reset: {}", w.name, reset.text);
    match early {
        Some(a) => a,
        None => tokio::time::timeout(ENDS, held).await.expect("the request ends").expect("request task"),
    }
}

#[test]
fn an_accessor_get_that_meets_a_reseeding_reset_is_answered_503() {
    in_a_seeded_child("reseed_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn reseed_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let accessor = format!("{}/{{id}}:get", w.root);
        write_seeds(&dir, json!([object_entry(&w), {"verb": accessor, "module": "w.wasm", "kind": "function"}]));
        let a = across(&w, &w.path(), req("GET", w.object(), &w.other), false).await;
        assert!(w.st.exec.verb_info(&format!("{}:get", w.path())).is_some(), "[{name}] control: the accessor is back");
        let seeded = w.st.store.get_attrs(&w.path()).expect("the object");
        assert_eq!(seeded.get("note"), Some(&json!("seeded")), "[{name}] control: the object is back");
        expect_unavailable(&w, "GET across a reseed", &a, &mut problems);

        // The same reset held between the object and its accessor: the registry is ready by then.
        let park = w.fault.park_next_put_deployment();
        let reset = parked_reset(&w, &park).await;
        assert!(w.st.exec.verb_info(&format!("{}:get", w.path())).is_none(), "[{name}] control: no accessor yet");
        let seeded = w.st.store.get_attrs(&w.path()).expect("the object");
        assert_eq!(seeded.get("note"), Some(&json!("seeded")), "[{name}] control: the object is back");
        let a = during_the_seed_step(&w, req("GET", w.object(), &w.other), park, reset).await;
        expect_refusal(&w, "GET during a reseed", &a, RESET_DETAIL, &mut problems);
    }
    none(problems);
    println!("{SEED_DONE}");
}

#[test]
fn a_patch_that_passes_over_an_accessor_during_a_reseed_is_answered_503() {
    in_a_seeded_child("passed_over_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn passed_over_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let update = format!("{}/{{id}}:update", w.root);
        let entries = json!([
            object_entry(&w),
            {"verb": update, "module": "w.wasm"},
            {"object": second(&w), "members": {"note": "second"}},
        ]);
        write_seeds(&dir, entries);
        let park = w.fault.park_next_put_attrs(&second(&w));
        let reset = parked_reset(&w, &park).await;
        assert!(w.st.exec.verb_info(&format!("{}:update", w.path())).is_some(), "[{name}] control: :update is there");
        assert!(w.st.exec.verb_info(&format!("{}:set", w.path())).is_none(), "[{name}] control: :set is not");
        let patch = req("PATCH", w.object(), &w.other)
            .body("application/merge-patch+json", json!({"note": "changed"}).to_string());
        let a = during_the_seed_step(&w, patch, park, reset).await;
        expect_refusal(&w, "PATCH during a reseed", &a, RESET_DETAIL, &mut problems);
        let after = w.st.store.get_attrs(&w.path()).expect("the object");
        assert_eq!(after.get("note"), Some(&json!("seeded")), "[{name}] the object is as seeded");
    }
    none(problems);
    println!("{SEED_DONE}");
}

#[test]
fn a_look_up_made_during_a_reseed_and_judged_after_it_is_answered_503() {
    in_a_seeded_child("judged_later_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn judged_later_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let (w, probe) = spied(name, &wc).await;
        let accessor = format!("{}/{{id}}:get", w.root);
        write_seeds(&dir, json!([object_entry(&w), {"verb": accessor, "module": "w.wasm", "kind": "function"}]));
        let park = w.fault.park_next_put_deployment();
        let reset = parked_reset(&w, &park).await;
        // `:open` is gone and no seed entry brings it back.
        let (missed, resume) = stop_at(&probe.after_miss);
        let call = manage(&w, Method::GET, "policy", false);
        tokio::time::timeout(ENDS, missed).await.expect("the look-up misses").expect("the stop ran");
        park.release();
        let r = ends(reset).await;
        assert_eq!(r.status, StatusCode::OK, "[{name}] reset: {}", r.text);
        assert!(!w.st.reset_gate.reset_marked(), "[{name}] control: the reset has ended");
        resume.send(()).expect("the request is still held");
        let a = managed(call).await;
        expect_refusal(&w, "GET policy judged after a reseed", &a, RESET_DETAIL, &mut problems);
    }
    none(problems);
    println!("{SEED_DONE}");
}

// ---- every way out of a reset that has begun its wipe --------------------------------------------

/// The reset has ended: no mark is left, and the object's look-ups get their ordinary answer.
async fn expect_ordinary(w: &World, what: &str, object: StatusCode) {
    assert!(!w.st.reset_gate.reset_marked(), "[{}] {what}: the mark is left", w.name);
    let r = now(&w.st, req("GET", w.object(), &w.other)).await;
    assert_eq!(r.status, object, "[{}] {what}: the next request: {}", w.name, r.text);
}

#[test]
fn a_seed_step_that_fails_leaves_no_mark() {
    in_a_seeded_child("failed_seed_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn failed_seed_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        write_seeds(&dir, json!([object_entry(&w)]));
        w.fault.fail_put_attrs(&w.path());
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        assert!(r.text.contains("seeding failed"), "[{name}] the seed step failed: {}", r.text);
        expect_ordinary(&w, "a failed seed step", StatusCode::NOT_FOUND).await;
    }
    println!("{SEED_DONE}");
}

#[test]
fn a_seed_step_that_panics_leaves_no_mark() {
    in_a_seeded_child("panicked_seed_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn panicked_seed_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        write_seeds(&dir, json!([object_entry(&w)]));
        w.fault.panic_next_get_attrs(&w.path());
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        assert!(r.text.contains("post-reset bootstrap task failed"), "[{name}] the seed step panicked: {}", r.text);
        expect_ordinary(&w, "a panicked seed step", StatusCode::NOT_FOUND).await;
    }
    println!("{SEED_DONE}");
}

#[test]
fn a_dropped_reset_request_keeps_the_mark_until_the_seed_step_ends() {
    in_a_seeded_child("dropped_request_child");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn dropped_request_child() {
    let Some(wc) = word_count() else { return };
    let Some(dir) = seed_dir(&wc) else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        write_seeds(&dir, json!([object_entry(&w), {"object": second(&w), "members": {"note": "second"}}]));
        let park = w.fault.park_next_put_attrs(&second(&w));
        let reset = parked_reset(&w, &park).await;
        reset.abort();
        assert!(reset.await.is_err_and(|e| e.is_cancelled()), "[{name}] control: the request is dropped");
        assert!(w.st.reset_gate.reset_marked(), "[{name}] the work goes on, so the mark stays");
        let r = now(&w.st, req("GET", w.object(), &w.other)).await;
        expect_refusal(&w, "GET after the reset request is dropped", &r, RESET_DETAIL, &mut problems);
        park.release();
        // The reset's work holds the gate until it ends.
        drop(tokio::time::timeout(ENDS, w.st.reset_gate.hold()).await.expect("the reset's work ends"));
        expect_ordinary(&w, "a dropped reset request", StatusCode::OK).await;
    }
    none(problems);
    println!("{SEED_DONE}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_failed_wipe_leaves_no_mark() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        w.fault.fail_wipe();
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        expect_ordinary(&w, "a failed wipe", StatusCode::OK).await;
    }
}

/// The registry stays not ready after it, so only the mark clears.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_wipe_that_panics_leaves_no_mark() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        w.fault.before_next_wipe(Box::new(|| panic!("injected wipe panic")));
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        assert!(r.text.contains("reset task failed"), "[{name}] the wipe panicked: {}", r.text);
        assert!(!w.st.reset_gate.reset_marked(), "[{name}] the mark is left");
        let r = now(&w.st, req("GET", w.object(), &w.other)).await;
        assert!(r.refused() && r.text.contains(LIST_FAULT_DETAIL), "[{name}] the next request: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_reset_that_gives_up_leaves_a_missing_verb_answered_404() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let mut w = World::new(name, &wc).await;
        // No bounded permit budget, so the reset cannot quiesce and changes nothing.
        Arc::get_mut(&mut w.st).expect("sole owner").wasm_permits = 0;
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "[{name}] reset: {}", r.text);
        assert!(!w.st.reset_gate.reset_marked(), "[{name}] the mark is left");
        let r = now(&w.st, req("PUT", format!("/act/{}:nothing", w.path()), &w.other)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] a missing verb: {}", r.text);
    }
}

/// Until the reset starts its wipe, a missing verb is a true answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_missing_verb_while_a_reset_waits_for_running_writes_is_answered_404() {
    let Some(wc) = word_count() else { return };
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let share = w.st.reset_gate.try_share().expect("a free gate");
        let reset = w.reset();
        // No further share is given once the reset waits for the gate.
        tokio::time::timeout(ENDS, async {
            while w.st.reset_gate.try_share().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reset waits for the gate");
        let r = now(&w.st, req("PUT", format!("/act/{}:nothing", w.path()), &w.other)).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "[{name}] a missing verb: {}", r.text);
        let r = now(&w.st, req("OPTIONS", w.object(), &w.other)).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{name}] OPTIONS: {}", r.text);
        drop(share);
        let r = ends(reset).await;
        assert_eq!(r.status, StatusCode::OK, "[{name}] reset: {}", r.text);
    }
}

// ---- an asynchronous start and a 405 ---------------------------------------------------------------

fn async_start_with_a_parameter(w: &World) -> Req {
    req("POST", format!("/act/{}:open?extra=1", w.path()), &w.other)
        .header("prefer", "respond-async")
        .body("text/plain", "a b")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn an_async_start_with_an_undeclared_parameter_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        for http in [false, true] {
            let mut w = World::new(name, &wc).await;
            if http {
                enable_http(&mut w);
            }
            let r = now(&w.st, async_start_with_a_parameter(&w)).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "[{name}] control, HTTP verbs {http}: {}", r.text);
            // The dispatcher reports a look-up before the start makes its own, so only the answer counts.
            let a = across(&w, ANSWER_ONLY, async_start_with_a_parameter(&w), true).await;
            let what = if http { "async start, HTTP verbs on" } else { "async start, HTTP verbs off" };
            expect_unavailable(&w, what, &a, &mut problems);
        }
    }
    none(problems);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_delete_on_a_verb_address_that_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        let route = format!("{}:open", w.path());
        let delete = || req("DELETE", format!("/act/{route}"), &w.other);
        let r = now(&w.st, delete()).await;
        assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED, "[{name}] control: {}", r.text);
        let a = across(&w, &route, delete(), true).await;
        expect_unavailable(&w, "DELETE on a verb address", &a, &mut problems);
    }
    none(problems);
}

// ---- the `:verb` management look-ups -------------------------------------------------------------

/// A stop that reports it was reached and then waits for the test.
fn stop_at(stop: &Stop) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = oneshot::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    *stop.lock().unwrap() = Some(Box::new(move || {
        let _ = reached_tx.send(());
        let _ = held.recv_timeout(ENDS);
    }));
    (reached_rx, release)
}

/// A world whose executor reports its management look-ups to the returned probe.
async fn spied(name: &'static str, wc: &[u8]) -> (World, Arc<Probe>) {
    let mut w = World::new(name, wc).await;
    let probe = Arc::new(Probe::default());
    let st = Arc::get_mut(&mut w.st).expect("sole owner");
    st.exec = Arc::new(SpyExec { inner: st.exec.clone(), probe: probe.clone() });
    (w, probe)
}

/// `property_op` for the owner on `route`, past the router's refusal.
fn manage_at(w: &World, route: String, method: Method, prop: &'static str, if_match: bool) -> JoinHandle<Response> {
    let st = w.st.clone();
    let mut who = Principal::anonymous();
    who.subject = Some(w.ids.owner.clone());
    let mut headers = HeaderMap::new();
    if if_match {
        headers.insert(header::IF_MATCH, header::HeaderValue::from_static("\"x\""));
    }
    let body = if method == Method::PUT {
        Bytes::from_static(br#"{"dataProperties":[{"name":"detail"}]}"#)
    } else {
        Bytes::new()
    };
    tokio::task::spawn_blocking(move || {
        crate::management::property_op(&st, &route, prop, &method, &who, &None, &headers, body, None)
    })
}

/// [`manage_at`] on the world's `:open` verb.
fn manage(w: &World, method: Method, prop: &'static str, if_match: bool) -> JoinHandle<Response> {
    manage_at(w, format!("{}/{{id}}:open", w.root), method, prop, if_match)
}

async fn managed(call: JoinHandle<Response>) -> Answer {
    let resp = tokio::time::timeout(ENDS, call).await.expect("the request ends").expect("property task");
    answer(resp).await
}

/// The request's look-up runs with the registry cleared, and returns only after the failed reset has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn verb_management_whose_look_up_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let (w, probe) = spied(name, &wc).await;
        let control = manage(&w, Method::GET, "policy", false).await.expect("property task");
        assert_eq!(control.status(), StatusCode::OK, "[{name}] control");
        w.fault.fail_wipe();
        for (what, method, prop, if_match) in [
            ("GET code", Method::GET, "code", false),
            ("GET policy", Method::GET, "policy", false),
            ("GET meta", Method::GET, "meta", false),
            ("GET props", Method::GET, "props", false),
            ("PUT props with If-Match", Method::PUT, "props", true),
            ("DELETE code", Method::DELETE, "code", false),
        ] {
            let (missed, resume) = stop_at(&probe.after_miss);
            let paused = w.pause_reset().await;
            let call = manage(&w, method, prop, if_match);
            tokio::time::timeout(ENDS, missed).await.expect("the look-up misses").expect("the stop ran");
            paused.release.send(()).expect("the wipe is still held");
            let r = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
            assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
            resume.send(()).expect("the request is still held");
            let a = managed(call).await;
            expect_unavailable(&w, what, &a, &mut problems);
        }
    }
    none(problems);
}

/// The policy is found before the reset; the declarations are looked up while the registry is cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_props_read_whose_second_look_up_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let (w, probe) = spied(name, &wc).await;
        w.fault.fail_wipe();
        let (before, look_up) = stop_at(&probe.before_props);
        let (missed, resume) = stop_at(&probe.after_miss);
        let call = manage(&w, Method::GET, "props", false);
        tokio::time::timeout(ENDS, before).await.expect("the policy is read").expect("the stop ran");
        let paused = w.pause_reset().await;
        look_up.send(()).expect("the request is still held");
        tokio::time::timeout(ENDS, missed).await.expect("the look-up misses").expect("the stop ran");
        paused.release.send(()).expect("the wipe is still held");
        let r = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        resume.send(()).expect("the request is still held");
        let a = managed(call).await;
        expect_unavailable(&w, "GET props", &a, &mut problems);
    }
    none(problems);
}

/// A look-up made while the list of verbs is unread proves nothing, though nothing has changed since.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn verb_management_while_the_list_of_verbs_is_unread_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let w = World::new(name, &wc).await;
        w.fault.fail_wipe();
        w.fault.fail_deployments();
        let r = ends(w.reset()).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "[{name}] reset: {}", r.text);
        assert!(!w.st.reset_gate.reset_marked(), "[{name}] control: the reset has ended");
        let a = managed(manage(&w, Method::GET, "policy", false)).await;
        expect_refusal(&w, "GET policy", &a, LIST_FAULT_DETAIL, &mut problems);
    }
    none(problems);
}

/// A reload that drops a verb, with no reset, refuses the look-ups it overlaps and says what happened.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_look_up_beside_a_reload_that_drops_a_verb_is_answered_503_with_its_own_detail() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let (w, probe) = spied(name, &wc).await;
        let nothing = format!("{}/{{id}}:nothing", w.root);
        let control = managed(manage_at(&w, nothing.clone(), Method::GET, "policy", false)).await;
        assert_eq!(control.status, StatusCode::NOT_FOUND, "[{name}] control: {}", control.text);
        let (missed, resume) = stop_at(&probe.after_miss);
        let call = manage_at(&w, nothing, Method::GET, "policy", false);
        tokio::time::timeout(ENDS, missed).await.expect("the look-up misses").expect("the stop ran");
        // The record goes as a peer's removal would leave it, and the reload drops the verb.
        w.st.store.delete_deployment(&format!("{}/{{id}}:open", w.root)).expect("delete the record");
        w.st.exec.reload_all();
        assert!(w.st.exec.verb_info(&format!("{}:open", w.path())).is_none(), "[{name}] control: dropped");
        resume.send(()).expect("the request is still held");
        let a = managed(call).await;
        expect_refusal(&w, "GET policy beside a reload", &a, CHANGED_DETAIL, &mut problems);
    }
    none(problems);
}

// ---- the look-ups a create makes after its first ---------------------------------------------------

/// One read permit with a long wait, so that the test can stop a create before its blocking step and see it end.
fn one_read_at_a_time(w: &mut World) {
    let limiter = crate::read_limiter::ReadLimiter::new(Some(1), None, ENDS);
    Arc::get_mut(&mut w.st).expect("sole owner").read_limiter = Arc::new(limiter);
}

/// `r` as a future this task drives, so nothing past an await runs until the test polls it again.
fn by_hand(w: &World, r: Req) -> Pin<Box<impl Future<Output = Answer>>> {
    let st = w.st.clone();
    Box::pin(async move {
        let mut r = r;
        let body = Body::from(std::mem::take(&mut r.body));
        answer(respond_with(st, r, body).await).await
    })
}

/// Run the request as far as it goes without the thing the test holds; it must still be waiting.
async fn advance(request: &mut Pin<Box<impl Future<Output = Answer>>>) {
    for _ in 0..8 {
        let waits = std::future::poll_fn(|cx| Poll::Ready(request.as_mut().poll(cx).is_pending())).await;
        assert!(waits, "the create waits");
        tokio::task::yield_now().await;
    }
}

/// The answer to `request` while the wipe is held, and the failed reset's end.
async fn answered_during(request: Pin<Box<impl Future<Output = Answer>>>, paused: Paused) -> Answer {
    let a = tokio::time::timeout(ENDS, request).await.expect("the create ends");
    paused.release.send(()).expect("the wipe is still held");
    let r = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "reset: {}", r.text);
    a
}

/// The execute check looks the verb up in the blocking step, after the create has waited for a read permit.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_create_whose_execute_check_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let mut w = World::new(name, &wc).await;
        one_read_at_a_time(&mut w);
        let body = json!({"target": format!("{}:open", w.path()), "intervalSeconds": 3600}).to_string();
        let create = || req("POST", "/act/schedules", &w.owner).body("application/json", body.clone());
        let r = now(&w.st, create()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{name}] control: {}", r.text);
        let held = w.st.read_limiter.acquire_waiting(false).await;
        w.fault.fail_wipe();
        let mut request = by_hand(&w, create());
        advance(&mut request).await;
        let paused = w.pause_reset().await;
        drop(held);
        assert_eq!(w.st.read_limiter.available().0, 0, "[{name}] the create was waiting for the permit");
        let a = answered_during(request, paused).await;
        expect_unavailable(&w, "the execute check", &a, &mut problems);
    }
    none(problems);
}

/// The grant stamp looks the verb up once more, after the blocking step.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_create_whose_grant_stamp_meets_a_failed_wipe_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let mut w = World::new(name, &wc).await;
        one_read_at_a_time(&mut w);
        let body = json!({"target": format!("{}:open", w.path()), "topic": w.path()}).to_string();
        let create = || req("POST", "/act/subscriptions", &w.owner).body("application/json", body.clone());
        let r = now(&w.st, create()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{name}] control: {}", r.text);
        // Hold the blocking step at its topic read, and leave the request unpolled from there.
        let park = w.fault.park_next_get_attrs(&w.path());
        let mut request = by_hand(&w, create());
        advance(&mut request).await;
        let reached = park.clone();
        let reached = tokio::task::spawn_blocking(move || reached.wait_reached(ENDS)).await.expect("wait");
        assert!(reached, "[{name}] the blocking step reads the topic");
        park.release();
        // The permit is free again once the blocking step has ended.
        let free = tokio::time::timeout(ENDS, w.st.read_limiter.acquire_waiting(false)).await;
        drop(free.expect("the blocking step ends"));
        w.fault.fail_wipe();
        let paused = w.pause_reset().await;
        let a = answered_during(request, paused).await;
        expect_unavailable(&w, "the grant stamp", &a, &mut problems);
    }
    none(problems);
}

// ---- signed deliveries ----------------------------------------------------------------------------

/// Deploy `:hook`, an action whose deliveries the host verifies, on the world's object. Answers its route.
fn deploy_verified(w: &mut World) -> String {
    let route = format!("{}:hook", w.path());
    let verify = crate::http_verb::VerifyDecl {
        scheme: "github".into(),
        secret: "ws/1/secrets/k".into(),
        accepted_by: w.ids.owner.clone(),
    };
    let mut policy = crate::policy::Policy::default_for(&w.ids.owner);
    policy.execute = vec![crate::policy::Subject::parse_verb("public")];
    let opts = crate::wasm_exec::DeployOptions {
        http: Some(crate::http_verb::HttpDecl { verify: Some(verify), ..Default::default() }),
        kind: crate::wasm_exec::VerbKind::Action,
        policy,
        ..crate::tests::wasi_wall_tests::wait_opts()
    };
    let st = Arc::get_mut(&mut w.st).expect("sole owner");
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], true));
    st.webhook_keys = Some(crate::http_verb::webhook::keys::KeyCache::new(
        Arc::new(crate::tests::blocking_offload_tests::NoSecrets),
        Arc::new(crate::quota::InstantClock),
    ));
    if let Err(e) = tokio::task::block_in_place(|| w.st.exec.deploy(&route, &w.wc, opts)) {
        panic!("[{}] deploy {route}: {e:?}", w.name);
    }
    assert!(matches!(crate::invoke::verify_gate(&w.st, &route), Ok(Some(_))), "[{}] control: verified", w.name);
    route
}

/// A verified verb ignores the header, so an over-long key is never what refuses the delivery.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_delivery_with_an_over_long_key_that_meets_a_failed_wipe_is_answered_503() {
    static LONG: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| "k".repeat(5000));
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let mut w = World::new(name, &wc).await;
        let route = deploy_verified(&mut w);
        let delivery = || req("POST", format!("/act/{route}"), &w.other).header("idempotency-key", LONG.as_str());
        let r = now(&w.st, delivery()).await;
        assert!(!r.status.is_success(), "[{name}] control, an unsigned delivery is refused: {}", r.text);
        assert!(!r.text.contains("Idempotency-Key"), "[{name}] control, the key is ignored: {}", r.text);
        let a = across(&w, &route, delivery(), true).await;
        expect_unavailable(&w, "delivery with an over-long key", &a, &mut problems);
    }
    none(problems);
}

/// The declaration is found before the reset; the defining route is looked up while the registry is cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_delivery_whose_route_look_up_meets_a_reset_is_answered_503() {
    let Some(wc) = word_count() else { return };
    let mut problems = Vec::new();
    for name in BACKENDS {
        let (mut w, probe) = spied(name, &wc).await;
        let route = deploy_verified(&mut w);
        let (before, look_up) = stop_at(&probe.before_defining);
        let (st, r) = (w.st.clone(), req("POST", format!("/act/{route}"), &w.other));
        let call = tokio::spawn(async move { now(&st, r).await });
        tokio::time::timeout(ENDS, before).await.expect("the declaration is read").expect("the stop ran");
        let paused = w.pause_reset().await;
        look_up.send(()).expect("the request is still held");
        let a = tokio::time::timeout(ENDS, call).await.expect("answered during the reset").expect("request task");
        paused.release.send(()).expect("the wipe is still held");
        let r = tokio::time::timeout(ENDS, paused.reset).await.expect("the reset ends").expect("reset task");
        assert_eq!(r.status, StatusCode::OK, "[{name}] reset: {}", r.text);
        expect_refusal(&w, "delivery", &a, RESET_DETAIL, &mut problems);
    }
    none(problems);
}
