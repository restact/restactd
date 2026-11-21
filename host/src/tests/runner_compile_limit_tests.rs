//! A trusted runner that fails to compile at boot because of the compile limit says so on the boot line: the
//! tier, the limit that was hit with its value, and `RESTACT_COMPILE_CPU_SECONDS`. The tier stays off. Any other
//! register failure keeps a line that does not blame the limit.
//!
//! The parent does the boot compile under both executor backends (a worker never compiles), so each cell runs
//! once on the in-process executor and once on the `ProcessExecutor` that wraps it.
//!
//! Run with `cargo test -p restactd --lib runner_compile_limit`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tracing_subscriber::layer::SubscriberExt as _;

use crate::compile_cache::sched::Scheduler;
use crate::compile_child::{ChildConfig, CompileMode};
use crate::executors::Executor;
use crate::process_exec::ProcessExecutor;
use crate::store::MemStore;
use crate::tests::compile_deploy_tests::script;
use crate::wasm_exec::WasmtimeExecutor;

#[derive(Clone, Copy, Debug)]
enum Backend {
    InProcess,
    Process,
}

#[derive(Clone, Copy, Debug)]
enum Tier {
    Js,
    Py,
}

impl Tier {
    fn media(self) -> &'static str {
        match self {
            Tier::Js => "text/javascript",
            Tier::Py => "text/x-python",
        }
    }

    /// Either of the names the boot uses for the tier (`JS` in the runner lines, `JavaScript` in the tier ones).
    fn names(self) -> &'static [&'static str] {
        match self {
            Tier::Js => &["JS", "JavaScript"],
            Tier::Py => &["Python"],
        }
    }

    fn runner(self) -> Option<PathBuf> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let p = match self {
            Tier::Js => root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm"),
            Tier::Py => root.join("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm"),
        };
        if p.exists() {
            return Some(p);
        }
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but the runner is not built ({})", p.display());
        }
        eprintln!("SKIP: the runner is not built ({})", p.display());
        None
    }
}

/// A child that never answers, so the wall backstop is what ends it.
fn silent_child(dir: &Path) -> PathBuf {
    let exe = dir.join("silent.sh");
    script(&exe, "#!/bin/sh\nexec sleep 30\n");
    exe
}

/// What a boot of `tier` from `file` printed on the boot target, and whether the tier ended up registered.
///
/// `wall_backstop` replaces the derived wall stop (twice the CPU limit plus a second) so a cell that targets the CPU
/// limit is not raced by it on a loaded box; `None` keeps the derived one.
async fn boot(backend: Backend, child: fn(&Path) -> PathBuf, cpu_seconds: u32, wall_backstop: Option<Duration>, tier: Tier, file: &Path) -> (Vec<String>, bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut inner = WasmtimeExecutor::new_with_compile_cache(Arc::new(MemStore::new()), None).expect("executor");
    let mut cfg = ChildConfig::new(child(dir.path())).memory_mb(1024).cpu_seconds(cpu_seconds).deadline(Duration::from_secs(120));
    if let Some(w) = wall_backstop {
        cfg = cfg.wall_backstop(w);
    }
    inner.set_compile_mode(CompileMode::Child(cfg));
    inner.set_compile_scheduler(Scheduler::new(1, cpu_seconds));
    let exec: Arc<dyn Executor> = match backend {
        Backend::InProcess => Arc::new(inner),
        Backend::Process => {
            let mut pe = ProcessExecutor::new(inner, Some(dir.path().to_str().unwrap().to_string())).unwrap();
            pe.set_confinement(None);
            Arc::new(pe)
        }
    };
    let st = crate::tests::http_tests::mk_state(exec, None, Default::default());
    let layer = crate::telemetry::test_capture::CaptureLayer::new();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
    tracing::callsite::rebuild_interest_cache();
    let path = file.to_str().unwrap();
    match tier {
        Tier::Js => crate::bootstrap::bootstrap_js_runner(&st, path),
        Tier::Py => crate::bootstrap::bootstrap_py_runner(&st, path),
    }
    drop(guard);
    let lines = layer
        .events()
        .into_iter()
        .filter(|e| e.target == crate::telemetry::facade::TARGET_BOOT)
        .map(|e| e.fields.get("message").cloned().unwrap_or_default())
        .collect();
    (lines, st.exec.script_languages().iter().any(|l| l == tier.media()))
}

fn real_child(_dir: &Path) -> PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds")
}

/// The line says what the operator loses: the tier is off. The generic register line (`{e}` of the executor)
/// names neither the tier nor its state.
fn assert_tier_off_wording(who: &str, line: &str) {
    assert!(
        line.contains("tier") && ["off", "disabled", "withdrawn"].iter().any(|w| line.contains(w)),
        "{who}: the line says the tier is off: {line}"
    );
}

