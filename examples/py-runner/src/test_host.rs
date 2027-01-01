//! Native-test double for the host imports (restact#770).
//!
//! The generated stubs in `bindings.rs` abort a native test binary (`unreachable!()`), so under
//! `cfg(test)` the runner reaches the host interfaces through the modules below instead. Each
//! function has the signature of the import it stands in for, appends a [`Call`] to a
//! thread-local log and returns a canned value. A test asserts "no import was reached" by
//! checking [`take_calls`] is empty, and a valid call by comparing the exact recorded call.
//! The release component never compiles this file.
use std::cell::RefCell;

use crate::bindings::rest_act::plugin::types::InvocationError;

/// One recorded import call: `iface::func` and its arguments rendered as text (`None` for an
/// absent optional is `"<none>"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub func: &'static str,
    pub args: Vec<String>,
}

/// Convenience constructor for expected calls in assertions.
pub fn call(func: &'static str, args: &[&str]) -> Call {
    Call { func, args: args.iter().map(|s| s.to_string()).collect() }
}

#[derive(Default)]
struct State {
    calls: Vec<Call>,
    text: Option<String>,
    json: Option<String>,
    error: Option<(String, String)>,
    row: Option<(String, String, String)>,
    many: Vec<(String, crate::bindings::rest_act::plugin::object::PropertyValue)>,
    page: Option<crate::bindings::rest_act::plugin::object::QueryPage>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Drain and return the calls recorded on this thread.
pub fn take_calls() -> Vec<Call> {
    STATE.with(|s| std::mem::take(&mut s.borrow_mut().calls))
}

/// Make every `option<string>` import on this thread return `v`.
pub fn set_text(v: Option<&str>) {
    STATE.with(|s| s.borrow_mut().text = v.map(str::to_string));
}

/// Make `object::get` / `object::get_at` return a `json` property-value carrying exactly `v`
/// (verbatim, so a test can hand the runner text it cannot parse). Takes precedence over `set_text`.
pub fn set_json(v: Option<&str>) {
    STATE.with(|s| s.borrow_mut().json = v.map(str::to_string));
}

/// Make `object::query_select` return one row, `(path, property name, text value)`, and a cursor
/// after it.
pub fn set_row(path: &str, name: &str, value: &str) {
    STATE.with(|s| s.borrow_mut().row = Some((path.to_string(), name.to_string(), value.to_string())));
}

/// Make `object::query` and `object::query_select` answer these rows and this cursor, `(order value, path)`.
pub fn set_page(rows: Vec<crate::bindings::rest_act::plugin::object::QueryObject>, cursor: Option<(&str, &str)>) {
    use crate::bindings::rest_act::plugin::object::{QueryCursor, QueryPage};
    let cursor = cursor.map(|(v, p)| QueryCursor { order_value: v.to_string(), path: p.to_string() });
    STATE.with(|s| s.borrow_mut().page = Some(QueryPage { objects: rows, cursor }));
}

fn page() -> Option<crate::bindings::rest_act::plugin::object::QueryPage> {
    STATE.with(|s| s.borrow().page.clone())
}

/// Make `object::get_many_at` answer exactly these pairs.
pub fn set_many(pairs: Vec<(String, crate::bindings::rest_act::plugin::object::PropertyValue)>) {
    STATE.with(|s| s.borrow_mut().many = pairs);
}

fn pv_out() -> Option<crate::bindings::rest_act::plugin::object::PropertyValue> {
    use crate::bindings::rest_act::plugin::object::PropertyValue;
    STATE.with(|s| s.borrow().json.clone()).map(PropertyValue::Json).or_else(|| text().map(PropertyValue::Text))
}

/// Make every `result<_, invocation-error>` import on this thread fail with this error.
pub fn set_error(code: &str, message: &str) {
    STATE.with(|s| s.borrow_mut().error = Some((code.to_string(), message.to_string())));
}

fn rec(func: &'static str, args: Vec<String>) {
    STATE.with(|s| s.borrow_mut().calls.push(Call { func, args }));
}

fn opt(v: Option<&str>) -> String {
    v.map_or_else(|| "<none>".to_string(), str::to_string)
}

fn text() -> Option<String> {
    STATE.with(|s| s.borrow().text.clone())
}

fn failure() -> Option<InvocationError> {
    STATE.with(|s| s.borrow().error.clone()).map(|(code, message)| InvocationError { code, message })
}

fn unit() -> Result<(), InvocationError> {
    failure().map_or(Ok(()), Err)
}

pub mod host {
    pub use crate::bindings::rest_act::plugin::host::LogLevel;

