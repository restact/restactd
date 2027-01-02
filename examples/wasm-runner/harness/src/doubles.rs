//! Deterministic doubles for the eight host interfaces. Each call is appended to a trace as one line
//! (`interface.function(args)`), so a direct run and a run through the pair can be compared call
//! for call. The answers are canned and depend only on the arguments and on earlier calls.
use std::collections::BTreeMap;

use crate::bindings::rest_act::plugin::{compose, event, host, identity, llm, object, request, response, types};
use crate::bindings::runner::restactd::wasm_runner::fuel;

/// An inner error as the verb sees it: `(code, message)`.
pub type Failure = (String, String);

/// The calls a verb made through the interfaces, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace(pub Vec<String>);

impl Trace {
    pub fn lines(&self) -> &[String] {
        &self.0
    }
    /// Lines that start with `prefix`, e.g. `compose.`.
    pub fn of(&self, prefix: &str) -> Vec<&str> {
        self.0.iter().map(String::as_str).filter(|l| l.starts_with(prefix)).collect()
    }
}

type ComposeFn = Box<dyn FnMut(&str, &[u8]) -> Result<Vec<u8>, Failure> + Send>;
/// `fuel.compose` and `compose-limited`: the verb, its input, the limits of a limited call and the fuel
/// lent; the reply and the fuel handed back.
type MeteredFn = Box<dyn FnMut(&str, &[u8], Option<compose::CallLimits>, u64) -> (Result<Vec<u8>, Failure>, u64) + Send>;
type SettleFn = Box<dyn FnMut(u64) + Send>;

/// One object a `query` answers with: its path, its properties and its order value.
pub type QueryObject = (String, Vec<(String, object::PropertyValue)>, object::PropertyValue);

/// The answers the doubles give.
pub struct Doubles {
    pub trace: Trace,
    pub compose: ComposeFn,
    /// Answers `fuel.compose` when set; otherwise it is `compose` with the whole loan handed back.
    pub metered: Option<MeteredFn>,
    /// Told the fuel a frame did not use, when the runtime build settles. Not traced: the trace is
    /// the verb's calls, and settling is the runner's own.
    pub settle: Option<SettleFn>,
    pub subject: Option<String>,
    pub roles: Vec<String>,
    pub objects: BTreeMap<String, object::PropertyValue>,
    pub self_path: Option<String>,
    pub invoker: Option<String>,
    pub actor: Option<String>,
    pub subject_kind: identity::SubjectForm,
    pub scopes: Vec<String>,
    pub groups: Vec<String>,
    pub claims: BTreeMap<String, String>,
    /// `(content-type, bytes)` the object's own blob and every path's blob answer with.
    pub blob: Option<(String, Vec<u8>)>,
    pub shape_at: (Vec<String>, Vec<String>, Vec<String>),
    /// Objects a `query` answers with; the cursor is the last one's order value and path.
    pub query_objects: Vec<QueryObject>,
    pub completion_text: String,
    pub usd_micros: Option<u64>,
    pub dropped_content: bool,
    /// When set, every fallible call except the `request`/`response` ones (see `deny_function`) answers this error
    /// (after it is traced).
    pub deny: Option<Failure>,
    /// What `request.method` answers.
    pub method: String,
    /// The request headers `request.header` answers from, by lowercase name.
    pub request_headers: BTreeMap<String, String>,
    /// The query pairs `request.query` and `request.query-all` answer from, in request order.
    pub request_query: Vec<(String, String)>,
    /// Per `response` function (`set-status`, `set-header`, `set-content-type`) or `request` read
    /// (`header`, `query`, `query-all`): the error that one function answers, after it is traced.
    pub deny_function: BTreeMap<String, Failure>,
}

