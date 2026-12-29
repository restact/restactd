//! `navigator` and `reportError` (restactd#2198): two small web globals that reach nothing the script could not reach. `self` is
//! installed by `web::install`.

use crate::{live, log, push_bounded, LogLevel};
use rquickjs::atom::PredefinedAtom;
use rquickjs::convert::Coerced;
use rquickjs::function::Opt;
use rquickjs::object::Property;
use rquickjs::{Ctx, Error, FromJs, Function, Object, Result, Value};

use super::buffer;

/// The one thing `navigator` says: what the runtime is called. No hardware, locale or capability probes.
const USER_AGENT: &str = "restactd";

/// What `reportError` writes for a value it cannot format.
const UNFORMATTABLE: &str = "reportError: value could not be formatted";

/// The `navigator` object, built when a script first reads the name.
pub(crate) fn navigator<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    let nav = Object::new(ctx.clone())?;
    nav.prop("userAgent", Property::from(USER_AGENT).enumerable().configurable())?;
    nav.prop(PredefinedAtom::SymbolToStringTag, Property::from("Navigator").configurable())?;
    Ok(nav.into_value())
}

/// The `reportError` function, built when a script first reads the name.
pub(crate) fn report_error<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
    Ok(Function::new(ctx.clone(), report)?.with_name("reportError")?.with_length(1)?.into_value())
}

/// Writes the value at error level through the same bounded line as `console.error`, and never throws: a value that cannot be
/// formatted is replaced by fixed text. No event is dispatched, there being no global error handler to tell.
fn report<'js>(ctx: Ctx<'js>, value: Opt<Value<'js>>) -> Result<()> {
    let value = value.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    let text = match text_of(&ctx, value) {
        Ok(t) => t,
        Err(Error::Exception) => {
            // A throw from the script's own formatting is reported as fixed text; a stop of the call goes on.
            buffer::clear_unless_stop(&ctx)?;
            UNFORMATTABLE.to_string()
        }
        Err(e) => return Err(e),
    };
    live(&ctx)?;
    let mut line = String::new();
    push_bounded(&mut line, 0, &text);
    log(LogLevel::Error, &line);
    Ok(())
}

/// The text `console.error` writes, except that an error is formatted from its own `name` and `message` and not through
/// `Error.prototype.toString`, which a script can replace.
fn text_of<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> Result<String> {
    let Some(obj) = v.as_object().filter(|_| v.is_error()) else { return crate::log_text(ctx, v) };
    let name: Value = obj.get("name")?;
    let message: Value = obj.get("message")?;
    let part = |v: Value<'js>, default: &str| -> Result<String> {
        if v.is_undefined() {
            Ok(default.to_string())
        } else {
            Ok(Coerced::<String>::from_js(ctx, v)?.0)
        }
    };
    let (name, message) = (part(name, "Error")?, part(message, "")?);
    let head = if name.is_empty() {
        message
    } else if message.is_empty() {
        name
    } else {
        format!("{name}: {message}")
    };
    let stack: Value = obj.get("stack")?;
    Ok(match stack.as_string().map(|s| s.to_string()).transpose()? {
        Some(st) if !st.trim().is_empty() => format!("{head}\n{}", st.trim_end()),
        _ => head,
    })
}
