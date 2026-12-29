//! A guest verb's own error returned after its wall-clock limit is a `timeout`, as a late success is
//! (ADR-0052), on both backends. The fixture is WAT: a compiled Rust guest meets an epoch check after
//! the wait and traps first, so it cannot hand back a late error. The wait is a `monotonic-clock`
//! subscription the host cuts to the frame's wall, so the verb passes the wall without a race.
//! Script verbs are in `wasm_exec::late_guest_script_tests`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::executors::Executor;
use crate::http_verb::frame_tests::entry;
use crate::http_verb::{HttpDecl, Redirects};
use crate::process_exec::ProcessExecutor;
use crate::store::{FsStore, MemStore, Store as _};
use crate::telemetry::facade;
use crate::tests::grants_tests::{token, Resp, SECRET};
use crate::tests::sec_principal_tests::stock;
use crate::tests::tree_deadline_tests::chain_component;
use crate::tests::wasi_wall_tests::wait_opts;
use crate::wasm_exec::{DeployOptions, Limits, WasmtimeExecutor};

/// The same component as bytes, for the black-box cell in `scripts/spike-smoke.sh`.
const SMOKE_WASM: &str = "../scripts/fixtures/late_error.wasm";

#[derive(Clone, Copy, Default)]
struct Fix {
    /// Wait past the wall on every call, not only on a call with a body.
    always: bool,
    /// Return Ok, not the verb's own `invalid-input` error.
    succeed: bool,
    /// First make a `set-status(401)`, which the host refuses, and drop the answer.
    refused_setter: bool,
    /// First buffer `object.set("title", "v")` on the bound object.
    write: bool,
    /// Return this code as the verb's error, not `invalid-input`.
    code: Option<&'static str>,
}

fn component(f: Fix) -> Vec<u8> {
    wat::parse_str(component_wat(f)).expect("fixture is valid WAT")
}

