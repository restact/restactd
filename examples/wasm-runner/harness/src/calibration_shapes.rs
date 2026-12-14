//! Generators for the components `tests/calibrate.rs` measures. Each one stresses a different part of
//! a compile or an instantiation; the sizes come from `scaled`, which fits a generator's single size
//! parameter to a byte target.
use std::fmt::Write as _;

use crate::pool_shapes::INVOKE;

fn component(fields: &str) -> Vec<u8> {
    raw(&format!("{fields}{INVOKE}"))
}

/// A component whose fields already include the world's `invoke` export.
fn raw(fields: &str) -> Vec<u8> {
    wat::parse_str(format!("(component {fields})")).unwrap_or_else(|e| panic!("calibration shape is invalid WAT: {e}"))
}

fn lcg(s: &mut u64) -> u32 {
    *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (*s >> 33) as u32
}

/// `gen` at the size parameter whose output is closest to `target` bytes, with that parameter.
pub fn scaled(gen: &dyn Fn(usize) -> Vec<u8>, target: usize) -> (Vec<u8>, usize) {
    let (a, b) = (16usize, 48usize);
    let (la, lb) = (gen(a).len() as f64, gen(b).len() as f64);
    let per = ((lb - la) / (b - a) as f64).max(0.01);
    let base = la - per * a as f64;
    let mut n = (((target as f64 - base) / per) as usize).max(1);
    let mut out = gen(n);
    for _ in 0..2 {
        if out.len().abs_diff(target) * 100 <= target {
            break;
        }
        let per = (out.len() as f64 - base) / n as f64;
        n = (((target as f64 - base) / per) as usize).max(1);
        out = gen(n);
    }
    (out, n)
}

/// Code-heavy verb: `funcs` functions of mixed integer, float, memory, branch, loop and call code,
/// the shape ordinary compiled code has (compile cost follows code, not data).
pub fn code_heavy(funcs: usize) -> Vec<u8> {
    let mut w = String::from("(core module $x (memory 1)\n");
    let mut s = 1u64;
    for f in 0..funcs {
        let _ = writeln!(w, "(func $f{f} (param i32 i32) (result i32) (local i32 i32 i32 i32 i32)");
        for _ in 0..48 {
            let (a, b, c) = (2 + lcg(&mut s) % 4, 2 + lcg(&mut s) % 4, 2 + lcg(&mut s) % 4);
            let k = lcg(&mut s) % 4096;
            match lcg(&mut s) % 9 {
                0 => { let _ = write!(w, "(local.set {a} (i32.add (local.get {b}) (i32.const {k})))"); }
                1 => { let _ = write!(w, "(local.set {a} (i32.mul (i32.xor (local.get {b}) (local.get {c})) (i32.const {k})))"); }
                2 => { let _ = write!(w, "(i32.store offset={k} (i32.and (local.get {a}) (i32.const 4095)) (local.get {b}))"); }
                3 => { let _ = write!(w, "(local.set {a} (i32.load offset={k} (i32.and (local.get {b}) (i32.const 4095))))"); }
                4 => { let _ = write!(w, "(if (i32.lt_u (local.get {a}) (local.get {b})) (then (local.set {c} (i32.sub (local.get {c}) (i32.const {k})))) (else (local.set {c} (i32.shl (local.get {a}) (i32.const 3)))))"); }
                5 => { let _ = write!(w, "(block (br_if 0 (i32.eqz (local.get {a}))) (local.set {b} (i32.rotl (local.get {b}) (i32.const {})))) ", k % 31); }
                6 => { let _ = write!(w, "(local.set 6 (i32.const 0)) (loop $l (local.set {a} (i32.add (local.get {a}) (local.get 6))) (local.set 6 (i32.add (local.get 6) (i32.const 1))) (br_if $l (i32.lt_u (local.get 6) (i32.const 8))))"); }
                7 => { let _ = write!(w, "(local.set {a} (i32.trunc_sat_f64_s (f64.mul (f64.convert_i32_s (local.get {b})) (f64.const 1.5))))"); }
                _ if f > 0 => { let j = lcg(&mut s) as usize % f; let _ = write!(w, "(local.set {a} (call $f{j} (local.get {b}) (local.get {c})))"); }
                _ => { let _ = write!(w, "(local.set {a} (i32.clz (local.get {b})))"); }
            }
            w.push('\n');
        }
        w += "(i32.add (local.get 2) (local.get 3)))\n";
    }
    w += ")";
    component(&w)
}

