//! `HostClient` — all HTTP traffic to one REST:ACT host lives here. restact-mcp is a pure
//! HTTP client (see CLAUDE.md): this is the only module that opens a socket to the
//! host, and every call forwards the caller's bearer token verbatim (runs-as-caller
//! end to end — the bridge itself holds no authority of its own).
//!
//! M4 adds a second bearer source on top of the env-configured one: the Streamable
//! HTTP transport's own per-request `Authorization` header (see `bearer_override`
//! below). `HostClient::with_bearer` is a zero-cost *borrowed view* (`HostCall`)
//! carrying that per-request override — no per-request client rebuild, no interior
//! mutability. `HostClient`'s own HTTP methods (`invoke`, `read_object`, ...) are
//! private and take the resolved bearer explicitly; `HostCall` is the only way to
//! reach them, so `with_bearer(None)` — which falls back to `self.bearer`, the
//! env-resolved default — reproduces the exact M0–M3 stdio behavior verbatim.

use std::time::Duration;

use crate::discovery::{DiscoveryDoc, VerbKind};
use crate::problem::{Problem, SYNTHESIZED_DETAIL_LIMIT};
use serde_json::{json, Value};

/// Connect-phase deadline for every outbound HTTP client this bridge builds — bounds a
/// host that accepts the TCP connection but stalls the TLS/HTTP handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Whole-request deadline (connect + send + first byte + read) for every outbound HTTP
/// client this bridge builds.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Redirect ceiling for every outbound HTTP client this bridge builds — pinned
/// explicitly rather than left at reqwest's own default so the ceiling is a visible,
/// intentional choice instead of a library default that could silently change.
const MAX_REDIRECTS: usize = 5;

/// The one `reqwest::Client` constructor for the whole bridge: `HostClient::new` (this
/// module) AND `openapi::fetch_and_parse` both go through this, so neither can regress
/// to a bare, timeout-less `Client::builder().build()` — which is exactly what let a
/// discovery-advertised (i.e. attacker-influenceable, since it comes from the host
/// verbatim) `service.openapi` URL tarpit the bridge indefinitely or feed it an
/// unbounded redirect chain (see openapi.rs's `fetch_and_parse` doc comment for the
/// matching body-size cap, which this helper can't enforce since that's a per-response,
/// not per-client, concern).
pub(crate) fn http_client() -> reqwest::Result<reqwest::Client> {
    http_client_with_timeout(REQUEST_TIMEOUT)
}

/// `http_client` with an operator-chosen whole-request deadline
/// (`RESTACT_MCP_REQUEST_TIMEOUT_SECS`, M9/D22). Only the host client uses this; the
/// OpenAPI fetch keeps the fixed default, since its body cap and tarpit bound are a
/// separate concern from how long an operator lets a verb run.
pub(crate) fn http_client_with_timeout(timeout: Duration) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .build()
}

/// A host request that outlived the bridge's whole-request deadline. A distinct error
/// type (not just a `reqwest::Error` string) so the tool layer can answer with a TOOL
/// error that says it was a timeout, instead of an opaque protocol error.
#[derive(Debug)]
pub struct RequestTimedOut {
    pub after: Duration,
}

impl std::fmt::Display for RequestTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the host request timed out after {}s (RESTACT_MCP_REQUEST_TIMEOUT_SECS); the \
             host may still be working on it",
            self.after.as_secs()
        )
    }
}

impl std::error::Error for RequestTimedOut {}

