// The generated builtin sweep's prelude (host/tests/js_runner_builtin_sweep.rs). It walks the global object, every
// constructor and prototype reachable from script, and collects each native function with the receiver a call on it
// needs. Nothing here runs a function under test: the harness picks one by index and calls it in its own instance.
var __S = (function () {
  var gopd = Object.getOwnPropertyDescriptor, names = Object.getOwnPropertyNames, symbols = Object.getOwnPropertySymbols;
  var protoOf = Object.getPrototypeOf, fnToString = Function.prototype.toString;
  var ra = Reflect.apply, rc = Reflect.construct, lg = log;
  var G = globalThis;
  // The runner's own globals are host imports, not engine builtins; the sweep measures the engine.
  var runnerGlobals = { log: 1, console: 1, compose: 1, publish: 1, obj: 1, llm: 1, caller: 1, request: 1, response: 1, invoke: 1, handle: 1, __S: 1 };

  function bigStr() { return 'a'.repeat(1 << 20); }
  // Each is built once per instance and copied by a native, so a pool of receivers costs little setup fuel.
  var baseArr, baseObj, baseMap, baseSet;
  function bigArr() {
    if (!baseArr) { baseArr = []; for (var i = 0; i < 100000; i++) baseArr.push((i * 7919) % 100003); }
    return baseArr.slice();
  }
  function bigObj() {
    if (!baseObj) { baseObj = {}; for (var i = 0; i < 20000; i++) baseObj['k' + i] = i; }
    return Object.assign({}, baseObj);
  }
  function bigMap() {
    if (!baseMap) { baseMap = new Map(); for (var i = 0; i < 20000; i++) baseMap.set('k' + i, i); }
    return new Map(baseMap);
  }
  function bigSet() {
    if (!baseSet) { baseSet = new Set(); for (var i = 0; i < 20000; i++) baseSet.add('k' + i); }
    return new Set(baseSet);
  }
  function forever() { return (function* () { for (;;) yield 1; })(); }
  function foreverAsync() { return (async function* () { for (;;) yield 1; })(); }

  // The canonical receiver per holder object. A holder with no entry is its own receiver (a namespace or a constructor).
  var recv = {
    'String.prototype': function () { return 'hello world'; },
    'Number.prototype': function () { return 1.5; },
    'Boolean.prototype': function () { return true; },
    'Symbol.prototype': function () { return Symbol('s'); },
    'BigInt.prototype': function () { return 12345678901234567890n; },
    'Array.prototype': function () { return [3, 1, 2]; },
    'Object.prototype': function () { return { a: 1, b: 2 }; },
    'Function.prototype': function () { return function (a, b) { return a; }; },
    'Date.prototype': function () { return new Date(0); },
    'RegExp.prototype': function () { return /b/g; },
    'Map.prototype': function () { return new Map([[1, 2]]); },
    'Set.prototype': function () { return new Set([1, 2]); },
    'WeakMap.prototype': function () { return new WeakMap(); },
    'WeakSet.prototype': function () { return new WeakSet(); },
    'WeakRef.prototype': function () { return new WeakRef({}); },
    'FinalizationRegistry.prototype': function () { return new FinalizationRegistry(function () {}); },
    'Promise.prototype': function () { return Promise.resolve(1); },
    'ArrayBuffer.prototype': function () { return new ArrayBuffer(16); },
    'SharedArrayBuffer.prototype': function () { return new SharedArrayBuffer(16); },
    'DataView.prototype': function () { return new DataView(new ArrayBuffer(16)); },
    'Error.prototype': function () { return new Error('x'); },
    '%TypedArray%.prototype': function () { return new Uint8Array(16); },
    '%ArrayIteratorPrototype%': function () { return [1, 2, 3].values(); },
    '%StringIteratorPrototype%': function () { return 'abc'[Symbol.iterator](); },
    '%MapIteratorPrototype%': function () { return new Map([[1, 2]]).entries(); },
    '%SetIteratorPrototype%': function () { return new Set([1, 2]).values(); },
    '%RegExpStringIteratorPrototype%': function () { return 'abab'.matchAll(/a/g); },
    'Iterator.prototype': function () { return [1, 2, 3].values(); },
    '%AsyncIteratorPrototype%': foreverAsync,
    'Uint8Array.prototype': function () { return new Uint8Array(16); },
    'DisposableStack.prototype': function () { var s = new DisposableStack(); s.defer(function () {}); return s; },
    'AsyncDisposableStack.prototype': function () { var s = new AsyncDisposableStack(); s.defer(function () {}); return s; },
    'DOMException.prototype': function () { return new DOMException('m', 'AbortError'); },
    '%IteratorHelperPrototype%': function () { return forever().map(function (x) { return x; }); },
    '%WrapForValidIteratorPrototype%': function () { return Iterator.from({ next: function () { return { value: 1, done: false }; } }); },
    '%GeneratorFunction.prototype%': function () { return function* () {}; },
    '%GeneratorFunction.prototype%.prototype': forever,
    '%AsyncGeneratorFunction.prototype%': function () { return async function* () {}; },
    '%AsyncGeneratorFunction.prototype%.prototype': foreverAsync,
    '%AsyncFunction.prototype%': function () { return async function () {}; }
  };
  // The callbacks are natives that allocate (Array), the dearest a verb can name, not Math.abs.
  function bigStack(S) { var s = new S(); for (var i = 0; i < 50000; i++) s.defer(Array); return s; }
  // The receivers that grow with the input: a long string, an array, a typed array, a collection, a stack of native callbacks.
  var longRecv = {
    'Iterator.prototype': function () { return bigArr().values(); },
    'Uint8Array.prototype': function () { return new Uint8Array(1 << 20); },
    'DisposableStack.prototype': function () { return bigStack(DisposableStack); },
    'AsyncDisposableStack.prototype': function () { return bigStack(AsyncDisposableStack); },
    'DOMException.prototype': function () { return new DOMException('a'.repeat(1 << 20), 'AbortError'); },
    'String.prototype': bigStr,
    'Array.prototype': bigArr,
    'Object.prototype': bigObj,
    'Map.prototype': bigMap,
    'Set.prototype': bigSet,
    '%TypedArray%.prototype': function () { return new Uint8Array(1 << 20); },
    'ArrayBuffer.prototype': function () { return new ArrayBuffer(1 << 22); },
    'DataView.prototype': function () { return new DataView(new ArrayBuffer(1 << 22)); }
  };
  var shapes = {
    none: function () { return []; },
    n1: function () { return [1]; },
    d1: function () { return [1.5]; },
    s: function () { return ['a']; },
    o: function () { return [{}]; },
    a: function () { return [[1]]; },
    f: function () { return [function (x) { return x; }]; },
    f2: function () { return [function (a, b) { return a; }, 0]; },
    ss: function () { return ['a', 'b']; },
    nn: function () { return [1, 2]; },
    od: function () { return [{}, 'a', { value: 1 }]; },
    ta: function () { return [new Int32Array(8), 0, 1]; },
    Ls: function () { return [bigStr()]; },
    La: function () { return [bigArr()]; },
    Lo: function () { return [bigObj()]; },
    // 50k integer keys: the name list sorts them (Object.keys, JSON.stringify, for-in).
    // Native callbacks: they never poll the clock themselves, unlike an interpreted one, so a map over 100k elements runs unpolled.
    cb: function () { return [Object]; },
    cbA: function () { return [Array]; },
    cbM: function () { return [Math.abs]; },
    cbr: function () { return [Object, 0]; },
    Lcb: function () { return [bigArr(), Object]; },
    Li: function () { var o = {}; for (var i = 0; i < 50000; i++) o[i] = 1; return [o]; },
    // A size near the runner's memory cap: allocation and fill of a count the script chose.
    Ln: function () { return [1 << 24]; }
  };

  var entries = [], seenObj = new Set(), seenFn = new Set();
  function keyName(k) { return typeof k === 'symbol' ? '[' + String(k.description) + ']' : String(k); }
  function isNative(f) { try { return /\[native code\]/.test(fnToString.call(f)); } catch (e) { return false; } }
  function isCtor(f) { try { rc(Object, [], f); return true; } catch (e) { return false; } }
  function add(f, id, holder, holderId) {
    if (typeof f !== 'function' || seenFn.has(f) || !isNative(f)) return;
    seenFn.add(f);
    entries.push({ id: id, f: f, holder: holder, holderId: holderId, ctor: isCtor(f) });
  }
  function walk(o, id) {
    if (seenObj.has(o)) return;
    seenObj.add(o);
    var keys = names(o).concat(symbols(o));
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i], d = gopd(o, k);
      if (!d || (id === '' && runnerGlobals[k])) continue;
      var kid = (id === '' ? '' : id + '.') + keyName(k);
      if ('value' in d) {
        var v = d.value;
        if (typeof v === 'function') add(v, kid, o, id);
        if (typeof v === 'function' || (typeof v === 'object' && v !== null)) walk(v, kid);
      } else {
        if (d.get) add(d.get, kid + '[get]', o, id);
        if (d.set) add(d.set, kid + '[set]', o, id);
      }
    }
  }

  walk(G, '');
  // Objects reachable from script that no global names.
  var roots = [
    ['%ArrayIteratorPrototype%', function () { return protoOf([][Symbol.iterator]()); }],
    ['%StringIteratorPrototype%', function () { return protoOf(''[Symbol.iterator]()); }],
    ['%MapIteratorPrototype%', function () { return protoOf(new Map()[Symbol.iterator]()); }],
    ['%SetIteratorPrototype%', function () { return protoOf(new Set()[Symbol.iterator]()); }],
    ['%RegExpStringIteratorPrototype%', function () { return protoOf(''.matchAll(/a/g)); }],
    ['%IteratorHelperPrototype%', function () { return protoOf([].values().map(function (x) { return x; })); }],
    ['%WrapForValidIteratorPrototype%', function () { return protoOf(Iterator.from({ next: function () {} })); }],
    ['%GeneratorFunction.prototype%', function () { return protoOf(function* () {}); }],
    ['%AsyncGeneratorFunction.prototype%', function () { return protoOf(async function* () {}); }],
    ['%AsyncFunction.prototype%', function () { return protoOf(async function () {}); }],
    ['%AsyncIteratorPrototype%', function () { return protoOf(protoOf((async function* () {}).prototype)); }],
    ['%TypedArray%', function () { return protoOf(Int8Array); }]
  ];
  for (var r = 0; r < roots.length; r++) {
    try { var ro = roots[r][1](); if (ro && typeof ro === 'object' || typeof ro === 'function') walk(ro, roots[r][0]); } catch (e) {}
  }
  try { var tte = gopd(Function.prototype, 'caller'); if (tte && tte.get) add(tte.get, '%ThrowTypeError%', Function.prototype, 'Function.prototype'); } catch (e) {}
  try { add(Proxy.revocable({}, {}).revoke, 'Proxy.revocable()#revoke', null, ''); } catch (e) {}
  try { new Promise(function (res, rej) { add(res, 'Promise#resolve', null, ''); add(rej, 'Promise#reject', null, ''); }); } catch (e) {}
  // Natives a builtin creates per call and hands to script: the element functions of the combinators, the functions finally
  // wraps its callback in, the capability executor and a bound function.
  function grab(id, run) { try { run(function (f) { add(f, id, null, ''); }); } catch (e) {} }
  function thenable(take) { return { then: function (a, b) { take(a, b); } }; }
  // A constructor whose resolve hands the thenable back makes the combinators call its then at once, so no job is queued
  // (the runner refuses a verb that leaves promise work queued).
  function Sync(ex) { ex(function () {}, function () {}); }
  Sync.resolve = function (v) { return v; };
  grab('Promise.all#resolveElement', function (t) { Promise.all.call(Sync, [thenable(function (a) { t(a); })]); });
  grab('Promise.allSettled#resolveElement', function (t) { Promise.allSettled.call(Sync, [thenable(function (a) { t(a); })]); });
  grab('Promise.allSettled#rejectElement', function (t) { Promise.allSettled.call(Sync, [thenable(function (a, b) { t(b); })]); });
  grab('Promise.any#rejectElement', function (t) { Promise.any.call(Sync, [thenable(function (a, b) { t(b); })]); });
  grab('Promise.prototype.finally#thenFinally', function (t) { var p = Promise.resolve(1); p.then = function (a, b) { t(a); t(b); }; p.finally(function () {}); });
  grab('Promise#capabilityExecutor', function (t) { Promise.resolve.call(function (ex) { t(ex); ex(function () {}, function () {}); }, 1); });
  grab('Function.prototype.bind#bound', function (t) { t(function () {}.bind(null)); });

  // The holders whose methods can empty or detach their receiver; building a pool of the others only spends setup fuel.
  var emptiable = { 'Array.prototype': 1, 'Map.prototype': 1, 'Set.prototype': 1, 'ArrayBuffer.prototype': 1, 'Iterator.prototype': 1,
    'DisposableStack.prototype': 1, 'AsyncDisposableStack.prototype': 1 };
  // A function that empties its receiver (clear, shift, dispose, transfer) is only measured on the first call, so the loop
  // cycles a pool built before the marker.
  function receivers(e, long) {
    if (e.holder === null || e.holder === G) return [undefined];
    var mk = (long ? longRecv : recv)[e.holderId], n = long && emptiable[e.holderId] ? 3 : 1, out = [];
    for (var i = 0; i < n; i++) out.push(mk ? mk() : e.holder);
    return out;
  }
  // A prototype-like holder with a method and no receiver entry would be called on the prototype itself, so only its
  // TypeError path would be measured.
  function missingReceivers() {
    var seen = {}, out = [];
    for (var i = 0; i < entries.length; i++) {
      var h = entries[i].holderId;
      if (entries[i].holder === null || seen[h]) continue;
      seen[h] = 1;
      if (/prototype%?$/i.test(h) && !recv[h]) out.push(h);
    }
    return out;
  }
  return {
    fns: entries, ra: ra, rc: rc, log: lg,
    receivers: receivers,
    hasLong: function (e) { return e.holder !== null && e.holder !== G && !!longRecv[e.holderId]; },
    shape: function (name) { return shapes[name](); },
    list: function () {
      return JSON.stringify({ funs: entries.map(function (e) { return [e.id, e.ctor ? 1 : 0, this.hasLong(e) ? 1 : 0]; }, this), missing: missingReceivers() });
    }
  };
})();
