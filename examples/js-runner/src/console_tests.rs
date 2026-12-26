//! `log` and `console` (restactd#2195): each console method logs at its own level, takes any number of
//! arguments of any type, and joins them with a space. A native test reaches `host.log` through the
//! double below, which records each line; the release component never compiles this file.
use std::cell::RefCell;

use super::{run, run_with_tick_cap, LogLevel, LOG_LINE_MAX_BYTES};

/// The lines a thread logged, each with its level.
pub(crate) type Lines = Vec<(&'static str, String)>;

thread_local! {
    static LINES: RefCell<Lines> = const { RefCell::new(Vec::new()) };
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

/// Stands in for the `host.api-root` import: a prefixed root, so a hard-coded `/act` fails.
pub(crate) fn api_root() -> String {
    "/restact/act".to_string()
}

pub(crate) fn take() -> Lines {
    LINES.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// Runs `body` as the body of `invoke` and returns its result and the lines it logged.
fn logged(body: &str) -> (String, Lines) {
    take();
    let script = format!("function invoke(i) {{ {body} }}");
    let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{body}: {}: {}", e.code, e.message));
    (String::from_utf8(out).unwrap(), take())
}

fn lines(v: &[(&'static str, &str)]) -> Lines {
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
    let (_, got) =
        logged("console.log('count:', 3, true, null, undefined); log('x', 1.5); console.warn(); return 'ok';");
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
    let (_, got) = logged(
        "function thrower() { return new TypeError('bad input'); } console.error('failed:', thrower()); return 'ok';",
    );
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

#[test]
fn a_long_line_is_cut_at_the_bound_and_later_arguments_are_still_formatted() {
    let (_, got) =
        logged("var s = 'x'.repeat(40000); log(s, s, s, 'tail'); log('\u{20ac}'.repeat(30000)); return 'ok';");
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got[0].1.len(), LOG_LINE_MAX_BYTES);
    assert!(got[0].1.starts_with(&format!("{} x", "x".repeat(40000))), "the second argument follows a space");
    // A three-byte character is never split: 65536 is not a multiple of 3, so the cut moves down to the boundary below.
    assert_eq!(got[1].1.len(), LOG_LINE_MAX_BYTES - LOG_LINE_MAX_BYTES % 3);
    assert!(got[1].1.chars().all(|c| c == '\u{20ac}'));
    // An argument past the bound that cannot be formatted still throws, and nothing is written.
    let (out, got) = logged(
        "var o = {}; o.self = o; try { log('x'.repeat(70000), o); return 'no-error'; } catch (e) { return String(e instanceof TypeError); }",
    );
    assert_eq!(out, "true");
    assert!(got.is_empty(), "{got:?}");
}

/// Runs `script` under a small interrupt cap on a watchdog thread and returns the result and the lines that thread logged.
fn stopped(script: &'static str) -> (Result<Vec<u8>, super::InvocationError>, Lines) {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        take();
        let r = run_with_tick_cap(script.as_bytes(), b"", 20);
        let _ = tx.send((r, take()));
    });
    rx.recv_timeout(std::time::Duration::from_secs(30)).expect("the script must be cut off, not run forever")
}

#[test]
fn a_stopped_call_writes_no_line() {
    // A trip the script absorbed: the log after it reaches no host call.
    let (r, got) =
        stopped("function invoke(i) { __absorb(() => { while (true) {} }); console.log('after'); return 'ok'; }");
    assert_eq!(r.expect_err("stopped").code, "cpu-budget");
    assert!(got.is_empty(), "{got:?}");
    // A trip inside formatting (a toJSON that spins).
    let (r, got) =
        stopped("function invoke(i) { console.log('before', {toJSON() { while (true) {} }}); return 'ok'; }");
    assert_eq!(r.expect_err("stopped").code, "cpu-budget");
    assert!(got.is_empty(), "{got:?}");
    // A toJSON that absorbs the trip and returns: formatting succeeds, and the stop check after it writes nothing.
    let (r, got) = stopped(
        "function invoke(i) { console.log('x', {toJSON() { __absorb(() => { while (true) {} }); return 'late'; }}); return 'ok'; }",
    );
    assert_eq!(r.expect_err("stopped").code, "cpu-budget");
    assert!(got.is_empty(), "{got:?}");
    // A toJSON that runs the heap out.
    take();
    let e = run(
        b"function invoke(i) { console.error({toJSON() { var a = []; for (;;) a.push('x'.repeat(1 << 20) + a.length); }}); return 'ok'; }",
        b"",
    )
    .expect_err("out of heap");
    assert_eq!(e.code, "memory-limit");
    assert!(take().is_empty());
}
