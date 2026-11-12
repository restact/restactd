//! The charge of a loaded component (twice its image) holds against hostile component shapes.
//!
//! Each cell runs in a child process (this test binary, re-executed on `w1_child_cell`), so no other
//! test's allocations move the numbers. The parent compiles and seals the component; the child opens
//! it the way a reload does, forces the copy-on-write images, and measures three things apart: the
//! code (`image_range` length), the `memfd:wasm-memory-image` sizes, and the anonymous memory the
//! load took beyond the code (`RssAnon`, because `mallinfo2` needs `unsafe`, which the workspace
//! forbids). Their sum must stay within `component_charge`.
//!
//! Sizes: the regular run scales the hostile shapes down; `RESTACT_W1_FULL=1` runs them at full
//! size (65,536 functions or types, 64 sparse memories). Linux with glibc only.
use crate::wasm_exec::component_charge::component_charge;
use restact_cwasm::{open, seal, CacheKey, Fingerprint};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use wasmtime::component::Component;
use wasmtime::{Config, Engine};

const CHILD_ENV: &str = "RESTACT_W1_CHILD_FILE";
const CHILD_TEST: &str = "tests::component_charge_w1_tests::w1_child_cell";
const KEY: [u8; 32] = [7; 32];

/// The dense-image guarantee the production engine uses once the compile bounds land.
fn engine() -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    c.memory_guaranteed_dense_image_size(1 << 20);
    Engine::new(&c).expect("engine")
}

fn full() -> bool {
    std::env::var("RESTACT_W1_FULL").as_deref() == Ok("1")
}

fn component_wat(body: &str) -> Vec<u8> {
    wat::parse_str(format!("(component (core module $m {body}) (core instance (instantiate $m)))"))
        .expect("fixture is valid WAT")
}

