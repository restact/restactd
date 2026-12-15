//! Hash-flooding cells (restactd#1674) and the seed cells of the 0.15 runner (restactd#2035). The runner hashes a
//! script's string keys (atoms, Map and Set keys) and number keys of a Map; with a fixed hash an attacker who knows
//! the function crafts keys that share one chain, and each insert walks the whole chain. A keyed hash makes the cost
//! linear again. Every cell runs the real runner with a pinned WASI seed (js_runner_support::pinned_wasi), so a
//! figure is exact. The cells cover string keys (atoms, Map and Set) and number keys of a Map; integer property names
//! up to 2**31-1 are tagged-int atoms hashed separately and are not covered here.
//! Needs a built runner (scripts/build-js-runner.sh); RESTACT_REQUIRE_JS=1 makes a missing one a panic.

use crate::js_runner_support;
use js_runner_support::{pinned_wasi, run, runner_path, shared, Opts, Outcome};

/// Keys in the small and the large run. Quadratic growth gives a ratio near 16; linear gives near 4.
const N: usize = 1024;
const RATIO_LIMIT: f64 = 6.0;
const FUEL: u64 = 100_000_000_000;

/// The runner's number-key hash for a Map (the 64-bit mix before the per-context seed is XORed in).
const MIX: u64 = 0x9E37_79B9_7F4A_7C15;
fn mix_hash(x: u64) -> u32 {
    let x = x ^ (x >> 25);
    let p = x.wrapping_mul(MIX);
    (p >> 32) as u32 ^ (p >> 51) as u32
}
fn inv_xorshift(y: u64, s: u32, bits: u32) -> u64 {
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut x = y & mask;
    for _ in 0..(bits / s + 1) {
        x = (y ^ (x >> s)) & mask;
    }
    x
}
fn inv_odd(a: u64) -> u64 {
    let mut x = a;
    for _ in 0..6 {
        x = x.wrapping_mul(2u64.wrapping_sub(a.wrapping_mul(x)));
    }
    x
}

/// n distinct finite doubles with one map_mix_float64 value: pick the high word of the product that maps to the
/// target, vary its low word, and invert the multiply and the xorshift.
fn colliding_doubles(n: usize) -> Vec<f64> {
    let target: u32 = 0x1357_9bdf;
    let hi = inv_xorshift(u64::from(target), 19, 32);
    let inv = inv_odd(MIX);
    let mut out = Vec::new();
    let mut lo: u64 = 0x1234_5679;
    while out.len() < n {
        lo = lo.wrapping_mul(0x9E37_79B1).wrapping_add(0x7F4A_7C15) & 0xffff_ffff;
        let p = (hi << 32) | lo;
        let x = inv_xorshift(p.wrapping_mul(inv), 25, 64);
        assert_eq!(mix_hash(x), target, "the inversion must reproduce the hash");
        let exp = (x >> 52) & 0x7ff;
        if exp == 0x7ff || x == 0 || x == 1 << 63 {
            continue;
        }
        let d = f64::from_bits(x);
        if !out.iter().any(|o: &f64| o.to_bits() == x) {
            out.push(d);
        }
    }
    out
}

/// JS building n distinct 24-character keys with one string hash: each of 12 two-character blocks is
/// (65, 300) or (66, 37), and 65*263 + 300 == 66*263 + 37, so the hash h*263 + c lands on one value.
const COLLIDING_STRINGS_JS: &str = "function mk(i){var c=[];for(var b=0;b<12;b++){if((i>>b)&1){c.push(66,37)}else{c.push(65,300)}}return String.fromCharCode.apply(null,c);}\nvar K=[];for(var i=0;i<NN;i++)K.push(mk(i));";
/// Distinct keys that share nothing: the control.
const SPREAD_STRINGS_JS: &str = "var K=[];for(var i=0;i<NN;i++)K.push('key-'+(i*7919)+'-spread');";

