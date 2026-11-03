//! `obj-probe-sdk` — `examples/obj-probe` re-authored with `restact-sdk` on the `object` and
//! `event` features, plus the ambient `identity` capability. A small command language over the
//! input payload:
//!
//!   set <key> <value...>          -> object::set                 -> "ok"
//!   get <key>                     -> object::get                 -> value | "<none>"
//!   setat <path> <key> <value...> -> object::set_at              -> "ok"
//!   getat <path> <key>            -> object::get_at              -> value | "<none>"
//!   shape                         -> object::shape               -> "props=[..] children=[..] verbs=[..]"
//!   path                          -> object::path                -> concrete path | "<none>"
//!   bytes                         -> object::get_bytes           -> "type=<ct> len=<n>" | "<none>"
//!   query <prefix>                -> object::query (one page)    -> comma-joined paths
//!   whoami | anon | roles | groups -> caller::*                  -> the caller's identity
//!   publish <topic> <name> <data> -> event::publish              -> "ok"
use restact_sdk::object::PropertyValue;
use restact_sdk::{caller, export_verb, object, publish, Error, ErrorExt, Payload, Verb};

struct ObjProbe;

fn bad_command() -> Error {
    Error::invalid_input(
        "commands: set|get|setat|getat|shape|path|bytes|query|whoami|anon|roles|groups|publish",
    )
}

/// The value text of either kind (string text raw, other JSON in canonical form).
fn txt(v: PropertyValue) -> String {
    match v {
        PropertyValue::Text(s) | PropertyValue::Json(s) => s,
    }
}

impl Verb for ObjProbe {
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
            "shape" => {
                let s = object::shape();
                format!(
                    "props=[{}] children=[{}] verbs=[{}]",
                    s.properties.join(","),
                    s.children.join(","),
                    s.verbs.join(",")
                )
            }
            "path" => object::path().unwrap_or_else(none),
            "bytes" => match object::get_bytes() {
                Some((ct, b)) => format!("type={} len={}", ct, b.len()),
                None => none(),
            },
            "query" => {
                let page = object::query(rest.trim(), None, false, None, 50, None);
                page.objects.iter().map(|o| o.path.clone()).collect::<Vec<_>>().join(",")
            }
            "whoami" => caller::subject().unwrap_or_else(|| "anonymous".to_string()),
            "anon" => caller::is_anonymous().to_string(),
            "roles" => caller::roles().join(","),
            "groups" => caller::groups().join(","),
            "publish" => {
                let mut p = rest.splitn(3, ' ');
                let (topic, name, data) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
                publish(topic, name, data)?;
                "ok".to_string()
            }
            _ => return Err(bad_command()),
        };
        Ok(out.into_bytes())
    }
}

export_verb!(ObjProbe);
