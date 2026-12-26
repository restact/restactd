//! `PUT <verb>/code`: the module size ceiling, what `meta`, discovery and history name after a component
//! replaces a script, and which tag `If-Match` is compared with (the one `GET <verb>/code` serves).
//! Each case runs over a filesystem store, in-process and under process isolation.
//! Run with `cargo test -p restactd --lib code_put`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::compile_cache::sched::Scheduler;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, Store};
use crate::tests::grants_tests::{token, SECRET};
use crate::tests::link_at_deploy_tests::verb_component;
use crate::wasm_exec::WasmtimeExecutor;

const LIMIT: usize = 10 * 1024 * 1024;
const WASM: &str = "application/wasm";
const JS: &str = "text/javascript";
const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const VERB: &str = "codeput/a:run";

/// Whether the JavaScript runner is built; without it the cases skip, unless `RESTACT_REQUIRE_JS=1`.
fn runner_built() -> bool {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
    if p.exists() {
        return true;
    }
    assert!(
        std::env::var("RESTACT_REQUIRE_JS").as_deref() != Ok("1"),
        "RESTACT_REQUIRE_JS=1 but the runner is unavailable at {}",
        p.display()
    );
    eprintln!("  (skip) runner unavailable: {}", p.display());
    false
}

#[derive(Clone, Copy)]
enum Backend {
    InProcess,
    Isolation,
}

impl Backend {
    const ALL: [Backend; 2] = [Backend::InProcess, Backend::Isolation];

    fn name(self) -> &'static str {
        match self {
            Backend::InProcess => "in-process",
            Backend::Isolation => "isolation",
        }
    }
}

/// A host with HS256 auth over the filesystem store in `dir`; a second one on the same `dir` is a restart.
struct Fx {
    st: Arc<AppState>,
    who: String,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {} {}", self.status, self.text()))
    }
    fn etag(&self) -> String {
        let v = self.headers.get(header::ETAG);
        v.unwrap_or_else(|| panic!("no ETag: {} {}", self.status, self.text())).to_str().unwrap().to_string()
    }
    fn detail(&self) -> String {
        serde_json::from_slice::<Value>(&self.body)
            .ok()
            .and_then(|v| v["detail"].as_str().map(str::to_string))
            .unwrap_or_else(|| self.text())
    }
}

