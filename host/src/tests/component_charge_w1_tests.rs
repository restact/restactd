//! The charge of a loaded component holds against hostile component shapes.
//!
//! Each cell runs in a child process (this test binary, re-executed on `w1_child_cell`), so no other test's
//! allocations move the numbers. The parent compiles and seals the component; the child turns off transparent
//! huge pages, reads the sealed entry into a buffer it keeps, takes its baseline, opens the entry as a reload does,
//! builds the `InstancePre` with an empty linker, forces the copy-on-write images, and measures three things apart:
//! the code (`image_range` length), the `memfd:wasm-memory-image` sizes, and the heap (`RssAnon` plus `VmSwap`
//! growth, less the code; `mallinfo2` needs `unsafe`, which the workspace forbids). The charge is computed from the
//! image and `census_of` on the shape's own artifact; the sum must stay within it. A shape the charge refuses (over
//! the artifact cap or the ceiling) is checked against the refusal predicate instead, and every refusal cell has
//! an accepted twin at the largest count the ceiling takes.
//!
//! Sizes: N is one past a power of two, where vectors hold the most spare room per item. The regular run scales
//! the shapes down; `RESTACT_W1_FULL=1` runs them at full size, twins included. Linux with glibc only.
//! `RESTACT_W1_ONLY=<substring>` runs the cells whose name contains it.
use crate::wasm_exec::component_charge::{
    census_of, component_charge, exceeds_ceiling, Census, C_TYPE_BYTE, MAX_ARTIFACT_BYTES,
};
use restact_cwasm::{open, seal, CacheKey, Fingerprint};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use wasmtime::component::{Component, Linker};
use wasmtime::{Config, Engine};

const CHILD_ENV: &str = "RESTACT_W1_CHILD";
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

/// What the charge must do with a shape.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Outcome {
    /// Accepted: measured, and within its charge.
    Accept,
    /// Over the artifact cap or the ceiling: the refusal predicate fires and nothing is measured.
    Refuse,
}

pub(crate) struct Shape {
    pub(crate) name: String,
    pub(crate) wasm: Vec<u8>,
    pub(crate) outcome: Outcome,
    /// For a refusal cell, the name of its accepted twin.
    pub(crate) twin: Option<String>,
}

fn shape(name: impl Into<String>, wat: String) -> Shape {
    let wasm = wat::parse_str(&wat).unwrap_or_else(|e| panic!("fixture is valid WAT: {e}"));
    Shape { name: name.into(), wasm, outcome: Outcome::Accept, twin: None }
}

/// A refusal cell, paired with the name of the accepted twin that must also run.
fn refusal(name: impl Into<String>, wat: String, twin: &str) -> Shape {
    Shape { outcome: Outcome::Refuse, twin: Some(twin.to_string()), ..shape(name, wat) }
}

fn core_module_component(body: &str) -> String {
    format!("(component (core module $m {body}) (core instance (instantiate $m)))")
}