    pub fn log(level: LogLevel, message: &str) {
        super::rec("host::log", vec![format!("{level:?}"), message.to_string()]);
    }
    /// The API root the double reports; `/act` unless a test sets one.
    pub fn api_root() -> String {
        super::rec("host::api_root", vec![]);
        super::text().unwrap_or_else(|| "/act".to_string())
    }
}

pub mod compose {
    use super::*;
    pub fn invoke(verb: &str, input: &[u8]) -> Result<Vec<u8>, InvocationError> {
        rec("compose::invoke", vec![verb.to_string(), String::from_utf8_lossy(input).into_owned()]);
        failure().map_or_else(|| Ok(Vec::new()), Err)
    }
    pub use crate::bindings::rest_act::plugin::compose::CallLimits;
    pub fn invoke_limited(verb: &str, input: &[u8], limits: CallLimits) -> Result<Vec<u8>, InvocationError> {
        rec(
            "compose::invoke_limited",
            vec![
                verb.to_string(),
                String::from_utf8_lossy(input).into_owned(),
                limits.fuel.map_or_else(|| "<none>".to_string(), |v| v.to_string()),
                limits.wall_ms.map_or_else(|| "<none>".to_string(), |v| v.to_string()),
            ],
        );
        failure().map_or_else(|| Ok(Vec::new()), Err)
    }
}

pub mod event {
    use super::*;
    pub fn publish(topic: &str, name: &str, data: &str) -> Result<(), InvocationError> {
        rec("event::publish", vec![topic.to_string(), name.to_string(), data.to_string()]);
        unit()
    }
    pub fn publish_ephemeral(topic: &str, name: &str, data: &str) -> Result<(), InvocationError> {
        rec("event::publish_ephemeral", vec![topic.to_string(), name.to_string(), data.to_string()]);
        unit()
    }
}

pub mod llm {
    use super::*;
    pub use crate::bindings::rest_act::plugin::llm::{Completion, CompletionRequest, Message};

    /// Records the call and fails: tests that need a completion build one themselves.
    pub fn complete(request: &CompletionRequest) -> Result<Completion, InvocationError> {
        rec("llm::complete", vec![request.connector.clone()]);
        Err(failure().unwrap_or(InvocationError { code: "unavailable".into(), message: "llm test double".into() }))
    }
}

pub mod identity {
    use super::*;
    pub fn subject() -> Option<String> {
        rec("identity::subject", vec![]);
        text()
    }
    pub fn is_anonymous() -> bool {
        rec("identity::is_anonymous", vec![]);
        false
    }
    pub fn roles() -> Vec<String> {
        rec("identity::roles", vec![]);
        Vec::new()
    }
    pub fn scopes() -> Vec<String> {
        rec("identity::scopes", vec![]);
        Vec::new()
    }
    pub fn groups() -> Vec<String> {
        rec("identity::groups", vec![]);
        Vec::new()
    }
    pub fn claim(name: &str) -> Option<String> {
        rec("identity::claim", vec![name.to_string()]);
        text()
    }
    pub fn invoker() -> Option<String> {
        rec("identity::invoker", vec![]);
        text()
    }
    pub fn actor() -> Option<String> {
        rec("identity::actor", vec![]);
        text()
    }
    pub fn subject_kind() -> crate::bindings::rest_act::plugin::identity::SubjectForm {
        rec("identity::subject_kind", vec![]);
        crate::bindings::rest_act::plugin::identity::SubjectForm::Real
    }
}

pub mod request {
    use super::*;
    /// The method the double reports; `GET` unless a test sets one.
    pub fn method() -> String {
        rec("request::method", vec![]);
        text().unwrap_or_else(|| "GET".to_string())
    }
    pub fn header(name: &str) -> Result<Option<String>, InvocationError> {
        rec("request::header", vec![name.to_string()]);
        failure().map_or_else(|| Ok(text()), Err)
    }
    pub fn query(name: &str) -> Result<Option<String>, InvocationError> {
        rec("request::query", vec![name.to_string()]);
        failure().map_or_else(|| Ok(text()), Err)
    }
    pub fn query_all(name: &str) -> Result<Vec<String>, InvocationError> {
        rec("request::query_all", vec![name.to_string()]);
        failure().map_or_else(|| Ok(text().into_iter().collect()), Err)
    }
}

pub mod response {
    use super::*;
    pub fn set_status(status: u16) -> Result<(), InvocationError> {
        rec("response::set_status", vec![status.to_string()]);
        unit()
    }
    pub fn set_header(name: &str, value: &str) -> Result<(), InvocationError> {
        rec("response::set_header", vec![name.to_string(), value.to_string()]);
        unit()
    }
    pub fn set_content_type(value: &str) -> Result<(), InvocationError> {
        rec("response::set_content_type", vec![value.to_string()]);
        unit()
    }
}

pub mod object {
    use super::*;
    pub use crate::bindings::rest_act::plugin::object::{
        ObjectShape, PropertyValue, QueryCursor, QueryObject, QueryPage,
    };

