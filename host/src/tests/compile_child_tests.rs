//! The compile child (ADR-0164): an untrusted component is compiled in a re-executed copy of the host
//! binary under an OS memory ceiling and a CPU limit, and the parent opens only what that child sealed.
//!
//! These tests name an API that does not exist yet, so the lib's test build is compile-red until it does.
//! The names, fixed here (the implementer may add fields and methods, never rename these):
//!
//! `crate::wasm_exec::CompileLimits` (`Default`; fields `memory_mb: u64`, `cpu_seconds: u32`, `concurrency: u32`,
//! `allow_unenforced: bool`) with `CompileLimits::parse(lookup: impl Fn(&str) -> Option<String>) ->
//! Result<CompileLimits, String>` (`Err` is the fatal boot text).
//!
//! `crate::compile_child` (module `host/src/compile_child.rs`, or a directory of the same name):
//! - `Class { Ok, Refused, Memory, Cpu, Deadline, Busy, OomKilled, Crash }` with `deploy_status() -> u16` and
//!   `lazy_status() -> u16`; `Refusal { Count, Construct, Engine, Artifact, Memory }`;
//!   `KillReason { Deadline, WallBackstop, Cancelled }`;
//!   `FrameState { None, Malformed, Ok(Vec<u8>), Refused(Refusal, String) }`;
//!   `classify(ExitStatus, Option<KillReason>, &FrameState) -> Class`.
//! - the driver: `drive(Command, &[u8], DriveOptions) -> Driven`. It sets stdin and stdout to pipes and stderr to
//!   null itself and leaves the environment and arguments alone. `DriveOptions::new(deadline: Duration,
//!   cpu_seconds: u32, artifact_cap: u64)` with public fields `cancel: Arc<AtomicBool>`, `lease: Option<Box<dyn
//!   Any + Send>>` (dropped after the reap), `pid_sink: Option<Arc<AtomicU32>>` (set right after the spawn) and,
//!   under `cfg(test)`, `panic_after_spawn: Option<StartCheck>` (`Arc<dyn Fn(u32) -> bool + Send + Sync>`, given the
//!   child's pid). `Driven { status: Option<ExitStatus>, kill: Option<KillReason>, frame: FrameState, pid:
//!   Option<u32> }` with `class() -> Class`.
//!   `write_ok_header(&mut impl Write, declared_len: u64)` writes an ok frame's header and nothing after it.
//! - the real child: `CompileMode { InProcess, Child(ChildConfig) }`; `ChildConfig::new(exe: PathBuf)` with consuming
//!   setters `memory_mb`, `cpu_seconds`, `artifact_cap`, `parallel`, `count_limit(Option<usize>)`, `deadline`;
//!   `CompileFailure { class: Class, reason: Option<Refusal>, detail: String }`;
//!   `child_engine(parallel: bool) -> anyhow::Result<Engine>`; `uncounted_mapping(maps: &str) -> Option<String>`.
//! - the probe: `ProbeMode { Loose, Tight }`, `probe(exe: &Path, ProbeMode) -> Result<ProbeReport, ProbeError>`,
//!   `ProbeReport` (`Default`; `reserve_ok`, `main_thread_ok`, `second_thread_ok: bool`, `dumpable: u8`,
//!   `oom_score_adj: i32`, `rlimit_core: u64`, `baseline_kib: u64`, `fingerprint: Option<Fingerprint>`, `reserve_growth_kib`,
//!   `main_thread_growth_kib`, `second_thread_growth_kib: u64`, `second_thread_spawn_failed`, `measurement_unavailable: bool`,
//!   `second_thread_spawn_errno: i32`), and `PROBE_PROVEN_KIB`, the growth that proves one allocation was made,
//!   `ProbeError::NoAnswer(String)`.
//!
//! `crate::compile_cache::load_component_with(&CompileMode, Option<&CompileCache>, &Engine, &[u8]) ->
//! Result<Component, CompileFailure>` and `crate::compile_cache::MAX_ENTRY_BYTES` (`pub(crate)`).
//!
//! `crate::boot::decide_compile_probe(loose: Result<ProbeReport, ProbeError>, tight: Result<ProbeReport,
//! ProbeError>, allow_unenforced: bool, platform: Platform, parent: &Fingerprint) -> ProbeDecision`, with
//! `Platform { Linux, MacOs }`, `ProbeCheck { NotEnforced, CouldNotCommit, Fingerprint, NoAnswer, BrokenProbe }` (`Display`:
//! "not enforced", "could not commit", "fingerprint", "no answer", "broken probe") and `ProbeDecision { Boot { note: Option<String> },
//! BootUnenforced { check, warning: String, boot_line: String }, Refuse { check, text: String } }`.
//!
//! Run with `cargo test -p restactd --lib compile_child`.
#![allow(clippy::disallowed_methods)] // test code compiles fixtures directly (ADR-0119 D1 pins production code)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::any::Any;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use restact_cwasm::Fingerprint;
use wasmtime::component::Component;
use wasmtime::Engine;

use crate::boot::{decide_compile_probe, Platform, ProbeCheck, ProbeDecision};
use crate::compile_cache::{load_component_with, CompileCache, CompileCacheConfig};
use crate::compile_child::{
    classify, drive, parse_vm_data_kib, uncounted_mapping, write_ok_header, ChildConfig, Class, CompileFailure,
    CompileMode, DriveOptions, FrameState, KillReason, ProbeError, ProbeReport, Refusal, PROBE_PROVEN_KIB,
};
use crate::store::MemStore;
use crate::wasm_exec::{CompileLimits, WasmtimeExecutor};

// ---------------------------------------------------------------- fixtures

const MIB: u64 = 1 << 20;

/// A valid component with one import, so a round trip can compare import names.
fn tiny() -> Vec<u8> {
    wat::parse_str(
        r#"(component
            (import "restact:test/host" (instance $h (export "ping" (func))))
            (core module $m (func (export "f")))
            (core instance $i (instantiate $m))
            (func (export "run") (canon lift (core func $i "f"))))"#,
    )
    .expect("wat")
}

fn parent_engine() -> Engine {
    let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("executor");
    exec.compile(&tiny()).expect("the parent compiles in-process").engine().clone()
}

fn child_exe() -> PathBuf {
    crate::tests::delegation_stamp_tests::host_binary().expect("the restactd binary builds; a child test never skips")
}

fn child_mode(cfg: impl FnOnce(ChildConfig) -> ChildConfig) -> CompileMode {
    CompileMode::Child(cfg(ChildConfig::new(child_exe())))
}

fn cache_in(dir: &Path) -> CompileCacheConfig {
    let root = dir.join("cc");
    let lookup = move |k: &str| (k == "RESTACT_COMPILE_CACHE_DIR").then(|| root.to_string_lossy().into_owned());
    CompileCacheConfig::resolve(lookup).expect("not fatal").expect("a fresh private root enables the cache")
}

