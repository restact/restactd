//! `js-runner` — the shared JavaScript interpreter verb (ADR-0024).
//!
//! ONE trusted component, built once by the maintainer. The host stores a user's
//! JavaScript as the verb's *source* representation and, at invoke time, frames
//! the script together with the request input and runs it through this runner;
//! the JS is *interpreted* by embedded QuickJS (never compiled on the host),
//! inside the same wasmtime sandbox and fuel/epoch/memory limits as any verb.
//!
//! Frame (host → runner), so the 0.1.0 `invoke(payload)` carries both the
//! script and the request input without a new WIT import:
//!
//!   [0x52 0x41]       magic "RA"
//!   [mode]            0x01 = run, 0x02 = compile-only validate (ADR-0024),
//!                     0x03 = run of an HTTP verb (ADR-0161 D16); bit 0x80 set means a heap cap follows
//!   [u32 LE]          heap cap in bytes (ONLY when mode bit 0x80 is set; ADR-0171). It can only
//!                     lower the 24 MiB heap, and a cap under 1 MiB is a malformed frame
//!   [u32 LE]          script byte length
//!   [script bytes]
//!   [request input bytes]
//!
//! The user writes `function invoke(input) { ... }`; in an HTTP verb (mode 0x03) a script may define
//! `function handle(input)` instead and return `{status, headers, body}`. The runner exposes the host
//! capabilities as JS globals — `log` and `console.{log,info,debug,warn,error}`, `compose(verb, input)`,
//! `composeLimited(verb, input, {fuel, wallMs})`,
//! `publish(topic, name, data)` (event.publish, ADR-0030; gated by the event grant) and `publishEphemeral(…)`,
//! `obj.get(k)`/`obj.set(k, v)`/`obj.getAt(path, k)`/`obj.getManyAt(path, names, {maxBytes}?)`,
//! `obj.updateAt(path, k, v)`/`obj.updateAtIf(…)`,
//! `obj.query(opts)`/`obj.querySelect(opts)`,
//! `obj.remove(k)`/`obj.removeAt(path, k)`/`obj.removeAtIf(…)`, `obj.delete()`/`obj.deleteAt(path)`,
//! `obj.removeBytes()`/`obj.removeBytesAt(path)`, and the ambient caller
//! identity `caller.subject()`/`caller.isAnonymous()`/`caller.roles()`/
//! `caller.scopes()`/`caller.groups()`/`caller.claim(name)` (ADR-0027), and the HTTP view of the
//! frame, `request.method()`/`request.header(name)`/`request.query(name)`/`request.queryAll(name)` and `response.setStatus(n)`/`setHeader(n, v)`/
//! `setContentType(v)` (ADR-0161 D6) — each
//! bridging to the matching WIT import. Per-verb authority (grants, ACLs, call
//! graph) is still
//! enforced by the host exactly as for a hand-written wasm verb; `caller` is
//! ambient (read-only, no grant), like `log`. The ONE exception is
//! `caller.invoker()` (ADR-0084): unlike every other `caller.*` binding, it is
//! NOT ambient — the host ends the verb unless it was deployed with the
//! `?invoker=1` grant and every call on the way down passes the originator on.
//!
//! The one environment value the runner reads is `RESTACT_JS_MAX_TICKS`, set by an embedder with no
//! wasm fuel to lower the interrupt-tick cap (it can never raise it; see `tick_cap`). restactd gives
//! guests an empty environment, so the built-in cap always applies there.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;
#[cfg(test)]
mod console_tests;
#[cfg(test)]
mod finalization_registry_tests;
mod heap;
#[cfg(test)]
mod heap_alloc_tests;
#[cfg(test)]
mod heap_cap_tests;
#[cfg(test)]
mod heap_code_tests;
#[cfg(test)]
mod host_lazy_tests;
#[cfg(test)]
mod internal_error_tests;
mod lazy;
#[cfg(test)]
mod max_bytes_tests;
#[cfg(test)]
mod memlimit_fork_tests;
#[cfg(test)]
mod oom_shape_tests;
#[cfg(test)]
mod pending_jobs_tests;
#[cfg(test)]
mod promise_jobs_tests;
#[cfg(test)]
mod qjs_fork_fix_tests;
#[cfg(test)]
mod qjs_lazy_global_tests;
#[cfg(test)]
mod rebase_regression_tests;
#[cfg(test)]
mod refusal_backstop_tests;
#[cfg(test)]
mod rope_compare_tests;
#[cfg(test)]
mod stack_interrupt_tests;
#[cfg(test)]
mod stack_overflow_tests;
mod web;
#[cfg(test)]
mod web_clone_tests;
#[cfg(test)]
mod web_crypto_tests;
#[cfg(test)]
mod web_heap_measure;
#[cfg(test)]
mod web_hostile_tests;
#[cfg(test)]
mod web_lazy_tests;
#[cfg(test)]
mod web_misc_tests;
#[cfg(test)]
mod web_text_tests;
#[cfg(test)]
mod web_url_tests;

use bindings::rest_act::plugin::host::LogLevel;
#[cfg(not(test))]
use bindings::rest_act::plugin::host::{api_root, log};
#[cfg(not(test))]
use bindings::rest_act::plugin::{compose, llm, object};
use bindings::rest_act::plugin::{event, identity, request, response};
#[cfg(test)]
use host_double::{compose, llm, object};
#[cfg(test)]
mod host_double;
use bindings::{Guest, InvocationError, Payload};
#[cfg(test)]
use console_tests::{api_root, log};

use std::cell::{Cell, RefCell};
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::ffi::c_int;
use std::hash::BuildHasherDefault;
use std::rc::Rc;

use rquickjs::convert::Coerced;
use rquickjs::function::{Opt, Rest};
use rquickjs::object::{Filter, Property};
use rquickjs::FromJs;
use rquickjs::{
    qjs, Array, ArrayBuffer, CatchResultExt, CaughtError, Context, Ctx, Exception, Function, IntoJs, Module, Object,
    Persistent, Promise, Runtime, Value,
};

use lazy::Lazy;

struct Component;

/// Frame prefix: ASCII "RA". Byte 2 is the mode: run, compile-only validate, or the run of an HTTP verb.
const FRAME_PREFIX: [u8; 2] = [0x52, 0x41];
/// Run mode: evaluate the script and call its `invoke(input)`.
const FRAME_RUN: u8 = 0x01;
/// Validate mode: compile-only syntax check, no execution (ADR-0024).
const FRAME_VALIDATE: u8 = 0x02;
/// Run mode of a verb deployed with `http=true` (ADR-0161 D16).
const FRAME_HTTP: u8 = 0x03;
/// Bit of the mode byte that says a u32 heap cap follows it (ADR-0171).
const FRAME_OPTIONS: u8 = 0x80;

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.into() }
}

/// A parsed frame, borrowing the payload so a call holds no second copy of a large input: the mode
/// without the options flag, the call's heap cap when the frame carries one (ADR-0171), the script
/// and the input.
#[derive(Debug)]
struct Frame<'a> {
    mode: u8,
    heap_cap: Option<u32>,
    script: &'a [u8],
    input: &'a [u8],
}

/// Split a host-supplied frame into its parts. Fails closed: a payload that is not a valid frame is
/// an `Err(message)`, never an out-of-bounds read. Pure (no `bindings` dependency) so it is
/// unit-testable; the caller wraps the message in an `internal` `InvocationError`. The host's
/// `frame()` is the mirror encoder of the unflagged layout, and the two MUST stay in sync (the host
/// has the round-trip test, the runner has `parse_frame_*` below).
///
/// The layout is in the module header (ADR-0024, ADR-0171); any option bit but 0x80, or an unknown
/// mode, is malformed.
fn parse_frame(payload: &[u8]) -> Result<Frame<'_>, &'static str> {
    if payload.len() < 7 || payload[0..2] != FRAME_PREFIX {
        return Err("missing or unrecognized script frame");
    }
    let flagged = payload[2] & FRAME_OPTIONS != 0;
    let mode = payload[2] & !FRAME_OPTIONS;
    if !matches!(mode, FRAME_RUN | FRAME_VALIDATE | FRAME_HTTP) {
        return Err("unknown script frame mode");
    }
    let mut at = 3;
    let heap_cap = if flagged {
        let b = payload.get(at..at + 4).ok_or("frame heap cap cut off")?;
        at += 4;
        let cap = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if (cap as usize) < MIN_SCRIPT_HEAP_BYTES {
            return Err("frame heap cap below the minimum");
        }
        Some(cap)
    } else {
        None
    };
    let b = payload.get(at..at + 4).ok_or("frame script length cut off")?;
    at += 4;
    let len = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let rest = &payload[at..];
    if len > rest.len() {
        return Err("frame script length out of bounds");
    }
    Ok(Frame { mode, heap_cap, script: &rest[..len], input: &rest[len..] })
}

/// The heap a call runs under: the frame's cap can only lower the built-in heap, and a cap above it
/// gives the built-in heap rather than an error (ADR-0171 D2). The floor clamp is belt and braces
/// with `parse_frame`'s check.
fn effective_heap(cap: Option<u32>) -> usize {
    cap.map_or(SCRIPT_HEAP_BYTES, |c| (c as usize).clamp(MIN_SCRIPT_HEAP_BYTES, SCRIPT_HEAP_BYTES))
}

/// Sentinel embedded in a host-capability error's message so an UNCAUGHT host
/// error is recoverable with its ORIGINAL structured code (e.g. `property-final`
/// → 409, `forbidden` → 403), while a script-level throw — INCLUDING a host error
/// the script caught and replaced — is a plain `script-error`. SOH (0x01)
/// delimiters never appear in QuickJS diagnostics or normal source. Only the
/// FINAL propagating exception is inspected, so a swallowed host error cannot leak
/// its code or detail (review H1).
const HOST_ERR_TAG: &str = "\u{1}restact-host-error\u{1}";

/// The script heap. The host decides it (`SCRIPT_HEAP_BYTES` in `host/src/wasm_exec/frame.rs`) and
/// derives the `get-bytes` read cap from it; a host unit test fails if the two drift (ADR-0126 D5).
const SCRIPT_HEAP_BYTES: usize = 24 * 1024 * 1024;
/// The smallest per-call heap cap a frame may carry: the measured minimum that runs a trivial
/// script with every global defined, rounded up to a whole MiB (ADR-0171 D3). The floor keeps the
/// cap at a size where a trivial script still runs.
const MIN_SCRIPT_HEAP_BYTES: usize = 1024 * 1024;

/// A tick is one call of the interrupt handler, about every 10,000 QuickJS poll points. The cap on
/// ticks is the runner's bound on a runaway script loop, for hosts that meter no fuel. It sits above
/// the host's per-verb fuel ceiling (`DEFAULT_MAX_VERB_FUEL`, 100G), so under restactd's default
/// ceiling the fuel and wall limits fire first; a host test pins
/// `MAX_INTERRUPT_TICKS * MIN_FUEL_PER_TICK >= DEFAULT_MAX_VERB_FUEL`. `MIN_FUEL_PER_TICK` is the
/// fuel one tick costs on the cheapest workload measured, an empty `while(true){}` (about 504,000
/// fuel per tick, where a call loop costs several million), halved for margin. As a floor from first
/// principles, an inline poll costs at least about 8 fuel, so a tick costs at least about 80,000,
/// and 4e6 * 8e4 = 3.2e11 still reaches the ceiling.
const MAX_INTERRUPT_TICKS: u32 = 4_000_000;
const MIN_FUEL_PER_TICK: u64 = 250_000;
const _: () = assert!(MAX_INTERRUPT_TICKS as u64 * MIN_FUEL_PER_TICK >= 100_000_000_000);

/// Handler calls allowed after a trip before the instance is stopped. After a trip each further
/// call means the script ran about 10,000 more poll points, so a legitimate unwind never gets here.
const BACKSTOP_CALLS: u32 = 8;
/// The same after a stack overflow, sized so a swallowing builtin's unwind never reaches it. Past 4096
/// overflow polls the call ends in a wasm trap, not `memory-limit`; 4096 is empirical (ADR-0186).
const OVERFLOW_BACKSTOP_CALLS: u32 = 4096;
/// Exit code of the native backstop (tests only; on wasm the instance traps).
#[cfg(not(target_arch = "wasm32"))]
const BACKSTOP_EXIT: i32 = 97;

/// Bytes of shadow stack a script may use before the engine's uncatchable overflow. It binds before the host's
/// 1 MiB native stack for interpreted recursion; the measurements and the `JSON.parse` exception are in ADR-0186.
const STACK_LIMIT_BYTES: usize = 192 * 1024;
/// The fixed detail of a stack overflow's `memory-limit`: no script or engine text rides on it.
const STACK_LIMIT_DETAIL: &str = "script stack limit exceeded";

/// Create a QuickJS runtime with engine-level limits set BELOW the wasm sandbox
/// ceilings, so a runaway script is stopped by the engine (interrupt, stack overflow, heap cap)
/// before tripping the outer wasm stack/memory trap — defense-in-depth atop the host's
/// fuel/epoch/memory limits, and a cleaner error than a raw wasm trap.
/// The interrupt handler bounds CPU for hosts with no fuel: after `max_ticks` calls it aborts the
/// script and keeps doing so. Script code cannot catch the abort, and the returned flag lets the
/// caller report `cpu-budget` whatever error the abort surfaced as. The builtins that catch an
/// error pass it on, so a trip ends the call where it is raised. Should a helper ever let the script resume, the handler
/// stops the whole instance (a wasm trap, not `cpu-budget`) once it is called `BACKSTOP_CALLS` more times after the trip.
/// The vendored QuickJS (ADR-0182) charges its native
/// builtins by the work they do, so they reach the handler about every 10M fuel; what it does not
/// charge (a realloc's copy of a heap-sized block, compilation, hashing and the rest of `quickjs/POLL-INVENTORY.md`)
/// still needs a host with no fuel to bring its own wall-clock bound. `max_ticks` is at most
/// `MAX_INTERRUPT_TICKS`; an embedder lowers it through `RESTACT_JS_MAX_TICKS` (see `tick_cap`).
/// A stack overflow or a refused allocation is handled the same way without a trip: the engine remembers it
/// (`stack_overflowed`, `heap_refused`) and the handler stops the script at each poll. After a refusal the engine ends
/// the call itself (at every poll, when a native call returns and at the entry of a catch or finally clause), so those calls
/// are not counted toward `BACKSTOP_CALLS`; after an overflow the handler counts them toward `OVERFLOW_BACKSTOP_CALLS`, since the overflow error alone stops
/// nothing a builtin swallows. `run_mode` reports `memory-limit`
/// instead of `cpu-budget` for a refusal, and `cpu-budget` for a trip whatever else the engine flagged. The host imports
/// check the handler's trip and the engine's flags too (`live`), and the answer checks them, since a callback can return a value
/// after a stop.
fn new_runtime(max_ticks: u32, heap: usize) -> Result<(Runtime, Rc<Cell<bool>>, heap::Record), InvocationError> {
    // The counting allocator owns the heap cap (< the host's 32 MiB memory limiter, so this one
    // bites) and records a refusal; `set_memory_limit` would refuse first and leave no record.
    let heap_alloc = heap::CountingAlloc::deferred();
    heap_alloc.register();
    let (refused, cap) = (heap_alloc.record(), heap_alloc.cap());
    let rt = Runtime::new_with_alloc(heap_alloc).map_err(|e| err("internal", e.to_string()))?;
    ENGINE.with(|e| e.set(std::ptr::null_mut()));
    TRIPPED.with(|t| t.set(false));
    cap.set(heap);
    // Stack cap, measured in the shadow stack, which the vendored QuickJS checks on wasm32 (ADR-0182).
    // Interpreted recursion reaches it before Wasmtime's 1 MiB native stack (see `STACK_LIMIT_BYTES`), so
    // the overflow is uncatchable and `run_mode` reports it, not the engine's trap.
    rt.set_max_stack_size(STACK_LIMIT_BYTES);
    let tripped = Rc::new(Cell::new(false));
    TRIP_FLAG.with(|f| *f.borrow_mut() = Some(tripped.clone()));
    POLL.with(|p| p.set(PollState { ticks: 0, max: max_ticks, after_trip: 0, after_overflow: 0 }));
    rt.set_interrupt_handler(Some(Box::new(poll_tick)));
    Ok((rt, tripped, refused))
}

/// Stop the instance: a wasm trap in the component, a distinct process exit natively (the unit
/// tests run the case in a child process). Never returns.
fn backstop() -> ! {
    #[cfg(target_arch = "wasm32")]
    core::arch::wasm32::unreachable();
    #[cfg(not(target_arch = "wasm32"))]
    std::process::exit(BACKSTOP_EXIT);
}

extern "C" {
    /// Defined by the vendored QuickJS (ADR-0182), declared in no header: whether this runtime ever raised its
    /// stack overflow. Only the engine sets it, so a script cannot, and a swallowing builtin cannot clear it.
    fn JS_HasStackOverflowed(rt: *mut rquickjs::qjs::JSRuntime) -> bool;
    /// The same for a refused allocation: set where the engine meets the refusal, whether or not it reports it.
    fn JS_HasHeapRefused(rt: *mut rquickjs::qjs::JSRuntime) -> bool;
}

thread_local! {
    /// The live runtime's pointer, for the interrupt handler, which runs with no context in hand and
    /// whose runtime rquickjs does not expose. `run_mode` sets it once its context exists and clears it
    /// before the runtime is dropped; `new_runtime` clears it, so a runtime nobody registered reads false.
    static ENGINE: Cell<*mut rquickjs::qjs::JSRuntime> = const { Cell::new(std::ptr::null_mut()) };
    /// Whether the handler tripped the tick cap in this call, for the host imports and the handle-return check, which have no
    /// handle on the `Rc` `new_runtime` returns. `new_runtime` clears it.
    static TRIPPED: Cell<bool> = const { Cell::new(false) };
    /// The handler's counters for the call in progress; `new_runtime` resets them. Native code that charges the interrupt budget
    /// (`web::meter`, through `JS_ChargeInterrupt`) reaches the same handler, so a trip from either reads the same.
    static POLL: Cell<PollState> = const { Cell::new(PollState { ticks: 0, max: 0, after_trip: 0, after_overflow: 0 }) };
    /// The flag `new_runtime` returned, so a trip raised by native code reaches the caller's copy.
    static TRIP_FLAG: RefCell<Option<Rc<Cell<bool>>>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy)]
struct PollState {
    ticks: u32,
    max: u32,
    after_trip: u32,
    after_overflow: u32,
}

/// One tick of the interrupt budget: the engine's handler at every poll that reaches it, a `web::meter` charge for native work
/// included. True when the script must stop.
fn poll_tick() -> bool {
    // Every call reads the clock, the overflow branch included, so a host with no fuel can end a runaway
    // script by trapping in the import (ADR-0182, the clock-trap contract).
    core::hint::black_box(std::time::Instant::now());
    // After an overflow or a refusal the engine polls at every call and backward branch, and this stops the
    // script before a tick is counted: neither is a trip, so a swallow on a host with a small cap still ends
    // `memory-limit` (`run_mode`). Only an overflow's calls count toward the backstop: after a refusal the engine
    // ends every call itself, however many disposers or handlers a script has queued (ADR-0179 D9).
    if stopping_in_engine() {
        if stack_overflowed_in_engine() {
            let mut s = POLL.with(Cell::get);
            s.after_overflow += 1;
            POLL.with(|p| p.set(s));
            if s.after_overflow > OVERFLOW_BACKSTOP_CALLS {
                backstop();
            }
        }
        return true;
    }
    let mut s = POLL.with(Cell::get);
    s.ticks = s.ticks.saturating_add(1);
    if s.ticks > s.max {
        TRIPPED.with(|t| t.set(true));
        TRIP_FLAG.with(|f| {
            if let Some(flag) = f.borrow().as_ref() {
                flag.set(true);
            }
        });
    }
    let tripped = tripped_in_handler();
    if tripped {
        s.after_trip += 1;
    }
    POLL.with(|p| p.set(s));
    if tripped && s.after_trip > BACKSTOP_CALLS {
        backstop();
    }
    tripped
}

/// Whether the engine is stopping the script: it raised its stack overflow or met a refused allocation.
fn stopping_in_engine() -> bool {
    stack_overflowed_in_engine() || heap_refused_in_engine()
}

/// Whether the engine's heap-refused flag is set in the registered runtime.
fn heap_refused_in_engine() -> bool {
    let rt = ENGINE.with(|e| e.get());
    // SAFETY: as in `stack_overflowed_in_engine`.
    !rt.is_null() && unsafe { JS_HasHeapRefused(rt) }
}

/// The answer a stopped call ends with, from the stops in the order `run_mode` reports them: a trip, then a stack overflow,
/// then a refusal. Nothing the script computed after the stop is read, so the text is fixed.
fn stop_answer(tripped: bool, overflowed: bool, refused: Option<heap::Cause>) -> Option<InvocationError> {
    if tripped {
        return Some(cpu_budget());
    }
    if overflowed {
        return Some(stack_limit());
    }
    refused.map(|cause| {
        err(
            "memory-limit",
            match cause {
                heap::Cause::Cap => "script heap limit exceeded",
                heap::Cause::Backing => "memory limit exceeded",
            },
        )
    })
}

/// Whether the handler tripped the tick cap in the call in progress.
fn tripped_in_handler() -> bool {
    TRIPPED.with(|t| t.get())
}

/// The stop the engine itself raised in the call in progress (an overflow or a refusal), read from its flags.
fn engine_stop() -> Option<InvocationError> {
    stop_answer(false, stack_overflowed_in_engine(), heap_refused_in_engine().then_some(heap::Cause::Cap))
}

/// The answer the call in progress must end with, if it has stopped: the handler's trip, then the engine's own stops, in the
/// order of `stop_answer`. Nothing reads script's result once this is `Some`.
fn stopped_now() -> Option<InvocationError> {
    stop_answer(tripped_in_handler(), false, None).or_else(engine_stop)
}

/// Called by every host import that takes an argument, after it has converted its arguments and before it acts. Converting an
/// argument runs script (a `toJSON`, a getter), and a callback that returns after the call stopped (a trip the handler raised, a
/// refusal an opcode ignored) hands back a value the script never computed. The import then neither
/// calls the host nor reaches an effect (a log line, an event), and raises the stop's own error; the call ends with its fixed text
/// (`run_mode`). The imports that take no argument (`obj.path`, `obj.getBytes`, `obj.shape`, the ambient `caller` reads and
/// `request.method`) have no script value to carry and carry no check: they cause no effect, and no builtin turns a stop into a value, so the
/// script does not run on to them.
fn live(ctx: &Ctx) -> rquickjs::Result<()> {
    match stopped_now() {
        Some(e) => Err(throw(ctx, &e.code, &e.message)),
        None => Ok(()),
    }
}

/// Whether the engine raised its stack overflow in the registered runtime.
fn stack_overflowed_in_engine() -> bool {
    let rt = ENGINE.with(|e| e.get());
    // SAFETY: a non-null pointer is the runtime that owns the calling handler, alive until `EngineGuard` clears it.
    !rt.is_null() && unsafe { JS_HasStackOverflowed(rt) }
}

/// Registers `ctx`'s runtime for the handler; clears it again on drop.
struct EngineGuard;

impl EngineGuard {
    fn new(ctx: &Context) -> EngineGuard {
        ctx.with(|ctx| {
            // SAFETY: `ctx` is a live context of the runtime.
            let rt = unsafe { rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
            ENGINE.with(|e| e.set(rt));
        });
        EngineGuard
    }
}

impl Drop for EngineGuard {
    fn drop(&mut self) {
        ENGINE.with(|e| e.set(std::ptr::null_mut()));
    }
}

/// Whether the engine raised its stack overflow in this runtime during the call. The overflow error
/// is uncatchable, but a few builtins catch every exception, so this flag, not the error the call
/// ended with, is what the answer rests on. The interrupt is the only other thing that stops a script
/// the same way, and a tripped call is reported as `cpu-budget` before this is looked at (`run_mode`).
fn stack_overflowed(ctx: &Ctx) -> bool {
    // SAFETY: `ctx` is a live context of the runtime.
    unsafe { JS_HasStackOverflowed(rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr())) }
}

/// Whether the engine met a refused allocation in this runtime during the call. The record the counting allocator keeps
/// says why; this is the engine's own flag, which also covers a refusal the engine ignored.
fn heap_refused(ctx: &Ctx) -> bool {
    // SAFETY: `ctx` is a live context of the runtime.
    unsafe { JS_HasHeapRefused(rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr())) }
}

/// Starts the next call on a runtime that stopped: a refused allocation or an overflow ends the call and the engine runs no
/// script after it, so a test that reuses the runtime afterwards (to read what the call left, or to release it) says so
/// here. The runner serves one call per runtime and never needs this.
#[cfg(test)]
fn reset_stopping(ctx: &Ctx) {
    extern "C" {
        fn JS_ResetStopping(rt: *mut rquickjs::qjs::JSRuntime);
    }
    // SAFETY: `ctx` is a live context of the runtime.
    unsafe { JS_ResetStopping(rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr())) }
}

/// The error an overflowed stack reports, the way an exhausted heap does (ADR-0179): the code the
/// host already maps to 507, with a fixed detail.
fn stack_limit() -> InvocationError {
    err("memory-limit", STACK_LIMIT_DETAIL)
}

/// The error a tripped interrupt bound reports; the code the host already maps to 429.
fn cpu_budget() -> InvocationError {
    err("cpu-budget", "script CPU budget exhausted")
}

/// Raise a (catchable) JS exception tagging a host-capability error with its code.
fn throw(ctx: &Ctx, code: &str, message: &str) -> rquickjs::Error {
    let tagged = format!("{HOST_ERR_TAG}{code}\u{1}{message}");
    if RUNNER_CODES.contains(&code) {
        MINTED.with(|m| m.borrow_mut().insert(tagged.clone()));
    }
    Exception::throw_message(ctx, &tagged)
}

/// The sentence for a script that typed a runner code's tag itself; the host's gate words the same
/// refusal for every other reserved code.
fn forged_sentence(code: &str, message: &str) -> String {
    format!("the verb raised '{code}', a code only the host may raise: {message}")
}

/// Codes the host trusts only from a runner that raised them itself (pinned to the host's list).
const RUNNER_CODES: &[&str] = &["cpu-budget", "memory-limit", "internal", "invalid-verb-response", "script-error"];

thread_local! {
    /// Set by the first `invoke`; a wasm instance has one copy of thread-local state, so this is per instance.
    static SERVED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The tagged messages `throw` built for a runner code, so a script that types the tag itself
    /// is not mistaken for the host (ADR-0147).
    static MINTED: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::new(std::collections::HashSet::new());
}

/// A binary value (ADR-0126) crossing into JS: `None` is `undefined`; a content type that
/// starts with the host-error tag is the host's refusal and is thrown with its code and detail;
/// anything else is `{ contentType, data: Uint8Array }`.
fn binary_to_js<'js>(ctx: &Ctx<'js>, v: Option<(String, Vec<u8>)>) -> rquickjs::Result<Value<'js>> {
    let Some((content_type, data)) = v else {
        return Ok(Value::new_undefined(ctx.clone()));
    };
    if let Some(rest) = content_type.strip_prefix(HOST_ERR_TAG) {
        let (code, detail) = rest.split_once('\u{1}').unwrap_or((rest, ""));
        return Err(throw(ctx, code, detail));
    }
    let out = Object::new(ctx.clone())?;
    out.set("contentType", content_type)?;
    // The bytes are copied into the script heap, so the cap counts them (an adopted `Vec` would not be).
    out.set("data", web::buffer::new_uint8_array(ctx, &data)?)?;
    Ok(out.into_value())
}

/// ADR-0136 D1: a `property-value` crossing into JS. `text` is the plain string; `json` is parsed
/// by the engine's own `JSON.parse` inside this sandboxed context (a malicious value cannot run code).
fn pv_to_js<'js>(ctx: &Ctx<'js>, v: object::PropertyValue) -> rquickjs::Result<Value<'js>> {
    match v {
        object::PropertyValue::Text(t) => t.into_js(ctx),
        object::PropertyValue::Json(j) => ctx.json_parse(j),
    }
}

fn opt_pv_to_js<'js>(ctx: &Ctx<'js>, v: Option<object::PropertyValue>) -> rquickjs::Result<Value<'js>> {
    match v {
        Some(v) => pv_to_js(ctx, v),
        None => Ok(Value::new_undefined(ctx.clone())),
    }
}

/// A JS value leaving as a `property-value`: a string is `text`, anything else is `json` of
/// `JSON.stringify`. `undefined`/`null` (and anything with no JSON form) is `invalid-input`.
fn js_to_pv<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> rquickjs::Result<object::PropertyValue> {
    if let Some(s) = v.as_string() {
        return Ok(object::PropertyValue::Text(s.to_string()?));
    }
    let bad = || {
        throw(
            ctx,
            "invalid-input",
            "a property value must be a string, number, boolean, array or object (not null/undefined)",
        )
    };
    if v.is_undefined() || v.is_null() {
        return Err(bad());
    }
    // A failure of stringify itself (a `toJSON` that throws, the interrupt tripping) stays pending as raised; only a
    // value with no JSON form is `invalid-input`, or a tripped interrupt would become a catchable error.
    match ctx.json_stringify(v)? {
        Some(j) => Ok(object::PropertyValue::Json(j.to_string()?)),
        None => Err(bad()),
    }
}

/// The `compare` of `updateAtIf` and `removeAtIf`: a string, or `null`, `undefined` or left out for the name itself.
fn js_to_compare<'js>(ctx: &Ctx<'js>, v: Opt<Value<'js>>) -> rquickjs::Result<Option<String>> {
    match v.0 {
        Some(v) if !v.is_undefined() && !v.is_null() => {
            let s = v.as_string().ok_or_else(|| throw(ctx, "invalid-input", "`compare` must be a string or null"))?;
            s.to_string().map(Some)
        }
        _ => Ok(None),
    }
}

/// An `expected` for `setAtIf`: `null`/`undefined` is "iff absent".
fn js_to_expected<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> rquickjs::Result<Option<object::PropertyValue>> {
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    js_to_pv(ctx, v).map(Some)
}

/// The largest integer a JS number holds exactly.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// One member of `composeLimited`'s limits; `null` and `undefined` are "none".
fn js_limit<'js>(ctx: &Ctx<'js>, limits: &Object<'js>, name: &str, max: u64) -> rquickjs::Result<Option<u64>> {
    let v: Value = limits.get(name)?;
    if v.is_undefined() || v.is_null() {
        return Ok(None);
    }
    match v.as_number() {
        Some(n) if n >= 0.0 && n.fract() == 0.0 && n <= max as f64 => Ok(Some(n as u64)),
        _ => Err(throw(ctx, "invalid-input", &format!("`{name}` must be an integer from 0 to {max}"))),
    }
}

/// `composeLimited`'s limits argument. No member, or a zero, is the host's to refuse.
fn js_call_limits<'js>(ctx: &Ctx<'js>, limits: Option<Value<'js>>) -> rquickjs::Result<compose::CallLimits> {
    let Some(limits) = limits.as_ref().and_then(Value::as_object) else {
        return Err(throw(ctx, "invalid-input", "`limits` must be an object {fuel?, wallMs?}"));
    };
    known_members(ctx, limits, "composeLimited", CALL_LIMITS)?;
    let fuel = js_limit(ctx, limits, "fuel", MAX_SAFE_INTEGER)?;
    let wall_ms = js_limit(ctx, limits, "wallMs", u64::from(u32::MAX))?.map(|n| n as u32);
    Ok(compose::CallLimits { fuel, wall_ms })
}

/// One past the host's limit on `querySelect`'s names: it refuses that list, and the runner holds no more of a longer one.
const PROPERTY_NAMES_READ_MAX: usize = 1025;

/// `querySelect`'s `properties`: required, an array of strings, which may be empty.
fn js_property_names<'js>(ctx: &Ctx<'js>, opts: &Object<'js>) -> rquickjs::Result<Vec<String>> {
    let v: Value = opts.get("properties")?;
    js_strings(ctx, Some(&v), PROPERTY_NAMES_READ_MAX, "`properties` must be an array of strings")
}

/// An array of strings, of which at most `max` are read, each by index from the array itself. Anything else is
/// `invalid-input` with `message`.
fn js_strings<'js>(ctx: &Ctx<'js>, v: Option<&Value<'js>>, max: usize, message: &str) -> rquickjs::Result<Vec<String>> {
    let bad = || throw(ctx, "invalid-input", message);
    let Some(array) = v.and_then(Value::as_array) else {
        return Err(bad());
    };
    let mut strings = Vec::new();
    for item in array.iter::<Value>().take(max) {
        strings.push(item?.as_string().ok_or_else(bad)?.to_string()?);
    }
    Ok(strings)
}

/// One past the host's limit on `getManyAt`'s names, as `PROPERTY_NAMES_READ_MAX` is for `querySelect`.
const GET_MANY_NAMES_READ_MAX: usize = 2049;

/// The members of each options or request object.
const GET_MANY_OPTIONS: &[&str] = &["maxBytes"];
const QUERY_OPTIONS: &[&str] = &["prefix", "orderBy", "descending", "predicate", "limit", "cursor", "maxBytes"];
const QUERY_SELECT_OPTIONS: &[&str] =
    &["properties", "prefix", "orderBy", "descending", "predicate", "limit", "cursor", "maxBytes"];
const CALL_LIMITS: &[&str] = &["fuel", "wallMs"];
const COMPLETION_REQUEST: &[&str] = &["connector", "system", "messages", "model", "maxOutputTokens", "temperature"];

/// Refuses an own enumerable member that is not in `known`: a misspelled option must not be a call without it (ADR-0240).
fn known_members<'js>(ctx: &Ctx<'js>, object: &Object<'js>, function: &str, known: &[&str]) -> rquickjs::Result<()> {
    for key in object.own_keys::<Value>(Filter::new().string().symbol().enum_only()) {
        let key = key?;
        let Some(name) = key.as_string() else {
            return Err(throw(ctx, "invalid-input", &format!("`{function}` has no option with a symbol key")));
        };
        let name = match name.to_string() {
            Ok(name) => name,
            Err(e @ rquickjs::Error::Exception) => return Err(e),
            // A name that is not UTF-8 is not a declared one.
            Err(_) => char::REPLACEMENT_CHARACTER.to_string(),
        };
        if !known.contains(&name.as_str()) {
            let name = printable(&name, "(unprintable name)");
            return Err(throw(ctx, "invalid-input", &format!("`{function}` has no option `{name}`")));
        }
    }
    Ok(())
}

