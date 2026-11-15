//! Host-side bindings for the superset world, generated from the repository's `wit/`.
wasmtime::component::bindgen!({
    world: "plugin-object-compose-event-llm",
    path: "../../../wit",
});