impl Fx {
    fn on(backend: Backend, dir: &Path) -> Fx {
        let open = || Arc::new(FsStore::open(crate::store::fs_store_root(dir)).expect("open FsStore"));
        let store: Arc<dyn Store> = open();
        let mut inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        let bin = crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary");
        let exec: Arc<dyn Executor> = match backend {
            Backend::InProcess => {
                // A booted host compiles uploads in a child, under the scheduler.
                let child = ChildConfig::new(bin).memory_mb(512).cpu_seconds(60);
                inner.set_compile_mode(CompileMode::Child(child));
                inner.set_compile_scheduler(Scheduler::new(2, 60));
                Arc::new(inner)
            }
            Backend::Isolation => {
                open().page_token_key(&[7u8; 32]).expect("page-token key");
                let data = dir.to_str().unwrap().to_string();
                let mut pe = ProcessExecutor::new(inner, Some(data)).expect("process executor");
                pe.set_confinement(None);
                pe.with_test_compile_child();
                pe.set_exe(bin);
                pe.set_worker_timeout_ms(60_000);
                Arc::new(pe)
            }
        };
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        let runner = Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL);
        crate::bootstrap::bootstrap_js_runner(&st, runner.to_str().unwrap());
        Fx { st: Arc::new(st), who: token("alice") }
    }

    async fn call(&self, method: &str, uri: &str, who: Option<&str>, hdrs: &[(&str, &str)], body: &[u8]) -> Reply {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = who {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        for (k, v) in hdrs {
            b = b.header(*k, *v);
        }
        let router = crate::build_router(self.st.clone(), Vec::new());
        let resp = router.oneshot(b.body(Body::from(body.to_vec())).unwrap()).await.expect("response");
        let (status, headers) = (resp.status(), resp.headers().clone());
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("body").to_vec();
        Reply { status, headers, body }
    }

    async fn get(&self, uri: &str) -> Reply {
        self.call("GET", uri, Some(&self.who), &[], b"").await
    }

    async fn post_module(&self, verb: &str, up: &Upload, extra: &str) -> Reply {
        let lang = if up.media == JS { "&lang=text/javascript" } else { "" };
        let uri = format!("/act/modules?verb={verb}&kind=action&wall_ms=30000{lang}{extra}");
        self.call("POST", &uri, Some(&self.who), &[("content-type", up.media)], &up.bytes).await
    }

    async fn deploy(&self, up: &Upload) {
        let r = self.post_module(VERB, up, "").await;
        assert_eq!(r.status, StatusCode::CREATED, "setup deploy: {}", r.text());
    }

    async fn put_as(&self, who: Option<&str>, up: &Upload, if_match: Option<&str>) -> Reply {
        let mut h = vec![("content-type", up.media)];
        h.extend(if_match.map(|t| ("if-match", t)));
        self.call("PUT", &format!("/act/{VERB}/code"), who, &h, &up.bytes).await
    }

    async fn put(&self, up: &Upload, if_match: Option<&str>) -> Reply {
        self.put_as(Some(&self.who), up, if_match).await
    }

    async fn must_put(&self, up: &Upload) {
        let r = self.put(up, None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "setup PUT: {}", r.text());
    }

    async fn code_tag(&self) -> String {
        let r = self.get(&format!("/act/{VERB}/code")).await;
        assert_eq!(r.status, StatusCode::OK, "GET code: {}", r.text());
        r.etag()
    }

    async fn run(&self) -> (StatusCode, String) {
        // The component fixture answers out of address 0, where a non-empty input would be written.
        let uri = format!("/act/{VERB}");
        let r = self.call("POST", &uri, Some(&self.who), &[("content-type", "text/plain")], b"").await;
        (r.status, r.text())
    }

    async fn meta(&self) -> Value {
        let r = self.get(&format!("/act/{VERB}/meta")).await;
        assert_eq!(r.status, StatusCode::OK, "GET meta: {}", r.text());
        r.json()
    }

    /// The verb descriptor discovery lists for the verb.
    async fn discovered(&self) -> Value {
        fn find(v: &Value) -> Option<Value> {
            match v {
                Value::Object(m) if m.get("route").and_then(Value::as_str) == Some(VERB) => m.get("verb").cloned(),
                Value::Object(m) => m.values().find_map(find),
                Value::Array(a) => a.iter().find_map(find),
                _ => None,
            }
        }
        let doc = self.get("/.well-known/restact").await.json();
        find(&doc).unwrap_or_else(|| panic!("{VERB} is not in discovery: {doc}"))
    }

    async fn history(&self, route: &str) -> Value {
        let r = self.get(&format!("/act/{route}/history")).await;
        assert_eq!(r.status, StatusCode::OK, "GET history: {}", r.text());
        r.json()
    }

    async fn rollback(&self, route: &str, entry: &Value) {
        let mut target = serde_json::Map::new();
        for k in ["sha256", "sourceSha256", "sourceMediaType"] {
            if let Some(v) = entry.get(k) {
                target.insert(k.to_string(), v.clone());
            }
        }
        let body = Value::Object(target).to_string();
        let uri = format!("/act/{route}/rollback");
        let h = [("content-type", "application/json")];
        let r = self.call("POST", &uri, Some(&self.who), &h, body.as_bytes()).await;
        assert!(r.status.is_success(), "rollback to {body}: {} {}", r.status, r.text());
    }
}

struct Upload {
    media: &'static str,
    bytes: Vec<u8>,
    /// What a call of the deployed verb answers.
    answers: &'static str,
}

fn leb(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        out.push(if n == 0 { b } else { b | 0x80 });
        if n == 0 {
            return out;
        }
    }
}