/// Every sealed entry under the cache root.
fn cwasm_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "cwasm") {
                out.push(p);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

fn import_names(c: &Component, engine: &Engine) -> Vec<String> {
    c.component_type().imports(engine).map(|(n, _)| n.to_string()).collect()
}

fn failure(r: Result<(Component, crate::wasm_exec::component_charge::Census), CompileFailure>) -> CompileFailure {
    match r {
        Ok(_) => panic!("the compile was expected to fail"),
        Err(f) => f,
    }
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| m.get(k).cloned()
}

// ------------------------------------------------------------------ U1: parse

fn compile_child_limits_default_to_the_documented_values() {
    let l = CompileLimits::parse(env_of(&[])).expect("no variable set");
    assert_eq!((l.memory_mb, l.cpu_seconds, l.concurrency, l.allow_unenforced), (1024, 30, 1, false));
}

fn compile_child_limits_accept_both_ends_of_each_range() {
    for (var, lo, hi) in [
        ("RESTACT_COMPILE_MAX_MEMORY_MB", "128", "65536"),
        ("RESTACT_COMPILE_CPU_SECONDS", "1", "600"),
        ("RESTACT_COMPILE_CONCURRENCY", "1", "64"),
    ] {
        for v in [lo, hi] {
            let l = CompileLimits::parse(env_of(&[(var, v)])).unwrap_or_else(|e| panic!("{var}={v} must parse: {e}"));
            let got = match var {
                "RESTACT_COMPILE_MAX_MEMORY_MB" => l.memory_mb,
                "RESTACT_COMPILE_CPU_SECONDS" => u64::from(l.cpu_seconds),
                _ => u64::from(l.concurrency),
            };
            assert_eq!(got.to_string(), v, "{var}");
        }
    }
}

fn compile_child_limits_refuse_out_of_range_and_malformed_values_naming_the_variable() {
    let bad: &[(&str, &[&str])] = &[
        ("RESTACT_COMPILE_MAX_MEMORY_MB", &["127", "65537", "0", "-1", "abc", "1.5", "off", ""]),
        ("RESTACT_COMPILE_CPU_SECONDS", &["0", "601", "-1", "abc", "off", ""]),
        ("RESTACT_COMPILE_CONCURRENCY", &["0", "65", "-1", "abc", "off", ""]),
    ];
    for (var, values) in bad {
        for v in *values {
            let e = CompileLimits::parse(env_of(&[(var, v)])).expect_err(&format!("{var}={v:?} must be refused"));
            assert!(e.contains(var), "the refusal for {var}={v:?} names the variable: {e}");
        }
    }
}

fn compile_child_allow_unenforced_parses_like_the_plaintext_opt_out() {
    let var = "RESTACT_COMPILE_ALLOW_UNENFORCED";
    for on in ["1", "true", "on", "yes", " TRUE ", "Yes", "ON"] {
        assert!(CompileLimits::parse(env_of(&[(var, on)])).expect(on).allow_unenforced, "{on:?} sets it");
    }
    for off in ["0", "false", "off", "no", " Off ", "NO"] {
        assert!(!CompileLimits::parse(env_of(&[(var, off)])).expect(off).allow_unenforced, "{off:?} leaves it off");
    }
    assert!(!CompileLimits::parse(env_of(&[])).expect("unset").allow_unenforced);
    for bad in ["maybe", "", "2", "enable"] {
        let e = CompileLimits::parse(env_of(&[(var, bad)])).expect_err(&format!("{bad:?} must be refused"));
        assert!(e.contains(var), "{bad:?}: {e}");
    }
}

#[test]
fn compile_child_limits_accept_refuse_allow_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_limits_default_to_the_documented_values,
        compile_child_limits_accept_both_ends_of_each_range,
        compile_child_limits_refuse_out_of_range_and_malformed_values_naming_the_variable,
        compile_child_allow_unenforced_parses_like_the_plaintext_opt_out,
    );
}

// ------------------------------------------------------------- U2: fingerprint

fn compile_child_engines_have_the_parents_fingerprint_and_the_one_dense_image_guarantee() {
    let parent = parent_engine();
    let serial = crate::compile_child::child_engine(false).expect("child engine");
    let parallel = crate::compile_child::child_engine(true).expect("parallel child engine");
    let want = Fingerprint::of(&parent);
    assert_eq!(Fingerprint::of(&serial), want, "an artifact the child seals must open in the parent");
    assert_eq!(Fingerprint::of(&parallel), want);
    for (who, e) in [("parent", &parent), ("child", &serial), ("parallel child", &parallel)] {
        assert_eq!(e.get_memory_guaranteed_dense_image_size(), MIB, "{who}: one Config function sets 1 MiB");
    }
}

// ----------------------------------------------------------- U3: classification

fn exited(code: i32) -> ExitStatus {
    ExitStatus::from_raw(code << 8)
}

fn signaled(sig: i32) -> ExitStatus {
    ExitStatus::from_raw(sig)
}

fn compile_child_classification_follows_the_table_row_by_row() {
    const SIGABRT: i32 = 6;
    const SIGSEGV: i32 = 11;
    const SIGKILL: i32 = 9;
    const SIGXCPU: i32 = 24;
    let ok = FrameState::Ok(Vec::new());
    let refused = |r| FrameState::Refused(r, "detail".to_string());
    let none = FrameState::None;

    // (status, kill, frame, class)
    let rows: Vec<(ExitStatus, Option<KillReason>, FrameState, Class)> = vec![
        (exited(0), None, ok.clone(), Class::Ok),
        (exited(0), None, refused(Refusal::Count), Class::Refused),
        (exited(0), None, refused(Refusal::Construct), Class::Refused),
        (exited(0), None, refused(Refusal::Engine), Class::Refused),
        (exited(0), None, refused(Refusal::Artifact), Class::Refused),
        (exited(0), None, refused(Refusal::Memory), Class::Memory),
        (signaled(SIGABRT), None, none.clone(), Class::Memory),
        (signaled(SIGXCPU), None, none.clone(), Class::Cpu),
        (signaled(SIGKILL), Some(KillReason::Deadline), none.clone(), Class::Deadline),
        (signaled(SIGKILL), Some(KillReason::WallBackstop), none.clone(), Class::Busy),
        (exited(3), None, none.clone(), Class::Busy),
        (signaled(SIGKILL), None, none.clone(), Class::OomKilled),
        (exited(4), None, none.clone(), Class::Crash),
        (exited(5), None, none.clone(), Class::Crash),
        (exited(6), None, none.clone(), Class::Crash),
        (exited(7), None, none.clone(), Class::Crash),
        (exited(1), None, none.clone(), Class::Crash),
        (exited(101), None, none.clone(), Class::Crash),
        (signaled(SIGSEGV), None, none.clone(), Class::Crash),
        (exited(0), None, FrameState::Malformed, Class::Crash),
        (exited(0), None, none.clone(), Class::Crash),
    ];
    for (status, kill, frame, want) in rows {
        assert_eq!(classify(status, kill, &frame), want, "status {status:?}, kill {kill:?}, frame {frame:?}");
    }
}

/// A child that sealed an ok frame but exited non-zero, or was killed after writing it, is not trusted.
fn compile_child_an_ok_frame_does_not_rescue_a_bad_exit() {
    let ok = FrameState::Ok(Vec::new());
    assert_eq!(classify(exited(6), None, &ok), Class::Crash);
    assert_eq!(classify(signaled(11), None, &ok), Class::Crash);
}

fn compile_child_classes_map_to_the_documented_http_statuses() {
    let deploy = [
        (Class::Refused, 400),
        (Class::Memory, 400),
        (Class::Cpu, 400),
        (Class::Deadline, 504),
        (Class::Busy, 503),
        (Class::OomKilled, 503),
        (Class::Crash, 500),
    ];
    for (c, s) in deploy {
        assert_eq!(c.deploy_status(), s, "deploy {c:?}");
    }
    let lazy = [
        (Class::Refused, 500),
        (Class::Memory, 500),
        (Class::Cpu, 503),
        (Class::Deadline, 504),
        (Class::Busy, 503),
        (Class::OomKilled, 503),
        (Class::Crash, 500),
    ];
    for (c, s) in lazy {
        assert_eq!(c.lazy_status(), s, "lazy {c:?}");
    }
}

#[test]
fn compile_child_engines_classification_frame_classes_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_engines_have_the_parents_fingerprint_and_the_one_dense_image_guarantee,
        compile_child_classification_follows_the_table_row_by_row,
        compile_child_an_ok_frame_does_not_rescue_a_bad_exit,
        compile_child_classes_map_to_the_documented_http_statuses,
    );
}

// ------------------------------------------------------------------ U4: driver

fn opts(deadline_ms: u64) -> DriveOptions {
    DriveOptions::new(Duration::from_millis(deadline_ms), 30, 64 * MIB)
}

fn sleeper() -> Command {
    let mut c = Command::new("sleep");
    c.arg("30");
    c
}

fn proc_gone(pid: u32) -> bool {
    !Path::new(&format!("/proc/{pid}")).exists()
}

/// A stub child that writes an ok header declaring `declared` bytes, then `payload` zero bytes.
fn framing_stub(declared: u64, payload: u64) -> Command {
    let mut header = Vec::new();
    write_ok_header(&mut header, declared).expect("header");
    let esc: String = header.iter().map(|b| format!("\\{b:03o}")).collect();
    let mut c = Command::new("sh");
    c.arg("-c").arg(format!("printf '{esc}'; head -c {payload} /dev/zero"));
    c
}

fn compile_child_driver_kills_and_reaps_a_child_at_its_deadline() {
    let start = Instant::now();
    let d = drive(sleeper(), b"input", opts(200));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "killed at the deadline, not at the sleep's end: {:?}",
        start.elapsed()
    );
    assert_eq!(d.kill, Some(KillReason::Deadline));
    assert_eq!(d.class(), Class::Deadline);
    let pid = d.pid.expect("the stub was spawned");
    assert!(proc_gone(pid), "the child is reaped, not left a zombie");
}