/// Extract the caller's own bearer from a Streamable HTTP MCP request, if this request
/// arrived that way at all: rmcp's `StreamableHttpService` injects the raw
/// `http::request::Parts` of the POST that carried this JSON-RPC request into
/// `RequestContext.extensions` (see `.superpowers/sdd/m4-spike-report.md`, the settled
/// M4 spike — not shipped, gitignored) — absent entirely on stdio, where `extensions`
/// never gets this typed entry, so callers degrade to the env-configured bearer with
/// no transport-specific branching of their own.
///
/// Only the `Bearer` scheme is honored: REST:ACT's HTTP surface speaks Bearer only
/// (`docs/http-api.md`), so a `Basic`/`Digest`/other-scheme `Authorization`
/// header is treated as absent rather than forwarded raw — the host would never accept
/// that scheme anyway, and silently mangling it into a "bearer" would be worse than
/// just falling through to the env-configured fallback.
///
/// The scheme token itself (`Bearer`) is matched case-insensitively, per RFC 9110
/// §11.1 ("auth-scheme" is case-insensitive) — a client sending `bearer <token>` or
/// `BEARER <token>` is still honored. The token after the single separating space is
/// extracted verbatim, never case-folded — only the scheme name is case-insensitive,
/// not the credential itself.
pub fn bearer_override(extensions: &rmcp::model::Extensions) -> Option<String> {
    extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.headers.get(http::header::AUTHORIZATION))
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let (scheme, token) = value.split_once(' ')?;
            if scheme.eq_ignore_ascii_case("bearer") {
                Some(token.to_owned())
            } else {
                None
            }
        })
}

#[derive(Clone)]
pub struct HostClient {
    base_url: String,
    bearer: Option<String>,
    client: reqwest::Client,
    timeout: Duration,
}

/// The outcome of invoking a verb: either a (possibly non-2xx-but-still-JSON... no,
/// only 2xx) successful call, or a REST:ACT problem the caller should see. Transport
/// failures (connection refused, DNS, etc.) are not represented here — they bubble as
/// `anyhow::Error` from `invoke` itself, since they mean the bridge couldn't reach the
/// host at all, not that the host answered with an error.
pub enum Invocation {
    Ok {
        // MCP's `CallToolResult` has no notion of an HTTP status, so `call_tool`
        // doesn't read this today — kept for tests and for a future annotation (e.g.
        // surfacing 202-Accepted once M4/async support lands) rather than dropped.
        #[allow(dead_code)]
        status: u16,
        body: Value,
        // True iff the raw response bytes actually parsed as JSON; false when `body`
        // is the synthesized `$raw` fallback below. `invoke`'s callers (`call_tool`)
        // ignore this via `..` — it exists for `read_object`'s callers (`resources`),
        // which need to know whether the object read genuinely produced JSON before
        // deciding the MCP resource content's `mime_type`.
        is_json: bool,
        /// The response's `ETag` header, verbatim (quotes included), when the host sent one.
        /// `get_verb` returns it so an agent can pass it back as `if_match` (ADR-0108 D8).
        etag: Option<String>,
    },
    Problem(Problem),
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

    /// `new` with an explicit whole-request deadline (`RESTACT_MCP_REQUEST_TIMEOUT_SECS`).
    pub fn with_timeout(
        url: &str,
        bearer: Option<String>,
        timeout: Duration,
    ) -> anyhow::Result<HostClient> {
        let client = http_client_with_timeout(timeout)?;
        Ok(HostClient {
            base_url: url.trim_end_matches('/').to_string(),
            bearer,
            client,
            timeout,
        })
    }

