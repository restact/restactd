// Prepended to every case. A case logs through t(); its invoke() returns LOG.join('\n').
var LOG = [];
function show(v) {
  if (typeof v === 'bigint') return v + 'n';
  if (typeof v === 'undefined') return 'undefined';
  if (typeof v === 'number') return Object.is(v, -0) ? '-0' : String(v);
  if (typeof v === 'string') return JSON.stringify(v);
  if (v && typeof v === 'object') {
    try {
      return JSON.stringify(v, function (k, x) {
        return typeof x === 'bigint' ? x + 'n' : typeof x === 'undefined' ? 'undefined' : x;
      });
    } catch (e) { return 'unprintable ' + e.name; }
  }
  return String(v);
}
function t(label, f) {
  var r;
  try { r = show(f()); } catch (e) { r = 'throws ' + (e && e.name) + ': ' + (e && e.message); }
  LOG.push(label + ' = ' + r);
}
// A checksum over a long string, so a golden line stays short.
function sum(s) {
  var h = 0;
  for (var i = 0; i < s.length; i++) h = (h * 31 + s.charCodeAt(i)) | 0;
  return s.length + ':' + h;
}
