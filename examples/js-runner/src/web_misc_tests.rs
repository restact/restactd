//! self, navigator and reportError (restactd#2198): the three small globals that carry no capability. reportError writes through
//! the same host.log path as console.error, which a native test reads through the double in console_tests.
use super::console_tests::{take, Lines};
use super::run;
use super::web_text_tests::js;

fn ok(body: &str) {
    assert_eq!(js(body), "ok");
}

/// Runs `body` as the body of `invoke` and returns its result and the lines it logged.
fn logged(body: &str) -> (String, Lines) {
    take();
    let script = format!("function invoke(i) {{ {body} }}");
    let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{body}: {}: {}", e.code, e.message));
    (String::from_utf8(out).unwrap(), take())
}

#[test]
fn self_is_the_global_object_and_is_replaceable() {
    ok(r#"
        need('self');
        eq('self is globalThis', self === globalThis, true);
        eq('also by property', globalThis.self === globalThis, true);
        var d = Object.getOwnPropertyDescriptor(globalThis, 'self');
        eq('a data property', d && 'value' in d, true);
        eq('writable', d.writable, true);
        eq('configurable', d.configurable, true);
        eq('self.self', self.self === self, true);
        eq('a global read through self', self.Array === Array, true);
        eq('a name defined on self is global', (function () { self.__viaSelf = 7; return typeof __viaSelf !== 'undefined' && __viaSelf; })(), 7);
        self = 5;
        eq('assignment replaces it', globalThis.self, 5);
        eq('without touching globalThis', typeof globalThis, 'object');
        return done();
    "#);
}

#[test]
fn navigator_reports_the_runtime_name_and_nothing_else_is_promised() {
    ok(r#"
        need('navigator');
        eq('type', typeof navigator, 'object');
        eq('userAgent', navigator.userAgent, 'restactd');
        eq('identity is stable', navigator === navigator && globalThis.navigator === navigator, true);
        var d = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
        eq('a data property', d && 'value' in d, true);
        eq('writable', d.writable, true);
        eq('configurable', d.configurable, true);
        eq('not enumerable', d.enumerable, false);
        var before = navigator.userAgent;
        try { navigator.userAgent = 'hijacked'; } catch (e) {}
        eq('userAgent cannot be overwritten', navigator.userAgent, before);
        var ua = Object.getOwnPropertyDescriptor(navigator, 'userAgent') || Object.getOwnPropertyDescriptor(Object.getPrototypeOf(navigator), 'userAgent');
        eq('userAgent is not a writable data property', !!(ua && ua.writable), false);
        eq('a string', typeof navigator.userAgent, 'string');
        eq('no hardware or locale probes', [typeof navigator.language, typeof navigator.platform, typeof navigator.hardwareConcurrency, typeof navigator.onLine].join(','), 'undefined,undefined,undefined,undefined');
        return done();
    "#);
}

#[test]
fn the_three_names_are_listed_without_being_read() {
    ok(r#"
        need('self'); need('navigator'); need('reportError');
        var names = Object.getOwnPropertyNames(globalThis);
        ['self', 'navigator', 'reportError', 'structuredClone', 'URL', 'URLSearchParams'].forEach(function (n) {
            eq(n + ' is listed', names.indexOf(n) >= 0, true);
            eq(n + ' is not enumerable', Object.keys(globalThis).indexOf(n), -1);
            eq(n + ' is an own property', Object.prototype.hasOwnProperty.call(globalThis, n), true);
        });
        return done();
    "#);
}

#[test]
fn the_names_left_out_of_the_subset_stay_absent() {
    ok(r#"
        need('navigator');
        ['EventTarget', 'Event', 'CustomEvent', 'ErrorEvent', 'AbortController', 'AbortSignal', 'Blob', 'File', 'FormData', 'Headers', 'Request', 'Response',
         'fetch', 'setTimeout', 'setInterval', 'clearTimeout', 'setImmediate', 'process', 'Buffer', 'global', 'require', 'WebAssembly', 'Intl', 'Temporal',
         'ReadableStream', 'URLPattern', 'MessageChannel', 'XMLHttpRequest', 'WebSocket', 'localStorage', 'onerror', 'onunhandledrejection', 'window', 'document'].forEach(function (n) {
            eq(n + ' is absent', typeof globalThis[n], 'undefined');
        });
        eq('performance has no mark', typeof performance.mark, 'undefined');
        eq('performance has no measure', typeof performance.measure, 'undefined');
        eq('console has no table', typeof console.table, 'undefined');
        eq('console has no time', typeof console.time, 'undefined');
        eq('crypto has no subtle', typeof crypto.subtle, 'undefined');
        eq('navigator has no sendBeacon', typeof navigator.sendBeacon, 'undefined');
        return done();
    "#);
}

#[test]
fn report_error_is_a_function_that_returns_undefined() {
    let (out, _) = logged(
        "var d = Object.getOwnPropertyDescriptor(globalThis, 'reportError'); \
         return JSON.stringify([typeof reportError, reportError.name, reportError.length, d && d.writable, d && d.configurable, d && d.enumerable, \
         String(reportError(new Error('x'))), (function () { try { new reportError('x'); return 'constructed'; } catch (e) { return e.name; } })(), \
         (function () { try { reportError(); return 'ok'; } catch (e) { return 'threw ' + e.name; } })()]);",
    );
    assert_eq!(out, r#"["function","reportError",1,true,true,false,"undefined","TypeError","ok"]"#);
}

#[test]
fn report_error_writes_one_error_level_line_like_console_error() {
    let (out, got) = logged(
        "var e = new TypeError('bad input'); console.error(e); reportError(e); \
         console.error('s'); reportError('s'); console.error({ a: [1, 'x'] }); reportError({ a: [1, 'x'] }); \
         console.error(undefined); reportError(undefined); console.error(null); reportError(null); console.error(7n); reportError(7n); \
         return 'done';",
    );
    assert_eq!(out, "done");
    assert_eq!(got.len(), 12, "{got:?}");
    for pair in got.chunks(2) {
        assert_eq!(pair[0].0, "error", "console.error level: {pair:?}");
        assert_eq!(pair[1].0, "error", "reportError level: {pair:?}");
        assert_eq!(pair[0].1, pair[1].1, "reportError writes the text console.error writes");
    }
    assert!(got[1].1.starts_with("TypeError: bad input"), "{}", got[1].1);
}

#[test]
fn report_error_logs_exactly_one_line_per_call_and_the_script_goes_on() {
    let (out, got) = logged("reportError(new RangeError('first')); var r = reportError('second'); reportError(3); return 'after ' + (r === undefined);");
    assert_eq!(out, "after true", "the call returns and the script continues");
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got.iter().all(|(level, _)| *level == "error"), "{got:?}");
    assert!(got[0].1.contains("RangeError: first"), "{got:?}");
    assert_eq!(got[1].1, "second");
    assert_eq!(got[2].1, "3");
}

#[test]
fn report_error_never_throws_and_writes_fixed_text_for_a_value_it_cannot_format() {
    let (out, got) = logged(
        "var cyc = {}; cyc.self = cyc; \
         var r = []; \
         [cyc, { toJSON: function () { throw new RangeError('nope'); } }, { get a() { throw new Error('getter'); } }].forEach(function (v) { \
            try { r.push(String(reportError(v))); } catch (e) { r.push('threw ' + e.name); } }); \
         return r.join(',');",
    );
    assert_eq!(out, "undefined,undefined,undefined", "reportError does not throw");
    assert_eq!(got.len(), 3, "{got:?}");
    for (level, line) in &got {
        assert_eq!(*level, "error");
        assert_eq!(line, "reportError: value could not be formatted");
    }
}

#[test]
fn report_error_does_not_call_script_replaceable_functions() {
    let (out, got) = logged(
        "var hits = 0; console.error = function () { hits++; throw new Error('hijacked console.error'); }; console.log = console.error; \
         globalThis.log = console.error; JSON.stringify = function () { hits++; throw new Error('hijacked'); }; \
         String.prototype.slice = function () { hits++; throw new Error('hijacked'); }; Error.prototype.toString = function () { hits++; throw new Error('hijacked'); }; \
         reportError(new Error('through the host path')); reportError('plain'); return 'hits ' + hits;",
    );
    assert_eq!(out, "hits 0");
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[0].1.contains("through the host path"), "{got:?}");
    assert_eq!(got[1].1, "plain");
}

#[test]
fn report_error_dispatches_no_event_and_does_not_end_the_call() {
    let (out, got) = logged(
        "var fired = 0; globalThis.onerror = function () { fired++; }; \
         Promise.reject(new Error('handled below')).catch(function () {}); \
         reportError(new Error('reported')); \
         return 'fired ' + fired + ' ' + typeof globalThis.dispatchEvent + ' ' + typeof globalThis.addEventListener;",
    );
    assert_eq!(out, "fired 0 undefined undefined");
    assert_eq!(got.len(), 1, "{got:?}");
}

#[test]
fn report_error_lines_obey_the_log_line_bound() {
    let (out, got) = logged("reportError('x'.repeat(200000)); return 'ok';");
    assert_eq!(out, "ok");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].1.len(), super::LOG_LINE_MAX_BYTES, "cut at the same bound console.error uses");
}

#[test]
fn report_error_is_cut_by_the_cpu_budget_like_console_error() {
    take();
    let script = "function invoke(i) { try { for (var k = 0; k < 200000; k++) reportError('x'.repeat(65536)); } catch (e) { return 'caught ' + e; } return 'ran'; }";
    let r = super::run_with_tick_cap(script.as_bytes(), b"", 20);
    take();
    match r {
        Err(e) => assert_eq!(e.code, "cpu-budget", "{}", e.message),
        Ok(v) => panic!("expected cpu-budget, the call answered {:?}", String::from_utf8(v)),
    }
}