/// A valid component of exactly `len` bytes: the verb fixture plus one custom section.
fn padded(len: usize) -> Upload {
    let mut bytes = verb_component("");
    let room = len - bytes.len() - 1;
    let payload = (1..=5).map(|w| room - w).find(|p| leb(*p).len() + p == room).expect("a length that fits");
    bytes.push(0);
    bytes.extend(leb(payload));
    bytes.extend([3, b'p', b'a', b'd']);
    bytes.resize(len, 0);
    Upload { media: WASM, bytes, answers: "" }
}

/// Distinct components that behave alike.
fn component(n: usize) -> Upload {
    padded(verb_component("").len() + 16 + n)
}

fn script(answers: &'static str) -> Upload {
    Upload { media: JS, bytes: format!("function invoke(i){{ return \"{answers}\" }}").into_bytes(), answers }
}

fn oversized_script() -> Upload {
    let mut bytes = script("big").bytes;
    bytes.extend_from_slice(b"\n//");
    bytes.resize(LIMIT + 1, b'a');
    Upload { media: JS, bytes, answers: "big" }
}

/// Collects every failed expectation, so one run names all of them on both backends.
#[derive(Default)]
struct Check(Vec<String>);

impl Check {
    fn that(&mut self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.0.push(what());
        }
    }
    fn done(self) {
        assert!(self.0.is_empty(), "{} failed:\n{}", self.0.len(), self.0.join("\n"));
    }
}

fn short(s: &str) -> String {
    s.chars().take(300).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_over_the_module_ceiling_is_413_with_the_deploy_detail() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let want = format!("module is {} bytes; limit is {LIMIT}", LIMIT + 1);
        for stored in [component(1), script("old")] {
            let dir = tempfile::tempdir().unwrap();
            let fx = Fx::on(backend, dir.path());
            let kind = stored.media;
            fx.deploy(&stored).await;
            let big = padded(LIMIT + 1);
            let posted = fx.post_module("codeput/new:run", &big, "").await;
            assert_eq!(posted.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] POST control: {}", posted.text());
            assert_eq!(posted.detail(), want, "[{n}] POST control");

            let tag = fx.code_tag().await;
            for (label, if_match) in [
                ("no If-Match", None),
                ("a stale If-Match", Some("\"deadbeef\"")),
                ("the current If-Match", Some(&*tag)),
            ] {
                let r = fx.put(&big, if_match).await;
                c.that(r.status == StatusCode::PAYLOAD_TOO_LARGE && r.detail() == want, || {
                    format!("[{n}] over {kind}, {label}: want 413 {want:?}, got {} {}", r.status, short(&r.text()))
                });
            }
            let after = fx.code_tag().await;
            c.that(after == tag, || format!("[{n}] over {kind}: stored code changed, {tag} -> {after}"));
            let ran = fx.run().await;
            c.that(ran == (StatusCode::OK, stored.answers.to_string()), || {
                format!("[{n}] over {kind}: the stored code no longer answers {:?}: {ran:?}", stored.answers)
            });
        }
    }
    c.done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_authorization_answers_before_the_size() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(&component(1)).await;
        let tag = fx.code_tag().await;
        let bob = token("bob");
        for up in [padded(LIMIT + 1), oversized_script()] {
            for if_match in [None, Some("\"deadbeef\"")] {
                for (who, want) in [(Some(bob.as_str()), StatusCode::FORBIDDEN), (None, StatusCode::UNAUTHORIZED)] {
                    let r = fx.put_as(who, &up, if_match).await;
                    c.that(r.status == want, || {
                        format!("[{n}] {} {if_match:?}: want {want}, got {} {}", up.media, r.status, short(&r.text()))
                    });
                }
            }
        }
        assert_eq!(fx.code_tag().await, tag, "[{n}] a refused caller changed the code");
    }
    c.done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_of_exactly_the_ceiling_is_accepted() {
    if !runner_built() {
        return;
    }
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(&script("old")).await;
        let big = padded(LIMIT);
        assert_eq!(big.bytes.len(), LIMIT);
        let r = fx.put(&big, None).await;
        assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {}", short(&r.text()));
        assert_eq!(fx.run().await, (StatusCode::OK, String::new()), "[{n}] the new component runs");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_of_an_oversized_script_answers_as_a_deploy_does() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        for stored in [script("old"), component(1)] {
            let dir = tempfile::tempdir().unwrap();
            let fx = Fx::on(backend, dir.path());
            fx.deploy(&stored).await;
            let tag = fx.code_tag().await;
            let big = oversized_script();
            let posted = fx.post_module("codeput/new:run", &big, "").await;
            assert_eq!(posted.status, StatusCode::PAYLOAD_TOO_LARGE, "[{n}] POST control: {}", short(&posted.text()));
            let r = fx.put(&big, None).await;
            c.that(r.status == posted.status && r.detail() == posted.detail(), || {
                format!(
                    "[{n}] script over {}: POST answers {} {:?}, PUT answers {} {}",
                    stored.media,
                    posted.status,
                    posted.detail(),
                    r.status,
                    short(&r.text())
                )
            });
            let after = fx.code_tag().await;
            c.that(after == tag, || format!("[{n}] script over {}: stored code changed", stored.media));
        }
    }
    c.done();
}

