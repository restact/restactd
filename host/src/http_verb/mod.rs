//! HTTP-shaped verbs: the switches, the request-header ceiling and the deployment declaration
//! (ADR-0161 D1, D2, D4-D7). The parse and the deny list are stubs until the implementation lands.

// The stubs have no production caller until the implementation wires them in.
#![allow(dead_code)]

use std::collections::BTreeSet;

// Consumers: the engine, the edge and the isolation parent (ADR-0161 D11).
#[allow(dead_code)]
pub(crate) mod response;

#[cfg(test)]
mod response_tests;

/// The names are one edit away from a rename while the maintainers confirm them.
pub(crate) const ENV_HANDLERS: &str = "RESTACT_VERB_HTTP_HANDLERS";
pub(crate) const ENV_WEBHOOK: &str = "RESTACT_WEBHOOK_VERIFICATION";
pub(crate) const ENV_REQUEST_HEADERS: &str = "RESTACT_VERB_HTTP_REQUEST_HEADERS";
pub(crate) const ENV_REDIRECT_ORIGINS: &str = "RESTACT_VERB_HTTP_REDIRECT_ORIGINS";

/// A redirect grant a verb declares (`redirects=`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Redirects {
    #[default]
    None,
    SameOrigin,
    ListedOrigins,
}

/// What a deployment declares about its HTTP shape (ADR-0161 D4). `verify` joins with the
/// webhook tasks.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HttpDecl {
    /// Declared request header names, lowercased, in the order declared.
    #[serde(default)]
    pub request_headers: Vec<String>,
    /// Media types the verb may set besides its `produces` type.
    #[serde(default)]
    pub produces: Vec<String>,
    #[serde(default)]
    pub(crate) redirects: Redirects,
}

/// Raw values of the environment variables this module reads, so a parse is a pure function.
#[derive(Default)]
pub(crate) struct EnvValues<'a> {
    pub(crate) handlers: Option<&'a str>,
    pub(crate) webhook: Option<&'a str>,
    pub(crate) request_headers: Option<&'a str>,
    pub(crate) redirect_origins: Option<&'a str>,
    /// Every configured `RESTACT_TRUSTED_*_HEADER` name.
    pub(crate) trusted_headers: Vec<String>,
    /// A secrets mount is configured.
    pub(crate) secrets_mount: bool,
}

#[derive(Debug)]
pub(crate) struct HttpVerbsConfig {
    /// The ceiling: lowercased exact names a deployment may declare.
    pub(crate) ceiling: Vec<String>,
    /// Origins `redirects=listed-origins` may name, as the `url` crate serializes them.
    pub(crate) redirect_origins: Vec<String>,
    pub(crate) deny: BTreeSet<String>,
    pub(crate) webhooks: Option<WebhookConfig>,
}

#[derive(Debug, Default)]
pub(crate) struct WebhookConfig {}

impl HttpVerbsConfig {
    /// A configuration for tests, independent of the env parse.
    #[cfg(test)]
    pub(crate) fn for_test(ceiling: &[&str], redirect_origins: &[&str], webhooks: bool) -> Self {
        Self {
            ceiling: ceiling.iter().map(|s| s.to_string()).collect(),
            redirect_origins: redirect_origins.iter().map(|s| s.to_string()).collect(),
            deny: fixed_deny(&[]),
            webhooks: webhooks.then(WebhookConfig::default),
        }
    }
}

/// The fixed deny: names no deployment may declare and no ceiling may hold.
pub(crate) fn fixed_deny(_trusted_headers: &[String]) -> BTreeSet<String> {
    BTreeSet::new()
}

/// Parse the switches and the two lists. `Ok(None)` when `RESTACT_VERB_HTTP_HANDLERS` is off.
pub(crate) fn config_from_values(_v: &EnvValues<'_>) -> Result<Option<HttpVerbsConfig>, String> {
    Ok(None)
}
