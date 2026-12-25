//! `obj-probe` — a test/diagnostic verb exercising the object-data capability
//! (ADR-0023) and its interplay with composition. A small command language over
//! the input payload:
//!
//!   set <key> <value...>   -> object::set(key, value)        -> "ok"
//!   get <key>              -> object::get(key)                -> value | "<none>"
//!   getat <path> <key>     -> object::get-at(path, key)       -> value | "<none>"
//!   setj <key> <json>      -> object::set(key, json(<json>))  -> "ok"   (typed values, ADR-0136)
//!   setatj <path> <key> <json>  -> object::set-at(.., json(<json>))
//!   gett <key>             -> "text:<s>" | "json:<canonical>" | "<none>"
//!   getatt <path> <key>    -> get-at, rendered the same way
//!   cas <path> <key> <new-json> <exp>  -> set-at-if(.., json(<new-json>), <exp>), <exp> = - | t:<text> | j:<json>
//!   qry <prefix> <order_by|-> <desc 0|1> <limit> -> one line per row "<path> ov=<kind>:<text> <k>=<kind>:<text>,.."
//!   setsubject <key>       -> object::set-subject(key)        -> "ok"   (ADR-0173)
//!   setsubjectat <path> <key> -> object::set-subject-at(path, key) -> "ok"
//!   call <route> <rest...> -> compose::invoke(route, rest)    -> callee output
//!   call-catch <route> <rest...> -> as `call`, but a callee error is `ERR:<code>:<message>` and the run goes on
//!
//! Binary writes (#227, `object-binary-write`). A `<ct>` is percent-decoded (`%01` is U+0001) and
//! `-` is the empty string:
//!   setbytes <ct> <text...>            -> object::set-bytes(ct, text)            -> "ok"
//!   setbytesat <path> <ct> <text...>   -> object::set-bytes-at(path, ct, text)   -> "ok"  (path percent-decoded)
//!   setbytesn <ct> <n>                 -> set-bytes of n bytes of 0xAB  -> "ok"
//!   setbytes-trap <ct> <text...>       -> set-bytes, THEN the invocation fails (code `probe-trap`)
//!   setbytesat-trap <path> <ct> <text...> -> set-bytes-at, THEN the invocation fails
//!   setbytes-spin <ct> <text...>       -> set-bytes, THEN spin until the host kills the invocation (#722)
//!   rmbytesat <path>                   -> object::remove-bytes-at(path)    -> "ok"
//!   delat <path>                       -> object::delete-at(path)          -> "ok"
//!   trap                               -> the invocation fails (code `probe-trap`)
//!   <JSON object payload>              -> a lifecycle hook (#722): runs the bound object's `hook-ops`
//!                                        property as a `multi` script, `;;` separating the lines
//!   bytestext / bytesattext <path>     -> `type=<ct> text=<utf-8, lossy>` | "<none>"
//!   multi\n<cmd>\n<cmd>...             -> each line as its own command, in one invocation; a refused
//!                                        line renders `ERR:<code>:<message>` and the run goes on,
//!                                        a `probe-trap` ends the invocation with that error
//!
//! The `call` form lets a test compose two object-mutating verbs to prove the
//! component data path never deadlocks (no store lock is held across a nested
//! invocation).
#[rustfmt::skip]
#[allow(warnings)]
mod bindings;

use bindings::rest_act::plugin::compose;
use bindings::rest_act::plugin::object;
use bindings::{Guest, InvocationError, Payload};

struct Component;

fn kt(v: &object::PropertyValue) -> String {
    match v {
        object::PropertyValue::Text(s) => format!("text:{s}"),
        object::PropertyValue::Json(s) => format!("json:{s}"),
    }
}

fn kt_opt(v: Option<object::PropertyValue>) -> String {
    v.map_or_else(|| "<none>".into(), |v| kt(&v))
}

fn txt(v: object::PropertyValue) -> String {
    match v {
        object::PropertyValue::Text(s) | object::PropertyValue::Json(s) => s,
    }
}

fn js(s: &str) -> object::PropertyValue {
    object::PropertyValue::Json(s.to_string())
}

fn err(code: &str, msg: &str) -> InvocationError {
    InvocationError { code: code.to_string(), message: msg.to_string() }
}

