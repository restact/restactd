//! The op interpreter both probe fixtures share: `examples/http-probe` (what the HTTP Verbs checks deploy) and
//! `examples/http-probe-gated` and `examples/http-probe-query` include this file. Its input is a JSON array of ops, run in order, or
//! `{"ops": [...]}` for a caller that can only send an object (the MCP facet's `call_action`); the payload it
//! returns is the text the `body` and `compose` ops append.
//!
//!   {"op":"set-status","value":<u16>}                  -> response.set-status
//!   {"op":"set-header","name":..,"value":..}           -> response.set-header
//!   {"op":"set-content-type","value":..}               -> response.set-content-type
//!   {"op":"body","value":<string>}                     -> append the text
//!   {"op":"body-hex","value":<hex string>}             -> append those raw bytes (a body that need not be UTF-8)
//!   {"op":"compose","route":..,"input":<string>}       -> compose.invoke, append the output
//!   {"op":"set","value":<json>}                        -> object.set("value", ..)
//!   {"op":"set-at","path":..,"value":<json>}           -> object.set-at(path, "value", ..)
//!   {"op":"method"}                                    -> append request.method()
//!   {"op":"header","name":..}                          -> append request.header(name), or ERR:<code>:<message>;
//!   {"op":"trap"}                                      -> a Wasm trap
//!   {"op":"fail","code":..,"message":..}               -> return an invocation-error
//!
//! The ops below need a token beyond `verb-http-handler` (events, `object-cas`, `object-remove`,
//! `object-delete`, `object-binary-write`, `object-update`), so they compile only under the `gated` feature and only `http-probe-gated` has them;
//! `http-probe`'s component never imports `event` or those `object` functions.
//!
//!   {"op":"publish","topic":..,"name":..,"data":<string, default "">} -> event.publish
//!   {"op":"publish-ephemeral","topic":..,"name":..,"data":<string, default "">} -> event.publish-ephemeral
//!   {"op":"set-at-if","path":..,"value":<json>,"expected":<json, optional>} -> object.set-at-if(path, "value", ..)
//!   {"op":"update-at","path":..,"value":<json>}        -> object.update-at(path, "value", ..)
//!   {"op":"update-at-if","path":..,"value":<json>,"expected":<json, optional>,"compare":<string, optional>} -> object.update-at-if(path, "value", ..)
//!   {"op":"remove","name":..}                          -> object.remove
//!   {"op":"remove-at","path":..,"name":..}             -> object.remove-at
//!   {"op":"remove-at-if","path":..,"name":..,"expected":<json, optional>,"compare":<string, optional>} -> object.remove-at-if
//!   {"op":"delete"}                                    -> object.delete
//!   {"op":"delete-at","path":..}                       -> object.delete-at
//!   {"op":"set-bytes-at","path":..,"content_type":..,"data":<string>} -> object.set-bytes-at(path, content_type, data bytes)
//!   {"op":"set-subject-at","path":..,"name":..}        -> object.set-subject-at(path, name)
//!
//! Also gated, for the read-your-writes cells: `set`, `set-at`, `set-at-if`, `update-at` and `update-at-if` take an
//! optional `name` (default "value"), `set-at-if`, `update-at`, `update-at-if`, `remove-at-if` and `get-at` use `object.path()` when `path` is absent, and:
//!
//!   {"op":"get","name":..}                             -> append get=<value|<none>>;
//!   {"op":"get-at","path":..,"name":..}                -> append at=<value|<none>>;
//!   {"op":"set-from-get","suffix":..}                  -> object.set(name, object.get(name) + suffix)
//!
//! The query ops compile only under the `query` feature and only `http-probe-query` has them: a server without
//! `verb-http-query` refuses a component that imports them, so no other probe may.
//!
//!   {"op":"query","name":..}                           -> append request.query(name) (nothing when absent), or ERR:<code>:<message>;
//!   {"op":"query-all","name":..}                       -> append "[" + request.query-all(name) joined by "|" + "]", or ERR:<code>:<message>;
//!
//! A setter, write or compose that fails does not stop the script: `ERR:<code>:<message>;` is
//! appended and the run goes on.
#[cfg(feature = "gated")]
use crate::bindings::rest_act::plugin::event;
use crate::bindings::rest_act::plugin::{compose, object, request, response};
use crate::bindings::{InvocationError, Payload};
use serde_json::Value;

