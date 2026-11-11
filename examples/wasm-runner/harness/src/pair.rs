//! The two runner components, hosted natively the way a JavaScript host would drive them: one
//! frame in, one answer out, with the doubles standing behind the imports.
use std::sync::OnceLock;

use wasmtime::component::Component;
use wasmtime::Engine;

use crate::artifact;
use crate::doubles::Doubles;
use crate::engine::{self, Env, Inv, Reply};
use crate::frame::{self, Envelope, RunHeader};

/// What the outer store may grow to. The runner declares its own linear-memory maximum; this only
/// keeps a runaway runner from taking the test machine.
const OUTER_MEMORY: usize = 2112 * 1024 * 1024;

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
        let mut c = engine::restactd_config();
        // The runners are wasm built for the host's own use, not untrusted uploads: fuel is off,
        // and a deep native stack is provided by the call thread.
        c.consume_fuel(false);
        c.allocation_strategy(wasmtime::InstanceAllocationStrategy::OnDemand);
        c.async_stack_size(32 * 1024 * 1024);
        c.max_wasm_stack(16 * 1024 * 1024);
        let engine = engine::ticking(Engine::new(&c).map_err(|e| format!("outer engine: {e:#}"))?);
        let comp = |file: &str| -> Result<Component, String> {
            let bytes = artifact::load(file)?;
            Component::new(&engine, &bytes).map_err(|e| format!("{file} does not compile as a component: {e:#}"))
        };
        Ok(Pair { compiler: comp(artifact::COMPILER_FILE)?, runner: comp(artifact::RUNNER_FILE)?, engine })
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
        let reply = self.compiler_call(&frame::validate_frame(component), env, Doubles::default());
        reply.result.map(|b| Envelope::parse(&b).unwrap_or_else(|e| panic!("VALIDATE answered a malformed envelope: {e}")))
    }

    /// RUN `artifact` with a header built from `header`, in a fresh runner instance.
    pub fn run(&self, header: &RunHeader, artifact: &[u8], input: &[u8], doubles: Doubles) -> Reply {
        self.runner_call(&frame::run_frame(header, artifact, input), &Env::default(), doubles)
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