    /// `GET {base}/.well-known/restact` — the discovery manifest this bridge builds
    /// its whole tool catalog from (see CLAUDE.md's MCP↔REST:ACT mapping). Every
    /// caller (production and test) goes through `with_bearer`/`HostCall` (see
    /// `with_bearer` below) — this method (and its siblings below: `invoke`,
    /// `read_object`, `list_objects`, `put_code`, `post_module`, `delete_code`) is
    /// `HostCall`'s own private implementation, taking the already-resolved bearer
    /// directly rather than reading `self.bearer`.
    async fn discover(&self, bearer: Option<&str>) -> anyhow::Result<DiscoveryDoc> {
        let url = format!("{}/.well-known/restact", self.base_url);
        let mut request = self.client.get(&url);
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|err| self.classify(err))?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|err| self.classify(err))?;
        if !status.is_success() {
            // Truncated to the same limit `problem::Problem::synthesize` uses for a
            // non-problem+json error body — a misbehaving/non-conformant host
            // returning a huge error page (some proxy's default 500 HTML, say)
            // shouldn't get relayed whole into this `anyhow::Error`'s message.
            let body: String = String::from_utf8_lossy(&bytes)
                .chars()
                .take(SYNTHESIZED_DETAIL_LIMIT)
                .collect();
            anyhow::bail!("discovery failed: HTTP {status} body={body}");
        }
        let doc: DiscoveryDoc = serde_json::from_slice(&bytes)?;
        Ok(doc)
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
    /// query string: the MCP resource URI a `read_resource` call carries in IS the
    /// object's real URL (see `resources::parse_uri`), so whatever followed `/v1/` in
    /// that URI is exactly what the host should see — the bridge never interprets it.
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
        // M9: the host's AIP-160/161 query parameters (`object-query`), percent-encoded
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

    /// The host's base URL, no trailing slash — used to build/parse MCP resource URIs,
    /// which are the object's real URL under this host (see `resources::build_uri`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `PUT {base}/v1/<path>` — the object data-plane write (draft §Addressing;
    /// `docs/http-api.md` "Data plane (the noun)"): an upsert-merge of `value`'s
    /// string-valued fields into the object's existing stored properties (creating the
    /// object if it doesn't exist), honoring per-property write ACL and `final`. Bridges
    /// the `put_object` built-in tool (M7) — sibling to `read_object`'s GET and
    /// `delete_object` below, none of which touch a verb's `:code`/`:policy`/... property
    /// surface the way `put_code`/`post_module`/`delete_code` do.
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
    /// ADR-0030's coupled object-binding modes may cascade this to the object's bound
    /// verbs/shared state, entirely a host-side decision). Bridges the `delete_object`
    /// built-in tool (M7) — see `put_object`'s doc comment for how this differs from
    /// `delete_code`, which removes a VERB's code, not an object's data.
    async fn delete_object(&self, path: &str, ctx: &CallCtx<'_>) -> anyhow::Result<Invocation> {
        crate::route::check_data_url(path)?;
        let url = format!("{}/v1/{path}", self.base_url);
        self.execute(self.client.delete(&url), ctx).await
    }

    /// `PUT {base}/v1/<route>/code` — redeploy an EXISTING route's source (management
    /// surface bridging `deploy_verb`; draft §Addressing + ADR-0010). `Content-Type` is
    /// the source language (`application/wasm`/absent = component, anything else = a
    /// source-language token for a host interpreter tier; an unregistered language
    /// 415s) — verbatim, no client-side validation, since the host is authoritative on
    /// which languages it accepts (see `forge` module doc). Only ever called once
    /// `forge::deploy_impl` has confirmed `route` already exists in fresh discovery;
    /// `route` is interpolated into the path raw, same as `invoke`'s own `/v1/<route>`
    /// (it's a path segment here, not a query value, so `.query()`'s encoding doesn't
    /// apply).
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
    /// contain `:`/`/` (the route) or `/` (media types), so these go through reqwest's
    /// `.query()` — which percent-encodes via `serde_urlencoded` — rather than raw
    /// string interpolation, same posture as `list_objects`'s `pageToken`. The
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
        let url = format!("{}/v1/modules", self.base_url);
        let mut params: Vec<(&str, &str)> =
            vec![("verb", route), ("kind", kind), ("lang", language)];
        if let Some(calls) = calls {
            params.push(("calls", calls));
        }
        if let Some(produces) = produces {
            params.push(("produces", produces));
        }
        let request = self
            .client
            .post(&url)
            .query(&params)
            .header(reqwest::header::CONTENT_TYPE, language)
            .body(source.to_string());
        self.execute(request, ctx).await
    }

    /// `POST {base}/v1/modules?<params>` with an explicit query — the D23 deploy, which
    /// carries every declaration the caller (or a redeploy's rebuilt descriptor) names.
    /// `params` must include `verb`, `kind` and `lang`.
    async fn post_module_params(
        &self,
        params: &[(String, String)],
        language: &str,
        source: &str,
        ctx: &CallCtx<'_>,
    ) -> anyhow::Result<Invocation> {
        let url = format!("{}/v1/modules", self.base_url);
        let request = self
            .client
            .post(&url)
            .query(params)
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
    /// wire with a route the safe builder refuses (DESIGN.md D24) even by skipping its own
    /// tool-level check. A refusal is an error, never an encoding.
    fn verb_url(&self, route: &str, facet: Option<&str>) -> anyhow::Result<String> {
        crate::route::check_route(route)
            .map_err(|why| anyhow::Error::new(crate::route::UnsafeRoute(why)))?;
        Ok(match facet {
            Some(facet) => format!("{}/v1/{route}/{facet}", self.base_url),
            None => format!("{}/v1/{route}", self.base_url),
        })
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
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|err| self.classify(err))? {
            bytes.extend_from_slice(&chunk);
            if status.is_success() && bytes.len() > max_bytes {
                return Ok(CodeReply::TooLarge { etag });
            }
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
    /// the module doc and `bearer_override` above. `bearer` (the caller's own HTTP
    /// `Authorization`, when present) wins over `self.bearer` (the env-resolved
    /// default); `None` falls back to `self.bearer` unchanged, so a stdio caller (which
    /// never has an override) sees bit-for-bit the same behavior as before M4. Zero
    /// cost: just a reference plus a borrowed `Option<&str>`, never a new `reqwest::
    /// Client` or any interior mutability on `self`.
    pub fn with_bearer<'a>(&'a self, bearer: Option<&'a str>) -> HostCall<'a> {
        HostCall {
            host: self,
            bearer: bearer.or(self.bearer.as_deref()),
            options: RequestOptions::default(),
        }
    }

    /// A transport error, with a deadline overrun lifted into the typed
    /// `RequestTimedOut` so the tool layer can report it as a timeout.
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

        let response = request.send().await.map_err(|err| self.classify(err))?;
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
        let bytes = response.bytes().await.map_err(|err| self.classify(err))?;

        if status.is_success() {
            // A 2xx body that isn't JSON is tolerated, not an error (draft doesn't
            // mandate every function/action to `produce` JSON — `produces` may name
            // any media type). Wrap it under `$raw` rather than failing so the caller
            // still gets *something* structured back; `$raw` is namespaced with `$`
            // because REST:ACT reserves that prefix for system fields (ADR-0020), so it
            // can never collide with a real verb output field.
            let parsed: Result<Value, _> = serde_json::from_slice(&bytes);
            let is_json = parsed.is_ok();
            let body = parsed.unwrap_or_else(|_| json!({"$raw": String::from_utf8_lossy(&bytes)}));
            Ok(Invocation::Ok {
                status: status.as_u16(),
                body,
                is_json,
                etag,
            })
        } else {
            Ok(Invocation::Problem(Problem::from_http(
                status.as_u16(),
                content_type.as_deref(),
                &bytes,
            )))
        }
    }
}

