//! `obj-remove-probe` — a test-only verb that drives the `object` capability from a script:
//! the input is one command per line, the output one result line per command. A refused
//! call renders as `ERR:<code>:<message>` and the script goes on, so a test can read the
//! refusal a verb sees. `fail` ends the invocation with a trap-style error.
//!
//!   set <name> <value>                -> ok
//!   get <name>                        -> value | <none>
//!   rm <name>                         -> ok            (object.remove)
//!   setat <path> <name> <value>       -> ok
//!   getat <path> <name>               -> value | <none>
//!   rmat <path> <name>                -> ok            (object.remove-at)
//!   rmatif <path> <name> <expected|-> [compare|-] -> ok (object.remove-at-if; `-` is none)
//!   del                               -> ok            (object.delete)
//!   delat <path>                      -> ok            (object.delete-at)
//!   rmb                               -> ok            (object.remove-bytes)
//!   rmbat <path>                      -> ok            (object.remove-bytes-at)
//!   getb                              -> <none> | bytes:<len>:<content-type>   (object.get-bytes)
//!   getbat <path>                     -> as getb       (object.get-bytes-at)
//!   setb <content-type> <text...>     -> ok            (object.set-bytes)
//!   setbat <path> <content-type> <text...> -> ok       (object.set-bytes-at)
//!   setatif <path> <name> <value> <expected|->  -> ok  (`-` is expected = none)
//!   updat <path> <name> <value>       -> ok            (object.update-at)
//!   updatif <path> <name> <value> <expected|-> [compare] -> ok (object.update-at-if; `-` is expected = none)
//!   shape                             -> props=[..]
//!   fail                              -> the invocation returns an error
//!   trap                              -> the invocation traps
//!   call <route> <input...>           -> the callee's output | ERR:<code>:<message>  (compose.invoke)
//!                                        `;;` in <input> becomes a newline, so one call sends the callee a
//!                                        script of several commands: `call p:v set x 1;;del`
//!   raise <code> <message...>         -> the invocation returns that error (code and message verbatim)
//!
//! It is built from this repo's `wit/` with cargo-component (`scripts/build-examples.sh`),
//! and does not build against a `wit/object.wit` that lacks `remove`, `remove-at`, `remove-at-if`, `delete`,
//! `delete-at`, `remove-bytes`, `remove-bytes-at`, `update-at` and `update-at-if`.
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::{compose, object};
use bindings::{Guest, InvocationError, Payload};

/// The text of a property value of either kind (a string raw, other JSON in canonical form).
fn txt(v: object::PropertyValue) -> String {
    match v {
        object::PropertyValue::Text(s) | object::PropertyValue::Json(s) => s,
    }
}

struct Component;

fn tx(s: &str) -> object::PropertyValue {
    object::PropertyValue::Text(s.to_string())
}

fn line_err(e: object::InvocationError) -> String {
    format!("ERR:{}:{}", e.code, e.message)
}

fn bytes_line(v: Option<(String, Vec<u8>)>) -> String {
    match v {
        Some((ct, b)) => format!("bytes:{}:{ct}", b.len()),
        None => "<none>".to_string(),
    }
}

fn unit(r: Result<(), object::InvocationError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => line_err(e),
    }
}

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let s = String::from_utf8(input)
            .map_err(|_| InvocationError { code: "invalid-input".into(), message: "not UTF-8".into() })?;
        let mut out: Vec<String> = Vec::new();
        for line in s.lines().filter(|l| !l.trim().is_empty()) {
            let w: Vec<&str> = line.split(' ').collect();
            let arg = |i: usize| w.get(i).copied().unwrap_or("");
            let res = match w[0] {
                "set" => unit(object::set(arg(1), &tx(arg(2)))),
                "get" => object::get(arg(1)).map_or_else(|| "<none>".into(), txt),
                "rm" => unit(object::remove(arg(1))),
                "setat" => unit(object::set_at(arg(1), arg(2), &tx(arg(3)))),
                "getat" => object::get_at(arg(1), arg(2)).map_or_else(|| "<none>".into(), txt),
                "rmat" => unit(object::remove_at(arg(1), arg(2))),
                "rmatif" => {
                    let expected = if arg(3) == "-" { None } else { Some(tx(arg(3))) };
                    let compare = w.get(4).copied().filter(|c| *c != "-");
                    unit(object::remove_at_if(arg(1), arg(2), expected.as_ref(), compare))
                }
                "del" => unit(object::delete()),
                "delat" => unit(object::delete_at(arg(1))),
                "rmb" => unit(object::remove_bytes()),
                "rmbat" => unit(object::remove_bytes_at(arg(1))),
                "getb" => bytes_line(object::get_bytes()),
                "getbat" => bytes_line(object::get_bytes_at(arg(1))),
                "setb" => {
                    let text = w.get(2..).map(|r| r.join(" ")).unwrap_or_default();
                    unit(object::set_bytes(arg(1), text.as_bytes()))
                }
                "setbat" => {
                    let text = w.get(3..).map(|r| r.join(" ")).unwrap_or_default();
                    unit(object::set_bytes_at(arg(1), arg(2), text.as_bytes()))
                }
                "setatif" => {
                    let expected = if arg(4) == "-" { None } else { Some(tx(arg(4))) };
                    unit(object::set_at_if(arg(1), arg(2), &tx(arg(3)), expected.as_ref()))
                }
                "updat" => unit(object::update_at(arg(1), arg(2), &tx(arg(3)))),
                "updatif" => {
                    let expected = if arg(4) == "-" { None } else { Some(tx(arg(4))) };
                    unit(object::update_at_if(arg(1), arg(2), &tx(arg(3)), expected.as_ref(), w.get(5).copied()))
                }
                "shape" => format!("props=[{}]", object::shape().properties.join(",")),
                "call" => {
                    let input = w.get(2..).map(|r| r.join(" ")).unwrap_or_default().replace(";;", "\n");
                    match compose::invoke(arg(1), input.as_bytes()) {
                        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                        Err(e) => line_err(e),
                    }
                }
                "raise" => {
                    let message = w.get(2..).map(|r| r.join(" ")).unwrap_or_default();
                    return Err(InvocationError { code: arg(1).into(), message });
                }
                "fail" => return Err(InvocationError { code: "probe-failed".into(), message: "asked to fail".into() }),
                "trap" => std::process::abort(),
                other => format!("ERR:invalid-input:unknown command {other}"),
            };
            out.push(res);
        }
        Ok(out.join("\n").into_bytes())
    }
}

bindings::export!(Component with_types_in bindings);