fn component_wat(f: Fix) -> String {
    let (mut imports, mut lowers, mut core_imports, mut core_with, mut first) =
        (String::new(), String::new(), String::new(), String::new(), String::new());
    let lower = |core: &str, inst: &str, func: &str| {
        format!(
            r#"(core func ${core} (canon lower (func ${inst} "{func}") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc"))))"#
        )
    };
    if f.refused_setter {
        imports += r#"(import "rest-act:plugin/response@0.1.0" (instance $resp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "set-status" (func (param "status" u16) (result (result (error $e2)))))))"#;
        lowers += &lower("status", "resp", "set-status");
        core_imports += r#"(import "h" "set-status" (func $status (param i32 i32)))"#;
        core_with += r#"(export "set-status" (func $status))"#;
        first += "i32.const 401 i32.const 512 call $status ";
    }
    if f.write {
        imports += r#"(import "rest-act:plugin/object@0.1.0" (instance $obj
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (type $pv (variant (case "text" string) (case "json" string)))
    (export "property-value" (type $pv2 (eq $pv)))
    (export "set" (func (param "name" string) (param "value" $pv2) (result (result (error $e2)))))))"#;
        lowers += &lower("oset", "obj", "set");
        core_imports += r#"(import "h" "set" (func $set (param i32 i32 i32 i32 i32 i32)))"#;
        core_with += r#"(export "set" (func $oset))"#;
        first += "i32.const 3000 i32.const 5 i32.const 0 i32.const 3005 i32.const 1 i32.const 512 call $set ";
    }
    // Extra data only when asked for, so the smoke fixture's bytes do not move.
    let mut forged = String::new();
    let (code_at, code_len) = match f.code {
        Some(c) => {
            forged = format!(r#"(data (i32.const 3200) "{c}")"#);
            (3200, c.len())
        }
        None => (3100, "invalid-input".len()),
    };
    // `local 1` is the input length. The result record is at 256.
    let wants_wait = if f.always { "i32.const 1" } else { "local.get 1" };
    let result = if f.succeed {
        "i32.const 256 i32.const 0 i32.store".to_string()
    } else {
        format!(
            "i32.const 256 i32.const 1 i32.store
         i32.const 260 i32.const {code_at} i32.store i32.const 264 i32.const {code_len} i32.store
         i32.const 268 i32.const 3113 i32.store i32.const 272 i32.const 4 i32.store"
        )
    };
    format!(
        r#"(component
  (import "wasi:io/poll@0.2.0" (instance $poll
    (export "pollable" (type $p (sub resource)))
    (export "[method]pollable.block" (func (param "self" (borrow $p))))))
  (alias export $poll "pollable" (type $pollable))
  (import "wasi:clocks/monotonic-clock@0.2.0" (instance $clk
    (alias outer 1 $pollable (type $pp))
    (export "pollable" (type $pe (eq $pp)))
    (export "subscribe-duration" (func (param "when" u64) (result (own $pe))))))
  {imports}
  (core module $libc
    (memory (export "memory") 1)
    (data (i32.const 3000) "titlev")
    (data (i32.const 3100) "invalid-inputmine")
    {forged}
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $p i32)
      global.get $bump local.set $p
      global.get $bump local.get 3 i32.add global.set $bump
      local.get $p))
  (core instance $libc (instantiate $libc))
  (core func $sub (canon lower (func $clk "subscribe-duration")))
  (core func $block (canon lower (func $poll "[method]pollable.block")))
  {lowers}
  (core module $m
    (import "h" "memory" (memory 1))
    (import "h" "sub" (func $sub (param i64) (result i32)))
    (import "h" "block" (func $block (param i32)))
    {core_imports}
    (func (export "invoke") (param i32 i32) (result i32)
      {first}
      {wants_wait}
      if
        i64.const 60000000000 call $sub call $block
      end
      {result}
      i32.const 256))
  (core instance $i (instantiate $m
    (with "h" (instance (export "memory" (memory $libc "memory")) (export "sub" (func $sub)) (export "block" (func $block)) {core_with}))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $libc "memory")) (realloc (core func $libc "realloc")))))"#
    )
}

/// `RESTACT_BLESS=1` rewrites the file.
#[test]
fn the_smoke_fixture_is_this_component() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(SMOKE_WASM);
    let want = component(Fix::default());
    if std::env::var_os("RESTACT_BLESS").is_some() {
        std::fs::write(&path, &want).expect("write the fixture");
    }
    assert!(std::fs::read(&path).is_ok_and(|have| have == want), "{SMOKE_WASM} is stale: rerun with RESTACT_BLESS=1");
}

// ---- executor level -----------------------------------------------------------------------------------

const WALL_MS: u64 = 300;

fn alice() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn opts(wall_ms: u64, http: bool, data: bool, child: Option<&str>) -> DeployOptions {
    DeployOptions {
        http: http.then(|| HttpDecl {
            request_headers: Vec::new(),
            request_query: Vec::new(),
            request_query_any: false,
            produces: Vec::new(),
            redirects: Redirects::None,
            verify: None,
        }),
        limits: Limits { wall_clock_ms: wall_ms, ..Limits::default() },
        grant_data: data,
        grant_compose: child.is_some(),
        allowed_calls: child.map(str::to_string).into_iter().collect(),
        policy: crate::policy::Policy::default_for("alice"),
        ..wait_opts()
    }
}