/// `meta`, discovery and history after a component has replaced a script. `meta` names no source media type
/// for a component; the descriptor in it and in discovery says `application/wasm`.
async fn expect_component(fx: &Fx, c: &mut Check, at: &str) {
    let meta = fx.meta().await;
    c.that(meta.get("sourceMediaType").is_none(), || {
        format!("[{at}] meta.sourceMediaType: want absent for a component, got {}", meta["sourceMediaType"])
    });
    c.that(meta["verb"]["sourceMediaType"] == WASM, || {
        format!("[{at}] meta.verb.sourceMediaType: want {WASM}, got {}", meta["verb"]["sourceMediaType"])
    });
    let found = fx.discovered().await;
    c.that(found["sourceMediaType"] == WASM, || {
        format!("[{at}] discovery sourceMediaType: want {WASM}, got {}", found["sourceMediaType"])
    });
    let history = fx.history(VERB).await;
    c.that(history.get("sourceSha256").is_none() && history.get("sourceMediaType").is_none(), || {
        format!("[{at}] history current names a source: {} {}", history["sourceSha256"], history["sourceMediaType"])
    });
    let ran = fx.run().await;
    c.that(ran == (StatusCode::OK, String::new()), || format!("[{at}] the component does not run: {ran:?}"));
}

async fn expect_script(fx: &Fx, c: &mut Check, at: &str, answers: &str) {
    let meta = fx.meta().await;
    c.that(meta["sourceMediaType"] == JS && meta["verb"]["sourceMediaType"] == JS, || {
        format!("[{at}] meta: want {JS}, got {} / {}", meta["sourceMediaType"], meta["verb"]["sourceMediaType"])
    });
    let found = fx.discovered().await;
    c.that(found["sourceMediaType"] == JS, || format!("[{at}] discovery: want {JS}, got {}", found["sourceMediaType"]));
    let history = fx.history(VERB).await;
    c.that(history["sourceMediaType"] == JS && history.get("sourceSha256").is_some(), || {
        format!("[{at}] history current: want a {JS} source, got {history}")
    });
    let ran = fx.run().await;
    c.that(ran == (StatusCode::OK, answers.to_string()), || format!("[{at}] the script does not run: {ran:?}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_of_a_component_over_a_script_names_application_wasm() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(&script("old")).await;
        fx.must_put(&component(1)).await;
        expect_component(&fx, &mut c, &format!("{n}, after PUT")).await;
        drop(fx);
        let fx = Fx::on(backend, dir.path());
        expect_component(&fx, &mut c, &format!("{n}, after a restart")).await;
    }
    c.done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_of_a_component_over_a_script_rolls_back_both_ways() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(&script("old")).await;
        fx.must_put(&component(1)).await;
        let first = fx.code_tag().await;
        fx.must_put(&component(2)).await;

        let history = fx.history(VERB).await;
        let entries = history["history"].as_array().expect("history entries").clone();
        let script_entry = entries.iter().find(|e| e.get("sourceSha256").is_some()).expect("the script entry").clone();
        let component_entry = entries
            .iter()
            .find(|e| format!("\"{}\"", e["sha256"].as_str().unwrap()) == first)
            .expect("the first component's entry")
            .clone();
        c.that(component_entry.get("sourceMediaType").is_none_or(|m| m == WASM), || {
            format!("[{n}] the superseded component's history entry says {}", component_entry["sourceMediaType"])
        });

        fx.rollback(VERB, &script_entry).await;
        expect_script(&fx, &mut c, &format!("{n}, rolled back to the script"), "old").await;
        fx.rollback(VERB, &component_entry).await;
        expect_component(&fx, &mut c, &format!("{n}, rolled back to the component")).await;
        let now = fx.code_tag().await;
        c.that(now == first, || format!("[{n}] the rollback serves {now}, not the first component {first}"));
    }
    c.done();
}

