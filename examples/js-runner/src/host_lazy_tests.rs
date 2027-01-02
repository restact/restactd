//! The host-capability globals are lazy: each is built on the first read, after script code has run, so a cell
//! here either pins what a script can observe of them or proves that a build consults nothing the script can replace.
use super::console_tests::take;
use super::web_text_tests::{js, js_heap};
use super::{lazy, run};

/// Every host global, in the order it is defined.
const NAMES: &str =
    "log,console,apiRoot,compose,composeLimited,publish,publishEphemeral,obj,llm,caller,request,response";

/// Captures what the dump needs before a cell tampers with it, then describes each host global: its attributes, its
/// prototype, and for a namespace every member with its own attributes, length and own names.
const DUMP: &str = r#"
var __names = 'log,console,apiRoot,compose,composeLimited,publish,publishEphemeral,obj,llm,caller,request,response'.split(',');
var __dump = (function () {
    var gopd = Object.getOwnPropertyDescriptor, gopn = Object.getOwnPropertyNames, gpo = Object.getPrototypeOf;
    var ext = Object.isExtensible, FP = Function.prototype, OP = Object.prototype, G = globalThis;
    var gops = Object.getOwnPropertySymbols;
    function attrs(d) { return (d.writable ? 'w' : '-') + (d.enumerable ? 'e' : '-') + (d.configurable ? 'c' : '-'); }
    function fn(f) {
        var own = gopn(f), s = '';
        for (var k = 0; k < own.length; k++) { var d = gopd(f, own[k]); s += (k ? '+' : '') + own[k] + '=' + d.value + attrs(d); }
        return 'fn(' + s + ')' + (gpo(f) === FP ? '' : ' odd-proto') + (ext(f) ? '' : ' sealed');
    }
    return function () {
        var out = '';
        for (var i = 0; i < __names.length; i++) {
            var n = __names[i], d = gopd(G, n), v = d.value;
            out += n + ' ' + attrs(d) + ' ';
            if (typeof v === 'function') { out += fn(v) + '\n'; continue; }
            out += (gpo(v) === OP ? 'object' : 'odd-proto') + (ext(v) ? '' : ' sealed') + ' symbols=' + gops(v).length + '\n';
            var own = gopn(v);
            for (var j = 0; j < own.length; j++) { var m = gopd(v, own[j]); out += '  ' + own[j] + ' ' + attrs(m) + ' ' + fn(m.value) + '\n'; }
        }
        return out;
    };
})();
"#;

const SHAPE: &str = include_str!("host_lazy_shape.txt");

fn script(top: &str, body: &str) -> String {
    format!("{DUMP}\n{top}\nfunction invoke(i) {{ {body} }}")
}

fn answer(top: &str, body: &str) -> String {
    match run(script(top, body).as_bytes(), b"") {
        Ok(out) => String::from_utf8(out).unwrap(),
        Err(e) => panic!("{top} / {body}: {}: {}", e.code, e.message),
    }
}

/// The host globals built by a run of `body`, in the order they were built.
fn built_by(body: &str) -> String {
    lazy::take_built();
    js(body);
    let host: Vec<&str> = lazy::take_built().into_iter().filter(|n| NAMES.split(',').any(|h| h == *n)).collect();
    host.join(",")
}

#[test]
fn a_script_sees_the_pinned_shape_of_every_host_global() {
    let got = answer("", "return __dump();");
    assert_eq!(got, SHAPE, "\n{got}");
}

#[test]
fn the_host_globals_are_listed_in_one_place_and_order() {
    let listed = "return Object.getOwnPropertyNames(globalThis).filter(function (k) { return __names.indexOf(k) >= 0; }).join();";
    assert_eq!(answer("", listed), NAMES);
    let keys = "return Object.keys(globalThis).filter(function (k) { return __names.indexOf(k) >= 0; }).join();";
    assert_eq!(answer("", keys), NAMES);
    let walk = "var o = []; for (var k in globalThis) if (__names.indexOf(k) >= 0) o.push(k); return o.join();";
    assert_eq!(answer("", walk), NAMES);
    // Reading them in another order moves none.
    let reversed = "__names.slice().reverse().forEach(function (k) { globalThis[k]; });";
    assert_eq!(answer("", &format!("{reversed} {listed}")), NAMES);
    // Values read while the global object is being walked are the ones a later read sees.
    let entries = "var e = Object.entries(globalThis); return e.filter(function (p) { return __names.indexOf(p[0]) >= 0 && globalThis[p[0]] === p[1]; }).length;";
    assert_eq!(answer("", entries), "12");
}

