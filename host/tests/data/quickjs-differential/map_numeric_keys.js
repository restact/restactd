// Map and Set over numeric keys: equality classes, insertion order and groupBy must not depend on how a key hashes.
function invoke(i) {
  t('int and equal double share a key', function () { var m = new Map([[1, 'a']]); return [m.get(1.0), m.has(1), m.set(1.0, 'b').size, m.get(1)]; });
  t('double built by arithmetic', function () { var m = new Map([[3, 'x']]); return [m.get(6 / 2), m.get(0.1 * 30), m.get(1.5 * 2), m.get(2 ** 1 + 1)]; });
  t('signed zero is one key', function () { var m = new Map(); m.set(-0, 'neg'); m.set(0, 'pos'); return [m.size, m.get(0), m.get(-0), Object.is([...m.keys()][0], 0)]; });
  t('signed zero in a set', function () { var s = new Set([-0, 0, +0]); return [s.size, Object.is([...s][0], 0), s.has(-0)]; });
  t('NaN is one key', function () { var m = new Map([[NaN, 1]]); m.set(0 / 0, 2); m.set(Number('x'), 3); return [m.size, m.get(NaN)]; });
  t('NaN in a set', function () { var s = new Set([NaN, NaN, 0 / 0, Infinity - Infinity]); return [s.size, s.has(NaN)]; });
  t('infinities', function () { var m = new Map([[Infinity, 'p'], [-Infinity, 'n']]); return [m.get(1 / 0), m.get(-1 / 0), m.size]; });
  t('short BigInt is not a number key', function () { var m = new Map([[1, 'n'], [1n, 'b']]); return [m.size, m.get(1), m.get(1n), m.has(2n - 1n)]; });
  t('BigInt equal values', function () { var m = new Map(); m.set(5n, 'a'); m.set(BigInt(5), 'b'); m.set(-5n, 'c'); m.set(0n, 'z'); m.set(-0n, 'y'); return [m.size, m.get(5n), m.get(-5n), m.get(0n)]; });
  t('BigInt near 2**53', function () { var m = new Map(); m.set(2n ** 53n, 'a'); m.set(2 ** 53, 'b'); m.set(2n ** 53n + 1n, 'c'); return [m.size, m.get(2n ** 53n), m.get(2 ** 53), m.get(2n ** 53n + 1n)]; });
  t('halves', function () { var m = new Map(); for (var j = 0; j < 40; j++) m.set(j / 2, j); return [m.size, m.get(0.5), m.get(7), m.get(19.5), m.get(20), [...m.keys()].slice(0, 6)]; });
  t('negatives', function () { var m = new Map(); for (var j = 0; j < 40; j++) m.set(-j, j); return [m.size, m.get(-7), m.get(7), m.get(-39), [...m.keys()].slice(0, 6)]; });
  t('multiples of 1024', function () { var s = new Set(); for (var j = 0; j < 300; j++) s.add(j * 1024); return [s.size, s.has(1024 * 299), s.has(1024 * 299 + 1), s.has(-1024), [...s].slice(-3)]; });
  t('round doubles', function () { var m = new Map(); for (var j = 1; j <= 200; j++) m.set(j * 2 ** 40, j); return [m.size, m.get(7 * 2 ** 40), m.get(7 * 2 ** 40 + 1), m.has(-1), [...m.values()].slice(0, 4)]; });
  t('large ints around 2**31 and 2**32', function () {
    var m = new Map();
    [2 ** 31 - 1, 2 ** 31, 2 ** 31 + 1, -(2 ** 31), -(2 ** 31) - 1, 2 ** 32 - 1, 2 ** 32, 2 ** 32 + 1, 2 ** 53, 2 ** 53 + 2, -(2 ** 53)].forEach(function (k, ix) { m.set(k, ix); });
    return [m.size, m.get(2 ** 31), m.get(-(2 ** 31)), m.get(2 ** 32), m.get(2 ** 53), m.get(2 ** 53 + 1), [...m.keys()]];
  });
  t('timestamps', function () { var m = new Map(); for (var j = 0; j < 100; j++) m.set(1700000000000 + j * 1000, j); return [m.size, m.get(1700000050000), m.get(1700000050001), [...m.keys()].slice(0, 3)]; });
  t('iteration order is insertion order', function () {
    var m = new Map(), want = [];
    for (var j = 0; j < 60; j++) { var k = (j * 37) % 61; m.set(k, j); want.push(k); }
    return [[...m.keys()].join() === want.join(), [...m.keys()].slice(0, 8), m.size];
  });
  t('order after deletes', function () {
    var m = new Map();
    for (var j = 0; j < 50; j++) m.set(j, j);
    for (var j = 0; j < 50; j += 3) m.delete(j);
    m.set(0, 'back'); m.set(3, 'back');
    return [m.size, [...m.keys()].slice(0, 6), [...m.keys()].slice(-4), m.get(0), m.get(1)];
  });
  t('order across resizes', function () {
    var m = new Map(), seen = [];
    for (var j = 0; j < 600; j++) { m.set(j * 3, j); if (j % 100 === 99) seen.push(m.size + ':' + [...m.keys()].slice(-2).join('/')); }
    for (var j = 0; j < 600; j += 2) m.delete(j * 3);
    for (var j = 0; j < 100; j++) m.set(-j, j);
    return [seen, m.size, [...m.keys()].slice(0, 4), [...m.keys()].slice(-3)];
  });
  t('shrink after deletes then reinsert', function () {
    var s = new Set();
    for (var j = 0; j < 1000; j++) s.add(j);
    for (var j = 0; j < 1000; j++) if (j % 10) s.delete(j);
    for (var j = 1000; j < 1010; j++) s.add(j);
    return [s.size, [...s].join()];
  });
  t('delete during iteration', function () {
    var m = new Map([[1, 'a'], [2, 'b'], [3, 'c'], [4, 'd']]), out = [];
    m.forEach(function (v, k) { out.push(k); if (k === 1) { m.delete(2); m.set(5, 'e'); m.set(2, 'z'); } });
    return out;
  });
  t('clear then reuse', function () { var m = new Map([[1, 1], [2, 2]]); m.clear(); m.set(2, 'x'); m.set(1, 'y'); return [m.size, [...m.entries()]]; });
  t('absent keys', function () { var m = new Map(); for (var j = 0; j < 100; j++) m.set(j, j); return [m.has(-1), m.has(100), m.has(0.5), m.has(NaN), m.get(-0), m.has('1')]; });
  t('strings do not collide with numbers', function () { var m = new Map([[1, 'n'], ['1', 's'], [1.5, 'd'], ['1.5', 'ds']]); return [m.size, m.get(1), m.get('1'), m.get(1.5), m.get('1.5')]; });
  t('Map.groupBy numbers', function () {
    var g = Map.groupBy([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], function (x) { return x % 3; });
    return [...g.entries()];
  });
  t('Map.groupBy keys of mixed numeric kinds', function () {
    var g = Map.groupBy([0, -0, 1, 1.0, NaN, 0.5, 2 ** 40], function (x) { return x; });
    return [g.size, [...g.keys()].map(show), [...g.values()].map(function (a) { return a.length; })];
  });
  t('Map.groupBy many groups', function () {
    var items = []; for (var j = 0; j < 300; j++) items.push(j);
    var g = Map.groupBy(items, function (x) { return (x * 7) % 101; });
    return [g.size, [...g.keys()].slice(0, 8), g.get(0), g.get(100).length];
  });
  t('Object.groupBy keys', function () { return Object.groupBy([1, 2, 3, 4], function (x) { return x % 2 ? 'odd' : 'even'; }); });
  t('Set methods over numbers', function () {
    var a = new Set([1, 2, 3, 4, 5, 1024, 2048, -1, 0.5]), b = new Set([4, 5, 6, 2048, 0.5, -0]);
    return [[...a.union(b)], [...a.intersection(b)], [...a.difference(b)], [...a.symmetricDifference(b)], a.isSubsetOf(b), new Set([5]).isSubsetOf(a)];
  });
  t('Set built from an array with repeats', function () { return [...new Set([3, 1, 3, 2, 1, 1.0, 2.0, -0, 0, NaN, NaN])]; });
  t('Map built from entries with repeats', function () { return [...new Map([[1, 'a'], [2, 'b'], [1.0, 'c'], [NaN, 'd'], [NaN, 'e']])]; });
  t('WeakMap with objects is untouched', function () { var o = {}, w = new WeakMap([[o, 1]]); return [w.get(o), w.has({})]; });
  t('Map keys that are objects and symbols', function () { var o = {}, s = Symbol('q'), m = new Map([[o, 1], [s, 2], [1, 3]]); return [m.get(o), m.get(s), m.get(1), m.size]; });
  t('large map checksum', function () {
    var m = new Map(), h = 0;
    for (var j = 0; j < 3000; j++) m.set(j, j * 2);
    for (var j = 0; j < 3000; j += 7) m.delete(j);
    m.forEach(function (v, k) { h = (h * 31 + k + v) | 0; });
    return [m.size, h];
  });
  t('large set of doubles checksum', function () {
    var s = new Set(), h = 0;
    for (var j = 0; j < 2000; j++) s.add(j * 0.25);
    for (var j = 0; j < 2000; j++) s.add(j * 2 ** 20);
    s.forEach(function (k) { h = (h * 31 + Math.floor(k * 4)) | 0; });
    return [s.size, h];
  });
  t('IPv4 addresses across resizes', function () {
    var s = new Set(), m = new Map(), base = 3232235520;
    for (var j = 0; j < 700; j++) { s.add(base + j); m.set(base + j, j); }
    for (var j = 0; j < 700; j += 5) { s.delete(base + j); m.delete(base + j); }
    s.add(base); m.set(base + 5, 'back');
    return [s.size, m.size, s.has(base + 1), s.has(base + 5), s.has(base + 700), m.get(base + 5), m.get(base + 699), m.get(base - 1), [...s].slice(0, 3), [...s].slice(-3), [...m.keys()].slice(-3)];
  });
  t('2**30 plus j across resizes', function () {
    var m = new Map(), s = new Set();
    for (var j = 0; j < 700; j++) { m.set(2 ** 30 + j, j); s.add(2 ** 30 - j); }
    for (var j = 0; j < 700; j += 2) m.delete(2 ** 30 + j);
    for (var j = 0; j < 100; j++) m.set(2 ** 30 + j, 'again');
    return [m.size, s.size, m.get(2 ** 30 + 1), m.get(2 ** 30 + 2), m.get(2 ** 30 + 150), m.has(2 ** 30 + 700), s.has(2 ** 30 - 699), s.has(2 ** 30 + 1), [...m.keys()].slice(0, 4), [...m.keys()].slice(-3), [...s].slice(-2)];
  });
  t('two integers packed into one number across resizes', function () {
    var s = new Set(), m = new Map();
    for (var x = 0; x < 24; x++) for (var y = 0; y < 25; y++) { s.add(x * 2 ** 32 + y); m.set(x * 2 ** 16 + y, x + ':' + y); }
    for (var x = 0; x < 24; x += 3) for (var y = 0; y < 25; y++) s.delete(x * 2 ** 32 + y);
    return [s.size, m.size, s.has(1 * 2 ** 32 + 7), s.has(3 * 2 ** 32 + 7), s.has(24 * 2 ** 32), s.has(1 * 2 ** 32 + 25), m.get(5 * 2 ** 16 + 9), m.get(5 * 2 ** 16 + 25), [...s].slice(0, 3), [...s].slice(-2), [...m.keys()].slice(0, 3)];
  });
  return LOG.join('\n');
}