/// The child's own watchdog sits five seconds after the host's backstop, whether the backstop is derived from the CPU
/// limit or overridden.
fn compile_child_request_watchdog_is_the_backstop_plus_five_seconds() {
    // The request header: magic (6), mode (1), memory (8), CPU seconds (4), then `wall_ms` (4).
    let wall_ms = |cfg: &ChildConfig| {
        let req = crate::compile_child::compile_request(cfg, &[0u8; 32], b"");
        u32::from_le_bytes(req[19..23].try_into().unwrap())
    };
    let derived = ChildConfig::new(PathBuf::from("/nonexistent")).cpu_seconds(7);
    assert_eq!(derived.backstop(), Duration::from_secs(15), "twice the CPU limit plus a second");
    assert_eq!(u128::from(wall_ms(&derived)), (derived.backstop() + Duration::from_secs(5)).as_millis());
    let overridden =
        ChildConfig::new(PathBuf::from("/nonexistent")).cpu_seconds(7).wall_backstop(Duration::from_millis(1500));
    assert_eq!(u64::from(wall_ms(&overridden)), 6500, "the override moves the watchdog with it");
    let req = crate::compile_child::compile_request(&derived, &[0u8; 32], b"");
    assert_eq!(u32::from_le_bytes(req[15..19].try_into().unwrap()), 7, "the request carries the CPU limit");
}

/// `wall_stop` names the backstop only when the timer ended the child: a deadline, a cancel or a spawn failure
/// leaves it unset, so a boot line never calls them a wall-clock stop.
fn compile_child_driver_reports_a_wall_stop_only_when_the_backstop_timer_ended_the_child() {
    let mut o = DriveOptions::new(Duration::from_secs(60), 1, 64 * MIB);
    o.wall_backstop = Some(Duration::from_millis(300));
    let d = drive(sleeper(), b"", o);
    assert_eq!(d.kill, Some(KillReason::WallBackstop));
    assert_eq!(d.wall_stop, Some(Duration::from_millis(300)), "the backstop that fired");

    let d = drive(sleeper(), b"", opts(200));
    assert_eq!(d.kill, Some(KillReason::Deadline));
    assert_eq!(d.wall_stop, None, "a deadline kill is not a wall stop");

    let mut o = opts(10_000);
    o.cancel = Arc::new(AtomicBool::new(true));
    let d = drive(sleeper(), b"", o);
    assert_eq!(d.kill, Some(KillReason::Cancelled));
    assert_eq!(d.wall_stop, None, "a cancel is not a wall stop");

    let seams = Arc::new(crate::compile_cache::TestSeams::default());
    seams.set_spawn_errno(11);
    let mut o = opts(10_000);
    o.seams = Some(seams);
    let d = drive(sleeper(), b"", o);
    assert_eq!(d.class(), Class::Busy, "an EAGAIN spawn is busy");
    assert_eq!(d.wall_stop, None, "a spawn failure is not a wall stop");
}

fn compile_child_driver_wall_backstop_is_twice_the_cpu_limit_plus_a_second() {
    // Deadline far away: the backstop is spawn + 2 x 1 s + 1 s = 3 s.
    let mut o = DriveOptions::new(Duration::from_secs(60), 1, 64 * MIB);
    o.cancel = Arc::new(AtomicBool::new(false));
    let start = Instant::now();
    let d = drive(sleeper(), b"", o);
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(2500) && took < Duration::from_secs(6), "killed at the backstop: {took:?}");
    assert_eq!(d.kill, Some(KillReason::WallBackstop));
    assert_eq!(d.class(), Class::Busy);
    assert!(proc_gone(d.pid.expect("spawned")));
}

#[test]
fn compile_child_driver_request_reports_wall_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_driver_kills_and_reaps_a_child_at_its_deadline,
        compile_child_request_watchdog_is_the_backstop_plus_five_seconds,
        compile_child_driver_reports_a_wall_stop_only_when_the_backstop_timer_ended_the_child,
        compile_child_driver_wall_backstop_is_twice_the_cpu_limit_plus_a_second,
    );
}

fn compile_child_driver_never_reserves_a_frame_longer_than_the_cap() {
    let mut o = opts(10_000);
    o.artifact_cap = MIB;
    // A header declaring 1 TiB and nothing after it: reserving it would fail as `busy`; refusing it is a crash.
    let d = drive(framing_stub(1 << 40, 0), b"", o);
    assert_eq!(d.class(), Class::Crash, "an over-long declared length is a protocol violation: {:?}", d.frame);
    assert!(!matches!(d.frame, FrameState::Ok(_)));

    let mut o = opts(10_000);
    o.artifact_cap = MIB;
    let d = drive(framing_stub(MIB + 4096, 0), b"", o);
    assert_eq!(d.class(), Class::Crash, "a length past the cap plus the entry's header and tag is refused");
}

fn compile_child_driver_reads_a_frame_that_fills_the_pipe_while_it_polls() {
    let mut o = opts(10_000);
    o.artifact_cap = 4 * MIB;
    let start = Instant::now();
    let d = drive(framing_stub(MIB, MIB), b"", o);
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "a 1 MiB frame must not stall the poll loop: {:?}",
        start.elapsed()
    );
    match &d.frame {
        FrameState::Ok(bytes) => assert_eq!(bytes.len() as u64, MIB),
        other => panic!("expected the whole frame, got {other:?}"),
    }
    assert_eq!(d.class(), Class::Ok);
}

fn compile_child_a_declared_length_with_a_short_body_is_malformed() {
    let d = drive(framing_stub(MIB, 1024), b"", opts(10_000));
    assert_eq!(d.class(), Class::Crash, "{:?}", d.frame);
}

fn compile_child_driver_lets_the_exit_status_decide_when_the_child_never_reads_stdin() {
    // 8 MiB cannot fit the pipe, so the writer hits EPIPE once the stub has exited.
    let big = vec![0u8; 8 * MIB as usize];
    for (code, class) in [(4, Class::Crash), (5, Class::Crash), (3, Class::Busy)] {
        let mut c = Command::new("sh");
        c.arg("-c").arg(format!("exit {code}"));
        let start = Instant::now();
        let d = drive(c, &big, opts(10_000));
        assert!(start.elapsed() < Duration::from_secs(5), "the writer's EPIPE must not hang the driver");
        assert_eq!(d.status.map(|s| s.code()), Some(Some(code)), "exit {code}");
        assert_eq!(d.class(), class, "exit {code}");
        assert_eq!(d.kill, None);
    }
}

#[test]
fn compile_child_driver_reads_declared_lets_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_driver_never_reserves_a_frame_longer_than_the_cap,
        compile_child_driver_reads_a_frame_that_fills_the_pipe_while_it_polls,
        compile_child_a_declared_length_with_a_short_body_is_malformed,
        compile_child_driver_lets_the_exit_status_decide_when_the_child_never_reads_stdin,
    );
}

fn compile_child_driver_stops_on_the_cancel_flag_and_never_spawns_after_it() {
    let cancel = Arc::new(AtomicBool::new(false));
    let mut o = opts(60_000);
    o.cancel = cancel.clone();
    let flag = cancel.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let d = drive(sleeper(), b"", o);
    t.join().unwrap();
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    assert_eq!(d.kill, Some(KillReason::Cancelled));
    assert!(proc_gone(d.pid.expect("spawned before the flag was set")));

    // Set before the call: the closure checks the flag before it spawns.
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("spawned");
    let mut c = Command::new("sh");
    c.arg("-c").arg(format!("touch {}", marker.display()));
    let mut o = opts(10_000);
    o.cancel = Arc::new(AtomicBool::new(true));
    let d = drive(c, b"", o);
    assert_eq!(d.pid, None, "no child exists");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!marker.exists(), "the command never ran");
}

/// Records whether the child's `/proc` entry still existed when the slot lease was released.
struct LeaseProbe {
    pid: Arc<AtomicU32>,
    /// 0 = not dropped yet, 1 = the child was gone at release, 2 = the child still existed.
    saw: Arc<AtomicU8>,
}

impl Drop for LeaseProbe {
    fn drop(&mut self) {
        let gone = proc_gone(self.pid.load(Ordering::SeqCst));
        self.saw.store(if gone { 1 } else { 2 }, Ordering::SeqCst);
    }
}

fn probe_lease() -> (Arc<AtomicU32>, Arc<AtomicU8>, Box<dyn Any + Send>) {
    let pid = Arc::new(AtomicU32::new(0));
    let saw = Arc::new(AtomicU8::new(0));
    (pid.clone(), saw.clone(), Box::new(LeaseProbe { pid, saw }))
}

