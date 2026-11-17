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

#[cfg(feature = "compiler")]
mod compile;
// One source for restactd's compiled-unit count, so the runner refuses what restactd refuses.
#[cfg(feature = "compiler")]
#[path = "../../../host/src/wasm_exec/component_count.rs"]
mod component_count;
mod codes;
mod config;
mod frame;
#[cfg_attr(feature = "compiler", allow(dead_code))]
mod limits;
mod policy;
#[cfg(all(test, feature = "compiler"))]
mod pool_shapes;
#[cfg(not(feature = "compiler"))]
mod artifact;
#[cfg(not(feature = "compiler"))]
mod run;
#[cfg(feature = "compiler")]
mod stub_host;
mod wasi;
#[cfg(not(feature = "compiler"))]
mod forward;
#[cfg(not(feature = "compiler"))]
mod fuel;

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

// The runtime build's world imports `fuel` from the runner-private package and the standard
// interfaces from `wit/`; `generate_all` generates the latter in the same pass.
#[cfg(not(feature = "compiler"))]
wit_bindgen::generate!({
    path: ["../../wit", "wit-runner"],
    world: "restactd:wasm-runner/runner",
    generate_all,
});

// After `generate!`: its `export!` macro is in textual scope only below it.
mod platform;
#[cfg(feature = "compiler")]
mod pool_parity;

struct Runner;

impl Guest for Runner {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        dispatch(payload).map_err(|f| InvocationError { code: f.code, message: f.message })
    }
}

// Each build uses one arm's bindings.
#[allow(unused_mut, unused_variables)]
fn dispatch(mut payload: Vec<u8>) -> Result<Vec<u8>, codes::Failure> {
    let outer = frame::parse_outer(&payload)?;
    let (mode, input_at, input_len) = (outer.mode, frame::OUTER_PREFIX + outer.script.len(), outer.input.len());
    match mode {
        #[cfg(feature = "compiler")]
        frame::MODE_VALIDATE => {
            if input_len != 0 {
                return Err(codes::err(codes::INTERNAL, "VALIDATE takes no input"));
            }
            compile::validate(&payload[frame::OUTER_PREFIX..])
        }
        #[cfg(not(feature = "compiler"))]
        frame::MODE_RUN => {
            run::run(payload, input_at)
        }
        _ => Err(frame::unsupported_mode()),
    }
}

