//! What a keyed action's claim does when its worker is lost, and when it merely stops. The host
//! accepts the claim for a worker that left no decodable reply (the run may have committed, so a
//! resend answers 409 and never runs again) and releases it for any error the worker did report,
//! a wall-limit stop near the worker's own deadline included. A fake worker executable stands in
//! for the loss, so nothing here needs a seam in the real worker.
use crate::app_state::AppState;
use crate::process_exec::ProcessExecutor;
use crate::store::Store;
use crate::wasm_exec::WasmtimeExecutor;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

const SECRET: &[u8] = b"idem-lost-secret";
const CLOCK: &str = "examples/clock-probe-sdk/target/wasm32-wasip2/release/clock_probe_sdk.wasm";
const OPS: &str = "examples/obj-probe-sdk/target/wasm32-wasip2/release/obj_probe_sdk.wasm";
/// The parent's kill deadline for a worker; its wasm deadline is 5% (at least 100 ms) earlier.
const KILL_MS: u64 = 3_000;

fn guest(rel: &str) -> Option<Vec<u8>> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(rel);
    match std::fs::read(p) {
        Ok(v) => Some(v),
        Err(_) if std::env::var("RESTACT_REQUIRE_SDK").as_deref() == Ok("1") => {
            panic!("RESTACT_REQUIRE_SDK=1 but {rel} is not built")
        }
        Err(_) => {
            crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, rel);
            None
        }
    }
}

fn mint(sub: &str) -> String {
    crate::auth::mint_hs256(&serde_json::json!({"sub": sub, "exp": 9_999_999_999u64}), SECRET)
}

struct Host {
    st: Arc<AppState>,
    _dir: tempfile::TempDir,
    dir: PathBuf,
}

impl Host {
    /// Process isolation over a data directory; `exe` is the worker executable the parent spawns.
    fn isolated(kill_ms: u64, exe: impl FnOnce(&Path) -> PathBuf) -> Host {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn crate::store::Store> =
            Arc::new(crate::store::FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
        let inner = WasmtimeExecutor::new(store.clone()).expect("executor");
        let mut pe =
            ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).expect("process executor");
        pe.set_confinement(None);
        crate::store::FsStore::open(crate::store::fs_store_root(dir.path()))
            .expect("worker store")
            .page_token_key(&[7u8; 32])
            .expect("page-token key");
        pe.with_test_compile_child();
        pe.set_exe(exe(dir.path()));
        pe.set_worker_timeout_ms(kill_ms);
        Host { st: state(Arc::new(pe), store), dir: dir.path().to_path_buf(), _dir: dir }
    }

    fn in_process() -> Host {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn crate::store::Store> = Arc::new(crate::store::MemStore::new());
        let exec = WasmtimeExecutor::new(store.clone()).expect("executor");
        Host { st: state(Arc::new(exec), store), dir: dir.path().to_path_buf(), _dir: dir }
    }

    fn count_file(&self) -> PathBuf {
        self.dir.join("spawns.log")
    }

    /// How many times the parent spawned a worker.
    fn spawns(&self) -> usize {
        std::fs::read_to_string(self.count_file()).map(|s| s.lines().count()).unwrap_or(0)
    }
}

/// An executable shell script in `dir`; `{count}` is replaced by the spawn log's path.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    let text = format!("#!/bin/sh\n{}\n", body.replace("{count}", dir.join("spawns.log").to_str().unwrap()));
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn state(exec: Arc<dyn crate::executors::Executor>, store: Arc<dyn crate::store::Store>) -> Arc<AppState> {
    let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.store = store;
    st.http_verbs = Some(crate::http_verb::HttpVerbsConfig::for_test(&[], &[], false));
    let st = Arc::new(st);
    crate::discovery::refresh_advertised_features(&st);
    st
}

async fn call(st: &Arc<AppState>, method: &str, uri: &str, key: Option<&str>, body: &str) -> (StatusCode, String) {
    let (status, _, text) = call_with(st, method, uri, key, &[], body).await;
    (status, text)
}

/// `call` with extra request headers; the response headers are returned too.
async fn call_with(
    st: &Arc<AppState>,
    method: &str,
    uri: &str,
    key: Option<&str>,
    extra: &[(&str, &str)],
    body: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut b =
        Request::builder().method(method).uri(uri).header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")));
    if let Some(k) = key {
        b = b.header("idempotency-key", k);
    }
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    let resp = crate::build_router(st.clone(), Vec::new())
        .oneshot(b.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let (parts, body) = resp.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, String::from_utf8_lossy(&bytes).to_string())
}