/// `Child`'s drop neither kills nor reaps, and `spawn_blocking` catches a panic on a thread that lives on,
/// so only the driver's guard stands between a panic and a live child holding a freed compile slot.
#[tokio::test]
async fn compile_child_a_panic_after_the_spawn_reaps_the_child_before_the_lease_is_released() {
    let (pid, saw, lease) = probe_lease();
    let mut o = opts(60_000);
    o.pid_sink = Some(pid.clone());
    o.lease = Some(lease);
    // This test observes only the spawn (the pid sink) and the reap, so the child counts as started at once.
    o.panic_after_spawn = Some(Arc::new(|_| true));

    let joined = tokio::task::spawn_blocking(move || drive(sleeper(), b"", o)).await;
    let err = joined.expect_err("the injected panic reaches the join");
    assert!(err.is_panic());
    let payload = err.into_panic();
    let msg = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str));
    assert_eq!(msg, Some("injected panic after the spawn"), "the injected panic, not the start bound's");

    let p = pid.load(Ordering::SeqCst);
    assert_ne!(p, 0, "the child was spawned before the panic");
    assert!(proc_gone(p), "the child was killed and reaped, not left a live process or a zombie");
    assert_eq!(saw.load(Ordering::SeqCst), 1, "the lease is released only once the child is gone");
}

fn compile_child_the_lease_is_released_after_the_reap_on_the_normal_path_too() {
    let (pid, saw, lease) = probe_lease();
    let mut o = opts(10_000);
    o.pid_sink = Some(pid);
    o.lease = Some(lease);
    let mut c = Command::new("sh");
    c.arg("-c").arg("exit 0");
    let d = drive(c, b"", o);
    assert_eq!(d.status.map(|s| s.code()), Some(Some(0)));
    assert_eq!(saw.load(Ordering::SeqCst), 1, "released after the reap, and released at all");
}

/// The guard must signal through `Child::kill` and `Child::wait`, which do nothing once the status has been
/// collected. A raw `kill(pid)` after the reap can signal an unrelated process that was handed the pid. That
/// cannot be provoked deterministically from a test (it needs a pid wrap, or a pid namespace the CI may not
/// grant), so the source is pinned instead.
fn compile_child_the_guard_signals_through_the_child_handle_never_a_raw_pid() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    let single = src.join("compile_child.rs");
    if single.is_file() {
        files.push(single);
    }
    let dir = src.join("compile_child");
    if dir.is_dir() {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            if e.path().extension().is_some_and(|x| x == "rs") {
                files.push(e.path());
            }
        }
    }
    assert!(!files.is_empty(), "host/src/compile_child.rs (or compile_child/) does not exist");
    let text: String = files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect::<Vec<_>>().join("\n");
    for raw in
        ["kill_process", "kill_process_group", "libc::kill", "process::kill", "signal::kill", "Command::new(\"kill\")"]
    {
        assert!(!text.contains(raw), "a raw-pid signal ({raw}) can hit a reused pid after the reap; use Child::kill");
    }
    assert!(
        text.contains(".kill()") && text.contains(".wait()"),
        "the driver kills and reaps through the Child handle"
    );
}

// --------------------------------------------------------- U5: real child, memory

/// One module of `n` funcref tables of 1,048,576 entries, one element each at the far end.
fn tables(n: usize) -> Vec<u8> {
    let mut w = String::from("(component (core module (func $f)\n");
    for i in 0..n {
        w += &format!("(table $t{i} 1048576 funcref) (elem (table $t{i}) (i32.const 1048575) func $f)\n");
    }
    w += "))";
    wat::parse_str(&w).expect("wat")
}

fn compile_child_a_compile_past_the_memory_ceiling_is_classed_memory_and_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let engine = parent_engine();
    let cache = CompileCache::for_engine(cfg.clone(), &engine);
    let mode = child_mode(|c| c.memory_mb(256).deadline(Duration::from_secs(60)));

    let start = Instant::now();
    let f = failure(load_component_with(&mode, Some(&cache), &engine, &tables(100)));
    assert_eq!(f.class, Class::Memory, "{f:?}");
    assert!(start.elapsed() < Duration::from_secs(10), "refused within the bound: {:?}", start.elapsed());
    assert!(cwasm_files(cfg.root()).is_empty(), "a refused compile leaves no cache entry");
}

#[test]
fn compile_child_driver_lease_guard_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_driver_stops_on_the_cancel_flag_and_never_spawns_after_it,
        compile_child_the_lease_is_released_after_the_reap_on_the_normal_path_too,
        compile_child_the_guard_signals_through_the_child_handle_never_a_raw_pid,
        compile_child_a_compile_past_the_memory_ceiling_is_classed_memory_and_writes_nothing,
    );
}

/// The same ceiling compiles an honest component, so the memory class above is the shape and not the child's
/// own baseline.
fn compile_child_an_honest_component_compiles_under_the_same_small_ceiling() {
    let engine = parent_engine();
    let mode = child_mode(|c| c.memory_mb(256));
    let (c, _) = load_component_with(&mode, None, &engine, &tiny()).unwrap_or_else(|f| panic!("{f:?}"));
    assert_eq!(import_names(&c, &engine), vec!["restact:test/host".to_string()]);
}

// ----------------------------------------------------------- U6: real child, CPU

/// `loads` values held live on the stack across `blocks` empty blocks, in one function.
fn live_values(loads: usize, blocks: usize) -> Vec<u8> {
    let mut w = String::from("(component (core module (memory 1) (func (param i32)\n");
    for _ in 0..loads {
        w += "local.get 0 i32.load\n";
    }
    for _ in 0..blocks {
        w += "block local.get 0 br_if 0 end\n";
    }
    for _ in 0..loads {
        w += "drop\n";
    }
    w += ")))";
    wat::parse_str(&w).expect("wat")
}

fn compile_child_a_compile_past_the_cpu_limit_is_classed_cpu() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let engine = parent_engine();
    let cache = CompileCache::for_engine(cfg.clone(), &engine);
    // The derived 3 s wall stop can fire before a starved child has burned 1 CPU-second, so the
    // wall stop is set past the CPU limit and the class depends on the CPU limit alone.
    let mode =
        child_mode(|c| c.cpu_seconds(1).deadline(Duration::from_secs(60)).wall_backstop(Duration::from_secs(60)));

    // About 4 CPU-seconds uncapped: well past the 1 s limit, well under the 30 s default, so a dropped limit fails.
    let wasm = live_values(5_000, 20_000);
    let f = failure(load_component_with(&mode, Some(&cache), &engine, &wasm));
    assert_eq!(f.class, Class::Cpu, "{f:?}");
    // No wall bound: Class::Cpu is SIGXCPU, which only RLIMIT_CPU sends, and a hang ends as Class::Deadline at 60 s.
    assert!(cwasm_files(cfg.root()).is_empty(), "a refused compile leaves no cache entry");

    // The same limit compiles an honest component, so the class is the shape's cost and not the child's startup.
    load_component_with(&mode, None, &engine, &tiny()).unwrap_or_else(|f| panic!("{f:?}"));
}

// -------------------------------------------------------------------- U7: probe

fn compile_child_vm_data_parser_reads_the_line_whatever_bytes_the_name_holds() {
    let mut status = b"Name:\t\xff\xfe\x80child\nUmask:\t0022\nVmData:\t  123456 kB\nVmStk:\t132 kB\n".to_vec();
    assert_eq!(parse_vm_data_kib(&status), Some(123_456));
    // The line is found wherever it sits, and the last line may be the one.
    status = b"Name:\tx\nVmData:\t7 kB\n".to_vec();
    assert_eq!(parse_vm_data_kib(&status), Some(7));
}

fn compile_child_vm_data_parser_ignores_an_unterminated_last_line() {
    // A read that stopped mid-number must not yield the digits it holds.
    assert_eq!(parse_vm_data_kib(b"Name:\tx\nVmData:\t12"), None);
    assert_eq!(parse_vm_data_kib(b"Name:\tx\nVmData:\t12 kB"), None);
    assert_eq!(parse_vm_data_kib(b"Name:\tx\nVmData:\t12 kB\nVmSt"), Some(12));
    assert_eq!(parse_vm_data_kib(b""), None);
}

#[test]
fn compile_child_honest_past_data_parser_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_an_honest_component_compiles_under_the_same_small_ceiling,
        compile_child_a_compile_past_the_cpu_limit_is_classed_cpu,
        compile_child_vm_data_parser_reads_the_line_whatever_bytes_the_name_holds,
        compile_child_vm_data_parser_ignores_an_unterminated_last_line,
    );
}