#[test]
fn a_host_global_is_one_value_and_can_be_replaced_or_deleted_unread() {
    let same = "return __names.every(function (k) { return globalThis[k] === globalThis[k] && k in globalThis && globalThis.hasOwnProperty(k); });";
    assert_eq!(answer("", same), "true");
    let set = "return __names.every(function (k) { globalThis[k] = 7; var d = Object.getOwnPropertyDescriptor(globalThis, k); return d.value === 7 && d.writable && d.enumerable && d.configurable; });";
    assert_eq!(answer("", set), "true");
    let del = "return __names.every(function (k) { return delete globalThis[k] && !(k in globalThis) && typeof globalThis[k] === 'undefined'; });";
    assert_eq!(answer("", del), "true");
    let define = "return __names.every(function (k) { Object.defineProperty(globalThis, k, { get: function () { return k; } }); var d = Object.getOwnPropertyDescriptor(globalThis, k); return globalThis[k] === k && d.enumerable && d.configurable && d.set === undefined; });";
    assert_eq!(answer("", define), "true");
}

#[test]
fn a_script_declares_its_own_name_over_a_host_global() {
    for (top, want) in [
        ("var obj;", "object"),
        ("var obj = 'mine';", "string"),
        ("let obj = 'mine';", "string"),
        ("const obj = 'mine';", "string"),
        ("class obj {}", "function"),
        ("function obj() {}", "function"),
    ] {
        assert_eq!(answer(top, "return typeof obj;"), want, "{top}");
    }
    assert_eq!(
        answer("let obj = 'mine';", "return [typeof globalThis.obj, typeof globalThis.obj.get].join();"),
        "object,function"
    );
    assert_eq!(answer("function log() { return 'mine'; }", "return log();"), "mine");
    let d = "var d = Object.getOwnPropertyDescriptor(globalThis, 'log'); return [d.writable, d.enumerable, d.configurable].join();";
    // The engine makes a declared function non-configurable, as it does over any configurable global.
    assert_eq!(answer("function log() {}", d), "true,true,false");
    assert_eq!(answer("var log = 1;", d), "true,true,true");
    // A strict script assigns to an existing name without an error.
    assert_eq!(answer("'use strict'; publish = 1;", "return publish;"), "1");
}

#[test]
fn a_frozen_sealed_or_closed_global_object_keeps_every_host_global() {
    let state = "return __names.map(function (k) { var d = Object.getOwnPropertyDescriptor(globalThis, k); return typeof d.value + (d.writable ? 'w' : '-') + (d.enumerable ? 'e' : '-') + (d.configurable ? 'c' : '-'); }).join();";
    let want = |attrs: &str| {
        [
            "function", "object", "function", "function", "function", "function", "function", "object", "object",
            "object", "object", "object",
        ]
        .map(|t| format!("{t}{attrs}"))
        .join(",")
    };
    // `invoke` is defined by the script itself, so it exists before the object is closed.
    assert_eq!(answer("Object.preventExtensions(globalThis);", state), want("wec"));
    assert_eq!(answer("Object.seal(globalThis);", state), want("we-"));
    assert_eq!(answer("Object.freeze(globalThis);", state), want("-e-"));
    let frozen = "Object.defineProperty(globalThis, 'log', { writable: false, configurable: false });";
    let one = "var d = Object.getOwnPropertyDescriptor(globalThis, 'log'); return [typeof d.value, d.writable, d.enumerable, d.configurable].join();";
    assert_eq!(answer(frozen, one), "function,false,true,false");
}