/// One-function-at-a-time stress on register allocation: `values` loads all live at once, then summed.
/// Split across functions to stay under the body cap.
pub fn live_values(values: usize) -> Vec<u8> {
    const PER: usize = 16_000;
    let mut w = String::from("(core module $x (memory 1)\n");
    let mut left = values;
    while left > 0 {
        let n = left.min(PER);
        left -= n;
        w += "(func (param i32) (result i32)\n";
        for i in 0..n {
            let _ = write!(w, "local.get 0 i32.load offset={} ", (i % 1000) * 4);
        }
        for _ in 1..n {
            w += "i32.add ";
        }
        w += ")\n";
    }
    w += ")";
    component(&w)
}

/// Deeply nested blocks closed by one large `br_table`, `depth` levels in all, split across functions.
pub fn nested_br_table(depth: usize) -> Vec<u8> {
    const PER: usize = 20_000;
    let mut w = String::from("(core module $x\n");
    let mut left = depth;
    while left > 0 {
        let d = left.min(PER);
        left -= d;
        w += "(func (param i32) (result i32) ";
        w += &"block (result i32) ".repeat(d);
        w += "i32.const 0 local.get 0 br_table ";
        for i in 0..=d {
            let _ = write!(w, "{i} ");
        }
        w += &"end ".repeat(d);
        w += ")\n";
    }
    w += ")";
    component(&w)
}

/// One function of `depth` nested blocks closed by a `br_table` over all of them. The body must stay
/// under wasmparser's 128 KiB, which caps `depth` near 26,000.
pub fn nested_br_table_one(depth: usize) -> Vec<u8> {
    let mut w = String::from("(core module $x (func (param i32) (result i32) ");
    w += &"block (result i32) ".repeat(depth);
    w += "i32.const 0 local.get 0 br_table ";
    for i in 0..=depth {
        let _ = write!(w, "{i} ");
    }
    w += &"end ".repeat(depth);
    w += "))";
    component(&w)
}

/// `funcs` empty functions in one core module, never instantiated: the per-function compile term.
pub fn empty_funcs(funcs: usize) -> Vec<u8> {
    component(&format!("(core module $x {})", "(func)".repeat(funcs)))
}

/// `empty_funcs` with every function named in an `elem declare`, so each one escapes and gets a
/// trampoline and a function-reference entry.
pub fn empty_funcs_escaped(funcs: usize) -> Vec<u8> {
    let names: Vec<String> = (0..funcs).map(|i| i.to_string()).collect();
    component(&format!("(core module $x {} (elem declare func {}))", "(func)".repeat(funcs), names.join(" ")))
}

/// Functions that each declare tens of thousands of locals (alternating types, so no run-length
/// grouping), `locals` in all.
pub fn many_locals(locals: usize) -> Vec<u8> {
    const PER: usize = 40_000;
    let mut w = String::from("(core module $x\n");
    let mut left = locals;
    while left > 0 {
        let n = left.min(PER);
        left -= n;
        w += "(func (result i32) (local ";
        for i in 0..n {
            w += ["i32 ", "i64 ", "f32 ", "f64 "][i % 4];
        }
        w += ") (drop (local.get 0)) i32.const 0)\n";
    }
    w += ")";
    component(&w)
}

