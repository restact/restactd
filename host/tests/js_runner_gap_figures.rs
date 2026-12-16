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
    Class { class: "URL", issue: "#2198", workload: "parse of a 32 Ki path (the input cap)", setup: "var s = 'http://a/' + 'p'.repeat(32768 - 9);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 32 Ki path of spaces, each encoded to three bytes", setup: "var s = 'http://a/' + ' '.repeat(32768 - 10) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 12 Ki astral characters against a base (24,576 units, 48 KiB of UTF-8, each pair encoded to twelve bytes)", setup: "var s = String.fromCodePoint(0x1f600).repeat(12288), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 32 Ki query", setup: "var s = 'http://a/?' + 'q'.repeat(32768 - 10);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 32 Ki fragment", setup: "var s = 'http://a/#' + 'f'.repeat(32768 - 10);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 24 Ki two-byte characters against a base (48 KiB of UTF-8, 144 KiB encoded)", setup: "var s = String.fromCharCode(233).repeat(24576), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 16 Ki three-byte characters against a base (48 KiB of UTF-8, 144 KiB encoded)", setup: "var s = String.fromCharCode(0x20ac).repeat(16384), b = 'http://a/';", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of 24 Ki two-byte characters against a 32 Ki ASCII base (the base and the input are two parses)", setup: "var s = String.fromCharCode(233).repeat(24576), b = 'http://a/' + 'p'.repeat(32768 - 9);", hot: "new URL(s, b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "canParse of a host of one 2,000-digit punycode label (refused by the host scan before it is parsed)", setup: "var s = 'http://xn--9ca' + 'a'.repeat(1997) + '/';", hot: "URL.canParse(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 32 Ki host of 32 punycode labels of 1,000 digits each (refused by the host scan before it is parsed)", setup: "var s = 'http://' + Array(32).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/';", hot: "try { new URL(s); } catch (e) {}", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 32,700-character upper-case host (refused by the host scan before it is parsed)", setup: "var s = 'http://' + 'A'.repeat(32700) + '/';", hot: "try { new URL(s); } catch (e) {}", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character host of four 63-character xn-- labels, each decoding to 57 characters (accepted)", setup: "var L = 'xn--9ca' + 'a'.repeat(56), s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character host of four 63-character xn-- labels of 59 digits each, each decoding to 59 characters (accepted)", setup: "var L = 'xn--' + 'a'.repeat(59), s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 251-character host of four xn-- labels of 41 characters each inserted at the front of the last (accepted)", setup: "var L = 'xn--xdabcdefghijklmnopqrstuvwxyz0a1a2a3a4a5a6a7a8a9azb0b1b1b2b', s = 'http://' + [L, L, L, L].join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 255-character upper-case host of four 63-character labels (accepted)", setup: "var s = 'http://' + ['A', 'B', 'C', 'D'].map(function (c) { return c.repeat(63); }).join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 255 percent-escaped upper-case letters (765 characters, accepted)", setup: "var s = 'http://' + '%41'.repeat(255) + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 128 one-character labels (255 characters, accepted)", setup: "var s = 'http://' + Array(128).fill('a').join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a host of 31 xn-- labels of 7 characters (247 characters, accepted)", setup: "var s = 'http://' + Array(31).fill('xn--9ca').join('.') + '/';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is one 2,000-digit punycode label (refused by the host scan, \"null\")", setup: "var u = new URL('blob:http://xn--9ca' + 'a'.repeat(1997) + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is 32 punycode labels of 1,000 digits each (refused by the host scan, \"null\")", setup: "var u = new URL('blob:http://' + Array(32).fill('xn--9ca' + 'a'.repeat(999)).join('.') + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose path is 144 KiB once percent-encoded (over the input limit, \"null\")", setup: "var u = new URL('blob:http://a/' + '\\u20ac'.repeat(16000));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner URL has a 32 Ki path (accepted)", setup: "var u = new URL('blob:http://a/' + 'p'.repeat(32000));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner host is four 63-character xn-- labels (accepted)", setup: "var L = 'xn--9ca' + 'a'.repeat(56), u = new URL('blob:http://' + [L, L, L, L].join('.') + '/');", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner path is 3,600 three-byte characters, 32,400 characters once percent-encoded (accepted)", setup: "var u = new URL('blob:http://a/' + '\\u20ac'.repeat(3600));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner path is 32,740 characters that each encode to three (accepted)", setup: "var u = new URL('blob:http://a/' + '<'.repeat(32740));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of origin of a blob URL whose inner URL is a blob URL of 32 Ki characters (opaque, not parsed again)", setup: "var u = new URL('blob:blob:' + 'p'.repeat(32758));", hot: "u.origin;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 24,574 two-byte characters (48 KiB of UTF-8)", setup: "var s = 'foo:' + 'X'.repeat(24574).replace(/X/g, String.fromCharCode(233));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 32 Ki spaces", setup: "var s = 'foo:' + ' '.repeat(32763) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 32 Ki C0 controls, each encoded to three", setup: "var s = 'foo:x' + String.fromCharCode(1).repeat(32760) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 12,286 astral characters (48 KiB of UTF-8)", setup: "var s = 'foo:' + String.fromCodePoint(0x1F600).repeat(12286);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special query of 32 Ki characters that each encode to three", setup: "var s = 'foo:x?' + '<'.repeat(32760);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special fragment of 32 Ki C0 controls, each encoded to three", setup: "var s = 'foo:x#' + String.fromCharCode(1).repeat(32758) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special hierarchical path of 32 Ki characters that each encode to three", setup: "var s = 'foo://a/' + '<'.repeat(32755);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a special path of 32 Ki characters that each encode to three", setup: "var s = 'http://a/' + '<'.repeat(32757);", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 16,382 three-byte characters (48 KiB of UTF-8)", setup: "var s = 'foo:' + 'X'.repeat(16382).replace(/X/g, String.fromCharCode(0x20ac));", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a non-special opaque path of 32 Ki tabs around one character (all removed)", setup: "var s = 'foo:x' + String.fromCharCode(9).repeat(32760) + 'x';", hot: "new URL(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a fragment against a base that is a non-special opaque path of 24,574 two-byte characters (the base is parsed first)", setup: "var b = 'foo:' + 'X'.repeat(24574).replace(/X/g, String.fromCharCode(233));", hot: "new URL('#x', b);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "parse of a 24,574 two-byte character fragment against a short non-special opaque base", setup: "var f = '#' + 'X'.repeat(24573).replace(/X/g, String.fromCharCode(233));", hot: "new URL(f, 'foo:x');", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "canParse of a 32 Ki path", setup: "var s = 'http://a/' + 'p'.repeat(32768 - 9);", hot: "URL.canParse(s);", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "read of href, a 32 Ki URL", setup: "var u = new URL('http://a/' + 'p'.repeat(32768 - 9));", hot: "u.href;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "set of search to a 32 Ki query", setup: "var u = new URL('http://a/'), q = 'q'.repeat(32768 - 9);", hot: "u.search = q;", teardown: false },
    Class { class: "URL", issue: "#2198", workload: "first read of searchParams of a URL with a query of 8,000 pairs", setup: "var u = new URL('http://a/?' + 'k=v&'.repeat(8000));", hot: "u.searchParams;", teardown: false },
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
    Class { class: "URLSearchParams", issue: "#2198", workload: "append to the list of a URL whose query has 8,000 pairs", setup: "var u = new URL('http://a/?' + 'k=v&'.repeat(8000)), p = u.searchParams;", hot: "p.append('x', 'y');", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "append to the list of a URL whose query is 30,000 characters (the rewrite sets the query again)", setup: "var u = new URL('http://a/?k=' + 'v'.repeat(30000)), p = u.searchParams;", hot: "p.append('x', 'y');", teardown: false },
    Class { class: "URLSearchParams", issue: "#2198", workload: "append of 64 KiB to the list of a URL, refused past the 32 Ki query limit", setup: "var u = new URL('http://a/?k=v'), p = u.searchParams, big = 'v'.repeat(64 << 10);", hot: "try { p.append('x', big); } catch (e) {}", teardown: false },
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
