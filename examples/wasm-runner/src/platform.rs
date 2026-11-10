//! Wasmtime's custom-platform C API (feature `custom-virtual-memory`) for a
//! wasm32 host: "virtual memory" is the allocator, since Pulley never needs
//! executable pages and the runner sets no guard regions or reservations.
#![allow(clippy::missing_safety_doc)]

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::cell::Cell;

const PAGE: usize = 65536;

fn layout(size: usize) -> Layout {
    Layout::from_size_align(size.max(1), PAGE).expect("layout")
}

#[no_mangle]
pub unsafe extern "C" fn wasmtime_mmap_new(size: usize, _prot: u32, ret: &mut *mut u8) -> i32 {
    let p = alloc_zeroed(layout(size));
    if p.is_null() {
        return 1;
    }
    *ret = p;
    0
}

#[no_mangle]
pub unsafe extern "C" fn wasmtime_mmap_remap(addr: *mut u8, size: usize, _prot: u32) -> i32 {
    std::ptr::write_bytes(addr, 0, size);
    0
}

#[no_mangle]
pub unsafe extern "C" fn wasmtime_munmap(ptr: *mut u8, size: usize) -> i32 {
    dealloc(ptr, layout(size));
    0
}

#[no_mangle]
pub extern "C" fn wasmtime_mprotect(_ptr: *mut u8, _size: usize, _prot: u32) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn wasmtime_page_size() -> usize {
    PAGE
}

/// No copy-on-write images: `NULL` tells Wasmtime to copy data segments in.
#[no_mangle]
pub unsafe extern "C" fn wasmtime_memory_image_new(
    _ptr: *const u8,
    _len: usize,
    ret: &mut *mut u8,
) -> i32 {
    *ret = std::ptr::null_mut();
    0
}

#[no_mangle]
pub extern "C" fn wasmtime_memory_image_map_at(_image: *mut u8, _addr: *mut u8, _len: usize) -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn wasmtime_memory_image_free(_image: *mut u8) {}

thread_local! {
    static TLS: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
}

#[no_mangle]
pub extern "C" fn wasmtime_tls_get(_slot: usize) -> *mut u8 {
    TLS.with(|t| t.get())
}

#[no_mangle]
pub extern "C" fn wasmtime_tls_set(_slot: usize, ptr: *mut u8) {
    TLS.with(|t| t.set(ptr))
}
