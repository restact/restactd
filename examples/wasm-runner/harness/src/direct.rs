//! "Direct" mode: a verb run natively under restactd's engine shape, with the same doubles. It is
//! the reference side of every parity test. It shares restactd's engine config, import policy,
//! trap classification (limiter denial, fuel, stack overflow) and limiter accounting for memory
//! and tables, with the table cap fixed at 100,000 elements rather than read from configuration, and
//! restactd's 10,000-handle cap on the resource table and the store.
//! It does not share the linker's clamps on the monotonic clock, output streams and poll, so a
//! test of those must not read direct mode as "what restactd answers".
use std::sync::OnceLock;

use wasmtime::component::Component;
use wasmtime::Engine;

use crate::doubles::Doubles;
use crate::engine::{self, Env, Inv, Reply};
use crate::frame::{self, MAX_COMPONENT_BYTES};

/// restactd's import policy (`ALLOWED_IMPORT_PREFIXES`, `HOST_INTERFACES`), with the HTTP interfaces
/// granted as for a deployment that advertises `verb-http-handler` and declares `http`. The vector under
/// `examples/wasm-runner/tests/` is what keeps the runner and restactd themselves in step; this
/// copy only lets direct mode refuse what restactd refuses.
const ALLOWED_PREFIXES: &[&str] = &["rest-act:plugin/", "wasi:cli/", "wasi:io/", "wasi:clocks/", "wasi:filesystem/", "wasi:random/"];
const HOST_INTERFACES: &[&str] = &["types", "host", "compose", "object", "event", "identity", "llm", "request", "response"];

/// Mirrors `unlinked_import` in `host/src/wasm_exec/deploy.rs`: the backticked instance after
/// "component imports instance", plus the member after "instance export" when the linker names one.
fn unlinked_import(text: &str) -> String {
    let quoted = |after: &str| text.find(after).and_then(|i| text[i + after.len()..].strip_prefix(" `")?.split('`').next()).map(str::to_string);
    match quoted("component imports instance") {
        Some(iface) => match quoted("instance export") {
            Some(f) => format!("{iface} (function '{f}')"),
            None => iface,
        },
        None => text.to_string(),
    }
}

pub struct Direct {
    engine: Engine,
}

static DIRECT: OnceLock<Direct> = OnceLock::new();

impl Direct {
    pub fn get() -> &'static Direct {
        DIRECT.get_or_init(|| {
            let engine = Engine::new(&engine::restactd_config()).expect("restactd-shaped engine");
            Direct { engine: engine::ticking(engine) }
        })
    }

    /// restactd's deploy checks, in its order: size, count, compile, import allowlist.
    pub fn precheck(&self, wasm: &[u8]) -> Result<Component, Inv> {
        if wasm.len() > MAX_COMPONENT_BYTES {
            return Err(Inv::new("invalid-component", "component too large"));
        }
        crate::component_count::check_component_count(wasm, crate::component_count::DEFAULT_MAX_COMPONENT_FUNCTIONS)
            .map_err(|(_, e)| Inv::new("invalid-component", &e))?;
        let component = Component::new(&self.engine, wasm)
            .map_err(|e| Inv::new("invalid-component", &format!("{e:#}")))?;
        for (name, _) in component.component_type().imports(&self.engine) {
            let iface = name.split('@').next().unwrap_or(name);
            let allowed = ALLOWED_PREFIXES.iter().any(|p| iface.starts_with(p));
            let undefined = iface.strip_prefix("rest-act:plugin/").is_some_and(|n| !HOST_INTERFACES.contains(&n));
            if !allowed || undefined {
                return Err(Inv::new("disallowed-import", &frame::disallowed_import_message(name)));
            }
        }
        // restactd's link check: an interface or member the host's linker lacks is refused by name.
        let linked = engine::linker(&self.engine).and_then(|l| l.instantiate_pre(&component));
        if let Err(e) = linked {
            return Err(Inv::new("disallowed-import", &frame::disallowed_import_message(&unlinked_import(&format!("{e:#}")))));
        }
        Ok(component)
    }

    /// The component's top-level import names as declared, versions included.
    pub fn imports(&self, wasm: &[u8]) -> Vec<String> {
        let component = Component::new(&self.engine, wasm).expect("a component that compiles");
        component.component_type().imports(&self.engine).map(|(n, _)| n.to_string()).collect()
    }

    /// Run `wasm` under `fuel` with extra linker bindings, keeping what the store saw. Fuel comes
    /// back in `fuel_left`; a precheck refusal is the reply.
    pub fn run_hooked(&self, wasm: &[u8], input: &[u8], fuel: u64, memory: u64, doubles: Doubles, hook: engine::LinkHook) -> engine::Called {
        match self.precheck(wasm) {
            Ok(c) => engine::invoke_hooked(&self.engine, &c, input, &Env::default(), doubles, memory as usize, Some(fuel), true, None, Some(hook)),
            Err(e) => engine::Called {
                reply: Reply { result: Err(e), trace: Default::default() },
                stderr: Vec::new(),
                denied: false,
                peak: 0,
                trap: None,
                fuel_left: None,
            },
        }
    }

    /// Run `wasm` under `fuel` and report the fuel it used. The reference for what one frame costs.
    pub fn run_measured(&self, wasm: &[u8], input: &[u8], fuel: u64, memory: u64) -> (Reply, u64) {
        let c = match self.precheck(wasm) {
            Ok(c) => c,
            Err(e) => return (Reply { result: Err(e), trace: Default::default() }, 0),
        };
        let called = engine::invoke_called(&self.engine, &c, input, &Env::default(), Doubles::default(), memory as usize, Some(fuel), true, None);
        let used = fuel - called.fuel_left.unwrap_or(0);
        (called.reply, used)
    }

    /// Run `wasm` under `fuel` and a `memory`-byte cap. A trap is classified as restactd does.
    pub fn run(&self, wasm: &[u8], input: &[u8], fuel: u64, memory: u64, doubles: Doubles) -> Reply {
        self.run_in(wasm, input, fuel, memory, &Env::default(), doubles)
    }

    /// [`run`](Self::run) under the outer WASI `env`.
    pub fn run_in(&self, wasm: &[u8], input: &[u8], fuel: u64, memory: u64, env: &Env, doubles: Doubles) -> Reply {
        match self.precheck(wasm) {
            Ok(c) => engine::invoke(&self.engine, &c, input, env, doubles, memory as usize, Some(fuel), true),
            Err(e) => Reply { result: Err(e), trace: Default::default() },
        }
    }
}
