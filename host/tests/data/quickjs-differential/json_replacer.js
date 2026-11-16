function invoke(i) {
  var o = { a: 1, b: { a: 2, c: [1, 2, { a: 3, d: 4 }] }, c: 'x', d: null, 1: 'one', 2: 'two' };
  t('array replacers', function () { return [JSON.stringify(o, ['a']), JSON.stringify(o, ['a', 'b']), JSON.stringify(o, ['b', 'a']), JSON.stringify(o, ['a', 'a', 'a']), JSON.stringify(o, []), JSON.stringify(o, ['z']), JSON.stringify(o, [1, 2]), JSON.stringify(o, ['a'], 2)]; });
  t('replacer element kinds', function () { return [JSON.stringify(o, [new String('a'), new Number(1), 'c']), JSON.stringify(o, [{}, [], null, undefined, true, 'a']), JSON.stringify(o, [Symbol('a'), 'a']), JSON.stringify(o, ['a', 2, 1])]; });
  t('replacer array with holes', function () { return [JSON.stringify(o, ['a', , 'c']), JSON.stringify(o, Object.assign([], { 0: 'a', 5: 'c' })), JSON.stringify(o, new Array(1000).fill(null).concat(['a']))]; });
  t('replacer that is not an array', function () { return [JSON.stringify(o, null), JSON.stringify(o, {}), JSON.stringify(o, 'a'), JSON.stringify(o, function (k, v) { return typeof v === 'number' ? v + 1 : v; })]; });
  t('replacer array proxy and getters', function () {
    var log = [], p = new Proxy(['a', 'b'], { get: function (t2, k) { log.push(String(k)); return t2[k]; } });
    var g = ['a']; Object.defineProperty(g, 1, { get: function () { return 'b'; }, enumerable: true });
    return [JSON.stringify(o, p), log.join(), JSON.stringify(o, g)];
  });
  t('replacer array with a throwing getter', function () { var g = []; Object.defineProperty(g, 0, { get: function () { throw new RangeError('boom'); } }); return JSON.stringify(o, g); });
  // the builder polls every 32 elements; the list walk polls at each key
  [0, 1, 31, 32, 33, 64, 65, 1000, 2049].forEach(function (n) {
    var keys = [], obj = {};
    for (var k = 0; k < n; k++) { keys.push('k' + k); if (k % 3 == 0) obj['k' + k] = k; }
    t('list of ' + n, function () {
      var objs = []; for (var j = 0; j < 5; j++) objs.push(obj);
      return [sum(JSON.stringify(obj, keys)), sum(JSON.stringify(objs, keys)), sum(JSON.stringify(obj, keys, ' ')), sum(JSON.stringify(obj, keys.concat(keys))), sum(JSON.stringify({ a: obj }, keys.slice(0, 40).concat(['a']))), sum(JSON.stringify(obj, keys.concat([new String('k0'), 7])))];
    });
  });
  t('objects of many keys', function () {
    return [0, 1, 31, 32, 33, 64, 100, 2049].map(function (n) { var x = {}; for (var k = 0; k < n; k++) x['p' + k] = k; var s = JSON.stringify(x), s2 = JSON.stringify(x, null, 1); return n + ':' + sum(s) + ':' + sum(s2); });
  });
  t('objects with undefined members', function () { var x = {}; for (var k = 0; k < 100; k++) x['p' + k] = k % 2 ? undefined : (k % 3 ? function () {} : k); return [sum(JSON.stringify(x)), JSON.stringify({ a: undefined, b: function () {}, c: Symbol('s') })]; });
  t('sparse replacer array', function () { var a = new Array(5000); a[4999] = 'a'; a[3] = 'b'; return [JSON.stringify(o, a), JSON.stringify({ a: 1, b: 2 }, new Array(100000))]; });
  t('toJSON and nesting', function () { return [JSON.stringify({ a: { toJSON: function () { return { a: 9, z: 1 }; } } }, ['a']), JSON.stringify([{ a: 1, b: 2 }], ['a']), JSON.stringify({ a: [1, { a: 1, b: 1 }] }, ['a'])]; });
  t('stringify errors', function () { var c = {}; c.a = c; var r = []; try { JSON.stringify(c, ['a']); } catch (e) { r.push(e.name); } try { JSON.stringify({ a: 1n }, ['a']); } catch (e) { r.push(e.name); } return r; });
  t('big values', function () { var big = {}; for (var k = 0; k < 500; k++) big['key' + k] = 'v'.repeat(k); return [sum(JSON.stringify(big)), sum(JSON.stringify(big, Object.keys(big).slice(0, 250))), sum(JSON.stringify([big, big], null, 2))]; });
  return LOG.join('\n');
}
