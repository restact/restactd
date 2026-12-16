//! What the web globals owe the script's budgets: interrupt ticks for the work they do natively, and a hold on the heap cap for
//! memory Rust keeps for a script. A refusal of either is the engine's own stop (ADR-0179, ADR-0182).

use super::buffer;
use crate::heap::Charge;
use rquickjs::{Ctx, Error, Result};
use std::cell::Cell;

/// Poll units in one tick: the engine's `JS_INTERRUPT_COUNTER_INIT`.
const TICK_UNITS: usize = 10_000;

thread_local! {
    /// Units charged toward the next tick.
    static PENDING: Cell<usize> = const { Cell::new(0) };
}

/// Starts the next call with no units owed.
pub(crate) fn reset() {
    PENDING.with(|p| p.set(0));
}

/// Charges `units` of native work (one per 16 bytes or characters copied or scanned) to the interrupt budget, reading the clock
/// at each tick as the engine's handler does. Past the cap it raises the engine's uncatchable stop, so no `catch` ends it.
pub(crate) fn charge(ctx: &Ctx, units: usize) -> Result<()> {
    let total = PENDING.with(Cell::get).saturating_add(units);
    PENDING.with(|p| p.set(total % TICK_UNITS));
    for _ in 0..total / TICK_UNITS {
        if crate::poll_tick() {
            return Err(stop(ctx));
        }
    }
    Ok(())
}

fn stop(ctx: &Ctx) -> Error {
    let e = crate::stopped_now().unwrap_or_else(crate::cpu_budget);
    let _ = crate::throw(ctx, &e.code, &e.message);
    let thrown = ctx.catch();
    buffer::mark_uncatchable(ctx, &thrown);
    ctx.throw(thrown)
}

/// Holds `bytes` of the script heap for Rust memory a script can make grow. When they do not fit, the engine is asked for the
/// same bytes: it refuses, records the refusal and ends the call, as it does for every allocation of its own.
pub(crate) fn hold(ctx: &Ctx, bytes: usize) -> Result<Charge> {
    if let Some(c) = Charge::try_new(bytes) {
        return Ok(c);
    }
    buffer::probe_alloc(ctx, bytes);
    Charge::try_new(bytes).ok_or(Error::Exception)
}
