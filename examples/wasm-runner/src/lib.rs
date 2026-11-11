//! `wasm-runner`: a trusted pair of `wasm32-wasip2` components that run an uploaded REST:ACT
//! component as data, on Pulley, under fuel and memory limits (ADR-0162).
//!
//! * The compiler build (`--features compiler`, the default) answers `FRAME_VALIDATE`: it checks the
//!   component's imports, compiles it to a Pulley artifact and returns the artifact, its sha256 and
//!   its import names.
//! * The runtime build (`--no-default-features`) answers `FRAME_RUN`: it checks the artifact's
//!   sha256 against the header, deserializes only after that matches, and runs it.
//!
//! Each build answers `internal` to the other's mode. The frame is the ADR-0024 outer frame; the
//! script segments are in `frame.rs`.
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// The compiler build uses the validate half of the shared modules and none of the run half; the
// runtime build is held to dead-code checks item by item.
#![cfg_attr(feature = "compiler", allow(dead_code))]

#[cfg(feature = "compiler")]
mod compile;
mod codes;
mod config;
mod frame;
mod limits;
mod policy;
#[cfg(not(feature = "compiler"))]
mod artifact;
#[cfg(not(feature = "compiler"))]
mod run;
mod stub_host;

/// The inner side: Wasmtime's bindings over the superset world, with every import fallible so a
/// stub or a forwarder can trap.
pub(crate) mod inner {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "rest-act:plugin/plugin-object-compose-event-llm",
        imports: { default: trappable },
    });
}

#[cfg(feature = "compiler")]
wit_bindgen::generate!({
    path: "../../wit",
    world: "rest-act:plugin/plugin",
});

#[cfg(not(feature = "compiler"))]
wit_bindgen::generate!({
    path: "../../wit",
    world: "rest-act:plugin/plugin-object-compose-event-llm",
});

// After `generate!`: its `export!` macro is in textual scope only below it.
mod platform;

struct Runner;

impl Guest for Runner {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        dispatch(&payload).map_err(|f| InvocationError { code: f.code, message: f.message })
    }
}

fn dispatch(payload: &[u8]) -> Result<Vec<u8>, codes::Failure> {
    let outer = frame::parse_outer(payload)?;
    match outer.mode {
        #[cfg(feature = "compiler")]
        frame::MODE_VALIDATE => {
            if !outer.input.is_empty() {
                return Err(codes::err(codes::INTERNAL, "VALIDATE takes no input"));
            }
            compile::validate(outer.script)
        }
        #[cfg(not(feature = "compiler"))]
        frame::MODE_RUN => run::run(outer.script, outer.input),
        _ => Err(frame::unsupported_mode()),
    }
}

