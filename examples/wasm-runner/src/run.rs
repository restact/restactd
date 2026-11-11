//! `FRAME_RUN`, in order: header, hash and load (`artifact.rs`), store limits, instantiate against the
//! forwarding linker, call `invoke`, classify the outcome.
use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Store, Trap};

use crate::artifact;
use crate::codes::{self, err, Failure, Handed, CPU_BUDGET, INTERNAL, MEMORY_LIMIT, TRAP};
use crate::config;
use crate::frame;
use crate::forward::ForwardHost;
use crate::inner::PluginObjectComposeEventLlm;
use crate::limits::Limiter;
use crate::wasi::{self, InertWasi, MAX_HANDLES};

pub struct RunState {
    limiter: Limiter,
    host: ForwardHost,
    wasi: InertWasi,
}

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
    let mut store = Store::new(&engine, RunState { limiter: Limiter::new(max_memory), host: ForwardHost { handed: Handed::default() }, wasi: InertWasi::new() });
    store.limiter(|s| &mut s.limiter);
    // One live handle is the store's own, so the cap leaves the guest MAX_HANDLES - 1.
    store.set_max_component_handles(MAX_HANDLES - 1);
    store.set_fuel(fuel).map_err(internal)?;

    let mut linker = Linker::<RunState>::new(&engine);
    PluginObjectComposeEventLlm::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, |s: &mut RunState| &mut s.host).map_err(internal)?;
    wasi::add_to_linker(&mut linker, |s: &mut RunState| &mut s.wasi).map_err(internal)?;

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
