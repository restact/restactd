//! Calibration of the compile child's defaults against real artifacts (ADR-0164 D5). Ignored: it
//! needs a release-shaped child binary and minutes of CPU.
//!
//! RESTACT_CALIBRATE_EXE=<restactd built with --profile dist> \
//!   cargo test -p restactd --lib compile_child_calibration -- --ignored --nocapture --test-threads=1
//!
//! Each artifact is compiled by the real child, the memory ceiling is bisected to 8 MiB and the CPU
//! limit in 1 s steps, and one line of figures is printed per artifact.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::compile_child::{compile_in_child, probe, ChildConfig, Class, DriveOptions, ProbeMode};

const MIB: u64 = 1 << 20;

fn exe() -> PathBuf {
    PathBuf::from(std::env::var("RESTACT_CALIBRATE_EXE").expect("RESTACT_CALIBRATE_EXE names a dist-profile restactd"))
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("repo root").to_path_buf()
}

/// Compile once; the sealed entry's length on success, or the failing class.
fn run(bytes: &[u8], mem_mb: u64, cpu_s: u32, parallel: bool) -> Result<usize, Class> {
    let cfg = ChildConfig::new(exe()).memory_mb(mem_mb).cpu_seconds(cpu_s).parallel(parallel).artifact_cap(64 * MIB);
    let mut out = Err(Class::Crash);
    let opts = DriveOptions::new(Duration::from_secs(u64::from(cpu_s) * 2 + 6), cpu_s, 64 * MIB);
    let _ = compile_in_child(&cfg, &[7u8; 32], bytes, opts, |r| {
        out = match r {
            Ok(buf) => Ok(buf.len()),
            Err(f) => Err(f.class),
        };
        Err(crate::compile_child::CompileFailure::in_process(&"calibration"))
    });
    out
}

fn children_cpu_seconds() -> f64 {
    // cutime and cstime of /proc/self/stat (fields 16 and 17), in clock ticks of 1/100 s.
    let stat = std::fs::read_to_string("/proc/self/stat").expect("stat");
    let rest: Vec<&str> = stat[stat.rfind(')').expect("comm") + 2..].split(' ').collect();
    let tick = |i: usize| rest[i].parse::<f64>().expect("tick");
    (tick(13) + tick(14)) / 100.0
}

fn bisect_memory(bytes: &[u8], parallel: bool) -> u64 {
    let (mut lo, mut hi) = (8u64, 1024u64);
    assert!(run(bytes, hi, 120, parallel).is_ok(), "the artifact must compile at 1024 MiB");
    while hi - lo > 8 {
        let mid = (lo + hi) / 2;
        if run(bytes, mid, 120, parallel).is_ok() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

fn bisect_cpu(bytes: &[u8], parallel: bool) -> u32 {
    let mut s = 1u32;
    while s <= 120 {
        if run(bytes, 1024, s, parallel).is_ok() {
            return s;
        }
        s += 1;
    }
    u32::MAX
}

/// The counted units, by bisecting the limit the count check accepts.
fn counted_units(bytes: &[u8]) -> usize {
    let (mut lo, mut hi) = (0usize, 1_000_000usize);
    while lo + 1 < hi {
        let mid = (lo + hi) / 2;
        if crate::wasm_exec::check_component_count(bytes, mid).is_ok() {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    hi
}

fn measure(name: &str, path: &Path, parallel: bool) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    println!("CAL {name} counted_units={}", counted_units(&bytes));
    let before = children_cpu_seconds();
    let t = Instant::now();
    let entry =
        run(&bytes, 1024, 120, parallel).unwrap_or_else(|c| panic!("{name} did not compile at 1024 MiB: {c:?}"));
    let wall = t.elapsed();
    let cpu = children_cpu_seconds() - before;
    let mem = bisect_memory(&bytes, parallel);
    let cpu_min = bisect_cpu(&bytes, parallel);
    println!(
        "CAL {name} threads={} input={}B entry={}B wall={:.2}s cpu={:.2}s min_mem_mb={mem} min_cpu_s={cpu_min}",
        if parallel { 4 } else { 1 },
        bytes.len(),
        entry,
        wall.as_secs_f64(),
        cpu
    );
}

#[test]
#[ignore = "calibration: needs RESTACT_CALIBRATE_EXE (a dist-profile restactd) and minutes of CPU"]
fn compile_child_calibration_figures() {
    let t = Instant::now();
    let p = probe(&exe(), ProbeMode::Loose).expect("probe");
    println!(
        "CAL baseline_kib={} probe_roundtrip={:.3}s fingerprint={}",
        p.baseline_kib,
        t.elapsed().as_secs_f64(),
        p.fingerprint.is_some()
    );
    let root = repo();
    let py = root.join("examples/py-runner/target/wasm32-wasip2/release/py_runner.wasm");
    let js = root.join("examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm");
    measure("py-runner", &py, true);
    measure("js-runner", &js, true);
    let mut examples: Vec<PathBuf> = Vec::new();
    for dir in std::fs::read_dir(root.join("examples")).expect("examples").flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        if name.ends_with("-runner") {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(dir.path().join("target/wasm32-wasip2/release")) {
            examples.extend(rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "wasm")));
        }
    }
    examples.sort_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0));
    if let Some(big) = examples.last() {
        let name = big.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        measure(&format!("{name}-serial"), big, false);
        measure(&format!("{name}-4t"), big, true);
    }
}
