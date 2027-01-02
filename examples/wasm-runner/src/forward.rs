//! `ForwardHost`: the host interfaces the inner verb imports besides `compose` (`fuel.rs`), each call
//! handed to the runner's own import of the same name. `request` and `response` are linked only in an
//! HTTP frame. The inner and outer bindings are generated from the same `wit/`, so the two sides are
//! the same shapes and an additive change to `wit/` breaks this build until it is forwarded. An error
//! an import hands back is remembered for the minted-code gate (`codes::Handed`).
use crate::codes::Handed;
use crate::inner::rest_act::plugin::{event, host, identity, llm, object, request, response, types};
use crate::rest_act::plugin::{
    event as o_event, host as o_host, identity as o_identity, llm as o_llm, object as o_object, request as o_request,
    response as o_response,
};
use crate::rest_act::plugin::{llm as ollm, object as oobj, types as otypes};

pub struct ForwardHost {
    pub handed: Handed,
}

pub(crate) type Reply<T> = wasmtime::Result<Result<T, types::InvocationError>>;

impl ForwardHost {
    fn error(&mut self, e: otypes::InvocationError) -> types::InvocationError {
        self.handed.note(&e.code, &e.message);
        types::InvocationError { code: e.code, message: e.message }
    }

    pub(crate) fn reply<T>(&mut self, r: Result<T, otypes::InvocationError>) -> Reply<T> {
        Ok(r.map_err(|e| self.error(e)))
    }
}

fn level(l: types::LogLevel) -> otypes::LogLevel {
    match l {
        types::LogLevel::Trace => otypes::LogLevel::Trace,
        types::LogLevel::Debug => otypes::LogLevel::Debug,
        types::LogLevel::Info => otypes::LogLevel::Info,
        types::LogLevel::Warn => otypes::LogLevel::Warn,
        types::LogLevel::Error => otypes::LogLevel::Error,
    }
}

fn value_out(v: object::PropertyValue) -> oobj::PropertyValue {
    match v {
        object::PropertyValue::Text(s) => oobj::PropertyValue::Text(s),
        object::PropertyValue::Json(s) => oobj::PropertyValue::Json(s),
    }
}

fn value_in(v: oobj::PropertyValue) -> object::PropertyValue {
    match v {
        oobj::PropertyValue::Text(s) => object::PropertyValue::Text(s),
        oobj::PropertyValue::Json(s) => object::PropertyValue::Json(s),
    }
}

fn shape_in(s: oobj::ObjectShape) -> object::ObjectShape {
    object::ObjectShape { properties: s.properties, children: s.children, verbs: s.verbs }
}

fn cursor_out(c: object::QueryCursor) -> oobj::QueryCursor {
    oobj::QueryCursor { order_value: c.order_value, path: c.path }
}

fn cursor_in(c: oobj::QueryCursor) -> object::QueryCursor {
    object::QueryCursor { order_value: c.order_value, path: c.path }
}

fn page_in(page: oobj::QueryPage) -> object::QueryPage {
    object::QueryPage {
        objects: page
            .objects
            .into_iter()
            .map(|o| object::QueryObject {
                path: o.path,
                properties: o.properties.into_iter().map(|(k, v)| (k, value_in(v))).collect(),
                order_value: value_in(o.order_value),
            })
            .collect(),
        cursor: page.cursor.map(cursor_in),
    }
}

impl types::Host for ForwardHost {}

impl host::Host for ForwardHost {
    fn log(&mut self, l: types::LogLevel, message: String) -> wasmtime::Result<()> {
        o_host::log(level(l), &message);
        Ok(())
    }
    fn api_root(&mut self) -> wasmtime::Result<String> {
        Ok(o_host::api_root())
    }
}

