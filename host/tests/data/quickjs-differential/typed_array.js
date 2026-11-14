function invoke(i) {
  var types = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array'];
  types.forEach(function (T) {
    var big = T.indexOf('Big') === 0, C = globalThis[T];
    function v(k) { return big ? BigInt(k * 37 - 100) : k * 37 - 100.5; }
    t(T + ' set array', function () { var u = new C(6); u.set([v(1), v(2), v(3)], 2); return Array.prototype.map.call(u, String); });
    t(T + ' set array-like', function () { var u = new C(6); u.set({ length: 3, 0: v(1), 2: v(3) }, 1); return Array.prototype.map.call(u, String); });
    t(T + ' set typed array', function () { var u = new C(6), s = new C(3); s.set([v(4), v(5), v(6)]); u.set(s, 3); return Array.prototype.map.call(u, String); });
    t(T + ' set overlapping', function () { var u = new C(8); u.set([v(1), v(2), v(3), v(4), v(5)]); u.set(u.subarray(0, 5), 2); return Array.prototype.map.call(u, String); });
    t(T + ' set out of range', function () { return new C(2).set([v(1), v(2), v(3)]); });
    t(T + ' set negative offset', function () { return new C(2).set([v(1)], -1); });
    t(T + ' set from string', function () { var u = new C(4); try { u.set('12'); } catch (e) { return e.name; } return Array.prototype.map.call(u, String); });
    t(T + ' set getters', function () { var n = 0, u = new C(3); u.set({ length: 3, get 0() { n++; return v(1); }, get 1() { n++; return v(2); }, get 2() { n++; return v(3); } }); return [n, Array.prototype.map.call(u, String)]; });
    [0, 1, 2047, 2048, 2049, 4097].forEach(function (n) {
      t(T + ' set size ' + n, function () {
        var a = [], o = { length: n }; for (var k = 0; k < n; k++) { a.push(v(k % 9)); o[k] = v(k % 9); }
        var x = new C(n + 2), y = new C(n + 2); x.set(a, 1); y.set(o, 1);
        return [sum(Array.prototype.join.call(x)), sum(Array.prototype.join.call(y)), Array.prototype.join.call(x) === Array.prototype.join.call(y)];
      });
    });
  });
  t('uint8 conversions', function () { var u = new Uint8Array(4); u.set([256, -1, 1.9, NaN]); return Array.from(u); });
  t('clamped conversions', function () { var u = new Uint8ClampedArray(5); u.set([256, -1, 1.5, 2.5, NaN]); return Array.from(u); });
  t('detached source', function () { var u = new Uint8Array(4), s = new Uint8Array(2); s.buffer.transfer(); return u.set(s); });
  t('length shrinks during set', function () { var u = new Uint8Array(new ArrayBuffer(8, { maxByteLength: 16 })); var n = 0; var src = { length: 4, get 0() { return 1; }, get 1() { u.buffer.resize(2); return 2; }, 2: 3, 3: 4 }; try { u.set(src); } catch (e) { return e.name; } return Array.from(u); });
  t('big offset', function () { return new Uint8Array(4).set([1], 2 ** 32); });
  return LOG.join('\n');
}
