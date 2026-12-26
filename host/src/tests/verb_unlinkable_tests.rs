//! restact#626: a verb whose STORED component no longer links against the host's world (a host
//! upgrade or interface change since it was deployed, or a record from before link-at-deploy) is
//! reported for what it is.
//!
//! * Invoking it answers `500` with `restact_code` `verb-unlinkable`; the detail names the verb
//!   route and the import that does not link, and never says the guest trapped (it never ran).
//! * The link failure is remembered per component: later calls answer the same way without
//!   loading the component again.
//! * The verb stays listed in discovery with its descriptor unchanged.
//! * One operator log line per unlinkable verb, prefixed `verb-unlinkable:`, naming the route and
//!   the import. A removed interface is known from the stored import names, so it is logged at
//!   boot; a changed signature is only known by linking, so it is logged on the first call.
//!   Never once per call.
//! * Both executor backends answer alike; the in-process backend runs over Mem, Fs and (with
//!   `RESTACT_DATABASE_URL`) PostgreSQL, the process-isolation backend over Fs.
//!
//! The unlinkable record is written to the store directly, because deploy now refuses it.
//!
//! Run with `CARGO_BUILD_JOBS=3 cargo test -p restactd verb_unlinkable -- --test-threads=2`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::{sha256_hex, FsStore, Store};
use crate::tests::grants_tests::{backends, state_on, uniq};
use crate::tests::kill_on_drop::{KillOnDrop, SpawnOwned as _};
use crate::wasm_exec::{Limits, WasmtimeExecutor};
use crate::AppState;

/// An interface the host no longer defines, imported by an otherwise valid verb. It declares a
/// function, as a real interface does (the linker accepts an import whose instance type is empty).
const REMOVED_IMPORT: &str = "rest-act:plugin/retired@0.1.0";
/// An interface the host still defines, imported with a signature it does not have.
const CHANGED_IMPORT: &str = "rest-act:plugin/host@0.1.0";

struct Case {
    label: &'static str,
    /// The import named in the stored manifest, and expected in the detail and the log line.
    import: &'static str,
    wasm: Vec<u8>,
    /// Whether the stored import NAMES alone show it cannot link (so the boot log can say so).
    known_at_boot: bool,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            label: "removed interface",
            import: REMOVED_IMPORT,
            wasm: crate::tests::link_at_deploy_tests::verb_component(&format!(
                r#"(import "{REMOVED_IMPORT}" (instance (export "gone" (func))))"#
            )),
            known_at_boot: true,
        },
        Case {
            label: "changed signature",
            import: CHANGED_IMPORT,
            wasm: crate::tests::link_at_deploy_tests::verb_component(&format!(
                r#"(import "{CHANGED_IMPORT}" (instance (export "log" (func (param "x" u32)))))"#
            )),
            known_at_boot: false,
        },
    ]
}

/// A short alphanumeric tag, unique per call, so routes never collide on a shared database.
fn tag() -> String {
    uniq("ul").chars().filter(char::is_ascii_alphanumeric).collect()
}

/// Write the component and a deployment record for `route` straight into `store`.
fn seed(store: &dyn Store, route: &str, case: &Case) {
    let sha = sha256_hex(&case.wasm);
    store.put_blob(&sha, &case.wasm).unwrap();
    let lim = Limits::default();
    let rec: crate::store::DeploymentRecord = serde_json::from_value(json!({
        "route": route, "kind": "function", "sha256": sha, "fuel": lim.fuel,
        "memory_bytes": lim.memory_bytes, "wall_clock_ms": lim.wall_clock_ms,
        "owner": "anonymous", "imports": [case.import],
    }))
    .unwrap();
    store.put_deployment(&rec).unwrap();
}

/// Invoke and map the failure the way the HTTP layer does: (status, restact_code, detail).
fn call(exec: &dyn Executor, route: &str) -> (u16, String, String) {
    match exec.invoke(route, None, &Principal::anonymous(), Vec::new()) {
        Ok(b) => panic!("{route}: an unlinkable verb must not run, got {:?}", String::from_utf8_lossy(&b)),
        Err(e) => {
            let (s, code, detail) = crate::http_util::invoke_error_parts(e);
            (s.as_u16(), code, detail)
        }
    }
}

