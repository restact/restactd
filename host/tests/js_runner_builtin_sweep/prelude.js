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
  function bigArr() { var a = []; for (var i = 0; i < 100000; i++) a.push((i * 7919) % 100003); return a; }
  function bigObj() { var o = {}; for (var i = 0; i < 20000; i++) o['k' + i] = i; return o; }
  function bigMap() { var m = new Map(); for (var i = 0; i < 20000; i++) m.set('k' + i, i); return m; }
  function bigSet() { var s = new Set(); for (var i = 0; i < 20000; i++) s.add('k' + i); return s; }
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
    '%IteratorPrototype%': forever,
    '%IteratorHelperPrototype%': function () { return forever().map(function (x) { return x; }); },
    '%WrapForValidIteratorPrototype%': function () { return Iterator.from({ next: function () { return { value: 1, done: false }; } }); },
    '%GeneratorFunction.prototype%': function () { return function* () {}; },
    '%GeneratorFunction.prototype%.prototype': forever,
    '%AsyncGeneratorFunction.prototype%': function () { return async function* () {}; },
    '%AsyncGeneratorFunction.prototype%.prototype': foreverAsync,
    '%AsyncFunction.prototype%': function () { return async function () {}; }
  };
  // The receivers that grow with the input: a long string, an array, a typed array, a collection.
  var longRecv = {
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
    Li: function () { var o = {}; for (var i = 0; i < 50000; i++) o[i] = 1; return [o]; }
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
    ['%IteratorPrototype%', function () { return protoOf(protoOf([][Symbol.iterator]())); }],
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

  function receiver(e, long) {
    if (e.holder === null || e.holder === G) return undefined;
    var t = long ? longRecv : recv;
    var mk = t[e.holderId];
    return mk ? mk() : e.holder;
  }
  return {
    fns: entries, ra: ra, rc: rc, log: lg,
    receiver: receiver,
    hasLong: function (e) { return e.holder !== null && e.holder !== G && !!longRecv[e.holderId]; },
    shape: function (name) { return shapes[name](); },
    list: function () { return JSON.stringify(entries.map(function (e) { return [e.id, e.ctor ? 1 : 0, this.hasLong(e) ? 1 : 0]; }, this)); }
  };
})();
