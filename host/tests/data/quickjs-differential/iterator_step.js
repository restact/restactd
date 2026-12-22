function invoke(i) {
  function seq(n) { var a = []; for (var k = 0; k < n; k++) a.push((k * 7 + 3) % 11); return a; }
  // for-of and the helpers over built-in iterators, at the sizes a chunk or a window would end on
  [0, 1, 2, 31, 32, 33, 2047, 2048, 2049, 4097].forEach(function (n) {
    t('for-of ' + n, function () {
      var a = seq(n), s = 0, c = 0, m = new Map(), st = new Set(a), str = 'ab'.repeat(n >> 1);
      for (var x of a) s += x;
      for (var y of st) c += y;
      for (var e of a.entries()) c += e[0];
      for (var k of a.keys()) c += k;
      for (var ch of str) c += ch.length;
      a.forEach(function (v, j) { m.set(j % 7, v); });
      for (var kv of m) c += kv[0] + kv[1];
      return [s, c, m.size];
    });
    t('helpers ' + n, function () {
      var a = seq(n);
      return [a.values().includes(5), a.values().includes(99), a.values().drop(n >> 1).toArray().length, a.values().take(3).toArray(), a.values().filter(function (v) { return v > 8; }).toArray().length,
        a.values().map(function (v) { return v * 2; }).reduce(function (p, v) { return p + v; }, 0), a.values().some(function (v) { return v == 10; }), a.values().every(function (v) { return v < 11; }), a.values().find(function (v) { return v == 7; }),
        Math.sumPrecise(a.values()), a.values().join('-').length, a.entries().toArray().length];
    });
  });
  t('array-like iterator', function () {
    var o = { length: 5, 0: 'a', 1: 'b', 3: 'd' };
    return [Array.prototype.values.call(o).toArray(), Array.prototype.keys.call(o).toArray(), Array.prototype.entries.call(o).toArray(), Array.prototype.values.call({ length: 3 }).join('|')];
  });
  t('array-like shrinks while iterated', function () {
    var o = { length: 6 }, seen = [];
    for (var v of Array.prototype.keys.call(o)) { seen.push(v); if (v == 2) o.length = 4; }
    return seen;
  });
  t('array grows while iterated', function () { var a = [1, 2, 3], seen = []; for (var v of a) { seen.push(v); if (a.length < 6) a.push(v + 10); } return seen; });
  t('iterator closed by break', function () { var closed = 0, it = [1, 2, 3].values(); it.return = function () { closed++; return {}; }; for (var v of it) break; return closed; });
  t('typed array iteration', function () { var u = new Uint8Array([3, 1, 2]), s = 0; for (var v of u) s += v; return [s, u.values().toArray(), u.keys().toArray()]; });
  t('string iterator', function () { return ['a😀b'[Symbol.iterator]().toArray(), Array.from('xyz'), [...'ab'], Object.fromEntries(new Map([[1, 2]]))]; });
  t('map and set iterators', function () { var m = new Map([[1, 'a'], [2, 'b']]), s = new Set([1, 2, 3]); return [m.keys().toArray(), m.values().toArray(), m.entries().toArray(), s.values().toArray(), s.entries().toArray()]; });
  // Set methods consume a set-like's keys() iterator
  function like(a) { return { size: a.length, has: function (v) { return a.indexOf(v) >= 0; }, keys: function () { return a.values(); } }; }
  [[], [1], [1, 2, 3], [2, 3, 4, 5, 6], [7, 8]].forEach(function (b) {
    var a = new Set([1, 2, 3, 4]);
    t('set methods with ' + JSON.stringify(b), function () {
      var o = like(b);
      return [Array.from(a.union(o)), Array.from(a.intersection(o)), Array.from(a.difference(o)), Array.from(a.symmetricDifference(o)), a.isSubsetOf(o), a.isSupersetOf(o), a.isDisjointFrom(o)];
    });
  });
  t('set methods with real sets', function () {
    var a = new Set([1, 2, 3]), b = new Set([3, 4]);
    return [Array.from(a.union(b)), Array.from(a.intersection(b)), Array.from(a.difference(b)), Array.from(a.symmetricDifference(b)), a.isSubsetOf(b), a.isSupersetOf(new Set([1])), a.isDisjointFrom(new Set([9]))];
  });
  t('set methods over large set-likes', function () {
    var a = new Set(seq(3000)), b = like(seq(3000).map(function (v) { return v + 5; }));
    return [a.union(b).size, a.intersection(b).size, a.difference(b).size, a.symmetricDifference(b).size, a.isDisjointFrom(b), a.isSupersetOf(b)];
  });
  t('set-like keys that throws', function () { var o = { size: 1, has: function () { return false; }, keys: function () { throw new RangeError('keys'); } }; return new Set([1, 2]).union(o); });
  t('set-like with duplicate keys', function () { var o = like([1, 1, 5, 5]); return [Array.from(new Set([5]).union(o)), Array.from(new Set([1, 5, 9]).intersection(o)), Array.from(new Set([1, 5, 9]).difference(o))]; });
  t('set-like keys not an object', function () { var o = { size: 1, has: function () { return false; }, keys: function () { return 3; } }; return new Set([1, 2]).union(o); });
  t('destructuring and spread', function () { var [a, b, ...c] = new Set([1, 2, 3, 4]); return [a, b, c, Math.max(...new Set([1, 5, 2]))]; });
  t('Array.from and fromEntries over iterators', function () { return [Array.from(new Set([1, 2]).values(), function (v) { return v * 2; }), Object.fromEntries(new Map([['a', 1]]).entries()), Array.from({ length: 3 }, function (v, k) { return k; })]; });
  t('generator is not affected', function () { function* g() { yield 1; yield 2; } var s = 0; for (var v of g()) s += v; return [s, g().toArray(), Array.from(g())]; });
  return LOG.join('\n');
}
