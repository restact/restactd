//! The components the tests feed the runner: the example verbs the repository already builds, the
//! test-only probe verb, and small hand-written components for cases no compiler would emit.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::frame::Envelope;
use crate::pair::Pair;

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").canonicalize().expect("repo root")
}

fn read(path: &Path, how: &str) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("fixture {} is missing ({e}); {how}", path.display()))
}

/// Paths as `scripts/release/fixtures-inner.sh` builds them.
fn example(rel: &str) -> Vec<u8> {
    read(&repo_root().join(rel), "build it with scripts/build-examples.sh")
}

pub fn demo() -> Vec<u8> {
    example("examples/demo/target/wasm32-wasip1/release/demo.wasm")
}
pub fn word_count() -> Vec<u8> {
    example("examples/word-count/target/wasm32-wasip1/release/word_count.wasm")
}
/// Imports `wasi:sockets`, so every host refuses it at deploy.
pub fn netizen() -> Vec<u8> {
    example("examples/netizen/target/wasm32-wasip2/release/netizen.wasm")
}

/// The HTTP verb `examples/http-probe` (ADR-0161): it imports `request` and `response`.
pub fn http_probe() -> Vec<u8> {
    example("examples/http-probe/target/wasm32-wasip1/release/http_probe.wasm")
}

/// The probe verb, built with plain cargo for wasm32-wasip2 on first use.
pub fn probe() -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    read(BUILT.get_or_init(|| cargo_fixture("probe", "wasm_runner_probe")), "the probe build did not produce it")
}

/// A verb that imports `object` and calls only its `get`, built like the probe.
pub fn object_get() -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    read(BUILT.get_or_init(|| cargo_fixture("object-get", "wasm_runner_object_get")), "the object-get build did not produce it")
}

/// An HTTP verb that calls `host.api-root`, `request.query` and `query-all`, which `http-probe` does not, built like the probe.
pub fn http_calls() -> Vec<u8> {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    read(BUILT.get_or_init(|| cargo_fixture("http-calls", "wasm_runner_http_calls")), "the http-calls build did not produce it")
}

fn cargo_fixture(dir: &str, artifact: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(dir);
    let wasm = dir.join(format!("target/wasm32-wasip2/release/{artifact}.wasm"));
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = std::process::Command::new(cargo)
        .args(["build", "--release", "--locked", "--target", "wasm32-wasip2", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .output()
        .expect("run cargo");
    assert!(out.status.success(), "building {artifact} failed:\n{}", String::from_utf8_lossy(&out.stderr));
    wasm
}

pub fn wat(src: &str) -> Vec<u8> {
    wat::parse_str(src).unwrap_or_else(|e| panic!("fixture WAT is invalid: {e}"))
}

/// The world's `invoke` export, lifted from a trivial core module that returns an empty `ok`.
pub const INVOKE_FIELDS: &str = r#"
  (core module $m
    (memory (export "memory") 1)
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 0)
    (func (export "invoke") (param i32 i32) (result i32) i32.const 0))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#;

/// A valid verb component whose imports are `extra` (WAT component fields, normally `(import ...)`).
pub fn verb_component(extra: &str) -> Vec<u8> {
    wat(&format!("(component {extra}{INVOKE_FIELDS})"))
}

/// A valid verb that imports `name` as an empty instance.
pub fn importing(name: &str) -> Vec<u8> {
    verb_component(&format!(r#"(import "{name}" (instance))"#))
}

/// The WAT `(import ...)` of `rest-act:plugin/object` with an instance type holding only `functions`, as `wit-component`
/// writes one for a core module that calls exactly those (a name outside the five below is a test bug).
pub fn object_import(functions: &[&str]) -> String {
    let exports: String = functions
        .iter()
        .map(|f| match *f {
            "get" => r#"(export "get" (func (param "name" string) (result (option $pv))))"#,
            "get-bytes" => r#"(export "get-bytes" (func (result (option (tuple string (list u8))))))"#,
            "get-bytes-at" => r#"(export "get-bytes-at" (func (param "path" string) (result (option (tuple string (list u8))))))"#,
            "set-bytes" => r#"(export "set-bytes" (func (param "content-type" string) (param "data" (list u8)) (result (result (error $err)))))"#,
            "set-bytes-at" => r#"(export "set-bytes-at" (func (param "path" string) (param "content-type" string) (param "data" (list u8)) (result (result (error $err)))))"#,
            other => panic!("no fixture type for object function {other}"),
        })
        .collect();
    format!(
        r#"(import "rest-act:plugin/object@0.1.0" (instance
          (type $pv0 (variant (case "text" string) (case "json" string)))
          (export "property-value" (type $pv (eq $pv0)))
          (type $err0 (record (field "code" string) (field "message" string)))
          (export "invocation-error" (type $err (eq $err0)))
          {exports}))"#
    )
}

/// A valid verb whose only import is [`object_import`]`(functions)`.
pub fn object_importing(functions: &[&str]) -> Vec<u8> {
    verb_component(&object_import(functions))
}

/// `base` with a custom section appended so the whole is exactly `total` bytes.
pub fn pad_to(base: &[u8], total: usize) -> Vec<u8> {
    assert!(total > base.len() + 8);
    let name = b"pad";
    for leb_len in 1..=5usize {
        // section = id (1) + size leb + payload; payload = name len (1) + name + data
        let payload = total - base.len() - 1 - leb_len;
        let size = payload;
        let mut leb = Vec::new();
        let mut v = size;
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                leb.push(b);
                break;
            }
            leb.push(b | 0x80);
        }
        if leb.len() != leb_len {
            continue;
        }
        let mut out = base.to_vec();
        out.push(0);
        out.extend_from_slice(&leb);
        out.push(name.len() as u8);
        out.extend_from_slice(name);
        out.resize(total, 0xaa);
        return out;
    }
    unreachable!("a section size needs at most five LEB bytes")
}

