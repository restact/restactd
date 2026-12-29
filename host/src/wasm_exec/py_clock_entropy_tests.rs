//! A Python verb reads the guest's WASI wall clock and entropy, as a JavaScript verb does (restactd#2199). These run the
//! built py-runner under the guest context restactd builds, so they need `scripts/build-py-runner.sh`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use crate::store::MemStore;

/// Run the built Python runner with `wasi` as its guest context and return the invocation result.
/// None when the runner is not built (the caller skips through `require_artifact`).
fn run_runner(wasi: WasiCtx, script: &str) -> Option<std::result::Result<Vec<u8>, InvokeError>> {
    let py = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    let Ok(runner) = std::fs::read(py) else {
        crate::tests::require_artifact::missing(crate::tests::require_artifact::Artifact::Py, "py_runner.wasm");
        return None;
    };
    let (_store, exec) = super::store_read_fault_tests::setup_on(Arc::new(MemStore::new()));
    let sha = exec.register_script_runtime("text/x-python", &runner).expect("register py runner");
    let ctx = exec.ctx();
    let pre = ctx.pre_for_sha(&sha).expect("pre-instantiate the runner");
    let mut state = super::store_read_fault_tests::frame(&exec, "alice");
    state.wasi = wasi;
    let fuel = 100_000_000_000;
    state.pool = Arc::new(AtomicU64::new(fuel));
    let payload = frame::frame(frame::FRAME_RUN, script.as_bytes(), b"");
    let deadline = (30_000 / ctx.tick_ms).max(1);
    let (r, _store, _) = instantiate_and_call(&ctx.engine, &pre, state, deadline, ctx.tick_ms, fuel, payload);
    Some(r)
}

fn limits() -> crate::wasi_limits::WasiLimits {
    crate::wasi_limits::WasiLimits::default()
}

fn text(r: std::result::Result<Vec<u8>, InvokeError>) -> String {
    String::from_utf8(r.expect("the call must succeed")).unwrap()
}

/// `time.time()` and `datetime.datetime.now()` read the host's coarse wall clock.
#[test]
fn a_python_verb_reads_the_wall_clock() {
    let src = "import time, datetime\ndef invoke(i):\n    floored = all(time.time_ns() % 1000000 == 0 for _ in range(5))\n    return str(time.time()) + ' ' + str(datetime.datetime.now().year) + ' ' + str(floored)\n";
    let Some(r) = run_runner(clocks::verb_wasi_ctx(&limits()), src) else { return };
    let out = text(r);
    let mut fields = out.split(' ');
    let (secs, year, floored) = (fields.next().unwrap(), fields.next().unwrap(), fields.next().unwrap());
    // The coarse WASI clock is the mitigation that lets a verb read the time at all (ADR-0018).
    assert_eq!(floored, "True", "the clock must read the 1 ms WASI floor");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let secs: f64 = secs.parse().unwrap();
    assert!((secs - now).abs() < 120.0, "time.time() {secs} is not the host clock's {now}");
    assert!(year.parse::<i32>().unwrap() >= 2026, "{year}");
}

/// Unseeded `random` runs under the smallest random cap boot accepts (256 bytes), and two production instances draw
/// different values: the state is fresh per call.
#[test]
fn unseeded_random_runs_at_the_smallest_cap_and_is_fresh_per_call() {
    let src = "import random\ndef invoke(i):\n    return str(random.random()) + str(random.Random().getrandbits(64))\n";
    let at_floor = crate::wasi_limits::WasiLimits { random_bytes: 256, ..limits() };
    let Some(r) = run_runner(clocks::verb_wasi_ctx(&at_floor), src) else { return };
    let a = text(r);
    let b = text(run_runner(clocks::verb_wasi_ctx(&limits()), src).expect("second run"));
    assert_ne!(a, b, "two calls must not share an unseeded state");
}
