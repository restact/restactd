//! A limit a script runner mints itself (`cpu-budget`, `memory-limit`) stays a limit: a refused setter does
//! not rewrite it (ADR-0161 D9) and telemetry counts it as fuel or memory. Nothing is classified by the code
//! string alone, so a compiled verb's or a script's own "cpu-budget" stays its own error. A runner's `internal`
//! is the host's fault; a compiled verb's is a forgery.
//!
//! All but the `internal` test need the built runner (`scripts/build-js-runner.sh`); `RESTACT_REQUIRE_JS=1` makes a
//! missing one fail.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::executors::Executor;
use crate::http_verb::frame::{FrameRules, HttpFrame};
use crate::http_verb::frame_tests::entry;
use crate::http_verb::response::RedirectGrant;
use crate::http_verb::{HttpDecl, Redirects};
use crate::store::{FsStore, MemStore, Store};
use crate::telemetry::facade::{self, invoke_outcome, InvokeOutcome};
use crate::tests::require_artifact::{missing, Artifact};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";

/// A refused setter the script swallows; `401` is outside what a verb may set.
const REFUSE: &str = "try { response.setStatus(401); } catch (e) {}";
const HEAP: &str = "var a = []; for (;;) { a.push(new Array(100000).fill(1)); }";
const STACK: &str = "function r(n){ return r(n+1) + 1; } r(0);";

#[derive(Clone, Copy, Debug)]
enum Be {
    InProc,
    Proc,
}

const BACKENDS: [Be; 2] = [Be::InProc, Be::Proc];

fn runner_bytes() -> Option<Vec<u8>> {
    match std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(RUNNER_REL)) {
        Ok(b) => Some(b),
        Err(_) => {
            missing(Artifact::Js, "js-runner.wasm");
            None
        }
    }
}

fn who() -> Principal {
    Principal { subject: Some("alice".into()), ..Default::default() }
}

fn rig(be: Be) -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    Some(rig_on(be, &runner_bytes()?))
}

/// The rig with `runner` registered as the JavaScript runner.
fn rig_on(be: Be, runner: &[u8]) -> (Arc<dyn Executor>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
    store.page_token_key(&[7u8; 32]).expect("page-token key");
    let inner = WasmtimeExecutor::new(store).expect("executor");
    inner.register_script_runtime("text/javascript", runner).expect("register the runner");
    let exec: Arc<dyn Executor> = match be {
        Be::InProc => Arc::new(inner),
        Be::Proc => {
            let mut pe =
                crate::process_exec::ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string()))
                    .expect("process executor");
            pe.set_confinement(None);
            pe.with_test_compile_child();
            pe.set_exe(crate::tests::delegation_stamp_tests::host_binary().expect("restactd binary"));
            Arc::new(pe)
        }
    };
    exec.set_advertised_features(Arc::new(std::collections::BTreeSet::from([
        crate::http_verb::TOKEN_HANDLERS.to_string()
    ])));
    (exec, dir)
}

fn opts(kind: VerbKind, http: bool, calls: &[&str]) -> DeployOptions {
    DeployOptions {
        http: http.then(|| HttpDecl {
            request_headers: Vec::new(),
            request_query: Vec::new(),
            request_query_any: false,
            produces: Vec::new(),
            redirects: Redirects::None,
            verify: None,
        }),
        kind,
        limits: Limits { wall_clock_ms: 30_000, fuel: 20_000_000_000, ..Limits::default() },
        allowed_calls: calls.iter().map(|c| c.to_string()).collect(),
        source_media_type: "text/javascript".to_string(),
        policy: Policy::default_for("alice"),
        grant_compose: true,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: Some("alice".to_string()),
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        stamp: Default::default(),
    }
}

fn deploy_js(exec: &Arc<dyn Executor>, route: &str, kind: VerbKind, http: bool, calls: &[&str], src: &str) {
    exec.deploy_source(route, src.as_bytes(), opts(kind, http, calls))
        .unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
}

/// What one call answered, and the `restact.invoke.outcome` recorded at each depth (the worker's own spans
/// stay in the worker, so a process-isolated composed child has none here).
struct Ran {
    served: std::result::Result<String, (u16, String, String)>,
    outcomes: Vec<(String, String)>,
}

impl Ran {
    fn code(&self) -> (u16, &str) {
        match &self.served {
            Err((s, c, _)) => (*s, c.as_str()),
            Ok(body) => panic!("expected a failure, the call answered {body}"),
        }
    }

