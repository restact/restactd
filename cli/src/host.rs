//! `HostClient` — all HTTP traffic to one REST:ACT host lives here. The client is a pure
//! HTTP client of the host: every call forwards the caller's bearer token verbatim
//! (runs-as-caller end to end), and it holds no authority of its own.
//!
//! `HostClient::with_bearer` is a zero-cost *borrowed view* (`HostCall`) carrying a
//! per-request bearer override (a server front end can take it from the incoming
//! request's own `Authorization` header) — no per-request client rebuild, no interior
//! mutability. `HostClient`'s own HTTP methods (`invoke`, `read_object`, ...) are
//! private and take the resolved bearer explicitly; `HostCall` is the only way to
//! reach them, so `with_bearer(None)` falls back to `self.bearer`, the default the
//! caller configured.

use std::time::Duration;

use crate::cmdargs::check_sent_url;
use crate::discovery::{DiscoveryDoc, VerbKind};
use crate::problem::{loggable_location, sent_location, Problem, SYNTHESIZED_DETAIL_LIMIT};
use serde_json::{json, Value};

/// Connect-phase deadline for every outbound HTTP client this client builds — bounds a
/// host that accepts the TCP connection but stalls the TLS/HTTP handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whole-request deadline (connect + send + first byte + read) for every outbound HTTP
/// client this client builds, unless the caller sets its own.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Redirect ceiling for every outbound HTTP client this client builds — pinned
/// explicitly rather than left at reqwest's own default so the ceiling is a visible,
/// intentional choice instead of a library default that could silently change.
const MAX_REDIRECTS: usize = 5;

/// Whether requests to `url` must bypass the ambient proxy environment. Only a URL that parses
/// with an `https` scheme keeps reqwest's proxy handling, since CONNECT leaves TLS end to end;
/// anything else, including text that does not parse, bypasses it so a bearer token is never
/// shown to a proxy. The decision is made on the parsed URL, the same parse reqwest applies, so
/// spellings such as `http:/h`, `http:h` or a leading control character cannot slip past.
pub fn bypasses_ambient_proxy(url: &str) -> bool {
    !reqwest::Url::parse(url).is_ok_and(|u| u.scheme() == "https")
}

/// Whether a redirect from `from` to `to` may be followed: never from `https` down to `http`,
/// which would carry the request and its bearer over a cleartext hop.
pub fn redirect_allowed(from: &reqwest::Url, to: &reqwest::Url) -> bool {
    !(from.scheme() == "https" && to.scheme() == "http")
}

/// What the redirect policy does with one hop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectDecision {
    Follow,
    Stop,
    Error(String),
}

/// The policy for one redirect. `previous` is every URL visited so far, the original first;
/// `next` is the redirect target. More than [`MAX_REDIRECTS`] hops is an error; a hop from
/// `https` down to `http` stops; a hop from `http` up to `https` is an error, since an `http`
/// target's client trusts no certificates; anything else follows.
pub fn redirect_decision(previous: &[reqwest::Url], next: &reqwest::Url) -> RedirectDecision {
    if previous.len() > MAX_REDIRECTS {
        RedirectDecision::Error("too many redirects".into())
    } else if previous.last().is_some_and(|from| !redirect_allowed(from, next)) {
        RedirectDecision::Stop
    } else if previous.last().is_some_and(|f| f.scheme() == "http") && next.scheme() == "https" {
        RedirectDecision::Error(format!(
            "the host redirects to {}; configure the https URL (an http target trusts no \
             certificates)",
            next.origin().ascii_serialization()
        ))
    } else {
        RedirectDecision::Follow
    }
}

/// The one `reqwest::Client` constructor for the whole client: `HostClient` and any other
/// fetch of a URL the host supplied go through it, so none can fall back to a bare,
/// timeout-less `Client::builder().build()`. Such a client lets a host-advertised URL
/// (attacker-influenceable, since it comes from the host verbatim) tarpit the caller
/// indefinitely or feed it an unbounded redirect chain. A response body cap is a
/// per-response concern, so each caller enforces its own.
///
/// It is built for one target: ambient proxies are off unless the target parses as
/// `https` (see [`bypasses_ambient_proxy`]), and redirects follow [`redirect_decision`].
pub fn http_client_for(target: Option<&str>, timeout: Duration) -> anyhow::Result<reqwest::Client> {
    let policy =
        reqwest::redirect::Policy::custom(|attempt| match redirect_decision(attempt.previous(), attempt.url()) {
            RedirectDecision::Follow => attempt.follow(),
            RedirectDecision::Stop => attempt.stop(),
            RedirectDecision::Error(e) => attempt.error(e),
        });
    client_with_policy(target, timeout, policy)
}

/// [`http_client_for`] that follows no redirect. A verb can choose a 3xx and its `Location`, so
/// a request carrying the caller's bearer or a body must not be replayed there; the 3xx reaches
/// the caller as the answer.
pub fn http_client_no_redirect(target: Option<&str>, timeout: Duration) -> anyhow::Result<reqwest::Client> {
    client_with_policy(target, timeout, reqwest::redirect::Policy::none())
}

fn client_with_policy(
    target: Option<&str>,
    timeout: Duration,
    policy: reqwest::redirect::Policy,
) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder().connect_timeout(CONNECT_TIMEOUT).timeout(timeout).redirect(policy);
    if target.is_some_and(bypasses_ambient_proxy) {
        b = b.no_proxy();
    }
    build_client(b, target.is_none_or(|t| !bypasses_ambient_proxy(t)))
}

/// The rustls `ClientConfig` every client in this crate carries (ADR-0133; restact#799). The
/// `ring` provider is passed to the config explicitly, so this crate never installs a
/// process-wide default and an embedding app may install whichever provider it likes. An `https`
/// config verifies servers through rustls-platform-verifier (the operating system's CA store; on
/// Linux `SSL_CERT_FILE` / `SSL_CERT_DIR` replace it); a plain-http config has an empty root set,
/// so it never loads or depends on a trust store.
fn client_tls_config(https: bool) -> Result<rustls::ClientConfig, String> {
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let mut cfg = if https {
        use rustls_platform_verifier::BuilderVerifierExt;
        builder.with_platform_verifier().map_err(|e| e.to_string())?.with_no_client_auth()
    } else {
        builder.with_root_certificates(rustls::RootCertStore::empty()).with_no_client_auth()
    };
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// Below the host's 75 s keep-alive idle close and an AWS ALB's 60 s client idle timeout, so a
/// pooled connection is dropped before the other side can close it under a reused request.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(50);

/// Builds a client from `b`, with its own preconfigured rustls config (see [`client_tls_config`]).
/// TLS options already set on `b` (`min_tls_version`, `tls_sni`, `add_root_certificate`, `danger_*`)
/// are ignored: the client always uses that preconfigured config.
pub fn build_client(b: reqwest::ClientBuilder, https: bool) -> anyhow::Result<reqwest::Client> {
    let fail = |chain: String| {
        if https {
            anyhow::anyhow!(
                "cannot build the HTTPS client: {chain}. https servers are verified against the \
                 operating system's CA store: install ca-certificates, or set SSL_CERT_FILE (or \
                 SSL_CERT_DIR) to a CA bundle"
            )
        } else {
            anyhow::anyhow!("cannot build the HTTP client: {chain}")
        }
    };
    let tls = client_tls_config(https).map_err(fail)?;
    b.pool_idle_timeout(Some(POOL_IDLE_TIMEOUT)).tls_backend_preconfigured(tls).build().map_err(|e| {
        let mut chain = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            chain.push_str(": ");
            chain.push_str(&s.to_string());
            src = s.source();
        }
        fail(chain)
    })
}

/// A host request that outlived the client's whole-request deadline. A distinct error
/// type (not just a `reqwest::Error` string) so a caller can tell a timeout from other
/// transport failures.
#[derive(Debug)]
pub struct RequestTimedOut {
    pub after: Duration,
}

impl std::fmt::Display for RequestTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the host request timed out after {}s; the host may still be working on it", self.after.as_secs())
    }
}

impl std::error::Error for RequestTimedOut {}

/// The most body bytes of a non-success answer: enough for any real problem document without
/// `restact_failure`, small enough that a proxy's error page or a verb's own error body cannot
/// balloon an error.
pub const PROBLEM_BODY_CAP: usize = 64 * 1024;

/// The read bound of every JSON call on the shared path: a verb call or an object read may answer a
/// host problem with `restact_failure`, and a default host's largest is 84,907 bytes.
pub const FAILURE_BODY_CAP: usize = 128 * 1024;

/// The most bytes a discovery document may have: 8 MiB, over 1500x the 5,379 bytes a host with
/// the demo verbs, the site and both runners served when measured.
pub const DISCOVERY_BODY_CAP: usize = 8 * 1024 * 1024;

/// The most bytes `HostClient::execute` buffers from a 2xx body unless the caller sets its own
/// bound with `HostCall::with_max_body`; the bridge's data paths pass `RESTACT_MCP_MAX_BLOB_BYTES`.
pub const DEFAULT_SUCCESS_BODY_CAP: usize = 25 * 1024 * 1024;

/// The request header that bounds what an invocation may write; lowercase, as an
/// HTTP/2 peer and the mock host see it.
pub const WRITE_SCOPE_HEADER: &str = "restact-write-scope";

/// A 2xx body longer than the cap the caller set; the body was not buffered past it.
#[derive(Debug)]
pub struct BodyTooLarge {
    pub cap: usize,
}

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the response body is larger than {} bytes", self.cap)
    }
}

impl std::error::Error for BodyTooLarge {}

/// Read a response body, stopping once `cap` bytes are held; the rest of the stream is never
/// read, so a host that streams forever (or never closes) cannot make the client buffer or
/// wait without bound. Returns at most `cap` bytes (exactly `cap` when the body is longer);
/// callers that must tell "fits" from "over" ask for `cap + 1`.
async fn read_capped(response: &mut reqwest::Response, cap: usize) -> Result<Vec<u8>, reqwest::Error> {
    let mut body: Vec<u8> = Vec::new();
    while body.len() < cap {
        let Some(chunk) = response.chunk().await? else { break };
        let room = cap - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok(body);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// A discovery document longer than `DISCOVERY_BODY_CAP`.
#[derive(Debug)]
pub struct DiscoveryTooLarge {
    pub cap: usize,
}

impl std::fmt::Display for DiscoveryTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "discovery document exceeds {} bytes", self.cap)
    }
}

impl std::error::Error for DiscoveryTooLarge {}

/// Discovery answered with a non-success HTTP status. A typed error (not message text) so a
/// caller can tell "the host answered" from "no answer at all" and render the answer, e.g. as
/// a problem tool error. `body` is the raw response, capped at `PROBLEM_BODY_CAP`
/// bytes so a problem document can be parsed whole; only the display text is cut to
/// `SYNTHESIZED_DETAIL_LIMIT` characters.
#[derive(Debug)]
pub struct DiscoveryHttpFailure {
    pub status: reqwest::StatusCode,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    /// A redirect's `Location`, resolved and without userinfo, query or fragment; `None` when the
    /// answer had none or it is not an http(s) URL.
    pub location: Option<String>,
}

impl DiscoveryHttpFailure {
    /// The body as text, cut to `SYNTHESIZED_DETAIL_LIMIT` characters for a message.
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).chars().take(SYNTHESIZED_DETAIL_LIMIT).collect()
    }
}

impl std::fmt::Display for DiscoveryHttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "discovery failed: HTTP {} body={}", self.status, self.body_text())
    }
}

impl std::error::Error for DiscoveryHttpFailure {}

/// The `calls` query value: each entry percent-encoded on its own (an inner `,` becomes `%2C`)
/// and the entries joined by a raw `,`, which is how the host splits the list (ADR-0043).
pub fn encode_calls<I, S>(entries: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = String::new();
    for (i, entry) in entries.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&crate::cmdargs::query_component(entry.as_ref()));
    }
    out
}

#[derive(Clone)]
pub struct HostClient {
    base_url: String,
    bearer: Option<String>,
    /// Follows no redirect: every request that can carry the bearer or a body.
    client: reqwest::Client,
    /// Follows [`redirect_decision`]: only a discovery request that carries no bearer.
    redirecting: reqwest::Client,
    timeout: Duration,
    /// A `Restact-Write-Scope` every request sends unless its call is marked a plain read. Once set, a
    /// request that neither carries a scope nor is a plain read is refused before it is sent, so a
    /// caller that forgot to classify a request cannot put it on the wire unbounded.
    default_write_scope: Option<String>,
}

