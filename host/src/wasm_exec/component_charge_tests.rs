//! The charge rule, the census and the bound's variable.
use super::component_charge::{
    census_of, census_of_info, charge, default_bound, exceeds_ceiling, floor, resolve, Census, CEILING, CENSUS_VERSION,
    CHARGE_GRANULE, C_ARGUMENT, C_CANONICAL, C_COMPONENT_IMPORT, C_CORE_EXPORT, C_CORE_IMPORT, C_EXPORT_ITEM,
    C_EXPORT_NAME, C_FUNCTION, C_GLOBAL, C_INITIALIZER, C_INTERNED_STRING, C_MEMORY_TABLE_TAG, C_MODULE, C_SEGMENT,
    C_TABLE_SLOT, C_TYPE, C_TYPE_BYTE, C_TYPE_ENTRY, C_VALTYPE, MAX_ARTIFACT_BYTES, VARIABLE,
};
use wasmtime::component::Linker;
use wasmtime::{Config, Engine};

const MIB: u64 = 1024 * 1024;
const FIELDS: usize = 19;
/// In field order, 1 to 19.
const COEFFICIENTS: [u64; FIELDS] = [
    C_FUNCTION,
    C_CORE_EXPORT,
    C_CORE_IMPORT,
    C_GLOBAL,
    C_MEMORY_TABLE_TAG,
    C_SEGMENT,
    C_TABLE_SLOT,
    C_TYPE_ENTRY,
    C_MODULE,
    C_TYPE,
    C_VALTYPE,
    C_TYPE_BYTE,
    C_EXPORT_ITEM,
    C_EXPORT_NAME,
    C_INITIALIZER,
    C_COMPONENT_IMPORT,
    C_CANONICAL,
    C_ARGUMENT,
    C_INTERNED_STRING,
];

fn env(v: Option<&'static str>) -> impl Fn(&str) -> Option<String> {
    move |k| (k == VARIABLE).then(|| v.map(str::to_string)).flatten()
}

fn set(c: &mut Census, field: usize, n: u64) {
    let f = [
        &mut c.functions,
        &mut c.core_exports,
        &mut c.core_imports,
        &mut c.globals,
        &mut c.memories_tables_tags,
        &mut c.segments,
        &mut c.table_slots,
        &mut c.type_entries,
        &mut c.modules,
        &mut c.core_types,
        &mut c.core_valtypes,
        &mut c.component_type_bytes,
        &mut c.export_items,
        &mut c.export_names,
        &mut c.initializers,
        &mut c.component_imports,
        &mut c.canonical_entries,
        &mut c.instantiation_args,
        &mut c.interned_strings,
    ];
    *f.into_iter().nth(field).expect("one of nineteen fields") = n;
}

/// A census with `n` items of the field at `field` (the order of `COEFFICIENTS`).
fn only(field: usize, n: u64) -> Census {
    let mut c = Census::default();
    set(&mut c, field, n);
    c
}

/// A census whose field `i` is `i + 1`, so every field is distinguishable.
fn numbered() -> Census {
    let mut c = Census::default();
    for i in 0..FIELDS {
        set(&mut c, i, i as u64 + 1);
    }
    c
}

fn with_an_empty_census_the_charge_is_64_kib_plus_twice_the_image_rounded_up() {
    let e = Census::default();
    assert_eq!(charge(0, &e), CHARGE_GRANULE, "an image of 0 is the base alone");
    assert_eq!(charge(1, &e), 2 * CHARGE_GRANULE);
    assert_eq!(charge(32_768, &e), 2 * CHARGE_GRANULE);
    assert_eq!(charge(32_769, &e), 3 * CHARGE_GRANULE);
    assert_eq!(charge(3 * MIB, &e), 6 * MIB + CHARGE_GRANULE);
}

fn charge_never_decreases_and_is_always_a_granule_multiple() {
    for field in 0..FIELDS {
        let mut last = 0;
        for n in (0..300_000u64).step_by(4_999) {
            let c = charge(1_000_000, &only(field, n));
            assert_eq!(c % CHARGE_GRANULE, 0, "field {field} n {n}");
            assert!(c >= last, "field {field}: raising the count to {n} lowered the charge");
            last = c;
        }
    }
    let mut last = 0;
    for len in (0..4 * CHARGE_GRANULE).step_by(997) {
        let c = charge(len, &Census::default());
        assert_eq!(c % CHARGE_GRANULE, 0, "image {len}");
        assert!(c >= last, "image {len}");
        last = c;
    }
}

