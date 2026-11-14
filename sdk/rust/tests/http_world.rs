//! World selection for the `http` feature (ADR-0161 D24, ADR-0036): each feature combination maps
//! to the smallest of the four curated HTTP worlds that includes it, so a component imports only
//! what it calls and discovery reports its exact base world.
//!
//! One Cargo run builds one combination, so each row is gated on its exact feature set and
//! `scripts/sdk-http-world-test.sh` runs all six:
//! `cargo test --features <row> --test http_world`.
//!
//! `RESTACT_SDK_WORLD` is the world build.rs generated bindings for.
#![cfg(feature = "http")]

const WORLD: &str = env!("RESTACT_SDK_WORLD");

#[test]
#[cfg(not(any(feature = "object", feature = "compose", feature = "event")))]
fn http_alone_is_plugin_http_handler() {
    assert_eq!(WORLD, "plugin-http-handler");
}

#[test]
#[cfg(all(feature = "object", not(any(feature = "compose", feature = "event"))))]
fn http_object_is_plugin_object_http_handler() {
    assert_eq!(WORLD, "plugin-object-http-handler");
}

#[test]
#[cfg(all(feature = "compose", not(feature = "event"), not(feature = "object")))]
fn http_compose_is_the_compose_event_http_world() {
    assert_eq!(WORLD, "plugin-object-compose-event-http-handler");
}

#[test]
#[cfg(all(feature = "event", not(feature = "compose")))]
fn http_event_is_the_compose_event_http_world() {
    assert_eq!(WORLD, "plugin-object-compose-event-http-handler");
}

#[test]
#[cfg(all(feature = "object", feature = "compose", not(feature = "event")))]
fn http_object_compose_is_the_compose_event_http_world() {
    assert_eq!(WORLD, "plugin-object-compose-event-http-handler");
}

#[test]
#[cfg(all(feature = "compose", feature = "event"))]
fn http_compose_event_is_the_compose_event_http_world() {
    assert_eq!(WORLD, "plugin-object-compose-event-http-handler");
}

// The wrappers the module offers, with the WIT signatures (`wit/http.wit`); an error is the
// host's `invocation-error` passed through, as the `object` wrappers do.
#[test]
fn http_module_has_the_request_and_response_wrappers() {
    use restact_sdk::{http, Error};
    let _: fn() -> String = http::request::method;
    let _: fn(&str) -> Result<Option<String>, Error> = http::request::header;
    let _: fn(u16) -> Result<(), Error> = http::response::set_status;
    let _: fn(&str, &str) -> Result<(), Error> = http::response::set_header;
    let _: fn(&str) -> Result<(), Error> = http::response::set_content_type;
}