fn bad_max_bytes(ctx: &Ctx, function: &str) -> rquickjs::Error {
    throw(ctx, "invalid-input", &format!("`{function}`: `maxBytes` must be an integer of at least 1"))
}

/// `maxBytes` of an options object or its prototypes. One that is there and is not an integer of at least 1,
/// `undefined` included, is refused: a limit the script asked for is never dropped (ADR-0240 D5).
fn js_max_bytes<'js>(ctx: &Ctx<'js>, options: &Object<'js>, function: &str) -> rquickjs::Result<Option<u64>> {
    // Both are asked: a getter can remove itself, and a Proxy can answer only the read.
    let named = options.contains_key("maxBytes")?;
    let v: Value = options.get("maxBytes")?;
    if !named && v.is_undefined() {
        return Ok(None);
    }
    match v.as_number() {
        Some(n) if n >= 1.0 && n.fract() == 0.0 => Ok(Some(n as u64)),
        _ => Err(bad_max_bytes(ctx, function)),
    }
}

/// The third argument of `getManyAt`, which is there to give `maxBytes`: one without it is refused.
fn js_get_many_limit<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> rquickjs::Result<u64> {
    let Some(options) = options.as_object() else {
        return Err(bad_max_bytes(ctx, "getManyAt"));
    };
    known_members(ctx, options, "getManyAt", GET_MANY_OPTIONS)?;
    js_max_bytes(ctx, options, "getManyAt")?.ok_or_else(|| bad_max_bytes(ctx, "getManyAt"))
}

/// `get` and `getAt` take no options, so an object after their last argument is refused and not ignored (ADR-0240 D7).
fn no_options(ctx: &Ctx, extra: Option<&Value>, function: &str) -> rquickjs::Result<()> {
    if extra.is_some_and(|v| v.is_object() && !v.is_array()) {
        let message = format!("`{function}` takes no options; use `getManyAt` with `maxBytes`");
        return Err(throw(ctx, "invalid-input", &message));
    }
    Ok(())
}

/// Whether the text of `v`, as the host hands it over, is longer than a limit.
fn exceeds(v: &object::PropertyValue, max_bytes: Option<u64>) -> bool {
    let (object::PropertyValue::Text(text) | object::PropertyValue::Json(text)) = v;
    max_bytes.is_some_and(|max| text.len() as u64 > max)
}

/// An ordinary property, to define where an assignment would run a setter of the prototype.
fn own<T>(value: T) -> Property<T> {
    Property::from(value).writable().enumerable().configurable()
}

/// Puts each pair on `target` as a property of its own. A value of more than `max_bytes` is dropped unparsed and its
/// name kept in `too_large`.
fn define_pairs<'js>(
    ctx: &Ctx<'js>,
    target: &Object<'js>,
    pairs: Vec<(String, object::PropertyValue)>,
    max_bytes: Option<u64>,
    too_large: &mut Vec<String>,
) -> rquickjs::Result<()> {
    for (name, v) in pairs {
        if exceeds(&v, max_bytes) {
            too_large.push(name);
            continue;
        }
        // Defined, not assigned: an assignment to `__proto__` creates no property.
        target.prop(name, own(pv_to_js(ctx, v)?))?;
    }
    Ok(())
}

/// `tooLarge`: each name once, in byte order.
fn too_large_to_js<'js>(ctx: &Ctx<'js>, mut names: Vec<String>) -> rquickjs::Result<Value<'js>> {
    names.sort_unstable();
    names.dedup();
    names.into_js(ctx)
}

/// `getManyAt`'s answer: one property for each pair, on an object without a prototype.
fn pairs_to_js<'js>(ctx: &Ctx<'js>, pairs: Vec<(String, object::PropertyValue)>) -> rquickjs::Result<Value<'js>> {
    let answer = Object::new_proto(ctx.clone(), None)?;
    define_pairs(ctx, &answer, pairs, None, &mut Vec::new())?;
    Ok(answer.into_value())
}

/// `getManyAt`'s answer with `maxBytes`: `{ properties, tooLarge }`.
fn limited_pairs_to_js<'js>(
    ctx: &Ctx<'js>,
    pairs: Vec<(String, object::PropertyValue)>,
    max_bytes: u64,
) -> rquickjs::Result<Value<'js>> {
    let properties = Object::new_proto(ctx.clone(), None)?;
    let mut too_large = Vec::new();
    define_pairs(ctx, &properties, pairs, Some(max_bytes), &mut too_large)?;
    let answer = Object::new(ctx.clone())?;
    answer.prop("properties", own(properties))?;
    answer.prop("tooLarge", own(too_large_to_js(ctx, too_large)?))?;
    Ok(answer.into_value())
}

/// An object-shape (ADR-0033) crossing into JS as a plain object
/// `{ properties, children, verbs }` (each a string array). A local newtype so we
/// can `impl IntoJs` (rquickjs threads the `Ctx`, avoiding lifetime-bound returns
/// from the host closures).
struct JsShape(object::ObjectShape);

impl<'js> IntoJs<'js> for JsShape {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let o = Object::new(ctx.clone())?;
        o.set("properties", self.0.properties)?;
        o.set("children", self.0.children)?;
        o.set("verbs", self.0.verbs)?;
        Ok(o.into_value())
    }
}

/// A `query` page (ADR-0071) crossing into JS as
/// `{ objects: [{ path, properties: {…}, orderValue }], cursor: {orderValue, path}|null }`.
/// `properties` is a plain object (the host sends the caller-READABLE pairs, sorted by
/// name), so a verb reads `row.properties.title` instead of one `getAt` per column.
/// `cursor` is explicitly `null` — not `undefined` — when the result set is exhausted,
/// so `JSON.stringify` round-trips a page and `while (page.cursor)` reads naturally.
struct JsQueryPage(object::QueryPage);

/// A page under a `maxBytes`, or none. With one each row also has `tooLarge`.
struct JsLimitedPage(JsQueryPage, Option<RowLimit>);

/// What `maxBytes` limits in a page. `order_by` names the property that `orderValue` is the value of; without one
/// it is the path.
struct RowLimit {
    max_bytes: u64,
    order_by: Option<String>,
}

#[cfg(test)]
impl<'js> IntoJs<'js> for JsQueryPage {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        JsLimitedPage(self, None).into_js(ctx)
    }
}

impl<'js> IntoJs<'js> for JsLimitedPage {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let JsLimitedPage(JsQueryPage(found), limit) = self;
        let objects = Array::new(ctx.clone())?;
        let max_bytes = limit.as_ref().map(|l| l.max_bytes);
        for (i, row) in found.objects.into_iter().enumerate() {
            let props = Object::new(ctx.clone())?;
            let mut too_large = Vec::new();
            define_pairs(ctx, &props, row.properties, max_bytes, &mut too_large)?;
            let o = Object::new(ctx.clone())?;
            o.set("path", row.path)?;
            o.set("properties", props)?;
            match limit.as_ref().and_then(|l| l.order_by.as_ref()) {
                Some(order_by) if exceeds(&row.order_value, max_bytes) => {
                    too_large.push(order_by.clone());
                    o.set("orderValue", Value::new_undefined(ctx.clone()))?;
                }
                _ => o.set("orderValue", pv_to_js(ctx, row.order_value)?)?,
            }
            if max_bytes.is_some() {
                o.prop("tooLarge", own(too_large_to_js(ctx, too_large)?))?;
            }
            objects.set(i, o)?;
        }
        let page = Object::new(ctx.clone())?;
        page.set("objects", objects)?;
        match found.cursor {
            Some(c) => {
                let cur = Object::new(ctx.clone())?;
                cur.set("orderValue", c.order_value)?;
                cur.set("path", c.path)?;
                page.set("cursor", cur)?;
            }
            None => page.set("cursor", Value::new_null(ctx.clone()))?,
        }
        Ok(page.into_value())
    }
}

/// One completion (ADR-0095 D3) crossing into JS as
/// `{ text, droppedContent, stopReason, model, usage: { inputTokens, outputTokens,
/// cacheReadTokens, estimatedUsdMicros, meterTier } }` — the D3 illustrative
/// js-runner binding's exact shape. `estimatedUsdMicros` is `null`, not
/// `undefined`, when the connector's meter tier reports none
/// (tier 0, or a figure that does not fit 64 bits) — same "structural fact, not an
/// absent property" reasoning as `page.cursor` and `obj.path()` above.
struct JsCompletion(llm::Completion);

impl<'js> IntoJs<'js> for JsCompletion {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let usage = Object::new(ctx.clone())?;
        usage.set("inputTokens", self.0.usage.input_tokens)?;
        usage.set("outputTokens", self.0.usage.output_tokens)?;
        usage.set("cacheReadTokens", self.0.usage.cache_read_tokens)?;
        match self.0.usage.estimated_usd_micros {
            Some(v) => usage.set("estimatedUsdMicros", v)?,
            None => usage.set("estimatedUsdMicros", Value::new_null(ctx.clone()))?,
        }
        usage.set("meterTier", self.0.usage.meter_tier)?;
        let o = Object::new(ctx.clone())?;
        o.set("text", self.0.text)?;
        o.set("droppedContent", self.0.dropped_content)?;
        o.set("stopReason", self.0.stop_reason)?;
        o.set("model", self.0.model)?;
        o.set("usage", usage)?;
        Ok(o.into_value())
    }
}

/// Read `llm.complete`'s one JS argument into the WIT `completion-request`
/// (ADR-0095 D3's illustrative js-runner binding: `{connector, system,
/// messages, model, maxOutputTokens, temperature}`). `connector` and
/// `messages` (a non-empty array) are required; every other field is
/// optional and absent maps to `None`. Unlike `query_opts` above — whose
/// sole argument is itself optional, `Opt<Object<'_>>`, because every one of
/// ITS fields defaults — `complete`'s request argument is REQUIRED:
/// `connector` is mandatory, so an empty-defaults reading would not make
/// sense. Calling `llm.complete()` with zero arguments is therefore an
/// untagged rquickjs arity error, not `invalid-input` (m-2, fix round 1: an
/// earlier revision of this comment claimed the shape was "exactly like
/// `query_opts`", which was never true of the top-level argument).
///
/// A malformed `messages` entry (not an object, or missing/mistyped
/// `role`/`content`), a missing/mistyped `connector`, or a mistyped optional
/// field genuinely IS `invalid-input` as of fix round 1 (I-5) — each field
/// is validated below, before ever constructing a `CompletionRequest`, and
/// thrown with the SAME `HOST_ERR_TAG`-tagged shape every other host-capability
/// refusal in this file uses. Before this fix the doc comment claimed this
/// but the code did not: a malformed request surfaced as a raw, untagged
/// rquickjs conversion error (`Error converting from js 'X' into type 'Y'`)
/// instead.
fn read_completion_request<'js>(ctx: &Ctx<'js>, req: &Object<'js>) -> rquickjs::Result<llm::CompletionRequest> {
    known_members(ctx, req, "llm.complete", COMPLETION_REQUEST)?;
    let invalid = |detail: String| throw(ctx, "invalid-input", &detail);
    // A read that failed with a pending exception ran guest code (a getter, a `toString`), and the exception may be
    // the uncatchable overflow or interrupt: it stays as raised. Only a value of the wrong type is `invalid-input`
    // (the rule `js_to_pv` follows, ADR-0182).
    let field =
        |e: rquickjs::Error, detail: String| if matches!(e, rquickjs::Error::Exception) { e } else { invalid(detail) };

    let connector: String = req
        .get::<_, Option<String>>("connector")
        .map_err(|e| field(e, "`connector` must be a string".to_string()))?
        .ok_or_else(|| invalid("`connector` is required".to_string()))?;
    let system: Option<String> = req
        .get::<_, Option<String>>("system")
        .map_err(|e| field(e, "`system` must be a string when present".to_string()))?;
    let model: Option<String> = req
        .get::<_, Option<String>>("model")
        .map_err(|e| field(e, "`model` must be a string when present".to_string()))?;
    let max_output_tokens: Option<u32> = req
        .get::<_, Option<u32>>("maxOutputTokens")
        .map_err(|e| field(e, "`maxOutputTokens` must be a non-negative integer when present".to_string()))?;
    let temperature: Option<f32> = req
        .get::<_, Option<f32>>("temperature")
        .map_err(|e| field(e, "`temperature` must be a number when present".to_string()))?;
    let raw_messages: Array = req
        .get::<_, Option<Array>>("messages")
        .map_err(|e| field(e, "`messages` must be an array".to_string()))?
        .ok_or_else(|| invalid("`messages` is required".to_string()))?;
    let mut messages = Vec::with_capacity(raw_messages.len());
    for (i, item) in raw_messages.iter::<Object>().enumerate() {
        let m = item.map_err(|e| field(e, format!("`messages[{i}]` must be an object")))?;
        let role: String = m
            .get::<_, Option<String>>("role")
            .map_err(|e| field(e, format!("`messages[{i}].role` must be a string")))?
            .ok_or_else(|| invalid(format!("`messages[{i}].role` is required")))?;
        let content: String = m
            .get::<_, Option<String>>("content")
            .map_err(|e| field(e, format!("`messages[{i}].content` must be a string")))?
            .ok_or_else(|| invalid(format!("`messages[{i}].content` is required")))?;
        messages.push(llm::Message { role, content });
    }
    if messages.is_empty() {
        return Err(invalid("`messages` must contain at least one entry".to_string()));
    }
    Ok(llm::CompletionRequest { connector, system, messages, model, max_output_tokens, temperature })
}

/// The WIT argument tuple `obj.query(opts)` builds from its options object.
type QueryArgs = (String, Option<String>, bool, Option<(String, String)>, u32, Option<object::QueryCursor>);

/// Read the `obj.query(opts)` options object into [`QueryArgs`]. Every field is
/// optional and defaults to the WIT default (whole store, path order, ascending, no
/// predicate, host cap, first page), so `obj.query({prefix: "t/rows/", limit: 200})`
/// is the common call; a missing options argument is an empty object.
fn query_opts(opts: Opt<Object<'_>>) -> rquickjs::Result<QueryArgs> {
    let Some(o) = opts.0 else {
        return Ok((String::new(), None, false, None, 0, None));
    };
    let prefix: Option<String> = o.get("prefix")?;
    let order_by: Option<String> = o.get("orderBy")?;
    let descending: Option<bool> = o.get("descending")?;
    let limit: Option<u32> = o.get("limit")?;
    let predicate = match o.get::<_, Option<Object>>("predicate")? {
        Some(p) => Some((p.get::<_, String>("key")?, p.get::<_, String>("value")?)),
        None => None,
    };
    // The cursor is OPAQUE by contract: a verb threads back the object it was handed. The
    // host seals it (ADR-0071 A1): `orderValue` carries a host-sealed
    // token and `path` is empty. A cursor the host did not issue for this exact query and
    // caller fails the invocation with `invalid-input`; this runner just forwards the fields.
    let cursor = match o.get::<_, Option<Object>>("cursor")? {
        Some(c) => Some(object::QueryCursor {
            order_value: c.get::<_, String>("orderValue")?,
            path: c.get::<_, String>("path")?,
        }),
        None => None,
    };
    Ok((prefix.unwrap_or_default(), order_by, descending.unwrap_or(false), predicate, limit.unwrap_or(0), cursor))
}

/// Recover `(code, message)` from an uncaught exception carrying the host tag;
/// `None` for a genuine script-level throw, a tag whose code has no closing U+0001 included.
fn host_error_from(caught: &CaughtError) -> Option<(String, String)> {
    let msg = match caught {
        CaughtError::Exception(e) => e.message()?,
        _ => return None,
    };
    let (code, message) = msg.strip_prefix(HOST_ERR_TAG)?.split_once('\u{1}')?;
    if RUNNER_CODES.contains(&code) && !MINTED.with(|m| m.borrow().contains(msg.as_str())) {
        return Some(("invalid-input".to_string(), forged_sentence(code, message)));
    }
    Some((code.to_string(), message.to_string()))
}

/// The most of a log line the runner hands the host: built from many arguments, a line lives outside the script heap.
const LOG_LINE_MAX_BYTES: usize = 64 * 1024;

/// Appends the `i`th argument's text to a log line, cut at [`LOG_LINE_MAX_BYTES`] on a character boundary.
fn push_bounded(line: &mut String, i: usize, text: &str) {
    if line.len() < LOG_LINE_MAX_BYTES {
        if i > 0 {
            line.push(' ');
        }
        let mut fits = text.len().min(LOG_LINE_MAX_BYTES.saturating_sub(line.len()));
        while !text.is_char_boundary(fits) {
            fits -= 1;
        }
        line.push_str(&text[..fits]);
    }
}

/// Refuse any argument to a no-argument destructive method: a path meant for the `At` form must never act on the bound object.
fn no_args(ctx: &Ctx, args: &Rest<Value>, message: &str) -> rquickjs::Result<()> {
    if args.0.is_empty() {
        Ok(())
    } else {
        Err(throw(ctx, "invalid-input", message))
    }
}

/// A logging global: any number of arguments of any type, each formatted by [`log_text`] and joined with a space,
/// written at `level`. Every argument is formatted, past the line bound too, so one that cannot be still throws.
fn log_fn<'js>(ctx: &Ctx<'js>, level: LogLevel) -> rquickjs::Result<Function<'js>> {
    Function::new(ctx.clone(), move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
        let mut line = String::new();
        for (i, v) in args.0.into_iter().enumerate() {
            let text = log_text(&ctx, v)?;
            push_bounded(&mut line, i, &text);
        }
        live(&ctx)?;
        log(level, &line);
        Ok(())
    })
}

/// One logged value as text (the formats are in docs/guides/javascript.md). Formatting runs script, so its failure stays
/// raised and nothing is logged, the rule `js_to_pv` follows.
fn log_text<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> rquickjs::Result<String> {
    if let Some(s) = v.as_string() {
        return s.to_string();
    }
    if let Some(sym) = v.as_symbol() {
        let d = sym.description()?;
        return Ok(if d.is_undefined() {
            "Symbol()".to_string()
        } else {
            format!("Symbol({})", Coerced::<String>::from_js(ctx, d)?.0)
        });
    }
    if let Some(f) = v.as_function() {
        let name: Value = f.get("name")?;
        return Ok(match name.as_string().map(|s| s.to_string()).transpose()? {
            Some(n) if !n.is_empty() => format!("[Function: {n}]"),
            _ => "[Function (anonymous)]".to_string(),
        });
    }
    if v.is_error() {
        let text = Coerced::<String>::from_js(ctx, v.clone())?.0;
        let stack: Value = v.as_object().map_or_else(|| Ok(Value::new_undefined(ctx.clone())), |o| o.get("stack"))?;
        return Ok(match stack.as_string().map(|s| s.to_string()).transpose()? {
            Some(st) if !st.trim().is_empty() => format!("{text}\n{}", st.trim_end()),
            _ => text,
        });
    }
    if v.is_object() {
        if let Some(j) = ctx.json_stringify(v.clone())? {
            return j.to_string();
        }
    }
    Ok(Coerced::<String>::from_js(ctx, v)?.0)
}

/// The host-capability globals a script may call, in the order it enumerates them. Each is built on its first read, so a call
/// pays only for those it uses. A build therefore runs after script code: it creates fresh objects and functions and defines
/// their properties, and consults nothing the script can replace (see [`member`]).
static HOST_GLOBALS: [Lazy; 12] = [
    Lazy { name: c"log", init: log_global },
    Lazy { name: c"console", init: console_global },
    Lazy { name: c"apiRoot", init: api_root_global },
    Lazy { name: c"compose", init: compose_global },
    Lazy { name: c"composeLimited", init: compose_limited_global },
    Lazy { name: c"publish", init: publish_global },
    Lazy { name: c"publishEphemeral", init: publish_ephemeral_global },
    Lazy { name: c"obj", init: obj_global },
    Lazy { name: c"llm", init: llm_global },
    Lazy { name: c"caller", init: caller_global },
    Lazy { name: c"request", init: request_global },
    Lazy { name: c"response", init: response_global },
];

/// The attributes an assignment gives a property: writable, enumerable, configurable.
const HOST_FLAGS: c_int = (qjs::JS_PROP_WRITABLE | qjs::JS_PROP_ENUMERABLE | qjs::JS_PROP_CONFIGURABLE) as c_int;

fn install_globals(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    lazy::define(ctx, &HOST_GLOBALS, HOST_FLAGS)?;
    web::install(ctx)?;
    #[cfg(test)]
    install_test_absorber(ctx)?;
    Ok(())
}

/// Gives a namespace one function. It defines the property and never assigns it (`Object::set`): an assignment looks at
/// `Object.prototype`, where a script may have put a setter or a read-only property of that name.
fn member<'js>(namespace: &Object<'js>, name: &str, f: Function<'js>) -> rquickjs::Result<()> {
    namespace.prop(name, Property::from(f).writable().enumerable().configurable())
}

/// log(...) → host.log at the info level.
fn log_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    Ok(log_fn(ctx, LogLevel::Info)?.into_value())
}

/// console.{log,info,debug,warn,error}(...) → host.log at the method's level.
fn console_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let console = Object::new(ctx.clone())?;
    member(&console, "log", log_fn(ctx, LogLevel::Info)?)?;
    member(&console, "info", log_fn(ctx, LogLevel::Info)?)?;
    member(&console, "debug", log_fn(ctx, LogLevel::Debug)?)?;
    member(&console, "warn", log_fn(ctx, LogLevel::Warn)?)?;
    member(&console, "error", log_fn(ctx, LogLevel::Error)?)?;
    Ok(console.into_value())
}

/// apiRoot() → host.api-root, the path a link to an object or a verb starts with.
fn api_root_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    Ok(Function::new(ctx.clone(), api_root)?.into_value())
}

/// compose(verb, input?) → callee output string; throws on a compose error.
fn compose_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let f = Function::new(ctx.clone(), |ctx: Ctx, verb: String, input: Opt<String>| -> rquickjs::Result<String> {
        live(&ctx)?;
        let body = input.0.unwrap_or_default();
        match compose::invoke(&verb, body.as_bytes()) {
            Ok(out) => Ok(String::from_utf8_lossy(&out).into_owned()),
            Err(e) => Err(throw(&ctx, &e.code, &e.message)),
        }
    })?;
    Ok(f.into_value())
}

/// composeLimited(verb, input?, {fuel?, wallMs?}) → compose with limits for this one call
/// (feature `composition-limits`).
fn compose_limited_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let f = Function::new(
        ctx.clone(),
        |ctx: Ctx<'js>, verb: String, input: Opt<Value<'js>>, limits: Opt<Value<'js>>| -> rquickjs::Result<String> {
            let body = match input.0 {
                Some(v) if !v.is_undefined() => v
                    .as_string()
                    .ok_or_else(|| throw(&ctx, "invalid-input", "`input` must be a string when present"))?
                    .to_string()?,
                _ => String::new(),
            };
            let limits = js_call_limits(&ctx, limits.0)?;
            live(&ctx)?;
            match compose::invoke_limited(&verb, body.as_bytes(), limits) {
                Ok(out) => Ok(String::from_utf8_lossy(&out).into_owned()),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        },
    )?;
    Ok(f.into_value())
}

/// publish(topic, name, data?) → event.publish (ADR-0030); throws if the verb
/// is not granted the event capability or the topic is invalid.
fn publish_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let f = Function::new(
        ctx.clone(),
        |ctx: Ctx, topic: String, name: String, data: Opt<String>| -> rquickjs::Result<()> {
            live(&ctx)?;
            match event::publish(&topic, &name, &data.0.unwrap_or_default()) {
                Ok(()) => Ok(()),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        },
    )?;
    Ok(f.into_value())
}

/// publishEphemeral(topic, name, data?) → event.publish-ephemeral (feature `ephemeral-events`, ADR-0233).
fn publish_ephemeral_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let f = Function::new(
        ctx.clone(),
        |ctx: Ctx, topic: String, name: String, data: Opt<String>| -> rquickjs::Result<()> {
            live(&ctx)?;
            match event::publish_ephemeral(&topic, &name, &data.0.unwrap_or_default()) {
                Ok(()) => Ok(()),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        },
    )?;
    Ok(f.into_value())
}

/// obj.get / obj.getAt / obj.set → the object-data capability.
fn obj_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let obj = Object::new(ctx.clone())?;
    // obj.path() → the CONCRETE path of the bound object `this` (ADR-0080, feature
    // `object-self-path`), or `null` for an `unbound` verb / a verb without the
    // `object` grant. Lets a verb address its own object — `obj.getAt(obj.path(), k)`,
    // `obj.query(obj.path() + "/rows/")`, `publish(obj.path(), …)` — instead of the
    // caller passing its own address in as input or a creator stamping a stored copy
    // of it. A pure read, so `function` verbs may call it.
    //
    // Explicitly `null`, NOT `undefined` — deliberately unlike `obj.get`/`obj.getAt`,
    // whose `none` means "this property is absent" (idiomatically undefined). A self
    // path is a structural fact about the invocation that a verb typically drops
    // straight into an output document, and `JSON.stringify({p: undefined})` silently
    // omits the key. Same reason ADR-0071 nulls an exhausted `page.cursor`.
    member(
        &obj,
        "path",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            match object::path() {
                Some(p) => p.into_js(&ctx),
                None => Ok(Value::new_null(ctx.clone())),
            }
        })?,
    )?;
    member(
        &obj,
        "get",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, key: String, extra: Opt<Value<'js>>| -> rquickjs::Result<Value<'js>> {
                no_options(&ctx, extra.0.as_ref(), "get")?;
                live(&ctx)?;
                opt_pv_to_js(&ctx, object::get(&key))
            },
        )?,
    )?;
    member(
        &obj,
        "getAt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, path: String, key: String, extra: Opt<Value<'js>>| -> rquickjs::Result<Value<'js>> {
                no_options(&ctx, extra.0.as_ref(), "getAt")?;
                live(&ctx)?;
                opt_pv_to_js(&ctx, object::get_at(&path, &key))
            },
        )?,
    )?;
    // obj.getManyAt → feature `object-get-many`. `names` is optional to the binding so a left-out one is
    // `invalid-input`; the function's `length` still counts it.
    member(
        &obj,
        "getManyAt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             path: String,
             names: Opt<Value<'js>>,
             options: Opt<Value<'js>>|
             -> rquickjs::Result<Value<'js>> {
                let message = "`names` must be an array of strings";
                let names = js_strings(&ctx, names.0.as_ref(), GET_MANY_NAMES_READ_MAX, message)?;
                let max_bytes = options.0.map(|v| js_get_many_limit(&ctx, &v)).transpose()?;
                live(&ctx)?;
                let pairs = object::get_many_at(&path, &names);
                match max_bytes {
                    Some(max_bytes) => limited_pairs_to_js(&ctx, pairs, max_bytes),
                    None => pairs_to_js(&ctx, pairs),
                }
            },
        )?
        .with_length(2)?,
    )?;
    member(
        &obj,
        "getBytes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            binary_to_js(&ctx, object::get_bytes())
        })?,
    )?;
    member(
        &obj,
        "getBytesAt",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, path: String| -> rquickjs::Result<Value<'js>> {
            live(&ctx)?;
            binary_to_js(&ctx, object::get_bytes_at(&path))
        })?,
    )?;
    member(
        &obj,
        "set",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, key: String, val: Value<'js>| -> rquickjs::Result<()> {
            let val = js_to_pv(&ctx, val)?;
            live(&ctx)?;
            object::set(&key, &val).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    // obj.remove / obj.removeAt → the object-remove feature: remove a data property of the
    // bound object / of another object (same authority and errors as set / setAt).
    member(
        &obj,
        "remove",
        Function::new(ctx.clone(), |ctx: Ctx, key: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::remove(&key).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &obj,
        "removeAt",
        Function::new(ctx.clone(), |ctx: Ctx, path: String, key: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::remove_at(&path, &key).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    // obj.removeAtIf → feature `object-remove-if`: removeAt with the comparison of updateAtIf.
    member(
        &obj,
        "removeAtIf",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             path: String,
             key: String,
             expected: Opt<Value<'js>>,
             compare: Opt<Value<'js>>|
             -> rquickjs::Result<()> {
                let expected = match expected.0 {
                    Some(v) => js_to_expected(&ctx, v)?,
                    None => None,
                };
                let compare = js_to_compare(&ctx, compare)?;
                live(&ctx)?;
                object::remove_at_if(&path, &key, expected.as_ref(), compare.as_deref())
                    .map_err(|e| throw(&ctx, &e.code, &e.message))
            },
        )?,
    )?;
    // obj.delete / obj.deleteAt → the object-delete feature: delete the bound object / another object
    // (a data-plane DELETE's authority), and obj.removeBytes / obj.removeBytesAt remove its binary
    // value only. Same errors as remove.
    member(
        &obj,
        "delete",
        Function::new(ctx.clone(), |ctx: Ctx, args: Rest<Value>| -> rquickjs::Result<()> {
            live(&ctx)?;
            no_args(&ctx, &args, "obj.delete takes no arguments; use obj.deleteAt(path)")?;
            object::delete().map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &obj,
        "deleteAt",
        Function::new(ctx.clone(), |ctx: Ctx, path: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::delete_at(&path).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &obj,
        "removeBytes",
        Function::new(ctx.clone(), |ctx: Ctx, args: Rest<Value>| -> rquickjs::Result<()> {
            live(&ctx)?;
            no_args(&ctx, &args, "obj.removeBytes takes no arguments; use obj.removeBytesAt(path)")?;
            object::remove_bytes().map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &obj,
        "removeBytesAt",
        Function::new(ctx.clone(), |ctx: Ctx, path: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::remove_bytes_at(&path).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    // obj.setSubject / obj.setSubjectAt → object-set-subject: write the caller's real subject
    // to a property, returning nothing (ADR-0173 D7).
    member(
        &obj,
        "setSubject",
        Function::new(ctx.clone(), |ctx: Ctx, key: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::set_subject(&key).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &obj,
        "setSubjectAt",
        Function::new(ctx.clone(), |ctx: Ctx, path: String, key: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            object::set_subject_at(&path, &key).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    // obj.setAt / obj.shape / obj.shapeAt → the ADR-0033 increment: cross-object
    // write (gated as the caller) + object-graph introspection.
    member(
        &obj,
        "setAt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, path: String, key: String, val: Value<'js>| -> rquickjs::Result<()> {
                let val = js_to_pv(&ctx, val)?;
                live(&ctx)?;
                object::set_at(&path, &key, &val).map_err(|e| throw(&ctx, &e.code, &e.message))
            },
        )?,
    )?;
    // obj.setAtIf → the ADR-0061 per-property compare-and-swap: write iff the
    // property's current committed value equals `expected` (omit / `null` /
    // `undefined` → iff absent). Atomic under the target's write lock, always a
    // synchronous commit; throws `precondition-failed` on a mismatch so a verb can
    // run a bounded read-modify-write retry loop over JSON-encoded state with no
    // lost updates (feature `object-cas`).
    member(
        &obj,
        "setAtIf",
        Function::new(
            ctx.clone(),
            // `expected` is `Opt<Value>`: `js_to_expected` maps a caller-passed `null`/
            // `undefined` to absent ("iff the property is absent", the create-if-absent
            // encoding, and what a `getAt` of an absent property yields in the retry-loop
            // pattern); any other value is a typed `property-value`.
            |ctx: Ctx<'js>,
             path: String,
             key: String,
             val: Value<'js>,
             expected: Opt<Value<'js>>|
             -> rquickjs::Result<()> {
                let val = js_to_pv(&ctx, val)?;
                let expected = match expected.0 {
                    Some(v) => js_to_expected(&ctx, v)?,
                    None => None,
                };
                live(&ctx)?;
                object::set_at_if(&path, &key, &val, expected.as_ref()).map_err(|e| throw(&ctx, &e.code, &e.message))
            },
        )?,
    )?;
    // obj.updateAt / obj.updateAtIf → feature `object-update`: setAt and setAtIf that never create.
    // `compare` names the property `expected` is compared with; `null` or left out is `name`.
    member(
        &obj,
        "updateAt",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>, path: String, key: String, val: Value<'js>| -> rquickjs::Result<()> {
                let val = js_to_pv(&ctx, val)?;
                live(&ctx)?;
                object::update_at(&path, &key, &val).map_err(|e| throw(&ctx, &e.code, &e.message))
            },
        )?,
    )?;
    member(
        &obj,
        "updateAtIf",
        Function::new(
            ctx.clone(),
            |ctx: Ctx<'js>,
             path: String,
             key: String,
             val: Value<'js>,
             expected: Opt<Value<'js>>,
             compare: Opt<Value<'js>>|
             -> rquickjs::Result<()> {
                let val = js_to_pv(&ctx, val)?;
                let expected = match expected.0 {
                    Some(v) => js_to_expected(&ctx, v)?,
                    None => None,
                };
                let compare = js_to_compare(&ctx, compare)?;
                live(&ctx)?;
                object::update_at_if(&path, &key, &val, expected.as_ref(), compare.as_deref())
                    .map_err(|e| throw(&ctx, &e.code, &e.message))
            },
        )?,
    )?;
    // obj.query(opts) → the ADR-0071 verb-tier object query (feature
    // `verb-object-query`): one crossing returns a whole PAGE of objects' readable
    // property maps under a path prefix, optionally ordered and equality-filtered by
    // the host, with a keyset cursor. Replaces the O(rows x columns) `getAt` loop a
    // collection view otherwise costs. The host CLAMPS `limit` to its per-call cap and
    // reads `0`/omitted as that cap, so a page can never blow the runtime's 24 MiB
    // heap; chunk well below it and thread `page.cursor`:
    //
    //   let cursor = null, out = [];
    //   do {
    //     const p = obj.query({ prefix: "t/rows/", orderBy: "ord", limit: 200, cursor });
    //     for (const r of p.objects) out.push(r.properties);
    //     cursor = p.cursor;
    //   } while (cursor);
    //
    // A pure read, so `function` verbs may call it (view verbs are the point).
    member(
        &obj,
        "query",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, opts: Opt<Object<'js>>| -> rquickjs::Result<JsLimitedPage> {
            let max_bytes = match &opts.0 {
                Some(o) => {
                    known_members(&ctx, o, "query", QUERY_OPTIONS)?;
                    js_max_bytes(&ctx, o, "query")?
                }
                None => None,
            };
            let (prefix, order_by, descending, predicate, limit, cursor) = query_opts(opts)?;
            live(&ctx)?;
            let pred = predicate.as_ref().map(|(k, v)| (k.as_str(), v.as_str()));
            let page = object::query(&prefix, order_by.as_deref(), descending, pred, limit, cursor.as_ref());
            Ok(JsLimitedPage(JsQueryPage(page), max_bytes.map(|max_bytes| RowLimit { max_bytes, order_by })))
        })?,
    )?;
    // obj.querySelect(opts) → obj.query returning only `opts.properties` of each row (feature
    // `verb-object-query-select`).
    member(
        &obj,
        "querySelect",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, opts: Opt<Value<'js>>| -> rquickjs::Result<JsLimitedPage> {
            let Some(opts) = opts.0.and_then(Value::into_object) else {
                return Err(throw(&ctx, "invalid-input", "querySelect takes an object with `properties`"));
            };
            known_members(&ctx, &opts, "querySelect", QUERY_SELECT_OPTIONS)?;
            let max_bytes = js_max_bytes(&ctx, &opts, "querySelect")?;
            let properties = js_property_names(&ctx, &opts)?;
            let (prefix, order_by, descending, predicate, limit, cursor) = query_opts(Opt(Some(opts)))?;
            live(&ctx)?;
            let pred = predicate.as_ref().map(|(k, v)| (k.as_str(), v.as_str()));
            let by = order_by.as_deref();
            let page = object::query_select(&prefix, by, descending, pred, limit, cursor.as_ref(), &properties);
            Ok(JsLimitedPage(JsQueryPage(page), max_bytes.map(|max_bytes| RowLimit { max_bytes, order_by })))
        })?,
    )?;
    member(&obj, "shape", Function::new(ctx.clone(), || JsShape(object::shape()))?)?;
    member(
        &obj,
        "shapeAt",
        Function::new(ctx.clone(), |ctx: Ctx, path: String| -> rquickjs::Result<JsShape> {
            live(&ctx)?;
            Ok(JsShape(object::shape_at(&path)))
        })?,
    )?;
    Ok(obj.into_value())
}

/// llm.complete(req) → { text, droppedContent, stopReason, model, usage } (ADR-0095 D3): one bounded, synchronous, text-only
/// model completion through the governed connector object `req.connector` names. The global is always there; the authority is
/// the host's. `llm::Host::complete` refuses an ungranted verb (`forbidden`), a `function` frame (`forbidden-side-effect`, D4)
/// and a process-isolation worker (`typed-call-unavailable-under-isolation`, D7) before it reaches the connector, and each
/// refusal throws with the same tagged code and detail as every other host error here.
fn llm_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let llm_obj = Object::new(ctx.clone())?;
    member(
        &llm_obj,
        "complete",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, req: Object<'js>| -> rquickjs::Result<JsCompletion> {
            let request = read_completion_request(&ctx, &req)?;
            live(&ctx)?;
            match llm::complete(&request) {
                Ok(resp) => Ok(JsCompletion(resp)),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        })?,
    )?;
    Ok(llm_obj.into_value())
}

/// caller.* → the ambient, read-only caller identity (ADR-0027). No grant, no
/// attenuation — it reveals no authority the verb does not already hold (it
/// runs AS this caller), exactly like `log`. subject()/claim() return the
/// string or null (absent/anonymous); roles()/scopes() return string arrays
/// (`Vec<String>` reaches JS via the `&[T]` IntoJs impl).
fn caller_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let caller = Object::new(ctx.clone())?;
    member(&caller, "subject", Function::new(ctx.clone(), identity::subject)?)?;
    member(&caller, "isAnonymous", Function::new(ctx.clone(), identity::is_anonymous)?)?;
    member(
        &caller,
        "roles",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            identity::roles().into_js(&ctx)
        })?,
    )?;
    member(
        &caller,
        "scopes",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            identity::scopes().into_js(&ctx)
        })?,
    )?;
    member(
        &caller,
        "groups",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
            identity::groups().into_js(&ctx)
        })?,
    )?;
    member(
        &caller,
        "claim",
        Function::new(ctx.clone(), |ctx: Ctx, name: String| -> rquickjs::Result<Option<String>> {
            live(&ctx)?;
            Ok(identity::claim(&name))
        })?,
    )?;
    // invoker() (ADR-0084): UNLIKE every other `caller.*` binding above, this
    // one is NOT ambient — the host refuses a read it does not allow, as a trap
    // the guest cannot catch, so the binding is a plain passthrough like `subject()`.
    member(&caller, "invoker", Function::new(ctx.clone(), identity::invoker)?)?;
    // actor() (ADR-0109 D11): AMBIENT, a plain passthrough of the host's frame
    // record; a string, or null when no delegation bounds the frame.
    member(&caller, "actor", Function::new(ctx.clone(), identity::actor)?)?;
    // subjectKind() (ADR-0173 D6): "real" or "pairwise".
    member(
        &caller,
        "subjectKind",
        Function::new(ctx.clone(), || match identity::subject_kind() {
            identity::SubjectForm::Real => "real",
            identity::SubjectForm::Pairwise => "pairwise",
        })?,
    )?;
    Ok(caller.into_value())
}

