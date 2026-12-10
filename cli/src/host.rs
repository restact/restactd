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

use crate::discovery::{DiscoveryDoc, VerbKind};
use crate::problem::{Problem, SYNTHESIZED_DETAIL_LIMIT};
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
    } else if previous
        .last()
        .is_some_and(|from| !redirect_allowed(from, next))
    {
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
pub fn http_client_for(
    target: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<reqwest::Client> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        match redirect_decision(attempt.previous(), attempt.url()) {
            RedirectDecision::Follow => attempt.follow(),
            RedirectDecision::Stop => attempt.stop(),
            RedirectDecision::Error(e) => attempt.error(e),
        }
    });
    client_with_policy(target, timeout, policy)
}

/// [`http_client_for`] that follows no redirect. A verb can choose a 3xx and its `Location`, so
/// a request carrying the caller's bearer or a body must not be replayed there; the 3xx reaches
/// the caller as the answer.
pub fn http_client_no_redirect(
    target: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<reqwest::Client> {
    client_with_policy(target, timeout, reqwest::redirect::Policy::none())
}

fn client_with_policy(
    target: Option<&str>,
    timeout: Duration,
    policy: reqwest::redirect::Policy,
) -> anyhow::Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(policy);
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
    b.pool_idle_timeout(Some(POOL_IDLE_TIMEOUT))
        .tls_backend_preconfigured(tls)
        .build()
        .map_err(|e| {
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
        write!(
            f,
            "the host request timed out after {}s; the host may still be working on it",
            self.after.as_secs()
        )
    }
}

impl std::error::Error for RequestTimedOut {}

/// The most body bytes read from any non-success answer: enough for any real problem
/// document, small enough that a proxy's error page cannot balloon an error.
pub const PROBLEM_BODY_CAP: usize = 64 * 1024;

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
async fn read_capped(
    response: &mut reqwest::Response,
    cap: usize,
) -> Result<Vec<u8>, reqwest::Error> {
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
        warnings: Vec<crate::warning::AccessorReadBoundary>,
        /// The response body exactly as received; `body` is `null` for a non-JSON, non-UTF-8 body.
        bytes: Vec<u8>,
        /// The response's `Content-Type` header, verbatim, when the host sent one.
        content_type: Option<String>,
        /// The response's `Location` header, verbatim, when the host sent one (a `201`'s).
        location: Option<String>,
        /// The response's `Restact-Write-Scope` header, verbatim: the host's echo of the scope it
        /// applied.
        write_scope: Option<String>,
    },
    Problem(Problem),
}

/// What an unauthenticated `OPTIONS /v1/<route>` says about a verb route. Discovery lists a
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

