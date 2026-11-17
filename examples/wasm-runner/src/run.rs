//! `FRAME_RUN`, in order: header, hash and load (`artifact.rs`), store limits, instantiate against the
//! forwarding linker, call `invoke`, classify the outcome, then settle the frame's unused fuel.
use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Store, Trap};

use crate::artifact;
use crate::codes::{self, err, Failure, Handed, CPU_BUDGET, INTERNAL, MEMORY_LIMIT, TRAP};
use crate::config;
use crate::frame;
use crate::forward::ForwardHost;
use crate::fuel;
use crate::inner::rest_act::plugin;
use crate::inner::PluginObjectComposeEventLlm;
use crate::limits::Limiter;
use crate::wasi::{self, InertWasi, MAX_HANDLES};

pub struct RunState {
    limiter: Limiter,
    pub(crate) host: ForwardHost,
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
    let (grant, memory) = (header.fuel, header.memory);
    // Wasmtime holds its own copy of the artifact now, so the script part can go.
    frame.drain(..input_at);
    let input = frame;

    let max_memory = usize::try_from(memory).map_err(|_| err(INTERNAL, "memory cap does not fit this platform"))?;
    let mut store = Store::new(&engine, RunState { limiter: Limiter::new(max_memory), host: ForwardHost { handed: Handed::default() }, wasi: InertWasi::new() });
    // From here a store exists, so every path ends in one settle: the host charges the grant of a frame
    // that never settles, and what the frame did not use is how it gives the rest back.
    let outcome = execute(&mut store, &engine, &component, &input, grant).map_err(|e| match e {
        Stop::Setup(e) => internal(e),
        Stop::Failed(f) => f,
    });
    fuel::settle(store.get_fuel().unwrap_or(0));
    outcome
}

enum Stop {
    Setup(wasmtime::Error),
    Failed(Failure),
}

// The generated `call_invoke` takes the payload as `&Vec<u8>`.
#[allow(clippy::ptr_arg)]
fn execute(store: &mut Store<RunState>, engine: &wasmtime::Engine, component: &wasmtime::component::Component, input: &Vec<u8>, grant: u64) -> Result<Vec<u8>, Stop> {
    store.limiter(|s| &mut s.limiter);
    // One live handle is the store's own, so the cap leaves the guest MAX_HANDLES - 1.
    store.set_max_component_handles(MAX_HANDLES - 1);
    store.set_fuel(grant).map_err(Stop::Setup)?;

    // One interface at a time: `compose` is the runner's own (it lends the store's fuel to the tree),
    // and the rest forward to the runner's imports of the same name.
    let mut linker = Linker::<RunState>::new(engine);
    fn host(s: &mut RunState) -> &mut ForwardHost {
        &mut s.host
    }
    plugin::host::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, host).map_err(Stop::Setup)?;
    plugin::object::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, host).map_err(Stop::Setup)?;
    plugin::identity::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, host).map_err(Stop::Setup)?;
    plugin::event::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, host).map_err(Stop::Setup)?;
    plugin::llm::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, host).map_err(Stop::Setup)?;
    fuel::link_compose(&mut linker).map_err(Stop::Setup)?;
    wasi::add_to_linker(&mut linker, |s: &mut RunState| &mut s.wasi).map_err(Stop::Setup)?;

    let verb = match PluginObjectComposeEventLlm::instantiate(&mut *store, component, &linker) {
        Ok(v) => v,
        Err(e) => return Err(Stop::Failed(classify(&store.data().limiter, &e))),
    };
    match verb.call_invoke(&mut *store, input) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(Stop::Failed(codes::gate(&store.data().host.handed, e.code, e.message))),
        Err(e) => Err(Stop::Failed(classify(&store.data().limiter, &e))),
    }
}
