//! ADR-0117: the Host allowlist (DNS-rebinding defence), the cross-origin request check
//! (CSRF defence) and the non-loopback bind interlock.
//!
//! Two router-wide middlewares, `host_guard` then `cross_origin_guard`, installed inside the
//! `http.server` span by `build_router_assembled` (D5). Neither reads or buffers the body.
//! The configuration they read (`RESTACT_ALLOWED_HOSTS`, `RESTACT_CORS_ALLOW_ORIGIN`) is
//! parsed once at boot into `AppState`; `cors_layer` reads the same `CorsOrigins` parse.

use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Request, State};
use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::Response;

use crate::app_state::AppState;
use crate::http_util::problem;
use crate::sync::LockExt;

/// Names always allowed (D1). IPv6 stays bracketed, the form a `Host` header carries.
const BUILTIN_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// Why the `Host` guard refuses a request.
pub(crate) enum HostRefusal {
    /// `400`, with the detail.
    Malformed(&'static str),
    /// `403`: this authority is not listed.
    NotAllowed(String),
}

/// The parsed `RESTACT_ALLOWED_HOSTS` (D1). The default is the unset variable.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostAllowlist {
    /// The variable held at least one entry.
    configured: bool,
    /// A lone `*`: the whole guard is off.
    any: bool,
    /// Operator-listed names, canonical (see `canonical_host`).
    extra: Vec<String>,
    /// The same entries as the operator typed them (lowercased), for rmcp's string compare.
    typed: Vec<String>,
}

impl HostAllowlist {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, String> {
        let entries: Vec<&str> = raw.unwrap_or("").split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        if entries.is_empty() {
            return Ok(Self { configured: false, any: false, extra: Vec::new(), typed: Vec::new() });
        }
        if entries.contains(&"*") {
            if entries.len() > 1 {
                return Err(format!(
                    "RESTACT_ALLOWED_HOSTS entry \"*\" cannot be combined with other entries (got {raw:?}); use \"*\" alone or list names"
                ));
            }
            return Ok(Self { configured: true, any: true, extra: Vec::new(), typed: Vec::new() });
        }
        let mut extra = Vec::new();
        let mut typed = Vec::new();
        for e in entries {
            extra.push(validate_entry(e)?);
            typed.push(e.to_ascii_lowercase());
        }
        Ok(Self { configured: true, any: false, extra, typed })
    }

    /// Was `RESTACT_ALLOWED_HOSTS` non-blank?
    pub(crate) fn is_configured(&self) -> bool {
        self.configured
    }

    /// Is the whole guard off (`*`)?
    pub(crate) fn is_any(&self) -> bool {
        self.any
    }

    /// May a `Host` / request-target authority (`name[:port]`) be served? Port ignored.
    pub(crate) fn permits(&self, authority: &str) -> bool {
        if self.any {
            return true;
        }
        let Ok(auth) = Authority::from_str(authority) else {
            return false;
        };
        let host = canonical_host(auth.host());
        BUILTIN_HOSTS.iter().any(|h| *h == host) || self.extra.contains(&host)
    }

    /// The `Host` guard's decision for a request, shared with the CORS layer (ADR-0213); `None` serves it.
    pub(crate) fn refusal(&self, uri: &Uri, headers: &HeaderMap) -> Option<HostRefusal> {
        if self.any || matches!(uri.path(), "/healthz" | "/readyz") {
            return None;
        }
        let mut authorities: Vec<&str> = Vec::new();
        let mut hosts = headers.get_all(HOST).iter();
        if let Some(first) = hosts.next() {
            if hosts.next().is_some() {
                return Some(HostRefusal::Malformed("the request carries more than one Host header"));
            }
            match first.to_str() {
                Ok(s) => authorities.push(s),
                Err(_) => return Some(HostRefusal::Malformed("the Host header is not valid text")),
            }
        }
        if let Some(a) = uri.authority() {
            authorities.push(a.as_str());
        }
        for a in &authorities {
            match Authority::from_str(a) {
                Ok(parsed) if !parsed.as_str().contains('@') => {}
                _ => return Some(HostRefusal::Malformed("the Host is not a valid host[:port]")),
            }
        }
        authorities.iter().find(|a| !self.permits(a)).map(|a| HostRefusal::NotAllowed(a.to_string()))
    }

