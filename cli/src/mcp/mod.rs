//! `restact mcp`: config → host clients → the bridge → stdio or Streamable HTTP MCP
//! transport. On stdio, stdout is the MCP wire and every diagnostic goes to
//! stderr instead (see `serve` below) — on Streamable HTTP the wire is the `/mcp` HTTP
//! endpoint itself, so stdout is free, but diagnostics stay on stderr regardless for
//! one consistent operational story across both transports.
//!
//! Logging: the bridge installs no log subscriber; if one is added it must write to
//! stderr (never stdout, which is the MCP wire on stdio) and cap dependency targets at
//! INFO — `cli/tests/mcp_debug_log_leak.rs` guards both.

mod admin_tools;
mod bearer;
mod blobs;
mod bridge;
mod config;
mod forge;
mod foreign;
mod guide;
mod listen;
mod openapi;
mod problem;
mod registrations;
mod resources;
mod route;
mod strict_json;
mod target;
mod tools;
mod transport;
mod verb_admin;

use anyhow::Context;
use rmcp::ServiceExt;

pub use config::ContextDefault;
pub use target::resolve_default;

/// Run the bridge to completion. The multi-thread tokio runtime is built here, so no other
/// `restact` command ever starts it.
pub fn run(default: Option<ContextDefault>) -> Result<(), crate::client::CliError> {
    use crate::client::CliError;
    let get = |key: &str| std::env::var(key).ok();
    // `from_vars_with_default` only reads the environment, so every error it returns is a local
    // configuration error: exit 2, as the CLI's exit table says.
    let config = config::Config::from_vars_with_default(&get, default)
        .map_err(|e| CliError::usage(format!("{e:#}")))?;
    check_plaintext_targets(&config, &get)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")
        .map_err(|e| CliError::new(restact::exit::FAILED, format!("{e:#}")))?;
    runtime.block_on(serve(config)).map_err(|e| {
        // A local OpenAPI file that cannot be read is a configuration error like the rest.
        let code = if e.is::<openapi::LocalFileError>() {
            restact::exit::USAGE
        } else {
            restact::exit::FAILED
        };
        CliError::new(code, format!("{e:#}"))
    })
}