/// Per-request header options (M9, DESIGN.md D22): `if_match` -> `If-Match`,
/// `idempotency_key` -> `Idempotency-Key`. Sent on every request a `HostCall` issues
/// except discovery (a conditional or idempotent discovery GET means nothing).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestOptions {
    pub if_match: Option<String>,
    /// `If-None-Match: *` (create-only), only ever on `POST /v1/modules` (ADR-0108 D10).
    pub if_none_match: Option<String>,
    pub idempotency_key: Option<String>,
}

/// The feature token for `If-Match` on the data plane (and, historically, the only one the
/// bridge looked at).
pub const CONDITIONAL_REQUESTS: &str = "conditional-requests";
/// ADR-0109: the feature token for the `?meta=provenance` facet (`get_provenance`); the host
/// always advertises it, and it is never tied to `delegated-tokens`.
pub const OBJECT_PROVENANCE: &str = "object-provenance";
/// ADR-0108 D12: `If-Match` on every verb-management write and `If-None-Match: *` on
/// `POST /v1/modules`.
pub const VERB_CONDITIONAL_REQUESTS: &str = "verb-conditional-requests";
/// ADR-0108 D5: a verb is born owner-only and an owner replacement keeps its policy.
pub const VERB_PRIVATE_DEFAULT: &str = "verb-private-default";
/// ADR-0108 D13: the host accepts verb creation through `POST /v1/modules`.
pub const VERB_REFERENCE_DEPLOYMENT: &str = "verb-reference-deployment";