fn compile_child_vm_data_parser_refuses_a_missing_or_malformed_figure() {
    assert_eq!(parse_vm_data_kib(b"Name:\tx\nVmStk:\t132 kB\n"), None);
    assert_eq!(parse_vm_data_kib(b"VmData:\t kB\n"), None);
    assert_eq!(parse_vm_data_kib(b"VmData:\t12x kB\n"), None);
    assert_eq!(parse_vm_data_kib(b"VmData:\t99999999999999999999999 kB\n"), None);
}

#[cfg(target_os = "linux")]
mod probe_real_child {
    use super::*;
    use crate::compile_child::{probe, ProbeMode};

    fn compile_child_loose_probe_proves_the_setup_order_and_the_fingerprint() {
        let exe = child_exe();
        let start = Instant::now();
        let r = probe(&exe, ProbeMode::Loose).expect("the loose probe answers");
        assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
        assert!(r.reserve_ok && r.main_thread_ok && r.second_thread_ok, "all three allocation paths succeed: {r:?}");
        // oom_score_adj is written before dumpable drops to 0; reading both back from one child pins that order.
        assert_eq!(r.dumpable, 0, "no core dump and no same-user ptrace: {r:?}");
        assert_eq!(r.oom_score_adj, 1000, "{r:?}");
        assert_eq!(r.rlimit_core, 1, "{r:?}");
        assert!(r.baseline_kib > 0, "{r:?}");
        assert_eq!(
            r.fingerprint,
            Some(Fingerprint::of(&parent_engine())),
            "the real binary's child engine matches the parent's"
        );
    }

    /// The probe proves each allocation by VmData growth, so an allocation the optimizer deleted
    /// reports none; a loose child that was granted 512 MiB grows by what it asked.
    fn compile_child_loose_probe_reports_vmdata_growth_for_every_allocation_it_made() {
        let r = probe(&child_exe(), ProbeMode::Loose).expect("the loose probe answers");
        assert!(!r.measurement_unavailable && !r.second_thread_spawn_failed, "{r:?}");
        for (what, grew) in [
            ("reserve", r.reserve_growth_kib),
            ("main thread chunks", r.main_thread_growth_kib),
            ("second thread chunks", r.second_thread_growth_kib),
        ] {
            assert!(
                grew >= PROBE_PROVEN_KIB,
                "{what} grew VmData by {grew} KiB, the proof is {PROBE_PROVEN_KIB}: {r:?}"
            );
        }
    }

    /// The tight child measured (VmData readable, second thread started), so its refusals are real answers
    /// and not a blind probe. What it allocated before the refusal stays inside the tight margin.
    fn compile_child_tight_probe_measured_and_grew_only_within_its_margin() {
        const TIGHT_MARGIN_KIB: u64 = 64 * 1024;
        let r = probe(&child_exe(), ProbeMode::Tight).expect("the tight probe answers");
        assert!(!r.measurement_unavailable && !r.second_thread_spawn_failed, "{r:?}");
        for (what, grew) in [
            ("reserve", r.reserve_growth_kib),
            ("main thread chunks", r.main_thread_growth_kib),
            ("second thread chunks", r.second_thread_growth_kib),
        ] {
            assert!(grew < TIGHT_MARGIN_KIB, "{what} grew VmData by {grew} KiB under the tight limit: {r:?}");
        }
    }

    fn compile_child_tight_probe_fails_every_allocation_path() {
        let exe = child_exe();
        let start = Instant::now();
        let r = probe(&exe, ProbeMode::Tight).expect("the tight probe answers");
        assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
        assert!(!r.reserve_ok && !r.main_thread_ok && !r.second_thread_ok, "RLIMIT_DATA must refuse all three: {r:?}");
        assert_eq!(r.dumpable, 0);
    }

    #[test]
    fn compile_child_loose_probe_tight_fails_cases() {
        crate::tests::test_support::run_cases!(
            compile_child_loose_probe_proves_the_setup_order_and_the_fingerprint,
            compile_child_loose_probe_reports_vmdata_growth_for_every_allocation_it_made,
            compile_child_tight_probe_measured_and_grew_only_within_its_margin,
            compile_child_tight_probe_fails_every_allocation_path,
        );
    }

    /// A host run under a hard core limit of 0 (docker `--ulimit core=0`, `LimitCORE=0`) still starts the child.
    fn compile_child_starts_under_an_inherited_hard_core_limit_of_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapper = tmp.path().join("limited-child.sh");
        // A subprocess writes the script: an in-process write leaves a descriptor that a concurrent fork
        // in another test thread can hold, and exec then fails with ETXTBSY.
        let made = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf '#!/bin/sh\\nulimit -c 0\\nexec %s \"$@\"\\n' \"$2\" > \"$1\" && chmod 755 \"$1\"")
            .arg("sh")
            .arg(&wrapper)
            .arg(child_exe())
            .status()
            .unwrap();
        assert!(made.success());
        let r = probe(&wrapper, ProbeMode::Loose).expect("the child answers under a hard core limit of 0");
        assert!(r.reserve_ok && r.main_thread_ok && r.second_thread_ok, "{r:?}");
        assert_eq!(r.rlimit_core, 0, "the inherited hard limit wins: {r:?}");
        assert_eq!(r.dumpable, 0, "{r:?}");
    }

    /// A wrapper that hands the probe child a debug test seam: the child clears its environment, so only a
    /// script can set one. A subprocess writes it (see the core-limit test above).
    #[cfg(debug_assertions)]
    fn seamed_child(dir: &Path, seam: &str) -> PathBuf {
        let wrapper = dir.join("seamed-child.sh");
        let made = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf '#!/bin/sh\\nRESTACT_TEST_COMPILE_CHILD=%s\\nexport RESTACT_TEST_COMPILE_CHILD\\nexec %s \"$@\"\\n' \"$3\" \"$2\" > \"$1\" && chmod 755 \"$1\"")
            .arg("sh")
            .arg(&wrapper)
            .arg(child_exe())
            .arg(seam)
            .status()
            .unwrap();
        assert!(made.success());
        wrapper
    }

    /// The flag crosses the wire: a child that cannot read VmData says so, and its allocations still ran.
    #[cfg(debug_assertions)]
    fn compile_child_probe_reports_an_unreadable_vmdata_on_the_wire() {
        let tmp = tempfile::tempdir().unwrap();
        let r = probe(&seamed_child(tmp.path(), "probe-no-measure"), ProbeMode::Loose).expect("the child answers");
        assert!(r.measurement_unavailable, "{r:?}");
        assert!(r.reserve_ok && r.main_thread_ok && r.second_thread_ok, "the allocations themselves still ran: {r:?}");
        assert_eq!((r.reserve_growth_kib, r.main_thread_growth_kib, r.second_thread_growth_kib), (0, 0, 0), "{r:?}");
    }

    /// The errno crosses the wire: a second thread whose spawn failed reports it, and is never "ok".
    #[cfg(debug_assertions)]
    fn compile_child_probe_reports_a_refused_thread_spawn_with_its_errno_on_the_wire() {
        let tmp = tempfile::tempdir().unwrap();
        let r = probe(&seamed_child(tmp.path(), "probe-spawn-fail"), ProbeMode::Loose).expect("the child answers");
        assert!(r.second_thread_spawn_failed && !r.second_thread_ok, "{r:?}");
        assert_eq!(r.second_thread_spawn_errno, 11, "{r:?}");
        assert!(!r.measurement_unavailable, "{r:?}");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn compile_child_probe_reports_unreadable_refused_cases() {
        crate::tests::test_support::run_cases!(
            compile_child_probe_reports_an_unreadable_vmdata_on_the_wire,
            compile_child_probe_reports_a_refused_thread_spawn_with_its_errno_on_the_wire,
        );
    }

    /// A healthy child reports neither.
    fn compile_child_probe_of_a_healthy_child_reports_no_platform_fault() {
        let r = probe(&child_exe(), ProbeMode::Loose).expect("the child answers");
        assert!(
            !r.measurement_unavailable && !r.second_thread_spawn_failed && r.second_thread_spawn_errno == 0,
            "{r:?}"
        );
    }

    /// A binary that cannot be re-executed as the child fails here, not at the first deploy.
    fn compile_child_probe_of_a_binary_that_is_not_the_child_has_no_answer() {
        let e = probe(Path::new("/bin/true"), ProbeMode::Loose).expect_err("no frame");
        assert!(matches!(e, ProbeError::NoAnswer(_)), "{e:?}");
    }

    #[test]
    fn compile_child_starts_probe_binary_cases() {
        crate::tests::test_support::run_cases!(
            compile_child_starts_under_an_inherited_hard_core_limit_of_zero,
            compile_child_probe_of_a_healthy_child_reports_no_platform_fault,
            compile_child_probe_of_a_binary_that_is_not_the_child_has_no_answer,
        );
    }
}

