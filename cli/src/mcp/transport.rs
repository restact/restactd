//! Streamable HTTP transport wiring (M4): only entered from `main.rs` when
//! `RESTACT_MCP_LISTEN` is set — the stdio path (M0–M3, still the default) never touches
//! this module or its dependencies (axum, rmcp's `transport-streamable-http-server`
//! feature) at runtime, only at compile time.
//!
//! The mechanism this relies on is settled, not re-derived here: rmcp 2.1.0's
//! `StreamableHttpService` already threads each POST's `http::request::Parts` into
//! `RequestContext.extensions` for every `ServerHandler` call, which is exactly what
//! `crate::mcp::bearer::bearer_override` reads in `bridge.rs`. No axum middleware is
//! needed for that to work — this module's whole job is just binding a listener and
//! nesting rmcp's tower service under `/mcp`.

use std::net::SocketAddr;
use std::sync::Arc;

use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};

use crate::mcp::bridge::BridgeServer;
use crate::mcp::openapi::LoadedDoc;

use restact::host::HostClient;

/// Bind `listen` and serve the bridge over Streamable HTTP at `http://{listen}/mcp`
/// until the process exits (mirrors stdio's `running.waiting()` — this future only
/// resolves on a listener/serve failure). `hosts`/`host_names`/`multi_host`/
/// `allow_deploy`/`allow_data_writes`/`page_size`/`docs`/`openapi_env_configured` are
/// exactly `BridgeServer::new`'s own parameters, captured by the session factory
/// below; `opt_in` is `with_opt_in`'s `(verb admin, registrations, file root set)`.
///
/// One fresh `BridgeServer` per MCP session (the factory closure), NOT a single
/// shared instance reused across sessions: `BridgeServer` itself already documents
/// why per-request state (like the bearer override) must never live on the struct
/// (concurrent requests on one session would race) — this goes one step further and
/// doesn't even share the struct across sessions: one handler per session, with state
/// arriving via `RequestContext.extensions` at call time. `HostClient` is cheap to clone (two `Arc`-backed `reqwest::Client`s
/// plus two `String`s), so cloning the whole host list per session is not a real cost;
/// `docs` (M5, extended M5-R2) is `LoadedDoc`'s own `Clone` (an `Arc`-backed schema map
/// per route, plus the raw doc text/format), same story; `openapi_env_configured` is a
/// plain `Vec<bool>`. Note the consequence for M3's lazy re-resolution: each new
/// session's `BridgeServer` starts from THIS closure's captured `docs` snapshot
/// again, not from whatever a previous session's `refresh_catalog` may have lazily
/// resolved — "resolve once, cache for the server's lifetime" (see `bridge.rs`'s
/// `docs` field) means once per SESSION under Streamable HTTP, same as the tool
/// catalog itself already behaves per session, not once globally for the process.
#[allow(clippy::too_many_arguments)]
pub async fn serve(
    listen: SocketAddr,
    hosts: Vec<HostClient>,
    host_names: Vec<String>,
    multi_host: bool,
    allow_deploy: bool,
    allow_data_writes: bool,
    page_size: Option<u32>,
    docs: Vec<Option<LoadedDoc>>,
    openapi_env_configured: Vec<bool>,
    opt_in: (bool, bool, bool),
    max_source_bytes: usize,
    max_blob_bytes: usize,
    file_root: Option<std::path::PathBuf>,
    foreign_actions: crate::mcp::foreign::ForeignActions,
    write_scope: Option<crate::mcp::write_scope::WriteScope>,
) -> anyhow::Result<()> {
    // One set of listen slots for the whole process: a 2026-07-28 request gets a fresh server, and
    // the deploy it makes must reach the `subscriptions/listen` stream another request holds.
    let listeners = Arc::new(crate::mcp::listen::Listeners::default());
    let service = StreamableHttpService::new(
        move || {
            let server = BridgeServer::new(
                hosts.clone(),
                host_names.clone(),
                multi_host,
                allow_deploy,
                allow_data_writes,
                page_size,
                docs.clone(),
                openapi_env_configured.clone(),
                foreign_actions,
            )
            .with_opt_in(opt_in.0, opt_in.1, opt_in.2)
            .with_max_source_bytes(max_source_bytes)
            .with_max_blob_bytes(max_blob_bytes)
            .with_write_scope(write_scope.clone())
            .with_listeners(Arc::clone(&listeners));
            Ok(match file_root.clone() {
                Some(root) => server.with_file_root(root),
                None => server,
            })
        },
        Arc::new(LocalSessionManager::default()),
        // Defaults include `allowed_hosts: ["localhost", "127.0.0.1", "::1"]` (DNS
        // rebinding protection) — fine for the loopback-listener case `RESTACT_MCP_
        // LISTEN` is documented for; a non-loopback bind (which needs the
        // `RESTACT_MCP_ALLOW_NONLOOPBACK` acknowledgement, see `config.rs`) would need to
        // widen this explicitly, which isn't wired up as a separate knob, since `RESTACT_MCP_LISTEN` has no such deployment
        // story yet.
        StreamableHttpServerConfig::default(),
    );
    let router = axum::Router::new().nest_service("/mcp", service);

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|err| anyhow::anyhow!("binding RESTACT_MCP_LISTEN address {listen}: {err}"))?;
    axum::serve(listener, router)
        .await
        .map_err(|err| anyhow::anyhow!("Streamable HTTP server on {listen} failed: {err}"))?;
    Ok(())
}
