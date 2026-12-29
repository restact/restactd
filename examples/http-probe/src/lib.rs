//! `http-probe`: a test verb for the HTTP verb frame (ADR-0161). The ops it runs are listed in `ops.rs`; this
//! component has none of the ops that need a token beyond `verb-http-handler`, which `http-probe-gated` and
//! `http-probe-query` add.
#[rustfmt::skip]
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