fn the_largest_image_the_ceiling_accepts_is_charged_exactly_the_ceiling() {
    let e = Census::default();
    assert_eq!(charge(67_076_096, &e), 134_217_728);
    assert_eq!(charge(67_076_096, &e), CEILING);
    assert!(!exceeds_ceiling(67_076_096, &e));
    assert!(exceeds_ceiling(67_076_097, &e), "one byte more of image");
    for field in 0..FIELDS {
        assert!(exceeds_ceiling(67_076_096, &only(field, 1)), "one more item of field {field}");
    }
}

fn each_census_term_adds_its_coefficient() {
    // 65,536 items make every sum a multiple of 64 KiB, so rounding adds nothing.
    let n = 65_536;
    let base = charge(0, &Census::default());
    for (field, coefficient) in COEFFICIENTS.iter().enumerate() {
        assert_eq!(charge(0, &only(field, n)) - base, n * coefficient, "field {field}");
    }
    let mut all = Census::default();
    for f in 0..FIELDS {
        set(&mut all, f, n);
    }
    assert_eq!(charge(0, &all) - base, n * COEFFICIENTS.iter().sum::<u64>(), "the terms add");
}

fn an_overflowing_census_saturates_over_the_ceiling() {
    for field in 0..FIELDS {
        let c = only(field, u64::MAX);
        assert_eq!(charge(0, &c), u64::MAX, "u64::MAX in field {field}");
        assert!(exceeds_ceiling(0, &c), "field {field}");
    }
    // Each term fits alone; together with the base they overflow.
    let mut two = Census::default();
    set(&mut two, 8, u64::MAX / C_MODULE);
    set(&mut two, 9, u64::MAX / C_TYPE);
    assert_eq!(charge(0, &two), u64::MAX, "two fields whose terms overflow together");
    assert!(exceeds_ceiling(0, &two));
    assert_eq!(charge(u64::MAX, &Census::default()), u64::MAX, "twice the image overflows");
    assert!(exceeds_ceiling(u64::MAX / 2 + 1, &Census::default()));
}

#[test]
fn charge_formula_monotonicity_ceiling_and_overflow() {
    crate::tests::test_support::run_cases!(
        with_an_empty_census_the_charge_is_64_kib_plus_twice_the_image_rounded_up,
        charge_never_decreases_and_is_always_a_granule_multiple,
        the_largest_image_the_ceiling_accepts_is_charged_exactly_the_ceiling,
        each_census_term_adds_its_coefficient,
        an_overflowing_census_saturates_over_the_ceiling,
    );
}

fn census_round_trips() {
    let c = numbered();
    let bytes = c.encode();
    assert_eq!(bytes.len(), 153, "a version byte and nineteen u64s");
    assert_eq!(bytes[0], CENSUS_VERSION, "the version byte comes first");
    assert_eq!(&bytes[1..9], &1u64.to_le_bytes(), "little-endian, field 1 first");
    assert_eq!(&bytes[137..145], &18u64.to_le_bytes(), "field 18 second to last");
    assert_eq!(&bytes[145..153], &19u64.to_le_bytes(), "field 19 last");
    assert_eq!(Census::decode(&bytes), Ok(c));
    let mut big = Census::default();
    for f in 0..FIELDS {
        set(&mut big, f, u64::MAX);
    }
    assert_eq!(Census::decode(&big.encode()), Ok(big));
    assert_eq!(Census::decode(&Census::default().encode()), Ok(Census::default()));

    let mut wrong = bytes.clone();
    wrong[0] = wrong[0].wrapping_add(1);
    assert!(Census::decode(&wrong).is_err(), "a wrong version byte");
    assert!(Census::decode(&bytes[..bytes.len() - 1]).is_err(), "a short buffer");
    // An eighteen-field census is short.
    assert!(Census::decode(&bytes[..145]).is_err(), "a 145-byte census");
    assert!(Census::decode(&[]).is_err(), "an empty buffer");
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(Census::decode(&trailing).is_err(), "a trailing byte");
    let mut long = bytes.clone();
    long.resize(1025, 0);
    assert!(Census::decode(&long).is_err(), "more than 1 KiB");
}