/// Hijacks of what a build could consult, each counting into `__hits`. They run at the script's top level, before any host
/// global was read. `__members` is every member name of a namespace.
const HIJACKS: &[(&str, &str)] = &[
    (
        "setters on Object.prototype",
        "__members.forEach(function (k) { __dp(Object.prototype, k, { __proto__: null, get: function () { __hits++; }, set: function () { __hits++; }, configurable: true }); });",
    ),
    (
        "read-only members on Object.prototype",
        "__members.forEach(function (k) { __dp(Object.prototype, k, { __proto__: null, value: 1, writable: false }); });",
    ),
    ("a frozen Object.prototype", "Object.freeze(Object.prototype);"),
    ("a frozen Function.prototype", "Object.freeze(Function.prototype);"),
    (
        "accessors on Function.prototype",
        "['name', 'length', 'prototype', 'constructor', 'call', 'apply', 'bind'].forEach(function (k) { __dp(Function.prototype, k, { __proto__: null, get: function () { __hits++; }, set: function () { __hits++; }, configurable: true }); });",
    ),
    (
        "descriptor fields on Object.prototype",
        "['set', 'get', 'enumerable', 'configurable', 'writable', 'value'].forEach(function (k) { var d = Object.create(null); d.get = function () { __hits++; }; d.set = function () { __hits++; }; d.configurable = true; __dp(Object.prototype, k, d); });",
    ),
    (
        "replaced constructors and Reflect",
        "Object = Function = Reflect = Proxy = Symbol = Array = String = Error = undefined; delete globalThis.JSON;",
    ),
    (
        "replaced statics",
        "['defineProperty', 'defineProperties', 'create', 'setPrototypeOf', 'assign'].forEach(function (k) { Object[k] = function () { __hits++; }; }); Reflect.defineProperty = Reflect.set = function () { __hits++; };",
    ),
    (
        "setters under the host names on Object.prototype",
        "__names.forEach(function (k) { __dp(Object.prototype, k, { __proto__: null, get: function () { __hits++; }, set: function () { __hits++; }, configurable: true }); });",
    ),
    (
        "a proxy as the prototype of the global object",
        "Object.setPrototypeOf(globalThis, new Proxy({}, { get: function () { __hits++; }, has: function () { return false; }, set: function () { __hits++; return true; }, defineProperty: function () { __hits++; return true; }, getOwnPropertyDescriptor: function () { __hits++; } }));",
    ),
];

const HIJACK_SETUP: &str = "var __hits = 0, __dp = Object.defineProperty, __members = 'log,info,debug,warn,error,path,get,getAt,getManyAt,getBytes,getBytesAt,setBytes,setBytesAt,set,remove,removeAt,removeAtIf,delete,deleteAt,removeBytes,removeBytesAt,setSubject,setSubjectAt,setAt,setAtIf,updateAt,updateAtIf,query,querySelect,shape,shapeAt,complete,subject,isAnonymous,roles,scopes,groups,claim,invoker,actor,subjectKind,method,header,queryAll,setStatus,setHeader,setContentType'.split(',');";

#[test]
fn a_build_after_the_script_replaced_what_it_can_reach_gives_the_same_globals() {
    for (what, hijack) in HIJACKS {
        // The hits are read first: the dump itself may run into a hijack.
        let body = "for (var k = 0; k < __names.length; k++) globalThis[__names[k]]; var h = __hits; return h + '\\n' + __dump();";
        let got = answer(&format!("{HIJACK_SETUP}\n{hijack}"), body);
        assert_eq!(got, format!("0\n{SHAPE}"), "{what}");
    }
}

#[test]
fn the_member_list_of_the_hijacks_is_complete() {
    let body = "var missing = []; ['console', 'obj', 'llm', 'caller', 'request', 'response'].forEach(function (n) { Object.keys(globalThis[n]).forEach(function (k) { if (__members.indexOf(k) < 0) missing.push(n + '.' + k); }); }); return missing.join();";
    assert_eq!(answer(HIJACK_SETUP, body), "");
}

#[test]
fn a_global_built_after_a_hijack_still_reaches_the_host() {
    take();
    let hijacks = HIJACKS[0].1;
    let out = answer(&format!("{HIJACK_SETUP}\n{hijacks}"), "log('a'); console.warn('b'); return apiRoot();");
    assert_eq!(out, "/restact/act");
    assert_eq!(take(), [("info", "a".to_string()), ("warn", "b".to_string())]);
}

