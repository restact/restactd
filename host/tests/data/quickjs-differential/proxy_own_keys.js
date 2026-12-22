function invoke(i) {
  function keysOf(n) { var a = []; for (var k = 0; k < n; k++) a.push('k' + k); return a; }
  function prox(target, keys) { return new Proxy(target, { ownKeys: function () { return keys; } }); }
  t('plain ownKeys', function () { return [Reflect.ownKeys(prox({}, ['a', 'b'])), Object.keys(prox({ a: 1, b: 2 }, ['a', 'b'])), Reflect.ownKeys(prox({}, [])), Reflect.ownKeys(new Proxy({ x: 1 }, {}))]; });
  t('symbols and mixed', function () { var s = Symbol('s'); return [Reflect.ownKeys(prox({}, ['a', s, 'b'])).length, Reflect.ownKeys(prox({}, [s]))[0] === s, Object.getOwnPropertySymbols(prox({}, [s, 'a'])).length]; });
  t('duplicate keys', function () { var r = []; [['a', 'a'], ['a', 'b', 'a'], ['a', 'b', 'c', 'b']].forEach(function (k) { try { Reflect.ownKeys(prox({}, k)); r.push('ok'); } catch (e) { r.push(e.name + ': ' + e.message); } }); return r; });
  t('wrong element kinds', function () { var r = []; [[1], [{}], [null], [undefined], ['a', 2]].forEach(function (k) { try { Reflect.ownKeys(prox({}, k)); r.push('ok'); } catch (e) { r.push(e.name + ': ' + e.message); } }); return r; });
  t('not an object', function () { var r = []; [undefined, null, 1, 'a'].forEach(function (k) { try { Reflect.ownKeys(new Proxy({}, { ownKeys: function () { return k; } })); r.push('ok'); } catch (e) { r.push(e.name + ': ' + e.message); } }); return r; });
  t('non-configurable target property', function () { var tg = {}; Object.defineProperty(tg, 'a', { value: 1, configurable: false }); var r = []; [['a'], ['b'], ['a', 'b'], []].forEach(function (k) { try { r.push(Reflect.ownKeys(prox(tg, k)).join()); } catch (e) { r.push(e.name + ': ' + e.message); } }); return r; });
  t('non-extensible target', function () { var tg = Object.preventExtensions({ a: 1, b: 2 }); var r = []; [['a', 'b'], ['b', 'a'], ['a'], ['a', 'b', 'c'], []].forEach(function (k) { try { r.push(Reflect.ownKeys(prox(tg, k)).join()); } catch (e) { r.push(e.name + ': ' + e.message); } }); return r; });
  t('revoked while checked', function () { var rv = Proxy.revocable({}, { ownKeys: function () { rv.revoke(); return ['a']; } }); try { return Reflect.ownKeys(rv.proxy); } catch (e) { return e.name; } });
  t('ownKeys throws', function () { try { Reflect.ownKeys(new Proxy({}, { ownKeys: function () { throw new RangeError('boom'); } })); } catch (e) { return e.name + ' ' + e.message; } });
  // the comparisons are charged a window of 2,048 at a time: n keys make n*(n-1)/2 of them
  [1, 2, 31, 32, 33, 63, 64, 65, 70, 100, 2049].forEach(function (n) {
    var ks = keysOf(n);
    t('distinct keys ' + n, function () { var p = prox({}, ks), r = Reflect.ownKeys(p); return [r.length, sum(r.join()), Object.keys(p).length, Object.getOwnPropertyNames(p).length]; });
  });
  [1, 2, 63, 64, 65, 70, 150, 300].forEach(function (n) {
    var ks = keysOf(n), tg = {};
    ks.forEach(function (k) { tg[k] = 1; });
    t('non-extensible target of ' + n, function () {
      var frozen = Object.preventExtensions(Object.assign({}, tg)), p = prox(frozen, ks), r = Reflect.ownKeys(p), extra = [];
      try { Reflect.ownKeys(prox(frozen, ks.concat(['extra']))); } catch (e) { extra.push(e.name + ': ' + e.message); }
      try { Reflect.ownKeys(prox(frozen, ks.slice(1))); } catch (e) { extra.push(e.name + ': ' + e.message); }
      return [r.length, sum(r.join()), extra];
    });
    t('non-configurable target of ' + n, function () {
      var nc = {}; ks.forEach(function (k) { Object.defineProperty(nc, k, { value: 1, configurable: false, enumerable: true }); });
      var r = [Reflect.ownKeys(prox(nc, ks)).length], e1;
      try { Reflect.ownKeys(prox(nc, ks.slice(0, -1))); } catch (e) { e1 = e.message; }
      return r.concat([e1]);
    });
    t('duplicate at the end of ' + n, function () { try { Reflect.ownKeys(prox({}, ks.concat([ks[n - 1]]))); } catch (e) { return e.name + ': ' + e.message; } });
  });
  t('Object.keys through a proxy', function () { var tg = { a: 1, b: 2 }, p = new Proxy(tg, { ownKeys: function () { return ['b', 'a', 'c']; } }); return [Object.keys(p), Object.entries(p), JSON.stringify(p), Object.assign({}, p), (function () { var r = []; for (var k in p) r.push(k); return r; })()]; });
  t('ownKeys result is an array-like', function () { return [Reflect.ownKeys(prox({}, { length: 2, 0: 'a', 1: 'b' })), Reflect.ownKeys(prox({}, new Proxy(['x', 'y'], {})))]; });
  t('large result of a keys function', function () { var ks = keysOf(3000), p = prox({}, ks); var s = 0; for (var k in p) s++; return [Reflect.ownKeys(p).length, Object.getOwnPropertyNames(p).length, s]; });
  return LOG.join('\n');
}
