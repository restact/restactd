//! HTTP-shaped verbs: the switches, the request-header ceiling and the deployment declaration.
//!
//! Also the fixed deny, the redirect origins and the deploy-parameter checks (ADR-0161 D1, D2,
//! D4-D7, D12); the response rules live in `response`.

use std::collections::BTreeSet;

use crate::management::MAX_PRODUCES_BYTES;

// Consumers: the engine, the edge and the isolation parent (ADR-0161 D11).
#[allow(dead_code)]
pub(crate) mod response;

#[cfg(test)]
mod response_tests;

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

/// What a deployment declares about its HTTP shape (ADR-0161 D4). Webhook verification adds
/// `verify` later.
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
    /// Extra names the server reads identity from, by name only.
    pub(crate) trusted_headers: Vec<String>,
    /// Every header authentication reads, with the variable that names it, as [`identity_headers`]
    /// resolved them; it joins the deny and labels the boot line for a dropped default.
    pub(crate) identity: Vec<IdentityHeader>,
    /// A secrets mount is configured.
    pub(crate) secrets_mount: bool,
}

/// The server's HTTP-verb configuration, present exactly when the first switch is on (ADR-0161 D1).
#[derive(Debug)]
pub(crate) struct HttpVerbsConfig {
    /// The ceiling: lowercased exact names a deployment may declare.
    pub(crate) ceiling: Vec<String>,
    /// Origins `redirects=listed-origins` may name, as the `url` crate serializes them.
    // Read by the edge's Location check (ADR-0161 D11).
    #[allow(dead_code)]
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

/// The reference host's default ceiling (draft, "Reference-host defaults"): the fields a webhook
/// receiver reads. `RESTACT_VERB_HTTP_REQUEST_HEADERS` adds to it (ADR-0161 D12).
const DEFAULT_CEILING: [&str; 14] = [
    "accept", "accept-language", "content-type", "x-hub-signature-256", "x-github-event",
    "x-github-delivery", "x-github-hook-id", "stripe-signature", "x-slack-signature",
    "x-slack-request-timestamp", "x-slack-retry-num", "webhook-id", "webhook-timestamp",
    "webhook-signature",
];

/// The most `http_produces` entries one deployment may declare; each is bounded like `produces`.
const MAX_HTTP_PRODUCES: usize = 16;

/// The most request header names one deployment may declare.
pub(crate) const MAX_REQUEST_HEADERS: usize = 16;

/// The detail for a declared header outside the ceiling or on the deny. Both refusals use it, so
/// a deployer cannot learn which names the server reads identity from (ADR-0161 D12).
pub(crate) const NOT_ALLOWED_DETAIL: &str = "not in this server's request-header allowlist";

/// Fields no deployment may declare and no ceiling may hold (ADR-0161 D12): the draft's
/// credential and proxy-assertion list, plus the connection-specific fields (RFC 9110, 7.6.1).
const FIXED_DENY: &[&str] = &[
    "authorization", "proxy-authorization", "cookie", "cookie2",
    "x-forwarded-access-token", "x-auth-request-access-token", "x-pomerium-jwt-assertion",
    "cf-access-jwt-assertion", "x-amzn-oidc-accesstoken", "x-amzn-oidc-data",
    "x-goog-iap-jwt-assertion", "x-ms-token-aad-access-token", "x-forwarded-client-cert",
    "x-client-cert",
    "connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade",
];

/// The fixed deny: the built-in names plus every header this server reads identity from.
pub(crate) fn fixed_deny(trusted_headers: &[String]) -> BTreeSet<String> {
    FIXED_DENY
        .iter()
        .map(|s| s.to_string())
        .chain(trusted_headers.iter().map(|h| h.trim().to_ascii_lowercase()))
        .collect()
}

/// RFC 9110 `token`, minus `*`: a ceiling holds exact names, never a pattern.
fn is_field_name(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || (b"!#$%&'+-.^_`|~".contains(&b))
        })
}

