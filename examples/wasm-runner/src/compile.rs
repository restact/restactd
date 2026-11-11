//! `FRAME_VALIDATE`, in order: size, section walk, import allowlist (before any compile), compile,
//! per-module memory count, world check, then serialize and hash.
use sha2::{Digest, Sha256};
use wasmtime::component::Component;

use crate::codes::{err, Failure, INVALID_COMPONENT};
use crate::config;
use crate::frame::{self, MAX_COMPONENT_BYTES};
use crate::policy;
use crate::stub_host;

/// Wasmtime's message, cut so one hostile component cannot return a megabyte of error.
const MAX_MESSAGE: usize = 1024;

fn cut(mut s: String) -> String {
    if s.len() > MAX_MESSAGE {
        let mut at = MAX_MESSAGE;
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
    s
}

fn invalid(e: impl std::fmt::Display) -> Failure {
    err(INVALID_COMPONENT, cut(format!("{e:#}")))
}

pub fn validate(bytes: &[u8]) -> Result<Vec<u8>, Failure> {
    if bytes.len() > MAX_COMPONENT_BYTES {
        return Err(err(INVALID_COMPONENT, format!("component is {} bytes; limit is {MAX_COMPONENT_BYTES}", bytes.len())));
    }
    let walk = policy::walk(bytes)?;
    // The allowlist runs on the names as declared, before Cranelift sees a function body.
    policy::check_imports(&walk.imports)?;

    let engine = config::engine()?;
    let component = Component::new(&engine, bytes).map_err(invalid)?;
    // restactd's pooling allocator refuses a core module with more than one memory when it compiles
    // the component; this build has no pool, so the same refusal is explicit.
    if walk.most_memories_in_a_module > 1 {
        return Err(err(
            INVALID_COMPONENT,
            format!("a core module declares {} memories; at most 1 is supported", walk.most_memories_in_a_module),
        ));
    }
    // Same linker the runtime build uses, so a component that cannot instantiate there is refused here.
    let linker = stub_host::world_linker(&engine, &component).map_err(invalid)?;
    let pre = linker.instantiate_pre(&component).map_err(invalid)?;
    crate::inner::PluginObjectComposeEventLlmPre::new(pre).map_err(invalid)?;

    let artifact = component.serialize().map_err(invalid)?;
    let sha: [u8; 32] = Sha256::digest(&artifact).into();
    let imports: Vec<String> = walk.imports.into_iter().map(|i| i.name).collect();
    frame::envelope(&sha, &imports, &artifact)
}