impl Default for Doubles {
    fn default() -> Self {
        Self {
            trace: Trace::default(),
            compose: Box::new(|verb, input| {
                Ok(format!("composed:{verb}:{}", String::from_utf8_lossy(input)).into_bytes())
            }),
            metered: None,
            settle: None,
            subject: Some("probe-subject".into()),
            roles: vec!["reader".into(), "writer".into()],
            objects: BTreeMap::new(),
            self_path: Some("/probe/self".into()),
            invoker: Some("invoker-sub".into()),
            actor: Some("actor-sub".into()),
            subject_kind: identity::SubjectForm::Real,
            scopes: vec!["scope:a".into(), "scope:b".into()],
            groups: vec!["group:a".into(), "group:b".into()],
            claims: BTreeMap::from([("tenant".to_string(), "acme".to_string()), ("tier".to_string(), "gold".to_string())]),
            blob: Some(("application/x-probe".into(), vec![0, 1, 2, 254, 255])),
            shape_at: (vec!["p1".into(), "p2".into()], vec!["c1".into()], vec!["v1".into(), "v2".into()]),
            query_objects: vec![
                ("/q/a".into(), vec![("kind".into(), object::PropertyValue::Text("doc".into()))], object::PropertyValue::Json("3".into())),
                ("/q/b".into(), vec![("kind".into(), object::PropertyValue::Text("doc".into()))], object::PropertyValue::Json("2".into())),
            ],
            completion_text: "double completion".into(),
            usd_micros: Some(7),
            dropped_content: false,
            deny: None,
            method: "POST".into(),
            request_headers: BTreeMap::new(),
            request_query: Vec::new(),
            deny_function: BTreeMap::new(),
        }
    }
}

impl Doubles {
    /// Answer every `compose.invoke` with `f`.
    pub fn with_compose(mut self, f: impl FnMut(&str, &[u8]) -> Result<Vec<u8>, Failure> + Send + 'static) -> Self {
        self.compose = Box::new(f);
        self
    }

    /// Answer every `fuel.compose` and `compose-limited` with `f`.
    pub fn with_metered(
        mut self,
        f: impl FnMut(&str, &[u8], Option<compose::CallLimits>, u64) -> (Result<Vec<u8>, Failure>, u64) + Send + 'static,
    ) -> Self {
        self.metered = Some(Box::new(f));
        self
    }

    /// Hand every `fuel.settle` to `f`.
    pub fn with_settle(mut self, f: impl FnMut(u64) + Send + 'static) -> Self {
        self.settle = Some(Box::new(f));
        self
    }

    /// Make every fallible call (`compose.invoke`, `event.publish`, the `object` writes,
    /// `llm.complete`) answer `(code, message)`.
    pub fn denying(mut self, code: &str, message: &str) -> Self {
        self.deny = Some((code.into(), message.into()));
        self
    }

    /// Make one `request`/`response` function answer `(code, message)`.
    pub fn denying_function(mut self, function: &str, code: &str, message: &str) -> Self {
        self.deny_function.insert(function.into(), (code.into(), message.into()));
        self
    }

    fn denied_function(&self, function: &str) -> Result<(), types::InvocationError> {
        self.deny_function.get(function).cloned().map_or(Ok(()), |f| Err(err(f)))
    }

    fn denied(&self) -> Result<(), types::InvocationError> {
        self.deny.clone().map_or(Ok(()), |f| Err(err(f)))
    }

    fn note(&mut self, line: String) {
        self.trace.0.push(line);
    }
}