/// Control for the other direction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_of_a_script_over_a_component_names_the_script() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(&component(1)).await;
        fx.must_put(&script("new")).await;
        expect_script(&fx, &mut c, &format!("{n}, after PUT"), "new").await;
        drop(fx);
        let fx = Fx::on(backend, dir.path());
        expect_script(&fx, &mut c, &format!("{n}, after a restart"), "new").await;
    }
    c.done();
}

/// `to` replaces `from` under each `If-Match`: the tag `GET` serves and `*` are admitted, others change nothing.
async fn if_match_cell(c: &mut Check, backend: Backend, from: [Upload; 2], to: Upload, label: &str) {
    let n = backend.name();
    for case in ["current", "star", "stale", "runner"] {
        let [older, current] = &from;
        if case == "runner" && current.media != JS {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        fx.deploy(older).await;
        let stale = fx.code_tag().await;
        fx.must_put(current).await;
        let tag = fx.code_tag().await;
        assert_ne!(stale, tag, "[{n}] {label}: setup");
        let sent = match case {
            "current" => tag.clone(),
            "star" => "*".to_string(),
            "stale" => stale,
            _ => {
                let uri = format!("/act/{VERB}/code");
                let r = fx.call("GET", &uri, Some(&fx.who), &[("accept", WASM)], b"").await;
                assert_eq!(r.status, StatusCode::OK, "[{n}] {label}: GET the runner: {}", r.text());
                assert_ne!(r.etag(), tag, "[{n}] {label}: the runner's hash is not the current tag");
                r.etag()
            }
        };
        let admitted = matches!(case, "current" | "star");
        let want = if admitted { StatusCode::NO_CONTENT } else { StatusCode::PRECONDITION_FAILED };
        let r = fx.put(&to, Some(&sent)).await;
        c.that(r.status == want, || {
            format!("[{n}] {label}, {case}: want {want}, got {} {}", r.status, short(&r.text()))
        });
        let after = fx.code_tag().await;
        let ran = fx.run().await;
        if admitted {
            c.that(after != tag && ran == (StatusCode::OK, to.answers.to_string()), || {
                format!("[{n}] {label}, {case}: the new code is not live: {ran:?}")
            });
        } else {
            c.that(after == tag && ran == (StatusCode::OK, current.answers.to_string()), || {
                format!("[{n}] {label}, {case}: refused, yet the stored code changed: {ran:?}")
            });
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_if_match_component_over_script() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let from = [script("one"), script("two")];
        if_match_cell(&mut c, backend, from, component(1), "component over script").await;
    }
    c.done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_if_match_script_over_component() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let from = [component(1), component(2)];
        if_match_cell(&mut c, backend, from, script("new"), "script over component").await;
    }
    c.done();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_if_match_same_kind() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let from = [component(1), component(2)];
        if_match_cell(&mut c, backend, from, component(3), "component over component").await;
        let from = [script("one"), script("two")];
        if_match_cell(&mut c, backend, from, script("new"), "script over script").await;
    }
    c.done();
}

/// Removes the stored bytes `tag` names.
fn lose_code(dir: &std::path::Path, tag: &str, label: &str) {
    let sha = tag.trim_matches('"');
    let blobs = crate::store::fs_store_root(dir).join("blobs");
    let lost: Vec<_> = std::fs::read_dir(&blobs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().is_some_and(|f| f.to_string_lossy().starts_with(sha)))
        .collect();
    assert!(!lost.is_empty(), "{label}: control: the code is where the test removes it");
    for p in lost {
        std::fs::remove_file(p).unwrap();
    }
}

