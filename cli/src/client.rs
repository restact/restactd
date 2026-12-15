//! The CLI's HTTP layer: one client that never follows a redirect, caps every body while it is
//! being read, and maps every failure to a [`CliError`] with the documented exit code.
//!
//! This is separate from `restact::host::HostClient`, which reads bodies to a per-call cap and follows
//! redirects only on a discovery request that carries no bearer. Redirects stay off here so a
//! bearer can never reach a second origin (cli.md 3.3).

use restact::exit;
use restact::output::{sanitize_line, sanitize_text};
use restact::problem::Problem;
use serde_json::{json, Value};
use std::time::Duration;

/// A failed command: the exit code, what to tell the user, and the server's answer when there was one.
#[derive(Debug)]
pub struct CliError {
    pub exit: u8,
    pub status: Option<u16>,
    pub problem: Option<Value>,
    pub message: String,
    /// The command already wrote this failure to stdout (`events tail --json` ends its stream
    /// with one error line), so `main` prints nothing more in `--json` mode.
    pub reported: bool,
    /// The content type and body of a non-2xx answer, for a caller that decides whose error it is.
    pub answer: Option<(Option<String>, Vec<u8>)>,
}

/// The one-line error for a problem answer. The title is one line; the detail may span lines but
/// is cleaned of bidi and format characters, as every server-supplied string is.
pub fn problem_message(problem: &Problem) -> String {
    let head = problem
        .restact_code
        .as_deref()
        .or(problem.title.as_deref())
        .unwrap_or("unknown");
    format!(
        "{} (HTTP {}): {}",
        sanitize_line(head),
        problem.status.unwrap_or(0),
        sanitize_text(problem.detail.as_deref().unwrap_or(""))
    )
}

impl CliError {
    pub fn new(exit: u8, message: impl Into<String>) -> CliError {
        CliError {
            exit,
            status: None,
            problem: None,
            message: message.into(),
            reported: false,
            answer: None,
        }
    }

    pub fn usage(message: impl Into<String>) -> CliError {
        CliError::new(exit::USAGE, message)
    }

    pub fn transport(message: impl Into<String>) -> CliError {
        CliError::new(exit::TRANSPORT, message)
    }

    /// The `{"error": {...}}` document `--json` prints.
    pub fn envelope(&self) -> Value {
        let mut e = serde_json::Map::new();
        e.insert("exit".into(), json!(self.exit));
        if let Some(s) = self.status {
            e.insert("status".into(), json!(s));
        }
        if let Some(p) = &self.problem {
            e.insert("problem".into(), p.clone());
        }
        e.insert("message".into(), json!(self.message));
        json!({ "error": Value::Object(e) })
    }
}

/// The failure for a 3xx answer the command does not follow.
pub fn redirect_error(status: u16, location: Option<&str>) -> CliError {
    let to = location
        .map(|l| format!(" to {}", sanitize_line(l)))
        .unwrap_or_default();
    let mut e = CliError::new(
        exit::for_http_status(status),
        format!("the server answered {status} and redirects{to}; restact does not follow redirects"),
    );
    e.status = Some(status);
    e
}

impl From<anyhow::Error> for CliError {
    fn from(e: anyhow::Error) -> CliError {
        CliError::usage(format!("{e:#}"))
    }
}

/// A 2xx reply with its body read in full (within the cap).
pub struct Reply {
    pub status: u16,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub location: Option<String>,
    pub warnings: Vec<restact::warning::AccessorReadBoundary>,
    /// The `Restact-Write-Scope` the host says it applied.
    pub write_scope: Option<String>,
    pub body: Vec<u8>,
}

