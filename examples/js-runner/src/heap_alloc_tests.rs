//! The counting allocator under the script heap (ADR-0171): it owns the cap and records the call's
//! first refusal. Driven directly through the `Allocator` interface, then under a live runtime.

use super::heap::{Cause, CountingAlloc};
use rquickjs::allocator::Allocator;
use rquickjs::{Context, Runtime};

const KIB: usize = 1024;
const HEAP: usize = 1024 * KIB;

/// Free a pointer an allocator handed back, so a test that finds an over-cap block does not leak it.
fn release(a: &mut CountingAlloc, p: *mut u8) {
    if !p.is_null() {
        unsafe { a.dealloc(p) };
    }
}

#[test]
fn a_request_that_would_pass_the_cap_is_refused_and_recorded() {
    let mut a = CountingAlloc::new(HEAP);
    let record = a.record();
    let first = a.alloc(512 * KIB);
    assert!(!first.is_null(), "half the heap fits");
    assert_eq!(record.get(), None, "a satisfied request records nothing");
    let over = a.alloc(600 * KIB);
    let refused = over.is_null();
    release(&mut a, over);
    release(&mut a, first);
    assert!(refused, "512 KiB held plus 600 KiB asked passes a 1 MiB cap and must be refused");
    assert_eq!(record.get(), Some(Cause::Cap));
}

#[test]
fn the_first_refusal_is_the_one_kept() {
    let mut a = CountingAlloc::new(HEAP);
    let record = a.record();
    let held = a.alloc(900 * KIB);
    let (x, y) = (a.alloc(200 * KIB), a.alloc(300 * KIB));
    let both_refused = x.is_null() && y.is_null();
    for p in [x, y, held] {
        release(&mut a, p);
    }
    assert!(both_refused, "both requests pass the cap");
    assert_eq!(record.get(), Some(Cause::Cap), "a later refusal does not replace the first");
}

#[test]
fn a_refused_realloc_leaves_the_old_block_valid() {
    let mut a = CountingAlloc::new(HEAP);
    let record = a.record();
    let p = a.alloc(512 * KIB);
    assert!(!p.is_null());
    unsafe { std::ptr::write_bytes(p, 0xA5, 512 * KIB) };
    let grown = unsafe { a.realloc(p, 2048 * KIB) };
    let refused = grown.is_null();
    if !refused {
        // Not refused: the old pointer is gone, so continue with the new one.
        unsafe { a.dealloc(grown) };
    }
    assert!(refused, "growing 512 KiB to 2 MiB passes a 1 MiB cap and must be refused");
    assert_eq!(record.get(), Some(Cause::Cap));
    let intact = unsafe { std::slice::from_raw_parts(p, 512 * KIB) }.iter().all(|&b| b == 0xA5);
    assert!(intact, "a refused realloc must leave the old bytes in place");
    unsafe { a.dealloc(p) };
    assert_eq!(a.in_use().get(), 0, "freeing the surviving block returns the count to zero");
}

#[test]
fn a_shrink_passes_at_the_cap_and_gives_the_bytes_back() {
    let mut a = CountingAlloc::new(HEAP);
    let record = a.record();
    let in_use = a.in_use();
    let p = a.alloc(900 * KIB);
    assert!(!p.is_null());
    assert!(in_use.get() >= 900 * KIB, "the count includes the block: {}", in_use.get());
    let before = in_use.get();
    let small = unsafe { a.realloc(p, 100 * KIB) };
    assert!(!small.is_null(), "a shrink is never refused");
    assert!(in_use.get() < before, "the shrink refunds: {} then {}", before, in_use.get());
    let again = a.alloc(800 * KIB);
    assert!(!again.is_null(), "the refunded bytes are available again");
    assert_eq!(record.get(), None, "nothing was refused");
    release(&mut a, again);
    release(&mut a, small);
}

#[test]
fn calloc_overflow_is_a_refusal_not_a_panic() {
    let mut a = CountingAlloc::new(HEAP);
    let record = a.record();
    let p = a.calloc(usize::MAX / 2, 4);
    let refused = p.is_null();
    release(&mut a, p);
    assert!(refused, "count * size overflows and must return null");
    assert_eq!(record.get(), Some(Cause::Cap));
}

#[test]
fn the_count_returns_to_zero_when_the_runtime_drops() {
    let a = CountingAlloc::new(HEAP);
    let in_use = a.in_use();
    {
        let rt = Runtime::new_with_alloc(a).expect("a runtime on the counting allocator");
        let ctx = Context::full(&rt).expect("context");
        ctx.with(|ctx| {
            ctx.eval::<(), _>("var keep = []; for (var k = 0; k < 64; k++) keep.push('x'.repeat(1024) + k);").unwrap()
        });
        assert!(in_use.get() > 64 * KIB, "a live runtime's blocks are counted: {}", in_use.get());
    }
    assert_eq!(in_use.get(), 0, "every block is refunded once the runtime is gone");
}
