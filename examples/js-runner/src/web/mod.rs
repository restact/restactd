//! Web globals of the JavaScript runner (restactd#2198): `TextEncoder`, `TextDecoder` and `crypto`. They are native code over the
//! engine's own calls, not script, and each name is a lazy global: the engine builds it on the first read, so a call that
//! never touches a name pays only the define. Everything they allocate for a script is in the script heap (the 24 MiB cap
//! counts it), and their loops charge the interrupt budget (`meter`).

pub(crate) mod buffer;
mod clone;
mod crypto;
pub(crate) mod meter;
mod misc;
mod text;
mod url;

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

/// Builds one global's value. It allocates and runs no script; a refused allocation comes back as the engine's exception.
type Init = for<'js> fn(&Ctx<'js>) -> Result<Value<'js>>;

/// One web global: the registry `install` walks, so a name is added in one place.
struct Lazy {
    name: &'static CStr,
    init: Init,
}

/// The attributes of a WebIDL interface object or namespace, and of the engine's own builtins: writable, configurable, not
/// enumerable.
const FLAGS: c_int = (qjs::JS_PROP_WRITABLE | qjs::JS_PROP_CONFIGURABLE) as c_int;

static GLOBALS: [Lazy; 5] = [
    Lazy { name: c"TextEncoder", init: text::encoder },
    Lazy { name: c"TextDecoder", init: text::decoder },
    Lazy { name: c"crypto", init: crypto::namespace },
    Lazy { name: c"URL", init: url::url },
    Lazy { name: c"URLSearchParams", init: url::params },
];

/// The names that follow the first three in the registry: the clone function and the two small globals.
static MORE_GLOBALS: [Lazy; 3] = [
    Lazy { name: c"structuredClone", init: clone::function },
    Lazy { name: c"navigator", init: misc::navigator },
    Lazy { name: c"reportError", init: misc::report_error },
];

#[cfg(test)]
thread_local! {
    /// How many web globals this thread's engine has built, for the cell that proves a name nobody reads is never built.
    static BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The number of web globals built so far on this thread.
#[cfg(test)]
pub(crate) fn built() -> usize {
    BUILT.with(std::cell::Cell::get)
}

/// The engine's callback for a lazy global: `opaque` is the registry entry `install` passed.
extern "C" fn materialize(raw: *mut qjs::JSContext, opaque: *mut c_void) -> qjs::JSValue {
    let Some(raw) = NonNull::new(raw) else { return qjs::JS_EXCEPTION };
    // SAFETY: `opaque` is a reference to an entry of the static registry, which lives for the process.
    let lazy = unsafe { &*opaque.cast::<Lazy>() };
    // SAFETY: the engine calls this inside the runtime's lock with its live context; the handle is released on drop.
    let ctx = unsafe { Ctx::from_raw(raw) };
    #[cfg(test)]
    BUILT.with(|b| b.set(b.get() + 1));
    match (lazy.init)(&ctx) {
        Ok(v) => buffer::into_raw(&ctx, v),
        Err(Error::Exception) => qjs::JS_EXCEPTION,
        Err(e) => {
            let _ = rquickjs::Exception::throw_message(&ctx, &e.to_string());
            qjs::JS_EXCEPTION
        }
    }
}

/// Defines every web global as a lazy global. One function, so the way they are installed changes in one place.
pub(crate) fn install(ctx: &Ctx<'_>) -> Result<()> {
    for lazy in GLOBALS.iter().chain(&MORE_GLOBALS) {
        let opaque = std::ptr::from_ref(lazy).cast_mut().cast::<c_void>();
        // SAFETY: the context is live, the name is NUL-terminated, and the registry entry outlives the runtime.
        let rc = unsafe { JS_DefineLazyGlobal(ctx.as_raw().as_ptr(), lazy.name.as_ptr(), materialize, opaque, FLAGS) };
        if rc != 0 {
            return Err(Error::Exception);
        }
    }
    // `self` is the global object itself, replaceable like `globalThis`.
    let global = ctx.globals();
    global.prop("self", rquickjs::object::Property::from(global.clone()).writable().configurable())?;
    Ok(())
}
