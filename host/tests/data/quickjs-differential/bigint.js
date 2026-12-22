function invoke(i) {
  var vals = [0n, -0n, 1n, -1n, 2n, 255n, 256n, -256n, (1n << 31n) - 1n, 1n << 31n, 1n << 32n, (1n << 63n) - 1n, 1n << 63n, -(1n << 63n), (1n << 64n) - 1n, 1n << 64n, (1n << 64n) + 1n, (1n << 128n) - 1n, -(1n << 200n) + 12345n];
  vals.forEach(function (a) {
    t('toString ' + a, function () { var out = []; for (var r = 2; r <= 36; r++) out.push(a.toString(r)); return out; });
  });
  vals.forEach(function (a, ia) {
    vals.forEach(function (b, ib) {
      if (ia % 3 && ib % 3) return;
      t('ops ' + a + ' ' + b, function () { return [a + b, a - b, a * b, b === 0n ? 'div0' : a / b, b === 0n ? 'div0' : a % b, a & b, a | b, a ^ b, a < b, a == b, a ** 2n]; });
    });
  });
  t('div by zero', function () { return 1n / 0n; });
  t('mod by zero', function () { return 1n % 0n; });
  t('negative exponent', function () { return 2n ** -1n; });
  t('mixed types', function () { return 1n + 1; });
  t('shifts', function () { return [1n << 100n, -1n << 100n, (1n << 100n) >> 99n, -(1n << 100n) >> 101n, 5n >> 1n, -5n >> 1n, 1n << -1n, 1n >> -1n]; });
  t('asIntN asUintN', function () { return [BigInt.asIntN(8, 255n), BigInt.asUintN(8, -1n), BigInt.asIntN(64, 1n << 63n), BigInt.asUintN(64, -1n), BigInt.asIntN(0, 5n), BigInt.asUintN(100, -(1n << 99n))]; });
  var strs = ['0', '-0', '1', '-1', '  12  ', '', ' ', '0x1f', '0X1F', '0b101', '0o17', '-0x1f', '1_000', '1e3', '1.5', '12n', '+5', '--5', '0x', 'abc', '\u0661', '9'.repeat(40), '-' + '9'.repeat(40), '0x' + 'f'.repeat(40), '1' + '0'.repeat(100)];
  strs.forEach(function (s) { t('BigInt(' + JSON.stringify(s) + ')', function () { return BigInt(s); }); });
  t('BigInt(number)', function () { return [BigInt(0), BigInt(-5), BigInt(2 ** 53), BigInt(1e21), BigInt(Number.MAX_SAFE_INTEGER)]; });
  t('BigInt(1.5)', function () { return BigInt(1.5); });
  t('BigInt(NaN)', function () { return BigInt(NaN); });
  t('BigInt(Infinity)', function () { return BigInt(Infinity); });
  t('Number(big)', function () { return [Number(1n << 53n), Number(-(1n << 70n)), Number((1n << 1024n) - 1n), Number(0n)]; });
  [1, 2, 3, 7, 8, 9, 31, 32, 33, 63, 64, 65, 127, 128, 129, 1000].forEach(function (limbs) {
    t('limbs ' + limbs, function () {
      var a = (1n << BigInt(64 * limbs)) - 1n, b = (1n << BigInt(32 * limbs + 1)) + 1n, c = a * b;
      return [sum(a.toString()), sum(a.toString(16)), sum(a.toString(7)), sum(c.toString()), c / b === a, c % b, sum((c + 5n).toString(36)), BigInt(a.toString()) === a, BigInt('0x' + c.toString(16)) === c, (-c) / b === -a, sum((c * c).toString(2))];
    });
  });
  t('big parse and print', function () { var s = '7'.repeat(5000), n = BigInt(s); return [n.toString() === s, sum((n * n).toString()), sum(n.toString(36)), (n / 3n).toString().length, sum((n % 1000003n).toString())]; });
  t('too large', function () { return 1n << (1n << 40n); });
  t('too large multiply', function () { var a = (1n << 600000n) - 1n; return a * a; });
  t('typeof and compare', function () { return [typeof 1n, 1n < 2, 2 > 1n, 1n == 1, 1n === 1, '1' == 1n, 10n > '9', [3n, 1n, 2n].sort(), 0n ? 't' : 'f', -0n === 0n]; });
  t('compare with a string over the size limit', function () { var s = '9'.repeat(320000); return [1n == s, s == 1n, 1n < s, s > 1n, 1n >= s, 1n != s]; });
  t('toLocaleString', function () { return (1234567n).toLocaleString('en-US').length > 0; });
  return LOG.join('\n');
}