/// The meaning of an `OPTIONS /v1/<route>` answer: `status` and the joined `Allow` header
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
    pub fn with_timeout(
        url: &str,
        bearer: Option<String>,
        timeout: Duration,
    ) -> anyhow::Result<HostClient> {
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
        })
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
        let mut response = request.send().await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if status.is_redirection() {
            let body = self.redirect_note(location.as_deref()).into_bytes();
            return Err(DiscoveryHttpFailure { status, content_type: None, body }.into());
        }
        if !status.is_success() {
            // The raw body, size-capped: a problem document must parse whole (a long
            // `detail` must not cost it its `restact_code`); only the message text is cut.
            let body = read_capped(&mut response, PROBLEM_BODY_CAP)
                .await
                .map_err(|err| self.classify(err))?;
            return Err(DiscoveryHttpFailure { status, content_type, body }.into());
        }
        let bytes = read_capped(&mut response, DISCOVERY_BODY_CAP + 1)
            .await
            .map_err(|err| self.classify(err))?;
        if bytes.len() > DISCOVERY_BODY_CAP {
            return Err(DiscoveryTooLarge { cap: DISCOVERY_BODY_CAP }.into());
        }
        let doc: DiscoveryDoc = serde_json::from_slice(&bytes)?;
        Ok(doc)
    }

    /// The text for a redirect that was not followed. An `https` target from an `http` base keeps
    /// the "configure the https URL" advice, since an `http` client trusts no certificates.
    fn redirect_note(&self, location: Option<&str>) -> String {
        let Some(location) = location else {
            return "the host sent a redirect without a Location; it was not followed".into();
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
            None => {
                let l: String = location.chars().take(SYNTHESIZED_DETAIL_LIMIT).collect();
                format!("the host redirected to Location: {l}; the redirect was not followed")
            }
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
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, None)?;
        let mut request = match kind {
            VerbKind::Function => self.client.get(&url),
            VerbKind::Action => self.client.post(&url),
        };
        if let Some(body) = input {
            request = request.json(body);
        }
        self.execute(request, ctx).await
    }

    /// `GET {base}/v1/<path_and_query>` — the object data-plane read (draft
    /// §Addressing; `docs/http-api.md` "Object collection (GET /v1)").
    /// `path_and_query` is appended after `/v1/` completely verbatim, including any
    /// query string: a caller that addresses objects by their real URL can pass
    /// whatever followed `/v1/` in it, and the host sees exactly that; the client never
    /// interprets it.
    async fn read_object(
        &self,
        path_and_query: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path_and_query)?;
        let url = format!("{}/v1/{path_and_query}", self.base_url);
        self.execute(self.client.get(&url), ctx).await
    }

    /// `GET {base}/v1?pageSize=N&pageToken=T` — the object collection listing (draft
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
        let url = format!("{}/v1", self.base_url);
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
            params.push(("read_mask", mask.to_string()));
        }
        // `object-listing-prefix` (ADR-0028 amendment L10): the head, form-encoded.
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

    /// `PUT {base}/v1/<path>` — the object data-plane write (draft §Addressing;
    /// `docs/http-api.md` "Data plane (the noun)"): an upsert-merge of `value`'s
    /// string-valued fields into the object's existing stored properties (creating the
    /// object if it doesn't exist), honoring per-property write ACL and `final`. Sibling
    /// to `read_object`'s GET and `delete_object` below, none of which touch a verb's
    /// `:code`/`:policy`/... property surface the way `put_code`/`post_module`/
    /// `delete_code` do.
    async fn put_object(
        &self,
        path: &str,
        value: &Value,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path)?;
        let url = format!("{}/v1/{path}", self.base_url);
        let request = self.client.put(&url).json(value);
        self.execute(request, ctx).await
    }

    /// One request to a fixed host path (`/v1/schedules`, `/operations/<id>`, ...). The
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

    /// `DELETE {base}/v1/<path>` — remove an object's stored data (draft §Addressing;
    /// ADR-0030's `strict` object binding may cascade this to the object's bound
    /// verbs/shared state, entirely a host-side decision). See
    /// `put_object`'s doc comment for how this differs from
    /// `delete_code`, which removes a VERB's code, not an object's data.
    async fn delete_object(&self, path: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path)?;
        let url = format!("{}/v1/{path}", self.base_url);
        self.execute(self.client.delete(&url), ctx).await
    }

    /// `PUT {base}/v1/<route>/code` — redeploy an EXISTING route's source (management
    /// surface; draft §Addressing + ADR-0010). `Content-Type` is the source language
    /// (`application/wasm`/absent = component, anything else = a source-language token
    /// for a host interpreter tier; an unregistered language 415s) — verbatim, no
    /// client-side validation, since the host is authoritative on which languages it
    /// accepts. A caller should have confirmed in fresh discovery that `route` already
    /// exists; `route` is interpolated into the path raw, same as `invoke`'s own
    /// `/v1/<route>` (it's a path segment here, not a query value, so `.query()`'s
    /// encoding doesn't apply).
    async fn put_code(
        &self,
        route: &str,
        language: &str,
        source: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some("code"))?;
        let request = self
            .client
            .put(&url)
            .header(reqwest::header::CONTENT_TYPE, language)
            .body(source.to_string());
        self.execute(request, ctx).await
    }

    /// `POST {base}/v1/modules?verb=<route>&kind=<kind>&lang=<language>[&calls=<csv>]
    /// [&produces=<media>]` — deploy a NEW route (management surface bridging
    /// `deploy_verb`; draft §Addressing). `verb` is REST:ACT's own query parameter name
    /// for the target route (distinct from `VerbDescriptor.name`). Query values can
    /// contain `:`/`/` (the route) or `/` (media types), so they are percent-encoded rather
    /// than interpolated, same posture as `list_objects`'s `pageToken`; `calls` is appended
    /// with each entry encoded on its own and the entries joined by a raw `,` (ADR-0043). The
    /// `Content-Type` header carries `language` too (matching `put_code` and
    /// `scripts/lib.sh deploy_js`'s existing convention) even though the host reads the
    /// media type from `lang=`, so the request stays truthful about its own body.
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
        let mut params: Vec<(String, String)> = vec![
            ("verb".into(), route.into()),
            ("kind".into(), kind.into()),
            ("lang".into(), language.into()),
        ];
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

    /// The `POST /v1/modules` URL with `params` as its query, built once so the length check
    /// and the request use the same bytes. A `calls` value is already `encode_calls` output and is
    /// appended as is: the host splits it on a raw comma before it decodes (ADR-0043).
    fn module_url(&self, params: &[(String, String)]) -> anyhow::Result<reqwest::Url> {
        let (calls, rest): (Vec<_>, Vec<_>) = params.iter().partition(|(k, _)| k == "calls");
        let mut url =
            reqwest::Url::parse_with_params(&format!("{}/v1/modules", self.base_url), rest)?;
        if let Some((_, calls)) = calls.last() {
            let q = url.query().map_or(String::new(), |q| format!("{q}&"));
            url.set_query(Some(&format!("{q}calls={calls}")));
        }
        Ok(url)
    }

    /// `POST {base}/v1/modules?<params>` with an explicit query (the deploy), which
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
        let request = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, language)
            .body(source.to_string());
        self.execute(request, ctx).await
    }

    /// `DELETE {base}/v1/<route>/code` — remove a route's code (management surface
    /// bridging `delete_verb`; draft §Addressing). 204 on success, folded into
    /// `Invocation::Ok` by `execute` the same way any other empty 2xx body is (the
    /// `$raw` fallback with `is_json = false`).
    async fn delete_code(&self, route: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some("code"))?;
        self.execute(self.client.delete(&url), ctx).await
    }

    /// THE one place a verb route becomes a URL: `{base}/v1/<route>[/<facet>]`. The route is
    /// checked by `route::check_route` here, at the last step, so no caller can reach the
    /// wire with a route the safe builder refuses even by skipping its own
    /// caller-level check. A refusal is an error, never an encoding.
    fn verb_url(&self, route: &str, facet: Option<&str>) -> anyhow::Result<String> {
        crate::route::check_route(route)
            .map_err(|why| anyhow::Error::new(crate::route::UnsafeRoute(why)))?;
        Ok(match facet {
            Some(facet) => format!("{}/v1/{route}/{facet}", self.base_url),
            None => format!("{}/v1/{route}", self.base_url),
        })
    }

    /// `OPTIONS {base}/v1/<route>` sent WITHOUT a credential (a credential is never needed to
    /// confirm a route, and a refused one would turn a probe into an authentication test).
    pub async fn route_probe(&self, route: &str) -> anyhow::Result<RouteProbe> {
        let url = self.verb_url(route, None)?;
        let response = self
            .client
            .request(reqwest::Method::OPTIONS, &url)
            .send()
            .await
            .map_err(|err| self.classify(err))?;
        let allow = response
            .headers()
            .get_all(reqwest::header::ALLOW)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        Ok(classify_route_probe(response.status().as_u16(), &allow))
    }

    /// `GET {base}/v1/<route>/<facet>` for a readable verb facet (`meta`, `history`,
    /// `policy`), JSON-parsed like every other host read.
    async fn verb_get(
        &self,
        route: &str,
        facet: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = self.verb_url(route, Some(facet))?;
        self.execute(self.client.get(&url), ctx).await
    }

    /// `GET {base}/v1/<route>/code` as TEXT, bounded: the reply is read chunk by chunk and
    /// abandoned the moment it passes `max_bytes`, so a huge source is never held whole and
    /// is never truncated into a success. The body is NOT JSON-parsed first (a source that
    /// happens to be valid JSON is still text).
    async fn verb_get_code(
        &self,
        route: &str,
        max_bytes: usize,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<CodeReply> {
        let url = self.verb_url(route, Some("code"))?;
        let mut request = self.client.get(&url);
        if let Some(token) = ctx.bearer {
            request = request.bearer_auth(token);
        }
        let mut response = request.send().await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let cap = if status.is_success() { max_bytes.saturating_add(1) } else { PROBLEM_BODY_CAP };
        let bytes = read_capped(&mut response, cap)
            .await
            .map_err(|err| self.classify(err))?;
        if status.is_success() && bytes.len() > max_bytes {
            return Ok(CodeReply::TooLarge { etag });
        }
        if status.is_redirection() {
            return Ok(CodeReply::Problem(Problem::redirect(
                status.as_u16(),
                location.as_deref(),
                content_type.as_deref(),
            )));
        }
        if !status.is_success() {
            return Ok(CodeReply::Problem(Problem::from_http(
                status.as_u16(),
                content_type.as_deref(),
                &bytes,
            )));
        }
        Ok(match String::from_utf8(bytes) {
            Ok(text) => CodeReply::Text { text, etag },
            Err(_) => CodeReply::NotText,
        })
    }

    /// `PUT`/`POST {base}/v1/<route>/<facet>` with a JSON body (`policy`, `props`,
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
            write_scope: None,
        }
    }

    /// A transport error, with a deadline overrun lifted into the typed
    /// `RequestTimedOut` so a caller can report it as a timeout.
    fn classify(&self, err: reqwest::Error) -> anyhow::Error {
        if err.is_timeout() {
            anyhow::Error::new(RequestTimedOut {
                after: self.timeout,
            })
        } else {
            anyhow::Error::new(err)
        }
    }

    /// Shared request-send + response-classify logic behind `invoke`, `read_object`,
    /// and `list_objects`: attach the bearer (if any), send, then turn the response
    /// into `Invocation::Ok` (2xx) or `Invocation::Problem` (anything else). Kept as
    /// one place so all three call sites share the same bearer-forwarding,
    /// problem-synthesis, and 2xx-non-JSON tolerance rather than duplicating it.
    async fn execute(
        &self,
        mut request: reqwest::RequestBuilder,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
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

        let mut response = request.send().await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let warnings = crate::warning::parse_restact_warnings(
            response
                .headers()
                .get_all("restact-warning")
                .iter()
                .filter_map(|v| v.to_str().ok()),
        );
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let write_scope = response
            .headers()
            .get(WRITE_SCOPE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // Both reads are bounded: a success body at the caller's cap (one byte more proves it
        // is over), a problem body at PROBLEM_BODY_CAP.
        let mut truncated = false;
        let bytes = if status.is_success() {
            if response.content_length().is_some_and(|len| len > ctx.max_body as u64) {
                return Err(anyhow::Error::new(BodyTooLarge { cap: ctx.max_body }));
            }
            let bytes = read_capped(&mut response, ctx.max_body.saturating_add(1))
                .await
                .map_err(|err| self.classify(err))?;
            if bytes.len() > ctx.max_body {
                return Err(anyhow::Error::new(BodyTooLarge { cap: ctx.max_body }));
            }
            bytes
        } else {
            // One byte more than the cap proves a cut, so the answer can say so.
            let mut b = read_capped(&mut response, PROBLEM_BODY_CAP + 1)
                .await
                .map_err(|err| self.classify(err))?;
            truncated = b.len() > PROBLEM_BODY_CAP;
            b.truncate(PROBLEM_BODY_CAP);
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
                location,
                write_scope,
            })
        } else if status.is_redirection() {
            Ok(Invocation::Problem(Problem::redirect(
                status.as_u16(),
                location.as_deref(),
                content_type.as_deref(),
            )))
        } else {
            let mut p = Problem::from_http(status.as_u16(), content_type.as_deref(), &bytes);
            p.body_truncated = truncated;
            Ok(Invocation::Problem(p))
        }
    }
}

