//! Native-test double for the imports whose calls a cell counts or answers. It answers only while a test holds
//! [`arm`]: otherwise a call panics, so a cell that expects no host call still fails loudly, as with the generated stubs.
use std::cell::RefCell;

use crate::bindings::rest_act::plugin::object::{PropertyValue, QueryCursor, QueryObject, QueryPage};
use crate::bindings::rest_act::plugin::types::InvocationError;

#[derive(Default)]
struct State {
    armed: bool,
    calls: Vec<String>,
    many: Vec<(String, PropertyValue)>,
    rows: Vec<QueryObject>,
    cursor: Option<(String, String)>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Disarms the double when dropped.
pub(crate) struct Armed;

impl Drop for Armed {
    fn drop(&mut self) {
        STATE.with(|s| *s.borrow_mut() = State::default());
    }
}

#[must_use]
pub(crate) fn arm() -> Armed {
    STATE.with(|s| *s.borrow_mut() = State { armed: true, ..State::default() });
    Armed
}

pub(crate) fn take_calls() -> Vec<String> {
    STATE.with(|s| std::mem::take(&mut s.borrow_mut().calls))
}

/// What `get-many-at` answers.
pub(crate) fn set_many(pairs: Vec<(String, PropertyValue)>) {
    STATE.with(|s| s.borrow_mut().many = pairs);
}

/// What `query` and `query-select` answer.
pub(crate) fn set_page(rows: Vec<QueryObject>, cursor: Option<(&str, &str)>) {
    STATE.with(|s| {
        let s = &mut *s.borrow_mut();
        s.rows = rows;
        s.cursor = cursor.map(|(v, p)| (v.to_string(), p.to_string()));
    });
}

fn rec(call: String) {
    STATE.with(|s| {
        assert!(s.borrow().armed, "a host call was reached: {call}");
        s.borrow_mut().calls.push(call);
    });
}

fn page() -> QueryPage {
    STATE.with(|s| {
        let s = s.borrow();
        let cursor = s.cursor.clone().map(|(order_value, path)| QueryCursor { order_value, path });
        QueryPage { objects: s.rows.clone(), cursor }
    })
}

pub(crate) mod object {
    pub use crate::bindings::rest_act::plugin::object::*;

    pub fn get(name: &str) -> Option<PropertyValue> {
        super::rec(format!("get {name}"));
        None
    }
    pub fn get_at(path: &str, name: &str) -> Option<PropertyValue> {
        super::rec(format!("get_at {path} {name}"));
        None
    }
    pub fn get_many_at(path: &str, names: &[String]) -> Vec<(String, PropertyValue)> {
        super::rec(format!("get_many_at {path} {names:?}"));
        super::STATE.with(|s| s.borrow().many.clone())
    }
    pub fn query(
        prefix: &str,
        order_by: Option<&str>,
        descending: bool,
        predicate: Option<(&str, &str)>,
        limit: u32,
        cursor: Option<&QueryCursor>,
    ) -> QueryPage {
        let cursor = cursor.map(|c| (&c.order_value, &c.path));
        super::rec(format!("query {prefix} {order_by:?} {descending} {predicate:?} {limit} {cursor:?}"));
        super::page()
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
        let cursor = cursor.map(|c| (&c.order_value, &c.path));
        super::rec(format!(
            "query_select {prefix} {order_by:?} {descending} {predicate:?} {limit} {cursor:?} {properties:?}"
        ));
        super::page()
    }
}

pub(crate) mod compose {
    pub use crate::bindings::rest_act::plugin::compose::*;

    pub fn invoke_limited(verb: &str, _input: &[u8], _limits: CallLimits) -> Result<Vec<u8>, super::InvocationError> {
        super::rec(format!("invoke_limited {verb}"));
        Ok(Vec::new())
    }
}

pub(crate) mod llm {
    pub use crate::bindings::rest_act::plugin::llm::*;

    pub fn complete(request: &CompletionRequest) -> Result<Completion, super::InvocationError> {
        super::rec(format!("complete {}", request.connector));
        Err(super::InvocationError { code: "unavailable".into(), message: "test double".into() })
    }
}
