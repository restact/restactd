//! The largest fuel between two consecutive clock reads, per class of work, on the built runner: the figure an
//! embedder that polls its deadline every K interrupt ticks needs. It is a measurement, not a gate, so the test is
//! `#[ignore]`d and runs through `make js-gap-figures`. `RESTACT_JS_GAP_REPORT=<file>` writes the table to a file;
//! `RESTACT_JS_GAP_README=<file>` replaces the block between the two marker comments of a README with it.
//! Each class's hot stretch is followed by a short loop, so the stretch lies between two reads; a class whose stretch
//! reaches the end of the fuel with no read after it is marked as a lower bound. The harness runs a second call after
//! the first, so a stretch stops at the first call's `end` log; the teardown row alone runs on to that call's return.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod js_runner_support;
use js_runner_support::{run, shared, Opts, Outcome, Run};

/// The fuel net: above every measured stretch, so only a stretch with no read at all reaches it.
const FUEL: u64 = 6_000_000_000;
/// The runner's marker lines in a README.
const BEGIN: &str = "<!-- js-gap-figures:begin -->";
const END: &str = "<!-- js-gap-figures:end -->";
/// One tick on hosted Cloudflare costs about 90 us, and a tick of the empty loop is about 0.5M fuel (the issue's own
/// scale: 235.6M fuel is about 42 ms there), so a fuel costs about 0.18 ns of waiting there.
const CF_NS_PER_FUEL: f64 = 90_000.0 / 500_000.0;
/// Reads the loop after a stretch is long enough to make.
const TAIL: &str = "for (var t = 0; t < 300000; t++) {}";
const WIDE: &str = "String.fromCharCode(256)";

struct Class {
    class: &'static str,
    issue: &'static str,
    workload: &'static str,
    /// Runs before the marker: builds the operands.
    setup: &'static str,
    /// The hot stretch.
    hot: &'static str,
    /// The stretch is the return and the runtime's teardown, so it runs from the last read to the return of the call.
    teardown: bool,
}

