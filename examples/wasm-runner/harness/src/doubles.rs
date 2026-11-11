//! Deterministic doubles for the six host interfaces. Each call is appended to a trace as one line
//! (`interface.function(args)`), so a direct run and a run through the pair can be compared call
//! for call. The answers are canned and depend only on the arguments and on earlier calls.
use std::collections::BTreeMap;

use crate::bindings::rest_act::plugin::{compose, event, host, identity, llm, object, types};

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

/// The answers the doubles give.
pub struct Doubles {
    pub trace: Trace,
    pub compose: ComposeFn,
    pub subject: Option<String>,
    pub roles: Vec<String>,
    pub objects: BTreeMap<String, object::PropertyValue>,
    pub self_path: Option<String>,
}

impl Default for Doubles {
    fn default() -> Self {
        Self {
            trace: Trace::default(),
            compose: Box::new(|verb, input| {
                Ok(format!("composed:{verb}:{}", String::from_utf8_lossy(input)).into_bytes())
            }),
            subject: Some("probe-subject".into()),
            roles: vec!["reader".into(), "writer".into()],
            objects: BTreeMap::new(),
            self_path: Some("/probe/self".into()),
        }
    }
}

impl Doubles {
    /// Answer every `compose.invoke` with `f`.
    pub fn with_compose(mut self, f: impl FnMut(&str, &[u8]) -> Result<Vec<u8>, Failure> + Send + 'static) -> Self {
        self.compose = Box::new(f);
        self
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
}

impl compose::Host for Doubles {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> Result<Vec<u8>, types::InvocationError> {
        self.note(format!("compose.invoke({verb:?}, {:?})", lossy(&input)));
        (self.compose)(&verb, &input).map_err(err)
    }
}

impl event::Host for Doubles {
    fn publish(&mut self, topic: String, name: String, data: String) -> Result<(), types::InvocationError> {
        self.note(format!("event.publish({topic:?}, {name:?}, {data:?})"));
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
        vec!["scope:a".into()]
    }
    fn groups(&mut self) -> Vec<String> {
        self.note("identity.groups()".into());
        vec!["group:a".into()]
    }
    fn claim(&mut self, name: String) -> Option<String> {
        self.note(format!("identity.claim({name:?})"));
        (name == "tenant").then(|| "acme".to_string())
    }
    fn invoker(&mut self) -> Option<String> {
        self.note("identity.invoker()".into());
        None
    }
    fn actor(&mut self) -> Option<String> {
        self.note("identity.actor()".into());
        None
    }
}

impl llm::Host for Doubles {
    fn complete(&mut self, req: llm::CompletionRequest) -> Result<llm::Completion, types::InvocationError> {
        self.note(format!("llm.complete({:?}, {} messages)", req.connector, req.messages.len()));
        Ok(llm::Completion {
            text: "double completion".into(),
            stop_reason: "end".into(),
            model: "double".into(),
            usage: llm::Usage {
                input_tokens: 1,
                output_tokens: 2,
                cache_read_tokens: 0,
                estimated_usd_micros: None,
                meter_tier: 0,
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
        self.objects.insert(name, value);
        Ok(())
    }
    fn get_at(&mut self, path: String, name: String) -> Option<object::PropertyValue> {
        self.note(format!("object.get-at({path:?}, {name:?})"));
        self.objects.get(&format!("{path}#{name}")).cloned()
    }
    fn set_at(&mut self, path: String, name: String, value: object::PropertyValue) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-at({path:?}, {name:?}, {})", pv_text(&value)));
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
        let key = format!("{path}#{name}");
        let cur = self.objects.get(&key).map(pv_text);
        if cur != expected.as_ref().map(pv_text) {
            return Err(err(("conflict".into(), "expected value differs".into())));
        }
        self.objects.insert(key, value);
        Ok(())
    }
    fn remove(&mut self, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.remove({name:?})"));
        self.objects.remove(&name);
        Ok(())
    }
    fn remove_at(&mut self, path: String, name: String) -> Result<(), types::InvocationError> {
        self.note(format!("object.remove-at({path:?}, {name:?})"));
        self.objects.remove(&format!("{path}#{name}"));
        Ok(())
    }
    fn shape(&mut self) -> object::ObjectShape {
        self.note("object.shape()".into());
        object::ObjectShape { properties: self.objects.keys().cloned().collect(), children: vec![], verbs: vec![] }
    }
    fn shape_at(&mut self, path: String) -> object::ObjectShape {
        self.note(format!("object.shape-at({path:?})"));
        object::ObjectShape { properties: vec![], children: vec![], verbs: vec![] }
    }
    fn get_bytes(&mut self) -> Option<(String, Vec<u8>)> {
        self.note("object.get-bytes()".into());
        None
    }
    fn get_bytes_at(&mut self, path: String) -> Option<(String, Vec<u8>)> {
        self.note(format!("object.get-bytes-at({path:?})"));
        None
    }
    fn set_bytes(&mut self, content_type: String, data: Vec<u8>) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-bytes({content_type:?}, {} bytes)", data.len()));
        Ok(())
    }
    fn set_bytes_at(&mut self, path: String, content_type: String, data: Vec<u8>) -> Result<(), types::InvocationError> {
        self.note(format!("object.set-bytes-at({path:?}, {content_type:?}, {} bytes)", data.len()));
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
            "object.query({prefix:?}, {order_by:?}, {descending}, {predicate:?}, {limit}, {})",
            cursor.is_some()
        ));
        object::QueryPage { objects: vec![], cursor: None }
    }
}
