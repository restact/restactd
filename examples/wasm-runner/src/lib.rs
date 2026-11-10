//! `wasm-runner` — spike (restactd#1257). A wasm32-wasip2 component whose frame
//! "script" is an uploaded REST:ACT component; it compiles that component to
//! Pulley bytecode with an embedded Cranelift and interprets it under Wasmtime's
//! own fuel and memory limits. Frame layout and modes match js-runner (ADR-0024).
//!
//! Spike scope: the runner's world is `plugin-compose`, so it forwards `host` and
//! `compose` only; an inner component that imports anything else is refused at
//! validate with `disallowed-import`.

mod platform;

wit_bindgen::generate!({
    path: "../../wit",
    world: "rest-act:plugin/plugin-compose",
});

use rest_act::plugin::{compose as outer_compose, host as outer_host};

mod inner {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "rest-act:plugin/plugin-compose",
    });
}
use inner::rest_act::plugin::{compose, host, types};

use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, ResourceLimiter, Store, Trap};

const FRAME_PREFIX: [u8; 2] = [0x52, 0x41];
const FRAME_RUN: u8 = 0x01;
const FRAME_VALIDATE: u8 = 0x02;

/// Fuel per invocation of the inner component (Wasmtime fuel ~ one unit per wasm op).
const INNER_FUEL: u64 = 2_000_000_000;
/// Linear-memory cap for the inner component, matching the script heap (ADR-0126 D5).
const INNER_MEMORY_BYTES: usize = 24 * 1024 * 1024;
/// The only imports an inner component may declare.
const ALLOWED_IMPORTS: &[&str] = &[
    "rest-act:plugin/types@0.1.0",
    "rest-act:plugin/host@0.1.0",
    "rest-act:plugin/compose@0.1.0",
];
/// WASI p2 interfaces a std guest imports even when unused; restactd links them with
/// inert stdio/env/fs. shortcut: linked as traps here, a shipped runner needs that inert shim.
const ALLOWED_WASI_PREFIXES: &[&str] = &["wasi:cli/", "wasi:io/", "wasi:clocks/", "wasi:filesystem/", "wasi:random/"];

fn import_allowed(name: &str) -> bool {
    ALLOWED_IMPORTS.contains(&name) || ALLOWED_WASI_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn err(code: &str, message: impl Into<String>) -> InvocationError {
    InvocationError { code: code.to_string(), message: message.into() }
}

fn parse_frame(payload: &[u8]) -> Result<(u8, &[u8], &[u8]), &'static str> {
    if payload.len() < 7 || payload[0..2] != FRAME_PREFIX {
        return Err("missing or unrecognized script frame");
    }
    let len = u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]) as usize;
    let rest = &payload[7..];
    if len > rest.len() {
        return Err("frame script length out of bounds");
    }
    Ok((payload[2], &rest[..len], &rest[len..]))
}

struct State {
    memory_denied: bool,
}

impl ResourceLimiter for State {
    fn memory_growing(&mut self, _current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        let ok = desired <= INNER_MEMORY_BYTES;
        self.memory_denied |= !ok;
        Ok(ok)
    }
    fn table_growing(&mut self, _current: usize, desired: usize, _max: Option<usize>) -> wasmtime::Result<bool> {
        Ok(desired <= 10_000)
    }
}

impl types::Host for State {}

impl host::Host for State {
    fn log(&mut self, level: types::LogLevel, message: String) {
        use rest_act::plugin::types::LogLevel as L;
        let level = match level {
            types::LogLevel::Trace => L::Trace,
            types::LogLevel::Debug => L::Debug,
            types::LogLevel::Info => L::Info,
            types::LogLevel::Warn => L::Warn,
            types::LogLevel::Error => L::Error,
        };
        outer_host::log(level, &message);
    }
}

