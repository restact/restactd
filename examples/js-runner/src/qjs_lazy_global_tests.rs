//! Three engine exports that let an embedder add lazy globals, charge the interrupt budget and concatenate strings it
//! owns: JS_DefineLazyGlobal, JS_ChargeInterrupt and JS_ConcatStringsOwned. None is declared in quickjs.h; the
//! cells declare them below and drive each through a tiny native harness. Every case runs in a child process with core
//! dumps off (see stack_interrupt_tests), so an engine crash or hang is a named red assertion. The child ends the call
//! the way the runner does (a trip is cpu-budget, a refused allocation memory-limit), so a stop is judged by the answer.

use super::heap::Cause;
use super::refusal_backstop_tests::HEAP_ANSWER;
use super::stack_interrupt_tests::no_core_record;
use super::{
    heap_refused, install_test_absorber, new_runtime, stack_overflowed, stop_answer, EngineGuard, MAX_INTERRUPT_TICKS,
    MIN_SCRIPT_HEAP_BYTES,
};
use rquickjs::qjs::{
    JSContext, JSValue, JS_Eval, JS_FreeValue, JS_GetGlobalObject, JS_GetPropertyStr, JS_NewObject, JS_NewStringLen,
    JS_SetPropertyStr, JS_Throw, JS_TAG_EXCEPTION, JS_TAG_UNDEFINED,
};
use rquickjs::{CatchResultExt, Coerced, Context, Ctx, Function, Value};
use std::ffi::{c_char, c_int, c_void, CString};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::time::{Duration, Instant};

extern "C" {
    /// An autoinit property on the global object: init runs once, on first access; its value or exception is handled
    /// as for the engine's own autoinit properties. flags are JS_PROP_* bits.
    fn JS_DefineLazyGlobal(
        ctx: *mut JSContext,
        name: *const c_char,
        init: extern "C" fn(*mut JSContext, *mut c_void) -> JSValue,
        opaque: *mut c_void,
        flags: c_int,
    ) -> c_int;
    /// js_poll_interrupts_n for an embedder: 0, or -1 with the pending uncatchable exception when the handler stops the script.
    fn JS_ChargeInterrupt(ctx: *mut JSContext, units: i64) -> c_int;
    /// The rope-aware concatenation; takes both references.
    fn JS_ConcatStringsOwned(ctx: *mut JSContext, a: JSValue, b: JSValue) -> JSValue;
}

const PROP_CONFIGURABLE: c_int = 1;
const PROP_WRITABLE: c_int = 2;
const PROP_ENUMERABLE: c_int = 4;
const WC: c_int = PROP_WRITABLE | PROP_CONFIGURABLE;

/// A child that has not answered by now is a quadratic concatenation or a missed poll.
const HANG_AFTER: Duration = Duration::from_secs(30);
const MIB: usize = 1024 * 1024;

static INITS: AtomicU32 = AtomicU32::new(0);
static LAST_RC: AtomicI32 = AtomicI32::new(i32::MIN);

fn count_init() {
    INITS.fetch_add(1, Ordering::SeqCst);
}

/// Returns the C string behind opaque as the property's value.
extern "C" fn init_echo(ctx: *mut JSContext, opaque: *mut c_void) -> JSValue {
    count_init();
    // SAFETY: opaque is a leaked, NUL-terminated string (see define).
    unsafe {
        let s = std::ffi::CStr::from_ptr(opaque as *const c_char);
        JS_NewStringLen(ctx, s.as_ptr(), s.to_bytes().len() as _)
    }
}

extern "C" fn init_object(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    count_init();
    // SAFETY: ctx is the live context the engine passes.
    unsafe { JS_NewObject(ctx) }
}

extern "C" fn init_throw(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    count_init();
    // SAFETY: JS_Throw takes the string's reference and returns the exception marker.
    unsafe { JS_Throw(ctx, JS_NewStringLen(ctx, c"boom".as_ptr(), 4)) }
}

