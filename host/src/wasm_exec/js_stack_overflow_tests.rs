//! A stack overflow in a JavaScript verb answers `memory-limit` from the RUNNER, on restactd: the
//! runner keeps its own stack limit and makes the overflow uncatchable, so the answer does not depend on the
//! host's native wasm stack size (the host's 1 MiB `max_wasm_stack` turns an unchecked overflow
//! into a `Trap::StackOverflow`; a larger native stack lets the shadow stack run below address 0 and trap).
//!
//! Needs the built runner (`scripts/build-js-runner.sh`); `RESTACT_REQUIRE_JS=1` makes a missing one fail.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::executors::Executor;
use crate::store::{FsStore, MemStore, Store};
use crate::tests::require_artifact::{missing, Artifact};

const RUNNER_REL: &str = "../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm";
const MIB: usize = 1024 * 1024;

const PLAIN: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } return r(0); }";
const CAUGHT: &str =
    "function invoke(i){ function r(n){ return r(n+1) + 1; } try { return r(0); } catch (e) { return 'caught'; } }";
const THEN_DEEP: &str = "function invoke(i){ function r(n){ return r(n+1) + 1; } try { r(0) } catch (e) {} \
    var a = []; for (var k = 0; k < 3000; k++) a = [a]; return JSON.stringify(a); }";
const RUNNER_DETAIL: &str = "script stack limit exceeded";
const OK: &str = "function invoke(i){ return 'fine'; }";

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

// Both executor backends, through the edge's own error mapping. The two traps word their detail differently
// (the runner's "script stack limit exceeded", the host's `StackOverflow` mapping "memory limit exceeded"), so
// asserting the runner's detail is what shows, on each backend, that its limit bound first.

#[derive(Clone, Copy, Debug)]
enum Be {
    InProc,
    Proc,
}

fn rig(be: Be) -> Option<(Arc<dyn Executor>, tempfile::TempDir)> {
    let runner = runner_bytes()?;
    let dir = tempfile::tempdir().expect("tempdir");
    let store: Arc<dyn Store> = Arc::new(FsStore::open(crate::store::fs_store_root(dir.path())).expect("store"));
    store.page_token_key(&[7u8; 32]).expect("page-token key");
    let inner = WasmtimeExecutor::new(store).expect("executor");
    inner.register_script_runtime("text/javascript", &runner).expect("register the runner");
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
    Some((exec, dir))
}

fn opts() -> DeployOptions {
    DeployOptions {
        http: None,
        kind: VerbKind::Function,
        limits: Limits { wall_clock_ms: 30_000, ..Limits::default() },
        allowed_calls: HashSet::new(),
        source_media_type: "text/javascript".to_string(),
        policy: Policy::default_for("alice"),
        grant_compose: false,
        grant_data: false,
        grant_event: false,
        grant_llm: false,
        produces: None,
        runs_as_owner: false,
        invoker_grant: false,
        paused: false,
        deployed_by: None,
        description: None,
        requires: Vec::new(),
        schemas: Default::default(),
        stamp: Default::default(),
    }
}

fn deploy(exec: &Arc<dyn Executor>, route: &str, src: &str) {
    exec.deploy_source(route, src.as_bytes(), opts()).unwrap_or_else(|e| panic!("deploy {route}: {e:?}"));
}

fn call(exec: &Arc<dyn Executor>, route: &str) -> std::result::Result<Vec<u8>, (u16, String, String)> {
    exec.invoke(route, Some(VerbKind::Function), &who(), Vec::new()).map_err(|e| {
        let (s, c, d, _) = crate::wasm_exec::http_isolation_tests::served(e);
        (s, c, d)
    })
}

fn overflow_answers_memory_limit_and_the_host_serves_on(src: &str, what: &str) {
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(be) else { return };
        deploy(&exec, "jso:over", src);
        deploy(&exec, "jso:ok", OK);
        let (status, code, detail) =
            call(&exec, "jso:over").expect_err(&format!("[{be:?}] {what}: unbounded recursion cannot succeed"));
        assert_eq!((status, code.as_str(), detail.as_str()), (507, "memory-limit", RUNNER_DETAIL), "[{be:?}] {what}");
        assert_eq!(call(&exec, "jso:ok").as_deref(), Ok(&b"fine"[..]), "[{be:?}] {what}: the host keeps serving");
    }
}

#[test]
fn plain_recursion_is_the_runners_memory_limit_on_both_backends() {
    overflow_answers_memory_limit_and_the_host_serves_on(PLAIN, "plain recursion");
}