async fn deploy(st: &Arc<AppState>, verb: &str, wall_ms: u64, wasm: &[u8]) {
    let uri = format!("/act/modules?verb={verb}&kind=action&exec=public&wall_ms={wall_ms}");
    let b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .header(header::CONTENT_TYPE, "application/wasm")
        .header(header::CONTENT_LENGTH, wasm.len());
    let resp =
        crate::build_router(st.clone(), Vec::new()).oneshot(b.body(Body::from(wasm.to_vec())).unwrap()).await.unwrap();
    let s = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(s, StatusCode::CREATED, "deploy {verb}: {}", String::from_utf8_lossy(&body));
}

fn real_worker() -> PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary")
}

/// A worker that never answers: the parent kills it at its deadline and has no reply to decode.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_lost_with_no_reply_leaves_the_key_accepted_and_a_resend_never_runs() {
    let Some(wasm) = guest(CLOCK) else { return };
    let h = Host::isolated(1_500, |d| script(d, "lost.sh", "echo x >> '{count}'\nexec sleep 120"));
    deploy(&h.st, "lw/{id}:run", 30_000, &wasm).await;

    let (first, body) = call(&h.st, "POST", "/act/lw/1:run", Some("k-lost"), "sleep:10").await;
    assert!(first.is_client_error() || first.is_server_error(), "the lost run answers an error: {first} {body}");
    assert_eq!(h.spawns(), 1, "the first call spawned one worker");

    let (again, body) = call(&h.st, "POST", "/act/lw/1:run", Some("k-lost"), "sleep:10").await;
    assert_eq!(again, StatusCode::CONFLICT, "a worker lost with no reply may have run: the resend is refused: {body}");
    assert!(body.contains("conflict") && body.contains("lost"), "the refusal names a lost first request: {body}");
    assert_eq!(h.spawns(), 1, "the resend ran nothing: no second worker was spawned");

    // Control: the refusal is the key's, not the route's. A fresh key spawns a worker.
    let (_, _) = call(&h.st, "POST", "/act/lw/1:run", Some("k-other"), "sleep:10").await;
    assert_eq!(h.spawns(), 2, "control: a new key starts a new run");
}

/// A worker that commits and returns no reply: the write is durable, the key is accepted, and no resend runs
/// the verb a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_commits_and_returns_no_reply_leaves_the_key_accepted_and_a_resend_never_reruns() {
    let (Some(wasm), real) = (guest(OPS), real_worker()) else { return };
    // The real worker runs and commits; its reply is discarded, so the parent never sees one.
    // The proxy still answers the worker's component queries; only the final reply never reaches the parent.
    // An upper bound only: the worker exits by itself once its reply is dropped, so the deadline never needs to fire.
    let h = Host::isolated(10_000, |d| {
        let (proxy, out) = crate::tests::worker_no_cache_key_tests::patching_worker(d, &real);
        std::fs::write(out.join("mode"), "dropreply").unwrap();
        script(d, "commit-then-lost.sh", &format!("echo x >> '{{count}}'\nexec '{}' \"$@\"", proxy.display()))
    });
    deploy(&h.st, "cw/{id}:probe", 30_000, &wasm).await;

    let (first, body) = call(&h.st, "POST", "/act/cw/1:probe", Some("k-commit"), "set greeting hello").await;
    assert!(!first.is_success(), "the parent never saw the reply: {first} {body}");
    let (_, noun) = call(&h.st, "GET", "/act/cw/1", None, "").await;
    assert!(noun.contains("hello"), "the worker's write committed before it was lost: {noun}");
    assert_eq!(h.spawns(), 1);

    let (again, body) = call(&h.st, "POST", "/act/cw/1:probe", Some("k-commit"), "set greeting changed").await;
    assert_eq!(again, StatusCode::CONFLICT, "the committed run's key is accepted, not released: {body}");
    assert_eq!(h.spawns(), 1, "the resend spawned no worker, so the verb did not run again");
    let (_, noun) = call(&h.st, "GET", "/act/cw/1", None, "").await;
    assert!(noun.contains("hello") && !noun.contains("changed"), "nothing was written a second time: {noun}");
}