fn quoted_sha(bytes: &[u8]) -> String {
    format!("\"{}\"", crate::store::sha256_hex(bytes))
}

/// The rollback body that names the history entry `to`.
fn rollback_to(to: &Value) -> String {
    let mut target = serde_json::Map::new();
    for k in ["sha256", "sourceSha256", "sourceMediaType"] {
        if let Some(v) = to.get(k) {
            target.insert(k.to_string(), v.clone());
        }
    }
    Value::Object(target).to_string()
}

/// `If-Match: *` matches a verb that exists, whether or not its code can be read; a list with an empty member
/// matches no tag, so not a missing one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn if_match_star_admits_a_write_over_a_lost_source_or_component() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        for (kind, old, mid) in [("source", script("old"), script("mid")), ("component", component(1), component(2))] {
            for op in ["PUT", "rollback", "DELETE"] {
                let label = format!("[{n}] {op} over a lost {kind}");
                let dir = tempfile::tempdir().unwrap();
                let fx = Fx::on(backend, dir.path());
                fx.deploy(&old).await;
                fx.must_put(&mid).await;
                let tag = fx.code_tag().await;
                let back = rollback_to(&fx.history(VERB).await["history"][0]);
                lose_code(dir.path(), &tag, &label);
                let up = component(3);
                for (sent, want) in [
                    (tag.as_str(), StatusCode::PRECONDITION_FAILED),
                    ("\"stale\",", StatusCode::PRECONDITION_FAILED),
                    ("", StatusCode::PRECONDITION_FAILED),
                    ("*", StatusCode::NO_CONTENT),
                ] {
                    let r = match op {
                        "PUT" => fx.put(&up, Some(sent)).await,
                        "rollback" => {
                            let h = [("content-type", "application/json"), ("if-match", sent)];
                            fx.call("POST", &format!("/act/{VERB}/rollback"), Some(&fx.who), &h, back.as_bytes()).await
                        }
                        _ => {
                            let h = [("if-match", sent)];
                            fx.call("DELETE", &format!("/act/{VERB}/code"), Some(&fx.who), &h, b"").await
                        }
                    };
                    c.that(r.status == want || (want.is_success() && r.status.is_success()), || {
                        format!("{label}, If-Match {sent:?}: want {want}, got {} {}", r.status, short(&r.text()))
                    });
                    if r.status.is_success() {
                        break;
                    }
                }
                let row = fx.st.store.deployment(&crate::registry::canonical_route(VERB)).expect("store read");
                c.that(row.is_none() == (op == "DELETE"), || format!("{label}: the record after the write"));
                if op != "DELETE" {
                    let live = if op == "PUT" { &up } else { &old };
                    let ran = fx.run().await;
                    c.that(ran == (StatusCode::OK, live.answers.to_string()), || format!("{label}: runs {ran:?}"));
                    let now = fx.get(&format!("/act/{VERB}/code")).await;
                    c.that(now.status == StatusCode::OK && now.etag() == quoted_sha(&live.bytes), || {
                        format!("{label}: GET code after the write: {}", now.status)
                    });
                }
            }
        }
    }
    c.done();
}

