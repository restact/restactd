//! Lazy globals: the engine builds a global's value on the first read, so a call that never touches a name pays only the define.

use crate::web::buffer::into_raw;
use rquickjs::{qjs, Ctx, Error, Result, Value};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::NonNull;

extern "C" {
    /// Defined by the vendored QuickJS (patch 0121), declared in no header: an autoinit property on the global object whose
    /// `init` runs once, on the first read, assignment or descriptor query. `flags` are `JS_PROP_*` bits.
    fn JS_DefineLazyGlobal(
        ctx: *mut qjs::JSContext,
        name: *const c_char,
        init: extern "C" fn(*mut qjs::JSContext, *mut c_void) -> qjs::JSValue,
        opaque: *mut c_void,
        flags: c_int,
    ) -> c_int;
}

/// Builds one global's value. It runs after script code, so it allocates, runs no script and reads nothing a script can replace;
/// a refused allocation comes back as the engine's exception.
pub(crate) type Init = for<'js> fn(&Ctx<'js>) -> Result<Value<'js>>;

/// One lazy global: an entry of a registry that [`define`] walks.
pub(crate) struct Lazy {
    pub(crate) name: &'static CStr,
    pub(crate) init: Init,
}

#[cfg(test)]
thread_local! {
    /// The lazy globals this thread's engine has built, for the cells that prove a name nobody reads is never built.
    static BUILT: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The names built on this thread since the last call, in the order they were built.
#[cfg(test)]
pub(crate) fn take_built() -> Vec<&'static str> {
    BUILT.with(|b| std::mem::take(&mut *b.borrow_mut()))
}

/// The engine's callback for a lazy global: `opaque` is the registry entry [`define`] passed.
extern "C" fn materialize(raw: *mut qjs::JSContext, opaque: *mut c_void) -> qjs::JSValue {
    let Some(raw) = NonNull::new(raw) else { return qjs::JS_EXCEPTION };
    // SAFETY: `opaque` is a reference to an entry of the static registry, which lives for the process.
    let lazy = unsafe { &*opaque.cast::<Lazy>() };
    // SAFETY: the engine calls this inside the runtime's lock with its live context; the handle is released on drop.
    let ctx = unsafe { Ctx::from_raw(raw) };
    #[cfg(test)]
    BUILT.with(|b| b.borrow_mut().push(lazy.name.to_str().unwrap()));
    match (lazy.init)(&ctx) {
        Ok(v) => into_raw(&ctx, v),
        Err(Error::Exception) => qjs::JS_EXCEPTION,
        Err(e) => {
            let _ = rquickjs::Exception::throw_message(&ctx, &e.to_string());
            qjs::JS_EXCEPTION
        }
    }
}

/// Defines every entry of `globals` on the global object, in order. `flags` are the `JS_PROP_*` attributes of each.
pub(crate) fn define(ctx: &Ctx<'_>, globals: &'static [Lazy], flags: c_int) -> Result<()> {
    for lazy in globals {
        let opaque = std::ptr::from_ref(lazy).cast_mut().cast::<c_void>();
        // SAFETY: the context is live, the name is NUL-terminated, and the registry entry outlives the runtime.
        let rc = unsafe { JS_DefineLazyGlobal(ctx.as_raw().as_ptr(), lazy.name.as_ptr(), materialize, opaque, flags) };
        if rc != 0 {
            return Err(Error::Exception);
        }
    }
    Ok(())
}