    /// The list for rmcp's own Host check; `None` means disable it (`*`).
    pub(crate) fn rmcp_hosts(&self) -> Option<Vec<String>> {
        if self.any {
            return None;
        }
        Some(
            BUILTIN_HOSTS
                .iter()
                .map(|s| s.to_string())
                .chain(self.extra.iter().cloned())
                .chain(self.typed.iter().filter(|t| !self.extra.contains(t)).cloned())
                .collect(),
        )
    }
}

/// Lowercase; a bracketed IPv6 literal is re-formatted from its parsed value, so every spelling
/// of one address (`[2001:0db8::1]`, `[::ffff:102:304]` vs `[::ffff:1.2.3.4]`) compares equal.
fn canonical_host(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    match lower.strip_prefix('[').and_then(|r| r.strip_suffix(']')).map(Ipv6Addr::from_str) {
        Some(Ok(a)) => format!("[{a}]"),
        _ => lower,
    }
}

fn validate_entry(e: &str) -> Result<String, String> {
    let bad = |why: &str| Err(format!("RESTACT_ALLOWED_HOSTS entry {e:?} {why}"));
    let lower = e.to_ascii_lowercase();
    if let Some(inner) = lower.strip_prefix('[') {
        return match inner.strip_suffix(']') {
            Some(ip) => match Ipv6Addr::from_str(ip) {
                Ok(a) => Ok(format!("[{a}]")),
                Err(_) => bad("is not a valid bracketed IPv6 address"),
            },
            None => {
                // `[::1]:8080`: a port after the bracket.
                if inner.contains("]:") {
                    bad("must not carry a port (browsers omit default ports, so it would never match)")
                } else {
                    bad("is not a valid bracketed IPv6 address")
                }
            }
        };
    }
    if lower.contains("://") {
        return bad("must be a bare name, not a URL (no scheme)");
    }
    if lower.contains('@') {
        return bad("must not carry userinfo");
    }
    if lower.contains('/') || lower.contains('?') || lower.contains('#') {
        return bad("must not carry a path");
    }
    if lower.contains('*') {
        return bad("uses a wildcard; only a lone \"*\" is accepted");
    }
    if lower.contains(':') {
        return bad("must not carry a port (browsers omit default ports, so it would never match); write IPv6 addresses in brackets");
    }
    if lower.starts_with('.') {
        return bad("must not start with a dot (suffix forms are not supported)");
    }
    if !lower.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_') {
        return bad("is not a valid host name");
    }
    Ok(lower)
}

/// `RESTACT_PUBLIC_ORIGIN` (ADR-0153): the origin of an MCP resource uri. It must equal its own WHATWG origin
/// serialization, as restact-js's `publicOrigin` requires. A label only: never Host-allowlisted, never same-origin.
pub(crate) fn parse_public_origin(raw: Option<&std::ffi::OsStr>) -> Result<Option<String>, String> {
    let Some(raw) = raw else { return Ok(None) };
    let bad = |shown: &str| {
        Err(format!(
            "RESTACT_PUBLIC_ORIGIN {shown:?} must be an http or https origin written as a browser writes it (lower case, no default port, no userinfo, path, query or fragment, no trailing slash, no `*`, empty label or port 0)"
        ))
    };
    let Some(v) = raw.to_str() else { return bad(&raw.to_string_lossy()) };
    let Ok(u) = url::Url::parse(v) else { return bad(v) };
    let canonical = u.origin().ascii_serialization() == v;
    let host = u.host_str().unwrap_or("");
    let host = host.strip_suffix('.').unwrap_or(host);
    if !matches!(u.scheme(), "http" | "https")
        || !canonical
        || host.contains('*')
        || host.split('.').any(str::is_empty)
        || u.port() == Some(0)
    {
        return bad(v);
    }
    Ok(Some(v.to_string()))
}