/// request / response → the ambient HTTP view of the frame (ADR-0161 D6). Present in every mode;
/// in a verb deployed without `http=true` any call, `method()` and `header()` included, ends 500 `trap`.
fn request_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let request_obj = Object::new(ctx.clone())?;
    member(&request_obj, "method", Function::new(ctx.clone(), request::method)?)?;
    member(
        &request_obj,
        "header",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, name: String| -> rquickjs::Result<Value<'js>> {
            live(&ctx)?;
            match request::header(&name) {
                Ok(Some(v)) => v.into_js(&ctx),
                Ok(None) => Ok(Value::new_null(ctx.clone())),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        })?,
    )?;
    member(
        &request_obj,
        "query",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, name: String| -> rquickjs::Result<Value<'js>> {
            live(&ctx)?;
            match request::query(&name) {
                Ok(Some(v)) => v.into_js(&ctx),
                Ok(None) => Ok(Value::new_null(ctx.clone())),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        })?,
    )?;
    member(
        &request_obj,
        "queryAll",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, name: String| -> rquickjs::Result<Value<'js>> {
            live(&ctx)?;
            match request::query_all(&name) {
                Ok(v) => v.into_js(&ctx),
                Err(e) => Err(throw(&ctx, &e.code, &e.message)),
            }
        })?,
    )?;
    Ok(request_obj.into_value())
}

/// response.* → the write half of the same view.
fn response_global<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
    let response_obj = Object::new(ctx.clone())?;
    member(
        &response_obj,
        "setStatus",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, status: Value<'js>| -> rquickjs::Result<()> {
            // The same integer-in-range rule as a returned `status`; the host's table decides the rest.
            let status =
                status.as_number().and_then(status_u16).ok_or_else(|| rquickjs::Error::new_from_js("value", "u16"))?;
            live(&ctx)?;
            response::set_status(status).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &response_obj,
        "setHeader",
        Function::new(ctx.clone(), |ctx: Ctx, name: String, value: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            response::set_header(&name, &value).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    member(
        &response_obj,
        "setContentType",
        Function::new(ctx.clone(), |ctx: Ctx, value: String| -> rquickjs::Result<()> {
            live(&ctx)?;
            response::set_content_type(&value).map_err(|e| throw(&ctx, &e.code, &e.message))
        })?,
    )?;
    Ok(response_obj.into_value())
}

/// Test-only globals `__absorb(f)` and `new __AbsorbCtor(f)`: each calls `f` and drops whatever it threw, as a builtin that
/// catches an exception does, the second through the native-constructor path. The cells that show a script is stopped after a
/// refusal or an overflow use them, so they do not depend on which engine builtins still catch errors. They are compiled only
/// into test builds, and `js_runner_absorber_guard` checks the shipped runner has none of these globals. `__stopped()` reports what the
/// host imports see (`stopped_now`), so a cell can tell a script that a stop reached from one it did not.
#[cfg(test)]
fn install_test_absorber<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
    ctx.globals().set(
        "__absorb",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, f: Function<'js>| {
            if f.call::<_, Value>(()).is_err() {
                let _ = ctx.catch();
            }
        })?,
    )?;
    ctx.globals().set(
        "__AbsorbCtor",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, f: Function<'js>| -> rquickjs::Result<Object<'js>> {
            if f.call::<_, Value>(()).is_err() {
                let _ = ctx.catch();
            }
            Object::new(ctx)
        })?
        .with_constructor(true),
    )?;
    ctx.globals().set("__stopped", Function::new(ctx.clone(), || stopped_now().is_some())?)
}

// Engine-regression harnesses probe QuickJS itself through scripts that leave jobs queued and drain the queue their own way;
// they run without the runner's drain. Per thread, test builds only.
#[cfg(test)]
thread_local! {
    static ENGINE_PROBE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct EngineProbe;

#[cfg(test)]
impl EngineProbe {
    pub(crate) fn enter() -> EngineProbe {
        ENGINE_PROBE.set(true);
        EngineProbe
    }
}

#[cfg(test)]
impl Drop for EngineProbe {
    fn drop(&mut self) {
        ENGINE_PROBE.set(false);
    }
}

/// Whether the call runs the queued promise jobs (always, outside engine-regression tests).
#[cfg(not(test))]
fn drains_queue() -> bool {
    true
}

/// Under test, an engine-regression probe leaves the queued jobs unrun.
#[cfg(test)]
fn drains_queue() -> bool {
    !ENGINE_PROBE.get()
}

/// The promises rejected while they had no handler and still have none: what a call that ends with one fails on. Each is keyed
/// by its object, so a handler attached later takes it off in constant time however many are listed; `order` says which was
/// reported first. The fixed hasher keeps the runner free of the platform's random seed.
#[derive(Default)]
struct UnhandledList {
    order: u64,
    by_promise: HashMap<PromiseKey, u64, BuildHasherDefault<DefaultHasher>>,
}

/// A listed promise. Its equality is the saved object's; under test each comparison is counted, which pins the list's cost
/// without a clock.
#[derive(Eq)]
struct PromiseKey(Persistent<Promise<'static>>);

impl std::hash::Hash for PromiseKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl PartialEq for PromiseKey {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(test)]
        KEY_COMPARISONS.set(KEY_COMPARISONS.get() + 1);
        self.0 == other.0
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static KEY_COMPARISONS: Cell<u64> = const { Cell::new(0) };
}

impl UnhandledList {
    fn oldest(&self) -> Option<Persistent<Promise<'static>>> {
        self.by_promise.iter().min_by_key(|(_, order)| **order).map(|(p, _)| p.0.clone())
    }
}

type Unhandled = Rc<RefCell<UnhandledList>>;

/// The host's rejection tracker: a rejection with no handler is listed, and a handler attached later takes it off again.
fn track_rejection<'js>(ctx: &Ctx<'js>, unhandled: &Unhandled, promise: Value<'js>, handled: bool) {
    let Some(promise) = promise.into_promise() else { return };
    let mut list = unhandled.borrow_mut();
    let key = PromiseKey(Persistent::save(ctx, promise));
    if handled {
        list.by_promise.remove(&key);
    } else {
        let order = list.order;
        list.order += 1;
        list.by_promise.insert(key, order);
    }
}

/// The answer for an error a call ended with: an UNCAUGHT host-capability error surfaces with its original code
/// (property-final -> 409, forbidden -> 403); a script-level throw, including a host error the script caught and
/// replaced, is a generic script-error.
fn failure(caught: &CaughtError) -> InvocationError {
    match host_error_from(caught) {
        Some((code, message)) => InvocationError { code, message },
        None => err("script-error", caught.to_string()),
    }
}

/// The answer for an entry-point promise that is still pending when the queue is empty. The text echoes nothing of the script.
fn never_settled() -> InvocationError {
    err("script-error", "the entry point returned a promise that never settled")
}

/// Run every queued promise job to completion under the call's own budget (ADR-0024). The stops are read before each job, so
/// no job starts once the call has tripped, overflowed or been refused, whatever a builtin swallowed on the way. A job that
/// throws ends the drain and fails the call like an uncaught throw.
fn drain_jobs(ctx: &Ctx) -> Result<(), InvocationError> {
    // SAFETY: `ctx` is a live context of the runtime.
    let rt = unsafe { rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };
    loop {
        if let Some(stop) = stopped_now() {
            return Err(stop);
        }
        // Only the call's one context ever runs a job, so the context a failed job reports is not read.
        let mut failed: *mut rquickjs::qjs::JSContext = std::ptr::null_mut();
        // SAFETY: `rt` is the runtime of `ctx`, which holds its lock for the whole closure this runs in. A failed job leaves its
        // exception pending on the runtime, and `from_error` takes it from there. Unlike rquickjs's own job step this does not
        // resume a Rust panic a callback stashed; wasm32 aborts on panic, so none is stashed there.
        match unsafe { rquickjs::qjs::JS_ExecutePendingJob(rt, &mut failed) } {
            0 => return Ok(()),
            1 => {}
            _ => return Err(failure(&CaughtError::from_error(ctx, rquickjs::Error::Exception))),
        }
    }
}

/// The call's answer once its entry point returned `ret` normally: run the queue, then read what the entry settled to. A
/// promise (an `async` entry, or one returned) answers its resolved value and fails like a throw when rejected; any other
/// promise rejected with no handler when the queue is empty fails the call; an entry promise still pending then fails it too.
fn settle<'js>(ctx: &Ctx<'js>, unhandled: &Unhandled, ret: Value<'js>) -> Result<Value<'js>, InvocationError> {
    drain_jobs(ctx)?;
    if let Some(stop) = stopped_now() {
        return Err(stop);
    }
    let entry = ret.clone().into_promise();
    if let Some(promise) = &entry {
        if promise.state() == rquickjs::promise::PromiseState::Rejected {
            // Read as the call's answer, so it is no longer unhandled.
            track_rejection(ctx, unhandled, promise.clone().into_value(), true);
            return Err(rejection(ctx, promise));
        }
    }
    first_unhandled(ctx, unhandled)?;
    match entry {
        Some(promise) => match promise.result::<Value>() {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => Err(failure(&CaughtError::from_error(ctx, e))),
            None => Err(never_settled()),
        },
        None => Ok(ret),
    }
}

/// Fails with the reason of the oldest promise still rejected with no handler, as a throw of it would.
fn first_unhandled(ctx: &Ctx, unhandled: &Unhandled) -> Result<(), InvocationError> {
    let first = unhandled.borrow().oldest();
    match first {
        Some(promise) => {
            let promise = promise.restore(ctx).map_err(|e| err("script-error", e.to_string()))?;
            Err(rejection(ctx, &promise))
        }
        None => Ok(()),
    }
}

/// Run the queue dry, then fail the call if a stop landed or a rejection is still unhandled. It runs wherever script has just run
/// with no other check after it: at the top level, and after the answer was read (a `toJSON` or a getter can queue work).
fn quiesce(ctx: &Ctx, unhandled: &Unhandled) -> Result<(), InvocationError> {
    drain_jobs(ctx)?;
    if let Some(stop) = stopped_now() {
        return Err(stop);
    }
    first_unhandled(ctx, unhandled)
}

/// A rejected promise's reason, as the error a throw of it would have ended the call with.
fn rejection<'js>(ctx: &Ctx<'js>, promise: &Promise<'js>) -> InvocationError {
    match promise.result::<Value>() {
        Some(Err(e)) => failure(&CaughtError::from_error(ctx, e)),
        _ => err("script-error", "a promise was rejected"),
    }
}

/// The error for a `handle` return the runner cannot apply (ADR-0161 D16), minted here like
/// `cpu-budget` so the host trusts the code.
fn bad_return(detail: String) -> InvocationError {
    err("invalid-verb-response", detail)
}

/// A JS number as a status the host can be asked about: an integer in 0..=65535.
fn status_u16(n: f64) -> Option<u16> {
    (n.fract() == 0.0 && (0.0..=65535.0).contains(&n)).then_some(n as u16)
}

/// A script-chosen name is echoed in a detail only when it is a short token (the host's rule for
/// field names), so a huge or control-laden name cannot ride into the record the host attests.
fn printable<'a>(name: &'a str, placeholder: &'a str) -> &'a str {
    let tchar = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if !name.is_empty() && name.len() <= 64 && name.bytes().all(tchar) {
        name
    } else {
        placeholder
    }
}

/// Apply the `{status, headers, body}` a `handle` returned through the response setters and
/// produce the body bytes. `undefined` counts as `{}`; an absent member leaves earlier setter calls
/// in force and a returned one replaces them (ADR-0161 D16).
fn apply_handle_return<'js>(
    ctx: &Ctx<'js>,
    ret: Value<'js>,
    after_read: &dyn Fn() -> Result<(), InvocationError>,
) -> Result<Vec<u8>, InvocationError> {
    const SHAPE: &str = "return {status, headers, body}";
    if ret.is_undefined() {
        return Ok(Vec::new());
    }
    let obj = match ret.as_object() {
        Some(o) if !ret.is_array() && !ret.is_function() => o.clone(),
        _ => {
            let what = if ret.is_null() {
                "null"
            } else if ret.is_array() {
                "an array"
            } else if ret.is_function() {
                "a function"
            } else if ret.is_string() {
                "a string"
            } else if ret.is_bool() {
                "a boolean"
            } else if ret.is_number() {
                "a number"
            } else if ret.is_symbol() {
                "a symbol"
            } else {
                "a bigint"
            };
            return Err(bad_return(format!("handle returned {what}; {SHAPE}")));
        }
    };
    let script_err = |e: rquickjs::Error| err("script-error", e.to_string());
    // Own properties only, non-enumerable ones included, so a misspelled key cannot hide and an
    // inherited member is never applied.
    let (mut has_status, mut has_headers, mut has_body) = (false, false, false);
    for key in obj.own_keys::<Value>(Filter::new().string().symbol()) {
        let key = key.map_err(script_err)?;
        // A symbol's description is the script's own text, so it stays out of the attested detail.
        let Some(key) = key.as_string() else {
            return Err(bad_return("handle returned a symbol key; its keys are status, headers, body".to_string()));
        };
        let key = key.to_string().map_err(script_err)?;
        match key.as_str() {
            "status" => has_status = true,
            "headers" => has_headers = true,
            "body" => has_body = true,
            _ => {
                return Err(bad_return(format!(
                    "handle returned '{}'; its keys are status, headers, body",
                    printable(&key, "(unprintable key)")
                )))
            }
        }
    }
    let member = |present: bool, name: &str| -> Result<Value<'js>, InvocationError> {
        if present {
            obj.get(name).map_err(script_err)
        } else {
            Ok(Value::new_undefined(ctx.clone()))
        }
    };
    let status = member(has_status, "status")?;
    let headers = member(has_headers, "headers")?;
    let body = member(has_body, "body")?;
    // Everything the handle supplies is read into plain values first: a getter, a Proxy trap or a `toJSON` is script, and a
    // value it computes after the call stopped is not the script's own. Then the stop is checked once, and nothing below runs script.
    let status = if status.is_undefined() {
        None
    } else {
        let Some(n) = status.as_number().and_then(status_u16) else {
            return Err(bad_return(
                "handle returned a status that is not an HTTP status code (an integer)".to_string(),
            ));
        };
        Some(n)
    };
    let mut fields: Vec<(String, String)> = Vec::new();
    if !headers.is_undefined() {
        let Some(h) = headers.as_object().filter(|_| !headers.is_array() && !headers.is_function()) else {
            return Err(bad_return("handle returned headers that are not an object of names to strings".to_string()));
        };
        for name in h.keys::<String>() {
            let name = name.map_err(script_err)?;
            let value: Value = h.get(name.as_str()).map_err(script_err)?;
            let Some(value) = value.as_string().map(|v| v.to_string()) else {
                return Err(bad_return(format!(
                    "handle returned header '{}' with a value that is not a string",
                    printable(&name, "(unprintable field name)")
                )));
            };
            let value = value.map_err(|e| err("script-error", e.to_string()))?;
            fields.push((name, value));
        }
    }
    let body = value_to_bytes(ctx, body);
    // The reads above are script, and what they queued runs before anything is applied; the bytes already read stay the body.
    if body.is_ok() {
        after_read()?;
    }
    if let Some(stop) = stopped_now() {
        return Err(stop);
    }
    if let Some(n) = status {
        response::set_status(n)?;
    }
    for (name, value) in &fields {
        // Names match case-insensitively; content-type has its own setter and declared set.
        let r = if name.eq_ignore_ascii_case("content-type") {
            response::set_content_type(value)
        } else {
            response::set_header(name, value)
        };
        r?;
    }
    body
}

/// Coerce a JS return value to response bytes: a string passes through; a `Uint8Array` or
/// `ArrayBuffer` leaves as its raw bytes (ADR-0126 D7); an object/array is JSON-stringified;
/// null/undefined is an empty body.
fn value_to_bytes<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> Result<Vec<u8>, InvocationError> {
    if v.is_undefined() || v.is_null() {
        return Ok(Vec::new());
    }
    if let Some(s) = v.as_string() {
        return s.to_string().map(String::into_bytes).map_err(|e| err("script-error", e.to_string()));
    }
    if let Some(obj) = v.as_object() {
        if let Some(ta) = obj.as_typed_array::<u8>() {
            // SAFETY: `as_bytes` borrows the backing store, which is only invalidated by running
            // JS (a detach, a resize) or by dropping the buffer. Neither can happen between taking
            // the slice and `to_vec()` on the next line: no script runs and `ta` is held. rquickjs
            // 0.14 returns `None` for a detached buffer or an out-of-bounds view, so a stale length
            // is never read.
            return match unsafe { ta.as_bytes() } {
                Some(b) => Ok(b.to_vec()),
                None => Err(err("script-error", "invoke returned a detached or out-of-bounds buffer")),
            };
        } else if let Some(ab) = ArrayBuffer::from_object(obj.clone()) {
            // SAFETY: as above. The slice is copied immediately, with no JS running and `ab` held;
            // a detached buffer yields `None`, which is a `script-error`.
            return match unsafe { ab.as_bytes() } {
                Some(b) => Ok(b.to_vec()),
                None => Err(err("script-error", "invoke returned a detached or out-of-bounds buffer")),
            };
        } else if ctx.globals().get::<_, Value>("ArrayBuffer").map(|ctor| obj.is_instance_of(&ctor)).unwrap_or(false) {
            // `ArrayBuffer::from_object` declines a detached buffer, so it is recognised by class.
            return Err(err("script-error", "invoke returned a detached or out-of-bounds buffer"));
        }
    }
    match ctx.json_stringify(v).map_err(|e| err("script-error", e.to_string()))? {
        Some(s) => s.to_string().map(String::into_bytes).map_err(|e| err("script-error", e.to_string())),
        None => Ok(Vec::new()),
    }
}

/// Name of the one WASI environment value the runner reads: an embedder's lower interrupt cap.
const TICK_CAP_VAR: &str = "RESTACT_JS_MAX_TICKS";

/// The interrupt cap for this instance, from the embedder's `RESTACT_JS_MAX_TICKS`. Unset or blank is
/// the built-in cap; a plain positive integer lowers it and is clamped, never raising it; anything
/// else (including 0) is refused so a mistyped safety bound is not silently ignored. The message
/// never echoes the value.
fn tick_cap(raw: Option<&std::ffi::OsStr>) -> Result<u32, InvocationError> {
    let Some(raw) = raw else { return Ok(MAX_INTERRUPT_TICKS) };
    let bad = || err("internal", format!("{TICK_CAP_VAR} must be a positive integer"));
    let text = raw.to_str().ok_or_else(bad)?.trim_matches(|c: char| c.is_ascii_whitespace());
    if text.is_empty() {
        return Ok(MAX_INTERRUPT_TICKS);
    }
    if !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let digits = text.trim_start_matches('0');
    if digits.is_empty() {
        return Err(bad());
    }
    // Too many digits for u64 is above the built-in cap, so it clamps.
    let wanted = digits.parse::<u64>().unwrap_or(u64::MAX);
    Ok(wanted.min(MAX_INTERRUPT_TICKS as u64) as u32)
}

/// `run` under the built-in cap (tests; production reads the embedder's cap in `invoke`).
#[cfg(test)]
fn run(script: &[u8], input: &[u8]) -> Result<Vec<u8>, InvocationError> {
    run_with_tick_cap(script, input, tick_cap(None)?)
}

/// `run` with an explicit heap (the seam the engine-setup test drives with a tiny one).
#[cfg(test)]
fn run_with_heap(script: &[u8], input: &[u8], heap: usize) -> Result<Vec<u8>, InvocationError> {
    run_with_limits(script, input, MAX_INTERRUPT_TICKS, heap)
}

/// `run` with an explicit interrupt cap (the embedder's, or a small one in unit tests).
#[cfg(test)]
fn run_with_tick_cap(script: &[u8], input: &[u8], max_ticks: u32) -> Result<Vec<u8>, InvocationError> {
    run_with_limits(script, input, max_ticks, SCRIPT_HEAP_BYTES)
}

fn run_with_limits(script: &[u8], input: &[u8], max_ticks: u32, heap: usize) -> Result<Vec<u8>, InvocationError> {
    run_mode(script, input, max_ticks, heap, false)
}

/// Evaluate the script and call its entry point. `http` is the frame mode 0x03 of a verb deployed
/// with `http=true`: it calls `handle(input)` when the script defines one and applies its return
/// through the response setters; otherwise (and in mode 0x01, which never looks for `handle`) it
/// calls `invoke(input)` (ADR-0161 D16).
fn run_mode(script: &[u8], input: &[u8], max_ticks: u32, heap: usize, http: bool) -> Result<Vec<u8>, InvocationError> {
    let (rt, tripped, refused) = new_runtime(max_ticks, heap)?;
    let ctx = Context::full(&rt).map_err(|e| err("internal", e.to_string()))?;
    let _engine = EngineGuard::new(&ctx);
    let script = script.to_vec();
    let input = String::from_utf8_lossy(input).into_owned();
    let unhandled: Unhandled = Rc::default();
    if drains_queue() {
        let list = unhandled.clone();
        rt.set_host_promise_rejection_tracker(Some(Box::new(move |ctx, promise, _reason, handled| {
            track_rejection(&ctx, &list, promise, handled)
        })));
    }

    let (result, overflowed, engine_refused) = ctx.with(|ctx| {
        let result = (|| -> Result<Vec<u8>, InvocationError> {
            install_globals(&ctx).map_err(|e| err("internal", e.to_string()))?;
            // Defining the entry point does not execute it; only the script's top level runs.
            ctx.eval::<(), _>(script).catch(&ctx).map_err(|e| err("script-error", e.to_string()))?;
            // A microtask checkpoint: work the top level queued runs before the entry is called, as in any host that evaluates a script.
            if drains_queue() {
                quiesce(&ctx, &unhandled)?;
            }
            // Mode 0x01 never looks for `handle`; in mode 0x03 a `handle` that is not a function counts as none.
            let handle: Option<Function> = if http {
                ctx.globals().get::<_, Value>("handle").map_err(|e| err("script-error", e.to_string()))?.into_function()
            } else {
                None
            };
            let entry: Function = match &handle {
                Some(h) => h.clone(),
                None => {
                    let missing = if http {
                        "script must define a function `handle(input)` or `invoke(input)`"
                    } else {
                        "script must define a function `invoke(input)`"
                    };
                    ctx.globals().get("invoke").map_err(|_| err("invalid-input", missing))?
                }
            };
            let called = entry.call::<_, Value>((input,)).catch(&ctx);
            // A return after a stop is not the script's own: neither the status and headers of a handle nor the bytes of an
            // answer are read from it.
            if called.is_ok() {
                if let Some(stop) = stopped_now() {
                    return Err(stop);
                }
            }
            // A throw runs no queued job: the call already failed. A normal return runs them all before its answer is read.
            let ret = match called {
                Ok(ret) if drains_queue() => settle(&ctx, &unhandled, ret)?,
                Ok(ret) => ret,
                Err(caught) => return Err(failure(&caught)),
            };
            let after_read = || if drains_queue() { quiesce(&ctx, &unhandled) } else { Ok(()) };
            if handle.is_some() {
                apply_handle_return(&ctx, ret, &after_read)
            } else {
                let body = value_to_bytes(&ctx, ret);
                if body.is_ok() {
                    after_read()?;
                }
                body
            }
        })();
        // The list holds values of this runtime, so it is emptied while the runtime is locked and alive.
        unhandled.borrow_mut().by_promise.clear();
        (result, stack_overflowed(&ctx), heap_refused(&ctx))
    });
    // One check for every path above, in this order (`stop_answer`). A trip wins over whatever the aborted script produced, a
    // stack overflow included. An overflow ends the call whatever the script returned or threw afterwards: it is the engine's
    // flag, never the error's text or class, that decides, so a guest's own `RangeError` with the same words stays ordinary, and
    // it wins over a heap refusal the script caught earlier. A refused allocation (ADR-0179) ends the call too: the engine
    // stops the script at the refusal, so what follows is never the script's own, and a value or tag it produced before is not
    // read. The allocator's record names the cause; the engine's flag covers a refusal it ignored.
    match stop_answer(tripped.get(), overflowed, refused.get().or(engine_refused.then_some(heap::Cause::Cap))) {
        Some(stop) => Err(stop),
        None => result,
    }
}

#[cfg(test)]
fn validate(script: &[u8]) -> Result<Vec<u8>, InvocationError> {
    validate_with_heap(script, SCRIPT_HEAP_BYTES)
}

/// Compile-only syntax check (ADR-0024): `Module::declare` parses + bytecode-
/// compiles the source with `COMPILE_ONLY`, WITHOUT evaluating it. Strict-module
/// parsing is a superset of the strict-script syntax the runner uses at invoke,
/// so this never rejects a valid verb (it only tolerates `import`/`export`, which
/// then fail at invoke). Returns an empty payload on success, a `syntax-error`, or `memory-limit`
/// when the parse overflowed the stack; the host maps both to 422.
fn validate_with_heap(script: &[u8], heap: usize) -> Result<Vec<u8>, InvocationError> {
    let (rt, _, _) = new_runtime(MAX_INTERRUPT_TICKS, heap)?;
    let ctx = Context::full(&rt).map_err(|e| err("internal", e.to_string()))?;
    let script = script.to_vec();
    ctx.with(|ctx| match Module::declare(ctx.clone(), "verb", script).catch(&ctx) {
        Ok(_declared) => Ok(Vec::new()), // parsed; deliberately not evaluated
        // The engine's flag decides, never the text: a source too deep for the parser has no position to report.
        Err(_) if stack_overflowed(&ctx) => Err(stack_limit()),
        Err(e) => Err(err("syntax-error", e.to_string())),
    })
}

impl Guest for Component {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        // Fail closed before reading the frame: an unchecked out-of-memory path in the vendored QuickJS
        // can corrupt low linear memory on wasm32, so a used instance never serves again (ADR-0171).
        if SERVED.with(|s| s.replace(true)) {
            return Err(err("internal", "a runner instance serves one call"));
        }
        let f = parse_frame(&payload).map_err(|m| err("internal", m))?;
        let heap = effective_heap(f.heap_cap);
        // Read per frame, before the mode dispatch, so a malformed value fails validate (deploy) too.
        let cap = tick_cap(std::env::var_os(TICK_CAP_VAR).as_deref())?;
        match f.mode {
            FRAME_RUN => run_with_limits(f.script, f.input, cap, heap),
            // ADR-0161 D16: the run of an HTTP verb calls `handle` when the script defines one, under
            // the same embedder interrupt cap as a plain run.
            FRAME_HTTP => run_mode(f.script, f.input, cap, heap, true),
            FRAME_VALIDATE => validate_with_heap(f.script, heap),
            _ => Err(err("internal", "unknown script frame mode")),
        }
    }
}

bindings::export!(Component with_types_in bindings);

#[cfg(test)]
mod tests {
    use super::{
        effective_heap, parse_frame, run, FRAME_RUN, FRAME_VALIDATE, MIN_SCRIPT_HEAP_BYTES, SCRIPT_HEAP_BYTES,
    };

    /// Build a frame exactly as the host's `frame()` does, for round-trip tests.
    fn frame(mode: u8, script: &[u8], input: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(7 + script.len() + input.len());
        f.extend_from_slice(&[0x52, 0x41, mode]);
        f.extend_from_slice(&(script.len() as u32).to_le_bytes());
        f.extend_from_slice(script);
        f.extend_from_slice(input);
        f
    }

    #[test]
    fn parse_frame_roundtrips_and_malformed_failures() {
        let run_f = frame(FRAME_RUN, b"code", b"in");
        let f = parse_frame(&run_f).unwrap();
        assert_eq!(f.mode, FRAME_RUN);
        assert_eq!(f.heap_cap, None);
        assert_eq!(f.script, b"code");
        assert_eq!(f.input, b"in");

        // Validate frames carry no input.
        let val = frame(FRAME_VALIDATE, b"code", b"");
        let f = parse_frame(&val).unwrap();
        assert_eq!(f.mode, FRAME_VALIDATE);
        assert_eq!(f.script, b"code");
        assert!(f.input.is_empty());

        // Empty script and empty input are valid (zero-length script).
        let empty = frame(FRAME_RUN, b"", b"");
        let f = parse_frame(&empty).unwrap();
        assert!(f.script.is_empty() && f.input.is_empty());

        // #1088: a payload the host would never build is a host fault, so the runner answers
        // `internal` (the detail keeps saying which part failed), never a runner-private code.
        // Declared script length runs past the buffer → rejected, never an OOB read.
        let mut oob = vec![0x52, 0x41, FRAME_RUN];
        oob.extend_from_slice(&100u32.to_le_bytes());
        oob.extend_from_slice(b"short");
        for (label, raw) in [
            ("empty", &b""[..]),
            ("6 bytes", &b"RA\x01\x00\x00\x00"[..]),
            ("wrong magic", &b"XX\x01\x00\x00\x00\x00"[..]),
            ("length out of bounds", &oob[..]),
        ] {
            assert!(parse_frame(raw).is_err(), "parse_frame should reject {label}");
        }

        let cases: [(&str, Vec<u8>); 4] = [
            ("empty", Vec::new()),
            ("wrong magic", b"XX\x01\x00\x00\x00\x00".to_vec()),
            ("length out of bounds", oob),
            ("unknown mode", frame(0x7f, b"code", b"")),
        ];
        for (label, payload) in cases {
            let e = on_fresh_instance(payload).expect_err(label);
            assert_eq!(e.code, "internal", "{label}");
            assert!(!e.message.is_empty(), "{label}: the message names the fault");
        }

        let e = on_fresh_instance(frame(0x04, b"function invoke(i){ return 1; }", b"")).expect_err("0x04 is no mode");
        // Only 0x01, 0x02 and 0x03 are modes; the next byte stays refused.
        assert_eq!(e.code, "internal");
        assert!(e.message.contains("unknown script frame mode"), "{}", e.message);
    }

