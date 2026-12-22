function invoke(i) {
  var ok = ['0', '-0', '1e3', '-1.5E-2', '123456789012345678901234567890', '1e400', '"a"', '""', '"\\u00e9\\ud83d\\ude00"', '"\\ud83d"', '"\\n\\t\\"\\\\\\/"', 'true', 'false', 'null', '[]', '{}', '[1,2,3]', '{"a":1,"b":[true,null]}',
    ' \n\t[ 1 , 2 ]\r\n', '{"a":{"b":{"c":[[[]]]}}}', '{"a":1,"a":2}', '{"__proto__":{"x":1}}', '{"":1}', '[1,[2,[3,[4,[5]]]]]', '"\u4e2d\u6587"', '[-1,0,1,1.0,1.5e2]', '{"1":1,"0":0,"b":2,"a":1}'];
  ok.forEach(function (s) { t('parse ' + s, function () { var v = JSON.parse(s); return [v, typeof v, Object.keys(Object(v)), Object.getPrototypeOf(Object(v)) === Object.prototype]; }); });
  var bad = ['', ' ', '{', '[', '[1,]', '{"a":}', '{"a" 1}', '{a:1}', "{'a':1}", '[1 2]', 'tru', 'nul', '01', '1.', '.5', '+1', '-', '"abc', '"\\x"', '"\\u12"', '"\n"', '[1]x', '{"a":1}}', '\u00a0 1', 'undefined', 'NaN', 'Infinity', '[1,2,', '"\\ud83d\\u"'];
  bad.forEach(function (s) { t('bad ' + JSON.stringify(s), function () { return JSON.parse(s); }); });
  t('reviver order', function () { var log = []; JSON.parse('{"a":[1,{"b":2}],"c":3}', function (k, v) { log.push(k); return v; }); return log; });
  t('reviver rewrite', function () { return JSON.parse('{"a":1,"b":[2,3]}', function (k, v) { return typeof v === 'number' ? v * 2 : v; }); });
  t('reviver delete', function () { return JSON.parse('{"a":1,"b":2}', function (k, v) { return k === 'a' ? undefined : v; }); });
  t('reviver this', function () { var seen = []; JSON.parse('{"a":{"b":1}}', function (k, v) { seen.push(k + ':' + Object.keys(this)); return v; }); return seen; });
  t('rawJSON passthrough', function () { return typeof JSON.rawJSON; });
  t('non-string input', function () { return [JSON.parse(1), JSON.parse(null), JSON.parse(true), JSON.parse([1]), JSON.parse({ toString: function () { return '[2]'; } })]; });
  t('symbol input', function () { return JSON.parse(Symbol('x')); });
  t('long arrays', function () { return [1, 63, 64, 65, 2047, 2048, 2049, 20000].map(function (n) { var s = '[' + Array(n).fill('1').join(',') + ']'; return sum(JSON.stringify(JSON.parse(s))); }); });
  t('long objects', function () { var parts = []; for (var k = 0; k < 3000; k++) parts.push('"k' + k + '":' + k); var v = JSON.parse('{' + parts.join(',') + '}'); return [Object.keys(v).length, v.k0, v.k2999, sum(JSON.stringify(v))]; });
  t('long strings', function () { return [sum(JSON.parse('"' + 'a'.repeat(5000) + '"')), sum(JSON.parse('"' + '\\u4e2d'.repeat(3000) + '"')), sum(JSON.parse('"' + 'a\\n'.repeat(2049) + '"'))]; });
  t('deep nesting', function () { var d = 500; return sum(JSON.stringify(JSON.parse('['.repeat(d) + ']'.repeat(d)))); });
  t('stringify roundtrip', function () { var v = { a: [1, 'x', null, true, { b: 1.5 }], c: '\u4e2d\ud83d\ude00', d: '\u2028\u2029' }; return [JSON.stringify(v), JSON.stringify(JSON.parse(JSON.stringify(v))) === JSON.stringify(v)]; });
  t('stringify specials', function () { return [JSON.stringify(undefined), JSON.stringify(function () {}), JSON.stringify([undefined, function () {}, Symbol('s')]), JSON.stringify({ a: undefined, b: NaN, c: -0, d: Infinity }), JSON.stringify('\ud83d'), JSON.stringify({ toJSON: function () { return 7; } }), JSON.stringify([1, [2]], null, 2), JSON.stringify({ a: 1, b: 2 }, ['b'])]; });
  t('stringify bigint', function () { return JSON.stringify({ a: 1n }); });
  t('stringify cycle', function () { var a = {}; a.a = a; return JSON.stringify(a); });
  t('stringify replacer', function () { return JSON.stringify({ a: 1, b: [1, 2], c: 'x' }, function (k, v) { return typeof v === 'number' ? v + 1 : v; }); });
  return LOG.join('\n');
}