fn numbers_js(n: usize) -> String {
    let list: Vec<String> = colliding_doubles(n).iter().map(|d| format!("{d:e}")).collect();
    format!("var K=[{}];", list.join(","))
}

enum Sink {
    Map,
    Props,
}
fn script(build: &str, sink: Option<&Sink>) -> String {
    let use_keys = match sink {
        None => String::new(),
        Some(Sink::Map) => "var m=new Map();for(var j=0;j<K.length;j++)m.set(K[j],j);if(m.size!==K.length)throw new Error('lost keys');".into(),
        Some(Sink::Props) => "var o={};for(var j=0;j<K.length;j++)o[K[j]]=j;if(Object.keys(o).length!==K.length)throw new Error('lost keys');".into(),
    };
    format!("{build}\nfunction invoke(i){{ {use_keys} return 'ok'; }}")
}

fn fuel(src: &str) -> Option<u64> {
    let sh = shared()?;
    let r = run(sh, src, &Opts { fuel: FUEL, ..Opts::default() });
    match &r.outcome {
        Outcome::Returned(_) if r.returned.is_some() => Some(r.fuel_used),
        o => panic!("the script must answer ok, got {o:?} (fuel used {})", r.fuel_used),
    }
}

/// What inserting the keys costs: the script with the insertion minus the same script without it.
fn insert_cost(build: &str, sink: &Sink) -> Option<u64> {
    let with = fuel(&script(build, Some(sink)))?;
    let without = fuel(&script(build, None))?;
    Some(with.saturating_sub(without))
}

fn ratio(build_small: &str, build_large: &str, sink: Sink, what: &str) -> Option<f64> {
    let small = insert_cost(build_small, &sink)?;
    let large = insert_cost(build_large, &sink)?;
    let r = large as f64 / small.max(1) as f64;
    eprintln!("{what}: fuel({}) = {small}, fuel({}) = {large}, ratio {r:.2}", N, 4 * N);
    Some(r)
}

fn strings(js: &str, n: usize) -> String {
    js.replace("NN", &n.to_string())
}

fn colliding_string_keys_in_a_map_cost_linear_fuel() {
    let Some(r) =
        ratio(&strings(COLLIDING_STRINGS_JS, N), &strings(COLLIDING_STRINGS_JS, 4 * N), Sink::Map, "map, string keys")
    else {
        return;
    };
    assert!(r < RATIO_LIMIT, "4x the colliding string keys cost {r:.2}x the fuel in a Map: the hash is not keyed");
}

fn colliding_string_keys_as_property_names_cost_linear_fuel() {
    let Some(r) =
        ratio(&strings(COLLIDING_STRINGS_JS, N), &strings(COLLIDING_STRINGS_JS, 4 * N), Sink::Props, "property names")
    else {
        return;
    };
    assert!(r < RATIO_LIMIT, "4x the colliding property names cost {r:.2}x the fuel: the atom hash is not keyed");
}

fn colliding_number_keys_in_a_map_cost_linear_fuel() {
    let Some(r) = ratio(&numbers_js(N), &numbers_js(4 * N), Sink::Map, "map, number keys") else { return };
    assert!(
        r < RATIO_LIMIT,
        "4x the colliding number keys cost {r:.2}x the fuel in a Map: the number hash is not keyed"
    );
}

/// Guard (green now, must stay green): keys that do not collide cost linear fuel, so a red ratio above is the
/// collision and not the harness.
fn spread_keys_cost_linear_fuel_in_a_map_and_as_property_names() {
    for (sink, what) in [(Sink::Map, "map, spread keys"), (Sink::Props, "property names, spread keys")] {
        let Some(r) = ratio(&strings(SPREAD_STRINGS_JS, N), &strings(SPREAD_STRINGS_JS, 4 * N), sink, what) else {
            return;
        };
        assert!(r < RATIO_LIMIT, "{what}: ratio {r:.2}");
    }
}

