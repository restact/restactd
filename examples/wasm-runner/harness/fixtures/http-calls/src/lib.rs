//! A test-only HTTP verb that reads the API root and the declared query parameter `tag`, and answers what it
//! read, so the harness can see each call forwarded to the host under its own name.
wit_bindgen::generate!({
    world: "plugin-http-handler",
    path: "../../../../../wit",
});

use rest_act::plugin::{host, request};

struct HttpCalls;

impl Guest for HttpCalls {
    fn invoke(_input: Payload) -> Result<Payload, InvocationError> {
        let root = host::api_root();
        let first = request::query("tag")?.unwrap_or_default();
        let all = request::query_all("tag")?.join("|");
        Ok(format!("{root};{first};{all}").into_bytes())
    }
}

export!(HttpCalls);
