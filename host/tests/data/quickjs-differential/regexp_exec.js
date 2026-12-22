function invoke(i) {
  var wide = '中', sur = '😀';
  t('exec', function () { var r = /(a+)(b)?/.exec('xaab'); return [r[0], r[1], r[2], r.index, r.length]; });
  t('flags', function () { return ['aAa'.match(/a/gi), 'ab\nab'.match(/^ab$/gm), 'a\nb'.match(/a.b/s), sur.match(/./u), sur.match(/./), 'xay'.match(/(?<l>a)/).groups.l, 'aa'.match(/a/y)]; });
  t('sticky and lastIndex', function () { var r = /a/y; r.lastIndex = 1; var s = 'aab', a = r.test(s), li = r.lastIndex; r.lastIndex = 2; return [a, li, r.test(s), r.lastIndex]; });
  t('global exec loop', function () { var r = /a(?:a{0,3}b)?/g, s = 'aaab' + 'a'.repeat(50) + 'ab', m, out = []; while ((m = r.exec(s))) out.push(m.index + ':' + m[0].length); return out; });
  t('replace with empty replacement', function () { return ['abcabc'.replace(/b/g, ''), 'abcabc'.replace(/b/, ''), 'aaa'.replace(/a*/g, ''), 'abc'.replace(/(?:)/g, ''), sum(('ab'.repeat(5000)).replace(/a/g, '')), 'a😀b'.replace(/(?:)/gu, ''), sur.repeat(3).replace(/\ud83d/g, '')]; });
  t('replace with a replacement', function () { return ['abcabc'.replace(/b/g, 'X'), 'abc'.replace(/(?:)/g, '-'), 'aaa'.replace(/a*/g, 'x'), 'abc'.replace(/(b)/, '[$1]'), 'abc'.replace(/b/, function (m, p, s) { return m + p + s; }), sum('ab'.repeat(4000).replace(/a/g, 'cc'))]; });
  t('match and matchAll', function () { return ['a1b22c333'.match(/\d+/g), Array.from('a1b22'.matchAll(/\d+/g), function (m) { return m.index + m[0]; }), 'abc'.match(/z/g), 'abc'.match(/(?:)/g), 'aaa'.match(/a*?/g).length]; });
  t('split', function () { return ['a,b,,c'.split(/,/), 'abc'.split(/(?:)/), 'a1b2c3'.split(/(\d)/), 'abc'.split(/b/, 1), ''.split(/a/), ''.split(/(?:)/), sum('a,'.repeat(5000).split(/,/).join('')), sur.split(/(?:)/u).length]; });
  t('search', function () { return ['abc'.search(/c/), 'abc'.search(/z/), 'abc'.search(/(?:)/)]; });
  t('many matches', function () { var s = 'a'.repeat(5000); return [s.match(/a/g).length, s.replace(/a/g, 'bb').length, s.split(/a/).length, Array.from(s.matchAll(/a/g)).length, s.replace(/a/g, '').length]; });
  t('backtracking', function () { return [/(a+)+b/.test('a'.repeat(20) + 'b'), /(a|ab)(c|bcd)(d*)/.exec('abcd').join(), /(?=(a+))a*b\1/.exec('baaabac').join(), /(.*?)a(?!(a+)b\2c)\2(.*)/.exec('baaabaac').join()]; });
  t('lookbehind', function () { return [/(?<=(\d+)(\d+))$/.exec('1053').join(), /(?<=\1(a))b/.exec('aab').join(), /(?<!a)b/.test('ab'), /(?<=\$)\d+(\.\d*)?/.exec('cost $10.50')[0]]; });
  // back-references: the compare is a chunk of 2048 characters at a time
  [1, 7, 8, 9, 2047, 2048, 2049, 4095, 4096, 4097].forEach(function (n) {
    var a = 'a'.repeat(n), w = wide.repeat(n), sr = sur.repeat(n);
    t('back-reference ' + n, function () {
      return [new RegExp('^(a+)\\1$').test(a + a), new RegExp('^(a+)\\1$').test(a + a + 'a'), new RegExp('^(a*)\\1b').test(a + a + 'c'), /(中+)\1/.exec(w + w + 'x')[0].length, /^(?<x>a+)\k<x>b/.test(a + a + 'b'),
        /(a+)\1/i.test(a + a.toUpperCase()), new RegExp('^(' + sur + '+)\\1$', 'u').test(sr + sr), new RegExp('^(' + sur + '+)\\1$').test(sr + sr + sur), (function () { var r = /(?<=\1(a+))b/y; r.lastIndex = 2 * n; return r.test(a + a + 'b'); })(), /^(a+)b\1/.test(a + 'b' + a.slice(1))];
    });
  });
  t('back-reference to a group that did not take part', function () { return [/(a)|b\1/.exec('b').join(), /(?:(a)|b)\1/.exec('b'), /\1(a)/.exec('a').join(), /(a*)*\1/.exec('aa').join()]; });
  t('back-reference mismatches', function () { return [/(a+)\1/.test('aab'), /(a+)\1/.test('a'), /(\w+) \1/.test('hello hello'), /(\w+) \1/.test('hello world'), /(["']).*?\1/.exec('say "hi" now')[0]]; });
  t('case insensitive back-reference', function () { return [/(\w+) \1/i.test('Hello hello'), /(é+)\1/i.test('éÉ'), /(k+)\1/iu.test('kK')]; });
  t('long matches', function () { var s = 'ab'.repeat(3000); return [/(?:ab)+/.exec(s)[0].length, /(ab)+$/.exec(s)[0].length, /(?:a|b)*$/.exec(s)[0].length, /^(?:ab)*?$/.test(s), /a.*?b$/.exec(s)[0].length]; });
  t('quantified groups and ranges', function () { return [/a{2,4}/.exec('aaaaa')[0], /(?:ab){2}/.exec('ababab')[0], /[a-c]{3}/.exec('xabcx')[0], /\d{1,3}?/.exec('1234')[0], /x*/.exec('yyy')[0].length]; });
  t('replace special cases', function () { return ['a.b.c'.replace(/\./g, '$$'), 'abc'.replace(/(?<n>b)/, '[$<n>]'), 'abc'.replace(/b/, "$`|$'"), 'abcabc'.replaceAll(/b/g, '$&$&')]; });
  return LOG.join('\n');
}