/// Guard: the generator's keys really collide under the old hashes, so the cells above measure what they claim.
fn the_crafted_numbers_share_one_old_hash_and_are_distinct() {
    let k = colliding_doubles(4 * N);
    assert_eq!(k.len(), 4 * N);
    let h = mix_hash(k[0].to_bits());
    assert!(k.iter().all(|d| mix_hash(d.to_bits()) == h && d.is_finite()));
    let mut bits: Vec<u64> = k.iter().map(|d| d.to_bits()).collect();
    bits.sort_unstable();
    bits.dedup();
    assert_eq!(bits.len(), 4 * N);
    // The strings: h = h*263 + c over 12 blocks, 2^12 keys, one value.
    let hash = |i: usize| -> u32 {
        let mut h: u32 = 0;
        for b in 0..12 {
            let (c1, c2) = if (i >> b) & 1 == 1 { (66u32, 37u32) } else { (65, 300) };
            h = h.wrapping_mul(263).wrapping_add(c1).wrapping_mul(263).wrapping_add(c2);
        }
        h
    };
    assert!((0..4096).all(|i| hash(i) == hash(0)));
}

/// A key built at run time finds what a source literal made, at the lengths around the chunk the hash is charged in (2,048
/// characters) and the free one (12): as a property name, a Map key, a Set member and a Symbol.for key. A 16-bit key is hashed
/// in passes of its own, so one that is wrong for some length would miss here and nowhere else.
fn wide_keys_built_at_run_time_equal_the_literal_ones() {
    let Some(sh) = shared() else { return };
    let mut body = String::new();
    for n in [12usize, 13, 47, 48, 2047, 2048, 2049, 6000] {
        for (ch, built) in [
            ('\u{100}', format!("'a'.repeat({}) + String.fromCharCode(256)", n - 1)),
            (
                '\u{e9}',
                format!("(String.fromCharCode(256) + 'a'.repeat({}) + String.fromCharCode(233)).slice(1)", n - 1),
            ),
        ] {
            let lit = format!("{}{ch}", "a".repeat(n - 1));
            body.push_str(&format!(
                "r += (function () {{ var k = {built}; var o = {{ '{lit}': 1 }}, m = new Map([['{lit}', 2]]), s = new Set(['{lit}']); \
                 if (o[k] !== 1) return ' name{n}'; if (m.get(k) !== 2) return ' map{n}'; if (!s.has(k)) return ' set{n}'; \
                 if (Symbol.for('{lit}') !== Symbol.for(k)) return ' symbol{n}'; return ''; }})();\n"
            ));
        }
    }
    let src = format!("function invoke(i){{ var r = 'ok'; {body} return r; }}");
    let r = run(sh, &src, &Opts { fuel: FUEL, ..Opts::default() });
    let answer = r.returned.map(|b| String::from_utf8(b).expect("answer text"));
    assert_eq!(answer.as_deref(), Some("ok"), "a run-time key missed the literal's ({:?})", r.outcome);
}

/// First Math.random of one fresh instance.
fn first_random(fresh: bool) -> Option<String> {
    let sh = shared()?;
    let r = run(
        sh,
        "function invoke(i){ return String(Math.random()); }",
        &Opts { fresh_random: fresh, ..Opts::default() },
    );
    match r.returned {
        Some(b) => Some(String::from_utf8(b).expect("Math.random text")),
        None => panic!("Math.random script: {:?}", r.outcome),
    }
}

/// The context seed comes from the WASI secure random, so a pinned seed makes Math.random equal across instances
/// and a default one makes it differ.
fn math_random_is_equal_across_pinned_instances_and_differs_across_default_ones() {
    let Some(a) = first_random(false) else { return };
    let b = first_random(false).unwrap();
    let c = first_random(false).unwrap();
    assert!(a == b && b == c, "pinned instances must draw one Math.random: {a} {b} {c}");
    let d = first_random(true).unwrap();
    let e = first_random(true).unwrap();
    assert_ne!(d, e, "default instances must draw different Math.random values");
    assert_ne!(a, d, "a pinned and a default instance must not share a seed");
}

