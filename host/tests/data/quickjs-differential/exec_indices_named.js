function invoke(i) {
  var named = function (n, flags) { return new RegExp(Array.from({ length: n }, function (_, j) { return '(?<n' + j + '>a)'; }).join(''), flags); };
  // exec with the d flag over many named groups: the indices array, indices.groups and groups, in order and by value.
  [1, 2, 3, 8, 31, 32, 33, 64, 127, 128, 129, 200, 254].forEach(function (n) {
    t('named indices ' + n, function () {
      var re = named(n, 'dg'), s = 'a'.repeat(n * 2) + 'b', m1 = re.exec(s), m2 = re.exec(s), m3 = re.exec(s), g = m1.groups, ig = m1.indices.groups;
      return [m1.length, m1.indices.length, Object.keys(g).slice(0, 4).join(), Object.keys(g).length, Object.keys(ig).length, Object.keys(ig).pop(), Object.getPrototypeOf(g) === null, Object.getPrototypeOf(ig) === null,
        ig['n0'].join(), ig['n' + (n - 1)].join(), m2.indices.groups['n' + (n - 1)].join(), m3, re.lastIndex, m1.indices[n].join(), m1.indices.length === m1.length, Object.keys(ig).join() === Object.keys(g).join()];
    });
  });
  t('255 and 256 groups', function () {
    var out = [];
    [254, 255, 256].forEach(function (n) {
      try { var m = named(n, 'd').exec('a'.repeat(n)); out.push(n + ':' + m.length + ':' + Object.keys(m.indices.groups).length); } catch (e) { out.push(n + ':' + e.name + ':' + e.message); }
    });
    return out;
  });
  t('non participating named groups', function () {
    var re = new RegExp('(?<a>x)?(?<b>y)?(?<c>a)(?<d>z)?' + Array.from({ length: 40 }, function (_, j) { return '(?<m' + j + '>q)?'; }).join(''), 'd'), m = re.exec('ba');
    return [Object.keys(m.groups).length, m.groups.a, m.groups.c, m.indices.groups.a, m.indices.groups.c.join(), m.indices.groups.d, m.indices.groups.m39, Object.keys(m.indices.groups).slice(0, 5).join()];
  });
  t('group names that are special', function () {
    var re = /(?<__proto__>a)(?<constructor>b)(?<toString>c)(?<é>d)(?<𝒜>e)/d, m = re.exec('abcde'), out = [];
    out.push(Object.keys(m.groups).join(), Object.keys(m.indices.groups).join(), m.groups.__proto__, Object.getPrototypeOf(m.groups), typeof m.indices.groups.toString, m.indices.groups.é.join(), m.indices.groups['𝒜'].join());
    return out;
  });
  t('indices without named groups', function () {
    var m = /(a)(b)?/d.exec('xa'), n = /a/d.exec('a');
    return [m.indices.length, m.indices[0].join(), m.indices[1].join(), m.indices[2], m.indices.groups, m.groups, n.indices.length, n.indices.groups, Object.keys(m.indices).join()];
  });
  t('flags and hasIndices', function () {
    return [/a/d.hasIndices, /a/.hasIndices, /a/dgimsuy.flags, named(3, 'd').exec('aaa').indices.groups.n1.join(), /(?<a>.)/dv.exec('z').indices.groups.a.join(), /(?<a>\u{1F600})/du.exec('x\u{1F600}').indices.groups.a.join()];
  });
  t('exec result is an ordinary array', function () {
    var m = named(40, 'd').exec('a'.repeat(40)), d = Object.getOwnPropertyDescriptor(m, 'indices'), g = Object.getOwnPropertyDescriptor(m.indices, 'groups');
    return [Array.isArray(m), Array.isArray(m.indices), d.enumerable, d.writable, d.configurable, g.enumerable, g.writable, Object.keys(m).slice(-4).join(), Object.keys(m.indices).slice(-2).join(), JSON.stringify(m.indices.groups.n39)];
  });
  t('replace and matchAll over named indices', function () {
    var re = named(20, 'dg'), s = 'a'.repeat(20 * 3);
    return [sum(s.replace(re, function () { var g = arguments[arguments.length - 1]; return g.n19; })), Array.from(s.matchAll(re)).map(function (m) { return m.indices.groups.n0[0]; }).join(), s.match(re).length];
  });
  t('exec in a loop', function () {
    var re = named(64, 'dg'), s = 'a'.repeat(64 * 20), n = 0, last, m;
    while ((m = re.exec(s)) !== null) { n++; last = m.indices.groups.n63.join(); }
    return [n, last, re.lastIndex];
  });
  return LOG.join('\n');
}