/// Does the CORS list name the opaque origin `null`? (Boot warning; D3 never honours it.)
impl CorsOrigins {
    pub(crate) fn lists_null(&self) -> bool {
        matches!(self, Self::List(v) if v.iter().any(|o| o.as_bytes() == b"null"))
    }
}

/// The parsed `RESTACT_CORS_ALLOW_ORIGIN` (D3, shared with `cors_layer`).
#[derive(Clone, Debug)]
pub(crate) enum CorsOrigins {
    Off,
    Any,
    List(Vec<HeaderValue>),
}

impl CorsOrigins {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let raw = raw.unwrap_or("").trim();
        if raw.is_empty() {
            return Self::Off;
        }
        if raw == "*" {
            return Self::Any;
        }
        Self::List(raw.split(',').map(str::trim).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect())
    }
}

/// D2: does this listener address need an explicit `RESTACT_ALLOWED_HOSTS`?
pub(crate) fn bind_requires_allowlist(addr: &SocketAddr) -> bool {
    !addr.ip().to_canonical().is_loopback()
}

/// The D2 refusal text.
pub(crate) fn bind_refusal(bind: &str) -> String {
    format!(
        "fatal: RESTACT_BIND={bind} is not a loopback address; set RESTACT_ALLOWED_HOSTS to the host names clients use (comma-separated), or * to accept any Host"
    )
}

/// D2 (restactd#998): the switch that lets a host with no authentication serve a non-loopback bind.
pub(crate) const ALLOW_UNAUTHENTICATED_BIND: &str = "RESTACT_ALLOW_UNAUTHENTICATED_BIND";

/// D2 (restactd#998): does this listener address refuse to start? A non-loopback address needs
/// authentication, or the operator's explicit `RESTACT_ALLOW_UNAUTHENTICATED_BIND`. The Host
/// allowlist is no substitute: a caller writes its own `Host` header.
pub(crate) fn unauthenticated_bind_refused(addr: &SocketAddr, auth_configured: bool, allowed: bool) -> bool {
    bind_requires_allowlist(addr) && !auth_configured && !allowed
}

/// The restactd#998 refusal text.
pub(crate) fn unauthenticated_bind_refusal(bind: &str) -> String {
    format!(
        "fatal: RESTACT_BIND={bind} is not a loopback address and no authentication is configured, so anyone who can reach it can read and write; set RESTACT_JWT_SECRET, OIDC (RESTACT_OIDC_ISSUER, RESTACT_OIDC_JWKS_URL, RESTACT_OIDC_AUDIENCE) or RESTACT_TRUSTED_IDENTITY_HEADER, or set {ALLOW_UNAUTHENTICATED_BIND}=1 to serve it without authentication anyway"
    )
}

/// The restactd#998 warning when the switch is what let the host start.
pub(crate) fn unauthenticated_bind_warning(addr: &SocketAddr) -> String {
    format!(
        "warning: {ALLOW_UNAUTHENTICATED_BIND} is set and no authentication is configured; this host listens on {addr}, and anyone who can reach it can read and write"
    )
}

/// Refused values already logged, bounded (D1).
fn refused_seen() -> &'static Mutex<HashSet<String>> {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashSet::new()))
}

const REFUSED_LOG_CAP: usize = 64;
static REFUSED_CAPPED: AtomicBool = AtomicBool::new(false);

fn warn_refused_once(what: &str, value: &str) {
    if REFUSED_CAPPED.load(Ordering::Relaxed) {
        return;
    }
    let mut seen = refused_seen().lock_safe();
    let shown: String = value.chars().take(100).collect();
    if seen.len() >= REFUSED_LOG_CAP {
        if !REFUSED_CAPPED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: crate::telemetry::facade::TARGET_ACCESS,
                "further refused {what} values are not logged (already logged {REFUSED_LOG_CAP} distinct values)"
            );
        }
        return;
    }
    if seen.insert(format!("{what}:{shown}")) {
        tracing::warn!(
            target: crate::telemetry::facade::TARGET_ACCESS,
            "refused a request whose {what} is {shown:?}; add the host name to RESTACT_ALLOWED_HOSTS if clients should use it"
        );
    }
}