/// The outcome of invoking a verb: either a (possibly non-2xx-but-still-JSON... no,
/// only 2xx) successful call, or a REST:ACT problem the caller should see. Transport
/// failures (connection refused, DNS, etc.) are not represented here — they bubble as
/// `anyhow::Error` from `invoke` itself, since they mean the client couldn't reach the
/// host at all, not that the host answered with an error.
pub enum Invocation {
    Ok {
        // The HTTP status of the successful reply. Not every caller reads it.
        status: u16,
        body: Value,
        // True iff the raw response bytes actually parsed as JSON; false when `body`
        // is the synthesized `$raw` fallback below (or `null` for a non-UTF-8 body). Callers of `invoke` can ignore this
        // via `..`; it exists for callers of `read_object`, which need to know whether
        // the object read genuinely produced JSON before deciding how to present it.
        is_json: bool,
        /// The response's `ETag` header, verbatim (quotes included), when the host sent one.
        /// A caller can pass it back as `if_match` (ADR-0108 D8).
        etag: Option<String>,
        /// The `Restact-Warning` members this client knows.
        warnings: Vec<crate::warning::Warning>,
        /// The response body exactly as received; `body` is `null` for a non-JSON, non-UTF-8 body.
        bytes: Vec<u8>,
        /// The response's `Content-Type` header, verbatim, when the host sent one.
        content_type: Option<String>,
        /// True when a `Content-Type` came but its bytes are not a readable string, so `content_type` is `None`.
        content_type_unreadable: bool,
        /// The response's `Location` header, verbatim, when the host sent one (a `201`'s).
        location: Option<String>,
        /// The response's `Restact-Write-Scope` header, verbatim: the host's echo of the scope it
        /// applied.
        write_scope: Option<String>,
    },
    Problem(Problem),
}

/// What an unauthenticated `OPTIONS /act/<route>` says about a verb route. Discovery lists a
/// verb only to a caller who may read or invoke it, so a route missing from a caller's
/// listing may still be deployed; `OPTIONS` is the one probe that confirms a route by name
/// without a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteProbe {
    /// `200`/`204`: a verb is deployed there. `kind` comes from `Allow` (`GET` is a
    /// function, `POST` an action) and is `None` when `Allow` is absent or names neither
    /// (or both), so the caller must not guess a method.
    Deployed { kind: Option<VerbKind> },
    /// `404`: nothing is deployed at the route.
    NotDeployed,
    /// Any other answer (`405`, `501`, a transport failure's absence of a status): the host
    /// does not offer this probe, so nothing is known.
    Unknown,
}

/// The meaning of an `OPTIONS /act/<route>` answer: `status` and the joined `Allow` header
/// values. A 404 is the only "not deployed"; a 200 or 204 with exactly one of GET or POST names
/// the kind; anything else is unknown. Shared by the bridge's client and the command line's.
pub fn classify_route_probe(status: u16, allow: &str) -> RouteProbe {
    if status == 404 {
        return RouteProbe::NotDeployed;
    }
    if status != 200 && status != 204 {
        return RouteProbe::Unknown;
    }
    let has = |m: &str| allow.split(',').any(|t| t.trim().eq_ignore_ascii_case(m));
    let kind = match (has("GET"), has("POST")) {
        (true, false) => Some(VerbKind::Function),
        (false, true) => Some(VerbKind::Action),
        _ => None,
    };
    RouteProbe::Deployed { kind }
}

/// The outcome of a bounded source read (`HostClient::verb_get_code`).
pub enum CodeReply {
    Text {
        text: String,
        etag: Option<String>,
    },
    /// More than the caller's byte bound.
    TooLarge {
        etag: Option<String>,
    },
    /// The reply was not valid UTF-8 (a compiled component, say): not text to return.
    NotText,
    Problem(Problem),
}

impl HostClient {
    pub fn new(url: &str, bearer: Option<String>) -> anyhow::Result<HostClient> {
        Self::with_timeout(url, bearer, REQUEST_TIMEOUT)
    }

    /// `new` with an explicit whole-request deadline.
    pub fn with_timeout(url: &str, bearer: Option<String>, timeout: Duration) -> anyhow::Result<HostClient> {
        let client = http_client_no_redirect(Some(url), timeout)?;
        let redirecting = http_client_for(Some(url), timeout)?;
        // The base is the parsed (canonical) spelling when the text parses, so the URL requests
        // go to is the one the proxy decision was made on.
        let base = reqwest::Url::parse(url).map_or_else(|_| url.to_string(), |u| u.to_string());
        Ok(HostClient {
            base_url: base.trim_end_matches('/').to_string(),
            bearer,
            client,
            redirecting,
            timeout,
            default_write_scope: None,
        })
    }

    /// Send `Restact-Write-Scope: <scope>` on every request except discovery, the route probe and a
    /// call marked [`HostCall::with_plain_read`].
    pub fn with_default_write_scope(mut self, scope: impl Into<String>) -> HostClient {
        self.default_write_scope = Some(scope.into());
        self
    }

    /// Refuse a request that has no scope and is not a plain read, or a plain read that is not a safe method.
    fn check_scope_class(&self, method: &reqwest::Method, ctx: &CallCtx<'_>) -> anyhow::Result<()> {
        if self.default_write_scope.is_none() || ctx.write_scope.is_some() {
            return Ok(());
        }
        if !ctx.plain_read {
            anyhow::bail!(
                "internal: a {method} request was built without a write scope or a plain-read mark; nothing was sent"
            );
        }
        if !matches!(*method, reqwest::Method::GET | reqwest::Method::HEAD) {
            anyhow::bail!("internal: a {method} request cannot be sent without the write scope; nothing was sent");
        }
        Ok(())
    }

    /// The whole-request deadline this client was built with.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// `GET {base}/.well-known/restact` — the discovery manifest this client builds
    /// everything else it does from.
    /// Every caller (production and test) goes through `with_bearer`/`HostCall` (see
    /// `with_bearer` below) — this method (and its siblings below: `invoke`,
    /// `read_object`, `list_objects`, `put_code`, `post_module`, `delete_code`) is
    /// `HostCall`'s own private implementation, taking the already-resolved bearer
    /// directly rather than reading `self.bearer`.
    async fn discover(&self, bearer: Option<&str>) -> anyhow::Result<DiscoveryDoc> {
        let url = format!("{}/.well-known/restact", self.base_url);
        // Only a request without the bearer may follow a redirect.
        let request = match bearer {
            Some(token) => self.client.get(&url).bearer_auth(token),
            None => self.redirecting.get(&url),
        };
        // A redirect the policy refused is reported with the hop before it, a URL the server chose.
        let mut response = request.send().await.map_err(|err| {
            let chosen = err.url().is_some_and(|at| reqwest::Url::parse(&url).ok().as_ref() != Some(at));
            self.classify(if chosen { err.without_url() } else { err })
        })?;
        let status = response.status();
        let content_type =
            response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        if status.is_redirection() {
            let sent = sent_location(response.headers());
            let location = sent.as_deref().and_then(|l| loggable_location(response.url(), l));
            let body = self.redirect_note(sent.is_some(), location.as_deref()).into_bytes();
            return Err(DiscoveryHttpFailure { status, content_type: None, body, location }.into());
        }
        if !status.is_success() {
            // The raw body, size-capped: a problem document must parse whole (a long
            // `detail` must not cost it its `restact_code`); only the message text is cut.
            let body = read_capped(&mut response, PROBLEM_BODY_CAP).await.map_err(|err| self.classify(err))?;
            return Err(DiscoveryHttpFailure { status, content_type, body, location: None }.into());
        }
        let bytes = read_capped(&mut response, DISCOVERY_BODY_CAP + 1).await.map_err(|err| self.classify(err))?;
        if bytes.len() > DISCOVERY_BODY_CAP {
            return Err(DiscoveryTooLarge { cap: DISCOVERY_BODY_CAP }.into());
        }
        let doc: DiscoveryDoc = serde_json::from_slice(&bytes)?;
        Ok(doc)
    }

    /// The text for a redirect that was not followed; `location` is the cleaned one, `sent` whether
    /// the answer had any. An `https` target from an `http` base keeps the "configure the https URL"
    /// advice, since an `http` client trusts no certificates.
    fn redirect_note(&self, sent: bool, location: Option<&str>) -> String {
        let Some(location) = location else {
            return match sent {
                true => "the host redirected to a Location that is not an http(s) URL; it was not followed",
                false => "the host sent a redirect without a Location; it was not followed",
            }
            .into();
        };
        let to_https = reqwest::Url::parse(&self.base_url)
            .ok()
            .zip(reqwest::Url::parse(location).ok())
            .filter(|(from, to)| from.scheme() == "http" && to.scheme() == "https");
        match to_https {
            Some((_, to)) => format!(
                "the host redirects to {}; configure the https URL (an http target trusts no \
                 certificates)",
                to.origin().ascii_serialization()
            ),
            None => format!("the host redirected to Location: {location}; the redirect was not followed"),
        }
    }

