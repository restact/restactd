//! `TextEncoder` and `TextDecoder` (restactd#2198): the WHATWG Encoding subset a verb can rely on, UTF-8 only. Each cell
//! runs a script and reads back a list of mismatches, so one run names every vector that is wrong. The cells assert
//! behaviour a script can observe, not how the names are installed.
use super::{run, run_with_heap, run_with_tick_cap};

/// Helpers every web-global cell script starts with. `need` makes a missing name fail the cell by name.
pub(crate) const PRELUDE: &str = r#"
var __bad = [];
function need(n) { if (typeof globalThis[n] === 'undefined') throw new ReferenceError(n + ' is not defined'); }
function eq(n, a, b) { if (a !== b) __bad.push(n + ': got ' + String(a) + ' want ' + String(b)); }
function done() { return __bad.length ? __bad.join(' | ') : 'ok'; }
function hex(a) { var o = []; for (var k = 0; k < a.length; k++) o.push(('0' + a[k].toString(16)).slice(-2)); return o.join(' '); }
function thrown(f) { try { f(); return 'none'; } catch (e) { return e && e.name; } }
function fffd(n) { return '\ufffd'.repeat(n); }
function u8() { return new Uint8Array(Array.prototype.slice.call(arguments)); }
"#;

pub(crate) type Failure = (String, String);

pub(crate) fn script(body: &str) -> String {
    format!("{PRELUDE}\nfunction invoke(i) {{ {body} }}")
}

/// Runs `body` as the body of `invoke` under the default budgets.
pub(crate) fn js(body: &str) -> String {
    match run(script(body).as_bytes(), b"") {
        Ok(out) => String::from_utf8(out).unwrap(),
        Err(e) => panic!("{}: {}", e.code, e.message),
    }
}

/// [`js`] under a heap of `heap` bytes; a stop is returned as (code, message).
pub(crate) fn js_heap(body: &str, heap: usize) -> Result<String, Failure> {
    run_with_heap(script(body).as_bytes(), b"", heap)
        .map(|b| String::from_utf8(b).unwrap())
        .map_err(|e| (e.code.to_string(), e.message.to_string()))
}

/// [`js`] under an interrupt cap of `ticks`, on a watchdog thread so a missing stop fails instead of hanging.
pub(crate) fn js_ticks(body: &str, ticks: u32) -> Result<String, Failure> {
    let src = script(body);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = run_with_tick_cap(src.as_bytes(), b"", ticks)
            .map(|b| String::from_utf8(b).unwrap())
            .map_err(|e| (e.code.to_string(), e.message.to_string()));
        let _ = tx.send(r);
    });
    rx.recv_timeout(std::time::Duration::from_secs(60)).expect("the script must be cut off, not run forever")
}

fn ok(body: &str) {
    assert_eq!(js(body), "ok");
}

