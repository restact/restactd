//! What the web globals owe the script's budgets: interrupt ticks for the work they do natively, and a hold on the heap cap for
//! memory Rust keeps for a script. A refusal of either is the engine's own stop (ADR-0179, ADR-0182).

use super::buffer;
use crate::heap::Charge;
use rquickjs::{qjs, Ctx, Error, Result};
use std::ffi::c_int;

/// Poll units in one tick: the engine's `JS_INTERRUPT_COUNTER_INIT`. The engine clamps one charge to it.
const TICK_UNITS: usize = 10_000;

extern "C" {
    /// Defined by the vendored QuickJS (patch 0121), declared in no header: `js_poll_interrupts_n` for an embedder. Returns 0, or
    /// -1 with the engine's uncatchable stop pending when the handler ended the script.
    fn JS_ChargeInterrupt(ctx: *mut qjs::JSContext, units: i64) -> c_int;
}

/// Charges `units` of native work (one per 16 bytes or characters copied or scanned; more where the work costs more) to the
/// interrupt budget, as the engine's own polls do. The handler reads the clock at each tick, and past the cap the engine
/// raises its uncatchable stop, so no `catch` ends it.
pub(crate) fn charge(ctx: &Ctx, units: usize) -> Result<()> {
    let mut left = units;
    while left > 0 {
        let n = left.min(TICK_UNITS);
        // SAFETY: `ctx` is live; the call runs only the registered interrupt handler.
        if unsafe { JS_ChargeInterrupt(ctx.as_raw().as_ptr(), n as i64) } < 0 {
            return Err(Error::Exception);
        }
        left -= n;
    }
    Ok(())
}

/// Charges one whole tick, so the handler reads the clock before this returns: a native stretch that ended just before it and one
/// that starts just after are never one.
pub(crate) fn tick(ctx: &Ctx) -> Result<()> {
    charge(ctx, TICK_UNITS)
}

/// The smallest block the probe asks the engine's allocator for: above the engine's small-block arenas.
const PROBE_FLOOR: usize = 4096;

/// Holds `bytes` of the script heap for Rust memory a script can make grow. When they do not fit, the engine is asked for the
/// same bytes: it refuses, records the refusal and ends the call, as it does for every allocation of its own.
pub(crate) fn hold(ctx: &Ctx, bytes: usize) -> Result<Charge> {
    if let Some(c) = Charge::try_new(bytes) {
        return Ok(c);
    }
    // A block of 512 bytes or less comes from an arena the cap does not see, so the probe is never smaller than that.
    buffer::probe_alloc(ctx, bytes.max(PROBE_FLOOR));
    Charge::try_new(bytes).ok_or(Error::Exception)
}