fn err(code: &str, message: &str) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.to_string() }
}

fn text<'a>(op: &'a Value, key: &str) -> Result<&'a str, InvocationError> {
    op.get(key).and_then(Value::as_str).ok_or_else(|| err("invalid-input", &format!("op needs a string `{key}`")))
}

fn property(v: &Value) -> object::PropertyValue {
    match v {
        Value::String(s) => object::PropertyValue::Text(s.clone()),
        other => object::PropertyValue::Json(other.to_string()),
    }
}

/// The member an op names; "value" when it names none.
fn member(op: &Value) -> &str {
    op.get("name").and_then(Value::as_str).unwrap_or("value")
}

/// The path an op names, or the bound object's own.
#[cfg(feature = "gated")]
fn target(op: &Value) -> Result<String, InvocationError> {
    match op.get("path") {
        Some(_) => Ok(text(op, "path")?.to_string()),
        None => object::path().ok_or_else(|| err("invalid-input", "no bound object path")),
    }
}

#[cfg(feature = "gated")]
fn shown(v: Option<object::PropertyValue>) -> String {
    match v {
        Some(object::PropertyValue::Text(s)) | Some(object::PropertyValue::Json(s)) => s,
        None => "<none>".to_string(),
    }
}

fn hex_bytes(s: &str) -> Result<Vec<u8>, InvocationError> {
    let digit = |b: u8| {
        (b as char).to_digit(16).ok_or_else(|| err("invalid-input", "body-hex needs an even-length hex string"))
    };
    if s.len() % 2 != 0 {
        return Err(err("invalid-input", "body-hex needs an even-length hex string"));
    }
    s.as_bytes().chunks(2).map(|p| Ok((digit(p[0])? * 16 + digit(p[1])?) as u8)).collect()
}

fn note(out: &mut Vec<u8>, code: &str, message: &str) {
    out.extend_from_slice(format!("ERR:{code}:{message};").as_bytes());
}

