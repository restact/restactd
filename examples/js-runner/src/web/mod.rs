//! Web globals of the JavaScript runner (restactd#2198): `TextEncoder`, `TextDecoder` and `crypto`. They are native code over the
//! engine's own calls, not script, so a call that never touches a name pays only its install. Everything they allocate for
//! a script is in the script heap (the 24 MiB cap counts it), and their loops charge the interrupt budget (`meter`).

pub(crate) mod buffer;
mod crypto;
pub(crate) mod meter;
mod text;

use rquickjs::{Ctx, Result};

/// Installs every web global. One function, so the way they are installed changes in one place.
pub(crate) fn install<'js>(ctx: &Ctx<'js>) -> Result<()> {
    let g = ctx.globals();
    text::install(ctx, &g)?;
    crypto::install(ctx, &g)
}