#[test]
fn census_serialization_and_pinned_constants() {
    census_round_trips();
    // A change to the table needs a version bump, and the other way round: edit both and this together.
    assert_eq!(
        (CENSUS_VERSION, COEFFICIENTS.to_vec()),
        (1, vec![80, 320, 320, 144, 320, 64, 8, 32, 16_384, 1_120, 112, 80, 288, 512, 256, 256, 256, 160, 224]),
        "the coefficient table and the census version move together"
    );
    assert_eq!(CEILING, 2 * MAX_ARTIFACT_BYTES);
    assert_eq!(CEILING, 128 * MIB);
    assert_eq!(floor(), CEILING);
    assert_eq!(default_bound(), 4 * CEILING);
    assert_eq!(floor(), 128 * MIB, "a different ceiling moves the approved floor and goes to a maintainer");
    assert_eq!(default_bound(), 512 * MIB);
    assert_eq!(default_bound(), 4 * floor());
}

#[test]
fn bound_env_var_resolution() {
    assert_eq!(resolve(env(None)), Ok(512 * MIB));
    assert_eq!(resolve(env(None)), Ok(default_bound()));
    for (v, want) in [("134217728", 128 * MIB), ("134217729", 128 * MIB + 1), ("17179869184", 16 * 1024 * MIB)] {
        assert_eq!(resolve(env(Some(v))), Ok(want), "{v}");
    }
    for v in ["134217727", "1", "65536"] {
        let e = resolve(env(Some(v))).expect_err(v);
        assert!(e.contains(VARIABLE), "{v}: {e}");
        assert!(e.contains(&floor().to_string()) || e.contains("128 MiB"), "{v} names the floor: {e}");
    }
    for v in [
        "",
        "0",
        "off",
        "OFF",
        "-1",
        "+1",
        "+134217728",
        "-134217728",
        "1.5",
        "134217728.0",
        "abc",
        "512MiB",
        "1e9",
        "99999999999999999999999",
    ] {
        let e = resolve(env(Some(v))).expect_err(v);
        assert!(e.contains(VARIABLE), "{v}: {e}");
    }
}

// The census: exact counts on hand-built components, compiled and serialized by the test's engine.

fn engine() -> Engine {
    let mut c = Config::new();
    c.wasm_component_model(true);
    Engine::new(&c).expect("engine")
}

fn artifact_of(wat: &str) -> Vec<u8> {
    let wasm = wat::parse_str(wat).unwrap_or_else(|e| panic!("fixture is valid WAT: {e}"));
    let (component, _) = crate::compile_cache::load_component(None, &engine(), &wasm).expect("compile");
    component.serialize().expect("serialize")
}

fn census(wat: &str) -> Census {
    census_of(&artifact_of(wat)).expect("census_of a real artifact")
}

fn component(module: &str) -> String {
    format!("(component {module})")
}

