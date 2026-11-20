//! A test-only verb that calls only the object interface's `get`, so the component a real toolchain
//! builds imports `object` with no byte method in its instance type.
wit_bindgen::generate!({
    world: "plugin-object-compose-event-llm",
    path: "../../../../../wit",
});

use rest_act::plugin::object::{self, PropertyValue};

struct ObjectGet;

impl Guest for ObjectGet {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        let name = String::from_utf8_lossy(&input).into_owned();
        let text = match object::get(&name) {
            Some(PropertyValue::Text(t)) | Some(PropertyValue::Json(t)) => t,
            None => String::new(),
        };
        Ok(text.into_bytes())
    }
}

export!(ObjectGet);