/// A complete binary tree of nested components, `depth` deep, instantiated from the root: stresses
/// the inliner and translation, with almost no code. `depth = 10` is the 2048 flattened-instance cap.
pub fn instance_tree(depth: usize) -> Vec<u8> {
    // Depth 10 is 2048 instances; a second instantiation of the leaf is the 2049th.
    // The verb's root plus the depth-10 chain below it flatten to exactly 2048 instances, the cap itself.
    let leaf = "(type $r (resource (rep i32))) (core func (canon resource.new $r)) (core func (canon resource.rep $r))";
    let mut w = format!("(component $m0 {leaf})");
    for k in 1..=depth {
        let _ = write!(w, " (component $m{k} (instance (instantiate $m{p})) (instance (instantiate $m{p})))", p = k - 1);
    }
    let _ = write!(w, " (instance (instantiate $m{depth}))");
    component(&w)
}

/// A nested component holding one module of `globals` i64 globals, instantiated once: translation
/// work that grows with bytes and no code.
pub fn nested_globals(globals: usize) -> Vec<u8> {
    crate::pool_shapes::nested(globals, 1)
}

/// One module of 100 memories (the wasmparser limit) with `pairs` one-byte data segments at each end of
/// every memory: an initialisation image per memory. restactd's pool refuses more than one memory per
/// module, after the compile.
pub fn memories_one_module(pairs: usize) -> Vec<u8> {
    let mut w = String::from("(core module $x\n");
    for m in 0..100 {
        let _ = writeln!(w, "(memory $m{m} 1)");
    }
    for m in 0..100 {
        for p in 0..pairs {
            let _ = write!(w, "(data (memory $m{m}) (i32.const {p}) \"a\") (data (memory $m{m}) (i32.const {}) \"b\") ", 65535 - p);
        }
        w.push('\n');
    }
    w += ")";
    component(&w)
}

/// 200 modules of one memory each (within restactd's one-memory-per-module and 256-memory limits),
/// `pairs` data segments at each end of each memory, every module instantiated once.
pub fn memories_many_modules(pairs: usize) -> Vec<u8> {
    let mut w = String::new();
    for m in 0..200 {
        let _ = write!(w, "(core module $x{m} (memory 1) ");
        for p in 0..pairs {
            let _ = write!(w, "(data (i32.const {p}) \"a\") (data (i32.const {}) \"b\") ", 65535 - p);
        }
        let _ = writeln!(w, ")(core instance (instantiate $x{m}))");
    }
    component(&w)
}

/// One module with one funcref table of `entries` elements, fully filled by one active element
/// segment: a precomputed table image. restactd's pool allows 100,000 elements.
pub fn table_filled(entries: usize) -> Vec<u8> {
    component(&format!(
        "(core module $x (func $f) (table {entries} funcref) (elem (i32.const 0) func {}))(core instance (instantiate $x))",
        "$f ".repeat(entries)
    ))
}

/// `tables` funcref tables of 1,048,576 elements, one element each at the far end (ADR-0164's driver).
pub fn tables_hostile(tables: usize) -> Vec<u8> {
    let mut w = String::from("(core module $x (func $f)\n");
    for i in 0..tables {
        let _ = writeln!(w, "(table $t{i} 1048576 funcref) (elem (table $t{i}) (i32.const 1048575) func $f)");
    }
    w += ")";
    component(&w)
}

/// A core module importing `imports` functions, instantiated with an inline instance of that many
/// exports: a long instantiation import list.
pub fn import_list(imports: usize) -> Vec<u8> {
    let mut w = String::from("(core module $c (func (export \"f\")))(core instance $c (instantiate $c))(core func $f (alias core export $c \"f\"))\n(core instance $args ");
    for i in 0..imports {
        let _ = write!(w, "(export \"f{i}\" (func $f)) ");
    }
    w += ")\n(core module $u ";
    for i in 0..imports {
        let _ = write!(w, "(import \"a\" \"f{i}\" (func)) ");
    }
    w += ")(core instance (instantiate $u (with \"a\" (instance $args))))";
    component(&w)
}

/// What the lifted side and the lowered side of an adapter pair each use for strings.
#[derive(Clone, Copy)]
pub enum Pair {
    /// One string, utf16 lifted and utf8 lowered: a transcoding adapter of the smallest signature.
    Utf16ToUtf8,
    /// Eight strings, latin1+utf16 lifted and utf8 lowered, the dearest transcoding.
    Latin1ToUtf8Wide,
    /// A record of strings reached through an instance-exported type alias, depth 4.
    OpaqueAlias,
}

