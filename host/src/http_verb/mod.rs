//! HTTP-shaped verbs and webhook verification: the switches, the request-header ceiling and the deployment declaration.
//!
//! Also the fixed deny, the redirect origins and the deploy-parameter checks (ADR-0161 D1, D2,
//! D4-D7, D12); the response rules live in `response`.

use std::collections::BTreeSet;

use crate::wasm_exec::{InputRefusal, ParamCause};
use crate::write_rules::MAX_PRODUCES_BYTES;

// Consumers: the engine, the edge and the isolation parent (ADR-0161 D11).
#[allow(dead_code)]
pub(crate) mod response;

#[cfg(test)]
mod response_tests;

// Consumers: the executors' `invoke_http` and the response setters (ADR-0161 D8).
#[allow(dead_code)]
pub(crate) mod frame;

#[cfg(test)]
pub(crate) mod frame_tests;

pub(crate) mod request;

#[cfg(test)]
mod request_tests;

pub(crate) mod verify_deploy;

pub mod webhook;

pub(crate) const ENV_HANDLERS: &str = "RESTACT_VERB_HTTP_HANDLERS";
pub(crate) const ENV_WEBHOOK: &str = "RESTACT_WEBHOOK_VERIFICATION";
pub(crate) const ENV_WEBHOOK_MAX_BODY: &str = "RESTACT_WEBHOOK_MAX_BODY_BYTES";
/// The most content a delivery may carry, and the ceiling the variable can only lower (ADR-0161 D17 step 1).
pub(crate) const WEBHOOK_BODY_CEILING: usize = 12 * 1024 * 1024;
pub(crate) const ENV_REQUEST_HEADERS: &str = "RESTACT_VERB_HTTP_REQUEST_HEADERS";
pub(crate) const ENV_REDIRECT_ORIGINS: &str = "RESTACT_VERB_HTTP_REDIRECT_ORIGINS";

/// The feature token `RESTACT_VERB_HTTP_HANDLERS` offers.
pub(crate) const TOKEN_HANDLERS: &str = "verb-http-handler";
/// The feature token for declared query parameters; it is advertised exactly when [`TOKEN_HANDLERS`] is.
pub(crate) const TOKEN_QUERY: &str = "verb-http-query";
/// Advertised with `verb-http-handler`: a verb's `Location` may be a relative reference.
pub(crate) const TOKEN_RELATIVE_LOCATION: &str = "verb-relative-location";
/// The feature token `RESTACT_WEBHOOK_VERIFICATION` offers.
pub(crate) const TOKEN_WEBHOOK: &str = "webhook-verification";

/// The tokens a record's shape implies; the server stamps them into `requires` (ADR-0161 D4).
pub(crate) fn implied_tokens(http: Option<&HttpDecl>) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = http.map(|_| TOKEN_HANDLERS).into_iter().collect();
    if http.is_some_and(|h| !h.request_query.is_empty() || h.request_query_any) {
        out.push(TOKEN_QUERY);
    }
    if http.is_some_and(|h| h.verify.is_some()) {
        out.push(TOKEN_WEBHOOK);
    }
    out
}

/// `requires` merged with the tokens the shape implies, sorted and without duplicates. The deployer's
/// own tokens stay, and a deployer cannot remove a stamp.
pub(crate) fn stamped(requires: &[String], http: Option<&HttpDecl>) -> Vec<String> {
    let mut out: Vec<String> = requires.to_vec();
    out.extend(implied_tokens(http).into_iter().map(String::from));
    out.sort();
    out.dedup();
    out
}

/// Stamps a record in place. Every write of a deployment record goes through this, so the stored
/// `requires` always holds the tokens the shape implies (ADR-0161 D4).
pub(crate) fn stamp_record(rec: &mut crate::store::DeploymentRecord) {
    rec.requires = stamped(&rec.requires, rec.http.as_ref());
}

/// A redirect grant a verb declares (`redirects=`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Redirects {
    #[default]
    None,
    SameOrigin,
    ListedOrigins,
}