/// Reads its own global from inside init: the property is already a plain data property, so it reads undefined.
extern "C" fn init_self(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    count_init();
    // SAFETY: ctx is the live context the engine passes; the global and the read value are released.
    unsafe {
        let g = JS_GetGlobalObject(ctx);
        let own = JS_GetPropertyStr(ctx, g, c"lazySelf".as_ptr());
        let text: &[u8] = if own.tag == JS_TAG_UNDEFINED as i64 { b"inside:undefined" } else { b"inside:other" };
        JS_FreeValue(ctx, own);
        JS_FreeValue(ctx, g);
        JS_NewStringLen(ctx, text.as_ptr() as *const c_char, text.len() as _)
    }
}

/// Adds 300 properties to the global object from inside init, which moves its property table.
extern "C" fn init_grow(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    count_init();
    // SAFETY: ctx is the live context the engine passes; JS_SetPropertyStr takes the value's reference.
    unsafe {
        let g = JS_GetGlobalObject(ctx);
        for i in 0..300 {
            let name = CString::new(format!("grow{i}")).unwrap();
            JS_SetPropertyStr(ctx, g, name.as_ptr(), JS_NewStringLen(ctx, c"v".as_ptr(), 1));
        }
        JS_FreeValue(ctx, g);
        JS_NewObject(ctx)
    }
}

/// Runs script in init, then returns "returned": init changes its own property before handing back a value.
fn init_after_script(ctx: *mut JSContext, script: &std::ffi::CStr) -> JSValue {
    count_init();
    // SAFETY: ctx is the live context the engine passes; the eval's result is released.
    unsafe {
        let r = JS_Eval(ctx, script.as_ptr(), script.to_bytes().len() as _, c"<init>".as_ptr(), 0);
        JS_FreeValue(ctx, r);
        JS_NewStringLen(ctx, c"returned".as_ptr(), 8)
    }
}

extern "C" fn init_delete_self(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    init_after_script(ctx, c"delete globalThis.lazyDelSelf")
}

extern "C" fn init_accessor_self(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    init_after_script(
        ctx,
        c"Object.defineProperty(globalThis, 'lazyAccSelf', { get() { return 'getter'; }, configurable: true })",
    )
}

extern "C" fn init_frozen_self(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    init_after_script(
        ctx,
        c"Object.defineProperty(globalThis, 'lazyFrozenSelf', { value: 'own', writable: false, configurable: false, enumerable: false })",
    )
}

/// Asks for 8 MiB: refused under a 1 MiB heap, and the engine's refusal is the exception it returns.
extern "C" fn init_alloc(ctx: *mut JSContext, _opaque: *mut c_void) -> JSValue {
    count_init();
    let buf = vec![b'a'; 8 * MIB];
    // SAFETY: buf is valid for its length for the call.
    unsafe { JS_NewStringLen(ctx, buf.as_ptr() as *const c_char, buf.len() as _) }
}

/// A reference the callee will release: the clone's count is kept and its drop skipped.
fn owned(v: &Value<'_>) -> JSValue {
    let c = v.clone();
    let raw = c.as_raw();
    std::mem::forget(c);
    raw
}

fn install_natives<'js>(c: &Ctx<'js>) -> rquickjs::Result<()> {
    let g = c.globals();
    g.set(
        "charge",
        Function::new(c.clone(), |ctx: Ctx<'js>, units: f64| -> rquickjs::Result<i32> {
            // SAFETY: ctx is live.
            let rc = unsafe { JS_ChargeInterrupt(ctx.as_raw().as_ptr(), units as i64) };
            LAST_RC.store(rc, Ordering::SeqCst);
            if rc < 0 {
                return Err(rquickjs::Error::Exception);
            }
            Ok(rc)
        }),
    )?;
    g.set(
        "concat",
        Function::new(c.clone(), |ctx: Ctx<'js>, a: Value<'js>, b: Value<'js>| -> rquickjs::Result<Value<'js>> {
            // SAFETY: both references are owned and handed over.
            let r = unsafe { JS_ConcatStringsOwned(ctx.as_raw().as_ptr(), owned(&a), owned(&b)) };
            if r.tag == JS_TAG_EXCEPTION as i64 {
                return Err(rquickjs::Error::Exception);
            }
            // SAFETY: r is a fresh reference.
            Ok(unsafe { Value::from_raw(ctx.clone(), r) })
        }),
    )?;
    Ok(())
}

