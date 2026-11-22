function invoke(i) {
  t('replacer call order', function () {
    var log = [], s = 'abcabcabc';
    var r = s.replace(/(b)/g, function (m, p, off, str) { log.push(off + ':' + p + ':' + str.length); return '<' + off + '>'; });
    return [r, log.join(',')];
  });
  t('replacer result is coerced', function () {
    var log = [], k = 0;
    var vals = [12, null, undefined, true, { toString: function () { log.push('ts'); return 'T'; } }, [1, 2], 1n, -0, 'x'];
    var r = 'aaaaaaaaa'.replace(/a/g, function () { return vals[k++]; });
    return [r, log.join(',')];
  });
  t('replacer result that throws', function () {
    var log = [], k = 0, sym = Symbol('s');
    var out = [];
    [function () { throw new RangeError('boom'); }, function () { return sym; }, function () { return { toString: function () { throw new EvalError('ts'); } }; }, function () { return k++ === 3 ? sym : 'ok'; }].forEach(function (f) {
      k = 0;
      try { out.push('aaaaa'.replace(/a/g, f)); } catch (e) { out.push(e.name + ':' + e.message); }
    });
    return out;
  });
  t('replacer that changes lastIndex and the regexp', function () {
    var re = /a/g, n = 0;
    var r = 'aaaaa'.replace(re, function () { re.lastIndex = 0; n++; return n; });
    return [r, n, re.lastIndex];
  });
  // The copy of a replacer's result into the output, narrow and wide, across the sizes where a copy is charged in chunks.
  [0, 1, 31, 32, 33, 255, 256, 257, 2047, 2048, 2049, 4095, 4096, 4097, 16384, 65535, 65536, 65537, 262144, 1048576].forEach(function (n) {
    var nar = 'x'.repeat(n), wid = 'Ā'.repeat(n), mix = nar + 'Ā';
    t('replacer result of ' + n, function () {
      return [sum('a'.replace(/a/g, function () { return nar; })), sum('a'.replace(/a/g, function () { return wid; })), sum('aaa'.replace(/a/g, function () { return mix; })),
        sum('Āa'.replace(/a/g, function () { return nar; })), sum('bĀc'.replace(/Ā/g, function () { return wid; })), sum('abc'.replace('b', function () { return wid; })),
        sum('abc'.replace(/b/, function () { return nar; })), sum('aXa'.replaceAll('a', function () { return mix; }))];
    });
  });
  t('replacer result that is a rope', function () {
    var r = 'x'.repeat(3000) + 'y', rope = r + r + r;
    return [sum('aa'.replace(/a/g, function () { return rope; })), sum('aa'.replace(/a/g, function () { return rope + 'Ā'; }))];
  });
  t('replacer result with dollar signs is literal', function () {
    return ['a'.replace(/a/g, function () { return '$&$1$$'; }), 'a'.replace('a', function () { return '$`'; })];
  });
  return LOG.join('\n');
}