fn assert_unlinkable(got: &(u16, String, String), route: &str, case: &Case, ctx: &str) {
    let (status, code, detail) = got;
    assert_eq!((*status, code.as_str()), (500, "verb-unlinkable"), "{ctx}: {code}: {detail}");
    assert!(detail.contains(route), "{ctx}: the detail names the verb route `{route}`: {detail}");
    assert!(
        detail.contains(case.import.split('@').next().unwrap()),
        "{ctx}: the detail names the import `{}`: {detail}",
        case.import
    );
    assert!(!detail.to_lowercase().contains("trapped"), "{ctx}: the guest never ran, so it did not trap: {detail}");
}

/// The in-process executor over each store backend, with the unlinkable record already stored.
fn each_inprocess_backend(case: &Case, mut f: impl FnMut(&str, &str, Arc<dyn Store>)) {
    for be in backends() {
        let route = format!("{}:probe", tag());
        seed(be.store.as_ref(), &route, case);
        f(&format!("{}/{}", be.name, case.label), &route, be.store.clone());
    }
}

/// An Fs data directory and the process-isolation executor over it (the worker opens the same
/// directory as its own store). Returns (store, in-process executor, process executor, keep-alive).
fn process_over_fs(case: &Case, route: &str) -> (Arc<dyn Store>, Arc<dyn Executor>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let fs = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
    fs.page_token_key(&[7u8; 32]).expect("page-token key");
    seed(fs.as_ref(), route, case);
    let store: Arc<dyn Store> = fs;
    let inner = WasmtimeExecutor::new(store.clone()).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    pe.with_test_compile_child();
    pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
    (store, Arc::new(pe), dir)
}

// ---- 1. the answer ---------------------------------------------------------------------------

fn invoking_a_stored_verb_that_no_longer_links_is_500_verb_unlinkable() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let exec = WasmtimeExecutor::new(store).unwrap();
            assert_unlinkable(&call(&exec, route), route, &case, ctx);
        });
    }
}

fn process_isolation_answers_the_same_500_verb_unlinkable() {
    for case in cases() {
        let route = format!("{}:probe", tag());
        let (_store, exec, _keep) = process_over_fs(&case, &route);
        let ctx = format!("process-isolation/{}", case.label);
        assert_unlinkable(&call(exec.as_ref(), &route), &route, &case, &ctx);
        assert_unlinkable(&call(exec.as_ref(), &route), &route, &case, &format!("{ctx} (second call)"));
    }
}

/// A stored component that imports `api-root` from `request`, which has none: the answer names the import.
#[test]
fn a_stored_verb_importing_request_api_root_is_500_verb_unlinkable_naming_it() {
    let case = Case {
        label: "function request does not have",
        import: "rest-act:plugin/request@0.1.0",
        wasm: crate::tests::link_at_deploy_tests::verb_component(
            r#"(import "rest-act:plugin/request@0.1.0" (instance (export "api-root" (func (result string)))))"#,
        ),
        known_at_boot: false,
    };
    let check = |exec: &dyn Executor, route: &str, ctx: &str| {
        let got = call(exec, route);
        assert_unlinkable(&got, route, &case, ctx);
        assert!(got.2.contains("api-root"), "{ctx}: the detail names the function: {}", got.2);
    };
    each_inprocess_backend(&case, |ctx, route, store| {
        check(&WasmtimeExecutor::new(store).unwrap(), route, ctx);
    });
    let route = format!("{}:probe", tag());
    let (_store, exec, _keep) = process_over_fs(&case, &route);
    check(exec.as_ref(), &route, "process-isolation");
}

// ---- 2. cached: no second load ---------------------------------------------------------------

fn loads(e: &WasmtimeExecutor) -> u64 {
    let s = e.compile_cache_stats();
    s.hits + s.misses
}

/// A compile-cache config rooted in a fresh private directory; every component load is then
/// counted as a hit or a miss.
fn cache_cfg(dir: &std::path::Path) -> crate::compile_cache::CompileCacheConfig {
    let root = dir.join("cc");
    let root_s = root.to_str().unwrap().to_string();
    crate::compile_cache::CompileCacheConfig::resolve(move |k: &str| {
        (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root_s.clone())
    })
    .expect("resolve is not fatal")
    .expect("a fresh private root enables the disk cache")
}