/// Defines each "name=kind=payload=flags" entry (kinds: echo, object, throw, alloc, self, grow, delself, accself, frozenself); returns the define's status.
fn define(c: &Ctx<'_>, defs: &str) -> Result<(), String> {
    for def in defs.split(',').filter(|d| !d.is_empty()) {
        let p: Vec<&str> = def.split('=').collect();
        let (name, kind, payload, flags) = (p[0], p[1], p[2], p[3].parse::<c_int>().unwrap());
        let init: extern "C" fn(*mut JSContext, *mut c_void) -> JSValue = match kind {
            "echo" => init_echo,
            "object" => init_object,
            "throw" => init_throw,
            "alloc" => init_alloc,
            "self" => init_self,
            "grow" => init_grow,
            "delself" => init_delete_self,
            "accself" => init_accessor_self,
            "frozenself" => init_frozen_self,
            other => return Err(format!("unknown kind {other}")),
        };
        let name = CString::new(name).unwrap().into_raw();
        let opaque = CString::new(payload).unwrap().into_raw() as *mut c_void;
        // SAFETY: name and opaque are leaked and so outlive the runtime.
        let rc = unsafe { JS_DefineLazyGlobal(c.as_raw().as_ptr(), name, init, opaque, flags) };
        if rc != 0 {
            let why = c.catch().as_exception().and_then(|e| e.message()).unwrap_or_default();
            return Err(format!("JS_DefineLazyGlobal returned {rc}: {why}"));
        }
    }
    Ok(())
}

/// Child half: QLG_DEFS, QLG_SCRIPT, QLG_HEAP, QLG_TICKS in the environment. Prints one tab-separated line.
#[test]
#[ignore]
fn qlg_child() {
    let Ok(script) = std::env::var("QLG_SCRIPT") else { return };
    no_core_record();
    let defs = std::env::var("QLG_DEFS").unwrap_or_default();
    let heap: usize = std::env::var("QLG_HEAP").ok().and_then(|h| h.parse().ok()).unwrap_or(256 * MIB);
    let ticks: u32 = std::env::var("QLG_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(MAX_INTERRUPT_TICKS);
    let _probe = super::EngineProbe::enter();
    let (rt, tripped, refused) = new_runtime(ticks, heap).expect("runtime");
    let ctx = Context::full(&rt).unwrap();
    let _engine = EngineGuard::new(&ctx);
    let (result, trace) = ctx.with(|c| {
        let _ = install_test_absorber(&c);
        install_natives(&c).expect("natives");
        let outcome = match define(&c, &defs) {
            Err(e) => format!("define-failed:{e}"),
            Ok(()) => match c.eval::<Coerced<String>, _>(script).catch(&c) {
                Ok(v) => format!("ok:{}", v.0),
                Err(e) => format!("threw:{e}"),
            },
        };
        let stop =
            stop_answer(tripped.get(), stack_overflowed(&c), refused.get().or(heap_refused(&c).then_some(Cause::Cap)));
        let result = match stop {
            Some(e) => format!("error:{}:{}", e.code, e.message),
            None => outcome,
        };
        let trace: Option<String> = c.globals().get("trace").ok();
        (result, trace.unwrap_or_default())
    });
    println!(
        "QLG={}\t{}\t{}\t{}",
        result.replace(['\n', '\t'], " "),
        INITS.load(Ordering::SeqCst),
        LAST_RC.load(Ordering::SeqCst),
        trace.replace(['\n', '\t'], " ")
    );
}

struct Out {
    /// ok:<value>, threw:<message>, error:<code>:<message>, or crash:/exit:/hung for a child that never answered.
    result: String,
    inits: u32,
    rc: i32,
    trace: String,
}

fn run(defs: &str, script: &str, heap: usize, ticks: Option<u32>) -> Out {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -c 0; exec \"$0\" --exact qjs_lazy_global_tests::qlg_child --ignored --nocapture"])
        .arg(std::env::current_exe().unwrap())
        .env("QLG_SCRIPT", script)
        .env("QLG_DEFS", defs)
        .env("QLG_HEAP", heap.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(t) = ticks {
        cmd.env("QLG_TICKS", t.to_string());
    }
    let mut child = cmd.spawn().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > HANG_AFTER {
            let _ = child.kill();
            let _ = child.wait();
            return Out { result: "hung".into(), inits: 0, rc: 0, trace: String::new() };
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut text = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().unwrap(), &mut text).unwrap();
    match text.lines().find_map(|l| l.strip_prefix("QLG=")) {
        Some(line) => {
            let f: Vec<&str> = line.split('\t').collect();
            Out {
                result: f[0].to_string(),
                inits: f[1].parse().unwrap(),
                rc: f[2].parse().unwrap(),
                trace: f.get(3).copied().unwrap_or("").to_string(),
            }
        }
        None => Out {
            result: match status.code() {
                Some(c) => format!("exit:{c}"),
                None => format!("crash:{status:?}"),
            },
            inits: 0,
            rc: 0,
            trace: String::new(),
        },
    }
}