/// The defaults, less any a configured identity header now names, then the operator's names.
fn parse_ceiling(raw: &str, deny: &BTreeSet<String>, identity: &[IdentityHeader]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for d in DEFAULT_CEILING {
        if deny.contains(d) {
            let var = identity.iter().find(|i| i.name.trim().eq_ignore_ascii_case(d)).map_or("the authentication configuration", |i| i.source);
            tracing::info!(
                target: crate::telemetry::facade::TARGET_BOOT,
                "'{d}' leaves the default request-header ceiling: {var} names it as a header the server reads identity from"
            );
        } else {
            out.push(d.to_string());
        }
    }
    if raw.trim().is_empty() {
        return Ok(out);
    }
    for part in raw.split(',') {
        let name = part.trim().to_ascii_lowercase();
        if !is_field_name(&name) {
            return Err(format!(
                "{ENV_REQUEST_HEADERS} must be a comma-separated list of exact header field names (no pattern, no empty name)"
            ));
        }
        if deny.contains(&name) {
            return Err(format!(
                "{ENV_REQUEST_HEADERS} names a field that no deployment may read ('{name}'); remove it"
            ));
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    Ok(out)
}

/// An `https` origin exactly as the `url` crate writes it (default port dropped), or `None`
/// for anything with a path, query, fragment, credentials or a pattern.
pub(crate) fn https_origin(raw: &str) -> Option<String> {
    if raw.contains('*') {
        return None;
    }
    let u = url::Url::parse(raw.trim()).ok()?;
    let bare = u.scheme() == "https"
        && u.host_str().is_some()
        && u.username().is_empty()
        && u.password().is_none()
        && u.path() == "/"
        && u.query().is_none()
        && u.fragment().is_none();
    bare.then(|| u.origin().ascii_serialization())
}

fn parse_origins(raw: &str) -> Result<Vec<String>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let origin = https_origin(part).ok_or_else(|| {
            format!("{ENV_REDIRECT_ORIGINS} must be a comma-separated list of https origins (scheme and host, optional port; no path)")
        })?;
        if !out.contains(&origin) {
            out.push(origin);
        }
    }
    Ok(out)
}

/// Parse the switches and the two lists. `Ok(None)` when `RESTACT_VERB_HTTP_HANDLERS` is off, so
/// a host that never enables it is unchanged (ADR-0161 D1).
pub(crate) fn config_from_values(v: &EnvValues<'_>) -> Result<Option<HttpVerbsConfig>, String> {
    let sw = |key, raw: Option<&str>| raw.map_or(Ok(false), |r| crate::parse_switch(key, r));
    let handlers = sw(ENV_HANDLERS, v.handlers)?;
    let webhook = sw(ENV_WEBHOOK, v.webhook)?;
    if !handlers {
        return Ok(None);
    }
    let names: Vec<String> = v.trusted_headers.iter().cloned().chain(v.identity.iter().map(|i| i.name.clone())).collect();
    let deny = fixed_deny(&names);
    let ceiling = parse_ceiling(v.request_headers.unwrap_or(""), &deny, &v.identity)?;
    let redirect_origins = parse_origins(v.redirect_origins.unwrap_or(""))?;
    Ok(Some(HttpVerbsConfig {
        ceiling,
        redirect_origins,
        deny,
        webhooks: (webhook && v.secrets_mount).then(WebhookConfig::default),
    }))
}

impl HttpVerbsConfig {
    /// Whether a deployment may declare `name` (already lowercased).
    pub(crate) fn allows_header(&self, name: &str) -> bool {
        !self.deny.contains(name) && self.ceiling.iter().any(|c| c == name)
    }
}

/// A header the server reads identity from, with the variable that names it.
#[derive(Clone, Debug)]
pub(crate) struct IdentityHeader {
    pub(crate) name: String,
    pub(crate) source: &'static str,
}

/// The headers the server reads the caller's identity from, taken from the resolved
/// authentication configuration. Both destructurings are exhaustive, so a header that auth
/// starts reading fails to compile here until it is classed (ADR-0161 D12).
pub(crate) fn identity_headers(trusted: &crate::auth::TrustedHeaders, oidc: Option<&crate::oidc::OidcConfig>) -> Vec<IdentityHeader> {
    let crate::auth::TrustedHeaders { subject_header, roles_header, scopes_header, groups_header } = trusted;
    let mut out: Vec<IdentityHeader> = [
        (subject_header, "RESTACT_TRUSTED_IDENTITY_HEADER"),
        (roles_header, "RESTACT_TRUSTED_ROLES_HEADER"),
        (scopes_header, "RESTACT_TRUSTED_SCOPES_HEADER"),
        (groups_header, "RESTACT_TRUSTED_GROUPS_HEADER"),
    ]
    .into_iter()
    .filter_map(|(h, source)| h.as_ref().filter(|h| !h.trim().is_empty()).map(|h| IdentityHeader { name: h.clone(), source }))
    .collect();
    if let Some(crate::oidc::OidcConfig { header, issuer: _, jwks_url: _, audience: _, subject_claim: _, ttl_secs: _ }) = oidc {
        out.push(IdentityHeader { name: header.clone(), source: "RESTACT_OIDC_JWT_HEADER" });
    }
    out
}

