//! The two runner components, hosted natively the way a JavaScript host would drive them: one
//! frame in, one answer out, with the doubles standing behind the imports.
use std::sync::OnceLock;

use wasmtime::component::types::ComponentItem;
use wasmtime::component::Component;
use wasmtime::Engine;

use crate::artifact;
use crate::doubles::Doubles;
use crate::engine::{self, Env, Inv, Reply, OUTER_TRAP};
use crate::validate_trap;
use crate::frame::{self, Envelope, RunHeader};

/// What the outer store may grow to. The runner declares its own linear-memory maximum; this only
/// keeps a runaway runner from taking the test machine.
const OUTER_MEMORY: usize = 2112 * 1024 * 1024;

/// What one VALIDATE call can be told about its host.
#[derive(Clone, Copy, Debug, Default)]
pub struct ValidateOpts {
    /// The outer store's memory cap; the default is the runner's whole declared maximum.
    pub memory: Option<usize>,
    /// The outer engine's wasm stack limit, for a trap that is not about memory. This compiles the
    /// compiler build on a second engine, so it is slow.
    pub max_wasm_stack: Option<usize>,
}

/// A VALIDATE's answer and what the host saw around it.
pub struct Validated {
    /// The envelope, or the refusal: a trapped call is mapped as ADR-0162 H14 says.
    pub result: Result<Envelope, Inv>,
    /// The compiler's stderr, the first `validate_trap::CAPTURE_BYTES` of it.
    pub capture: Vec<u8>,
    /// The outer limiter refused a growth, so the declared maximum did not stop the compile.
    pub denied: bool,
    pub peak_pages: u64,
    /// The raw trap, kept for diagnosis.
    pub trap: Option<String>,
}

pub struct Pair {
    engine: Engine,
    compiler: Component,
    runner: Component,
}

static PAIR: OnceLock<Result<Pair, String>> = OnceLock::new();