/// Both executor backends, each over its own store; the process one needs the built binary.
fn backends() -> Vec<(&'static str, Arc<dyn Executor>, Option<tempfile::TempDir>)> {
    let inproc: Arc<dyn Executor> = Arc::new(WasmtimeExecutor::new(Arc::new(MemStore::new())).unwrap());
    let mut all = vec![("in-process", inproc, None)];
    let http = Arc::new(std::collections::BTreeSet::from([crate::http_verb::TOKEN_HANDLERS.to_string()]));
    all[0].1.set_advertised_features(http.clone());
    let Some(bin) = crate::tests::delegation_stamp_tests::host_binary() else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Demo, "restactd binary");
        return all;
    };
    let dir = tempfile::tempdir().unwrap();
    let store = || FsStore::open(crate::store::fs_store_root(dir.path())).unwrap();
    let inner = WasmtimeExecutor::new(Arc::new(store())).unwrap();
    let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
    pe.set_confinement(None);
    store().page_token_key(&[7u8; 32]).unwrap();
    pe.with_test_compile_child();
    pe.set_exe(bin);
    pe.set_worker_timeout_ms(30_000);
    pe.set_advertised_features(http);
    all.push(("process-isolation", Arc::new(pe), Some(dir)));
    all
}

/// The status and code a caller gets (200 and empty on success), and the outcome on the root's invoke span.
fn call(exec: &Arc<dyn Executor>, route: &str, http: bool, input: &[u8]) -> (u16, String, String) {
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let r = if http {
        exec.invoke_http(route, None, &alice(), input.to_vec(), entry("POST")).map(|o| o.body)
    } else {
        exec.invoke(route, None, &alice(), input.to_vec())
    };
    let (status, code) = match r {
        Ok(_) => (200, String::new()),
        Err(e) => {
            let (status, code, _, _) = crate::wasm_exec::http_isolation_tests::served(e);
            (status, code)
        }
    };
    let outcome = layer
        .spans_named(facade::SPAN_INVOKE)
        .into_iter()
        .find(|s| s.fields.get(facade::INVOKE_DEPTH).is_some_and(|d| d == "0"))
        .and_then(|s| s.fields.get(facade::INVOKE_OUTCOME).cloned())
        .expect("a root invoke span with an outcome");
    (status, code, outcome)
}

fn deploy(exec: &Arc<dyn Executor>, route: &str, wasm: &[u8], o: DeployOptions) {
    exec.deploy(route, wasm, o).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
}

fn timeout() -> (u16, String) {
    (504, "timeout".to_string())
}

/// Control for every cell below: inside its wall the verb's error is its own.
#[test]
fn an_in_time_guest_error_keeps_its_code() {
    for (backend, exec, _dir) in backends() {
        for http in [false, true] {
            deploy(&exec, "lge:run", &component(Fix::default()), opts(30_000, http, false, None));
            let (s, c, _) = call(&exec, "lge:run", http, b"");
            assert_eq!((s, c.as_str()), (422, "invalid-input"), "{backend} http={http}");
        }
    }
}

/// Control: the wait does carry the verb past its wall, where a success is already a timeout.
#[test]
fn a_late_success_from_the_same_fixture_is_a_timeout() {
    for (backend, exec, _dir) in backends() {
        for http in [false, true] {
            let f = Fix { succeed: true, ..Fix::default() };
            deploy(&exec, "lge:run", &component(f), opts(WALL_MS, http, false, None));
            let (s, c, _) = call(&exec, "lge:run", http, b"wait");
            assert_eq!((s, c), timeout(), "{backend} http={http}");
        }
    }
}

