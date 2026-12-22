// Bulk calls over more than the 2 MiB piece they are split into: the pieces must join up, in either direction of an overlapping move.
var N = (2 << 20) * 2 + 4099;
function probe(u) {
  var h = u.length, step = 4093;
  for (var k = 0; k < u.length; k += step) h = (h * 31 + u[k]) | 0;
  [2097151, 2097152, 2097153, 4194303, 4194304, 4194305].forEach(function (k) { if (k < u.length) h = (h * 31 + u[k]) | 0; });
  return h + ':' + u[u.length - 1] + ':' + u[0];
}
var PAT = new Uint8Array(4093);
for (var q = 0; q < 4093; q++) PAT[q] = (q * 7 + 3) & 255;
// a prime-length pattern, so a piece that lands one byte off shows
function seeded(n) { var u = new Uint8Array(n); for (var k = 0; k < n; k += 4093) u.set(k + 4093 <= n ? PAT : PAT.subarray(0, n - k), k); return u; }
function invoke(i) {
  t('fill', function () { var u = seeded(N); u.fill(9); return probe(u); });
  t('fill range', function () { var u = seeded(N); u.fill(3, 5, N - 7); return probe(u); });
  t('copyWithin backward', function () { var u = seeded(N); u.copyWithin(1, 0); return probe(u); });
  t('copyWithin forward', function () { var u = seeded(N); u.copyWithin(0, 1); return probe(u); });
  t('copyWithin far', function () { var u = seeded(N); u.copyWithin(N >> 1, 3, N - 3); return probe(u); });
  t('set same type', function () { var u = new Uint8Array(N), w = seeded(N); u.set(w); return probe(u); });
  t('set overlapping view ahead', function () { var b = seeded(N + 17), u = new Uint8Array(b, 0, N), w = new Uint8Array(b, 17, N); u.set(w); return probe(new Uint8Array(b)); });
  t('set overlapping view behind', function () { var b = seeded(N + 17), u = new Uint8Array(b, 17, N), w = new Uint8Array(b, 0, N); u.set(w); return probe(new Uint8Array(b)); });
  t('slice', function () { var u = seeded(N); return [probe(u.slice()), probe(u.slice(11, N - 13))]; });
  t('ArrayBuffer slice', function () { var u = seeded(N); return [probe(new Uint8Array(u.buffer.slice(0))), probe(new Uint8Array(u.buffer.slice(5, N - 9)))]; });
  t('new typed array is zero', function () { var u = new Uint8Array(N), z = 0; for (var k = 0; k < N; k += 997) z |= u[k]; return [u.length, z, u[N - 1]]; });
  t('new Float64Array is zero', function () { var u = new Float64Array(N >> 3), z = 0; for (var k = 0; k < u.length; k += 997) z |= u[k]; return [u.length, z]; });
  t('resize grows zeroed', function () {
    var b = new ArrayBuffer(8, { maxByteLength: N + 100 }), u = new Uint8Array(b); u[0] = 5; u[7] = 6; b.resize(N);
    var z = 0; for (var k = 8; k < N; k += 991) z |= u[k]; return [b.byteLength, u.length, u[0], u[7], z, u[N - 1]];
  });
  t('resize shrinks then grows zeroed', function () {
    var b = new ArrayBuffer(N, { maxByteLength: N + 100 }), u = new Uint8Array(b); u.fill(7); b.resize(100); b.resize(N);
    var z = 0; for (var k = 100; k < N; k += 991) z |= u[k]; return [b.byteLength, u[99], z, u[N - 1]];
  });
  t('transfer grows zeroed', function () {
    var b = seeded(N).buffer, c = b.transfer(N + (2 << 20) + 5), u = new Uint8Array(c), z = 0;
    for (var k = N; k < u.length; k += 991) z |= u[k]; return [c.byteLength, b.detached, u[N - 1], z, u[u.length - 1]];
  });
  t('transfer shrinks', function () { var b = seeded(N).buffer, c = b.transfer(N - 5000); return [c.byteLength, probe(new Uint8Array(c))]; });
  [2097152, 2097153, 4194304, 4194305].forEach(function (n) {
    t('edge fill ' + n, function () { var u = seeded(n); u.fill(4, 1); return probe(u); });
    t('edge copyWithin ' + n, function () { var u = seeded(n); u.copyWithin(2, 0, n - 2); return probe(u); });
    t('edge slice ' + n, function () { var u = seeded(n); return probe(u.slice(1)); });
  });
  return LOG.join('\n');
}