/// Guard: pinned_wasi's seed holds at least 64 bytes that are all different, so the key words of one draw differ.
fn the_pinned_seed_has_no_short_cycle() {
    let bytes = js_runner_support::pinned_seed_bytes();
    assert!(bytes.len() >= 64);
    let mut sorted = bytes.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), bytes.len(), "the pinned seed repeats a byte: {bytes:?}");
}

/// The top-level interface imports of the built runner, read from its component bytes (no external tool), sorted.
fn runner_imports() -> Option<Vec<String>> {
    use wasmparser::{Parser, Payload};
    let Ok(bytes) = std::fs::read(runner_path()) else {
        if std::env::var("RESTACT_REQUIRE_JS").as_deref() == Ok("1") {
            panic!("RESTACT_REQUIRE_JS=1 but the runner is unavailable");
        }
        eprintln!("skipping: the built runner is unavailable");
        return None;
    };
    let (mut depth, mut v) = (0usize, Vec::new());
    for payload in Parser::new(0).parse_all(&bytes) {
        match payload.expect("the runner parses as a component") {
            Payload::ModuleSection { .. } | Payload::ComponentSection { .. } => depth += 1,
            Payload::End(_) => depth = depth.saturating_sub(1),
            Payload::ComponentImportSection(r) if depth == 0 => {
                for i in r {
                    let i = i.expect("an import");
                    // Instance imports are the interfaces; the runner's imported types are not part of the set.
                    if matches!(i.ty, wasmparser::ComponentTypeRef::Instance(_)) {
                        v.push(i.name.full_name().into_owned());
                    }
                }
            }
            _ => {}
        }
    }
    v.sort();
    Some(v)
}

/// Sizes of every secure-random request one fresh instance makes while it runs a trivial call, recorded at the
/// import so the runner's own draws are visible (a runtime's 56 bytes, a context's 8).
fn secure_random_draws() -> Option<Vec<u64>> {
    use std::sync::{Arc, Mutex};
    use wasmtime::component::{Linker, Val};
    use wasmtime::{Store, StoreContextMut};
    use wasmtime_wasi::{ResourceTable, WasiCtx, WasiCtxView, WasiView};
    struct St {
        wasi: WasiCtx,
        table: ResourceTable,
        draws: Arc<Mutex<Vec<u64>>>,
    }
    impl WasiView for St {
        fn ctx(&mut self) -> WasiCtxView<'_> {
            WasiCtxView { ctx: &mut self.wasi, table: &mut self.table }
        }
    }
    let sh = shared()?;
    let mut linker = Linker::<St>::new(&sh.engine);
    wasmtime_wasi::p2::add_to_linker_sync(&mut linker).unwrap();
    linker.allow_shadowing(true);
    linker
        .instance("wasi:random/random@0.2.12")
        .unwrap()
        .func_wrap("get-random-bytes", |c: StoreContextMut<'_, St>, (len,): (u64,)| -> wasmtime::Result<(Vec<u8>,)> {
            c.data().draws.lock().unwrap().push(len);
            Ok((vec![0x5a; len as usize],))
        })
        .unwrap();
    linker.allow_shadowing(false);
    linker.define_unknown_imports_as_traps(&sh.component).unwrap();
    let draws = Arc::new(Mutex::new(Vec::new()));
    let mut store =
        Store::new(&sh.engine, St { wasi: pinned_wasi().build(), table: ResourceTable::new(), draws: draws.clone() });
    store.set_fuel(FUEL).unwrap();
    let instance = linker.instantiate(&mut store, &sh.component).expect("instantiate runner");
    let invoke = instance.get_func(&mut store, "invoke").expect("runner exports invoke");
    let src = "function invoke(i){ return 'ok'; }";
    let mut f = vec![0x52, 0x41, 0x01];
    f.extend_from_slice(&(src.len() as u32).to_le_bytes());
    f.extend_from_slice(src.as_bytes());
    let mut out = [Val::Bool(false)];
    invoke.call(&mut store, &[Val::List(f.into_iter().map(Val::U8).collect())], &mut out).expect("invoke");
    let v = draws.lock().unwrap().clone();
    Some(v)
}

