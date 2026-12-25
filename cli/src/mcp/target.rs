//! The bridge's default target: which host and bearer `restact mcp` uses when the
//! `RESTACT_MCP_*` target variables name none.
//!
//! `RESTACT_MCP_HOSTS` and `RESTACT_MCP_HOST_URL` keep their meaning exactly: when either is
//! set, the config file is not read and no stored token is borrowed. Otherwise the target is
//! chosen like every `restact` command (`--url`, `--context`, `RESTACT_URL`, `RESTACT_CONTEXT`,
//! the current context, the default URL). A context's stored token goes only to that context's
//! own URL; an ad hoc target (`--url`, `RESTACT_URL`, the default) gets none. The same local
//! refusals as `restact get` run before the bridge starts.

use super::config::GrantTarget;
use super::ContextDefault;
use crate::client::CliError;
use crate::context::check_token;
use crate::grantcmd::is_grant_context;
use crate::Env;
use restact::config::{
    check_config_file, check_context_unchanged, check_plaintext, credentials_path, load_config_with_mode,
    load_credentials, parse_server_url, resolve_target, resolve_token, ConfigFile, Credentials, FileMeta, Target,
    TokenSource,
};
use restact::grant::{refuse_env_token, FileStore};
use restact::output::sanitize;

/// The context default for `Config::from_vars_with_default`, or `None` when the `RESTACT_MCP_*`
/// target variables already decide the host.
pub fn resolve_default(env: &Env, verbose: bool) -> Result<Option<ContextDefault>, CliError> {
    let explicit = super::config::explicit_target_var(&|key| std::env::var(key).ok());
    if let Some(var) = explicit {
        if env.url_flag.is_some() || env.context_flag.is_some() {
            return Err(CliError::usage(format!("--url and --context cannot be used with {var}; unset one of them")));
        }
        return Ok(None);
    }

    let cfg_path = env.config_path();
    let (cfg, cfg_meta) = match &cfg_path {
        Some(p) => load_config_with_mode(p)?,
        None => (ConfigFile::default(), FileMeta { mode: 0o600, owner_is_self: true }),
    };
    let target = resolve_target(&env.inputs(), &cfg)?;
    let listening = std::env::var("RESTACT_MCP_LISTEN").is_ok_and(|v| !v.trim().is_empty());
    // Metadata only: the record file exists for every store kind, so FileStore answers it without the Keychain.
    // A grant context acts with its grant only: a full-authority token beside it would stand in for it.
    let grant_context = match (&target.context, &cfg_path) {
        (Some(c), Some(p)) if is_grant_context(&FileStore::new(p), c)? => Some(c.clone()),
        _ => None,
    };
    if let Some(c) = &grant_context {
        if env.mcp_bearer.as_deref().is_some_and(|v| !v.is_empty()) {
            return Err(CliError::usage(format!(
                "RESTACT_MCP_BEARER is set, but context {} is a grant context and must act with its grant only; unset RESTACT_MCP_BEARER",
                sanitize(c)
            )));
        }
        refuse_env_token(c, env.token.as_deref()).map_err(|e| CliError::usage(e.to_string()))?;
        if listening {
            // Each HTTP client brings its own bearer, so the grant has no role; the URL is still used.
            eprintln!(
                "restact mcp: context {} is a grant context; its grant is not used under RESTACT_MCP_LISTEN",
                sanitize(c)
            );
        }
    }
    let url = parse_server_url(&target.url)?;
    let target = Target { url: url.to_string(), ..target };
    if let (Some(context), Some(p), false) = (&grant_context, &cfg_path, listening) {
        // The grant's token goes to this URL, so the config file is held to the same rules as for a token.
        check_config_file(p, cfg_meta)?;
        check_plaintext(&target.url, true, target.allow_plaintext, true)?;
        if verbose {
            eprintln!("* target {} (grant context {})", sanitize(&target.url), sanitize(context));
        }
        return Ok(Some(ContextDefault {
            url: target.url,
            bearer: None,
            is_default: false,
            grant: Some(GrantTarget {
                context: context.clone(),
                config_path: p.clone(),
                allow_plaintext: target.allow_plaintext,
            }),
        }));
    }
    // RESTACT_MCP_BEARER wins over every token the CLI would pick, so those are not read then.
    let mcp_bearer = env.mcp_bearer.clone();
    let mut bearer = mcp_bearer.clone();
    let mut source = None;
    // Nothing named a server: the built-in default gets no environment token (restact::config).
    let mut held_back = None;
    // Under RESTACT_MCP_LISTEN the context supplies the URL only: a token here would become the
    // fallback identity of every header-less HTTP client. An explicit RESTACT_MCP_BEARER is the
    // operator's own choice and still works.
    if target.is_default && mcp_bearer.as_deref().is_some_and(|b| !b.is_empty()) {
        bearer = None;
        held_back = Some("RESTACT_MCP_BEARER");
    } else if mcp_bearer.is_none() && !listening {
        let env_token = env.token.as_deref().filter(|t| !t.is_empty());
        if let Some(t) = env_token {
            check_token(t, "RESTACT_TOKEN")?;
        }
        if target.is_default && env_token.is_some() {
            held_back = Some("RESTACT_TOKEN");
        }
        let creds = match (&cfg_path, &target.context, env_token) {
            (Some(p), Some(_), None) => load_credentials(&credentials_path(p))?,
            _ => Credentials::default(),
        };
        if let Some((t, s)) = resolve_token(&target, env_token, &creds) {
            if let (TokenSource::Stored, Some(c), Some(p)) = (s, &target.context, &cfg_path) {
                check_context_unchanged(p, c, &target.url)?;
            }
            // The URL came from the config and a token is about to be sent to it, whatever the
            // token's source (the rule `connect()` follows).
            if let (Some(_), Some(p)) = (&target.context, &cfg_path) {
                check_config_file(p, cfg_meta)?;
            }
            let label = match s {
                TokenSource::Env => "RESTACT_TOKEN",
                TokenSource::Stored => "the stored token",
            };
            check_token(&t, label)?;
            bearer = Some(t);
            source = Some(s);
        }
    } else if let (true, Some(_), Some(p)) = (mcp_bearer.is_some(), &target.context, &cfg_path) {
        // The URL came from the config and the bearer is about to be sent to it.
        check_config_file(p, cfg_meta)?;
    } else if let (true, Some(_), Some(p)) = (listening, &target.context, &cfg_path) {
        // No token of ours, but each client's own bearer is forwarded to this URL.
        check_config_file(p, cfg_meta)?;
    }
    // Under LISTEN each HTTP client's own bearer is forwarded to this URL, so
    // the link carries tokens even when we hold none.
    check_plaintext(&target.url, bearer.is_some() || listening, target.allow_plaintext, target.context.is_some())
        .map_err(|e| {
            if listening && bearer.is_none() {
                anyhow::anyhow!("{e} (listening: HTTP clients' tokens would be forwarded in plain http)")
            } else {
                e
            }
        })?;
    // Listening on the default target is refused by the caller, so "the built-in was used" would be
    // false: the refusal replaces the hint.
    if let (Some(var), false) = (held_back, listening && target.is_default) {
        eprintln!("restact mcp: {}", restact::config::held_back_hint(var));
    }
    if verbose {
        let how = match (mcp_bearer.is_some(), source) {
            (true, _) if held_back.is_some() => "no token; RESTACT_MCP_BEARER not sent to the default",
            (true, _) => "token from RESTACT_MCP_BEARER",
            (false, Some(TokenSource::Env)) => "token from RESTACT_TOKEN",
            (false, Some(TokenSource::Stored)) => "stored token",
            (false, None) if held_back.is_some() => "no token; RESTACT_TOKEN not sent to the default",
            (false, None) => "no token",
        };
        eprintln!("* target {} ({how})", sanitize(&target.url));
    }
    Ok(Some(ContextDefault { url: target.url, bearer, is_default: target.is_default, grant: None }))
}
