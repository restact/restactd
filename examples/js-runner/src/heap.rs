//! The script heap's counting allocator (stub: forwards to `RustAllocator`, counts and refuses
//! nothing). The tests in `heap_alloc_tests.rs` and `heap_code_tests.rs` pin what it must do.
#![allow(dead_code)]

use std::cell::Cell;
use std::rc::Rc;

use rquickjs::allocator::{Allocator, RustAllocator};

/// Why the first allocation of a call was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The count reached the heap cap.
    Cap,
    /// The backing allocator itself returned null (linear memory could not grow).
    Backing,
}

/// The call's first refusal; lasts the runtime's life.
pub(crate) type Record = Rc<Cell<Option<Cause>>>;

pub(crate) struct CountingAlloc {
    inner: RustAllocator,
    heap: usize,
    in_use: Rc<Cell<usize>>,
    record: Record,
}

impl CountingAlloc {
    pub(crate) fn new(heap: usize) -> Self {
        CountingAlloc { inner: RustAllocator, heap, in_use: Rc::new(Cell::new(0)), record: Rc::new(Cell::new(None)) }
    }

    /// The shared record of the first refusal.
    pub(crate) fn record(&self) -> Record {
        self.record.clone()
    }

    /// The shared count of bytes in use (blocks plus their per-block overhead).
    pub(crate) fn in_use(&self) -> Rc<Cell<usize>> {
        self.in_use.clone()
    }
}

unsafe impl Allocator for CountingAlloc {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        self.inner.alloc(size)
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        match count.checked_mul(size) {
            Some(_) => self.inner.calloc(count, size),
            None => std::ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        self.inner.dealloc(ptr)
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        self.inner.realloc(ptr, new_size)
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        RustAllocator::usable_size(ptr)
    }
}