/// A caller who may not manage the verb gets the same refusal whether its code is sound or lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_learns_nothing_of_a_lost_source_or_component() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    let bob = token("bob");
    for (kind, old, mid) in [("source", script("old"), script("mid")), ("component", component(1), component(2))] {
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(Backend::ALL[0], dir.path());
        fx.deploy(&old).await;
        fx.must_put(&mid).await;
        let tag = fx.code_tag().await;
        let back = rollback_to(&fx.history(VERB).await["history"][0]);
        let up = component(3);
        let mut seen: Vec<Vec<(StatusCode, Option<String>, String)>> = Vec::new();
        for lost in [false, true] {
            if lost {
                lose_code(dir.path(), &tag, kind);
            }
            let mut answers = Vec::new();
            for sent in [None, Some("*"), Some(tag.as_str())] {
                let guard: Vec<(&str, &str)> = sent.map(|t| ("if-match", t)).into_iter().collect();
                let mut json = guard.clone();
                json.push(("content-type", "application/json"));
                let code = format!("/act/{VERB}/code");
                let rollback = format!("/act/{VERB}/rollback");
                for r in [
                    fx.put_as(Some(&bob), &up, sent).await,
                    fx.call("DELETE", &code, Some(&bob), &guard, b"").await,
                    fx.call("POST", &rollback, Some(&bob), &json, back.as_bytes()).await,
                    fx.call("GET", &code, Some(&bob), &[], b"").await,
                ] {
                    let vary = r.headers.get(header::VARY).map(|v| v.to_str().unwrap().to_string());
                    c.that(r.status == StatusCode::FORBIDDEN, || {
                        format!("{kind}, lost {lost}, If-Match {sent:?}: want 403, got {}", r.status)
                    });
                    answers.push((r.status, vary, r.text()));
                }
            }
            seen.push(answers);
        }
        c.that(seen[0] == seen[1], || format!("{kind}: the stranger's answers change when the code is lost"));
    }
    c.done();
}

/// With its source lost, a script verb has no code tag: no tag in `If-Match` admits a write, and an unguarded
/// upload replaces it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_writes_over_a_lost_source_match_no_tag() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let cases =
            [("PUT", script("new")), ("PUT", component(1)), ("rollback", script("new")), ("DELETE", script("new"))];
        for (op, up) in cases {
            let label = format!("[{n}] {op} {}", up.media);
            let dir = tempfile::tempdir().unwrap();
            let fx = Fx::on(backend, dir.path());
            fx.deploy(&script("old")).await;
            fx.must_put(&script("mid")).await;
            let source_tag = fx.code_tag().await;
            let row = || fx.st.store.deployment(&crate::registry::canonical_route(VERB)).expect("store read");
            let runner_tag = format!("\"{}\"", row().expect("stored").sha256);
            assert_ne!(runner_tag, source_tag, "{label}: setup");
            let previous = fx.history(VERB).await["history"][0].clone();
            lose_code(dir.path(), &source_tag, &label);
            let r = fx.get(&format!("/act/{VERB}/code")).await;
            let tagged = r.headers.contains_key(header::ETAG);
            c.that(r.status == StatusCode::NOT_FOUND && r.detail() == "no source stored" && !tagged, || {
                format!("{label}: GET code: {}, ETag {tagged}", r.status)
            });

            let stored = serde_json::to_value(row()).unwrap();
            let history = fx.history(VERB).await;
            for (which, tag) in [("the lost source's tag", &source_tag), ("the runner's tag", &runner_tag)] {
                let r = match op {
                    "PUT" => fx.put(&up, Some(tag)).await,
                    "rollback" => {
                        let h = [("content-type", "application/json"), ("if-match", tag.as_str())];
                        let body = rollback_to(&previous);
                        fx.call("POST", &format!("/act/{VERB}/rollback"), Some(&fx.who), &h, body.as_bytes()).await
                    }
                    _ => {
                        let h = [("if-match", tag.as_str())];
                        fx.call("DELETE", &format!("/act/{VERB}/code"), Some(&fx.who), &h, b"").await
                    }
                };
                c.that(r.status == StatusCode::PRECONDITION_FAILED, || {
                    format!("{label} with {which}: want 412, got {} {}", r.status, short(&r.text()))
                });
                let now = serde_json::to_value(row()).unwrap();
                c.that(now == stored, || format!("{label} with {which}: the record changed"));
                if now != stored {
                    break;
                }
                c.that(fx.history(VERB).await == history, || format!("{label} with {which}: history changed"));
            }

            let r = fx.put(&up, None).await;
            c.that(r.status == StatusCode::NO_CONTENT, || {
                format!("{label}: unguarded PUT: want 204, got {} {}", r.status, short(&r.text()))
            });
            let ran = fx.run().await;
            c.that(ran == (StatusCode::OK, up.answers.to_string()), || {
                format!("{label}: the new code does not run: {ran:?}")
            });
        }
    }
    c.done();
}