/// The one boot line about a failed register, so an assertion names it on failure.
fn register_line(lines: &[String]) -> &str {
    let mut it = lines.iter().filter(|l| l.contains("could not register") || l.contains("RESTACT_COMPILE_CPU_SECONDS"));
    let first = it.next().unwrap_or_else(|| panic!("no boot line about the failed register: {lines:?}"));
    first
}

async fn cpu_limit_cell(backend: Backend, tier: Tier) {
    let Some(runner) = tier.runner() else { return };
    // A debug build compiles a runner for far longer than one CPU second, the floor of the limit.
    let (lines, on) = boot(backend, real_child, 1, Some(Duration::from_secs(100)), tier, &runner).await;
    assert!(!on, "{backend:?} {tier:?}: the tier stays off when its runner cannot be compiled: {lines:?}");
    let line = register_line(&lines);
    assert!(tier.names().iter().any(|n| line.contains(n)), "{backend:?} {tier:?}: the line names the tier: {line}");
    assert_tier_off_wording(&format!("{backend:?} {tier:?}"), line);
    assert!(line.contains("RESTACT_COMPILE_CPU_SECONDS"), "{backend:?} {tier:?}: the line names the variable: {line}");
    assert!(line.contains('1'), "{backend:?} {tier:?}: the line carries the limit's value: {line}");
    // Each limit has its own wording: the CPU line never claims the wall-clock stop.
    assert!(!line.to_lowercase().contains("wall"), "{backend:?} {tier:?}: the CPU limit is not described as the wall stop: {line}");
    assert_eq!(lines.iter().filter(|l| l.contains("RESTACT_COMPILE_CPU_SECONDS")).count(), 1, "{backend:?} {tier:?}: one line, not several: {lines:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_js_runner_over_the_compile_cpu_limit_names_the_limit_at_boot_in_process() {
    cpu_limit_cell(Backend::InProcess, Tier::Js).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_js_runner_over_the_compile_cpu_limit_names_the_limit_at_boot_under_isolation() {
    cpu_limit_cell(Backend::Process, Tier::Js).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_python_runner_over_the_compile_cpu_limit_names_the_limit_at_boot_in_process() {
    cpu_limit_cell(Backend::InProcess, Tier::Py).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_python_runner_over_the_compile_cpu_limit_names_the_limit_at_boot_under_isolation() {
    cpu_limit_cell(Backend::Process, Tier::Py).await;
}

async fn wall_stop_cell(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("runner.wasm");
    std::fs::write(&file, crate::tests::link_at_deploy_tests::verb_component("")).unwrap();
    // The child never answers; with a 1 s CPU limit its wall stop is 2 x 1 + 1 = 3 s.
    let (lines, on) = boot(backend, silent_child, 1, None, Tier::Js, &file).await;
    assert!(!on, "{backend:?}: the tier stays off: {lines:?}");
    let line = register_line(&lines);
    assert!(Tier::Js.names().iter().any(|n| line.contains(n)), "{backend:?}: the line names the tier: {line}");
    assert_tier_off_wording(&format!("{backend:?}"), line);
    assert!(line.contains("RESTACT_COMPILE_CPU_SECONDS"), "{backend:?}: the line names the variable: {line}");
    assert!(line.to_lowercase().contains("wall"), "{backend:?}: the line says the wall-clock stop was what ended it: {line}");
    assert!(!line.contains("more CPU time"), "{backend:?}: the wall stop is not described as the CPU limit: {line}");
    assert!(line.contains('3'), "{backend:?}: the line carries the wall stop's value in seconds: {line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_stopped_at_the_compile_wall_clock_names_the_stop_at_boot_in_process() {
    wall_stop_cell(Backend::InProcess).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_stopped_at_the_compile_wall_clock_names_the_stop_at_boot_under_isolation() {
    wall_stop_cell(Backend::Process).await;
}

async fn corrupt_cell(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("runner.wasm");
    std::fs::write(&file, b"this is not a wasm component").unwrap();
    let (lines, on) = boot(backend, real_child, 1, None, Tier::Js, &file).await;
    assert!(!on, "{backend:?}: the tier stays off: {lines:?}");
    let line = register_line(&lines);
    assert!(line.contains("could not register"), "{backend:?}: a non-limit failure keeps its own line: {line}");
    assert!(
        !lines.iter().any(|l| l.contains("RESTACT_COMPILE_CPU_SECONDS")),
        "{backend:?}: a corrupt runner is not blamed on the compile limit: {lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_runner_does_not_blame_the_compile_limit_in_process() {
    corrupt_cell(Backend::InProcess).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_corrupt_runner_does_not_blame_the_compile_limit_under_isolation() {
    corrupt_cell(Backend::Process).await;
}