/// Per-request header options: `if_match` -> `If-Match`,
/// `idempotency_key` -> `Idempotency-Key`. Sent on every request a `HostCall` issues
/// except discovery (a conditional or idempotent discovery GET means nothing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    pub if_match: Option<String>,
    /// `If-None-Match: *` (create-only), only ever on `POST /v1/modules` (ADR-0108 D10).
    pub if_none_match: Option<String>,
    pub idempotency_key: Option<String>,
}

/// The feature token for `If-Match` on the data plane.
pub const CONDITIONAL_REQUESTS: &str = "conditional-requests";
/// ADR-0109: the feature token for the `?meta=provenance` facet (`get_provenance`); the host
/// always advertises it, and it is never tied to `delegated-tokens`.
pub const OBJECT_PROVENANCE: &str = "object-provenance";
/// ADR-0108 D12: `If-Match` on every verb-management write and `If-None-Match: *` on
/// `POST /v1/modules`.
pub const VERB_CONDITIONAL_REQUESTS: &str = "verb-conditional-requests";
/// `service.features` token: verbs may declare `inputSchema`/`outputSchema` (ADR-0137).
pub const VERB_SCHEMAS: &str = "verb-schemas";
/// ADR-0108 D5: a verb is born owner-only and an owner replacement keeps its policy.
pub const VERB_PRIVATE_DEFAULT: &str = "verb-private-default";
/// ADR-0108 D13: the host accepts verb creation through `POST /v1/modules`.
pub const VERB_REFERENCE_DEPLOYMENT: &str = "verb-reference-deployment";