    /// Invoke one verb, following the normative REST:ACT method mapping (draft
    /// §Addressing / §taxonomy): a `function` is GET-safe and cacheable, so it's called
    /// with GET; an `action` may have side effects, so it's called with POST. `input`,
    /// when given, is sent as a JSON body either way — GET-with-body is unusual HTTP
    /// but is exactly what a pure function taking structured input needs.
    async fn invoke(
        &self,
        route: &str,
        kind: VerbKind,
        input: Option<&Value>,
        query: &[(String, String)],
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, None)?;
        let mut request = match kind {
            VerbKind::Function => self.client.get(&url),
            VerbKind::Action => self.client.post(&url),
        };
        if !query.is_empty() {
            // Each pair is its own parameter, so a repeated name stays repeated.
            request = request.query(query);
        }
        if let Some(body) = input {
            request = request.json(body);
        }
        self.execute(request, ctx).await
    }

    /// `GET {base}/act/<path_and_query>` — the object data-plane read (draft
    /// §Addressing; `docs/http-api.md` "Object collection (GET /act)").
    /// `path_and_query` is appended after `/act/` completely verbatim, including any
    /// query string: a caller that addresses objects by their real URL can pass
    /// whatever followed `/act/` in it, and the host sees exactly that; the client never
    /// interprets it.
    async fn read_object(&self, path_and_query: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path_and_query)?;
        let url = format!("{}/act/{path_and_query}", self.base_url);
        self.execute(self.client.get(&url), ctx).await
    }

    /// `GET {base}/act?pageSize=N&pageToken=T` — the object collection listing (draft
    /// §Addressing; http-api.md "Object collection"). Callers gate this on the
    /// `object-listing` feature token before ever calling it. `page_token` is opaque
    /// per the spec and may contain characters `reqwest`'s `.query()` must
    /// percent-encode (it does, via `serde_urlencoded`) — never interpolated into the
    /// URL raw.
    async fn list_objects(
        &self,
        page_size: Option<u32>,
        page_token: Option<&str>,
        filter: Option<&str>,
        read_mask: Option<&str>,
        prefix: Option<&str>,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = format!("{}/act", self.base_url);
        let mut params: Vec<(&str, String)> = Vec::new();
        if let Some(size) = page_size {
            params.push(("pageSize", size.to_string()));
        }
        if let Some(token) = page_token {
            params.push(("pageToken", token.to_string()));
        }
        // The host's AIP-160/161 query parameters (`object-query`), percent-encoded
        // by `.query()` like `pageToken`.
        if let Some(filter) = filter {
            params.push(("filter", filter.to_string()));
        }
        if let Some(mask) = read_mask {
            params.push(("readMask", mask.to_string()));
        }
        // `object-listing-prefix` (ADR-0028 L10): the head, form-encoded.
        if let Some(prefix) = prefix {
            params.push(("prefix", prefix.to_string()));
        }
        let request = self.client.get(&url).query(&params);
        self.execute(request, ctx).await
    }

    /// The host's base URL, no trailing slash — so a caller can build or parse an
    /// object's real URL under this host.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `PUT {base}/act/<path>` — the object data-plane write (draft §Addressing;
    /// `docs/http-api.md` "Data plane (the noun)"): an upsert-merge of `value`'s
    /// string-valued fields into the object's existing stored properties (creating the
    /// object if it doesn't exist), honoring per-property write ACL and `final`. Sibling
    /// to `read_object`'s GET and `delete_object` below, none of which touch a verb's
    /// `:code`/`:policy`/... property surface the way `put_code`/`post_module`/
    /// `delete_code` do.
    async fn put_object(&self, path: &str, value: &Value, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path)?;
        let url = format!("{}/act/{path}", self.base_url);
        let request = self.client.put(&url).json(value);
        self.execute(request, ctx).await
    }

    /// One request to a fixed host path (`/act/schedules`, `/operations/<id>`, ...). The
    /// caller builds `path` from validated segments only; a JSON `body` is sent as such.
    async fn registry_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = format!("{}{path}", self.base_url);
        let mut request = self.client.request(method, &url);
        if let Some(body) = body {
            request = request.json(body);
        }
        self.execute(request, ctx).await
    }

    /// `DELETE {base}/act/<path>` — remove an object's stored data (draft §Addressing;
    /// ADR-0030's `strict` object binding may cascade this to the object's bound
    /// verbs/shared state, entirely a host-side decision). See
    /// `put_object`'s doc comment for how this differs from
    /// `delete_code`, which removes a VERB's code, not an object's data.
    async fn delete_object(&self, path: &str, refuse_cascade: bool, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path)?;
        let url = format!("{}/act/{path}", self.base_url);
        let mut request = self.client.delete(&url);
        if refuse_cascade {
            request = request.query(&[("_cascade", "refuse")]);
        }
        self.execute(request, ctx).await
    }

    /// `PUT {base}/act/<route>/code` — redeploy an EXISTING route's source (management
    /// surface; draft §Addressing + ADR-0010). `Content-Type` is the source language
    /// (`application/wasm`/absent = component, anything else = a source-language token
    /// for a host interpreter tier; an unregistered language 415s) — verbatim, no
    /// client-side validation, since the host is authoritative on which languages it
    /// accepts. A caller should have confirmed in fresh discovery that `route` already
    /// exists; `route` is interpolated into the path raw, same as `invoke`'s own
    /// `/act/<route>` (it's a path segment here, not a query value, so `.query()`'s
    /// encoding doesn't apply).
    async fn put_code(
        &self,
        route: &str,
        language: &str,
        source: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some("code"))?;
        let request = self.client.put(&url).header(reqwest::header::CONTENT_TYPE, language).body(source.to_string());
        self.execute(request, ctx).await
    }

    /// `POST {base}/act/modules?verb=<route>&kind=<kind>&lang=<language>[&calls=<csv>]
    /// [&produces=<media>]` — deploy a NEW route (management surface bridging
    /// `deploy_verb`; draft §Addressing). `verb` is REST:ACT's own query parameter name
    /// for the target route (distinct from `VerbDescriptor.name`). Query values can
    /// contain `:`/`/` (the route) or `/` (media types), so they are percent-encoded rather
    /// than interpolated, same posture as `list_objects`'s `pageToken`; `calls` is appended
    /// with each entry encoded on its own and the entries joined by a raw `,` (ADR-0043). The
    /// `Content-Type` header carries `language` too; `lang=` decides when both are sent.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn post_module(
        &self,
        route: &str,
        kind: &str,
        language: &str,
        source: &str,
        calls: Option<&str>,
        produces: Option<&str>,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let mut params: Vec<(String, String)> =
            vec![("verb".into(), route.into()), ("kind".into(), kind.into()), ("lang".into(), language.into())];
        if let Some(calls) = calls {
            params.push(("calls".into(), encode_calls(calls.split(','))));
        }
        if let Some(produces) = produces {
            params.push(("produces".into(), produces.into()));
        }
        let request = self
            .client
            .post(self.module_url(&params)?)
            .header(reqwest::header::CONTENT_TYPE, language)
            .body(source.to_string());
        self.execute(request, ctx).await
    }

    /// The `POST /act/modules` URL with `params` as its query, built once so the length check
    /// and the request use the same bytes. A `calls` value is already `encode_calls` output and is
    /// appended as is: the host splits it on a raw comma before it decodes (ADR-0043).
    fn module_url(&self, params: &[(String, String)]) -> anyhow::Result<reqwest::Url> {
        let (calls, rest): (Vec<_>, Vec<_>) = params.iter().partition(|(k, _)| k == "calls");
        let mut url = reqwest::Url::parse_with_params(&format!("{}/act/modules", self.base_url), rest)?;
        if let Some((_, calls)) = calls.last() {
            let q = url.query().map_or(String::new(), |q| format!("{q}&"));
            url.set_query(Some(&format!("{q}calls={calls}")));
        }
        Ok(url)
    }

    /// `POST {base}/act/modules?<params>` with an explicit query (the deploy), which
    /// carries every declaration the caller (or a redeploy's rebuilt descriptor) names.
    /// `params` must include `verb`, `kind` and `lang`.
    async fn post_module_params(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.module_url(params)?;
        let request = self.client.post(url).header(reqwest::header::CONTENT_TYPE, language).body(source.to_string());
        self.execute(request, ctx).await
    }

    /// `DELETE {base}/act/<route>/code` — remove a route's code (management surface
    /// bridging `delete_verb`; draft §Addressing). 204 on success, folded into
    /// `Invocation::Ok` by `execute` the same way any other empty 2xx body is (the
    /// `$raw` fallback with `is_json = false`).
    async fn delete_code(&self, route: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some("code"))?;
        self.execute(self.client.delete(&url), ctx).await
    }

    /// THE one place a verb route becomes a URL: `{base}/act/<route>[/<facet>]`. The route is
    /// checked by `route::check_route` here, at the last step, so no caller can reach the
    /// wire with a route the safe builder refuses even by skipping its own
    /// caller-level check. A refusal is an error, never an encoding.
    fn verb_url(&self, route: &str, facet: Option<&str>) -> anyhow::Result<String> {
        crate::route::check_route(route).map_err(|why| anyhow::Error::new(crate::route::UnsafeRoute(why)))?;
        Ok(match facet {
            Some(facet) => format!("{}/act/{route}/{facet}", self.base_url),
            None => format!("{}/act/{route}", self.base_url),
        })
    }

    /// `OPTIONS {base}/act/<route>` sent WITHOUT a credential (a credential is never needed to
    /// confirm a route, and a refused one would turn a probe into an authentication test).
    pub async fn route_probe(&self, route: &str) -> anyhow::Result<RouteProbe> {
        let url = self.verb_url(route, None)?;
        check_sent_url(&url)?;
        let response =
            self.client.request(reqwest::Method::OPTIONS, &url).send().await.map_err(|err| self.classify(err))?;
        let allow = response
            .headers()
            .get_all(reqwest::header::ALLOW)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        Ok(classify_route_probe(response.status().as_u16(), &allow))
    }

    /// `GET {base}/act/<route>/<facet>` for a readable verb facet (`meta`, `history`,
    /// `policy`), JSON-parsed like every other host read.
    async fn verb_get(&self, route: &str, facet: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some(facet))?;
        self.execute(self.client.get(&url), ctx).await
    }

    /// `GET {base}/act/<route>/code` as TEXT, bounded: the reply is read chunk by chunk and
    /// abandoned the moment it passes `max_bytes`, so a huge source is never held whole and
    /// is never truncated into a success. The body is NOT JSON-parsed first (a source that
    /// happens to be valid JSON is still text).
    async fn verb_get_code(&self, route: &str, max_bytes: usize, ctx: &CallCtx<'_>) -> anyhow::Result<CodeReply> {
        let url = self.verb_url(route, Some("code"))?;
        check_sent_url(&url)?;
        let mut request = self.client.get(&url);
        if let Some(token) = ctx.bearer {
            request = request.bearer_auth(token);
        }
        self.check_scope_class(&reqwest::Method::GET, ctx)?;
        if let Some(scope) = ctx.write_scope {
            request = request.header(WRITE_SCOPE_HEADER, scope);
        }
        let mut response = request.send().await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let content_type =
            response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_string);
        let etag = response.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let location = sent_location(response.headers());
        let cap = if status.is_success() { max_bytes.saturating_add(1) } else { PROBLEM_BODY_CAP };
        let bytes = read_capped(&mut response, cap).await.map_err(|err| self.classify(err))?;
        if status.is_success() && bytes.len() > max_bytes {
            return Ok(CodeReply::TooLarge { etag });
        }
        if status.is_redirection() {
            return Ok(CodeReply::Problem(Problem::redirect(
                status.as_u16(),
                response.url(),
                location.as_deref(),
                content_type.as_deref(),
            )));
        }
        if !status.is_success() {
            return Ok(CodeReply::Problem(Problem::from_http(status.as_u16(), content_type.as_deref(), &bytes)));
        }
        Ok(match String::from_utf8(bytes) {
            Ok(text) => CodeReply::Text { text, etag },
            Err(_) => CodeReply::NotText,
        })
    }

    /// `PUT`/`POST {base}/act/<route>/<facet>` with a JSON body (`policy`, `props`,
    /// `rollback`).
    async fn verb_write(
        &self,
        method: reqwest::Method,
        route: &str,
        facet: &str,
        body: &Value,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some(facet))?;
        let request = self.client.request(method, &url).json(body);
        self.execute(request, ctx).await
    }

    /// A borrowed, per-request view over this client carrying a bearer override — see
    /// the module doc. `bearer` (the caller's own HTTP
    /// `Authorization`, when present) wins over `self.bearer` (the env-resolved
    /// default); `None` falls back to `self.bearer` unchanged, so a stdio caller (which
    /// never has an override) sees the same behavior as without an override. Zero
    /// cost: just a reference plus a borrowed `Option<&str>`, never a new `reqwest::
    /// Client` or any interior mutability on `self`.
    pub fn with_bearer<'a>(&'a self, bearer: Option<&'a str>) -> HostCall<'a> {
        HostCall {
            host: self,
            bearer: bearer.or(self.bearer.as_deref()),
            options: RequestOptions::default(),
            max_body: DEFAULT_SUCCESS_BODY_CAP,
            write_scope: self.default_write_scope.clone(),
            plain_read: false,
            echo: None,
            refuse_cascade: false,
        }
    }

    /// A transport error, with a deadline overrun lifted into the typed
    /// `RequestTimedOut` so a caller can report it as a timeout.
    fn classify(&self, err: reqwest::Error) -> anyhow::Error {
        if err.is_timeout() {
            anyhow::Error::new(RequestTimedOut { after: self.timeout })
        } else {
            anyhow::Error::new(err)
        }
    }

    /// Shared request-send + response-classify logic behind `invoke`, `read_object`,
    /// and `list_objects`: attach the bearer (if any), send, then turn the response
    /// into `Invocation::Ok` (2xx) or `Invocation::Problem` (anything else). Kept as
    /// one place so all three call sites share the same bearer-forwarding,
    /// problem-synthesis, and 2xx-non-JSON tolerance rather than duplicating it.
    async fn execute(&self, mut request: reqwest::RequestBuilder, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        if let Some(token) = ctx.bearer {
            request = request.bearer_auth(token);
        }
        if let Some(etag) = ctx.options.if_match.as_deref() {
            request = request.header(reqwest::header::IF_MATCH, etag);
        }
        if let Some(etag) = ctx.options.if_none_match.as_deref() {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        if let Some(key) = ctx.options.idempotency_key.as_deref() {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(scope) = ctx.write_scope {
            request = request.header(WRITE_SCOPE_HEADER, scope);
        }
        // Built first, so the URL checked is the one that is sent, query parameters included.
        let built = request.build().map_err(|err| self.classify(err))?;
        check_sent_url(built.url().as_str())?;
        if self.default_write_scope.is_some() {
            self.check_scope_class(built.method(), ctx)?;
        }

        let mut response = self.client.execute(built).await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let sent_type = response.headers().get(reqwest::header::CONTENT_TYPE);
        let content_type = sent_type.and_then(|v| v.to_str().ok()).map(str::to_string);
        let content_type_unreadable = sent_type.is_some() && content_type.is_none();
        let etag = response.headers().get(reqwest::header::ETAG).and_then(|v| v.to_str().ok()).map(str::to_string);
        let warnings = crate::warning::parse_restact_warnings(
            response.headers().get_all("restact-warning").iter().filter_map(|v| v.to_str().ok()),
        );
        let location = sent_location(response.headers());
        let write_scope = response.headers().get(WRITE_SCOPE_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
        ctx.note_echo(status.is_success(), write_scope.as_deref());
        // Both reads are bounded: a success body at the caller's cap (one byte more proves it
        // is over), a problem body at FAILURE_BODY_CAP.
        let mut truncated = false;
        let bytes = if status.is_success() {
            if response.content_length().is_some_and(|len| len > ctx.max_body as u64) {
                return Err(anyhow::Error::new(BodyTooLarge { cap: ctx.max_body }));
            }
            let bytes =
                read_capped(&mut response, ctx.max_body.saturating_add(1)).await.map_err(|err| self.classify(err))?;
            if bytes.len() > ctx.max_body {
                return Err(anyhow::Error::new(BodyTooLarge { cap: ctx.max_body }));
            }
            bytes
        } else {
            // One byte more than the cap proves a cut, so the answer can say so.
            let mut b = read_capped(&mut response, FAILURE_BODY_CAP + 1).await.map_err(|err| self.classify(err))?;
            truncated = b.len() > FAILURE_BODY_CAP;
            b.truncate(FAILURE_BODY_CAP);
            b
        };

        if status.is_success() {
            // A 2xx body that isn't JSON is tolerated, not an error (draft doesn't
            // mandate every function/action to `produce` JSON — `produces` may name
            // any media type). Wrap it under `$raw` rather than failing so the caller
            // still gets *something* structured back; `$raw` is namespaced with `$`
            // because REST:ACT reserves that prefix for system fields (ADR-0020), so it
            // can never collide with a real verb output field. Only UTF-8 text is copied
            // into it: a binary body is read from `bytes`, never from a lossy string.
            let parsed: Result<Value, _> = serde_json::from_slice(&bytes);
            let is_json = parsed.is_ok();
            let body = parsed.unwrap_or_else(|_| match std::str::from_utf8(&bytes) {
                Ok(text) => json!({"$raw": text}),
                Err(_) => Value::Null,
            });
            Ok(Invocation::Ok {
                status: status.as_u16(),
                body,
                is_json,
                etag,
                warnings,
                bytes,
                content_type,
                content_type_unreadable,
                location,
                write_scope,
            })
        } else if status.is_redirection() {
            let p = Problem::redirect(status.as_u16(), response.url(), location.as_deref(), content_type.as_deref());
            Ok(Invocation::Problem(p))
        } else {
            let mut p = Problem::from_http(status.as_u16(), content_type.as_deref(), &bytes);
            p.body_truncated = truncated;
            Ok(Invocation::Problem(p))
        }
    }
}

/// Per-request header options: `if_match` -> `If-Match`, `if_none_match` -> `If-None-Match`,
/// `idempotency_key` -> `Idempotency-Key`. Sent on every request a `HostCall` issues
/// except discovery (a conditional or idempotent discovery GET means nothing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    pub if_match: Option<String>,
    /// `If-None-Match: *` (create-only), on `POST /act/modules` (ADR-0108 D10) or an object `PUT`.
    pub if_none_match: Option<String>,
    pub idempotency_key: Option<String>,
}

/// The feature token for `If-Match` on the data plane.
pub const CONDITIONAL_REQUESTS: &str = "conditional-requests";

/// The feature token of a host whose object `DELETE` accepts `_cascade=refuse`.
pub const DELETE_REFUSE_CASCADE: &str = "delete-refuse-cascade";
/// The feature token for the `?meta=access` facet (`get_access`); the host always advertises it.
pub const OBJECT_ACCESS_READ: &str = "object-access-read";
/// The feature token for `GET <verb>/access` (`get_verb_access`); the host always advertises it.
pub const VERB_ACCESS_READ: &str = "verb-access-read";
/// ADR-0109: the feature token for the `?meta=provenance` facet (`get_provenance`); the host
/// always advertises it, and it is never tied to `delegated-tokens`.
pub const OBJECT_PROVENANCE: &str = "object-provenance";
/// ADR-0108 D12: `If-Match` on every verb-management write and `If-None-Match: *` on
/// `POST /act/modules`.
pub const VERB_CONDITIONAL_REQUESTS: &str = "verb-conditional-requests";
/// ADR-0108 D15: `If-Match` on `POST /act/modules`, compared with the verb's deployment tag.
pub const VERB_CONDITIONAL_DEPLOYMENT: &str = "verb-conditional-deployment";
/// Declared query parameters on an HTTP verb (ADR-0161, restactd#2206).
pub const VERB_HTTP_QUERY: &str = "verb-http-query";
/// `service.features` token: verbs may declare `inputSchema`/`outputSchema` (ADR-0137).
pub const VERB_SCHEMAS: &str = "verb-schemas";
/// ADR-0108 D5: a verb is born owner-only and an owner replacement keeps its policy.
pub const VERB_PRIVATE_DEFAULT: &str = "verb-private-default";
/// ADR-0108 D13: the host accepts verb creation through `POST /act/modules`.
pub const VERB_REFERENCE_DEPLOYMENT: &str = "verb-reference-deployment";

impl RequestOptions {
    /// `Err(message)` naming the unadvertised feature when an option needs one the host's
    /// `features` lack; an option is never silently dropped. `if_match_tokens` are the tokens
    /// of which ANY one makes `If-Match` honoured on the route being written (the
    /// data plane's and the verb plane's differ, ADR-0108 D12). `create_only_token` covers
    /// `If-None-Match`: `conditional-requests` on an object `PUT`,
    /// `verb-conditional-requests` on `POST /act/modules`. `Idempotency-Key` is not
    /// gated: a host that ignores the header simply does not dedupe.
    pub fn check_advertised(
        &self,
        features: &[String],
        if_match_tokens: &[&str],
        create_only_token: &str,
    ) -> Result<(), String> {
        let has = |token: &str| features.iter().any(|f| f == token);
        if self.if_match.is_some() && !if_match_tokens.iter().any(|t| has(t)) {
            let needs = if_match_tokens.iter().map(|t| format!("`{t}`")).collect::<Vec<_>>().join(" or ");
            return Err(format!(
                "'if_match' needs the host's {needs} feature, which this host does not \
                 advertise; the write was not sent"
            ));
        }
        if self.if_none_match.is_some() && !has(create_only_token) {
            return Err(format!(
                "'if_none_match' needs the host's `{create_only_token}` feature, which \
                 this host does not advertise; the write was not sent (without it the host \
                 ignores the header and would replace what is there)"
            ));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.if_match.is_none() && self.if_none_match.is_none() && self.idempotency_key.is_none()
    }
}

/// Collects the first write scope a call sent that the host's answer did not confirm.
#[derive(Debug, Default)]
pub struct EchoReport(std::sync::Mutex<Option<String>>);

impl EchoReport {
    fn record(&self, sent: &str) {
        if let Ok(mut slot) = self.0.lock() {
            slot.get_or_insert_with(|| sent.to_string());
        }
    }

    /// The scope a successful answer failed to echo, if any did.
    pub fn unconfirmed(&self) -> Option<String> {
        self.0.lock().ok().and_then(|slot| slot.clone())
    }
}

/// A borrowed per-request view over a `HostClient` carrying a resolved bearer override
/// (see `HostClient::with_bearer`). Exposes the same method surface as `HostClient`
/// itself (so callers that only ever hold a `HostCall` read
/// no differently than if they held the `HostClient` directly), but every call uses
/// this view's resolved `bearer` instead of `HostClient`'s own configured one.
pub struct HostCall<'a> {
    host: &'a HostClient,
    bearer: Option<&'a str>,
    options: RequestOptions,
    max_body: usize,
    write_scope: Option<String>,
    plain_read: bool,
    echo: Option<&'a EchoReport>,
    refuse_cascade: bool,
}

/// What a private `HostClient` method needs per request: the resolved bearer plus the
/// caller's request options. Borrowed from the `HostCall` that issued it.
struct CallCtx<'a> {
    bearer: Option<&'a str>,
    options: &'a RequestOptions,
    /// The most bytes of a 2xx body to buffer.
    max_body: usize,
    /// The `Restact-Write-Scope` value to send.
    write_scope: Option<&'a str>,
    /// A safe read on a route that does not take the field.
    plain_read: bool,
    /// Where a successful answer that does not echo `write_scope` is reported.
    echo: Option<&'a EchoReport>,
}