/// A core module with one custom section per module name, each holding only a module-name subsection:
/// `(@custom ...)` is emitted as written, so a `name` section can repeat. `section` is the custom section's name,
/// so `nbme` makes the control that is never decoded as names (ADR-0168).
fn module_names(names: &[&str], section: &str) -> String {
    let customs: String = names
        .iter()
        .map(|n| {
            let (len, sub) = (n.len(), n.len() + 1);
            format!(r#"(@custom "{section}" "\00\{sub:02x}\{len:02x}{n}")"#)
        })
        .collect();
    format!("(core module {customs})")
}

fn interned_strings_grow_by_one_per_distinct_name() {
    let base = census(&component(&module_names(&[], "name")));
    assert_eq!(base.interned_strings, 0, "a module with no names interns nothing");
    for k in [1usize, 64] {
        let names: Vec<String> = (0..k).map(|i| format!("m{i:03}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let c = census(&component(&module_names(&refs, "name")));
        assert_eq!(c.interned_strings, k as u64, "{k} distinct module names");
        let mut rest = c.clone();
        rest.interned_strings = 0;
        assert_eq!(rest, base, "no other field moves with {k} names");
    }
    let same: Vec<&str> = vec!["same"; 64];
    assert_eq!(census(&component(&module_names(&same, "name"))).interned_strings, 1, "one name in 64 sections");
    // The control: the same bytes under another section name are never decoded as names.
    let names: Vec<String> = (0..64).map(|i| format!("m{i:03}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    assert_eq!(census(&component(&module_names(&refs, "nbme"))).interned_strings, 0, "an nbme section interns nothing");
    // Exports and imports intern their strings too: e export names, m imports with a module and a field each.
    let (e, m) = (3u64, 2u64);
    let c = census(
        r#"(component (core module (import "i0" "f0" (func)) (import "i1" "f1" (func))
            (func (export "e0")) (func (export "e1")) (func (export "e2"))))"#,
    );
    assert_eq!(c.interned_strings, e + 2 * m, "export names plus import module and field names");
    // Two modules in one component add.
    let two =
        census(&format!("(component {} {})", module_names(&["aaa", "bbb"], "name"), module_names(&["ccc"], "name")));
    assert_eq!(two.interned_strings, 3, "the counts of two modules add");
}

fn functions_exports_and_imports_of_core_modules_are_counted() {
    // Module a defines two functions and exports both; b imports them and defines three more.
    let c = census(
        r#"(component
            (core module $a (func (export "f")) (func (export "g")))
            (core module $b (import "a" "f" (func)) (import "a" "g" (func)) (func) (func) (func))
            (core instance $ia (instantiate $a))
            (core instance (instantiate $b (with "a" (instance $ia)))))"#,
    );
    assert_eq!(c.functions, 2 + 5, "defined and imported functions of every module");
    assert_eq!(c.core_exports, 2);
    assert_eq!(c.core_imports, 2);
    assert_eq!(c.modules, 2);
}

fn globals_memories_tables_and_tags_are_counted_imported_ones_too() {
    let c = census(
        r#"(component
            (core module $a (global (export "g") i32 (i32.const 1)) (memory (export "m") 1) (table (export "t") 1 funcref))
            (core module $b (import "a" "g" (global i32)) (import "a" "m" (memory 1)) (import "a" "t" (table 1 funcref))
              (global i64 (i64.const 0)) (memory 1) (memory 1) (table 2 funcref))
            (core instance $ia (instantiate $a))
            (core instance (instantiate $b (with "a" (instance $ia)))))"#,
    );
    assert_eq!(c.globals, 1 + 2, "a's global, b's imported and defined global");
    assert_eq!(c.memories_tables_tags, (1 + 1) + (1 + 2) + (1 + 1), "a: memory and table; b: 3 memories and 2 tables");
}

fn a_rec_groups_members_and_each_types_parameters_and_results_are_counted() {
    let c = census(
        r#"(component (core module
            (rec (type (func (param i32))) (type (func (result i32 i32))))
            (type (func))
            (type (func (param i64 i64 i64) (result f32)))))"#,
    );
    assert_eq!(c.type_entries, 4);
    assert_eq!(c.core_types, 4, "each member of the rec group is interned");
    assert_eq!(c.core_valtypes, 7, "1 + 2 + 0 + 4 across the four members");
}

fn duplicate_type_declarations_in_one_module_are_counted_as_declared_not_as_interned() {
    let dup: String = (0..5).map(|_| "(type (func))").collect();
    let c = census(&format!("(component (core module {dup} (func (type 0)) (func (type 4))))"));
    assert_eq!(c.type_entries, 5, "the module's own entries");
    assert_eq!(c.core_types, 1, "identical types intern once");
    assert_eq!(c.functions, 2);
}

fn data_segments_and_passive_element_segments_are_counted_together() {
    let c = census(
        r#"(component (core module (memory 1) (table 4 funcref) (func)
            (data "a") (data "b") (data "c") (elem func 0) (elem func 0)))"#,
    );
    assert_eq!(c.segments, 3 + 2);
}

fn precomputed_slots_run_to_each_segments_top_gaps_included() {
    let c = census(
        r#"(component (core module (table 100 funcref) (func)
            (elem (i32.const 10) func 0 0 0)
            (elem (i32.const 50) func 0)))"#,
    );
    assert_eq!(c.table_slots, 51, "slots 0..51 of the one table, the gap between the segments counted");
    let sparse = census(r#"(component (core module (table 5000 funcref) (func) (elem (i32.const 4095) func 0)))"#);
    assert_eq!(sparse.table_slots, 4096, "a one-entry segment at a high offset is charged for every slot below it");
}

