//! `FRAME_VALIDATE`, in order: size, section walk, import allowlist (before any compile), compile,
//! restactd's pool limits (`pool_parity.rs`), world check, then serialize and hash.
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::codes::{err, invalid_with, is_unclean, Failure, DISALLOWED_IMPORT, INVALID_COMPONENT};
use crate::config;
use crate::frame::{self, MAX_COMPONENT_BYTES};
use crate::policy;
use crate::pool_parity;
use crate::stub_host;

fn invalid(e: impl std::fmt::Display) -> Failure {
    invalid_with("", e)
}

/// restactd's `unlinked_import`: the instance (and member) Wasmtime's linker error names.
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

pub fn validate(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    if bytes.len() > MAX_COMPONENT_BYTES {
        return Err(err(INVALID_COMPONENT, format!("component is {} bytes; limit is {MAX_COMPONENT_BYTES}", bytes.len())));
    }
    let walk = policy::walk(bytes)?;
    // restactd validates extern names (by compiling) before its allowlist quotes one. A name with a
    // control or format character is never a valid extern name, so it is refused here and never
    // quoted; the allowlist keeps its own verdict for every other name.
    let unclean = |s: &str| s.chars().any(is_unclean);
    if walk.imports.iter().any(|i| unclean(&i.name) || i.implements.as_deref().is_some_and(unclean)) {
        policy::validate_names(bytes)?;
    }
    // The allowlist runs on the names as declared, before Cranelift sees a function body.
    policy::check_imports(&walk.imports)?;

    let engine = config::engine()?;
    let component = Component::new(&engine, bytes).map_err(invalid)?;
    // restactd's pooling allocator refuses some components at compile; this build has no pool.
    pool_parity::check(bytes)?;

    // The linker the runtime build uses: a member or version the host lacks is `disallowed-import`
    // naming the instance, a component without the world's `invoke` is `invalid-component`, as in
    // restactd's `link_check`.
    let linker = stub_host::world_linker(&engine, &component).map_err(invalid)?;
    let pre = linker.instantiate_pre(&component).map_err(|e| {
        err(DISALLOWED_IMPORT, format!("module imports forbidden interface '{}'", unlinked_import(&format!("{e:#}"))))
    })?;
    crate::inner::PluginObjectComposeEventLlmPre::new(pre).map_err(|e| invalid_with("the component does not implement the verb world: ", e))?;

    let artifact = component.serialize().map_err(invalid)?;
    drop(component);
    let sha: [u8; 32] = Sha256::digest(&artifact).into();
    let imports: Vec<String> = walk.imports.into_iter().map(|i| i.name).collect();
    frame::envelope(&sha, &imports, artifact)
}
