//! Fuel cost of the polled builtins on ordinary inputs (ADR-0182 cost budget, design section 4). Opt-in:
//! `scripts/quickjs-differential.sh` runs this against the pristine and the patched runner, with
//! `QUICKJS_COST_OUT` naming a file for the table of `name<TAB>fuel` lines it compares. Without that variable
//! the test does nothing, so a plain `cargo test` is unchanged.
//!
//! A builtin's cost is the fuel of `setup + call` minus the fuel of `setup` alone, so runner start-up and the
//! input's construction cancel. Fuel counts wasm instructions, so a figure is exact and needs no repetitions.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(clippy::disallowed_methods)] // test code compiles the runner directly (ADR-0119 D1 pins production code)
use std::io::Write;
use std::path::PathBuf;
use wasmtime::component::{Component, Linker, Val};
use wasmtime::{Config, Engine, Store, StoreContextMut};
use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};

mod js_runner_support;
use js_runner_support::pinned_wasi;

const FUEL: u64 = 100_000_000_000;
/// Sizes straddling the 2048-element chunk, and a large one.
const SIZES: [usize; 4] = [16, 2047, 2049, 100_000];

struct St {
    wasi: WasiCtx,
    table: ResourceTable,
}
impl WasiView for St {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
    }
}

/// Fuel the runner spends on one script, which must answer `ok`.
fn fuel_of(engine: &Engine, component: &Component, script: &str) -> u64 {
    let mut linker = Linker::<St>::new(engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.allow_shadowing(true);
    linker
        .instance("wasi:clocks/monotonic-clock@0.2.12")
        .unwrap()
        .func_wrap("now", |_: StoreContextMut<'_, St>, (): ()| -> wasmtime::Result<(u64,)> { Ok((0,)) })
        .unwrap();
    linker.allow_shadowing(false);
    linker.define_unknown_imports_as_traps(component).unwrap();
    let st = St { wasi: pinned_wasi().build(), table: ResourceTable::new() };
    let mut store = Store::new(engine, st);
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let mut frame = vec![0x52, 0x41, 0x01];
    frame.extend_from_slice(&(script.len() as u32).to_le_bytes());
    frame.extend_from_slice(script.as_bytes());
    let payload = Val::List(frame.into_iter().map(Val::U8).collect());
    let mut out = [Val::Bool(false)];
    invoke.call(&mut store, &[payload], &mut out).unwrap_or_else(|e| panic!("{script}: trapped: {e:#}"));
    assert!(matches!(&out[0], Val::Result(Ok(_))), "{script}: the runner answered an error: {:?}", out[0]);
    FUEL - store.get_fuel().unwrap()
}

fn script(setup: &str, call: &str) -> String {
    format!("{setup}\nfunction invoke(i){{ {call}; return 'x'; }}")
}

/// A builtin's cost per call, marginal: the fuel of `K2` calls minus the fuel of `K1` calls (in one run each, with the
/// loop around them), minus the same for the empty loop. Start-up, the input's construction and the data layout of the
/// build (which moves allocator and copy paths by about a thousand fuel in a single call) all cancel, so a 16-element
/// call can be compared like any other. Returns the fuel of `K2 - K1` calls.
fn cost(engine: &Engine, component: &Component, setup: &str, call: &str, base: &str, k: (u32, u32)) -> u64 {
    let looped = |calls: u32, body: &str| {
        fuel_of(engine, component, &script(setup, &format!("for (var q = 0; q < {calls}; q++) {{ {body}; }}")))
    };
    let with = looped(k.1, call) - looped(k.0, call);
    let without = looped(k.1, base) - looped(k.0, base);
    with - without
}

/// (name, setup, call) of each patched builtin at size `n`.
fn builtin_cases(n: usize) -> Vec<(String, String, String, String)> {
    let arr = format!("var a = Array({n}).fill(1);");
    // The base is what the call is measured against: what the loop does besides the call.
    let c = |name: &str, setup: &str, call: &str| (format!("{name}/{n}"), setup.to_string(), call.to_string(), "0".to_string());
    // The same with the base given: what the loop does besides the call.
    let cb = |name: &str, setup: &str, call: &str, base: &str| (format!("{name}/{n}"), setup.to_string(), call.to_string(), base.to_string());
    // Two equal-length strings that differ in the last character; join builds a flat string, `+` a rope.
    let two = format!("var x = 'a'.repeat({n}), a = [x, 'c'].join(''), b = [x, 'b'].join('');");
    let two_ropes = format!("var x = 'a'.repeat({n}), a = x + 'c', b = x + 'b';");
    let s = format!("var s = 'a'.repeat({n});");
    let mut rows = vec![
        c("fast_indexof", &arr, "a.indexOf(2)"),
        c("fast_lastindexof", &arr, "a.lastIndexOf(2)"),
        c("fast_includes", &arr, "a.includes(2)"),
        c("fast_copywithin", &arr, "a.copyWithin(0, 1)"),
        c("fast_reverse", &arr, "a.reverse()"),
        c("fast_slice", &arr, "a.slice()"),
        c("fast_splice", &arr, "a.splice(0, 1); a.push(1)"),
        c("fill", &format!("var a = Array({n});"), "a.fill(1)"),
        c("join", &arr, "a.join(',')"),
        // Each call sorts a fresh copy of the unsorted array; the copy is the base, so only the sort is measured.
        (
            format!("sort_default/{n}"),
            format!("var a = []; for (var i = 0; i < {n}; i++) a.push((i * 7919) % {n});"),
            "var b = a.slice(); b.sort()".to_string(),
            "var b = a.slice()".to_string(),
        ),
        c("arraylike_copywithin", &format!("var o = {{ length: {n} }};"), "Array.prototype.copyWithin.call(o, 0, 1)"),
        c("arraylike_reverse", &format!("var o = {{ length: {n} }};"), "Array.prototype.reverse.call(o)"),
        c("json_parse", &format!("var t = '[' + '1,'.repeat({n} - 1) + '1]';"), "JSON.parse(t)"),
        c("json_stringify", &arr, "JSON.stringify(a)"),
        c("typedarray_set", &format!("var u = new Uint8Array({n}); var a = Array({n}).fill(1);"), "u.set(a)"),
        // String search and comparison. A needle of 'ab' in a string of 'a's matches its first character at every
        // position, so the second character is compared each time.
        c("string_indexof", &s, "s.indexOf('b')"),
        c("string_indexof_short_needle", &s, "s.indexOf('ab')"),
        c("string_lastindexof", &s, "s.lastIndexOf('b')"),
        c("string_includes", &s, "s.includes('b')"),
        c("string_startswith", &format!("var s = 'a'.repeat({n}) + 'b', t = 'a'.repeat({n}) + 'c';"), "s.startsWith(t)"),
        c("string_split", &format!("var s = 'abcdefg,'.repeat({n} / 8 + 1);"), "s.split(',')"),
        c("string_split_two_char", &format!("var s = 'abcdefg, '.repeat({n} / 8 + 1);"), "s.split(', ')"),
        c("string_split_no_match", &s, "s.split('b')"),
        c("string_replace", &s, "s.replace('b', 'c')"),
        c("string_replace_all", &format!("var s = 'abcdefg,'.repeat({n} / 8 + 1);"), "s.replaceAll(',', ';')"),
        c("string_repeat", "", &format!("'ab'.repeat({n})")),
        c("string_repeat_one_char", "", &format!("'a'.repeat({n})")),
        c("string_padstart", "", &format!("'a'.padStart({n}, 'xy')")),
        c("string_padend_one_char", "", &format!("'a'.padEnd({n})")),
        c("string_less", &two, "a < b"),
        c("string_equals", &two, "a === b"),
        c("string_rope_less", &two_ropes, "a < b"),
        // Typed arrays and ArrayBuffers: the bulk calls of patch 0017 (a memchr scan on bytes, an element loop on 8-byte values)
        c("ta_fill_u8", &format!("var u = new Uint8Array({n});"), "u.fill(1)"),
        c("ta_fill_f64", &format!("var u = new Float64Array({n});"), "u.fill(1)"),
        c("ta_indexof_u8", &format!("var u = new Uint8Array({n});"), "u.indexOf(2)"),
        c("ta_indexof_f64", &format!("var u = new Float64Array({n});"), "u.indexOf(2)"),
        c("ta_lastindexof_u8", &format!("var u = new Uint8Array({n});"), "u.lastIndexOf(2)"),
        c("ta_lastindexof_f64", &format!("var u = new Float64Array({n});"), "u.lastIndexOf(2)"),
        c("ta_includes_u8", &format!("var u = new Uint8Array({n});"), "u.includes(2)"),
        c("ta_includes_f64", &format!("var u = new Float64Array({n});"), "u.includes(2)"),
        c("ta_reverse_u8", &format!("var u = new Uint8Array({n});"), "u.reverse()"),
        c("ta_reverse_f64", &format!("var u = new Float64Array({n});"), "u.reverse()"),
        c("ta_copywithin", &format!("var u = new Uint8Array({n});"), "u.copyWithin(0, 1)"),
        c("ta_set_same_type", &format!("var u = new Uint8Array({n}), w = new Uint8Array({n});"), "u.set(w)"),
        c("ta_slice", &format!("var u = new Uint8Array({n});"), "u.slice()"),
        c("ta_slice_f64", &format!("var u = new Float64Array({n});"), "u.slice()"),
        c("ab_slice", &format!("var b = new ArrayBuffer({n});"), "b.slice(0)"),
        c("ab_resize", &format!("var b = new ArrayBuffer(8, {{ maxByteLength: {m} }});", m = n * 2), &format!("b.resize({n}); b.resize(8)")),
        c("ab_transfer", &format!("var b = new ArrayBuffer({n});"), "var t = b.transfer(); b = t"),
        c("ab_new", "", &format!("new ArrayBuffer({n})")),
        c("ta_new", "", &format!("new Uint8Array({n})")),
        // The linear string builtins of patch 0018. `trim_run` is a run of `n` white space; `trim_few` a short one.
        c("string_trim_run", &format!("var s = ' '.repeat({n}) + 'a';"), "s.trimStart()"),
        c("string_trim_end_run", &format!("var s = 'a' + ' '.repeat({n});"), "s.trimEnd()"),
        c("string_trim_both_run", &format!("var s = ' '.repeat({n}) + 'a' + ' '.repeat({n});"), "s.trim()"),
        c("string_trim_few", "var s = '  a  ';", "s.trim()"),
        c("string_to_upper", &s, "s.toUpperCase()"),
        c("string_to_lower_wide", &format!("var s = '\\u4e2d'.repeat({n});"), "s.toLowerCase()"),
        c("string_is_well_formed", &format!("var s = '\\u4e2d'.repeat({n});"), "s.isWellFormed()"),
        c("string_to_well_formed", &format!("var s = '\\u4e2d'.repeat({n});"), "s.toWellFormed()"),
        c("global_escape", &s, "escape(s)"),
        c("global_escape_symbols", &format!("var s = ' '.repeat({n});"), "escape(s)"),
        c("global_unescape", &format!("var s = '%41'.repeat({n} / 3 + 1);"), "unescape(s)"),
        c("global_encode_uri", &s, "encodeURI(s)"),
        c("global_encode_uri_component", &format!("var s = ' '.repeat({n});"), "encodeURIComponent(s)"),
        c("global_decode_uri", &s, "decodeURI(s)"),
        c("global_decode_uri_component", &format!("var s = '%41'.repeat({n} / 3 + 1);"), "decodeURIComponent(s)"),
        c("global_decode_uri_utf8", &format!("var s = '%E4%B8%AD'.repeat({n} / 9 + 1);"), "decodeURIComponent(s)"),
        c("regexp_escape", &s, "RegExp.escape(s)"),
        c("regexp_escape_symbols", &format!("var s = '.'.repeat({n});"), "RegExp.escape(s)"),
        c("regexp_source", &format!("var r = new RegExp('a/'.repeat({n} / 2 + 1));"), "r.source"),
        // flattening a rope, which every string builtin above pays first
        (
            format!("rope_flatten/{n}"),
            format!("var x = 'a'.repeat({n}), y = 'b'.repeat({n});"),
            "var r = x + y; r.charCodeAt(0)".to_string(),
            "var r = x + y".to_string(),
        ),
        // BigInt arithmetic: `n` limbs (32 bits each), the work quadratic in it, so the large sizes are capped.
        c("bigint_multiply", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a * a"),
        c("bigint_divide", &format!("var a = (1n << {}n) - 1n, b = (1n << {}n) + 1n;", 64 * n.min(3000), 32 * n.min(3000)), "a / b"),
        c("bigint_pow", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(500)), "a ** 3n"),
        c("bigint_to_string", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a.toString()"),
        c("bigint_to_string_binary", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a.toString(2)"),
        c("bigint_to_string_octal", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a.toString(8)"),
        c("bigint_to_string_radix32", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a.toString(32)"),
        c("bigint_to_string_radix36", &format!("var a = (1n << {}n) - 1n;", 32 * n.min(3000)), "a.toString(36)"),
        c("bigint_parse", &format!("var t = '9'.repeat({});", n.min(20000)), "BigInt(t)"),
        c("bigint_parse_hex", &format!("var t = '0x' + 'f'.repeat({n});"), "BigInt(t)"),
        // Normalization: NFC's latin1 shortcut, NFD, and NFC with a mark to compose in every other character.
        c("string_normalize_latin1", &s, "s.normalize()"),
        c("string_normalize_nfd", &s, "s.normalize('NFD')"),
        c("string_normalize_compose", &format!("var s = 'e\\u0301'.repeat({n} / 2);"), "s.normalize('NFC')"),
        c("string_locale_compare", &format!("var s = 'a'.repeat({n}), t = 'a'.repeat({n});"), "s.localeCompare(t)"),
        c("string_array_includes", &format!("var a = []; for (var i = 0; i < {n}; i++) a.push('k' + i); var t = 'k' + {n};"), "a.includes(t)"),
        // the iterator step, which a bytecode for-of pays too (budget 1%)
        c("for_of_array", &arr, "for (var x of a) {}"),
        c("for_of_set", &format!("var st = new Set(Array({n}).fill(0).map((v, i) => i));"), "for (var x of st) {}"),
        c("iterator_includes", &arr, "a.values().includes(2)"),
        c("set_union_setlike", &format!("var o = {{ size: 1, has() {{}}, keys: () => Array({n}).fill(1).values() }}, st = new Set([1]);"), "st.union(o)"),
        // libregexp's steps and the per-match work around them
        c("regexp_replace_delete", &format!("var s = 'ab'.repeat({n} / 2);"), "s.replace(/a/g, '')"),
        c("regexp_replace_global", &format!("var s = 'ab'.repeat({n} / 2);"), "s.replace(/a/g, 'c')"),
        c("regexp_match_global", &format!("var s = 'ab'.repeat({n} / 2);"), "s.match(/a/g)"),
        c("regexp_split", &format!("var s = 'ab'.repeat({n} / 2);"), "s.split(/b/)"),
        c("regexp_scan", &s, "/b/.test(s)"),
        c("regexp_back_reference", &s, "/(a*)\\1b/.test(s.slice(0, 64))"),
        c("regexp_back_reference_medium", "var s = 'a'.repeat(40 * 21);", "/^(a{40})\\1{20}$/.test(s)"),
        c("regexp_back_reference_long", &format!("var s = 'a'.repeat({m}) + 'a'.repeat({m});", m = n.min(3000)), "/^(a+)\\1$/.test(s)"),
        // concat and flat over an array-like (patch 0023), and over real arrays
        c("concat_array", &arr, "[].concat(a)"),
        c("arraylike_concat", &format!("var o = {{ length: {n}, [Symbol.isConcatSpreadable]: true }};"), "[].concat(o)"),
        c("flat_array", &arr, "a.flat()"),
        c("arraylike_flat", &format!("var o = {{ length: {n} }};"), "Array.prototype.flat.call(o)"),
        // hashing a string key (patch 0024): Map and Set of a flat key and of a rope key, a property lookup, Symbol.for
        c("map_has_string", &format!("var s = 'a'.repeat({n}), m = new Map([[s, 1]]);"), "m.has(s)"),
        (
            format!("set_add_string/{n}"),
            format!("var s = 'a'.repeat({n});"),
            "var st = new Set(); st.add(s)".to_string(),
            "var st = new Set()".to_string(),
        ),
        (
            format!("map_has_rope/{n}"),
            format!("var x = 'a'.repeat({n}), y = 'b'.repeat({n}), m = new Map();"),
            "var r = x + y; m.has(r)".to_string(),
            "var r = x + y".to_string(),
        ),
        c("map_has_short_keys", &format!("var m = new Map(); for (var i = 0; i < {m}; i++) m.set('k' + i, i);", m = n.min(3000)), "m.has('k7')"),
        // numeric keys (a bucket function that spreads them): ints from zero, a prefilled set, and doubles with long mantissas
        c("map_has_int", &format!("var m = new Map(); for (var i = 0; i < {m}; i++) m.set(i, i);", m = n.min(3000)), "m.has(7)"),
        c("set_add_int", &format!("var st = new Set(); for (var i = 0; i < {m}; i++) st.add(i);", m = n.min(3000)), "st.add(7)"),
        c("map_has_double", &format!("var m = new Map(); for (var i = 0; i < {m}; i++) m.set(i * 1.37, i);", m = n.min(3000)), "m.has(7 * 1.37)"),
        c("set_union_copy", &format!("var st = new Set(Array({m}).fill(0).map((v, i) => i + 'k'));", m = n.min(3000)), "st.union(new Set())"),
        c("symbol_for", &format!("var s = 'a'.repeat({n});"), "Symbol.for(s)"),
        // a regexp whose \\k<name> references come before their group (patch 0025)
        c("regexp_forward_reference", &format!("var p = '\\k<a>'.repeat({m}) + '(?<a>x)';", m = n.min(1000)), "new RegExp(p)"),
        // GetSubstitution
        c("substitution_tokens", &format!("var r = 'item $1, '.repeat({n} / 9);"), "'x'.replace(/(x)/, r)"),
        c("substitution_match", &format!("var r = 'on [$&] at $`, '.repeat({n} / 18);"), "'x'.replace(/x/, r)"),
        c("substitution_text", &format!("var r = 'y'.repeat({n});"), "'x'.replace(/x/, r)"),
        c("substitution_named", &format!("var r = 'name $<a>, '.repeat({n} / 12);"), "'x'.replace(/(?<a>x)/, r)"),
        // JSON.stringify's replacer list
        c("json_replacer_array", &format!("var k = Array({m}).fill(0).map((v, i) => 'k' + i), o = {{ k1: 1 }};", m = n.min(3000)), "JSON.stringify(o, k)"),
        // growth by realloc (restactd#2046): the integer-key name list, the JSON output buffer, an array grown by push, a string built by
        // appends, and the Map and Set tables
        c("json_stringify_integer_keys", &format!("var o = {{}}; for (var i = 0; i < {n}; i++) o[i] = i;"), "JSON.stringify(o)"),
        c("json_stringify_output_buffer", &format!("var a = Array({n}).fill('abcdefgh');"), "JSON.stringify(a)"),
        cb("array_push_growth", "", &format!("var b = []; for (var j = 0; j < {n}; j++) b.push(j)"), &format!("var b = []; for (var j = 0; j < {n}; j++) {{}}")),
        cb("array_push_growth_strings", "", &format!("var b = []; for (var j = 0; j < {n}; j++) b.push('abcd')"), &format!("var b = []; for (var j = 0; j < {n}; j++) {{}}")),
        cb("string_build_appends", "", &format!("var b = ''; for (var j = 0; j < {n}; j++) b += 'a'"), &format!("var b = ''; for (var j = 0; j < {n}; j++) {{}}")),
        cb("map_growth", "", &format!("var m = new Map(); for (var j = 0; j < {n}; j++) m.set(j, j)"), &format!("var m = new Map(); for (var j = 0; j < {n}; j++) {{}}")),
        cb("set_growth", "", &format!("var m = new Set(); for (var j = 0; j < {n}; j++) m.add(j)"), &format!("var m = new Set(); for (var j = 0; j < {n}; j++) {{}}")),
        c("json_object_keys", &format!("var o = {{}}; for (var i = 0; i < {n}; i++) o['k' + i] = i;"), "JSON.stringify(o)"),
        // the per-key value Object.keys and Reflect.ownKeys build, charged for every object
        c("object_keys", &format!("var o = {{}}; for (var i = 0; i < {n}; i++) o['k' + i] = i;"), "Object.keys(o)"),
        c("reflect_own_keys", &format!("var o = {{}}; for (var i = 0; i < {n}; i++) o['k' + i] = i;"), "Reflect.ownKeys(o)"),
        // Proxy ownKeys (quadratic checks, so a smaller size)
        c("proxy_own_keys", &format!("var k = Array({m}).fill(0).map((v, i) => 'k' + i), p = new Proxy({{}}, {{ ownKeys: () => k }});", m = n.min(2000)), "Reflect.ownKeys(p)"),
        c("proxy_own_keys_non_extensible", &format!("var k = Array({m}).fill(0).map((v, i) => 'k' + i), t = {{}}; k.forEach(n => t[n] = 1); Object.preventExtensions(t); var p = new Proxy(t, {{ ownKeys: () => k }});", m = n.min(1000)), "Reflect.ownKeys(p)"),
        // the argument list apply, Reflect and a spread call build, from a fast array, a holey one and an array-like (patch 0032)
        c("apply_dense", &format!("var f = function () {{ return arguments.length; }}, a = Array({m}).fill(1);", m = n.min(60000)), "f.apply(null, a)"),
        c("apply_holey", &format!("var f = function () {{ return arguments.length; }}, a = new Array({m});", m = n.min(60000)), "Reflect.apply(f, null, a)"),
        c("apply_arraylike", &format!("var f = function () {{ return arguments.length; }}, a = {{ length: {m} }};", m = n.min(60000)), "f.apply(null, a)"),
        c("spread_call_dense", &format!("var f = function () {{ return arguments.length; }}, a = Array({m}).fill(1);", m = n.min(60000)), "f(...a)"),
    ];
    // Fixed work of a call on a tiny input (restactd#2046): the size does not move these, so one row each.
    if n == SIZES[0] {
        rows.extend([
            c("new_function", "", "new Function('return 1')"),
            c("new_error", "", "new Error('x')"),
            c("json_stringify_number", "", "JSON.stringify(1)"),
            c("number_to_string_double", "var d = 1.5;", "d.toString()"),
            c("object_keys_tiny", "var o = { a: 1, b: 2 };", "Object.keys(o)"),
            // A `+` that builds a string, hands an operand back, appends in place, makes a rope or converts an integer, and a
            // spread (patch 0107): the cheapest forms, where a charge's own instructions would show most.
            c("string_add_flat", "var a = 'a', b = 'b';", "a + b"),
            c("string_add_kept", "var a = 'a';", "a + ''"),
            c("string_add_in_place", "var a = 'a', b = 'b';", "(a + b) + b"),
            c("string_add_rope", "var a = 'x'.repeat(10000), b = 'b';", "a + b"),
            // A copy of 8,000 characters, where patch 0020's saving on a string of 1,000 to 4,000 no longer masks the overhead of the
            // copy's charge, and the same with an 8-bit operand widened (patch 0107).
            c("string_add_flat_of_8000", "var a = 'x'.repeat(8000);", "a + 'b'"),
            c("string_add_widened_of_8000", "var a = 'x'.repeat(8000), w = String.fromCharCode(4660);", "a + w"),
            // `t += w` on a function local is OP_add_loc, which a store directly before the load would merge away, so the operands are
            // locals set apart from it (patch 0107).
            c("string_add_local_flat", "var a = 'a', b = 'b';", "var t = a, w = b; t += w"),
            c("string_add_local_flat_of_8000", "var a = 'x'.repeat(8000), b = 'b';", "var t = a, w = b; t += w"),
            c("string_add_local_widened_of_8000", "var a = 'x'.repeat(8000), b = String.fromCharCode(4660);", "var t = a, w = b; t += w"),
            c("string_add_int", "var k = 7;", "k + ''"),
            c("string_add_rope_of_empty", "var a = 'x'.repeat(1000);", "'' + a"),
            // A rope of shared leaves pushed past the depth limit rebalances, one pass over 2,048 leaves per call; a rope built one
            // piece at a time rebalances again and again (patch 0120).
            c("rope_rebalance_shared", "var t = 'y'.repeat(600), u = t; for (var k = 0; k < 11; k++) u = u + u;", "var v = u; for (var i = 0; i < 50; i++) v = v + t"),
            c("rope_rebalance_append_loop", "var t = 'y'.repeat(600);", "var r = ''; for (var i = 0; i < 400; i++) r = r + t"),
            c("array_spread_of_three", "var a = [1, 2, 3];", "[...a]"),
            c("array_spread_existing_iterator", "var it = [].values(), o = { [Symbol.iterator]() { return it; } };", "[...o]"),
        ]);
    }
    rows
}

/// Interpreter-only scripts, with `N` the iteration count. No patched builtin runs, so the fuel of the extra
/// iterations (the cost at 2N minus the cost at N, which cancels start-up and heap layout) must not change at all.
const CONTROLS: [(&str, &str); 3] = [
    ("control_arithmetic", "var x = 0; for (var i = 0; i < N; i++) x = (x * 31 + i) | 0;"),
    ("control_property_calls", "var o = { n: 0, inc: function () { this.n++; } }; for (var i = 0; i < N; i++) o.inc();"),
    ("control_array_index", "var a = []; for (var i = 0; i < N; i++) a[i] = i; var s = 0; for (var j = 0; j < N; j++) s += a[j];"),
];

#[test]
fn print_the_fuel_table() {
    let Some(out) = std::env::var_os("QUICKJS_COST_OUT").map(PathBuf::from) else { return };
    let wasm_path = std::env::var_os("QUICKJS_DIFFERENTIAL_WASM").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm")
    });
    let wasm = std::fs::read(&wasm_path).unwrap_or_else(|e| panic!("no runner at {}: {e}", wasm_path.display()));
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();
    let component = Component::new(&engine, &wasm).unwrap();

    let mut table = std::fs::File::create(out).unwrap();
    for (name, body) in CONTROLS {
        let at = |n: usize| fuel_of(&engine, &component, &script("", &body.replace('N', &n.to_string())));
        writeln!(table, "{name}\t{}", at(100_000) - at(50_000)).unwrap();
    }
    for n in SIZES {
        for (name, setup, call, base) in builtin_cases(n) {
            let k = if n > 10_000 { (1, 3) } else { (50, 100) };
            writeln!(table, "{name}\t{}", cost(&engine, &component, &setup, &call, &base, k)).unwrap();
        }
    }
}