    fn outcome(&self, depth: &str) -> &str {
        self.outcomes
            .iter()
            .find(|(d, _)| d == depth)
            .map(|(_, o)| o.as_str())
            .unwrap_or_else(|| panic!("no restact.invoke span at depth {depth}: {:?}", self.outcomes))
    }
}

fn run(exec: &Arc<dyn Executor>, route: &str, http: bool) -> Ran {
    let (layer, _guard) = crate::tests::spans_tests::install_capture();
    let r = if http {
        exec.invoke_http(route, None, &who(), b"{}".to_vec(), entry("POST")).map(|o| o.body)
    } else {
        exec.invoke(route, None, &who(), b"{}".to_vec())
    };
    let served = r.map(|b| String::from_utf8_lossy(&b).into_owned()).map_err(|e| {
        let (s, c, d, _) = crate::wasm_exec::http_isolation_tests::served(e);
        (s, c, d)
    });
    let outcomes = layer
        .spans_named(facade::SPAN_INVOKE)
        .into_iter()
        .filter_map(|s| {
            Some((s.fields.get(facade::INVOKE_DEPTH)?.clone(), s.fields.get(facade::INVOKE_OUTCOME)?.clone()))
        })
        .collect();
    Ran { served, outcomes }
}

/// Deploy `function handle(i){ <body> }` as an HTTP action (or `invoke` as a plain one) and call it.
fn run_js(be: Be, http: bool, body: &str) -> Option<Ran> {
    let (exec, _dir) = rig(be)?;
    let name = if http { "handle" } else { "invoke" };
    deploy_js(&exec, "rl:run", VerbKind::Action, http, &[], &format!("function {name}(i){{ {body} }}"));
    Some(run(&exec, "rl:run", http))
}

// ---- a runner's memory-limit --------------------------------------------------------------------------

#[test]
fn a_runner_memory_limit_keeps_its_code_after_a_refused_setter() {
    for be in BACKENDS {
        for (what, stop) in [("heap", HEAP), ("stack", STACK)] {
            let Some(r) = run_js(be, true, &format!("{REFUSE} {stop}")) else { return };
            assert_eq!(r.code(), (507, "memory-limit"), "[{be:?}] {what}: {:?}", r.served);
            assert_eq!(r.outcome("0"), "memory", "[{be:?}] {what}");
        }
    }
}

#[test]
fn a_runner_memory_limit_is_counted_as_memory() {
    for be in BACKENDS {
        for http in [false, true] {
            for (what, stop) in [("heap", HEAP), ("stack", STACK)] {
                let Some(r) = run_js(be, http, stop) else { return };
                assert_eq!(r.code(), (507, "memory-limit"), "[{be:?}] http={http} {what}: {:?}", r.served);
                assert_eq!(r.outcome("0"), "memory", "[{be:?}] http={http} {what}");
            }
        }
    }
}

#[test]
fn a_composed_childs_memory_limit_keeps_its_code_and_outcome_after_its_refused_setter() {
    for be in BACKENDS {
        let Some((exec, _dir)) = rig(be) else { return };
        let child = format!("function handle(i){{ {REFUSE} {HEAP} }}");
        deploy_js(&exec, "rlc:kid", VerbKind::Function, true, &[], &child);
        let caller = "function invoke(i){ try { compose('rlc:kid', ''); return 'returned'; } \
                      catch (e) { return 'CAUGHT:' + String(e.message); } }";
        deploy_js(&exec, "rlc:run", VerbKind::Action, false, &["rlc:kid"], caller);
        let r = run(&exec, "rlc:run", false);
        let body = r.served.clone().unwrap_or_else(|e| panic!("[{be:?}] the caller catches: {e:?}"));
        assert!(body.contains("CAUGHT:"), "[{be:?}] {body}");
        assert!(body.contains("memory-limit") && !body.contains("invalid-verb-response"), "[{be:?}] {body}");
        if matches!(be, Be::InProc) {
            assert_eq!(r.outcome("1"), "memory", "[{be:?}]");
        }
    }
}

// Catches: telling a passed-on limit from the frame's own, which the host cannot do (ADR-0161 D9).
#[test]
fn a_script_parent_passing_on_a_childs_limit_is_counted_as_that_limit() {
    for be in BACKENDS {
        for refused in [false, true] {
            let Some((exec, _dir)) = rig(be) else { return };
            let child = format!("function invoke(i){{ {HEAP} }}");
            deploy_js(&exec, "rlp:kid", VerbKind::Function, false, &[], &child);
            let refuse = if refused { REFUSE } else { "" };
            let caller = format!("function handle(i){{ {refuse} return compose('rlp:kid', ''); }}");
            deploy_js(&exec, "rlp:run", VerbKind::Action, true, &["rlp:kid"], &caller);
            let r = run(&exec, "rlp:run", true);
            assert_eq!(r.code(), (507, "memory-limit"), "[{be:?}] refused={refused}: {:?}", r.served);
            assert_eq!(r.outcome("0"), "memory", "[{be:?}] refused={refused}");
        }
    }
}