/// D1: refuse a request whose `Host` (or request-target authority) is not allowed.
pub(crate) async fn host_guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    match state.host_allowlist.refusal(req.uri(), req.headers()) {
        None => next.run(req).await,
        Some(HostRefusal::Malformed(detail)) => {
            problem(StatusCode::BAD_REQUEST, "invalid-input", detail.to_string(), "/act")
        }
        Some(HostRefusal::NotAllowed(authority)) => {
            warn_refused_once("Host", &authority);
            problem(
                StatusCode::FORBIDDEN,
                "forbidden",
                "the request's Host is not allowed; set RESTACT_ALLOWED_HOSTS to the host names clients use".into(),
                "/act",
            )
        }
    }
}

/// `/mcp` and `/mcp/...` are in scope on every method only while the facet is mounted
/// (`mcp_enabled`); with it off they are ordinary paths, so unsafe methods are still in scope.
fn in_cross_origin_scope(req: &Request, mcp_enabled: bool) -> bool {
    let p = req.uri().path();
    (mcp_enabled && (p == "/mcp" || p.starts_with("/mcp/")))
        || !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
}

/// D3: is this request provably same-origin, or from a listed origin?
fn is_same_origin(req: &Request, cors: &CorsOrigins) -> bool {
    let headers = req.headers();
    let mut origins = headers.get_all(ORIGIN).iter();
    let origin = origins.next();
    let multiple_origins = origins.next().is_some();
    if let (Some(o), CorsOrigins::List(list)) = (origin, cors) {
        // `null` is an opaque origin shared by every sandbox; never "listed" (ADR-0117 D3).
        if !multiple_origins && o.as_bytes() != b"null" && list.iter().any(|l| l == o) {
            return true;
        }
    }
    if let Some(sfs) = headers.get("sec-fetch-site") {
        return matches!(sfs.to_str(), Ok("same-origin") | Ok("none"));
    }
    let Some(origin) = origin else {
        return true;
    };
    if multiple_origins {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let rest = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let host_hdr = headers.get(HOST).and_then(|h| h.to_str().ok());
    let req_authority = match req.uri().authority() {
        Some(a) => Some(a.as_str()),
        None => host_hdr,
    };
    matches!(req_authority, Some(a) if a == rest)
}

/// D3: would a browser have sent this request only after a successful preflight?
fn preflight_proven(req: &Request) -> bool {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::POST) {
        return true;
    }
    // `Authorization` is deliberately NOT proof: a browser (HTTP-auth cache) or a front
    // proxy can attach it to a simple request with no preflight (ADR-0117 D3).
    let headers = req.headers();
    let mut cts = headers.get_all(CONTENT_TYPE).iter();
    let (Some(ct), None) = (cts.next(), cts.next()) else {
        return false;
    };
    let Ok(ct) = ct.to_str() else {
        return false;
    };
    let essence = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    !essence.is_empty()
        && !matches!(essence.as_str(), "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain")
}

/// D3: refuse a browser cross-origin unsafe request (and any cross-origin `/mcp` request while the facet is mounted, ADR-0093 D5).
pub(crate) async fn cross_origin_guard(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    if !in_cross_origin_scope(&req, state.mcp_enabled) || is_same_origin(&req, &state.cors_origins) {
        return next.run(req).await;
    }
    let any = matches!(state.cors_origins, CorsOrigins::Any);
    let safe_read = matches!(*req.method(), Method::GET | Method::HEAD);
    if any && (safe_read || preflight_proven(&req)) {
        return next.run(req).await;
    }
    problem(
        StatusCode::FORBIDDEN,
        "forbidden",
        "cross-origin request refused; list the caller's origin in RESTACT_CORS_ALLOW_ORIGIN".into(),
        "/act",
    )
}