fn lazy(defs: &str, script: &str) -> Out {
    run(defs, script, 256 * MIB, None)
}

const CPU_ANSWER: &str = "error:cpu-budget:script CPU budget exhausted";

// JS_DefineLazyGlobal

#[test]
fn a_lazy_global_runs_its_init_once_across_repeated_reads() {
    let o = lazy(
        &format!("lazyOnce=echo=lazy-value={WC}"),
        "var a = lazyOnce, b = lazyOnce, c = typeof lazyOnce; var d = globalThis.lazyOnce; [a, b, c, d].join(',')",
    );
    assert_eq!(o.result, "ok:lazy-value,lazy-value,string,lazy-value");
    assert_eq!(o.inits, 1, "init ran once");
}

#[test]
fn a_lazy_global_is_not_materialized_while_nothing_reads_it() {
    let o =
        lazy(&format!("lazyNever=echo=x={WC}"), "String(Object.getOwnPropertyNames(globalThis).includes('lazyNever'))");
    assert_eq!(o.result, "ok:true", "the name is listed");
    assert_eq!(o.inits, 0, "listing the names does not run init");
}

#[test]
fn the_value_init_returns_is_the_one_value_every_read_sees() {
    let o = lazy(
        &format!("lazyObj=object=={WC}"),
        "String(lazyObj === lazyObj && lazyObj === globalThis.lazyObj && typeof lazyObj === 'object')",
    );
    assert_eq!(o.result, "ok:true");
    assert_eq!(o.inits, 1);
}

#[test]
fn each_lazy_global_gets_its_own_opaque_pointer() {
    let o = lazy(&format!("lazyP=echo=first={WC},lazyQ=echo=second={WC}"), "lazyQ + ',' + lazyP + ',' + lazyQ");
    assert_eq!(o.result, "ok:second,first,second");
    assert_eq!(o.inits, 2);
}

#[test]
fn a_lazy_global_materializes_as_a_data_property_with_the_flags_given() {
    let desc = "var d = Object.getOwnPropertyDescriptor(globalThis, 'lazyD'); \
        [d.value, d.writable, d.configurable, d.enumerable, 'get' in d].join(',')";
    let wc = lazy(&format!("lazyD=echo=v={WC}"), desc);
    assert_eq!(wc.result, "ok:v,true,true,false,false");
    let all = lazy(&format!("lazyD=echo=v={}", WC | PROP_ENUMERABLE), desc);
    assert_eq!(all.result, "ok:v,true,true,true,false");
    let none = lazy("lazyD=echo=v=0", desc);
    assert_eq!(none.result, "ok:v,false,false,false,false");
    assert_eq!(none.inits, 1, "reading the descriptor runs init once");
}

#[test]
fn a_non_writable_non_configurable_lazy_global_refuses_assignment_and_delete() {
    let o = lazy(
        "lazyRO=echo=v=0",
        "var s = Reflect.set(globalThis, 'lazyRO', 'x'), d = Reflect.deleteProperty(globalThis, 'lazyRO'); [s, d, lazyRO].join(',')",
    );
    assert_eq!(o.result, "ok:false,false,v");
}

#[test]
fn a_non_enumerable_lazy_global_is_listed_by_name_but_absent_from_for_in() {
    let o = lazy(
        &format!("lazyHidden=echo=v={WC},lazyShown=echo=v={}", WC | PROP_ENUMERABLE),
        "var seen = []; for (var k in globalThis) { if (k.indexOf('lazy') === 0) seen.push(k); } \
         var names = Object.getOwnPropertyNames(globalThis); \
         [seen.join('+'), names.includes('lazyHidden'), names.includes('lazyShown'), Object.keys(globalThis).includes('lazyHidden')].join(',')",
    );
    assert_eq!(o.result, "ok:lazyShown,true,true,false");
}