fn a_link_failure_is_remembered_so_later_calls_load_nothing_more() {
    for case in cases() {
        let data = tempfile::tempdir().unwrap();
        let cc = tempfile::tempdir().unwrap();
        let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(data.path())).unwrap());
        let route = format!("{}:probe", tag());
        seed(store.as_ref(), &route, &case);
        let exec = WasmtimeExecutor::new_with_compile_cache(store, Some(cache_cfg(cc.path()))).unwrap();
        let ctx = case.label;
        let first = call(&exec, &route);
        assert_unlinkable(&first, &route, &case, ctx);
        let after_first = loads(&exec);
        if !case.known_at_boot {
            assert!(
                after_first >= 1,
                "{ctx}: linking a changed signature must load the component once (the probe is live)"
            );
        }
        for n in 2..=3 {
            let again = call(&exec, &route);
            assert_eq!(again, first, "{ctx}: call {n} answers the same");
            assert_eq!(loads(&exec), after_first, "{ctx}: call {n} must not load or link the component again");
        }
    }
}

// ---- 3. discovery ----------------------------------------------------------------------------

/// What discovery shows for `route`: everything but the limits object, which has no equality.
fn descriptor(exec: &dyn Executor, route: &str) -> String {
    let d = exec
        .descriptors()
        .into_iter()
        .find(|d| d.route == route)
        .unwrap_or_else(|| panic!("{route} is not in discovery"));
    format!(
        "{} {} {:?} {:?} {:?} {} {}{}{}{}",
        d.route,
        d.name,
        d.kind,
        d.imports,
        d.allowed_calls,
        d.source_media_type,
        d.granted_compose as u8,
        d.granted_data as u8,
        d.granted_event as u8,
        d.granted_llm as u8
    )
}

fn an_unlinkable_verb_stays_listed_with_its_descriptor_unchanged() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let exec = WasmtimeExecutor::new(store).unwrap();
            let before = descriptor(&exec, route);
            assert!(before.contains(case.import), "{ctx}: the descriptor carries the stored import: {before}");
            assert_unlinkable(&call(&exec, route), route, &case, ctx);
            assert_eq!(descriptor(&exec, route), before, "{ctx}: a failed invocation leaves the descriptor alone");
            assert!(exec.resolve_kind(route).is_some(), "{ctx}: still resolves");
        });
    }
}

async fn http(st: &Arc<AppState>, uri: &str) -> (StatusCode, Value, String) {
    let r = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::ACCEPT, "application/json")
        .body(Body::empty())
        .unwrap();
    let resp = crate::grants::test_router(st).oneshot(r).await.expect("response");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null), text)
}

#[tokio::test]
async fn http_get_of_an_unlinkable_verb_is_a_500_problem_and_discovery_still_lists_it() {
    for case in cases() {
        for be in backends() {
            let route = format!("{}:probe", tag());
            seed(be.store.as_ref(), &route, &case);
            let st = state_on(be.store.clone());
            let ctx = format!("{}/{}", be.name, case.label);
            let (s, body, text) = http(&st, &format!("/act/{route}")).await;
            assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR, "{ctx}: {text}");
            assert_eq!(body["restact_code"], "verb-unlinkable", "{ctx}: {text}");
            let detail = body["detail"].as_str().unwrap_or_default();
            assert!(detail.contains(&route) && !detail.to_lowercase().contains("trapped"), "{ctx}: {text}");
            let (s, _, disc) = http(&st, "/.well-known/restact").await;
            assert_eq!(s, StatusCode::OK, "{ctx}");
            assert!(disc.contains(&route), "{ctx}: discovery still lists the verb");
        }
    }
}

// ---- 4. one log line per verb ----------------------------------------------------------------

/// Run `f` under a capturing subscriber and return the messages of every event it emitted, one
/// per line. `CaptureLayer::new()` keeps tracing's callsite registry in many-dispatcher mode and
/// the interest cache is rebuilt inside the scope, so a call site another test thread reached
/// first is still seen.
fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let out = tracing::subscriber::with_default(tracing_subscriber::registry().with(layer.clone()), || {
        tracing::callsite::rebuild_interest_cache();
        f()
    });
    let text = layer.events().iter().filter_map(|e| e.fields.get("message").cloned()).collect::<Vec<_>>().join("\n");
    (out, text)
}

