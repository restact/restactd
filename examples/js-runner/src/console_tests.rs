//! `log` and `console` (restactd#2195): each console method logs at its own level, takes any number of
//! arguments of any type, and joins them with a space. A native test reaches `host.log` through the
//! double below, which records each line; the release component never compiles this file.
use std::cell::RefCell;

use super::{run, LogLevel};

thread_local! {
    static LINES: RefCell<Vec<(&'static str, String)>> = const { RefCell::new(Vec::new()) };
}

/// Stands in for the `host.log` import in native tests.
pub(crate) fn log(level: LogLevel, message: &str) {
    let level = match level {
        LogLevel::Trace => "trace",
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    };
    LINES.with(|l| l.borrow_mut().push((level, message.to_string())));
}

fn take() -> Vec<(&'static str, String)> {
    LINES.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// Runs `body` as the body of `invoke` and returns its result and the lines it logged.
fn logged(body: &str) -> (String, Vec<(&'static str, String)>) {
    take();
    let script = format!("function invoke(i) {{ {body} }}");
    let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{body}: {}: {}", e.code, e.message));
    (String::from_utf8(out).unwrap(), take())
}

fn lines(v: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    v.iter().map(|(l, m)| (*l, m.to_string())).collect()
}

#[test]
fn each_console_method_logs_at_its_level() {
    let (_, got) = logged(
        "console.log('a'); console.info('b'); console.debug('c'); console.warn('d'); console.error('e'); log('f'); return 'ok';",
    );
    assert_eq!(
        got,
        lines(&[("info", "a"), ("info", "b"), ("debug", "c"), ("warn", "d"), ("error", "e"), ("info", "f")])
    );
}

#[test]
fn several_arguments_are_joined_with_a_space() {
    let (_, got) = logged("console.log('count:', 3, true, null, undefined); log('x', 1.5); console.warn(); return 'ok';");
    assert_eq!(got, lines(&[("info", "count: 3 true null undefined"), ("info", "x 1.5"), ("warn", "")]));
}

#[test]
fn objects_arrays_and_other_values_are_formatted() {
    let (_, got) = logged(
        "console.log({a: 1, b: [1, 'x']}); log(5); log([1, 2]); console.info(10n); \
         console.log(function named() {}, () => 1); console.log(Symbol('s'), Symbol()); \
         console.log({toJSON() { return 'custom'; }}); return 'ok';",
    );
    assert_eq!(
        got,
        lines(&[
            ("info", r#"{"a":1,"b":[1,"x"]}"#),
            ("info", "5"),
            ("info", "[1,2]"),
            ("info", "10"),
            ("info", "[Function: named] [Function (anonymous)]"),
            ("info", "Symbol(s) Symbol()"),
            ("info", r#""custom""#),
        ])
    );
}

#[test]
fn an_error_is_logged_with_its_name_message_and_stack() {
    let (_, got) = logged("function thrower() { return new TypeError('bad input'); } console.error('failed:', thrower()); return 'ok';");
    assert_eq!(got.len(), 1, "{got:?}");
    let (level, line) = &got[0];
    assert_eq!(*level, "error");
    assert!(line.starts_with("failed: TypeError: bad input\n"), "{line}");
    assert!(line.contains("thrower"), "the stack names the function: {line}");
}

#[test]
fn a_value_that_cannot_be_formatted_throws_and_logs_nothing() {
    // A cycle, and a toJSON that throws: the error stays raised, as JSON.stringify's would, and no line is written.
    let (out, got) = logged(
        "var o = {}; o.self = o; var r = []; \
         try { console.log('cycle', o); r.push('no-error'); } catch (e) { r.push(e instanceof TypeError); } \
         try { log({toJSON() { throw new RangeError('nope'); }}); r.push('no-error'); } catch (e) { r.push(e.message); } \
         return JSON.stringify(r);",
    );
    assert_eq!(out, r#"[true,"nope"]"#);
    assert!(got.is_empty(), "{got:?}");
}