#[test]
fn text_globals_are_classes_with_global_property_attributes() {
    ok(r#"
        need('TextEncoder'); need('TextDecoder');
        ['TextEncoder', 'TextDecoder'].forEach(function (n) {
            var d = Object.getOwnPropertyDescriptor(globalThis, n);
            eq(n + ' is a data property', d && typeof d.value, 'function');
            eq(n + ' writable', d.writable, true);
            eq(n + ' configurable', d.configurable, true);
            eq(n + ' enumerable', d.enumerable, false);
            eq(n + ' not listed by keys', Object.keys(globalThis).indexOf(n), -1);
            eq(n + ' called without new', thrown(function () { globalThis[n](); }), 'TypeError');
            eq(n + ' name', globalThis[n].name, n);
        });
        eq('encoder tag', Object.prototype.toString.call(new TextEncoder()), '[object TextEncoder]');
        eq('decoder tag', Object.prototype.toString.call(new TextDecoder()), '[object TextDecoder]');
        return done();
    "#);
}

#[test]
fn encode_produces_utf8_for_every_sequence_length() {
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        eq('encoding', e.encoding, 'utf-8');
        eq('ascii', hex(e.encode('Az09')), '41 7a 30 39');
        eq('two bytes', hex(e.encode('\u00e9')), 'c3 a9');
        eq('three bytes', hex(e.encode('\u20ac')), 'e2 82 ac');
        eq('four bytes', hex(e.encode('\ud83d\ude00')), 'f0 9f 98 80');
        eq('empty', e.encode('').length, 0);
        eq('no argument is empty', e.encode().length, 0);
        eq('undefined is empty', e.encode(undefined).length, 0);
        eq('max BMP', hex(e.encode('\uffff')), 'ef bf bf');
        eq('NUL is kept', hex(e.encode('a\u0000b')), '61 00 62');
        var r = e.encode('abc');
        eq('is a Uint8Array', Object.getPrototypeOf(r) === Uint8Array.prototype, true);
        eq('own buffer, offset 0', r.byteOffset + '/' + r.buffer.byteLength, '0/3');
        eq('buffers are not shared', e.encode('abc').buffer !== r.buffer, true);
        return done();
    "#);
}

#[test]
fn encode_converts_its_argument_with_tostring() {
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        eq('number', hex(e.encode(123)), '31 32 33');
        eq('null', hex(e.encode(null)), '6e 75 6c 6c');
        eq('object', hex(e.encode({ toString: function () { return '\u00e9'; } })), 'c3 a9');
        eq('symbol', thrown(function () { e.encode(Symbol('s')); }), 'TypeError');
        var tag = {};
        var got;
        try { e.encode({ toString: function () { throw tag; } }); } catch (x) { got = x; }
        eq('a throwing toString propagates as thrown', got === tag, true);
        return done();
    "#);
}

#[test]
fn encode_replaces_lone_surrogates_with_the_replacement_character() {
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        var R = 'ef bf bd';
        eq('lone high', hex(e.encode('\ud800')), R);
        eq('lone low', hex(e.encode('\udc00')), R);
        eq('reversed pair', hex(e.encode('\udc00\ud800')), R + ' ' + R);
        eq('high then ascii', hex(e.encode('\ud83dA')), R + ' 41');
        eq('ascii then low', hex(e.encode('A\ude00')), '41 ' + R);
        eq('two highs', hex(e.encode('\ud83d\ud83d')), R + ' ' + R);
        eq('pair after a lone high', hex(e.encode('\ud800\ud83d\ude00')), R + ' f0 9f 98 80');
        eq('valid pair is kept', hex(e.encode('\ud83d\ude00')), 'f0 9f 98 80');
        eq('trailing high', hex(e.encode('a\ud83d')), '61 ' + R);
        return done();
    "#);
}

#[test]
fn encode_is_correct_across_internal_slice_boundaries() {
    // A lone surrogate or a four-byte character can straddle any slice an implementation copies in; walk the sizes around 64 KiB and 256 KiB.
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        [65533, 65534, 65535, 65536, 65537, 262141, 262143, 262144, 262145].forEach(function (n) {
            var r = e.encode('a'.repeat(n) + '\ud800' + 'b');
            eq('lone at ' + n + ' length', r.length, n + 4);
            eq('lone at ' + n + ' bytes', hex(r.subarray(n - 1, n + 4)), '61 ef bf bd 62');
            var p = e.encode('a'.repeat(n) + '\ud83d\ude00z');
            eq('pair at ' + n, hex(p.subarray(n - 1, n + 5)), '61 f0 9f 98 80 7a');
            var w = e.encode('\u20ac'.repeat(n) + '\udc00');
            eq('wide at ' + n + ' length', w.length, n * 3 + 3);
            eq('wide at ' + n + ' tail', hex(w.subarray(n * 3 - 3)), 'e2 82 ac ef bf bd');
        });
        return done();
    "#);
}

#[test]
fn encode_into_writes_whole_code_points_and_counts_utf16_units() {
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        function into(src, n) { var d = new Uint8Array(n).fill(0xaa); var r = e.encodeInto(src, d); return JSON.stringify(r) + ' ' + hex(d); }
        eq('fits exactly', into('\u20ac\u20ac', 6), '{"read":2,"written":6} e2 82 ac e2 82 ac');
        eq('second char does not fit', into('\u20ac\u20ac', 4), '{"read":1,"written":3} e2 82 ac aa');
        eq('astral needs four', into('\ud83d\ude00', 3), '{"read":0,"written":0} aa aa aa');
        eq('astral counts two units', into('\ud83d\ude00', 4), '{"read":2,"written":4} f0 9f 98 80');
        eq('mixed', into('a\ud83d\ude00', 4), '{"read":1,"written":1} 61 aa aa aa');
        eq('mixed fits', into('a\ud83d\ude00', 5), '{"read":3,"written":5} 61 f0 9f 98 80');
        eq('empty destination', into('abc', 0), '{"read":0,"written":0} ');
        eq('empty source', into('', 2), '{"read":0,"written":0} aa aa');
        eq('lone surrogate is replaced', into('\ud800', 3), '{"read":1,"written":3} ef bf bd');
        eq('lone surrogate does not fit', into('\ud800', 2), '{"read":0,"written":0} aa aa');
        eq('bytes past written are untouched', into('ab', 5), '{"read":2,"written":2} 61 62 aa aa aa');
        var buf = new Uint8Array(8).fill(0xaa);
        var view = new Uint8Array(buf.buffer, 2, 4);
        var r = e.encodeInto('wxyz!', view);
        eq('view bounds: counts', r.read + '/' + r.written, '4/4');
        eq('view bounds: bytes', hex(buf), 'aa aa 77 78 79 7a aa aa');
        eq('result key order', Object.keys(r).join(), 'read,written');
        return done();
    "#);
}

#[test]
fn encode_into_takes_a_shared_destination_and_refuses_other_types() {
    ok(r#"
        need('TextEncoder');
        var e = new TextEncoder();
        var s = new Uint8Array(new SharedArrayBuffer(4));
        var r = e.encodeInto('hi', s);
        eq('shared destination', r.read + '/' + r.written + ' ' + hex(s), '2/2 68 69 00 00');
        var buf = new ArrayBuffer(8);
        [['Uint8ClampedArray', new Uint8ClampedArray(8)], ['Int8Array', new Int8Array(8)], ['Uint16Array', new Uint16Array(4)],
         ['DataView', new DataView(buf)], ['ArrayBuffer', buf], ['Array', [0, 0]], ['undefined', undefined], ['null', null],
         ['object', {}], ['Proxy', new Proxy(new Uint8Array(8), {})], ['forged', Object.create(Uint8Array.prototype)]
        ].forEach(function (c) {
            eq('destination ' + c[0], thrown(function () { e.encodeInto('a', c[1]); }), 'TypeError');
        });
        eq('missing destination', thrown(function () { e.encodeInto('a'); }), 'TypeError');
        eq('symbol source', thrown(function () { e.encodeInto(Symbol('s'), new Uint8Array(2)); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn encoder_methods_refuse_a_foreign_receiver() {
    ok(r#"
        need('TextEncoder'); need('TextDecoder');
        var enc = TextEncoder.prototype.encode, into = TextEncoder.prototype.encodeInto;
        var get = Object.getOwnPropertyDescriptor(TextEncoder.prototype, 'encoding').get;
        eq('encode', thrown(function () { enc.call({}, 'a'); }), 'TypeError');
        eq('encodeInto', thrown(function () { into.call({}, 'a', new Uint8Array(2)); }), 'TypeError');
        eq('encoding getter', thrown(function () { get.call({}); }), 'TypeError');
        eq('decoder object is no encoder', thrown(function () { enc.call(new TextDecoder(), 'a'); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn decoder_accepts_the_utf8_labels_only() {
    ok(r#"
        need('TextDecoder');
        ['utf-8', 'UTF-8', 'Utf8', 'utf8', ' utf-8 ', '\tutf-8\n', '\r\f utf8', 'unicode-1-1-utf-8', 'unicode11utf8', 'unicode20utf8', 'x-unicode20utf8', 'UNICODE-1-1-UTF-8']
            .forEach(function (l) { eq('label ' + JSON.stringify(l), new TextDecoder(l).encoding, 'utf-8'); });
        eq('default', new TextDecoder().encoding, 'utf-8');
        eq('undefined label', new TextDecoder(undefined).encoding, 'utf-8');
        ['latin1', 'iso-8859-1', 'ascii', 'utf-16le', 'utf-16', 'utf-16be', 'windows-1252', 'shift_jis', 'gbk', 'bogus', '', 'utf-', 'utf-8x', '\u00a0utf-8', '\u2003utf-8', 'utf-8\u0000']
            .forEach(function (l) { eq('refused ' + JSON.stringify(l), thrown(function () { new TextDecoder(l); }), 'RangeError'); });
        eq('symbol label', thrown(function () { new TextDecoder(Symbol('s')); }), 'TypeError');
        eq('called without new', thrown(function () { TextDecoder(); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn decoder_flags_default_off_and_follow_the_options() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        eq('fatal default', d.fatal, false);
        eq('ignoreBOM default', d.ignoreBOM, false);
        var f = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });
        eq('fatal set', f.fatal, true);
        eq('ignoreBOM set', f.ignoreBOM, true);
        eq('truthy is coerced', new TextDecoder('utf-8', { fatal: 1 }).fatal, true);
        eq('null options', new TextDecoder('utf-8', null).fatal, false);
        eq('undefined options', new TextDecoder('utf-8', undefined).fatal, false);
        var get = Object.getOwnPropertyDescriptor(TextDecoder.prototype, 'fatal').get;
        eq('getter on a foreign receiver', thrown(function () { get.call({}); }), 'TypeError');
        eq('decode on a foreign receiver', thrown(function () { TextDecoder.prototype.decode.call({}, u8(65)); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn decode_returns_well_formed_text() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        eq('mixed', d.decode(u8(0x41, 0xc3, 0xa9, 0xe2, 0x82, 0xac, 0xf0, 0x9f, 0x98, 0x80)), 'A\u00e9\u20ac\ud83d\ude00');
        eq('no argument', d.decode(), '');
        eq('undefined', d.decode(undefined), '');
        eq('empty view', d.decode(new Uint8Array(0)), '');
        eq('NUL', d.decode(u8(0x61, 0, 0x62)), 'a\u0000b');
        eq('encoded U+FFFD is kept', d.decode(u8(0xef, 0xbf, 0xbd)), '\ufffd');
        eq('max code point', d.decode(u8(0xf4, 0x8f, 0xbf, 0xbf)), '\udbff\udfff');
        eq('no lone surrogate in the output', /[\ud800-\udfff]/.test(d.decode(u8(0xed, 0xa0, 0x80))), false);
        eq('decode(undefined, options)', d.decode(undefined, { stream: false }), '');
        eq('null options', d.decode(u8(65), null), 'A');
        return done();
    "#);
}

#[test]
fn decode_replaces_each_maximal_invalid_subpart_once() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        var F = '\ufffd';
        [[[0xf0, 0x80, 0x80], fffd(3)], [[0xc0, 0xaf], fffd(2)], [[0xc0], fffd(1)], [[0xc1, 0xbf], fffd(2)],
         [[0xed, 0xa0, 0x80], fffd(3)], [[0xe0, 0x80, 0x80], fffd(3)], [[0xe2, 0x82, 0x41], F + 'A'], [[0xf0, 0x9f, 0x98, 0x41], F + 'A'],
         [[0xf4, 0x90, 0x80, 0x80], fffd(4)], [[0xff], F], [[0xfe, 0xff], fffd(2)], [[0x80], F], [[0x41, 0x80, 0x42], 'A' + F + 'B'],
         [[0xf8, 0x88, 0x80, 0x80, 0x80], fffd(5)], [[0xe2, 0x28, 0xa1], F + '(' + F], [[0xc3], F], [[0xe2, 0x82], F], [[0xf0, 0x9f], F],
         [[0xf0, 0x9f, 0x98], F], [[0xc3, 0xc3, 0xa9], F + '\u00e9'], [[0x61, 0xe2, 0x82], 'a' + F]
        ].forEach(function (c) { eq('bytes ' + hex(c[0]), d.decode(new Uint8Array(c[0])), c[1]); });
        return done();
    "#);
}

#[test]
fn fatal_decoding_throws_a_type_error_on_the_first_error() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder('utf-8', { fatal: true });
        eq('valid text', d.decode(u8(0xc3, 0xa9)), '\u00e9');
        [[0xff], [0xc0, 0xaf], [0xed, 0xa0, 0x80], [0xe2, 0x82], [0xf0, 0x80, 0x80], [0x41, 0x80]].forEach(function (c) {
            eq('bytes ' + hex(c), thrown(function () { d.decode(new Uint8Array(c)); }), 'TypeError');
        });
        eq('decoder still usable', d.decode(u8(0x42)), 'B');
        d.decode(u8(0xe2), { stream: true });
        eq('error across stream chunks', thrown(function () { d.decode(u8(0x41)); }), 'TypeError');
        eq('state is reset after the error', d.decode(u8(0x43)), 'C');
        eq('incomplete input without stream', thrown(function () { d.decode(u8(0xe2)); }), 'TypeError');
        eq('incomplete input with stream is held', d.decode(u8(0xe2), { stream: true }), '');
        return done();
    "#);
}

#[test]
fn bom_is_stripped_once_at_the_start_unless_ignored() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        eq('stripped', d.decode(u8(0xef, 0xbb, 0xbf, 0x41)), 'A');
        eq('stripped on a reused decoder', d.decode(u8(0xef, 0xbb, 0xbf, 0x42)), 'B');
        eq('only one', d.decode(u8(0xef, 0xbb, 0xbf, 0xef, 0xbb, 0xbf, 0x41)), '\ufeffA');
        eq('mid-stream is kept', d.decode(u8(0x41, 0xef, 0xbb, 0xbf)), 'A\ufeff');
        eq('only a BOM', d.decode(u8(0xef, 0xbb, 0xbf)), '');
        var k = new TextDecoder('utf-8', { ignoreBOM: true });
        eq('ignoreBOM keeps it', k.decode(u8(0xef, 0xbb, 0xbf, 0x41)), '\ufeffA');
        d.decode(u8(0xef, 0xbb), { stream: true });
        eq('BOM split across chunks', d.decode(u8(0xbf, 0x41)), 'A');
        eq('and the next call strips again', d.decode(u8(0xef, 0xbb, 0xbf, 0x42)), 'B');
        eq('first chunk without a BOM', d.decode(u8(0x41), { stream: true }), 'A');
        eq('BOM in a later chunk is kept', d.decode(u8(0xef, 0xbb, 0xbf)), '\ufeff');
        eq('a BOM-looking invalid prefix', d.decode(u8(0xef, 0xbb, 0x41)), '\ufffdA');
        return done();
    "#);
}

#[test]
fn streaming_joins_a_character_split_at_every_byte() {
    ok(r#"
        need('TextDecoder');
        [[[0xc3, 0xa9], '\u00e9'], [[0xe2, 0x82, 0xac], '\u20ac'], [[0xf0, 0x9f, 0x98, 0x80], '\ud83d\ude00'],
         [[0x61, 0xe2, 0x82, 0xac, 0x62], 'a\u20acb']].forEach(function (c) {
            var b = new Uint8Array(c[0]);
            for (var i = 0; i <= b.length; i++) {
                var d = new TextDecoder();
                var out = d.decode(b.slice(0, i), { stream: true }) + d.decode(b.slice(i));
                eq('split ' + hex(b) + ' at ' + i, out, c[1]);
            }
            for (var i = 0; i <= b.length; i++) for (var j = i; j <= b.length; j++) {
                var d = new TextDecoder();
                var out = d.decode(b.slice(0, i), { stream: true }) + d.decode(b.slice(i, j), { stream: true }) + d.decode(b.slice(j));
                eq('split ' + hex(b) + ' at ' + i + ',' + j, out, c[1]);
            }
        });
        var all = u8(0x41, 0xc3, 0xa9, 0xe2, 0x82, 0xac, 0xf0, 0x9f, 0x98, 0x80, 0x42);
        var d = new TextDecoder(), s = '';
        for (var k = 0; k < all.length; k++) s += d.decode(all.slice(k, k + 1), { stream: true });
        s += d.decode();
        eq('byte by byte', s, 'A\u00e9\u20ac\ud83d\ude00B');
        return done();
    "#);
}

#[test]
fn streaming_flushes_an_incomplete_sequence_as_one_replacement() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        eq('held', d.decode(u8(0xf0, 0x9f), { stream: true }), '');
        eq('flushed by a call without input', d.decode(), '\ufffd');
        eq('flush leaves a clean state', d.decode(u8(0x41)), 'A');
        eq('held again', d.decode(u8(0xe2), { stream: true }), '');
        eq('an invalid continuation ends it', d.decode(u8(0x41)), '\ufffdA');
        eq('flushed by input without stream', d.decode(u8(0xe2, 0x82)), '\ufffd');
        eq('without stream an incomplete tail is replaced', d.decode(u8(0xf0, 0x9f)), '\ufffd');
        eq('undefined input with stream', d.decode(undefined, { stream: true }), '');
        eq('invalid bytes are replaced as they arrive', d.decode(u8(0xff, 0x41), { stream: true }), '\ufffdA');
        eq('stream: 1 is truthy', d.decode(u8(0xe2), { stream: 1 }), '');
        eq('stream: 0 is not', d.decode(u8(0x82), { stream: 0 }), '\ufffd');
        return done();
    "#);
}

#[test]
fn decode_reads_any_buffer_source() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        var a = u8(0, 0x41, 0x42, 0);
        eq('ArrayBuffer', d.decode(u8(0x41, 0x42).buffer), 'AB');
        eq('subarray honours offset and length', d.decode(a.subarray(1, 3)), 'AB');
        eq('Uint16Array reads its bytes', d.decode(new Uint16Array([0x4241, 0x4443])), 'ABCD');
        eq('DataView honours offset and length', d.decode(new DataView(a.buffer, 1, 2)), 'AB');
        eq('Float32Array reads its bytes', d.decode(new Float32Array(1)), '\u0000\u0000\u0000\u0000');
        eq('Int8Array', d.decode(new Int8Array([-1])), '\ufffd');
        eq('Uint8ClampedArray', d.decode(new Uint8ClampedArray([0x41])), 'A');
        var sab = new Uint8Array(new SharedArrayBuffer(2)); sab[0] = 0x68; sab[1] = 0x69;
        eq('shared view', d.decode(sab), 'hi');
        eq('SharedArrayBuffer', d.decode(sab.buffer), 'hi');
        [['string', 'abc'], ['number', 123], ['array', [65]], ['object', {}], ['null', null], ['true', true], ['symbol', Symbol('s')],
         ['Proxy', new Proxy(new Uint8Array(2), {})], ['forged view', Object.create(Uint8Array.prototype)], ['function', function () {}]
        ].forEach(function (c) { eq('input ' + c[0], thrown(function () { d.decode(c[1]); }), 'TypeError'); });
        return done();
    "#);
}

#[test]
fn decode_copies_its_input_at_the_call() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        var a = u8(0x41, 0x42);
        var s = d.decode(a);
        a[0] = 0x5a;
        eq('later writes do not reach the string', s, 'AB');
        var big = new Uint8Array(1 << 20).fill(0x61);
        var t = d.decode(big);
        big.fill(0x62);
        eq('a large result is a copy too', t.length + t.charAt(0) + t.charAt(t.length - 1), (1 << 20) + 'aa');
        return done();
    "#);
}

#[test]
fn a_large_decode_is_correct_across_internal_pieces() {
    // Invalid bytes and multi-byte characters placed around the sizes an implementation might split at (64 KiB and 256 KiB).
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        [65535, 65536, 65537, 262143, 262144, 262145].forEach(function (n) {
            var b = new Uint8Array(n + 8).fill(0x61);
            b.set([0xe2, 0x82, 0xac], n - 1);
            b.set([0xff], n + 4);
            var s = d.decode(b);
            eq('length at ' + n, s.length, n + 6);
            eq('euro at ' + n, s.charAt(n - 1), '\u20ac');
            eq('replacement at ' + n, s.charAt(n + 2), '\ufffd');
            var t = new Uint8Array(n + 8).fill(0x61);
            t.set([0xf0, 0x9f, 0x98, 0x80], n - 2);
            eq('astral at ' + n, d.decode(t).slice(n - 2, n), '\ud83d\ude00');
        });
        return done();
    "#);
}

#[test]
fn decode_options_errors_propagate_and_the_decoder_survives() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        var tag = {};
        var got;
        try { d.decode(u8(65), { get stream() { throw tag; } }); } catch (x) { got = x; }
        eq('a throwing getter propagates as thrown', got === tag, true);
        eq('decoder still works', d.decode(u8(66)), 'B');
        var order = [];
        new TextDecoder('utf-8', { get fatal() { order.push('fatal'); return false; }, get ignoreBOM() { order.push('ignoreBOM'); return false; } });
        eq('constructor option order', order.join(), 'fatal,ignoreBOM');
        var calls = 0;
        d.decode(u8(65), { get stream() { calls++; return false; } });
        eq('stream is read once', calls, 1);
        return done();
    "#);
}