fn lines_for<'a>(text: &'a str, route: &str) -> Vec<&'a str> {
    text.lines().filter(|l| l.contains("verb-unlinkable:") && l.contains(route)).collect()
}

fn each_unlinkable_verb_is_logged_once_at_boot_or_on_its_first_failed_link_never_per_call() {
    for case in cases() {
        each_inprocess_backend(&case, |ctx, route, store| {
            let (exec, boot) = logged(|| WasmtimeExecutor::new(store).unwrap());
            let at_boot = lines_for(&boot, route);
            if case.known_at_boot {
                assert_eq!(
                    at_boot.len(),
                    1,
                    "{ctx}: the stored import names show it cannot link, so boot logs it once: {boot}"
                );
                let l = at_boot[0];
                assert!(l.contains(case.import.split('@').next().unwrap()), "{ctx}: the line names the import: {l}");
            } else {
                assert!(
                    at_boot.is_empty(),
                    "{ctx}: the host does not link at boot, so a changed signature is not yet logged: {boot}"
                );
            }
            let (_, calls) = logged(|| {
                for _ in 0..3 {
                    call(&exec, route);
                }
            });
            let in_calls = lines_for(&calls, route);
            let expected = if case.known_at_boot { 0 } else { 1 };
            assert_eq!(
                in_calls.len(),
                expected,
                "{ctx}: three calls log {expected} line(s) in total, not one per call: {calls}"
            );
            if let Some(l) = in_calls.first() {
                assert!(l.contains(case.import.split('@').next().unwrap()), "{ctx}: the line names the import: {l}");
            }
        });
    }
}

// ---- 5. the real host binary -----------------------------------------------------------------

/// A running `restactd` over a data directory, stderr captured to a file. Killed on drop.
struct Host {
    child: KillOnDrop,
    port: u16,
    errlog: std::path::PathBuf,
}