pub fn run(input: Payload) -> Result<Payload, InvocationError> {
    let parsed: Value =
        serde_json::from_slice(&input).map_err(|e| err("invalid-input", &format!("not a JSON array of ops: {e}")))?;
    let ops: Vec<Value> = match parsed {
        Value::Object(mut o) => match o.remove("ops") {
            Some(Value::Array(a)) => a,
            _ => return Err(err("invalid-input", "an object input needs an `ops` array")),
        },
        Value::Array(a) => a,
        _ => return Err(err("invalid-input", "not a JSON array of ops")),
    };
    let mut out: Vec<u8> = Vec::new();
    for op in &ops {
        match text(op, "op")? {
            "set-status" => {
                let v = op.get("value").and_then(Value::as_u64).and_then(|v| u16::try_from(v).ok());
                let v = v.ok_or_else(|| err("invalid-input", "set-status needs a u16 `value`"))?;
                if let Err(e) = response::set_status(v) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            "set-header" => {
                if let Err(e) = response::set_header(text(op, "name")?, text(op, "value")?) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            "set-content-type" => {
                if let Err(e) = response::set_content_type(text(op, "value")?) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            "body" => out.extend_from_slice(text(op, "value")?.as_bytes()),
            "body-hex" => out.extend_from_slice(&hex_bytes(text(op, "value")?)?),
            "compose" => match compose::invoke(text(op, "route")?, text(op, "input")?.as_bytes()) {
                Ok(o) => out.extend_from_slice(&o),
                Err(e) => note(&mut out, &e.code, &e.message),
            },
            "set" => {
                let v = op.get("value").ok_or_else(|| err("invalid-input", "set needs a `value`"))?;
                if let Err(e) = object::set(member(op), &property(v)) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            "set-at" => {
                let v = op.get("value").ok_or_else(|| err("invalid-input", "set-at needs a `value`"))?;
                if let Err(e) = object::set_at(text(op, "path")?, member(op), &property(v)) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "publish" => {
                let data = op.get("data").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = event::publish(text(op, "topic")?, text(op, "name")?, data) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "publish-ephemeral" => {
                let data = op.get("data").and_then(Value::as_str).unwrap_or("");
                if let Err(e) = event::publish_ephemeral(text(op, "topic")?, text(op, "name")?, data) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "set-at-if" => {
                let expected = op.get("expected").map(property);
                let v = property(op.get("value").ok_or_else(|| err("invalid-input", "set-at-if needs a `value`"))?);
                if let Err(e) = object::set_at_if(&target(op)?, member(op), &v, expected.as_ref()) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "update-at" => {
                let v = property(op.get("value").ok_or_else(|| err("invalid-input", "update-at needs a `value`"))?);
                if let Err(e) = object::update_at(&target(op)?, member(op), &v) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "update-at-if" => {
                let expected = op.get("expected").map(property);
                let compare = op.get("compare").map(|_| text(op, "compare")).transpose()?;
                let v = property(op.get("value").ok_or_else(|| err("invalid-input", "update-at-if needs a `value`"))?);
                if let Err(e) = object::update_at_if(&target(op)?, member(op), &v, expected.as_ref(), compare) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "get" => out.extend_from_slice(format!("get={};", shown(object::get(member(op)))).as_bytes()),
            #[cfg(feature = "gated")]
            "get-at" => {
                let v = shown(object::get_at(&target(op)?, member(op)));
                out.extend_from_slice(format!("at={v};").as_bytes());
            }
            #[cfg(feature = "gated")]
            "set-from-get" => {
                let v = shown(object::get(member(op))) + text(op, "suffix")?;
                if let Err(e) = object::set(member(op), &object::PropertyValue::Text(v)) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "remove" => {
                if let Err(e) = object::remove(text(op, "name")?) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "remove-at" => {
                if let Err(e) = object::remove_at(text(op, "path")?, text(op, "name")?) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "remove-at-if" => {
                let expected = op.get("expected").map(property);
                let compare = op.get("compare").map(|_| text(op, "compare")).transpose()?;
                if let Err(e) = object::remove_at_if(&target(op)?, member(op), expected.as_ref(), compare) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "delete" => {
                if let Err(e) = object::delete() {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "delete-at" => {
                if let Err(e) = object::delete_at(text(op, "path")?) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "set-bytes-at" => {
                let data = text(op, "data")?.as_bytes().to_vec();
                if let Err(e) = object::set_bytes_at(text(op, "path")?, text(op, "content_type")?, &data) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            #[cfg(feature = "gated")]
            "set-subject-at" => {
                if let Err(e) = object::set_subject_at(text(op, "path")?, member(op)) {
                    note(&mut out, &e.code, &e.message);
                }
            }
            "method" => out.extend_from_slice(request::method().as_bytes()),
            "header" => match request::header(text(op, "name")?) {
                Ok(Some(v)) => out.extend_from_slice(v.as_bytes()),
                Ok(None) => {}
                Err(e) => note(&mut out, &e.code, &e.message),
            },
            #[cfg(feature = "query")]
            "query" => match request::query(text(op, "name")?) {
                Ok(Some(v)) => out.extend_from_slice(v.as_bytes()),
                Ok(None) => {}
                Err(e) => note(&mut out, &e.code, &e.message),
            },
            #[cfg(feature = "query")]
            "query-all" => match request::query_all(text(op, "name")?) {
                Ok(v) => out.extend_from_slice(format!("[{}]", v.join("|")).as_bytes()),
                Err(e) => note(&mut out, &e.code, &e.message),
            },
            "trap" => unreachable!("http-probe was asked to trap"),
            "fail" => return Err(err(text(op, "code")?, text(op, "message")?)),
            other => return Err(err("invalid-input", &format!("unknown op `{other}`"))),
        }
    }
    Ok(out)
}
