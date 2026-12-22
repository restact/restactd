function invoke(i) {
  var forms = ['NFC', 'NFD', 'NFKC', 'NFKD'];
  var samples = ['', 'a', 'abc', '\u00e9', 'e\u0301', '\u1e0b\u0323', 'd\u0323\u0307', 'd\u0307\u0323', '\u212b', 'A\u030a', '\u00c5', '\ufb01', '\u2460', '\u00bd', '\uff21', '\u1100\u1161\u11a8', '\uac01', '\ud55c\uae00',
    '\u0958', '\u0915\u093c', 'a\u0301\u0323\u0301\u0323', '\u0344', '\u1e9b\u0323', '\u00e9\u0301', '\ud83d\ude00', '\ud835\udd04', '\ud83d', 'a\ud83d', '\ud800\udc00\u0301', '\u4e2d\u6587', '\ufdfa', '\u0f73', '\u0f71\u0f72'];
  samples.forEach(function (s) {
    t('normalize ' + show(s), function () { return forms.map(function (f) { return s.normalize(f); }); });
  });
  t('default form', function () { return ['e\u0301'.normalize() === '\u00e9', '\u00e9'.normalize('NFD').length]; });
  t('bad form', function () { return 'a'.normalize('NFX'); });
  t('undefined form', function () { return 'e\u0301'.normalize(undefined).length; });
  // Runs of combining marks whose canonical ordering needs reordering, at every size that straddles a chunk.
  [1, 2, 3, 63, 64, 65, 255, 256, 257, 2047, 2048, 2049, 3000].forEach(function (n) {
    t('reorder ' + n, function () {
      var rev = 'a' + '\u0301\u0323'.repeat(n), fwd = 'a' + '\u0323\u0301'.repeat(n), mixed = 'a' + '\u0301\u0323\u0300\u0316'.repeat(n);
      return forms.map(function (f) { return [sum(rev.normalize(f)), sum(fwd.normalize(f)), sum(mixed.normalize(f))]; });
    });
  });
  t('long ascii and compose', function () { return forms.map(function (f) { return [sum('abc'.repeat(3000).normalize(f)), sum('e\u0301'.repeat(3000).normalize(f)), sum('\u00e9'.repeat(3000).normalize(f)), sum('\uac01'.repeat(1500).normalize(f)), sum('\u1100\u1161\u11a8'.repeat(1500).normalize(f))]; }); });
  t('compatibility expansion', function () { return forms.map(function (f) { return sum('\ufdfa'.repeat(500).normalize(f)); }); });
  t('wide and astral', function () { return forms.map(function (f) { return sum(('\u4e2d\ud83d\ude00\ud835\udd04'.repeat(1000)).normalize(f)); }); });
  t('equality after normalize', function () { return ['\u1e9b\u0323'.normalize('NFC') === '\u1e9b\u0323', '\u1e9b\u0323'.normalize('NFD') === '\u017f\u0323\u0307', '\u1e9b\u0323'.normalize('NFKC') === '\u1e69']; });
  return LOG.join('\n');
}