fn sig(p: Pair) -> (String, String, &'static str, &'static str, &'static str) {
    // (the lifting side's types, the lowering side's types, param list, lift encoding, lower encoding)
    let strings = |n: usize| (0..n).map(|i| format!("(param \"p{i}\" string)")).collect::<Vec<_>>().join(" ");
    match p {
        Pair::Utf16ToUtf8 => (String::new(), String::new(), "(param \"p0\" string)", "utf16", "utf8"),
        Pair::Latin1ToUtf8Wide => (String::new(), String::new(), Box::leak(strings(8).into_boxed_str()), "latin1+utf16", "utf8"),
        Pair::OpaqueAlias => {
            // Each level is exported by the lifting side and imported, as an equal type, by the lowering side.
            let rec = |i: usize, inner: &str| match i {
                0 => "(type $r0 (record (field \"a\" string) (field \"b\" string)))".to_string(),
                _ => format!("(type $r{i} (record (field \"x\" {inner}) (field \"y\" {inner})))"),
            };
            let (mut ta, mut tb) = (String::new(), String::new());
            for i in 0..4 {
                let inner = format!("$e{}", i.max(1) - 1);
                ta += &format!("{} (export $e{i} \"t{i}\" (type $r{i})) ", rec(i, &inner));
                tb += &format!("{} (import \"t{i}\" (type $e{i} (eq $r{i}))) ", rec(i, &inner));
            }
            (ta, tb, "(param \"p\" $e3)", "latin1+utf16", "utf8")
        }
    }
}

/// `pairs` cross-component calls, each lifted with one string encoding and lowered with another, so
/// the inliner builds a transcoding adapter for each and Cranelift compiles it.
pub fn adapters(pairs: usize, kind: Pair) -> Vec<u8> {
    let (types_a, types_b, params, lift_enc, lower_enc) = sig(kind);
    // Eight strings flatten to 16 values; a record of sixteen strings is passed by pointer.
    let nparams = match kind {
        Pair::Utf16ToUtf8 => 2,
        Pair::Latin1ToUtf8Wide => 16,
        Pair::OpaqueAlias => 1,
    };
    let core_params = "(param i32)".repeat(nparams);
    let libc = "(core module $l (memory (export \"mem\") 1) (func (export \"realloc\") (param i32 i32 i32 i32) (result i32) i32.const 0))(core instance $l (instantiate $l))";
    let mut a = format!("(component $a {types_a} (core module $m (memory (export \"mem\") 1) (func (export \"realloc\") (param i32 i32 i32 i32) (result i32) i32.const 0) ");
    for i in 0..pairs {
        let _ = write!(a, "(func (export \"f{i}\") {core_params}) ");
    }
    a += ")(core instance $i (instantiate $m))\n";
    for i in 0..pairs {
        let _ = writeln!(a, "(func (export \"f{i}\") {params} (canon lift (core func $i \"f{i}\") (memory (core memory $i \"mem\")) (realloc (core func $i \"realloc\")) string-encoding={lift_enc}))");
    }
    a += ")";
    let mut b = format!("(component $b {types_b}\n");
    for i in 0..pairs {
        let _ = writeln!(b, "(import \"f{i}\" (func $f{i} {params}))");
    }
    let _ = writeln!(b, "{libc}");
    for i in 0..pairs {
        let _ = writeln!(b, "(core func $lo{i} (canon lower (func $f{i}) (memory (core memory $l \"mem\")) (realloc (core func $l \"realloc\")) string-encoding={lower_enc}))");
    }
    b += "(core instance $args ";
    for i in 0..pairs {
        let _ = write!(b, "(export \"f{i}\" (func $lo{i})) ");
    }
    b += ")(core module $u ";
    for i in 0..pairs {
        let _ = write!(b, "(import \"a\" \"f{i}\" (func {core_params})) ");
    }
    b += ")(core instance (instantiate $u (with \"a\" (instance $args)))))";
    let mut w = format!("{a}\n{b}\n(instance $ia (instantiate $a))\n");
    if matches!(kind, Pair::OpaqueAlias) {
        for i in 0..4 {
            let _ = writeln!(w, "(alias export $ia \"t{i}\" (type $ta{i}))");
        }
    }
    w += "(instance (instantiate $b ";
    if matches!(kind, Pair::OpaqueAlias) {
        for i in 0..4 {
            let _ = write!(w, "(with \"t{i}\" (type $ta{i})) ");
        }
    }
    for i in 0..pairs {
        let _ = write!(w, "(with \"f{i}\" (func $ia \"f{i}\")) ");
    }
    w += "))";
    component(&w)
}