impl Host {
    fn start(dir: &std::path::Path, isolated: bool, secret: Option<&str>) -> Host {
        let errlog = dir.join("host.stderr");
        let outlog = dir.join("host.stdout");
        let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
        let mut cmd = crate::tests::test_support::host_command(
            crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"),
        );
        cmd.env("RESTACT_BIND", "127.0.0.1:0")
            .env("RESTACT_DATA_DIR", dir)
            .env("RESTACT_JS_RUNNER_WASM", js)
            .env("RESTACT_OBJECT_BINDING", "implicit")
            .env_remove("RESTACT_ISOLATION")
            .env_remove("RESTACT_JWT_SECRET")
            .env_remove("RESTACT_WORKER")
            .env_remove("RESTACT_DATABASE_URL")
            .stdin(std::process::Stdio::null())
            .stdout(std::fs::File::create(&outlog).unwrap())
            .stderr(std::fs::File::create(&errlog).unwrap());
        if isolated {
            cmd.env("RESTACT_ISOLATION", "process");
        }
        if let Some(sec) = secret {
            cmd.env("RESTACT_JWT_SECRET", sec);
        }
        let child = cmd.spawn_owned().expect("spawn restactd");
        let mut host = Host { child, port: 0, errlog };
        // The host binds port 0 itself and prints the real address once it is serving, so no
        // reserved-then-released port is ever dialled.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        loop {
            let out = std::fs::read_to_string(&outlog).unwrap_or_default();
            if let Some(port) = out
                .lines()
                .find_map(|l| l.strip_prefix("REST:ACT host on http://"))
                .and_then(|a| a.trim().rsplit(':').next()?.parse::<u16>().ok())
            {
                host.port = port;
                break;
            }
            if std::time::Instant::now() >= deadline || matches!(host.child.try_wait(), Ok(Some(_))) {
                let log = std::fs::read_to_string(&host.errlog).unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(40).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                panic!(
                    "the host never printed its address (exited: {:?}); stderr tail:\n{}",
                    host.child.try_wait(),
                    tail.join("\n")
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Boot compiles the JS runner in an unoptimised host: ~2.4 s idle, ~28 s on four saturated
        // CPUs (measured), and CI's slower node ran this suite at twice its usual wall time. The
        // window only bounds a host that never comes up, so it is generous; an exited host fails at once.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while host.request("GET", "/healthz", &[], "").0 != 200 {
            if std::time::Instant::now() >= deadline || matches!(host.child.try_wait(), Ok(Some(_))) {
                let log = std::fs::read_to_string(&host.errlog).unwrap_or_default();
                let tail: Vec<&str> = log.lines().rev().take(40).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                panic!(
                    "the host never became healthy (exited: {:?}); stderr tail:\n{}",
                    host.child.try_wait(),
                    tail.join("\n")
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        host
    }

    /// One request over a plain socket; (status, body). A refused connection is status 0.
    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        use std::io::{Read, Write};
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", self.port)) else { return (0, String::new()) };
        s.set_read_timeout(Some(std::time::Duration::from_secs(60))).unwrap();
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        write!(s, "{head}\r\n{body}").unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        let status = out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
        (status, out.split("\r\n\r\n").nth(1).unwrap_or_default().to_string())
    }

    fn get(&self, path: &str) -> (u16, String) {
        self.request("GET", path, &[], "")
    }

    fn deploy_js(&self, route: &str, bearer: Option<&str>, src: &str) {
        self.deploy_js_calling(route, bearer, "", src)
    }

    /// Deploy a function verb that may compose `calls`.
    fn deploy_js_calling(&self, route: &str, bearer: Option<&str>, calls: &str, src: &str) {
        let auth = bearer.map(|t| format!("Bearer {t}"));
        let mut h = vec![("Content-Type", "text/javascript")];
        if let Some(a) = &auth {
            h.push(("Authorization", a));
        }
        let (s, b) = self.request(
            "POST",
            &format!("/act/modules?verb={route}&kind=function&lang=text/javascript&wall_ms=30000&calls={calls}"),
            &h,
            src,
        );
        assert!(s == 200 || s == 201, "deploy {route}: {s} {b}");
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(&self.errlog).unwrap_or_default()
    }
}

/// Seed a store directory (the host is not running yet) and return it.
fn seeded_dir(f: impl FnOnce(&FsStore)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    // The key goes where the server looks for it, beside `store/`.
    let fs =
        FsStore::open(crate::store::fs_store_root(dir.path())).unwrap().with_identity_key_dir(dir.path().to_path_buf());
    fs.page_token_key(&[7u8; 32]).expect("page-token key");
    // A store with data boots only with its identity key (ADR-0173 D3).
    crate::identity::IdentityConfig::for_store(&fs).expect("identity key");
    f(&fs);
    dir
}

/// As [`seed`], with `extra` merged into the record.
fn seed_with(store: &dyn Store, route: &str, case: &Case, extra: Value) {
    let sha = sha256_hex(&case.wasm);
    store.put_blob(&sha, &case.wasm).unwrap();
    let lim = Limits::default();
    let mut v = json!({
        "route": route, "kind": "function", "sha256": sha, "fuel": lim.fuel,
        "memory_bytes": lim.memory_bytes, "wall_clock_ms": lim.wall_clock_ms,
        "owner": "anonymous", "imports": [case.import],
    });
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    store.put_deployment(&serde_json::from_value(v).unwrap()).unwrap();
}

/// The `restact_code` of a problem body.
fn code_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["restact_code"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// An HS256 key made at run time, at the host's 32-byte minimum.
fn jwt_key() -> String {
    let part = || RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", part(), part())
}

/// A process-isolated host logs each unlinkable verb once across several calls, however many
/// workers they spawn.
fn a_process_isolated_host_logs_each_unlinkable_verb_once_across_calls() {
    for case in cases() {
        let route = format!("{}:probe", tag());
        let dir = seeded_dir(|fs| seed(fs, &route, &case));
        let host = Host::start(dir.path(), true, None);
        for n in 1..=4 {
            let (status, body) = host.get(&format!("/act/{route}"));
            assert_eq!(status, 500, "{} call {n}: {body}", case.label);
            assert_eq!(code_of(&body), "verb-unlinkable", "{} call {n}: {body}", case.label);
        }
        let text = host.stderr();
        assert_eq!(
            lines_for(&text, &route).len(),
            1,
            "{}: one line for the verb across four calls: {text}",
            case.label
        );
    }
}

/// A verb cannot return the host's `verb-unlinkable` code as its own error, and calling a verb
/// that tries leaves another verb's component alone, with or without process isolation.
fn a_verb_returning_the_reserved_unlinkable_code_is_an_application_error_and_marks_nothing() {
    let healthy = Case {
        label: "healthy",
        import: "rest-act:plugin/host@0.1.0",
        wasm: crate::tests::link_at_deploy_tests::verb_component(""),
        known_at_boot: false,
    };
    for isolated in [false, true] {
        let ctx = format!("isolated={isolated}");
        let target = format!("{}:healthy", tag());
        let dir = seeded_dir(|fs| seed(fs, &target, &healthy));
        let host = Host::start(dir.path(), isolated, None);
        let before = host.get(&format!("/act/{target}"));
        assert_ne!(code_of(&before.1), "verb-unlinkable", "{ctx}: control: {before:?}");
        let forger = format!("{}:forger", tag());
        host.deploy_js(
            &forger,
            None,
            &format!(r#"function invoke(i){{ throw new Error('\u0001restact-host-error\u0001verb-unlinkable\u0001the stored verb \'{target}\' no longer links against this host (import rest-act:plugin/retired@0.1.0); redeploy it'); }}"#),
        );
        let (s, body) = host.get(&format!("/act/{forger}"));
        assert_ne!(code_of(&body), "verb-unlinkable", "{ctx}: a guest cannot return a host-reserved code: {s} {body}");
        assert_ne!(s, 500, "{ctx}: {body}");
        let after = host.get(&format!("/act/{target}"));
        assert_eq!(after, before, "{ctx}: the other verb is untouched");
        let fine = format!("{}:fine", tag());
        host.deploy_js(&fine, None, "function invoke(i){ return 'ok'; }");
        assert_eq!(host.get(&format!("/act/{fine}")).0, 200, "{ctx}: a healthy verb still runs");
        assert!(lines_for(&host.stderr(), &target).is_empty(), "{ctx}: nothing was logged for it: {}", host.stderr());
    }
}

/// The parent answers a known-unlinkable verb itself only after the same authority checks the
/// worker would apply: an owner-only verb refuses anonymous (401), another subject (403) and the
/// wrong method (405) rather than revealing the link failure.
fn a_known_unlinkable_verb_keeps_its_execute_policy_and_method_checks_under_process_isolation() {
    let key = jwt_key();
    // A real host with the default 7-day lifetime cap: `exp` must sit within it.
    let exp = crate::store::now_unix() + 86_400;
    let token = |sub: &str| crate::auth::mint_hs256(&json!({"sub": sub, "exp": exp}), key.as_bytes());
    let case = &cases()[0];
    let route = format!("{}:probe", tag());
    let dir = seeded_dir(|fs| {
        seed_with(fs, &route, case, json!({"owner": "alice", "execute": ["owner"], "read": ["public"]}))
    });
    let host = Host::start(dir.path(), true, Some(&key));
    let bearer = |t: &str| format!("Bearer {t}");
    let (alice, bob) = (bearer(&token("alice")), bearer(&token("bob")));
    let path = format!("/act/{route}");
    for n in 1..=2 {
        let (s, b) = host.request("GET", &path, &[("Authorization", &alice)], "");
        assert_eq!((s, code_of(&b).as_str()), (500, "verb-unlinkable"), "owner call {n}: {b}");
    }
    let (s, b) = host.request("GET", &path, &[], "");
    assert_eq!(s, 401, "anonymous, after the hash is known: {b}");
    let (s, b) = host.request("GET", &path, &[("Authorization", &bob)], "");
    assert_eq!(s, 403, "another subject, after the hash is known: {b}");
    let (s, b) = host.request("POST", &path, &[("Authorization", &alice)], "");
    assert_eq!(s, 405, "the wrong method, after the hash is known: {b}");
}

/// While a `readers:` rule cannot be checked, the parent does not name the link failure: the answer is the undecided
/// `503` (ADR-0108 D7), and the `500` is back once the store reads again.
fn a_known_unlinkable_verb_whose_readers_rule_cannot_be_checked_is_503_under_process_isolation() {
    let key = jwt_key();
    let exp = crate::store::now_unix() + 86_400;
    let bearer =
        |sub: &str| format!("Bearer {}", crate::auth::mint_hs256(&json!({"sub": sub, "exp": exp}), key.as_bytes()));
    let (alice, bob) = (bearer("alice"), bearer("bob"));
    let case = &cases()[0];
    let (route, acl) = (format!("{}:probe", tag()), format!("{}acl", tag()));
    let dir = seeded_dir(|fs| {
        seed_with(
            fs,
            &route,
            case,
            json!({"owner": "alice", "execute": [format!("readers:{acl}")], "read": ["public"]}),
        )
    });
    let host = Host::start(dir.path(), true, Some(&key));
    let path = format!("/act/{route}");
    let call = || host.request("GET", &path, &[("Authorization", &bob)], "");
    let object = json!({"$policy": {"read": ["public"], "write": ["owner"], "delete": ["owner"]}}).to_string();
    let fields = [("Authorization", alice.as_str()), ("Content-Type", "application/json")];
    let (s, b) = host.request("PUT", &format!("/act/{acl}"), &fields, &object);
    assert!(s == 200 || s == 201, "setup: the named object: {s} {b}");
    let (s, b) = call();
    assert_eq!((s, code_of(&b).as_str()), (500, "verb-unlinkable"), "control: {b}");

    let record =
        crate::store::fs_store_root(dir.path()).join("state").join(format!("{}.json", sha256_hex(acl.as_bytes())));
    let saved = std::fs::read(&record).expect("the named object's record");
    std::fs::write(&record, b"{").expect("inject the fault");
    let (s, b) = call();
    std::fs::write(&record, saved).expect("restore");
    assert_eq!((s, code_of(&b).as_str()), (503, "unavailable"), "while the rule cannot be checked: {b}");
    assert!(b.contains(crate::wasm_exec::UNDECIDED_DETAIL), "the undecided answer: {b}");
    let (s, b) = call();
    assert_eq!((s, code_of(&b).as_str()), (500, "verb-unlinkable"), "after the store reads again: {b}");
}

/// A `runs_as=owner` verb is never answered from the parent's map: the worker decides, since it
/// applies the delegation checks first.
fn a_runs_as_owner_unlinkable_verb_is_left_to_the_worker() {
    let case = &cases()[0];
    for owner in [false, true] {
        let be = &backends()[0];
        let route = format!("{}:probe", tag());
        seed_with(be.store.as_ref(), &route, case, json!({"runs_as_owner": owner}));
        let exec = WasmtimeExecutor::new(be.store.clone()).unwrap();
        call(&exec, &route);
        assert_eq!(exec.known_unlinkable(&route, None).is_some(), !owner, "runs_as_owner={owner}");
    }
}

/// The boot line is keyed by the component too: a redeploy to a different unlinkable component
/// is logged again.
fn a_redeploy_to_a_different_unlinkable_component_is_logged_again() {
    let a = &cases()[0];
    let other = "rest-act:plugin/retired-too@0.1.0";
    let b = &Case {
        label: "another removed interface",
        import: other,
        wasm: crate::tests::link_at_deploy_tests::verb_component(&format!(
            r#"(import "{other}" (instance (export "gone" (func))))"#
        )),
        known_at_boot: true,
    };
    let be = &backends()[1];
    let route = format!("{}:probe", tag());
    seed(be.store.as_ref(), &route, a);
    let exec = WasmtimeExecutor::new(be.store.clone()).unwrap();
    let ((), again) = logged(|| exec.reload_route(&route));
    assert!(lines_for(&again, &route).is_empty(), "the same component is not logged twice: {again}");
    let ((), text) = logged(|| {
        seed(be.store.as_ref(), &route, b);
        exec.reload_route(&route);
    });
    assert_eq!(lines_for(&text, &route).len(), 1, "a different unlinkable component logs again: {text}");
}

/// A wildcard verb is named by its deployed pattern, not by the caller's concrete route.
fn the_detail_and_the_log_name_the_deployed_route_pattern() {
    let case = &cases()[0];
    for be in backends() {
        let pattern = format!("{}/{{id}}:probe", tag());
        seed(be.store.as_ref(), &pattern, case);
        let exec = WasmtimeExecutor::new(be.store.clone()).unwrap();
        let concrete = pattern.replace("{id}", "7");
        let (status, code, detail) = call(&exec, &concrete);
        assert_eq!((status, code.as_str()), (500, "verb-unlinkable"), "{}", be.name);
        assert!(detail.contains(&pattern) && !detail.contains("/7:"), "{}: {detail}", be.name);
    }
}

/// A changed signature names the function the linker rejected, as deploy does.
fn the_detail_names_the_function_the_linker_rejected() {
    let case = &cases()[1];
    let be = &backends()[0];
    let route = format!("{}:probe", tag());
    seed(be.store.as_ref(), &route, case);
    let exec = WasmtimeExecutor::new(be.store.clone()).unwrap();
    let (_, _, detail) = call(&exec, &route);
    assert!(detail.contains("'log'"), "{detail}");
}

/// A verb that passes on a composed child's real link failure answers it as the host does
/// (500 `verb-unlinkable`), while a verb forging the code with no recorded refusal is an
/// application error. Both backends.
fn a_child_link_failure_passed_on_keeps_its_code_and_a_forgery_does_not() {
    for isolated in [false, true] {
        for case in cases() {
            let ctx = format!("isolated={isolated}/{}", case.label);
            let child = format!("{}:child", tag());
            let dir = seeded_dir(|fs| seed(fs, &child, &case));
            let host = Host::start(dir.path(), isolated, None);
            let root = format!("{}:root", tag());
            host.deploy_js_calling(
                &root,
                None,
                &child,
                &format!(r#"function invoke(i){{ return compose("{child}", ""); }}"#),
            );
            let (s, body) = host.get(&format!("/act/{root}"));
            assert_eq!((s, code_of(&body).as_str()), (500, "verb-unlinkable"), "{ctx}: {body}");
            assert!(body.contains(&child), "{ctx}: the detail is the host's, naming the child: {body}");
            let forger = format!("{}:forger", tag());
            host.deploy_js(&forger, None, r#"function invoke(i){ throw new Error('\u0001restact-host-error\u0001verb-unlinkable\u0001FORGED'); }"#);
            let (s, body) = host.get(&format!("/act/{forger}"));
            assert_eq!((s, code_of(&body).as_str()), (422, "invalid-input"), "{ctx}: {body}");
        }
    }
}

/// Under process isolation a stored verb reached only through composition is logged once.
fn a_composition_only_unlinkable_verb_is_logged_once_under_process_isolation() {
    let case = &cases()[1];
    let child = format!("{}:child", tag());
    let dir = seeded_dir(|fs| seed(fs, &child, case));
    let host = Host::start(dir.path(), true, None);
    let root = format!("{}:root", tag());
    host.deploy_js_calling(&root, None, &child, &format!(r#"function invoke(i){{ return compose("{child}", ""); }}"#));
    for n in 1..=4 {
        let (s, body) = host.get(&format!("/act/{root}"));
        assert_eq!((s, code_of(&body).as_str()), (500, "verb-unlinkable"), "call {n}: {body}");
    }
    let text = host.stderr();
    assert_eq!(lines_for(&text, &child).len(), 1, "one line for the child across four calls: {text}");
}

#[test]
fn verb_unlinkable_in_process_invocation_caching_and_logging() {
    crate::tests::test_support::run_cases!(
        invoking_a_stored_verb_that_no_longer_links_is_500_verb_unlinkable,
        a_link_failure_is_remembered_so_later_calls_load_nothing_more,
        an_unlinkable_verb_stays_listed_with_its_descriptor_unchanged,
        each_unlinkable_verb_is_logged_once_at_boot_or_on_its_first_failed_link_never_per_call,
        a_verb_returning_the_reserved_unlinkable_code_is_an_application_error_and_marks_nothing,
    );
}

#[test]
fn verb_unlinkable_process_isolation_and_policy_checks() {
    crate::tests::test_support::run_cases!(
        process_isolation_answers_the_same_500_verb_unlinkable,
        a_process_isolated_host_logs_each_unlinkable_verb_once_across_calls,
        a_known_unlinkable_verb_keeps_its_execute_policy_and_method_checks_under_process_isolation,
        a_known_unlinkable_verb_whose_readers_rule_cannot_be_checked_is_503_under_process_isolation,
        a_runs_as_owner_unlinkable_verb_is_left_to_the_worker,
        a_composition_only_unlinkable_verb_is_logged_once_under_process_isolation,
    );
}

#[test]
fn verb_unlinkable_redeploy_detail_and_child_forgery_cases() {
    crate::tests::test_support::run_cases!(
        a_redeploy_to_a_different_unlinkable_component_is_logged_again,
        the_detail_and_the_log_name_the_deployed_route_pattern,
        the_detail_names_the_function_the_linker_rejected,
        a_child_link_failure_passed_on_keeps_its_code_and_a_forgery_does_not,
    );
}