#[test]
fn a_try_catch_around_the_recursion_is_memory_limit_on_both_backends() {
    overflow_answers_memory_limit_and_the_host_serves_on(CAUGHT, "try/catch");
}

#[test]
fn a_caught_overflow_then_a_deep_stringify_is_memory_limit_on_both_backends() {
    overflow_answers_memory_limit_and_the_host_serves_on(THEN_DEEP, "caught overflow then JSON.stringify");
}

// The runner directly under a chosen engine: the default 1 MiB ceiling, and a much larger one.

type Outcome = std::result::Result<Vec<u8>, InvokeError>;

/// Run `script` (mode 0x01 frame) on a fresh instance of the runner under `engine`, on a thread whose
/// native stack holds the engine's wasm stack ceiling.
fn run_under(max_wasm_stack: usize, script: &'static str) -> Option<Outcome> {
    let runner = runner_bytes()?;
    let t = std::thread::Builder::new()
        .stack_size(max_wasm_stack + 64 * MIB)
        .spawn(move || {
            let mut config = lifecycle::engine_config();
            config.max_wasm_stack(max_wasm_stack);
            config.async_stack_size(max_wasm_stack.max(2 * MIB));
            let engine = Engine::new(&config).expect("engine");
            let linker = build_linker(&engine).expect("linker");
            let (component, _) =
                crate::compile_cache::load_component(None, &engine, &runner).expect("the runner is a component");
            let ip = linker.instantiate_pre(&component).expect("the host defines every import the runner uses");
            let pre: VerbPre = Arc::new(
                PluginObjectComposeEventLlmHttpHandlerPre::new(ip).expect("the runner implements the verb world"),
            );
            let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
            let fuel = 100_000_000_000;
            let mut state = super::store_read_fault_tests::frame(&exec, "alice");
            state.wasi = clocks::verb_wasi_ctx(&crate::wasi_limits::WasiLimits::default());
            state.pool = Arc::new(AtomicU64::new(fuel));
            let payload = frame::frame(frame::FRAME_RUN, script.as_bytes(), b"");
            instantiate_and_call(&engine, &pre, state, 3_000, 10, fuel, payload).0
        })
        .expect("spawn");
    Some(t.join().expect("the engine thread did not crash"))
}

fn assert_runner_memory_limit(r: &Outcome, what: &str) {
    match r {
        Err(InvokeError::Guest { code, message }) => {
            assert_eq!(code, "memory-limit", "{what}: {message}");
            assert_eq!(message, RUNNER_DETAIL, "{what}: the runner's own detail, not the host trap's");
        }
        other => panic!("{what}: expected the runner's memory-limit, got {other:?}"),
    }
}

/// Under the host's default 1 MiB ceiling the answer is the runner's own guest error, not the
/// `Trap::StackOverflow` mapping (`InvokeError::OutOfMemory`) that only looks the same to a caller.
#[test]
fn under_the_default_ceiling_the_memory_limit_is_the_runners_not_the_hosts_trap() {
    let Some(r) = run_under(MIB, PLAIN) else { return };
    assert_runner_memory_limit(&r, "default 1 MiB wasm stack");
}

/// A native stack much larger than the shadow stack (Bun, Node with a large `--stack-size`) must not
/// change the answer: today the shadow stack runs below address 0 and the call traps.
#[test]
fn a_larger_native_wasm_stack_gives_the_same_answer() {
    for (label, src) in [("plain", PLAIN), ("try/catch", CAUGHT), ("caught then stringify", THEN_DEEP)] {
        let Some(r) = run_under(8 * MIB, src) else { return };
        assert_runner_memory_limit(&r, &format!("8 MiB wasm stack, {label}"));
    }
}

/// Control: ordinary depth runs on the larger stack too.
#[test]
fn ordinary_recursion_runs_under_the_larger_stack() {
    let Some(r) = run_under(
        8 * MIB,
        "function invoke(i){ function r(n){ return n == 0 ? 0 : 1 + r(n-1); } return String(r(200)); }",
    ) else {
        return;
    };
    assert_eq!(r.expect("depth 200 is fine"), b"200");
}

// An overflow a builtin swallows (the Promise constructor catches any exception) still ends the call
// `memory-limit`: the engine remembers it and the runner reports it whatever the script returned.
const SWALLOWED: &str = "function invoke(i){ function r(){ new Promise(r); } r(); return 'resumed'; }";

