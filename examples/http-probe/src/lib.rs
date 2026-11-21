//! `http-probe`: a test verb for the HTTP verb frame (ADR-0161). Its input is a JSON array of ops,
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
//!   {"op":"method"}                                    -> append request.method()
//!   {"op":"header","name":..}                          -> append request.header(name), or ERR:<code>:<message>;
//!   {"op":"trap"}                                      -> a Wasm trap
//!   {"op":"fail","code":..,"message":..}               -> return an invocation-error
//!
//! The ops behind a token of their own (`publish`, `set-at-if`, `remove`, `remove-at`, `set-bytes-at`) are in
//! `examples/http-probe-gated`, so this component imports only what `verb-http-handler` brings with it.
//! The interpreter is `ops.rs`, shared by both.
//!
//! A setter, write or compose that fails does not stop the script: `ERR:<code>:<message>;` is
//! appended and the run goes on.
#[allow(warnings)]
mod bindings;
mod ops;

use bindings::{Guest, InvocationError, Payload};

struct Component;

impl Guest for Component {
    fn invoke(input: Payload) -> Result<Payload, InvocationError> {
        ops::run(input)
    }
}

bindings::export!(Component with_types_in bindings);