impl CallCtx<'_> {
    fn note_echo(&self, success: bool, echo: Option<&str>) {
        if let (true, Some(sent), Some(report)) = (success, self.write_scope, self.echo) {
            if !crate::cmdargs::write_scope_echo_confirms(sent, echo) {
                report.record(sent);
            }
        }
    }
}

impl<'a> HostCall<'a> {
    /// Attach request options to every request this view sends (except discovery).
    pub fn with_options(mut self, options: RequestOptions) -> HostCall<'a> {
        self.options = options;
        self
    }

    /// Make `delete_object` send `_cascade=refuse`, so the host removes no verb with the object; the
    /// caller has checked it advertises `delete-refuse-cascade`.
    pub fn with_refuse_cascade(mut self) -> HostCall<'a> {
        self.refuse_cascade = true;
        self
    }

    /// Bound the 2xx body this view buffers; a longer one fails with `BodyTooLarge`.
    pub fn with_max_body(mut self, max_body: usize) -> HostCall<'a> {
        self.max_body = max_body;
        self
    }

    /// Send `Restact-Write-Scope: <scope>` on every request this view issues; the caller
    /// has checked the host advertises `invocation-write-scope`.
    pub fn with_write_scope(mut self, scope: impl Into<String>) -> HostCall<'a> {
        self.write_scope = Some(scope.into());
        self
    }

    /// Send this view's safe reads without the client's default write scope: the host takes the field only on
    /// the object and invocation routes. A non-safe method through this view is refused before it is sent.
    pub fn with_plain_read(mut self) -> HostCall<'a> {
        self.write_scope = None;
        self.plain_read = true;
        self
    }

    /// Report into `report` each successful answer that does not confirm the scope this view sent.
    pub fn with_echo_report(mut self, report: &'a EchoReport) -> HostCall<'a> {
        self.echo = Some(report);
        self
    }

    /// The write scope this view sends, if any.
    pub fn write_scope(&self) -> Option<&str> {
        self.write_scope.as_deref()
    }

    /// Whether the caller asked for a conditional request (`If-Match`).
    pub fn if_match_set(&self) -> bool {
        self.options.if_match.is_some()
    }

    /// Whether the caller asked for create-only (`If-None-Match: *`).
    pub fn if_none_match_set(&self) -> bool {
        self.options.if_none_match.is_some()
    }

    fn ctx(&self) -> CallCtx<'_> {
        CallCtx {
            bearer: self.bearer,
            options: &self.options,
            max_body: self.max_body,
            write_scope: self.write_scope.as_deref(),
            plain_read: self.plain_read,
            echo: self.echo,
        }
    }
}

