//! `FRAME_RUN` and `FRAME_HTTP`, in order: header, hash and load (`artifact.rs`), the mode's refusal,
//! store limits, instantiate against the forwarding linker, call `invoke`, classify the outcome, then
//! settle the frame's unused fuel. The two modes differ only in whether `request` and `response` are linked.
use wasmtime::component::{HasSelf, Linker};
use wasmtime::{Engine, Store, Trap};

use crate::artifact;
use crate::codes::{self, err, Failure, Handed, CPU_BUDGET, INTERNAL, MEMORY_LIMIT, TRAP};
use crate::config;
use crate::forward::ForwardHost;
use crate::frame;
use crate::fuel;
use crate::inner::rest_act::plugin::{event, host, identity, llm, object, request, response, types};
use crate::inner::PluginObjectComposeEventLlmHttpHandler;
use crate::limits::Limiter;
use crate::policy;
use crate::wasi::{self, InertWasi, MAX_HANDLES};

pub struct RunState {
    limiter: Limiter,
    pub(crate) host: ForwardHost,
    wasi: InertWasi,
}

fn to_host(s: &mut RunState) -> &mut ForwardHost {
    &mut s.host
}

/// The forwarding linker, one interface at a time so the two HTTP ones are left out of a plain frame.
/// The verb never reaches the runner's `fuel` import: only its own `compose` is bound, by `link_compose`.
fn linker(engine: &Engine, http: bool) -> Result<Linker<RunState>, Failure> {
    let internal = |e: wasmtime::Error| err(INTERNAL, codes::cut(format!("{e:#}")));
    let mut linker = Linker::<RunState>::new(engine);
    types::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    host::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    // `compose` is the runner's own: it lends the store's fuel to the tree.
    fuel::link_compose(&mut linker).map_err(internal)?;
    object::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    event::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    llm::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    identity::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    if http {
        request::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
        response::add_to_linker::<_, HasSelf<ForwardHost>>(&mut linker, to_host).map_err(internal)?;
    }
    wasi::add_to_linker(&mut linker, |s: &mut RunState| &mut s.wasi).map_err(internal)?;
    Ok(linker)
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
/// script part, which is then drained away, so the input is held once and never copied. `http` is the
/// HTTP frame: only there may the verb reach `request` and `response`.
pub fn run(mut frame: Vec<u8>, input_at: usize, http: bool) -> Result<Vec<u8>, Failure> {
    let internal = |e: wasmtime::Error| err(INTERNAL, codes::cut(format!("{e:#}")));
    let header = frame::parse_run_header(&frame[frame::OUTER_PREFIX..input_at])?;
    let engine = config::engine()?;
    let component = artifact::load_artifact(&engine, &header.expected_sha256, header.artifact)?;
    // The host chose the mode, so an HTTP artifact in a plain frame is the host's mistake, not the verb's.
    // Refusing here keeps it from surfacing as a verb trap at instantiate.
    if !http {
        let declared = component
            .component_type()
            .imports(&engine)
            .map(|(name, _)| name.to_string())
            .find(|n| policy::is_http_interface(n));
        if let Some(name) = declared {
            return Err(err(
                INTERNAL,
                codes::cut(format!("the artifact imports '{name}', which runs only in an HTTP frame (mode 0x03)")),
            ));
        }
    }
    let (grant, memory) = (header.fuel, header.memory);
    // Wasmtime holds its own copy of the artifact now, so the script part can go.
    frame.drain(..input_at);
    let input = frame;

    let max_memory = usize::try_from(memory).map_err(|_| err(INTERNAL, "memory cap does not fit this platform"))?;
    let mut store = Store::new(
        &engine,
        RunState {
            limiter: Limiter::new(max_memory),
            host: ForwardHost { handed: Handed::default() },
            wasi: InertWasi::new(),
        },
    );
    // From here a store exists, so every path ends in one settle: the host charges the grant of a frame
    // that never settles, and what the frame did not use is how it gives the rest back.
    let outcome = execute(&mut store, &engine, &component, &input, grant, http).map_err(|e| match e {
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
fn execute(
    store: &mut Store<RunState>,
    engine: &wasmtime::Engine,
    component: &wasmtime::component::Component,
    input: &Vec<u8>,
    grant: u64,
    http: bool,
) -> Result<Vec<u8>, Stop> {
    store.limiter(|s| &mut s.limiter);
    // One live handle is the store's own, so the cap leaves the guest MAX_HANDLES - 1.
    store.set_max_component_handles(MAX_HANDLES - 1);
    store.set_fuel(grant).map_err(Stop::Setup)?;

    let linker = linker(engine, http).map_err(Stop::Failed)?;

    let verb = match PluginObjectComposeEventLlmHttpHandler::instantiate(&mut *store, component, &linker) {
        Ok(v) => v,
        Err(e) => return Err(Stop::Failed(classify(&store.data().limiter, &e))),
    };
    match verb.call_invoke(&mut *store, input) {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) => Err(Stop::Failed(codes::gate(&store.data().host.handed, e.code, e.message))),
        Err(e) => Err(Stop::Failed(classify(&store.data().limiter, &e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The linker refuses shadowing, so defining a name it already holds fails.
    fn holds(l: &mut Linker<RunState>, name: &str) -> bool {
        l.root().func_wrap(name, |_, (): ()| Ok(())).is_err()
    }

    #[test]
    fn only_the_http_frame_links_request_and_response() {
        let engine = config::engine().unwrap();
        for http in [false, true] {
            let mut l = linker(&engine, http).unwrap();
            assert!(holds(&mut l, "rest-act:plugin/host@0.1.0"), "host, http={http}");
            for n in ["rest-act:plugin/request@0.1.0", "rest-act:plugin/response@0.1.0"] {
                assert_eq!(holds(&mut l, n), http, "{n}, http={http}");
            }
        }
    }
}
