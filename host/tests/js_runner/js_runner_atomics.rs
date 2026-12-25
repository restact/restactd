//! `Atomics` in the JavaScript runner: the operations a script gets, `Atomics.wait` refusing to block (the runner is an
//! agent that cannot suspend), and no write to an immutable buffer or past a buffer that changed mid-call. Runs the real
//! js_runner.wasm, since the native engine build takes other branches. The metering cells are in
//! `js_runner_builtin_deadline.rs`. Skipped when the runner is not built; a panic under `RESTACT_REQUIRE_JS=1`.
use crate::js_runner_support::{run, shared, Opts};

/// `eq` and `throws` collect what differs; the script returns the list, empty when all is well.
const HARNESS: &str = r#"
var bad = [];
function show(v) { return typeof v === 'bigint' ? v + 'n' : Object.is(v, -0) ? '-0' : String(v); }
function eq(name, got, want) { if (!Object.is(got, want)) bad.push(name + ': got ' + show(got) + ', want ' + show(want)); }
function throws(name, type, f) {
    try { var v = f(); } catch (e) { if (!(e instanceof type)) bad.push(name + ': threw ' + e); return; }
    bad.push(name + ': returned ' + show(v));
}
"#;

fn check(name: &str, body: &str) {
    let Some(sh) = shared() else { return };
    let script = format!("{HARNESS}function invoke() {{ {body} return bad.join('; ') || 'ok'; }}");
    let r = run(sh, &script, &Opts::default());
    let got = r.returned.as_deref().map(String::from_utf8_lossy);
    assert_eq!(got.as_deref(), Some("ok"), "{name}: {:?}", r.outcome);
}

fn atomics_is_the_standard_object() {
    check(
        "shape",
        r#"
        eq('tag', Object.prototype.toString.call(Atomics), '[object Atomics]');
        var d = Object.getOwnPropertyDescriptor(globalThis, 'Atomics');
        eq('descriptor', [d.writable, d.enumerable, d.configurable].join(), 'true,false,true');
        var lengths = { add: 3, and: 3, compareExchange: 4, exchange: 3, isLockFree: 1, load: 2, notify: 3, or: 3, store: 3, sub: 3, wait: 4, xor: 3 };
        for (var k in lengths) eq(k + '.length', Atomics[k].length, lengths[k]);
        eq('isLockFree(4)', Atomics.isLockFree(4), true);
        eq('isLockFree(3)', Atomics.isLockFree(3), false);
        "#,
    );
}

fn each_operation_answers_the_old_value_and_wraps_on_every_integer_type() {
    check(
        "operations",
        r#"
        var types = [[Int8Array, 8, true], [Uint8Array, 8, false], [Int16Array, 16, true], [Uint16Array, 16, false],
                     [Int32Array, 32, true], [Uint32Array, 32, false], [BigInt64Array, 64, true], [BigUint64Array, 64, false]];
        var ops = { add: function (a, b) { return a + b; }, sub: function (a, b) { return a - b; }, and: function (a, b) { return a & b; },
                    or: function (a, b) { return a | b; }, xor: function (a, b) { return a ^ b; }, exchange: function (a, b) { return b; } };
        [ArrayBuffer, SharedArrayBuffer].forEach(function (Buf) {
            types.forEach(function (t) {
                var big = t[1] === 64, n = Buf.name + ' ' + t[0].name + ' ';
                var num = function (v) { return big ? v : Number(v); };
                var wrap = function (v) { return num(t[2] ? BigInt.asIntN(t[1], v) : BigInt.asUintN(t[1], v)); };
                var top = (1n << BigInt(t[1] - 1)) - 1n;
                for (var op in ops) {
                    var a = new t[0](new Buf(24), 8, 2);
                    a[1] = num(top);
                    eq(n + op + ' old', Atomics[op](a, 1, num(5n)), num(top));
                    eq(n + op + ' new', Atomics.load(a, 1), wrap(ops[op](top, 5n)));
                    eq(n + op + ' neighbour', a[0], num(0n));
                }
                var c = new t[0](new Buf(8));
                eq(n + 'cas miss', Atomics.compareExchange(c, 0, num(1n), num(9n)), num(0n));
                eq(n + 'cas missed', c[0], num(0n));
                eq(n + 'cas hit', Atomics.compareExchange(c, 0, num(0n), num(9n)), num(0n));
                eq(n + 'cas stored', c[0], num(9n));
                eq(n + 'store answers its argument', Atomics.store(c, 0, num(top + 7n)), num(top + 7n));
                eq(n + 'stored', c[0], wrap(top + 7n));
            });
        });
        "#,
    );
}

fn wait_refuses_to_block_and_notify_wakes_nobody() {
    check(
        "wait",
        r#"
        var s = new Int32Array(new SharedArrayBuffer(8)), b = new BigInt64Array(new SharedArrayBuffer(8));
        [undefined, 0, 1, 1e9, Infinity, NaN, -1].forEach(function (t) {
            throws('wait, equal value, timeout ' + t, TypeError, function () { return Atomics.wait(s, 0, 0, t); });
            throws('wait, other value, timeout ' + t, TypeError, function () { return Atomics.wait(s, 0, 1, t); });
            throws('BigInt wait, timeout ' + t, TypeError, function () { return Atomics.wait(b, 0, 0n, t); });
        });
        throws('wait on an unshared buffer', TypeError, function () { return Atomics.wait(new Int32Array(2), 0, 0, 0); });
        throws('wait on a type that cannot wait', TypeError, function () { return Atomics.wait(new Int16Array(new SharedArrayBuffer(8)), 0, 0, 0); });
        throws('wait out of range', RangeError, function () { return Atomics.wait(s, 2, 0, 0); });
        var order = [], arg = function (n) { return { valueOf: function () { order.push(n); return 0; } }; };
        throws('wait with converted arguments', TypeError, function () { return Atomics.wait(s, arg('index'), arg('value'), arg('timeout')); });
        eq('wait converts before it refuses', order.join(), 'index,value,timeout');
        eq('notify', Atomics.notify(s, 0), 0);
        eq('notify with a count', Atomics.notify(s, 0, 1), 0);
        eq('notify on an unshared buffer', Atomics.notify(new Int32Array(2), 0), 0);
        throws('notify out of range', RangeError, function () { return Atomics.notify(s, 2); });
        "#,
    );
}

