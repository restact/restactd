//! `obj-probe-wscope-sdk` — the write-scope conformance probe, on the SDK's `object` feature alone. It imports only
//! the base object ops the write-scope cells send (plus the ambient `identity`), so a server without `event`, `get-bytes`, `query`, `shape` or
//! `path` still takes the upload. The grammar is `obj-probe-sdk`'s:
//!
//!   set <key> <value...>          -> object::set     -> "ok"
//!   get <key>                     -> object::get     -> value | "<none>"
//!   setat <path> <key> <value...> -> object::set_at  -> "ok"
//!   getat <path> <key>            -> object::get_at  -> value | "<none>"
//!   anon                          -> caller::is_anonymous -> "true" | "false" (the ungated `identity` import; the function cell sends it)
use restact_sdk::object::PropertyValue;
use restact_sdk::{caller, export_verb, object, Error, ErrorExt, Payload, Verb};

struct WscopeProbe;

/// The value text of either kind (string text raw, other JSON in canonical form).
fn txt(v: PropertyValue) -> String {
    match v {
        PropertyValue::Text(s) | PropertyValue::Json(s) => s,
    }
}

impl Verb for WscopeProbe {
    fn invoke(input: Payload) -> Result<Payload, Error> {
        let s = String::from_utf8(input).map_err(|_| Error::invalid_input("not UTF-8"))?;
        let mut it = s.splitn(2, ' ');
        let cmd = it.next().unwrap_or("");
        let rest = it.next().unwrap_or("");
        let none = || "<none>".to_string();
        let out = match cmd {
            "set" => {
                let (key, val) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set(key, PropertyValue::Text(val.to_string()))?;
                "ok".to_string()
            }
            "get" => object::get(rest.trim()).map_or_else(none, txt),
            "setat" => {
                let mut p = rest.splitn(3, ' ');
                let (path, key, val) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
                object::set_at(path, key, PropertyValue::Text(val.to_string()))?;
                "ok".to_string()
            }
            "getat" => {
                let (path, key) = rest.split_once(' ').unwrap_or((rest, ""));
                object::get_at(path, key.trim()).map_or_else(none, txt)
            }
            "anon" => caller::is_anonymous().to_string(),
            _ => return Err(Error::invalid_input("commands: set|get|setat|getat|anon")),
        };
        Ok(out.into_bytes())
    }
}

export_verb!(WscopeProbe);