// ------------------------------------------------------ U7: the boot decision

fn pass_loose(fp: &Fingerprint) -> ProbeReport {
    ProbeReport {
        reserve_ok: true,
        main_thread_ok: true,
        second_thread_ok: true,
        dumpable: 0,
        oom_score_adj: 1000,
        rlimit_core: 1,
        baseline_kib: 40_000,
        fingerprint: Some(*fp),
        reserve_growth_kib: PROBE_PROVEN_KIB,
        main_thread_growth_kib: PROBE_PROVEN_KIB,
        second_thread_growth_kib: PROBE_PROVEN_KIB,
        ..ProbeReport::default()
    }
}

fn pass_tight() -> ProbeReport {
    ProbeReport { dumpable: 0, oom_score_adj: 1000, rlimit_core: 1, baseline_kib: 40_000, ..ProbeReport::default() }
}

fn tight_allocated() -> ProbeReport {
    ProbeReport {
        reserve_ok: true,
        main_thread_ok: true,
        second_thread_ok: true,
        reserve_growth_kib: PROBE_PROVEN_KIB,
        main_thread_growth_kib: PROBE_PROVEN_KIB,
        second_thread_growth_kib: PROBE_PROVEN_KIB,
        ..pass_tight()
    }
}

fn other_fp() -> Fingerprint {
    let mut c = wasmtime::Config::new();
    c.wasm_component_model(true).consume_fuel(true).memory_guaranteed_dense_image_size(3 * MIB);
    Fingerprint::of(&Engine::new(&c).expect("engine"))
}

const VAR: &str = "RESTACT_COMPILE_ALLOW_UNENFORCED";

fn decide(
    loose: Result<ProbeReport, ProbeError>,
    tight: Result<ProbeReport, ProbeError>,
    allow: bool,
    p: Platform,
) -> ProbeDecision {
    decide_compile_probe(loose, tight, allow, p, &Fingerprint::of(&parent_engine()))
}

fn fp() -> Fingerprint {
    Fingerprint::of(&parent_engine())
}

fn compile_child_probe_check_names_are_the_documented_words() {
    assert_eq!(ProbeCheck::NotEnforced.to_string(), "not enforced");
    assert_eq!(ProbeCheck::CouldNotCommit.to_string(), "could not commit");
    assert_eq!(ProbeCheck::Fingerprint.to_string(), "fingerprint");
    assert_eq!(ProbeCheck::NoAnswer.to_string(), "no answer");
    assert_eq!(ProbeCheck::BrokenProbe.to_string(), "broken probe");
}

/// A success the probe cannot prove (VmData did not grow) is evidence that can't be trusted, so it is
/// never "not enforced" and no override covers it (ADR-0164).
fn compile_child_a_tight_success_without_vmdata_growth_is_a_broken_probe_the_override_never_covers() {
    type Unprove = fn(&mut ProbeReport);
    let unproven: [(&str, Unprove); 3] = [
        ("reserve", |r| {
            r.reserve_ok = true;
            r.reserve_growth_kib = 0;
        }),
        ("main thread", |r| {
            r.main_thread_ok = true;
            r.main_thread_growth_kib = 0;
        }),
        ("second thread", |r| {
            r.second_thread_ok = true;
            r.second_thread_growth_kib = 0;
        }),
    ];
    for (what, set) in unproven {
        let mut tight = pass_tight();
        set(&mut tight);
        for allow in [false, true] {
            match decide(Ok(pass_loose(&fp())), Ok(tight.clone()), allow, Platform::Linux) {
                ProbeDecision::Refuse { check, text } => {
                    assert_eq!(check, ProbeCheck::BrokenProbe, "{what}, allow={allow}");
                    assert!(text.contains("broken probe"), "{text}");
                    if allow {
                        assert!(text.contains(VAR) && text.contains("does not cover"), "{text}");
                    }
                }
                other => panic!("{what}, allow={allow}: expected a refusal, got {other:?}"),
            }
        }
    }
}

fn compile_child_a_loose_success_without_vmdata_growth_is_a_broken_probe_not_a_pass() {
    let unproven: [fn(&mut ProbeReport); 3] =
        [|r| r.reserve_growth_kib = 0, |r| r.main_thread_growth_kib = 0, |r| r.second_thread_growth_kib = 0];
    for (i, set) in unproven.into_iter().enumerate() {
        let mut loose = pass_loose(&fp());
        set(&mut loose);
        for allow in [false, true] {
            match decide(Ok(loose.clone()), Ok(pass_tight()), allow, Platform::Linux) {
                ProbeDecision::Refuse { check, .. } => {
                    assert_eq!(check, ProbeCheck::BrokenProbe, "case {i}, allow={allow}")
                }
                other => panic!("case {i}, allow={allow}: a claim of commit with no growth must refuse, got {other:?}"),
            }
        }
    }
}

#[test]
fn compile_child_data_probe_tight_loose_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_vm_data_parser_refuses_a_missing_or_malformed_figure,
        compile_child_probe_check_names_are_the_documented_words,
        compile_child_a_tight_success_without_vmdata_growth_is_a_broken_probe_the_override_never_covers,
        compile_child_a_loose_success_without_vmdata_growth_is_a_broken_probe_not_a_pass,
    );
}

/// A second thread that never started proves nothing: its `false` must not read as "the ceiling
/// refused it". The probe reports the failed spawn as its own condition and boot refuses.
fn compile_child_a_second_thread_that_failed_to_spawn_is_a_broken_probe_never_enforced() {
    let spawn_failed = |mut r: ProbeReport| {
        r.second_thread_ok = false;
        r.second_thread_growth_kib = 0;
        r.second_thread_spawn_failed = true;
        r
    };
    for allow in [false, true] {
        match decide(Ok(pass_loose(&fp())), Ok(spawn_failed(pass_tight())), allow, Platform::Linux) {
            ProbeDecision::Refuse { check, text } => {
                assert_eq!(check, ProbeCheck::BrokenProbe, "tight, allow={allow}");
                if allow {
                    assert!(text.contains(VAR) && text.contains("does not cover"), "{text}");
                }
            }
            other => panic!("tight, allow={allow}: a failed spawn must refuse, got {other:?}"),
        }
        match decide(Ok(spawn_failed(pass_loose(&fp()))), Ok(pass_tight()), allow, Platform::Linux) {
            ProbeDecision::Refuse { check, .. } => assert_eq!(check, ProbeCheck::BrokenProbe, "loose, allow={allow}"),
            other => panic!("loose, allow={allow}: a failed spawn must refuse, got {other:?}"),
        }
    }
}

/// The proof threshold is exact: one KiB under it is broken, the threshold itself is proven.
fn compile_child_the_proof_threshold_is_exact() {
    let mut loose = pass_loose(&fp());
    loose.reserve_growth_kib = PROBE_PROVEN_KIB - 1;
    match decide(Ok(loose), Ok(pass_tight()), false, Platform::Linux) {
        ProbeDecision::Refuse { check, .. } => assert_eq!(check, ProbeCheck::BrokenProbe),
        other => panic!("one KiB under the proof must refuse, got {other:?}"),
    }
    assert!(matches!(
        decide(Ok(pass_loose(&fp())), Ok(pass_tight()), false, Platform::Linux),
        ProbeDecision::Boot { .. }
    ));
}

/// A child that could not read its own VmData measured nothing, so it proved nothing. The refusal says so,
/// and no override covers it.
fn compile_child_a_probe_that_could_not_measure_is_a_broken_probe_that_says_so() {
    let unmeasured = |mut r: ProbeReport| {
        r.measurement_unavailable = true;
        r.reserve_growth_kib = 0;
        r.main_thread_growth_kib = 0;
        r.second_thread_growth_kib = 0;
        r
    };
    for allow in [false, true] {
        for loose_side in [true, false] {
            let (l, t) = if loose_side {
                (unmeasured(pass_loose(&fp())), pass_tight())
            } else {
                (pass_loose(&fp()), unmeasured(pass_tight()))
            };
            match decide(Ok(l), Ok(t), allow, Platform::Linux) {
                ProbeDecision::Refuse { check, text } => {
                    assert_eq!(check, ProbeCheck::BrokenProbe, "loose_side={loose_side}, allow={allow}");
                    assert!(text.contains("could not read VmData"), "{text}");
                    if allow {
                        assert!(text.contains(VAR) && text.contains("does not cover"), "{text}");
                    }
                }
                other => {
                    panic!("loose_side={loose_side}, allow={allow}: an unmeasured probe must refuse, got {other:?}")
                }
            }
        }
    }
}