fn err((code, message): Failure) -> types::InvocationError {
    types::InvocationError { code, message }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn pv_text(v: &object::PropertyValue) -> String {
    match v {
        object::PropertyValue::Text(t) => format!("text:{t}"),
        object::PropertyValue::Json(j) => format!("json:{j}"),
    }
}

impl types::Host for Doubles {}

impl host::Host for Doubles {
    fn log(&mut self, level: types::LogLevel, message: String) {
        self.note(format!("host.log({level:?}, {message:?})"));
    }
    // Not "/act", so a runner that answers the value itself fails.
    fn api_root(&mut self) -> String {
        self.note("host.api-root()".into());
        "/restact/act".to_string()
    }
}

impl compose::Host for Doubles {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> Result<Vec<u8>, types::InvocationError> {
        self.note(format!("compose.invoke({verb:?}, {:?})", lossy(&input)));
        self.denied()?;
        (self.compose)(&verb, &input).map_err(err)
    }
    fn invoke_limited(&mut self, verb: String, input: Vec<u8>, limits: compose::CallLimits) -> Result<Vec<u8>, types::InvocationError> {
        self.note(limited_line(&verb, &input, &limits));
        self.denied()?;
        (self.compose)(&verb, &input).map_err(err)
    }
}

fn limited_line(verb: &str, input: &[u8], limits: &compose::CallLimits) -> String {
    format!("compose.invoke-limited({verb:?}, {:?}, fuel={:?}, wall-ms={:?})", lossy(input), limits.fuel, limits.wall_ms)
}

/// The runtime build's compose. It leaves the same trace line as `compose.invoke`, so a verb's
/// calls compare equal whichever build ran it.
impl fuel::Host for Doubles {
    fn compose(&mut self, verb: String, input: Vec<u8>, lent: u64) -> fuel::Metered {
        self.note(format!("compose.invoke({verb:?}, {:?})", lossy(&input)));
        self.answer_metered(&verb, &input, None, lent)
    }
    fn compose_limited(&mut self, verb: String, input: Vec<u8>, limits: compose::CallLimits, lent: u64) -> fuel::Metered {
        self.note(limited_line(&verb, &input, &limits));
        self.answer_metered(&verb, &input, Some(limits), lent)
    }
    fn settle(&mut self, left: u64) {
        if let Some(f) = self.settle.as_mut() {
            f(left);
        }
    }
}

impl Doubles {
    fn answer_metered(&mut self, verb: &str, input: &[u8], limits: Option<compose::CallLimits>, lent: u64) -> fuel::Metered {
        let (reply, back) = match self.metered.as_mut() {
            Some(f) => f(verb, input, limits, lent),
            None => (self.denied().map_err(|e| (e.code, e.message)).and_then(|()| (self.compose)(verb, input)), lent),
        };
        fuel::Metered { reply: reply.map_err(err), back }
    }

    /// The object at `path` is stored when the double holds any property of it.
    fn stored(&self, path: &str) -> Result<(), types::InvocationError> {
        let prefix = format!("{path}#");
        if self.objects.keys().any(|k| k.starts_with(&prefix)) {
            Ok(())
        } else {
            Err(err(("not-found".into(), "no object is stored at the path".into())))
        }
    }

    fn query_page(&self, prefix: &str, limit: u32, selected: Option<&[String]>) -> object::QueryPage {
        let objects: Vec<object::QueryObject> = self
            .query_objects
            .iter()
            .filter(|(p, _, _)| p.starts_with(prefix))
            .take(limit as usize)
            .map(|(path, properties, order)| object::QueryObject {
                path: path.clone(),
                properties: properties.iter().filter(|(n, _)| selected.is_none_or(|s| s.contains(n))).cloned().collect(),
                order_value: order.clone(),
            })
            .collect();
        let cursor = objects.last().map(|o| object::QueryCursor { order_value: pv_text(&o.order_value), path: o.path.clone() });
        object::QueryPage { objects, cursor }
    }
}

impl event::Host for Doubles {
    fn publish(&mut self, topic: String, name: String, data: String) -> Result<(), types::InvocationError> {
        self.note(format!("event.publish({topic:?}, {name:?}, {data:?})"));
        self.denied()?;
        Ok(())
    }
    fn publish_ephemeral(&mut self, topic: String, name: String, data: String) -> Result<(), types::InvocationError> {
        self.note(format!("event.publish-ephemeral({topic:?}, {name:?}, {data:?})"));
        self.denied()?;
        Ok(())
    }
}

impl identity::Host for Doubles {
    fn subject(&mut self) -> Option<String> {
        self.note("identity.subject()".into());
        self.subject.clone()
    }
    fn is_anonymous(&mut self) -> bool {
        self.note("identity.is-anonymous()".into());
        self.subject.is_none()
    }
    fn roles(&mut self) -> Vec<String> {
        self.note("identity.roles()".into());
        self.roles.clone()
    }
    fn scopes(&mut self) -> Vec<String> {
        self.note("identity.scopes()".into());
        self.scopes.clone()
    }
    fn groups(&mut self) -> Vec<String> {
        self.note("identity.groups()".into());
        self.groups.clone()
    }
    fn claim(&mut self, name: String) -> Option<String> {
        self.note(format!("identity.claim({name:?})"));
        self.claims.get(&name).cloned()
    }
    fn invoker(&mut self) -> Option<String> {
        self.note("identity.invoker()".into());
        self.invoker.clone()
    }
    fn actor(&mut self) -> Option<String> {
        self.note("identity.actor()".into());
        self.actor.clone()
    }
    fn subject_kind(&mut self) -> identity::SubjectForm {
        self.note("identity.subject-kind()".into());
        self.subject_kind
    }
}

impl llm::Host for Doubles {
    fn complete(&mut self, req: llm::CompletionRequest) -> Result<llm::Completion, types::InvocationError> {
        self.note(format!("llm.complete({req:?})"));
        self.denied()?;
        Ok(llm::Completion {
            text: format!("{}:{}", self.completion_text, req.messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("+")),
            stop_reason: "end".into(),
            dropped_content: self.dropped_content,
            model: "double".into(),
            usage: llm::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: 0,
                estimated_usd_micros: self.usd_micros,
                meter_tier: 2,
            },
        })
    }
}

