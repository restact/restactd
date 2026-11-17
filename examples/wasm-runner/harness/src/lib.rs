//! Native test harness for the wasm-runner component pair.
//!
//! - [`artifact`]: where the components are loaded from.
//! - [`frame`]: the frame and envelope byte layouts.
//! - [`doubles`]: deterministic stand-ins for the eight host interfaces, with a call trace.
//! - [`pair`]: the compiler and runtime builds, driven one frame at a time.
//! - [`tree`]: a composition tree's fuel ledger and the driver that runs a tree through the pair.
//! - [`direct`]: a verb run natively in restactd's engine shape, the reference for parity.
//! - [`validate_trap`]: the host's answer when a VALIDATE traps instead of returning a frame.
//! - [`pulley`]: native pulley32 cross-compilation, for artifacts the runner did not make.
//! - [`wasi_fixtures`]: hand-written components that drive WASI imports at and past their caps.
//! - [`calibration_shapes`]: the generated components `tests/calibrate.rs` measures.
//! - [`fixtures`]: the verbs and hand-written components the tests feed in.

pub mod artifact;
pub mod bindings;
pub mod calibration_shapes;
// One source for restactd's compiled-unit count, shared with the runner.
#[path = "../../../../host/src/wasm_exec/component_count.rs"]
pub mod component_count;
pub mod direct;
pub mod doubles;
pub mod engine;
pub mod fixtures;
pub mod frame;
pub mod pair;
pub mod pulley;
pub mod tree;
pub mod validate_trap;
pub mod wasi_fixtures;

pub use doubles::{Doubles, Trace};
pub use engine::{Env, Inv, Reply};
pub use frame::{Envelope, RunHeader};
pub use pair::{Pair, Validated, ValidateOpts};

/// The component shapes of `tests/pool-parity.json`, shared with the runner crate's unit tests.
#[path = "../../src/pool_shapes.rs"]
pub mod pool_shapes;