// Catches: letting a trap that a composed child returned outrank the refusal, as the frame's own trap does.
#[test]
fn a_composed_childs_trap_that_a_script_passes_on_yields_to_a_refused_setter() {
    for be in BACKENDS {
        let Some((exec, _dir)) = rig(be) else { return };
        // Deployed without `http=true`, so its setter call traps.
        let child = "function invoke(i){ response.setStatus(201); return ''; }";
        deploy_js(&exec, "rlt:kid", VerbKind::Function, false, &[], child);
        for (refuse, want) in [("", "trap"), (REFUSE, "invalid-verb-response")] {
            let caller = format!("function handle(i){{ {refuse} return compose('rlt:kid', ''); }}");
            deploy_js(&exec, "rlt:run", VerbKind::Action, true, &["rlt:kid"], &caller);
            let r = run(&exec, "rlt:run", true);
            assert_eq!(r.code(), (500, want), "[{be:?}] {:?}", r.served);
        }
    }
}

/// A compiled verb that composes `child` and returns what it answered, an error included, unchanged.
fn compiled_passing_on(child: &str) -> Vec<u8> {
    let len = child.len();
    wat::parse_str(format!(
        r#"(component
  (import "rest-act:plugin/compose@0.1.0" (instance $c
    (type $e0 (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e (eq $e0)))
    (export "invoke" (func (param "verb" string) (param "input" (list u8)) (result (result (list u8) (error $e)))))))
  (core module $mem
    (memory (export "memory") 1)
    (global $bump (mut i32) (i32.const 4096))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $bump))
      (global.set $bump (i32.add (global.get $bump) (i32.and (i32.add (local.get 3) (i32.const 7)) (i32.const -8))))
      (local.get $p)))
  (core instance $mi (instantiate $mem))
  (alias export $c "invoke" (func $inv))
  (core func $inv_l (canon lower (func $inv) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $ci (export "invoke" (func $inv_l)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "c" "invoke" (func $invoke (param i32 i32 i32 i32 i32)))
    (data (i32.const 128) "{child}")
    (func (export "invoke") (param i32 i32) (result i32)
      (call $invoke (i32.const 128) (i32.const {len}) (i32.const 0) (i32.const 0) (i32.const 96))
      (i32.const 96)))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "c" (instance $ci))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

// Catches: not attesting a script frame's limit, so a parent passing it on reads as a forgery. A deployed child
// cannot trip the runner's tick cap, so `cpu-budget` is pinned at the gate (`frame_boundary_tests`).
#[test]
fn a_compiled_parent_passing_on_a_script_childs_memory_limit_keeps_it() {
    for be in BACKENDS {
        let Some((exec, _dir)) = rig(be) else { return };
        let child = format!("function invoke(i){{ {HEAP} }}");
        deploy_js(&exec, "rlq:kid", VerbKind::Function, false, &[], &child);
        let mut o = opts(VerbKind::Action, false, &["rlq:kid"]);
        o.source_media_type = "application/wasm".to_string();
        exec.deploy("rlq:run", &compiled_passing_on("rlq:kid"), o).expect("deploy the component");
        let r = run(&exec, "rlq:run", false);
        assert_eq!(r.code(), (507, "memory-limit"), "[{be:?}] {:?}", r.served);
    }
}

// ---- a runner's cpu-budget ----------------------------------------------------------------------------