/// A verb's own wall-limit stop is an error the worker reports, so the key is released on every
/// backend, also when that stop lands near the worker's own deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wall_limit_stop_releases_the_key_on_both_backends() {
    let Some(wasm) = guest(CLOCK) else { return };
    // (host, wall_ms): in-process stops at its own limit; isolation both at a limit just under the
    // worker's deadline and with a limit past it, where the worker's deadline is the stop.
    let cases = [
        ("in-process", Host::in_process(), 300u64),
        ("isolation near the deadline", Host::isolated(KILL_MS, |_| real_worker()), KILL_MS - 300),
        ("isolation past the deadline", Host::isolated(KILL_MS, |_| real_worker()), 30_000),
    ];
    for (name, h, wall_ms) in cases {
        let verb = "wl/{id}:run";
        deploy(&h.st, verb, wall_ms, &wasm).await;
        let (first, body) = call(&h.st, "POST", "/act/wl/1:run", Some("k-wall"), "sleep:20000").await;
        assert!(
            !first.is_success() && first != StatusCode::CONFLICT,
            "[{name}] the first run stops on its limit: {first} {body}"
        );
        let (second, body) = call(&h.st, "POST", "/act/wl/1:run", Some("k-wall"), "sleep:10").await;
        assert_eq!(
            (second, body.as_str()),
            (StatusCode::OK, "slept:10"),
            "[{name}] an error the worker reported releases the key, so the retry runs: {body}"
        );
    }
}

/// A worker that finds the verb's code gone reports the typed store fault, the parent answers `503`, and the
/// key is released: with the code back, the same key runs (a leaked claim would answer 409).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_finds_the_code_gone_releases_the_key() {
    let Some(wasm) = guest(CLOCK) else { return };
    let h = Host::isolated(30_000, |_| real_worker());
    deploy(&h.st, "gone/{id}:run", 30_000, &wasm).await;
    let blob =
        crate::store::fs_store_root(&h.dir).join("blobs").join(format!("{}.wasm", crate::store::sha256_hex(&wasm)));
    assert!(blob.is_file(), "control: the blob is where the test removes it");
    std::fs::remove_file(&blob).unwrap();

    let (first, body) = call(&h.st, "POST", "/act/gone/1:run", Some("k-gone"), "sleep:10").await;
    assert_eq!(first, StatusCode::SERVICE_UNAVAILABLE, "the worker's check at invoke answers 503: {body}");

    std::fs::write(&blob, &wasm).unwrap();
    let (again, body) = call(&h.st, "POST", "/act/gone/1:run", Some("k-gone"), "sleep:10").await;
    assert_eq!(
        (again, body.as_str()),
        (StatusCode::OK, "slept:10"),
        "the refusal released the key, so the retry runs: {body}"
    );
}

/// A worker that cannot start its executor ran nothing: the call answers `503` with `Retry-After` and the key is
/// released, so it runs, once, when the store is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_worker_that_cannot_start_releases_the_key() {
    let (Some(wasm), real) = (guest(CLOCK), real_worker()) else { return };
    let h = Host::isolated(30_000, |d| {
        script(d, "counted.sh", &format!("echo x >> '{{count}}'\nexec '{}' \"$@\"", real.display()))
    });
    deploy(&h.st, "ws/{id}:run", 30_000, &wasm).await;
    let key = crate::store::fs_store_root(&h.dir).join("page-token.key");
    let aside = key.with_extension("aside");
    std::fs::rename(&key, &aside).expect("the key is where the test removes it");

    for attempt in 1..=2 {
        let (status, headers, body) = call_with(&h.st, "POST", "/act/ws/1:run", Some("k-start"), &[], "sleep:10").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "attempt {attempt}: {body}");
        assert_eq!(headers.get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), Some("1"), "attempt {attempt}");
        assert_eq!(h.spawns(), attempt, "each attempt reached a worker: the claim was released");
    }

    std::fs::rename(&aside, &key).unwrap();
    let ran = call(&h.st, "POST", "/act/ws/1:run", Some("k-start"), "sleep:10").await;
    assert_eq!(ran, (StatusCode::OK, "slept:10".to_string()), "the same key runs once the store is back");
    let replay = call(&h.st, "POST", "/act/ws/1:run", Some("k-start"), "sleep:10").await;
    assert_eq!(replay, ran, "a further resend is the stored answer");
    assert_eq!(h.spawns(), 3, "and runs nothing: exactly one execution");
}