/// Render an object-shape (ADR-0033) into a deterministic, test-assertable line.
fn fmt_shape(s: &object::ObjectShape) -> String {
    format!("props=[{}] children=[{}] verbs=[{}]", s.properties.join(","), s.children.join(","), s.verbs.join(","))
}

/// A content type argument: `-` is empty; otherwise as [`pct`].
fn ct_arg(s: &str) -> String {
    if s == "-" {
        return String::new();
    }
    pct(s)
}

/// Percent-decode: `%XX` is a byte (so a test can name U+0000 or U+0001 in a path or a type).
fn pct(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 3 <= b.len() && s.is_char_boundary(i + 1) && s.is_char_boundary(i + 3) {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn trap() -> InvocationError {
    err("probe-trap", "asked to trap")
}

fn render_bytes(v: Option<(String, Vec<u8>)>) -> Vec<u8> {
    match v {
        Some((ct, b)) => format!("type={} text={}", ct, String::from_utf8_lossy(&b)).into_bytes(),
        None => b"<none>".to_vec(),
    }
}

fn rethrow(e: object::InvocationError) -> InvocationError {
    InvocationError { code: e.code, message: e.message }
}

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let s = String::from_utf8(input).map_err(|_| err("invalid-input", "not UTF-8"))?;
        if s.starts_with('{') {
            let ops = object::get("hook-ops").map(txt).unwrap_or_default();
            if ops.is_empty() {
                return Ok(b"ok".to_vec());
            }
            return Self::invoke(format!("multi\n{}", ops.replace(";;", "\n")).into_bytes());
        }
        let mut it = s.splitn(2, ' ');
        let cmd = it.next().unwrap_or("");
        let rest = it.next().unwrap_or("");
        if let Some(body) = s.strip_prefix("multi\n") {
            let mut out: Vec<String> = Vec::new();
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                match Self::invoke(line.as_bytes().to_vec()) {
                    Ok(o) => out.push(String::from_utf8_lossy(&o).into_owned()),
                    Err(e) if e.code == "probe-trap" => return Err(e),
                    Err(e) => out.push(format!("ERR:{}:{}", e.code, e.message)),
                }
            }
            return Ok(out.join("\n").into_bytes());
        }
        match cmd {
            "setbytes" | "setbytes-trap" => {
                let (ct, text) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set_bytes(&ct_arg(ct), text.as_bytes()).map_err(rethrow)?;
                if cmd == "setbytes-trap" {
                    return Err(trap());
                }
                Ok(b"ok".to_vec())
            }
            "setbytesat" | "setbytesat-trap" => {
                let mut p = rest.splitn(3, ' ');
                let (path, ct, text) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
                object::set_bytes_at(&pct(path), &ct_arg(ct), text.as_bytes()).map_err(rethrow)?;
                if cmd == "setbytesat-trap" {
                    return Err(trap());
                }
                Ok(b"ok".to_vec())
            }
            "setbytes-spin" => {
                let (ct, text) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set_bytes(&ct_arg(ct), text.as_bytes()).map_err(rethrow)?;
                loop {
                    std::hint::spin_loop();
                }
            }
            "setbytesn" => {
                let (ct, n) = rest.split_once(' ').unwrap_or((rest, "0"));
                let n: usize = n.trim().parse().map_err(|_| err("invalid-input", "setbytesn <ct> <n>"))?;
                let data: Vec<u8> = vec![0xAB; n];
                object::set_bytes(&ct_arg(ct), &data).map_err(rethrow)?;
                Ok(b"ok".to_vec())
            }
            "trap" => Err(trap()),
            "setsubject" => {
                object::set_subject(rest.trim()).map_err(rethrow)?;
                Ok(b"ok".to_vec())
            }
            "setsubjectat" => {
                let (path, key) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set_subject_at(path, key.trim()).map_err(rethrow)?;
                Ok(b"ok".to_vec())
            }
            "bytestext" => Ok(render_bytes(object::get_bytes())),
            "bytesattext" => Ok(render_bytes(object::get_bytes_at(rest.trim()))),
            "set" => {
                let mut p = rest.splitn(2, ' ');
                let key = p.next().unwrap_or("");
                let val = p.next().unwrap_or("");
                object::set(key, &object::PropertyValue::Text(val.to_string())).map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            "get" => Ok(object::get(rest.trim()).map_or_else(|| "<none>".into(), txt).into_bytes()),
            "getat" => {
                let mut p = rest.splitn(2, ' ');
                let path = p.next().unwrap_or("");
                let key = p.next().unwrap_or("").trim();
                Ok(object::get_at(path, key).map_or_else(|| "<none>".into(), txt).into_bytes())
            }
            // ADR-0033: write a property on ANOTHER object by path (cross-object
            // write-policy intersection). `setat <path> <key> <value...>`.
            "setat" => {
                let mut p = rest.splitn(3, ' ');
                let path = p.next().unwrap_or("");
                let key = p.next().unwrap_or("");
                let val = p.next().unwrap_or("");
                object::set_at(path, key, &object::PropertyValue::Text(val.to_string()))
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
            "setj" => {
                let (key, val) = rest.split_once(' ').unwrap_or((rest, ""));
                object::set(key, &js(val)).map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            "setatj" => {
                let mut p = rest.splitn(3, ' ');
                let path = p.next().unwrap_or("");
                let key = p.next().unwrap_or("");
                let val = p.next().unwrap_or("");
                object::set_at(path, key, &js(val)).map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            "gett" => Ok(kt_opt(object::get(rest.trim())).into_bytes()),
            "getatt" => {
                let (path, key) = rest.split_once(' ').unwrap_or((rest, ""));
                Ok(kt_opt(object::get_at(path, key.trim())).into_bytes())
            }
            "cas" => {
                let mut p = rest.splitn(4, ' ');
                let (path, key, new, exp) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or("").trim());
                let expected = match exp {
                    "-" => None,
                    e if e.starts_with("t:") => Some(object::PropertyValue::Text(e[2..].to_string())),
                    e if e.starts_with("j:") => Some(js(&e[2..])),
                    _ => return Err(err("invalid-input", "cas expected: - | t:<text> | j:<json>")),
                };
                object::set_at_if(path, key, &js(new), expected.as_ref())
                    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(b"ok".to_vec())
            }
            "qry" => {
                let w: Vec<&str> = rest.split(' ').collect();
                let order = w.get(1).copied().filter(|o| *o != "-");
                let desc = w.get(2).copied() == Some("1");
                let limit = w.get(3).and_then(|l| l.trim().parse().ok()).unwrap_or(0);
                let page = object::query(w.first().copied().unwrap_or(""), order, desc, None, limit, None);
                let lines: Vec<String> = page
                    .objects
                    .iter()
                    .map(|o| {
                        let props: Vec<String> = o.properties.iter().map(|(k, v)| format!("{k}={}", kt(v))).collect();
                        format!("{} ov={} {}", o.path, kt(&o.order_value), props.join(","))
                    })
                    .collect();
                Ok(lines.join("\n").into_bytes())
            }
            "call" => {
                let mut p = rest.splitn(2, ' ');
                let route = p.next().unwrap_or("");
                let sub = p.next().unwrap_or("");
                let out = compose::invoke(route, sub.as_bytes())
                    .map_err(|e| InvocationError { code: e.code, message: e.message })?;
                Ok(out)
            }
            "call-catch" => {
                let mut p = rest.splitn(2, ' ');
                let route = p.next().unwrap_or("");
                let sub = p.next().unwrap_or("");
                Ok(match compose::invoke(route, sub.as_bytes()) {
                    Ok(out) => out,
                    Err(e) => format!("ERR:{}:{}", e.code, e.message).into_bytes(),
                })
            }
            "rmbytesat" => {
                object::remove_bytes_at(rest.trim()).map_err(rethrow)?;
                Ok(b"ok".to_vec())
            }
            "delat" => {
                object::delete_at(rest.trim()).map_err(rethrow)?;
                Ok(b"ok".to_vec())
            }
            _ => Err(err(
                "invalid-input",
                "commands: set|get|getat|setat|setj|setatj|gett|getatt|cas|qry|shape|shapeat|bytes|bytesat|bytestext|bytesattext|setbytes|setbytesat|setbytesn|setbytes-trap|setbytesat-trap|setbytes-spin|rmbytesat|delat|trap|multi|call|call-catch",
            )),
        }
    }
}

bindings::export!(Component with_types_in bindings);
