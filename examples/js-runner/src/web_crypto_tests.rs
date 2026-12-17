//! `crypto.getRandomValues` and `crypto.randomUUID` (restactd#2198). There is no `crypto.subtle`. The entropy is the
//! host's secure random; a cell can only check what a script can see: the returned object, the bytes' spread, the
//! errors and the UUID shape.
use super::web_text_tests::js;

fn ok(body: &str) {
    assert_eq!(js(body), "ok");
}

#[test]
fn crypto_is_a_global_object_with_two_functions_and_no_subtle() {
    ok(r#"
        need('crypto');
        eq('typeof', typeof crypto, 'object');
        eq('getRandomValues', typeof crypto.getRandomValues, 'function');
        eq('randomUUID', typeof crypto.randomUUID, 'function');
        eq('no subtle', crypto.subtle, undefined);
        var d = Object.getOwnPropertyDescriptor(globalThis, 'crypto');
        eq('writable', d.writable, true);
        eq('configurable', d.configurable, true);
        eq('enumerable', d.enumerable, false);
        return done();
    "#);
}

#[test]
fn get_random_values_fills_and_returns_every_integer_array_type() {
    ok(r#"
        need('crypto');
        [Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array, BigInt64Array, BigUint64Array].forEach(function (C) {
            var a = new C(64 / C.BYTES_PER_ELEMENT);
            eq(C.name + ' returns the same object', crypto.getRandomValues(a), a);
            var first = Array.prototype.join.call(new Uint8Array(a.buffer), ',');
            eq(C.name + ' is filled', /[1-9]/.test(first), true);
            crypto.getRandomValues(a);
            eq(C.name + ' two draws differ', first !== Array.prototype.join.call(new Uint8Array(a.buffer), ','), true);
        });
        return done();
    "#);
}

#[test]
fn get_random_values_writes_only_inside_the_view() {
    ok(r#"
        need('crypto');
        var a = new Uint8Array(64);
        var v = a.subarray(16, 48);
        crypto.getRandomValues(v);
        var outside = 0, inside = 0;
        for (var k = 0; k < 64; k++) { if (a[k] !== 0) { if (k >= 16 && k < 48) inside++; else outside++; } }
        eq('nothing outside the view', outside, 0);
        eq('the view is filled', inside > 0, true);
        var w = new Uint16Array(a.buffer, 2, 4);
        a.fill(0);
        crypto.getRandomValues(w);
        eq('an offset typed array stays inside', a[0] + a[1] + a[10] + a[11] + a[63], 0);
        var sab = new Uint8Array(new SharedArrayBuffer(32));
        crypto.getRandomValues(sab);
        eq('a shared view is filled', Array.prototype.some.call(sab, function (x) { return x !== 0; }), true);
        return done();
    "#);
}

#[test]
fn get_random_values_spreads_bytes_over_the_whole_range() {
    ok(r#"
        need('crypto');
        var a = new Uint8Array(65536);
        crypto.getRandomValues(a);
        var seen = {}, distinct = 0;
        for (var k = 0; k < a.length; k++) if (!seen[a[k]]) { seen[a[k]] = 1; distinct++; }
        eq('all 256 byte values appear in 64 KiB', distinct, 256);
        var chunksWithData = 0;
        for (var c = 0; c < 256; c++) { var any = false; for (var k = 0; k < 256; k++) if (a[c * 256 + k] !== 0) { any = true; break; } if (any) chunksWithData++; }
        eq('every 256-byte chunk is filled', chunksWithData, 256);
        return done();
    "#);
}

#[test]
fn float_arrays_and_data_views_are_a_type_mismatch() {
    ok(r#"
        need('crypto');
        [['Float16Array', new Float16Array(4)], ['Float32Array', new Float32Array(4)], ['Float64Array', new Float64Array(4)], ['DataView', new DataView(new ArrayBuffer(8))]]
            .forEach(function (c) {
                var err;
                try { crypto.getRandomValues(c[1]); } catch (e) { err = e; }
                eq(c[0] + ' throws', !!err, true);
                if (err) {
                    eq(c[0] + ' name', err.name, 'TypeMismatchError');
                    eq(c[0] + ' is a DOMException', err instanceof DOMException, true);
                }
            });
        var big = new Float32Array(20000);
        var err2;
        try { crypto.getRandomValues(big); } catch (e) { err2 = e; }
        eq('the type is checked before the size', err2 && err2.name, 'TypeMismatchError');
        return done();
    "#);
}

#[test]
fn a_non_view_is_a_type_error() {
    ok(r#"
        need('crypto');
        [['no argument', undefined], ['null', null], ['number', 4], ['string', 'abcd'], ['array', [0, 0, 0, 0]], ['object', {}], ['ArrayBuffer', new ArrayBuffer(8)],
         ['SharedArrayBuffer', new SharedArrayBuffer(8)], ['Proxy', new Proxy(new Uint8Array(8), {})], ['forged view', Object.create(Uint8Array.prototype)],
         ['array-like', { length: 4, 0: 0 }]
        ].forEach(function (c) { eq(c[0], thrown(function () { crypto.getRandomValues(c[1]); }), 'TypeError'); });
        eq('called with nothing', thrown(function () { crypto.getRandomValues(); }), 'TypeError');
        return done();
    "#);
}

#[test]
fn more_than_65536_bytes_is_a_quota_error_and_nothing_is_written() {
    ok(r#"
        need('crypto');
        [['Uint8Array', 65537, Uint8Array], ['Uint16Array', 32769, Uint16Array], ['Uint32Array', 16385, Uint32Array], ['BigUint64Array', 8193, BigUint64Array]]
            .forEach(function (c) {
                var a = new c[2](c[1]);
                var err;
                try { crypto.getRandomValues(a); } catch (e) { err = e; }
                eq(c[0] + ' throws', !!err, true);
                if (err) {
                    eq(c[0] + ' name', err.name, 'QuotaExceededError');
                    eq(c[0] + ' is a DOMException', err instanceof DOMException, true);
                }
                eq(c[0] + ' is untouched', Array.prototype.every.call(new Uint8Array(a.buffer), function (x) { return x === 0; }), true);
            });
        [Uint8Array, Uint16Array, Uint32Array, BigUint64Array].forEach(function (C) {
            var a = new C(65536 / C.BYTES_PER_ELEMENT);
            eq(C.name + ' at the limit', crypto.getRandomValues(a), a);
        });
        var view = new Uint8Array(new ArrayBuffer(100000), 10, 65536);
        eq('a view is measured by its own length', crypto.getRandomValues(view), view);
        return done();
    "#);
}

#[test]
fn an_empty_view_is_returned_unchanged() {
    ok(r#"
        need('crypto');
        var a = new Uint8Array(0);
        eq('empty', crypto.getRandomValues(a), a);
        var b = new Float32Array(0);
        eq('empty float is still a type mismatch', thrown(function () { crypto.getRandomValues(b); }), 'TypeMismatchError');
        return done();
    "#);
}

#[test]
fn random_uuid_is_a_version_4_variant_1_uuid() {
    ok(r#"
        need('crypto');
        var re = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
        var seen = {}, n = 0, variants = {}, tails = {};
        for (var k = 0; k < 256; k++) {
            var u = crypto.randomUUID();
            eq('type', typeof u, 'string');
            eq('shape of ' + u, re.test(u), true);
            seen[u] = 1; variants[u.charAt(19)] = 1; tails[u.charAt(35)] = 1;
        }
        eq('all distinct', Object.keys(seen).length, 256);
        eq('every variant digit is seen', Object.keys(variants).sort().join(''), '89ab');
        eq('the random tail varies', Object.keys(tails).length > 4, true);
        return done();
    "#);
}
