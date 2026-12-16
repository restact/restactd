//! Fuel the JS runner spends on the web globals: the trivial verb (what installing them costs a call that never touches
//! them), the first use of each name, and the marginal fuel of one large operation (the call's fuel minus the same
//! script without the call). A measurement, not a gate, so it is `#[ignore]`d: run it with
//! `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test js_runner_web_cost -- --ignored --nocapture`.
//! `RESTACT_JS_WEB_COST_REPORT=<file>` also writes the table to a file.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome};

const FUEL: u64 = 6_000_000_000;

fn fuel(src: &str) -> u64 {
    let sh = shared().expect("RESTACT_REQUIRE_JS=1 and a built runner");
    let r = run(sh, src, &Opts { fuel: FUEL, ..Opts::default() });
    assert!(matches!(r.outcome, Outcome::Returned(_)), "{src}: {:?}", r.outcome);
    r.fuel_used
}

/// (what, setup, call): the fuel of `setup + call` less the fuel of `setup` alone.
const OPS: &[(&str, &str, &str)] = &[
    // Each first-use row includes the parse of its probe statement, about 1,000 fuel a byte; this one is the bare statement.
    ("first use control: typeof Object", "", "typeof Object"),
    ("first use: typeof TextEncoder", "", "typeof TextEncoder"),
    ("first use: new TextEncoder()", "", "new TextEncoder()"),
    ("first use: new TextDecoder()", "", "new TextDecoder()"),
    ("first use: typeof crypto", "", "typeof crypto"),
    ("first use: crypto.randomUUID()", "", "crypto.randomUUID()"),
    ("decode 16 ASCII bytes", "var u = new Uint8Array(16).fill(97), d = new TextDecoder();", "d.decode(u)"),
    ("decode 100,000 ASCII bytes", "var u = new Uint8Array(100000).fill(97), d = new TextDecoder();", "d.decode(u)"),
    ("decode 1 MiB ASCII", "var u = new Uint8Array(1 << 20).fill(97), d = new TextDecoder();", "d.decode(u)"),
    ("decode 8 MiB ASCII", "var u = new Uint8Array(8 << 20).fill(97), d = new TextDecoder();", "d.decode(u)"),
    (
        "decode 1 MiB of three-byte sequences",
        "var u = new Uint8Array(3 << 18), d = new TextDecoder(); for (var k = 0; k < u.length; k += 3) { u[k] = 0xe4; u[k + 1] = 0xb8; u[k + 2] = 0xad; }",
        "d.decode(u)",
    ),
    (
        "decode 1 MiB of invalid bytes",
        "var u = new Uint8Array(1 << 20).fill(0xff), d = new TextDecoder();",
        "d.decode(u)",
    ),
    ("encode 16 chars", "var s = 'a'.repeat(16), e = new TextEncoder();", "e.encode(s)"),
    ("encode 100,000 narrow chars", "var s = 'a'.repeat(100000), e = new TextEncoder();", "e.encode(s)"),
    ("encode 1 Mi narrow chars", "var s = 'a'.repeat(1 << 20), e = new TextEncoder();", "e.encode(s)"),
    ("encode 4 Mi narrow chars", "var s = 'a'.repeat(4 << 20), e = new TextEncoder();", "e.encode(s)"),
    (
        "encode 1 Mi wide chars",
        "var s = String.fromCharCode(256).repeat(1 << 20), e = new TextEncoder();",
        "e.encode(s)",
    ),
    (
        "encode 1 Mi chars with lone surrogates",
        "var s = String.fromCharCode(0xd800).repeat(1 << 20), e = new TextEncoder();",
        "e.encode(s)",
    ),
    (
        "encodeInto 1 Mi narrow chars",
        "var s = 'a'.repeat(1 << 20), e = new TextEncoder(), u = new Uint8Array(1 << 20);",
        "e.encodeInto(s, u)",
    ),
    ("engine: substring of 1 Mi narrow chars", "var s = 'a'.repeat(1 << 20);", "s.substring(1, 1 << 20)"),
    ("engine: substring of 1 Mi wide chars", "var s = String.fromCharCode(256).repeat(1 << 20);", "s.substring(1, 1 << 20)"),
    ("engine: encode 32,768 narrow chars", "var s = 'a'.repeat(32768), e = new TextEncoder();", "e.encode(s)"),
    ("engine: encode 32,769 narrow chars", "var s = 'a'.repeat(32769), e = new TextEncoder();", "e.encode(s)"),
    ("engine: encode 65,536 narrow chars", "var s = 'a'.repeat(65536), e = new TextEncoder();", "e.encode(s)"),
    ("engine: encode 32,768 chars made by substring", "var s = 'a'.repeat(40000), t = s.substring(0, 32768), e = new TextEncoder();", "e.encode(t)"),
    ("engine: encode 32,768 chars from an array join", "var t = new Array(32769).join('a'), e = new TextEncoder();", "e.encode(t)"),
    ("getRandomValues 64 KiB", "var u = new Uint8Array(65536);", "crypto.getRandomValues(u)"),
    ("first use: typeof structuredClone", "", "typeof structuredClone"),
    ("first use: structuredClone(1)", "", "structuredClone(1)"),
    ("first use: typeof navigator", "", "typeof navigator"),
    ("first use: navigator.userAgent", "", "navigator.userAgent"),
    ("first use: typeof reportError", "", "typeof reportError"),
    ("first use: reportError('x')", "", "reportError('x')"),
    ("first use: typeof self", "", "typeof self"),
    ("clone a flat object of 16 keys", "var o = {}; for (var k = 0; k < 16; k++) o['k' + k] = k;", "structuredClone(o)"),
    ("clone an array of 2,047 integers", "var a = []; for (var k = 0; k < 2047; k++) a.push(k);", "structuredClone(a)"),
    ("clone an array of 100,000 integers", "var a = []; for (var k = 0; k < 100000; k++) a.push(k);", "structuredClone(a)"),
    ("clone an object of 100,000 keys", "var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = k;", "structuredClone(o)"),
    ("clone a Map of 1,000 entries", "var m = new Map(); for (var k = 0; k < 1000; k++) m.set(k, k);", "structuredClone(m)"),
    ("clone a Uint8Array of 100,000 bytes", "var u = new Uint8Array(100000);", "structuredClone(u)"),
    ("clone an ArrayBuffer of 1 MiB", "var b = new ArrayBuffer(1 << 20);", "structuredClone(b)"),
    ("clone a chain nested 1,000 deep", "var o = {}; for (var k = 0; k < 1000; k++) o = { n: o };", "structuredClone(o)"),
    ("reportError of an Error", "var e = new TypeError('bad');", "reportError(e)"),
    ("reportError of 64 KiB", "var s = 'x'.repeat(65536);", "reportError(s)"),
    ("console.error of 64 KiB (the same path)", "var s = 'x'.repeat(65536);", "console.error(s)"),
    ("first use: typeof URL", "", "typeof URL"),
    ("first use: new URL(...)", "", "new URL('http://a/')"),
    ("first use: typeof URLSearchParams", "", "typeof URLSearchParams"),
    ("first use: new URLSearchParams(...)", "", "new URLSearchParams('a=1')"),
    ("first use: new URL(...).searchParams", "", "new URL('http://a/?a=1').searchParams"),
    ("URL parse, a short absolute URL", "var s = 'https://user:pw@example.com:8080/a/b?x=1&y=2#h';", "new URL(s)"),
    ("URL parse, a relative reference", "var s = '../c?z=1', b = 'http://a/b/c/d';", "new URL(s, b)"),
    ("URL parse of 16 Ki characters", "var s = 'http://a/' + 'p'.repeat(16384 - 9);", "new URL(s)"),
    ("URL parse of 32 Ki characters (the input cap)", "var s = 'http://a/' + 'p'.repeat(32768 - 9);", "new URL(s)"),
    ("URL parse of 24 Ki two-byte characters (48 KiB of UTF-8)", "var s = String.fromCharCode(233).repeat(24576), b = 'http://a/';", "new URL(s, b)"),
    ("URL parse of 16 Ki three-byte characters (48 KiB of UTF-8)", "var s = String.fromCharCode(0x20ac).repeat(16384), b = 'http://a/';", "new URL(s, b)"),
    (
        "URL parse of 12 Ki astral characters (48 KiB of UTF-8)",
        "var s = String.fromCodePoint(0x1f600).repeat(12288), b = 'http://a/';",
        "new URL(s, b)",
    ),
    ("URL href of 32 Ki", "var u = new URL('http://a/' + 'p'.repeat(32768 - 9));", "u.href"),
    ("URL pathname set, short", "var u = new URL('http://a/b');", "u.pathname = '/c/d'"),
    ("URLSearchParams parse, 16 pairs", "var s = 'a=1&b=2&c=3&d=4&e=5&f=6&g=7&h=8&i=9&j=10&k=11&l=12&m=13&n=14&o=15&p=16';", "new URLSearchParams(s)"),
    ("URLSearchParams parse, 40,000 pairs", "var s = 'b=1&a=2&'.repeat(20000);", "new URLSearchParams(s)"),
    ("URLSearchParams parse, one value of 1 MiB", "var s = 'k=' + 'v'.repeat(1 << 20);", "new URLSearchParams(s)"),
    ("URLSearchParams parse, one value of 1 MiB of percent-escapes", "var s = 'k=' + '%41'.repeat(1 << 20);", "new URLSearchParams(s)"),
    ("URLSearchParams from a record of 100 keys", "var r = {}; for (var k = 0; k < 100; k++) r['k' + k] = 'v';", "new URLSearchParams(r)"),
    ("URLSearchParams from a sequence of 10,000 pairs", "var a = []; for (var k = 0; k < 10000; k++) a.push(['k', 'v']);", "new URLSearchParams(a)"),
    ("URLSearchParams get on 40,000 pairs", "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));", "p.get('z')"),
    ("URLSearchParams append", "var p = new URLSearchParams('a=1');", "p.append('b', '2')"),
    ("URLSearchParams toString, 40,000 pairs", "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));", "p.toString()"),
    ("URLSearchParams sort, 40,000 pairs", "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));", "p.sort()"),
    ("URLSearchParams iteration, 40,000 pairs with for-of", "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));", "for (var e of p) {}"),
    ("URLSearchParams forEach, 40,000 pairs", "var p = new URLSearchParams('b=1&a=2&'.repeat(20000));", "p.forEach(function () {})"),
    ("URLSearchParams append on a linked URL with an 8,000-pair query", "var u = new URL('http://a/?' + 'k=v&'.repeat(8000)), p = u.searchParams;", "p.append('x', 'y')"),
];

#[test]
#[ignore = "a measurement: see the module comment"]
fn web_cost() {
    let trivial = fuel("function invoke(){return 'x'}");
    let mut md = format!("| What | Fuel |\n|---|---:|\n| trivial verb | {trivial} |\n");
    eprintln!("trivial verb {trivial}");
    for (what, setup, call) in OPS {
        let base = fuel(&format!("{setup}\nfunction invoke(){{ return 'x'; }}"));
        let with = fuel(&format!("{setup}\nfunction invoke(){{ {call}; return 'x'; }}"));
        let d = with.saturating_sub(base);
        eprintln!("{what}: {d}");
        md.push_str(&format!("| {what} | {d} |\n"));
    }
    if let Ok(p) = std::env::var("RESTACT_JS_WEB_COST_REPORT") {
        std::fs::write(p, md).unwrap();
    }
}