/// What a request carries besides its method and path.
#[derive(Default)]
pub struct Opts {
    pub headers: Vec<(&'static str, String)>,
    /// Caller-named headers (`call --header`), applied after the fixed ones.
    pub extra_headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// Hand back a 302 or 303 that carries a `Location` as a reply, so the caller can decide
    /// whether the verb that sent it may redirect (an HTTP verb's reply, else an error).
    pub redirect_ok: bool,
}

pub struct Client {
    http: reqwest::Client,
    /// The same client with no total timeout, for a stream that is meant to stay open.
    stream_http: reqwest::Client,
    base: String,
    bearer: Option<String>,
    /// A grant context's token source; it replaces `bearer` and renews it once on a 401.
    grant: Option<restact::grant::GrantSession<restact::grant::PlatformStore>>,
    max_bytes: u64,
    verbose: bool,
}

impl From<restact::grant::GrantError> for CliError {
    fn from(e: restact::grant::GrantError) -> CliError {
        CliError::new(e.exit_code(), e.to_string())
    }
}

impl Client {
    pub fn new(
        base: &str,
        bearer: Option<String>,
        timeout: Duration,
        max_bytes: u64,
        verbose: bool,
    ) -> Result<Client, CliError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10).min(timeout))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        // A plain-http target never goes through an ambient proxy, which would see the bearer.
        if restact::host::bypasses_ambient_proxy(base) {
            builder = builder.no_proxy();
        }
        let mut stream_builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10).min(timeout))
            .redirect(reqwest::redirect::Policy::none());
        if restact::host::bypasses_ambient_proxy(base) {
            stream_builder = stream_builder.no_proxy();
        }
        let https = !restact::host::bypasses_ambient_proxy(base);
        let build = |b: reqwest::ClientBuilder| {
            restact::host::build_client(b, https).map_err(|e| CliError::usage(format!("{e}")))
        };
        let http = build(builder)?;
        let stream_http = build(stream_builder)?;
        Ok(Client {
            http,
            stream_http,
            base: base.trim_end_matches('/').to_string(),
            bearer,
            grant: None,
            max_bytes,
            verbose,
        })
    }

    /// Send the grant's exchanged token instead of a stored one.
    pub fn with_grant(
        mut self,
        grant: restact::grant::GrantSession<restact::grant::PlatformStore>,
    ) -> Client {
        self.grant = Some(grant);
        self
    }

    /// The bearer for the next request: the grant's cached token (exchanged when none is held or
    /// it is nearly spent), else the stored or environment token.
    async fn current_bearer(&self) -> Result<Option<String>, CliError> {
        match &self.grant {
            Some(g) => Ok(Some(g.token().await?.value.expose().to_string())),
            None => Ok(self.bearer.clone()),
        }
    }

    /// A new token after a 401. The caller retries once and a second 401 is final.
    async fn renewed_bearer(&self, e: &CliError) -> Option<Result<String, CliError>> {
        let g = self.grant.as_ref().filter(|_| e.status == Some(401))?;
        Some(
            g.refresh()
                .await
                .map(|t| t.value.expose().to_string())
                .map_err(CliError::from),
        )
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// `GET {base}{path}`. A 2xx comes back as a [`Reply`]; every other outcome is a [`CliError`].
    pub async fn get(&self, path: &str) -> Result<Reply, CliError> {
        self.request("GET", path, Opts::default()).await
    }

    /// `{method} {base}{path}` with the given headers and body. A 2xx comes back as a [`Reply`];
    /// every other outcome is a [`CliError`].
    pub async fn request(&self, method: &str, path: &str, opts: Opts) -> Result<Reply, CliError> {
        let bearer = self.current_bearer().await?;
        match self.send(method, path, &opts, bearer.as_deref()).await {
            Err(e) => match self.renewed_bearer(&e).await {
                Some(fresh) => self.send(method, path, &opts, Some(&fresh?)).await,
                None => Err(e),
            },
            ok => ok,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        opts: &Opts,
        bearer: Option<&str>,
    ) -> Result<Reply, CliError> {
        let url = format!("{}{path}", self.base);
        if self.verbose {
            eprintln!("> {method} {}", restact::output::sanitize(&url));
        }
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|_| CliError::usage("invalid HTTP method"))?;
        let redirect_ok = opts.redirect_ok;
        let mut req = self.http.request(method, &url);
        for (k, v) in &opts.headers {
            req = req.header(*k, v);
        }
        for (k, v) in &opts.extra_headers {
            req = req.header(k.as_str(), v);
        }
        if let Some(b) = &opts.body {
            req = req.body(b.clone());
        }
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.map_err(|e| self.transport_error(&e))?;
        self.finish(resp, redirect_ok).await
    }

    /// `OPTIONS {base}{path}` with NO credential: whether the route is deployed and, from `Allow`,
    /// its kind. A credential is never needed to confirm a route, and a refused one would turn the
    /// probe into an authentication test. Only a transport failure is an error.
    pub async fn route_probe(&self, path: &str) -> Result<restact::host::RouteProbe, CliError> {
        let url = format!("{}{path}", self.base);
        if self.verbose {
            eprintln!("> OPTIONS {}", restact::output::sanitize(&url));
        }
        let resp = self
            .http
            .request(reqwest::Method::OPTIONS, &url)
            .send()
            .await
            .map_err(|e| self.transport_error(&e))?;
        if self.verbose {
            eprintln!("< {}", resp.status().as_u16());
        }
        let allow = resp
            .headers()
            .get_all(reqwest::header::ALLOW)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect::<Vec<_>>()
            .join(",");
        Ok(restact::host::classify_route_probe(resp.status().as_u16(), &allow))
    }

    /// Open a response stream: `GET {base}{path}` with the given headers, no total timeout, and
    /// `idle` as the time allowed to answer. A 2xx whose Content-Type `accept` refuses is
    /// `exit 1` with the body unread and unprinted; every other status maps as in [`Client::request`].
    pub async fn open_stream(
        &self,
        path: &str,
        headers: &[(&'static str, String)],
        idle: Duration,
        accept: impl Fn(&str) -> bool,
        what: &str,
    ) -> Result<reqwest::Response, CliError> {
        let bearer = self.current_bearer().await?;
        match self
            .open_stream_with(path, headers, idle, &accept, what, bearer.as_deref())
            .await
        {
            Err(e) => match self.renewed_bearer(&e).await {
                Some(fresh) => {
                    self.open_stream_with(path, headers, idle, &accept, what, Some(&fresh?))
                        .await
                }
                None => Err(e),
            },
            ok => ok,
        }
    }

    async fn open_stream_with(
        &self,
        path: &str,
        headers: &[(&'static str, String)],
        idle: Duration,
        accept: &dyn Fn(&str) -> bool,
        what: &str,
        bearer: Option<&str>,
    ) -> Result<reqwest::Response, CliError> {
        let url = format!("{}{path}", self.base);
        if self.verbose {
            eprintln!("> GET {}", restact::output::sanitize(&url));
        }
        let mut req = self.stream_http.get(&url);
        for (k, v) in headers {
            req = req.header(*k, v);
        }
        if let Some(t) = bearer {
            req = req.bearer_auth(t);
        }
        let resp = match tokio::time::timeout(idle, req.send()).await {
            Ok(r) => r.map_err(|e| self.transport_error(&e))?,
            Err(_) => {
                return Err(CliError::transport(format!(
                    "cannot reach {}: the request timed out",
                    self.base
                )))
            }
        };
        let status = resp.status().as_u16();
        if (200..300).contains(&status) {
            if self.verbose {
                eprintln!("< {status}");
            }
            let ct = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            if status == 200 && accept(&ct) {
                return Ok(resp);
            }
            let mut e = CliError::new(
                exit::FAILED,
                format!(
                    "the server answered {status} with {}, not {what}",
                    if ct.is_empty() {
                        "no Content-Type".to_string()
                    } else {
                        sanitize_line(&ct)
                    }
                ),
            );
            e.status = Some(status);
            return Err(e);
        }
        // Not a stream: the error path reads a capped body and builds the usual error.
        match tokio::time::timeout(idle, self.finish(resp, false)).await {
            Ok(Err(e)) => Err(e),
            Ok(Ok(_)) => Err(CliError::new(exit::FAILED, "unexpected answer")),
            Err(_) => Err(CliError::transport(format!(
                "cannot reach {}: the request timed out",
                self.base
            ))),
        }
    }

    /// Read the answer to a request: a 2xx is a [`Reply`], anything else the matching [`CliError`].
    async fn finish(&self, mut resp: reqwest::Response, redirect_ok: bool) -> Result<Reply, CliError> {
        let status = resp.status().as_u16();
        if self.verbose {
            eprintln!("< {status}");
        }
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let warnings = restact::warning::parse_restact_warnings(
            resp.headers()
                .get_all("restact-warning")
                .iter()
                .filter_map(|v| v.to_str().ok()),
        );
        let write_scope = resp
            .headers()
            .get("restact-write-scope")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if resp.content_length().is_some_and(|n| n > self.max_bytes) {
            return Err(self.too_large());
        }
        let mut body: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| self.transport_error(&e))? {
            if (body.len() + chunk.len()) as u64 > self.max_bytes {
                return Err(self.too_large());
            }
            body.extend_from_slice(&chunk);
        }
        let located = redirect_ok && matches!(status, 302 | 303) && location.is_some();
        if (200..300).contains(&status) || located {
            return Ok(Reply {
                status,
                content_type,
                etag,
                location,
                warnings,
                write_scope,
                body,
            });
        }
        if (300..400).contains(&status) {
            return Err(redirect_error(status, location.as_deref()));
        }
        let problem = Problem::from_http(status, content_type.as_deref(), &body);
        let message = problem_message(&problem);
        let mut e = CliError::new(exit::for_http_status(status), message);
        e.status = Some(status);
        e.problem = Some(problem.raw);
        e.answer = Some((content_type, body));
        Err(e)
    }

    fn too_large(&self) -> CliError {
        CliError::transport(format!(
            "the response is larger than --max-bytes ({} bytes)",
            self.max_bytes
        ))
    }

    fn transport_error(&self, e: &reqwest::Error) -> CliError {
        let why = if e.is_timeout() {
            "the request timed out"
        } else if e.is_connect() {
            "connection failed"
        } else if e.is_body() || e.is_decode() {
            "the response could not be read"
        } else {
            "the request failed"
        };
        let mut msg = format!("cannot reach {}: {why}", self.base);
        if e.is_connect() && self.base == restact::config::DEFAULT_URL {
            msg.push_str("; no server is named, so the default was used. Name one with --url, or run `restact context add NAME --url URL --use`");
        }
        CliError::transport(msg)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod prefixed_base_tests {
    use super::*;
    use restact::testing::mock_router;

    fn client(base: &str) -> Client {
        Client::new(base, None, Duration::from_secs(10), 1 << 20, false).unwrap()
    }

    // A base URL may carry a path prefix: paths are joined to it as text, and a URI reference
    // the server returns (a `statusUrl` in the 202 body) is handed on as received, for the
    // caller to resolve against the URL of the request that returned it.

    #[test]
    fn the_base_keeps_its_path_and_loses_only_trailing_slashes() {
        assert_eq!(client("http://h/restact/").base(), "http://h/restact");
        assert_eq!(client("http://h/restact").base(), "http://h/restact");
        assert_eq!(client("http://h/").base(), "http://h");
    }

    #[tokio::test]
    async fn a_request_goes_to_the_prefixed_path_exactly_once() {
        let host = mock_router(|_| (200, String::new(), b"{}".to_vec())).await;
        let c = client(&format!("{}/restact/", host.url));
        c.get("/v1/a").await.unwrap();
        c.request("POST", "/v1/a:act", Opts::default()).await.unwrap();
        let seen: Vec<String> = host.requests().into_iter().map(|r| r.path).collect();
        assert_eq!(seen, vec!["/restact/v1/a", "/restact/v1/a:act"]);
    }

    #[tokio::test]
    async fn a_202_body_with_a_prefixed_status_url_is_printed_as_received() {
        let body = br#"{"callId":"1","statusUrl":"/restact/operations/1"}"#.to_vec();
        let host = mock_router(move |_| (202, "content-type: application/json\r\n".into(), body.clone())).await;
        let c = client(&format!("{}/restact", host.url));
        let reply = c.request("POST", "/v1/a:act", Opts::default()).await.unwrap();
        assert_eq!(reply.status, 202);
        let v: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(v["statusUrl"], "/restact/operations/1");
        assert_eq!(host.requests().len(), 1, "the client must not follow the status URL itself");
    }
}