// ---- the write scope on the replay of a lost run (ADR-0187) ---------------------------------------------

const SCOPE: &str = "restact-write-scope";

fn echoed(h: &axum::http::HeaderMap) -> Option<String> {
    let all: Vec<&str> = h.get_all(SCOPE).iter().filter_map(|v| v.to_str().ok()).collect();
    (!all.is_empty()).then(|| all.join(", "))
}

/// A keyed, scoped action whose worker is lost: the key is accepted, and the 409 on the resend names the scope the lost
/// run was started under, whatever scope the resend sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scoped_run_whose_worker_is_lost_answers_the_resend_with_its_original_scope() {
    let Some(wasm) = guest(CLOCK) else { return };
    let h = Host::isolated(1_500, |d| script(d, "lost.sh", "echo x >> '{count}'\nexec sleep 120"));
    deploy(&h.st, "ls/{id}:run", 30_000, &wasm).await;
    let scoped = [("restact-write-scope", "\"ls/1\"")];

    let (first, _, body) = call_with(&h.st, "POST", "/act/ls/1:run", Some("k-ls"), &scoped, "sleep:10").await;
    assert!(!first.is_success(), "the lost run answers an error: {first} {body}");
    assert_eq!(h.spawns(), 1);

    for (what, extra) in [
        ("a different scope", vec![("restact-write-scope", "\"other/x\"")]),
        ("no scope", vec![]),
        ("none", vec![("restact-write-scope", "none")]),
    ] {
        let (again, headers, body) = call_with(&h.st, "POST", "/act/ls/1:run", Some("k-ls"), &extra, "sleep:10").await;
        assert_eq!(again, StatusCode::CONFLICT, "the resend with {what}: {body}");
        assert_eq!(
            echoed(&headers).as_deref(),
            Some("\"ls/1\""),
            "the 409 for the resend with {what} carries the lost run's scope"
        );
    }
    assert_eq!(h.spawns(), 1, "no resend ran anything");

    // Control: a lost run that was not scoped has a 409 with no scope field, whatever the resend sends.
    call(&h.st, "POST", "/act/ls/1:run", Some("k-plain"), "sleep:10").await;
    let (again, headers, body) = call_with(
        &h.st,
        "POST",
        "/act/ls/1:run",
        Some("k-plain"),
        &[("restact-write-scope", "\"other/x\"")],
        "sleep:10",
    )
    .await;
    assert_eq!(again, StatusCode::CONFLICT, "{body}");
    assert_eq!(echoed(&headers), None, "an unscoped lost run's 409 carries no scope");
}

/// The same for an HTTP-verb action (its own commit site): a worker lost with no reply, resend 409 with the original scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scoped_http_verb_run_whose_worker_is_lost_answers_the_resend_with_its_original_scope() {
    let Some(wasm) = guest(CLOCK) else { return };
    let h = Host::isolated(1_500, |d| script(d, "lost.sh", "echo x >> '{count}'\nexec sleep 120"));
    let uri = "/act/modules?verb=lh/{id}:run&kind=action&exec=public&http=true&wall_ms=30000";
    let b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", mint("alice")))
        .header(header::CONTENT_TYPE, "application/wasm")
        .header(header::CONTENT_LENGTH, wasm.len());
    let resp =
        crate::build_router(h.st.clone(), Vec::new()).oneshot(b.body(Body::from(wasm.clone())).unwrap()).await.unwrap();
    let s = resp.status();
    let text = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(s, StatusCode::CREATED, "deploy as an HTTP verb: {}", String::from_utf8_lossy(&text));

    let scoped = [("restact-write-scope", "\"lh/1\"")];
    let (first, _, body) = call_with(&h.st, "POST", "/act/lh/1:run", Some("k-lh"), &scoped, "sleep:10").await;
    assert!(!first.is_success(), "the lost run answers an error: {first} {body}");
    assert_eq!(h.spawns(), 1, "the HTTP verb ran in a worker");
    let (again, headers, body) =
        call_with(&h.st, "POST", "/act/lh/1:run", Some("k-lh"), &[("restact-write-scope", "\"other/x\"")], "sleep:10")
            .await;
    assert_eq!(again, StatusCode::CONFLICT, "{body}");
    assert_eq!(echoed(&headers).as_deref(), Some("\"lh/1\""), "the HTTP-verb 409 carries the lost run's scope");
    assert_eq!(h.spawns(), 1, "the resend ran nothing");
}
