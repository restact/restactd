function invoke(i) {
  var wide = '\u4e2d\u6587', sur = '\ud83d\ude00', lone = '\ud83d';
  t('empty hay', function () { return ['', 'a', 'ab'].map(function (n) { return ''.indexOf(n) + ' ' + ''.lastIndexOf(n); }); });
  t('empty needle', function () { return ['abc'.indexOf(''), 'abc'.lastIndexOf(''), 'abc'.indexOf('', 2), 'abc'.indexOf('', 9), 'abc'.lastIndexOf('', 1)]; });
  t('one char', function () { return ['a'.indexOf('a'), 'a'.lastIndexOf('a'), 'a'.indexOf('b'), 'a'.includes('a')]; });
  t('positions', function () { return ['abcabc'.indexOf('c', -5), 'abcabc'.indexOf('c', 3), 'abcabc'.lastIndexOf('c', 4), 'abcabc'.lastIndexOf('c', -1), 'abcabc'.indexOf('a', NaN)]; });
  t('wide', function () { return [('x' + wide + wide).indexOf(wide), ('x' + wide + wide).lastIndexOf(wide), (wide + 'a').indexOf('a'), wide.includes('\u6587')]; });
  t('surrogates', function () { return [(sur + sur).indexOf(sur), (sur + sur).lastIndexOf(sur), (sur + sur).indexOf(lone), (sur + sur).indexOf('\ude00'), (lone + sur).indexOf(sur)]; });
  [63, 64, 65, 127, 128, 129, 2047, 2048, 2049, 4096].forEach(function (n) {
    var h = 'a'.repeat(n) + 'b', w = '\u4e2d'.repeat(n) + '\u4e2e';
    t('edge ' + n, function () {
      return [h.indexOf('b'), h.lastIndexOf('a'), h.indexOf('a'.repeat(Math.min(n, 64)) + 'b'), h.indexOf('a'.repeat(n) + 'c'), h.includes('ab'), h.startsWith('a'.repeat(n)), h.endsWith('ab'),
        w.indexOf('\u4e2e'), w.lastIndexOf('\u4e2d'), w.indexOf('\u4e2d'.repeat(Math.min(n, 64)) + '\u4e2e'), (h + w).indexOf(w)];
    });
  });
  t('mixed width', function () { return [('a'.repeat(3000) + '\u4e2d').indexOf('a\u4e2d'), ('\u4e2d' + 'a'.repeat(3000)).lastIndexOf('\u4e2da'), ('a'.repeat(100) + 'b').indexOf('\u0100')]; });
  t('split', function () {
    return ['a,b,,c'.split(','), 'abc'.split(''), ''.split(','), ''.split(''), 'abc'.split('abc'), 'aXXbXXc'.split('XX', 2), ('a'.repeat(2048) + ',' + 'b').split(',').map(function (x) { return x.length; }),
      ('ab'.repeat(2049)).split('ba').length, 'a'.repeat(5000).split('a'.repeat(64)).length, sur.split(''), (wide + ',' + wide).split(',')];
  });
  t('replace', function () {
    return ['abcabc'.replace('b', 'X'), 'abcabc'.replaceAll('b', 'X'), 'abc'.replaceAll('', '-'), 'abc'.replace('', '-'), 'aaa'.replaceAll('aa', 'b'), 'abc'.replace('b', '$&$&'),
      sum(('a'.repeat(2047) + 'b' + 'a'.repeat(2047)).replaceAll('b', 'cc')), sum('xy'.repeat(3000).replaceAll('yx', '--'))];
  });
  t('search and match', function () { return ['abc'.search('c'), 'aXbX'.match(/X/g), 'abc'.match('z'), 'a1b22'.match(/\d+/g), sum('ab'.repeat(5000)), sum(('ab'.repeat(5000)).split('b').join('c'))]; });
  t('compare', function () { return ['a'.localeCompare('b'), 'a' < 'b', 'ab' < 'a', 'a'.repeat(3000) < 'a'.repeat(3000) + 'b', 'a'.repeat(3000) == 'a'.repeat(3000), '\u4e2d' > 'z', 'a'.repeat(100) + '\u4e2d' > 'a'.repeat(100) + 'z']; });
  return LOG.join('\n');
}
