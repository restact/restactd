//! `http-probe-gated`: `http-probe` plus the ops that need a token beyond `verb-http-handler` (events, `object-cas`,
//! `object-remove`, `object-binary-write`). Host tests and scripts deploy it; the conformance suite never does. The ops
//! are listed in `../http-probe/src/ops.rs`, which this crate builds with the `gated` feature.
#[rustfmt::skip]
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
