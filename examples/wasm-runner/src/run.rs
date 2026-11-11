//! `FRAME_RUN`, in order: header, hash and load (`artifact.rs`), store limits, instantiate against the
//! forwarding linker, call `invoke`, classify the outcome.
use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Store, Trap};

use crate::artifact;
use crate::codes::{self, err, Failure, Handed, CPU_BUDGET, INTERNAL, MEMORY_LIMIT, TRAP};
use crate::config;
use crate::frame;
use crate::inner::rest_act::plugin::{compose, host, types};
use crate::inner::PluginObjectComposeEventLlm;
use crate::limits::Limiter;
use crate::stub_host::{stub_wasi, trap_interfaces};
use crate::rest_act::plugin::{compose as outer_compose, host as outer_host};

/// Forwards the interfaces a verb is granted to the host's own imports. A runner code an import hands
/// back is remembered for the minted-code gate.
pub struct ForwardHost {
    handed: Handed,
}

pub struct RunState {
    limiter: Limiter,
    host: ForwardHost,
}

impl types::Host for ForwardHost {}

impl host::Host for ForwardHost {
    fn log(&mut self, level: types::LogLevel, message: String) -> wasmtime::Result<()> {
        use crate::rest_act::plugin::types::LogLevel as L;
        let level = match level {
            types::LogLevel::Trace => L::Trace,
            types::LogLevel::Debug => L::Debug,
            types::LogLevel::Info => L::Info,
            types::LogLevel::Warn => L::Warn,
            types::LogLevel::Error => L::Error,
        };
        outer_host::log(level, &message);
        Ok(())
    }
}

impl compose::Host for ForwardHost {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> wasmtime::Result<Result<Vec<u8>, types::InvocationError>> {
        Ok(outer_compose::invoke(&verb, &input).map_err(|e| {
            self.handed.note(&e.code, &e.message);
            types::InvocationError { code: e.code, message: e.message }
        }))
    }
}

// The remaining four interfaces trap until they are forwarded.
trap_interfaces!(ForwardHost);

fn classify(limiter: &Limiter, e: &wasmtime::Error) -> Failure {
    // A refused growth outranks fuel: a verb that grows past its cap and then loops ran out of
    // memory, as restactd answers it.
    if limiter.denied() {
        return err(MEMORY_LIMIT, "memory limit exceeded");
    }
    match e.downcast_ref::<Trap>() {
        Some(Trap::OutOfFuel) => err(CPU_BUDGET, "CPU budget exhausted"),
        // The wasm stack is bounded guest memory, so unbounded recursion is a memory overrun.
        Some(Trap::StackOverflow) => err(MEMORY_LIMIT, "memory limit exceeded"),
        // A trap is named as restactd names it, without the backtrace and the verb's function names.
        Some(trap) => err(TRAP, format!("{trap:?}")),
        None => err(TRAP, codes::cut(e.to_string())),
    }
}

/// `frame` is the whole outer frame and `input_at` where its input starts. The artifact is loaded from the
/// script part, which is then drained away, so the input is held once and never copied.
pub fn run(mut frame: Vec<u8>, input_at: usize) -> Result<Vec<u8>, Failure> {
    let internal = |e: wasmtime::Error| err(INTERNAL, codes::cut(format!("{e:#}")));
    let header = frame::parse_run_header(&frame[frame::OUTER_PREFIX..input_at])?;
    let engine = config::engine()?;
    let component = artifact::load_artifact(&engine, &header.expected_sha256, header.artifact)?;
    let (fuel, memory) = (header.fuel, header.memory);
    // Wasmtime holds its own copy of the artifact now, so the script part can go.
    frame.drain(..input_at);
    let input = frame;

    let max_memory = usize::try_from(memory).map_err(|_| err(INTERNAL, "memory cap does not fit this platform"))?;
    let mut store = Store::new(&engine, RunState { limiter: Limiter::new(max_memory), host: ForwardHost { handed: Handed::default() } });
    store.limiter(|s| &mut s.limiter);
    store.set_fuel(fuel).map_err(internal)?;

    let mut linker = Linker::<RunState>::new(&engine);
    PluginObjectComposeEventLlm::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, |s: &mut RunState| &mut s.host).map_err(internal)?;
    // Inner WASI imports link as functions that trap. `rest-act:` members are never stubbed.
    stub_wasi(&mut linker, &engine, &component).map_err(internal)?;

    let verb = match PluginObjectComposeEventLlm::instantiate(&mut store, &component, &linker) {
        Ok(v) => v,
        Err(e) if store.data().limiter.denied() || e.downcast_ref::<Trap>().is_some() => return Err(classify(&store.data().limiter, &e)),
        Err(e) => return Err(internal(e)),
    };
    match verb.call_invoke(&mut store, &input) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(codes::gate(&store.data().host.handed, e.code, e.message)),
        Err(e) => Err(classify(&store.data().limiter, &e)),
    }
}