impl Pair {
    /// Load and compile both components once per test binary. A missing or invalid component fails
    /// the calling test with the reason.
    pub fn get() -> &'static Pair {
        PAIR.get_or_init(Self::load).as_ref().unwrap_or_else(|e| panic!("{e}"))
    }

    fn load() -> Result<Pair, String> {
        let engine = engine::ticking(Engine::new(&outer_config(16 * 1024 * 1024)).map_err(|e| format!("outer engine: {e:#}"))?);
        let comp = |file: &str| -> Result<Component, String> {
            let bytes = artifact::load(file)?;
            Component::new(&engine, &bytes).map_err(|e| format!("{file} does not compile as a component: {e:#}"))
        };
        Ok(Pair { compiler: comp(artifact::COMPILER_FILE)?, runner: comp(artifact::RUNNER_FILE)?, engine })
    }

    /// The top-level import names of the runtime build's own component, as declared, versions included.
    pub fn runner_imports(&self) -> Vec<String> {
        self.runner.component_type().imports(&self.engine).map(|(n, _)| n.to_string()).collect()
    }

    /// The functions the runtime build imports from the instance `name`; its types are left out.
    pub fn runner_imported_functions(&self, name: &str) -> Vec<String> {
        let ty = self.runner.component_type();
        let instance = ty.imports(&self.engine).find(|(n, _)| *n == name).map(|(_, e)| e.ty);
        let Some(ComponentItem::ComponentInstance(instance)) = instance else {
            panic!("the runtime build imports no instance {name}");
        };
        instance
            .exports(&self.engine)
            .filter(|(_, e)| matches!(e.ty, ComponentItem::ComponentFunc(_)))
            .map(|(n, _)| n.to_string())
            .collect()
    }

    /// The top-level import names of the compiler build's own component, as declared.
    pub fn compiler_imports(&self) -> Vec<String> {
        self.compiler.component_type().imports(&self.engine).map(|(n, _)| n.to_string()).collect()
    }

    /// Send a frame to the compiler build.
    pub fn compiler_call(&self, frame: &[u8], env: &Env, doubles: Doubles) -> Reply {
        engine::invoke(&self.engine, &self.compiler, frame, env, doubles, OUTER_MEMORY, None, false)
    }

    /// Send a frame to the runtime build.
    pub fn runner_call(&self, frame: &[u8], env: &Env, doubles: Doubles) -> Reply {
        engine::invoke(&self.engine, &self.runner, frame, env, doubles, OUTER_MEMORY, None, false)
    }

    /// VALIDATE `component` in a fresh compiler instance. An answer that is not an envelope is a
    /// test failure, never an `Inv`.
    pub fn validate(&self, component: &[u8]) -> Result<Envelope, Inv> {
        self.validate_in(component, &Env::default())
    }

    pub fn validate_in(&self, component: &[u8], env: &Env) -> Result<Envelope, Inv> {
        self.validate_traced(component, env, ValidateOpts::default()).result
    }

    /// VALIDATE with the compiler's stderr captured. A trap that is not the host's own deadline is
    /// answered by `validate_trap::classify`, as a host without a frame to read would.
    pub fn validate_traced(&self, component: &[u8], env: &Env, opts: ValidateOpts) -> Validated {
        let frame = frame::validate_frame(component);
        let memory = opts.memory.unwrap_or(OUTER_MEMORY);
        let called = match opts.max_wasm_stack {
            None => engine::invoke_called(&self.engine, &self.compiler, &frame, env, Doubles::default(), memory, None, false, Some(validate_trap::CAPTURE_BYTES)),
            Some(stack) => {
                let engine = engine::ticking(Engine::new(&outer_config(stack)).unwrap_or_else(|e| panic!("outer engine: {e:#}")));
                let bytes = artifact::load(artifact::COMPILER_FILE).unwrap_or_else(|e| panic!("{e}"));
                let compiler = Component::new(&engine, &bytes).unwrap_or_else(|e| panic!("the compiler does not compile: {e:#}"));
                engine::invoke_called(&engine, &compiler, &frame, env, Doubles::default(), memory, None, false, Some(validate_trap::CAPTURE_BYTES))
            }
        };
        let trap = called.trap.as_ref().map(|e| format!("{e:#}"));
        let host_deadline = called.trap.as_ref().and_then(|e| e.downcast_ref::<wasmtime::Trap>()).is_some_and(|t| matches!(t, wasmtime::Trap::Interrupt | wasmtime::Trap::OutOfFuel));
        let result = match called.reply.result {
            Ok(b) => Ok(Envelope::parse(&b).unwrap_or_else(|e| panic!("VALIDATE answered a malformed envelope: {e}"))),
            Err(e) if e.code == OUTER_TRAP && !host_deadline => Err(validate_trap::classify(&called.stderr, false)),
            Err(e) => Err(e),
        };
        Validated { result, capture: called.stderr, denied: called.denied, peak_pages: called.peak as u64 / 65_536, trap }
    }

    /// RUN `artifact` with a header built from `header`, in a fresh runner instance.
    pub fn run(&self, header: &RunHeader, artifact: &[u8], input: &[u8], doubles: Doubles) -> Reply {
        self.runner_call(&frame::run_frame(header, artifact, input), &Env::default(), doubles)
    }

    /// RUN `artifact` in an HTTP frame (mode `0x03`): the same header, artifact and limits.
    pub fn run_http(&self, header: &RunHeader, artifact: &[u8], input: &[u8], doubles: Doubles) -> Reply {
        self.runner_call(&frame::run_frame_mode(frame::MODE_HTTP, header, artifact, input), &Env::default(), doubles)
    }

    /// RUN an envelope's own artifact in an HTTP frame under its own hash.
    pub fn run_envelope_http(&self, env: &Envelope, fuel: u64, memory: u64, input: &[u8], doubles: Doubles) -> Reply {
        let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fuel, memory) };
        self.run_http(&header, &env.artifact, input, doubles)
    }

    /// RUN `artifact` under the outer WASI `env`.
    pub fn run_in(&self, header: &RunHeader, artifact: &[u8], input: &[u8], env: &Env, doubles: Doubles) -> Reply {
        self.runner_call(&frame::run_frame(header, artifact, input), env, doubles)
    }

    /// RUN an envelope's own artifact under its own hash.
    pub fn run_envelope(&self, env: &Envelope, fuel: u64, memory: u64, input: &[u8], doubles: Doubles) -> Reply {
        let header = RunHeader { expected_sha256: env.sha256, ..RunHeader::new(&env.artifact, fuel, memory) };
        self.run(&header, &env.artifact, input, doubles)
    }

    /// Send several RUN frames to ONE runner instance, in order. A host never does this (every RUN
    /// gets a fresh instance); the harness does, to show the runner keeps no verdict between frames.
    pub fn run_frames_on_one_instance(&self, frames: &[Vec<u8>]) -> Vec<Result<Vec<u8>, Inv>> {
        engine::invoke_many(&self.engine, &self.runner, frames, Doubles::default(), OUTER_MEMORY)
    }
}

/// The outer engine the runner components run in: the harness's own, not restactd's.
fn outer_config(max_wasm_stack: usize) -> wasmtime::Config {
    let mut c = engine::restactd_config();
    // The runners are wasm built for the host's own use, not untrusted uploads: fuel is off,
    // and a deep native stack is provided by the call thread.
    c.consume_fuel(false);
    c.allocation_strategy(wasmtime::InstanceAllocationStrategy::OnDemand);
    c.async_stack_size(32 * 1024 * 1024);
    c.max_wasm_stack(max_wasm_stack);
    c
}
