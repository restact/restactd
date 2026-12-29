//! structuredClone (restactd#2198): the HTML structured-clone algorithm for one realm, without transfer. Each cell runs a script
//! and reads back a list of mismatches, so one run names every case that is wrong. The cells assert what a script can observe.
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

/// The refusal every uncloneable value must raise, as a script sees it.
const CLONE_PRELUDE: &str = r#"
function refused(v) {
    try { structuredClone(v); } catch (e) { return (e instanceof DOMException && e.name === 'DataCloneError' && e.code === 25) ? 'DataCloneError' : 'wrong:' + (e && e.name); }
    return 'cloned';
}
"#;

fn okc(body: &str) {
    ok(&format!("{CLONE_PRELUDE}\n{body}"));
}

#[test]
fn structured_clone_is_a_function_with_global_property_attributes() {
    ok(r#"
        need('structuredClone');
        var d = Object.getOwnPropertyDescriptor(globalThis, 'structuredClone');
        eq('data property', d && typeof d.value, 'function');
        eq('writable', d.writable, true);
        eq('configurable', d.configurable, true);
        eq('enumerable', d.enumerable, false);
        eq('name', structuredClone.name, 'structuredClone');
        eq('length', structuredClone.length, 1);
        eq('no argument', thrown(function () { structuredClone(); }), 'TypeError');
        eq('not a constructor', thrown(function () { new structuredClone(1); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn primitives_clone_to_themselves_and_a_symbol_is_refused() {
    okc(r#"
        need('structuredClone');
        [0, 1.5, -7, NaN, Infinity, 'text', '', true, false, null, undefined, 12345678901234567890n].forEach(function (v) {
            eq('primitive ' + String(v), Object.is(structuredClone(v), v), true);
        });
        eq('negative zero', Object.is(structuredClone(-0), -0), true);
        eq('lone surrogate string', structuredClone('\ud800x'), '\ud800x');
        eq('symbol', refused(Symbol('s')), 'DataCloneError');
        eq('nested symbol value', refused({ a: [Symbol.iterator] }), 'DataCloneError');
        eq('symbol as map key', refused(new Map([[Symbol('k'), 1]])), 'DataCloneError');
        return done();
    "#);
}

#[test]
fn primitive_wrappers_clone_to_new_wrappers_of_the_same_value() {
    ok(r#"
        need('structuredClone');
        var cases = [new Boolean(true), new Number(-0), new String('a\u20acb'), Object(7n)];
        cases.forEach(function (v) {
            var c = structuredClone(v);
            var t = typeof v.valueOf();
            eq('distinct ' + t, c !== v, true);
            eq('same tag ' + t, Object.prototype.toString.call(c), Object.prototype.toString.call(v));
            eq('same value ' + t, Object.is(c.valueOf(), v.valueOf()), true);
        });
        var s = structuredClone(new String('abc'));
        eq('string wrapper length', s.length, 3);
        eq('string wrapper index', s[1], 'b');
        var n = new Number(3); n.extra = 1;
        eq('wrapper own properties are not cloned', structuredClone(n).extra, undefined);
        return done();
    "#);
}

#[test]
fn dates_keep_their_time_value() {
    ok(r#"
        need('structuredClone');
        var d = new Date(1700000000123);
        var c = structuredClone(d);
        eq('time', c.getTime(), 1700000000123);
        eq('distinct', c !== d, true);
        eq('is a Date', Object.prototype.toString.call(c), '[object Date]');
        eq('invalid date', isNaN(structuredClone(new Date(NaN)).getTime()), true);
        c.setTime(5);
        eq('independent', d.getTime(), 1700000000123);
        d.extra = 1;
        eq('own properties are not cloned', structuredClone(d).extra, undefined);
        return done();
    "#);
}

#[test]
fn regexps_keep_source_and_flags_and_reset_last_index() {
    ok(r#"
        need('structuredClone');
        var r = /a(b)+\/c/gimsuy; r.lastIndex = 3;
        var c = structuredClone(r);
        eq('source', c.source, r.source);
        eq('flags', c.flags, r.flags);
        eq('lastIndex reset', c.lastIndex, 0);
        eq('original lastIndex kept', r.lastIndex, 3);
        eq('distinct', c !== r, true);
        eq('tag', Object.prototype.toString.call(c), '[object RegExp]');
        eq('works', structuredClone(/b+/).test('abbc'), true);
        r.extra = 1;
        eq('own properties are not cloned', structuredClone(r).extra, undefined);
        return done();
    "#);
}

#[test]
fn map_and_set_keep_order_and_clone_keys_and_values_deeply() {
    ok(r#"
        need('structuredClone');
        var k1 = { id: 1 }, k2 = [2];
        var m = new Map([[k1, { v: 'a' }], ['s', k2], [3, k1]]);
        var c = structuredClone(m);
        eq('size', c.size, 3);
        var keys = Array.from(c.keys());
        eq('order kept', typeof keys[0] + '/' + keys[1] + '/' + keys[2], 'object/s/3');
        eq('object key cloned', keys[0] !== k1 && keys[0].id === 1, true);
        eq('value cloned', c.get(keys[0]).v, 'a');
        eq('shared reference kept across keys and values', c.get(3) === keys[0], true);
        eq('array value cloned', c.get('s') !== k2 && c.get('s')[0] === 2, true);
        var s = new Set([1, 'x', k1, k1]);
        var cs = structuredClone(s);
        eq('set size', cs.size, 3);
        eq('set order', Array.from(cs).map(function (v) { return typeof v; }).join(','), 'number,string,object');
        eq('set object cloned', Array.from(cs)[2] !== k1 && Array.from(cs)[2].id === 1, true);
        eq('map tag', Object.prototype.toString.call(c), '[object Map]');
        eq('set tag', Object.prototype.toString.call(cs), '[object Set]');
        var m2 = new Map(); m2.set(m2, m2);
        var c2 = structuredClone(m2);
        eq('a map that holds itself', c2.get(c2) === c2, true);
        var m3 = new Map([[1, 2]]); m3.extra = 1;
        eq('own properties are not cloned', structuredClone(m3).extra, undefined);
        return done();
    "#);
}

#[test]
fn array_buffers_are_copied_and_resizable_ones_keep_their_limit() {
    ok(r#"
        need('structuredClone');
        var b = new ArrayBuffer(8); new Uint8Array(b).set([1, 2, 3, 4, 5, 6, 7, 8]);
        var c = structuredClone(b);
        eq('distinct', c !== b, true);
        eq('length', c.byteLength, 8);
        eq('bytes', hex(new Uint8Array(c)), '01 02 03 04 05 06 07 08');
        new Uint8Array(c)[0] = 99;
        eq('independent', new Uint8Array(b)[0], 1);
        eq('empty', structuredClone(new ArrayBuffer(0)).byteLength, 0);
        eq('tag', Object.prototype.toString.call(c), '[object ArrayBuffer]');
        var r = new ArrayBuffer(4, { maxByteLength: 16 });
        new Uint8Array(r).set([9, 8, 7, 6]);
        var rc = structuredClone(r);
        eq('resizable', rc.resizable, true);
        eq('max', rc.maxByteLength, 16);
        eq('current length', rc.byteLength, 4);
        eq('resizable bytes', hex(new Uint8Array(rc)), '09 08 07 06');
        rc.resize(12);
        eq('the clone can grow to the limit', rc.byteLength, 12);
        eq('the original did not', r.byteLength, 4);
        eq('fixed stays fixed', structuredClone(new ArrayBuffer(2)).resizable, false);
        return done();
    "#);
}

#[test]
fn every_typed_array_and_data_view_is_cloned_over_one_shared_buffer() {
    ok(r#"
        need('structuredClone');
        var kinds = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array',
                     'Float16Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array'];
        kinds.forEach(function (k) {
            var T = globalThis[k];
            var big = k.indexOf('Big') === 0;
            var a = new T(4);
            for (var j = 0; j < 4; j++) a[j] = big ? BigInt(j + 1) : j + 1;
            var c = structuredClone(a);
            eq(k + ' type', Object.getPrototypeOf(c) === T.prototype, true);
            eq(k + ' distinct', c !== a && c.buffer !== a.buffer, true);
            eq(k + ' contents', Array.prototype.join.call(c, ','), Array.prototype.join.call(a, ','));
            c[0] = big ? 9n : 9;
            eq(k + ' independent', String(a[0]), '1');
        });
        var buf = new ArrayBuffer(16);
        var whole = new Uint8Array(buf), mid = new Uint16Array(buf, 4, 3), dv = new DataView(buf, 2, 10);
        whole[5] = 0x7f; dv.setUint8(0, 0x42);
        var c = structuredClone({ whole: whole, mid: mid, dv: dv, buf: buf });
        eq('views share one cloned buffer', c.whole.buffer === c.mid.buffer && c.mid.buffer === c.dv.buffer && c.dv.buffer === c.buf, true);
        eq('and it is a copy', c.buf !== buf, true);
        eq('offset kept', c.mid.byteOffset, 4);
        eq('length kept', c.mid.length, 3);
        eq('dataview offset', c.dv.byteOffset, 2);
        eq('dataview length', c.dv.byteLength, 10);
        eq('dataview reads', c.dv.getUint8(0), 0x42);
        eq('whole content', c.whole[5], 0x7f);
        eq('data view tag', Object.prototype.toString.call(c.dv), '[object DataView]');
        c.whole[0] = 1;
        eq('writes through one view show in the others', new Uint8Array(c.buf)[0], 1);
        var solo = structuredClone(new Uint8Array(buf, 4, 4));
        eq('a view alone clones the whole buffer', solo.buffer.byteLength, 16);
        eq('and keeps its offset', solo.byteOffset, 4);
        return done();
    "#);
}

#[test]
fn resizable_buffers_and_length_tracking_views_are_cloned_faithfully() {
    ok(r#"
        need('structuredClone');
        var r = new ArrayBuffer(4, { maxByteLength: 16 });
        var tracking = new Uint8Array(r), fixed = new Uint8Array(r, 0, 2);
        var c = structuredClone({ tracking: tracking, fixed: fixed });
        eq('shared clone buffer', c.tracking.buffer === c.fixed.buffer, true);
        eq('tracking length', c.tracking.length, 4);
        c.tracking.buffer.resize(10);
        eq('a length-tracking view follows the resize', c.tracking.length, 10);
        eq('a fixed view does not', c.fixed.length, 2);
        eq('the original is untouched', tracking.length, 4);
        return done();
    "#);
}

#[test]
fn error_types_keep_name_message_and_cause() {
    okc(r#"
        need('structuredClone');
        ['Error', 'EvalError', 'RangeError', 'ReferenceError', 'SyntaxError', 'TypeError', 'URIError'].forEach(function (n) {
            var e = new globalThis[n]('m-' + n);
            var c = structuredClone(e);
            eq(n + ' distinct', c !== e, true);
            eq(n + ' prototype', Object.getPrototypeOf(c) === globalThis[n].prototype, true);
            eq(n + ' name', c.name, n);
            eq(n + ' message', c.message, 'm-' + n);
            eq(n + ' no cause', Object.prototype.hasOwnProperty.call(c, 'cause'), false);
        });
        var withCause = structuredClone(new Error('outer', { cause: { code: 7 } }));
        eq('cause is cloned', withCause.cause && withCause.cause.code, 7);
        var odd = new Error('odd'); odd.name = 'Custom';
        var oc = structuredClone(odd);
        eq('an unknown name becomes Error', oc.name, 'Error');
        eq('and keeps the message', oc.message, 'odd');
        var swapped = new Error('s'); swapped.name = 'RangeError';
        eq('a known name picks the type', Object.getPrototypeOf(structuredClone(swapped)) === RangeError.prototype, true);
        var withProps = new TypeError('p'); withProps.extra = 1;
        eq('own properties besides message and cause are not cloned', structuredClone(withProps).extra, undefined);
        eq('the stack is not copied', Object.prototype.hasOwnProperty.call(structuredClone(new Error('z')), 'stack'), false);
        eq('a cause that cannot be cloned refuses', refused(new Error('f', { cause: function () {} })), 'DataCloneError');
        eq('tag', Object.prototype.toString.call(structuredClone(new Error('t'))), '[object Error]');
        return done();
    "#);
}

#[test]
fn a_cloned_errors_prototype_is_the_engines_not_one_a_script_chose() {
    okc(r#"
        need('structuredClone');
        function Fake() {}
        var ran = 0;
        var hooked = function (e) { ran++; Object.setPrototypeOf(e, Fake.prototype); return ''; };
        var range = new RangeError('m'), uriErr = new URIError('u');
        Error.prepareStackTrace = hooked;
        var c = Reflect.apply(structuredClone, null, [range]);
        var u = Reflect.apply(structuredClone, null, [uriErr]);
        Error.prepareStackTrace = undefined;
        eq('the hook is live: a thrown error reaches it', (function () { Error.prepareStackTrace = hooked; var n = ran; try { null.x; } catch (e) {} Error.prepareStackTrace = undefined; return ran > n; })(), true);
        eq('a hook that sets the prototype does not choose it', c instanceof RangeError && !(c instanceof Fake), true);
        eq('nor for a URIError', u instanceof URIError && !(u instanceof Fake), true);
        var uri = new URIError('u'), ev = new EvalError('e'), uriProto = URIError.prototype, evalProto = EvalError.prototype;
        globalThis.URIError = { prototype: {} };
        globalThis.EvalError = { prototype: {} };
        eq('URIError does not follow the global', Object.getPrototypeOf(structuredClone(uri)) === uriProto, true);
        eq('EvalError does not follow the global', Object.getPrototypeOf(structuredClone(ev)) === evalProto, true);
        return done();
    "#);
}

#[test]
fn arrays_keep_length_holes_and_extra_properties() {
    ok(r#"
        need('structuredClone');
        var a = [1, , 3]; a.extra = 'x'; a[10] = 11;
        var c = structuredClone(a);
        eq('is an array', Array.isArray(c), true);
        eq('length', c.length, 11);
        eq('element', c[0] + '/' + c[2] + '/' + c[10], '1/3/11');
        eq('hole kept', 1 in c, false);
        eq('hole kept past the middle', 5 in c, false);
        eq('extra string-keyed property', c.extra, 'x');
        var trailing = [1, 2]; trailing.length = 6;
        var tc = structuredClone(trailing);
        eq('trailing holes keep the length', tc.length, 6);
        eq('and are holes', 4 in tc, false);
        var sym = [1]; sym[Symbol('s')] = 2;
        eq('symbol keys are skipped', Object.getOwnPropertySymbols(structuredClone(sym)).length, 0);
        eq('nested', JSON.stringify(structuredClone([[1, [2]], { a: [3] }])), '[[1,[2]],{"a":[3]}]');
        eq('empty', structuredClone([]).length, 0);
        return done();
    "#);
}

#[test]
fn plain_objects_and_class_instances_clone_to_plain_objects_with_own_enumerable_string_keys() {
    ok(r#"
        need('structuredClone');
        class Point { constructor() { this.x = 1; this.y = 2; } norm() { return 3; } get z() { return 9; } }
        var c = structuredClone(new Point());
        eq('plain prototype', Object.getPrototypeOf(c) === Object.prototype, true);
        eq('own data', c.x + '/' + c.y, '1/2');
        eq('methods are not cloned', typeof c.norm, 'undefined');
        eq('prototype accessors are not cloned', c.z, undefined);
        var o = { a: 1 };
        Object.defineProperty(o, 'hidden', { value: 2, enumerable: false });
        o[Symbol('s')] = 3;
        o[7] = 'seven';
        var oc = structuredClone(o);
        eq('non-enumerable skipped', 'hidden' in oc, false);
        eq('symbol keys skipped', Object.getOwnPropertySymbols(oc).length, 0);
        eq('index key kept', oc[7], 'seven');
        var g = structuredClone({ get v() { return 5; } });
        var d = Object.getOwnPropertyDescriptor(g, 'v');
        eq('an accessor becomes a data property', d && d.value, 5);
        eq('writable enumerable configurable', d.writable && d.enumerable && d.configurable, true);
        var inherits = Object.create({ inherited: 1 }); inherits.own = 2;
        eq('inherited properties are skipped', JSON.stringify(structuredClone(inherits)), '{"own":2}');
        var nul = Object.create(null); nul.a = 1;
        eq('null prototype becomes a plain object', Object.getPrototypeOf(structuredClone(nul)) === Object.prototype, true);
        eq('key order kept', Object.keys(structuredClone({ b: 1, a: 2, 1: 3, 0: 4 })).join(','), '0,1,b,a');
        eq('frozen object clones unfrozen', Object.isFrozen(structuredClone(Object.freeze({ a: 1 }))), false);
        return done();
    "#);
}

#[test]
fn cycles_and_shared_references_are_preserved() {
    ok(r#"
        need('structuredClone');
        var a = { name: 'a' }; a.self = a;
        var c = structuredClone(a);
        eq('self cycle', c.self === c, true);
        eq('distinct', c !== a, true);
        var shared = { v: 1 };
        var g = structuredClone({ x: shared, y: shared, z: [shared] });
        eq('shared reference kept', g.x === g.y && g.y === g.z[0], true);
        eq('and cloned once', g.x !== shared, true);
        var p = {}, q = { p: p }; p.q = q;
        var pc = structuredClone(p);
        eq('mutual cycle', pc.q.p === pc, true);
        var arr = [1]; arr.push(arr);
        var ac = structuredClone(arr);
        eq('array cycle', ac[1] === ac, true);
        var buf = new ArrayBuffer(4);
        var two = structuredClone([buf, buf]);
        eq('a shared buffer is cloned once', two[0] === two[1], true);
        var d = new Date(1);
        var dd = structuredClone([d, d]);
        eq('a shared date is cloned once', dd[0] === dd[1], true);
        var e = new Error('e');
        var ee = structuredClone([e, e]);
        eq('a shared error is cloned once', ee[0] === ee[1], true);
        return done();
    "#);
}

// The source and its copy of a 100000-level graph take about 26 MiB of engine heap, above the 24 MiB cap, so the cell goes 40000
// levels deep: far past what native recursion survives on a wasm stack, and inside the cap with the walk's own tables.
#[test]
fn a_very_deep_graph_does_not_overflow_the_stack() {
    ok(r#"
        need('structuredClone');
        var o = {}, depth = 40000;
        for (var k = 0; k < depth; k++) o = { n: o };
        var c = structuredClone(o), n = 0;
        while (c.n) { c = c.n; n++; }
        eq('depth', n, depth);
        var arr = []; for (var j = 0; j < 20000; j++) arr = [arr];
        var ac = structuredClone(arr), m = 0;
        while (ac.length) { ac = ac[0]; m++; }
        eq('array depth', m, 20000);
        return done();
    "#);
}

#[test]
fn bigint_and_boxed_bigint_clone_exactly() {
    ok(r#"
        need('structuredClone');
        var big = (1n << 200n) - 12345n;
        eq('bigint', structuredClone(big) === big, true);
        eq('in a map', structuredClone(new Map([[big, big]])).get(big), big);
        eq('boxed', structuredClone(Object(big)).valueOf(), big);
        eq('negative', structuredClone(-(1n << 70n)), -(1n << 70n));
        return done();
    "#);
}

#[test]
fn values_that_cannot_be_cloned_raise_data_clone_error() {
    okc(r#"
        need('structuredClone');
        var cases = {
            'function': function () {},
            'arrow function': (function () { return () => 1; })(),
            'class': class A {},
            'bound function': function () {}.bind(null),
            'native function': Math.max,
            'nested function': { a: { b: [function () {}] } },
            'function in a map value': new Map([[1, function () {}]]),
            'function in a set': new Set([function () {}]),
            'WeakMap': new WeakMap(),
            'WeakSet': new WeakSet(),
            'WeakRef': new WeakRef({}),
            'FinalizationRegistry': new FinalizationRegistry(function () {}),
            'Promise': Promise.resolve(1),
            'Proxy of an object': new Proxy({}, {}),
            'Proxy of an array': new Proxy([], {}),
            'Proxy of a function': new Proxy(function () {}, {}),
            'revoked Proxy': (function () { var r = Proxy.revocable({}, {}); r.revoke(); return r.proxy; })(),
            'generator object': (function* () {})(),
            'array iterator': [][Symbol.iterator](),
            'map iterator': new Map().entries(),
            'Symbol wrapper': Object(Symbol('s')),
            'TextEncoder instance': typeof TextEncoder === 'function' ? new TextEncoder() : null,
            'TextDecoder instance': typeof TextDecoder === 'function' ? new TextDecoder() : null,
            'URL instance': typeof URL === 'function' ? new URL('http://a/') : null,
            'URLSearchParams instance': typeof URLSearchParams === 'function' ? new URLSearchParams('a=1') : null,
            'URLSearchParams iterator': typeof URLSearchParams === 'function' ? new URLSearchParams('a=1').entries() : null
        };
        Object.keys(cases).forEach(function (k) {
            if (cases[k] === null) { eq(k + ' fixture', 'missing', 'present'); return; }
            eq(k, refused(cases[k]), 'DataCloneError');
        });
        return done();
    "#);
}

#[test]
fn shared_array_buffers_are_refused() {
    okc(r#"
        need('structuredClone');
        eq('SharedArrayBuffer', refused(new SharedArrayBuffer(8)), 'DataCloneError');
        eq('a view over a SharedArrayBuffer', refused(new Uint8Array(new SharedArrayBuffer(8))), 'DataCloneError');
        eq('a DataView over one', refused(new DataView(new SharedArrayBuffer(8))), 'DataCloneError');
        eq('nested', refused({ a: [new SharedArrayBuffer(1)] }), 'DataCloneError');
        return done();
    "#);
}

#[test]
fn the_error_is_a_dom_exception_whose_message_echoes_no_input() {
    okc(r#"
        need('structuredClone');
        var e;
        try { structuredClone({ secret: function leakyName() {} }); } catch (x) { e = x; }
        eq('class', e instanceof DOMException, true);
        eq('name', e.name, 'DataCloneError');
        eq('code', e.code, 25);
        eq('message does not echo the key or the function name', /secret|leakyName/.test(String(e.message)), false);
        var saved = globalThis.DOMException;
        globalThis.DOMException = function Fake() { throw new Error('hijacked'); };
        var f;
        try { structuredClone(function () {}); } catch (x) { f = x; }
        globalThis.DOMException = saved;
        eq('replacing the global does not change the error', f instanceof saved && f.name === 'DataCloneError', true);
        return done();
    "#);
}

#[test]
fn transfer_is_accepted_only_when_empty() {
    ok(r#"
        need('structuredClone');
        var buf = new ArrayBuffer(8);
        eq('empty array', structuredClone(1, { transfer: [] }), 1);
        eq('undefined options', structuredClone(1, undefined), 1);
        eq('empty options', structuredClone(1, {}), 1);
        eq('undefined transfer', structuredClone(1, { transfer: undefined }), 1);
        eq('empty set is an empty iterable', structuredClone(2, { transfer: new Set() }), 2);
        eq('empty generator', structuredClone(3, { transfer: (function* () {})() }), 3);
        eq('null options', structuredClone(4, null), 4);
        var r;
        try { structuredClone(buf, { transfer: [buf] }); } catch (e) { r = e; }
        eq('a buffer to transfer is refused', r instanceof DOMException && r.name === 'DataCloneError', true);
        eq('and is not detached', buf.byteLength, 8);
        eq('a non-buffer element is refused', thrown(function () { structuredClone(1, { transfer: [{}] }); }), 'DataCloneError');
        eq('a primitive element is not an object', thrown(function () { structuredClone(1, { transfer: [1] }); }), 'TypeError');
        eq('a non-iterable transfer', thrown(function () { structuredClone(1, { transfer: 5 }); }), 'TypeError');
        eq('a non-iterable object', thrown(function () { structuredClone(1, { transfer: {} }); }), 'TypeError');
        eq('a primitive options argument', thrown(function () { structuredClone(1, 5); }), 'TypeError');
        eq('a throwing transfer getter propagates', (function () { try { structuredClone(1, { get transfer() { throw new RangeError('t'); } }); } catch (e) { return e.name; } })(), 'RangeError');
        return done();
    "#);
}

#[test]
fn getters_run_in_key_order_and_a_throwing_getter_propagates_unchanged() {
    ok(r#"
        need('structuredClone');
        var log = [];
        var o = { get a() { log.push('a'); return 1; }, b: 2, get c() { log.push('c'); return 3; } };
        var c = structuredClone(o);
        eq('order', log.join(','), 'a,c');
        eq('values', c.a + '/' + c.b + '/' + c.c, '1/2/3');
        var boom = new RangeError('boom');
        var thrower = { x: 1, get bad() { throw boom; }, get never() { log.push('never'); return 0; } };
        var caught;
        try { structuredClone(thrower); } catch (e) { caught = e; }
        eq('same error object', caught === boom, true);
        eq('later getters did not run', log.indexOf('never'), -1);
        var c2;
        try { structuredClone({ list: [{ get bad() { throw boom; } }] }); } catch (e) { c2 = e; }
        eq('a nested throw propagates', c2 === boom, true);
        var arr = [1]; Object.defineProperty(arr, 1, { enumerable: true, get: function () { throw boom; } });
        var c3;
        try { structuredClone(arr); } catch (e) { c3 = e; }
        eq('an array element getter propagates', c3 === boom, true);
        return done();
    "#);
}

#[test]
fn a_getter_that_changes_the_object_being_cloned_gets_the_specified_result() {
    ok(r#"
        need('structuredClone');
        var o = { get a() { delete this.b; return 1; }, b: 2, c: 3 };
        eq('a key deleted by an earlier getter is skipped', Object.keys(structuredClone(o)).join(','), 'a,c');
        var p = { get a() { this.added = 9; return 1; }, b: 2 };
        eq('a key added by a getter is not cloned', Object.keys(structuredClone(p)).join(','), 'a,b');
        var q = { get a() { this.b = 'changed'; return 1; }, b: 'orig' };
        eq('a value changed by a getter is seen', structuredClone(q).b, 'changed');
        var r = { get a() { return structuredClone({ x: [1, 2] }); }, b: 1 };
        eq('a recursive clone from a getter', JSON.stringify(structuredClone(r)), '{"a":{"x":[1,2]},"b":1}');
        var s = {}; s.self = s;
        var tc = structuredClone({ get a() { return structuredClone(s); } });
        eq('an inner clone has its own memo', tc.a.self === tc.a, true);
        var arr = [1, 2, 3];
        var u = { get a() { arr.length = 1; return 0; }, arr: arr };
        eq('an array shortened by a getter clones at its new length', structuredClone(u).arr.length, 1);
        return done();
    "#);
}

#[test]
fn a_buffer_detached_by_a_getter_is_refused_not_read() {
    ok(r#"
        need('structuredClone');
        if (typeof ArrayBuffer.prototype.transfer !== 'function') return 'ok';
        var ab = new ArrayBuffer(8);
        var first = { b: ab, get c() { ab.transfer(); return 1; } };
        eq('a buffer cloned before the getter keeps its bytes', structuredClone(first).b.byteLength, 8);
        var ab2 = new ArrayBuffer(8);
        var second = { get a() { ab2.transfer(); return 1; }, b: ab2 };
        eq('a detached buffer is refused', thrown(function () { structuredClone(second); }), 'DataCloneError');
        var ab3 = new ArrayBuffer(8), view = new Uint8Array(ab3);
        ab3.transfer();
        eq('a detached buffer directly', thrown(function () { structuredClone(ab3); }), 'DataCloneError');
        eq('a view over a detached buffer', thrown(function () { structuredClone(view); }), 'DataCloneError');
        return done();
    "#);
}

#[test]
fn a_proxy_is_refused_before_any_trap_runs() {
    ok(r#"
        need('structuredClone');
        var traps = 0;
        var h = new Proxy({}, { get: function (t, k) { return function () { traps++; return Reflect[k].apply(Reflect, arguments); }; } });
        [new Proxy({}, h), new Proxy([], h), { inner: new Proxy({ a: 1 }, h) }, [new Proxy(new Map(), h)], new Proxy(function () {}, h),
         new Map([[1, new Proxy({}, h)]]), new Set([new Proxy({}, h)]), new Proxy([1, 2], h)].forEach(function (v, i) {
            eq('proxy ' + i, thrown(function () { structuredClone(v); }), 'DataCloneError');
        });
        eq('no trap ran', traps, 0);
        return done();
    "#);
}

#[test]
fn clones_define_their_properties_and_never_assign_them() {
    ok(r#"
        need('structuredClone');
        var hits = '', keys = ['0', '1', '__proto__', 'a', 'href', 'x', 'm'];
        keys.forEach(function (k) {
            Object.defineProperty(Object.prototype, k, { set: function () { hits += k + ','; }, get: function () { return undefined; }, configurable: true });
        });
        Object.defineProperty(Array.prototype, '0', { set: function () { hits += 'array0,'; }, get: function () { return undefined; }, configurable: true });
        var c = structuredClone({ a: 1, x: [1, 2], m: new Map([['a', { a: 2 }]]) });
        var o = structuredClone(JSON.parse('{"__proto__":{"x":1},"a":2}'));
        var m = structuredClone(new Map([[0, 1]]));
        var arr = structuredClone([5, 6]);
        // The hooks come off before any assertion: a failing eq pushes onto an array, which would run the index setters.
        keys.forEach(function (k) { delete Object.prototype[k]; });
        delete Array.prototype[0];
        eq('no setter ran', hits, '');
        eq('value landed', Object.getOwnPropertyDescriptor(c, 'a').value, 1);
        eq('nested array element landed', Object.getOwnPropertyDescriptor(c.x, '0').value, 1);
        eq('array element landed', Object.getOwnPropertyDescriptor(arr, '0').value, 5);
        var d = Object.getOwnPropertyDescriptor(o, '__proto__');
        eq('own __proto__ data property', d && typeof d.value === 'object' && d.value.x === 1, true);
        eq('prototype is still Object.prototype', Object.getPrototypeOf(o) === Object.prototype, true);
        eq('map entry', m.get(0), 1);
        return done();
    "#);
}

#[test]
fn replacing_what_a_clone_could_call_changes_nothing_for_plain_data() {
    ok(r#"
        need('structuredClone');
        var TA = Object.getPrototypeOf(Uint8Array.prototype);
        var boom = function (k) { return { get: function () { throw new Error('hijacked ' + k); }, configurable: true }; };
        ['buffer', 'byteLength', 'byteOffset', 'length'].forEach(function (k) { Object.defineProperty(TA, k, boom(k)); });
        Object.defineProperty(TA, Symbol.toStringTag, boom('tag'));
        Array.prototype[Symbol.iterator] = function () { throw new Error('hijacked iterator'); };
        Object.keys = function () { throw new Error('hijacked keys'); };
        Object.getPrototypeOf = function () { throw new Error('hijacked getPrototypeOf'); };
        Object.defineProperty = function () { throw new Error('hijacked defineProperty'); };
        JSON.stringify = function () { throw new Error('hijacked'); };
        Function.prototype.call = function () { throw new Error('hijacked call'); };
        Function.prototype.apply = function () { throw new Error('hijacked apply'); };
        var src = new Uint8Array(3); src[0] = 1; src[1] = 2; src[2] = 3;
        var c = structuredClone({ a: [1, 2, { b: 'x' }], u: src, n: 5 });
        eq('plain data', c.a[2].b + c.n + c.a.length, 'x53');
        eq('typed array bytes', c.u[0] + c.u[1] + c.u[2], 6);
        return done();
    "#);
}

#[test]
fn a_clone_that_outgrows_the_heap_ends_the_call_with_memory_limit_not_a_catchable_error() {
    let graph = |keep: usize| {
        format!(
            "var a = []; for (var i = 0; i < 40000; i++) a.push({{ i: i }}); var kept = []; \
             try {{ for (var k = 0; k < {keep}; k++) kept.push(structuredClone(a)); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;"
        )
    };
    assert_eq!(js_heap(&graph(0), 8 * MIB), Ok("kept 0".to_string()), "control: the source graph fits an 8 MiB heap");
    stopped(js_heap(&graph(12), 8 * MIB), "memory-limit", "twelve retained clones of a 40000-object array under 8 MiB");
    let buffers = |keep: usize| {
        format!(
            "var b = new ArrayBuffer(1048576); var kept = []; \
             try {{ for (var k = 0; k < {keep}; k++) kept.push(structuredClone(b)); }} catch (e) {{ return 'caught ' + e; }} return 'kept ' + kept.length;"
        )
    };
    assert_eq!(js_heap(&buffers(2), 8 * MIB), Ok("kept 2".to_string()), "control: two 1 MiB copies fit");
    stopped(js_heap(&buffers(12), 8 * MIB), "memory-limit", "twelve retained 1 MiB buffer copies under 8 MiB");
}

/// The interrupt cap of the loop cells: small enough that a call charging the engine's counter cannot finish the loop.
const CAP: u32 = 20;

/// Builds the input once, then calls under try/catch, so a stop a catch could swallow shows up as 'caught'.
fn looped(setup: &str, call: &str, n: usize) -> String {
    format!("{setup} try {{ for (var k = 0; k < {n}; k++) {{ {call} }} }} catch (e) {{ return 'caught ' + e; }} return 'ran';")
}

const ARRAY_SETUP: &str = "var a = []; for (var q = 0; q < 2000; q++) a.push(q);";
const BUFFER_SETUP: &str = "var b = new ArrayBuffer(4194304);";
const MAP_SETUP: &str = "var m = new Map(); for (var q = 0; q < 2000; q++) m.set(q, q);";

/// Without the clone the loops finish inside the cap, so a stop in the cells below is the clone's own.
#[test]
fn the_cpu_cell_loops_finish_within_the_cap_without_the_call() {
    for (setup, n) in [(ARRAY_SETUP, 400), (BUFFER_SETUP, 500), (MAP_SETUP, 400)] {
        assert_eq!(js_ticks(&looped(setup, "k = k;", n), CAP).as_deref(), Ok("ran"), "{setup}");
    }
}

#[test]
fn a_long_clone_is_cut_by_the_cpu_budget_and_not_catchable() {
    for (what, body) in [
        ("400 clones of a 2000-element array", looped(ARRAY_SETUP, "structuredClone(a);", 400)),
        ("500 clones of a 4 MiB buffer", looped(BUFFER_SETUP, "structuredClone(b);", 500)),
        ("400 clones of a 2000-entry map", looped(MAP_SETUP, "structuredClone(m);", 400)),
    ] {
        stopped(js_ticks(&body, CAP), "cpu-budget", what);
    }
}

#[test]
fn a_getter_that_trips_the_cpu_cap_leaves_no_effect_and_no_value() {
    let body = "var seen = 0; try { structuredClone({ get a() { __absorb(function () { while (true) {} }); return 1; }, get b() { seen = 1; return 2; } }); } \
                catch (e) { return 'caught ' + e; } return 'ran ' + seen;";
    stopped(js_ticks(body, CAP), "cpu-budget", "a getter that spins");
    let tr = "try { structuredClone(1, { get transfer() { __absorb(function () { while (true) {} }); return []; } }); } catch (e) { return 'caught ' + e; } return 'ran';";
    stopped(js_ticks(tr, CAP), "cpu-budget", "a transfer getter that spins");
}

/// Child half of the cells that must see the runtime torn down: a script that left an engine object no one can reach fails an
/// assertion in `JS_FreeRuntime`, which a harness in this process could not survive. The answer is printed on a marked line.
#[test]
#[ignore]
fn clone_teardown_child() {
    let Ok(body) = std::env::var("CLONE_CHILD_BODY") else { return };
    let out = match super::run(super::web_text_tests::script(&body).as_bytes(), b"") {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => format!("error:{}:{}", e.code, e.message),
    };
    println!("CLONE_CHILD_RESULT={out}");
}

/// The script's answer when it and the runtime torn down after it ended cleanly, or how the child died.
fn torn_down(body: &str) -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", "ulimit -c 0; exec \"$0\" --exact web_clone_tests::clone_teardown_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("CLONE_CHILD_BODY", body)
        .stderr(std::process::Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    match text.lines().find_map(|l| l.strip_prefix("CLONE_CHILD_RESULT=")) {
        Some(a) if out.status.success() => a.to_string(),
        _ => format!("child died without a clean exit ({:?})", out.status),
    }
}

#[test]
fn a_replaced_for_each_that_throws_after_calling_the_collector_leaves_nothing_behind() {
    for (what, ctor, name) in [("map", "new Map([[1, 2]])", "Map"), ("set", "new Set([1])", "Set")] {
        let body = format!(
            "{name}.prototype.forEach = function (cb) {{ cb(cb, cb); throw 'boom'; }}; \
             var got; try {{ structuredClone({ctor}); }} catch (e) {{ got = e; }} return 'threw ' + got;"
        );
        assert_eq!(
            torn_down(&body),
            "threw boom",
            "{what}: the script's own throw reaches the script and the runtime tears down"
        );
    }
}

#[test]
fn a_replaced_for_each_that_keeps_the_collector_cannot_fill_it_after_the_clone() {
    for (what, ctor, name) in [("map", "new Map()", "Map"), ("set", "new Set()", "Set")] {
        let body = format!(
            "var kept; {name}.prototype.forEach = function (cb) {{ kept = cb; }}; \
             var c = structuredClone({ctor}); kept(kept, kept); kept({{}}, 1); return 'size ' + c.size;"
        );
        assert_eq!(
            torn_down(&body),
            "size 0",
            "{what}: a collector called after the clone is inert and the runtime tears down"
        );
    }
}

#[test]
fn a_collector_that_sees_itself_among_the_entries_is_cloned_or_refused_cleanly() {
    let body = "Map.prototype.forEach = function (cb) { cb(cb, cb); }; \
                try { structuredClone(new Map([[1, 2]])); return 'cloned'; } catch (e) { return 'refused ' + e.name; }";
    assert_eq!(torn_down(body), "refused DataCloneError", "a function entry is not cloneable");
}

#[test]
fn a_cloned_error_takes_its_prototype_from_the_engine_not_the_global() {
    okc(r#"
        need('structuredClone');
        var names = ['TypeError', 'RangeError', 'ReferenceError', 'SyntaxError'];
        var real = names.map(function (n) { return globalThis[n]; });
        var RealError = Error;
        var sources = real.map(function (C) { return new C('m'); });
        names.forEach(function (n) { globalThis[n] = function Fake() {}; globalThis[n].prototype = {}; });
        globalThis.Error = function FakeError() {}; globalThis.Error.prototype = {};
        sources.forEach(function (e, i) {
            var c = structuredClone(e);
            eq(names[i] + ' is an instance of the original', c instanceof real[i], true);
            eq(names[i] + ' is an Error', c instanceof RealError, true);
            eq(names[i] + ' name', c.name, names[i]);
        });
        var plain = structuredClone(new RealError('p'));
        eq('Error is an instance of the original', plain instanceof RealError, true);
        return done();
    "#);
}

#[test]
fn a_data_view_whose_prototype_getters_were_replaced_clones_or_refuses_cleanly() {
    okc(r#"
        need('structuredClone');
        var make = function () { return new DataView(new ArrayBuffer(8), 2, 4); };
        var other = new ArrayBuffer(3);
        [['buffer', function () { return other; }], ['buffer', function () { return 1; }], ['byteLength', function () { return 1e300; }],
         ['byteLength', function () { return NaN; }], ['byteOffset', function () { return -1; }], ['byteOffset', function () { return 1e9; }]
        ].forEach(function (c) {
            var dv = make();
            var saved = Object.getOwnPropertyDescriptor(DataView.prototype, c[0]);
            Object.defineProperty(DataView.prototype, c[0], { get: c[1], configurable: true });
            var r;
            try { var k = structuredClone(dv); r = k instanceof DataView ? 'view' : 'wrong'; } catch (e) { r = e.name; }
            var d;
            try { d = typeof new TextDecoder().decode(dv); } catch (e) { d = e.name; }
            Object.defineProperty(DataView.prototype, c[0], saved);
            eq(c[0] + ' replaced: clone', ['view', 'DataCloneError', 'RangeError', 'TypeError'].indexOf(r) >= 0, true);
            eq(c[0] + ' replaced: decode', ['string', 'TypeError', 'RangeError'].indexOf(d) >= 0, true);
        });
        return done();
    "#);
}
