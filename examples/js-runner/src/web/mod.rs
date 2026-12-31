//! Web globals of the JavaScript runner (restactd#2198): `TextEncoder`, `TextDecoder`, `URL`, `URLSearchParams`, `crypto`,
//! `structuredClone`, `navigator`, `reportError` and `self`. They are native code over the
//! engine's own calls, not script, and each name but `self` is a lazy global: the engine builds it on the first read, so a call that
//! never touches a name pays only the define. Everything they allocate for a script is in the script heap (the 24 MiB cap
//! counts it), and their loops charge the interrupt budget (`meter`).

pub(crate) mod buffer;
mod clone;
mod crypto;
pub(crate) mod meter;
mod misc;
mod text;
mod url;

use crate::lazy::{self, Lazy};
use rquickjs::{qjs, Ctx, Result};
use std::ffi::c_int;

/// The attributes of a WebIDL interface object or namespace, and of the engine's own builtins: writable, configurable, not
/// enumerable.
const FLAGS: c_int = (qjs::JS_PROP_WRITABLE | qjs::JS_PROP_CONFIGURABLE) as c_int;

static GLOBALS: [Lazy; 8] = [
    Lazy { name: c"TextEncoder", init: text::encoder },
    Lazy { name: c"TextDecoder", init: text::decoder },
    Lazy { name: c"crypto", init: crypto::namespace },
    Lazy { name: c"URL", init: url::url },
    Lazy { name: c"URLSearchParams", init: url::params },
    Lazy { name: c"structuredClone", init: clone::function },
    Lazy { name: c"navigator", init: misc::navigator },
    Lazy { name: c"reportError", init: misc::report_error },
];

/// The number of web globals built on this thread since the last call.
#[cfg(test)]
pub(crate) fn take_built() -> usize {
    lazy::take_built().iter().filter(|n| GLOBALS.iter().any(|g| g.name.to_str() == Ok(**n))).count()
}

/// Defines every web global as a lazy global; `self` is not lazy and is defined here itself.
pub(crate) fn install(ctx: &Ctx<'_>) -> Result<()> {
    lazy::define(ctx, &GLOBALS, FLAGS)?;
    // `self` is the global object itself, replaceable like `globalThis`.
    let global = ctx.globals();
    global.prop("self", rquickjs::object::Property::from(global.clone()).writable().configurable())?;
    Ok(())
}