#[test]
fn a_call_that_reads_no_host_global_builds_none() {
    assert_eq!(built_by("return 'x';"), "");
    assert_eq!(
        built_by(
            "Object.getOwnPropertyNames(globalThis); for (var k in globalThis) {} 'obj' in globalThis; return 'x';"
        ),
        ""
    );
    assert_eq!(built_by("delete globalThis.obj; return typeof obj;"), "");
}

#[test]
fn a_read_builds_that_global_once_and_no_other() {
    for name in NAMES.split(',') {
        assert_eq!(built_by(&format!("typeof {name}; {name}; globalThis.{name}; return 'x';")), name);
    }
    assert_eq!(built_by("console.log('x'); log('y'); return 'x';"), "console,log");
}

/// A build that meets the end of the heap ends the call as any other refusal does: no catch clause runs, and no half-built
/// namespace is seen. The catch clause would read `publish`, which records a build, and the script reads `log` right after the
/// namespace, so a stop with the namespace recorded and `log` not is one inside the build.
#[test]
fn a_build_that_runs_out_of_heap_ends_the_call() {
    const HEAP: usize = 2 * 1024 * 1024;
    let call = |filler: usize, read: &str| {
        lazy::take_built();
        let r = js_heap(
            &format!("var f = 'x'.repeat({filler}); try {{ {read} }} catch (e) {{ publish; return 'caught'; }}"),
            HEAP,
        );
        let names = lazy::take_built();
        assert!(!names.contains(&"publish"), "a catch clause ran: {filler} {read}");
        (r, names)
    };
    for (name, last, members) in [("obj", "shapeAt", 24), ("caller", "subjectKind", 9), ("console", "error", 5)] {
        // The largest filler that still fits when the call builds nothing.
        let (mut fits, mut over) = (0, HEAP);
        while over - fits > 64 {
            let mid = (fits + over) / 2;
            if call(mid, "return 'x';").0.is_ok() {
                fits = mid;
            } else {
                over = mid;
            }
        }
        // From there down, each step leaves the build a little more room, until all of it fits.
        let (mut stopped, mut built) = (0, 0);
        for spare in (0..32 * 1024).step_by(256) {
            let (r, names) = call(
                fits - spare,
                &format!("{name}; log; return typeof {name} + Object.keys({name}).length + typeof {name}.{last};"),
            );
            match r {
                Ok(v) => {
                    assert_eq!(v, format!("object{members}function"), "{name}: {spare} bytes to spare");
                    built += 1;
                }
                Err((code, message)) => {
                    assert_eq!(
                        (code.as_str(), message.as_str()),
                        ("memory-limit", "script heap limit exceeded"),
                        "{name}: {spare} bytes to spare"
                    );
                    stopped += usize::from(names.contains(&name) && !names.contains(&"log"));
                }
            }
        }
        assert!(
            stopped > 2 && built > 2,
            "{name}: the sweep must cross the build: {stopped} stopped in it, {built} built"
        );
    }
}

/// At the last frames the script stack allows, a build gives the whole namespace or the call ends as an overflow does.
#[test]
fn a_build_at_the_end_of_the_stack_is_whole_or_ends_the_call() {
    let call = |depth: usize, leaf: &str| {
        run(
            script(&format!("function r(n) {{ return n ? r(n - 1) : {leaf}; }}"), &format!("return '' + r({depth});"))
                .as_bytes(),
            b"",
        )
        .map(|v| String::from_utf8(v).unwrap())
        .map_err(|e| (e.code, e.message))
    };
    let (mut fits, mut over) = (0, 1 << 20);
    while over - fits > 1 {
        let mid = (fits + over) / 2;
        if call(mid, "0").is_ok() {
            fits = mid;
        } else {
            over = mid;
        }
    }
    let overflow = call(over, "0").unwrap_err();
    let mut whole = 0;
    for spare in 0..16 {
        match call(fits - spare, "typeof obj + Object.keys(obj).length + typeof obj.shapeAt") {
            Ok(v) => {
                assert_eq!(v, "object24function", "{spare} frames to spare");
                whole += 1;
            }
            Err(e) => assert_eq!(e, overflow, "{spare} frames to spare"),
        }
    }
    assert!(whole > 2, "{whole} built");
}