#[test]
fn a_lazy_global_can_be_overwritten_before_and_after_its_first_read() {
    let before = lazy(&format!("lazyB=echo=v={WC}"), "lazyB = 1; lazyB = 2; String(lazyB)");
    assert_eq!(before.result, "ok:2");
    let after = lazy(&format!("lazyA2=echo=v={WC}"), "var first = lazyA2; lazyA2 = 'next'; first + ',' + lazyA2");
    assert_eq!(after.result, "ok:v,next");
    assert_eq!(after.inits, 1, "an overwrite after the first read does not run init again");
}

#[test]
fn a_writable_lazy_global_takes_an_assignment() {
    let o = lazy(&format!("lazyW=echo=v={WC}"), "lazyW = 'replaced'; lazyW");
    assert_eq!(o.result, "ok:replaced");
}

#[test]
fn a_configurable_lazy_global_can_be_deleted_unread_and_redefined() {
    let gone = lazy(&format!("lazyDel=echo=v={WC}"), "var r = delete globalThis.lazyDel; r + ',' + typeof lazyDel");
    assert_eq!(gone.result, "ok:true,undefined");
    assert_eq!(gone.inits, 0, "a deleted global is never built");
    let redefined = lazy(
        &format!("lazyRe=echo=v={WC}"),
        "Object.defineProperty(globalThis, 'lazyRe', { value: 'mine', writable: true, configurable: true }); lazyRe",
    );
    assert_eq!(redefined.result, "ok:mine");
    assert_eq!(redefined.inits, 1, "a redefinition builds the property first, as assigning to it does");
}

#[test]
fn an_exception_thrown_by_init_reaches_the_reading_script() {
    let caught = lazy(&format!("lazyT=throw=x={WC}"), "try { lazyT; 'no throw' } catch (e) { 'caught:' + e }");
    assert_eq!(caught.result, "ok:caught:boom");
    assert_eq!(caught.inits, 1);
    let uncaught = lazy(&format!("lazyT=throw=x={WC}"), "lazyT; 'unreachable'");
    assert!(uncaught.result.starts_with("threw:") && uncaught.result.contains("boom"), "got {}", uncaught.result);
}

#[test]
fn a_second_read_after_a_failed_init_sees_undefined_and_does_not_run_init_again() {
    let o = lazy(
        &format!("lazyF=throw=x={WC}"),
        "var first; try { lazyF; first = 'no throw'; } catch (e) { first = 'caught:' + e; } \
         [first, typeof lazyF, String(lazyF), String(globalThis.lazyF)].join(',')",
    );
    assert_eq!(o.result, "ok:caught:boom,undefined,undefined,undefined");
    assert_eq!(o.inits, 1, "a failed init is not retried");
}

#[test]
fn defining_a_name_that_exists_throws_a_type_error_and_returns_minus_one() {
    for defs in [format!("lazyX=echo=a={WC},lazyX=echo=b={WC}"), format!("Array=echo=a={WC}")] {
        let o = lazy(&defs, "'unreachable'");
        assert!(
            o.result.starts_with("define-failed:JS_DefineLazyGlobal returned -1:")
                && o.result.contains("already defined"),
            "got {}",
            o.result
        );
        assert_eq!(o.inits, 0, "nothing was built");
    }
}

#[test]
fn init_that_reads_its_own_global_sees_undefined_and_runs_once() {
    let o = lazy(&format!("lazySelf=self=={WC}"), "lazySelf + ',' + lazySelf");
    assert_eq!(o.result, "ok:inside:undefined,inside:undefined");
    assert_eq!(o.inits, 1);
}

#[test]
fn init_that_grows_the_global_object_leaves_the_value_stored() {
    let o = lazy(
        &format!("lazyGrow=grow=={WC}"),
        "var a = lazyGrow; [typeof a, a === lazyGrow, a === globalThis.lazyGrow, globalThis.grow0, globalThis.grow299].join(',')",
    );
    assert_eq!(o.result, "ok:object,true,true,v,v");
    assert_eq!(o.inits, 1);
}

