//! The verb's `compose`, served by the runner so the store's fuel goes to the tree and comes back
//! (ADR-0162). The host keeps the ledger; the runner meters its own frame and reports it.
use wasmtime::component::Linker;
use wasmtime::StoreContextMut;

use crate::inner::rest_act::plugin::types::InvocationError;
use crate::restactd::wasm_runner::fuel as outer;
use crate::run::RunState;

/// Bind the verb's `rest-act:plugin/compose` `invoke`. The verb stays suspended while its child runs, so
/// the whole of its fuel is lent and the store holds 0 until the host hands some back.
pub fn link_compose(linker: &mut Linker<RunState>) -> wasmtime::Result<()> {
    linker.instance("rest-act:plugin/compose@0.1.0")?.func_wrap(
        "invoke",
        |mut c: StoreContextMut<'_, RunState>, (verb, input): (String, Vec<u8>)| -> wasmtime::Result<(Result<Vec<u8>, InvocationError>,)> {
            let lent = c.get_fuel()?;
            c.set_fuel(0)?;
            let m = outer::compose(&verb, &input, lent);
            // The host never hands back more than was lent; a store holding more would mint fuel.
            c.set_fuel(m.back.min(lent))?;
            // A runner code the child's frame minted that the verb passes up must not read as a forgery.
            Ok((c.data_mut().host.reply(m.reply)?,))
        },
    )
}

/// The frame's last import function call: the fuel it did not use.
pub fn settle(left: u64) {
    outer::settle(left);
}