/// The tick cap sits above the host's fuel ceiling, so only an embedder's `RESTACT_JS_MAX_TICKS` trips it, and
/// restactd gives a guest no environment: this drives one frame in-process with that environment set, through
/// the refusal handling a deployed frame gets. None when the runner is not built.
fn tripped_frame(script: &str) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    let runner = runner_bytes()?;
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let sha = exec.register_script_runtime("text/javascript", &runner).expect("register the runner");
    let ctx = exec.ctx();
    let pre = ctx.pre_for_sha(&sha).expect("pre-instantiate the runner");
    let mut state = super::store_read_fault_tests::frame(&exec, "alice");
    let limits = crate::wasi_limits::WasiLimits::default();
    state.wasi = WasiCtxBuilder::new().env("RESTACT_JS_MAX_TICKS", "20").max_random_size(limits.random_bytes).build();
    state.script_heap = Some(frame::SCRIPT_HEAP_BYTES);
    state.http = Some(HttpFrame::root(&entry("POST")).with_rules(Some(FrameRules {
        kind: VerbKind::Action,
        verb_name: Some("run".to_string()),
        grant: RedirectGrant::None,
        listed_origins: Vec::new(),
        declared_types: Vec::new(),
        request_headers: Vec::new(),
        request_query: Vec::new(),
    })));
    let fuel = 100_000_000_000;
    state.pool = Arc::new(AtomicU64::new(fuel));
    let payload = frame::frame(frame::FRAME_HTTP, script.as_bytes(), b"");
    let deadline = (30_000 / ctx.tick_ms).max(1);
    let (r, _store, _) = instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, fuel, payload);
    Some(frame_outcome(r, &mut Default::default(), Some(crate::failure::Language::JavaScript)))
}

const SPIN: &str = "for (;;) {}";

fn assert_cpu_budget(r: std::result::Result<Vec<u8>, InvokeError>, what: &str) {
    let outcome = invoke_outcome(&r);
    let (status, code, detail) = crate::http_util::invoke_error_parts(r.expect_err("the tick cap trips"));
    assert_eq!((status.as_u16(), code.as_str()), (429, "cpu-budget"), "{what}: {detail}");
    assert_eq!(outcome, InvokeOutcome::FuelExhausted, "{what}");
}

#[test]
fn a_runner_cpu_budget_keeps_its_code_after_a_refused_setter() {
    let Some(r) = tripped_frame(&format!("function handle(i){{ {REFUSE} {SPIN} }}")) else { return };
    assert_cpu_budget(r, "after a refused setter");
}

#[test]
fn a_runner_cpu_budget_is_counted_as_fuel_exhausted() {
    let Some(r) = tripped_frame(&format!("function handle(i){{ {SPIN} }}")) else { return };
    assert_cpu_budget(r, "with no refused setter");
}

// ---- a runner's internal ------------------------------------------------------------------------------

/// A component that accepts a runner's validate frame and answers any other input with the error `internal`, so it
/// serves as a script runner and as a compiled verb.
fn answering_internal() -> Vec<u8> {
    let validate = frame::FRAME_VALIDATE;
    wat::parse_str(format!(
        r#"(component
  (core module $m
    (memory (export "memory") 1)
    (data (i32.const 64) "internal")
    (data (i32.const 80) "the runner's words")
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 4096)
    (func (export "invoke") (param $in i32) (param $len i32) (result i32)
      ;; Byte 2 of a runner's input is the frame's mode.
      (if (i32.eq (i32.load8_u offset=2 (local.get $in)) (i32.const {validate}))
        (then (return (i32.const 0))))
      (i32.store (i32.const 32) (i32.const 1))
      (i32.store (i32.const 36) (i32.const 64))
      (i32.store (i32.const 40) (i32.const 8))
      (i32.store (i32.const 44) (i32.const 80))
      (i32.store (i32.const 48) (i32.const 18))
      (i32.const 32)))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

// Catches: not attesting a script frame's `internal`, or attesting a compiled frame's.
#[test]
fn a_runners_internal_is_the_hosts_fault_and_a_compiled_verbs_is_a_forgery() {
    let component = answering_internal();
    for be in BACKENDS {
        let (exec, _dir) = rig_on(be, &component);
        deploy_js(&exec, "rli:script", VerbKind::Action, false, &[], "function invoke(i){}");
        let r = run(&exec, "rli:script", false);
        assert_eq!(r.code(), (500, "internal"), "[{be:?}] {:?}", r.served);
        assert_eq!(r.served.as_ref().unwrap_err().2, "the runner's words", "[{be:?}]");

        let mut o = opts(VerbKind::Action, false, &[]);
        o.source_media_type = "application/wasm".to_string();
        exec.deploy("rli:compiled", &component, o).expect("deploy the component");
        let r = run(&exec, "rli:compiled", false);
        assert_eq!(r.code(), (422, "invalid-input"), "[{be:?}] {:?}", r.served);
        let detail = &r.served.as_ref().unwrap_err().2;
        assert!(detail.contains("the verb raised 'internal'"), "[{be:?}] the gate names the code: {detail}");
    }
}

// ---- what is not a runner's limit ----------------------------------------------------------------------

/// A compiled HTTP verb that sets `status`, drops the answer and returns its own `code`.
fn compiled_returning(status: u16, code: &str) -> Vec<u8> {
    let len = code.len();
    wat::parse_str(format!(
        r#"(component
  (import "rest-act:plugin/response@0.1.0" (instance $resp
    (type $e (record (field "code" string) (field "message" string)))
    (export "invocation-error" (type $e2 (eq $e)))
    (export "set-status" (func (param "status" u16) (result (result (error $e2)))))))
  (core module $mem
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 512))
  (core instance $mi (instantiate $mem))
  (alias export $resp "set-status" (func $set))
  (core func $lowered (canon lower (func $set) (memory (core memory $mi "memory")) (realloc (core func $mi "realloc"))))
  (core instance $r (export "set-status" (func $lowered)))
  (core module $m
    (import "m" "memory" (memory 1))
    (import "r" "set-status" (func $ss (param i32 i32)))
    (data (i32.const 600) "{code}")
    (func (export "invoke") (param i32 i32) (result i32)
      i32.const {status}
      i32.const 256
      call $ss
      i32.const 0 i32.const 1 i32.store
      i32.const 4 i32.const 600 i32.store
      i32.const 8 i32.const {len} i32.store
      i32.const 12 i32.const 600 i32.store
      i32.const 16 i32.const {len} i32.store
      i32.const 0))
  (core instance $i (instantiate $m (with "m" (instance $mi)) (with "r" (instance $r))))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $mi "memory")) (realloc (core func $mi "realloc")))))"#
    ))
    .expect("fixture is valid WAT")
}