#[test]
fn init_that_deletes_its_own_global_leaves_it_deleted() {
    // Requested non-configurable: the property is configurable while init runs, so init can delete it.
    let o = lazy(
        "lazyDelSelf=delself==0",
        "var t = typeof lazyDelSelf; [t, Object.getOwnPropertyNames(globalThis).includes('lazyDelSelf')].join(',')",
    );
    assert_eq!(o.result, "ok:undefined,false");
    assert_eq!(o.inits, 1);
    let read = lazy(&format!("lazyDelSelf=delself=={WC}"), "try { lazyDelSelf; 'value' } catch (e) { e.name }");
    assert_eq!(read.result, "ok:ReferenceError", "init's value does not bring a deleted global back");
    assert_eq!(read.inits, 1);
}

#[test]
fn init_that_redefines_its_global_as_an_accessor_keeps_the_accessor() {
    let o = lazy(
        &format!("lazyAccSelf=accself=={WC}"),
        "var v = lazyAccSelf, d = Object.getOwnPropertyDescriptor(globalThis, 'lazyAccSelf'); \
         [v, typeof d.get, 'value' in d, d.configurable].join(',')",
    );
    assert_eq!(o.result, "ok:getter,function,false,true");
    assert_eq!(o.inits, 1);
}

#[test]
fn init_that_redefines_its_global_as_a_frozen_data_property_keeps_it_frozen() {
    let o = lazy(
        &format!("lazyFrozenSelf=frozenself=={WC}"),
        "var v = lazyFrozenSelf, d = Object.getOwnPropertyDescriptor(globalThis, 'lazyFrozenSelf'); \
         [v, d.value, d.writable, d.configurable, d.enumerable].join(',')",
    );
    assert_eq!(
        o.result, "ok:own,own,false,false,false",
        "init's value must not change a non-writable, non-configurable property"
    );
    assert_eq!(o.inits, 1);
}

#[test]
fn a_refused_allocation_inside_init_ends_the_call_uncatchably() {
    let script = "var trace = ''; try { lazyA; trace += 'read'; } catch (e) { trace += 'caught'; } finally { trace += 'finally'; } 'survived'";
    let o = run(&format!("lazyA=alloc=x={WC}"), script, MIN_SCRIPT_HEAP_BYTES, None);
    assert_eq!(o.result, HEAP_ANSWER);
    assert!(!o.trace.contains("caught") && !o.trace.contains("read"), "script ran on after the refusal: {}", o.trace);
    // Control: the same define with an init that fits answers normally, so the heap is what stops the call above.
    let ok = run(&format!("lazyA=echo=x={WC}"), script, MIN_SCRIPT_HEAP_BYTES, None);
    assert_eq!(ok.result, "ok:survived");
}

// JS_ChargeInterrupt

const CHARGE_LOOP: &str = "for (var i = 0; i < 1000; i++) { charge(1e12); }";

#[test]
fn a_charge_under_a_small_tick_cap_stops_the_call_and_returns_minus_one() {
    let o = run("", &format!("var trace = ''; {CHARGE_LOOP} trace = 'after'; 'done'"), 256 * MIB, Some(3));
    assert_eq!(o.result, CPU_ANSWER);
    assert_eq!(o.rc, -1, "the stopping charge returned -1");
    assert_eq!(o.trace, "", "no script ran after the stop");
}

#[test]
fn a_charge_under_an_ample_cap_returns_zero_and_the_script_continues() {
    let o = run(
        "",
        "var r = []; for (var i = 0; i < 20; i++) { r.push(charge(1e12)); } r.push(charge(1)); r.join(',')",
        256 * MIB,
        None,
    );
    assert_eq!(o.result, format!("ok:{}", ["0"; 21].join(",")));
    assert_eq!(o.rc, 0);
}