impl Redirects {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Redirects::None => "none",
            Redirects::SameOrigin => "same-origin",
            Redirects::ListedOrigins => "listed-origins",
        }
    }
}

/// The signature gate of a webhook receiver (ADR-0161 D4, D22).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifyDecl {
    /// The registry name of the scheme.
    pub scheme: String,
    /// The secret reference's concrete path.
    pub secret: String,
    /// The subject whose deployment last set or kept `verify`.
    pub accepted_by: String,
}

/// What a deployment declares about its HTTP shape (ADR-0161 D4).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HttpDecl {
    /// Declared request header names, lowercased, in the order declared.
    #[serde(default)]
    pub request_headers: Vec<String>,
    /// Declared query parameter names, in the order declared; `*` is [`Self::request_query_any`], never a member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub request_query: Vec<String>,
    /// `*` was declared: an undeclared query parameter is dropped, not refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_query_any: bool,
    /// Media types the verb may set besides its `produces` type.
    #[serde(default)]
    pub produces: Vec<String>,
    #[serde(default)]
    pub(crate) redirects: Redirects,
    /// Present exactly when the verb is verify-gated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyDecl>,
}

/// Raw values of the environment variables this module reads, so a parse is a pure function.
#[derive(Default)]
pub(crate) struct EnvValues<'a> {
    pub(crate) handlers: Option<&'a str>,
    pub(crate) webhook: Option<&'a str>,
    pub(crate) request_headers: Option<&'a str>,
    pub(crate) redirect_origins: Option<&'a str>,
    /// Every header authentication reads, with the variable that names it, as [`identity_headers`]
    /// resolved them; it joins the deny and labels the boot line for a dropped default.
    pub(crate) identity: Vec<IdentityHeader>,
    /// A secret can be looked up: the server's own secrets are configured, or the embedder registered a lookup.
    pub(crate) secrets_in_service: bool,
    pub(crate) webhook_max_body: Option<&'a str>,
}

/// The server's HTTP-verb configuration, present exactly when the first switch is on (ADR-0161 D1).
#[derive(Debug)]
pub(crate) struct HttpVerbsConfig {
    /// The ceiling: lowercased exact names a deployment may declare.
    pub(crate) ceiling: std::sync::Arc<Vec<String>>,
    /// Origins `redirects=listed-origins` may name, as the `url` crate serializes them.
    // Read by the edge's Location check (ADR-0161 D11).
    #[allow(dead_code)]
    pub(crate) redirect_origins: Vec<String>,
    pub(crate) deny: std::sync::Arc<BTreeSet<String>>,
    pub(crate) webhooks: Option<WebhookConfig>,
}

/// What the webhook verifier reads while a delivery is verified (ADR-0161 D17).
#[derive(Debug)]
pub(crate) struct WebhookConfig {
    /// Step 1's limit on the content a MAC covers and the verb receives.
    pub(crate) max_body_bytes: usize,
    /// Step 6's blocking-thread bound, shared by every delivery on this node.
    pub(crate) mac: webhook::verify::MacGate,
    /// Step 5's bound on the calls of an embedder's lookup.
    pub(crate) lookups: webhook::verify::MacGate,
    /// Limits the audit lines a sender can trigger for free (steps 1 to 4).
    pub(crate) audit: webhook::verify::AuditLimiter,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self::new(WEBHOOK_BODY_CEILING)
    }
}

impl WebhookConfig {
    fn new(max_body_bytes: usize) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            max_body_bytes,
            mac: webhook::verify::MacGate::new(webhook::verify::mac_permits_for(cores)),
            lookups: webhook::verify::MacGate::new(webhook::verify::LOOKUP_PERMITS),
            audit: webhook::verify::default_audit_limiter(),
        }
    }
}

