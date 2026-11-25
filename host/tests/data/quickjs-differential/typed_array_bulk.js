// The bulk operations of typed arrays and ArrayBuffers, at the chunk edges of the scan and fill loops (2,048 elements) and
// the reverse that runs in chunks (262,144 elements).
function ck(u) {
  var h = u.length;
  for (var k = 0; k < u.length; k++) h = (h * 31 + ((Number(u[k]) * 4) | 0)) | 0;
  return h;
}
function invoke(i) {
  var types = ['Int8Array', 'Uint8Array', 'Uint8ClampedArray', 'Int16Array', 'Uint16Array', 'Int32Array', 'Uint32Array', 'Float32Array', 'Float64Array', 'BigInt64Array', 'BigUint64Array'];
  var sizes = [0, 1, 2, 17, 29, 30, 31, 2047, 2048, 2049, 4095, 4096, 4097, 6001];
  types.forEach(function (T) {
    var big = T.indexOf('Big') === 0, C = globalThis[T];
    function v(k) { return big ? BigInt(k * 3 + 1) : k * 3 + 1; }
    function make(n) { var u = new C(n); for (var k = 0; k < n; k++) u[k] = v(k % 7); return u; }
    sizes.forEach(function (n) {
      t(T + ' fill ' + n, function () { var u = make(n); u.fill(v(5)); return ck(u); });
      t(T + ' fill range ' + n, function () { var u = make(n); u.fill(v(6), 1, n - 1); return ck(u); });
      t(T + ' reverse ' + n, function () { var u = make(n); u.reverse(); return ck(u); });
      t(T + ' copyWithin ' + n, function () { var u = make(n); u.copyWithin(1, 0); var w = make(n); w.copyWithin(0, 2, n); return [ck(u), ck(w)]; });
      t(T + ' set ' + n, function () { var u = new C(n), w = make(n); u.set(w); return ck(u); });
      t(T + ' slice ' + n, function () { var u = make(n); return [ck(u.slice()), ck(u.slice(1, n - 1)), ck(u.slice(-3))]; });
      var marks = [0, 1, 17, 2046, 2047, 2048, 2049, 4095, 4096, n - 1];
      marks.forEach(function (m) {
        if (m < 0 || m >= n) return;
        t(T + ' search ' + n + ' at ' + m, function () {
          var u = make(n); u[m] = v(9);
          return [u.indexOf(v(9)), u.lastIndexOf(v(9)), u.includes(v(9)), u.indexOf(v(9), m + 1), u.lastIndexOf(v(9), m - 1), u.indexOf(v(8)), u.includes(v(8)), u.indexOf(v(9), -n)];
        });
      });
      t(T + ' search from ' + n, function () { var u = make(n); return [u.indexOf(v(3), 1), u.indexOf(v(3), 2049), u.lastIndexOf(v(3), n - 2), u.lastIndexOf(v(3), 2048), u.lastIndexOf(v(3), -5)]; });
    });
  });
  ['Float32Array', 'Float64Array'].forEach(function (T) {
    var C = globalThis[T];
    [3, 2047, 2049, 5000].forEach(function (n) {
      t(T + ' NaN and zero ' + n, function () { var u = new C(n); u[n - 1] = NaN; var z = new C(n).fill(1); z[n - 2] = -0; return [u.includes(NaN), u.indexOf(NaN), u.lastIndexOf(NaN), z.includes(0), z.indexOf(0), z.lastIndexOf(-0), u.indexOf(1.5), u.includes(0)]; });
    });
  });
  t('float16 search', function () {
    if (typeof Float16Array === 'undefined') return 'none';
    var u = new Float16Array(5000); u[4999] = 1.5; u[2048] = NaN; return [u.indexOf(1.5), u.includes(NaN), u.lastIndexOf(1.5), u.indexOf(0), u.includes(0)];
  });
  t('non-integer needle', function () { var u = new Uint8Array(5000); u[3] = 2; return [u.indexOf(2.5), u.indexOf('2'), u.lastIndexOf(2.0), u.includes(300), u.indexOf(-1)]; });
  t('reverse in chunks', function () {
    return [262143, 262144, 262145, 300001].map(function (n) {
      var u = new Uint8Array(n); for (var k = 0; k < n; k += 97) u[k] = k % 251;
      u.reverse();
      var h = n; for (var k = 0; k < n; k += 53) h = (h * 31 + u[k]) | 0;
      return n + ':' + h;
    });
  });
  t('reverse in chunks, wide', function () {
    return [262144, 262145].map(function (n) {
      var u = new Uint32Array(n); for (var k = 0; k < n; k += 89) u[k] = k * 7;
      u.reverse();
      var h = n; for (var k = 0; k < n; k += 61) h = (h * 31 + u[k]) | 0;
      return n + ':' + h;
    });
  });
  t('fill and scan of a view', function () { var b = new ArrayBuffer(9000), u = new Uint16Array(b, 8, 4000); u.fill(7); u[3999] = 9; return [ck(new Uint8Array(b)), u.lastIndexOf(9), u.indexOf(9, 100)]; });
  [0, 1, 100, 4000, 5000].forEach(function (n) {
    t('ArrayBuffer slice ' + n, function () { var b = new ArrayBuffer(n), u = new Uint8Array(b); for (var k = 0; k < n; k++) u[k] = k; return [ck(new Uint8Array(b.slice())), ck(new Uint8Array(b.slice(1, n - 1))), ck(new Uint8Array(b.slice(-7)))]; });
    t('ArrayBuffer resize ' + n, function () { var b = new ArrayBuffer(4, { maxByteLength: 9000 }); new Uint8Array(b).fill(3); b.resize(n); var a = ck(new Uint8Array(b)); b.resize(2); return [a, b.byteLength, ck(new Uint8Array(b))]; });
    t('ArrayBuffer transfer ' + n, function () { var b = new ArrayBuffer(100); new Uint8Array(b).fill(4); var c = b.transfer(n); return [b.detached, c.byteLength, ck(new Uint8Array(c)), ck(new Uint8Array(c.transfer(30)))]; });
  });
  t('slice with another species', function () { var u = new Uint8Array(5000); for (var k = 0; k < 5000; k++) u[k] = k; u.constructor = { [Symbol.species]: Uint16Array }; var r = u.slice(1, 4001); return [r.constructor.name, r.length, ck(r)]; });
  t('slice that shrinks under it', function () { var b = new ArrayBuffer(100, { maxByteLength: 200 }), u = new Uint8Array(b); u.fill(5); return ck(u.slice(10, 50)); });
  t('new buffers', function () { return [new ArrayBuffer(5000).byteLength, new Uint8Array(4097).length, new Float64Array(2049).length, new Uint8Array(new Uint8Array(4097).fill(2)).length]; });
  return LOG.join('\n');
}