impl compose::Host for State {
    fn invoke(&mut self, verb: String, input: Vec<u8>) -> Result<Vec<u8>, types::InvocationError> {
        outer_compose::invoke(&verb, &input).map_err(|e| types::InvocationError { code: e.code, message: e.message })
    }
}

fn engine() -> Result<Engine, InvocationError> {
    let mut cfg = Config::new();
    cfg.target("pulley32").map_err(|e| err("internal", e.to_string()))?;
    cfg.consume_fuel(true);
    cfg.signals_based_traps(false);
    cfg.memory_reservation(0);
    cfg.memory_guard_size(0);
    cfg.memory_reservation_for_growth(0);
    cfg.memory_init_cow(false);
    Engine::new(&cfg).map_err(|e| err("internal", e.to_string()))
}

/// Compile the uploaded bytes and check its imports against the allowlist.
fn compile(engine: &Engine, bytes: &[u8]) -> Result<Component, InvocationError> {
    #[cfg(feature = "compiler")]
    let component = Component::new(engine, bytes);
    // SAFETY (spike only): the runtime-only variant trusts a Pulley artifact precompiled
    // elsewhere; untrusted bytes here would be memory-unsafe inside the runner.
    #[cfg(not(feature = "compiler"))]
    let component = unsafe { Component::deserialize(engine, bytes) };
    let component = component.map_err(|e| err("invalid-component", format!("{e:#}")))?;
    let ty = component.component_type();
    for (name, _) in ty.imports(engine) {
        if !import_allowed(name) {
            return Err(err("disallowed-import", format!("component imports `{name}`")));
        }
    }
    Ok(component)
}

fn validate(bytes: &[u8]) -> Result<Vec<u8>, InvocationError> {
    let engine = engine()?;
    let component = compile(&engine, bytes)?;
    // The compiler build hands back the Pulley artifact for the host to store and pass to
    // the runtime-only build's FRAME_RUN.
    if cfg!(feature = "compiler") {
        return component.serialize().map_err(|e| err("internal", e.to_string()));
    }
    Ok(Vec::new())
}

fn run(bytes: &[u8], input: &[u8]) -> Result<Vec<u8>, InvocationError> {
    let engine = engine()?;
    let component = compile(&engine, bytes)?;
    let mut linker = Linker::<State>::new(&engine);
    inner::PluginCompose::add_to_linker::<_, HasSelf<_>>(&mut linker, |s| s)
        .map_err(|e| err("internal", e.to_string()))?;
    // Only the allowlisted WASI imports remain unlinked here (compile() refused the rest).
    linker.define_unknown_imports_as_traps(&component).map_err(|e| err("internal", e.to_string()))?;
    let mut store = Store::new(&engine, State { memory_denied: false });
    store.limiter(|s| s);
    store.set_fuel(INNER_FUEL).map_err(|e| err("internal", e.to_string()))?;

    let classify = |store: &Store<State>, e: wasmtime::Error| -> InvocationError {
        if store.data().memory_denied {
            return err("memory-limit", "component memory limit exceeded");
        }
        match e.downcast_ref::<Trap>() {
            Some(Trap::OutOfFuel) => err("cpu-budget", "component CPU budget exhausted"),
            _ => err("trap", format!("{e:#}")),
        }
    };
    let verb = match inner::PluginCompose::instantiate(&mut store, &component, &linker) {
        Ok(v) => v,
        Err(e) => return Err(classify(&store, e)),
    };
    match verb.call_invoke(&mut store, &input.to_vec()) {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(err(&e.code, e.message)),
        Err(e) => Err(classify(&store, e)),
    }
}

struct Runner;

impl Guest for Runner {
    fn invoke(payload: Payload) -> Result<Payload, InvocationError> {
        let (mode, bytes, input) = parse_frame(&payload).map_err(|m| err("internal", m))?;
        match mode {
            FRAME_RUN => run(bytes, input),
            FRAME_VALIDATE => validate(bytes),
            _ => Err(err("internal", "unknown script frame mode")),
        }
    }
}

export!(Runner);