/// `RESTACT_WEBHOOK_MAX_BODY_BYTES`: whole bytes from 1 to the 12 MiB ceiling, so an operator can only lower it.
fn parse_max_body(raw: Option<&str>) -> Result<Option<usize>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let v = raw.trim();
    let shown = crate::egress::escape_field(v);
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{ENV_WEBHOOK_MAX_BODY} must be a whole number of bytes, got '{shown}'"));
    }
    match v.parse::<usize>() {
        Ok(n) if (1..=WEBHOOK_BODY_CEILING).contains(&n) => Ok(Some(n)),
        _ => {
            Err(format!("{ENV_WEBHOOK_MAX_BODY} must be between 1 and {WEBHOOK_BODY_CEILING} (12 MiB), got '{shown}'"))
        }
    }
}

impl HttpVerbsConfig {
    /// A configuration for tests, independent of the env parse.
    #[cfg(test)]
    pub(crate) fn for_test(ceiling: &[&str], redirect_origins: &[&str], webhooks: bool) -> Self {
        Self {
            ceiling: std::sync::Arc::new(ceiling.iter().map(|s| s.to_string()).collect()),
            redirect_origins: redirect_origins.iter().map(|s| s.to_string()).collect(),
            deny: std::sync::Arc::new(fixed_deny(&[])),
            webhooks: webhooks.then(WebhookConfig::default),
        }
    }
}

/// The reference host's default ceiling (draft, "Reference-host defaults"): the fields a webhook
/// receiver reads. `RESTACT_VERB_HTTP_REQUEST_HEADERS` adds to it (ADR-0161 D12).
const DEFAULT_CEILING: [&str; 14] = [
    "accept",
    "accept-language",
    "content-type",
    "x-hub-signature-256",
    "x-github-event",
    "x-github-delivery",
    "x-github-hook-id",
    "stripe-signature",
    "x-slack-signature",
    "x-slack-request-timestamp",
    "x-slack-retry-num",
    "webhook-id",
    "webhook-timestamp",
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
    "authorization",
    "proxy-authorization",
    "cookie",
    "cookie2",
    "x-forwarded-access-token",
    "x-auth-request-access-token",
    "x-pomerium-jwt-assertion",
    "cf-access-jwt-assertion",
    "x-amzn-oidc-accesstoken",
    "x-amzn-oidc-data",
    "x-goog-iap-jwt-assertion",
    "x-ms-token-aad-access-token",
    "x-forwarded-client-cert",
    "x-client-cert",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The fixed deny: the built-in names plus every header this server reads identity from.
pub(crate) fn fixed_deny(identity: &[IdentityHeader]) -> BTreeSet<String> {
    FIXED_DENY
        .iter()
        .map(|s| s.to_string())
        .chain(identity.iter().map(|h| h.name.trim().to_ascii_lowercase()))
        .collect()
}

/// RFC 9110 `token`, minus `*`: a ceiling holds exact names, never a pattern.
fn is_field_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || (b"!#$%&'+-.^_`|~".contains(&b)))
}

