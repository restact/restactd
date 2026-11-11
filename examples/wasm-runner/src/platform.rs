//! The crate's two `unsafe` surfaces that are not the artifact load.
//!
//! 1. Wasmtime's custom-platform C API (`custom-virtual-memory`) for wasm32, where there is no mmap:
//!    "virtual memory" is the allocator. Pulley needs no executable pages and the engine config
//!    (`config.rs`) sets no guard regions or reservations, so `mprotect` has nothing to protect.
//!    Wasm only: natively Wasmtime has real virtual memory and these symbols would shadow it.
//! 2. wit-bindgen's component export glue, whose generated `export_name` attributes need the allow.
// SAFETY: these are the entry points Wasmtime's custom platform calls by name. Each one hands back
// memory from the Rust allocator with the layout the matching free uses, never grows a mapping, and
// keeps its only state (the TLS slot) in a `thread_local!`, so no `static mut` exists. `mprotect` is
// a no-op, which is sound only because `config::engine_config` forces explicit bounds checks and a
// test pins that an out-of-bounds access traps. The `export!` glue is wit-bindgen's generated
// `#[export_name]` shims, which call `Runner::invoke` through the canonical ABI and touch no state
// of ours.
#![allow(unsafe_code)]
#![allow(clippy::missing_safety_doc)]

// The export macro expands to names it expects in the invoking module, so the root is glob-imported.
#[allow(clippy::wildcard_imports)]
use crate::*;

export!(Runner);

#[cfg(target_family = "wasm")]
mod custom_platform {
    use std::alloc::{alloc_zeroed, dealloc, Layout};
    use std::cell::Cell;

    const PAGE: usize = 65536;

    /// The layout of a mapping of `size` bytes; `munmap` rebuilds it from the same size.
    fn layout(size: usize) -> Option<Layout> {
        Layout::from_size_align(size.max(1), PAGE).ok()
    }

    #[no_mangle]
    pub unsafe extern "C" fn wasmtime_mmap_new(size: usize, _prot: u32, ret: &mut *mut u8) -> i32 {
        let Some(l) = layout(size) else { return 1 };
        let p = alloc_zeroed(l);
        if p.is_null() {
            return 1;
        }
        *ret = p;
        0
    }

    /// Zero-fill in place: the caller asks for fresh pages over a range it already owns.
    #[no_mangle]
    pub unsafe extern "C" fn wasmtime_mmap_remap(addr: *mut u8, size: usize, _prot: u32) -> i32 {
        std::ptr::write_bytes(addr, 0, size);
        0
    }

    #[no_mangle]
    pub unsafe extern "C" fn wasmtime_munmap(ptr: *mut u8, size: usize) -> i32 {
        let Some(l) = layout(size) else { return 1 };
        dealloc(ptr, l);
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

    /// No copy-on-write images: a null image tells Wasmtime to copy data segments in.
    #[no_mangle]
    pub unsafe extern "C" fn wasmtime_memory_image_new(_ptr: *const u8, _len: usize, ret: &mut *mut u8) -> i32 {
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
        TLS.with(Cell::get)
    }

    #[no_mangle]
    pub extern "C" fn wasmtime_tls_set(_slot: usize, ptr: *mut u8) {
        TLS.with(|t| t.set(ptr))
    }
}