fn funcs(n: usize, export: bool) -> String {
    (0..n).map(|i| if export { format!(r#"(func (export "f{i}"))"#) } else { "(func)".to_string() }).collect()
}

/// `n` distinct function types of `params` parameters and `results` results (distinct by the bits of the index).
fn types(n: usize, params: usize, results: usize) -> String {
    let list = |kw: &str, count: usize, i: usize| -> String {
        if count == 0 {
            return String::new();
        }
        let vals: String = (0..count).map(|b| if (i >> (b % 20)) & 1 == 1 { " i32" } else { " i64" }).collect();
        format!(" ({kw}{vals})")
    };
    (0..n).map(|i| format!("(type (func{}{}))", list("param", params, i), list("result", results, i))).collect()
}

fn globals(n: usize, export: bool) -> String {
    (0..n)
        .map(|i| {
            if export {
                format!(r#"(global (export "g{i}") i32 (i32.const {i}))"#)
            } else {
                format!("(global i32 (i32.const {i}))")
            }
        })
        .collect()
}

/// `n` entities of one kind, exporting all of them or only the highest index, which sizes the set of exported
/// indices with the fewest exports.
fn entities(n: usize, kind: &str, ty: &str, all: bool) -> String {
    (0..n)
        .map(|i| {
            if all || i + 1 == n {
                format!(r#"({kind} (export "e{i}") {ty})"#)
            } else {
                format!("({kind} {ty})")
            }
        })
        .collect()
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

/// `t` tables of 1,048,576 funcrefs, each with one index-encoded active segment of one entry at `offset`, addressed to its own table.
fn sparse_tables(t: usize, size: usize, offset: usize) -> String {
    format!(
        "(func) {}",
        (0..t)
            .map(|i| format!("(table {size} funcref) (elem (table {i}) (i32.const {offset}) func 0)"))
            .collect::<String>()
    )
}

/// Instance exports of `k` names at each of three levels, as D1's fan-out: `leaf` is one leaf export of the
/// first instance, `names` makes the name of export `i` at level `l`, and `ascription` follows the root's export.
fn fan_out(k: usize, lifted: bool, ascription: &str, versioned: bool) -> String {
    let leaf = |i: usize| {
        if lifted {
            format!(r#"(export "t{i}" (func $f))"#)
        } else {
            format!(r#"(export "t{i}" (type $t))"#)
        }
    };
    let name = |l: usize, i: usize| {
        if versioned {
            format!("w{l}:p{i}/i@1.{i}.0")
        } else {
            format!("{}{i}", ["a", "b"][l - 2])
        }
    };
    let first: String = (0..k).map(leaf).collect();
    let l2: String = (0..k).map(|i| format!(r#"(export "{}" (instance $i1))"#, name(2, i))).collect();
    let l3: String = (0..k).map(|i| format!(r#"(export "{}" (instance $i2))"#, name(3, i))).collect();
    let prelude = if lifted {
        r#"(core module $m (func (export "f"))) (core instance $ci (instantiate $m))
           (type $ft (func)) (func $f (type $ft) (canon lift (core func $ci "f")))"#
    } else {
        r#"(type $t (record (field "x" u32)))"#
    };
    format!(
        r#"(component {prelude} (instance $i1 {first}) (instance $i2 {l2}) (instance $i3 {l3})
            (export "root" (instance $i3) {ascription}))"#
    )
}

/// A name of three bytes from the 94 printable ASCII bytes, distinct for each `i` under 830,584, written as hex
/// escapes so no byte needs quoting.
fn three_byte_name(i: usize) -> String {
    [i / (94 * 94), (i / 94) % 94, i % 94].iter().map(|x| format!("\\{:02x}", 0x21 + x)).collect()
}

/// A core module of `count` repeated `name` custom sections, each holding only a module-name subsection (id 0, size
/// 4, length 3, three bytes): 13 bytes each, and Wasmtime interns every distinct name. `section` is the custom
/// section's name, so `nbme` makes the control that is never decoded as names (ADR-0168).
fn module_name_sections(count: usize, section: &str) -> String {
    let customs: String =
        (0..count).map(|i| format!(r#"(@custom "{section}" "\00\04\03{}")"#, three_byte_name(i))).collect();
    format!("(component (core module $m (func) {customs}) (core instance (instantiate $m)))")
}

/// A name of one to four lowercase letters, distinct for each `i` under 475,254.
fn short_name(mut i: usize) -> String {
    let mut out = String::new();
    loop {
        out.insert(0, (b'a' + (i % 26) as u8) as char);
        i /= 26;
        if i == 0 {
            return out;
        }
        i -= 1;
    }
}

/// `types` instance types of `per` exports each, each export of the same empty instance type, each type imported once:
/// every reference is converted and stored as an entry of the component type tables, from a few encoded bytes, with
/// one import and no export names beyond the types' own. The parser caps a scope at 4,096 instances, so a count past
/// that takes several types.
fn instance_types(types: usize, per: usize) -> String {
    let one = |t: usize| {
        let exports: String =
            (0..per).map(|i| format!(r#"(export "{}" (instance (type $e)))"#, short_name(i))).collect();
        format!(r#"(type $big{t} (instance (type $e (instance)) {exports})) (import "x{t}" (instance (type $big{t})))"#)
    };
    format!("(component {})", (0..types).map(one).collect::<Vec<_>>().join(" "))
}

/// `types` instance types of `per` exports each, each export a component type (`(type $e (component))`) with a
/// one-character name, the instance types exported so an empty linker satisfies them: the densest kind of the
/// pooled component type tables, from the fewest encoded bytes.
fn component_types(types: usize, per: usize) -> String {
    let one = |t: usize| {
        let exports: String =
            (0..per).map(|i| format!(r#"(export "{}" (component (type $e)))"#, short_name(i))).collect();
        format!(r#"(type $big{t} (instance (type $e (component)) {exports})) (export "x{t}" (type $big{t}))"#)
    };
    format!("(component {})", (0..types).map(one).collect::<Vec<_>>().join(" "))
}

/// The hostile shapes at the sizes of this run.
fn hostile_shapes() -> Vec<Shape> {
    let full = full();
    let (n, m) = if full { (65_537usize, 63usize) } else { (4_097, 8) };
    let big_types = if full { 381 } else { 33 };
    let modules = if full { 999 } else { 101 };
    let long_names = if full { 4_000 } else { 65 };
    let mut v = Vec::new();

    v.push(shape("tiny", core_module_component("(func)")));
    v.push(shape(format!("funcs-{n}"), core_module_component(&funcs(n, false))));
    v.push(shape(format!("exported-funcs-{n}"), core_module_component(&funcs(n, true))));
    v.push(shape(format!("exported-globals-{n}"), core_module_component(&globals(n, true))));
    v.push(shape(format!("globals-{n}"), core_module_component(&globals(n, false))));
    // Wasmtime keeps a set of exported indices for globals, tables and memories. 100 is the most memories a
    // module may declare.
    for (kind, ty, count) in [("global", "i32 (i32.const 0)", n), ("table", "0 funcref", n), ("memory", "0", 100)] {
        for (which, all) in [("top", false), ("all", true)] {
            let name = format!("export-set-{which}-{kind}-{count}");
            v.push(shape(name, core_module_component(&entities(count, kind, ty, all))));
        }
    }
    v.push(shape(format!("passive-data-{n}"), core_module_component(&passive_data(n))));

    // Sixteen valtypes a type: accepted when scaled; at full size it is charged over the ceiling, with the largest
    // count under it as the twin.
    let t16 = |count: usize| core_module_component(&format!("{} (func (type 0))", types(count, 16, 0)));
    if full {
        v.push(refusal(format!("types16-{n}"), t16(n), "types16-32769"));
        v.push(shape("types16-32769", t16(32_769)));
    } else {
        v.push(shape(format!("types16-{n}"), t16(n)));
    }
    // The two type coefficients apart: one valtype a type, and the most a type may have.
    // Each type takes the one before as its one parameter, so all `n` are distinct (identical ones intern once).
    let chain: String = (0..n)
        .map(|i| {
            if i == 0 {
                "(type $t0 (func))".to_string()
            } else {
                format!("(type $t{i} (func (param (ref null $t{}))))", i - 1)
            }
        })
        .collect();
    v.push(shape(format!("types1-{n}"), core_module_component(&format!("{chain} (func (type $t0))"))));
    v.push(shape(
        format!("types1000x1000-{big_types}"),
        core_module_component(&format!("{} (func)", types(big_types, 1000, 1000))),
    ));
    if full {
        // As many of those types as the 10 MiB upload cap allows; the 381-type cell above is its twin.
        v.push(refusal(
            "types1000x1000-2000",
            core_module_component(&format!("{} (func)", types(2_000, 1000, 1000))),
            "types1000x1000-381",
        ));
    }

    v.push(shape(format!("dense-{m}"), core_module_component(&dense(m))));
    let (dm, df) = if full { (32usize, 32_769usize) } else { (8, n) };
    v.push(shape(
        format!("dense-{dm}+exported-funcs-{df}"),
        core_module_component(&format!("{} {}", dense(dm), funcs(df, true))),
    ));

    // Active data that folds into one static image, and active data spread past the dense guarantee.
    let folded: String = (0..n).map(|i| format!(r#"(data (i32.const {i}) "x")"#)).collect();
    v.push(shape(format!("active-data-folded-{n}"), core_module_component(&format!("(memory 2) {folded}"))));
    let spread: String = (0..n).map(|i| format!(r#"(data (i32.const {}) "x")"#, i * 60)).collect();
    v.push(shape(format!("active-data-spread-{n}"), core_module_component(&format!("(memory 64) {spread}"))));

    // Element segments (I1): the contents are startup code, so the loaded heap must not follow the entry count.
    // One passive segment per encoding at the upload cap, and 100,000 one-entry segments.
    // At 18 B of code an entry, ten million indices are over the artifact cap, so that cell is a refusal and the
    // twin is the count that fits.
    let index_cell = |entries: usize| {
        let idx: String = " 0".repeat(entries);
        core_module_component(&format!("(table 1 funcref) (func) (elem func{idx})"))
    };
    let expr_cell = |entries: usize| {
        let expr: String = " (ref.func 0)".repeat(entries);
        core_module_component(&format!("(table 1 funcref) (func) (elem funcref{expr})"))
    };
    if full {
        v.push(refusal("elem-index-passive-10000000", index_cell(10_000_000), "elem-index-passive-3500000"));
        v.push(shape("elem-index-passive-3500000", index_cell(3_500_000)));
        v.push(shape("elem-expr-passive-3500000", expr_cell(3_500_000)));
    } else {
        v.push(shape("elem-index-passive-100000", index_cell(100_000)));
        v.push(shape("elem-expr-passive-100000", expr_cell(100_000)));
    }
    let one_each: String = (0..100_000).map(|_| "(elem func 0)").collect();
    v.push(shape(
        "elem-100000-one-entry-segments",
        core_module_component(&format!("(table 1 funcref) (func) {one_each}")),
    ));

    // Sparse precomputed slots: one one-entry segment at the top of each table of 1,048,576 funcrefs.
    // Scaled, the offset is 4,096 and the tables are that size.
    if full {
        v.push(refusal(
            "sparse-slots-100-tables",
            core_module_component(&sparse_tables(100, 1_048_576, 1_048_575)),
            "sparse-slots-6-tables",
        ));
        v.push(shape("sparse-slots-6-tables", core_module_component(&sparse_tables(6, 1_048_576, 1_048_575))));
    } else {
        v.push(shape("sparse-slots-100-tables-4096", core_module_component(&sparse_tables(100, 4_097, 4_096))));
    }
    let tables: String = (0..100).map(|_| "(table 1 funcref)".to_string()).collect();
    v.push(shape("tables-100", core_module_component(&tables)));

    // Imports satisfied inside the component: module B imports what module A exports.
    // Each import interns two strings (field 19), so 65,537 is charged over the ceiling: its refusal stays, and the
    // twin is one past seven-eighths of 2^15, where the two string pools and the export index map hold the most room.
    let imports = |count: usize| {
        let a_exports = funcs(count, true);
        let b_imports: String = (0..count).map(|i| format!(r#"(import "a" "f{i}" (func))"#)).collect();
        format!(
            "(component (core module $a {a_exports}) (core module $b {b_imports}) (core instance $ia (instantiate $a)) (core instance (instantiate $b (with \"a\" (instance $ia)))))"
        )
    };
    if full {
        v.push(refusal("imports-65537", imports(65_537), "imports-28673"));
        v.push(shape("imports-28673", imports(28_673)));
    } else {
        v.push(shape(format!("imports-{n}"), imports(n)));
    }

    // Exports with long names, and a large names section.
    let name = "n".repeat(1000);
    let long: String = (0..long_names).map(|i| format!(r#"(func (export "{name}{i}"))"#)).collect();
    v.push(shape(format!("long-export-names-{long_names}"), core_module_component(&long)));
    let named: String =
        (0..n).map(|i| format!("(func $a_rather_long_function_name_for_the_names_section_{i})")).collect();
    v.push(shape(format!("names-section-{n}"), core_module_component(&named)));

    // Module names in repeated `name` sections: 13 upload bytes a distinct name, interned in each module's string
    // pool with nothing else counting them. Scaled N is seven-eighths of 4,096 plus one, where the pool's hash table
    // holds the most room per string. At full size it is a refusal at the most the 10 MiB upload cap holds, with a
    // twin at seven-eighths of 2^19 plus one. Each cell has a control of the same bytes under the section name
    // `nbme`, whose heap must not grow with N: the heap follows the interned names, not the section count.
    if full {
        v.push(refusal("module-names-806000", module_name_sections(806_000, "name"), "module-names-458753"));
        v.push(shape("module-names-458753", module_name_sections(458_753, "name")));
        v.push(shape("module-names-control-806000", module_name_sections(806_000, "nbme")));
        v.push(shape("module-names-control-458753", module_name_sections(458_753, "nbme")));
    } else {
        v.push(shape("module-names-3585", module_name_sections(3_585, "name")));
        v.push(shape("module-names-control-3585", module_name_sections(3_585, "nbme")));
    }

    // Field 12's density: N entries of the component type tables that are not interned, each from a few bytes.
    // Full size is past serde's preallocation of the instance table, and the refusal is the most the upload cap holds.
    if full {
        v.push(refusal("instance-types-240x4000", instance_types(240, 4_000), "instance-types-36x4000"));
        v.push(shape("instance-types-36x4000", instance_types(36, 4_000)));
    } else {
        v.push(shape("instance-types-2x2049", instance_types(2, 2_049)));
    }

    // Field 12's densest kind: component types measure about 35 B of heap per encoded byte against the instance
    // kind's 28 B, so a refit of field 12 must come from this cell, not the instance-only one. Full size is past
    // `TypeComponent`'s 10,922-slot preallocation: 421 types of 26 exports.
    if full {
        v.push(shape("component-types-421x26", component_types(421, 26)));
    } else {
        v.push(shape("component-types-38x26", component_types(38, 26)));
    }

    // Module type duplicates: one module declaring `n` identical types.
    let dup: String = (0..n).map(|_| "(type (func))").collect();
    v.push(shape(format!("module-type-duplicates-{n}"), core_module_component(&format!("{dup} (func (type 0))"))));

    // Many modules (up to 1,000 may be declared), and many fused adapter modules: a chain of instances of one
    // component, each lowering the previous one's lifted function, so each adapter depends on the one before.
    let mods: String = (0..modules).map(|_| "(core module (func))".to_string()).collect();
    v.push(shape(format!("modules-{modules}"), format!("(component {mods})")));
    let depth = if full { 400 } else { 40 };
    let chain: String = (1..=depth)
        .map(|i| format!(r#"(instance $i{i} (instantiate $c (with "f" (func $i{} "f"))))"#, i - 1))
        .collect();
    v.push(shape(
        format!("adapters-{depth}"),
        format!(
            r#"(component
                (component $base (core module $m (func (export "f") (param i32) (result i32) local.get 0))
                  (core instance $i (instantiate $m))
                  (func (export "f") (param "x" u32) (result u32) (canon lift (core func $i "f"))))
                (component $c (import "f" (func $f (param "x" u32) (result u32)))
                  (core func $low (canon lower (func $f)))
                  (core module $m (import "" "f" (func (param i32) (result i32)))
                    (func (export "f") (param i32) (result i32) local.get 0 call 0))
                  (core instance $i (instantiate $m (with "" (instance (export "f" (func $low))))))
                  (func (export "f") (param "x" u32) (result u32) (canon lift (core func $i "f"))))
                (instance $i0 (instantiate $base)) {chain})"#
        ),
    ));

    // Export fan-out: about 2 KB of upload, k^3 leaves. Refused at full size with k = 70 (the parser caps effective type size at 1,000,000); scaled to k = 16.
    // The twin has the most a kept entry carries: versioned interface names and a leaf annotation.
    // An `(instance)` ascription keeps one export item, but its type tables still carry every leaf's type.
    let k = if full { 70 } else { 16 };
    for (label, lifted, asc, kk) in
        [("type", false, "", 38), ("lifted", true, "", 39), ("type-ascribed", false, "(instance)", 55)]
    {
        if full {
            let twin = format!("fan-out-{label}-twin");
            v.push(refusal(format!("fan-out-{label}-{k}"), fan_out(k, lifted, asc, false), &twin));
            v.push(shape(twin, fan_out(kk, lifted, asc, true)));
        } else {
            v.push(shape(format!("fan-out-{label}-{k}"), fan_out(k, lifted, asc, false)));
        }
    }

    // Nested instantiation: a module importing 1,000 functions, in a nested component instantiated many times.
    let (imports, reps) = if full { (1_000, 2_000) } else { (100, 129) };
    let provided = funcs(imports, true);
    let wanted: String = (0..imports).map(|i| format!(r#"(import "a" "f{i}" (func))"#)).collect();
    let nested = |count: usize| -> String {
        let insts: String = (0..count).map(|_| "(instance (instantiate $c))").collect();
        format!(
            r#"(component (component $c (core module $a {provided}) (core module $b {wanted})
                 (core instance $ia (instantiate $a)) (core instance (instantiate $b (with "a" (instance $ia)))))
               {insts})"#
        )
    };
    if full {
        v.push(refusal(format!("nested-instantiation-{reps}"), nested(reps), "nested-instantiation-500"));
        v.push(shape("nested-instantiation-500", nested(500)));
    } else {
        v.push(shape(format!("nested-instantiation-{reps}"), nested(reps)));
    }
    // No arguments: a module of no imports instantiated 2,048 times (field 15 alone), and the most the parser allows.
    let none = |count: usize| -> String {
        let insts: String = (0..count).map(|_| "(instance (instantiate $c))").collect();
        format!("(component (component $c (core module $m (func)) (core instance (instantiate $m))) {insts})")
    };
    v.push(shape("nested-no-arguments-2048", none(2_048)));
    // The parser caps a component at 4,096 instances, so the count past serde's preallocation step is out of reach;
    // the largest buildable count stands in.
    if full {
        v.push(shape("nested-no-arguments-4000", none(4_000)));
    }

    // Component types with one-character names: exported functions of 700 parameters each, so each function type
    // is hundreds of one- and two-character names (a locally defined record cannot be exported unnamed, and naming
    // each would charge the export tables instead). The parameters spill into memory, so each function lifts with a
    // memory and a realloc. Each type is distinct, since the type tables intern identical ones.
    let kinds = ["u8", "u16", "u32", "u64", "s8", "s16", "string", "(list u8)", "(option u8)"];
    let name = |p: usize| -> String {
        let l = |x: usize| (b'a' + (x % 26) as u8) as char;
        if p < 26 {
            l(p).to_string()
        } else {
            format!("{}{}", l(p / 26 - 1), l(p))
        }
    };
    let build = |funcs_n: usize| -> String {
        let fs: String = (0..funcs_n).map(|i| format!(r#"(func (export "f{i}") (param i32))"#)).collect();
        let mut comp = format!(
            r#"(component (core module $m (memory (export "m") 1) (func (export "r") (param i32 i32 i32 i32) (result i32) i32.const 0) {fs})
                (core instance $i (instantiate $m)) (alias core export $i "m" (core memory $mem))
                (alias core export $i "r" (core func $realloc)) "#
        );
        for i in 0..funcs_n {
            let params: String = (0..700)
                .map(|p| format!(r#" (param "{}" {})"#, name(p), kinds[(i / 3usize.pow((p % 9) as u32 / 2)) % 9]))
                .collect();
            comp.push_str(&format!(r#"(func (export "g{i}") {params} (canon lift (core func $i "f{i}") (memory $mem) (realloc $realloc))) "#));
        }
        comp.push(')');
        comp
    };
    // The parser caps effective type size at 1,000,000, which bounds the refusal at 1,100 functions.
    if full {
        v.push(refusal("component-type-names-1100", build(1_100), "component-type-names-300"));
        v.push(shape("component-type-names-300", build(300)));
    } else {
        v.push(shape("component-type-names-100", build(100)));
    }

    // Canonical lifts and lowers: refused at 65,537 pairs (hostile only: the runners have 43 and 47 lowerings);
    // the twin is the largest count the ceiling takes, 32,769.
    let lifts = |count: usize| -> String {
        let items: String = (0..count)
            .map(|i| format!(r#"(core func $p{i} (alias core export $i "p{i}")) (func $l{i} (type $t) (canon lift (core func $i "f{i}") (post-return $p{i}))) (export "l{i}" (func $l{i})) (core func $w{i} (canon lower (func $l{i})))"#))
            .collect();
        let imports: String = (0..count).map(|i| format!(r#"(import "" "w{i}" (func))"#)).collect();
        let args: String = (0..count).map(|i| format!(r#"(export "w{i}" (func $w{i}))"#)).collect();
        format!(
            r#"(component (type $t (func)) (core module $m {}) (core instance $i (instantiate $m)) {items}
                (core module $n {imports}) (core instance (instantiate $n (with "" (instance {args})))))"#,
            (0..count).map(|i| format!(r#"(func (export "f{i}")) (func (export "p{i}"))"#)).collect::<String>()
        )
    };
    if full {
        v.push(refusal(format!("lifts-lowers-{n}"), lifts(n), "lifts-lowers-15000"));
        v.push(shape("lifts-lowers-15000", lifts(15_000)));
    } else {
        v.push(shape(format!("lifts-lowers-{n}"), lifts(n)));
    }
    v
}

fn rss_fields_bytes() -> u64 {
    let s = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    let kib = |tag: &str| -> u64 {
        s.lines()
            .find(|l| l.starts_with(tag))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    (kib("RssAnon:") + kib("VmSwap:")) * 1024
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

/// Runs inside the child. A plain run of the test binary (no env) does nothing.
#[cfg(target_os = "linux")]
#[test]
fn w1_child_cell() {
    let Ok(arg) = std::env::var(CHILD_ENV) else { return };
    let mut parts = arg.splitn(2, '|');
    let (hex, sealed_path) = (parts.next().expect("digest"), parts.next().expect("path").to_string());
    let mut digest = [0u8; 32];
    for (i, b) in digest.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex digest");
    }
    // One 2 MiB fault would move a slope by more than the smallest coefficient.
    rustix::thread::disable_transparent_huge_pages(true).expect("PR_SET_THP_DISABLE");
    let engine = engine();
    let key = CacheKey::from_bytes(&KEY).expect("key");
    let fp = Fingerprint::of(&engine);
    let mut linker: Linker<()> = Linker::new(&engine);
    // The buffer stays alive across the measurement, and the baseline comes after the read, so the load cannot
    // reuse pages freed before the baseline.
    let entry = std::fs::read(&sealed_path).expect("read sealed artifact");
    let before = rss_fields_bytes();
    let (component, _): (Component, _) =
        open(&engine, &key, &fp, &digest, &entry, |_, _| Ok::<_, String>(())).expect("open");
    // A real artifact imports host interfaces; trapping stubs satisfy them, since only the loaded size is measured.
    linker.define_unknown_imports_as_traps(&component).expect("stub the imports");
    let pre = linker.instantiate_pre(&component).expect("instantiate_pre with the imports stubbed");
    component.initialize_copy_on_write_image().expect("memory images");
    let code = {
        let r = component.image_range();
        (r.end as usize - r.start as usize) as u64
    };
    let memimg = memory_image_bytes();
    let heap = rss_fields_bytes().saturating_sub(before).saturating_sub(code);
    // The figures print before the charge, so they survive a charge that cannot be computed.
    eprintln!("W1-FIGURES code={code} memimg={memimg} heap={heap}");
    // After the measurement: serializing allocates.
    let census: Census =
        census_of(&component.serialize().expect("serialize")).expect("census_of the shape's own artifact");
    eprintln!("W1-CENSUS {census:?}");
    eprintln!("W1-CHARGE {}", component_charge(&component, &census));
    eprintln!("W1-EXCEEDS {}", u8::from(exceeds_ceiling(code, &census)));
    drop(pre);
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
/// Returns the measured heap and the census's component type bytes.
pub(crate) fn run_cell(s: &Shape, dir: &Path) -> Option<(u64, u64)> {
    let engine = engine();
    // Compiled without the ceiling: a refusal cell's predicate is asserted below on its own census.
    let component = crate::compile_cache::compile(&engine, &s.wasm)
        .unwrap_or_else(|e| panic!("cell {}: compile failed: {e:#}", s.name));
    let image_len = {
        let r = component.image_range();
        (r.end as usize - r.start as usize) as u64
    };
    if s.outcome == Outcome::Refuse {
        // The charge comes from the shape's own artifact, as the compile's refusal computes it.
        let census = census_of(&component.serialize().expect("serialize")).expect("census_of the shape's own artifact");
        assert!(
            image_len > MAX_ARTIFACT_BYTES || exceeds_ceiling(image_len, &census),
            "cell {}: a shape charged over the ceiling must meet the refusal (image {image_len}, census {census:?})",
            s.name
        );
        eprintln!("W1 {}: refused (image {image_len}, census {census:?})", s.name);
        return None;
    }
    let digest: [u8; 32] = Sha256::digest(&s.wasm).into();
    let key = CacheKey::from_bytes(&KEY).expect("key");
    let sealed = seal(&key, &Fingerprint::of(&engine), &digest, &component, |a| {
        crate::wasm_exec::component_charge::census_of(a).map(|c| c.encode())
    })
    .expect("seal");
    drop(component);
    let file: PathBuf = dir.join("cell.cwasm");
    std::fs::write(&file, sealed).expect("write sealed artifact");
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let out = std::process::Command::new(std::env::current_exe().expect("current exe"))
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, format!("{hex}|{}", file.display()))
        .output()
        .expect("spawn child");
    let text = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let head = || text.chars().take(1500).collect::<String>();
    // A child that never reached the measurement (a filter that matched nothing, a panic) must fail loudly.
    let (Some(code), Some(memimg), Some(heap)) = (
        parse_figure(&text, "W1-FIGURES", "code"),
        parse_figure(&text, "W1-FIGURES", "memimg"),
        parse_figure(&text, "W1-FIGURES", "heap"),
    ) else {
        panic!("cell {}: the child measured nothing (status {:?}): {}", s.name, out.status, head())
    };
    let census_line = text.lines().find(|l| l.starts_with("W1-CENSUS")).unwrap_or("W1-CENSUS none");
    let Some(charged) = parse_figure(&text, "W1-CHARGE", "") else {
        panic!("cell {}: the child computed no charge (code={code} memimg={memimg} heap={heap}): {}", s.name, head())
    };
    let total = code + memimg + heap;
    eprintln!(
        "W1 {}: code={code} memimg={memimg} heap={heap} total={total} charge={charged} total/charge={:.3} {census_line}",
        s.name,
        total as f64 / charged.max(1) as f64
    );
    assert!(out.status.success(), "cell {}: the child failed: {}", s.name, head());
    assert_eq!(
        parse_figure(&text, "W1-EXCEEDS", ""),
        Some(0),
        "cell {}: an accepted shape is under the ceiling",
        s.name
    );
    assert!(
        total <= charged,
        "cell {}: measured {total} bytes (code {code}, images {memimg}, heap {heap}) exceeds the charge {charged}",
        s.name
    );
    let type_bytes = census_line
        .split_once("component_type_bytes: ")
        .and_then(|(_, rest)| rest.split(',').next())
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    Some((heap, type_bytes))
}

#[cfg(target_os = "linux")]
#[test]
fn charge_holds_against_hostile_shapes() {
    // Under the worktree's own target dir: /tmp is a small per-user quota here.
    let scratch = Path::new(env!("CARGO_MANIFEST_DIR")).join("../target/w1-scratch");
    std::fs::create_dir_all(&scratch).expect("scratch dir");
    let dir = tempfile::tempdir_in(&scratch).expect("tempdir");
    let shapes = hostile_shapes();
    assert!(shapes.len() >= 30, "every counted kind is a cell");
    let filter = std::env::var("RESTACT_W1_ONLY").ok();
    let mut heaps = std::collections::HashMap::new();
    let mut type_bytes_of = std::collections::HashMap::new();
    for s in &shapes {
        if filter.as_deref().is_some_and(|f| !s.name.contains(f)) {
            continue;
        }
        if let Some((heap, type_bytes)) = run_cell(s, dir.path()) {
            heaps.insert(s.name.clone(), heap);
            type_bytes_of.insert(s.name.clone(), type_bytes);
        }
    }
    // Field 12 charges twice the heap per encoded byte of the densest kind (empty component types, one-character
    // names), so a coefficient refit below this cell's figure fails here. The baseline is the empty component's heap,
    // from the `tiny` cell when this pass ran it.
    let base = heaps.get("tiny").copied().unwrap_or(31_328);
    for (name, heap) in &heaps {
        if name.starts_with("component-types-") {
            let bytes = type_bytes_of[name].saturating_sub(23).max(1);
            let per_byte = heap.saturating_sub(base) as f64 / bytes as f64;
            eprintln!("W1 {name}: {per_byte:.2} B of heap per encoded type byte");
            assert!(
                2.0 * per_byte <= C_TYPE_BYTE as f64,
                "{name}: twice {per_byte:.2} B per encoded byte is over field 12's {C_TYPE_BYTE} B"
            );
        }
    }
    // A control carries the same bytes as its cell under a name nothing decodes, so its heap is the section count's
    // share alone: well under the cell's, whose heap is the interned names.
    for (name, heap) in &heaps {
        if let Some(count) = name.strip_prefix("module-names-").filter(|c| !c.starts_with("control")) {
            if let Some(control) = heaps.get(&format!("module-names-control-{count}")) {
                assert!(
                    control * 4 < *heap,
                    "module-names-{count}: the control's heap {control} is not far under the cell's {heap}; the heap must follow the names"
                );
            }
        }
    }
}

/// Every refusal cell has an accepted twin that runs in the same pass.
#[test]
fn every_refusal_cell_has_an_accepted_twin() {
    if !full() {
        return;
    }
    let shapes = hostile_shapes();
    let refusals: Vec<&Shape> = shapes.iter().filter(|s| s.outcome == Outcome::Refuse).collect();
    for want in [
        "module-names-",
        "instance-types-",
        "imports-",
        "types16-",
        "types1000x1000-2000",
        "fan-out-type-",
        "fan-out-lifted-",
        "fan-out-type-ascribed-",
        "sparse-slots",
        "lifts-lowers-",
    ] {
        assert!(refusals.iter().any(|s| s.name.starts_with(want)), "a refusal cell for {want}");
    }
    for r in refusals {
        let twin = r.twin.as_deref().unwrap_or_else(|| panic!("{} has no twin", r.name));
        let t =
            shapes.iter().find(|s| s.name == twin).unwrap_or_else(|| panic!("{}: twin {twin} is not a cell", r.name));
        assert_eq!(t.outcome, Outcome::Accept, "{twin} is accepted");
    }
}
