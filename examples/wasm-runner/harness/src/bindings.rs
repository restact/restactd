//! Host-side bindings for the superset world, generated from the repository's `wit/`.
wasmtime::component::bindgen!({
    world: "plugin-object-compose-event-llm",
    path: "../../../wit",
});

/// The runtime build's world (`wit-runner/`), whose `fuel` interface replaces `compose`. The standard
/// package's types are the ones above, so the doubles serve both worlds.
pub mod runner {
    wasmtime::component::bindgen!({
        world: "restactd:wasm-runner/runner",
        path: ["../../../wit", "../wit-runner"],
        with: { "rest-act:plugin": crate::bindings::rest_act::plugin },
    });
}