fn funcs(n: usize, export: bool) -> String {
    (0..n).map(|i| if export { format!(r#"(func (export "f{i}"))"#) } else { "(func)".to_string() }).collect()
}

/// `n` distinct function types (16 params each, i32 or i64 by the bits of the index).
fn types(n: usize) -> String {
    (0..n)
        .map(|i| {
            let ps: String = (0..16).map(|b| if i >> b & 1 == 1 { " i32" } else { " i64" }).collect();
            format!("(type (func (param{ps})))")
        })
        .collect()
}

fn globals(n: usize) -> String {
    (0..n).map(|i| format!(r#"(global (export "g{i}") i32 (i32.const {i}))"#)).collect()
}

fn passive_data(n: usize) -> String {
    (0..n).map(|_| r#"(data "x")"#).collect()
}

/// `m` memories, each with one byte at each end of a span just under the dense guarantee, so each
/// gets a static image of about 1 MiB from a few bytes of upload.
fn dense(m: usize) -> String {
    (0..m)
        .map(|i| {
            format!(r#"(memory $m{i} 16) (data (memory $m{i}) (i32.const 0) "a") (data (memory $m{i}) (i32.const 1048000) "b")"#)
        })
        .collect()
}

/// (cell name, component bytes). Hostile shapes only; real artifacts are added by `real_cells`.
fn hostile_cells() -> Vec<(String, Vec<u8>)> {
    let (n, m) = if full() { (65_536, 64) } else { (4_096, 8) };
    vec![
        ("tiny".to_string(), component_wat("(func)")),
        (format!("funcs-{n}"), component_wat(&funcs(n, false))),
        (format!("exported-funcs-{n}"), component_wat(&funcs(n, true))),
        (format!("types-{n}"), component_wat(&format!("{} (func)", types(n)))),
        (format!("globals-{n}"), component_wat(&globals(n))),
        (format!("passive-data-{n}"), component_wat(&passive_data(n))),
        (format!("dense-{m}"), component_wat(&dense(m))),
        (format!("dense-{m}+exported-funcs-{n}"), component_wat(&format!("{} {}", dense(m), funcs(n, true)))),
    ]
}

/// The built examples and both runners, when present (`RESTACT_REQUIRE_*=1` makes a missing one fail).
fn real_cells() -> Vec<(String, Vec<u8>)> {
    use crate::tests::require_artifact::{missing, Artifact};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("repo root");
    let mut out = Vec::new();
    let mut add = |class: Artifact, what: &str, dirs: &[&str]| {
        let mut found = false;
        for d in dirs {
            let Ok(rd) = std::fs::read_dir(root.join(d)) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "wasm") {
                    if let Ok(b) = std::fs::read(&p) {
                        out.push((format!("{what}:{}", p.file_name().unwrap_or_default().to_string_lossy()), b));
                        found = true;
                    }
                }
            }
        }
        if !found {
            missing(class, what);
        }
    };
    add(Artifact::Js, "js-runner", &["examples/js-runner/target/wasm32-wasip2/release"]);
    add(Artifact::Py, "py-runner", &["examples/py-runner/target/wasm32-wasip2/release"]);
    let examples: Vec<String> = std::fs::read_dir(root.join("examples"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "js-runner" && n != "py-runner")
        .collect();
    let dirs: Vec<String> = examples
        .iter()
        .flat_map(|n| [format!("examples/{n}/target/wasm32-wasip1/release"), format!("examples/{n}/target/wasm32-wasip2/release")])
        .collect();
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    add(Artifact::Demo, "examples", &dirs);
    out
}

fn rss_anon_kib() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let line = s.lines().find(|l| l.starts_with("RssAnon:")).expect("RssAnon line");
    line.split_whitespace().nth(1).and_then(|v| v.parse().ok()).expect("RssAnon value")
}

/// Total size of this process's `memfd:wasm-memory-image` descriptors.
fn memory_image_bytes() -> u64 {
    let mut total = 0;
    for e in std::fs::read_dir("/proc/self/fd").expect("/proc/self/fd").flatten() {
        let Ok(target) = std::fs::read_link(e.path()) else { continue };
        if target.to_string_lossy().contains("memfd:wasm-memory-image") {
            if let Ok(md) = std::fs::metadata(e.path()) {
                total += md.len();
            }
        }
    }
    total
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Runs inside the child. A plain run of the test binary (no env) does nothing.
#[cfg(target_os = "linux")]
#[test]
fn w1_child_cell() {
    let Ok(path) = std::env::var(CHILD_ENV) else { return };
    let (digest, sealed_path) = {
        let (d, p) = path.split_once(':').expect("digest:path");
        let mut dg = [0u8; 32];
        for (i, b) in dg.iter_mut().enumerate() {
            *b = u8::from_str_radix(&d[2 * i..2 * i + 2], 16).expect("hex digest");
        }
        (dg, p.to_string())
    };
    let engine = engine();
    let key = CacheKey::from_bytes(&KEY).expect("key");
    let fp = Fingerprint::of(&engine);
    // The file buffer stays alive across the measurement, so it is in the baseline, not the load.
    let entry = std::fs::read(&sealed_path).expect("read sealed artifact");
    let before = rss_anon_kib() * 1024;
    let component: Component = open(&engine, &key, &fp, &digest, &entry).expect("open");
    component.initialize_copy_on_write_image().expect("memory images");
    let code = {
        let r = component.image_range();
        (r.end as usize - r.start as usize) as u64
    };
    let memimg = memory_image_bytes();
    let heap = (rss_anon_kib() * 1024).saturating_sub(before).saturating_sub(code);
    // The charge comes last in the measurement, so the figures print even where it cannot be computed.
    eprintln!("W1-FIGURES code={code} memimg={memimg} heap={heap}");
    let charged = component_charge(&component);
    eprintln!("W1-CHARGE {charged}");
    drop(entry);
}

fn parse_figure(out: &str, tag: &str, field: &str) -> Option<u64> {
    let line = out.lines().find(|l| l.starts_with(tag))?;
    let rest = line.strip_prefix(tag)?.trim();
    if field.is_empty() {
        return rest.parse().ok();
    }
    rest.split_whitespace().find_map(|kv| kv.strip_prefix(&format!("{field}=")).and_then(|v| v.parse().ok()))
}

/// Compile and seal in the parent, measure in a child, and assert the charge covers the total.
fn run_cell(name: &str, wasm: &[u8], dir: &Path) {
    let engine = engine();
    let component = crate::compile_cache::load_component(None, &engine, wasm).expect("compile");
    let digest = digest_of(wasm);
    let key = CacheKey::from_bytes(&KEY).expect("key");
    let sealed = seal(&key, &Fingerprint::of(&engine), &digest, &component).expect("seal");
    drop(component);
    let file: PathBuf = dir.join("cell.cwasm");
    std::fs::write(&file, sealed).expect("write sealed artifact");
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let out = std::process::Command::new(std::env::current_exe().expect("current exe"))
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, format!("{hex}:{}", file.display()))
        .output()
        .expect("spawn child");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let text = format!("{}\n{stderr}", String::from_utf8_lossy(&out.stdout));
    // A child that never reached the measurement (a filter that matched nothing, a panic) must fail loudly.
    let (code, memimg, heap) = match (
        parse_figure(&text, "W1-FIGURES", "code"),
        parse_figure(&text, "W1-FIGURES", "memimg"),
        parse_figure(&text, "W1-FIGURES", "heap"),
    ) {
        (Some(c), Some(m), Some(h)) => (c, m, h),
        _ => panic!("cell {name}: the child measured nothing (status {:?}): {}", out.status, text.chars().take(2000).collect::<String>()),
    };
    let charged = parse_figure(&text, "W1-CHARGE", "").unwrap_or_else(|| {
        panic!("cell {name}: the child computed no charge (code={code} memimg={memimg} heap={heap}): {}", text.chars().take(2000).collect::<String>())
    });
    let total = code + memimg + heap;
    eprintln!(
        "W1 {name}: code={code} memimg={memimg} heap={heap} total={total} charge={charged} ratio_to_image={:.3}",
        total as f64 / code.max(1) as f64
    );
    assert!(out.status.success(), "cell {name}: the child failed: {text}");
    assert!(total <= charged, "cell {name}: measured {total} bytes (code {code}, images {memimg}, heap {heap}) exceeds the charge {charged}");
}

#[cfg(target_os = "linux")]
#[test]
fn charge_holds_against_hostile_shapes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cells = hostile_cells();
    assert!(cells.len() >= 8, "every hostile shape is a cell");
    for (name, wasm) in &cells {
        run_cell(name, wasm, dir.path());
    }
}

/// The examples and both runners, charged from their real images.
#[cfg(target_os = "linux")]
#[test]
fn charge_holds_for_the_examples_and_runners() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, wasm) in &real_cells() {
        run_cell(name, wasm, dir.path());
    }
}