impl object::Host for Doubles {
    fn path(&mut self) -> Option<String> {
        self.note("object.path()".into());
        self.self_path.clone()
    }
    fn get(&mut self, name: String) -> Option<object::PropertyValue> {
        self.note(format!("object.get({name:?})"));
        self.objects.get(&name).cloned()
    }
    fn set(&mut self, name: String, value: object::PropertyValue) -> Result<(), types::InvocationError> {
        self.note(format!("object.set({name:?}, {})", pv_text(&value)));
        self.denied()?;
        self.objects.insert(name, value);
        Ok(())
    }
    fn get_at(&mut self, path: String, name: String) -> Option<object::PropertyValue> {
        self.note(format!("object.get-at({path:?}, {name:?})"));
        self.objects.get(&format!("{path}#{name}")).cloned()
    }
    /// The pairs in the order asked, repeats included, so a caller sees exactly what was passed on.
    fn get_many_at(&mut self, path: String, names: Vec<String>) -> Vec<(String, object::PropertyValue)> {
        self.note(format!("object.get-many-at({path:?}, {names:?})"));
        names.into_iter().filter_map(|n| self.objects.get(&format!("{path}#{n}")).cloned().map(|v| (n, v))).collect()
    }
    fn set_at(&mut self, path: String, name: String, value: object::PropertyValue) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-at({path:?}, {name:?}, {})", pv_text(&value)));
        self.denied()?;
        self.objects.insert(format!("{path}#{name}"), value);
        Ok(())
    }
    fn set_at_if(
        &mut self,
        path: String,
        name: String,
        value: object::PropertyValue,
        expected: Option<object::PropertyValue>,
    ) -> Result<(), types::InvocationError> {
        self.note(format!(
            "object.set-at-if({path:?}, {name:?}, {}, {:?})",
            pv_text(&value),
            expected.as_ref().map(pv_text)
        ));
        self.denied()?;
        let key = format!("{path}#{name}");
        let cur = self.objects.get(&key).map(pv_text);
        if cur != expected.as_ref().map(pv_text) {
            return Err(err(("conflict".into(), "expected value differs".into())));
        }
        self.objects.insert(key, value);
        Ok(())
    }
    fn update_at(&mut self, path: String, name: String, value: object::PropertyValue) -> Result<(), types::InvocationError> {
        self.note(format!("object.update-at({path:?}, {name:?}, {})", pv_text(&value)));
        self.denied()?;
        self.stored(&path)?;
        self.objects.insert(format!("{path}#{name}"), value);
        Ok(())
    }
    fn update_at_if(
        &mut self,
        path: String,
        name: String,
        value: object::PropertyValue,
        expected: Option<object::PropertyValue>,
        compare: Option<String>,
    ) -> Result<(), types::InvocationError> {
        self.note(format!(
            "object.update-at-if({path:?}, {name:?}, {}, {:?}, {compare:?})",
            pv_text(&value),
            expected.as_ref().map(pv_text)
        ));
        self.denied()?;
        self.stored(&path)?;
        let cur = self.objects.get(&format!("{path}#{}", compare.as_ref().unwrap_or(&name))).map(pv_text);
        if cur != expected.as_ref().map(pv_text) {
            return Err(err(("precondition-failed".into(), "expected value differs".into())));
        }
        self.objects.insert(format!("{path}#{name}"), value);
        Ok(())
    }
    fn remove(&mut self, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.remove({name:?})"));
        self.denied()?;
        self.objects.remove(&name);
        Ok(())
    }
    fn remove_at_if(
        &mut self,
        path: String,
        name: String,
        expected: Option<object::PropertyValue>,
        compare: Option<String>,
    ) -> Result<(), types::InvocationError> {
        self.note(format!(
            "object.remove-at-if({path:?}, {name:?}, {:?}, {compare:?})",
            expected.as_ref().map(pv_text)
        ));
        self.denied()?;
        self.stored(&path)?;
        let cur = self.objects.get(&format!("{path}#{}", compare.as_ref().unwrap_or(&name))).map(pv_text);
        if cur != expected.as_ref().map(pv_text) {
            return Err(err(("precondition-failed".into(), "expected value differs".into())));
        }
        self.objects.remove(&format!("{path}#{name}"));
        Ok(())
    }
    fn remove_at(&mut self, path: String, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.remove-at({path:?}, {name:?})"));
        self.denied()?;
        self.objects.remove(&format!("{path}#{name}"));
        Ok(())
    }
    fn delete(&mut self) -> Result<(), types::InvocationError> {
        self.note("object.delete()".into());
        self.denied()?;
        Ok(())
    }
    fn delete_at(&mut self, path: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.delete-at({path:?})"));
        self.denied()?;
        Ok(())
    }
    fn remove_bytes(&mut self) -> Result<(), types::InvocationError> {
        self.note("object.remove-bytes()".into());
        self.denied()?;
        self.blob = None;
        Ok(())
    }
    fn remove_bytes_at(&mut self, path: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.remove-bytes-at({path:?})"));
        self.denied()?;
        self.blob = None;
        Ok(())
    }
    fn set_subject(&mut self, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-subject({name:?})"));
        self.denied()?;
        self.objects.insert(name, object::PropertyValue::Text(self.subject.clone().unwrap_or_default()));
        Ok(())
    }
    fn set_subject_at(&mut self, path: String, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-subject-at({path:?}, {name:?})"));
        self.denied()?;
        self.objects.insert(format!("{path}#{name}"), object::PropertyValue::Text(self.subject.clone().unwrap_or_default()));
        Ok(())
    }
    fn shape(&mut self) -> object::ObjectShape {
        self.note("object.shape()".into());
        object::ObjectShape { properties: self.objects.keys().cloned().collect(), children: vec![], verbs: vec![] }
    }
    fn shape_at(&mut self, path: String) -> object::ObjectShape {
        self.note(format!("object.shape-at({path:?})"));
        let (properties, children, verbs) = self.shape_at.clone();
        object::ObjectShape { properties, children, verbs }
    }
    fn get_bytes(&mut self) -> Option<(String, Vec<u8>)> {
        self.note("object.get-bytes()".into());
        self.blob.clone()
    }
    fn get_bytes_at(&mut self, path: String) -> Option<(String, Vec<u8>)> {
        self.note(format!("object.get-bytes-at({path:?})"));
        self.blob.clone()
    }
    fn set_bytes(&mut self, content_type: String, data: Vec<u8>) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-bytes({content_type:?}, {data:?})"));
        self.denied()?;
        self.blob = Some((content_type, data));
        Ok(())
    }
    fn set_bytes_at(&mut self, path: String, content_type: String, data: Vec<u8>) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-bytes-at({path:?}, {content_type:?}, {data:?})"));
        self.denied()?;
        self.blob = Some((content_type, data));
        Ok(())
    }
    fn query(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<object::QueryCursor>,
    ) -> object::QueryPage {
        self.note(format!(
            "object.query({prefix:?}, {order_by:?}, {descending}, {predicate:?}, {limit}, {cursor:?})"
        ));
        self.query_page(&prefix, limit, None)
    }
    fn query_select(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<object::QueryCursor>,
        properties: Vec<String>,
    ) -> object::QueryPage {
        self.note(format!(
            "object.query-select({prefix:?}, {order_by:?}, {descending}, {predicate:?}, {limit}, {cursor:?}, {properties:?})"
        ));
        self.query_page(&prefix, limit, Some(&properties))
    }
}