fn no_operation_writes_to_an_immutable_buffer() {
    check(
        "immutable",
        r#"
        [[Int32Array, Number], [Uint8Array, Number], [BigInt64Array, BigInt]].forEach(function (t) {
            var src = new t[0](2); src[0] = t[1](7);
            var a = new t[0](src.buffer.sliceToImmutable(0)), n = t[0].name + ' ';
            ['add', 'and', 'or', 'sub', 'xor', 'exchange', 'store'].forEach(function (op) {
                throws(n + op, TypeError, function () { return Atomics[op](a, 0, t[1](1)); });
            });
            throws(n + 'compareExchange', TypeError, function () { return Atomics.compareExchange(a, 0, t[1](7), t[1](1)); });
            eq(n + 'load', Atomics.load(a, 0), t[1](7));
        });
        // The refusal comes before the index and the value are converted or the range is checked.
        var a = new Int32Array(new Int32Array(2).buffer.transferToImmutable()), ran = 0;
        var arg = { valueOf: function () { ran++; return 99; } };
        ['add', 'and', 'or', 'sub', 'xor', 'exchange', 'store', 'compareExchange'].forEach(function (op) {
            throws(op + ', out of range', TypeError, function () { return Atomics[op](a, arg, arg, arg); });
        });
        eq('conversions run', ran, 0);
        eq('notify', Atomics.notify(a, 0), 0);
        "#,
    );
}

fn a_bad_target_or_index_throws() {
    check(
        "arguments",
        r#"
        [new Float64Array(2), new Float32Array(2), new Uint8ClampedArray(2), new DataView(new ArrayBuffer(8)), [0, 0], {}, null, 1].forEach(function (o, i) {
            throws('load of target ' + i, TypeError, function () { return Atomics.load(o, 0); });
            throws('store to target ' + i, TypeError, function () { return Atomics.store(o, 0, 0); });
        });
        var a = new Int32Array(2);
        [2, -1, Infinity, 4294967296].forEach(function (i) {
            throws('load at ' + i, RangeError, function () { return Atomics.load(a, i); });
            throws('add at ' + i, RangeError, function () { return Atomics.add(a, i, 1); });
            throws('store at ' + i, RangeError, function () { return Atomics.store(a, i, 1); });
        });
        throws('a BigInt for a Number array', TypeError, function () { return Atomics.add(a, 0, 1n); });
        throws('a Number for a BigInt array', TypeError, function () { return Atomics.add(new BigInt64Array(1), 0, 1); });
        "#,
    );
}

fn a_conversion_that_shrinks_or_detaches_the_buffer_is_refused() {
    check(
        "reentrancy",
        r#"
        var ends = { shrinks: function (b) { b.resize(0); }, detaches: function (b) { b.transfer(); } };
        var calls = {
            add: function (a, v) { return Atomics.add(a, 100, v); }, store: function (a, v) { return Atomics.store(a, 100, v); },
            expected: function (a, v) { return Atomics.compareExchange(a, 100, v, 1); },
            replacement: function (a, v) { return Atomics.compareExchange(a, 100, 0, v); },
            index: function (a, v) { return Atomics.load(a, { valueOf: function () { v.valueOf(); return 100; } }); },
            count: function (a, v) { return Atomics.notify(a, 100, v); }
        };
        for (var e in ends) for (var c in calls) for (var fixed = 0; fixed < 2; fixed++) {
            var buf = new ArrayBuffer(4096, { maxByteLength: 8192 }), ran = false;
            var a = fixed ? new Int32Array(buf, 0, 1024) : new Int32Array(buf);
            try {
                var got = calls[c](a, { valueOf: function () { if (!ran) { ran = true; ends[e](buf); } return 1; } });
                // notify reads no memory of an unshared buffer, so it may also answer that it woke nobody.
                if (c !== 'count' || got !== 0) bad.push(c + ' ' + e + ': returned ' + show(got));
            } catch (x) { if (!(x instanceof RangeError || x instanceof TypeError)) bad.push(c + ' ' + e + ': threw ' + x); }
            eq(c + ' ' + e + ' ran the conversion', ran, true);
        }
        var grown = new ArrayBuffer(8, { maxByteLength: 1 << 20 }), g = new Int32Array(grown);
        eq('add while the buffer grows', Atomics.add(g, 1, { valueOf: function () { grown.resize(1 << 20); return 5; } }), 0);
        eq('the grown buffer has the sum', g[1], 5);
        eq('the grown length', g.length, 1 << 18);
        "#,
    );
}

#[test]
fn js_runner_atomics_batch_01() {
    batch!(
        atomics_is_the_standard_object,
        each_operation_answers_the_old_value_and_wraps_on_every_integer_type,
        wait_refuses_to_block_and_notify_wakes_nobody,
        no_operation_writes_to_an_immutable_buffer,
        a_bad_target_or_index_throws,
        a_conversion_that_shrinks_or_detaches_the_buffer_is_refused,
    );
}