/// The refusal names the errno a refused thread spawn returned, so an operator sees the platform cause
/// (EAGAIN from a thread or pid limit) and not only "broken".
fn compile_child_a_failed_second_thread_spawn_names_its_errno() {
    let mut tight = pass_tight();
    tight.second_thread_spawn_failed = true;
    tight.second_thread_spawn_errno = 11;
    match decide(Ok(pass_loose(&fp())), Ok(tight), false, Platform::Linux) {
        ProbeDecision::Refuse { check, text } => {
            assert_eq!(check, ProbeCheck::BrokenProbe);
            assert!(text.contains("second thread never started") && text.contains("os error 11"), "{text}");
        }
        other => panic!("got {other:?}"),
    }
}

#[test]
fn compile_child_second_proof_probe_failed_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_a_second_thread_that_failed_to_spawn_is_a_broken_probe_never_enforced,
        compile_child_the_proof_threshold_is_exact,
        compile_child_a_probe_that_could_not_measure_is_a_broken_probe_that_says_so,
        compile_child_a_failed_second_thread_spawn_names_its_errno,
    );
}

/// Proven results keep today's verdicts: the proof field must not turn a real "not enforced" into a pass.
fn compile_child_proven_success_and_proven_failure_keep_their_verdicts() {
    assert!(matches!(
        decide(Ok(pass_loose(&fp())), Ok(tight_allocated()), false, Platform::Linux),
        ProbeDecision::Refuse { check: ProbeCheck::NotEnforced, .. }
    ));
    assert!(matches!(
        decide(Ok(pass_loose(&fp())), Ok(pass_tight()), false, Platform::Linux),
        ProbeDecision::Boot { note: None }
    ));
}

fn compile_child_boot_refuses_when_the_ceiling_is_not_enforced_unless_overridden() {
    let refused = decide(Ok(pass_loose(&fp())), Ok(tight_allocated()), false, Platform::Linux);
    match refused {
        ProbeDecision::Refuse { check, text } => {
            assert_eq!(check, ProbeCheck::NotEnforced);
            assert!(text.contains("not enforced") && text.contains(VAR), "names the check and the variable: {text}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    match decide(Ok(pass_loose(&fp())), Ok(tight_allocated()), true, Platform::Linux) {
        ProbeDecision::BootUnenforced { check, warning, boot_line } => {
            assert_eq!(check, ProbeCheck::NotEnforced);
            assert!(
                warning.contains("NOT ENFORCED") && warning.contains("not enforced") && warning.contains(VAR),
                "{warning}"
            );
            assert!(
                boot_line.contains("NOT ENFORCED")
                    && boot_line.contains("not enforced")
                    && boot_line.contains("override"),
                "{boot_line}"
            );
        }
        other => panic!("expected boot-with-warning, got {other:?}"),
    }
}

fn compile_child_boot_refuses_when_the_loose_child_cannot_commit_unless_overridden() {
    let mut starved = pass_loose(&fp());
    starved.reserve_ok = false;
    match decide(Ok(starved.clone()), Ok(pass_tight()), false, Platform::Linux) {
        ProbeDecision::Refuse { check, text } => {
            assert_eq!(check, ProbeCheck::CouldNotCommit);
            assert!(text.contains("could not commit") && text.contains(VAR), "{text}");
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    match decide(Ok(starved), Ok(pass_tight()), true, Platform::Linux) {
        ProbeDecision::BootUnenforced { check, warning, boot_line } => {
            assert_eq!(check, ProbeCheck::CouldNotCommit);
            assert!(warning.contains("NOT ENFORCED") && warning.contains("could not commit"), "{warning}");
            assert!(boot_line.contains("NOT ENFORCED") && boot_line.contains("could not commit"), "{boot_line}");
        }
        other => panic!("expected boot-with-warning, got {other:?}"),
    }
}

/// With either of these no compile can succeed, so the override is no way past them.
fn compile_child_the_override_never_covers_a_fingerprint_mismatch_or_no_answer() {
    let mut wrong = pass_loose(&fp());
    wrong.fingerprint = Some(other_fp());
    for allow in [false, true] {
        match decide(Ok(wrong.clone()), Ok(pass_tight()), allow, Platform::Linux) {
            ProbeDecision::Refuse { check, text } => {
                assert_eq!(check, ProbeCheck::Fingerprint, "allow={allow}");
                if allow {
                    assert!(text.contains(VAR) && text.contains("does not cover"), "{text}");
                }
            }
            other => panic!("allow={allow}: expected a refusal, got {other:?}"),
        }
        let none = || Err(ProbeError::NoAnswer("no frame within 10 s".to_string()));
        for (loose, tight) in [(none(), Ok(pass_tight())), (Ok(pass_loose(&fp())), none())] {
            match decide(loose, tight, allow, Platform::Linux) {
                ProbeDecision::Refuse { check, text } => {
                    assert_eq!(check, ProbeCheck::NoAnswer, "allow={allow}");
                    if allow {
                        assert!(text.contains(VAR) && text.contains("does not cover"), "{text}");
                    }
                }
                other => panic!("allow={allow}: expected a refusal, got {other:?}"),
            }
        }
    }
}

#[test]
fn compile_child_proven_boot_refuses_override_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_proven_success_and_proven_failure_keep_their_verdicts,
        compile_child_boot_refuses_when_the_ceiling_is_not_enforced_unless_overridden,
        compile_child_boot_refuses_when_the_loose_child_cannot_commit_unless_overridden,
        compile_child_the_override_never_covers_a_fingerprint_mismatch_or_no_answer,
    );
}

fn compile_child_a_passing_probe_boots_and_an_unused_override_says_so_once() {
    match decide(Ok(pass_loose(&fp())), Ok(pass_tight()), false, Platform::Linux) {
        ProbeDecision::Boot { note } => assert_eq!(note, None),
        other => panic!("expected a plain boot, got {other:?}"),
    }
    match decide(Ok(pass_loose(&fp())), Ok(pass_tight()), true, Platform::Linux) {
        ProbeDecision::Boot { note } => {
            let n = note.expect("an info line");
            assert!(n.contains("unused") && n.contains(VAR), "{n}");
        }
        other => panic!("expected a boot with the unused note, got {other:?}"),
    }
}

fn compile_child_on_macos_an_unenforced_ceiling_boots_with_the_platform_wording() {
    match decide(Ok(pass_loose(&fp())), Ok(tight_allocated()), false, Platform::MacOs) {
        ProbeDecision::Boot { note } => {
            let n = note.expect("a log line");
            assert!(n.contains("platform") && n.contains("not enforced"), "{n}");
        }
        other => panic!("expected a boot, got {other:?}"),
    }
    // The fingerprint check runs on every platform.
    let mut wrong = pass_loose(&fp());
    wrong.fingerprint = Some(other_fp());
    assert!(matches!(
        decide(Ok(wrong), Ok(tight_allocated()), true, Platform::MacOs),
        ProbeDecision::Refuse { check: ProbeCheck::Fingerprint, .. }
    ));
}

// ------------------------------------------------------- U8: round trip, hand-off

fn compile_child_the_entry_cap_is_64_mib() {
    assert_eq!(crate::compile_cache::MAX_ENTRY_BYTES, 64 * MIB);
}

fn compile_child_a_child_compile_opens_with_the_same_imports_and_writes_an_entry_the_next_boot_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let engine = parent_engine();
    let wasm = tiny();

    let (in_process, _) = load_component_with(&CompileMode::InProcess, None, &engine, &wasm).expect("in-process");
    let cache = CompileCache::for_engine(cfg.clone(), &engine);
    let (via_child, _) =
        load_component_with(&child_mode(|c| c), Some(&cache), &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}"));
    assert_eq!(import_names(&via_child, &engine), import_names(&in_process, &engine));
    assert_eq!(cache.stats().misses, 1);

    let entries = cwasm_files(cfg.root());
    assert_eq!(entries.len(), 1, "one sealed entry: {entries:?}");
    assert_eq!(std::fs::metadata(&entries[0]).unwrap().permissions().mode() & 0o777, 0o600);
    // Re-tagged under the long-lived key, so it opens under it.
    let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&wasm).into();
    restact_cwasm::open(
        &engine,
        cfg.key(),
        &Fingerprint::of(&engine),
        &digest,
        &std::fs::read(&entries[0]).unwrap(),
        |_, _| Ok::<_, String>(()),
    )
    .expect("the entry the child's artifact became opens under the cache key");

    // The next boot: a fresh cache over the same root takes the entry and compiles nothing.
    let next = CompileCache::for_engine(cfg.clone(), &engine);
    load_component_with(&CompileMode::InProcess, Some(&next), &engine, &wasm).expect("hit");
    let s = next.stats();
    assert_eq!((s.hits, s.misses, s.rejected), (1, 0, 0), "{s:?}");
}

