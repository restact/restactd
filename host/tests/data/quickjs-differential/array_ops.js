function invoke(i) {
  function seq(n) { var a = []; for (var k = 0; k < n; k++) a.push((k * 7 + 3) % 11); return a; }
  function like(a) { var o = { length: a.length }; for (var k = 0; k < a.length; k++) if (k in a) o[k] = a[k]; return o; }
  var dense = [5, 1, 4, 2, 3], sparse = [1, , 3, , 5], withUndef = [3, undefined, 1, , 2];
  [['dense', dense], ['sparse', sparse], ['undef', withUndef], ['empty', []], ['one', [7]]].forEach(function (c) {
    [['copyWithin', [1, 0]], ['copyWithin', [0, 2]], ['copyWithin', [-2, 0, 3]], ['reverse', []], ['splice', [1, 2]], ['splice', [1, 0, 'x', 'y']], ['splice', [-1]], ['splice', []],
     ['fill', [0]], ['fill', [9, 1, 3]], ['sort', []], ['sort', [function (a, b) { return b - a; }]], ['join', ['-']], ['indexOf', [undefined]], ['lastIndexOf', [3]], ['includes', [undefined]],
     ['slice', [1, 3]], ['at', [-1]], ['flat', []], ['push', [1]], ['unshift', [0]], ['shift', []], ['pop', []]].forEach(function (op) {
      t(c[0] + ' ' + op[0] + ' ' + show(op[1].map(String)), function () {
        var a = c[1].slice(), r = Array.prototype[op[0]].apply(a, op[1]);
        return [r === a ? 'self' : r, a, Object.keys(a)];
      });
      t(c[0] + ' like ' + op[0] + ' ' + show(op[1].map(String)), function () {
        var o = like(c[1]), r = Array.prototype[op[0]].apply(o, op[1]);
        return [r === o ? 'self' : r, o];
      });
    });
  });
  [0, 1, 2, 63, 64, 65, 2047, 2048, 2049, 4097].forEach(function (n) {
    t('size ' + n, function () {
      var a = seq(n), b = seq(n), c = seq(n), d = seq(n), e = seq(n);
      return [sum(a.copyWithin(1, 0).join()), sum(b.reverse().join()), sum(c.splice(1, 3).join() + '|' + c.join()), sum(d.sort().join()), sum(e.fill(9, 2).join()),
        seq(n).indexOf(5, 3), seq(n).lastIndexOf(5), seq(n).includes(11), sum(like(seq(n)).length + Array.prototype.slice.call(like(seq(n)), 1).join())];
    });
  });
  t('copyWithin overlap', function () { var a = seq(5000); return [sum(a.copyWithin(10, 0, 4000).join()), sum(seq(5000).copyWithin(0, 10).join())]; });
  t('splice array-like length', function () { var o = { length: 5, 0: 'a', 1: 'b', 2: 'c', 3: 'd', 4: 'e' }; var r = Array.prototype.splice.call(o, 1, 2, 'X'); return [r, o]; });
  t('copyWithin getters and proxies', function () {
    var log = [], p = new Proxy({ length: 4, 0: 'a', 1: 'b', 2: 'c', 3: 'd' }, { get: function (t2, k) { log.push('get ' + String(k)); return t2[k]; }, set: function (t2, k, v) { log.push('set ' + String(k)); t2[k] = v; return true; } });
    Array.prototype.copyWithin.call(p, 0, 2);
    return log;
  });
  t('reverse thrower', function () { var o = { length: 3, get 0() { throw new Error('boom'); } }; return Array.prototype.reverse.call(o); });
  t('sort stability and order', function () { return [[3, 20, 100, 1].sort(), [3, 20, 100, 1].sort(function (a, b) { return a - b; }), ['b', undefined, 'a', , 'c'].sort(), [{ k: 1, v: 'a' }, { k: 0, v: 'b' }, { k: 1, v: 'c' }, { k: 0, v: 'd' }].sort(function (x, y) { return x.k - y.k; }).map(function (x) { return x.v; })]; });
  t('sort strings', function () { var s = 'a'.repeat(5000); return [[s + 'b', s + 'a', s, 'b'].sort().map(function (x) { return x.length + x[x.length - 1]; }), Array(8).fill(s).sort().length, ['\u4e2d', 'z', 'a\u4e2d', 'a'].sort(), ['\ud83d\ude00', '\uffff', 'a'].sort().map(function (x) { return x.charCodeAt(0); })]; });
  t('sort comparator throws', function () { return [3, 2, 1].sort(function () { throw new RangeError('cmp'); }); });
  t('sort array-like', function () { var o = { length: 4, 0: 'd', 1: 'c', 3: 'a' }; Array.prototype.sort.call(o); return o; });
  t('indexOf on array-likes', function () { return [Array.prototype.indexOf.call({ length: 3, 0: 'a', 1: 'b', 2: 'b' }, 'b'), Array.prototype.lastIndexOf.call({ length: 3, 0: 'a', 1: 'b', 2: 'b' }, 'b'), Array.prototype.includes.call('abc', 'c'), [NaN].indexOf(NaN), [NaN].includes(NaN), [0].indexOf(-0)]; });
  return LOG.join('\n');
}