impl RequestOptions {
    /// `Err(message)` naming the unadvertised feature when an option needs one the host's
    /// `features` lack; an option is never silently dropped. `if_match_tokens` are the tokens
    /// of which ANY one makes `If-Match` honoured on the route the calling tool writes (the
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
/// itself (so callers that only ever hold a `HostCall` — `bridge.rs`, `forge.rs` — read
/// no differently than if they held the `HostClient` directly), but every call uses
/// this view's resolved `bearer` instead of `HostClient`'s own configured one.
pub struct HostCall<'a> {
    host: &'a HostClient,
    bearer: Option<&'a str>,
    options: RequestOptions,
}

/// What a private `HostClient` method needs per request: the resolved bearer plus the
/// caller's request options. Borrowed from the `HostCall` that issued it.
struct CallCtx<'a> {
    bearer: Option<&'a str>,
    options: &'a RequestOptions,
}

impl<'a> HostCall<'a> {
    /// Attach request options to every request this view sends (except discovery).
    pub fn with_options(mut self, options: RequestOptions) -> HostCall<'a> {
        self.options = options;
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
        }
    }
}

impl HostCall<'_> {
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

    /// `list_objects` with the M9 `filter`/`read_mask` query parameters and the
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
            .list_objects(page_size, page_token, filter, read_mask, prefix, &self.ctx())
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

    /// A request to a registrations/operations path (M9 task 5, D27); see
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
    /// (the host stores a non-JSON body as a content-addressed blob; M9 task 4). `path` goes
    /// through `check_blob_path` before anything is sent; a non-2xx reply is
    /// `Invocation::Problem` (the host's own 413 included).
    pub async fn put_blob(
        &self,
        path: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> anyhow::Result<Invocation> {
        crate::route::check_blob_path(path)?;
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
    /// Unbounded; the tools use `get_blob_bounded`.
    #[allow(dead_code)]
    pub async fn get_blob(&self, path: &str) -> anyhow::Result<BlobFetch> {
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
        crate::route::check_blob_path(path)?;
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
        if status.is_success()
            && response
                .content_length()
                .is_some_and(|len| len > max_bytes as u64)
        {
            return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| self.host.classify(err))?
        {
            // A problem body is small by contract; the cap guards the success body.
            if status.is_success() && bytes.len() + chunk.len() > max_bytes {
                return Err(anyhow::Error::new(BlobTooLarge { max_bytes }));
            }
            bytes.extend_from_slice(&chunk);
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

// Hand-rolled mock HTTP server (per M0-A brief: no wiremock), factored into its own
// `pub(crate)` module so `bridge.rs`'s tests can reuse it too — `list_resources`/
// `read_resource` each issue a discovery call followed by a data-plane call, which
// needs the same request-capturing server `host.rs`'s own tests already use, just
// serving more than one canned response in sequence.
#[cfg(test)]
pub(crate) mod mock {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Clone, Debug)]
    pub(crate) struct CapturedRequest {
        pub(crate) method: String,
        pub(crate) path: String,
        headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    impl CapturedRequest {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    /// One-shot mock HTTP server. Accepts exactly one connection, captures the request
    /// head + body, then replies with the given canned status/extra-headers/body.
    /// Returns the base URL to point a `HostClient` at, plus a join handle yielding the
    /// captured request once the response has been written.
    pub(crate) async fn mock_once(
        status: u16,
        extra_headers: &str,
        body: &'static [u8],
    ) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
        let (url, handle) = mock_sequence(vec![(status, extra_headers.to_string(), body)]).await;
        (
            url,
            tokio::spawn(async move { handle.await.unwrap().remove(0) }),
        )
    }

    /// Serves `responses` in order over that many sequential connections (each still
    /// sent with `connection: close`, so `reqwest` opens a fresh connection per request
    /// rather than reusing a keep-alive socket) — for tests exercising a
    /// discover-then-call sequence, e.g. `list_resources`/`read_resource`, which fetch
    /// discovery before ever making their data-plane call.
    pub(crate) async fn mock_sequence(
        responses: Vec<(u16, String, &'static [u8])>,
    ) -> (String, tokio::task::JoinHandle<Vec<CapturedRequest>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut captured = Vec::with_capacity(responses.len());
            for (status, extra_headers, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                captured.push(read_request(&mut socket).await);

                let response = format!(
                    "HTTP/1.1 {status} status\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(body).await.unwrap();
                socket.flush().await.unwrap();
            }
            captured
        });
        (format!("http://{addr}"), handle)
    }

    /// A canned reply: status, extra header lines (each ending `\r\n`), body.
    pub(crate) type Reply = (u16, String, Vec<u8>);

    /// A JSON reply with `content-type: application/json`.
    pub(crate) fn json_reply(status: u16, body: &serde_json::Value) -> Reply {
        (
            status,
            "content-type: application/json\r\n".to_string(),
            body.to_string().into_bytes(),
        )
    }

    /// A `problem+json` reply.
    pub(crate) fn problem_reply(status: u16, detail: &str) -> Reply {
        (
            status,
            "content-type: application/problem+json\r\n".to_string(),
            serde_json::json!({"status": status, "detail": detail})
                .to_string()
                .into_bytes(),
        )
    }

    /// A mock host that answers by ROUTE (a handler sees every request and decides), not
    /// by arrival order, and keeps serving until dropped. A regression that sends more,
    /// fewer or different requests than expected therefore fails an assertion on
    /// `requests()` instead of leaving a `JoinHandle` awaited forever.
    pub(crate) struct MockHost {
        pub(crate) url: String,
        captured: std::sync::Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl MockHost {
        pub(crate) fn requests(&self) -> Vec<CapturedRequest> {
            self.captured
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default()
        }
    }

    impl Drop for MockHost {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    pub(crate) async fn mock_router(
        mut handler: impl FnMut(&CapturedRequest) -> Reply + Send + 'static,
    ) -> MockHost {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let request = read_request(&mut socket).await;
                let (status, extra_headers, body) = handler(&request);
                if let Ok(mut guard) = sink.lock() {
                    guard.push(request);
                }
                let head = format!(
                    "HTTP/1.1 {status} status\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.flush().await;
            }
        });
        MockHost {
            url: format!("http://{addr}"),
            captured,
            task,
        }
    }

    /// Await `fut`, failing the test (rather than hanging it) after 15 s. Every M9 test
    /// that awaits a mock goes through this, so a regressed bridge is a crisp red.
    pub(crate) async fn bounded<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(15), fut)
            .await
            .expect("test future did not finish within 15 s (a hang is a failure)")
    }

    /// Read a request head (method/path/headers) off `socket`, then the declared
    /// `Content-Length` bytes of body, if any.
    async fn read_request(socket: &mut TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        let head_end = loop {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before request head completed");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = find_double_crlf(&buf) {
                break pos;
            }
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let headers: Vec<(String, String)> = lines
            .filter(|l| !l.is_empty())
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();

        let content_length: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);

        let mut body = buf[head_end + 4..].to_vec();
        while body.len() < content_length {
            let n = socket.read(&mut chunk).await.unwrap();
            assert!(n > 0, "connection closed before body completed");
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_length);

        CapturedRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn find_double_crlf(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{mock_once, mock_router, problem_reply};
    use super::*;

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
        assert!(captured.path.contains("calls=demo%3Agreet%2Cdemo%3Awave"));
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

    // --- M7: put_object / delete_object (data-plane built-in tools) ------------------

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

    // --- M4: `with_bearer` per-request override --------------------------------------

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

    // --- M4: `bearer_override` extraction (Parts -> bearer) --------------------------

    #[test]
    fn bearer_override_extracts_the_token_from_synthetic_extensions() {
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "Bearer secret-token")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(
            bearer_override(&extensions).as_deref(),
            Some("secret-token")
        );
    }

    #[test]
    fn bearer_override_is_absent_with_no_parts_in_extensions() {
        // The stdio transport's `RequestContext.extensions` never gets a `Parts` entry
        // at all (see the module doc) — this is that case, simulated directly.
        let extensions = rmcp::model::Extensions::new();
        assert_eq!(bearer_override(&extensions), None);
    }

    #[test]
    fn bearer_override_matches_the_bearer_scheme_case_insensitively() {
        // RFC 9110 §11.1: auth-scheme is case-insensitive. The credential itself is
        // extracted verbatim regardless (never case-folded) — only "bearer" here is
        // lowercase to prove the scheme match doesn't require exact-case "Bearer".
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "bearer secret-token")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(
            bearer_override(&extensions).as_deref(),
            Some("secret-token")
        );
    }

    #[test]
    fn bearer_override_ignores_non_bearer_schemes() {
        let request = http::Request::builder()
            .header(http::header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
            .body(())
            .unwrap();
        let (parts, ()) = request.into_parts();
        let mut extensions = rmcp::model::Extensions::new();
        extensions.insert(parts);

        assert_eq!(bearer_override(&extensions), None);
    }

    // --- M4 review finding: per-host bearer resolution reaching the wire -------------
    //
    // Everything above this point proves each piece in isolation: `config.rs`'s own
    // tests assert `HostConfig.bearer` struct fields (never touch HTTP), and
    // `with_bearer_*` above proves ONE client's per-request override beats ITS OWN
    // configured bearer. Neither proves the thing `main.rs` actually does across
    // MULTIPLE hosts: build one `HostClient` per `config.hosts` entry from that
    // entry's own resolved `bearer`. The implementer's self-review caught main.rs
    // originally wiring the single raw `config.bearer` (global) into every host's
    // client instead of each `host_config.bearer` (the resolved per-host value) — a
    // regression none of the existing tests would have caught, since none of them
    // build more than one `HostClient` from a parsed multi-host `Config` and compare
    // what actually lands in each one's `Authorization` header.
    //
    // This test closes that gap: it runs the real `config::from_vars` parsing path
    // (not hand-built `HostConfig` literals) over a `RESTACT_MCP_HOSTS` env with a
    // per-host override for one host and a global fallback for the other, builds a
    // `HostClient` per entry exactly as `main.rs`'s loop does
    // (`HostClient::new(&host_config.url, host_config.bearer.clone())`), fires one
    // call from each client at its own captured mock, and asserts the wire
    // `authorization` headers differ accordingly.
    #[tokio::test]
    async fn main_wiring_gives_each_host_client_its_own_resolved_bearer_on_the_wire() {
        let get = |key: &str| -> Option<String> {
            match key {
                "RESTACT_MCP_HOSTS" => Some("alpha=http://a:8080,beta=http://b:8080".to_string()),
                "RESTACT_MCP_BEARER_ALPHA" => Some("alpha-token".to_string()),
                "RESTACT_MCP_BEARER" => Some("global-token".to_string()),
                _ => None,
            }
        };
        let config = crate::config::Config::from_vars(&get).unwrap();
        assert_eq!(config.hosts.len(), 2, "test fixture assumes alpha + beta");

        let (alpha_url, alpha_handle) =
            mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let (beta_url, beta_handle) =
            mock_once(200, "content-type: application/json\r\n", b"{}").await;

        // Same construction as `main.rs`'s `for host_config in &config.hosts` loop:
        // one `HostClient` per entry, built from THAT entry's own `.bearer`, not from
        // `config.bearer` (the raw global value) uniformly — that uniform-global
        // wiring is exactly the regression this test exists to catch. See this
        // module's `mock` doc comment for why each host gets its own one-shot
        // listener rather than sharing one.
        let mut clients = Vec::with_capacity(config.hosts.len());
        for host_config in &config.hosts {
            let url = match host_config.name.as_str() {
                "alpha" => &alpha_url,
                "beta" => &beta_url,
                other => panic!("unexpected host name '{other}' in test fixture"),
            };
            clients.push(HostClient::new(url, host_config.bearer.clone()).unwrap());
        }

        for client in &clients {
            client
                .with_bearer(None)
                .invoke("docs:summarize", VerbKind::Function, None)
                .await
                .unwrap();
        }

        let alpha_captured = alpha_handle.await.unwrap();
        let beta_captured = beta_handle.await.unwrap();
        // Discriminating assertion: if `main.rs` (or this test's setup) instead built
        // every client from the raw global bearer, alpha's captured header would read
        // `Bearer global-token` here too and this assertion would fail. (Verified by
        // temporarily changing the loop above to
        // `HostClient::new(url, config.bearer.clone())` — the global field, not
        // `host_config.bearer` — which fails this exact assertion with
        // `Some("Bearer global-token") != Some("Bearer alpha-token")`; see the fix
        // commit's report for the captured failing run.)
        assert_eq!(
            alpha_captured.header("authorization"),
            Some("Bearer alpha-token"),
            "alpha's per-host RESTACT_MCP_BEARER_ALPHA override must win over the global bearer"
        );
        assert_eq!(
            beta_captured.header("authorization"),
            Some("Bearer global-token"),
            "beta has no per-host override, so it must fall back to the global bearer"
        );
    }

    /// Companion to the above at the anonymous level: no `RESTACT_MCP_BEARER` anywhere
    /// (global or per-host) means the wire request carries no `Authorization` header
    /// at all — same `config::from_vars` → per-host-`HostClient` construction path,
    /// just with nothing configured. Composes trivially off the same real parsing
    /// path, so it's included as the cheap third rung of the resolution order
    /// (per-host override > global fallback > anonymous) rather than left implicit.
    #[tokio::test]
    async fn main_wiring_is_anonymous_when_no_bearer_is_configured_anywhere() {
        let get = |_key: &str| -> Option<String> { None };
        let config = crate::config::Config::from_vars(&get).unwrap();
        assert_eq!(
            config.hosts.len(),
            1,
            "test fixture assumes single default host"
        );

        let (url, handle) = mock_once(200, "content-type: application/json\r\n", b"{}").await;
        let host_config = &config.hosts[0];
        let client = HostClient::new(&url, host_config.bearer.clone()).unwrap();
        client
            .with_bearer(None)
            .invoke("docs:summarize", VerbKind::Function, None)
            .await
            .unwrap();

        let captured = handle.await.unwrap();
        assert_eq!(captured.header("authorization"), None);
    }

    // --- M9: request options (If-Match / Idempotency-Key) ------------------------------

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
    /// Review M2: `verb_url` is the last line of defence. A caller that skipped its own
    /// check still cannot put an unsafe route on the wire, on any verb call.
    #[tokio::test]
    async fn every_verb_call_refuses_an_unsafe_route_before_sending_anything() {
        let mock =
            crate::host::mock::mock_router(|_| crate::host::mock::json_reply(200, &json!({})))
                .await;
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

    // --- M9 task 4: put_blob / get_blob host calls (D26) ------------------------------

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
}
