function invoke(i) {
  t('repeat small', function () { return ['x'.repeat(0), 'x'.repeat(1), 'ab'.repeat(3), ''.repeat(5), ''.repeat(1 << 20), '\u4e2d'.repeat(3), '\ud83d\ude00'.repeat(2)]; });
  t('repeat negative', function () { return 'x'.repeat(-1); });
  t('repeat infinity', function () { return 'x'.repeat(Infinity); });
  t('repeat fraction', function () { return ['x'.repeat(2.9), 'x'.repeat('3'), 'x'.repeat(NaN)]; });
  [1, 63, 64, 65, 2047, 2048, 2049, 100000].forEach(function (n) { t('repeat ' + n, function () { return [sum('ab'.repeat(n)), sum('\u4e2d'.repeat(n)), sum('a'.repeat(n) + '\u4e2d')]; }); });
  t('pad', function () { return ['abc'.padStart(6), 'abc'.padStart(6, '12'), 'abc'.padEnd(8, '12'), 'abc'.padStart(2), 'abc'.padStart(5, ''), '\u4e2d'.padEnd(4, 'ab'), sum('a'.padStart(5000, 'xyz')), sum('a'.padEnd(5000, '\u4e2d'))]; });
  t('concat and plus', function () { return ['a'.concat('b', 1, null), 'a' + 1 + undefined, sum('a'.repeat(2047) + 'b'.repeat(2049)), sum('a'.concat('\u4e2d'.repeat(2048)))]; });
  t('slice and substring', function () { return ['abcdef'.slice(-3), 'abcdef'.slice(2, -1), 'abcdef'.substring(4, 1), 'abcdef'.substr(-2, 1), sum('a'.repeat(5000).slice(1, 4999)), ''.slice(0)]; });
  t('case', function () { return ['aBc\u00df'.toUpperCase(), 'ABC\u0130'.toLowerCase(), sum('ab'.repeat(3000).toUpperCase()), '\u4e2d'.toUpperCase(), 'i'.toLocaleUpperCase()]; });
  t('trim', function () { return ['  a b  '.trim(), '\u00a0a\ufeff'.trim(), '\n\t'.trim(), sum(' '.repeat(3000) + 'a' + ' '.repeat(3000)).length]; });
  t('join dense', function () { return [[1, 2, 3].join(), [1, 2, 3].join('--'), [].join(), [null, undefined, 1].join(), [[1, 2], [3]].join(';'), ['\u4e2d', 'a'].join('\u4e2e')]; });
  t('join sizes', function () { return [1, 63, 64, 65, 2047, 2048, 2049, 100000].map(function (n) { return sum(Array(n).fill('ab').join(',')); }); });
  t('join holes and array-likes', function () { return [[, 1, , 2].join('|'), Array.prototype.join.call({ length: 3, 0: 'a', 2: 'c' }, '+'), Array.prototype.join.call('abc', '.'), Array.prototype.join.call({ length: 0 }), Array.prototype.join.call({ length: 5 }, 'x')]; });
  t('join getters', function () { var n = 0, o = { length: 3, get 0() { return 'g' + n++; }, get 1() { return 'g' + n++; }, get 2() { return 'g' + n++; } }; return Array.prototype.join.call(o, '-') + ' ' + n; });
  t('toString and template', function () { return [String([1, [2, 3]]), `${[1, 2]}x${{}}`, String(Symbol('s')), (123.5).toString(2), (255).toString(16), (-255).toString(36)]; });
  t('fromCharCode and codePoint', function () { return [String.fromCharCode(65, 0x4e2d, 0xd83d, 0xde00), String.fromCodePoint(0x1f600, 97), 'a\ud83d\ude00'.codePointAt(1), 'a\ud83d\ude00'.at(-1), [...'a\ud83d\ude00'].length]; });
  return LOG.join('\n');
}