/// The defaults, less any a configured identity header now names, then the operator's names.
fn parse_ceiling(
    raw: &str,
    deny: &BTreeSet<String>,
    identity: &[IdentityHeader],
    log: bool,
) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for d in DEFAULT_CEILING {
        if deny.contains(d) {
            let var = identity
                .iter()
                .find(|i| i.name.trim().eq_ignore_ascii_case(d))
                .map_or("the authentication configuration", |i| i.source);
            if log {
                tracing::warn!(
                    target: crate::telemetry::facade::TARGET_BOOT,
                    "warning: '{d}' leaves the default request-header ceiling: {var} names it as a header the server reads identity from; a deployment that declares it is refused, and a stored verb that declares it answers 501"
                );
            }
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
/// a host that never enables it is unchanged (ADR-0161 D1). The lists are validated whatever the
/// switches say, so a typo shows at boot.
pub(crate) fn config_from_values(v: &EnvValues<'_>) -> Result<Option<HttpVerbsConfig>, String> {
    let (handlers, webhook) = switches(v)?;
    let deny = fixed_deny(&v.identity);
    let ceiling = parse_ceiling(v.request_headers.unwrap_or(""), &deny, &v.identity, handlers)?;
    let redirect_origins = parse_origins(v.redirect_origins.unwrap_or(""))?;
    let max_body = parse_max_body(v.webhook_max_body)?;
    if !handlers {
        let inert = [(ENV_REQUEST_HEADERS, v.request_headers), (ENV_REDIRECT_ORIGINS, v.redirect_origins)]
            .into_iter()
            .filter(|(_, raw)| raw.is_some_and(|r| !r.trim().is_empty()))
            .map(|(var, _)| var)
            .chain((webhook && v.webhook.is_some()).then_some(ENV_WEBHOOK));
        for var in inert {
            tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: {var} has no effect while {ENV_HANDLERS} is off");
        }
        return Ok(None);
    }
    tracing::info!(target: crate::telemetry::facade::TARGET_BOOT, "HTTP verbs: request-header ceiling is {}", ceiling.join(", "));
    // Only an operator's explicit setting warrants these; a default is not one.
    if webhook && v.webhook.is_some() && !v.secrets_in_service {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_BOOT,
            "warning: {ENV_WEBHOOK} is on but there is neither a RESTACT_SECRETS_URL nor an embedder's HostBuilder::secret_lookup, so webhook verification is not offered"
        );
    }
    Ok(Some(HttpVerbsConfig {
        ceiling: std::sync::Arc::new(ceiling),
        redirect_origins,
        deny: std::sync::Arc::new(deny),
        webhooks: (webhook && v.secrets_in_service)
            .then(|| WebhookConfig::new(max_body.unwrap_or(WEBHOOK_BODY_CEILING))),
    }))
}

/// Each switch as set, or on when unset.
fn switches(v: &EnvValues<'_>) -> Result<(bool, bool), String> {
    let sw = |key, raw: Option<&str>| raw.map_or(Ok(true), |r| crate::parse_switch(key, r));
    Ok((sw(ENV_HANDLERS, v.handlers)?, sw(ENV_WEBHOOK, v.webhook)?))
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
pub(crate) fn identity_headers(
    trusted: &crate::auth::TrustedHeaders,
    oidc: Option<&crate::oidc::OidcConfig>,
) -> Vec<IdentityHeader> {
    let crate::auth::TrustedHeaders { subject_header, roles_header, scopes_header, groups_header } = trusted;
    let mut out: Vec<IdentityHeader> = [
        (subject_header, "RESTACT_TRUSTED_IDENTITY_HEADER"),
        (roles_header, "RESTACT_TRUSTED_ROLES_HEADER"),
        (scopes_header, "RESTACT_TRUSTED_SCOPES_HEADER"),
        (groups_header, "RESTACT_TRUSTED_GROUPS_HEADER"),
    ]
    .into_iter()
    .filter_map(|(h, source)| {
        h.as_ref().filter(|h| !h.trim().is_empty()).map(|h| IdentityHeader { name: h.clone(), source })
    })
    .collect();
    if let Some(crate::oidc::OidcConfig {
        header,
        issuer: _,
        jwks_url: _,
        audience: _,
        subject_claim: _,
        ttl_secs: _,
        roles_claim: _,
        groups_claim: _,
    }) = oidc
    {
        out.push(IdentityHeader { name: header.clone(), source: "RESTACT_OIDC_JWT_HEADER" });
    }
    out
}

/// Read the switches and lists from the environment. A bad value is a boot refusal naming the
/// variable. `secrets_in_service` is whether a secret can be looked up at all, and
/// `identity_headers` the names [`identity_headers`] resolved.
pub(crate) fn config_from_env(
    secrets_in_service: bool,
    identity_headers: Vec<IdentityHeader>,
) -> Result<Option<HttpVerbsConfig>, String> {
    let get = |k: &str| crate::env_set(k);
    let (handlers, webhook) = (get(ENV_HANDLERS)?, get(ENV_WEBHOOK)?);
    let (request_headers, redirect_origins) = (get(ENV_REQUEST_HEADERS)?, get(ENV_REDIRECT_ORIGINS)?);
    let webhook_max_body = get(ENV_WEBHOOK_MAX_BODY)?;
    let values = EnvValues {
        handlers: handlers.as_deref(),
        webhook: webhook.as_deref(),
        request_headers: request_headers.as_deref(),
        redirect_origins: redirect_origins.as_deref(),
        identity: identity_headers,
        secrets_in_service,
        webhook_max_body: webhook_max_body.as_deref(),
    };
    config_from_values(&values)
}

/// The first value of each HTTP deploy parameter, as the query carried it (`None` = absent).
#[derive(Default)]
pub(crate) struct DeclParams {
    pub(crate) http: Option<String>,
    pub(crate) request_headers: Option<String>,
    pub(crate) request_query: Option<String>,
    pub(crate) http_produces: Option<String>,
    pub(crate) redirects: Option<String>,
    /// The verb's core `produces`, which an HTTP verb may not set to a type only the server writes.
    pub(crate) produces: Option<String>,
}

/// Validate the HTTP deploy parameters of the verb `route` against this server's configuration
/// (ADR-0161 D4-D6). `Ok(None)` declares no HTTP verb; `Err` is the `400`, whose detail names
/// the parameter.
pub(crate) fn declaration(
    p: &DeclParams,
    cfg: &HttpVerbsConfig,
    route: &str,
) -> Result<Option<HttpDecl>, InputRefusal> {
    let at = |name: &'static str, detail: String| InputRefusal::new(ParamCause::Always(name), detail);
    let is_http = match p.http.as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(at("http", "http must be 'true' or 'false'".into())),
    };
    if !is_http {
        for (name, v) in [
            ("request_headers", &p.request_headers),
            ("request_query", &p.request_query),
            ("http_produces", &p.http_produces),
            ("redirects", &p.redirects),
        ] {
            if v.is_some() {
                return Err(at(name, format!("{name} is present without http=true")));
            }
        }
        return Ok(None);
    }

    let mut request_headers: Vec<String> = Vec::new();
    if let Some(raw) = p.request_headers.as_deref().filter(|r| !r.is_empty()) {
        let names: Vec<&str> = raw.split(',').map(str::trim).collect();
        if names.len() > MAX_REQUEST_HEADERS {
            let detail = format!("request_headers names more than {MAX_REQUEST_HEADERS} header fields");
            return Err(at("request_headers", detail));
        }
        for written in names {
            if !is_field_name(written) {
                let detail = "request_headers must be a comma-separated list of header field names";
                return Err(at("request_headers", detail.into()));
            }
            let n = written.to_ascii_lowercase();
            if !cfg.allows_header(&n) {
                return Err(at("request_headers", format!("request_headers: '{written}' is {NOT_ALLOWED_DETAIL}")));
            }
            if !request_headers.contains(&n) {
                request_headers.push(n);
            }
        }
    }

    let (request_query, request_query_any) =
        parse_request_query(p.request_query.as_deref().unwrap_or("")).map_err(|d| at("request_query", d))?;
    let leaf = route.rsplit(['/', ':']).next().unwrap_or(route);
    if crate::wasm_exec::accessor_required_kind(leaf).is_some() {
        if let Some(n) = request_query.iter().find(|n| crate::query_params::PRE_DISPATCH_NAMES.contains(&n.as_str())) {
            let detail = format!(
                "request_query: '{n}' cannot be declared on the accessor verb '{leaf}': the server answers it before it chooses an accessor, so a request that carries it never reaches the verb"
            );
            return Err(at("request_query", detail));
        }
    }

    check_own_produces(p.produces.as_deref())?;

    let mut produces: Vec<String> = Vec::new();
    if let Some(raw) = p.http_produces.as_deref() {
        let members: Vec<&str> = raw.split(',').collect();
        if members.len() > MAX_HTTP_PRODUCES {
            let detail = format!("http_produces names more than {MAX_HTTP_PRODUCES} media types");
            return Err(at("http_produces", detail));
        }
        for m in members {
            if m.len() > MAX_PRODUCES_BYTES {
                let detail = format!("http_produces entries are at most {MAX_PRODUCES_BYTES} bytes");
                return Err(at("http_produces", detail));
            }
            let m = m.trim_matches([' ', '\t']);
            if response::SERVER_TYPES.contains(&crate::http_util::media_base(m).as_str()) {
                return Err(at("http_produces", "http_produces may not name a type only the server writes".into()));
            }
            // The grammar the response setter applies to a content type the verb sets.
            if response::check_content_type(m, &[m]).is_err() {
                let detail = "http_produces must be a comma-separated list of single media types";
                return Err(at("http_produces", detail.into()));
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
        Some(_) => return Err(at("redirects", "redirects must be 'none', 'same-origin' or 'listed-origins'".into())),
    };
    if redirects != Redirects::None && crate::wasm_exec::accessor_required_kind(leaf).is_some() {
        return Err(at("redirects", format!("redirects must be 'none' on the accessor verb '{leaf}'")));
    }
    Ok(Some(HttpDecl { request_headers, request_query, request_query_any, produces, redirects, verify: None }))
}

/// The core `produces` of an HTTP verb is a type the verb declares, so it may not be one only the server writes.
pub(crate) fn check_own_produces(produces: Option<&str>) -> Result<(), InputRefusal> {
    match produces {
        Some(t) if response::SERVER_TYPES.contains(&crate::http_util::media_base(t).as_str()) => Err(
            InputRefusal::new(ParamCause::Always("produces"), "produces may not name a type only the server writes"),
        ),
        _ => Ok(()),
    }
}

/// The most query parameter names a verb may declare, not counting `*`.
const MAX_REQUEST_QUERY: usize = 16;
/// The longest declared query parameter name.
const MAX_QUERY_NAME_BYTES: usize = 64;

/// Parse `request_query`: the declared names in order, deduped, and whether `*` was among them. An
/// empty value declares none. `Err` is the `400` detail.
fn parse_request_query(raw: &str) -> Result<(Vec<String>, bool), String> {
    let mut names: Vec<String> = Vec::new();
    let mut any = false;
    if raw.is_empty() {
        return Ok((names, any));
    }
    let entries: Vec<&str> = raw.split(',').map(|e| e.trim_matches([' ', '\t'])).collect();
    if entries.iter().filter(|e| **e != "*").count() > MAX_REQUEST_QUERY {
        return Err(format!("request_query names more than {MAX_REQUEST_QUERY} query parameters"));
    }
    for e in entries {
        if e == "*" {
            any = true;
            continue;
        }
        if e.is_empty() || e.len() > MAX_QUERY_NAME_BYTES || !e.bytes().all(is_unreserved) {
            let shown: String = e.chars().flat_map(char::escape_default).take(64).collect();
            return Err(format!("request_query: '{shown}' is not 1 to {MAX_QUERY_NAME_BYTES} unreserved characters"));
        }
        if e == "input" || e == "access_token" || e.starts_with('_') {
            return Err(format!(
                "request_query: '{e}' cannot be declared: 'input' is the verb's input, 'access_token' is refused on every request, and names that start with '_' are the protocol's"
            ));
        }
        if !names.iter().any(|n| n == e) {
            names.push(e.to_string());
        }
    }
    Ok((names, any))
}

/// A byte of the URI unreserved set, the characters a declared query name may use.
fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-')
}

/// What the `verify` and `verify_secret` deploy parameters say (ADR-0161 D22).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VerifyParam {
    /// Neither is present: a verify-gated verb keeps its gate.
    Absent,
    /// `verify=none`.
    Clear,
    Set {
        scheme: String,
        secret: String,
    },
}

/// Parse `verify` and `verify_secret`. `Err` is the `400`.
pub(crate) fn parse_verify(verify: Option<&str>, secret: Option<&str>) -> Result<VerifyParam, InputRefusal> {
    let at = |name: &'static str, detail: &str| Err(InputRefusal::new(ParamCause::Always(name), detail));
    match (verify, secret) {
        (None, None) => Ok(VerifyParam::Absent),
        (None, Some(_)) => at("verify_secret", "verify_secret is present without verify"),
        (Some("none"), None) => Ok(VerifyParam::Clear),
        (Some("none"), Some(_)) => at("verify_secret", "verify_secret is present with verify=none"),
        (Some(scheme), secret) => {
            if webhook::schemes::Scheme::from_name(scheme).is_none() {
                return at("verify", "verify must be 'github', 'stripe', 'slack', 'standard-webhooks' or 'none'");
            }
            match secret {
                Some(s) if !s.is_empty() => Ok(VerifyParam::Set {
                    scheme: scheme.to_string(),
                    secret: crate::wasm_exec::without_leading_slash(s).to_string(),
                }),
                _ => at("verify", "verify needs verify_secret, the name of the secret holding the key"),
            }
        }
    }
}

pub(crate) const LLM_VERIFY_DETAIL: &str = "a verify-gated verb cannot be granted llm in this version; write a work item and drain it from a schedule (see the webhook guide); deploy with llm=deny";
pub(crate) const CLEAR_OWNER_RUN_DETAIL: &str = "verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller";

/// The invariants of a stored record's HTTP shape, checked on every write of the record
/// (ADR-0161 D9, D22). `Err` is the `400`.
pub(crate) fn check_record(
    route: &str,
    is_action: bool,
    http: Option<&HttpDecl>,
    requires: &[String],
    execute: &[crate::policy::Subject],
    owner: &str,
    granted_llm: bool,
) -> Result<(), InputRefusal> {
    // A verb's gate and declaration can be kept from the stored record, so each cause lists what a request can have
    // sent to bring the check about.
    let sent = |names: &'static [&'static str], detail: &str| Err(InputRefusal::new(ParamCause::Sent(names), detail));
    let Some(h) = http else { return Ok(()) };
    if h.verify.is_some() && (!h.request_query.is_empty() || h.request_query_any) {
        return sent(&["request_query"], "request_query must be absent or empty, with no '*', on a verify-gated verb: a signature covers the body and not the query, so a parameter on a verified delivery is not something the sender signed; use a route for each source you want to tell apart");
    }
    if let Some(t) = requires.iter().find(|t| matches!(t.as_str(), "object-cas" | "object-remove-if")) {
        let detail = format!("http=true cannot be combined with requires={t}: an HTTP verb's writes commit together when it returns, so a compare-and-swap cannot join them");
        return sent(&["http", "requires"], &detail);
    }
    if h.verify.is_none() {
        return Ok(());
    }
    if !is_action {
        let detail = format!("verify applies to an action; a webhook receiver changes state ('{route}' is a function)");
        return sent(&["verify"], &detail);
    }
    if route.contains(['{', '}']) {
        return sent(&["verify"], "verify needs a concrete route; a {id} pattern route cannot be verified");
    }
    let leaf = route.rsplit(['/', ':']).next().unwrap_or(route);
    if crate::wasm_exec::accessor_required_kind(leaf).is_some() || crate::wasm_exec::is_lifecycle_hook(leaf) {
        return sent(&["verify"], &format!("verify may not be set on the reserved name '{leaf}'"));
    }
    if h.redirects != Redirects::None {
        return sent(&["verify", "redirects"], "verify needs redirects=none");
    }
    if !execute.iter().any(|s| matches!(s, crate::policy::Subject::Public)) {
        // `Always`, though `exec` may be unsent: a new verb defaults to owner-only and a redeploy keeps the
        // stored policy, so stating `exec` is what clears this.
        return Err(InputRefusal::new(
            ParamCause::Always("exec"),
            "a webhook sender calls anonymously; deploy with exec=public (the signature check is its authentication)",
        ));
    }
    if owner == "anonymous" {
        return sent(&["verify"], "an anonymous owner may not verify: the webhook account is the owner's, and the subject 'anonymous' has none");
    }
    if granted_llm {
        return sent(&["verify", "llm"], LLM_VERIFY_DETAIL);
    }
    Ok(())
}
