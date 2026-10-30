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
    error: Option<(String, String)>,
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
}

pub mod compose {
    use super::*;
    pub fn invoke(verb: &str, input: &[u8]) -> Result<Vec<u8>, InvocationError> {
        rec("compose::invoke", vec![verb.to_string(), String::from_utf8_lossy(input).into_owned()]);
        failure().map_or_else(|| Ok(Vec::new()), Err)
    }
}

pub mod event {
    use super::*;
    pub fn publish(topic: &str, name: &str, data: &str) -> Result<(), InvocationError> {
        rec("event::publish", vec![topic.to_string(), name.to_string(), data.to_string()]);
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
}

pub mod object {
    use super::*;
    pub use crate::bindings::rest_act::plugin::object::{ObjectShape, QueryCursor, QueryPage};

    fn shape_value() -> ObjectShape {
        ObjectShape { properties: Vec::new(), children: Vec::new(), verbs: Vec::new() }
    }
    pub fn path() -> Option<String> {
        rec("object::path", vec![]);
        text()
    }
    pub fn get(name: &str) -> Option<String> {
        rec("object::get", vec![name.to_string()]);
        text()
    }
    pub fn set(name: &str, value: &str) -> Result<(), InvocationError> {
        rec("object::set", vec![name.to_string(), value.to_string()]);
        unit()
    }
    pub fn get_at(path: &str, name: &str) -> Option<String> {
        rec("object::get_at", vec![path.to_string(), name.to_string()]);
        text()
    }
    pub fn set_at(path: &str, name: &str, value: &str) -> Result<(), InvocationError> {
        rec("object::set_at", vec![path.to_string(), name.to_string(), value.to_string()]);
        unit()
    }
    pub fn set_at_if(path: &str, name: &str, value: &str, expected: Option<&str>) -> Result<(), InvocationError> {
        rec("object::set_at_if", vec![path.to_string(), name.to_string(), value.to_string(), opt(expected)]);
        unit()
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
        QueryPage { objects: Vec::new(), cursor: None }
    }
}