/// A verb that answers its input unchanged, from a bump allocator that grows memory on demand, with
/// `filler_funcs` code-heavy functions around it so the component's artifact is as large as a real
/// verb's. With `worst_growth`, it first grows its memory by `memory.size + 1` pages until
/// `grow_to_pages`, the doubling worst case for a cap of that size.
pub fn echo_verb(filler_funcs: usize, grow_to_pages: Option<u32>) -> Vec<u8> {
    let filler = {
        let mut w = String::new();
        let mut s = 7u64;
        for f in 0..filler_funcs {
            let _ = write!(w, "(func $g{f} (param i32 i32) (result i32) (local i32 i32) ");
            for _ in 0..48 {
                let (k, a) = (lcg(&mut s) % 4096, 2 + lcg(&mut s) % 2);
                let _ = write!(w, "(local.set {a} (i32.add (i32.mul (local.get {}) (i32.const {k})) (i32.load offset={k} (i32.and (local.get {a}) (i32.const 4095))))) ", lcg(&mut s) % 2);
            }
            w += "(local.get 2))\n";
        }
        w
    };
    let grow = grow_to_pages.map_or(String::new(), |p| {
        format!(
            "(block $done (loop $l
               (br_if $done (i32.ge_u (memory.size) (i32.const {p})))
               (br_if $done (i32.eq (memory.grow (i32.add (memory.size) (i32.const 1))) (i32.const -1)))
               (br $l)))
             (drop (memory.grow (i32.const 1)))"
        )
    });
    raw(&format!(
        r#"(core module $x
  (memory (export "memory") 1)
  (global $top (mut i32) (i32.const 1024))
  (func (export "realloc") (param i32 i32 i32 i32) (result i32) (local $p i32) (local $end i32)
    (local.set $p (global.get $top))
    (local.set $end (i32.add (local.get $p) (local.get 3)))
    (global.set $top (local.get $end))
    (if (i32.gt_u (local.get $end) (i32.shl (memory.size) (i32.const 16)))
      (then (drop (memory.grow (i32.add (i32.shr_u (i32.sub (local.get $end) (i32.shl (memory.size) (i32.const 16))) (i32.const 16)) (i32.const 1))))))
    (local.get $p))
  {filler}
  (func (export "invoke") (param $p i32) (param $len i32) (result i32)
    {grow}
    (i32.store8 (i32.const 512) (i32.const 0))
    (i32.store (i32.const 516) (local.get $p))
    (i32.store (i32.const 520) (local.get $len))
    i32.const 512))
(core instance $i (instantiate $x))
(type $err0 (record (field "code" string) (field "message" string)))
(export $err "invocation-error" (type $err0))
(type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
(func (export "invoke") (type $f)
  (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#
    ))
}

/// A verb that loops until its fuel is spent, doing `kind`'s work per iteration.
pub fn burner(kind: Burn) -> Vec<u8> {
    let body = match kind {
        Burn::Spin => "(loop $l (br $l))".to_string(),
        Burn::Mixed => "(local $i i32) (local $a i32) (loop $l
            (local.set $a (i32.add (i32.mul (local.get $a) (i32.const 31)) (i32.load (i32.and (local.get $a) (i32.const 4092)))))
            (i32.store (i32.and (local.get $i) (i32.const 4092)) (local.get $a))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $l))".to_string(),
    };
    raw(&format!(
        r#"(core module $x
  (memory (export "memory") 1)
  (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
  (func (export "invoke") (param i32 i32) (result i32) {body} i32.const 0))
(core instance $i (instantiate $x))
(type $err0 (record (field "code" string) (field "message" string)))
(export $err "invocation-error" (type $err0))
(type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
(func (export "invoke") (type $f)
  (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#
    ))
}

/// What a burner does each iteration.
#[derive(Clone, Copy)]
pub enum Burn {
    /// A branch to itself: the cheapest fuel unit.
    Spin,
    /// Arithmetic, a load and a store.
    Mixed,
}

/// The inner memory cap in pages (`limits.max_inner_memory` of wasm-runner.json, 512 MiB), which each bulk fixture is sized to.
pub const BULK_PAGES: u32 = 8192;

/// The one bulk operation a `bulk` fixture does (ADR-0162's H6): Wasmtime charges fuel for these after they run, so
/// each runs to completion with no fuel check.
#[derive(Clone, Copy)]
pub enum Bulk {
    /// `memory.fill` of the whole memory (512 MiB less the first KiB).
    Fill,
    /// An overlapping `memory.copy` of 512 MiB less 64 KiB.
    Copy,
    /// One `memory.grow` from 1 page to the cap.
    Grow,
    /// No operation: a memory whose initial size is the cap, so the instantiation does the work.
    Instantiate,
}

/// A verb that does exactly one bulk operation on a 512 MiB memory and returns an empty `ok`.
pub fn bulk(op: Bulk) -> Vec<u8> {
    let (pages, op) = match op {
        Bulk::Fill => (BULK_PAGES, format!("(memory.fill (i32.const 1024) (i32.const 171) (i32.const {}))", BULK_PAGES as u64 * 65_536 - 1024)),
        Bulk::Copy => (BULK_PAGES, format!("(memory.copy (i32.const 65536) (i32.const 0) (i32.const {}))", (BULK_PAGES as u64 - 1) * 65_536)),
        // A refused grow returns -1; the fixture traps then, so a refusal is never timed as a success.
        Bulk::Grow => (1, format!("(if (i32.eq (memory.grow (i32.const {})) (i32.const -1)) (then unreachable))", BULK_PAGES - 1)),
        Bulk::Instantiate => (BULK_PAGES, String::new()),
    };
    raw(&format!(
        r#"(core module $x
  (memory (export "memory") {pages})
  (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024)
  (func (export "invoke") (param i32 i32) (result i32)
    {op}
    (i32.store8 (i32.const 512) (i32.const 0))
    (i32.store (i32.const 516) (i32.const 0))
    (i32.store (i32.const 520) (i32.const 0))
    i32.const 512))
(core instance $i (instantiate $x))
(type $err0 (record (field "code" string) (field "message" string)))
(export $err "invocation-error" (type $err0))
(type $f (func (param "input" (list u8)) (result (result (list u8) (error $err)))))
(func (export "invoke") (type $f)
  (canon lift (core func $i "invoke") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))"#
    ))
}

/// Defined functions summed over every core module in `wasm`, each module once.
pub fn defined_functions(wasm: &[u8]) -> u64 {
    use wasmparser::{Parser, Payload};
    Parser::new(0)
        .parse_all(wasm)
        .filter_map(|p| match p {
            Ok(Payload::CodeSectionStart { count, .. }) => Some(u64::from(count)),
            _ => None,
        })
        .sum()
}

/// `(compiled units, flattened component instances)` as restactd's deploy count measures them.
pub fn units(wasm: &[u8]) -> Option<(u64, u64)> {
    crate::component_count::count_compiled_units(wasm).ok().map(|c| (c.units, c.instances))
}

/// Deterministic arbitrary bytes, not compressible and not a valid artifact.
pub fn noise(len: usize) -> Vec<u8> {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        v.extend_from_slice(&lcg(&mut s).to_le_bytes());
    }
    v.truncate(len);
    v
}