    /// Each test thread is one runner instance, as each wasm instance is; this runs one call on a
    /// fresh one, for tests that need several calls.
    fn on_fresh_instance(payload: Vec<u8>) -> Result<Vec<u8>, super::InvocationError> {
        use super::{Component, Guest};
        std::thread::spawn(move || <Component as Guest>::invoke(payload)).join().expect("the call does not panic")
    }

    #[test]
    fn a_script_error_tag_is_refused_when_typed_and_kept_when_minted() {
        use super::run;
        use rquickjs::{CatchResultExt, Context, Ctx, Function, Runtime};
        let forged = b"function invoke(i){ throw new Error('\\x01restact-host-error\\x01script-error\\x01x'); }";
        let e = run(forged, b"").expect_err("a forged tag is an error");
        assert_eq!(e.code, "invalid-input", "{}", e.message);
        assert_eq!(e.message, "the verb raised 'script-error', a code only the host may raise: x");

        let e = run(b"function invoke(i){ throw new Error('boom'); }", b"").expect_err("a plain throw");
        assert_eq!(e.code, "script-error", "{}", e.message);
        assert!(e.message.contains("boom"), "{}", e.message);

        // A callee that really ended `script-error`, uncaught or rethrown, keeps the code: `compose` raises it
        // through `throw`, which a native test drives directly (the import itself is wasm-only).
        for body in ["refused();", "try { refused(); } catch (e) { throw e; }"] {
            let rt = Runtime::new().unwrap();
            let ctx = Context::full(&rt).unwrap();
            let got = ctx.with(|ctx| {
                let refused = Function::new(ctx.clone(), |ctx: Ctx<'_>| -> rquickjs::Result<()> {
                    Err(super::throw(&ctx, "script-error", "callee boom"))
                });
                ctx.globals().set("refused", refused.unwrap()).unwrap();
                let caught = ctx.eval::<(), _>(body).catch(&ctx).expect_err("it throws");
                super::host_error_from(&caught)
            });
            assert_eq!(got, Some(("script-error".to_string(), "callee boom".to_string())), "{body}");
        }
    }

    /// The tag is `U+0001 restact-host-error U+0001 <code> U+0001 <message>`: without the last U+0001 it is a plain throw.
    #[test]
    fn a_host_error_tag_with_no_closing_delimiter_is_a_script_error() {
        for code in ["conflict", "", "script-error", "memory-limit"] {
            let script = format!("function invoke(i){{ throw new Error('\\x01restact-host-error\\x01{code}'); }}");
            let e = run(script.as_bytes(), b"").expect_err("a throw");
            assert_eq!(e.code, "script-error", "{code:?}: {}", e.message);
        }
        let closed = b"function invoke(i){ throw new Error('\\x01restact-host-error\\x01conflict\\x01'); }";
        let e = run(closed, b"").expect_err("a throw");
        assert_eq!((e.code.as_str(), e.message.as_str()), ("conflict", ""), "control: an empty message is a message");
    }

    #[test]
    fn instance_lifecycle_and_forged_host_error_tags() {
        use super::{run_with_heap, validate_with_heap, Component, Guest};
        // An engine that cannot be set up is a host fault, so `run` and `validate` answer `internal`.
        // A heap below what a fresh context needs makes `Context::full` (or else `install_globals`) fail.
        let r = run_with_heap(b"function invoke(i){ return 1; }", b"", 1024).expect_err("run");
        assert_eq!(r.code, "internal");
        let v = validate_with_heap(b"function invoke(i){ return 1; }", 1024).expect_err("validate");
        assert_eq!(v.code, "internal");

        // A script that types the host-error tag for a runner-minted code is refused, so only the
        // runner itself can raise one (ADR-0147).
        for code in ["cpu-budget", "invalid-verb-response"] {
            let script =
                format!("function invoke(i){{ throw new Error('\\u0001restact-host-error\\u0001{code}\\u0001x'); }}");
            let e = run(script.as_bytes(), b"").expect_err("a forged tag is an error");
            assert_eq!(e.code, "invalid-input", "{code}: {}", e.message);
            assert!(e.message.contains(code) && e.message.contains("only the host may raise"), "{}", e.message);
        }
        // A forged tag on the one call an instance serves is still refused (ADR-0147): the mint set
        // starts empty on every instance.
        let forged = b"function invoke(i){ throw new Error('\\u0001restact-host-error\\u0001memory-limit\\u0001x'); }";
        let e = on_fresh_instance(frame(FRAME_RUN, forged, b"")).expect_err("a forged tag is an error");
        assert_eq!(e.code, "invalid-input", "{}", e.message);

        // A runner instance serves one call: a second `invoke` on it is refused `internal` before its frame
        // is read, in RUN and in VALIDATE mode, so memory a refused allocation corrupted never serves a
        // later call. The refusal is the same whatever the second frame holds and whatever the first answered.
        // The guard does not make a fresh instance fail: a first call on each of several instances runs.
        let ok = b"function invoke(i){ return 1; }";
        let bad = b"function invoke(i){ throw new Error('boom'); }";
        for (label, first, second) in [
            ("run after run", frame(FRAME_RUN, ok, b""), frame(FRAME_RUN, ok, b"")),
            ("run after a failed run", frame(FRAME_RUN, bad, b""), frame(FRAME_RUN, ok, b"")),
            ("validate after run", frame(FRAME_RUN, ok, b""), frame(FRAME_VALIDATE, ok, b"")),
            ("run after validate", frame(FRAME_VALIDATE, ok, b""), frame(FRAME_RUN, ok, b"")),
            ("validate after validate", frame(FRAME_VALIDATE, ok, b""), frame(FRAME_VALIDATE, ok, b"")),
            ("http after run", frame(FRAME_RUN, ok, b""), frame(0x03, ok, b"")),
        ] {
            // A thread per pair keeps the cells independent of the harness's threads.
            let r = std::thread::spawn(move || {
                let _ = <Component as Guest>::invoke(first);
                <Component as Guest>::invoke(second)
            })
            .join()
            .expect("the calls do not panic");
            let e = r.expect_err(label);
            assert_eq!(e.code, "internal", "{label}: {}", e.message);
            assert_eq!(e.message, "a runner instance serves one call", "{label}");
        }
        let ok_frame = frame(FRAME_RUN, ok, b"");
        // The refusal comes before the frame is parsed: a second call whose frame is garbage gets the
        // one-call refusal, not the frame parser's error, so nothing of its payload is read on a used instance.
        let (used, fresh) = std::thread::spawn(move || {
            let _ = <Component as Guest>::invoke(ok_frame);
            let used = <Component as Guest>::invoke(b"not a frame".to_vec()).expect_err("refused").message;
            let fresh = on_fresh_instance(b"not a frame".to_vec()).expect_err("a fresh instance parses it").message;
            (used, fresh)
        })
        .join()
        .expect("the calls do not panic");
        assert_eq!(used, "a runner instance serves one call");
        assert_ne!(used, fresh, "a used instance's refusal is not the frame parser's: {used}");

        // Fresh instances each serve their first call.
        assert_eq!(on_fresh_instance(frame(FRAME_RUN, ok, b"")).expect("run"), b"1");
        assert!(on_fresh_instance(frame(FRAME_VALIDATE, ok, b"")).is_ok(), "validate");
        assert_eq!(on_fresh_instance(frame(FRAME_RUN, ok, b"")).expect("run on another instance"), b"1");
        let invoke_script = b"function invoke(i){ return 'A' + i; }";
        let plain = on_fresh_instance(frame(0x01, invoke_script, b"x")).expect("mode 0x01 runs");
        // A frame in HTTP mode (0x03) runs `invoke(input)` like a plain run: a script with no `handle`
        // answers in 0x03 exactly as in 0x01.
        let http = on_fresh_instance(frame(0x03, invoke_script, b"x"))
            .unwrap_or_else(|e| panic!("mode 0x03 must run invoke: {}: {}", e.code, e.message));
        assert_eq!(http, plain, "0x03 answers what 0x01 answers");
        assert!(String::from_utf8_lossy(&http).contains('A'), "control: the script ran");
    }

    /// The flagged frame of ADR-0171: bit 0x80 of the mode byte, then a little-endian u32 heap cap.
    fn capped(mode: u8, cap: u32, script: &[u8], input: &[u8]) -> Vec<u8> {
        let mut f = vec![0x52, 0x41, mode | 0x80];
        f.extend_from_slice(&cap.to_le_bytes());
        f.extend_from_slice(&(script.len() as u32).to_le_bytes());
        f.extend_from_slice(script);
        f.extend_from_slice(input);
        f
    }

    #[test]
    fn flagged_frame_heap_cap_parsing_and_enforcement() {
        // A flagged frame parses to the mode without the flag, the cap, the script and the input, in
        // every mode; an unflagged frame carries no cap.
        for mode in [FRAME_RUN, FRAME_VALIDATE, 0x03] {
            let payload = capped(mode, 4 * 1024 * 1024, b"code", b"in");
            let f = parse_frame(&payload).unwrap();
            assert_eq!(f.mode, mode, "the flag is not part of the mode");
            assert_eq!(f.heap_cap, Some(4 * 1024 * 1024));
            assert_eq!(f.script, b"code");
            assert_eq!(f.input, b"in");
        }
        assert_eq!(parse_frame(&frame(FRAME_RUN, b"code", b"in")).unwrap().heap_cap, None);

        // Truncated flagged frames fail closed.
        // The flag adds exactly four bytes: a frame cut inside the cap field, or whose script length
        // runs past the end behind a valid cap, fails closed.
        let mut short = vec![0x52, 0x41, 0x81];
        short.extend_from_slice(&[0x00, 0x10]);
        assert!(parse_frame(&short).is_err(), "two of four cap bytes");
        // Long enough for the unflagged 7-byte header but not for the flagged 11-byte one.
        let mut header = vec![0x52, 0x41, 0x81];
        header.extend_from_slice(&(MIN_SCRIPT_HEAP_BYTES as u32).to_le_bytes());
        header.extend_from_slice(&[0x00, 0x00]);
        assert!(parse_frame(&header).is_err(), "a cap with a cut-off script length");
        let mut oob = vec![0x52, 0x41, 0x81];
        oob.extend_from_slice(&(MIN_SCRIPT_HEAP_BYTES as u32).to_le_bytes());
        oob.extend_from_slice(&100u32.to_le_bytes());
        oob.extend_from_slice(b"short");
        assert!(parse_frame(&oob).is_err(), "script length out of bounds");

        // Reserved bits and unknown modes fail closed with or without the flag.
        let floor = MIN_SCRIPT_HEAP_BYTES as u32;
        // Only 0x80 is an option bit, so a reserved bit (0x40, or any other) or an unknown mode fails
        // closed with or without the flag.
        assert!(parse_frame(&capped(0x41, floor, b"code", b"")).is_err(), "0x40 | 0x80 | run");
        for bit in [0x04u8, 0x08, 0x10, 0x20, 0x40] {
            assert!(parse_frame(&capped(FRAME_RUN | bit, floor, b"code", b"")).is_err(), "flagged, bit {bit:#x}");
            assert!(parse_frame(&frame(FRAME_RUN | bit, b"code", b"")).is_err(), "unflagged, bit {bit:#x}");
        }
        assert!(parse_frame(&capped(0x05, floor, b"code", b"")).is_err(), "flagged unknown mode");
        assert!(parse_frame(&capped(0x00, floor, b"code", b"")).is_err(), "flagged mode zero");

        // Floor enforcement and effective_heap clamping.
        // The floor: a cap one byte under it, or zero, is a malformed frame; the floor itself parses.
        // The measured minimum heap for a trivial script is about 116 KB natively (so 1 MiB leaves
        // wide margin for the wasm build).
        assert_eq!(
            MIN_SCRIPT_HEAP_BYTES,
            1024 * 1024,
            "the pinned floor: the measured minimum rounded up to a whole MiB"
        );
        assert_eq!(parse_frame(&capped(FRAME_RUN, floor, b"code", b"")).unwrap().heap_cap, Some(floor));
        assert!(parse_frame(&capped(FRAME_RUN, floor - 1, b"code", b"")).is_err());
        assert!(parse_frame(&capped(FRAME_RUN, 0, b"code", b"")).is_err());
        // The effective heap is the smaller of the cap and the built-in heap: a cap only lowers it.
        assert_eq!(effective_heap(None), SCRIPT_HEAP_BYTES);
        assert_eq!(effective_heap(Some(4 * 1024 * 1024)), 4 * 1024 * 1024);
        assert_eq!(effective_heap(Some(SCRIPT_HEAP_BYTES as u32)), SCRIPT_HEAP_BYTES);
        assert_eq!(effective_heap(Some(64 * 1024 * 1024)), SCRIPT_HEAP_BYTES, "above 24 MiB is 24 MiB, not an error");
        assert_eq!(effective_heap(Some(u32::MAX)), SCRIPT_HEAP_BYTES);

        // End to end through Guest::invoke.
        // End to end through the guest entry point: a flagged frame under the floor answers `internal`,
        // and one at the floor runs the trivial script.
        let script = b"function invoke(i){ return i; }";
        assert_eq!(on_fresh_instance(capped(FRAME_RUN, floor, script, b"hi")).expect("runs at the floor"), b"hi");
        let e = on_fresh_instance(capped(FRAME_RUN, floor - 1, script, b"hi")).expect_err("under the floor");
        assert_eq!(e.code, "internal");
        let mem = b"function invoke(i){ var k = []; for (var n = 0; n < 8; n++) k.push('x'.repeat(1048576) + n); return String(k.length); }";
        let e = on_fresh_instance(capped(FRAME_RUN, 4 * 1024 * 1024, mem, b"")).expect_err("over the cap");
        assert_eq!(e.code, "memory-limit");
        assert_eq!(e.message, "script heap limit exceeded");
        assert_eq!(on_fresh_instance(frame(FRAME_RUN, mem, b"")).expect("uncapped"), b"8");
    }

    /// ADR-0126: the detail the host writes into a `memory-limit` refusal (host constants only).
    const DETAIL: &str = "binary value is over the 6291456-byte read limit for script verbs \
        (a quarter of the 24 MiB script heap); read it from a compiled verb";
    const TAG: &str = "\u{1}restact-host-error\u{1}";

    /// Run `body` (a JS function body) with a global `fetched()` that returns `binary_to_js` of
    /// `v`, exactly as `obj.getBytes()` does with the host's answer. The host imports are wasm-only,
    /// so a native test drives the conversion seam, not the import. `Err` is the uncaught
    /// exception as `(code, message)` the way `run` would surface it.
    fn with_fetched(body: &str, v: Option<(String, Vec<u8>)>) -> Result<String, (String, String)> {
        use rquickjs::{CatchResultExt, Context, Ctx, Function, Runtime, Value};
        fn install<'js>(ctx: &Ctx<'js>, v: Option<(String, Vec<u8>)>) -> rquickjs::Result<()> {
            ctx.globals().set(
                "fetched",
                Function::new(ctx.clone(), move |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
                    super::binary_to_js(&ctx, v.clone())
                })?,
            )
        }
        let rt = Runtime::new().unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            install(&ctx, v).unwrap();
            ctx.eval::<String, _>(format!("(function(){{ {body} }})()")).catch(&ctx).map_err(|caught| {
                super::host_error_from(&caught).unwrap_or_else(|| ("script-error".to_string(), caught.to_string()))
            })
        })
    }

    #[test]
    fn retained_get_bytes_results_end_the_call_at_the_script_heap_cap() {
        use rquickjs::{CatchResultExt, Context, Ctx, Function, Value};
        // 64 retained values of 1 MiB are far past an 8 MiB heap; a result held outside the heap would let the loop finish.
        let (rt, tripped, refused) = super::new_runtime(super::MAX_INTERRUPT_TICKS, 8 << 20).unwrap();
        let ctx = Context::full(&rt).unwrap();
        let _engine = super::EngineGuard::new(&ctx);
        fn install<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<()> {
            ctx.globals().set(
                "fetched",
                Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Value<'js>> {
                    super::binary_to_js(&ctx, Some(("application/octet-stream".into(), vec![7; 1 << 20])))
                })?,
            )
        }
        let (survived, stop) = ctx.with(|ctx| {
            install(&ctx).unwrap();
            let r = ctx
                .eval::<String, _>(
                    "var keep = []; for (var i = 0; i < 64; i++) { keep.push(fetched().data); } 'survived'",
                )
                .catch(&ctx);
            let stop = super::stop_answer(
                tripped.get(),
                super::stack_overflowed(&ctx),
                refused.get().or(super::heap_refused(&ctx).then_some(super::heap::Cause::Cap)),
            );
            (r.is_ok(), stop)
        });
        assert_eq!(stop.map(|e| e.code), Some("memory-limit".to_string()), "survived: {survived}");
    }

    #[test]
    fn binary_to_js_conversion_and_tagged_refusals() {
        // A value crosses as `{ contentType, data }` with `data` a `Uint8Array` holding the bytes.
        let bytes = vec![0x89, b'P', b'N', b'G', 0, 255, 128];
        let out = with_fetched(
            "var r = fetched(); return JSON.stringify([r.contentType, r.data instanceof Uint8Array, r.data.length, Array.from(r.data)]);",
            Some(("image/png".into(), bytes.clone())),
        )
        .expect("a value is returned, not thrown");
        assert_eq!(out, format!("[\"image/png\",true,7,{:?}]", bytes).replace(' ', ""));
        // An empty value is still a value, not `undefined`.
        let out = with_fetched(
            "var r = fetched(); return r === undefined ? 'undef' : r.contentType + ':' + r.data.length;",
            Some(("application/octet-stream".into(), vec![])),
        )
        .unwrap();
        assert_eq!(out, "application/octet-stream:0");
        assert_eq!(with_fetched("return String(fetched());", None).unwrap(), "undefined");

        // Tagged refusal throws catchably and preserves code/detail when uncaught.
        // A refusal (a content type that starts with the host-error tag) is raised, catchably, with
        // the code and detail the tag carries; it is never returned as a value.
        let refusal = Some((format!("{TAG}memory-limit\u{1}{DETAIL}"), vec![]));
        // Uncaught: the original code and detail survive to the invocation error.
        let (code, message) = with_fetched("var r = fetched(); return 'returned ' + typeof r;", refusal.clone())
            .expect_err("a refusal must throw");
        assert_eq!(code, "memory-limit");
        assert_eq!(message, DETAIL);
        // Caught: the script sees an Error whose message names the code.
        let out = with_fetched(
            "try { fetched(); return 'no-throw'; } catch (e) { return e.message.includes('memory-limit') + ':' + e.message.includes('compiled verb'); }",
            refusal,
        )
        .expect("a caught refusal is the script's own result");
        assert_eq!(out, "true:true");

        // Tag only recognised at start of content type.
        // The tag is recognised at the START of the content type only: an ordinary value whose type
        // merely mentions it later is a value.
        let ct = format!("image/png; note={TAG}memory-limit\u{1}x");
        let out = with_fetched(
            "var r = fetched(); return r.data.length + ':' + (r.contentType.length > 0);",
            Some((ct, vec![1, 2])),
        )
        .expect("not a refusal");
        assert_eq!(out, "2:true");
    }

    #[test]
    fn return_value_encoding_raw_bytes_and_buffer_errors() {
        let png: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
        for (label, src, want) in [
            // ADR-0126 D7 (restact#561): a returned `Uint8Array` or `ArrayBuffer` leaves as the raw bytes,
            // as a Python `bytes` already does, not as `{"0":137,...}`.
            ("uint8array", &b"function invoke(){ return new Uint8Array([137,80,78,71,13,10,26,10,0,255]); }"[..], png),
            ("empty uint8array", &b"function invoke(){ return new Uint8Array(0); }"[..], &b""[..]),
            (
                "arraybuffer",
                &b"function invoke(){ return new Uint8Array([1,2,3,250]).buffer; }"[..],
                &[1u8, 2, 3, 250][..],
            ),
            // A view over part of a larger buffer returns only the view.
            (
                "subarray",
                &b"function invoke(){ return new Uint8Array([1,2,3,4,5]).subarray(1,4); }"[..],
                &[2u8, 3, 4][..],
            ),
            // Everything else is unchanged: a string passes through, a plain array and an object are JSON.
            ("string", &b"function invoke(){ return 'hi'; }"[..], &b"hi"[..]),
            ("array json", &b"function invoke(){ return [1,2]; }"[..], &b"[1,2]"[..]),
            ("object json", &b"function invoke(){ return {a:1}; }"[..], &br#"{"a":1}"#[..]),
        ] {
            assert_eq!(run(src, b"").expect(label), want, "{label}");
        }
        for (label, src) in [
            // A detached buffer has no bytes to read: it is a `script-error`, not an empty or `{}` body.
            ("detached arraybuffer", &b"function invoke(){ var b = new ArrayBuffer(8); b.transfer(); return b; }"[..]),
            ("detached uint8array", &b"function invoke(){ var b = new ArrayBuffer(8); var v = new Uint8Array(b); b.transfer(); return v; }"[..]),
            // A length-tracking view over a resizable buffer shrunk below the view's offset is out of
            // bounds: the same `script-error`.
            ("out-of-bounds resized view", &b"function invoke(){ var b = new ArrayBuffer(8, {maxByteLength: 16}); var v = new Uint8Array(b, 6); b.resize(2); return v; }"[..]),
        ] {
            let e = run(src, b"").expect_err(label);
            assert_eq!(e.code, "script-error", "{label}");
            assert!(e.message.contains("detached or out-of-bounds"), "{label}: {}", e.message);
        }
    }

    /// NOTE: this runs the native QuickJS build; the authoritative pin runs through the real runner
    /// in `host/src/tests/http_tests.rs` (`js_runner_verb_globals_are_exactly_the_pinned_allowlist`).
    /// restact#198: pin EXACTLY which globals an untrusted JS verb can see. The runner uses
    /// `Context::full` plus `install_globals`; an rquickjs bump (or a feature change) that adds
    /// a global would silently widen what a verb can reach, and nothing else would notice. This
    /// fails on any addition OR removal: review the new global, then update the list.
    #[test]
    fn verb_visible_globals_are_exactly_the_pinned_allowlist() {
        let out =
            run(b"function invoke(){ return JSON.stringify(Object.getOwnPropertyNames(globalThis).sort()); }", b"")
                .expect("the probe script runs");
        let got: Vec<String> = serde_json_lite(&String::from_utf8(out).unwrap());
        // The test absorbers and the stop probe are the globals a test build adds; the shipped runner's list is PINNED_GLOBALS alone.
        for name in ["__absorb", "__AbsorbCtor", "__stopped"] {
            assert!(
                !PINNED_GLOBALS.contains(&name),
                "the pinned list is the shipped runner's: the test global {name} does not belong in it"
            );
        }
        let mut want: Vec<&str> = PINNED_GLOBALS.to_vec();
        want.extend(["__absorb", "__AbsorbCtor", "__stopped"]);
        let extra: Vec<&String> = got.iter().filter(|g| !want.contains(&g.as_str())).collect();
        let missing: Vec<&&str> = want.iter().filter(|w| !got.iter().any(|g| g == **w)).collect();
        assert!(
            extra.is_empty() && missing.is_empty(),
            "verb-visible globals drifted. unexpected: {extra:?}; missing: {missing:?}; full: {got:?}"
        );
    }

    /// The limited compose, the two updates and the selecting query are functions of a script.
    #[test]
    fn limited_compose_update_and_select_are_script_functions() {
        let out = run(
            b"function invoke(){ return [typeof globalThis.composeLimited, typeof obj.updateAt, typeof obj.updateAtIf, typeof obj.querySelect, typeof obj.removeAtIf].join(); }",
            b"",
        )
        .expect("the probe script runs");
        assert_eq!(String::from_utf8(out).unwrap(), "function,function,function,function,function");
    }

    /// Each row is refused `invalid-input` before any host call: the imports are wasm-only, so a row
    /// that reached one would abort this test binary.
    #[test]
    fn limited_compose_update_and_select_refuse_bad_arguments() {
        let cases: &[&str] = &[
            "composeLimited('v', 'i', {fuel: -1})",
            "composeLimited('v', 'i', {fuel: 1.5})",
            "composeLimited('v', 'i', {fuel: NaN})",
            "composeLimited('v', 'i', {fuel: Infinity})",
            "composeLimited('v', 'i', {fuel: '5'})",
            "composeLimited('v', 'i', {fuel: {}})",
            "composeLimited('v', 'i', {fuel: Number.MAX_SAFE_INTEGER + 1})",
            "composeLimited('v', undefined, {wallMs: -1})",
            "composeLimited('v', undefined, {wallMs: 1.5})",
            "composeLimited('v', undefined, {wallMs: NaN})",
            "composeLimited('v', undefined, {wallMs: '5'})",
            "composeLimited('v', undefined, {wallMs: 4294967296})",
            "composeLimited('v', 'i', {fuel: 5, wallMs: -1})",
            "obj.updateAt('p', 'n', null)",
            "obj.updateAt('p', 'n', undefined)",
            "obj.updateAtIf('p', 'n', null, 'e')",
            "obj.updateAtIf('p', 'n', undefined)",
            "obj.removeAtIf('p', 'n', 'e', 1)",
            "obj.querySelect()",
            "obj.querySelect({})",
            "obj.querySelect({prefix: 'a/'})",
            "obj.querySelect({properties: null})",
            "obj.querySelect({properties: 'x'})",
            "obj.querySelect({properties: {0: 'x', length: 1}})",
            "obj.querySelect({properties: ['x', 1]})",
            "obj.querySelect({properties: [null]})",
            "obj.querySelect({properties: ['x', , 'y']})",
            "composeLimited('v', 'i')",
            "composeLimited('v', 'i', null)",
            "composeLimited('v', 'i', 5)",
            "composeLimited('v', null, {fuel: 5})",
            "composeLimited('v', 1, {fuel: 5})",
            "composeLimited('v', 'i', {fuel: true})",
            "composeLimited('v', 'i', {fuel: 5n})",
            "composeLimited('v', 'i', {wallMs: Infinity})",
            "obj.updateAtIf('p', 'n', 'v', 'e', 1)",
        ];
        for src in cases {
            let script = format!("function invoke(){{ {src}; return 'no-error'; }}");
            let e = run(script.as_bytes(), b"").expect_err(src);
            assert_eq!(e.code, "invalid-input", "{src}: {}", e.message);
            let script = format!(
                "function invoke(){{ try {{ {src}; return 'no-error'; }} catch (e) {{ return 'caught:' + e.message; }} }}"
            );
            let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{src}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{src}: {out}");
        }
    }

    /// Each row is refused `invalid-input` before any host call (the imports are wasm-only, so a row that reached one
    /// would abort this test binary). The 2049th name is read: one past the host's limit.
    #[test]
    fn get_many_at_refuses_names_that_are_not_an_array_of_strings() {
        let cases: &[&str] = &[
            "obj.getManyAt('p')",
            "obj.getManyAt('p', undefined)",
            "obj.getManyAt('p', null)",
            "obj.getManyAt('p', 'x')",
            "obj.getManyAt('p', 5)",
            "obj.getManyAt('p', {0: 'x', length: 1})",
            "obj.getManyAt('p', ['x', 1])",
            "obj.getManyAt('p', [null])",
            "obj.getManyAt('p', [undefined])",
            "obj.getManyAt('p', [{}])",
            "obj.getManyAt('p', [new String('x')])",
            "obj.getManyAt('p', ['x', , 'y'])",
            "obj.getManyAt('p', Array(2048).fill('x').concat([1]))",
            "obj.getManyAt('p', new Proxy(['x', 1], {}))",
            "obj.getManyAt('p', Object.defineProperty([], 0, {get: function () { return 1; }}))",
            // The names are read from the array itself, whatever a script did to the prototype's methods.
            "Array.prototype[Symbol.iterator] = function () { return {next: function () { return {done: true}; }}; }; obj.getManyAt('p', ['x', 1])",
            "Array.prototype.every = Array.prototype.map = Array.prototype.filter = function () { return []; }; obj.getManyAt('p', ['x', 1])",
        ];
        for src in cases {
            let script = format!("function invoke(){{ {src}; return 'no-error'; }}");
            let e = run(script.as_bytes(), b"").expect_err(src);
            assert_eq!(e.code, "invalid-input", "{src}: {}", e.message);
            let script = format!(
                "function invoke(){{ try {{ {src}; return 'no-error'; }} catch (e) {{ return 'caught:' + e.message; }} }}"
            );
            let out = run(script.as_bytes(), b"").unwrap_or_else(|e| panic!("{src}: {e:?}"));
            let out = String::from_utf8(out).unwrap();
            assert!(out.starts_with("caught:") && out.contains("invalid-input"), "{src}: {out}");
        }
    }

    /// What a getter of `names` throws is the script's own error, and no host call follows it.
    #[test]
    fn get_many_at_hands_a_throwing_name_getter_back_to_the_script() {
        let out = run(
            b"function invoke(){ var names = Object.defineProperty([], 0, {get: function () { throw new Error('mine'); }}); try { obj.getManyAt('p', names); return 'no-error'; } catch (e) { return e.message; } }",
            b"",
        )
        .expect("the probe script runs");
        assert_eq!(String::from_utf8(out).unwrap(), "mine");
    }

    /// One name past the host's limit reaches it, so it refuses a longer list; every name read must be a string.
    #[test]
    fn query_select_reads_at_most_one_name_past_the_host_limit() {
        let (rt, _, _) = crate::new_runtime(1_000, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            let names = |script: &str| {
                let opts: rquickjs::Object = c.eval(script).unwrap();
                crate::js_property_names(&c, &opts)
            };
            for (n, want) in [(1024, 1024), (1025, 1025), (5000, 1025)] {
                let got = names(&format!("({{properties: Array.from({{length: {n}}}, (_, i) => 'p' + i)}})")).unwrap();
                assert_eq!(got.len(), want, "{n} names");
                assert_eq!(got.last(), Some(&format!("p{}", want - 1)), "{n} names");
            }
            assert!(names("({properties: Array(1024).fill('x').concat([1])})").is_err());
            c.catch();
            assert_eq!(names("({properties: Array(1025).fill('x').concat([1])})").unwrap().len(), 1025);
        });
    }

    /// A row of `query` or `querySelect` holds each property the host sent, whatever its name.
    #[test]
    fn a_query_row_holds_every_property_as_its_own() {
        use crate::object::{PropertyValue, QueryObject, QueryPage};
        let (rt, _, _) = crate::new_runtime(1_000, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            let mut got = Vec::new();
            for value in [PropertyValue::Text("text".into()), PropertyValue::Json(r#"{"extra":true}"#.into())] {
                let properties = ["__proto__", "constructor", "title", "toString"];
                let row = QueryObject {
                    path: "t/1".into(),
                    properties: properties.iter().map(|n| ((*n).to_string(), value.clone())).collect(),
                    order_value: PropertyValue::Text("t/1".into()),
                };
                let page = crate::JsQueryPage(QueryPage { objects: vec![row], cursor: None });
                c.globals().set("page", page).unwrap();
                got.push(c.eval::<String, _>("Object.keys(page.objects[0].properties).sort().join()").unwrap());
            }
            let want = "__proto__,constructor,title,toString";
            assert_eq!(got, [want, want]);
        });
    }

    /// The answer of `getManyAt` holds each pair as its own property and has no prototype.
    #[test]
    fn get_many_at_answers_an_object_without_a_prototype() {
        use crate::object::PropertyValue;
        let (rt, _, _) = crate::new_runtime(1_000, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            // Setters of the script's own under every key, which the conversion must not run.
            let setters = "var hits = 0, define = Object.defineProperty;
                [Object.prototype, Array.prototype].forEach(function (p) {
                    ['__proto__', 'constructor', 'toString', 'title', '0'].forEach(function (k) {
                        define(p, k, {configurable: true, get: function () { hits++; }, set: function () { hits++; }});
                    });
                });";
            c.eval::<(), _>(setters).unwrap();
            let read = "var own = Object.getOwnPropertyNames(many);
                var flags = own.every(function (k) {
                    var d = Object.getOwnPropertyDescriptor(many, k);
                    return d.writable && d.enumerable && d.configurable;
                });
                var values = own.every(function (k) { return many[k] === 'text' || many[k].extra === true; });
                [Object.getPrototypeOf(many) === null, Object.keys(many).join(), own.length, flags, values, hits].join(' ')";
            let order = ["title", "__proto__", "constructor", "toString"];
            let mut got = Vec::new();
            for value in [PropertyValue::Text("text".into()), PropertyValue::Json(r#"{"extra":true}"#.into())] {
                let pairs = order.iter().map(|n| ((*n).to_string(), value.clone())).collect();
                c.globals().set("many", crate::pairs_to_js(&c, pairs).unwrap()).unwrap();
                got.push(c.eval::<String, _>(read).unwrap());
            }
            c.globals().set("many", crate::pairs_to_js(&c, Vec::new()).unwrap()).unwrap();
            got.push(c.eval::<String, _>(read).unwrap());
            let full = "true title,__proto__,constructor,toString 4 true true 0";
            assert_eq!(got, [full, full, "true  0 true true 0"], "text values, object values, no pairs");
        });
    }

    /// One name past the host's limit is read, so that the host refuses a longer list, and none after it.
    #[test]
    fn get_many_at_reads_at_most_one_name_past_the_host_limit() {
        let (rt, _, _) = crate::new_runtime(1_000, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            let read = |script: &str| {
                let v: rquickjs::Value = c.eval(script).unwrap();
                crate::js_strings(&c, Some(&v), crate::GET_MANY_NAMES_READ_MAX, "names").unwrap().len()
            };
            for (n, want) in [(2048, 2048), (2049, 2049), (5000, 2049)] {
                assert_eq!(read(&format!("Array.from({{length: {n}}}, (_, i) => 'p' + i)")), want, "{n} names");
            }
            assert_eq!(read("Array(2049).fill('x').concat([1])"), 2049, "a member past the bound is not looked at");
        });
    }

    /// A stop that a name getter absorbed ends the call before the import, which would abort this test binary.
    #[test]
    fn get_many_at_after_an_absorbed_stop_reaches_no_import() {
        let script = b"function invoke(){ obj.getManyAt('p', Object.defineProperty([], 0, {get: function () { __absorb(function () { while (true) {} }); return 'k'; }})); return 'ok'; }";
        let e = crate::run_with_tick_cap(script, b"", 20).expect_err("stopped");
        assert_eq!(e.code, "cpu-budget");
    }

    /// The answer is every pair or an error: for a value that does not convert, and for pairs past the heap limit.
    #[test]
    fn get_many_at_never_answers_with_part_of_the_pairs() {
        use crate::object::PropertyValue::{Json, Text};
        let (rt, tripped, refused) = crate::new_runtime(crate::MAX_INTERRUPT_TICKS, 8 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        let _engine = crate::EngineGuard::new(&ctx);
        ctx.with(|c| {
            let bad = vec![("a".to_string(), Text("1".into())), ("b".to_string(), Json("not json".into()))];
            assert!(crate::pairs_to_js(&c, bad).is_err(), "the second value is not JSON");
            c.catch();
            let big = (0..64).map(|i| (format!("p{i}"), Text("x".repeat(1 << 20)))).collect();
            assert!(crate::pairs_to_js(&c, big).is_err(), "over the heap limit");
            let cause = refused.get().or(crate::heap_refused(&c).then_some(crate::heap::Cause::Cap));
            let stop = crate::stop_answer(tripped.get(), crate::stack_overflowed(&c), cause);
            assert_eq!(stop.map(|e| e.code), Some("memory-limit".to_string()));
        });
    }

    /// Parse a JSON array of plain strings (no escapes in global names) without a dependency.
    fn serde_json_lite(s: &str) -> Vec<String> {
        s.trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',')
            .filter(|p| !p.is_empty())
            .map(|p| p.trim_matches('"').to_string())
            .collect()
    }

    /// The ECMAScript built-ins `Context::full` installs plus the runner's own `install_globals`
    /// (`log`, `apiRoot`, `compose`, `obj`, `caller`, `publish`, `publishEphemeral`, `llm`, `request`, `response`) and the script's own
    /// `invoke`.
    const PINNED_GLOBALS: &[&str] = &[
        "AggregateError",
        "Array",
        "ArrayBuffer",
        "AsyncDisposableStack",
        "Atomics",
        "BigInt",
        "BigInt64Array",
        "BigUint64Array",
        "Boolean",
        "DOMException",
        "DataView",
        "Date",
        "DisposableStack",
        "Error",
        "EvalError",
        "FinalizationRegistry",
        "Float16Array",
        "Float32Array",
        "Float64Array",
        "Function",
        "Infinity",
        "Int16Array",
        "Int32Array",
        "Int8Array",
        "InternalError",
        "Iterator",
        "JSON",
        "Map",
        "Math",
        "NaN",
        "Number",
        "Object",
        "Promise",
        "Proxy",
        "RangeError",
        "ReferenceError",
        "Reflect",
        "RegExp",
        "Set",
        "SharedArrayBuffer",
        "String",
        "SuppressedError",
        "Symbol",
        "SyntaxError",
        "TextDecoder",
        "TextEncoder",
        "TypeError",
        "URIError",
        "URL",
        "URLSearchParams",
        "Uint16Array",
        "Uint32Array",
        "Uint8Array",
        "Uint8ClampedArray",
        "WeakMap",
        "WeakRef",
        "WeakSet",
        "apiRoot",
        "atob",
        "btoa",
        "caller",
        "compose",
        "composeLimited",
        "console",
        "crypto",
        "decodeURI",
        "decodeURIComponent",
        "encodeURI",
        "encodeURIComponent",
        "escape",
        "eval",
        "globalThis",
        "invoke",
        "isFinite",
        "isNaN",
        "llm",
        "log",
        "navigator",
        "obj",
        "parseFloat",
        "parseInt",
        "performance",
        "publish",
        "publishEphemeral",
        "queueMicrotask",
        "reportError",
        "request",
        "response",
        "self",
        "structuredClone",
        "undefined",
        "unescape",
    ];
}

