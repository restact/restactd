//! `http-sdk`: answers `201 Created` with a `text/plain` body naming the request method, through
//! `restact_sdk::http`.
use restact_sdk::{export_verb, http, Error, Payload, Verb};

struct HttpSdk;

impl Verb for HttpSdk {
    fn invoke(_input: Payload) -> Result<Payload, Error> {
        http::response::set_status(201)?;
        http::response::set_content_type("text/plain")?;
        Ok(format!("http=true method={}", http::request::method()).into_bytes())
    }
}
export_verb!(HttpSdk);