impl object::Host for ForwardHost {
    fn path(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(o_object::path())
    }
    fn get(&mut self, name: String) -> wasmtime::Result<Option<object::PropertyValue>> {
        Ok(o_object::get(&name).map(value_in))
    }
    fn set(&mut self, name: String, value: object::PropertyValue) -> Reply<()> {
        self.reply(o_object::set(&name, &value_out(value)))
    }
    fn get_at(&mut self, path: String, name: String) -> wasmtime::Result<Option<object::PropertyValue>> {
        Ok(o_object::get_at(&path, &name).map(value_in))
    }
    fn get_many_at(
        &mut self,
        path: String,
        names: Vec<String>,
    ) -> wasmtime::Result<Vec<(String, object::PropertyValue)>> {
        Ok(o_object::get_many_at(&path, &names).into_iter().map(|(n, v)| (n, value_in(v))).collect())
    }
    fn set_at(&mut self, path: String, name: String, value: object::PropertyValue) -> Reply<()> {
        self.reply(o_object::set_at(&path, &name, &value_out(value)))
    }
    fn set_at_if(
        &mut self,
        path: String,
        name: String,
        value: object::PropertyValue,
        expected: Option<object::PropertyValue>,
    ) -> Reply<()> {
        let expected = expected.map(value_out);
        self.reply(o_object::set_at_if(&path, &name, &value_out(value), expected.as_ref()))
    }
    fn update_at(&mut self, path: String, name: String, value: object::PropertyValue) -> Reply<()> {
        self.reply(o_object::update_at(&path, &name, &value_out(value)))
    }
    fn update_at_if(
        &mut self,
        path: String,
        name: String,
        value: object::PropertyValue,
        expected: Option<object::PropertyValue>,
        compare: Option<String>,
    ) -> Reply<()> {
        let expected = expected.map(value_out);
        self.reply(o_object::update_at_if(&path, &name, &value_out(value), expected.as_ref(), compare.as_deref()))
    }
    fn remove(&mut self, name: String) -> Reply<()> {
        self.reply(o_object::remove(&name))
    }
    fn remove_at(&mut self, path: String, name: String) -> Reply<()> {
        self.reply(o_object::remove_at(&path, &name))
    }
    fn remove_at_if(
        &mut self,
        path: String,
        name: String,
        expected: Option<object::PropertyValue>,
        compare: Option<String>,
    ) -> Reply<()> {
        let expected = expected.map(value_out);
        self.reply(o_object::remove_at_if(&path, &name, expected.as_ref(), compare.as_deref()))
    }
    fn delete(&mut self) -> Reply<()> {
        self.reply(o_object::delete())
    }
    fn delete_at(&mut self, path: String) -> Reply<()> {
        self.reply(o_object::delete_at(&path))
    }
    fn remove_bytes(&mut self) -> Reply<()> {
        self.reply(o_object::remove_bytes())
    }
    fn remove_bytes_at(&mut self, path: String) -> Reply<()> {
        self.reply(o_object::remove_bytes_at(&path))
    }
    fn set_subject(&mut self, name: String) -> Reply<()> {
        self.reply(o_object::set_subject(&name))
    }
    fn set_subject_at(&mut self, path: String, name: String) -> Reply<()> {
        self.reply(o_object::set_subject_at(&path, &name))
    }
    fn shape(&mut self) -> wasmtime::Result<object::ObjectShape> {
        Ok(shape_in(o_object::shape()))
    }
    fn shape_at(&mut self, path: String) -> wasmtime::Result<object::ObjectShape> {
        Ok(shape_in(o_object::shape_at(&path)))
    }
    fn get_bytes(&mut self) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
        Ok(o_object::get_bytes())
    }
    fn get_bytes_at(&mut self, path: String) -> wasmtime::Result<Option<(String, Vec<u8>)>> {
        Ok(o_object::get_bytes_at(&path))
    }
    fn set_bytes(&mut self, content_type: String, data: Vec<u8>) -> Reply<()> {
        self.reply(o_object::set_bytes(&content_type, &data))
    }
    fn set_bytes_at(&mut self, path: String, content_type: String, data: Vec<u8>) -> Reply<()> {
        self.reply(o_object::set_bytes_at(&path, &content_type, &data))
    }
    fn query(
        &mut self,
        prefix: String,
        order_by: Option<String>,
        descending: bool,
        predicate: Option<(String, String)>,
        limit: u32,
        cursor: Option<object::QueryCursor>,
    ) -> wasmtime::Result<object::QueryPage> {
        let cursor = cursor.map(cursor_out);
        let page = o_object::query(
            &prefix,
            order_by.as_deref(),
            descending,
            predicate.as_ref().map(|(a, b)| (a.as_str(), b.as_str())),
            limit,
            cursor.as_ref(),
        );
        Ok(page_in(page))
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
    ) -> wasmtime::Result<object::QueryPage> {
        let cursor = cursor.map(cursor_out);
        let predicate = predicate.as_ref().map(|(a, b)| (a.as_str(), b.as_str()));
        Ok(page_in(o_object::query_select(
            &prefix,
            order_by.as_deref(),
            descending,
            predicate,
            limit,
            cursor.as_ref(),
            &properties,
        )))
    }
}

