//! Host-side bindings for the superset world with the HTTP handler interfaces, generated from the repository's `wit/`.
wasmtime::component::bindgen!({
    world: "plugin-object-compose-event-llm-http-handler",
    path: "../../../wit",
});

/// The runtime build's world (`wit-runner/`), whose `fuel` interface replaces `compose`. The standard
/// package's types are the ones above, so the doubles serve both worlds.
///
/// The world name is pinned here as well as in the runner's own bindings (`src/lib.rs`), because the
/// harness binds the host side of the same world. Changing the world also repoints the `with` mapping
/// below and the `want` import list in `tests/tree_fuel.rs`.
pub mod runner {
    wasmtime::component::bindgen!({
        world: "restactd:wasm-runner/runner",
        path: ["../../../wit", "../wit-runner"],
        with: { "rest-act:plugin": crate::bindings::rest_act::plugin },
    });
}
