// The linear string builtins at the chunk edge of their loops (2,048 characters): trim, case conversion, isWellFormed and
// toWellFormed, escape/unescape, encodeURI*/decodeURI*, RegExp.escape and source, and a rope flattened into them.
function rep(s, n) { return s.repeat(Math.ceil(n / s.length)).slice(0, n); }
function invoke(i) {
  var edges = [0, 1, 6, 7, 8, 9, 2046, 2047, 2048, 2049, 2050, 4095, 4096, 4097, 6001];
  edges.forEach(function (n) {
    var sp = ' '.repeat(n), ws = rep(' \t\n\u00a0\ufeff\u2003', n);
    t('trim runs ' + n, function () { return [sum((sp + 'a' + sp).trim()), sum((sp + 'a' + sp).trimStart()), sum((sp + 'a' + sp).trimEnd()), sum(sp.trim()), sum(sp.trimStart()), sum(sp.trimEnd())]; });
    t('trim mixed white space ' + n, function () { return [sum((ws + 'b' + ws).trim()), sum((ws + '\u4e2d' + ws).trimStart()), sum((ws + 'b' + ws).trimEnd())]; });
    t('trim stops at text ' + n, function () { return [sum((sp + 'x' + sp + 'y' + sp).trim()), sum((sp + '\u200b' + sp).trim())]; });
    t('case ' + n, function () {
      var a = rep('aBc', n), w = rep('\u00e9\u4e2dA', n);
      return [sum(a.toUpperCase()), sum(a.toLowerCase()), sum(w.toUpperCase()), sum(w.toLowerCase()), sum(a.toLocaleUpperCase()), sum(w.toLocaleLowerCase())];
    });
    t('case expands ' + n, function () { var s = '\u00df'.repeat(n); return [sum(s.toUpperCase()), sum(s.toLowerCase()), sum('\u0130'.repeat(n).toLowerCase()), sum('\ufb03'.repeat(n).toUpperCase())]; });
    t('case final sigma at the edge ' + n, function () {
      var s = 'A'.repeat(n) + '\u03a3', u = 'A'.repeat(n) + '\u03a3b', g = '\u03a3'.repeat(n), m = rep('A\u03a3', n) + ' \u03a3';
      return [sum(s.toLowerCase()), sum(u.toLowerCase()), sum(g.toLowerCase()), sum(m.toLowerCase()), s.toLowerCase().slice(-2)];
    });
    t('wellformed ' + n, function () {
      var ok = rep('a\ud83d\ude00', n), lone = 'x'.repeat(n) + '\ud83d', lead = '\ude00' + 'x'.repeat(n), mid = 'x'.repeat(n) + '\ud83d\ud83d\ude00' + 'y'.repeat(n);
      return [ok.isWellFormed(), lone.isWellFormed(), lead.isWellFormed(), mid.isWellFormed(), sum(ok.toWellFormed()), sum(lone.toWellFormed()), sum(lead.toWellFormed()), sum(mid.toWellFormed()), 'x'.repeat(n).isWellFormed()];
    });
    t('wellformed pairs across the edge ' + n, function () {
      var pre = 'a'.repeat(n), s = pre + '\ud83d\ude00' + pre, e = pre + '\ud83d', f = '\ud83d' + '\ud83d\ude00' + pre;
      return [s.isWellFormed(), sum(s.toWellFormed()), e.isWellFormed(), sum(e.toWellFormed()), f.isWellFormed(), sum(f.toWellFormed()), (s.toWellFormed() === s)];
    });
    t('escape ' + n, function () {
      var a = rep('a b+c/d', n), w = rep('\u00e9\u4e2d!@', n);
      return [sum(escape(a)), sum(escape(w)), sum(unescape(escape(a))), sum(unescape(escape(w))), unescape(escape(a)) === a, unescape(escape(w)) === w];
    });
    t('unescape forms ' + n, function () {
      var p = 'a'.repeat(n);
      return [sum(unescape(p + '%41%u4e2d%zz%u12' + p)), sum(unescape('%' + p)), sum(unescape(p + '%')), sum(unescape(p + '%u00e9%e9' + p)), sum(unescape(rep('%41', n)))];
    });
    t('encodeURI ' + n, function () {
      var a = rep('a b#c?d&e=f/', n), w = rep('\u00e9\u4e2d ', n), s = rep('\ud83d\ude00', n);
      return [sum(encodeURI(a)), sum(encodeURIComponent(a)), sum(encodeURI(w)), sum(encodeURIComponent(w)), sum(encodeURI(s)), sum(encodeURIComponent(s)), sum(encodeURIComponent('x'.repeat(n)))];
    });
    t('encodeURI errors ' + n, function () { return [encodeURI('a'.repeat(n) + '\ud83d'), encodeURIComponent('\ude00' + 'a'.repeat(n))]; });
    t('encodeURI pair across the edge ' + n, function () { var p = 'a'.repeat(n); return [sum(encodeURIComponent(p + '\ud83d\ude00' + p)), sum(encodeURI(p + '\ud83d\ude00'))]; });
    t('decodeURI ' + n, function () {
      var a = rep('a%20b%23c%3F%26', n - (n % 3)), enc = rep(encodeURIComponent('\u00e9\u4e2d\ud83d\ude00 #/'), n), plain = 'x'.repeat(n);
      return [sum(decodeURI(a.replace(/%.?$/, ''))), sum(decodeURIComponent(a.replace(/%.?$/, ''))), sum(decodeURI(enc.replace(/%.?.?$/, ''))), sum(decodeURIComponent(enc.replace(/%.?.?$/, ''))), sum(decodeURI(plain)), sum(decodeURIComponent(plain))];
    });
    t('decodeURI sequence across the edge ' + n, function () {
      var p = 'a'.repeat(n);
      return [sum(decodeURIComponent(p + '%E4%B8%AD' + p)), sum(decodeURI(p + '%F0%9F%98%80')), sum(decodeURI(p + '%23%2f%41' + p)), sum(decodeURIComponent(rep('%41', n)))];
    });
    t('decodeURI errors ' + n, function () {
      var p = 'a'.repeat(n);
      return [function () { return decodeURI(p + '%E4%B8'); }, function () { return decodeURIComponent(p + '%'); }, function () { return decodeURI(p + '%zz'); }, function () { return decodeURIComponent(p + '%C0%80'); }, function () { return decodeURI(p + '%ED%A0%80'); }].map(function (f) { try { return sum(f()); } catch (e) { return e.name + ': ' + e.message; } });
    });
    t('RegExp.escape ' + n, function () {
      if (typeof RegExp.escape !== 'function') return 'none';
      var a = rep('a.b*c', n), d = '1' + 'x'.repeat(n), w = rep('\u00e9\u4e2d \n,-', n), s = rep('\ud83d\ude00\ud83d', n), p = rep('^$\\.*+?()[]{}|/', n);
      return [sum(RegExp.escape(a)), sum(RegExp.escape(d)), sum(RegExp.escape(w)), sum(RegExp.escape(s)), sum(RegExp.escape(p)), sum(RegExp.escape('x'.repeat(n)))];
    });
    t('source ' + n, function () {
      var a = rep('a/b\n', n), w = rep('\u00e9/\u4e2d\u2028', n);
      return [sum(new RegExp(a.replace(/\n/g, 'n')).source), sum(new RegExp(a.replace(/\n/g, '\\n')).source), sum(new RegExp(w.replace(/\u2028/g, '\\u2028')).source), sum(new RegExp('[' + rep('a/', n) + ']').source), sum(RegExp('x'.repeat(n)).source)];
    });
    t('rope into the string builtins ' + n, function () {
      var p = 'a'.repeat(n), r = p + 'B' + p + ' ', r2 = ' ' + p + '\u4e2d' + p;
      return [sum(r.toUpperCase()), sum(r.trim()), sum(r2.trimStart()), sum(escape(r)), sum(encodeURIComponent(r2)), r.isWellFormed(), sum(r2.toLowerCase())];
    });
  });
  t('trim empty and short', function () { return [''.trim(), ' '.trim(), 'a'.trim(), ' a'.trimStart(), 'a '.trimEnd(), '  \t '.trimEnd(), 'x'.trimStart()]; });
  t('case small', function () { return ['abc'.toUpperCase(), 'ABC'.toLowerCase(), '\u00df'.toUpperCase(), '\u03a3'.toLowerCase(), 'A\u03a3'.toLowerCase(), 'A\u03a3 '.toLowerCase(), ''.toUpperCase(), '\u0130'.toLowerCase(), '\u1e9e'.toLowerCase()]; });
  t('escape small', function () { return [escape('a b'), escape('\u4e2d'), unescape('%u4e2d%41%'), unescape('%u'), encodeURI(''), decodeURI('%41'), escape('')]; });
  t('RegExp.escape small', function () { return typeof RegExp.escape === 'function' ? [RegExp.escape(''), RegExp.escape('a.b'), RegExp.escape('1a'), RegExp.escape('\n'), RegExp.escape('\ud83d')] : 'none'; });
  t('source small', function () { return [new RegExp('').source, new RegExp('/').source, new RegExp('\n').source, /a\/b/.source]; });
  return LOG.join('\n');
}