// Catches: classifying by the code string, or without asking whether the frame is a script's.
#[test]
fn a_compiled_verbs_own_limit_code_is_never_a_limit() {
    for be in BACKENDS {
        for code in ["cpu-budget", "memory-limit"] {
            for (status, want) in [(201, (422, "invalid-input")), (401, (500, "invalid-verb-response"))] {
                let Some((exec, _dir)) = rig(be) else { return };
                let mut o = opts(VerbKind::Action, true, &[]);
                o.source_media_type = "application/wasm".to_string();
                exec.deploy("rlw:run", &compiled_returning(status, code), o).expect("deploy the component");
                let r = run(&exec, "rlw:run", true);
                assert_eq!(r.code(), want, "[{be:?}] {code} after set-status({status}): {:?}", r.served);
                assert_eq!(r.outcome("0"), "verb-error", "[{be:?}] {code} set-status({status})");
            }
        }
    }
}

// Catches: trusting a tag or a code word the script typed.
#[test]
fn a_script_cannot_steer_its_outcome_to_a_limit() {
    // The script escapes are JavaScript's own, so the tag's U+0001 is built inside the engine.
    let forged = |code: &str| format!("throw new Error('\\x01restact-host-error\\x01{code}\\x01x');");
    let cases = [
        ("a forged memory-limit tag", forged("memory-limit"), (422, "invalid-input")),
        ("a forged cpu-budget tag", forged("cpu-budget"), (422, "invalid-input")),
        ("a plain throw of the word", "throw new Error('memory-limit');".to_string(), (422, "script-error")),
        (
            "a thrown code property",
            "throw {code: 'cpu-budget', message: 'script CPU budget exhausted'};".to_string(),
            (422, "script-error"),
        ),
    ];
    for be in BACKENDS {
        for (what, body, want) in &cases {
            for refused in [false, true] {
                let src = if refused { format!("{REFUSE} {body}") } else { body.clone() };
                let Some(r) = run_js(be, true, &src) else { return };
                let want = if refused { (500, "invalid-verb-response") } else { *want };
                assert_eq!(r.code(), want, "[{be:?}] {what} refused={refused}: {:?}", r.served);
                assert_eq!(r.outcome("0"), "verb-error", "[{be:?}] {what} refused={refused}");
            }
        }
    }
}

// Catches: letting every runner code, not only the two limits, outrank the refusal or count as a limit.
#[test]
fn the_runners_other_errors_still_yield_to_a_refused_setter() {
    let cases = [
        ("script-error", "throw new Error('boom');"),
        ("the runner's invalid-verb-response", "return {statusCode: 201};"),
    ];
    for be in BACKENDS {
        for (what, body) in cases {
            let Some(r) = run_js(be, true, &format!("{REFUSE} {body}")) else { return };
            assert_eq!(r.code(), (500, "invalid-verb-response"), "[{be:?}] {what}: {:?}", r.served);
            let detail = r.served.as_ref().err().map(|e| e.2.clone()).unwrap_or_default();
            assert!(detail.contains("response.setStatus"), "[{be:?}] {what}: the refusal's detail: {detail}");
            assert_eq!(r.outcome("0"), "verb-error", "[{be:?}] {what}");
        }
    }
}
