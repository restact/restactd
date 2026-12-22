function invoke(i) {
  var seq = function (n, v) { var a = []; for (var j = 0; j < n; j++) a.push(v === undefined ? j : v); return a; };
  var count = function () { return arguments.length; };
  var sizes = [0, 1, 2, 30, 31, 32, 33, 34, 63, 64, 65, 66, 1000];
  // A spread over a fast array and Array.from over an array-like: calls shorter than one chunk, at a chunk and past it.
  sizes.forEach(function (n) {
    t('spread of ' + n, function () {
      var a = seq(n), h = new Array(n), u = seq(n, 7);
      return [sum([...a].join()), [...h].length, 0 in [...h], sum([...u].join()), [...a, ...a].length, Math.max.apply(null, [0].concat(a)), count(...a)];
    });
    t('Array.from array-like ' + n, function () {
      var o = { length: n }, p = { length: n }, str = new String('ab'.repeat(n));
      for (var j = 0; j < n; j++) p[j] = j * 2;
      return [Array.from(o).length, 0 in Array.from(o), sum(Array.from(p).join()), sum(Array.from(p, function (x, ix) { return x + ix; }).join()), Array.from(str).length, sum(Array.from(seq(n)).join())];
    });
  });
  t('spread reads holes through the prototype', function () {
    Array.prototype[1] = 'P';
    try { return [[...[0, , 2]], [...new Array(3)], Array.from([0, , 2]), Array.from({ length: 3, 0: 'z' })]; } finally { delete Array.prototype[1]; }
  });
  t('spread with an overridden iterator', function () {
    var log = [], a = [1, 2, 3], orig = Array.prototype[Symbol.iterator];
    Array.prototype[Symbol.iterator] = function () { log.push('it'); return orig.call(this); };
    try { var r = [...a]; } finally { Array.prototype[Symbol.iterator] = orig; }
    return [r, log.join()];
  });
  t('spread with a getter that changes the array', function () {
    var a = [1, 2, 3, 4]; Object.defineProperty(a, 2, { get: function () { a.length = 1; return 'g'; } });
    return [[...a], a.length];
  });
  t('Array.from with a throwing getter', function () {
    var log = [], o = { length: 40 };
    for (var j = 0; j < 40; j++) (function (j) { Object.defineProperty(o, j, { get: function () { log.push(j); if (j === 35) throw new RangeError('at ' + j); return j; } }); })(j);
    try { Array.from(o); } catch (e) { return [e.name, e.message, log.length, log[log.length - 1]]; }
  });
  t('Array.from with a throwing mapper', function () {
    var log = []; try { Array.from({ length: 40 }, function (v, ix) { log.push(ix); if (ix === 33) throw new TypeError('map ' + ix); return ix; }); } catch (e) { return [e.name, e.message, log.length]; }
  });
  t('Array.from with a proxy array-like', function () {
    var log = []; var p = new Proxy({ length: 5, 0: 'a', 2: 'c' }, { get: function (tg, k) { log.push(String(k)); return tg[k]; } });
    return [Array.from(p), log.join(',')];
  });
  t('Array.from length coercion', function () {
    var out = [], lens = ['3', -1, 1.9, NaN, { valueOf: function () { return 2; } }, 2 ** 53, undefined];
    lens.forEach(function (l) { try { out.push(Array.from({ length: l, 0: 'a' }).length); } catch (e) { out.push(e.name + ':' + e.message); } });
    return out;
  });
  t('Array.from with this as a constructor', function () {
    function C() { this.made = true; } var r = Array.from.call(C, { length: 3, 0: 1, 1: 2, 2: 3 });
    return [r.made, r.length, r[2]];
  });
  // A global replace with fewer than one chunk of results, and across it.
  [0, 1, 2, 30, 31, 32, 33, 34, 64, 65].forEach(function (n) {
    var s = 'a'.repeat(n) + 'b', t255 = 'c'.repeat(255);
    t('replace results ' + n, function () {
      return [s.replace(/a/g, ''), s.replace(/a/g, 'x'), sum(s.replace(/a/g, t255)), sum(s.replace(/a/g, function (m, off) { return off; })), s.replaceAll('a', function () { return 'q'; }), s.replace(/a/gy, 'y'), s.replace(/(a)/g, '$1$1').length];
    });
  });
  return LOG.join('\n');
}
