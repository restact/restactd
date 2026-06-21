//! `obj-probe` — a test/diagnostic verb exercising the object-data capability
//! (ADR-0023) and its interplay with composition. A small command language over
//! the input payload:
//!
//!   set <key> <value...>   -> object::set(key, value)        -> "ok"
//!   get <key>              -> object::get(key)                -> value | "<none>"
//!   getat <path> <key>     -> object::get-at(path, key)       -> value | "<none>"
//!   call <route> <rest...> -> compose::invoke(route, rest)    -> callee output
//!
//! The `call` form lets a test compose two object-mutating verbs to prove the
//! component data path never deadlocks (no store lock is held across a nested
//! invocation).
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::compose;
use bindings::rest_act::plugin::object;
use bindings::{Guest, InvocationError, Payload};

struct Component;

fn err(code: &str, msg: &str) -> InvocationError {
    InvocationError { code: code.to_string(), message: msg.to_string() }
}

/// Render an object-shape (ADR-0033) into a deterministic, test-assertable line.
fn fmt_shape(s: &object::ObjectShape) -> String {
    format!(
        "props=[{}] children=[{}] verbs=[{}]",
        s.properties.join(","),
        s.children.join(","),
        s.verbs.join(",")
    )
}

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let s = String::from_utf8(input).map_err(|_| err("invalid-input", "not UTF-8"))?;
        let mut it = s.splitn(2, ' ');
        let cmd = it.next().unwrap_or("");
        let rest = it.next().unwrap_or("");
        match cmd {
            "set" => {
                let mut p = rest.splitn(2, ' ');
                let key = p.next().unwrap_or("");
                let val = p.next().unwrap_or("");
                object::set(key, val).map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            "get" => Ok(object::get(rest.trim()).unwrap_or_else(|| "<none>".into()).into_bytes()),
            "getat" => {
                let mut p = rest.splitn(2, ' ');
                let path = p.next().unwrap_or("");
                let key = p.next().unwrap_or("").trim();
                Ok(object::get_at(path, key).unwrap_or_else(|| "<none>".into()).into_bytes())
            }
            // ADR-0033: write a property on ANOTHER object by path (cross-object
            // write-policy intersection). `setat <path> <key> <value...>`.
            "setat" => {
                let mut p = rest.splitn(3, ' ');
                let path = p.next().unwrap_or("");
                let key = p.next().unwrap_or("");
                let val = p.next().unwrap_or("");
                object::set_at(path, key, val)
                    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            // ADR-0033: the bound object's shape (properties + children + verbs).
            "shape" => Ok(fmt_shape(&object::shape()).into_bytes()),
            // ADR-0033: another object's shape by path. `shapeat <path>`.
            "shapeat" => Ok(fmt_shape(&object::shape_at(rest.trim())).into_bytes()),
            // ADR-0053: read the bound object's BINARY value via `object::get-bytes`.
            // Renders a deterministic, test-assertable line `type=<ct> len=<n>`.
            "bytes" => Ok(match object::get_bytes() {
                Some((ct, b)) => format!("type={} len={}", ct, b.len()).into_bytes(),
                None => b"<none>".to_vec(),
            }),
            // ADR-0053: another object's binary value by path. `bytesat <path>`.
            "bytesat" => Ok(match object::get_bytes_at(rest.trim()) {
                Some((ct, b)) => format!("type={} len={}", ct, b.len()).into_bytes(),
                None => b"<none>".to_vec(),
            }),
            "call" => {
                let mut p = rest.splitn(2, ' ');
                let route = p.next().unwrap_or("");
                let sub = p.next().unwrap_or("");
                let out = compose::invoke(route, sub.as_bytes())
                    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(out)
            }
            _ => Err(err(
                "invalid-input",
                "commands: set|get|getat|setat|shape|shapeat|bytes|bytesat|call",
            )),
        }
    }
}

bindings::export!(Component with_types_in bindings);
