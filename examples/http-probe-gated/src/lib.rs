//! `http-probe-gated`: `http-probe` plus the ops that need a token beyond `verb-http-handler` (events,
//! `object-cas`, `object-remove`, `object-binary-write`). Host tests and scripts deploy it; the conformance suite
//! never does. The interpreter is `../http-probe/src/ops.rs`, built here with the `gated` feature.
//!
//! `http-probe` (ADR-0161) is a test verb for the HTTP verb frame. Its input is a JSON array of ops,
//! run in order, or `{"ops": [...]}` for a caller that can only send an object (the MCP facet's
//! `invoke_verb`); the payload it returns is the text the `body` and `compose` ops append.
//!
//!   {"op":"set-status","value":<u16>}                  -> response.set-status
//!   {"op":"set-header","name":..,"value":..}           -> response.set-header
//!   {"op":"set-content-type","value":..}               -> response.set-content-type
//!   {"op":"body","value":<string>}                     -> append the text
//!   {"op":"body-hex","value":<hex string>}             -> append those raw bytes (a body that need not be UTF-8)
//!   {"op":"compose","route":..,"input":<string>}       -> compose.invoke, append the output
//!   {"op":"set","value":<json>}                        -> object.set("value", ..)
//!   {"op":"set-at","path":..,"value":<json>}           -> object.set-at(path, "value", ..)
//!   {"op":"publish","topic":..,"name":..,"data":<string, default "">} -> event.publish
//!   {"op":"set-at-if","path":..,"value":<json>,"expected":<json, optional>} -> object.set-at-if(path, "value", ..)
//!   {"op":"remove","name":..}                          -> object.remove
//!   {"op":"remove-at","path":..,"name":..}             -> object.remove-at
//!   {"op":"set-bytes-at","path":..,"content_type":..,"data":<string>} -> object.set-bytes-at(path, content_type, data bytes)
//!   {"op":"method"}                                    -> append request.method()
//!   {"op":"header","name":..}                          -> append request.header(name), or ERR:<code>:<message>;
//!   {"op":"trap"}                                      -> a Wasm trap
//!   {"op":"fail","code":..,"message":..}               -> return an invocation-error
//!
//! A setter, write or compose that fails does not stop the script: `ERR:<code>:<message>;` is
//! appended and the run goes on.
#[allow(warnings)]
mod bindings;
#[path = "../../http-probe/src/ops.rs"]
mod ops;

use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        ops::run(input)
    }
}

bindings::export!(Component with_types_in bindings);