    /// Recorded form: a `text` as itself, a `json` as `json:<text>`.
    fn pv(v: &PropertyValue) -> String {
        match v {
            PropertyValue::Text(t) => t.clone(),
            PropertyValue::Json(j) => format!("json:{j}"),
        }
    }

    fn shape_value() -> ObjectShape {
        ObjectShape { properties: Vec::new(), children: Vec::new(), verbs: Vec::new() }
    }
    pub fn path() -> Option<String> {
        rec("object::path", vec![]);
        text()
    }
    pub fn get(name: &str) -> Option<PropertyValue> {
        rec("object::get", vec![name.to_string()]);
        super::pv_out()
    }
    pub fn set(name: &str, value: &PropertyValue) -> Result<(), InvocationError> {
        rec("object::set", vec![name.to_string(), pv(value)]);
        unit()
    }
    pub fn remove(name: &str) -> Result<(), InvocationError> {
        rec("object::remove", vec![name.to_string()]);
        unit()
    }
    pub fn remove_at(path: &str, name: &str) -> Result<(), InvocationError> {
        rec("object::remove_at", vec![path.to_string(), name.to_string()]);
        unit()
    }
    pub fn remove_at_if(
        path: &str,
        name: &str,
        expected: Option<&PropertyValue>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        rec(
            "object::remove_at_if",
            vec![path.to_string(), name.to_string(), expected.map_or_else(|| "<none>".to_string(), pv), opt(compare)],
        );
        unit()
    }
    pub fn delete() -> Result<(), InvocationError> {
        rec("object::delete", vec![]);
        unit()
    }
    pub fn delete_at(path: &str) -> Result<(), InvocationError> {
        rec("object::delete_at", vec![path.to_string()]);
        unit()
    }
    pub fn remove_bytes() -> Result<(), InvocationError> {
        rec("object::remove_bytes", vec![]);
        unit()
    }
    pub fn remove_bytes_at(path: &str) -> Result<(), InvocationError> {
        rec("object::remove_bytes_at", vec![path.to_string()]);
        unit()
    }
    pub fn set_subject(name: &str) -> Result<(), InvocationError> {
        rec("object::set_subject", vec![name.to_string()]);
        unit()
    }
    pub fn set_subject_at(path: &str, name: &str) -> Result<(), InvocationError> {
        rec("object::set_subject_at", vec![path.to_string(), name.to_string()]);
        unit()
    }
    pub fn get_at(path: &str, name: &str) -> Option<PropertyValue> {
        rec("object::get_at", vec![path.to_string(), name.to_string()]);
        super::pv_out()
    }
    pub fn get_many_at(path: &str, names: &[String]) -> Vec<(String, PropertyValue)> {
        rec("object::get_many_at", vec![path.to_string(), format!("{names:?}")]);
        super::STATE.with(|s| s.borrow().many.clone())
    }
    pub fn set_at(path: &str, name: &str, value: &PropertyValue) -> Result<(), InvocationError> {
        rec("object::set_at", vec![path.to_string(), name.to_string(), pv(value)]);
        unit()
    }
    pub fn set_at_if(
        path: &str,
        name: &str,
        value: &PropertyValue,
        expected: Option<&PropertyValue>,
    ) -> Result<(), InvocationError> {
        rec(
            "object::set_at_if",
            vec![path.to_string(), name.to_string(), pv(value), expected.map_or_else(|| "<none>".to_string(), pv)],
        );
        unit()
    }
    pub fn update_at(path: &str, name: &str, value: &PropertyValue) -> Result<(), InvocationError> {
        rec("object::update_at", vec![path.to_string(), name.to_string(), pv(value)]);
        unit()
    }
    pub fn update_at_if(
        path: &str,
        name: &str,
        value: &PropertyValue,
        expected: Option<&PropertyValue>,
        compare: Option<&str>,
    ) -> Result<(), InvocationError> {
        rec(
            "object::update_at_if",
            vec![
                path.to_string(),
                name.to_string(),
                pv(value),
                expected.map_or_else(|| "<none>".to_string(), pv),
                opt(compare),
            ],
        );
        unit()
    }
    pub fn query_select(
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        cursor: Option<&QueryCursor>,
        properties: &[String],
    ) -> QueryPage {
        rec(
            "object::query_select",
            vec![
                prefix.to_string(),
                opt(order_by),
                descending.to_string(),
                predicate.map_or_else(|| "<none>".to_string(), |(k, v)| format!("{k}={v}")),
                limit.to_string(),
                cursor.map_or_else(|| "<none>".to_string(), |c| format!("{}|{}", c.order_value, c.path)),
                // Debug form, so an empty list differs from a list of one empty name.
                format!("{properties:?}"),
            ],
        );
        if let Some(page) = super::page() {
            return page;
        }
        match STATE.with(|s| s.borrow().row.clone()) {
            None => QueryPage { objects: Vec::new(), cursor: None },
            Some((path, name, value)) => QueryPage {
                objects: vec![QueryObject {
                    path: path.clone(),
                    properties: vec![(name, PropertyValue::Text(value))],
                    order_value: PropertyValue::Text(path.clone()),
                }],
                cursor: Some(QueryCursor { order_value: path.clone(), path }),
            },
        }
    }
    pub fn shape() -> ObjectShape {
        rec("object::shape", vec![]);
        shape_value()
    }
    pub fn shape_at(path: &str) -> ObjectShape {
        rec("object::shape_at", vec![path.to_string()]);
        shape_value()
    }
    pub fn get_bytes() -> Option<(String, Vec<u8>)> {
        rec("object::get_bytes", vec![]);
        None
    }
    pub fn get_bytes_at(path: &str) -> Option<(String, Vec<u8>)> {
        rec("object::get_bytes_at", vec![path.to_string()]);
        None
    }
    pub fn query(
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        cursor: Option<&QueryCursor>,
    ) -> QueryPage {
        rec(
            "object::query",
            vec![
                prefix.to_string(),
                opt(order_by),
                descending.to_string(),
                predicate.map_or_else(|| "<none>".to_string(), |(k, v)| format!("{k}={v}")),
                limit.to_string(),
                cursor.map_or_else(|| "<none>".to_string(), |c| format!("{}|{}", c.order_value, c.path)),
            ],
        );
        super::page().unwrap_or(QueryPage { objects: Vec::new(), cursor: None })
    }
}

/// Each double has the signature of the import it stands in for. A changed binding signature
/// fails `cargo test --no-run` here, not in a release build.
#[allow(clippy::type_complexity)]
mod pins {
    use crate::bindings::rest_act::plugin::{self as real, types::InvocationError as E};
    use crate::test_host as dbl;

