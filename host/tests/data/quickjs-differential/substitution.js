function invoke(i) {
  var long = function (n, c) { return c.repeat(n); };
  t('simple patterns', function () { return ['abc'.replace(/(b)/, '[$1]'), 'abc'.replace(/(b)/, '$&$&'), 'abc'.replace(/(b)/, '$`'), 'abc'.replace(/(b)/, "$'"), 'abc'.replace(/(b)/, '$$'), 'abc'.replace(/(b)/, '$0'), 'abc'.replace(/(b)/, '$2'), 'abc'.replace(/(b)/, '$')]; });
  t('last character', function () { return ['abc'.replace(/b/, 'x$'), 'abc'.replace(/b/, '$'), 'abc'.replace(/b/, '$$'), 'abc'.replace('b', '$&$'), 'abc'.replace(/(?<n>b)/, '$<'), 'abc'.replace(/(?<n>b)/, '<$')]; });
  t('two digit references', function () { var r = /(a)(b)(c)(d)(e)(f)(g)(h)(i)(j)(k)/; return ['abcdefghijk'.replace(r, '$10-$11-$12-$01-$1'), 'abcdefghijk'.replace(r, '$001'), 'abcdefghi'.replace(/(a)(b)(c)(d)(e)(f)(g)(h)(i)/, '$10')]; });
  t('named groups', function () { return ['ab'.replace(/(?<x>a)(?<y>b)/, '$<y>$<x>'), 'ab'.replace(/(?<x>a)(?<y>b)/, '$<z>|'), 'ab'.replace(/(?<x>a)(?<y>b)/, '$<x'), 'ab'.replace(/(?<x>a)(?<y>b)/, '$<>'), 'ab'.replace(/(a)(b)/, '$<x>'), 'ab'.replace(/(?<x>a)/, '$<x>$<x>$<x>')]; });
  t('named groups on a custom exec', function () {
    var rx = /a/; rx.exec = function () { return { index: 0, 0: 'a', length: 1, groups: { g: 'G', n: 5, o: { toString: function () { return 'O'; } }, u: undefined } }; };
    return ['abc'.replace(rx, '[$<g>][$<n>][$<o>][$<u>][$<none>]')];
  });
  t('unterminated and nested', function () { return ['x'.replace(/(?<a>x)/, '$<'.repeat(50)), 'x'.replace(/(?<a>x)/, '$<a'.repeat(50)), 'x'.replace(/(?<a>x)/, '$<$<a>>'), 'x'.replace(/(?<a>x)/, '$<a>>'), 'x'.replace(/(?<a>x)/, '$<<a>')]; });
  // replacement patterns whose literal text or expansion crosses the 4096-character chunk
  [1, 2047, 2048, 2049, 4095, 4096, 4097, 8191, 8192, 8193].forEach(function (n) {
    var lit = long(n, 'z'), ws = long(n, '中'), subj = 'ab' + long(n, 'c') + 'de';
    t('long text ' + n, function () {
      return [sum(subj.replace(/b/, lit)), sum(subj.replace(/b/, lit + '$&' + lit)), sum(subj.replace(/b/, '$`')), sum(subj.replace(/b/, "$'")), sum(subj.replace(/b/, '$`|$&|$\'')), sum(subj.replace(/(b)/g, '$1' + lit)),
        sum(subj.replace('b', ws)), sum(('x' + ws).replace(/x/, '$&' + lit)), sum(subj.replace(/c/g, '$&$&').slice(0, 5000)), sum(subj.replace(new RegExp('(?<n>' + long(n, 'c') + ')'), '[$<n>]'))];
    });
  });
  t('wide and mixed', function () { var w = '中'.repeat(5000); return [sum((w + 'a' + w).replace(/a/, '$`' + w)), sum(('a' + w).replace(/a/, "$'$'")), sum((w + 'a').replace(/a/, '$`')), sum(('😀' + 'b').replace(/b/, '$`$`')), sum('a'.replace(/a/, w + '$&' + 'x'))]; });
  t('many matches', function () { var s = 'a'.repeat(3000); return [sum(s.replace(/a/g, '$&b')), sum(s.replace(/a/g, '$`')).slice(0, 20), s.replace(/a/g, '$1').length, s.replace(/(a)/g, '$1$1').length, s.replace(/a/g, '$$').length, sum(s.replace(/(?<g>a)/g, '[$<g>]'))]; });
  t('replace with a string pattern', function () { return ['abcabc'.replace('b', '$&$&'), 'abcabc'.replaceAll('b', "$'"), 'abcabc'.replaceAll('b', '$`'), 'abc'.replace('b', '$1'), 'abc'.replaceAll('', '$&-')]; });
  t('replacement is a function', function () { return ['abc'.replace(/b/, function () { return '$&'; }), 'abc'.replace(/(?<n>b)/, function (m, p, off, s, g) { return g.n + off; })]; });
  t('replacement is coerced', function () { return ['abc'.replace(/b/, 12), 'abc'.replace(/b/, { toString: function () { return '$&$&'; } }), 'abc'.replace(/b/, null), 'abc'.replace(/b/)]; });
  t('capture that is not a string', function () {
    var rx = /a/; rx.exec = function () { return { index: 0, 0: 'a', 1: 7, 2: { toString: function () { return 'S'; } }, 3: undefined, length: 4 }; };
    return ['abc'.replace(rx, '[$1][$2][$3]')];
  });
  t('capture that throws', function () {
    var rx = /a/; rx.exec = function () { return { index: 0, 0: 'a', 1: { toString: function () { throw new RangeError('boom'); } }, length: 2 }; };
    return 'abc'.replace(rx, '[$1]');
  });
  t('long named group name', function () { var nm = long(3000, 'n'); var o = {}; o[nm] = 'V'; var rx = /a/; rx.exec = function () { return { index: 0, 0: 'a', length: 1, groups: o }; }; return ['abc'.replace(rx, '<$<' + nm + '>>'), 'abc'.replace(rx, '$<' + nm)]; });
  t('rope values', function () { var rx = /a/; var r = 'x'.repeat(2000) + 'y'; rx.exec = function () { return { index: 0, 0: 'a', 1: r + r, length: 2 }; }; return [sum('abc'.replace(rx, '$1'))]; });
  // A custom exec keeps a WeakRef to each result; the replacer asks whether the previous one is alive (replace holds every
  // result until the output is built).
  t('weak references to the results', function () {
    var refs = [], k = 0, log = [], rx = /a/g;
    rx.exec = function () { if (k >= 4) { k = 0; return null; } var r = { 0: 'a', length: 1, index: k++ }; refs.push(new WeakRef(r)); return r; };
    var out = 'aaaa'.replace(rx, function (m, pos) { log.push(pos + ':' + (pos > 0 ? (refs[pos - 1].deref() === undefined ? 'gone' : 'alive') : '-')); return 'x'; });
    return [out, log.join(',')];
  });
  return LOG.join('\n');
}