/// Frame mode 0x03 (ADR-0161 D16) and the `request`/`response` globals. Every cell here is one the
/// runner alone decides, before any host import is called (the imports are wasm-only, so a cell
/// that reached a setter would not run natively); the setter-bound cells are in
/// `host/src/tests/http_verb_js_tests.rs`.
#[cfg(test)]
mod http_mode_tests {
    use super::{Component, Guest};

    const HTTP: u8 = 0x03;

    fn frame(mode: u8, script: &str, input: &str) -> Vec<u8> {
        let mut f = vec![0x52, 0x41, mode];
        f.extend_from_slice(&(script.len() as u32).to_le_bytes());
        f.extend_from_slice(script.as_bytes());
        f.extend_from_slice(input.as_bytes());
        f
    }

    fn call(mode: u8, script: &str) -> Result<Vec<u8>, super::InvocationError> {
        // One runner instance serves one call, so each call gets a thread of its own.
        let payload = frame(mode, script, "in");
        std::thread::spawn(move || <Component as Guest>::invoke(payload)).join().expect("the call does not panic")
    }

    fn refusal(script: &str) -> String {
        let e = call(HTTP, script).expect_err("a bad return is refused");
        assert_eq!(e.code, "invalid-verb-response", "{}", e.message);
        e.message
    }

    #[test]
    fn handle_own_symbol_keys_are_unknown_keys() {
        const WANT: &str = "handle returned a symbol key; its keys are status, headers, body";
        for script in [
            "function handle(i){ return { [Symbol('s')]: 1 }; }",
            "function handle(i){ return { [Symbol()]: 1 }; }",
            "function handle(i){ return { [Symbol.for('s')]: 1 }; }",
            "function handle(i){ return { body: 'x', [Symbol.toStringTag]: 'y' }; }",
            "function handle(i){ return { status: 201, headers: {}, body: 'x', [Symbol('s')]: undefined }; }",
            "function handle(i){ const o = { body: 'x' }; Object.defineProperty(o, Symbol('s'), { value: 1, enumerable: false }); return o; }",
        ] {
            let m = refusal(script);
            assert!(m.contains(WANT), "{script}: {m}");
        }
        // The description is the script's own text, and none of it rides into the attested detail.
        let m = refusal("function handle(i){ return { [Symbol('hunter2')]: 1 }; }");
        assert!(m.contains(WANT) && !m.contains("hunter2"), "{m}");
    }

    #[test]
    fn handle_inherited_symbol_keys_are_ignored() {
        for script in [
            "function handle(i){ const o = Object.create({ [Symbol('p')]: 1 }); o.body = 'x'; return o; }",
            "class R { get [Symbol.toStringTag]() { return 'R'; } } function handle(i){ const o = new R(); o.body = 'x'; return o; }",
        ] {
            assert_eq!(call(HTTP, script).unwrap_or_else(|e| panic!("{script}: {e:?}")), b"x", "{script}");
        }
    }

    #[test]
    fn handle_own_keys_are_listed_once() {
        // A second listing throws, which would answer `script-error` instead.
        const TRAP: &str = "var n = 0; const once = { ownKeys(t) { if (++n > 1) throw new Error('listed twice'); return Reflect.ownKeys(t); } };";
        let ok = format!("{TRAP} function handle(i){{ return new Proxy({{ body: 'x' }}, once); }}");
        assert_eq!(call(HTTP, &ok).unwrap_or_else(|e| panic!("{e:?}")), b"x");
        let symbol =
            format!("{TRAP} function handle(i){{ return new Proxy({{ body: 'x', [Symbol('s')]: 1 }}, once); }}");
        let m = refusal(&symbol);
        assert!(m.contains("handle returned a symbol key"), "{m}");
    }

    #[test]
    fn handle_invalid_return_shapes_keys_and_types_refused() {
        for (script, want) in [
            (
                "function handle(i){ return { statusCode: 201 }; }",
                "handle returned 'statusCode'; its keys are status, headers, body",
            ),
            // One stray key spoils an otherwise valid object, and the stray one is named.
            (
                "function handle(i){ return { body: 'x', bodyy: 'y' }; }",
                "handle returned 'bodyy'; its keys are status, headers, body",
            ),
            ("function handle(i){ return 'ok'; }", "handle returned a string; return {status, headers, body}"),
            ("function handle(i){ return 7; }", "handle returned a number; return {status, headers, body}"),
            ("function handle(i){ return true; }", "handle returned a boolean; return {status, headers, body}"),
            ("function handle(i){ return null; }", "handle returned null; return {status, headers, body}"),
            ("function handle(i){ return [1]; }", "handle returned an array; return {status, headers, body}"),
            (
                "function handle(i){ return function(){}; }",
                "handle returned a function; return {status, headers, body}",
            ),
            ("function handle(i){ return Symbol(); }", "handle returned a symbol; return {status, headers, body}"),
            ("function handle(i){ return 10n; }", "handle returned a bigint; return {status, headers, body}"),
        ] {
            let m = refusal(script);
            assert!(m.contains(want), "{script}: {m}");
        }

        // Token-echo sanitization for huge or control-laden keys/header names.
        // A key or header name the script chose is echoed only when it is a short token, so a huge or
        // control-laden name cannot ride into the detail the host attests.
        let m = refusal("function handle(i){ return { ['k'.repeat(1000000)]: 1 }; }");
        assert!(m.len() < 200, "{} bytes", m.len());
        assert!(m.contains("handle returned '(unprintable key)'; its keys are status, headers, body"), "{m}");
        for key in ["a".repeat(65), "a b".to_string(), "a\\nb".to_string(), "\\u202Ex".to_string(), String::new()] {
            let m = refusal(&format!("function handle(i){{ return {{ '{key}': 1 }}; }}"));
            assert!(m.contains("(unprintable key)"), "{key:?}: {m}");
        }
        let m = refusal("function handle(i){ return { headers: { ['h'.repeat(1000000)]: 5 } }; }");
        assert!(m.len() < 200 && m.contains("(unprintable field name)"), "{} bytes: {m}", m.len());
        let m = refusal("function handle(i){ return { headers: { 'X-A\\r\\nB': 5 } }; }");
        assert!(m.contains("(unprintable field name)") && !m.contains('\r') && !m.contains('\n'), "{m:?}");
        // A plain name stays verbatim.
        let m = refusal("function handle(i){ return { statusCode: 1 }; }");
        assert!(m.contains("handle returned 'statusCode'; its keys are status, headers, body"), "{m}");
        let m = refusal("function handle(i){ return { headers: { 'Content-Language': 5 } }; }");
        assert!(m.contains("header 'Content-Language' with a value that is not a string"), "{m}");

        // Only own properties count; inherited ones are ignored, own non-enumerable stray keys are refused.
        // An inherited member is not applied, and an own non-enumerable stray key is still refused.
        assert_eq!(call(HTTP, "class R { get status() { return 201; } get body() { return 'inh'; } } function handle(i){ return new R(); }").unwrap(), b"");
        assert_eq!(call(HTTP, "function handle(i){ return Object.create({ body: 'inh' }); }").unwrap(), b"");
        let m = refusal("function handle(i){ const o = { body: 'x' }; Object.defineProperty(o, 'statusCode', { value: 1, enumerable: false }); return o; }");
        assert!(m.contains("handle returned 'statusCode'"), "{m}");
    }

    #[test]
    fn handle_status_headers_and_set_status_validation() {
        for ret in [
            "{ status: null }",
            "{ status: '201' }",
            "{ status: 201.5 }",
            "{ status: NaN }",
            "{ status: 70000 }",
            "{ status: -1 }",
        ] {
            let m = refusal(&format!("function handle(i){{ return {ret}; }}"));
            assert!(m.contains("handle returned a status that is not an HTTP status code"), "{ret}: {m}");
        }
        for ret in ["{ headers: null }", "{ headers: [] }", "{ headers: 5 }", "{ headers: 'a: b' }"] {
            let m = refusal(&format!("function handle(i){{ return {ret}; }}"));
            assert!(m.contains("handle returned headers that are not an object of names to strings"), "{ret}: {m}");
        }
        let m = refusal("function handle(i){ return { headers: { 'Content-Language': 5 } }; }");
        assert!(m.contains("a value that is not a string"), "{m}");
        assert_eq!(
            call(HTTP, "function handle(i){ return { status: undefined, headers: undefined, body: 'x' }; }").unwrap(),
            b"x"
        );

        for arg in ["201.5", "70000", "-1", "NaN", "'201'"] {
            let src = format!("function invoke(i){{ try {{ response.setStatus({arg}); return 'applied'; }} catch (e) {{ return 'threw'; }} }}");
            assert_eq!(call(super::FRAME_RUN, &src).unwrap_or_else(|e| panic!("{arg}: {e:?}")), b"threw", "{arg}");
        }
    }

    #[test]
    fn handle_entry_resolution_and_missing_entry_errors() {
        // Only a function counts as a defined `handle`.
        for value in ["{ status: 201 }", "5", "null", "undefined", "'handle'", "[]", "Symbol('handle')"] {
            let src = format!("var handle = {value}; function invoke(i){{ return 'invoke'; }}");
            assert_eq!(call(HTTP, &src).unwrap_or_else(|e| panic!("{value}: {e:?}")), b"invoke", "{value}");
        }
        for value in ["(i) => ({ body: 'handle' })", "(function (i) { return { body: 'handle' }; }).bind(null)"] {
            let src = format!("var handle = {value}; function invoke(i){{ return 'invoke'; }}");
            assert_eq!(call(HTTP, &src).unwrap_or_else(|e| panic!("{value}: {e:?}")), b"handle", "{value}");
        }
        let e = call(HTTP, "var handle = 5;").expect_err("nothing to call");
        assert_eq!(e.code, "invalid-input", "{}", e.message);
        assert!(e.message.contains("`handle(input)` or `invoke(input)`"), "{}", e.message);
        assert_eq!(
            call(super::FRAME_RUN, "var handle = { status: 201 }; function invoke(i){ return 'invoke'; }").unwrap(),
            b"invoke"
        );

        let e = call(HTTP, "var x = 1;").expect_err("nothing to call");
        assert_eq!(e.code, "invalid-input", "{}", e.message);
        assert!(
            e.message.contains("script must define a function `handle(input)` or `invoke(input)`"),
            "{}",
            e.message
        );
        let e = call(super::FRAME_RUN, "var x = 1;").expect_err("nothing to call");
        assert!(
            e.message.contains("script must define a function `invoke(input)`") && !e.message.contains("handle"),
            "{}",
            e.message
        );

        // Mode 0x01 never falls back to handle.
        // Only `handle`: mode 0x01 asks for `invoke` and does not fall back.
        let e = call(super::FRAME_RUN, "function handle(i){ return { body: 'x' }; }").expect_err("no invoke");
        assert_eq!(e.code, "invalid-input", "{}", e.message);
        // Both: `invoke` runs, and a `handle` that would be refused in mode 0x03 is never called.
        assert_eq!(
            call(
                super::FRAME_RUN,
                "function handle(i){ return { statusCode: 1 }; } function invoke(i){ return 'invoke-ran'; }"
            )
            .unwrap(),
            b"invoke-ran"
        );
    }

    #[test]
    fn handle_bodies_inputs_fallback_and_globals() {
        for script in
            ["function handle(i){ }", "function handle(i){ return undefined; }", "function handle(i){ return {}; }"]
        {
            assert_eq!(call(HTTP, script).unwrap_or_else(|e| panic!("{script}: {e:?}")), b"", "{script}");
        }
        for (expr, want) in [
            ("'plain'", &b"plain"[..]),
            ("{a:1}", &br#"{"a":1}"#[..]),
            ("new Uint8Array([104, 105])", &b"hi"[..]),
            ("undefined", &b""[..]),
            ("null", &b""[..]),
        ] {
            assert_eq!(
                call(HTTP, &format!("function handle(i){{ return {{ body: {expr} }}; }}")).unwrap(),
                want,
                "{expr}"
            );
        }
        assert_eq!(call(HTTP, "function handle(i){ return { body: 'got:' + i }; }").unwrap(), b"got:in");
        // An object with a `status` key is a body here, not a response.
        assert_eq!(call(HTTP, "function invoke(i){ return { status: 201 }; }").unwrap(), br#"{"status":201}"#);
        assert_eq!(call(HTTP, "function invoke(i){ return 'text'; }").unwrap(), b"text");
        // `handle` wins when both exist.
        assert_eq!(
            call(HTTP, "function invoke(i){ return 'invoke'; } function handle(i){ return { body: 'handle' }; }")
                .unwrap(),
            b"handle"
        );

        let probe =
            "function invoke(i){ return [typeof request.method, typeof request.header, typeof response.setStatus, \
                     typeof response.setHeader, typeof response.setContentType].join(','); }";
        let want = b"function,function,function,function,function";
        assert_eq!(call(super::FRAME_RUN, probe).unwrap(), want);
        assert_eq!(call(HTTP, probe).unwrap(), want);

        // `apiRoot` is a bare function in both modes, not a member of `request`.
        let root = "function invoke(i){ return [typeof apiRoot, typeof request.apiRoot].join(','); }";
        assert_eq!(call(super::FRAME_RUN, root).unwrap(), b"function,undefined");
        assert_eq!(call(HTTP, root).unwrap(), b"function,undefined");
        let link = "function invoke(i){ return apiRoot() + '/orders/17'; }";
        assert_eq!(
            call(super::FRAME_RUN, link).unwrap(),
            b"/restact/act/orders/17",
            "the host's value, not a constant"
        );
        assert_eq!(call(HTTP, link).unwrap(), b"/restact/act/orders/17");
        let own = "function apiRoot(){ return 'mine'; } function invoke(i){ return apiRoot(); } \
                   function handle(i){ return { body: apiRoot() }; }";
        assert_eq!(call(super::FRAME_RUN, own).unwrap(), b"mine");
        assert_eq!(call(HTTP, own).unwrap(), b"mine");

        let shadow = "const response = { setStatus: 'mine' }; let request = 5; \
                      function invoke(i){ return typeof response.setStatus + ':' + request; } \
                      function handle(i){ return { body: typeof response.setStatus + ':' + request }; }";
        assert_eq!(call(super::FRAME_RUN, shadow).unwrap(), b"string:5");
        assert_eq!(call(HTTP, shadow).unwrap(), b"string:5");
    }
}

/// The interrupt handler's tick cap. The production cap is far too large to hit in a unit
/// test, so these drive the crate-private seam `run_with_tick_cap(script, input, max_ticks)`, which
/// `run` and `new_runtime` share (one source for the cap). A tick is one handler call, about
/// every 10,000 QuickJS poll points.
#[cfg(test)]
mod interrupt_tests {
    use super::{run, run_with_tick_cap, validate, BACKSTOP_EXIT};
    use std::sync::mpsc;
    use std::time::Duration;

    const CAP: u32 = 20;

    /// Run on a thread with a watchdog, so a broken handler fails fast instead of hanging CI.
    fn run_capped(script: &str) -> Result<Vec<u8>, super::InvocationError> {
        let (tx, rx) = mpsc::channel();
        let script = script.to_string();
        std::thread::spawn(move || {
            let _ = tx.send(run_with_tick_cap(script.as_bytes(), b"", CAP));
        });
        rx.recv_timeout(Duration::from_secs(30)).expect("the script must be cut off, not run forever")
    }

    fn code(script: &str) -> String {
        match run_capped(script) {
            Ok(out) => panic!("expected cpu-budget, script returned {:?}", String::from_utf8_lossy(&out)),
            Err(e) => e.code,
        }
    }
    #[test]
    fn interrupt_trip_semantics_and_precedence() {
        for (label, script) in [
            ("infinite loop", "function invoke(i){ while(true){} }"),
            ("uncatchable trip", "function invoke(i){ try { while(true){} } catch(e) { return 'swallowed'; } }"),
            ("loop in finally", "function invoke(i){ try { while(true){} } finally { while(true){} } }"),
            // The handler stays tripped, so a finally block cannot keep computing and return a value.
            ("work in finally", "function invoke(i){ try { while(true){} } finally { var n = 0; for (var k = 0; k < 5000000; k++) n += k; return 'ran'; } }"),
            ("loop after caught exception", "function invoke(i){ try { throw new Error('x'); } catch(e) {} while(true){} }"),
            // The uncatchable abort replaces a host-error-tagged exception that was in flight when the
            // finally started looping, so the result is `cpu-budget`, not the original `forbidden`.
            ("trip beats host-error tag in flight", "function invoke(i){ try { throw new Error('\\u0001restact-host-error\\u0001forbidden\\u0001no'); } finally { while(true){} } }"),
            // The test absorber swallows the abort (one trip, a short unwind), then the script
            // throws a host-error-tagged error. Without the final check this surfaces as `forbidden`.
            ("trip beats host-error tag after swallowed trip", "function invoke(i){ __absorb(()=>{ while(true){} }); throw new Error('\\u0001restact-host-error\\u0001forbidden\\u0001no'); }"),
            ("spinning ArrayBuffer getter", "function invoke(i){ Object.defineProperty(globalThis,'ArrayBuffer',{get(){ while(true){} }, configurable:true}); return {a:1}; }"),
            ("spinning invoke getter", "Object.defineProperty(globalThis,'invoke',{get(){ while(true){} }});"),
            ("spinning top-level Promise", "new Promise(()=>{ while(true){} });"),
            // The script's top level runs at load, before `invoke` is looked up.
            ("top-level loop", "while(true){} function invoke(i){ return 'x'; }"),
        ] {
            assert_eq!(code(script), "cpu-budget", "{label}");
        }
        // An HTTP verb's `handle` runs under the same cap as `invoke` (ADR-0161 D16).
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // An HTTP verb's `handle` runs under the embedder's cap too (ADR-0161 D16).
            let _ = tx.send(super::run_mode(
                b"function handle(i){ while(true){} }",
                b"",
                CAP,
                super::SCRIPT_HEAP_BYTES,
                true,
            ));
        });
        let r = rx.recv_timeout(Duration::from_secs(30)).expect("the handle loop must be cut off, not run forever");
        assert_eq!(r.expect_err("a capped handle loop").code, "cpu-budget");
    }

    /// Child half of the backstop tests: runs the script in `BACKSTOP_SCRIPT` and, if it ever
    /// returns, exits 0 (the parent expects `BACKSTOP_EXIT`).
    #[test]
    #[ignore]
    fn backstop_child() {
        if let Ok(script) = std::env::var("BACKSTOP_SCRIPT") {
            let _ = run_with_tick_cap(script.as_bytes(), b"", CAP);
            std::process::exit(0);
        }
    }

    /// Run `script` in a child process and return its exit code, killing it after 30 s. A filter that
    /// matches no test exits 0, so the child's libtest output must show its one test ran.
    fn child_exit(script: &str) -> Option<i32> {
        use std::io::Read;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "interrupt_tests::backstop_child", "--ignored", "--nocapture"])
            .env("BACKSTOP_SCRIPT", script)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        let code = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status.code();
            }
            if start.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut stdout = String::new();
        child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();
        assert!(
            stdout.lines().any(|l| l.trim() == "running 1 test"),
            "the child ran no test (a wrong path passes vacuously):\n{stdout}"
        );
        code
    }

    /// Swallowing builtins and async functions honour the uncatchable flag (exit 0); only the test absorber hits the backstop.
    #[test]
    fn swallowing_builtins_and_async_functions_backstop() {
        // A builtin that catches the abort must hand an uncatchable one on: the call then ends as `cpu-budget` and the child exits 0.
        // A site that still swallowed it would let the script resume, and the handler's backstop must stop the instance: the test-only
        // absorber stands in for such a site, since the shipped engine has none.
        for (name, script, exit) in [
            ("Promise constructor", "function invoke(i){ while(true){ new Promise(()=>{ while(true){} }); } }", 0),
            ("Promise.try", "function invoke(i){ while(true){ Promise.try(()=>{ while(true){} }); } }", 0),
            ("thenable getter", "function invoke(i){ while(true){ Promise.resolve({ get then(){ while(true){} } }); } }", 0),
            ("Promise.all iterator", "function invoke(i){ while(true){ Promise.all({ [Symbol.iterator](){ while(true){} } }); } }", 0),
            ("Promise.race iterator", "function invoke(i){ while(true){ Promise.race({ [Symbol.iterator](){ while(true){} } }); } }", 0),
            ("using", "function invoke(i){ while(true){ try { using x = { [Symbol.dispose](){ while(true){} } }; throw 1; } catch(e){} } }", 0),
            ("DisposableStack", "function invoke(i){ while(true){ try { const s = new DisposableStack(); s.defer(()=>{ while(true){} }); s.defer(()=>{ throw 1; }); s.dispose(); } catch(e){} } }", 0),
            ("for await over a sync iterator", "function invoke(i){ while(true){ (async function(){ for await (var x of { [Symbol.iterator](){ return { next(){ while(true){} } }; } }) {} })(); } }", 0),
            ("Reflect.defineProperty", "function invoke(i){ while(true){ Reflect.defineProperty(new Float64Array(1), 0, { value: { valueOf(){ while(true){} } } }); } }", 0),
            ("iterator close on a throw", "function invoke(i){ while(true){ try { for (var x of { [Symbol.iterator](){ return { next(){ return { done: false }; }, return(){ while(true){} } }; } }) { throw 1; } } catch(e){} } }", 0),
            // The async generator's resolution path hands an uncatchable error on too.
            (
                "async generator resolution",
                "function invoke(i){ Object.defineProperty(Object.prototype, 'then', { get(){ while(true){} }, configurable: true }); while(true){ (async function*(){})().next(); } }",
                0,
            ),
            // Async functions honour the uncatchable flag, so the run ends with `cpu-budget` and the child
            // exits 0. Run in a child so that a regression shows as this test failing, not as the whole
            // test binary exiting.
            ("async function", "function invoke(i){ while(true){ (async () => { while(true){} })(); } }", 0),
            ("test absorber", "function invoke(i){ while(true){ __absorb(()=>{ while(true){} }); } }", BACKSTOP_EXIT),
        ] {
            assert_eq!(child_exit(script), Some(exit), "{name}");
        }
    }

    #[test]
    fn finite_work_production_run_and_validate_controls() {
        let out = run_capped("function invoke(i){ var s = 0; for (var k = 0; k < 1000; k++) s += k; return s; }")
            .expect("a short loop finishes under the cap");
        assert_eq!(out, b"499500");
        assert_eq!(run(b"function invoke(){ return 'hi'; }", b"").unwrap(), b"hi");
        assert_eq!(validate(b"function invoke(i){ return 1; }").unwrap(), b"");
        assert_eq!(validate(b"while(true){}").unwrap(), b"", "validate compiles, never runs");
    }
}

/// The embedder-set interrupt cap: `RESTACT_JS_MAX_TICKS` can only lower the built-in cap, and a
/// value that is not a plain positive integer fails the frame instead of being ignored.
#[cfg(test)]
mod tick_cap_tests {
    use super::{tick_cap, MAX_INTERRUPT_TICKS};
    use std::ffi::OsStr;

    const VAR: &str = "RESTACT_JS_MAX_TICKS";

    fn cap(raw: &str) -> Result<u32, super::InvocationError> {
        tick_cap(Some(OsStr::new(raw)))
    }

    #[test]
    fn tick_cap_valid_clamping_and_blank_values() {
        assert_eq!(tick_cap(None).unwrap(), MAX_INTERRUPT_TICKS);
        for (raw, want) in [
            ("", MAX_INTERRUPT_TICKS),
            ("  ", MAX_INTERRUPT_TICKS),
            ("1", 1),
            ("20", 20),
            (" 20 ", 20),
            ("007", 7),
            ("4000000", MAX_INTERRUPT_TICKS),
            ("4000001", MAX_INTERRUPT_TICKS),
            ("18446744073709551616", MAX_INTERRUPT_TICKS),
            ("123456789012345678901234567890", MAX_INTERRUPT_TICKS),
        ] {
            assert_eq!(cap(raw).unwrap(), want, "{raw:?}");
        }
    }

    #[test]
    fn tick_cap_invalid_and_non_utf8_values_refused_internal() {
        let bad = ["0", "-5", "+5", "1e3", "0x10", "1_000", "12abc", "abc", "1.5", "\u{0663}\u{0662}", "9x9secret"];
        for raw in bad {
            let e = cap(raw).expect_err(raw);
            assert_eq!(e.code, "internal", "{raw:?}");
            assert!(e.message.contains(VAR), "{raw:?}: the message must name the variable: {}", e.message);
            if raw.len() >= 2 {
                assert!(!e.message.contains(raw), "{raw:?}: the message must not echo the value: {}", e.message);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let e = tick_cap(Some(OsStr::from_bytes(&[0xff, 0xfe, b'1']))).expect_err("non-UTF-8");
            assert_eq!(e.code, "internal");
            assert!(e.message.contains(VAR), "{}", e.message);
        }
    }
}

/// The cap through the real `Guest::invoke` entry, with the environment the way an embedder sets
/// it. Each case runs in a child process with an explicit environment, so no test touches this
/// process's own.
#[cfg(test)]
mod tick_env_tests {
    use super::{Component, Guest, FRAME_HTTP, FRAME_RUN, FRAME_VALIDATE};
    use std::io::Read;
    use std::time::{Duration, Instant};

    const VAR: &str = "RESTACT_JS_MAX_TICKS";
    /// About 200 ticks (measured), ten times the 20-tick cap used below.
    const BUSY: &str = "function invoke(i){ var s = 0; for (var k = 0; k < 1000000; k++) s += k; return s; }";
    const BUSY_OUT: &str = "499999500000";
    const SPIN: &str = "function invoke(i){ while(true){} }";

    fn frame(mode: u8, script: &[u8]) -> Vec<u8> {
        let mut f = vec![0x52, 0x41, mode];
        f.extend_from_slice(&(script.len() as u32).to_le_bytes());
        f.extend_from_slice(script);
        f
    }

    /// Child half: one frame through `Guest::invoke`, the outcome on a marked stdout line.
    #[test]
    #[ignore]
    fn env_child() {
        let Ok(script) = std::env::var("TICK_SCRIPT") else { return };
        let mode = match std::env::var("TICK_MODE").as_deref() {
            Ok("validate") => FRAME_VALIDATE,
            Ok("http") => FRAME_HTTP,
            _ => FRAME_RUN,
        };
        let line = match Component::invoke(frame(mode, script.as_bytes())) {
            Ok(b) => format!("ok\t{}", String::from_utf8_lossy(&b)),
            Err(e) => format!("err\t{}\t{}", e.code, e.message),
        };
        println!("RESULT\t{line}");
        std::process::exit(0);
    }

    /// Run one frame in a child whose only `RESTACT_JS_MAX_TICKS` is `ticks` (None removes it).
    /// Returns the child's `ok\t<out>` or `err\t<code>\t<message>` line.
    fn frame_in_child(ticks: Option<&str>, mode: &str, script: &str) -> String {
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "tick_env_tests::env_child", "--ignored", "--nocapture"])
            .env("TICK_SCRIPT", script)
            .env("TICK_MODE", mode)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        match ticks {
            Some(v) => cmd.env(VAR, v),
            None => cmd.env_remove(VAR),
        };
        let mut child = cmd.spawn().unwrap();
        let start = Instant::now();
        loop {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            if start.elapsed() > Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{VAR}={ticks:?}: the frame was not cut off or answered within 10 s");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut out = String::new();
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        out.lines()
            .find_map(|l| l.strip_prefix("RESULT\t"))
            .unwrap_or_else(|| panic!("{VAR}={ticks:?}: the child printed no result (it died): {out:?}"))
            .to_string()
    }

    fn run_in_child(ticks: Option<&str>, script: &str) -> String {
        frame_in_child(ticks, "run", script)
    }

    #[test]
    fn tick_env_cap_enforcement_and_validation_matrix() {
        assert_eq!(
            frame_in_child(Some("20"), "http", "function handle(i){ while(true){} }"),
            "err\tcpu-budget\tscript CPU budget exhausted",
            "spinning handle"
        );
        assert_eq!(run_in_child(Some("20"), SPIN), "err\tcpu-budget\tscript CPU budget exhausted", "spinning invoke");
        // The same script, differing only in the variable: it finishes without one and trips under 20.
        assert_eq!(run_in_child(None, BUSY), format!("ok\t{BUSY_OUT}"), "control: no variable");
        assert_eq!(
            run_in_child(Some("20"), BUSY),
            "err\tcpu-budget\tscript CPU budget exhausted",
            "busy under 20 ticks"
        );
        // Pin: a larger or blank value changes nothing (the clamp's number is asserted in the seam table).
        for raw in ["4000001", "123456789012345678901234567890", "", "  "] {
            assert_eq!(run_in_child(Some(raw), BUSY), format!("ok\t{BUSY_OUT}"), "{raw:?}");
        }
        // A bad value fails every frame, run and validate alike, and the script is never evaluated.
        for raw in ["abc", "0", "-1"] {
            for mode in ["run", "validate"] {
                let r = frame_in_child(Some(raw), mode, "function invoke(i){ return 1; }");
                let mut parts = r.splitn(3, '\t');
                assert_eq!(parts.next(), Some("err"), "{raw:?} {mode}: {r}");
                assert_eq!(parts.next(), Some("internal"), "{raw:?} {mode}: {r}");
                let msg = parts.next().unwrap_or_default();
                assert!(msg.contains(VAR), "{raw:?} {mode}: the message must name the variable: {msg}");
            }
            let r = run_in_child(Some(raw), "throw new Error('evaluated'); function invoke(i){}");
            assert!(r.starts_with("err\tinternal\t"), "{raw:?}: the script must never be evaluated: {r}");
        }
    }
}

/// A builtin that works for a long time inside one call must charge the interrupt counter and stop
/// when the handler trips (ADR-0182). Each case runs in a child process with a wall timeout, so a
/// builtin that ignores the interrupt fails by timeout instead of hanging the suite. The scripts do
/// their setup with builtins only (no script loop), so the tick cap is spent inside the builtin
/// under test and never by the interpreter.
#[cfg(test)]
mod builtin_abort_tests {
    use super::run_with_tick_cap;
    use std::io::Read;
    use std::time::{Duration, Instant};