const CLASSES: &[Class] = &[
    Class { class: "control", issue: "-", workload: "arithmetic loop, 5M iterations", setup: "", hot: "var x = 0; for (var n = 0; n < 5000000; n++) { x = (x * 31 + 7) | 0; }", teardown: false },
    Class { class: "allocating interpreted loop", issue: "#1490", workload: "{a:1} per iteration", setup: "", hot: "var x; for (var n = 0; n < 200000; n++) { x = {a: 1}; }", teardown: false },
    Class { class: "allocating interpreted loop", issue: "#1490", workload: "[1,2] per iteration", setup: "", hot: "var x; for (var n = 0; n < 200000; n++) { x = [1, 2]; }", teardown: false },
    Class { class: "allocating interpreted loop", issue: "#1490", workload: "'a'.split('ab') per iteration", setup: "", hot: "var x; for (var n = 0; n < 200000; n++) { x = 'a'.split('ab'); }", teardown: false },
    Class { class: "flat concatenation", issue: "#1490", workload: "4,000 chars + 1 narrow char, 20k times", setup: "var a = 'a'.repeat(4000);", hot: "var x; for (var n = 0; n < 20000; n++) { x = a + 'y'; }", teardown: false },
    Class { class: "flat concatenation", issue: "#1490", workload: "4,000 chars + 1 wide char, 20k times", setup: "var a = 'a'.repeat(4000), w = WIDE;", hot: "var x; for (var n = 0; n < 20000; n++) { x = a + w; }", teardown: false },
    Class { class: "typed array from array-like", issue: "#1871", workload: "new Uint8Array({length: 4 << 20})", setup: "", hot: "new Uint8Array({ length: 4 << 20 });", teardown: false },
    Class { class: "typed array from typed array", issue: "#1871", workload: "new Float64Array(u8), u8 of 2 Mi", setup: "var u8 = new Uint8Array(2 << 20);", hot: "new Float64Array(u8);", teardown: false },
    Class { class: "typed array from array-like", issue: "#1871", workload: "new Float64Array(a), a an Array of 128 Ki with no iterator", setup: "var a = new Array(1 << 17).fill(1); a[Symbol.iterator] = undefined;", hot: "new Float64Array(a);", teardown: false },
    Class { class: "typed array from typed array", issue: "#1871", workload: "new BigUint64Array(b), b a BigInt64Array of 512 Ki", setup: "var b = new BigInt64Array(1 << 19);", hot: "new BigUint64Array(b);", teardown: false },
    Class { class: "TypedArray.from", issue: "#1871", workload: "Uint8Array.from({length: 4 << 20})", setup: "", hot: "Uint8Array.from({ length: 4 << 20 });", teardown: false },
    Class { class: "TypedArray.from", issue: "#1871", workload: "Uint8Array.from(u8), u8 of 128 Ki", setup: "var u8 = new Uint8Array(1 << 17);", hot: "Uint8Array.from(u8);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "new Float64Array(a), a an Array of 512 Ki with no iterator", setup: "var a = new Array(1 << 19).fill(1); a[Symbol.iterator] = undefined;", hot: "new Float64Array(a);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "Uint8Array.from(u8), u8 of 2 Mi", setup: "var u8 = new Uint8Array(2 << 20);", hot: "Uint8Array.from(u8);", teardown: false },
    Class { class: "Array with", issue: "#1872", workload: "with on an array-like of 64 Ki indices", setup: "var o = { length: 1 << 16 };", hot: "Array.prototype.with.call(o, 0, 1);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "with on a dense array of 512 Ki", setup: "var a = new Array(1 << 19).fill(1);", hot: "a.with(0, 1);", teardown: false },
    Class { class: "Array toSpliced", issue: "#1872", workload: "toSpliced on an array-like of 64 Ki indices", setup: "var o = { length: 1 << 16 };", hot: "Array.prototype.toSpliced.call(o, 0, 0, 1);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "toSpliced on a dense array of 512 Ki", setup: "var a = new Array(1 << 19).fill(1);", hot: "a.toSpliced(0, 0, 1);", teardown: false },
    Class { class: "Array toSorted", issue: "#1872", workload: "toSorted on an array-like of 64 Ki indices", setup: "var o = { length: 1 << 16 };", hot: "Array.prototype.toSorted.call(o);", teardown: false },
    Class { class: "string_buffer_realloc", issue: "#1578", workload: "String.raw of an array-like of 1 Mi indices, a 9 Mi char result", setup: "var t = { raw: { length: 1 << 20 } };", hot: "String.raw(t);", teardown: false },
    Class { class: "String.raw", issue: "#1872", workload: "String.raw of 60,000 indices and as many substitutions", setup: "var a = [{ raw: { length: 60000 } }].concat(new Array(59999).fill('s'));", hot: "String.raw.apply(null, a);", teardown: false },
    Class { class: "TypedArray join", issue: "#1872", workload: "join of a Uint8Array of 2 Mi", setup: "var u8 = new Uint8Array(2 << 20);", hot: "u8.join();", teardown: false },
    Class { class: "TypedArray join", issue: "#1872", workload: "join of a Float64Array of 512 Ki", setup: "var f = new Float64Array(1 << 19);", hot: "f.join(', ');", teardown: false },
    Class { class: "TypedArray slice", issue: "#1872", workload: "slice of 1 Mi into a Float64Array through a species", setup: "var u8 = new Uint8Array(1 << 20); u8.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } };", hot: "u8.slice();", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "Object.keys of one object of 200k properties, the call JSON.stringify opens with", setup: "var o = {}; for (var k = 0; k < 200000; k++) o['k' + k] = 1;", hot: "Object.keys(o);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "one for-in over an object of 200k properties, up to its iterator's free at the loop's end", setup: "var o = {}; for (var k = 0; k < 200000; k++) o['k' + k] = 1;", hot: "for (var q in o) {}", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "JSON.stringify of one object of 200k properties", setup: "var o = {}; for (var k = 0; k < 200000; k++) o['k' + k] = 1;", hot: "JSON.stringify(o);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop the array Object.keys returned for 200k properties", setup: "var o = {}; for (var k = 0; k < 200000; k++) o['k' + k] = 1; var keep = Object.keys(o);", hot: "keep = null;", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop the array Object.keys returned for 200k integer keys", setup: "var o = {}; for (var k = 0; k < 200000; k++) o[k] = 1; var keep = Object.keys(o);", hot: "keep = null;", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "JSON.stringify of one object of 200k integer keys", setup: "var o = {}; for (var k = 0; k < 200000; k++) o[k] = 1;", hot: "JSON.stringify(o);", teardown: false },
    Class { class: "rope flatten", issue: "#1489", workload: "mixed-width rope of 512 Ki chars, one flatten", setup: "var r = 'a'; for (var k = 0; k < 19; k++) r = r + r; r = r + WIDE;", hot: "r.charCodeAt(5);", teardown: false },
    Class { class: "string_buffer_widen", issue: "#1489", workload: "unescape('a' x 4 Mi + '%u0100')", setup: "var s = 'a'.repeat(4 << 20) + '%u0100';", hot: "unescape(s);", teardown: false },
    Class { class: "long flat compare", issue: "#1489", workload: "two equal 8 Mi narrow strings", setup: "var p = 'a'.repeat(8 << 20), q = 'a'.repeat(8 << 20);", hot: "p === q;", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop an array of 256k split pieces", setup: "var pieces = 'a,'.repeat(1 << 18).split(',');", hot: "pieces = null;", teardown: false },
    Class { class: "huge free at teardown", issue: "#1489", workload: "return with an array of 256k split pieces live, from the last read to the return", setup: "var pieces = 'a,'.repeat(1 << 18).split(',');", hot: "", teardown: true },
    Class { class: "script compile", issue: "#1648", workload: "new Function of 200k statements (1.6 MB)", setup: "var src = 'var a = 1;'.repeat(200000);", hot: "new Function(src);", teardown: false },
    Class { class: "regexp compile", issue: "#1648", workload: "16,000 forward named back-references", setup: "var pat = '(?:\\\\k<g>)'.repeat(16000) + '(?<g>a)';", hot: "new RegExp(pat);", teardown: false },
    // Strings of two blocks, each block a char pair of one fixed h * 263 + c value, so every key has one hash whatever the seed.
    Class { class: "hash chain", issue: "#1674", workload: "2,988 crafted 4-char keys of one hash: add them, then look up an absent one", setup: "var fam = []; for (var p = 866; p <= 1114; p++) fam.push(String.fromCharCode(p, 293000 - 263 * p)); var keys = []; for (var i = 0; i < 12; i++) for (var j = 0; j < fam.length; j++) keys.push(fam[i] + fam[j]); var st = new Set(); var absent = fam[0] + fam[0] + fam[0];", hot: "for (var i = 0; i < keys.length; i++) st.add(keys[i]); st.has(absent);", teardown: false },
    Class { class: "TextDecoder", issue: "#2198", workload: "decode of a Uint8Array of 8 Mi ASCII bytes", setup: "var u = new Uint8Array(8 << 20).fill(97), d = new TextDecoder();", hot: "d.decode(u);", teardown: false },
    Class { class: "TextDecoder", issue: "#2198", workload: "decode of 6 Mi bytes of three-byte sequences, a wide result of 2 Mi chars", setup: "var u = new Uint8Array(6 << 20), d = new TextDecoder(); for (var k = 0; k < u.length; k += 3) { u[k] = 0xe4; u[k + 1] = 0xb8; u[k + 2] = 0xad; }", hot: "d.decode(u);", teardown: false },
    Class { class: "TextEncoder", issue: "#2198", workload: "encode of a narrow string of 4 Mi chars", setup: "var s = 'a'.repeat(4 << 20), e = new TextEncoder();", hot: "e.encode(s);", teardown: false },
    Class { class: "TextEncoder", issue: "#2198", workload: "encode of a wide string of 2 Mi chars", setup: "var s = WIDE.repeat(2 << 20), e = new TextEncoder();", hot: "e.encode(s);", teardown: false },
    Class { class: "TextEncoder", issue: "#2198", workload: "encodeInto of a narrow string of 4 Mi chars into 4 MiB", setup: "var s = 'a'.repeat(4 << 20), e = new TextEncoder(), u = new Uint8Array(4 << 20);", hot: "e.encodeInto(s, u);", teardown: false },
    Class { class: "TextDecoder", issue: "#2198", workload: "decode of 4 Mi bytes of 0xff, a wide result of 4 Mi replacement characters", setup: "var u = new Uint8Array(4 << 20).fill(0xff), d = new TextDecoder();", hot: "d.decode(u);", teardown: false },
    Class { class: "TextDecoder", issue: "#2198", workload: "first read of the 4 Mi char string a decode returned (a rope of its pieces)", setup: "var u = new Uint8Array(4 << 20).fill(97), t = new TextDecoder().decode(u);", hot: "t.charCodeAt(5);", teardown: false },
    Class { class: "TextEncoder", issue: "#2198", workload: "encode of a string of 2 Mi lone surrogates", setup: "var s = String.fromCharCode(0xd800).repeat(2 << 20), e = new TextEncoder();", hot: "e.encode(s);", teardown: false },
    Class { class: "TextEncoder", issue: "#2198", workload: "encode of 1 Mi astral characters (2 Mi chars of surrogate pairs)", setup: "var s = String.fromCodePoint(0x1f600).repeat(1 << 20), e = new TextEncoder();", hot: "e.encode(s);", teardown: false },
    Class { class: "crypto.getRandomValues", issue: "#2198", workload: "getRandomValues of a Uint8Array of 64 KiB", setup: "var u = new Uint8Array(65536);", hot: "crypto.getRandomValues(u);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB path (the input limit)", setup: "var s = 'http://a/' + 'p'.repeat(16384 - 9);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB path of spaces, each encoded to three bytes", setup: "var s = 'http://a/' + ' '.repeat(16384 - 10) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 4,096 astral characters against a base (16 KiB of UTF-8, each pair encoded to twelve bytes)", setup: "var s = String.fromCodePoint(0x1f600).repeat(4096), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB query", setup: "var s = 'http://a/?' + 'q'.repeat(16384 - 10);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB fragment", setup: "var s = 'http://a/#' + 'f'.repeat(16384 - 10);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 8,192 two-byte characters against a base (16 KiB of UTF-8, 48 KiB encoded)", setup: "var s = String.fromCharCode(233).repeat(8192), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 5,461 three-byte characters against a base (16 KiB of UTF-8, 48 KiB encoded)", setup: "var s = String.fromCharCode(0x20ac).repeat(5461), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 8,192 two-byte characters against a 16 KiB ASCII base (the base and the input are two parses)", setup: "var s = String.fromCharCode(233).repeat(8192), b = 'http://a/' + 'p'.repeat(16384 - 9);", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "canParse of a host of one 2,000-digit punycode label (refused by the host scan before it is parsed)", setup: "var s = 'http://xn--9ca' + 'a'.repeat(1997) + '/';", hot: "URL.canParse(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character host of four 63-character xn-- labels, each decoding to 57 characters (accepted)", setup: "var L = 'xn--9ca' + 'a'.repeat(56), s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character host of four 63-character xn-- labels of 59 digits each, each decoding to 59 characters (accepted)", setup: "var L = 'xn--' + 'a'.repeat(59), s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 251-character host of four xn-- labels of 41 characters each inserted at the front of the last (accepted)", setup: "var L = 'xn--xdabcdefghijklmnopqrstuvwxyz0a1a2a3a4a5a6a7a8a9azb0b1b1b2b', s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character upper-case host of four 63-character labels (accepted)", setup: "var s = 'http://' + ['A', 'B', 'C', 'D'].map(function (c) { return c.repeat(63); }).join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 255 percent-escaped upper-case letters (765 characters, accepted)", setup: "var s = 'http://' + '%41'.repeat(255) + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 128 one-character labels (255 characters, accepted)", setup: "var s = 'http://' + Array(128).fill('a').join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 31 xn-- labels of 7 characters (247 characters, accepted)", setup: "var s = 'http://' + Array(31).fill('xn--9ca').join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is one 2,000-digit punycode label (refused by the host scan, \"null\")", setup: "var u = new URL('blob:http://xn--9ca' + 'a'.repeat(1997) + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is four 63-character xn-- labels (accepted)", setup: "var L = 'xn--9ca' + 'a'.repeat(56), u = new URL('blob:http://' + [L, L, L, L].join('.') + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB host of 15 punycode labels of 1,000 digits each (refused by the host scan before it is parsed)", setup: "var s = 'http://' + Array(15).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/';", hot: "try { new URL(s); } catch (e) {}", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16,300-character upper-case host (refused by the host scan before it is parsed)", setup: "var s = 'http://' + 'A'.repeat(16300) + '/';", hot: "try { new URL(s); } catch (e) {}", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is 15 punycode labels of 1,000 digits each (refused by the host scan, \"null\")", setup: "var u = new URL('blob:http://' + Array(15).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose path is 17,100 characters once percent-encoded (over the input limit, \"null\")", setup: "var u = new URL('blob:http://a/' + '\\u20ac'.repeat(1900));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner URL has a 16,000-character path (accepted)", setup: "var u = new URL('blob:http://a/' + 'p'.repeat(16000));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner path is 1,700 three-byte characters, 15,300 characters once percent-encoded (accepted)", setup: "var u = new URL('blob:http://a/' + '\\u20ac'.repeat(1700));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner path is 16,360 characters that each encode to three (accepted)", setup: "var u = new URL('blob:http://a/' + '<'.repeat(16360));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner URL is a blob URL of 16,375 characters (opaque, not parsed again)", setup: "var u = new URL('blob:blob:' + 'p'.repeat(16370));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 8,190 two-byte characters (16 KiB of UTF-8)", setup: "var s = 'foo:' + 'X'.repeat(8190).replace(/X/g, String.fromCharCode(233));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 16,379 spaces", setup: "var s = 'foo:' + ' '.repeat(16379) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 16,378 C0 controls, each encoded to three", setup: "var s = 'foo:x' + String.fromCharCode(1).repeat(16378) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 4,095 astral characters (16 KiB of UTF-8)", setup: "var s = 'foo:' + String.fromCodePoint(0x1F600).repeat(4095);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special query of 16,378 characters that each encode to three", setup: "var s = 'foo:x?' + '<'.repeat(16378);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special fragment of 16,376 C0 controls, each encoded to three", setup: "var s = 'foo:x#' + String.fromCharCode(1).repeat(16376) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special hierarchical path of 16,376 characters that each encode to three", setup: "var s = 'foo://a/' + '<'.repeat(16376);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a special path of 16,375 characters that each encode to three", setup: "var s = 'http://a/' + '<'.repeat(16375);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 5,460 three-byte characters (16 KiB of UTF-8)", setup: "var s = 'foo:' + 'X'.repeat(5460).replace(/X/g, String.fromCharCode(0x20ac));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 16,378 tabs around one character (all removed)", setup: "var s = 'foo:x' + String.fromCharCode(9).repeat(16378) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a fragment against a base that is a non-special opaque path of 8,190 two-byte characters (the base is parsed first)", setup: "var b = 'foo:' + 'X'.repeat(8190).replace(/X/g, String.fromCharCode(233));", hot: "new URL('#x', b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of an 8,191 two-byte character fragment against a short non-special opaque base", setup: "var f = '#' + 'X'.repeat(8191).replace(/X/g, String.fromCharCode(233));", hot: "new URL(f, 'foo:x');", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a fragment against a base that is a non-special opaque path of 16,378 C0 controls (the base is parsed first)", setup: "var b = 'foo:x' + String.fromCharCode(1).repeat(16378) + 'x';", hot: "new URL('#x', b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 4,096 two-byte characters among 8,188 ASCII ones", setup: "var s = 'foo:' + 'a'.repeat(8188) + 'X'.repeat(4096).replace(/X/g, String.fromCharCode(233));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 4,096 two-byte characters among 8,186 spaces", setup: "var s = 'foo:x' + ' '.repeat(8186) + 'X'.repeat(4096).replace(/X/g, String.fromCharCode(233)) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 4,096 two-byte characters among 8,186 C0 controls", setup: "var s = 'foo:x' + String.fromCharCode(1).repeat(8186) + 'X'.repeat(4096).replace(/X/g, String.fromCharCode(233)) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 2,048 three-byte characters among 10,234 C0 controls", setup: "var s = 'foo:x' + String.fromCharCode(1).repeat(10234) + 'X'.repeat(2048).replace(/X/g, String.fromCharCode(0x20ac)) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 2,048 astral characters among 8,186 C0 controls", setup: "var s = 'foo:x' + String.fromCharCode(1).repeat(8186) + String.fromCodePoint(0x1F600).repeat(2048) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 2,048 three-byte characters among 10,236 ASCII ones", setup: "var s = 'foo:' + 'a'.repeat(10236) + 'X'.repeat(2048).replace(/X/g, String.fromCharCode(0x20ac));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 2,048 astral characters among 8,188 ASCII ones", setup: "var s = 'foo:' + 'a'.repeat(8188) + String.fromCodePoint(0x1F600).repeat(2048);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a special path of 4,096 two-byte characters among 8,183 ASCII ones", setup: "var s = 'http://a/' + 'a'.repeat(8183) + 'X'.repeat(4096).replace(/X/g, String.fromCharCode(233));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB user name of C0 controls (the search's dearest place)", setup: "var s = 'http://' + String.fromCharCode(1).repeat(16374) + '@h/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 16 KiB user name of 12,918 C0 controls, 556 tab-newline pairs, 2,881 dots and 19 letters (the search's dearest input)", setup: "var s = 'http://' + String.fromCharCode(1).repeat(12918) + String.fromCharCode(9, 10).repeat(278) + '.'.repeat(2881) + 'a'.repeat(19) + '@h/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a user name and a password of 8,186 C0 controls each", setup: "var s = 'http://' + String.fromCharCode(1).repeat(8186) + ':' + String.fromCharCode(1).repeat(8186) + '@h/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "canParse of a 16 KiB path", setup: "var s = 'http://a/' + 'p'.repeat(16384 - 9);", hot: "URL.canParse(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of href, a 16 KiB URL", setup: "var u = new URL('http://a/' + 'p'.repeat(16384 - 9));", hot: "u.href;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "set of search to a 16 KiB query", setup: "var u = new URL('http://a/'), q = 'q'.repeat(16384 - 9);", hot: "u.search = q;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "first read of searchParams of a URL with a query of 4,000 pairs", setup: "var u = new URL('http://a/?' + 'k=v&'.repeat(4000));", hot: "u.searchParams;", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of a string of 128 Ki pairs (512 KiB)", setup: "var s = 'k=v&'.repeat(1 << 17);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of one 4 MiB value", setup: "var s = 'k=' + 'v'.repeat(4 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of one value of 1 Mi percent-escapes (3 MiB)", setup: "var s = 'k=' + '%41'.repeat(1 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of 4 Mi plus signs", setup: "var s = 'k=' + '+'.repeat(4 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of 4 Mi ampersands", setup: "var s = '&'.repeat(4 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "parse of 1 Mi invalid percent-encoded bytes", setup: "var s = 'k=' + '%ff'.repeat(1 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#1489", workload: "conversion of a wide string of 2 Mi characters", setup: "var s = 'k=' + String.fromCharCode(256).repeat(2 << 20);", hot: "new URLSearchParams(s);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "toString of 128 Ki pairs", setup: "var p = new URLSearchParams('k=v&'.repeat(1 << 17));", hot: "p.toString();", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "toString of one 4 MiB value", setup: "var p = new URLSearchParams(); p.append('k', 'v'.repeat(4 << 20));", hot: "p.toString();", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "toString of one 1 Mi value of characters that each encode to nine bytes", setup: "var p = new URLSearchParams(); p.append('k', String.fromCharCode(8364).repeat(1 << 20));", hot: "p.toString();", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "sort of 128 Ki pairs", setup: "var p = new URLSearchParams(); for (var k = 0; k < (1 << 17); k++) p.append('k' + (k * 7919 % 131072), 'v');", hot: "p.sort();", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "sort of two 1 Mi names that differ at their last character", setup: "var p = new URLSearchParams(); p.append('a'.repeat(1 << 20) + 'b', '1'); p.append('a'.repeat(1 << 20) + 'a', '2');", hot: "p.sort();", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "append to the list of a URL whose query has 4,000 pairs", setup: "var u = new URL('http://a/?' + 'k=v&'.repeat(4000)), p = u.searchParams;", hot: "p.append('x', 'y');", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "append to the list of a URL whose query is 16,000 characters (the rewrite sets the query again)", setup: "var u = new URL('http://a/?k=' + 'v'.repeat(16000)), p = u.searchParams;", hot: "p.append('x', 'y');", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "append of 64 KiB to the list of a URL, refused past the 16 KiB query limit", setup: "var u = new URL('http://a/?k=v'), p = u.searchParams, big = 'v'.repeat(64 << 10);", hot: "try { p.append('x', big); } catch (e) {}", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "has of a needle against six 1 MiB names that differ from it only at the last character", setup: "var p = new URLSearchParams(), stem = 'a'.repeat((1 << 20) - 1); for (var q = 0; q < 6; q++) p.append(stem + q, ''); var near = stem + 'z';", hot: "p.has(near);", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "get of one 4 MiB value", setup: "var p = new URLSearchParams(); p.append('k', 'v'.repeat(4 << 20));", hot: "p.get('k');", teardown: false },
    Class { class: "URLSearchParams", issue: "#1489", workload: "construction from 64 Ki pairs of a sequence", setup: "var a = []; for (var k = 0; k < (1 << 16); k++) a.push(['k', 'v']);", hot: "new URLSearchParams(a);", teardown: false },
    Class { class: "URLSearchParams", issue: "#1489", workload: "forEach over 128 Ki pairs with an empty callback", setup: "var p = new URLSearchParams('k=v&'.repeat(1 << 17));", hot: "p.forEach(function () {});", teardown: false },
    Class { class: "prototype chain", issue: "#1676", workload: "read a missing property through a chain of 100k objects", setup: "var o = {}; for (var k = 0; k < 100000; k++) o = Object.create(o);", hot: "o.missing;", teardown: false },
    Class { class: "prototype chain", issue: "#1676", workload: "setPrototypeOf cycle check over a chain of 100k objects", setup: "var o = {}; for (var k = 0; k < 100000; k++) o = Object.create(o); var z = {};", hot: "Object.setPrototypeOf(z, o);", teardown: false },
    Class { class: "TypedArray sort tail", issue: "#1675", workload: "Float64Array of 512 Ki, already sorted", setup: "var f = new Float64Array(1 << 19); for (var k = 0; k < f.length; k++) f[k] = k;", hot: "f.sort();", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "text of 300 strings of 4,096 chars (1.2 Mi chars), the source converted to UTF-8", setup: "var x = 'x'.repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('\"' + x + '\"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "text of 300 strings of 4,096 Latin-1 chars (1.2 Mi chars), two bytes each in UTF-8", setup: "var x = String.fromCharCode(233).repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('\"' + x + '\"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "text of 300 strings of 4,096 wide chars (1.2 Mi chars)", setup: "var x = String.fromCharCode(256).repeat(4096), p = []; for (var i = 0; i < 300; i++) p.push('\"' + x + '\"'); var t = '[' + p.join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "one object of 200k integer-named properties (2.7 Mi chars), the result kept", setup: "var t = '{'; for (var b = 0; b < 2000; b++) { var p = []; for (var j = 0; j < 100; j++) p.push('\"' + (b * 100 + j) + '\":1'); t += p.join(',') + ','; } t += '\"z\":1}'; var p = null, keep = null; t.charCodeAt(0);", hot: "keep = JSON.parse(t);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop the object JSON.parse returned for 200k integer-named properties", setup: "var t = '{'; for (var b = 0; b < 2000; b++) { var p = []; for (var j = 0; j < 100; j++) p.push('\"' + (b * 100 + j) + '\":1'); t += p.join(',') + ','; } t += '\"z\":1}'; var p = null; var keep = JSON.parse(t); t = null;", hot: "keep = null;", teardown: false },
    Class { class: "JSON.parse string literal", issue: "#1874", workload: "one ASCII string literal of 1 Mi characters", setup: "var t = '\"' + 'x'.repeat(1 << 20) + '\"'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse string literal", issue: "#1874", workload: "one Latin-1 string literal of 1 Mi characters, two bytes each in UTF-8", setup: "var t = '\"' + String.fromCharCode(233).repeat(1 << 20) + '\"'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse string literal", issue: "#1874", workload: "one wide string literal of 1 Mi characters", setup: "var t = '\"' + String.fromCharCode(256).repeat(1 << 20) + '\"'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "Property and atom table growth", issue: "#2088", workload: "one object of 100k string-named properties (1.1 Mi chars), the result kept", setup: "var t = '{'; for (var b = 0; b < 1000; b++) { var p = []; for (var j = 0; j < 100; j++) p.push('\"k' + (b * 100 + j) + '\":1'); t += p.join(',') + ','; } t += '\"z\":1}'; var p = null, keep = null; t.charCodeAt(0);", hot: "keep = JSON.parse(t);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop the object JSON.parse returned for 100k string-named properties", setup: "var t = '{'; for (var b = 0; b < 1000; b++) { var p = []; for (var j = 0; j < 100; j++) p.push('\"k' + (b * 100 + j) + '\":1'); t += p.join(',') + ','; } t += '\"z\":1}'; var p = null; var keep = JSON.parse(t); t = null;", hot: "keep = null;", teardown: false },
    Class { class: "JSON.parse reviver", issue: "#1874", workload: "reviver over an array of 5,000 elements", setup: "var t = '[' + '1,'.repeat(4999) + '1]', rv = function (k, v) { return v; };", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "JSON.parse reviver", issue: "#1874", workload: "reviver over an array of 50,000 elements", setup: "var t = '[' + '1,'.repeat(49999) + '1]', rv = function (k, v) { return v; };", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "JSON.parse reviver", issue: "#1874", workload: "reviver over an object of 5,000 properties", setup: "var p = []; for (var i = 0; i < 5000; i++) p.push('\"k' + i + '\":1'); var t = '{' + p.join(',') + '}', rv = function (k, v) { return v; }; t.charCodeAt(0);", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "JSON.parse reviver", issue: "#1874", workload: "reviver over an object of 5,000 integer-named properties", setup: "var p = []; for (var i = 0; i < 5000; i++) p.push('\"' + i + '\":1'); var t = '{' + p.join(',') + '}', rv = function (k, v) { return v; }; t.charCodeAt(0);", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "Proxy own keys", issue: "#1874", workload: "Object.keys of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap", setup: "var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "Object.keys(px);", teardown: false },
    Class { class: "Proxy own keys", issue: "#1874", workload: "JSON.stringify of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap", setup: "var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "JSON.stringify(px);", teardown: false },
    Class { class: "Proxy own keys", issue: "#1874", workload: "Reflect.ownKeys of a Proxy of 5,000 keys (no descriptor reads)", setup: "var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "Reflect.ownKeys(px);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "4 Mi spaces inside an array", setup: "var t = '[' + ' '.repeat(4 << 20) + '1]'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "a number of 1 Mi digits", setup: "var t = '7'.repeat(1 << 20); t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "a number of 1 Mi fraction digits", setup: "var t = '1.' + '7'.repeat(1 << 20); t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse numbers", issue: "#1874", workload: "10,000 numbers of 17 digits and an exponent of 300", setup: "var n = '1.2345678901234567e300', t = '[' + Array(10000).fill(n).join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse numbers", issue: "#1874", workload: "30,000 numbers 1e-300", setup: "var t = '[' + Array(30000).fill('1e-300').join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse numbers", issue: "#1874", workload: "5,000 numbers 1e500", setup: "var t = '[' + Array(5000).fill('1e500').join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse numbers", issue: "#1874", workload: "2,000 integers of 600 digits and an exponent of -100", setup: "var n = '1234567890'.repeat(60) + 'e-100', t = '[' + Array(2000).fill(n).join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse numbers", issue: "#1874", workload: "2,000 integers of 800 digits and an exponent of -300", setup: "var n = '1234567890'.repeat(80) + 'e-300', t = '[' + Array(2000).fill(n).join(',') + ']'; t.charCodeAt(0);", hot: "JSON.parse(t);", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "a name of 1 Mi characters, a syntax error", setup: "var t = '[' + 'x'.repeat(1 << 20) + ']'; t.charCodeAt(0);", hot: "try { JSON.parse(t); } catch (e) {}", teardown: false },
    Class { class: "JSON.parse text", issue: "#1874", workload: "4 Mi newlines before a syntax error, whose message names its line", setup: r#"var t = '[' + '\n'.repeat(4 << 20) + '-]'; t.charCodeAt(0);"#, hot: "try { JSON.parse(t); } catch (e) {}", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "reviver replacing each of 20,000 objects, the parse records released and the replaced result freed as the call returns", setup: "var t = '[' + '{},'.repeat(19999) + '{}]', rv = function (k, v) { return typeof v === 'object' && !Array.isArray(v) ? {} : v; };", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "JSON.parse of 100,000 arrays with a reviver, the result dropped as the call returns", setup: "var t = '[' + '[1],'.repeat(99999) + '[1]]', rv = function (k, v) { return v; };", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "JSON.parse of 50,000 arrays with a reviver that replaces each", setup: "var t = '[' + '[1],'.repeat(49999) + '[1]]', rv = function (k, v) { return k === '' ? v : [v[0]]; };", hot: "JSON.parse(t, rv);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "Object.entries of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap, the pair arrays it builds", setup: "var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "Object.entries(px);", teardown: false },
    Class { class: "Proxy own keys", issue: "#1874", workload: "spread of a Proxy of 5,000 keys with a getOwnPropertyDescriptor trap", setup: "var ks = []; for (var i = 0; i < 5000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "({ ...px });", teardown: false },
    Class { class: "Proxy own keys", issue: "#1874", workload: "Object.getOwnPropertyDescriptors of a Proxy of 2,000 keys with a getOwnPropertyDescriptor trap", setup: "var ks = []; for (var i = 0; i < 2000; i++) ks.push('k' + i); var px = new Proxy({}, { ownKeys: function () { return ks; }, getOwnPropertyDescriptor: function () { return { value: 1, enumerable: true, configurable: true }; } });", hot: "Object.getOwnPropertyDescriptors(px);", teardown: false },
    Class { class: "Object copy", issue: "#1874", workload: "spread of an object of 12,000 properties", setup: "var o = {}; for (var k = 0; k < 12000; k++) o['k' + k] = 1;", hot: "({ ...o });", teardown: false },
    Class { class: "Object copy", issue: "#1874", workload: "Object.assign from an object of 12,000 properties", setup: "var o = {}; for (var k = 0; k < 12000; k++) o['k' + k] = 1;", hot: "Object.assign({}, o);", teardown: false },
    Class { class: "Object copy", issue: "#1874", workload: "Object.getOwnPropertyDescriptors of an object of 2,000 properties", setup: "var o = {}; for (var k = 0; k < 2000; k++) o['k' + k] = 1;", hot: "Object.getOwnPropertyDescriptors(o);", teardown: false },
    Class { class: "Object copy", issue: "#1874", workload: "Object.freeze of an object of 30,000 properties", setup: "var o = {}; for (var k = 0; k < 30000; k++) o['k' + k] = 1;", hot: "Object.freeze(o);", teardown: false },
    Class { class: "structuredClone", issue: "#2198", workload: "clone of an array of 200k integers", setup: "var keep = null; var a = []; for (var k = 0; k < 200000; k++) a.push(k);", hot: "keep = structuredClone(a);", teardown: false },
    Class { class: "structuredClone", issue: "#1473", workload: "clone of an object of 100k string-named properties", setup: "var keep = null; var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1;", hot: "keep = structuredClone(o);", teardown: false },
    Class { class: "structuredClone", issue: "#1473", workload: "clone of a chain of objects nested 40,000 deep", setup: "var keep = null; var o = {}; for (var k = 0; k < 40000; k++) o = { n: o };", hot: "keep = structuredClone(o);", teardown: false },
    Class { class: "structuredClone", issue: "#2198", workload: "clone of an ArrayBuffer of 8 MiB", setup: "var keep = null; var b = new ArrayBuffer(8 << 20);", hot: "keep = structuredClone(b);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop the copy structuredClone made of a chain nested 40,000 deep", setup: "var o = {}; for (var k = 0; k < 40000; k++) o = { n: o }; var keep = structuredClone(o);", hot: "keep = null;", teardown: false },
    Class { class: "structuredClone", issue: "#1473, #2198", workload: "clone of a Map of 100k entries", setup: "var keep = null; var m = new Map(); for (var k = 0; k < 100000; k++) m.set(k, k);", hot: "keep = structuredClone(m);", teardown: false },
    Class { class: "structuredClone", issue: "#1473", workload: "clone of an array of 30k Uint8Array views over one buffer", setup: "var keep = null; var b = new ArrayBuffer(1024), a = []; for (var k = 0; k < 30000; k++) a.push(new Uint8Array(b, k & 511, 8));", hot: "keep = structuredClone(a);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "Object.keys of one object of 100k properties (the call structuredClone makes for its key list)", setup: "var o = {}; for (var k = 0; k < 100000; k++) o['k' + k] = 1;", hot: "Object.keys(o);", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "script builds a second chain nested 40,000 deep while the first is live (the allocation structuredClone makes for its copy)", setup: "var keep = null; var o = {}; for (var k = 0; k < 40000; k++) o = { n: o };", hot: "var c = {}; for (var k = 0; k < 40000; k++) c = { n: c }; keep = c;", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop a chain of objects nested 40,000 deep that the script built", setup: "var c = {}; for (var k = 0; k < 40000; k++) c = { n: c }; var keep = c; c = null;", hot: "keep = null;", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "script copies a Map of 100k entries through forEach and set (the work structuredClone does for its copy)", setup: "var keep = null; var m = new Map(); for (var k = 0; k < 100000; k++) m.set(k, k);", hot: "var m2 = new Map(); m.forEach(function (v, k) { m2.set(k, v); }); keep = m2;", teardown: false },
    Class { class: "GC over a large live source", issue: "#1473", workload: "script builds a second array of 30k Uint8Array views while the first is live (the allocation structuredClone makes for its copy)", setup: "var keep = null; var b = new ArrayBuffer(1024), a = []; for (var k = 0; k < 30000; k++) a.push(new Uint8Array(b, k & 511, 8));", hot: "var a2 = []; for (var k = 0; k < 30000; k++) a2.push(new Uint8Array(b, k & 511, 8)); keep = a2;", teardown: false },
    Class { class: "rope flatten", issue: "#1489", workload: "wide rope of 2 Mi chars, one flatten (what a URLSearchParams string argument is built from)", setup: "var r = WIDE; for (var k = 0; k < 21; k++) r = r + r;", hot: "r.charCodeAt(5);", teardown: false },
    Class { class: "huge free", issue: "#1489", workload: "drop an array of 128k small strings the script built (what a URLSearchParams list holds)", setup: "var keep = []; for (var k = 0; k < (1 << 17); k++) keep.push('s' + k);", hot: "keep = null;", teardown: false },
];

struct Row {
    c: &'static Class,
    gap: u64,
    lower_bound: bool,
    reads: usize,
    note: String,
}

fn measure(c: &'static Class) -> Row {
    let sh = shared().expect("RESTACT_REQUIRE_JS=1 and a built runner");
    let src = format!("function invoke(i){{ {} log('hot'); {} {TAIL} log('end'); return 'done'; }}", c.setup, c.hot)
        .replace("WIDE", WIDE);
    let r: Run = run(sh, &src, &Opts { fuel: FUEL, ..Opts::default() });
    let Some(hot) = r.logs.iter().find(|l| l.0 == "hot") else {
        return Row { c, gap: 0, lower_bound: true, reads: 0, note: format!("operands not built: {:?}", r.outcome) };
    };
    let end = r.logs.iter().find(|l| l.0 == "end");
    // Fuel left at the marker, at each read after it, and at the end of the stretch: the `end` log, or for a teardown class
    // the call's return, so that the release of what the call left live is in the stretch (no read follows a return).
    let stop = end.map_or(r.reads.len(), |e| e.2);
    let mut marks: Vec<u64> = vec![hot.1];
    marks.extend(r.reads[hot.2..stop].iter().copied());
    let reads_in_window = marks.len() - 1;
    marks.push(if c.teardown { FUEL.saturating_sub(r.fuel_used) } else { end.map_or(0, |e| e.1) });
    let gap = marks.windows(2).map(|w| w[0].saturating_sub(w[1])).max().unwrap_or(0);
    let note = match (&r.outcome, end) {
        (Outcome::Returned(s), Some(_)) if s.contains("Ok") => String::new(),
        (o, _) => format!("{o:?}"),
    };
    Row { c, gap, lower_bound: end.is_none() || reads_in_window == 0, reads: reads_in_window, note }
}

fn civil_date() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
    let z = secs / 86400 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn human(ns: f64) -> String {
    if ns >= 1e9 {
        format!("{:.2} s", ns / 1e9)
    } else if ns >= 1e6 {
        format!("{:.1} ms", ns / 1e6)
    } else {
        format!("{:.0} us", ns / 1e3)
    }
}

fn fmt_m(f: u64) -> String {
    format!("{:.1}M", f as f64 / 1e6)
}

fn table(rows: &[Row], sha: &str) -> String {
    let mut s = format!(
        "Runner sha256 `{sha}`, measured {}. Fuel is Wasmtime's, counted at each `monotonic-clock.now` import call from the first `log` after the operands are built to a loop that follows the stretch. A row above the 10M ceiling of ADR-0182 D3 is a residual, named by the open issue that owns it; a row no issue owns is one this runner's code must close.\n\n\
         | Class | Issue | Workload | Largest fuel between reads | At Cloudflare scale (estimate) |\n|---|---|---|---:|---:|\n",
        civil_date()
    );
    for r in rows {
        let cell = if r.lower_bound {
            format!("at least {} (no read closes the stretch)", fmt_m(r.gap))
        } else {
            fmt_m(r.gap)
        };
        let cf = human(r.gap as f64 * CF_NS_PER_FUEL);
        let cf = if r.lower_bound { format!("at least {cf}") } else { cf };
        s.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            r.c.class,
            r.c.issue,
            r.c.workload.replace('|', "\\|"),
            cell,
            cf
        ));
    }
    s.push_str("\nThe Cloudflare column assumes the issue's scale: one tick costs about 90 us there and the empty loop makes a tick every 0.5M fuel. It is an estimate, not a measurement on Cloudflare.\n");
    s
}

/// Run with `make js-gap-figures`.
#[test]
#[ignore = "a measurement: make js-gap-figures"]
fn gap_figures() {
    let sh = shared().expect("a built runner (scripts/build-js-runner.sh)");
    let rows: Vec<Row> = CLASSES.iter().map(measure).collect();
    for r in &rows {
        eprintln!(
            "gap {:>11} fuel, {} reads, lower_bound {}, {} | {} {} {}",
            r.gap, r.reads, r.lower_bound, r.note, r.c.issue, r.c.class, r.c.workload
        );
    }
    let md = table(&rows, &sh.sha256);
    if let Ok(p) = std::env::var("RESTACT_JS_GAP_REPORT") {
        std::fs::write(&p, &md).unwrap();
    }
    if let Ok(p) = std::env::var("RESTACT_JS_GAP_README") {
        let text = std::fs::read_to_string(&p).unwrap();
        let (a, b) =
            (text.find(BEGIN).expect("begin marker in the README"), text.find(END).expect("end marker in the README"));
        assert!(a < b, "markers out of order");
        let out = format!("{}{BEGIN}\n{md}{}", &text[..a], &text[b..]);
        std::fs::write(&p, out).unwrap();
    }
}

// ---- the search for the dearest URL input -------------------------------------------------------------------------------------
//
// The rows above are hand-picked shapes. This test looks for the worst mix instead: it builds inputs of exactly `URL_LIMIT` bytes
// of UTF-8 from nine classes of character (C0 controls, tab and newline, space, other characters the parse percent-encodes,
// plain ASCII, and two-, three-, four-byte and lone-surrogate characters), puts them in each place a URL holds text (an opaque
// path, a special and a non-special hierarchical path, a query, a fragment, userinfo, below a host, and as a base), and records
// the largest stretch between two clock reads of the parse. Coverage: a grid of shares in steps of a quarter over three classes at
// a time for every place (two grids, so the six classes that cost most are each in one), a seeded random search over all nine
// classes and every place and ordering, and, for the ten dearest inputs found, every ordering of the same shares (the classes in
// blocks, in the reverse order, and alternating in runs of 1, 7, 64 and 512 characters). It prints the ten largest with their
// recipe. Run it with `make js-url-search`.

/// The URL input limit of the runner (`MAX_INPUT` in web/url.rs), in bytes of UTF-8.
const URL_LIMIT: usize = 16 * 1024;
const NCLASS: usize = 18;
const CLASS_NAMES: [&str; NCLASS] = [
    "c0",
    "tabnl",
    "space",
    "pct",
    "ascii",
    "two",
    "three",
    "four",
    "lone",
    "at",
    "colon",
    "slash",
    "dot",
    "esc41",
    "esc2e",
    "backslash",
    "qmark",
    "hash",
];
/// The JS expression of one repeat of each class, and its bytes; the `pct` class (index 3) is set by the place.
const CLASS_JS: [(&str, usize); NCLASS] = [
    ("String.fromCharCode(1)", 1),
    ("String.fromCharCode(9, 10)", 2),
    ("' '", 1),
    ("", 0),
    ("'a'", 1),
    ("String.fromCharCode(233)", 2),
    ("String.fromCharCode(0x20ac)", 3),
    ("String.fromCodePoint(0x1f600)", 4),
    ("String.fromCharCode(0xd800)", 3),
    ("'@'", 1),
    ("':'", 1),
    ("'/'", 1),
    ("'.'", 1),
    ("'%41'", 3),
    ("'%2e'", 3),
    ("String.fromCharCode(92)", 1),
    ("'?'", 1),
    ("'#'", 1),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Place {
    OpaquePath,
    SpecialPath,
    SpecialQuery,
    OpaqueQuery,
    SpecialFragment,
    OpaqueFragment,
    Userinfo,
    UserAndPassword,
    BelowHost,
    BaseOpaque,
    BaseSpecial,
    BaseAndInput,
    HierarchicalNonSpecial,
}
const PLACES: [Place; 13] = [
    Place::OpaquePath,
    Place::SpecialPath,
    Place::SpecialQuery,
    Place::OpaqueQuery,
    Place::SpecialFragment,
    Place::OpaqueFragment,
    Place::Userinfo,
    Place::UserAndPassword,
    Place::BelowHost,
    Place::BaseOpaque,
    Place::BaseSpecial,
    Place::BaseAndInput,
    Place::HierarchicalNonSpecial,
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Order {
    Blocks,
    Reversed,
    Alternating(usize),
}

#[derive(Clone, Debug)]
struct Recipe {
    place: Place,
    /// Per mille of the fill's bytes given to each class; what is left is plain ASCII.
    shares: [u32; NCLASS],
    order: Order,
    /// Escaped letters at the front of the host of `BelowHost`.
    escaped_host: usize,
}

impl Recipe {
    fn describe(&self) -> String {
        let shares: Vec<String> = (0..NCLASS)
            .filter(|&i| self.shares[i] > 0)
            .map(|i| format!("{}={}", CLASS_NAMES[i], self.shares[i]))
            .collect();
        format!("{:?} {:?} [{}] escaped_host={}", self.place, self.order, shares.join(" "), self.escaped_host)
    }
}

/// The characters a place percent-encodes beyond controls and space, as JS char codes.
fn pct_codes(p: Place) -> &'static str {
    match p {
        Place::OpaquePath | Place::OpaqueQuery | Place::OpaqueFragment => "34, 60, 62, 96",
        Place::SpecialQuery => "34, 60, 62, 39",
        Place::SpecialFragment => "34, 60, 62, 96",
        Place::Userinfo | Place::UserAndPassword => "59, 61, 91, 93, 94, 124, 96, 123, 125, 34, 60, 62",
        _ => "34, 60, 62, 96, 123, 125",
    }
}

/// The script that builds the recipe's input and parses it, and what the parse is of: the text before and after the fill.
fn search_source(r: &Recipe) -> String {
    let (before, after): (String, &str) = match r.place {
        Place::OpaquePath => ("foo:x".into(), "x"),
        Place::SpecialPath => ("http://a/".into(), "x"),
        Place::SpecialQuery => ("http://a/?x".into(), "x"),
        Place::OpaqueQuery => ("foo:x?x".into(), "x"),
        Place::SpecialFragment => ("http://a/#x".into(), "x"),
        Place::OpaqueFragment => ("foo:x#x".into(), "x"),
        Place::Userinfo => ("http://".into(), "@h/"),
        Place::UserAndPassword => ("http://:".into(), "@h/"),
        Place::BelowHost => {
            let host: String = (0..255)
                .map(|i| {
                    if i < r.escaped_host {
                        "%61".to_string()
                    } else if i % 60 == 59 {
                        ".".into()
                    } else {
                        "a".to_string()
                    }
                })
                .collect();
            (format!("http://{host}/"), "x")
        }
        Place::BaseOpaque => ("foo:x".into(), "x"),
        Place::BaseSpecial | Place::BaseAndInput => ("http://a/".into(), "/"),
        Place::HierarchicalNonSpecial => ("foo://a/".into(), "x"),
    };
    let fill = URL_LIMIT - before.len() - after.len();
    // Bytes of each class's repeat, with the percent-encoded class's set sized by the place.
    let pct_len = pct_codes(r.place).split(',').count();
    let bytes_of = |i: usize| if i == 3 { pct_len } else { CLASS_JS[i].1 };
    let mut counts = [0usize; NCLASS];
    let mut used = 0;
    for i in 0..NCLASS {
        if i != 4 {
            counts[i] = (r.shares[i] as usize * fill / 1000) / bytes_of(i);
            used += counts[i] * bytes_of(i);
        }
    }
    counts[4] = fill - used;
    let exprs: Vec<String> = (0..NCLASS)
        .map(
            |i| if i == 3 { format!("String.fromCharCode({})", pct_codes(r.place)) } else { CLASS_JS[i].0.to_string() },
        )
        .collect();
    let parts: Vec<String> = (0..NCLASS).map(|i| format!("[{}, {}]", exprs[i], counts[i])).collect();
    let (mode, chunk) = match r.order {
        Order::Blocks => (0, 0),
        Order::Reversed => (1, 0),
        Order::Alternating(c) => (2, c),
    };
    let (setup, hot) = match r.place {
        Place::BaseOpaque => ("var big = 'foo:x' + mixed + 'x';".to_string(), "new URL('#x', big);"),
        Place::BaseSpecial => ("var big = 'http://a/' + mixed + '/';".to_string(), "new URL('x', big);"),
        Place::BaseAndInput => {
            ("var big = 'http://a/' + mixed + '/', t = 'x' + mixed;".to_string(), "new URL(t, big);")
        }
        // The fill split between the user name and the password, which the parser encodes apart.
        Place::UserAndPassword => (
            "var big = 'http://' + mix(P.map(function (p) { return [p[0], p[1] >> 1]; })) + ':' + \
             mix(P.map(function (p) { return [p[0], p[1] - (p[1] >> 1)]; })) + '@h/';"
                .to_string(),
            "new URL(big);",
        ),
        _ => (format!("var big = {} + mixed + {};", js_str(&before), js_str(after)), "new URL(big);"),
    };
    format!(
        "function invoke(i){{ var P = [{}]; var mode = {mode}, chunk = {chunk}; \
         if (mode === 1) P.reverse(); \
         function mix(P) {{ if (mode < 2) {{ return P.map(function (p) {{ return p[0].repeat(p[1]); }}).join(''); }} \
           var left = P.map(function (p) {{ return p[1]; }}), out = [], more = true; \
           while (more) {{ more = false; for (var j = 0; j < P.length; j++) {{ var k = Math.min(chunk, left[j]); \
             if (k > 0) {{ out.push(P[j][0].repeat(k)); left[j] -= k; more = true; }} }} }} \
           return out.join(''); }} \
         var mixed = mix(P); \
         {setup} log('bytes:' + new TextEncoder().encode(big).length); \
         log('hot'); var res = 'ok'; try {{ {hot} }} catch (e) {{ res = String(e.message); }} log('res:' + res); {TAIL} log('end'); return 'done'; }}",
        parts.join(", ")
    )
}

fn js_str(s: &str) -> String {
    format!("'{s}'")
}

struct Found {
    gap: u64,
    lower_bound: bool,
    res: String,
    recipe: Recipe,
}

fn search_measure(r: &Recipe) -> Found {
    let sh = shared().expect("RESTACT_REQUIRE_JS=1 and a built runner");
    let run: Run = run(sh, &search_source(r), &Opts { fuel: FUEL, ..Opts::default() });
    let mut res = String::from("no result");
    let mut bytes = String::new();
    for (m, _, _) in &run.logs {
        if let Some(v) = m.strip_prefix("res:") {
            res = v.to_string();
        }
        if let Some(v) = m.strip_prefix("bytes:") {
            bytes = v.to_string();
        }
    }
    if bytes != URL_LIMIT.to_string() && !matches!(r.place, Place::BaseAndInput) {
        panic!("a recipe built {bytes} bytes, not {URL_LIMIT}: {} ({:?})", r.describe(), run.outcome);
    }
    let Some(hot) = run.logs.iter().find(|l| l.0 == "hot") else {
        panic!("operands not built: {} {:?}", r.describe(), run.outcome);
    };
    let end = run.logs.iter().find(|l| l.0 == "end");
    let stop = end.map_or(run.reads.len(), |e| e.2);
    let mut marks: Vec<u64> = vec![hot.1];
    marks.extend(run.reads[hot.2..stop].iter().copied());
    let in_window = marks.len() - 1;
    marks.push(end.map_or(0, |e| e.1));
    let gap = marks.windows(2).map(|w| w[0].saturating_sub(w[1])).max().unwrap_or(0);
    Found { gap, lower_bound: end.is_none() || in_window == 0, res, recipe: r.clone() }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn recipe_of(place: Place, shares: [u32; NCLASS], order: Order) -> Recipe {
    Recipe { place, shares, order, escaped_host: 0 }
}

/// Run with `make js-url-search`.
#[test]
#[ignore = "a measurement: make js-url-search"]
fn url_input_search() {
    let mut found: Vec<Found> = Vec::new();
    // A mix with structure characters (a slash, a colon, an at sign) can put a host past 255 characters, or a base and an input at
    // the limit can resolve past the href limit: those are refused, and counted in the report.
    fn note(f: Found, found: &mut Vec<Found>) {
        found.push(f);
    }
    // The grids: three classes at a time in steps of a quarter, the rest plain ASCII.
    for triple in [[0usize, 5, 6], [3, 7, 2]] {
        for a in 0..=4u32 {
            for b in 0..=(4 - a) {
                for c in 0..=(4 - a - b) {
                    let mut shares = [0u32; NCLASS];
                    shares[triple[0]] = a * 250;
                    shares[triple[1]] = b * 250;
                    shares[triple[2]] = c * 250;
                    for place in PLACES {
                        note(search_measure(&recipe_of(place, shares, Order::Blocks)), &mut found);
                    }
                }
            }
        }
    }
    eprintln!("grid done: {} runs, largest {}", found.len(), found.iter().map(|f| f.gap).max().unwrap_or(0));
    // A seeded random search over all nine classes, every place and ordering.
    let mut rng = Rng(0x5eed_2198_0bad_cafe);
    for _ in 0..800 {
        let mut w = [0u64; NCLASS];
        let sparse = rng.below(3) == 0;
        for slot in w.iter_mut() {
            let on = if sparse { rng.below(4) == 0 } else { rng.below(2) == 0 };
            *slot = if on { 1 + rng.below(1000) } else { 0 };
        }
        if w.iter().all(|&x| x == 0) {
            w[rng.below(NCLASS as u64) as usize] = 1;
        }
        let sum: u64 = w.iter().sum();
        let mut shares = [0u32; NCLASS];
        for i in 0..NCLASS {
            shares[i] = (w[i] * 1000 / sum) as u32;
        }
        let place = PLACES[rng.below(PLACES.len() as u64) as usize];
        let order = match rng.below(5) {
            0 => Order::Blocks,
            1 => Order::Reversed,
            2 => Order::Alternating(1),
            3 => Order::Alternating(1 + rng.below(16) as usize),
            _ => Order::Alternating(1 + rng.below(512) as usize),
        };
        let mut r = recipe_of(place, shares, order);
        r.escaped_host = rng.below(86) as usize;
        note(search_measure(&r), &mut found);
    }
    eprintln!("random done: {} runs, largest {}", found.len(), found.iter().map(|f| f.gap).max().unwrap_or(0));
    // The ten dearest so far, in every ordering.
    found.sort_by_key(|f| std::cmp::Reverse(f.gap));
    let seeds: Vec<Recipe> = found.iter().take(10).map(|f| f.recipe.clone()).collect();
    for base in &seeds {
        for order in [
            Order::Blocks,
            Order::Reversed,
            Order::Alternating(1),
            Order::Alternating(7),
            Order::Alternating(64),
            Order::Alternating(512),
        ] {
            let mut r = base.clone();
            r.order = order;
            note(search_measure(&r), &mut found);
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.gap));
    // Distinct recipes only: the host's escapes change nothing outside `BelowHost`.
    let key = |f: &Found| {
        let mut r = f.recipe.clone();
        if r.place != Place::BelowHost {
            r.escaped_host = 0;
        }
        r.describe()
    };
    let mut seen = std::collections::HashSet::new();
    found.retain(|f| seen.insert(key(f)));
    let refused = found.iter().filter(|f| f.res == "The URL is too long").count();
    let invalid = found.iter().filter(|f| f.res == "Invalid URL").count();
    let mut report = format!(
        "{} distinct inputs of {URL_LIMIT} bytes searched ({refused} refused as too long, {invalid} invalid); the ten largest stretches between clock reads:\n",
        found.len()
    );
    for place in PLACES {
        if let Some(f) = found.iter().find(|f| f.recipe.place == place) {
            report.push_str(&format!("  most for {:?}: {} fuel, {}\n", place, fmt_m(f.gap), f.recipe.describe()));
        }
    }
    for (n, f) in found.iter().take(10).enumerate() {
        report.push_str(&format!(
            "{:>2}. {} fuel{} ({}) {}\n",
            n + 1,
            fmt_m(f.gap),
            if f.lower_bound { " (lower bound)" } else { "" },
            f.res,
            f.recipe.describe()
        ));
    }
    eprintln!("{report}");
    if let Ok(p) = std::env::var("RESTACT_JS_URL_SEARCH_REPORT") {
        std::fs::write(p, &report).unwrap();
    }
}