/// Read the switches and lists from the environment. A bad value is a boot refusal naming the
/// variable. `secrets_mount` is whether the boot-verified secrets backend is open, and
/// `identity_headers` the names [`identity_headers`] resolved.
pub(crate) fn config_from_env(secrets_mount: bool, identity_headers: Vec<IdentityHeader>) -> Result<Option<HttpVerbsConfig>, String> {
    let get = |k: &str| crate::env_set(k);
    let (handlers, webhook) = (get(ENV_HANDLERS)?, get(ENV_WEBHOOK)?);
    let (request_headers, redirect_origins) = (get(ENV_REQUEST_HEADERS)?, get(ENV_REDIRECT_ORIGINS)?);
    let cfg = config_from_values(&EnvValues {
        handlers: handlers.as_deref(),
        webhook: webhook.as_deref(),
        request_headers: request_headers.as_deref(),
        redirect_origins: redirect_origins.as_deref(),
        trusted_headers: Vec::new(),
        identity: identity_headers,
        secrets_mount,
    })?;
    // Not an error: the token is simply not offered (ADR-0161 D1).
    if cfg.is_some() && !secrets_mount && webhook.as_deref().is_some_and(|w| crate::parse_switch(ENV_WEBHOOK, w) == Ok(true)) {
        tracing::info!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "{ENV_WEBHOOK} is on but no secrets mount is configured, so webhook verification is not offered"
        );
    }
    Ok(cfg)
}

/// The first value of each HTTP deploy parameter, as the query carried it (`None` = absent).
#[derive(Default)]
pub(crate) struct DeclParams {
    pub(crate) http: Option<String>,
    pub(crate) request_headers: Option<String>,
    pub(crate) http_produces: Option<String>,
    pub(crate) redirects: Option<String>,
    /// The verb's core `produces`, which an HTTP verb may not set to a type only the server writes.
    pub(crate) produces: Option<String>,
}

/// Validate the HTTP deploy parameters of the verb `route` against this server's configuration
/// (ADR-0161 D4-D6). `Ok(None)` declares no HTTP verb; `Err` is the `400` detail, which names
/// the parameter.
pub(crate) fn declaration(p: &DeclParams, cfg: &HttpVerbsConfig, route: &str) -> Result<Option<HttpDecl>, String> {
    let is_http = match p.http.as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err("http must be 'true' or 'false'".into()),
    };
    if !is_http {
        for (name, v) in [("request_headers", &p.request_headers), ("http_produces", &p.http_produces), ("redirects", &p.redirects)] {
            if v.is_some() {
                return Err(format!("{name} is present without http=true"));
            }
        }
        return Ok(None);
    }

    let mut request_headers: Vec<String> = Vec::new();
    if let Some(raw) = p.request_headers.as_deref().filter(|r| !r.is_empty()) {
        let names: Vec<&str> = raw.split(',').map(str::trim).collect();
        if names.len() > MAX_REQUEST_HEADERS {
            return Err(format!("request_headers names more than {MAX_REQUEST_HEADERS} header fields"));
        }
        for written in names {
            if !is_field_name(written) {
                return Err("request_headers must be a comma-separated list of header field names".into());
            }
            let n = written.to_ascii_lowercase();
            if !cfg.allows_header(&n) {
                return Err(format!("request_headers: '{written}' is {NOT_ALLOWED_DETAIL}"));
            }
            if !request_headers.contains(&n) {
                request_headers.push(n);
            }
        }
    }

    // The verb's own type is one it declares, so it may not be one only the server writes either.
    if let Some(core) = p.produces.as_deref() {
        if response::SERVER_TYPES.contains(&crate::http_util::media_base(core).as_str()) {
            return Err("produces may not name a type only the server writes".into());
        }
    }

    let mut produces: Vec<String> = Vec::new();
    if let Some(raw) = p.http_produces.as_deref() {
        let members: Vec<&str> = raw.split(',').collect();
        if members.len() > MAX_HTTP_PRODUCES {
            return Err(format!("http_produces names more than {MAX_HTTP_PRODUCES} media types"));
        }
        for m in members {
            if m.len() > MAX_PRODUCES_BYTES {
                return Err(format!("http_produces entries are at most {MAX_PRODUCES_BYTES} bytes"));
            }
            let m = m.trim_matches([' ', '\t']);
            if response::SERVER_TYPES.contains(&crate::http_util::media_base(m).as_str()) {
                return Err("http_produces may not name a type only the server writes".into());
            }
            // The grammar the response setter applies to a content type the verb sets.
            if response::check_content_type(m, &[m]).is_err() {
                return Err("http_produces must be a comma-separated list of single media types".into());
            }
            if !produces.iter().any(|x| x == m) {
                produces.push(m.to_string());
            }
        }
    }

    let redirects = match p.redirects.as_deref() {
        None | Some("none") => Redirects::None,
        Some("same-origin") => Redirects::SameOrigin,
        Some("listed-origins") => Redirects::ListedOrigins,
        Some(_) => return Err("redirects must be 'none', 'same-origin' or 'listed-origins'".into()),
    };
    let leaf = route.rsplit(['/', ':']).next().unwrap_or(route);
    if redirects != Redirects::None && crate::wasm_exec::accessor_required_kind(leaf).is_some() {
        return Err(format!("redirects must be 'none' on the accessor verb '{leaf}'"));
    }
    Ok(Some(HttpDecl { request_headers, produces, redirects }))
}
