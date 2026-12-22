function invoke(i) {
  var cap = function (n) { return new RegExp('(a)'.repeat(n), 'g'); };
  // A global replace keeps every result until the output is built, then releases them: results with many participating captures.
  [0, 1, 2, 3, 31, 32, 33, 100, 254].forEach(function (n) {
    [0, 1, 2, 31, 32, 33, 65].forEach(function (k) {
      if (n === 0 && k > 1) return;
      var s = 'a'.repeat(n * k) + 'zz', re = cap(n);
      t('captures ' + n + ' results ' + k, function () {
        return [sum(s.replace(re, 'x')), sum(s.replace(re, '$1')), sum(s.replace(re, '[$&]')),
          sum(s.replace(re, function () { return arguments.length + ':' + arguments[0].length; })), re.lastIndex];
      });
    });
  });
  t('last and first captures', function () {
    var re = cap(254), s = 'a'.repeat(254 * 3);
    return [s.replace(re, '$1|$254|$255|$2'), s.replace(re, function (m) { return arguments[1] + arguments[254] + arguments[255] + typeof arguments[256]; })];
  });
  t('non participating captures', function () {
    var re = new RegExp('(a)|(b)|(c)'.repeat(1) + '(x)?'.repeat(60), 'g'), s = 'abc'.repeat(40);
    return [sum(s.replace(re, '[$1$2$3$4]')), sum(s.replace(re, function () { return Array.prototype.slice.call(arguments, 1, 6).join('.'); }))];
  });
  t('named groups', function () {
    var src = Array.from({ length: 60 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), re = new RegExp(src, 'g'), s = 'a'.repeat(60 * 7);
    return [sum(s.replace(re, '$<n0>$<n59>')), sum(s.replace(re, function () { var g = arguments[arguments.length - 1]; return Object.keys(g).length + g.n3; }))];
  });
  // replace holds every result until the output is built: a replacer asks whether the previous result is alive.
  t('weak references to many-capture results', function () {
    var refs = [], k = 0, log = [], rx = /a/g;
    rx.exec = function () {
      if (k >= 40) { k = 0; return null; }
      var r = { 0: 'a', length: 200, index: k++ };
      for (var j = 1; j < 200; j++) r[j] = 'c' + j;
      refs.push(new WeakRef(r));
      return r;
    };
    var out = 'a'.repeat(40).replace(rx, function () { var pos = arguments[200]; log.push(pos + ':' + (pos > 0 ? (refs[pos - 1].deref() === undefined ? 'gone' : 'alive') : '-')); return 'x'; });
    return [out.length, log.length, log.join(',')];
  });
  return LOG.join('\n');
}
