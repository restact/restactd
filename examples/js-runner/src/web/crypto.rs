//! `crypto.getRandomValues` and `crypto.randomUUID` (restactd#2198). No `crypto.subtle`: nothing here keeps a key.

use super::buffer::{self, Kind};
use super::meter;
use rquickjs::atom::PredefinedAtom;
use rquickjs::function::Opt;
use rquickjs::object::Property;
use rquickjs::{Ctx, Exception, Function, Object, Result, Value};

/// The most bytes one `getRandomValues` call fills.
const MAX_BYTES: usize = 65_536;

/// The `crypto` object, built when a script first reads the name.
pub(crate) fn namespace<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let crypto = Object::new(ctx.clone())?;
    let method = |f: Function<'js>| Property::from(f).writable().configurable().enumerable();
    crypto.prop(
        "getRandomValues",
        method(Function::new(ctx.clone(), get_random_values)?.with_name("getRandomValues")?.with_length(1)?),
    )?;
    crypto.prop("randomUUID", method(Function::new(ctx.clone(), random_uuid)?.with_name("randomUUID")?))?;
    crypto.prop(PredefinedAtom::SymbolToStringTag, Property::from("Crypto").configurable())?;
    Ok(crypto.into_value())
}

fn get_random_values<'js>(ctx: Ctx<'js>, view: Opt<Value<'js>>) -> Result<Value<'js>> {
    let Some(view) = view.0 else { return Err(Exception::throw_type(&ctx, "argument is not an integer typed array")) };
    let kind = buffer::classify(&ctx, &view)?;
    match kind {
        Kind::Typed(t) if t < buffer::FIRST_FLOAT => {}
        Kind::Typed(_) | Kind::DataView => {
            return Err(Exception::throw_dom(&ctx, "TypeMismatchError", "the array is not an integer array"))
        }
        _ => return Err(Exception::throw_type(&ctx, "argument is not an integer typed array")),
    }
    let filled = buffer::with_bytes(&ctx, &view, kind, |bytes| {
        if bytes.len() > MAX_BYTES {
            return Err(Exception::throw_dom(&ctx, "QuotaExceededError", "at most 65536 bytes can be requested"));
        }
        meter::charge(&ctx, bytes.len() / 16 + 1)?;
        if buffer::fill_entropy(bytes) {
            Ok(())
        } else {
            Err(Exception::throw_message(&ctx, "the random source failed"))
        }
    })?;
    // A detached or out-of-bounds view has nothing to fill and is returned as it is.
    let _ = filled;
    Ok(view)
}

fn random_uuid<'js>(ctx: Ctx<'js>) -> Result<Value<'js>> {
    meter::charge(&ctx, 1)?;
    let mut b = [0u8; 16];
    if !buffer::fill_entropy(&mut b) {
        return Err(Exception::throw_message(&ctx, "the random source failed"));
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut s = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
        s.push(char::from_digit(u32::from(byte & 15), 16).unwrap_or('0'));
    }
    buffer::new_string(&ctx, s.as_bytes())
}