    /// A tick cap this low trips within a few thousand units of builtin work.
    const CAP: u32 = 3;
    /// A dense array of 2**19 elements costs about 6 ticks to build (its list copy is charged), so the cells over one run
    /// under a cap a little above that, and their builtin must take the call past it.
    const DENSE_CAP: u32 = 8;
    /// The cap of the 16-bit key cell: its setup is a join of 2 Mi characters, which a cap of 3 would not let finish.
    const WIDE_KEY_CAP: u32 = 12;
    const WALL: Duration = Duration::from_secs(10);

    /// Child half: runs `ABORT_SCRIPT` and prints the outcome on a marked line. Returning from
    /// `run_with_tick_cap` means the builtin unwound and the runtime was torn down without a crash.
    #[test]
    #[ignore]
    fn abort_child() {
        let Ok(script) = std::env::var("ABORT_SCRIPT") else { return };
        let ticks = std::env::var("ABORT_TICKS").ok().and_then(|t| t.parse().ok()).unwrap_or(CAP);
        let line = match run_with_tick_cap(script.as_bytes(), b"", ticks) {
            Ok(b) => format!("ok\t{}", String::from_utf8_lossy(&b)),
            Err(e) => format!("err\t{}\t{}", e.code, e.message),
        };
        println!("RESULT\t{line}");
        std::process::exit(0);
    }

