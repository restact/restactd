function invoke(i) {
  var seq = function (n, v) { var a = []; for (var j = 0; j < n; j++) a.push(v === undefined ? j : v); return a; };
  var count = function () { return arguments.length; };
  // apply, Reflect.apply, Reflect.construct and a spread call build an argument list from an array or array-like.
  [0, 1, 2, 3, 31, 32, 33, 34, 1000, 10000, 60000, 65534, 65535].forEach(function (n) {
    t('argument list of ' + n, function () {
      var holes = new Array(n), dense = seq(n, 3), like = { length: n }, out = [];
      function F() { this.n = arguments.length; this.first = arguments[0]; }
      out.push(count.apply(null, holes), count.apply(null, dense), count.apply(null, like), Reflect.apply(count, null, holes), Reflect.apply(count, null, dense),
        Reflect.construct(F, holes).n, Reflect.construct(F, dense).first, new F(...holes).n, count(...holes), Reflect.apply(Math.max, null, dense), 0 in (function () { return arguments; }).apply(null, holes));
      return out;
    });
  });
  t('argument list over the limit', function () {
    var out = [];
    [65535, 65536, 65537, 2 ** 31].forEach(function (n) {
      try { out.push(count.apply(null, { length: n })); } catch (e) { out.push(e.name + ':' + e.message); }
      try { out.push(Reflect.construct(count, new Array(n)).constructor === count); } catch (e) { out.push(e.name + ':' + e.message); }
    });
    return out;
  });
  t('argument list reads holes through the prototype', function () {
    Array.prototype[2] = 'P'; Object.prototype[5] = 'O';
    try { return [(function () { return Array.prototype.slice.call(arguments); }).apply(null, new Array(6)), Reflect.apply(function () { return arguments[2]; }, null, new Array(3))]; }
    finally { delete Array.prototype[2]; delete Object.prototype[5]; }
  });
  t('argument list with a throwing getter', function () {
    var log = [], o = { length: 50 };
    for (var j = 0; j < 50; j++) (function (j) { Object.defineProperty(o, j, { get: function () { log.push(j); if (j === 40) throw new SyntaxError('at ' + j); return j; } }); })(j);
    var out = [];
    [function () { count.apply(null, o); }, function () { Reflect.apply(count, null, o); }, function () { Reflect.construct(count, o); }, function () { count(...Array.from({ length: 1 }), ...o); }].forEach(function (f) {
      log = []; try { f(); out.push('no throw'); } catch (e) { out.push(e.name + ':' + e.message + ':' + log.length); }
    });
    return out;
  });
  t('argument list from a proxy', function () {
    var log = []; var p = new Proxy({ length: 4, 1: 'b' }, { get: function (tg, k) { log.push(String(k)); return tg[k]; }, has: function (tg, k) { log.push('has ' + String(k)); return k in tg; } });
    return [count.apply(null, p), log.join(',')];
  });
  t('argument list from arguments and typed arrays', function () {
    function f() { return count.apply(null, arguments) + ':' + Reflect.apply(Math.max, null, arguments); }
    return [f(1, 2, 3), f.apply(null, new Uint8Array([4, 5, 6])), f.apply(null, 'ab'.split('')), count.apply(null, undefined), count.apply(null, null)];
  });
  t('argument list that is not an object', function () {
    var out = [];
    [1, 'ab', true, Symbol('s')].forEach(function (v) { try { out.push(count.apply(null, v)); } catch (e) { out.push(e.name + ':' + e.message); } try { out.push(Reflect.apply(count, null, v)); } catch (e) { out.push(e.name + ':' + e.message); } });
    return out;
  });
  t('construct with a new target', function () {
    function A() { this.nt = new.target === B; this.n = arguments.length; } function B() {}
    var r = Reflect.construct(A, new Array(40), B);
    return [r.nt, r.n, Object.getPrototypeOf(r) === B.prototype];
  });
  return LOG.join('\n');
}