impl HostCall<'_> {
    pub fn base_url(&self) -> &str {
        self.host.base_url()
    }

    /// The bearer this call sends: the per-request override, else the host's own.
    pub fn bearer(&self) -> Option<&str> {
        self.bearer
    }

    pub async fn discover(&self) -> anyhow::Result<DiscoveryDoc> {
        self.host.discover(self.bearer).await
    }

    pub async fn invoke(&self, route: &str, kind: VerbKind, input: Option<&Value>) -> anyhow::Result<Invocation> {
        self.host.invoke(route, kind, input, &[], &self.ctx()).await
    }

    /// `invoke` with query parameters (an HTTP verb's declared names, feature `verb-http-query`).
    pub async fn invoke_with_query(
        &self,
        route: &str,
        kind: VerbKind,
        input: Option<&Value>,
        query: &[(String, String)],
    ) -> anyhow::Result<Invocation> {
        self.host.invoke(route, kind, input, query, &self.ctx()).await
    }

    /// See [`RouteProbe`]: an unauthenticated `OPTIONS` on the route.
    pub async fn route_probe(&self, route: &str) -> anyhow::Result<RouteProbe> {
        self.host.route_probe(route).await
    }

    pub async fn read_object(&self, path_and_query: &str) -> anyhow::Result<Invocation> {
        self.host.read_object(path_and_query, &self.ctx()).await
    }

    pub async fn list_objects(&self, page_size: Option<u32>, page_token: Option<&str>) -> anyhow::Result<Invocation> {
        self.list_objects_query(page_size, page_token, None, None, None).await
    }

    /// `list_objects` with the `filter`/`readMask` query parameters and the
    /// `object-listing-prefix` `prefix` (the head only; callers check the token).
    pub async fn list_objects_query(
        &self,
        page_size: Option<u32>,
        page_token: Option<&str>,
        filter: Option<&str>,
        read_mask: Option<&str>,
        prefix: Option<&str>,
    ) -> anyhow::Result<Invocation> {
        self.host.list_objects(page_size, page_token, filter, read_mask, prefix, &self.ctx()).await
    }

    pub async fn put_code(&self, route: &str, language: &str, source: &str) -> anyhow::Result<Invocation> {
        self.host.put_code(route, language, source, &self.ctx()).await
    }

    #[cfg(test)]
    pub async fn post_module(
        &self,
        route: &str,
        kind: &str,
        language: &str,
        source: &str,
        calls: Option<&str>,
        produces: Option<&str>,
    ) -> anyhow::Result<Invocation> {
        self.host.post_module(route, kind, language, source, calls, produces, &self.ctx()).await
    }

    /// The refusal for a deploy whose `POST /act/modules` request would exceed the request-target
    /// limit; it measures the same URL `post_module_params` sends.
    pub fn check_module_target(&self, params: &[(String, String)]) -> Result<(), crate::cmdargs::TargetTooLong> {
        let Ok(url) = self.host.module_url(params) else {
            return Ok(());
        };
        check_sent_url(url.as_str())
    }

    pub async fn post_module_params(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
    ) -> anyhow::Result<Invocation> {
        self.host.post_module_params(params, language, source, &self.ctx()).await
    }

    /// `post_module_params` with `If-None-Match: *` (create-only, ADR-0108 D10) added to
    /// this call's options for this one request. The caller has checked the host advertises
    /// `verb-conditional-requests`: without it the host would ignore the header.
    pub async fn post_module_params_create_only(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
    ) -> anyhow::Result<Invocation> {
        let mut options = self.options.clone();
        options.if_none_match = Some("*".to_string());
        self.post_module_params_with(params, language, source, &options).await
    }

    /// `post_module_params` with `If-Match: <tag>` added for this one request. The caller has
    /// checked the host advertises `verb-conditional-deployment`.
    pub async fn post_module_params_if_match(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
        tag: &str,
    ) -> anyhow::Result<Invocation> {
        let mut options = self.options.clone();
        options.if_match = Some(tag.to_string());
        self.post_module_params_with(params, language, source, &options).await
    }

    async fn post_module_params_with(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
        options: &RequestOptions,
    ) -> anyhow::Result<Invocation> {
        let ctx = CallCtx {
            bearer: self.bearer,
            options,
            max_body: self.max_body,
            write_scope: self.write_scope.as_deref(),
            plain_read: self.plain_read,
            echo: self.echo,
        };
        self.host.post_module_params(params, language, source, &ctx).await
    }

    pub async fn delete_code(&self, route: &str) -> anyhow::Result<Invocation> {
        self.host.delete_code(route, &self.ctx()).await
    }

    pub async fn verb_get(&self, route: &str, facet: &str) -> anyhow::Result<Invocation> {
        self.host.verb_get(route, facet, &self.ctx()).await
    }

    pub async fn verb_get_code(&self, route: &str, max_bytes: usize) -> anyhow::Result<CodeReply> {
        self.host.verb_get_code(route, max_bytes, &self.ctx()).await
    }

    pub async fn verb_put(&self, route: &str, facet: &str, body: &Value) -> anyhow::Result<Invocation> {
        self.host.verb_write(reqwest::Method::PUT, route, facet, body, &self.ctx()).await
    }

    pub async fn verb_post(&self, route: &str, facet: &str, body: &Value) -> anyhow::Result<Invocation> {
        self.host.verb_write(reqwest::Method::POST, route, facet, body, &self.ctx()).await
    }

    pub async fn put_object(&self, path: &str, value: &Value) -> anyhow::Result<Invocation> {
        self.host.put_object(path, value, &self.ctx()).await
    }

    pub async fn delete_object(&self, path: &str) -> anyhow::Result<Invocation> {
        self.host.delete_object(path, self.refuse_cascade, &self.ctx()).await
    }

    /// Follow the operation a 202 started: `location` (a URI reference, resolved against
    /// `request_url`) wins, else the `name` member joined to the base as text so a path prefix
    /// survives. `statusUrl` and `callId` never name one. The bearer goes only to a URL under the base.
    pub async fn follow_operation(
        &self,
        request_url: &str,
        location: Option<&str>,
        started: &Value,
    ) -> anyhow::Result<Invocation> {
        let url = match location {
            Some(loc) => reqwest::Url::parse(request_url)?.join(loc)?,
            None => {
                let name = started
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|n| n.starts_with("operations/") && !n.contains(['?', '#', '\\']))
                    .filter(|n| n.split('/').all(|s| s != ".." && s != "."))
                    .ok_or_else(|| anyhow::anyhow!("the reply names no operation (no Location, no `name`)"))?;
                let url = reqwest::Url::parse(&format!("{}/{name}", self.host.base_url))?;
                // The parser folds `%2e%2e` and tab-split dots into dot segments; the result must still sit under the base.
                let prefix =
                    format!("{}/operations/", reqwest::Url::parse(&self.host.base_url)?.path().trim_end_matches('/'));
                anyhow::ensure!(url.path().starts_with(&prefix), "operation name {name:?} leaves {prefix}");
                url
            }
        };
        let home = reqwest::Url::parse(&self.host.base_url)?;
        let bearer = if is_under_base(&url, &home) { self.bearer } else { None };
        // An operation keeps the scope it started under, so its poll is a plain read.
        let ctx = CallCtx {
            bearer,
            options: &self.options,
            max_body: self.max_body,
            write_scope: None,
            plain_read: true,
            echo: None,
        };
        self.host.execute(self.host.client.get(url), &ctx).await
    }

    /// A request to a registrations/operations path; see
    /// `HostClient::registry_request`.
    pub async fn registry_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
    ) -> anyhow::Result<Invocation> {
        self.host.registry_request(method, path, body, &self.ctx()).await
    }

    /// `PUT {base}/act/<path>` with the RAW `bytes` and `Content-Type: content_type`
    /// (the host stores a non-JSON body as a content-addressed blob). `path` goes
    /// through `check_blob_path` before anything is sent; a non-2xx reply is
    /// `Invocation::Problem` (the host's own 413 included).
    pub async fn put_blob(&self, path: &str, bytes: Vec<u8>, content_type: &str) -> anyhow::Result<Invocation> {
        crate::route::check_blob_path(path, crate::route::DEFAULT_FACET_HINT)?;
        let url = format!("{}/act/{path}", self.host.base_url);
        let request = self.host.client.put(&url).header(reqwest::header::CONTENT_TYPE, content_type).body(bytes);
        self.host.execute(request, &self.ctx()).await
    }

    /// `GET {base}/act/<path>` returning the body BYTES verbatim (never lossy-decoded as
    /// text), the stored `Content-Type` and the `ETag`. Same path rules as `put_blob`.
    /// Unbounded, so only tests use it; callers use `get_blob_bounded`.
    #[cfg(test)]
    pub(crate) async fn get_blob(&self, path: &str) -> anyhow::Result<BlobFetch> {
        self.get_blob_bounded(path, usize::MAX).await
    }

    /// `get_blob` that stops reading the moment the body passes `max_bytes` (a declared
    /// `Content-Length` over the cap is refused before the body is read), failing with
    /// `BlobTooLarge` rather than truncating.
    pub async fn get_blob_bounded(&self, path: &str, max_bytes: usize) -> anyhow::Result<BlobFetch> {
        crate::route::check_blob_path(path, crate::route::DEFAULT_FACET_HINT)?;
        let url = format!("{}/act/{path}", self.host.base_url);
        check_sent_url(&url)?;
        let mut request = self.host.client.get(&url);
        if let Some(token) = self.bearer {
            request = request.bearer_auth(token);
        }
        let ctx = self.ctx();
        self.host.check_scope_class(&reqwest::Method::GET, &ctx)?;
        if let Some(scope) = ctx.write_scope {
            request = request.header(WRITE_SCOPE_HEADER, scope);
        }
        let mut response = request.send().await.map_err(|err| self.host.classify(err))?;
        let status = response.status();
        let header = |name: reqwest::header::HeaderName| {
            response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string)
        };
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let etag = header(reqwest::header::ETAG);
        let location = sent_location(response.headers());
        ctx.note_echo(
            status.is_success(),
            header(reqwest::header::HeaderName::from_static(WRITE_SCOPE_HEADER)).as_deref(),
        );
        if status.is_success() && response.content_length().is_some_and(|len| len > max_bytes as u64) {
            return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
        }
        let cap = if status.is_success() { max_bytes.saturating_add(1) } else { FAILURE_BODY_CAP };
        let bytes = read_capped(&mut response, cap).await.map_err(|err| self.host.classify(err))?;
        if status.is_success() && bytes.len() > max_bytes {
            return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
        }
        if status.is_redirection() {
            return Ok(BlobFetch::Problem(Problem::redirect(
                status.as_u16(),
                response.url(),
                location.as_deref(),
                content_type.as_deref(),
            )));
        }
        if !status.is_success() {
            return Ok(BlobFetch::Problem(Problem::from_http(status.as_u16(), content_type.as_deref(), &bytes)));
        }
        Ok(BlobFetch::Ok(BlobReply { bytes, content_type, etag }))
    }
}

/// A blob body longer than the cap the caller set.
#[derive(Debug)]
pub struct BlobTooLarge {
    pub max_bytes: usize,
}

impl std::fmt::Display for BlobTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the blob is larger than {} bytes", self.max_bytes)
    }
}

impl std::error::Error for BlobTooLarge {}

/// A fetched blob: the exact bytes plus the headers `get_blob` reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobReply {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub etag: Option<String>,
}

/// `HostCall::get_blob`'s outcome: the blob, or the host's problem reply (404, 403, ...).
#[derive(Debug)]
pub enum BlobFetch {
    Ok(BlobReply),
    Problem(Problem),
}