#[test]
fn compile_child_passing_macos_entry_opens_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_a_passing_probe_boots_and_an_unused_override_says_so_once,
        compile_child_on_macos_an_unenforced_ceiling_boots_with_the_platform_wording,
        compile_child_the_entry_cap_is_64_mib,
        compile_child_a_child_compile_opens_with_the_same_imports_and_writes_an_entry_the_next_boot_opens,
    );
}

fn compile_child_with_the_cache_off_the_parent_opens_the_artifact_without_a_cache_key() {
    let engine = parent_engine();
    let (c, _) = load_component_with(&child_mode(|c| c), None, &engine, &tiny()).unwrap_or_else(|f| panic!("{f:?}"));
    assert_eq!(import_names(&c, &engine), vec!["restact:test/host".to_string()]);
}

/// A module whose 4 MiB memory is densely initialised: its image is as large as its data.
fn dense_memory_component() -> Vec<u8> {
    let data = "\\ff".repeat(2 * MIB as usize);
    wat::parse_str(format!("(component (core module (memory 64) (data (i32.const 0) \"{data}\")))")).expect("wat")
}

fn compile_child_an_artifact_over_the_cap_is_refused_with_the_artifact_reason_and_not_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let engine = parent_engine();
    let cache = CompileCache::for_engine(cfg.clone(), &engine);
    let wasm = dense_memory_component();

    let f = failure(load_component_with(&child_mode(|c| c.artifact_cap(MIB)), Some(&cache), &engine, &wasm));
    assert_eq!((f.class, f.reason), (Class::Refused, Some(Refusal::Artifact)), "{f:?}");
    assert!(cwasm_files(cfg.root()).is_empty());

    // The same bytes fit the default cap, so the refusal is the cap and not the module.
    load_component_with(&child_mode(|c| c), None, &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}"));
}

/// Two bytes at the ends of a 16 MiB memory: at the 1 MiB dense-image guarantee no copy-on-write image is built,
/// so the artifact stays small instead of carrying 16 MiB.
fn compile_child_a_sparse_memory_does_not_become_a_large_artifact() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = cache_in(tmp.path());
    let engine = parent_engine();
    let cache = CompileCache::for_engine(cfg.clone(), &engine);
    let wasm = wat::parse_str(
        r#"(component (core module (memory 256) (data (i32.const 0) "\01") (data (i32.const 16777215) "\01")))"#,
    )
    .expect("wat");
    load_component_with(&child_mode(|c| c), Some(&cache), &engine, &wasm).unwrap_or_else(|f| panic!("{f:?}"));
    let entries = cwasm_files(cfg.root());
    assert_eq!(entries.len(), 1);
    let len = std::fs::metadata(&entries[0]).unwrap().len();
    assert!(len < 2 * MIB, "a sparse memory must not cost a 16 MiB image: {len} bytes");
}

#[test]
fn compile_child_cache_artifact_sparse_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_with_the_cache_off_the_parent_opens_the_artifact_without_a_cache_key,
        compile_child_an_artifact_over_the_cap_is_refused_with_the_artifact_reason_and_not_cached,
        compile_child_a_sparse_memory_does_not_become_a_large_artifact,
    );
}

/// The count and the construct checks run in the child, so the parent parses no upload bytes, and a refusal
/// keeps the text component-limits-test.sh matches.
fn compile_child_the_count_and_construct_refusals_come_from_the_child_with_the_same_text() {
    let engine = parent_engine();
    let four = wat::parse_str(
        "(component (core module (type (func)) (type (func (param i32))) (type (func (param i64)))) (core module (type (func (result i32)))))",
    )
    .expect("wat");
    let f = failure(load_component_with(&child_mode(|c| c.count_limit(Some(3))), None, &engine, &four));
    assert_eq!((f.class, f.reason), (Class::Refused, Some(Refusal::Count)), "{f:?}");
    assert!(
        f.detail.contains("compiles 4 ")
            && f.detail.contains("limit is 3")
            && f.detail.contains("RESTACT_MAX_COMPONENT_FUNCTIONS"),
        "{}",
        f.detail
    );
    load_component_with(&child_mode(|c| c.count_limit(Some(4))), None, &engine, &four)
        .unwrap_or_else(|f| panic!("{f:?}"));

    let imported = wat::parse_str("(component (import \"c\" (component)))").expect("wat");
    let f = failure(load_component_with(&child_mode(|c| c.count_limit(Some(50_000))), None, &engine, &imported));
    assert_eq!((f.class, f.reason), (Class::Refused, Some(Refusal::Construct)), "{f:?}");
    assert!(f.detail.contains("component-typed import"), "{}", f.detail);

    // Not a component at all: the engine's validation refuses it.
    let core = wat::parse_str("(module (func))").expect("wat");
    let f = failure(load_component_with(&child_mode(|c| c), None, &engine, &core));
    assert_eq!(f.class, Class::Refused, "{f:?}");
}

fn compile_child_the_mapping_tripwire_flags_shared_writable_and_memfd_mappings_only() {
    let clean = "\
55d0c8a00000-55d0c8a24000 r--p 00000000 fd:01 1311 /usr/bin/restactd
55d0c8a24000-55d0c8b9a000 r-xp 00024000 fd:01 1311 /usr/bin/restactd
55d0c9e1d000-55d0c9e3e000 rw-p 00000000 00:00 0 [heap]
7f1e0c000000-7f1e0c021000 rw-p 00000000 00:00 0
7f1e10000000-7f1e50000000 ---p 00000000 00:00 0
7f1e5a000000-7f1e5a001000 r--s 00000000 00:01 123 /dev/shm/readonly (deleted)
7ffd1a1e0000-7ffd1a201000 rw-p 00000000 00:00 0 [stack]
7ffd1a2f0000-7ffd1a2f4000 r--p 00000000 00:00 0 [vvar]
7ffd1a2f4000-7ffd1a2f6000 r-xp 00000000 00:00 0 [vdso]
";
    assert_eq!(uncounted_mapping(clean), None, "an ordinary child is not flagged");

    let shared = format!("{clean}7f1e5b000000-7f1e5b100000 rw-s 00000000 00:01 124 /dev/zero (deleted)\n");
    assert!(uncounted_mapping(&shared).is_some_and(|l| l.contains("rw-s")), "a shared writable mapping is flagged");

    let memfd = format!("{clean}7f1e5c000000-7f1e5c100000 r--s 00000000 00:01 125 /memfd:wasmtime-image (deleted)\n");
    assert!(
        uncounted_mapping(&memfd).is_some_and(|l| l.contains("/memfd:")),
        "a memfd mapping is flagged even read-only"
    );
    let memfd_private =
        format!("{clean}7f1e5c000000-7f1e5c100000 rw-p 00000000 00:01 126 /memfd:wasmtime-image (deleted)\n");
    assert!(uncounted_mapping(&memfd_private).is_some());
}

fn the_reseeds_thread_count_belongs_to_its_own_thread() {
    use crate::compile_child::{reseed_threads_active, ReseedThreads};
    assert!(!reseed_threads_active(), "outside a reseed a compile keeps the default one thread");
    let mark = ReseedThreads::set();
    assert!(reseed_threads_active(), "the reseed's own thread compiles at the parallel count");
    let other = std::thread::spawn(reseed_threads_active).join().unwrap();
    assert!(!other, "a compile on another thread, a request's during a reset, carries no thread override");
    drop(mark);
    assert!(!reseed_threads_active(), "and the reseed's setting ends with it");
}

#[test]
fn compile_child_count_mapping_thread_cases() {
    crate::tests::test_support::run_cases!(
        compile_child_the_count_and_construct_refusals_come_from_the_child_with_the_same_text,
        compile_child_the_mapping_tripwire_flags_shared_writable_and_memfd_mappings_only,
        the_reseeds_thread_count_belongs_to_its_own_thread,
    );
}