#[test]
fn a_late_guest_error_is_a_timeout_and_is_counted_as_one() {
    let mut wrong = Vec::new();
    for (backend, exec, _dir) in backends() {
        for http in [false, true] {
            let f = Fix { succeed: true, ..Fix::default() };
            deploy(&exec, "lge:ok", &component(f), opts(WALL_MS, http, false, None));
            let late_success = call(&exec, "lge:ok", http, b"wait");
            deploy(&exec, "lge:run", &component(Fix::default()), opts(WALL_MS, http, false, None));
            let late_error = call(&exec, "lge:run", http, b"wait");
            if late_error != late_success {
                wrong.push(format!("{backend} http={http}: {late_error:?}, want {late_success:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A limit code is a limit only when a script runner mints it: a compiled guest's own is its error.
#[test]
fn a_compiled_guests_late_forged_limit_is_a_timeout() {
    let mut wrong = Vec::new();
    for (backend, exec, _dir) in backends() {
        for code in ["memory-limit", "cpu-budget"] {
            for http in [false, true] {
                let f = Fix { code: Some(code), ..Fix::default() };
                deploy(&exec, "lge:run", &component(f), opts(30_000, http, false, None));
                let (s, c, _) = call(&exec, "lge:run", http, b"");
                assert_ne!((s, c.clone()), timeout(), "{backend} {code} http={http}: in time");
                deploy(&exec, "lge:run", &component(f), opts(WALL_MS, http, false, None));
                let (s, c, _) = call(&exec, "lge:run", http, b"wait");
                if (s, c.clone()) != timeout() {
                    wrong.push(format!("{backend} {code} http={http}: {s} {c}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_composed_childs_late_error_reaches_its_parent_as_a_timeout() {
    let mut wrong = Vec::new();
    for (backend, exec, _dir) in backends() {
        for succeed in [true, false] {
            // The child has its own short wall; the parent stays well inside its own.
            let f = Fix { always: true, succeed, ..Fix::default() };
            deploy(&exec, "lge:kid", &component(f), opts(WALL_MS, false, false, None));
            let parent = chain_component(0, 1, Some("lge:kid"), false);
            deploy(&exec, "lge:run", &parent, opts(30_000, false, false, Some("lge:kid")));
            let (s, c, _) = call(&exec, "lge:run", false, b"");
            if (s, c.clone()) != timeout() {
                wrong.push(format!("{backend} child succeeds={succeed}: {s} {c}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The wall is judged before a refused setter is applied (ADR-0161 D9).
#[test]
fn a_late_guest_error_after_a_refused_setter_is_a_timeout() {
    let mut wrong = Vec::new();
    for (backend, exec, _dir) in backends() {
        let f = Fix { refused_setter: true, ..Fix::default() };
        deploy(&exec, "lge:run", &component(f), opts(30_000, true, false, None));
        let (s, c, _) = call(&exec, "lge:run", true, b"");
        assert_eq!((s, c.as_str()), (500, "invalid-verb-response"), "{backend}: the setter was not refused");
        deploy(&exec, "lge:run", &component(f), opts(WALL_MS, true, false, None));
        let (s, c, _) = call(&exec, "lge:run", true, b"wait");
        if (s, c.clone()) != timeout() {
            wrong.push(format!("{backend}: {s} {c}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_late_guest_error_drops_the_buffered_write() {
    let mut wrong = Vec::new();
    for (backend, exec, _dir) in backends() {
        let seed: crate::store::Attrs = [("title".to_string(), Value::from("old"))].into_iter().collect();
        exec.object_put("lg", &alice(), seed, None).unwrap_or_else(|e| panic!("{backend}: seed: {e:?}"));
        let stored = || {
            let a = exec.object_get("lg", &alice()).expect("the seeded object");
            a.get("title").and_then(Value::as_str).map(str::to_string)
        };
        let f = Fix { write: true, ..Fix::default() };
        deploy(&exec, "lg:w", &component(f), opts(WALL_MS, false, true, None));
        let (s, c, _) = call(&exec, "lg:w", false, b"wait");
        assert_eq!(stored().as_deref(), Some("old"), "{backend}: the late frame's write landed");
        if (s, c.clone()) != timeout() {
            wrong.push(format!("{backend}: {s} {c}"));
        }
        // Control: the same write lands when the verb succeeds in time.
        let f = Fix { write: true, succeed: true, ..Fix::default() };
        deploy(&exec, "lg:w", &component(f), opts(30_000, false, true, None));
        assert_eq!(call(&exec, "lg:w", false, b"").0, 200, "{backend}");
        assert_eq!(stored().as_deref(), Some("v"), "{backend}: the fixture's write never lands");
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ---- keyed and asynchronous calls ---------------------------------------------------------------------

const OWNER: &str = "lge-owner";

/// The in-process host and, with the built binary, an isolating one.
fn states() -> Vec<(&'static str, Arc<AppState>, Option<tempfile::TempDir>)> {
    let build = |exec: Arc<dyn Executor>, store: Arc<dyn crate::store::Store>| {
        let st = crate::tests::http_tests::mk_state(exec, Some(SECRET.to_vec()), Default::default());
        let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
        st.store = store;
        Arc::new(st)
    };
    let mem: Arc<dyn crate::store::Store> = Arc::new(MemStore::new());
    let mut all = vec![("in-process", build(Arc::new(WasmtimeExecutor::new(mem.clone()).unwrap()), mem), None)];
    if let Some((_, exec, Some(dir))) = backends().into_iter().nth(1) {
        let store: Arc<dyn crate::store::Store> =
            Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).unwrap());
        all.push(("process-isolation", build(exec, store), Some(dir)));
    }
    all
}

async fn upload(st: &Arc<AppState>, route: &str, wall_ms: u64, f: Fix) {
    let uri = format!("/act/modules?verb={route}&kind=action&exec=public&wall_ms={wall_ms}");
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", token(OWNER)))
        .header(header::CONTENT_TYPE, "application/wasm")
        .body(Body::from(component(f)))
        .expect("request");
    let resp = crate::build_router(st.clone(), Vec::new()).oneshot(req).await.expect("response");
    assert_eq!(resp.status(), StatusCode::CREATED, "deploy {route}");
}

/// `body: None` sends an empty body, on which the fixture does not wait.
async fn post(st: &Arc<AppState>, route: &str, hs: &[(&str, &str)], body: Option<Value>) -> Resp {
    let who = token(OWNER);
    stock(st, "POST", &format!("/act/{route}"), Some(&who), hs, body).await
}

/// A failed run with a known outcome keeps no record, so a retry under the same key runs the verb.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_keyed_call_releases_its_key() {
    // Longer than `WALL_MS`: the same deployment also serves the in-time retry.
    let wall_ms = 2_000;
    for (backend, st, _dir) in states() {
        // Control: a key on this host is honoured, so a success is replayed and the second body never runs.
        upload(&st, "lge:kept", wall_ms, Fix { succeed: true, ..Fix::default() }).await;
        let key = [("idempotency-key", "kept-1")];
        for body in [None, Some(json!({}))] {
            let r = post(&st, "lge:kept", &key, body).await;
            assert_eq!(r.status, StatusCode::OK, "{backend}: {}", r.text);
        }

        upload(&st, "lge:idem", wall_ms, Fix::default()).await;
        let key = [("idempotency-key", "late-1")];
        let r = post(&st, "lge:idem", &key, Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::GATEWAY_TIMEOUT, "{backend} late: {}", r.text);
        assert_eq!(r.json["restact_code"], "timeout", "{backend} late: {}", r.text);
        let r = post(&st, "lge:idem", &key, None).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{backend} retry: {}", r.text);
        assert_eq!(r.json["restact_code"], "invalid-input", "{backend} retry: {}", r.text);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_async_operation_holds_the_timeout() {
    for (backend, st, _dir) in states() {
        upload(&st, "lge:async", WALL_MS, Fix::default()).await;
        let r = post(&st, "lge:async", &[("prefer", "respond-async")], Some(json!({}))).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{backend}: {}", r.text);
        let name = r.json["name"].as_str().expect("operation name").to_string();
        let who = token(OWNER);
        let give_up = Instant::now() + Duration::from_secs(60);
        let op = loop {
            let r = stock(&st, "GET", &format!("/{name}"), Some(&who), &[], None).await;
            assert_eq!(r.status, StatusCode::OK, "{backend}: {}", r.text);
            if r.json["done"] == true {
                break r.json;
            }
            assert!(Instant::now() < give_up, "{backend}: {name} never settled");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(op["error"]["restact_code"], "timeout", "{backend}: {op}");
    }
}