/// Selector byte in the input of [`oob_component`].
pub mod oob {
    /// An in-bounds load at the last word of the first page: succeeds.
    pub const CONTROL: u8 = 0;
    /// A 4-byte load that straddles the end of the first page.
    pub const STRADDLE: u8 = 1;
    /// After `memory.grow`, a 4-byte load that straddles the new end.
    pub const GROW_STRADDLE: u8 = 2;
    /// A load whose static offset runs past any memory.
    pub const LARGE_OFFSET: u8 = 3;
    /// After `memory.grow`, an in-bounds load at the new last word: succeeds.
    pub const GROW_CONTROL: u8 = 4;
    /// A 4-byte load that overruns the end by one byte only.
    pub const ONE_BYTE_OVER: u8 = 5;
}

/// A component with no imports whose `invoke` performs the load the first input byte selects, and
/// returns the loaded word as its answer. A trap means the access was refused; any answer means it
/// was not. The last word of the first page holds `SECR`.
pub fn oob_component() -> Vec<u8> {
    wat(r#"(component
  (core module $m
    (memory (export "memory") 1)
    (data (i32.const 65532) "SECR")
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
    (func (export "invoke") (param $p i32) (param $len i32) (result i32)
      (local $sel i32)
      (local.set $sel (i32.load8_u (local.get $p)))
      (if (i32.eq (local.get $sel) (i32.const 0))
        (then (i32.store (i32.const 640) (i32.load (i32.const 65532)))))
      (if (i32.eq (local.get $sel) (i32.const 1))
        (then (i32.store (i32.const 640) (i32.load (i32.const 65534)))))
      (if (i32.eq (local.get $sel) (i32.const 5))
        (then (i32.store (i32.const 640) (i32.load (i32.const 65533)))))
      (if (i32.eq (local.get $sel) (i32.const 2))
        (then
          (drop (memory.grow (i32.const 1)))
          (i32.store (i32.const 640) (i32.load (i32.const 131070)))))
      (if (i32.eq (local.get $sel) (i32.const 4))
        (then
          (drop (memory.grow (i32.const 1)))
          (i32.store (i32.const 640) (i32.load (i32.const 131068)))))
      (if (i32.eq (local.get $sel) (i32.const 3))
        (then (i32.store (i32.const 640) (i32.load offset=4294967280 (i32.const 8)))))
      (i32.store8 (i32.const 512) (i32.const 0))
      (i32.store (i32.const 516) (i32.const 640))
      (i32.store (i32.const 520) (i32.const 4))
      (i32.const 512)))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#)
}

/// A verb component around one core `invoke` body (a WAT func with two i32 params returning i32).
pub fn core_verb(extra_fields: &str, body: &str) -> Vec<u8> {
    core_verb_pages(1, extra_fields, body)
}

/// `core_verb` with a memory that starts at `pages`.
pub fn core_verb_pages(pages: u32, extra_fields: &str, body: &str) -> Vec<u8> {
    wat(&format!(
        r#"(component
  (core module $m
    (memory (export "memory") {pages})
    (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
    {extra_fields}
    (func (export "invoke") (param $p i32) (param $len i32) (result i32) {body}))
  (core instance $i (instantiate $m))
  (type $err0 (record (field "code" string) (field "message" string)))
  (export $err "invocation-error" (type $err0))
  (type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
  (func (export "invoke") (type $f)
    (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#
    ))
}

/// Grows memory by 1024 pages, ignores the refusal, then loops forever: under a small cap and
/// small fuel the limiter's denial must outrank the fuel trap.
pub fn grow_then_loop() -> Vec<u8> {
    core_verb("", "(drop (memory.grow (i32.const 1024))) (loop $l (br $l)) i32.const 0")
}

/// Loops forever and never grows memory.
pub fn loop_only() -> Vec<u8> {
    core_verb("", "(loop $l (br $l)) i32.const 0")
}

/// Asks for 1024 more pages, ignores the answer and returns an empty `ok`.
pub fn grow_then_return() -> Vec<u8> {
    core_verb(
        "",
        "(drop (memory.grow (i32.const 1024)))
         (i32.store8 (i32.const 512) (i32.const 0))
         (i32.store (i32.const 516) (i32.const 640))
         (i32.store (i32.const 520) (i32.const 0))
         i32.const 512",
    )
}

/// The trivial verb, with a passive data segment of `bytes` bytes so its artifact grows with it.
pub fn padded_by_data(bytes: usize) -> Vec<u8> {
    wat(&format!("(component (core module $pad (data \"{}\")) {INVOKE_FIELDS})", "a".repeat(bytes)))
}

/// Recurses without bound.
pub fn recurse() -> Vec<u8> {
    core_verb(
        "(func $r (param i32) (result i32) (call $r (i32.add (local.get 0) (i32.const 1))))",
        "(drop (call $r (i32.const 0))) i32.const 0",
    )
}

/// `wasm` compiled by the compiler build, once per distinct component.
pub fn compiled(wasm: &[u8]) -> Envelope {
    static CACHE: OnceLock<Mutex<HashMap<[u8; 32], Envelope>>> = OnceLock::new();
    let key = crate::frame::sha256(wasm);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(e) = cache.lock().expect("cache").get(&key) {
        return e.clone();
    }
    let env = Pair::get().validate(wasm).unwrap_or_else(|e| panic!("VALIDATE refused a fixture: {}: {}", e.code, e.message));
    cache.lock().expect("cache").insert(key, env.clone());
    env
}

/// Fuel and memory generous enough for any fixture below the ceilings.
pub const FUEL: u64 = 10_000_000_000;
pub const MEMORY: u64 = 64 * 1024 * 1024;

/// A verb component that also holds `modules` core instances of one module with `globals` i64
/// globals each. A global costs 16 bytes of instance state, so the pool's 1 MiB limits are reached
/// by count, not by bytes of component.
pub fn globals_component(globals: usize, modules: usize) -> Vec<u8> {
    let mut s = String::from("(component (core module $g ");
    for _ in 0..globals {
        s.push_str("(global i64 (i64.const 0))");
    }
    s.push(')');
    for _ in 0..modules {
        s.push_str("(core instance (instantiate $g))");
    }
    s.push_str(INVOKE_FIELDS);
    s.push(')');
    wat(&s)
}

/// A verb whose `invoke` has a very long name and recurses a few frames before `unreachable`.
pub fn long_named_trap(name_len: usize) -> Vec<u8> {
    let name = "N".repeat(name_len);
    core_verb(
        &format!("(func ${name} (param i32) (if (local.get 0) (then (call ${name} (i32.sub (local.get 0) (i32.const 1)))) (else unreachable)))"),
        &format!("(call ${name} (i32.const 40)) i32.const 0"),
    )
}

/// Grows memory one page at a time, `attempts` times, and answers how many grows were served as
/// four little-endian bytes.
pub fn grow_in_steps(attempts: u32) -> Vec<u8> {
    grow_in_steps_from(1, attempts)
}

/// `grow_in_steps` for a memory that starts at `pages`: the doubling capacities, and so the runner's
/// peak, depend on where it starts.
pub fn grow_in_steps_from(pages: u32, attempts: u32) -> Vec<u8> {
    core_verb_pages(
        pages,
        "",
        &format!(
            "(local $n i32) (local $i i32)
         (loop $l
           (if (i32.ne (memory.grow (i32.const 1)) (i32.const -1))
             (then (local.set $n (i32.add (local.get $n) (i32.const 1)))))
           (local.set $i (i32.add (local.get $i) (i32.const 1)))
           (br_if $l (i32.lt_u (local.get $i) (i32.const {attempts}))))
         (i32.store (i32.const 640) (local.get $n))
         (i32.store8 (i32.const 512) (i32.const 0))
         (i32.store (i32.const 516) (i32.const 640))
         (i32.store (i32.const 520) (i32.const 4))
         i32.const 512"
        ),
    )
}

/// From one page, grows by `memory.size + 1` until 8,191 pages, then by one page, and answers how
/// many grows were served as four little-endian bytes: the doubling worst case for the 512 MiB cap.
pub fn grow_by_size_plus_one() -> Vec<u8> {
    core_verb_pages(
        1,
        "",
        "(local $n i32)
  (block $done (loop $l
    (br_if $done (i32.ge_u (memory.size) (i32.const 8191)))
    (br_if $done (i32.eq (memory.grow (i32.add (memory.size) (i32.const 1))) (i32.const -1)))
    (local.set $n (i32.add (local.get $n) (i32.const 1)))
    (br $l)))
  (if (i32.ne (memory.grow (i32.const 1)) (i32.const -1))
    (then (local.set $n (i32.add (local.get $n) (i32.const 1)))))
  (i32.store (i32.const 640) (local.get $n))
  (i32.store8 (i32.const 512) (i32.const 0))
  (i32.store (i32.const 516) (i32.const 640))
  (i32.store (i32.const 520) (i32.const 4))
  i32.const 512",
    )
}