impl event::Host for ForwardHost {
    fn publish(&mut self, topic: String, name: String, data: String) -> Reply<()> {
        self.reply(o_event::publish(&topic, &name, &data))
    }
    fn publish_ephemeral(&mut self, topic: String, name: String, data: String) -> Reply<()> {
        self.reply(o_event::publish_ephemeral(&topic, &name, &data))
    }
}

impl identity::Host for ForwardHost {
    fn subject(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(o_identity::subject())
    }
    fn is_anonymous(&mut self) -> wasmtime::Result<bool> {
        Ok(o_identity::is_anonymous())
    }
    fn roles(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(o_identity::roles())
    }
    fn scopes(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(o_identity::scopes())
    }
    fn groups(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(o_identity::groups())
    }
    fn claim(&mut self, name: String) -> wasmtime::Result<Option<String>> {
        Ok(o_identity::claim(&name))
    }
    fn invoker(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(o_identity::invoker())
    }
    fn actor(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(o_identity::actor())
    }
    fn subject_kind(&mut self) -> wasmtime::Result<identity::SubjectForm> {
        Ok(match o_identity::subject_kind() {
            o_identity::SubjectForm::Real => identity::SubjectForm::Real,
            o_identity::SubjectForm::Pairwise => identity::SubjectForm::Pairwise,
        })
    }
}

impl llm::Host for ForwardHost {
    fn complete(&mut self, req: llm::CompletionRequest) -> Reply<llm::Completion> {
        let req = ollm::CompletionRequest {
            connector: req.connector,
            system: req.system,
            messages: req.messages.into_iter().map(|m| ollm::Message { role: m.role, content: m.content }).collect(),
            model: req.model,
            max_output_tokens: req.max_output_tokens,
            temperature: req.temperature,
        };
        let r = o_llm::complete(&req).map(|c| llm::Completion {
            text: c.text,
            dropped_content: c.dropped_content,
            stop_reason: c.stop_reason,
            model: c.model,
            usage: llm::Usage {
                input_tokens: c.usage.input_tokens,
                output_tokens: c.usage.output_tokens,
                cache_read_tokens: c.usage.cache_read_tokens,
                estimated_usd_micros: c.usage.estimated_usd_micros,
                meter_tier: c.usage.meter_tier,
            },
        });
        self.reply(r)
    }
}

// Forwarded verbatim and in order; the host holds the frame state and applies the response checks.
impl request::Host for ForwardHost {
    fn method(&mut self) -> wasmtime::Result<String> {
        Ok(o_request::method())
    }
    fn header(&mut self, name: String) -> Reply<Option<String>> {
        self.reply(o_request::header(&name))
    }
    fn query(&mut self, name: String) -> Reply<Option<String>> {
        self.reply(o_request::query(&name))
    }
    fn query_all(&mut self, name: String) -> Reply<Vec<String>> {
        self.reply(o_request::query_all(&name))
    }
}

impl response::Host for ForwardHost {
    fn set_status(&mut self, status: u16) -> Reply<()> {
        self.reply(o_response::set_status(status))
    }
    fn set_header(&mut self, name: String, value: String) -> Reply<()> {
        self.reply(o_response::set_header(&name, &value))
    }
    fn set_content_type(&mut self, value: String) -> Reply<()> {
        self.reply(o_response::set_content_type(&value))
    }
}