    /// The child's outcome line, or a failure naming the hang or crash.
    pub(super) fn outcome(name: &str, script: &str, ticks: u32) -> String {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "builtin_abort_tests::abort_child", "--ignored", "--nocapture"])
            .env("ABORT_SCRIPT", script)
            .env("ABORT_TICKS", ticks.to_string())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            if start.elapsed() > WALL {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{name}: the builtin kept running for {WALL:?} under a {ticks}-tick cap: it never polled the interrupt");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut out = String::new();
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        let line = out.lines().find_map(|l| l.strip_prefix("RESULT\t"));
        let Some(line) = line else { panic!("{name}: the child died without an answer ({status}): {out:?}") };
        assert!(status.success(), "{name}: the child answered but exited with {status}");
        line.to_string()
    }

    /// A script that must run to completion under the cap (a control for the victim builders).
    pub(super) fn expect_ok(name: &str, script: &str) {
        expect_ok_at(name, script, CAP);
    }

    pub(super) fn expect_ok_at(name: &str, script: &str, ticks: u32) {
        let got = outcome(name, script, ticks);
        assert!(got.starts_with("ok\t"), "{name}: must finish under the {ticks}-tick cap, got {got:?}");
    }

    pub(super) fn expect_abort(name: &str, script: &str) {
        expect_abort_at(name, script, CAP);
    }

    pub(super) fn expect_abort_at(name: &str, script: &str, ticks: u32) {
        let got = outcome(name, script, ticks);
        // The line is `err<TAB>code<TAB>message`: the code is what must be cpu-budget.
        assert!(
            got.starts_with("err\tcpu-budget\t"),
            "{name}: the builtin must be cut off with cpu-budget, got {got:?}"
        );
    }

    /// A string of 2**bits 'a's built by doubling concatenation, not by `repeat`: once `repeat` polls, a victim built with
    /// it trips in its own setup under the cap and the cell would abort without reaching the builtin it is about.
    macro_rules! big {
        ($bits:literal) => {
            concat!("(function () { var s = 'a'; while (s.length < (1 << ", $bits, ")) s = s + s; return s; })()")
        };
    }

    /// A dense array of 2**bits `undefined`s: 512 of them, built by doubling, pushed again and again through `apply`, whose
    /// argument list is charged at about 3 units for 32 elements. That is 6 ticks for 2**19, over the 3 of `CAP`, so these
    /// victims run under `DENSE_CAP`; `concat`, `fill` and `Array.from` over a long array charge far more.
    macro_rules! dense {
        ($bits:literal) => {
            concat!("(function () { var c = [undefined], a = []; while (c.length < 512) c = c.concat(c); while (a.length < (1 << ", $bits, ")) a.push.apply(a, c); return a; })()")
        };
    }

    /// Both forms: bare, and inside `try/catch`, which an uncatchable abort must skip.
    macro_rules! abort_cases {
        ($($name:ident => $body:expr;)*) => {$(
            mod $name {
                use super::expect_abort;
                #[test]
                fn bare() {
                    expect_abort(concat!(stringify!($name), " bare"), &format!("function invoke(i){{ {}; return 'done'; }}", $body));
                }
                #[test]
                fn caught() {
                    expect_abort(
                        concat!(stringify!($name), " caught"),
                        &format!("function invoke(i){{ try {{ {}; }} catch (e) {{ return 'caught'; }} return 'done'; }}", $body),
                    );
                }
            }
        )*};
    }

    /// A dense list of 65,024 `undefined`s, the most one `apply` takes that is a multiple of 512; one more chunk of the
    /// builder would pass the 65,535 elements a call may carry. It is built under `CAP`: the copy is 6,100 units.
    macro_rules! dense_list {
        () => {
            "(function () { var c = [undefined], a = []; while (c.length < 512) c = c.concat(c); for (var k = 0; k < 127; k++) a.push.apply(a, c); return a; })()"
        };
    }

    /// `abort_cases!` for the victims built by `dense!`, under `DENSE_CAP`.
    macro_rules! dense_abort_cases {
        ($($name:ident => $body:expr;)*) => {$(
            mod $name {
                use super::{expect_abort_at, DENSE_CAP};
                #[test]
                fn bare() {
                    expect_abort_at(concat!(stringify!($name), " bare"), &format!("function invoke(i){{ {}; return 'done'; }}", $body), DENSE_CAP);
                }
                #[test]
                fn caught() {
                    expect_abort_at(
                        concat!(stringify!($name), " caught"),
                        &format!("function invoke(i){{ try {{ {}; }} catch (e) {{ return 'caught'; }} return 'done'; }}", $body),
                        DENSE_CAP,
                    );
                }
            }
        )*};
    }

    // One call each, sized to hang on a builtin that never polls (or to run far past a few ticks), and
    // to fit the 24 MiB heap. A case that unwinds with a buffer, a fresh BigInt or a result array in
    // hand frees it on the way out: a leak or a double free shows as a crash in the teardown.
    abort_cases! {
        string_indexof => concat!(big!(22), ".indexOf(", big!(21), " + 'b')");
        string_lastindexof => concat!(big!(22), ".lastIndexOf(", big!(21), " + 'b')");
        string_split => concat!(big!(22), ".split(", big!(21), " + 'b')");
        string_includes => concat!(big!(22), ".includes(", big!(21), " + 'b')");
        string_replace => concat!(big!(22), ".replace(", big!(21), " + 'b', 'x')");
        // The first character matches at every position, so the search is first-character scan plus compare.
        string_startswith => concat!("(", big!(22), " + 'c').startsWith(", big!(22), " + 'b')");
        string_endswith => concat!("(", big!(22), " + 'b').endsWith(", big!(22), " + 'c')");
        // The pieces: a separator at every position, and one huge scan.
        string_split_many_pieces => "var s = ',,,,,,,,'; while (s.length < (1 << 18)) s = s + s; s.split(',')";
        string_split_scan => concat!(big!(22), ".split('b')");
        string_split_empty => concat!(big!(18), ".split('')");
        string_replaceall_empty => concat!(big!(18), ".replaceAll('', '-')");
        // A needle that matches its first 31 characters everywhere, in each width pairing.
        string_split_dense => concat!(big!(22), ".split('a'.repeat(31) + 'b')");
        string_indexof_dense => concat!(big!(22), ".indexOf('a'.repeat(31) + 'b')");
        string_indexof_dense_wide_in_narrow => concat!(big!(22), ".indexOf('a'.repeat(31) + '\\u0101')");
        string_indexof_dense_narrow_in_wide => concat!("(", big!(22), " + '\\u0100').indexOf('a'.repeat(31) + 'b')");
        string_compare_mixed => "var x = 'a'; while (x.length < (1 << 18)) x = x + x; var a = [x, 'b'].join(''), b = [x, '\\u0100'].join(''); for (var i = 0; i < 100; i++) { a < b; }";
        string_padstart_wide => "'\\u0100'.padStart(1 << 23)";
        string_replaceall_many => "var s = ',,,,,,,,'; while (s.length < (1 << 18)) s = s + s; s.replaceAll(',', ';')";
        // A needle of two characters, matching at the first character everywhere: every position is compared.
        string_indexof_short_needle => concat!(big!(22), ".indexOf('ab')");
        string_lastindexof_short_needle => concat!(big!(22), ".lastIndexOf('ab')");
        // One long string in every element, searched for another that differs at the end.
        array_includes_long_strings => "var s = 'a'.repeat(4096), a = Array(4096).fill(s); a.includes('a'.repeat(4095) + 'b')";
        array_indexof_long_strings => "var s = 'a'.repeat(4096), a = Array(4096).fill(s); a.indexOf('a'.repeat(4095) + 'b')";
        array_lastindexof_long_strings => "var s = 'a'.repeat(4096), a = Array(4096).fill(s); a.lastIndexOf('a'.repeat(4095) + 'b')";
        // A single comparison cannot be cut short, so the loop around it takes the poll.
        string_compare_in_a_loop => "var a = 'a'; while (a.length < (1 << 20)) a = a + a; var b = a + 'b'; a = a + 'c'; for (var i = 0; i < 100; i++) { a < b; }";
        string_repeat => "'x'.repeat(1 << 23)";
        string_repeat_long => "'xy'.repeat(1 << 22)";
        string_padstart => "'x'.padStart(1 << 23, 'ab')";
        string_padend_one_char => "'x'.padEnd(1 << 23)";
        // The replacer list is deduplicated by includes, which compares equal-length keys to the end.
        json_stringify_long_similar_keys => "var p = 'p'.repeat(1000), k = []; for (var i = 0; i < 300; i++) { k.push(p + i); } JSON.stringify({}, k)";
        array_join => "Array(1 << 13).fill(1).join(',')";
        // The text is built by doubling: `repeat` polls, and a cell that trips in its own setup proves nothing about the parse.
        json_parse => "var t = '{\"a\":[1,2]},'; while (t.length < (1 << 18)) t = t + t; JSON.parse('[' + t + '1]')";
        bigint_multiply => "var a = (1n << 480000n) - 1n; a * a";
        bigint_divide => "var a = (1n << 1000000n) - 1n, b = (1n << 500000n) + 1n; a / b";
        bigint_to_string => "((1n << 1000000n) - 1n).toString()";
        bigint_parse => "var t = '9'; while (t.length < 300000) t = t + t; BigInt(t.slice(0, 300000))";
        bigint_pow => "((1n << 300000n) - 1n) ** 3n";
        bigint_to_string_binary => "((1n << 1000000n) - 1n).toString(2)";
        bigint_parse_hex => "var t = 'f'; while (t.length < 262144) t = t + t; BigInt('0x' + t.slice(0, 250000))";
        // A string that fails to convert is an exception, never "not equal": the abort must reach the caller.
        bigint_equals_string => "var t = '9'; while (t.length < 300000) t = t + t; 1n == t.slice(0, 300000)";
        bigint_less_than_string => "var t = '9'; while (t.length < 300000) t = t + t; 1n < t.slice(0, 300000)";
        bigint_remainder => "var a = (1n << 1000000n) - 1n, b = (1n << 500000n) + 1n; a % b";
        arraylike_copywithin => "Array.prototype.copyWithin.call({ length: 2 ** 53 - 1 }, 0, 1)";
        arraylike_reverse => "Array.prototype.reverse.call({ length: 2 ** 53 - 1 })";
        arraylike_splice => "Array.prototype.splice.call({ length: 2 ** 53 - 1 }, 0, 1)";
        arraylike_sort => "Array.prototype.sort.call({ length: 1 << 18 })";
        // The comparison's own bound: 6000 elements gather and write back in 12k units, under the 30k a 3-tick cap
        // allows, and their ~75k comparisons trip it. (Removing the comparison poll turns these red.)
        sort_short_strings => "Array(6000).fill('ab').sort()";
        sort_numbers => "Array(6000).fill(7).sort()";
        arraylike_slice => "Array.prototype.slice.call({ length: 2 ** 32 - 1 })";
        arraylike_splice_all => "Array.prototype.splice.call({ length: 2 ** 32 - 1 }, 0)";
        // About 160 KiB of text: its conversion is charged 20k units, so only the values and bytes consumed by the
        // parse take it past the 30k a 3-tick cap allows (removing the byte charge turns this red).
        json_parse_long_strings => "var x = 'x'.repeat(16384), p = []; for (var i = 0; i < 10; i++) p.push('\"' + x + '\"'); JSON.parse('[' + p.join(',') + ']')";
        // 7250 absent elements: their copy-out is charged 29000 units, under the 30k a 3-tick cap allows, so only the
        // delete loop after it takes the call past the cap (removing its poll turns this red).
        arraylike_splice_delete => "Array.prototype.splice.call({ length: 7250 }, 0)";
        // The replacer list is deduplicated through includes, called from C: nothing else in the call polls.
        json_stringify_replacer_keys => "var k = Array(2000).fill(0).map((v, i) => 'k' + i), o = Object.fromEntries(k.map(n => [n, 1])); JSON.stringify(o, k)";
        join_long_strings => "(function () { var s = 'x'.repeat(65536), a = [s]; while (a.length < 32) a = a.concat(a); return a; })().join('')";
        typedarray_set_from_arraylike => "new Uint8Array(1 << 22).set({ length: 1 << 22 })";
        string_normalize => "var t = '\\u0301\\u0323'; while (t.length < (1 << 17)) t = t + t; ('a' + t).normalize('NFD')";
        string_normalize_nfc_high => "var t = '\\u0100'; while (t.length < (1 << 14)) t = t + t; t.normalize('NFC')";
        string_normalize_nfd_ascii => "var t = 'a'; while (t.length < (1 << 17)) t = t + t; t.normalize('NFD')";
        string_normalize_nfc_latin1 => "var t = 'a'; while (t.length < (1 << 18)) t = t + t; t.normalize()";
        string_normalize_compose_scan => "var t = '\\u0323'; while (t.length < (1 << 16)) t = t + t; ('a' + t + '\\u0301').normalize('NFC')";
        string_locale_compare_marks => "var t = '\\u0323\\u0301'; while (t.length < (1 << 15)) t = t + t; var a = 'a' + t; a.localeCompare(a + 'b')";
        string_locale_compare_long_latin1 => "var t = 'a'; while (t.length < (1 << 18)) t = t + t; t.localeCompare(t + 'b')";
        // A flat 1 MiB string: join builds one, and charges its characters under the cap.
        sort_of_aliased_long_strings => "var x = 'a'; while (x.length < (1 << 19)) x = x + x; var s = [x, x].join(''); Array(4096).fill(s).sort()";
    }

    // The TypedArray constructors from an array-like and from another element type, and TypedArray.from, each element read
    // and converted in one native loop. The sources are as large as the 24 MiB heap allows.
    abort_cases! {
        typedarray_new_from_arraylike_holes => "new Uint8Array({ length: 1 << 22 })";
        typedarray_new_from_arraylike_wide_elements => "new Float64Array({ length: 1 << 20 })";
        typedarray_new_from_typedarray_u8_to_f64 => "var u = new Uint8Array(1 << 20); new Float64Array(u)";
        typedarray_new_from_typedarray_u8_to_u16 => "var u = new Uint8Array(1 << 21); new Uint16Array(u)";
        typedarray_new_from_typedarray_f64_to_i32 => "var f = new Float64Array(1 << 19); new Int32Array(f)";
        typedarray_new_from_typedarray_bigint_to_biguint => "var b = new BigInt64Array(1 << 19); new BigUint64Array(b)";
        typedarray_from_arraylike => "Uint8Array.from({ length: 1 << 21 })";
        typedarray_from_typedarray => "var u = new Uint8Array(1 << 20); Uint8Array.from(u)";
        // The 31 and 33 element cases are the debit of the elements after the last poll, which the loop around them would not
        // otherwise reach.
        typedarray_new_from_31_element_arraylike_in_a_loop => "var o = { length: 31 }; for (var j = 0; j < 3000; j++) { new Uint8Array(o); }";
        typedarray_new_from_33_element_arraylike_in_a_loop => "var o = { length: 33 }; for (var j = 0; j < 3000; j++) { new Uint8Array(o); }";
        typedarray_new_from_31_element_typedarray_in_a_loop => "var u = new Uint8Array(31); for (var j = 0; j < 3000; j++) { new Float64Array(u); }";
        typedarray_from_31_element_arraylike_in_a_loop => "var o = { length: 31 }; for (var j = 0; j < 3000; j++) { Uint8Array.from(o); }";
    }

    // An Array with its iterator removed is read as an array-like; the dense one is built by `dense!`, under `DENSE_CAP`.
    dense_abort_cases! {
        typedarray_new_from_dense_array_without_iterator => concat!("var a = ", dense!("19"), "; a[Symbol.iterator] = undefined; new Uint8Array(a)");
        typedarray_from_dense_array => concat!("var a = ", dense!("19"), "; Uint8Array.from(a)");
    }

    // Array with, toSpliced and toSorted copy their source an index at a time, String.raw appends a template string per index,
    // TypedArray join reads and converts each element: one native loop each, over a source as large as the heap allows.
    abort_cases! {
        array_with_arraylike => "Array.prototype.with.call({ length: 1 << 20 }, 0, 1)";
        array_to_spliced_arraylike => "Array.prototype.toSpliced.call({ length: 1 << 20 }, 0, 0, 1)";
        array_to_sorted_arraylike => "Array.prototype.toSorted.call({ length: 1 << 20 })";
        array_with_holey_array => "new Array(1 << 20).with(0, 1)";
        array_to_spliced_holey_array => "new Array(1 << 20).toSpliced(0, 0, 1)";
        array_to_sorted_holey_array => "new Array(1 << 20).toSorted()";
        string_raw_arraylike => "String.raw({ raw: { length: 1 << 20 } })";
        string_raw_with_substitutions => "String.raw.apply(null, [{ raw: { length: 60000 } }].concat(new Array(59999).fill('s')))";
        typedarray_join => "new Uint8Array(1 << 21).join()";
        typedarray_join_with_separator => "new Uint8Array(1 << 20).join(', ')";
        typedarray_join_wide_elements => "new Float64Array(1 << 19).join()";
        typedarray_to_locale_string => "new Uint8Array(1 << 18).toLocaleString()";
        typedarray_slice_species_of_another_type => "var u = new Uint8Array(1 << 20); u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; u.slice()";
        // The 31 and 33 element cases are the debit of the indices after the last poll, which the loop around them would not
        // otherwise reach.
        array_with_31_element_arraylike_in_a_loop => "var o = { length: 31 }; for (var j = 0; j < 3000; j++) { Array.prototype.with.call(o, 0, 1); }";
        array_with_33_element_arraylike_in_a_loop => "var o = { length: 33 }; for (var j = 0; j < 3000; j++) { Array.prototype.with.call(o, 0, 1); }";
        array_to_spliced_31_element_arraylike_in_a_loop => "var o = { length: 31 }; for (var j = 0; j < 3000; j++) { Array.prototype.toSpliced.call(o, 0, 0, 1); }";
        array_to_sorted_31_element_arraylike_in_a_loop => "var o = { length: 31 }; for (var j = 0; j < 3000; j++) { Array.prototype.toSorted.call(o); }";
        string_raw_31_element_arraylike_in_a_loop => "var t = { raw: { length: 31 } }; for (var j = 0; j < 3000; j++) { String.raw(t); }";
        typedarray_join_31_elements_in_a_loop => "var u = new Uint8Array(31); for (var j = 0; j < 3000; j++) { u.join(); }";
    }

    // A dense array, built by dense! under DENSE_CAP: the copy of 2**19 elements.
    dense_abort_cases! {
        array_with_dense_array => concat!("var a = ", dense!("19"), "; a.with(0, 1)");
        array_to_spliced_dense_array => concat!("var a = ", dense!("19"), "; a.toSpliced(0, 0, 1)");
        array_to_sorted_dense_array => concat!("var a = ", dense!("19"), "; a.toSorted()");
        string_raw_dense_array => concat!("var a = ", dense!("19"), "; String.raw({ raw: a })");
    }

    // The sweep's sites. Setup is by doubling and by builtins that a 3-tick cap does not trip in (see
    // `the_sweep_victims_finish_under_the_cap`): a cell that ended in its own setup would pass without reaching its builtin.
    abort_cases! {
        // A virtual iterator over an array-like of 2**53-1 items, walked by a native consumer.
        iterator_includes => "Array.prototype.keys.call({ length: 2 ** 53 - 1 }).includes(-1)";
        iterator_drop => "Array.prototype.keys.call({ length: 2 ** 53 - 1 }).drop(2 ** 53 - 2).next()";
        iterator_join => "Array.prototype.values.call({ length: 2 ** 53 - 1 }).join('')";
        iterator_sum_precise => "Math.sumPrecise(Array.prototype.keys.call({ length: 2 ** 53 - 1 }))";
        // A fast array's length can exceed what it holds, and a typed array is bounded only by the heap.
        iterator_holey_fast_array => "var a = []; a.length = 2 ** 32 - 1; a.keys().includes(-1)";
        iterator_typed_array => "new Uint8Array(1 << 22).values().includes(1)";
        set_is_disjoint_from => "new Set([1]).isDisjointFrom({ size: 0, has() {}, keys: () => Array.prototype.values.call({ length: 2 ** 53 - 1 }) })";
        set_union => "new Set([1]).union({ size: 0, has() {}, keys: () => Array.prototype.values.call({ length: 2 ** 53 - 1 }) })";
        // Each match runs under a private 10,000-step budget that starts over, so no match polls and the sum is unbounded.
        regexp_replace_delete => "var s = 'a'; while (s.length < (1 << 15)) s = s + s; s.replace(/a(?:a{0,4000}b)?/g, '')";
        regexp_replace_collect => "var s = 'a'; while (s.length < (1 << 14)) s = s + s; s.replace(/a(?:a{0,4000}b)?/g, 'x')";
        regexp_split_collect => "var s = 'a'; while (s.length < (1 << 14)) s = s + s; s.split(/a{0,4000}b/)";
        regexp_match_collect => "var s = 'a'; while (s.length < (1 << 14)) s = s + s; s.match(/a(?:a{0,4000}b)?/g)";
        // One opcode compares a capture that long, and steps are all the regexp counted.
        regexp_back_reference => concat!("/^(a*)\\1b/.test(", big!(12), ")");
        regexp_named_back_reference => concat!("/^(?<x>a*)\\k<x>b/.test(", big!(12), ")");
        // A pattern of thousands of back-references to a capture of 33 to 64 bytes, one opcode after another.
        regexp_short_back_references => concat!("new RegExp('(a{64})' + '\\\\1'.repeat(12000), 'i').test(", big!(20), ")");
        // Each unterminated `$<` is searched for to the end of the replacement, and each match expands the replacement.
        substitution_unterminated_named_group => "var r = '$<'; while (r.length < (1 << 18)) r = r + r; 'x'.replace(/(?<a>x)/, r)";
        substitution_per_match_output => "var s = 'a'; while (s.length < (1 << 12)) s = s + s; var r = '$1'; while (r.length < (1 << 17)) r = r + r; s.replace(/a(b)?/g, r)";
        json_stringify_sparse_replacer_array => "JSON.stringify({}, new Array(300000000))";
        // 300 distinct keys (their deduplication stays under the cap) walked for each of 1,500 objects.
        json_stringify_property_list_walk => "var k = Object.keys(Array(300).fill(0)); JSON.stringify(Array(1500).fill({}), k)";
        proxy_own_keys_duplicate_check => "var k = []; for (var i = 0; i < 4000; i++) k.push('' + i); Reflect.ownKeys(new Proxy({}, { ownKeys: () => k }))";
        proxy_own_keys_invariant_check => "var k = []; for (var i = 0; i < 5000; i++) k.push('' + i); var t = Object.preventExtensions(Array(5000).fill(0)); Reflect.ownKeys(new Proxy(t, { ownKeys: () => k.concat('length') }))";
        // Element loops over a few million elements.
        typedarray_indexof => "new Uint8Array(1 << 23).indexOf(1)";
        typedarray_lastindexof => "new Uint8Array(1 << 23).lastIndexOf(1)";
        typedarray_includes => "new Uint8Array(1 << 23).includes(1)";
        typedarray_reverse => "new Uint8Array(1 << 23).reverse()";
        typedarray_fill_wide_elements => "var f = new Float64Array(1 << 20); for (var j = 0; j < 10; j++) f.fill(1.5)";
        // One 4 MiB call can stay under the cap at a coarse calibration; a loop of them trips it anywhere in D3's window.
        typedarray_fill_bulk => "var u = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) u.fill(7)";
        typedarray_copywithin_bulk => "var u = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) u.copyWithin(0, 1)";
        typedarray_slice_bulk => "var u = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) u.slice()";
        typedarray_set_typedarray_bulk => "var u = new Uint8Array(1 << 22), v = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) u.set(v)";
        arraybuffer_slice_bulk => "var b = new ArrayBuffer(1 << 22); for (var j = 0; j < 200; j++) b.slice(1)";
        arraybuffer_transfer_bulk => "var b = new ArrayBuffer(1 << 22); for (var j = 0; j < 100; j++) { b = b.transfer(1); b = b.transfer(1 << 22); }";
        arraybuffer_resize_bulk => "var b = new ArrayBuffer(1, { maxByteLength: 1 << 22 }); for (var j = 0; j < 200; j++) { b.resize(1 << 22); b.resize(1); }";
        // Linear passes over a few million characters (the text is built by doubling).
        string_trim_start => "var s = ' '; while (s.length < (1 << 22)) s = s + s; (s + 'a').trimStart()";
        string_trim_end => "var s = ' '; while (s.length < (1 << 22)) s = s + s; ('a' + s).trimEnd()";
        string_to_upper_case => concat!(big!(22), ".toUpperCase()");
        string_to_lower_case_wide => "var s = '\\u0100'; while (s.length < (1 << 21)) s = s + s; s.toLowerCase()";
        string_is_well_formed_wide => "var s = '\\u0100'; while (s.length < (1 << 21)) s = s + s; s.isWellFormed()";
        string_to_well_formed_wide => "var s = '\\u0100'; while (s.length < (1 << 21)) s = s + s; s.toWellFormed()";
        global_escape => concat!("escape(", big!(21), ")");
        global_unescape => "var s = '%41'; while (s.length < 700000) s = s + s; unescape(s)";
        encode_uri_component => concat!("encodeURIComponent(", big!(21), ")");
        encode_uri => concat!("encodeURI(", big!(21), ")");
        decode_uri_component => "var s = '%41'; while (s.length < 700000) s = s + s; decodeURIComponent(s)";
        decode_uri => "var s = '%41'; while (s.length < 700000) s = s + s; decodeURI(s)";
        regexp_escape => concat!("RegExp.escape(", big!(21), ")");
        // The pattern is compiled once; `source` walks it on every read.
        regexp_source_in_a_loop => "var s = 'a/'; while (s.length < (1 << 15)) s = s + s; var re = new RegExp(s); for (var j = 0; j < 100; j++) re.source";
        // Characters that cost several times an ASCII one, and the final-sigma scans over case-ignorable characters.
        string_to_upper_case_latin1 => "var s = '\\u00e9'; while (s.length < (1 << 21)) s = s + s; s.toUpperCase()";
        string_trim_end_wide_space => "var s = '\\u3000'; while (s.length < (1 << 21)) s = s + s; ('a' + s).trimEnd()";
        regexp_escape_wide_mid => "var s = '\\u2125'; while (s.length < (1 << 19)) s = s + s; RegExp.escape(s)";
        string_to_lower_case_sigma_after_apostrophes => "var t = \"'\"; while (t.length < (1 << 21)) t = t + t; ('a' + t + '\\u03a3').toLowerCase()";
        string_to_lower_case_sigma_after_marks => "var t = '\\u0301'; while (t.length < (1 << 20)) t = t + t; ('a' + t + '\\u03a3').toLowerCase()";
        string_to_lower_case_sigma_before_marks => "var t = '\\u0301'; while (t.length < (1 << 20)) t = t + t; ('a\\u03a3' + t).toLowerCase()";
        // Copies that were one memcpy.
        typedarray_with_bulk => "var u = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) u.with(0, 1)";
        typedarray_new_from_typedarray_bulk => "var u = new Uint8Array(1 << 22); for (var j = 0; j < 200; j++) new Uint8Array(u)";
        // Visited one index at a time with no allocation, so nothing but a poll ends them.
        arraylike_concat => "[].concat({ length: 2 ** 53 - 1, [Symbol.isConcatSpreadable]: true })";
        arraylike_flat => "Array.prototype.flat.call({ length: 2 ** 53 - 1 })";
        // A rope hashed leaf by leaf, unflattened: 2**29 characters from 28 nodes.
        map_has_rope_key => "var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r; new Map().has(r)";
        set_add_rope_key => "var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r; new Set().add(r)";
        // Flat 8-bit keys of 4 Mi characters, and a BigInt key of 15,625 limbs (the size limit) hashed 400 times.
        map_has_flat_key => concat!("new Map().has([", big!(22), "].join(''))");
        property_name_long_flat => concat!("var o = {}; o[[", big!(22), "].join('')] = 1");
        symbol_for_long_flat => concat!("Symbol.for([", big!(22), "].join(''))");
        map_has_bigint_key => "var m = new Map(), b = (1n << 1000000n) - 1n; for (var j = 0; j < 400; j++) m.has(b)";
    }

    // A 16-bit key of 2 Mi characters with its one wide character last: the pass that looks for it and the hash after it run
    // in the loops of hash_string_poll that the 8-bit cells above do not reach. About 12 ticks, so the setup has its own cap.
    #[test]
    fn a_wide_key_is_cut_off_while_it_is_hashed() {
        let build = concat!("var k = [", big!(21), ", '\\u0100'].join('');");
        expect_ok_at("wide key setup", &format!("function invoke(i){{ {build} return 'done'; }}"), WIDE_KEY_CAP);
        for (name, hash) in
            [("map", "new Map().has(k)"), ("property name", "var o = {}; o[k] = 1"), ("Symbol.for", "Symbol.for(k)")]
        {
            let bare = format!("function invoke(i){{ {build} {hash}; return 'done'; }}");
            expect_abort_at(&format!("wide key as {name} bare"), &bare, WIDE_KEY_CAP);
            let caught = format!(
                "function invoke(i){{ {build} try {{ {hash}; }} catch (e) {{ return 'caught'; }} return 'done'; }}"
            );
            expect_abort_at(&format!("wide key as {name} caught"), &caught, WIDE_KEY_CAP);
        }
    }

    // The long fast arrays: the builder is charged, so these run under `DENSE_CAP` and their builtin takes the call past it.
    dense_abort_cases! {
        fast_copywithin => concat!(dense!("19"), ".copyWithin(0, 1)");
        fast_reverse => concat!(dense!("19"), ".reverse()");
        fast_splice => concat!(dense!("18"), ".splice(0, 1)");
        fast_indexof => concat!(dense!("19"), ".indexOf(2)");
        fast_lastindexof => concat!(dense!("19"), ".lastIndexOf(2)");
        fast_includes => concat!(dense!("19"), ".includes(2)");
        fast_slice => concat!(dense!("19"), ".slice()");
    }

    // A replace's results are released, its replacements are copied into the output, and the stretches after a loop's last
    // poll are debited. The cap of 3 ticks is 30k units, so a victim sized to finish its own setup and the earlier loops
    // under it is cut off only by the charge that case is about.
    abort_cases! {
        // 19 matches of 254 captures: the collection and the output are charged 1,524 units a match, under the cap, and the
        // release (257 units a match) takes the call over it.
        regexp_replace_release_many_captures => "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 19); s.replace(re, 'x')";
        regexp_replace_release_many_captures_function => "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 19); s.replace(re, function () { return 'x'; })";
        // The replacement is as long as the heap allows: narrow, wide, wide into a narrow output, and a rope result, which the
        // conversion to a string linearizes before the copy that is charged.
        regexp_replace_function_result_narrow => concat!("var big = ", big!(22), "; 'a'.replace(/a/, function () { return big; })");
        regexp_replace_function_result_wide => "var big = '\\u0100'; while (big.length < (1 << 21)) big = big + big; 'a'.replace(/a/, function () { return big; })";
        regexp_replace_function_result_into_wide => "var big = 'a'; while (big.length < (1 << 21)) big = big + big; '\\u0100a'.replace(/a/, function () { return big + '\\u0100'; })";
        regexp_replace_function_result_linearized_rope => "var r = 'ab'; for (var i = 0; i < 21; i++) r = r + r; 'a'.replace(/a/g, function () { return r; })";
        regexp_replace_function_result_many => "var r = 'a'; while (r.length < (1 << 16)) r = r + r; var s = 'a'.repeat(200); s.replace(/a/g, function () { return r; })";
        regexp_replace_string_replacement => concat!("var big = ", big!(22), "; 'a'.replace(/a/, big)");
        string_replace_function_result_narrow => concat!("var big = ", big!(22), "; 'a'.replace('a', function () { return big; })");
        string_replace_function_result_wide => "var big = '\\u0100'; while (big.length < (1 << 21)) big = big + big; 'a'.replace('a', function () { return big; })";
        string_replace_function_result_linearized_rope => "var r = 'ab'; for (var i = 0; i < 21; i++) r = r + r; 'a'.replace('a', function () { return r; })";
        string_replaceall_function_result_many => "var r = 'a'; while (r.length < (1 << 16)) r = r + r; 'a'.repeat(200).replaceAll('a', function () { return r; })";
        // 31 and 32 elements: one short of a chunk and a whole chunk, so the debit is the whole of the loop's charge or none of it.
        spread_of_a_31_element_array => "var a = Array(31).fill(0); for (var j = 0; j < 1500; j++) { [...a]; }";
        spread_of_a_32_element_array => "var a = Array(32).fill(0); for (var j = 0; j < 1500; j++) { [...a]; }";
        array_from_31_element_arraylike => "var o = { length: 31 }; for (var j = 0; j < 1500; j++) { Array.from(o); }";
        array_from_33_element_arraylike => "var o = { length: 33 }; for (var j = 0; j < 1500; j++) { Array.from(o); }";
        // 56 calls are about 36,500 units (652 a call) with the output loop's debit and about 22,600 (404 a call) without it, against
        // the cap of 30,000.
        regexp_replace_global_31_results => "var re = /a/g, s = 'a'.repeat(31); for (var j = 0; j < 56; j++) { s.replace(re, 'x'); }";
        // A regexp of 254 named groups: each exec is about 12,100 units (4,100 at the flat 16 units a group, without the weight), so the third of them is past the cap, in or after its poll.
        regexp_exec_indices_254_named_groups => "var re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'd'), s = 'a'.repeat(254); for (var j = 0; j < 5; j++) { re.exec(s); }";
        regexp_exec_254_named_groups => "var re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join('')), s = 'a'.repeat(254); for (var j = 0; j < 12; j++) { re.exec(s); }";
        regexp_replace_global_named_groups => "var re = new RegExp(Array.from({ length: 128 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'dg'), s = 'a'.repeat(128 * 8); s.replace(re, 'x')";
    }

    // The argument list of apply, Reflect.apply and Reflect.construct. A list of 65,535 holes or array-like indices is read
    // one at a time, 41,000 units (65,535 * 20 / 32) in one call, over the cap of 30,000; without the weight the call is
    // charged only what the interpreter debits for it, nowhere near the cap. A fast list of 65,024 is copied at 6,100
    // units, so eight calls take it over. The 31 and 33 element cases are the debit of the elements after the last poll,
    // which the loops around them would not otherwise reach.
    abort_cases! {
        function_apply_holey_list => "function f() {} f.apply(null, new Array(65535))";
        reflect_apply_holey_list => "function f() {} Reflect.apply(f, null, new Array(65535))";
        reflect_construct_holey_list => "function f() {} Reflect.construct(f, new Array(65535))";
        function_apply_arraylike_list => "function f() {} f.apply(null, { length: 65535 })";
        function_apply_dense_list_in_a_loop => concat!("function f() {} var d = ", dense_list!(), "; for (var j = 0; j < 8; j++) { f.apply(null, d); }");
        reflect_apply_dense_list_in_a_loop => concat!("function f() {} var d = ", dense_list!(), "; for (var j = 0; j < 8; j++) { Reflect.apply(f, null, d); }");
        function_apply_31_element_array_in_a_loop => "function f() {} var a = Array(31).fill(0); for (var j = 0; j < 5000; j++) { f.apply(null, a); }";
        function_apply_31_holes_in_a_loop => "function f() {} var h = new Array(31); for (var j = 0; j < 3000; j++) { f.apply(null, h); }";
        function_apply_33_element_arraylike_in_a_loop => "function f() {} var o = { length: 33 }; for (var j = 0; j < 3000; j++) { f.apply(null, o); }";
    }

    /// The victims of the sweep's cells finish under the cap on their own: the doubling loops, and the builtins that build
    /// the keys and the typed arrays, trip no cap of 3 ticks.
    #[test]
    fn the_sweep_victims_finish_under_the_cap() {
        for (name, setup) in [
            ("distinct keys", "var k = []; for (var i = 0; i < 4000; i++) k.push('' + i);"),
            ("keys and a non-extensible target", "var k = []; for (var i = 0; i < 5000; i++) k.push('' + i); var t = Object.preventExtensions(Array(5000).fill(0));"),
            ("property list", "var k = Object.keys(Array(300).fill(0)), a = Array(1500).fill({});"),
            ("sparse array", "var a = new Array(300000000);"),
            ("two typed arrays", "var u = new Uint8Array(1 << 22), v = new Uint8Array(1 << 22);"),
            ("8 MiB typed array", "var w = new Uint8Array(1 << 23);"),
            ("float64 array", "var f = new Float64Array(1 << 20);"),
            ("array buffers", "var b = new ArrayBuffer(1 << 22), c = new ArrayBuffer(1, { maxByteLength: 1 << 22 });"),
            ("a ping-pong that grows in place", "var b = new ArrayBuffer(1 << 22, { maxByteLength: 1 << 22 }); for (var j = 0; j < 400; j++) { b.resize((1 << 22) - 4096); b.resize(1 << 22); }"),
            ("space string", "var s = ' '; while (s.length < (1 << 22)) s = s + s;"),
            ("wide string", "var s = '\\u0100'; while (s.length < (1 << 21)) s = s + s;"),
            ("escape string", "var s = '%41'; while (s.length < 700000) s = s + s;"),
            ("replacement strings", "var r = '$<'; while (r.length < (1 << 18)) r = r + r; var q = '$1'; while (q.length < (1 << 17)) q = q + q;"),
            ("regexp text", "var s = 'a'; while (s.length < (1 << 15)) s = s + s; var m = 'a'; while (m.length < (1 << 12)) m = m + m;"),
            ("regexp pattern", "var s = 'a/'; while (s.length < (1 << 15)) s = s + s; var re = new RegExp(s);"),
            ("holey fast array iterator", "var a = []; a.length = 2 ** 32 - 1;"),
            ("forward back-reference pattern and rope", "var p = '\\\\k<a>'.repeat(16000) + '(?<a>x)'; var r = 'ab'; for (var i = 0; i < 28; i++) r = r + r;"),
            ("short back-reference pattern", "var re = new RegExp('(a{64})' + '\\\\1'.repeat(12000), 'i'); var s = 'a'; while (s.length < (1 << 20)) s = s + s;"),
            ("array-like iterator", "var it = Array.prototype.keys.call({ length: 2 ** 53 - 1 }), o = { size: 0, has() {}, keys: () => it };"),
            ("case-ignorable strings", "var t = \"'\"; while (t.length < (1 << 21)) t = t + t; var m = '\\u0301'; while (m.length < (1 << 20)) m = m + m;"),
            ("function result strings", "var big = 'a'; while (big.length < (1 << 22)) big = big + big; var w = '\\u0100'; while (w.length < (1 << 21)) w = w + w; var r = 'ab'; for (var i = 0; i < 21; i++) r = r + r;"),
            ("holey and array-like lists", "function f() {} var h = new Array(65535), l = { length: 65535 }, g = new Array(31), o = { length: 33 }, a = Array(31).fill(0);"),
            ("a dense list", concat!("function f() {} var d = ", dense_list!(), ";")),
            ("254-capture subjects", "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 19);"),
            ("254 named groups", "var re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'd'), s = 'a'.repeat(254);"),
            ("flat key", concat!("var k = [", big!(22), "].join('');")),
            ("bigint key", "var m = new Map(), b = (1n << 1000000n) - 1n;"),
            ("latin1 and wide space strings", "var s = '\\u00e9'; while (s.length < (1 << 21)) s = s + s; var w = '\\u3000'; while (w.length < (1 << 21)) w = w + w; var x = '\\u2125'; while (x.length < (1 << 19)) x = x + x;"),
        ] {
            expect_ok(name, &format!("function invoke(i){{ {setup} return 'done'; }}"));
        }
    }

    /// A repeat that is cut off frees the buffer it was filling: the memory in use after the abort is what it was before.
    #[test]
    fn an_aborted_repeat_frees_its_buffer() {
        let (rt, _, _) = crate::new_runtime(3, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| c.eval::<(), _>("1").unwrap());
        rt.run_gc();
        let before = rt.memory_usage().malloc_size;
        ctx.with(|c| {
            assert!(c.eval::<(), _>("'x'.repeat(1 << 23)").is_err(), "the repeat was not cut off");
            let _ = c.catch();
        });
        rt.run_gc();
        let after = rt.memory_usage().malloc_size;
        assert!(after < before + (1 << 20), "the aborted repeat left {} bytes behind", after - before);
    }

    /// A cut-off operation frees what it was building: the memory in use after the abort is what it was before, the
    /// operands (built by `setup`, which stays) apart. (A BigInt is not a collected object, so only a count of the bytes
    /// in use sees a leak.)
    fn an_aborted_script_leaves_nothing_behind(setup: &str, script: &str, what: &str) {
        let (rt, _, _) = crate::new_runtime(3, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| c.eval::<(), _>(setup).unwrap());
        rt.run_gc();
        let before = rt.memory_usage().malloc_size;
        ctx.with(|c| {
            assert!(c.eval::<(), _>(script).is_err(), "{what} was not cut off");
            let _ = c.catch();
        });
        rt.run_gc();
        let after = rt.memory_usage().malloc_size;
        assert!(after < before + (1 << 14), "the aborted {what} left {} bytes behind", after.saturating_sub(before));
    }

    /// A custom `exec` that returns one array of 200 elements for each of 44 matches: the output holds a reference to it
    /// per result, so the release frees no capture and weighs each result at its 4 units. Charged per capture, the same
    /// run is about 34,700 units, over the cap of 30,000 (the run is about 26,400 with the condition).
    #[test]
    fn a_result_array_the_script_holds_is_not_released_per_capture() {
        expect_ok(
            "held result array",
            "function invoke(i){ var big = new Array(200).fill('a'), n = 0, re = /a/g; re.exec = function () { return n++ < 44 ? big : null; }; 'x'.replace(re, 'y'); return 'done'; }",
        );
    }

    /// A replace cut off in its release loop, its append or its exec frees the results it still holds, the replacement and
    /// the half-built result: the memory in use after the abort is what it was before.
    #[test]
    fn an_aborted_replace_frees_what_it_holds() {
        // The release loop: 3 ticks end it after the results are built, with results still held.
        an_aborted_script_leaves_nothing_behind(
            "var re = new RegExp('(a)'.repeat(254), 'g'), s = 'a'.repeat(254 * 19); s.length;",
            "s.replace(re, 'x')",
            "release",
        );
        // The append of a function's result, regexp and string pattern: the buffer and the result are freed.
        an_aborted_script_leaves_nothing_behind(
            "var big = 'a'; while (big.length < (1 << 22)) big = big + big; var f = function () { return big + 'b'; }; big.length;",
            "'a'.replace(/a/, f)",
            "regexp replacement copy",
        );
        an_aborted_script_leaves_nothing_behind(
            "var big = 'a'; while (big.length < (1 << 22)) big = big + big; var f = function () { return big + 'b'; }; big.length;",
            "'a'.replace('a', f)",
            "string replacement copy",
        );
        an_aborted_script_leaves_nothing_behind(
            "var r = 'ab'; for (var i = 0; i < 21; i++) r = r + r; var f = function () { return r; }; r.charCodeAt(0);",
            "'a'.replace('a', f)",
            "linearized rope replacement copy",
        );
        // exec's result, its groups and its indices.
        an_aborted_script_leaves_nothing_behind(
            "var re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'd'), s = 'a'.repeat(254);",
            "for (var j = 0; j < 8; j++) { re.exec(s); }",
            "named exec",
        );
        // Without the d flag, and inside a global replace, whose results the abort frees with the output.
        an_aborted_script_leaves_nothing_behind(
            "var re = new RegExp(Array.from({ length: 254 }, function (_, i) { return '(?<n' + i + '>a)'; }).join('')), s = 'a'.repeat(254);",
            "for (var j = 0; j < 24; j++) { re.exec(s); }",
            "named exec without indices",
        );
        an_aborted_script_leaves_nothing_behind(
            "var re = new RegExp(Array.from({ length: 128 }, function (_, i) { return '(?<n' + i + '>a)'; }).join(''), 'dg'), s = 'a'.repeat(128 * 8);",
            "s.replace(re, 'x')",
            "named groups in a global replace",
        );
    }

    /// A list cut off while it is built frees the elements it holds and its table. `setup` holds 64 strings of about 500 bytes,
    /// which the list also holds; once the operands are dropped after the abort, what is left in use is a leak. The operands and
    /// the drop run under the same 3 ticks, so they are built cheaply and the drop is a plain assignment.
    fn an_aborted_list_leaves_nothing_behind(setup: &str, script: &str, drop: &str, what: &str) {
        let (rt, _, _) = crate::new_runtime(3, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| c.eval::<(), _>("1").unwrap());
        rt.run_gc();
        let before = rt.memory_usage().malloc_size;
        ctx.with(|c| c.eval::<(), _>(setup).unwrap());
        ctx.with(|c| {
            assert!(c.eval::<(), _>(script).is_err(), "{what} was not cut off");
            let _ = c.catch();
        });
        ctx.with(|c| {
            let _ = c.eval::<(), _>(drop);
            let _ = c.catch();
        });
        rt.run_gc();
        let after = rt.memory_usage().malloc_size;
        assert!(after < before + (1 << 14), "the aborted {what} left {} bytes behind", after.saturating_sub(before));
    }

    /// The fast copy and the generic reads of an argument list, stopped by the cap: the 65,024 element table and the
    /// references it took to the 64 strings are given back (the callee is checked in the host cells).
    #[test]
    fn an_aborted_argument_list_frees_what_it_holds() {
        const STRINGS: &str = "function f() {} var s = []; for (var i = 0; i < 64; i++) s.push((i + 'y').repeat(250));";
        an_aborted_list_leaves_nothing_behind(
            &format!("{STRINGS} var c = []; for (var k = 0; k < 8; k++) c.push.apply(c, s); var d = []; for (var k = 0; k < 127; k++) d.push.apply(d, c);"),
            "for (var j = 0; j < 8; j++) { f.apply(null, d); }",
            "d = c = s = null;",
            "copy of a fast list",
        );
        for (call, what) in [
            ("f.apply(null, h)", "apply of a holey list"),
            ("Reflect.apply(f, null, h)", "Reflect.apply of a holey list"),
            ("Reflect.construct(f, h)", "Reflect.construct of a holey list"),
        ] {
            an_aborted_list_leaves_nothing_behind(
                &format!("{STRINGS} var h = new Array(65535); Object.setPrototypeOf(h, s);"),
                call,
                "h = s = null;",
                what,
            );
        }
    }

    /// A construction cut off while it fills its result frees the half-built typed array and its buffer, and the intermediate
    /// array `TypedArray.from` collects an iterable into: the memory in use after the abort is what it was before.
    #[test]
    fn an_aborted_typed_array_construction_frees_what_it_holds() {
        // An iterable whose items are strings: the collected array is cut off holding some of them.
        const ITERABLE: &str = "var w = { [Symbol.iterator]() { var n = 0; return { next() { return n++ < (1 << 22) ? { value: 'k' + n, done: false } : { done: true }; } }; } };";
        for (setup, script, what) in [
            ("var o = { length: 1 << 22 }; o.length;", "new Uint8Array(o)", "constructor from an array-like"),
            ("var o = { length: 1 << 20 }; o.length;", "new Float64Array(o)", "wide constructor from an array-like"),
            ("var u = new Uint8Array(1 << 20); u[0] = 1;", "new Float64Array(u)", "constructor from a typed array"),
            (
                "var b = new BigInt64Array(1 << 19); b[0] = 1n;",
                "new BigUint64Array(b)",
                "constructor from a bigint typed array",
            ),
            ("var o = { length: 1 << 21 }; o.length;", "Uint8Array.from(o)", "from an array-like"),
            ("var u = new Uint8Array(1 << 20); u[0] = 1;", "Uint8Array.from(u)", "from a typed array"),
            (ITERABLE, "new Uint16Array(w)", "constructor from an iterable"),
            (ITERABLE, "Uint16Array.from(w)", "from an iterable"),
            (ITERABLE, "Uint16Array.from(w, function (c) { return 1; })", "from an iterable with a mapping function"),
        ] {
            an_aborted_script_leaves_nothing_behind(setup, script, what);
        }
    }

    /// A call cut off at any point of its work frees what it holds: a name list or an iterator in its build, its sort, its
    /// release or the array it fills, a join or a localized string in the copy. The cap is raised one tick at a time from the
    /// least that lets `setup` finish, so the abort lands in each phase of the call, and the memory in use after each is what
    /// it was before (the result is dropped by the statement).
    fn a_call_cut_off_at_every_tick_leaves_nothing_behind(
        setup: &str,
        script: &str,
        what: &str,
        span: u32,
        step: usize,
        release: &str,
    ) {
        sweep_cuts(setup, script, what, span, step, release, false, "");
    }

    /// The same sweep from the first cap at which `plain` (the call without its callback) finishes, so every cut it counts
    /// lies in the work the callback adds.
    fn a_walk_cut_off_at_every_tick_leaves_nothing_behind(
        setup: &str,
        plain: &str,
        script: &str,
        what: &str,
        span: u32,
    ) {
        sweep_cuts(setup, script, what, span, 1, "", false, plain);
    }

    /// The same sweep over the last `span` ticks before the call finishes, for a stage that comes after a long build.
    fn a_call_cut_off_in_its_last_ticks_leaves_nothing_behind(setup: &str, script: &str, what: &str, span: u32) {
        sweep_cuts(setup, script, what, span, 1, "", true, "");
    }

    // The sweeps differ in a few independent knobs, and every wrapper above fixes most of them.
    #[allow(clippy::too_many_arguments)]
    fn sweep_cuts(
        setup: &str,
        script: &str,
        what: &str,
        span: u32,
        step: usize,
        release: &str,
        from_end: bool,
        plain: &str,
    ) {
        let ready = |cap: u32| {
            let (rt, _, _) = crate::new_runtime(cap, 24 << 20).unwrap();
            let ctx = rquickjs::Context::full(&rt).unwrap();
            let ok = ctx.with(|c| {
                let ok = c.eval::<(), _>(setup).is_ok();
                let _ = c.catch();
                ok
            });
            (ok, rt, ctx)
        };
        let first = (1u32..).find(|cap| ready(*cap).0).unwrap();
        let first = if from_end {
            let finishes = |cap: u32| {
                let (_, rt, ctx) = ready(cap);
                let _ = &rt;
                ctx.with(|c| {
                    let ok = c.eval::<(), _>(script).is_ok();
                    let _ = c.catch();
                    ok
                })
            };
            let done = (first..).step_by(8).find(|cap| finishes(*cap)).unwrap();
            done.saturating_sub(span).max(first)
        } else {
            first
        };
        let first = if plain.is_empty() {
            first
        } else {
            (first..)
                .find(|cap| {
                    let (_, rt, ctx) = ready(*cap);
                    let _ = &rt;
                    ctx.with(|c| {
                        let ok = c.eval::<(), _>(plain).is_ok();
                        let _ = c.catch();
                        ok
                    })
                })
                .unwrap()
        };
        // A reference leaked to an object the script still holds frees nothing until the script lets go of it, so `release`
        // drops the script's own references and the memory is compared with a run that never made the call.
        let settled = |rt: &rquickjs::Runtime, ctx: &rquickjs::Context| {
            ctx.with(|c| {
                crate::reset_stopping(&c);
                c.eval::<(), _>(release).unwrap()
            });
            rt.run_gc();
            rt.memory_usage().malloc_size
        };
        let control = if release.is_empty() {
            0
        } else {
            let (_, rt, ctx) = ready(first);
            settled(&rt, &ctx)
        };
        let mut cut = 0;
        for cap in (first..first + span).step_by(step) {
            let (ok, rt, ctx) = ready(cap);
            assert!(ok, "{what}: the setup is cut off at {cap} ticks but not at {first}");
            rt.run_gc();
            let before = rt.memory_usage().malloc_size;
            ctx.with(|c| {
                if c.eval::<(), _>(script).is_err() {
                    cut += 1;
                }
                let _ = c.catch();
            });
            rt.run_gc();
            let after = rt.memory_usage().malloc_size;
            assert!(
                after < before + (1 << 14),
                "{what} cut off at {cap} ticks left {} bytes behind",
                after.saturating_sub(before)
            );
            if !release.is_empty() {
                let released = settled(&rt, &ctx);
                assert!(
                    released < control + (1 << 14),
                    "{what} cut off at {cap} ticks kept {} bytes alive past its owner",
                    released.saturating_sub(control)
                );
            }
        }
        assert!(cut > 0, "{what} was never cut off over {span} ticks from {first}");
    }

    const STRING_KEYS: &str = "var o = {}; for (var k = 0; k < 60000; k++) o['k' + k] = 1; o.k0;";
    const INTEGER_KEYS: &str = "var o = {}; for (var k = 0; k < 60000; k++) o[k] = 1; o[0];";

    /// A list of 60,000 names of each kind, through each reader of it: the count and fill passes, the sort of the integer
    /// names, the array of values, the iterator's own table, and the release of the list.
    #[test]
    fn an_aborted_name_list_of_string_keys_frees_what_it_holds() {
        for (script, what) in [
            ("Object.keys(o)", "Object.keys"),
            ("Object.values(o)", "Object.values"),
            ("Object.entries(o)", "Object.entries"),
            ("JSON.stringify(o)", "JSON.stringify"),
            ("for (var q in o) {}", "for-in"),
            ("Reflect.ownKeys(o)", "Reflect.ownKeys"),
        ] {
            a_call_cut_off_at_every_tick_leaves_nothing_behind(STRING_KEYS, script, what, 40, 3, "");
        }
    }

    #[test]
    fn an_aborted_name_list_of_integer_keys_frees_what_it_holds() {
        for (script, what) in [
            ("Object.keys(o)", "Object.keys of integer keys"),
            ("Object.entries(o)", "Object.entries of integer keys"),
            ("JSON.stringify(o)", "JSON.stringify of integer keys"),
            ("for (var q in o) {}", "for-in over integer keys"),
        ] {
            a_call_cut_off_at_every_tick_leaves_nothing_behind(INTEGER_KEYS, script, what, 60, 3, "");
        }
        // JSON.stringify releases its key array a chunk at a time after it has written every member, so the cut lands inside
        // that release only in the last ticks before the call finishes.
        a_call_cut_off_in_its_last_ticks_leaves_nothing_behind(
            INTEGER_KEYS,
            "JSON.stringify(o)",
            "JSON.stringify of integer keys, near its end",
            16,
        );
    }

    /// A copy of the properties, a seal and a freeze, and the descriptor object of each property, cut off mid-loop free what they
    /// hold: the half-filled target, and the descriptors already made. A Proxy takes the same loops with its own, dearer, charge.
    #[test]
    fn an_aborted_property_loop_of_spread_assign_freeze_seal_and_descriptors_frees_what_it_holds() {
        const PROXY_KEYS: &str =
            "var o = {}; for (var k = 0; k < 30000; k++) o['k' + k] = 1; var p = new Proxy(o, {}); p.k0;";
        for (setup, script, what) in [
            (STRING_KEYS, "({ ...o })", "object spread"),
            (STRING_KEYS, "Object.assign({}, o)", "Object.assign"),
            (STRING_KEYS, "Object.freeze(o)", "Object.freeze"),
            (STRING_KEYS, "Object.seal(o)", "Object.seal"),
            (STRING_KEYS, "Object.getOwnPropertyDescriptors(o)", "Object.getOwnPropertyDescriptors"),
            (PROXY_KEYS, "({ ...p })", "object spread of a Proxy"),
            (PROXY_KEYS, "Object.assign({}, p)", "Object.assign of a Proxy"),
            (PROXY_KEYS, "Object.freeze(p)", "Object.freeze of a Proxy"),
            (PROXY_KEYS, "Object.getOwnPropertyDescriptors(p)", "Object.getOwnPropertyDescriptors of a Proxy"),
        ] {
            a_call_cut_off_at_every_tick_leaves_nothing_behind(setup, script, what, 40, 3, "");
        }
    }

    /// A text of many numbers that each cost strtod a charge of their own is cut off between them.
    #[test]
    fn an_aborted_json_parse_of_heavy_numbers_frees_what_it_holds() {
        a_call_cut_off_at_every_tick_leaves_nothing_behind(
            "var n = '1234567890'.repeat(60) + 'e-100', t = '[' + Array(3000).fill(n).join(',') + ']'; t.charCodeAt(0);",
            "JSON.parse(t)",
            "JSON.parse of heavy numbers",
            60,
            3,
            "",
        );
    }

    /// The names of a fast array and of a String object are made from its indices, and a long list of a prototype's names is
    /// released before for-in turns to its slow path; the 200,000 names of that prototype are cut at every tick, since the
    /// release is a short part of the call, and the prototype is dropped afterwards because a reference leaked to it frees
    /// nothing while the script holds it.
    #[test]
    fn an_aborted_name_list_of_an_array_a_string_object_and_a_prototype_frees_what_it_holds() {
        for (setup, script, what, release) in [
            ("var a = new Array(200000).fill(0); a.length;", "Object.keys(a)", "Object.keys of a fast array", ""),
            ("var a = new Array(200000).fill(0); a.length;", "for (var q in a) {}", "for-in over a fast array", ""),
            (
                "var a = new Array(200000).fill(0); a.length;",
                "JSON.stringify(Object.keys(a))",
                "JSON.stringify of the keys of a fast array",
                "",
            ),
            (
                "var s = new String('a'.repeat(200000)); s.length;",
                "Object.keys(s)",
                "Object.keys of a String object",
                "",
            ),
            (
                "var s = new String('a'.repeat(200000)); s.length;",
                "for (var q in s) {}",
                "for-in over a String object",
                "",
            ),
            (
                "var p = {}; for (var k = 0; k < 200000; k++) p['k' + k] = 1; var o = Object.create(p); o.x = 1; p.k0;",
                "for (var q in o) {}",
                "for-in over an object whose prototype holds many enumerable names",
                "o = null; p = null;",
            ),
        ] {
            a_call_cut_off_at_every_tick_leaves_nothing_behind(setup, script, what, 40, 1, release);
        }
    }

    /// A reviver walk cut off at any tick frees the parse record, the property names it listed, the context object and the
    /// value it holds. The sweep starts at a cap the plain parse fits under, so every cut it counts lies in the walk.
    #[test]
    fn an_aborted_json_parse_reviver_walk_frees_what_it_holds() {
        const RV: &str =
            "var rv = function (k, v) { return v; }, rvdel = function (k, v) { return k === '' ? v : undefined; };";
        for (setup, script, what) in [
            ("var t = '[' + '1,'.repeat(1499) + '1]';", "JSON.parse(t, rv)", "reviver over an array"),
            ("var t = '[' + '1,'.repeat(1499) + '1]';", "JSON.parse(t, rvdel)", "deleting reviver over an array"),
            ("var t = '[' + '[1,2],'.repeat(399) + '[1,2]]';", "JSON.parse(t, rv)", "reviver over nested arrays"),
            ("var p = []; for (var i = 0; i < 600; i++) p.push('\"k' + i + '\":\"v' + i + '\"'); var t = '{' + p.join(',') + '}';", "JSON.parse(t, rv)", "reviver over an object of strings"),
            ("var p = []; for (var i = 0; i < 600; i++) p.push('\"' + i + '\":{}'); var t = '{' + p.join(',') + '}';", "JSON.parse(t, rvdel)", "deleting reviver over integer keys"),
        ] {
            a_walk_cut_off_at_every_tick_leaves_nothing_behind(&format!("{RV} {setup}"), "JSON.parse(t)", script, what, 40);
        }
    }

    /// The record the parse keeps for the reviver is freed in chunks that poll, so a cut off in that free, after the walk
    /// has finished, leaves the parse result, the record and the revived value freed too. The sweep starts at the cap the
    /// plain parse fits under.
    #[test]
    fn an_aborted_json_parse_record_free_frees_what_it_holds() {
        const RV: &str = "var rv = function (k, v) { return typeof v === 'object' && !Array.isArray(v) ? {} : v; };";
        a_walk_cut_off_at_every_tick_leaves_nothing_behind(
            &format!("{RV} var t = '[' + '{{}},'.repeat(9999) + '{{}}]';"),
            "JSON.parse(t)",
            "JSON.parse(t, rv)",
            "reviver replacing objects",
            60,
        );
    }

    /// What a sweep of caps over a JSON.stringify scenario found: the cuts the script took, those whose stack names stringify (a
    /// poll of the call itself, not of the loop around it), and the caps after which memory stayed in use.
    struct StringifySweep {
        cuts: usize,
        inside: usize,
        leaks: Vec<(u32, usize)>,
    }

    /// The caps from the least that lets `setup` finish, `span` of them, one tick apart: the abort lands at a different point of
    /// the call at each, and the memory in use after each is compared with what it was before.
    fn sweep_stringify(setup: &str, script: &str, span: u32) -> StringifySweep {
        let ready = |cap: u32| {
            let (rt, _, _) = crate::new_runtime(cap, 24 << 20).unwrap();
            let ctx = rquickjs::Context::full(&rt).unwrap();
            let ok = ctx.with(|c| {
                let ok = c.eval::<(), _>(setup).is_ok();
                let _ = c.catch();
                ok
            });
            (ok, rt, ctx)
        };
        let first = (1u32..).find(|cap| ready(*cap).0).unwrap();
        let mut found = StringifySweep { cuts: 0, inside: 0, leaks: Vec::new() };
        for cap in first..first + span {
            let (ok, rt, ctx) = ready(cap);
            assert!(ok, "the setup is cut off at {cap} ticks but not at {first}");
            rt.run_gc();
            let before = rt.memory_usage().malloc_size;
            ctx.with(|c| {
                if c.eval::<(), _>(script).is_err() {
                    found.cuts += 1;
                    let e = c.catch();
                    let stack =
                        rquickjs::Exception::from_value(e).map(|x| x.stack().unwrap_or_default()).unwrap_or_default();
                    if stack.contains("stringify") {
                        found.inside += 1;
                    }
                } else {
                    let _ = c.catch();
                }
            });
            rt.run_gc();
            let after = rt.memory_usage().malloc_size;
            if after >= before + (1 << 12) {
                found.leaks.push((cap, (after - before) as usize));
            }
        }
        found
    }

    /// JSON.stringify cut off at each tick leaves nothing behind. A pad loop of varying length shifts where the tick falls in the
    /// call, so across the scenarios every poll of it is cut (a leak planted at each was found); each scenario is cut inside it.
    #[test]
    fn an_aborted_json_stringify_frees_what_it_holds() {
        const SMALL: &str = "var vals = [undefined, 1, 'ab', null, true, [], {}, { a: 'x', b: [1, 'y'] }, { c: { d: 'z' } }, ['p', 'q']], ks = ['a', 'c'], n = vals.length; n;";
        let small =
            |call: &str| format!("for (var j = 0; j < 60000; j++) {{ for (var q = 0; q < j % 7; q++) {{}} {call}; }}");
        let pad = |n: u32| format!("for (var q = 0; q < {n}; q++) {{}}");
        let mut scenarios: Vec<(String, String, String, u32)> = vec![
            (SMALL.into(), small("JSON.stringify(vals[j % n])"), "calls of small values".into(), 40),
            (SMALL.into(), small("JSON.stringify(vals[j % n], [])"), "calls with an empty replacer array".into(), 40),
            (SMALL.into(), small("JSON.stringify(vals[j % n], ks)"), "calls with a replacer array".into(), 40),
            (
                "var s = 'a'.repeat(1 << 21); s.charCodeAt(0);".into(),
                "JSON.stringify(s)".into(),
                "a long string".into(),
                80,
            ),
            (
                "var s = '\"'.repeat(1 << 20); s.charCodeAt(0);".into(),
                "JSON.stringify(s)".into(),
                "a long string of escapes".into(),
                60,
            ),
        ];
        for n in [100, 300] {
            scenarios.push((
                format!("var r = Array.from({{ length: {n} }}, (_, i) => 'k' + i); r.length;"),
                small("JSON.stringify(1, r)"),
                format!("calls with a replacer array of {n}"),
                40,
            ));
        }
        for (k, len) in [4194304, 3600000, 4000000, 3800000].into_iter().enumerate() {
            scenarios.push((
                format!("var s = 'a'.repeat({len}), a = [s, s]; s.charCodeAt(0);"),
                format!("{} JSON.stringify(a)", pad(k as u32 * 1500)),
                format!("two strings of {len} characters"),
                170,
            ));
        }
        for k in 0..12u32 {
            scenarios.push((
                "var s = 'a'.repeat(1500000), a = [s, String.fromCharCode(256)]; s.charCodeAt(0);".into(),
                format!("{} JSON.stringify(a)", pad(k * 700)),
                format!("1500000 narrow characters, then a wide one, padded by {}", k * 700),
                45,
            ));
        }
        let mut failures = Vec::new();
        for (setup, script, what, span) in &scenarios {
            let found = sweep_stringify(setup, script, *span);
            eprintln!(
                "SWEEP {what}: {} cuts, {} inside JSON.stringify, leaks {:?}",
                found.cuts, found.inside, found.leaks
            );
            if !found.leaks.is_empty() {
                failures.push(format!("{what} left memory behind after {:?}", found.leaks));
            }
            if found.inside == 0 {
                failures.push(format!("{what} was never cut inside JSON.stringify ({} cuts)", found.cuts));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    /// A number of more than 1,024 characters is read from its leading digits and a decimal exponent and must round correctly.
    /// The random cases compare with `Number`, which rounds them right; an exact halfway point and a lone digit far beyond the
    /// kept ones decide a rounding `Number` gets wrong, so those name the correctly rounded value.
    #[test]
    fn json_parse_of_long_numbers_matches_number() {
        expect_ok_at(
            "long numbers",
            "function invoke(i){ \
               var seed = 12345; function rnd(n) { seed = (seed * 1103515245 + 12345) % 2147483648; return seed % n; } \
               function digits(n) { var s = ''; for (var k = 0; k < n; k++) s += rnd(10); return s; } \
               function check(t, want) { var a = JSON.parse(t), b = arguments.length > 1 ? want : Number(t); if (!Object.is(a, b)) throw new Error(t.length + ' chars: ' + a + ' vs ' + b + ' for ' + t.slice(0, 40)); } \
               for (var c = 0; c < 24; c++) { \
                 var sign = rnd(3) === 0 ? '-' : '', n = 1030 + rnd(500), t; \
                 switch (c % 4) { \
                   case 0: t = sign + (1 + rnd(9)) + digits(n) + 'e-' + (n - 5 + rnd(10)); break; \
                   case 1: t = sign + '0.' + '0'.repeat(rnd(300)) + (1 + rnd(9)) + digits(n); break; \
                   case 2: t = sign + (1 + rnd(9)) + '.' + digits(n) + 'E' + (rnd(2) ? '+' : '-') + rnd(200); break; \
                   default: t = sign + '0.' + digits(n) + 'e' + (rnd(2) ? '+' : '-') + rnd(300); \
                 } \
                 check(t); \
               } \
               var half = '9007199254740993' + '0'.repeat(1100); \
               check(half + 'e-1100', 9007199254740992); check(half + '1e-1101', 9007199254740994); \
               check('-' + half + 'e-1100', -9007199254740992); check('-' + half + '1e-1101', -9007199254740994); \
               check('0.' + '0'.repeat(1500), 0); check('-0.' + '0'.repeat(1500), -0); check('0.' + '0'.repeat(1100) + '1', 0); \
               check('1' + '0'.repeat(1500) + 'e-1500', 1); check('1' + '0'.repeat(1500) + 'e-1501', 0.1); check('1e' + '0'.repeat(1500) + '5', 100000); \
               check('1.5e-' + '0'.repeat(1500) + '400', 0); check('1' + '0'.repeat(400) + 'e-999999999999999', 0); \
               return 'done'; }",
            100,
        );
    }

    /// Each localized string is a fresh flat copy of 40,000 characters (a slice shares its source and a repeat spends the
    /// cut on its own copy), so the append that is cut off is the last holder of it and a leak is over the harness's margin.
    #[test]
    fn an_aborted_typedarray_to_locale_string_of_long_results_frees_what_it_holds() {
        a_call_cut_off_at_every_tick_leaves_nothing_behind(
            "var u = new Uint8Array(100), big = 'a'.repeat(40001); Number.prototype.toLocaleString = function () { return big.replace('a', 'b'); }; u[0] = 1;",
            "u.toLocaleString()",
            "toLocaleString",
            8,
            1,
            "",
        );
    }

    /// One test per operation, so a failure names the builtin that left memory behind.
    macro_rules! leak_cases {
        ($($name:ident => $setup:expr, $script:expr;)*) => {$(
            #[test]
            fn $name() {
                an_aborted_script_leaves_nothing_behind($setup, $script, stringify!($name));
            }
        )*};
    }

    // A copy, a template string or a join cut off while it fills its result frees the half-built array or string and, for a
    // species slice, the typed array the constructor returned: the memory in use after the abort is what it was before.
    leak_cases! {
        an_aborted_array_with_of_an_arraylike_frees_what_it_holds => "var o = { length: 1 << 20 }; o.length;", "Array.prototype.with.call(o, 0, 1)";
        an_aborted_array_to_spliced_of_an_arraylike_frees_what_it_holds => "var o = { length: 1 << 20 }; o.length;", "Array.prototype.toSpliced.call(o, 0, 0, 1)";
        an_aborted_array_to_sorted_of_an_arraylike_frees_what_it_holds => "var o = { length: 1 << 20 }; o.length;", "Array.prototype.toSorted.call(o)";
        an_aborted_string_raw_of_an_arraylike_frees_what_it_holds => "var o = { length: 1 << 20 }; o.length;", "String.raw({ raw: o })";
        an_aborted_string_raw_of_a_long_template_frees_what_it_holds => "var o = { raw: { length: 1 << 19 } }; o.raw.length;", "String.raw(o)";
        an_aborted_typedarray_join_frees_what_it_holds => "var u = new Uint8Array(1 << 21); u[0] = 1;", "u.join()";
        an_aborted_wide_typedarray_join_frees_what_it_holds => "var u = new Float64Array(1 << 19); u[0] = 1;", "u.join(', ')";
        an_aborted_typedarray_join_with_a_long_separator_frees_what_it_holds => "var u = new Uint8Array(1 << 14), s = 'a'.repeat(1 << 12); u[0] = 1;", "u.join(s)";
        an_aborted_typedarray_join_with_a_long_wide_separator_frees_what_it_holds => "var u = new Uint8Array(1 << 12), s = String.fromCharCode(256).repeat(1 << 12); u[0] = 1;", "u.join(s)";
        an_aborted_json_parse_of_a_long_wide_text_frees_what_it_holds => "var s = String.fromCharCode(256); while (s.length < (1 << 20)) s = s + s; s.length;", "JSON.parse('\"' + s + '\"')";
        an_aborted_json_parse_of_a_long_latin1_text_frees_what_it_holds => "var s = String.fromCharCode(233); while (s.length < (1 << 21)) s = s + s; s.length;", "JSON.parse('\"' + s + '\"')";
        an_aborted_json_parse_of_a_long_ascii_literal_frees_what_it_holds => "var s = 'x'; while (s.length < (1 << 19)) s = s + s; var t = '\"' + s + '\"'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_escaped_literal_frees_what_it_holds => "var s = '\\\\n'; while (s.length < (1 << 19)) s = s + s; var t = '\"' + s + '\"'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_wide_literal_frees_what_it_holds => "var s = String.fromCharCode(256); while (s.length < (1 << 17)) s = s + s; var t = '\"' + s + '\"'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_latin1_literal_frees_what_it_holds => "var s = String.fromCharCode(233); while (s.length < (1 << 17)) s = s + s; var t = '\"' + s + '\"'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_long_whitespace_frees_what_it_holds => "var s = ' '; while (s.length < (1 << 19)) s = s + s; var t = '[' + s + '1]'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_long_newlines_frees_what_it_holds => "var s = '\\n'; while (s.length < (1 << 19)) s = s + s; var t = '{\"a\":[' + s + '1]}'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_number_frees_what_it_holds => "var s = '7'; while (s.length < (1 << 19)) s = s + s; var t = '[' + s + ']'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_fraction_frees_what_it_holds => "var s = '7'; while (s.length < (1 << 19)) s = s + s; var t = '[1.' + s + 'e5]'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_of_a_long_identifier_frees_what_it_holds => "var s = 'x'; while (s.length < (1 << 19)) s = s + s; var t = '[' + s + ']'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_json_parse_error_scan_frees_what_it_holds => "var s = '\\n'; while (s.length < (1 << 19)) s = s + s; var t = '[' + s + '-]'; t.charCodeAt(0);", "JSON.parse(t)";
        an_aborted_typedarray_slice_into_another_type_frees_what_it_holds => "var u = new Uint8Array(1 << 20); u[0] = 1; u.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } };", "u.slice()";
    }

    /// The running result of `**` is freed when one of its multiplications is cut off.
    #[test]
    fn an_aborted_pow_frees_its_result() {
        an_aborted_script_leaves_nothing_behind("var a = (1n << 300000n) - 1n;", "a ** 3n", "pow");
    }

    /// So are the product, a conversion's buffers (decimal and binary), a division's temporaries, a parse's result and a
    /// normalization's buffer.
    #[test]
    fn an_aborted_bigint_operation_frees_its_buffers() {
        an_aborted_script_leaves_nothing_behind("var a = (1n << 300000n) - 1n;", "a * a", "multiplication");
        an_aborted_script_leaves_nothing_behind("var a = (1n << 400000n) - 1n;", "a.toString()", "decimal conversion");
        an_aborted_script_leaves_nothing_behind("var a = (1n << 1000000n) - 1n;", "a.toString(2)", "binary conversion");
        an_aborted_script_leaves_nothing_behind(
            "var a = (1n << 400000n) - 1n, b = (1n << 200000n) + 1n;",
            "a / b",
            "division",
        );
        // 100,000 hex digits: the text's own charges stay under the cap, and the digit loop takes it over.
        an_aborted_script_leaves_nothing_behind(
            "var t = 'f'; while (t.length < (1 << 17)) t = t + t; var u = t.slice(0, 100000);",
            "BigInt('0x' + u)",
            "parse",
        );
    }

    #[test]
    fn an_aborted_normalize_frees_its_buffer() {
        an_aborted_script_leaves_nothing_behind(
            "var t = '\\u0323\\u0301'; while (t.length < (1 << 16)) t = t + t; var u = 'a' + t; u.charCodeAt(0);",
            "u.normalize('NFD')",
            "normalization",
        );
        // A text so long that its conversion to UTF-32 is cut off first.
        an_aborted_script_leaves_nothing_behind(
            "var t = 'a'; while (t.length < (1 << 18)) t = t + t; var u = t + 'b'; u.charCodeAt(0);",
            "u.normalize()",
            "conversion to UTF-32",
        );
    }

    /// Compiling a pattern of 16,000 forward `\k<a>` references costs linear fuel, so it finishes inside the cap: the
    /// host cell that compares sizes holds the cost.
    #[test]
    fn regexp_forward_named_back_references_finish_under_the_cap() {
        expect_ok(
            "forward back-references",
            "function invoke(i){ var p = '\\\\k<a>'.repeat(16000) + '(?<a>x)'; new RegExp(p); return 'done'; }",
        );
    }

    // JSON.parse's reviver walk costs about 5,000 fuel a value (a call and a context object of its own) and polls 7 units at
    // each. The victims hold enough values for the walk to pass the cap while the text parses under it (the cells below
    // check that), so the cut lands in the walk.
    abort_cases! {
        json_parse_reviver_over_array => "var t = '[' + '1,'.repeat(1499) + '1]'; JSON.parse(t, function (k, v) { return v; })";
        json_parse_reviver_over_object => "var p = []; for (var i = 0; i < 1000; i++) p.push('\"k' + i + '\":1'); JSON.parse('{' + p.join(',') + '}', function (k, v) { return v; })";
        json_parse_reviver_over_integer_keys => "var p = []; for (var i = 0; i < 1000; i++) p.push('\"' + i + '\":1'); JSON.parse('{' + p.join(',') + '}', function (k, v) { return v; })";
        json_parse_reviver_that_deletes_over_array => "var t = '[' + '1,'.repeat(1499) + '1]'; JSON.parse(t, function (k, v) { return k === '' ? v : undefined; })";
        json_parse_reviver_over_nested_arrays => "var t = '[' + '[1,2],'.repeat(519) + '[1,2]]'; JSON.parse(t, function (k, v) { return v; })";
    }

    /// The texts of the reviver cells parse under the cap on their own, so those cells end in the walk.
    #[test]
    fn the_reviver_victims_parse_under_the_cap() {
        expect_ok(
            "array text",
            "function invoke(i){ var t = '[' + '1,'.repeat(1499) + '1]'; JSON.parse(t); return 'done'; }",
        );
        expect_ok("object text", "function invoke(i){ var p = []; for (var i = 0; i < 1000; i++) p.push('\"k' + i + '\":1'); JSON.parse('{' + p.join(',') + '}'); return 'done'; }");
        expect_ok("integer-key text", "function invoke(i){ var p = []; for (var i = 0; i < 1000; i++) p.push('\"' + i + '\":1'); JSON.parse('{' + p.join(',') + '}'); return 'done'; }");
        expect_ok(
            "nested text",
            "function invoke(i){ var t = '[' + '[1,2],'.repeat(519) + '[1,2]]'; JSON.parse(t); return 'done'; }",
        );
    }

    /// A long source is cut off by the cap while it is converted, not after: the conversion polls every chunk.
    #[test]
    fn json_parse_of_a_long_text_is_cut_off_in_its_conversion() {
        expect_abort(
            "long text",
            &format!("function invoke(i){{ var s = {}; JSON.parse('\"' + s + '\"'); return 'done'; }}", big!(21)),
        );
    }

    /// A long string literal is cut off by the cap while it is read.
    #[test]
    fn json_parse_of_a_long_string_literal_is_cut_off_within_it() {
        expect_abort("long literal", "function invoke(i){ var s = 'x'; while (s.length < (1 << 19)) s = s + s; var t = '\"' + s + '\"'; t.charCodeAt(0); JSON.parse(t); return 'done'; }");
    }

    /// The victim builders must themselves finish under the cap their cell runs under, or a cell would end in its builder
    /// and pass without reaching the builtin it is about. `concat`, `fill` and `Array.from` over a long array charge far
    /// more, so the long arrays are built by `apply` in chunks of 512, whose elements are `undefined`: reverse, copyWithin,
    /// slice and splice cost the same fuel per element over them as over numbers, indexOf, lastIndexOf and
    /// includes 15 to 35 percent less. The join and sort cells need values, so they use a shorter filled array that
    /// their builtin still runs past the cap on.
    #[test]
    fn the_victim_builders_finish_under_the_cap() {
        for build in [dense!("18"), dense!("19")] {
            expect_ok_at(
                "victim builder",
                &format!("function invoke(i){{ var a = {build}; return 'done'; }}"),
                DENSE_CAP,
            );
        }
        expect_ok("filled victim", "function invoke(i){ var a = Array(1 << 13).fill(1); return 'done'; }");
        // The sort victims are filled.
        for build in ["Array(6000).fill('ab')", "Array(6000).fill(7)", "Array(4096).fill('a')"] {
            expect_ok("sort victim", &format!("function invoke(i){{ var a = {build}; return 'done'; }}"));
        }
        expect_ok("string builder", "function invoke(i){ var s = 'x'.repeat(65536), a = [s]; while (a.length < 32) a = a.concat(a); return 'done'; }");
        // The string victims of the search, comparison and sort cells, built by doubling.
        for bits in [20, 21, 22] {
            expect_ok(
                "string victim",
                &format!(
                    "function invoke(i){{ var s = 'a'; while (s.length < (1 << {bits})) s = s + s; return 'done'; }}"
                ),
            );
        }
        // The victims of the JSON, normalize and sort cells, which `repeat` would trip under the cap.
        expect_ok("bigint digits", "function invoke(i){ var t = '9'; while (t.length < 300000) t = t + t; t = t.slice(0, 300000); return 'done'; }");
        expect_ok("bigint operands", "function invoke(i){ var a = (1n << 1000000n) - 1n, b = (1n << 500000n) + 1n, c = (1n << 480000n) - 1n, d = (1n << 300000n) - 1n; return 'done'; }");
        expect_ok(
            "hex digits",
            "function invoke(i){ var t = 'f'; while (t.length < 262144) t = t + t; return 'done'; }",
        );
        expect_ok("normalize victims", "function invoke(i){ var t = '\\u0100'; while (t.length < (1 << 14)) t = t + t; var u = 'a'; while (u.length < (1 << 18)) u = u + u; var w = '\\u0323'; while (w.length < (1 << 16)) w = w + w; return 'done'; }");
        expect_ok(
            "json text",
            "function invoke(i){ var t = '{\"a\":[1,2]},'; while (t.length < (1 << 18)) t = t + t; return 'done'; }",
        );
        expect_ok(
            "normalize text",
            "function invoke(i){ var t = '\\u0301\\u0323'; while (t.length < (1 << 17)) t = t + t; return 'done'; }",
        );
        expect_ok("flat 1 MiB string", "function invoke(i){ var x = 'a'; while (x.length < (1 << 19)) x = x + x; var s = [x, x].join(''); return 'done'; }");
        expect_ok("long strings in an array", "function invoke(i){ var s = 'a'.repeat(4096), a = Array(4096).fill(s), t = 'a'.repeat(4095) + 'b'; return 'done'; }");
        expect_ok("long keys", "function invoke(i){ var p = 'p'.repeat(1000), k = []; for (var i = 0; i < 300; i++) { k.push(p + i); } return 'done'; }");
    }

    /// Building the interrupt error must not run script: an `Error.prepareStackTrace` or an
    /// `Error.stackTraceLimit` getter could otherwise shrink the array or detach the buffer a builtin
    /// is walking. The answer is `cpu-budget` and the process survives (the scripts' callbacks are
    /// counted at the wasm level, in `host/tests/js_runner_builtin_deadline.rs`).
    macro_rules! reentrancy_cases {
        ($($name:ident => $victim:expr, $shrink:expr, $call:expr, $ticks:expr;)*) => {$(
            mod $name {
                use super::expect_abort_at;
                fn script(hook: &str) -> String {
                    format!(
                        "var v = {}; var shrink = function(){{ {}; }}; {hook} function invoke(i){{ {}; return 'done'; }}",
                        $victim, $shrink, $call
                    )
                }
                #[test]
                fn prepare_stack_trace() {
                    expect_abort_at(concat!(stringify!($name), " prepareStackTrace"), &script("Error.prepareStackTrace = function(){ shrink(); return ''; };"), $ticks);
                }
                #[test]
                fn stack_trace_limit_valueof() {
                    expect_abort_at(
                        concat!(stringify!($name), " stackTraceLimit"),
                        &script("Error.stackTraceLimit = { valueOf(){ shrink(); return 5; } };"),
                        $ticks,
                    );
                }
            }
        )*};
    }

    reentrancy_cases! {
        copywithin => dense!("19"), "v.length = 0", "v.copyWithin(0, 1)", super::DENSE_CAP;
        reverse => dense!("19"), "v.length = 0", "v.reverse()", super::DENSE_CAP;
        sort => "Array(1 << 13).fill(1)", "v.length = 0", "v.sort()", super::CAP;
        indexof => dense!("19"), "v.length = 0", "v.indexOf(2)", super::DENSE_CAP;
        typedarray_set => "new Uint8Array(1 << 19)", "v.buffer.transfer()", concat!("v.set(", dense!("19"), ")"), super::DENSE_CAP;
        reentrant_array_with_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.with.call(v, 0, 1)", super::CAP;
        reentrant_array_to_spliced_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.toSpliced.call(v, 0, 0, 1)", super::CAP;
        reentrant_array_to_sorted_arraylike => "{ length: 1 << 16 }", "v.length = 0", "Array.prototype.toSorted.call(v)", super::CAP;
        reentrant_array_with_dense => dense!("19"), "v.length = 0", "v.with(0, 1)", super::DENSE_CAP;
        reentrant_array_to_spliced_dense => dense!("19"), "v.length = 0", "v.toSpliced(0, 0, 1)", super::DENSE_CAP;
        reentrant_string_raw => "{ length: 1 << 16 }", "v.length = 0", "String.raw({ raw: v })", super::CAP;
        reentrant_typedarray_join => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "v.join()", super::CAP;
        reentrant_typedarray_join_wide => "new Float64Array(1 << 18)", "v.buffer.transfer()", "v.join()", super::CAP;
        reentrant_typedarray_slice_species => "new Uint8Array(1 << 19)", "v.buffer.transfer()", "v.constructor = { [Symbol.species]: function (n) { return new Float64Array(n); } }; v.slice()", super::CAP;
    }
}

/// An interrupt error raised in interpreted code (no builtin involved) must run no script either:
/// `Error.prepareStackTrace` and an `Error.stackTraceLimit` whose `valueOf` have side effects, and
/// each would show up as a counter bump in the context that outlives the aborted call.
#[cfg(test)]
mod interpreted_unwind_tests {
    use super::*;

    const PREPARE: &str =
        "Error.prepareStackTrace = function(){ globalThis.cb = (globalThis.cb | 0) + 1; return ''; };";
    const LIMIT: &str = "Error.stackTraceLimit = { valueOf(){ globalThis.cb = (globalThis.cb | 0) + 1; return 5; } };";
    const BARE: &str = "function invoke(i){ for (;;) {} }";
    const CAUGHT: &str = "function invoke(i){ try { for (;;) {} } catch (e) { return 'caught'; } }";
    // A native frame trips here (regexp backtracking), not a bytecode frame.
    const RE_BARE: &str = "function invoke(i){ /(a+)+b/.test('a'.repeat(40)); }";
    const RE_CAUGHT: &str =
        "function invoke(i){ try { /(a+)+b/.test('a'.repeat(40)); } catch (e) { return 'caught'; } }";
    // Iterator close runs `return` only for a catchable error; each counts its calls in `cb`.
    const ITER: &str = "var it = { [Symbol.iterator]() { return { next() { return { value: [1, 2], done: false }; }, \
        return() { globalThis.cb = (globalThis.cb | 0) + 1; return {}; } }; } };";
    const ITER_GETTER: &str =
        "var it = { [Symbol.iterator]() { return { next() { return { value: [1, 2], done: false }; }, \
        get return() { globalThis.cb = (globalThis.cb | 0) + 1; return undefined; } }; } };";

    /// How many hook callbacks ran during a call. `trips` says whether the 3-tick cap must cut it off.
    fn callbacks_in(script: &str, trips: bool) -> i32 {
        let (rt, tripped, _) = new_runtime(3, SCRIPT_HEAP_BYTES).unwrap();
        let ctx = Context::full(&rt).unwrap();
        ctx.with(|ctx| {
            install_globals(&ctx).unwrap();
            ctx.eval::<(), _>(script).catch(&ctx).unwrap();
            let f: Function = ctx.globals().get("invoke").unwrap();
            let r = f.call::<_, Value>((String::new(),)).catch(&ctx);
            assert_eq!(tripped.get(), trips, "the 3-tick cap must {}cut the call off", if trips { "" } else { "not " });
            assert_eq!(r.is_err(), trips);
            ctx.eval::<i32, _>("globalThis.cb | 0").catch(&ctx).unwrap()
        })
    }

    macro_rules! cases {
        ($($name:ident => $pre:expr, $body:expr;)*) => {$(
            #[test]
            fn $name() {
                assert_eq!(callbacks_in(&format!("{} {}", $pre, $body), true), 0, "the interrupt error ran script");
            }
        )*};
    }

    cases! {
        prepare_stack_trace_bare => PREPARE, BARE;
        prepare_stack_trace_caught => PREPARE, CAUGHT;
        stack_trace_limit_bare => LIMIT, BARE;
        stack_trace_limit_caught => LIMIT, CAUGHT;
        native_prepare_stack_trace_bare => PREPARE, RE_BARE;
        native_prepare_stack_trace_caught => PREPARE, RE_CAUGHT;
        native_stack_trace_limit_bare => LIMIT, RE_BARE;
        native_stack_trace_limit_caught => LIMIT, RE_CAUGHT;
        iterator_close_array_from => ITER, "function invoke(i){ Array.from(it, function(x){ for (;;) {} }); }";
        iterator_close_getter_array_from => ITER_GETTER, "function invoke(i){ Array.from(it, function(x){ for (;;) {} }); }";
        iterator_close_array_from_caught => ITER, "function invoke(i){ try { Array.from(it, function(x){ for (;;) {} }); } catch (e) {} }";
        iterator_close_map => ITER, "Map.prototype.set = function(){ for (;;) {} }; function invoke(i){ new Map(it); }";
    }

    /// Controls: the same hooks and `return` do run for an ordinary error, so a zero above is real.
    macro_rules! controls {
        ($($name:ident => $pre:expr, $body:expr;)*) => {$(
            #[test]
            fn $name() {
                assert!(callbacks_in(&format!("{} {}", $pre, $body), false) >= 1, "the hook never ran for an ordinary error");
            }
        )*};
    }

    controls! {
        control_prepare_stack_trace => PREPARE, "function invoke(i){ try { null.x; } catch (e) {} }";
        control_stack_trace_limit => LIMIT, "function invoke(i){ try { null.x; } catch (e) {} }";
        control_iterator_close => ITER, "function invoke(i){ try { Array.from(it, function(x){ throw 1; }); } catch (e) {} }";
        control_iterator_close_getter => ITER_GETTER, "function invoke(i){ try { Array.from(it, function(x){ throw 1; }); } catch (e) {} }";
    }
}

/// Results that must not change when a builtin gains interrupt polling (ADR-0182): sizes that sit on
/// either side of a chunk boundary, the fast array path against the same contents as an array-like
/// (the spec makes them equal), BigInt identities, and string search against a naive search.
#[cfg(test)]
mod builtin_boundary_tests {
    use super::run;

    fn eval(script: &str) -> String {
        match run(script.as_bytes(), b"") {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => panic!("script failed: {} {}", e.code, e.message),
        }
    }

    /// Seeded xorshift, so a failure reproduces.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Chunk edges of the poll interval (2048) and the compare chunk (64), plus their neighbours.
    fn edge_sizes() -> Vec<usize> {
        let mut v = vec![0, 1, 2, 63, 64, 65, 127, 128, 129];
        for k in 1..=3 {
            v.extend([k * 2048 - 1, k * 2048, k * 2048 + 1]);
        }
        v
    }

    #[test]
    fn string_search_agrees_at_every_chunk_edge() {
        // 8-bit and 16-bit (wide) haystacks; the needle's mismatch is its last char.
        for (a, b) in [("a", "b"), ("\\u4e2d", "\\u4e2e")] {
            let sizes = edge_sizes();
            let list = sizes.iter().map(usize::to_string).collect::<Vec<_>>().join(",");
            let script = format!(
                "function invoke(i){{ var out = []; [{list}].forEach(function(n){{ \
                   var h = '{a}'.repeat(n) + '{b}'; var m = Math.min(n, 64); \
                   out.push([h.indexOf('{b}'), h.lastIndexOf('{a}'), h.indexOf('{a}'.repeat(m) + '{b}'), \
                             h.lastIndexOf('{a}'.repeat(m) + '{b}'), h.indexOf('{a}'.repeat(m + 1) + '{b}'), \
                             h.split('{b}').length, h.replace('{a}'.repeat(m) + '{b}', '').length].join(' ')); }}); \
                   return out.join('|'); }}"
            );
            let want = sizes
                .iter()
                .map(|&n| {
                    let m = n.min(64);
                    let last_a = if n == 0 { -1 } else { n as i64 - 1 };
                    let needle_at = (n - m) as i64;
                    let longer = if n > m { needle_at - 1 } else { -1 };
                    format!("{n} {last_a} {needle_at} {needle_at} {longer} 2 {}", n + 1 - (m + 1))
                })
                .collect::<Vec<_>>()
                .join("|");
            assert_eq!(eval(&script), want, "haystack char {a:?}");
        }
    }

    #[test]
    fn long_needles_straddle_the_compare_chunk() {
        // A needle of 63, 64 or 65 chars that matches at the start, or mismatches only at its last char.
        let script = "function invoke(i){ var h = 'a'.repeat(5000), out = []; \
            [1, 63, 64, 65, 127, 128, 129].forEach(function(L){ \
              out.push(h.indexOf('a'.repeat(L)), h.indexOf('a'.repeat(L - 1) + 'b'), h.lastIndexOf('a'.repeat(L))); }); \
            return out.join(','); }";
        let want = [1usize, 63, 64, 65, 127, 128, 129]
            .iter()
            .map(|&l| format!("0,-1,{}", 5000 - l))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(eval(script), want);
    }

    #[test]
    fn index_of_agrees_with_a_naive_search_on_seeded_strings() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut cases = Vec::new();
        for _ in 0..150 {
            let hay: String = (0..1 + rng.below(5000)).map(|_| if rng.below(10) == 0 { 'b' } else { 'a' }).collect();
            let needle: String = if rng.below(2) == 0 {
                // A real substring, so a match exists.
                let start = rng.below(hay.len());
                let len = 1 + rng.below((hay.len() - start).min(200));
                hay[start..start + len].to_string()
            } else {
                (0..1 + rng.below(200)).map(|_| if rng.below(10) == 0 { 'b' } else { 'a' }).collect()
            };
            cases.push((hay, needle));
        }
        let literal = cases.iter().map(|(h, n)| format!("['{h}','{n}']")).collect::<Vec<_>>().join(",");
        let script = format!(
            "function invoke(i){{ return [{literal}].map(function(c){{ return c[0].indexOf(c[1]) + ' ' + c[0].lastIndexOf(c[1]); }}).join(','); }}"
        );
        let want = cases
            .iter()
            .map(|(h, n)| {
                let f = h.find(n.as_str()).map_or(-1, |p| p as i64);
                let l = h.rfind(n.as_str()).map_or(-1, |p| p as i64);
                format!("{f} {l}")
            })
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(eval(&script), want);
    }

    /// The fast array path and the generic array-like path run different loops; the spec makes their
    /// results equal at every size, including the sizes that straddle a poll chunk.
    #[test]
    fn fast_arrays_and_array_likes_agree_at_chunk_edges() {
        let sizes = [0, 1, 2047, 2048, 2049, 4095, 4096, 4097].map(|n: usize| n.to_string()).join(",");
        let script = format!(
            "function mk(n){{ var a = []; for (var i = 0; i < n; i++) a.push((i * 7 + 3) % 11); return a; }} \
             function like(a){{ var o = {{ length: a.length }}; for (var i = 0; i < a.length; i++) o[i] = a[i]; return o; }} \
             var ops = [['copyWithin',[1,0]], ['copyWithin',[0,1]], ['copyWithin',[3,1,2040]], ['reverse',[]], ['splice',[1,2]], \
               ['splice',[2,0,9,9,9]], ['sort',[]], ['fill',[9,2]], ['join',['-']], ['indexOf',[5,3]], ['lastIndexOf',[5]], \
               ['includes',[10]], ['slice',[1,-1]]]; \
             function invoke(i){{ var bad = []; [{sizes}].forEach(function(n){{ ops.forEach(function(op){{ \
               var a = mk(n), o = like(a); \
               var ra = Array.prototype[op[0]].apply(a, op[1]), ro = Array.prototype[op[0]].apply(o, op[1]); \
               var sa = ra === a ? 'self' : JSON.stringify(ra), so = ro === o ? 'self' : JSON.stringify(ro); \
               if (sa !== so || JSON.stringify(Array.from(a)) !== JSON.stringify(Array.from(o))) bad.push(op[0] + '@' + n); }}); }}); \
               return 'bad:' + bad.join(','); }}"
        );
        assert_eq!(eval(&script), "bad:");
    }

    #[test]
    fn typed_array_set_agrees_for_arrays_and_array_likes_at_chunk_edges() {
        let script = "function invoke(i){ var bad = []; \
            ['Int8Array','Uint8Array','Uint8ClampedArray','Int16Array','Uint16Array','Int32Array','Uint32Array',\
             'Float32Array','Float64Array','BigInt64Array','BigUint64Array'].forEach(function(T){ \
              [0, 1, 2047, 2048, 2049, 4097].forEach(function(n){ \
                var big = T.indexOf('Big') === 0, a = [], o = { length: n }; \
                for (var i = 0; i < n; i++) { var v = big ? BigInt((i * 7 + 3) % 11) : (i * 7 + 3) % 11 - 5; a.push(v); o[i] = v; } \
                var x = new globalThis[T](n + 1), y = new globalThis[T](n + 1); x.set(a, 1); y.set(o, 1); \
                if (Array.prototype.join.call(x) !== Array.prototype.join.call(y)) bad.push(T + '@' + n); }); }); \
            return 'bad:' + bad.join(','); }";
        assert_eq!(eval(script), "bad:");
    }

    /// `(a*b)/b == a`, a division remainder check and a decimal round trip, for sizes around the
    /// basecase and limb boundaries. QuickJS caps a BigInt at 2^20 bits, so the operands stay below it.
    #[test]
    fn bigint_identities_hold_for_seeded_operands() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut hex = |limbs: usize| -> String {
            let mut s = format!("{:x}", 1 + rng.next() % 15); // a nonzero top digit
            for _ in 0..limbs * 16 - 1 {
                s.push(char::from_digit((rng.next() % 16) as u32, 16).unwrap());
            }
            s
        };
        let limbs = [1usize, 2, 3, 7, 8, 9, 31, 32, 33, 64, 65, 129, 700];
        let pairs = limbs
            .iter()
            .zip(limbs.iter().rev())
            .map(|(&la, &lb)| format!("['{}','{}']", hex(la), hex(lb)))
            .collect::<Vec<_>>()
            .join(",");
        let script = format!(
            "function invoke(i){{ var bad = []; [{pairs}].forEach(function(p, k){{ \
               var a = BigInt('0x' + p[0]), b = BigInt('0x' + p[1]); \
               if ((a * b) / b !== a) bad.push('mul-div@' + k); \
               if ((a * b + (b - 1n)) % b !== b - 1n || (a * b + (b - 1n)) / b !== a) bad.push('rem@' + k); \
               if (BigInt(a.toString()) !== a || BigInt((-a).toString()) !== -a) bad.push('dec@' + k); \
               if (a.toString(16) !== p[0] || BigInt('0x' + a.toString(16)) !== a) bad.push('hex@' + k); \
               if (BigInt('0b' + a.toString(2)) !== a) bad.push('bin@' + k); }}); \
             return 'bad:' + bad.join(','); }}"
        );
        assert_eq!(eval(&script), "bad:");
    }
}

