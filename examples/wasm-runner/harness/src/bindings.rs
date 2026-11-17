//! Host-side bindings for the superset world with the HTTP handler interfaces, generated from the repository's `wit/`.
wasmtime::component::bindgen!({
    world: "plugin-object-compose-event-llm-http-handler",
    path: "../../../wit",
});
