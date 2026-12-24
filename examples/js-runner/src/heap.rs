//! The script heap's counting allocator (ADR-0171). QuickJS checks its own `malloc_limit` before
//! it reaches any allocator and clears its out-of-memory state as it throws, so a refusal there
//! leaves no record. This allocator owns the cap instead: it refuses an allocation that would pass
//! it and remembers the call's first refusal, so the runner can tell exhaustion from a script that
//! merely throws the engine's text.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rquickjs::allocator::{Allocator, RustAllocator};

/// Per-block overhead QuickJS's own `malloc_size` accounting adds; counting it keeps native and
/// wasm builds agreeing on when the cap is reached.
const BLOCK_OVERHEAD: usize = 8;

/// Why the first allocation of a call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The count reached the heap cap.
    Cap,
    /// The backing allocator itself returned null (linear memory could not grow).
    Backing,
}

/// The call's first refusal; lasts the runtime's life, and script cannot reach it.
pub(crate) type Record = Rc<Cell<Option<Cause>>>;

pub(crate) struct CountingAlloc {
    inner: RustAllocator,
    heap: Rc<Cell<usize>>,
    in_use: Rc<Cell<usize>>,
    record: Record,
}

/// What a block of `size` requested bytes is charged: the size `RustAllocator` rounds it to, plus
/// the overhead. `None` when the sum does not fit a `usize`.
fn charge(size: usize) -> Option<usize> {
    size.checked_add(7)?.checked_div(8)?.checked_mul(8)?.checked_add(BLOCK_OVERHEAD)
}

/// The cap and the in-use count of a runtime's counting allocator.
type Gauge = (Rc<Cell<usize>>, Rc<Cell<usize>>);

thread_local! {
    /// The cap and the in-use count of the runtime this thread is running, for `Charge`. `CountingAlloc::register` replaces them at
    /// each runtime's creation; the runner serves one call per runtime.
    static GAUGE: RefCell<Option<Gauge>> = const { RefCell::new(None) };
}

/// A hold on the script heap for memory Rust keeps on a script's behalf (scratch a call fills, a copy of its input). It adds a
/// phantom count to the allocator's in-use total for its life and allocates nothing, so the cap counts what a script can make
/// Rust hold. Taking one that would pass the cap fails here; the caller then lets the engine refuse the same bytes
/// (`web::meter::hold`), which ends the call the way every engine allocation does.
pub(crate) struct Charge(usize);

impl Charge {
    /// `None` when `bytes` more would pass the cap.
    pub(crate) fn try_new(bytes: usize) -> Option<Charge> {
        let need = charge(bytes)?;
        GAUGE.with(|g| match g.borrow().as_ref() {
            Some((heap, in_use)) => {
                let total = in_use.get().checked_add(need).filter(|t| *t <= heap.get())?;
                in_use.set(total);
                Some(Charge(need))
            }
            None => Some(Charge(0)),
        })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        GAUGE.with(|g| {
            if let Some((_, in_use)) = g.borrow().as_ref() {
                in_use.set(in_use.get().saturating_sub(self.0));
            }
        });
    }
}

impl CountingAlloc {
    pub(crate) fn new(heap: usize) -> Self {
        CountingAlloc {
            inner: RustAllocator,
            heap: Rc::new(Cell::new(heap)),
            in_use: Rc::new(Cell::new(0)),
            record: Rc::new(Cell::new(None)),
        }
    }

    /// An allocator that refuses nothing until its cap is set through `cap()`. rquickjs
    /// dereferences the runtime pointer before checking it, so refusing the runtime's own block
    /// at creation would crash instead of failing.
    pub(crate) fn deferred() -> Self {
        Self::new(usize::MAX)
    }

    /// Makes this allocator the one `Charge` counts against on this thread.
    pub(crate) fn register(&self) {
        GAUGE.with(|g| *g.borrow_mut() = Some((self.heap.clone(), self.in_use.clone())));
    }

    /// The shared cap, in bytes; setting it arms (or moves) the limit.
    pub(crate) fn cap(&self) -> Rc<Cell<usize>> {
        self.heap.clone()
    }

    /// The shared record of the first refusal.
    pub(crate) fn record(&self) -> Record {
        self.record.clone()
    }

    /// The shared count of bytes in use (blocks plus their per-block overhead).
    #[cfg(test)]
    pub(crate) fn in_use(&self) -> Rc<Cell<usize>> {
        self.in_use.clone()
    }

    fn refuse(&self, cause: Cause) -> *mut u8 {
        if self.record.get().is_none() {
            self.record.set(Some(cause));
        }
        std::ptr::null_mut()
    }

    /// Whether `extra` more bytes fit under the cap.
    fn fits(&self, extra: usize) -> bool {
        self.in_use.get().checked_add(extra).is_some_and(|total| total <= self.heap.get())
    }

    fn add(&self, n: usize) {
        self.in_use.set(self.in_use.get().saturating_add(n));
    }

    fn sub(&self, n: usize) {
        self.in_use.set(self.in_use.get().saturating_sub(n));
    }
}

// SAFETY: every method either returns null or a block `RustAllocator` produced, which meets the
// trait's size and alignment contract. A refusal never touches the caller's block (`realloc` keeps
// the old one valid), and `usable_size` is `RustAllocator`'s own header read. `Rc`/`Cell` are sound
// because the runner is single-threaded: rquickjs's features stay exactly `std`, never `parallel`.
unsafe impl Allocator for CountingAlloc {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        let Some(need) = charge(size) else { return self.refuse(Cause::Cap) };
        if !self.fits(need) {
            return self.refuse(Cause::Cap);
        }
        let p = self.inner.alloc(size);
        if p.is_null() {
            return self.refuse(Cause::Backing);
        }
        self.add(need);
        p
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        if count == 0 || size == 0 {
            // `RustAllocator` answers a zero-size request with null; that is not a refusal.
            return self.inner.calloc(count, size);
        }
        // `RustAllocator::calloc` panics on overflow, so the product is checked first.
        let Some(need) = count.checked_mul(size).and_then(charge) else { return self.refuse(Cause::Cap) };
        if !self.fits(need) {
            return self.refuse(Cause::Cap);
        }
        let p = self.inner.calloc(count, size);
        if p.is_null() {
            return self.refuse(Cause::Backing);
        }
        self.add(need);
        p
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        // SAFETY: the caller passes a block this allocator handed out, so its header is readable.
        let held = unsafe { RustAllocator::usable_size(ptr) } + BLOCK_OVERHEAD;
        // SAFETY: same block, freed once.
        unsafe { self.inner.dealloc(ptr) };
        self.sub(held);
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            return self.alloc(new_size);
        }
        // SAFETY: the caller passes a block this allocator handed out, so its header is readable.
        let old = unsafe { RustAllocator::usable_size(ptr) } + BLOCK_OVERHEAD;
        let Some(new) = charge(new_size) else { return self.refuse(Cause::Cap) };
        // Only growth is checked: a shrink always passes and refunds. A refused grow leaves `ptr`
        // untouched, as the trait requires.
        if new > old && !self.fits(new - old) {
            return self.refuse(Cause::Cap);
        }
        // SAFETY: `ptr` is a live block of this allocator; on null it stays valid and is returned
        // to the caller's care unchanged.
        let p = unsafe { self.inner.realloc(ptr, new_size) };
        if p.is_null() {
            return self.refuse(Cause::Backing);
        }
        self.sub(old);
        self.add(new);
        p
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        // SAFETY: the caller passes a block this allocator handed out.
        unsafe { RustAllocator::usable_size(ptr) }
    }
}