#[test]
fn a_negative_or_extreme_charge_credits_nothing_and_the_call_continues() {
    // i64::MIN is what 2^63 and -1e30 become in the native's cast; none of them may give the tick back.
    let only_negative = run(
        "",
        "var r = []; for (var i = 0; i < 100; i++) { r.push(charge(-1)); r.push(charge(-9223372036854775808)); r.push(charge(-1e30)); } \
         r.length + ':' + r[0] + r[299]",
        256 * MIB,
        Some(3),
    );
    assert_eq!(only_negative.result, "ok:300:00");
    assert_eq!(only_negative.rc, 0);
    // A credit would let the positive charges that follow slip past the handler; the stop still comes on time.
    let mixed = run(
        "",
        "var trace = ''; for (var i = 0; i < 1000; i++) { charge(-1e30); charge(1e12); } trace = 'after'; 'done'",
        256 * MIB,
        Some(3),
    );
    assert_eq!(mixed.result, CPU_ANSWER);
    assert_eq!(mixed.rc, -1);
    assert_eq!(mixed.trace, "");
}

#[test]
fn the_stop_a_charge_raises_is_uncatchable() {
    let script = format!(
        "var trace = ''; try {{ {CHARGE_LOOP} }} catch (e) {{ trace += 'caught'; }} finally {{ trace += 'finally'; }} trace += 'after'; 'survived'"
    );
    let o = run("", &script, 256 * MIB, Some(3));
    assert_eq!(o.result, CPU_ANSWER);
    assert_eq!(o.rc, -1);
    assert!(!o.trace.contains("caught") && !o.trace.contains("after"), "script absorbed the stop: {}", o.trace);
}

// JS_ConcatStringsOwned

#[test]
fn concatenating_two_strings_gives_their_join() {
    let o = lazy(
        "",
        "var a = concat('ab', 'cd'), b = concat('', 'x'), c = concat('x', ''), d = concat('', ''); \
         [a, b, c, d === '', typeof a].join(',')",
    );
    assert_eq!(o.result, "ok:abcd,x,x,true,string");
}

#[test]
fn concatenation_matches_the_plus_operator_for_every_width_and_length() {
    let o = lazy(
        "",
        r##"
var narrow = ['', 'a', 'a'.repeat(512), 'a'.repeat(513), 'a'.repeat(8192), 'a'.repeat(8193)];
var wide = ['€', '€'.repeat(600), '😀', '€'.repeat(8193)];
var all = narrow.concat(wide), bad = [];
for (var i = 0; i < all.length; i++) for (var j = 0; j < all.length; j++) {
    var got = concat(all[i], all[j]), want = all[i] + all[j];
    if (got !== want || got.length !== want.length || !Object.is(got.charCodeAt(got.length - 1), want.charCodeAt(want.length - 1)))
        bad.push(i + ':' + j);
}
bad.length ? 'differs ' + bad.join(' ') : 'same'
"##,
    );
    assert_eq!(o.result, "ok:same");
}

#[test]
fn a_chain_of_a_million_appends_builds_a_rope_not_a_quadratic_copy() {
    let o = lazy(
        "",
        "var s = ''; for (var i = 0; i < 1000000; i++) { s = concat(s, 'k'); } \
         [s.length, s.charCodeAt(999999), s === 'k'.repeat(1000000)].join(',')",
    );
    assert_eq!(o.result, "ok:1000000,107,true", "a flat copy per append would exceed the child's deadline");
    let left = lazy(
        "",
        "var s = ''; for (var i = 0; i < 1000000; i++) { s = concat('k', s); } [s.length, s === 'k'.repeat(1000000)].join(',')",
    );
    assert_eq!(left.result, "ok:1000000,true");
}

#[test]
fn both_operands_survive_a_concatenation_that_names_one_string_twice() {
    let o = lazy(
        "",
        "var s = 'ab'.repeat(300), twin = ['ab'.repeat(300)].join(''); var t = 0; \
         for (var i = 0; i < 20000; i++) { t += concat(s, s).length; } \
         [t, s === twin, s.length, concat(s, s) === twin + twin].join(',')",
    );
    assert_eq!(o.result, "ok:24000000,true,600,true");
}

#[test]
fn concatenation_releases_both_operands_so_a_long_run_stays_inside_the_heap() {
    // 80 MB of operands pass through a 16 MiB heap: a reference the export kept would exhaust it.
    let o = run(
        "",
        "var n = 0; for (var i = 0; i < 20000; i++) { var a = 'x'.repeat(2000) + i, b = 'y'.repeat(2000) + i; n += concat(a, b).length; } 'n=' + n",
        16 * MIB,
        None,
    );
    assert!(o.result.starts_with("ok:n=8"), "got {}", o.result);
}