/// One runtime draws 56 bytes (shape multipliers, property seed, hash key) and one context 8 (Math.random).
fn the_runner_draws_56_bytes_per_runtime_and_8_per_context_from_secure_random() {
    let Some(draws) = secure_random_draws() else { return };
    assert_eq!(draws, vec![56, 8], "the runner's secure-random requests");
}

/// The 0.14 imports plus wasi:random/random, which is the only new one.
fn the_runner_import_set_is_the_old_one_plus_secure_random() {
    let Some(got) = runner_imports() else { return };
    let mut want: Vec<String> = OLD_IMPORTS.iter().map(|s| s.to_string()).collect();
    want.push("wasi:random/random@0.2.12".to_string());
    want.sort();
    assert_eq!(got, want);
}

/// The set the 0.14 runner imports, sorted.
const OLD_IMPORTS: &[&str] = &[
    "rest-act:plugin/compose@0.1.0",
    "rest-act:plugin/event@0.1.0",
    "rest-act:plugin/host@0.1.0",
    "rest-act:plugin/identity@0.1.0",
    "rest-act:plugin/llm@0.1.0",
    "rest-act:plugin/object@0.1.0",
    "rest-act:plugin/request@0.1.0",
    "rest-act:plugin/response@0.1.0",
    "rest-act:plugin/types@0.1.0",
    "wasi:cli/environment@0.2.12",
    "wasi:cli/exit@0.2.12",
    "wasi:cli/stderr@0.2.12",
    "wasi:cli/stdin@0.2.12",
    "wasi:cli/stdout@0.2.12",
    "wasi:cli/terminal-input@0.2.12",
    "wasi:cli/terminal-output@0.2.12",
    "wasi:cli/terminal-stderr@0.2.12",
    "wasi:cli/terminal-stdin@0.2.12",
    "wasi:cli/terminal-stdout@0.2.12",
    "wasi:clocks/monotonic-clock@0.2.12",
    "wasi:clocks/wall-clock@0.2.12",
    "wasi:filesystem/preopens@0.2.12",
    "wasi:filesystem/types@0.2.12",
    "wasi:io/error@0.2.12",
    "wasi:io/poll@0.2.12",
    "wasi:io/streams@0.2.12",
    "wasi:random/insecure-seed@0.2.12",
];

/// The host's verb context never installs a secure-random source, so a verb's randomness is the host's own.
fn verb_wasi_ctx_does_not_install_a_secure_random_source() {
    let src = include_str!("../../src/wasm_exec/clocks.rs");
    let ctx =
        src.split("pub(crate) fn verb_wasi_ctx").nth(1).and_then(|s| s.split("\n}\n").next()).expect("verb_wasi_ctx");
    assert!(
        !ctx.contains("secure_random(") && !ctx.contains("insecure_random"),
        "verb_wasi_ctx must leave the random sources at their defaults"
    );
}

#[test]
fn js_runner_keyed_hash_batch_01() {
    batch!(
        colliding_string_keys_in_a_map_cost_linear_fuel,
        colliding_string_keys_as_property_names_cost_linear_fuel,
        colliding_number_keys_in_a_map_cost_linear_fuel,
        spread_keys_cost_linear_fuel_in_a_map_and_as_property_names,
        the_crafted_numbers_share_one_old_hash_and_are_distinct,
        wide_keys_built_at_run_time_equal_the_literal_ones,
    );
}

#[test]
fn js_runner_keyed_hash_batch_02() {
    batch!(
        math_random_is_equal_across_pinned_instances_and_differs_across_default_ones,
        the_pinned_seed_has_no_short_cycle,
        the_runner_draws_56_bytes_per_runtime_and_8_per_context_from_secure_random,
        the_runner_import_set_is_the_old_one_plus_secure_random,
        verb_wasi_ctx_does_not_install_a_secure_random_source,
    );
}