#[test]
fn an_overflow_swallowed_by_the_promise_constructor_is_the_runners_memory_limit() {
    let Some(r) = run_under(MIB, SWALLOWED) else { return };
    assert_runner_memory_limit(&r, "default 1 MiB wasm stack, swallowed overflow");
    let Some(r) = run_under(8 * MIB, SWALLOWED) else { return };
    assert_runner_memory_limit(&r, "8 MiB wasm stack, swallowed overflow");
}

// The limit must stay under Wasmtime's native 1 MiB for the shapes whose native frames are fattest per
// shadow byte: if a Wasmtime or compiler change eats the margin, the host's `Trap::StackOverflow`
// mapping answers first and these turn red (see `STACK_LIMIT_BYTES` in the runner for the depths).
const GETTER: &str = "function invoke(i){ var o = { get x(){ return this.x; } }; return String(o.x); }";
const MAP: &str = "function invoke(i){ function r(){ return [1].map(r); } return String(r()); }";

#[test]
fn getter_recursion_overflows_in_the_runner_before_wasmtimes_native_stack() {
    let Some(r) = run_under(MIB, GETTER) else { return };
    assert_runner_memory_limit(&r, "getter recursion, default 1 MiB wasm stack");
}

#[test]
fn array_map_recursion_overflows_in_the_runner_before_wasmtimes_native_stack() {
    let Some(r) = run_under(MIB, MAP) else { return };
    assert_runner_memory_limit(&r, "[1].map recursion, default 1 MiB wasm stack");
}

// The swallowing builtin on both backends: the overflow ends the call `memory-limit` with the runner's detail.
#[test]
fn a_swallowed_overflow_is_memory_limit_on_both_backends() {
    overflow_answers_memory_limit_and_the_host_serves_on(SWALLOWED, "swallowed by the Promise constructor");
}

// A C builtin with small shadow frames can still reach the embedder's native limit before the runner's: a
// `JSON.parse` nested 8000 deep under the default 1 MiB ceiling ends in the host's `StackOverflow` mapping. The
// answer is still `memory-limit` to a caller; this pins where it comes from, so a change in either limit shows.
#[test]
fn a_deep_json_parse_under_the_default_ceiling_reaches_the_hosts_trap() {
    let Some(r) = run_under(MIB, "function invoke(i){ JSON.parse('['.repeat(8000)); return 'x'; }") else { return };
    assert!(matches!(r, Err(InvokeError::OutOfMemory)), "expected the host's stack-overflow mapping, got {r:?}");
}

// A source nested deeper than the parser can follow overflows while compiling; the deploy refuses it as
// `InvalidSource` (422 `invalid-source`), not a trap, on both backends. The detail's wording varies with which
// limit the parser reaches first, so it is not pinned.
#[test]
fn a_source_nested_deeper_than_the_parser_can_follow_is_refused_at_deploy_on_both_backends() {
    let src = format!("function invoke(i){{ return {}1{}; }}", "(".repeat(100_000), ")".repeat(100_000));
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(be) else { return };
        let r = exec.deploy_source("jso:deep", src.as_bytes(), opts());
        match r {
            Err(DeployError::InvalidSource(m)) => assert!(!m.is_empty(), "[{be:?}] the refusal carries a detail"),
            other => panic!("[{be:?}] expected InvalidSource, got {:?}", other.err()),
        }
    }
}

// Nested blocks reach the runner's own stack check before the host's trap, so the runner answers `memory-limit`
// at validation; that is still the source's fault (422 `invalid-source`), not a server error.
#[test]
fn a_parse_overflow_the_runner_reports_is_invalid_source_on_both_backends() {
    let src = format!("function invoke(i){{ {}{} return 1; }}", "{".repeat(3000), "}".repeat(3000));
    for be in [Be::InProc, Be::Proc] {
        let Some((exec, _dir)) = rig(be) else { return };
        match exec.deploy_source("jso:blocks", src.as_bytes(), opts()) {
            Err(DeployError::InvalidSource(m)) => {
                assert_eq!(m, format!("source rejected during validation: {RUNNER_DETAIL}"), "[{be:?}]");
            }
            other => panic!("[{be:?}] expected InvalidSource, got {:?}", other.err().map(|e| e.to_string())),
        }
        let gone = call(&exec, "jso:blocks").expect_err("a refused deploy stores nothing");
        assert_eq!(gone.0, 404, "[{be:?}] {gone:?}");
        deploy(&exec, "jso:ok", OK);
        assert_eq!(call(&exec, "jso:ok").as_deref(), Ok(&b"fine"[..]), "[{be:?}] the host keeps deploying");
    }
}
