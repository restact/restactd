//! `http-probe-query`: `http-probe` plus `request.query` and `request.query-all`, the one token (`verb-http-query`) the
//! `OPT/HTTPV-QUERY-READ`, `-STAR` and `-FRAMES` conformance checks need and no other. It imports nothing behind another token, so a server that
//! advertises `verb-http-query` accepts it. The ops are listed in `../http-probe/src/ops.rs`, built here with the
//! `query` feature.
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
