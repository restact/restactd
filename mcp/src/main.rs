//! verbsmith entry point: config → host clients → the bridge → stdio or Streamable
//! HTTP MCP transport. On stdio, stdout is the MCP wire and every diagnostic goes to
//! stderr instead (see `main` below) — on Streamable HTTP the wire is the `/mcp` HTTP
//! endpoint itself, so stdout is free, but diagnostics stay on stderr regardless for
//! one consistent operational story across both transports.

mod bridge;
mod config;
mod discovery;
mod forge;
mod guide;
mod host;
mod openapi;
mod problem;
mod resources;
mod tools;
mod transport;

use anyhow::Context;
use rmcp::ServiceExt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = config::Config::from_env()?;

    let mut hosts = Vec::with_capacity(config.hosts.len());
    let mut host_names = Vec::with_capacity(config.hosts.len());
    for host_config in &config.hosts {
        // Each host's OWN resolved bearer (`VERBSMITH_BEARER_<NAME>` or the global
        // fallback — see `config::HostConfig::bearer`'s doc comment), not the raw
        // global `config.bearer` uniformly: that would ignore per-host overrides in
        // multi-host mode.
        let client = host::HostClient::new(&host_config.url, host_config.bearer.clone())
            .with_context(|| format!("building HTTP client for host '{}'", host_config.name))?;
        hosts.push(client);
        host_names.push(host_config.name.clone());
    }

    // M5, extended M5-R2: one loaded OpenAPI document per configured host, parallel to
    // `hosts`/`host_names` (`None` for a host with no `VERBSMITH_OPENAPI[_<NAME>]`
    // configured, or whose URL fetch failed at startup — see `openapi::load`'s doc
    // comment for why that's a warn-and-continue, not a startup error, unlike a broken
    // file path). Each `LoadedDoc` carries both the derived `SchemaIndex` (M5's
    // `tools/list` enrichment) and the raw text + sniffed format (M5-R2's
    // `verbsmith:spec/openapi[/name]` resource).
    let mut docs = Vec::with_capacity(config.hosts.len());
    for host_config in &config.hosts {
        let doc = match &host_config.openapi {
            Some(value) => openapi::load(value).await?,
            None => None,
        };
        docs.push(doc);
    }

    // stderr only — on stdio, stdout is the MCP JSON-RPC wire and must never carry
    // anything else; kept the same posture on Streamable HTTP too, for one consistent
    // startup log regardless of transport.
    let host_summary = config
        .hosts
        .iter()
        .map(|h| format!("{}={}", h.name, h.url))
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!(
        "verbsmith: bridging [{host_summary}] (deploy {}, multi-host {})",
        if config.allow_deploy {
            "allowed"
        } else {
            "disabled"
        },
        if config.multi_host { "on" } else { "off" }
    );
    let hosts_with_docs: Vec<&str> = host_names
        .iter()
        .zip(docs.iter())
        .filter(|(_, doc)| doc.is_some())
        .map(|(name, _)| name.as_str())
        .collect();
    if hosts_with_docs.is_empty() {
        eprintln!("verbsmith: no OpenAPI-derived schemas configured");
    } else {
        eprintln!(
            "verbsmith: OpenAPI-derived schemas loaded for host(s): {}",
            hosts_with_docs.join(", ")
        );
    }

    match config.listen {
        None => {
            eprintln!("verbsmith: serving MCP over stdio");
            let server = bridge::VerbsmithServer::new(
                hosts,
                host_names,
                config.multi_host,
                config.allow_deploy,
                config.page_size,
                docs,
            );
            let running = server
                .serve(rmcp::transport::stdio())
                .await
                .context("starting MCP stdio transport")?;
            running.waiting().await.context("serving MCP session")?;
        }
        Some(addr) => {
            eprintln!("verbsmith: serving MCP over Streamable HTTP at http://{addr}/mcp");
            transport::serve(
                addr,
                hosts,
                host_names,
                config.multi_host,
                config.allow_deploy,
                config.page_size,
                docs,
            )
            .await?;
        }
    }
    Ok(())
}