impl request::Host for Doubles {
    fn method(&mut self) -> String {
        self.note("request.method()".into());
        self.method.clone()
    }
    fn header(&mut self, name: String) -> Result<Option<String>, types::InvocationError> {
        self.note(format!("request.header({name})"));
        self.denied_function("header")?;
        Ok(self.request_headers.get(&name.to_ascii_lowercase()).cloned())
    }
    fn query(&mut self, name: String) -> Result<Option<String>, types::InvocationError> {
        self.note(format!("request.query({name})"));
        self.denied_function("query")?;
        Ok(self.request_query.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone()))
    }
    fn query_all(&mut self, name: String) -> Result<Vec<String>, types::InvocationError> {
        self.note(format!("request.query-all({name})"));
        self.denied_function("query-all")?;
        Ok(self.request_query.iter().filter(|(k, _)| *k == name).map(|(_, v)| v.clone()).collect())
    }
}

impl response::Host for Doubles {
    fn set_status(&mut self, status: u16) -> Result<(), types::InvocationError> {
        self.note(format!("response.set-status({status})"));
        self.denied_function("set-status")
    }
    fn set_header(&mut self, name: String, value: String) -> Result<(), types::InvocationError> {
        self.note(format!("response.set-header({name}, {value})"));
        self.denied_function("set-header")
    }
    fn set_content_type(&mut self, value: String) -> Result<(), types::InvocationError> {
        self.note(format!("response.set-content-type({value})"));
        self.denied_function("set-content-type")
    }
}