/// Whether `url` lies under `base`: the same origin and a path that is the base's path prefix or
/// inside it, whole segments only. A server-supplied reference outside it belongs to another
/// application on the origin and must not receive the bearer. Both are parsed, so dot segments
/// (`%2e%2e` included) are already folded. A path holding an encoded slash or backslash is never
/// under the base: nginx and Caddy decode them before routing, so the request lands elsewhere.
pub fn is_under_base(url: &reqwest::Url, base: &reqwest::Url) -> bool {
    if url.origin() != base.origin() {
        return false;
    }
    let prefix = base.path().trim_end_matches('/');
    let path = url.path();
    let lower = path.to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }
    prefix.is_empty() || path == prefix || path.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{mock_once, mock_router, problem_reply};

    fn under(url: &str, base: &str) -> bool {
        is_under_base(&reqwest::Url::parse(url).unwrap(), &reqwest::Url::parse(base).unwrap())
    }

    #[test]
    fn is_under_base_origin_segments_and_encoding_checks() {
        let base = "http://h:1/restact";
        for (url, want, label) in [
            ("http://h:1/restact", true, "equal to prefix"),
            ("http://h:1/restact/", true, "trailing slash"),
            ("http://h:1/restact/operations/7?x=1", true, "child with query"),
            ("http://h:1/restactx/operations/7", false, "sibling prefix"),
            ("http://h:1/other", false, "other path"),
            ("http://h:1/", false, "root"),
            ("http://h:1/restact/../other", false, "dot-dot folded"),
            ("http://h:1/restact/%2e%2e/other", false, "encoded dot-dot"),
            ("http://h:1/restact/%2E%2E/other", false, "uppercase encoded dot-dot"),
            ("http://h:1/restact/.%2E/other", false, "mixed encoded dot-dot"),
            ("http://h:2/restact/operations/7", false, "different port"),
            ("https://h:1/restact/operations/7", false, "different scheme"),
            ("http://g:1/restact/operations/7", false, "different host"),
        ] {
            assert_eq!(under(url, base), want, "{label}: {url}");
        }

        // Encoded separators are never under base (nginx/Caddy decode %2F and %5C).
        for b in ["http://h:1/restact", "http://h:1"] {
            for path in [
                "/restact/..%2Fother-app/collect",
                "/restact/..%2fother-app/collect",
                "/restact/%2e%2e%2fother-app/collect",
                "/restact%2F..%2Fother-app/collect",
                "/restact/..%5Cother-app/collect",
                "/restact/..%5cother-app/collect",
                "/restact/operations%2F7",
            ] {
                assert!(!under(&format!("http://h:1{path}"), b), "{path} under {b}");
            }
        }

        // Trailing slash on base & empty prefix.
        assert!(under("http://h:1/restact", "http://h:1/restact/"));
        assert!(under("http://h:1/restact/a", "http://h:1/restact/"));
        assert!(!under("http://h:1/restactx", "http://h:1/restact/"));
        assert!(under("http://h:1/anything/at/all", "http://h:1"));
        assert!(under("http://h:1/", "http://h:1/"));
        assert!(!under("http://g:1/anything", "http://h:1"));

        // Scheme, host, and effective port matrix.
        let origin = "https://host.example";
        let cases: &[(&str, &str, bool)] = &[
            ("https://host.example", origin, true),
            ("https://host.example:443", origin, true),
            ("https://host.example", "https://host.example:443", true),
            ("https://host.example:8443", origin, false),
            ("http://host.example:80", "http://host.example", true),
            ("https://HOST.Example", origin, true),
            ("https://user:pw@host.example", origin, true),
            ("https://host.example@evil.example", origin, false),
            ("https://host.example.", origin, false),
            ("http://host.example", origin, false),
            ("http://host.example:443", origin, false),
            ("http://[::1]:8080", "http://[::1]:8080", true),
            ("http://[::1]:9090", "http://[::1]:8080", false),
            ("http://[::1]:8080", "http://127.0.0.1:8080", false),
        ];
        for (url, b, same) in cases {
            for (prefix, path) in [("", "/x"), ("/restact", "/restact/x")] {
                assert_eq!(
                    under(&format!("{url}{path}"), &format!("{b}{prefix}")),
                    *same,
                    "{url}{path} vs {b}{prefix}"
                );
            }
        }
        assert!(reqwest::Url::parse("//other/x").is_err());
        assert!(reqwest::Url::parse("not a url").is_err());
    }

    #[tokio::test]
    async fn base_url_and_bearer_precedence() {
        assert_eq!(HostClient::new("http://example.test:8080/", None).unwrap().base_url(), "http://example.test:8080");

        let mock = mock_router(|_| crate::testing::json_reply(200, &json!({}))).await;
        let with_env = HostClient::new(&mock.url, Some("env-token".to_string())).unwrap();
        let anon = HostClient::new(&mock.url, None).unwrap();

        with_env.with_bearer(None).invoke("docs:summarize", VerbKind::Function, None).await.unwrap();
        with_env.with_bearer(Some("override-token")).invoke("docs:summarize", VerbKind::Function, None).await.unwrap();
        anon.with_bearer(None).invoke("docs:summarize", VerbKind::Function, None).await.unwrap();

        let reqs = mock.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].header("authorization"), Some("Bearer env-token"));
        assert_eq!(reqs[1].header("authorization"), Some("Bearer override-token"));
        assert_eq!(reqs[2].header("authorization"), None);
    }

    #[tokio::test]
    async fn invoke_methods_bodies_and_response_shapes() {
        let mock = mock_router(|req| match req.path.as_str() {
            "/act/docs:problem" => (
                429,
                "content-type: application/problem+json\r\n".to_string(),
                br#"{"status": 429, "restact_code": "cpu-budget"}"#.to_vec(),
            ),
            "/act/docs:text" => (200, "content-type: text/plain\r\n".to_string(), b"plain text, not json".to_vec()),
            "/act/docs:thumbnail" => {
                (200, "content-type: image/png\r\n".to_string(), b"\x89PNG\r\n\x1a\n\xff\xfe\x00".to_vec())
            }
            _ => crate::testing::json_reply(200, &json!({})),
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);

        // Function GET, Action POST with JSON body.
        call.invoke("docs:summarize", VerbKind::Function, None).await.unwrap();
        let input = json!({"count": 3});
        call.invoke(":bulkImport", VerbKind::Action, Some(&input)).await.unwrap();

        // 429 problem+json -> Invocation::Problem.
        match call.invoke("docs:problem", VerbKind::Function, None).await.unwrap() {
            Invocation::Problem(p) => assert_eq!(p.restact_code.as_deref(), Some("cpu-budget")),
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }

        // 2xx non-JSON text -> tolerated with $raw.
        match call.invoke("docs:text", VerbKind::Function, None).await.unwrap() {
            Invocation::Ok { status, body, is_json, .. } => {
                assert_eq!(status, 200);
                assert_eq!(body["$raw"], "plain text, not json");
                assert!(!is_json);
            }
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }

        // 2xx binary -> exact bytes & content-type, null parsed body.
        match call.invoke("docs:thumbnail", VerbKind::Function, None).await.unwrap() {
            Invocation::Ok { body, bytes, content_type, is_json, .. } => {
                assert!(body.is_null());
                assert_eq!(bytes, b"\x89PNG\r\n\x1a\n\xff\xfe\x00");
                assert_eq!(content_type.as_deref(), Some("image/png"));
                assert!(!is_json);
            }
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }

        let reqs = mock.requests();
        assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("GET", "/act/docs:summarize"));
        assert_eq!((reqs[1].method.as_str(), reqs[1].path.as_str()), ("POST", "/act/:bulkImport"));
        assert_eq!(serde_json::from_slice::<Value>(&reqs[1].body).unwrap(), input);
    }

    #[tokio::test]
    async fn a_redirect_location_is_cleaned_and_capped_before_anything_holds_it() {
        let header = format!("location: /{}?k=q-secret\r\n", "x".repeat(SYNTHESIZED_DETAIL_LIMIT * 2));
        let (url, _h) = mock_once(302, Box::leak(header.into_boxed_str()), b"").await;
        let err = HostClient::new(&url, None).unwrap().with_bearer(Some("t")).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        let location = failure.location.as_deref().expect("a location");
        assert!(location.starts_with(&url), "the location is not resolved");
        assert_eq!(location.chars().count(), SYNTHESIZED_DETAIL_LIMIT);
        assert!(!err.to_string().contains("q-secret"));
    }

    /// A `Location` in raw UTF-8 names its target at every place that reads the header, and still without
    /// userinfo, query or fragment.
    #[tokio::test]
    async fn a_non_ascii_redirect_location_is_read_everywhere() {
        const SENT: &str = "http://u-secret:p-secret@other.example/caf\u{e9}?k=q-secret#f-secret";
        const SHOWN: &str =
            "the host redirected to Location: http://other.example/caf%C3%A9; the redirect was not followed";
        let mock = mock_router(|_| (302, format!("location: {SENT}\r\n"), Vec::new())).await;
        let host = HostClient::new(&mock.url, None).unwrap();

        let err = host.with_bearer(Some("t")).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        assert!(failure.location.as_deref() == Some("http://other.example/caf%C3%A9"), "discovery: the location");
        assert!(failure.body_text() == SHOWN, "discovery: the sentence");
        assert!(!err.to_string().contains("secret"), "discovery: part of the Location was shown");

        let call = host.with_bearer(None);
        let Invocation::Problem(invoked) = call.invoke("docs:go", VerbKind::Action, None).await.unwrap() else {
            panic!("invoke: expected a problem")
        };
        let CodeReply::Problem(code) = call.verb_get_code("docs:go", 100).await.unwrap() else {
            panic!("code: expected a problem")
        };
        let BlobFetch::Problem(blob) = call.get_blob("docs/a").await.unwrap() else {
            panic!("blob: expected a problem")
        };
        for (at, p) in [("invoke", invoked), ("code", code), ("blob", blob)] {
            assert!(p.detail.as_deref() == Some(SHOWN), "{at}: the sentence");
            assert!(p.location.as_deref() == Some(SENT), "{at}: the location as sent");
        }
    }

    #[tokio::test]
    async fn discovery_failure_body_cap_and_truncation() {
        // Over PROBLEM_BODY_CAP: kept bytes stop at cap, message stays short.
        let huge = "x".repeat(PROBLEM_BODY_CAP + 6 * 1024);
        let (url, _h) =
            mock_once(500, "content-type: text/plain\r\n", Box::leak(huge.into_bytes().into_boxed_slice())).await;
        let err = HostClient::new(&url, None).unwrap().with_bearer(None).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        assert_eq!(failure.body.len(), PROBLEM_BODY_CAP);
        assert_eq!(failure.body_text().chars().count(), SYNTHESIZED_DETAIL_LIMIT);
        assert!(err.to_string().len() < 2 * SYNTHESIZED_DETAIL_LIMIT);

        // Past display limit but under cap: parsed whole, restact_code kept.
        let problem =
            format!(r#"{{"status":401,"restact_code":"unauthenticated","detail":"{}"}}"#, "y".repeat(10 * 1024));
        let (url, _h) = mock_once(
            401,
            "content-type: application/problem+json\r\n",
            Box::leak(problem.into_bytes().into_boxed_slice()),
        )
        .await;
        let err = HostClient::new(&url, None).unwrap().with_bearer(None).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().unwrap();
        let parsed =
            crate::problem::Problem::from_http(failure.status.as_u16(), failure.content_type.as_deref(), &failure.body);
        assert_eq!(parsed.restact_code.as_deref(), Some("unauthenticated"));
        assert!(err.to_string().len() < 2 * SYNTHESIZED_DETAIL_LIMIT);

        // Huge HTML error page truncated to SYNTHESIZED_DETAIL_LIMIT.
        let huge_html = "x".repeat(SYNTHESIZED_DETAIL_LIMIT * 4);
        let (url, _h) =
            mock_once(500, "content-type: text/html\r\n", Box::leak(huge_html.clone().into_bytes().into_boxed_slice()))
                .await;
        let msg = HostClient::new(&url, None).unwrap().with_bearer(None).discover().await.unwrap_err().to_string();
        assert!(msg.contains("discovery failed") && msg.contains("HTTP 500"), "{msg}");
        assert!(msg.len() < huge_html.len());
        assert_eq!(msg.chars().filter(|c| *c == 'x').count(), SYNTHESIZED_DETAIL_LIMIT);
    }

    #[tokio::test]
    async fn object_reads_and_listings() {
        let mock = mock_router(|req| match req.path.as_str() {
            "/act/docs/architecture?meta=policy" => crate::testing::json_reply(200, &json!({})),
            "/act/docs/architecture" => {
                crate::testing::json_reply(200, &json!({"$version": 3, "name": "architecture"}))
            }
            "/act/docs/missing" => problem_reply(404, "no such object"),
            _ => crate::testing::json_reply(200, &json!({"objects": []})),
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);

        call.read_object("docs/architecture?meta=policy").await.unwrap();
        match call.read_object("docs/architecture").await.unwrap() {
            Invocation::Ok { body, is_json, .. } => {
                assert!(is_json);
                assert_eq!(body["$version"], 3);
            }
            Invocation::Problem(_) => panic!("expected Ok"),
        }
        match call.read_object("docs/missing").await.unwrap() {
            Invocation::Problem(p) => {
                assert_eq!(p.status, Some(404));
                assert_eq!(p.detail.as_deref(), Some("no such object"));
            }
            Invocation::Ok { .. } => panic!("expected Problem"),
        }
        call.list_objects(None, None).await.unwrap();
        call.list_objects_query(None, None, None, None, Some("ws/a b&c/")).await.unwrap();
        call.list_objects(Some(5), Some("tok en&more")).await.unwrap();

        let reqs = mock.requests();
        assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("GET", "/act/docs/architecture?meta=policy"));
        assert_eq!((reqs[3].method.as_str(), reqs[3].path.as_str()), ("GET", "/act"));
        assert!(reqs[4].path.contains("prefix=ws%2Fa+b%26c%2F"), "{}", reqs[4].path);
        assert!(
            reqs[5].path.starts_with("/act?")
                && reqs[5].path.contains("pageSize=5")
                && reqs[5].path.contains("pageToken=tok+en%26more"),
            "{}",
            reqs[5].path
        );
    }

    /// `readMask` is the preferred spelling on the listing; `read_mask` is only the server's alias.
    #[tokio::test]
    async fn list_objects_sends_the_field_mask_as_read_mask_camel_case() {
        let mock = mock_router(|_| crate::testing::json_reply(200, &json!({"objects": []}))).await;
        let client = HostClient::new(&mock.url, None).unwrap();
        client.with_bearer(None).list_objects_query(None, None, None, Some("title,kind"), None).await.unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/act?readMask=title%2Ckind");
    }

    #[tokio::test]
    async fn object_writes_deletes_and_whitespace_path_refusal() {
        let mock = mock_router(|req| match (req.method.as_str(), req.path.as_str()) {
            ("PUT", "/act/library/book/forbidden") => problem_reply(403, "not the owner"),
            ("DELETE", "/act/library/book/missing") => problem_reply(404, "no object data"),
            _ => (204, String::new(), Vec::new()),
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);

        let value = json!({"title": "Dune"});
        assert!(matches!(call.put_object("library/book/1", &value).await.unwrap(), Invocation::Ok { status: 204, .. }));
        assert!(
            matches!(call.put_object("library/book/forbidden", &value).await.unwrap(), Invocation::Problem(p) if p.status == Some(403))
        );
        assert!(matches!(call.delete_object("library/book/1").await.unwrap(), Invocation::Ok { status: 204, .. }));
        assert!(
            matches!(call.delete_object("library/book/missing").await.unwrap(), Invocation::Problem(p) if p.status == Some(404))
        );

        let sent_before = mock.requests().len();
        assert!(call.delete_object(" library/book/1").await.is_err());
        assert!(call.delete_object("library/book/1 ").await.is_err());
        assert!(call.put_object(" library/book/1", &json!({})).await.is_err());
        assert_eq!(mock.requests().len(), sent_before, "whitespace-padded paths send nothing");

        let reqs = mock.requests();
        assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("PUT", "/act/library/book/1"));
        assert!(reqs[0].header("content-type").unwrap_or_default().starts_with("application/json"));
        assert_eq!(serde_json::from_slice::<Value>(&reqs[0].body).unwrap(), value);
        assert_eq!((reqs[2].method.as_str(), reqs[2].path.as_str()), ("DELETE", "/act/library/book/1"));
    }

    #[tokio::test]
    async fn code_and_module_management_calls() {
        let mock = mock_router(|req| match (req.method.as_str(), req.path.as_str()) {
            ("DELETE", "/act/demo:shout/code") => (204, String::new(), Vec::new()),
            ("DELETE", "/act/demo:missing/code") => problem_reply(404, "no such route"),
            _ => crate::testing::json_reply(200, &json!({})),
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);

        call.put_code("demo:shout", "text/javascript", "function shout(s){return s}").await.unwrap();
        call.post_module("demo:shout", "function", "text/javascript", "function shout(s){return s}", None, None)
            .await
            .unwrap();
        call.post_module(
            "demo:shout",
            "action",
            "text/javascript",
            "src",
            Some("demo:greet,demo:wave"),
            Some("text/plain"),
        )
        .await
        .unwrap();
        assert!(matches!(call.delete_code("demo:shout").await.unwrap(), Invocation::Ok { status: 204, .. }));
        assert!(
            matches!(call.delete_code("demo:missing").await.unwrap(), Invocation::Problem(p) if p.status == Some(404))
        );

        let reqs = mock.requests();
        assert_eq!((reqs[0].method.as_str(), reqs[0].path.as_str()), ("PUT", "/act/demo:shout/code"));
        assert_eq!(reqs[0].header("content-type"), Some("text/javascript"));
        assert_eq!(reqs[0].body, b"function shout(s){return s}");

        assert_eq!(reqs[1].method, "POST");
        assert!(
            reqs[1].path.starts_with("/act/modules?")
                && reqs[1].path.contains("verb=demo%3Ashout")
                && reqs[1].path.contains("kind=function")
                && reqs[1].path.contains("lang=text%2Fjavascript")
                && !reqs[1].path.contains("calls=")
                && !reqs[1].path.contains("produces=")
        );
        assert_eq!(reqs[1].header("content-type"), Some("text/javascript"));
        assert_eq!(reqs[1].body, b"function shout(s){return s}");

        assert!(
            reqs[2].path.contains("calls=demo%3Agreet,demo%3Awave") && reqs[2].path.contains("produces=text%2Fplain"),
            "{}",
            reqs[2].path
        );
        assert_eq!((reqs[3].method.as_str(), reqs[3].path.as_str()), ("DELETE", "/act/demo:shout/code"));
    }

    #[tokio::test]
    async fn request_options_wire_headers() {
        let mock = mock_router(|_| crate::testing::json_reply(200, &json!({}))).await;
        let host = HostClient::new(&mock.url, None).unwrap();

        host.with_bearer(None)
            .with_options(RequestOptions { if_match: Some("\"v1\"".into()), ..Default::default() })
            .put_object("library/book/1", &json!({"title": "Dune"}))
            .await
            .unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions { idempotency_key: Some("k-123".into()), ..Default::default() })
            .invoke("docs:publish", VerbKind::Action, None)
            .await
            .unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions { if_none_match: Some("*".into()), ..Default::default() })
            .post_module_params(
                &[("verb".into(), "demo:x".into()), ("kind".into(), "action".into())],
                "text/javascript",
                "return 1;",
            )
            .await
            .unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions::default())
            .put_object("library/book/1", &json!({"title": "Dune"}))
            .await
            .unwrap();

        let reqs = mock.requests();
        assert_eq!((reqs[0].header("if-match"), reqs[0].header("idempotency-key")), (Some("\"v1\""), None));
        assert_eq!(
            (reqs[1].method.as_str(), reqs[1].header("idempotency-key"), reqs[1].header("if-match")),
            ("POST", Some("k-123"), None)
        );
        assert_eq!(
            (reqs[2].method.as_str(), reqs[2].header("if-none-match"), reqs[2].header("if-match")),
            ("POST", Some("*"), None)
        );
        assert_eq!((reqs[3].header("if-match"), reqs[3].header("idempotency-key")), (None, None));
    }

    #[tokio::test]
    async fn a_default_write_scope_rides_every_request_and_a_plain_read_only_a_safe_one() {
        let mock = mock_router(|_| crate::testing::json_reply(200, &json!({}))).await;
        let host = HostClient::new(&mock.url, None).unwrap().with_default_write_scope("\"a/b\"");
        let v = json!({});
        let call = || host.with_bearer(None);
        // Every request method sends the scope; each one is listed so a new method must be added here.
        call().invoke("d:fn", VerbKind::Function, None).await.unwrap();
        call().invoke("d:act", VerbKind::Action, Some(&v)).await.unwrap();
        call().read_object("a/b").await.unwrap();
        call().put_object("a/b", &v).await.unwrap();
        call().delete_object("a/b").await.unwrap();
        call().put_blob("a/b", b"x".to_vec(), "application/octet-stream").await.unwrap();
        call().get_blob_bounded("a/b", 10).await.unwrap();
        call().put_code("d:act", "text/javascript", "1").await.unwrap();
        call().delete_code("d:act").await.unwrap();
        call().verb_put("d:act", "policy", &v).await.unwrap();
        call().verb_post("d:act", "rollback", &v).await.unwrap();
        call()
            .post_module_params(
                &[("verb".into(), "d:x".into()), ("kind".into(), "action".into())],
                "text/javascript",
                "1",
            )
            .await
            .unwrap();
        call().registry_request(reqwest::Method::POST, "/act/schedules", Some(&v)).await.unwrap();
        for r in mock.requests() {
            assert_eq!(r.header("restact-write-scope"), Some("\"a/b\""), "{} {}", r.method, r.path);
        }
        let sent = mock.requests().len();

        // A plain read goes without it.
        call().with_plain_read().list_objects(None, None).await.unwrap();
        call().with_plain_read().verb_get("d:act", "history").await.unwrap();
        call().with_plain_read().registry_request(reqwest::Method::GET, "/operations/o", None).await.unwrap();
        assert!(matches!(call().with_plain_read().verb_get_code("d:act", 100).await.unwrap(), CodeReply::Text { .. }));
        let reqs = mock.requests();
        assert_eq!(reqs.len(), sent + 4);
        assert!(reqs[sent..].iter().all(|r| r.header("restact-write-scope").is_none()), "{reqs:?}");

        // A non-safe method through a plain view, and any request that is neither scoped nor plain, never leaves.
        let plain = || call().with_plain_read();
        assert!(plain().put_object("a/b", &v).await.is_err());
        assert!(plain().delete_code("d:act").await.is_err());
        assert!(plain().registry_request(reqwest::Method::DELETE, "/act/schedules/s", None).await.is_err());
        assert!(plain().invoke("d:act", VerbKind::Action, None).await.is_err());
        let mut unmarked = call();
        unmarked.write_scope = None;
        assert!(unmarked.read_object("a/b").await.is_err());
        assert_eq!(mock.requests().len(), sent + 4, "none of the refused requests reached the host");
    }

    /// Production code only, with comment lines dropped.
    fn production_lines(src: &str) -> Vec<String> {
        src.split("#[cfg(test)]\nmod tests")
            .next()
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .map(str::to_string)
            .collect()
    }

    /// Every request sent in this file sits in a method that calls `check_scope_class(`, or is one of the two exempt
    /// ones, so a new request method that skips the guard fails here. Methods are keyed by their impl and name.
    #[test]
    fn every_request_send_site_applies_the_scope_guard_or_is_exempt() {
        const EXEMPT: &[(&str, &str)] =
            &[("HostClient::discover", "discovery"), ("HostClient::route_probe", "the unauthenticated route probe")];
        const GUARDED: &[&str] = &["HostClient::execute", "HostClient::verb_get_code", "HostCall::get_blob_bounded"];
        let mut owner = String::new();
        let mut current = String::new();
        let mut sites = Vec::new();
        let mut guarded: std::collections::HashSet<String> = Default::default();
        for line in production_lines(include_str!("host.rs")) {
            if line.starts_with("impl") {
                owner = line.trim_end_matches(" {").rsplit(' ').next().unwrap().split('<').next().unwrap().to_string();
            }
            let t = line.trim_start();
            let t = t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t);
            let t = t.strip_prefix("async ").unwrap_or(t);
            if let Some(rest) = t.strip_prefix("fn ") {
                current = format!("{owner}::{}", rest.split(['(', '<']).next().unwrap());
            }
            if line.contains("check_scope_class(") {
                guarded.insert(current.clone());
            }
            if line.contains(".send()") || line.contains("client.execute(") || line.contains("redirecting.execute(") {
                sites.push(current.clone());
            }
        }
        assert_eq!(
            sites.len(),
            5,
            "this file sends requests in {sites:?}; a new send site must call check_scope_class (add it to GUARDED) or be \
             exempt with a reason (add it to EXEMPT), then update this count"
        );
        for site in &sites {
            let exempt = EXEMPT.iter().any(|(f, _)| f == site);
            let applies = GUARDED.contains(&site.as_str()) && guarded.contains(site);
            assert!(
                exempt || applies,
                "a request is sent in `{site}`, which neither calls check_scope_class nor is exempt"
            );
        }
    }

    /// The only other files that build an HTTP client or send a request, each for a reason.
    #[test]
    fn no_other_file_builds_a_client_or_sends_a_request_unlisted() {
        const ALLOWED: &[(&str, &str)] = &[
            ("mcp/openapi.rs", "the OpenAPI document fetch: a read of the host's own document, no write"),
            ("grant.rs", "the grant exchange with the host's token endpoint"),
            ("client.rs", "the command-line client, which sends the scope from its own flag"),
        ];
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|e| e == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        let mut stray = Vec::new();
        for file in files {
            let rel = file.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
            if rel == "host.rs" || ALLOWED.iter().any(|(a, _)| *a == rel) {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            // A bare `Client::new(` is a reqwest client only where reqwest's `Client` is imported.
            let imports_client = text.contains("use reqwest::Client")
                || text.lines().any(|l| l.contains("use reqwest::{") && l.contains("Client"));
            let builds = production_lines(&text).iter().any(|l| {
                l.contains(".send()")
                    || l.contains("http_client_for(")
                    || l.contains("http_client_no_redirect(")
                    || l.contains("reqwest::Client::")
                    || l.contains(concat!("reqwest::", "get("))
                    || (imports_client && (l.contains("Client::builder(") || l.contains("Client::new(")))
            });
            if builds {
                stray.push(rel);
            }
        }
        assert!(stray.is_empty(), "these files send requests outside host.rs and are not on the allowlist: {stray:?}");
    }

    #[test]
    fn request_options_feature_gating() {
        let data_plane = vec!["conditional-requests".to_string()];
        let verb_plane = vec!["verb-conditional-requests".to_string()];
        let if_match = RequestOptions { if_match: Some("\"v1\"".into()), ..Default::default() };

        let err = if_match.check_advertised(&[], &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).unwrap_err();
        assert!(err.contains("conditional-requests"), "{err}");
        assert!(if_match.check_advertised(&data_plane, &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).is_ok());

        let err = if_match
            .check_advertised(&data_plane, &[VERB_CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS)
            .unwrap_err();
        assert!(err.contains("verb-conditional-requests"), "{err}");
        assert!(if_match
            .check_advertised(&verb_plane, &[VERB_CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS)
            .is_ok());

        let create_only = RequestOptions { if_none_match: Some("*".into()), ..Default::default() };
        assert!(create_only.check_advertised(&data_plane, &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).is_err());
        assert!(create_only.check_advertised(&verb_plane, &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).is_ok());
        // An object write names the data plane's token, which the verb plane's does not stand for.
        assert!(create_only.check_advertised(&data_plane, &[CONDITIONAL_REQUESTS], CONDITIONAL_REQUESTS).is_ok());
        assert!(create_only.check_advertised(&verb_plane, &[CONDITIONAL_REQUESTS], CONDITIONAL_REQUESTS).is_err());

        assert!(RequestOptions::default()
            .check_advertised(&[], &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS)
            .is_ok());
        let idem = RequestOptions { idempotency_key: Some("k".into()), ..Default::default() };
        assert!(idem.check_advertised(&[], &[CONDITIONAL_REQUESTS], VERB_CONDITIONAL_REQUESTS).is_ok());
    }

    #[tokio::test]
    async fn every_verb_call_refuses_an_unsafe_route_before_sending_anything() {
        let mock = mock_router(|_| crate::testing::json_reply(200, &json!({}))).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);
        for route in ["a%2Fb:pol", "demo/../demo:pol", "demo/./demo:pol", "a?b:pol", "demo:pol/policy"] {
            assert!(call.put_code(route, "text/javascript", "x").await.is_err(), "{route}");
            assert!(call.delete_code(route).await.is_err(), "{route}");
            assert!(call.verb_get(route, "meta").await.is_err(), "{route}");
            assert!(call.verb_get_code(route, 100).await.is_err(), "{route}");
            assert!(call.verb_put(route, "policy", &json!({})).await.is_err(), "{route}");
            assert!(call.verb_post(route, "rollback", &json!({})).await.is_err(), "{route}");
            assert!(call.invoke(route, VerbKind::Function, None).await.is_err(), "{route}");
        }
        assert!(mock.requests().is_empty(), "{:?}", mock.requests().len());
    }

    const PNGISH: [u8; 12] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0xfe, 0x80];

    #[tokio::test]
    async fn blob_put_get_problems_and_unsafe_paths() {
        let mock = mock_router(|req| match (req.method.as_str(), req.path.as_str()) {
            ("PUT", "/act/art/logo") => (201, String::new(), Vec::new()),
            ("PUT", "/act/art/too-big") => problem_reply(413, "blob exceeds the cap"),
            ("GET", "/act/art/logo") => {
                (200, "content-type: image/png\r\netag: \"abc123\"\r\n".to_string(), PNGISH.to_vec())
            }
            ("GET", "/act/art/missing") => problem_reply(404, "no such object"),
            _ => (204, String::new(), Vec::new()),
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();

        let put_ok = host.with_bearer(Some("tok")).put_blob("art/logo", PNGISH.to_vec(), "image/png").await.unwrap();
        assert!(matches!(put_ok, Invocation::Ok { status: 201, .. }));
        assert!(
            matches!(host.with_bearer(None).put_blob("art/too-big", PNGISH.to_vec(), "image/png").await.unwrap(), Invocation::Problem(p) if p.status == Some(413))
        );

        match host.with_bearer(Some("tok")).get_blob("art/logo").await.unwrap() {
            BlobFetch::Ok(reply) => {
                assert_eq!(reply.bytes, PNGISH.to_vec());
                assert_eq!(reply.content_type.as_deref(), Some("image/png"));
                assert_eq!(reply.etag.as_deref(), Some("\"abc123\""));
            }
            BlobFetch::Problem(p) => panic!("expected blob, got {p:?}"),
        }
        assert!(
            matches!(host.with_bearer(None).get_blob("art/missing").await.unwrap(), BlobFetch::Problem(p) if p.status == Some(404))
        );

        let sent_before = mock.requests().len();
        assert_eq!(sent_before, 4);
        assert_eq!(
            (
                mock.requests()[0].method.as_str(),
                mock.requests()[0].path.as_str(),
                mock.requests()[0].header("content-type"),
                mock.requests()[0].header("authorization")
            ),
            ("PUT", "/act/art/logo", Some("image/png"), Some("Bearer tok"))
        );
        assert_eq!(mock.requests()[0].body, PNGISH.to_vec());
        assert_eq!(
            (
                mock.requests()[2].method.as_str(),
                mock.requests()[2].path.as_str(),
                mock.requests()[2].header("authorization")
            ),
            ("GET", "/act/art/logo", Some("Bearer tok"))
        );

        for p in [
            " art/x",
            "art/x ",
            "art/x?meta=policy",
            "art/x#frag",
            "art/x:verb",
            "art/x/policy?raw=1",
            "art/%2e%2e/x",
            "art/../x",
            "art/./x",
            "art/a%2Fb",
            "art\\x",
            "art/\nx",
        ] {
            let call = host.with_bearer(None);
            assert!(call.put_blob(p, vec![1], "image/png").await.is_err(), "put_blob {p:?}");
            assert!(call.get_blob(p).await.is_err(), "get_blob {p:?}");
        }
        assert_eq!(mock.requests().len(), sent_before, "refused blob paths send nothing");
    }

    const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);
    const PROMPT: Duration = Duration::from_secs(5);

    async fn hold_open_host(
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::atomic::AtomicBool>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = hit.clone();
        let task = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let mut buf = [0u8; 4096];
            let mut seen = Vec::new();
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => seen.extend_from_slice(&buf[..n]),
                }
            }
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\n\r\n");
            if sock.write_all(head.as_bytes()).await.is_err() {
                return;
            }
            for piece in body.chunks(8 * 1024) {
                if sock.write_all(piece).await.is_err() {
                    break;
                }
            }
            let _ = sock.flush().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        (url, task, hit)
    }

    fn oversize_problem_json() -> Vec<u8> {
        format!(r#"{{"status":403,"detail":"{}","restact_code":"late_code"}}"#, "y".repeat(FAILURE_BODY_CAP + 4 * 1024))
            .into_bytes()
    }

    #[tokio::test]
    async fn bounded_body_reads_stop_at_cap_on_hold_open_connections() {
        // 1. Discovery failure stops at PROBLEM_BODY_CAP.
        let (url, srv, hit) = hold_open_host(500, "text/plain", vec![b'x'; PROBLEM_BODY_CAP + 32 * 1024]).await;
        let out = tokio::time::timeout(
            PROMPT,
            HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap().with_bearer(None).discover(),
        )
        .await;
        srv.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        let failure = out.expect("discover failure stopped").unwrap_err();
        let f = failure.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        assert_eq!((f.status.as_u16(), f.body.len()), (500, PROBLEM_BODY_CAP));

        // 2. Discovery success over DISCOVERY_BODY_CAP returns DiscoveryTooLarge.
        let mut big_disc = br#"{"x":""#.to_vec();
        big_disc.resize(DISCOVERY_BODY_CAP + 64 * 1024, b'a');
        let (url, srv, hit) = hold_open_host(200, "application/json", big_disc).await;
        let out = tokio::time::timeout(
            PROMPT,
            HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap().with_bearer(None).discover(),
        )
        .await;
        srv.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        let err = out.expect("discover success cap").unwrap_err();
        assert!(err.downcast_ref::<RequestTimedOut>().is_none());
        assert_eq!(err.downcast_ref::<DiscoveryTooLarge>().expect("DiscoveryTooLarge").cap, DISCOVERY_BODY_CAP);

        // 3. verb_get_code, get_blob_bounded, and invoke problem reads all stop at cap without seeing late_code.
        let (url, srv, hit) = hold_open_host(403, "application/problem+json", oversize_problem_json()).await;
        let out = tokio::time::timeout(
            PROMPT,
            HostClient::with_timeout(&url, None, CLIENT_TIMEOUT)
                .unwrap()
                .with_bearer(None)
                .verb_get_code("demo:fn", 1024 * 1024),
        )
        .await;
        srv.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        match out.expect("code problem cap").unwrap() {
            CodeReply::Problem(p) => assert_eq!((p.status, p.restact_code), (Some(403), None)),
            _ => panic!("expected CodeReply::Problem"),
        }

        let (url, srv, hit) = hold_open_host(403, "application/problem+json", oversize_problem_json()).await;
        let out = tokio::time::timeout(
            PROMPT,
            HostClient::with_timeout(&url, None, CLIENT_TIMEOUT)
                .unwrap()
                .with_bearer(None)
                .get_blob_bounded("art/logo", 1024 * 1024),
        )
        .await;
        srv.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        match out.expect("blob problem cap").unwrap() {
            BlobFetch::Problem(p) => assert_eq!((p.status, p.restact_code), (Some(403), None)),
            BlobFetch::Ok(_) => panic!("expected BlobFetch::Problem"),
        }

        let (url, srv, hit) = hold_open_host(500, "application/problem+json", oversize_problem_json()).await;
        let out = tokio::time::timeout(
            PROMPT,
            HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap().with_bearer(None).invoke(
                "docs:summarize",
                VerbKind::Function,
                None,
            ),
        )
        .await;
        srv.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst));
        match out.expect("invoke problem cap").unwrap() {
            Invocation::Problem(p) => assert_eq!((p.status, p.restact_code), (Some(500), None)),
            _ => panic!("expected Invocation::Problem"),
        }
    }

    async fn invoke_with_cap(len: usize, cap: usize) -> anyhow::Result<Invocation> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\n\
                        transfer-encoding: chunked\r\nconnection: close\r\n\r\n";
            let _ = sock.write_all(head.as_bytes()).await;
            for piece in vec![7u8; len].chunks(300) {
                let _ = sock.write_all(format!("{:x}\r\n", piece.len()).as_bytes()).await;
                let _ = sock.write_all(piece).await;
                let _ = sock.write_all(b"\r\n").await;
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        });
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(
            PROMPT,
            host.with_bearer(None).with_max_body(cap).invoke("docs:thumbnail", VerbKind::Function, None),
        )
        .await;
        server.abort();
        outcome.expect("a success body was read past the cap")
    }

    #[tokio::test]
    async fn invoke_with_max_body_exact_and_over_cap() {
        match invoke_with_cap(1000, 1000).await.unwrap() {
            Invocation::Ok { bytes, .. } => assert_eq!(bytes.len(), 1000),
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
        let err = match invoke_with_cap(1001, 1000).await {
            Err(e) => e,
            Ok(_) => panic!("an over-cap body must be refused"),
        };
        assert_eq!(err.downcast_ref::<BodyTooLarge>().map(|e| e.cap), Some(1000));
    }

    async fn raw_response(url: &str) -> reqwest::Response {
        HostClient::with_timeout(url, None, CLIENT_TIMEOUT).unwrap().client.get(url).send().await.unwrap()
    }

    fn text_reply(len: usize) -> crate::testing::Reply {
        (200, "content-type: text/plain\r\n".to_string(), vec![b'a'; len])
    }

    #[tokio::test]
    async fn read_capped_boundaries_wait_and_eof() {
        let cap = 5000;
        for len in [cap, cap + 1, 3 * cap] {
            let (url, srv, _) = hold_open_host(200, "text/plain", vec![b'z'; len]).await;
            let mut resp = raw_response(&url).await;
            let got = tokio::time::timeout(PROMPT, read_capped(&mut resp, cap)).await;
            srv.abort();
            assert_eq!(got.expect("read_capped did not stop").unwrap().len(), cap, "len {len}");
        }
        // One short of cap on hold-open waits until timeout.
        let (url, srv, _) = hold_open_host(200, "text/plain", vec![b'z'; cap - 1]).await;
        let mut resp = raw_response(&url).await;
        let got = tokio::time::timeout(Duration::from_secs(1), read_capped(&mut resp, cap)).await;
        srv.abort();
        assert!(got.is_err(), "one byte short of the cap must keep reading");

        // Clean EOF returns exact shorter body.
        let host = mock_router(move |req| {
            if req.path == "/short" {
                crate::testing::json_reply(200, &json!("ok"))
            } else {
                text_reply(cap - 1)
            }
        })
        .await;
        let mut r1 = raw_response(&host.url).await;
        assert_eq!(read_capped(&mut r1, cap).await.unwrap().len(), cap - 1);
        let mut r2 = raw_response(&format!("{}/short", host.url)).await;
        assert_eq!(read_capped(&mut r2, 100).await.unwrap(), b"\"ok\"");
    }

    #[tokio::test]
    async fn code_and_blob_fetch_max_bytes_boundaries() {
        for (len, fits) in [(1000, true), (1001, false)] {
            let host = mock_router(move |_| text_reply(len)).await;
            let client = HostClient::with_timeout(&host.url, None, CLIENT_TIMEOUT).unwrap();
            let reply = client.with_bearer(None).verb_get_code("demo:fn", 1000).await.unwrap();
            match (fits, reply) {
                (true, CodeReply::Text { text, .. }) => assert_eq!(text.len(), 1000),
                (false, CodeReply::TooLarge { .. }) => {}
                _ => panic!("len {len}: unexpected reply"),
            }
        }
        let host = mock_router(|_| text_reply(1000)).await;
        let client = HostClient::with_timeout(&host.url, None, CLIENT_TIMEOUT).unwrap();
        match client.with_bearer(None).get_blob_bounded("art/logo", 1000).await {
            Ok(BlobFetch::Ok(blob)) => assert_eq!(blob.bytes.len(), 1000),
            _ => panic!("a body of exactly max_bytes must succeed"),
        }
        let (url, srv, _) = hold_open_host(200, "application/octet-stream", vec![b'a'; 1001]).await;
        let client = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(PROMPT, client.with_bearer(None).get_blob_bounded("art/logo", 1000)).await;
        srv.abort();
        let err = outcome.expect("blob fetch kept reading past max_bytes").unwrap_err();
        assert!(err.downcast_ref::<BlobTooLarge>().is_some(), "{err}");
    }
}