fn static_modules_are_counted_and_a_fused_adapter_is_one_more() {
    let two = census("(component (core module (func)) (core module (func)))");
    assert_eq!(two.modules, 2);
    // A lowered function crosses between two component instances, so the compile fuses an adapter module.
    let fused = census(
        r#"(component
            (component $a
              (core module $m (func (export "f") (param i32) (result i32) local.get 0))
              (core instance $i (instantiate $m))
              (func (export "f") (param "x" u32) (result u32) (canon lift (core func $i "f"))))
            (component $b
              (import "f" (func $f (param "x" u32) (result u32)))
              (core func $low (canon lower (func $f)))
              (core module $n (import "" "f" (func (param i32) (result i32))))
              (core instance (instantiate $n (with "" (instance (export "f" (func $low)))))))
            (instance $ia (instantiate $a))
            (instance (instantiate $b (with "f" (func $ia "f")))))"#,
    );
    assert_eq!(fused.modules, 2 + 1, "the two declared modules and the adapter the upload never declares");
}

#[test]
fn census_core_module_items_and_strings() {
    crate::tests::test_support::run_cases!(
        interned_strings_grow_by_one_per_distinct_name,
        functions_exports_and_imports_of_core_modules_are_counted,
        globals_memories_tables_and_tags_are_counted_imported_ones_too,
    );
}

#[test]
fn census_core_types_segments_slots_and_adapters() {
    crate::tests::test_support::run_cases!(
        a_rec_groups_members_and_each_types_parameters_and_results_are_counted,
        duplicate_type_declarations_in_one_module_are_counted_as_declared_not_as_interned,
        data_segments_and_passive_element_segments_are_counted_together,
        precomputed_slots_run_to_each_segments_top_gaps_included,
        static_modules_are_counted_and_a_fused_adapter_is_one_more,
    );
}

