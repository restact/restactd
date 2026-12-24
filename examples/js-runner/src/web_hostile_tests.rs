//! Hostile cells for the text and crypto web globals (restactd#2198): a script that forges types, replaces what a native
//! might call, throws from getters or runs the budgets out must get the engine's own answers. A stop (memory or CPU)
//! is uncatchable (ADR-0179), so a catch clause around the call never runs.
use super::web_text_tests::{js, js_heap, js_ticks};

const MIB: usize = 1024 * 1024;

fn ok(body: &str) {
    assert_eq!(js(body), "ok");
}

fn stopped(r: Result<String, (String, String)>, code: &str, what: &str) {
    match r {
        Err((c, m)) => assert_eq!(c, code, "{what}: {m}"),
        Ok(v) => panic!("{what}: expected {code}, the call answered {v:?}"),
    }
}

#[test]
fn replacing_what_a_native_could_call_changes_nothing() {
    // The natives read typed arrays, build results and convert arguments without a lookup a script can redirect.
    ok(r#"
        need('TextEncoder'); need('TextDecoder'); need('crypto');
        var enc = new TextEncoder(), dec = new TextDecoder();
        var encode = TextEncoder.prototype.encode, encodeInto = TextEncoder.prototype.encodeInto, decode = TextDecoder.prototype.decode;
        var grv = crypto.getRandomValues, uuid = crypto.randomUUID;
        var TA = Object.getPrototypeOf(Uint8Array.prototype);
        var boom = function (k) { return { get: function () { throw new Error('hijacked ' + k); }, set: function () { throw new Error('hijacked set ' + k); }, configurable: true }; };
        ['buffer', 'byteLength', 'byteOffset', 'length'].forEach(function (k) { Object.defineProperty(TA, k, boom(k)); });
        Object.defineProperty(TA, Symbol.toStringTag, boom('tag'));
        Object.defineProperty(Uint8Array.prototype, 'constructor', boom('constructor'));
        Object.defineProperty(Uint8Array, Symbol.species, boom('species'));
        ['read', 'written', '0', '1', '2', 'length', 'stream', 'fatal', 'ignoreBOM', 'message', 'name', 'code'].forEach(function (k) { Object.defineProperty(Object.prototype, k, boom(k)); });
        Array.prototype[Symbol.iterator] = function () { throw new Error('hijacked iterator'); };
        TextEncoder.prototype.encode = function () { throw new Error('hijacked encode'); };
        TextDecoder.prototype.decode = function () { throw new Error('hijacked decode'); };
        TextEncoder.prototype.constructor = null; TextDecoder.prototype.constructor = null;
        String.prototype.toString = function () { throw new Error('hijacked toString'); };
        var a = encode.call(enc, 'a\u00e9');
        eq('encode bytes', a[0] + '/' + a[1] + '/' + a[2], '97/195/169');
        var into = new Uint8Array(4);
        var r = encodeInto.call(enc, 'hi', into);
        eq('encodeInto result', r.read + '/' + r.written, '2/2');
        eq('decode', decode.call(dec, a), 'a\u00e9');
        var big = new Uint8Array(8);
        eq('getRandomValues returns its argument', grv.call(crypto, big) === big, true);
        eq('randomUUID', typeof uuid.call(crypto), 'string');
        var err;
        try { grv.call(crypto, new Float32Array(2)); } catch (e) { err = e; }
        eq('the error object is built without lookups', err instanceof DOMException, true);
        return done();
    "#);
}

#[test]
fn a_forged_or_proxied_input_is_refused_without_running_a_trap() {
    ok(r#"
        need('TextEncoder'); need('TextDecoder'); need('crypto');
        var traps = 0;
        var h = new Proxy({}, { get: function (t, k) { return function () { traps++; return Reflect[k].apply(Reflect, arguments); }; } });
        var p = new Proxy(new Uint8Array(8), h);
        var tagged = { [Symbol.toStringTag]: 'Uint8Array', length: 8, buffer: new ArrayBuffer(8), byteLength: 8 };
        var sub = Object.create(Uint8Array.prototype);
        var dv = Object.create(DataView.prototype);
        var ab = Object.create(ArrayBuffer.prototype);
        [['proxy', p], ['tagged object', tagged], ['subclass-less forgery', sub], ['forged DataView', dv], ['forged ArrayBuffer', ab]].forEach(function (c) {
            eq('decode ' + c[0], thrown(function () { new TextDecoder().decode(c[1]); }), 'TypeError');
            eq('encodeInto ' + c[0], thrown(function () { new TextEncoder().encodeInto('a', c[1]); }), 'TypeError');
            eq('getRandomValues ' + c[0], thrown(function () { crypto.getRandomValues(c[1]); }), 'TypeError');
        });
        eq('no proxy trap ran', traps, 0);
        class Sub extends Uint8Array {}
        var s = new Sub(4);
        eq('a real subclass instance is a Uint8Array', crypto.getRandomValues(s) === s, true);
        eq('and decodes', new TextDecoder().decode(new Sub(0)), '');
        return done();
    "#);
}

#[test]
fn getters_and_traps_that_throw_propagate_unchanged_and_leave_no_state() {
    ok(r#"
        need('TextEncoder'); need('TextDecoder');
        var tag = {};
        function caught(f) { try { f(); } catch (e) { return e; } return 'none'; }
        var d = new TextDecoder();
        eq('options getter', caught(function () { d.decode(u8(65), { get stream() { throw tag; } }); }), tag);
        var po = new Proxy({}, { get: function () { throw tag; } });
        eq('options proxy', caught(function () { d.decode(u8(65), po); }), tag);
        eq('constructor options getter', caught(function () { new TextDecoder('utf-8', { get fatal() { throw tag; } }); }), tag);
        eq('constructor options proxy', caught(function () { new TextDecoder('utf-8', po); }), tag);
        eq('label toString', caught(function () { new TextDecoder({ toString: function () { throw tag; } }); }), tag);
        eq('source toString in encodeInto', caught(function () { new TextEncoder().encodeInto({ toString: function () { throw tag; } }, new Uint8Array(2)); }), tag);
        eq('the decoder is not left half-streaming', d.decode(u8(0xe2, 0x82, 0xac)), '\u20ac');
        d.decode(u8(0xe2), { stream: true });
        caught(function () { d.decode(u8(65), { get stream() { throw tag; } }); });
        eq('a failed call does not consume held bytes', d.decode(u8(0x82, 0xac)), '\u20ac');
        return done();
    "#);
}

#[test]
fn an_options_getter_that_calls_back_into_the_decoder_is_safe() {
    ok(r#"
        need('TextDecoder');
        var d = new TextDecoder();
        var inner;
        var out = d.decode(u8(0x41, 0x42), { get stream() { inner = d.decode(u8(0x43), { stream: true }); return false; } });
        eq('outer call returns text', typeof out, 'string');
        eq('inner call returns text', typeof inner, 'string');
        var again = d.decode(u8(0x44));
        eq('the decoder still decodes', again.charAt(again.length - 1), 'D');
        // A getter that mutates the input while it is being converted: the bytes are read after the options.
        var a = u8(0x41, 0x41);
        var s = d.decode(a, { get stream() { a[0] = 0x42; return false; } });
        eq('input is read after the options', s, 'BA');
        // A getter that detaches the input leaves an empty input.
        if (typeof ArrayBuffer.prototype.transfer === 'function') {
            var b = u8(0x41, 0x42);
            var t = d.decode(b, { get stream() { b.buffer.transfer(); return false; } });
            eq('detached by a getter', t, '');
        }
        return done();
    "#);
}

#[test]
fn detached_buffers_read_as_empty() {
    ok(r#"
        need('TextEncoder'); need('TextDecoder'); need('crypto');
        eq('this engine can detach a buffer', typeof ArrayBuffer.prototype.transfer, 'function');
        var d = new TextDecoder();
        var a = u8(0x41, 0x42), ab = a.buffer;
        ab.transfer();
        eq('view of a detached buffer', d.decode(a), '');
        eq('detached ArrayBuffer', d.decode(ab), '');
        var dst = new Uint8Array(4);
        dst.buffer.transfer();
        var r = new TextEncoder().encodeInto('abc', dst);
        eq('encodeInto a detached destination', r.read + '/' + r.written, '0/0');
        var g = new Uint8Array(8);
        g.buffer.transfer();
        eq('getRandomValues on a detached view returns it', crypto.getRandomValues(g), g);
        return done();
    "#);
}

#[test]
fn a_resizable_buffer_that_shrank_is_read_at_its_new_length() {
    ok(r#"
        need('TextDecoder'); need('crypto'); need('TextEncoder');
        eq('resizable buffers exist', typeof ArrayBuffer.prototype.resize, 'function');
        var rab = new ArrayBuffer(8, { maxByteLength: 16 });
        var v = new Uint8Array(rab);
        v.fill(0x61);
        rab.resize(4);
        eq('a length-tracking view decodes the new length', new TextDecoder().decode(v), 'aaaa');
        rab.resize(8);
        var fixed = new Uint8Array(rab, 0, 8);
        rab.resize(2);
        eq('an out-of-bounds view reads as empty', new TextDecoder().decode(fixed), '');
        eq('encodeInto an out-of-bounds view writes nothing', new TextEncoder().encodeInto('abc', fixed).written, 0);
        eq('getRandomValues on an out-of-bounds view returns it', crypto.getRandomValues(fixed), fixed);
        return done();
    "#);
}

#[test]
fn a_huge_decode_ends_the_call_with_memory_limit_not_a_catchable_error() {
    let big = |keep: usize| {
        format!(
            "var d = new TextDecoder(); var u = new Uint8Array({}).fill(0x61); var kept = []; \
             try {{ for (var k = 0; k < {keep}; k++) kept.push(d.decode(u)); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;",
            MIB
        )
    };
    assert_eq!(js_heap(&big(2), 8 * MIB), Ok("kept 2".to_string()), "control: two 1 MiB strings fit an 8 MiB heap");
    stopped(js_heap(&big(12), 8 * MIB), "memory-limit", "twelve retained 1 MiB decodes under 8 MiB");
    let wide = "var d = new TextDecoder(); var u = new Uint8Array(3 * 1048576); for (var k = 0; k < u.length; k += 3) { u[k] = 0xe2; u[k + 1] = 0x82; u[k + 2] = 0xac; } \
                var kept = []; try { for (var k = 0; k < 16; k++) kept.push(d.decode(u)); } catch (e) { return 'caught ' + e; } return 'kept ' + kept.length;";
    stopped(js_heap(wide, 24 * MIB), "memory-limit", "sixteen retained 2 MiB wide strings");
}

#[test]
fn a_huge_encode_ends_the_call_with_memory_limit_not_a_catchable_error() {
    let big = |keep: usize| {
        format!(
            "var e = new TextEncoder(); var s = 'x'.repeat({}); var kept = []; \
             try {{ for (var k = 0; k < {keep}; k++) kept.push(e.encode(s)); }} catch (x) {{ return 'caught ' + x; }} return 'kept ' + kept.length;",
            MIB
        )
    };
    assert_eq!(js_heap(&big(2), 8 * MIB), Ok("kept 2".to_string()), "control: two 1 MiB buffers fit an 8 MiB heap");
    stopped(js_heap(&big(12), 8 * MIB), "memory-limit", "twelve retained 1 MiB encodes under 8 MiB");
    // The result alone does not fit beside the input: 6 Mi wide chars are 12 MiB, their three-byte encoding 18 MiB.
    let control = "var s = '\u{20ac}'.repeat(6 * 1048576); return String(s.length);";
    assert_eq!(js_heap(control, 24 * MIB), Ok((6 * MIB).to_string()), "control: the input string fits");
    let huge = "var s = '\u{20ac}'.repeat(6 * 1048576); try { var r = new TextEncoder().encode(s); return 'kept ' + r.length; } catch (e) { return 'caught ' + e; }";
    stopped(js_heap(huge, 24 * MIB), "memory-limit", "an 18 MiB result beside a 12 MiB input");
}

#[test]
fn get_random_values_buffers_count_against_the_heap() {
    let fill = |keep: usize| {
        format!(
            "var kept = []; try {{ for (var k = 0; k < {keep}; k++) kept.push(crypto.getRandomValues(new Uint8Array(65536))); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;"
        )
    };
    assert_eq!(js_heap(&fill(4), 8 * MIB), Ok("kept 4".to_string()), "control: four 64 KiB views fit");
    // 200 views of 64 KiB are 12.5 MiB.
    stopped(js_heap(&fill(200), 8 * MIB), "memory-limit", "two hundred retained 64 KiB views under 8 MiB");
}

/// A script that builds its input once, then calls `call` `n` times under try/catch, so a stop that a `catch` could swallow
/// shows up as `caught`. The loop is long enough that a call charging the interrupt counter at the engine's rate (one unit per 16
/// bytes or characters) cannot finish inside the cap, while the same loop without the call can.
fn looped(setup: &str, call: &str, n: usize) -> String {
    format!("{setup} try {{ for (var k = 0; k < {n}; k++) {{ {call} }} }} catch (e) {{ return 'caught ' + e; }} return 'ran';")
}

const DECODE_SETUP: &str = "var u = new Uint8Array(4 * 1048576).fill(0x61);";
const ENCODE_SETUP: &str = "var s = '\u{20ac}'.repeat(524288); var dst = new Uint8Array(1572864);";
const CAP: u32 = 20;

/// Without the web call the loops finish inside the cap, so a stop in the cells below is the call's own.
#[test]
fn the_cpu_cell_loops_finish_within_the_cap_without_the_call() {
    for (setup, n) in [(DECODE_SETUP, 200), (ENCODE_SETUP, 500)] {
        assert_eq!(js_ticks(&looped(setup, "k = k;", n), CAP).as_deref(), Ok("ran"), "{setup}");
    }
}

#[test]
fn a_long_decode_or_encode_is_cut_by_the_cpu_budget_and_not_catchable() {
    let w = "var w = new Uint8Array(3 * 1048576); for (var j = 0; j < w.length; j += 3) { w[j] = 0xff; }";
    for (what, body) in [
        ("200 decodes of 4 MiB", looped(&format!("var d = new TextDecoder(); {DECODE_SETUP}"), "d.decode(u);", 200)),
        (
            "200 decodes of 4 MiB that replace every third byte",
            looped(&format!("var d = new TextDecoder(); {DECODE_SETUP} {w}"), "d.decode(w);", 200),
        ),
        (
            "500 encodes of 512 Ki characters",
            looped(&format!("var e = new TextEncoder(); {ENCODE_SETUP}"), "e.encode(s);", 500),
        ),
        (
            "500 encodeInto of 512 Ki characters",
            looped(&format!("var e = new TextEncoder(); {ENCODE_SETUP}"), "e.encodeInto(s, dst);", 500),
        ),
    ] {
        stopped(js_ticks(&body, CAP), "cpu-budget", what);
    }
}

#[test]
fn repeated_random_draws_are_cut_by_the_cpu_budget() {
    let body = "var a = new Uint8Array(65536); try { for (var k = 0; k < 20000; k++) crypto.getRandomValues(a); } catch (e) { return 'caught ' + e; } return 'ran';";
    stopped(js_ticks(body, 20), "cpu-budget", "20000 draws of 64 KiB");
}

#[test]
fn a_getter_that_trips_the_cpu_cap_leaves_no_effect_and_no_value() {
    let body = "var d = new TextDecoder(); var u = new Uint8Array([0x41]); \
                try { d.decode(u, { get stream() { __absorb(function () { while (true) {} }); return false; } }); } catch (e) { return 'caught ' + e; } return 'ran';";
    stopped(js_ticks(body, 20), "cpu-budget", "an options getter that spins");
    let enc = "var dst = new Uint8Array(4).fill(7); var src = { toString: function () { __absorb(function () { while (true) {} }); return 'ab'; } }; \
               try { new TextEncoder().encodeInto(src, dst); } catch (e) { return 'caught ' + e; } return 'ran ' + dst[0];";
    stopped(js_ticks(enc, 20), "cpu-budget", "an encodeInto source that spins");
}