/// Reads an owner-only object and names the invoker, so one answer shows whose authority ran and which code.
fn probe(version: &str) -> String {
    format!(
        "function invoke(i){{ var x=obj.getAt('codeput/secret','note'), n=x==null?'none':String(x); \
         return JSON.stringify({{v:'{version}', note:n, inv:caller.invoker()||null}}) }}"
    )
}

const OWNER_ONLY: &str = "owner-only-note";

/// [`probe`] for the verb without the grant, which may not ask.
fn probe_without_grant(version: &str) -> String {
    probe(version).replace("caller.invoker()||null", "null")
}

/// Bob's call of `route`: the version that ran, whether it read the owner's note, and whether it saw the invoker.
async fn bob_sees(fx: &Fx, bob: &str, route: &str) -> (String, bool, bool) {
    let text = [("content-type", "text/plain")];
    let r = fx.call("POST", &format!("/act/{route}"), Some(bob), &text, b"").await;
    assert_eq!(r.status, StatusCode::OK, "{route}: {}", r.text());
    let v = r.json();
    (v["v"].as_str().unwrap_or_default().to_string(), v["note"] == OWNER_ONLY, v["inv"].is_string())
}

/// A code-only write, and a rollback, keep `runs_as=owner` and the invoker grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn code_put_and_rollback_keep_runs_as_owner_and_invoker() {
    if !runner_built() {
        return;
    }
    let mut c = Check::default();
    for backend in Backend::ALL {
        let n = backend.name();
        let dir = tempfile::tempdir().unwrap();
        let fx = Fx::on(backend, dir.path());
        let bob = token("bob");
        let note = format!(r#"{{"note":"{OWNER_ONLY}","$policy":{{"read":["owner"],"write":["owner"]}}}}"#);
        let json = [("content-type", "application/json")];
        let r = fx.call("PUT", "/act/codeput/secret", Some(&fx.who), &json, note.as_bytes()).await;
        assert_eq!(r.status, StatusCode::CREATED, "[{n}] setup: {}", r.text());

        // The second route is the control: the same code with neither option.
        let cases = [
            ("codeput/owned:run", "&exec=public&runs_as=owner&invoker=1", true),
            ("codeput/plain:run", "&exec=public", false),
        ];
        for (route, options, elevated) in cases {
            let src = if elevated { probe } else { probe_without_grant };
            let v1 = Upload { media: JS, bytes: src("v1").into_bytes(), answers: "" };
            let r = fx.post_module(route, &v1, options).await;
            assert_eq!(r.status, StatusCode::CREATED, "[{n}] {route}: setup deploy: {}", r.text());
            let want = |version: &str| (version.to_string(), elevated, elevated);
            assert_eq!(bob_sees(&fx, &bob, route).await, want("v1"), "[{n}] {route}: premise");

            let js = [("content-type", JS)];
            let code = format!("/act/{route}/code");
            let r = fx.call("PUT", &code, Some(&fx.who), &js, src("v2").as_bytes()).await;
            assert_eq!(r.status, StatusCode::NO_CONTENT, "[{n}] {route}: PUT code: {}", r.text());

            for (step, version) in [("a code PUT", "v2"), ("a rollback", "v1")] {
                if step == "a rollback" {
                    fx.rollback(route, &fx.history(route).await["history"][0]).await;
                }
                let meta = fx.get(&format!("/act/{route}/meta")).await.json();
                let runs_as = meta["verb"]["runsAs"].as_str();
                let invoker = meta["verb"]["invoker"].as_bool();
                c.that(runs_as == elevated.then_some("owner") && invoker == elevated.then_some(true), || {
                    format!("[{n}] {route} after {step}: runsAs {runs_as:?}, invoker {invoker:?}")
                });
                let seen = bob_sees(&fx, &bob, route).await;
                c.that(seen == want(version), || {
                    format!("[{n}] {route} after {step}: (version, read the note, saw invoker) = {seen:?}")
                });
            }
        }
    }
    c.done();
}