impl RequestOptions {
    /// `Err(message)` naming the unadvertised feature when an option needs one the host's
    /// `features` lack; an option is never silently dropped. `if_match_tokens` are the tokens
    /// of which ANY one makes `If-Match` honoured on the route being written (the
    /// data plane's and the verb plane's differ, ADR-0108 D12). `If-None-Match` exists only
    /// on `POST /v1/modules` and needs `verb-conditional-requests`. `Idempotency-Key` carries
    /// no feature token: the host's discovery advertises none for it, and a host that ignores
    /// the header simply does not dedupe.
    pub fn check_advertised(
        &self,
        features: &[String],
        if_match_tokens: &[&str],
    ) -> Result<(), String> {
        let has = |token: &str| features.iter().any(|f| f == token);
        if self.if_match.is_some() && !if_match_tokens.iter().any(|t| has(t)) {
            let needs = if_match_tokens
                .iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(" or ");
            return Err(format!(
                "'if_match' needs the host's {needs} feature, which this host does not \
                 advertise; the write was not sent"
            ));
        }
        if self.if_none_match.is_some() && !has(VERB_CONDITIONAL_REQUESTS) {
            return Err(format!(
                "'if_none_match' needs the host's `{VERB_CONDITIONAL_REQUESTS}` feature, which \
                 this host does not advertise; the write was not sent (without it the host \
                 ignores the header and would replace an existing verb)"
            ));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.if_match.is_none() && self.if_none_match.is_none() && self.idempotency_key.is_none()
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
}

impl<'a> HostCall<'a> {
    /// Attach request options to every request this view sends (except discovery).
    pub fn with_options(mut self, options: RequestOptions) -> HostCall<'a> {
        self.options = options;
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

    pub async fn invoke(
        &self,
        route: &str,
        kind: VerbKind,
        input: Option<&Value>,
    ) -> anyhow::Result<Invocation> {
        self.host.invoke(route, kind, input, &self.ctx()).await
    }

    /// See [`RouteProbe`]: an unauthenticated `OPTIONS` on the route.
    pub async fn route_probe(&self, route: &str) -> anyhow::Result<RouteProbe> {
        self.host.route_probe(route).await
    }

    pub async fn read_object(&self, path_and_query: &str) -> anyhow::Result<Invocation> {
        self.host.read_object(path_and_query, &self.ctx()).await
    }

    pub async fn list_objects(
        &self,
        page_size: Option<u32>,
        page_token: Option<&str>,
    ) -> anyhow::Result<Invocation> {
        self.list_objects_query(page_size, page_token, None, None, None)
            .await
    }

    /// `list_objects` with the `filter`/`read_mask` query parameters and the
    /// `object-listing-prefix` `prefix` (the head only; callers check the token).
    pub async fn list_objects_query(
        &self,
        page_size: Option<u32>,
        page_token: Option<&str>,
        filter: Option<&str>,
        read_mask: Option<&str>,
        prefix: Option<&str>,
    ) -> anyhow::Result<Invocation> {
        self.host
            .list_objects(
                page_size,
                page_token,
                filter,
                read_mask,
                prefix,
                &self.ctx(),
            )
            .await
    }

    pub async fn put_code(
        &self,
        route: &str,
        language: &str,
        source: &str,
    ) -> anyhow::Result<Invocation> {
        self.host
            .put_code(route, language, source, &self.ctx())
            .await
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
        self.host
            .post_module(route, kind, language, source, calls, produces, &self.ctx())
            .await
    }

    /// The refusal for a deploy whose `POST /v1/modules` request would exceed the request-target
    /// limit; it measures the same URL `post_module_params` sends.
    pub fn check_module_target(
        &self,
        params: &[(String, String)],
    ) -> Result<(), crate::cmdargs::TargetTooLong> {
        let Ok(url) = self.host.module_url(params) else {
            return Ok(());
        };
        let full = url.as_str();
        let target = &full[url.origin().ascii_serialization().len().min(full.len())..];
        crate::cmdargs::check_request_url(&full[..full.len() - target.len()], target)
    }

    pub async fn post_module_params(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
    ) -> anyhow::Result<Invocation> {
        self.host
            .post_module_params(params, language, source, &self.ctx())
            .await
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
        let ctx = CallCtx {
            bearer: self.bearer,
            options: &options,
            max_body: self.max_body,
            write_scope: self.write_scope.as_deref(),
        };
        self.host
            .post_module_params(params, language, source, &ctx)
            .await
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

    pub async fn verb_put(
        &self,
        route: &str,
        facet: &str,
        body: &Value,
    ) -> anyhow::Result<Invocation> {
        self.host
            .verb_write(reqwest::Method::PUT, route, facet, body, &self.ctx())
            .await
    }

    pub async fn verb_post(
        &self,
        route: &str,
        facet: &str,
        body: &Value,
    ) -> anyhow::Result<Invocation> {
        self.host
            .verb_write(reqwest::Method::POST, route, facet, body, &self.ctx())
            .await
    }

    pub async fn put_object(&self, path: &str, value: &Value) -> anyhow::Result<Invocation> {
        self.host.put_object(path, value, &self.ctx()).await
    }

    pub async fn delete_object(&self, path: &str) -> anyhow::Result<Invocation> {
        self.host.delete_object(path, &self.ctx()).await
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
                let prefix = format!("{}/operations/", reqwest::Url::parse(&self.host.base_url)?.path().trim_end_matches('/'));
                anyhow::ensure!(url.path().starts_with(&prefix), "operation name {name:?} leaves {prefix}");
                url
            }
        };
        let home = reqwest::Url::parse(&self.host.base_url)?;
        let bearer = if is_under_base(&url, &home) { self.bearer } else { None };
        let ctx = CallCtx { bearer, options: &self.options, max_body: self.max_body, write_scope: None };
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
        self.host
            .registry_request(method, path, body, &self.ctx())
            .await
    }

    /// `PUT {base}/v1/<path>` with the RAW `bytes` and `Content-Type: content_type`
    /// (the host stores a non-JSON body as a content-addressed blob). `path` goes
    /// through `check_blob_path` before anything is sent; a non-2xx reply is
    /// `Invocation::Problem` (the host's own 413 included).
    pub async fn put_blob(
        &self,
        path: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> anyhow::Result<Invocation> {
        crate::route::check_blob_path(path, crate::route::DEFAULT_FACET_HINT)?;
        let url = format!("{}/v1/{path}", self.host.base_url);
        let request = self
            .host
            .client
            .put(&url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(bytes);
        self.host.execute(request, &self.ctx()).await
    }

    /// `GET {base}/v1/<path>` returning the body BYTES verbatim (never lossy-decoded as
    /// text), the stored `Content-Type` and the `ETag`. Same path rules as `put_blob`.
    /// Unbounded, so only tests use it; callers use `get_blob_bounded`.
    #[cfg(test)]
    pub(crate) async fn get_blob(&self, path: &str) -> anyhow::Result<BlobFetch> {
        self.get_blob_bounded(path, usize::MAX).await
    }

    /// `get_blob` that stops reading the moment the body passes `max_bytes` (a declared
    /// `Content-Length` over the cap is refused before the body is read), failing with
    /// `BlobTooLarge` rather than truncating.
    pub async fn get_blob_bounded(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> anyhow::Result<BlobFetch> {
        crate::route::check_blob_path(path, crate::route::DEFAULT_FACET_HINT)?;
        let url = format!("{}/v1/{path}", self.host.base_url);
        let mut request = self.host.client.get(&url);
        if let Some(token) = self.bearer {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .send()
            .await
            .map_err(|err| self.host.classify(err))?;
        let status = response.status();
        let header = |name: reqwest::header::HeaderName| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let content_type = header(reqwest::header::CONTENT_TYPE);
        let etag = header(reqwest::header::ETAG);
        let location = header(reqwest::header::LOCATION);
        if status.is_success()
            && response
                .content_length()
                .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
        }
        let cap = if status.is_success() { max_bytes.saturating_add(1) } else { PROBLEM_BODY_CAP };
        let bytes = read_capped(&mut response, cap)
            .await
            .map_err(|err| self.host.classify(err))?;
        if status.is_success() && bytes.len() > max_bytes {
            return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
        }
        if status.is_redirection() {
            return Ok(BlobFetch::Problem(Problem::redirect(
                status.as_u16(),
                location.as_deref(),
                content_type.as_deref(),
            )));
        }
        if !status.is_success() {
            return Ok(BlobFetch::Problem(Problem::from_http(
                status.as_u16(),
                content_type.as_deref(),
                &bytes,
            )));
        }
        Ok(BlobFetch::Ok(BlobReply {
            bytes,
            content_type,
            etag,
        }))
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
    fn under_base_is_the_origin_and_whole_path_segments() {
        let base = "http://h:1/restact";
        assert!(under("http://h:1/restact", base), "equal to the prefix");
        assert!(under("http://h:1/restact/", base));
        assert!(under("http://h:1/restact/operations/7?x=1", base));
        assert!(!under("http://h:1/restactx/operations/7", base), "a sibling that starts with the prefix");
        assert!(!under("http://h:1/other", base));
        assert!(!under("http://h:1/", base));
        assert!(!under("http://h:1/restact/../other", base), "dot segments are folded by the parser");
        assert!(!under("http://h:1/restact/%2e%2e/other", base));
        assert!(!under("http://h:2/restact/operations/7", base), "another port");
        assert!(!under("https://h:1/restact/operations/7", base), "another scheme");
        assert!(!under("http://g:1/restact/operations/7", base), "another host");
    }

    #[test]
    fn an_encoded_separator_is_never_under_the_base() {
        // Proxies such as nginx and Caddy decode %2F and %5C before routing, so the path escapes the prefix.
        for base in ["http://h:1/restact", "http://h:1"] {
            for path in [
                "/restact/..%2Fother-app/collect",
                "/restact/..%2fother-app/collect",
                "/restact/%2e%2e%2fother-app/collect",
                "/restact%2F..%2Fother-app/collect",
                "/restact/..%5Cother-app/collect",
                "/restact/..%5cother-app/collect",
                "/restact/operations%2F7",
            ] {
                assert!(!under(&format!("http://h:1{path}"), base), "{path} under {base}");
            }
        }
    }

    #[test]
    fn mixed_case_encoded_dots_are_folded_before_the_check() {
        let base = "http://h:1/restact";
        assert!(!under("http://h:1/restact/%2E%2E/other", base));
        assert!(!under("http://h:1/restact/.%2E/other", base));
    }

    #[test]
    fn under_base_compares_scheme_host_and_effective_port() {
        // (url, base origin, same origin?); each runs with an empty prefix and a /restact prefix.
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
        for (url, base, same) in cases {
            for (prefix, path) in [("", "/x"), ("/restact", "/restact/x")] {
                assert_eq!(under(&format!("{url}{path}"), &format!("{base}{prefix}")), *same, "{url}{path} vs {base}{prefix}");
            }
        }
        // Not absolute URLs: never under any base.
        assert!(reqwest::Url::parse("//other/x").is_err());
        assert!(reqwest::Url::parse("not a url").is_err());
    }

    #[test]
    fn a_trailing_slash_on_the_base_changes_nothing() {
        assert!(under("http://h:1/restact", "http://h:1/restact/"));
        assert!(under("http://h:1/restact/a", "http://h:1/restact/"));
        assert!(!under("http://h:1/restactx", "http://h:1/restact/"));
    }

    #[test]
    fn an_empty_prefix_covers_the_whole_origin() {
        assert!(under("http://h:1/anything/at/all", "http://h:1"));
        assert!(under("http://h:1/", "http://h:1/"));
        assert!(!under("http://g:1/anything", "http://h:1"));
    }

    #[tokio::test]
    async fn bearer_header_present_when_set() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, Some("s3cr3t".to_string())).unwrap();
        host.with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), Some("Bearer s3cr3t"));
    }

    #[tokio::test]
    async fn bearer_header_absent_when_not_set() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), None);
    }

    #[tokio::test]
    async fn function_uses_get_on_the_right_path() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert_eq!(captured.path, "/v1/docs:summarize");
    }

    #[tokio::test]
    async fn action_uses_post_on_the_right_path() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .invoke(":bulkImport", VerbKind::Action, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/v1/:bulkImport");
    }

    #[tokio::test]
    async fn input_body_passthrough() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        let input = json!({"count": 3});
        host.with_bearer(None)
            .invoke(":bulkImport", VerbKind::Action, Some(&input))
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        let sent: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(sent, input);
    }

    #[tokio::test]
    async fn problem_json_error_response_becomes_invocation_problem() {
        let body: &'static [u8] = br#"{"status": 429, "restact_code": "cpu-budget"}"#;
        let (url, _handle) =
            mock_once(429, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        match result {
            Invocation::Problem(problem) => {
                assert_eq!(problem.restact_code.as_deref(), Some("cpu-budget"));
            }
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }
    }

    #[tokio::test]
    async fn two_xx_non_json_is_tolerated() {
        let body: &'static [u8] = b"plain text, not json";
        let (url, _handle) = mock_once(200, "content-type: text/plain\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        match result {
            Invocation::Ok {
                status,
                body,
                is_json,
                ..
            } => {
                assert_eq!(status, 200);
                assert_eq!(body["$raw"], "plain text, not json");
                assert!(!is_json);
            }
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn two_xx_binary_body_keeps_its_exact_bytes_and_content_type() {
        let body: &'static [u8] = b"\x89PNG\r\n\x1a\n\xff\xfe\x00";
        let (url, _handle) = mock_once(200, "content-type: image/png\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .invoke("docs:thumbnail", VerbKind::Function, None)
            .await
            .unwrap();
        match result {
            Invocation::Ok {
                body: parsed,
                bytes,
                content_type,
                is_json,
                ..
            } => {
                assert!(parsed.is_null());
                assert_eq!(bytes, body);
                assert_eq!(content_type.as_deref(), Some("image/png"));
                assert!(!is_json);
            }
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn discovery_failure_body_is_capped_and_a_problem_under_the_cap_keeps_its_code() {
        // Over the cap: the kept bytes stop at the cap and the message stays short.
        let huge = "x".repeat(PROBLEM_BODY_CAP + 6 * 1024);
        let (url, _handle) = mock_once(
            500,
            "content-type: text/plain\r\n",
            Box::leak(huge.into_bytes().into_boxed_slice()),
        )
        .await;
        let err = HostClient::new(&url, None).unwrap().with_bearer(None).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        assert_eq!(failure.body.len(), PROBLEM_BODY_CAP);
        assert_eq!(failure.body_text().chars().count(), SYNTHESIZED_DETAIL_LIMIT);
        assert!(err.to_string().len() < 2 * SYNTHESIZED_DETAIL_LIMIT);

        // Past the display limit but under the cap: parsed whole, code kept.
        let problem = format!(
            r#"{{"status":401,"restact_code":"unauthenticated","detail":"{}"}}"#,
            "y".repeat(10 * 1024)
        );
        let (url, _handle) = mock_once(
            401,
            "content-type: application/problem+json\r\n",
            Box::leak(problem.into_bytes().into_boxed_slice()),
        )
        .await;
        let err = HostClient::new(&url, None).unwrap().with_bearer(None).discover().await.unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().unwrap();
        let parsed = crate::problem::Problem::from_http(
            failure.status.as_u16(),
            failure.content_type.as_deref(),
            &failure.body,
        );
        assert_eq!(parsed.restact_code.as_deref(), Some("unauthenticated"));
        assert!(err.to_string().len() < 2 * SYNTHESIZED_DETAIL_LIMIT);
    }

    #[tokio::test]
    async fn discover_failure_message_truncates_a_huge_body_to_the_synthesized_detail_limit() {
        // A non-2xx, non-JSON discovery response (some misbehaving intermediary's huge
        // error page) must not get relayed whole into the `anyhow::Error` message —
        // truncated to the same `SYNTHESIZED_DETAIL_LIMIT` `problem::Problem::synthesize`
        // uses for the analogous case on the verb-invocation path.
        let huge_body = "x".repeat(SYNTHESIZED_DETAIL_LIMIT * 4);
        let (url, _handle) = mock_once(
            500,
            "content-type: text/html\r\n",
            Box::leak(huge_body.clone().into_bytes().into_boxed_slice()),
        )
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let err = host.with_bearer(None).discover().await.unwrap_err();
        let message = err.to_string();

        assert!(message.contains("discovery failed"));
        assert!(message.contains("HTTP 500"));
        // The embedded body portion is capped at SYNTHESIZED_DETAIL_LIMIT chars, so the
        // whole message stays well under the full huge_body length.
        assert!(
            message.len() < huge_body.len(),
            "message ({} bytes) should be far shorter than the untruncated body ({} bytes)",
            message.len(),
            huge_body.len()
        );
        let embedded_xs = message.chars().filter(|c| *c == 'x').count();
        assert_eq!(embedded_xs, SYNTHESIZED_DETAIL_LIMIT);
    }

    #[tokio::test]
    async fn base_url_has_no_trailing_slash() {
        let host = HostClient::new("http://example.test:8080/", None).unwrap();
        assert_eq!(host.base_url(), "http://example.test:8080");
    }

    #[tokio::test]
    async fn read_object_gets_path_and_query_verbatim() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .read_object("docs/architecture?meta=policy")
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert_eq!(captured.path, "/v1/docs/architecture?meta=policy");
    }

    #[tokio::test]
    async fn read_object_reports_is_json_true_for_real_json_body() {
        let body: &'static [u8] = br#"{"$version": 3, "name": "architecture"}"#;
        let (url, _handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .read_object("docs/architecture")
            .await
            .unwrap();
        match result {
            Invocation::Ok { body, is_json, .. } => {
                assert!(is_json);
                // `$`-prefixed system fields pass through intact — never filtered.
                assert_eq!(body["$version"], 3);
            }
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn read_object_404_problem() {
        let body: &'static [u8] = br#"{"status": 404, "detail": "no such object"}"#;
        let (url, _handle) =
            mock_once(404, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .read_object("docs/missing")
            .await
            .unwrap();
        match result {
            Invocation::Problem(problem) => {
                assert_eq!(problem.status, Some(404));
                assert_eq!(problem.detail.as_deref(), Some("no such object"));
            }
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }
    }

    #[tokio::test]
    async fn list_objects_no_params_hits_bare_v1() {
        let body: &'static [u8] = br#"{"objects":[]}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .list_objects(None, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert_eq!(captured.path, "/v1");
    }

    #[tokio::test]
    async fn list_objects_query_encodes_prefix() {
        let body: &'static [u8] = br#"{"objects":[]}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .list_objects_query(None, None, None, None, Some("ws/a b&c/"))
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert!(
            captured.path.contains("prefix=ws%2Fa+b%26c%2F"),
            "path was {}",
            captured.path
        );
    }

    #[tokio::test]
    async fn list_objects_encodes_page_size_and_token() {
        let body: &'static [u8] = br#"{"objects":[]}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        // The token is opaque and may contain reserved characters (`&`, space) — must
        // come back query-encoded, not passed through raw.
        host.with_bearer(None)
            .list_objects(Some(5), Some("tok en&more"))
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert!(
            captured.path.starts_with("/v1?"),
            "path was {}",
            captured.path
        );
        assert!(captured.path.contains("pageSize=5"));
        // `.query()` uses `application/x-www-form-urlencoded` rules (space -> `+`,
        // `&` -> `%26`) — different from percent-encoding a path segment, but still
        // unambiguously round-trippable, which is all "properly query-encoded" requires.
        assert!(
            captured.path.contains("pageToken=tok+en%26more"),
            "path was {}",
            captured.path
        );
    }

    #[tokio::test]
    async fn put_code_sends_source_body_and_language_content_type() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .put_code(
                "demo:shout",
                "text/javascript",
                "function shout(s){return s}",
            )
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "PUT");
        assert_eq!(captured.path, "/v1/demo:shout/code");
        assert_eq!(captured.header("content-type"), Some("text/javascript"));
        assert_eq!(captured.body, b"function shout(s){return s}");
    }

    #[tokio::test]
    async fn post_module_sends_required_query_params_and_body() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .post_module(
                "demo:shout",
                "function",
                "text/javascript",
                "function shout(s){return s}",
                None,
                None,
            )
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert!(
            captured.path.starts_with("/v1/modules?"),
            "path was {}",
            captured.path
        );
        assert!(captured.path.contains("verb=demo%3Ashout"));
        assert!(captured.path.contains("kind=function"));
        assert!(captured.path.contains("lang=text%2Fjavascript"));
        assert!(!captured.path.contains("calls="));
        assert!(!captured.path.contains("produces="));
        assert_eq!(captured.header("content-type"), Some("text/javascript"));
        assert_eq!(captured.body, b"function shout(s){return s}");
    }

    #[tokio::test]
    async fn post_module_includes_calls_and_produces_when_given() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .post_module(
                "demo:shout",
                "action",
                "text/javascript",
                "src",
                Some("demo:greet,demo:wave"),
                Some("text/plain"),
            )
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        // Each entry is encoded and the entries join on a raw comma: the host splits before it decodes.
        assert!(captured.path.contains("calls=demo%3Agreet,demo%3Awave"), "{}", captured.path);
        assert!(captured.path.contains("produces=text%2Fplain"));
    }

    #[tokio::test]
    async fn delete_code_issues_delete_on_code_path() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .delete_code("demo:shout")
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "DELETE");
        assert_eq!(captured.path, "/v1/demo:shout/code");
        match result {
            Invocation::Ok { status, .. } => assert_eq!(status, 204),
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn delete_code_404_problem() {
        let body: &'static [u8] = br#"{"status": 404, "detail": "no such route"}"#;
        let (url, _handle) =
            mock_once(404, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .delete_code("demo:missing")
            .await
            .unwrap();
        match result {
            Invocation::Problem(problem) => assert_eq!(problem.status, Some(404)),
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }
    }

    // --- put_object / delete_object ------------------

    #[tokio::test]
    async fn put_object_sends_json_body_and_content_type() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let value = json!({"title": "Dune"});
        let result = host
            .with_bearer(None)
            .put_object("library/book/1", &value)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "PUT");
        assert_eq!(captured.path, "/v1/library/book/1");
        assert!(captured
            .header("content-type")
            .unwrap_or_default()
            .starts_with("application/json"));
        let sent: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(sent, value);
        match result {
            Invocation::Ok { status, .. } => assert_eq!(status, 204),
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn put_object_problem_response_becomes_invocation_problem() {
        let body: &'static [u8] = br#"{"status": 403, "detail": "not the owner"}"#;
        let (url, _handle) =
            mock_once(403, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .put_object("library/book/1", &json!({"title": "Dune"}))
            .await
            .unwrap();
        match result {
            Invocation::Problem(problem) => assert_eq!(problem.status, Some(403)),
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }
    }

    #[tokio::test]
    async fn delete_object_issues_delete_on_the_object_path() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .delete_object("library/book/1")
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "DELETE");
        assert_eq!(captured.path, "/v1/library/book/1");
        match result {
            Invocation::Ok { status, .. } => assert_eq!(status, 204),
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn put_and_delete_object_refuse_a_whitespace_padded_path_before_any_request() {
        let (url, _handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let h = host.with_bearer(None);
        assert!(h.delete_object(" library/book/1").await.is_err());
        assert!(h.delete_object("library/book/1 ").await.is_err());
        assert!(h.put_object(" library/book/1", &json!({})).await.is_err());
    }

    #[tokio::test]
    async fn delete_object_404_problem() {
        let body: &'static [u8] = br#"{"status": 404, "detail": "no object data"}"#;
        let (url, _handle) =
            mock_once(404, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = host
            .with_bearer(None)
            .delete_object("library/book/missing")
            .await
            .unwrap();
        match result {
            Invocation::Problem(problem) => assert_eq!(problem.status, Some(404)),
            Invocation::Ok { .. } => panic!("expected Invocation::Problem"),
        }
    }

    // --- `with_bearer` per-request override --------------------------------------

    #[tokio::test]
    async fn with_bearer_override_wins_over_the_configured_bearer() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, Some("env-token".to_string())).unwrap();
        host.with_bearer(Some("override-token"))
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(
            captured.header("authorization"),
            Some("Bearer override-token")
        );
    }

    #[tokio::test]
    async fn with_bearer_none_falls_back_to_the_configured_bearer() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, Some("env-token".to_string())).unwrap();
        host.with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), Some("Bearer env-token"));
    }

    #[tokio::test]
    async fn with_bearer_none_and_no_configured_bearer_is_anonymous() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), None);
    }

    // --- request options (If-Match / Idempotency-Key) ------------------------------

    #[tokio::test]
    async fn if_match_option_is_sent_as_an_if_match_header_on_put_object() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions {
                if_match: Some("\"v1\"".to_string()),
                if_none_match: None,
                idempotency_key: None,
            })
            .put_object("library/book/1", &json!({"title": "Dune"}))
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("if-match"), Some("\"v1\""));
        assert_eq!(captured.header("idempotency-key"), None);
    }

    #[tokio::test]
    async fn idempotency_key_option_is_sent_as_an_idempotency_key_header_on_an_action() {
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions {
                if_match: None,
                if_none_match: None,
                idempotency_key: Some("k-123".to_string()),
            })
            .invoke("docs:publish", VerbKind::Action, None)
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.header("idempotency-key"), Some("k-123"));
        assert_eq!(captured.header("if-match"), None);
    }

    /// ADR-0108 D10: create-only is `If-None-Match: *` on `POST /v1/modules`.
    #[tokio::test]
    async fn if_none_match_option_is_sent_as_an_if_none_match_header_on_post_modules() {
        let (url, handle) = mock_once(201, "content-type: application/json\r\n", b"{}").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions {
                if_none_match: Some("*".to_string()),
                ..Default::default()
            })
            .post_module_params(
                &[("verb".to_string(), "demo:x".to_string())],
                "text/javascript",
                "return 1;",
            )
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.header("if-none-match"), Some("*"));
        assert_eq!(captured.header("if-match"), None);
    }

    #[tokio::test]
    async fn no_options_means_neither_header_is_sent() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        host.with_bearer(None)
            .with_options(RequestOptions::default())
            .put_object("library/book/1", &json!({"title": "Dune"}))
            .await
            .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.header("if-match"), None);
        assert_eq!(captured.header("idempotency-key"), None);
    }

    #[test]
    fn if_match_without_conditional_requests_is_refused_naming_the_feature() {
        let opts = RequestOptions {
            if_match: Some("\"v1\"".to_string()),
            if_none_match: None,
            idempotency_key: None,
        };
        let err = opts
            .check_advertised(&[], &[CONDITIONAL_REQUESTS])
            .unwrap_err();
        assert!(err.contains("conditional-requests"), "{err}");
        assert!(opts
            .check_advertised(
                &["conditional-requests".to_string()],
                &[CONDITIONAL_REQUESTS]
            )
            .is_ok());
    }

    /// The verb plane's `If-Match` and create-only need the verb plane's token, and the data
    /// plane's token does not stand in for it (ADR-0108 D12).
    #[test]
    fn verb_plane_options_need_verb_conditional_requests() {
        let data_plane = vec!["conditional-requests".to_string()];
        let verb_plane = vec!["verb-conditional-requests".to_string()];
        let if_match = RequestOptions {
            if_match: Some("\"e\"".to_string()),
            ..Default::default()
        };
        let err = if_match
            .check_advertised(&data_plane, &[VERB_CONDITIONAL_REQUESTS])
            .unwrap_err();
        assert!(err.contains("verb-conditional-requests"), "{err}");
        assert!(if_match
            .check_advertised(&verb_plane, &[VERB_CONDITIONAL_REQUESTS])
            .is_ok());
        let create_only = RequestOptions {
            if_none_match: Some("*".to_string()),
            ..Default::default()
        };
        assert!(create_only
            .check_advertised(&data_plane, &[CONDITIONAL_REQUESTS])
            .is_err());
        assert!(create_only
            .check_advertised(&verb_plane, &[CONDITIONAL_REQUESTS])
            .is_ok());
    }

    #[test]
    fn options_that_need_no_feature_are_never_refused() {
        assert!(RequestOptions::default()
            .check_advertised(&[], &[CONDITIONAL_REQUESTS])
            .is_ok());
        let idem = RequestOptions {
            if_match: None,
            if_none_match: None,
            idempotency_key: Some("k".to_string()),
        };
        assert!(idem.check_advertised(&[], &[CONDITIONAL_REQUESTS]).is_ok());
    }
    /// `verb_url` is the last line of defence. A caller that skipped its own
    /// check still cannot put an unsafe route on the wire, on any verb call.
    #[tokio::test]
    async fn every_verb_call_refuses_an_unsafe_route_before_sending_anything() {
        let mock =
            crate::testing::mock_router(|_| crate::testing::json_reply(200, &json!({}))).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let call = host.with_bearer(None);
        for route in [
            "a%2Fb:pol",
            "demo/../demo:pol",
            "demo/./demo:pol",
            "a?b:pol",
            "demo:pol/policy",
        ] {
            assert!(
                call.put_code(route, "text/javascript", "x").await.is_err(),
                "{route}"
            );
            assert!(call.delete_code(route).await.is_err(), "{route}");
            assert!(call.verb_get(route, "meta").await.is_err(), "{route}");
            assert!(call.verb_get_code(route, 100).await.is_err(), "{route}");
            assert!(
                call.verb_put(route, "policy", &json!({})).await.is_err(),
                "{route}"
            );
            assert!(
                call.verb_post(route, "rollback", &json!({})).await.is_err(),
                "{route}"
            );
            assert!(
                call.invoke(route, VerbKind::Function, None).await.is_err(),
                "{route}"
            );
        }
        assert!(mock.requests().is_empty(), "{:?}", mock.requests().len());
    }

    // --- put_blob / get_blob host calls ------------------------------

    /// Not valid UTF-8 and holding a NUL, so a text round-trip corrupts it.
    const PNGISH: [u8; 12] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff, 0xfe, 0x80,
    ];

    #[tokio::test]
    async fn put_blob_sends_the_raw_bytes_with_the_given_content_type() {
        let mock = mock_router(|_| (201, String::new(), Vec::new())).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let result = host
            .with_bearer(Some("tok"))
            .put_blob("art/logo", PNGISH.to_vec(), "image/png")
            .await
            .unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1, "exactly one request, no preamble");
        assert_eq!(reqs[0].method, "PUT");
        assert_eq!(reqs[0].path, "/v1/art/logo");
        assert_eq!(reqs[0].header("content-type"), Some("image/png"));
        assert_eq!(reqs[0].header("authorization"), Some("Bearer tok"));
        assert_eq!(reqs[0].body, PNGISH.to_vec(), "bytes verbatim");
        assert!(matches!(result, Invocation::Ok { status: 201, .. }));
    }

    #[tokio::test]
    async fn put_blob_surfaces_the_hosts_413_as_a_problem() {
        let mock = mock_router(|_| problem_reply(413, "blob exceeds the cap")).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        match host
            .with_bearer(None)
            .put_blob("art/logo", PNGISH.to_vec(), "image/png")
            .await
            .unwrap()
        {
            Invocation::Problem(p) => assert_eq!(p.status, Some(413)),
            Invocation::Ok { .. } => panic!("a 413 must be a problem"),
        }
    }

    #[tokio::test]
    async fn blob_calls_refuse_a_facet_or_unsafe_path_before_anything_is_sent() {
        let mock = mock_router(|_| (204, String::new(), Vec::new())).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        // control: a plain path is sent, so an empty request log below means "refused"
        host.with_bearer(None)
            .put_blob("art/ok", vec![1], "image/png")
            .await
            .unwrap();
        let sent_before = mock.requests().len();
        assert_eq!(sent_before, 1);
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
            assert!(
                call.put_blob(p, vec![1], "image/png").await.is_err(),
                "put_blob {p:?} must be refused"
            );
            assert!(
                call.get_blob(p).await.is_err(),
                "get_blob {p:?} must be refused"
            );
        }
        assert_eq!(
            mock.requests().len(),
            sent_before,
            "a refused path must send nothing: {:?}",
            mock.requests()
                .iter()
                .map(|r| r.path.clone())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn get_blob_returns_the_exact_bytes_content_type_and_etag() {
        let mock = mock_router(|_| {
            (
                200,
                "content-type: image/png\r\netag: \"abc123\"\r\n".to_string(),
                PNGISH.to_vec(),
            )
        })
        .await;
        let host = HostClient::new(&mock.url, None).unwrap();
        let fetched = host
            .with_bearer(Some("tok"))
            .get_blob("art/logo")
            .await
            .unwrap();
        let reqs = mock.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/v1/art/logo");
        assert_eq!(reqs[0].header("authorization"), Some("Bearer tok"));
        match fetched {
            BlobFetch::Ok(reply) => {
                assert_eq!(reply.bytes, PNGISH.to_vec(), "bytes are not text-decoded");
                assert_eq!(reply.content_type.as_deref(), Some("image/png"));
                assert_eq!(reply.etag.as_deref(), Some("\"abc123\""));
            }
            BlobFetch::Problem(p) => panic!("expected the blob, got {p:?}"),
        }
    }

    #[tokio::test]
    async fn get_blob_surfaces_a_404_as_a_problem() {
        let mock = mock_router(|_| problem_reply(404, "no such object")).await;
        let host = HostClient::new(&mock.url, None).unwrap();
        match host
            .with_bearer(None)
            .get_blob("art/missing")
            .await
            .unwrap()
        {
            BlobFetch::Problem(p) => assert_eq!(p.status, Some(404)),
            BlobFetch::Ok(_) => panic!("a 404 must be a problem"),
        }
    }

    // ---- bounded body reads (restact#1062) ------------------------------------------------

    /// The client's own request timeout in these tests; far above `PROMPT`, so a client that
    /// keeps reading fails the test at `PROMPT` instead of at its own deadline.
    const CLIENT_TIMEOUT: Duration = Duration::from_secs(20);
    const PROMPT: Duration = Duration::from_secs(5);

    /// A raw TCP host: answers one request with `status` and `content_type`, no Content-Length,
    /// streams `body`, then holds the connection open without closing. A client that reads to
    /// end-of-body never returns; one that stops at its cap does. Returns the base URL and the
    /// server task (abort it when done), and an `Arc` flag set once the first request was read,
    /// so a test can assert the server was reached rather than pass vacuously.
    async fn hold_open_host(
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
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
            // Hold the connection open: no more bytes, no close.
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        (url, task, hit)
    }

    /// A syntactically complete problem+json object a little longer than the cap, with the
    /// code last so only an uncapped read can see it.
    fn oversize_problem_json() -> Vec<u8> {
        format!(
            r#"{{"status":403,"detail":"{}","restact_code":"late_code"}}"#,
            "y".repeat(PROBLEM_BODY_CAP + 4 * 1024)
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn discovery_failure_body_read_stops_at_the_cap_on_a_connection_that_never_closes() {
        let body = vec![b'x'; PROBLEM_BODY_CAP + 32 * 1024];
        let (url, server, hit) = hold_open_host(500, "text/plain", body).await;
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(PROMPT, host.with_bearer(None).discover()).await;
        server.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst), "the test host was never reached");
        let err = outcome
            .expect("discover() kept reading past the problem-body cap instead of returning")
            .unwrap_err();
        let failure = err.downcast_ref::<DiscoveryHttpFailure>().expect("typed failure");
        assert_eq!(failure.status.as_u16(), 500);
        assert_eq!(failure.body.len(), PROBLEM_BODY_CAP);
    }

    #[tokio::test]
    async fn discovery_success_body_over_the_cap_is_a_too_large_error_not_an_unbounded_read() {
        let mut body = br#"{"x":""#.to_vec();
        body.resize(DISCOVERY_BODY_CAP + 64 * 1024, b'a');
        let (url, server, hit) = hold_open_host(200, "application/json", body).await;
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(PROMPT, host.with_bearer(None).discover()).await;
        server.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst), "the test host was never reached");
        let err = outcome
            .expect("discover() kept reading past the discovery-body cap instead of returning")
            .unwrap_err();
        assert!(err.downcast_ref::<RequestTimedOut>().is_none(), "not a timeout: {err}");
        let too_large = err.downcast_ref::<DiscoveryTooLarge>().expect("typed DiscoveryTooLarge");
        assert_eq!(too_large.cap, DISCOVERY_BODY_CAP);
    }

    #[tokio::test]
    async fn code_fetch_problem_body_read_stops_at_the_cap_on_a_connection_that_never_closes() {
        let (url, server, hit) =
            hold_open_host(403, "application/problem+json", oversize_problem_json()).await;
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(
            PROMPT,
            host.with_bearer(None).verb_get_code("demo:fn", 1024 * 1024),
        )
        .await;
        server.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst), "the test host was never reached");
        match outcome.expect("verb_get_code kept reading a problem body past the cap").unwrap() {
            CodeReply::Problem(p) => {
                assert_eq!(p.status, Some(403));
                // The capped prefix is not whole JSON, so the late code is never seen.
                assert_eq!(p.restact_code, None);
            }
            _ => panic!("expected a problem reply"),
        }
    }

    #[tokio::test]
    async fn blob_fetch_problem_body_read_stops_at_the_cap_on_a_connection_that_never_closes() {
        let (url, server, hit) =
            hold_open_host(403, "application/problem+json", oversize_problem_json()).await;
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(
            PROMPT,
            host.with_bearer(None).get_blob_bounded("art/logo", 1024 * 1024),
        )
        .await;
        server.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst), "the test host was never reached");
        match outcome.expect("get_blob_bounded kept reading a problem body past the cap").unwrap() {
            BlobFetch::Problem(p) => {
                assert_eq!(p.status, Some(403));
                assert_eq!(p.restact_code, None);
            }
            BlobFetch::Ok(_) => panic!("a 403 must be a problem"),
        }
    }

    /// `with_max_body(cap)` against a chunked body (no `Content-Length`) of `len` bytes that
    /// ends cleanly, so the boundary is decided by the byte count alone.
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
            host.with_bearer(None)
                .with_max_body(cap)
                .invoke("docs:thumbnail", VerbKind::Function, None),
        )
        .await;
        server.abort();
        outcome.expect("a success body was read past the cap")
    }

    #[tokio::test]
    async fn a_success_body_of_exactly_the_cap_is_returned_whole() {
        match invoke_with_cap(1000, 1000).await.unwrap() {
            Invocation::Ok { bytes, .. } => assert_eq!(bytes.len(), 1000),
            Invocation::Problem(_) => panic!("expected Invocation::Ok"),
        }
    }

    #[tokio::test]
    async fn a_success_body_one_byte_over_the_cap_is_refused() {
        let err = match invoke_with_cap(1001, 1000).await {
            Err(err) => err,
            Ok(_) => panic!("an over-cap body must be refused"),
        };
        assert_eq!(err.downcast_ref::<BodyTooLarge>().map(|e| e.cap), Some(1000));
    }

    #[tokio::test]
    async fn invoke_problem_body_read_stops_at_the_cap_on_a_connection_that_never_closes() {
        let (url, server, hit) =
            hold_open_host(500, "application/problem+json", oversize_problem_json()).await;
        let host = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome = tokio::time::timeout(
            PROMPT,
            host.with_bearer(None).invoke("docs:summarize", VerbKind::Function, None),
        )
        .await;
        server.abort();
        assert!(hit.load(std::sync::atomic::Ordering::SeqCst), "the test host was never reached");
        match outcome.expect("invoke kept reading a problem body past the cap").unwrap() {
            Invocation::Problem(p) => {
                assert_eq!(p.status, Some(500));
                assert_eq!(p.restact_code, None);
            }
            _ => panic!("expected a problem reply"),
        }
    }

    async fn raw_response(url: &str) -> reqwest::Response {
        let host = HostClient::with_timeout(url, None, CLIENT_TIMEOUT).unwrap();
        host.client.get(url).send().await.unwrap()
    }

    #[tokio::test]
    async fn read_capped_keeps_exactly_the_cap_at_every_boundary() {
        let cap = 5000;
        for len in [cap, cap + 1, 3 * cap] {
            let (url, server, _) = hold_open_host(200, "text/plain", vec![b'z'; len]).await;
            let mut response = raw_response(&url).await;
            let got = tokio::time::timeout(PROMPT, read_capped(&mut response, cap)).await;
            server.abort();
            assert_eq!(got.expect("read_capped did not stop").unwrap().len(), cap, "len {len}");
        }
    }

    #[tokio::test]
    async fn read_capped_waits_for_the_rest_of_a_body_shorter_than_the_cap() {
        let cap = 5000;
        let (url, server, _) = hold_open_host(200, "text/plain", vec![b'z'; cap - 1]).await;
        let mut response = raw_response(&url).await;
        let got = tokio::time::timeout(Duration::from_secs(1), read_capped(&mut response, cap)).await;
        server.abort();
        assert!(got.is_err(), "one byte short of the cap must keep reading");
    }

    #[tokio::test]
    async fn read_capped_returns_a_body_one_short_of_the_cap_whole_when_the_stream_ends() {
        let cap = 5000;
        let host = crate::testing::mock_router(move |_| text_reply(cap - 1)).await;
        let mut response = raw_response(&host.url).await;
        assert_eq!(read_capped(&mut response, cap).await.unwrap().len(), cap - 1);
    }

    #[tokio::test]
    async fn read_capped_returns_a_short_body_whole_when_the_stream_ends() {
        let host = crate::testing::mock_router(|_| crate::testing::json_reply(200, &json!("ok")))
            .await;
        let mut response = raw_response(&host.url).await;
        assert_eq!(read_capped(&mut response, 100).await.unwrap(), b"\"ok\"");
    }

    fn text_reply(len: usize) -> crate::testing::Reply {
        (200, "content-type: text/plain\r\n".to_string(), vec![b'a'; len])
    }

    #[tokio::test]
    async fn code_fetch_succeeds_at_exactly_max_bytes_and_is_too_large_one_over() {
        for (len, fits) in [(1000, true), (1001, false)] {
            let host = crate::testing::mock_router(move |_| text_reply(len)).await;
            let client = HostClient::with_timeout(&host.url, None, CLIENT_TIMEOUT).unwrap();
            let reply = client.with_bearer(None).verb_get_code("demo:fn", 1000).await.unwrap();
            match (fits, reply) {
                (true, CodeReply::Text { text, .. }) => assert_eq!(text.len(), 1000),
                (false, CodeReply::TooLarge { .. }) => {}
                _ => panic!("len {len}: unexpected reply"),
            }
        }
    }

    #[tokio::test]
    async fn blob_fetch_succeeds_at_exactly_max_bytes() {
        let host = crate::testing::mock_router(|_| text_reply(1000)).await;
        let client = HostClient::with_timeout(&host.url, None, CLIENT_TIMEOUT).unwrap();
        match client.with_bearer(None).get_blob_bounded("art/logo", 1000).await {
            Ok(BlobFetch::Ok(blob)) => assert_eq!(blob.bytes.len(), 1000),
            _ => panic!("a body of exactly max_bytes must succeed"),
        }
    }

    /// No Content-Length (as a streaming host sends it), so the declared-length precheck cannot
    /// refuse it: only the `max_bytes + 1` read does.
    #[tokio::test]
    async fn blob_fetch_one_byte_over_max_bytes_with_no_content_length_is_too_large() {
        let (url, server, _) =
            hold_open_host(200, "application/octet-stream", vec![b'a'; 1001]).await;
        let client = HostClient::with_timeout(&url, None, CLIENT_TIMEOUT).unwrap();
        let outcome =
            tokio::time::timeout(PROMPT, client.with_bearer(None).get_blob_bounded("art/logo", 1000))
                .await;
        server.abort();
        let err = outcome.expect("blob fetch kept reading past max_bytes").unwrap_err();
        assert!(err.downcast_ref::<BlobTooLarge>().is_some(), "{err}");
    }
}
