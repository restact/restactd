//! Loading a precompiled artifact. This is the only place the crate hands bytes to Wasmtime's
//! deserializer, and it does so only after the bytes match the hash the host recorded.
use sha2::{Digest, Sha256};
use wasmtime::component::Component;
use wasmtime::Engine;

use crate::codes::{err, Failure, INTERNAL};
use crate::policy;

/// Hash the runner's own copy of `bytes`, refuse a mismatch, deserialize that same slice, then check
/// the component's imports again. Nothing is cached: each RUN pays for its own check, so no header
/// flag or remembered verdict can reach the deserializer unverified.
pub fn load_artifact(engine: &Engine, expected_sha256: &[u8; 32], bytes: &[u8]) -> Result<Component, Failure> {
    let got: [u8; 32] = Sha256::digest(bytes).into();
    if got != *expected_sha256 {
        return Err(err(INTERNAL, "artifact integrity check failed"));
    }
    // SAFETY: `Component::deserialize` requires bytes that Wasmtime's `serialize` produced under a
    // compatible engine. The sha256 above binds `bytes` to the artifact the host recorded from this
    // release's paired compiler, and the canonical ABI already copied them into this instance's
    // memory, so nothing else can change them between the check and the call. Wasmtime's header
    // check then refuses an artifact from a different version, feature set or tunable before it
    // reads any code. The read-only freeze Wasmtime applies afterwards is defence in depth, not
    // something this call relies on.
    #[allow(unsafe_code)]
    let loaded = unsafe { Component::deserialize(engine, bytes) };
    // Only Wasmtime's own compatibility refusal gets the "incompatible" text; running out of memory
    // while loading is a different fault and says so.
    let component = loaded.map_err(|e| {
        if e.downcast_ref::<wasmtime::OutOfMemory>().is_some() {
            err(INTERNAL, "out of memory while loading the artifact")
        } else {
            err(INTERNAL, "artifact incompatible with this runner")
        }
    })?;
    let declared: Vec<policy::Import> = component
        .component_type()
        .imports(engine)
        .map(|(name, _)| policy::Import { name: name.to_string(), implements: None })
        .collect();
    policy::check_imports(&declared).map_err(|_| err(INTERNAL, "artifact integrity check failed"))?;
    Ok(component)
}