fn component_type_bytes_grow_with_a_records_field_count() {
    let rec = |n: usize| -> u64 {
        let fields: String = (0..n).map(|i| format!(r#" (field "f{i}" u32)"#)).collect();
        census(&format!("(component (type (record{fields})) (export \"t\" (type 0)))")).component_type_bytes
    };
    let (a, b, c) = (rec(10), rec(110), rec(210));
    assert!(a > 0, "a component with a record has component type bytes");
    assert!(b >= a + 100 && c >= b + 100, "at least a byte a field: {a} {b} {c}");
}

/// `k` names at each of three levels: an instance of `k` type exports, exported under `k` names by a second
/// instance, which a third exports under `k` names; the root exports the third.
fn fan_out(k: usize, ascription: &str) -> String {
    let types: String = (0..k).map(|i| format!(r#"(export "t{i}" (type $t))"#)).collect();
    let l2: String = (0..k).map(|i| format!(r#"(export "a{i}" (instance $i1))"#)).collect();
    let l3: String = (0..k).map(|i| format!(r#"(export "b{i}" (instance $i2))"#)).collect();
    format!(
        r#"(component (type $t (record (field "x" u32)))
            (instance $i1 {types}) (instance $i2 {l2}) (instance $i3 {l3})
            (export "root" (instance $i3) {ascription}))"#
    )
}

fn an_instance_exported_under_several_names_two_levels_deep_counts_every_copy() {
    // 27 type leaves, plus the root's instance, 3 copies of the second and 9 of the first: 40 items; the root's
    // one name, 3 + 9 + 27 below it: 40 names.
    let c = census(&fan_out(3, ""));
    assert_eq!((c.export_items, c.export_names), (40, 40));
    let c4 = census(&fan_out(4, ""));
    assert_eq!((c4.export_items, c4.export_names), (4 * 4 * 4 + 1 + 4 + 16, 1 + 4 + 16 + 64));
}

fn an_export_ascribed_the_empty_instance_type_is_counted_as_wasmtime_records_it() {
    // The inliner records only what the ascribed type exports, so the census, which reads its output,
    // counts the root alone.
    let plain = census(&fan_out(3, ""));
    let ascribed = census(&fan_out(3, "(instance)"));
    assert_eq!((plain.export_items, plain.export_names), (40, 40));
    assert_eq!(
        (ascribed.export_items, ascribed.export_names),
        (1, 1),
        "the ascribed type exports nothing below the root"
    );
}

fn initializers_and_arguments_count_apart() {
    let none: String = (0..5).map(|_| "(core instance (instantiate $m))").collect();
    let c = census(&format!("(component (core module $m) {none})"));
    assert_eq!(c.initializers, 5, "k instantiations of a module with no imports");
    assert_eq!(c.instantiation_args, 0, "and no arguments");
    // k = 4 instantiations of a module of m = 3 imports, beside the one instantiation of its provider.
    let b: String = (0..4).map(|_| r#"(core instance (instantiate $b (with "a" (instance $ia))))"#).collect();
    let c = census(&format!(
        r#"(component
            (core module $a (func (export "f0")) (func (export "f1")) (func (export "f2")))
            (core module $b (import "a" "f0" (func)) (import "a" "f1" (func)) (import "a" "f2" (func)))
            (core instance $ia (instantiate $a)) {b})"#
    ));
    assert_eq!(c.initializers, 1 + 4);
    assert_eq!(c.instantiation_args, 4 * 3, "k times m");
}

/// A component that exports `k` lifted functions and lowers each one back into a core module's import.
fn lifts_and_lowers(k: usize) -> String {
    let items: String = (0..k)
        .map(|i| format!(r#"(core func $p{i} (alias core export $i "p{i}")) (func $l{i} (type $t) (canon lift (core func $i "f{i}") (post-return $p{i}))) (export "l{i}" (func $l{i})) (core func $w{i} (canon lower (func $l{i})))"#))
        .collect();
    let fs: String = (0..k).map(|i| format!(r#"(func (export "f{i}")) (func (export "p{i}"))"#)).collect();
    let imports: String = (0..k).map(|i| format!(r#"(import "" "w{i}" (func))"#)).collect();
    let args: String = (0..k).map(|i| format!(r#"(export "w{i}" (func $w{i}))"#)).collect();
    format!(
        r#"(component (type $t (func)) (core module $m {fs}) (core instance $i (instantiate $m)) {items}
            (core module $n {imports}) (core instance (instantiate $n (with "" (instance {args})))))"#
    )
}

fn canonical_entries_grow_with_each_lift_and_lower() {
    let n = |k: usize| census(&lifts_and_lowers(k)).canonical_entries;
    let (a, b, c) = (n(2), n(12), n(22));
    assert!(a > 0, "options and trampolines are counted: {a}");
    assert!(b > a, "{a} {b}");
    assert_eq!(b - a, c - b, "linear in the number of lift and lower pairs");
}

fn component_imports_are_counted() {
    let n = |k: usize| -> u64 {
        let imports: String = (0..k).map(|i| format!(r#"(import "f{i}" (func $f{i}))"#)).collect();
        let lowers: String = (0..k).map(|i| format!("(core func (canon lower (func $f{i})))")).collect();
        census(&format!("(component {imports} {lowers})")).component_imports
    };
    let (a, b, c) = (n(1), n(11), n(21));
    assert!(a >= 2, "an import is at least a type entry and a runtime import: {a}");
    assert_eq!(b - a, c - b, "linear in the number of imports");
    assert!(b > a);
}

fn a_component_importing_a_core_module_is_counted_but_can_never_be_kept() {
    // The `Import` kind of field 18 (a name-keyed map of arguments) arises only from an imported core module.
    // No host linker supplies one, so no entry that uses it is kept and field 18 needs no coefficient of its own.
    let wat = r#"(component
        (import "m" (core module $m (import "" "f" (func)) (export "g" (func))))
        (core module $n (func (export "f")))
        (core instance $i (instantiate $n))
        (core instance (instantiate $m (with "" (instance $i)))))"#;
    let artifact = artifact_of(wat);
    let c = census_of(&artifact).expect("the census counts the Import arguments");
    assert!(c.instantiation_args >= 1, "{c:?}");
    let engine = engine();
    let (component, _) =
        crate::compile_cache::load_component(None, &engine, &wat::parse_str(wat).expect("wat")).expect("compile");
    let linker: Linker<()> = Linker::new(&engine);
    let kept: Result<_, _> = linker.instantiate_pre(&component);
    assert!(kept.is_err(), "an empty linker cannot satisfy an imported core module");
}

#[test]
fn census_component_types_and_export_fan_out() {
    crate::tests::test_support::run_cases!(
        component_type_bytes_grow_with_a_records_field_count,
        an_instance_exported_under_several_names_two_levels_deep_counts_every_copy,
        an_export_ascribed_the_empty_instance_type_is_counted_as_wasmtime_records_it,
    );
}

#[test]
fn census_initializers_canonicals_and_imports() {
    crate::tests::test_support::run_cases!(
        initializers_and_arguments_count_apart,
        canonical_entries_grow_with_each_lift_and_lower,
        component_imports_are_counted,
        a_component_importing_a_core_module_is_counted_but_can_never_be_kept,
    );
}

fn a_non_elf_artifact_a_truncated_one_and_one_with_no_info_section_are_each_an_error() {
    assert!(census_of(b"this is not an ELF file").is_err());
    assert!(census_of(&[]).is_err());
    let artifact = artifact_of("(component (core module (func)))");
    assert!(census_of(&artifact[..artifact.len() / 2]).is_err(), "truncated");
    // The same bytes with the section's name changed: the section is there, under another name.
    let name = b".wasmtime.info";
    let at = artifact.windows(name.len()).position(|w| w == name).expect("the section's name is in the string table");
    let mut renamed = artifact.clone();
    renamed[at + name.len() - 1] = b'x';
    assert!(census_of(&renamed).is_err(), "no .wasmtime.info section");
    assert!(census_of(&artifact).is_ok(), "the unmodified artifact is counted");
}

/// The `.wasmtime.info` section's bytes, read out of a 64-bit little-endian ELF by hand.
fn info_section(elf: &[u8]) -> Vec<u8> {
    let u16_at = |o: usize| u16::from_le_bytes(elf[o..o + 2].try_into().expect("2 bytes")) as usize;
    let u32_at = |o: usize| u32::from_le_bytes(elf[o..o + 4].try_into().expect("4 bytes")) as usize;
    let u64_at = |o: usize| u64::from_le_bytes(elf[o..o + 8].try_into().expect("8 bytes")) as usize;
    assert_eq!(&elf[..4], b"\x7fELF");
    let (shoff, shentsize, shnum, shstrndx) = (u64_at(0x28), u16_at(0x3a), u16_at(0x3c), u16_at(0x3e));
    let header = |i: usize| shoff + i * shentsize;
    let strtab = u64_at(header(shstrndx) + 0x18);
    for i in 0..shnum {
        let name_at = strtab + u32_at(header(i));
        let end = elf[name_at..].iter().position(|b| *b == 0).expect("nul");
        if &elf[name_at..name_at + end] == b".wasmtime.info" {
            let (off, len) = (u64_at(header(i) + 0x18), u64_at(header(i) + 0x20));
            return elf[off..off + len].to_vec();
        }
    }
    panic!("no .wasmtime.info section")
}

fn a_trailing_byte_fails_the_decode() {
    // `postcard::from_bytes`, which the load uses, ignores a remainder; the census refuses one, so a format
    // that appended a field cannot be counted as if it had not.
    let artifact = artifact_of("(component (core module (func)))");
    let info = info_section(&artifact);
    assert_eq!(census_of_info(&info), census_of(&artifact), "the same decode over the section's own bytes");
    assert!(census_of_info(&info).is_ok());
    let mut more = info.clone();
    more.push(0);
    assert!(census_of_info(&more).is_err(), "one byte appended");
    assert!(census_of_info(&info[..info.len() - 1]).is_err(), "one byte short");
    assert!(census_of_info(&[]).is_err());
}

fn one_wasmtime_environ_at_wasmtime_s_version() {
    // Two copies would decode the artifact with a format that is not the one Wasmtime loads.
    let lock = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("workspace root").join("Cargo.lock");
    let text = std::fs::read_to_string(&lock)
        .unwrap_or_else(|e| panic!("Cargo.lock is unreadable at {}: {e}", lock.display()));
    let versions = |name: &str| -> Vec<String> {
        text.split("[[package]]")
            .filter(|b| b.lines().any(|l| l.trim() == format!("name = \"{name}\"")))
            .filter_map(|b| {
                b.lines().find_map(|l| l.trim().strip_prefix("version = ").map(|v| v.trim_matches('"').to_string()))
            })
            .collect()
    };
    let (env, wasmtime) = (versions("wasmtime-environ"), versions("wasmtime"));
    assert_eq!(wasmtime.len(), 1, "one wasmtime package: {wasmtime:?}");
    assert_eq!(env, wasmtime, "exactly one wasmtime-environ, at wasmtime's version");
}

#[test]
fn census_invalid_artifacts_trailing_byte_and_lockfile_version() {
    crate::tests::test_support::run_cases!(
        a_non_elf_artifact_a_truncated_one_and_one_with_no_info_section_are_each_an_error,
        a_trailing_byte_fails_the_decode,
        one_wasmtime_environ_at_wasmtime_s_version,
    );
}