    /// Pin the real binding `$r` and its double `$d` to the same function-pointer type.
    macro_rules! pin {
        ($ty:ty; $r:path, $d:path) => {
            const _: $ty = $r;
            const _: $ty = $d;
        };
    }

    pin!(fn(real::host::LogLevel, &str); real::host::log, dbl::host::log);
    pin!(fn() -> String; real::host::api_root, dbl::host::api_root);
    pin!(fn(&str, &[u8]) -> Result<Vec<u8>, E>; real::compose::invoke, dbl::compose::invoke);
    pin!(fn(&str, &[u8], real::compose::CallLimits) -> Result<Vec<u8>, E>; real::compose::invoke_limited, dbl::compose::invoke_limited);
    pin!(fn(&str, &str, &str) -> Result<(), E>; real::event::publish, dbl::event::publish);
    pin!(fn(&str, &str, &str) -> Result<(), E>; real::event::publish_ephemeral, dbl::event::publish_ephemeral);
    pin!(fn(&real::llm::CompletionRequest) -> Result<real::llm::Completion, E>; real::llm::complete, dbl::llm::complete);
    pin!(fn() -> Option<String>; real::identity::subject, dbl::identity::subject);
    pin!(fn() -> bool; real::identity::is_anonymous, dbl::identity::is_anonymous);
    pin!(fn() -> Vec<String>; real::identity::roles, dbl::identity::roles);
    pin!(fn() -> Vec<String>; real::identity::scopes, dbl::identity::scopes);
    pin!(fn() -> Vec<String>; real::identity::groups, dbl::identity::groups);
    pin!(fn(&str) -> Option<String>; real::identity::claim, dbl::identity::claim);
    pin!(fn() -> Option<String>; real::identity::invoker, dbl::identity::invoker);
    pin!(fn() -> Option<String>; real::identity::actor, dbl::identity::actor);
    pin!(fn() -> real::identity::SubjectForm; real::identity::subject_kind, dbl::identity::subject_kind);
    pin!(fn() -> String; real::request::method, dbl::request::method);
    pin!(fn(&str) -> Result<Option<String>, E>; real::request::header, dbl::request::header);
    pin!(fn(&str) -> Result<Option<String>, E>; real::request::query, dbl::request::query);
    pin!(fn(&str) -> Result<Vec<String>, E>; real::request::query_all, dbl::request::query_all);
    pin!(fn(u16) -> Result<(), E>; real::response::set_status, dbl::response::set_status);
    pin!(fn(&str, &str) -> Result<(), E>; real::response::set_header, dbl::response::set_header);
    pin!(fn(&str) -> Result<(), E>; real::response::set_content_type, dbl::response::set_content_type);
    pin!(fn() -> Option<String>; real::object::path, dbl::object::path);
    pin!(fn(&str) -> Option<real::object::PropertyValue>; real::object::get, dbl::object::get);
    pin!(fn(&str, &real::object::PropertyValue) -> Result<(), E>; real::object::set, dbl::object::set);
    pin!(fn(&str) -> Result<(), E>; real::object::remove, dbl::object::remove);
    pin!(fn(&str, &str) -> Result<(), E>; real::object::remove_at, dbl::object::remove_at);
    pin!(fn(&str, &str, Option<&real::object::PropertyValue>, Option<&str>) -> Result<(), E>; real::object::remove_at_if, dbl::object::remove_at_if);
    pin!(fn() -> Result<(), E>; real::object::delete, dbl::object::delete);
    pin!(fn(&str) -> Result<(), E>; real::object::delete_at, dbl::object::delete_at);
    pin!(fn() -> Result<(), E>; real::object::remove_bytes, dbl::object::remove_bytes);
    pin!(fn(&str) -> Result<(), E>; real::object::remove_bytes_at, dbl::object::remove_bytes_at);
    pin!(fn(&str) -> Result<(), E>; real::object::set_subject, dbl::object::set_subject);
    pin!(fn(&str, &str) -> Result<(), E>; real::object::set_subject_at, dbl::object::set_subject_at);
    pin!(fn(&str, &str) -> Option<real::object::PropertyValue>; real::object::get_at, dbl::object::get_at);
    pin!(fn(&str, &[String]) -> Vec<(String, real::object::PropertyValue)>; real::object::get_many_at, dbl::object::get_many_at);
    pin!(fn(&str, &str, &real::object::PropertyValue) -> Result<(), E>; real::object::set_at, dbl::object::set_at);
    pin!(fn(&str, &str, &real::object::PropertyValue, Option<&real::object::PropertyValue>) -> Result<(), E>; real::object::set_at_if, dbl::object::set_at_if);
    pin!(fn(&str, &str, &real::object::PropertyValue) -> Result<(), E>; real::object::update_at, dbl::object::update_at);
    pin!(
        fn(&str, &str, &real::object::PropertyValue, Option<&real::object::PropertyValue>, Option<&str>) -> Result<(), E>;
        real::object::update_at_if, dbl::object::update_at_if
    );
    pin!(
        fn(&str, Option<&str>, bool, Option<(&str, &str)>, u32, Option<&real::object::QueryCursor>, &[String]) -> real::object::QueryPage;
        real::object::query_select, dbl::object::query_select
    );
    pin!(fn() -> real::object::ObjectShape; real::object::shape, dbl::object::shape);
    pin!(fn(&str) -> real::object::ObjectShape; real::object::shape_at, dbl::object::shape_at);
    pin!(fn() -> Option<(String, Vec<u8>)>; real::object::get_bytes, dbl::object::get_bytes);
    pin!(fn(&str) -> Option<(String, Vec<u8>)>; real::object::get_bytes_at, dbl::object::get_bytes_at);
    pin!(
        fn(&str, Option<&str>, bool, Option<(&str, &str)>, u32, Option<&real::object::QueryCursor>) -> real::object::QueryPage;
        real::object::query, dbl::object::query
    );
}