/// A value crossing into the object capability becomes JSON by `JSON.stringify`. An exception that stringify leaves pending
/// (a `toJSON` that throws, or the interrupt tripping inside it) reaches the script as it was raised; only a value with no
/// JSON form is `invalid-input`. Turning every failure into `invalid-input` would make a tripped interrupt catchable.
#[cfg(test)]
mod value_crossing_tests {
    use super::js_to_pv;

    /// 2**19 `undefined`s, built by pushing 512 of them through `apply`.
    const DENSE19: &str = "(function () { var c = [undefined], a = []; while (c.length < 512) c = c.concat(c); while (a.length < (1 << 19)) a.push.apply(a, c); return a; })()";

    /// The message of the exception `js_to_pv` left pending, or a failure if it returned a value.
    fn pending_message(script: &str) -> String {
        pending_message_at(script, 3)
    }

    fn pending_message_at(script: &str, ticks: u32) -> String {
        let (rt, _, _) = crate::new_runtime(ticks, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            let v: rquickjs::Value = c.eval(script).unwrap();
            match js_to_pv(&c, v) {
                Ok(_) => panic!("{script}: the value crossed"),
                Err(rquickjs::Error::Exception) => {
                    let e = c.catch();
                    rquickjs::Exception::from_value(e.clone())
                        .map(|x| x.message())
                        .ok()
                        .flatten()
                        .unwrap_or_else(|| format!("{e:?}"))
                }
                Err(e) => panic!("{script}: not a pending exception: {e}"),
            }
        })
    }

    #[test]
    fn a_throwing_to_json_reaches_the_script_as_raised() {
        let m = pending_message("({ toJSON() { throw new RangeError('boom'); } })");
        assert_eq!(m, "boom", "the pending exception was replaced");
    }

    #[test]
    fn a_tripped_interrupt_inside_stringify_is_not_turned_into_invalid_input() {
        // The array is built under the cap (about 6 ticks of the 8), which stringifying it then exceeds.
        let m = pending_message_at(DENSE19, 8);
        assert_eq!(m, "interrupted", "the interrupt was replaced (a catchable invalid-input, or another error)");
    }

    /// Control: a value with no JSON form is still `invalid-input`, which is the one thing that maps to it.
    #[test]
    fn a_value_with_no_json_form_is_invalid_input() {
        let m = pending_message("(function () {})");
        assert!(m.contains("invalid-input"), "got {m:?}");
    }

    /// Control: the victim of the interrupt cell is built under the cap, so the cell reaches stringify.
    #[test]
    fn the_stringify_victim_is_built_under_the_cap() {
        let (rt, _, _) = crate::new_runtime(8, 24 << 20).unwrap();
        let ctx = rquickjs::Context::full(&rt).unwrap();
        ctx.with(|c| {
            let n: usize = c.eval(format!("{DENSE19}.length")).unwrap();
            assert_eq!(n, 1 << 19);
        });
    }
}