/// Every explicit target URL (`RESTACT_MCP_HOST_URL`, each `RESTACT_MCP_HOSTS` entry) must pass the
/// CLI's own server-URL rule, whether or not a token is involved: an unparsable URL such as
/// `http://` would otherwise reach the HTTP client as raw text and send a bearer to a host
/// the operator never named. The message names the variable or the entry and the reason, never the
/// value, which may carry userinfo.
///
/// restact#640: the plaintext rule then runs on the parsed URL. A non-loopback `http://` target is
/// refused when the bridge would send it a token (the entry's bearer, or any token under
/// `RESTACT_MCP_LISTEN`, since each client's own bearer is forwarded), unless
/// `RESTACT_MCP_ALLOW_PLAINTEXT` is true. A context-supplied target was already checked against its
/// own `allow-plaintext` in `target::resolve_default`.
fn check_plaintext_targets(
    config: &config::Config,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<(), crate::client::CliError> {
    use crate::client::CliError;
    const VAR: &str = "RESTACT_MCP_ALLOW_PLAINTEXT";
    let allow = match get(VAR) {
        None => false,
        Some(raw) => config::parse_switch(VAR, &raw).map_err(CliError::usage)?,
    };
    if !config.explicit_target {
        return Ok(());
    }
    for host in &config.hosts {
        let who = if config.multi_host {
            format!("RESTACT_MCP_HOSTS entry '{}'", host.name)
        } else {
            "RESTACT_MCP_HOST_URL".to_string()
        };
        let url = restact::config::parse_server_url(&host.url)
            .map_err(|e| CliError::usage(format!("{who}: {e:#}")))?;
        let sends_token = host.bearer.is_some() || config.listen.is_some();
        if !allow && restact::config::check_plaintext(url.as_str(), sends_token, false, false).is_err()
        {
            let host_name = url.host_str().unwrap_or_default();
            return Err(CliError::usage(format!(
                "refusing to send a token over plain http:// to {who} (host {host_name}); use https://, or set {VAR}=1 to accept the risk"
            )));
        }
    }
    Ok(())
}

async fn serve(config: config::Config) -> anyhow::Result<()> {
    // Which token each host gets, never its value, before any discovery sends it.
    for h in &config.hosts {
        let source = if config.grant.is_some() { "the context's grant" } else { h.token_source.label() };
        eprintln!("restact mcp: host '{}' token source: {source}", h.name);
    }
    // The session is shared by every request, so concurrent calls make one exchange per token life.
    let grant = config.grant.as_ref().map(|g| {
        std::sync::Arc::new(restact::grant::GrantSession::new(
            restact::grant::FileStore::new(&g.config_path),
            &g.context,
            &config.hosts[0].url,
            g.allow_plaintext,
        ))
    });
    let mut hosts = Vec::with_capacity(config.hosts.len());
    let mut host_names = Vec::with_capacity(config.hosts.len());
    for host_config in &config.hosts {
        // Each host's OWN resolved bearer (`RESTACT_MCP_BEARER_<NAME>` or the global
        // fallback — see `config::HostConfig::bearer`'s doc comment), not the raw
        // global `config.bearer` uniformly: that would ignore per-host overrides in
        // multi-host mode.
        let client = match config.request_timeout_secs {
            Some(secs) => restact::host::HostClient::with_timeout(
                &host_config.url,
                host_config.bearer.clone(),
                std::time::Duration::from_secs(secs),
            ),
            None => restact::host::HostClient::new(&host_config.url, host_config.bearer.clone()),
        }
        .with_context(|| format!("building HTTP client for host '{}'", host_config.name))?;
        hosts.push(client);
        host_names.push(host_config.name.clone());
    }

    // M5, extended M5-R2 and M3 (this milestone, ADR-0054): one loaded OpenAPI document
    // per configured host, parallel to `hosts`/`host_names` — resolved via
    // `openapi::resolve`'s per-host chain (env override > discovery-advertised >
    // conventional probe > none; see that function's doc comment). `None` for a host
    // nothing in the chain found — including one that was unreachable at startup,
    // which `bridge.rs`'s lazy re-resolution then retries on the first successful
    // `tools/list`. Each `LoadedDoc` carries both the derived `SchemaIndex` (M5's
    // `tools/list` enrichment) and the raw text + sniffed format (M5-R2's
    // `restact-mcp:spec/openapi[/name]` resource).
    let mut docs = Vec::with_capacity(config.hosts.len());
    for (host_config, client) in config.hosts.iter().zip(hosts.iter()) {
        // The shared document is fetched without a bearer, and nothing may leave a grant context
        // without its own: the caller's own copy (`openapi::fetch_for_caller`) still enriches schemas.
        if grant.is_some() && host_config.openapi.is_none() {
            docs.push(None);
            continue;
        }
        let doc = openapi::resolve(
            &host_config.name,
            host_config.openapi.as_deref(),
            &host_config.openapi_var,
            client,
        )
        .await?;
        docs.push(doc);
    }
    // Parallel to `hosts`/`docs`: whether each host had an env override configured at
    // startup — gates `bridge.rs`'s lazy re-resolution (a host WITH one never retries;
    // its env semantics are decided once here and stay exactly as they were before this
    // milestone, per the M3 brief's binding constraint).
    let openapi_env_configured: Vec<bool> = config
        .hosts
        .iter()
        .map(|host_config| host_config.openapi.is_some() || grant.is_some())
        .collect();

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
        "restact mcp: bridging [{host_summary}] (deploy {}, data writes {}, verb admin {}, \
         registrations {}, file root {}, multi-host {})",
        if config.allow_deploy {
            "allowed"
        } else {
            "disabled"
        },
        if config.allow_data_writes {
            "allowed"
        } else {
            "disabled"
        },
        if config.allow_verb_admin {
            "allowed"
        } else {
            "disabled"
        },
        if config.allow_registrations {
            "allowed"
        } else {
            "disabled"
        },
        if config.file_root.is_some() {
            "set"
        } else {
            "unset"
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
        eprintln!("restact mcp: no OpenAPI-derived schemas configured");
    } else {
        eprintln!(
            "restact mcp: OpenAPI-derived schemas loaded for host(s): {}",
            hosts_with_docs.join(", ")
        );
    }

    match config.listen {
        None => {
            eprintln!("restact mcp: serving MCP over stdio");
            let server = bridge::BridgeServer::new(
                hosts,
                host_names,
                config.multi_host,
                config.allow_deploy,
                config.allow_data_writes,
                config.page_size,
                docs,
                openapi_env_configured,
                config.foreign_actions,
            )
            .with_opt_in(
                config.allow_verb_admin,
                config.allow_registrations,
                config.file_root.is_some(),
            )
            .with_max_source_bytes(config.max_source_bytes)
            .with_max_blob_bytes(config.max_blob_bytes);
            let server = match config.file_root.clone() {
                Some(root) => server.with_file_root(root),
                None => server,
            };
            let server = match grant {
                Some(session) => server.with_bearer_source(bearer::BearerSource::Grant(session)),
                None => server,
            };
            let running = server
                .serve(rmcp::transport::stdio())
                .await
                .context("starting MCP stdio transport")?;
            running.waiting().await.context("serving MCP session")?;
        }
        Some(addr) => {
            if !config::is_loopback(&addr) {
                eprintln!(
                    "restact mcp: warning: serving MCP off loopback ({addr}) because {} is set; \
                     the bridge has no authentication of its own",
                    config::ALLOW_NONLOOPBACK_VAR
                );
            }
            if !config.shared_listener.is_empty() {
                eprintln!(
                    "restact mcp: warning: this listener shares {} with every local user and \
                     process because {} is set",
                    config.shared_listener.join(", "),
                    config::ALLOW_SHARED_LISTENER_VAR
                );
            }
            eprintln!("restact mcp: serving MCP over Streamable HTTP at http://{addr}/mcp");
            transport::serve(
                addr,
                hosts,
                host_names,
                config.multi_host,
                config.allow_deploy,
                config.allow_data_writes,
                config.page_size,
                docs,
                openapi_env_configured,
                (
                    config.allow_verb_admin,
                    config.allow_registrations,
                    config.file_root.is_some(),
                ),
                config.max_source_bytes,
                config.max_blob_bytes,
                config.file_root.clone(),
                config.foreign_actions,
            )
            .await?;
        }
    }
    Ok(())
}
