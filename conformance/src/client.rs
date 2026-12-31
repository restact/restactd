//! Minimal blocking HTTP client over `ureq` for the conformance runner. 4xx/5xx
//! responses are returned as a normal `Resp`, not an error (the suite asserts on
//! error statuses).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport};

/// Marks a check error as "this server cannot run the check", not "the server failed it".
pub const UNAVAILABLE: &str = "unavailable: ";

/// Routes the fixture setup deploys. With setup skipped (a fixture was unavailable) they do not
/// exist, so a request to one cannot say anything about the server.
pub const SETUP_ROUTES: &[&str] = &[
    "conf:run",
    "conf:other",
    "conf:loop",
    "conf:wc",
    "conf:tmp",
    "conf:htmlfn",
    "conf:greet",
    "conf:slow",
    "conf:fan",
    "conf:c0",
    "conf:c1",
    "conf:c2",
    "conf:c3",
    "conf:c4",
    "conf:c5",
    "conf:c6",
    "conf:c7",
    "conf:c8",
    "dp-default:carry",
    ":rootping",
];

/// The server advertises a coupled objectBinding (`strict`): a deploy needs the object its route
/// hangs from to exist first.
pub static COUPLED_BINDING: AtomicBool = AtomicBool::new(false);

/// The server advertises a coupled binding mode.
pub fn coupled() -> bool {
    COUPLED_BINDING.load(Ordering::Relaxed)
}

/// `{` and `}` as a route is written in a URL (`%7B`, `%7D`, either case), restored; nothing else is decoded.
fn unbrace(s: &str) -> String {
    s.replace("%7B", "{").replace("%7b", "{").replace("%7D", "}").replace("%7d", "}")
}

/// While set (a coupled server, and a check that is not itself about object binding), every deploy is preceded by the
/// creation of the object its route hangs from, as the deploying principal. The checks that assert the binding
/// refusals clear it, because the absent object is what they measure.
pub static ANCHOR_DEPLOYS: AtomicBool = AtomicBool::new(false);

/// The object a deploy request anchors to, from `POST /act/modules?verb=<route>` or `PUT /act/<route>/code`; `None` for any
/// other request, an unbound route, or one that starts with a wildcard (a coupled server refuses that one outright).
fn deploy_anchor(method: &str, path: &str) -> Option<String> {
    let route = if method.eq_ignore_ascii_case("POST") {
        let query = path.strip_prefix("/act/modules?")?;
        unbrace(query.split('&').find_map(|kv| kv.strip_prefix("verb="))?)
    } else if method.eq_ignore_ascii_case("PUT") {
        unbrace(path.strip_prefix("/act/")?.strip_suffix("/code")?)
    } else {
        return None;
    };
    anchor_path(&route)
}

/// The deepest concrete ancestor of a verb route: its literal segments before the first `{...}` one, with the `:verb`
/// name dropped (the host's `registry::concrete_ancestor`).
pub fn anchor_path(route: &str) -> Option<String> {
    let (obj, _verb) = route.rsplit_once(':')?;
    let segs: Vec<&str> =
        obj.split('/').filter(|s| !s.is_empty()).take_while(|s| !(s.starts_with('{') && s.ends_with('}'))).collect();
    (!segs.is_empty()).then(|| segs.join("/"))
}

pub fn is_setup_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/act/") else { return false };
    if rest.starts_with("conf/") {
        return true;
    }
    SETUP_ROUTES.iter().any(|r| {
        rest.strip_prefix(r).is_some_and(|t| {
            t.is_empty() || !t.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        })
    })
}

/// Joins `path` to `base` as text, so a base with a path prefix keeps it; a trailing `/` on the
/// base is dropped so the join never doubles the slash.
pub fn join_base(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

/// Resolves an RFC 3986 reference (a `Location`, a discovery member) against the URL of the
/// request that returned it. An absolute-path reference replaces the whole path, so a server
/// that already carries its prefix in the reference is not prefixed twice.
pub fn resolve_ref(request_url: &str, reference: &str) -> String {
    match url::Url::parse(request_url).and_then(|u| u.join(reference)) {
        Ok(u) => u.to_string(),
        Err(_) => reference.to_string(),
    }
}

/// The resource id in a `Location`: the last non-empty path segment of the reference resolved
/// against the request URL, ignoring query, fragment and a trailing slash. `None` when there is
/// no segment to take.
pub fn location_id(request_url: &str, location: &str) -> Option<String> {
    let u = url::Url::parse(&resolve_ref(request_url, location)).ok()?;
    u.path_segments()?.rfind(|s| !s.is_empty()).map(String::from)
}

/// Whether `target` lies under `base`: the same origin and a path equal to the base's prefix or
/// inside it, by whole segments, compared after parsing so dot segments are folded. An encoded
/// slash or backslash is never under the base: common proxies decode them and route elsewhere.
fn is_under_base(target: &str, base: &str) -> bool {
    let (Ok(t), Ok(b)) = (url::Url::parse(target), url::Url::parse(base)) else { return false };
    if t.origin() != b.origin() {
        return false;
    }
    let lower = t.path().to_ascii_lowercase();
    if lower.contains("%2f") || lower.contains("%5c") {
        return false;
    }
    let prefix = b.path().trim_end_matches('/');
    prefix.is_empty() || t.path() == prefix || t.path().strip_prefix(prefix).is_some_and(|rest| rest.starts_with('/'))
}

pub struct Client {
    agent: ureq::Agent,
    base: String,
    token: Option<String>,
    setup_skipped: Option<String>,
}

/// One Server-Sent Events frame: the fields of one blank-line-terminated block. `id` is the id of
/// this frame only (a frame without an `id:` line has none; it is not the last id seen).
#[derive(Debug, Clone, PartialEq)]
pub struct SseFrame {
    pub id: Option<String>,
    pub event: String,
    pub data: String,
}

/// `text/event-stream` parser. Feed it bytes as they arrive; it splits lines on LF, CRLF and bare
/// CR, drops a leading byte-order mark, and dispatches a frame at each blank line (a block with no
/// `data` line dispatches nothing). Invalid UTF-8 is an error.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    started: bool,
    id: Option<String>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseFrame>, String> {
        self.buf.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut start = 0;
        let mut i = 0;
        while i < self.buf.len() {
            let b = self.buf[i];
            if b != b'\n' && b != b'\r' {
                i += 1;
                continue;
            }
            // A CR at the end of the buffer may be the first half of CRLF: wait for the next byte.
            if b == b'\r' && i + 1 == self.buf.len() {
                break;
            }
            let line = self.buf[start..i].to_vec();
            i += if b == b'\r' && self.buf[i + 1] == b'\n' { 2 } else { 1 };
            start = i;
            let mut text = String::from_utf8(line).map_err(|_| "the event stream is not valid UTF-8".to_string())?;
            if !self.started {
                self.started = true;
                if let Some(rest) = text.strip_prefix('\u{feff}') {
                    text = rest.to_string();
                }
            }
            if let Some(f) = self.feed_line(&text) {
                frames.push(f);
            }
        }
        self.buf.drain(..start);
        Ok(frames)
    }

    fn feed_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            let (id, event, data) = (self.id.take(), self.event.take(), std::mem::take(&mut self.data));
            if data.is_empty() {
                return None;
            }
            let event = event.filter(|e| !e.is_empty()).unwrap_or_else(|| "message".to_string());
            return Some(SseFrame { id, event, data: data.join("\n") });
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "id" => self.id = Some(value.to_string()),
            "event" => self.event = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {}
        }
        None
    }
}

/// Lets the client read an early final response. A server may answer and close before it has read the whole
/// request body (RFC 9112, section 9.6), so the client's write of the rest fails with a reset or a broken pipe
/// while the answer is already on the wire. The transport swallows that failure and discards the remaining
/// output; the read that follows returns the response, or the write error when none arrived.
#[derive(Debug)]
struct EarlyResponse;

impl Connector<Box<dyn Transport>> for EarlyResponse {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        _: &ConnectionDetails,
        chained: Option<Box<dyn Transport>>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| Box::new(EarlyResponseTransport { inner, write_error: None }) as Box<dyn Transport>))
    }
}

#[derive(Debug)]
struct EarlyResponseTransport {
    inner: Box<dyn Transport>,
    write_error: Option<String>,
}

impl EarlyResponseTransport {
    /// The write failure as an end-of-file carrying its text: ureq's body reader takes `UnexpectedEof` as the
    /// normal end of a body that runs to connection close, where a broken pipe would drop the body.
    fn write_failure(&self) -> Option<ureq::Error> {
        self.write_error
            .as_ref()
            .map(|why| ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, why.clone())))
    }
}

impl Transport for EarlyResponseTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.write_error.is_some() {
            return Ok(());
        }
        match self.inner.transmit_output(amount, timeout) {
            Err(ureq::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                self.write_error = Some(e.to_string());
                Ok(())
            }
            other => other,
        }
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let got = self.inner.await_input(timeout);
        // Nothing more arrived after the failed write: that failure is the transport error.
        match (&got, self.write_failure()) {
            (Ok(false) | Err(ureq::Error::Io(_)), Some(failed)) => Err(failed),
            _ => got,
        }
    }

    fn is_open(&mut self) -> bool {
        self.write_error.is_none() && self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

pub struct Resp {
    pub status: u16,
    pub etag: Option<String>,
    pub allow: Option<String>,
    pub location: Option<String>,
    pub ctype: Option<String>,
    /// `X-Content-Type-Options` (e.g. `nosniff`) and `Content-Security-Policy`,
    /// for verifying hardening on attacker-controlled `produces` output.
    pub nosniff: Option<String>,
    pub csp: Option<String>,
    /// `Cache-Control` (ADR-0109 D2: every grants response is `no-store`).
    pub cache_control: Option<String>,
    /// Every `Vary` header value, joined with `, `.
    pub vary: Option<String>,
    /// `Restact-Read-Set` and `Restact-Read-Set-Coarse`, as `name: value` pairs joined with `, `
    /// (the core reserves both names for servers advertising `targeted-invalidation`).
    pub read_set: Option<String>,
    pub body: String,
    /// Every response header as `(lowercase name, value)`, one entry per field line, for checks that read fields
    /// the typed members above do not carry.
    pub headers: Vec<(String, String)>,
    /// The raw response body, for payloads that are not UTF-8 (`body` is its lossy UTF-8 decoding).
    pub body_bytes: Vec<u8>,
}

impl Resp {
    /// The values of the header field `name` (compared case-insensitively), one per field line.
    pub fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
    }
}

/// `ureq::Agent::config_builder()` with the `ring` provider named: ureq is built without one (ADR-0133,
/// no aws-lc-rs) and panics on `https` without it. Roots and verification stay at ureq's defaults.
fn agent_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build();
    ureq::Agent::config_builder().tls_config(tls)
}

impl Client {
    pub fn new(base: String, token: Option<String>) -> Self {
        // 4xx/5xx are returned as a normal response, not an error. ureq 3 reads proxy
        // variables by default; ureq 2 never did.
        let config = agent_config()
            .http_status_as_error(false)
            // A redirect is handed back as sent: checks judge the status and Location a server answered with.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(30)))
            .build();
        let connector = DefaultConnector::new().chain(EarlyResponse);
        let agent = ureq::Agent::with_parts(config, connector, DefaultResolver::default());
        Self { agent, base, token, setup_skipped: None }
    }

    /// Record that fixture setup was skipped, naming why; later requests to a route that setup
    /// would have deployed answer `UNAVAILABLE` so the check SKIPs instead of failing.
    pub fn with_setup_skipped(mut self, why: String) -> Client {
        self.setup_skipped = Some(why);
        self
    }

    /// Whether requests carry a bearer token (a reader distinct from the anonymous caller).
    pub fn has_credential(&self) -> bool {
        self.token.is_some()
    }

    /// A clone of this client with NO bearer token — for asserting the anonymous
    /// case. The default conformance client may be authenticated (M3: a host with
    /// auth configured refuses anonymous mutations, so the fixture-deploying client
    /// authenticates), in which case it would otherwise carry its token on every
    /// request and mask the anonymous denial.
    pub fn anonymous(&self) -> Client {
        Client { setup_skipped: self.setup_skipped.clone(), ..Client::new(self.base.clone(), None) }
    }

    /// A clone of this client with its own connection pool and the same base, token and
    /// setup state. Concurrent writers that must each open a connection of their own (a race
    /// over a shared keep-alive connection serializes on it) take one each.
    pub fn fresh(&self) -> Client {
        Client { setup_skipped: self.setup_skipped.clone(), ..Client::new(self.base.clone(), self.token.clone()) }
    }

    /// The request builder `send` and `sse_frames` share: URL (a path or an absolute URL), bearer
    /// token, and the extra headers with `set` semantics.
    fn request(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> ureq::http::request::Builder {
        let url = if path.starts_with("http") { path.to_string() } else { join_base(&self.base, path) };
        let mut req = ureq::http::Request::builder().method(method).uri(url.as_str());
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let mut seen: Vec<&str> = Vec::new();
        for (k, v) in headers {
            // `set` semantics against what the client itself added (the bearer); a name the caller lists more
            // than once is sent on that many field lines.
            if !seen.iter().any(|s| s.eq_ignore_ascii_case(k)) {
                if let Some(h) = req.headers_mut() {
                    h.remove(*k);
                }
                seen.push(k);
            }
            req = req.header(*k, *v);
        }
        req
    }

    /// The base URL this client was built with, without a trailing slash.
    pub fn base(&self) -> &str {
        &self.base
    }

    /// The id of the resource a `Location` names, resolved against the request made to `from_path`.
    pub fn location_id(&self, location: &str, from_path: &str) -> Option<String> {
        location_id(&join_base(&self.base, from_path), location)
    }

    /// Send to `reference` (a `Location` or a discovery member) resolved against the URL of the
    /// request made to `from_path`, so a prefixed base is not applied to it a second time.
    pub fn send_ref(
        &self,
        method: &str,
        reference: &str,
        from_path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Resp, String> {
        let from = if from_path.starts_with("http") { from_path.to_string() } else { join_base(&self.base, from_path) };
        let target = resolve_ref(&from, reference);
        // A reference outside the base URL (another origin, or another application on this one)
        // carries no credentials: neither the client's token nor an explicit authorization header,
        // or a hostile server could harvest them with a `Location`.
        if !is_under_base(&target, &self.base) {
            let kept: Vec<(&str, &str)> =
                headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("authorization")).copied().collect();
            return self.anonymous().send(method, &target, &kept, body);
        }
        self.send(method, &target, headers, body)
    }

    /// Send a request. `path` is either a path (`/act/x`) or an absolute URL; follow a reference
    /// the server returned with `send_ref`, not this.
    pub fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Resp, String> {
        // `GET` content is only a MAY for a server, so no check sends a function's input that way.
        if method.eq_ignore_ascii_case("GET") && body.is_some_and(|b| !b.is_empty()) {
            return Err(format!("{method} {path}: a GET with content; send a function's input in ?input="));
        }
        self.send_any(method, path, headers, body)
    }

    /// Like `send`, for the checks that send `?input=` and content together on purpose. A server may refuse
    /// content alone before the verb runs, so that is an error here.
    pub fn send_get_content(&self, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Resp, String> {
        if !path.contains("?input=") {
            return Err(format!("GET {path}: content alone; send a function's input in ?input="));
        }
        self.send_any("GET", path, headers, Some(body))
    }

    fn send_any(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Resp, String> {
        if let Some(why) = self.setup_skipped.as_deref().filter(|_| is_setup_route(path)) {
            return Err(format!("{UNAVAILABLE}{why}"));
        }
        if ANCHOR_DEPLOYS.load(Ordering::Relaxed) {
            if let Some(obj) = deploy_anchor(method, path) {
                // As the deployer, and best effort: a refusal here (an object another principal owns, an anonymous
                // caller) is left for the deploy itself to answer. The PUT follows a 404 only and is create-only,
                // so stored data is never overwritten, even by a server whose read lags its write.
                let auth: Vec<(&str, &str)> =
                    headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("authorization")).copied().collect();
                let path = format!("/act/{obj}");
                match self.send_any("GET", &path, &auth, None) {
                    Ok(g) if g.status == 404 => {
                        let mut put = auth;
                        put.push(("content-type", "application/json"));
                        put.push(("if-none-match", "*"));
                        match self.send_any("PUT", &path, &put, Some(b"{}")) {
                            Ok(p) if (200..300).contains(&p.status) || p.status == 412 => {}
                            Ok(p) => eprintln!("note: creating the anchor {path} answered {}", p.status),
                            Err(e) => eprintln!("note: creating the anchor {path} failed: {e}"),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("note: reading the anchor {path} failed: {e}"),
                }
            }
        }
        let req = self.request(method, path, headers);
        // `None` runs as `()`, an empty chunked body on a method that takes one; `Some`, even empty, keeps its content-length.
        let sent = match body {
            Some(b) => req.body(b).map(|r| self.agent.run(r)),
            None => req.body(()).map(|r| self.agent.run(r)),
        };
        let mut resp = match sent {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(format!("transport: {e}")),
            Err(e) => return Err(format!("transport: {e}")),
        };
        let status = resp.status().as_u16();
        let hdr = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(String::from);
        let etag = hdr("etag");
        let allow = hdr("allow");
        let location = hdr("location");
        let ctype = hdr("content-type");
        let nosniff = hdr("x-content-type-options");
        let csp = hdr("content-security-policy");
        let cache_control = hdr("cache-control");
        let vary_values: Vec<&str> = resp.headers().get_all("vary").iter().filter_map(|v| v.to_str().ok()).collect();
        let vary = if vary_values.is_empty() { None } else { Some(vary_values.join(", ")) };
        let rs: Vec<String> = ["restact-read-set", "restact-read-set-coarse"]
            .iter()
            .filter(|n| resp.headers().contains_key(**n))
            .map(|n| format!("{n}: {}", String::from_utf8_lossy(resp.headers()[*n].as_bytes())))
            .collect();
        let read_set = if rs.is_empty() { None } else { Some(rs.join(", ")) };
        let headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
            .collect();
        let body_bytes = resp
            .body_mut()
            .read_to_vec()
            .map_err(|e| format!("transport: the body of the {status} answer could not be read: {e}"))?;
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        Ok(Resp {
            status,
            etag,
            allow,
            location,
            ctype,
            nosniff,
            csp,
            cache_control,
            vary,
            read_set,
            body,
            headers,
            body_bytes,
        })
    }
}

impl Client {
    /// Open `path` as an event stream and return the frames read, in order. `on_open` runs once
    /// the server has answered 200, before any frame is read. Reading ends when `stop` (called
    /// with every frame so far, after each new one) returns true, when the server closes the
    /// stream, or when `deadline` passes; running out of time is not an error, so the caller
    /// asserts on what arrived. A non-200 answer and invalid UTF-8 are errors.
    pub fn sse_frames(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        deadline: Duration,
        on_open: impl FnOnce(),
        stop: impl Fn(&[SseFrame]) -> bool,
    ) -> Result<Vec<SseFrame>, String> {
        use std::io::Read;
        let agent: ureq::Agent =
            agent_config().http_status_as_error(false).proxy(None).timeout_global(Some(deadline)).build().into();
        let mut all = vec![("accept", "text/event-stream")];
        all.extend_from_slice(headers);
        let req = self.request("GET", path, &all).body(()).map_err(|e| format!("transport: {e}"))?;
        let mut resp = agent.run(req).map_err(|e| format!("transport: {e}"))?;
        if resp.status().as_u16() != 200 {
            let status = resp.status().as_u16();
            return Err(match resp.body_mut().read_to_string() {
                Ok(body) => format!("event stream answered {status}; body={body}"),
                Err(e) => format!("event stream answered {status}; its body could not be read: {e}"),
            });
        }
        on_open();
        let mut reader = resp.body_mut().as_reader();
        let mut parser = SseParser::default();
        let mut frames = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break, // closed, or the deadline cut the read
                Ok(n) => n,
            };
            for f in parser.feed(&chunk[..n])? {
                frames.push(f);
                if stop(&frames) {
                    return Ok(frames);
                }
            }
        }
        Ok(frames)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<SseFrame> {
        SseParser::default().feed(text.as_bytes()).expect("valid stream")
    }

    #[test]
    fn sse_parser_frames_line_endings_and_errors() {
        let f = parse("id: 7\nevent: ping\ndata: {\"a\":1}\n\n: keepalive\n\ndata: x\ndata: y\n\n");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0], SseFrame { id: Some("7".into()), event: "ping".into(), data: "{\"a\":1}".into() });
        assert_eq!(f[1], SseFrame { id: None, event: "message".into(), data: "x\ny".into() });

        assert!(parse("event: ping\n\n").is_empty(), "block without data is dropped");

        let want = SseFrame { id: None, event: "a".into(), data: "b".into() };
        for (label, raw) in [
            ("crlf", "event: a\r\ndata: b\r\n\r\n"),
            ("bare cr", "event: a\rdata: b\r\rid"),
            ("bom", "\u{feff}event: a\ndata: b\n\n"),
        ] {
            assert_eq!(parse(raw), vec![want.clone()], "{label}");
        }

        let mut p = SseParser::default();
        assert!(p.feed(b"event: a\r").unwrap().is_empty());
        assert!(p.feed(b"\ndata: b\r").unwrap().is_empty());
        assert_eq!(p.feed(b"\n\r\n").unwrap().len(), 1);

        assert_eq!(parse("event:\ndata: x\n\n")[0].event, "message");
        assert_eq!(parse("data\n\n"), vec![SseFrame { id: None, event: "message".into(), data: String::new() }]);
        assert!(SseParser::default().feed(b"data: \xff\n\n").is_err(), "invalid utf8");
    }

    /// The tests that set the process-wide anchoring flags take this, so they cannot interleave.
    pub static FLAGS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Answers every request with `status` and records `METHOD target`.
    fn recorder(status: u16) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { return };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut line = head.lines().next().unwrap_or("").split_whitespace();
                let (method, target) = (line.next().unwrap_or(""), line.next().unwrap_or(""));
                sink.lock().expect("lock").push(format!("{method} {target}"));
                let reply = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = s.write_all(reply.as_bytes());
            }
        });
        (addr, seen)
    }

    /// A loopback TLS server whose certificate no root vouches for.
    fn untrusted_tls() -> String {
        let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_string()]).expect("certificate");
        // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
            )
            .expect("server config");
        let config = Arc::new(config);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut sock) = conn else { return };
                let Ok(mut tls) = rustls::ServerConnection::new(config.clone()) else { return };
                let _ = tls.complete_io(&mut sock);
            }
        });
        format!("https://127.0.0.1:{port}")
    }

    #[test]
    fn https_request_to_an_untrusted_certificate_is_a_certificate_error() {
        let err = Client::new(untrusted_tls(), None)
            .send("GET", "/.well-known/restact", &[], None)
            .map(|r| r.status)
            .expect_err("send");
        assert!(err.contains("invalid peer certificate"), "{err}");
    }

    #[test]
    fn https_stream_to_an_untrusted_certificate_is_a_certificate_error() {
        let client = Client::new(untrusted_tls(), None);
        let err = client.sse_frames("/act/x", &[], Duration::from_secs(10), || {}, |_| true).expect_err("sse_frames");
        assert!(err.contains("invalid peer certificate"), "{err}");
    }

    #[test]
    fn deploy_anchoring_and_setup_route_matching() {
        let _g = FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let deploy = "/act/modules?verb=conf/%7Bid%7D:item&kind=function";
        ANCHOR_DEPLOYS.store(false, Ordering::Relaxed);
        let (addr, seen) = recorder(404);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(*seen.lock().expect("lock"), vec![format!("POST {deploy}")]);
        ANCHOR_DEPLOYS.store(true, Ordering::Relaxed);
        let (addr, seen) = recorder(404);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["GET /act/conf".to_string(), "PUT /act/conf".to_string(), format!("POST {deploy}")]
        );
        let (addr, seen) = recorder(200);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(*seen.lock().expect("lock"), vec!["GET /act/conf".to_string(), format!("POST {deploy}")]);
        ANCHOR_DEPLOYS.store(false, Ordering::Relaxed);

        let anchor_cases: &[(&str, &str, Option<&str>)] = &[
            ("POST", "/act/modules?verb=conf:run&calls=conf:other", Some("conf")),
            ("POST", "/act/modules?kind=action&verb=conf/%7Bid%7D:item", Some("conf")),
            ("POST", "/act/modules?verb=conf/1/%7Bid%7D:crossa", Some("conf/1")),
            ("POST", "/act/modules?verb=conf/%7Bid%7D/p:crossa", Some("conf")),
            ("PUT", "/act/confdesc:v/code", Some("confdesc")),
            ("PUT", "/act/confhk/%7Bid%7D:onChange/code", Some("confhk")),
            ("POST", "/act/modules?verb=:rootping", None),
            ("POST", "/act/modules?verb=%7Bid%7D:objlead", None),
            ("PUT", "/act/:confrootr/code", None),
            ("GET", "/act/modules?verb=conf:run", None),
            ("PUT", "/act/conf/policy", None),
            ("POST", "/act/conf:run", None),
        ];
        for (method, path, want) in anchor_cases {
            assert_eq!(deploy_anchor(method, path).as_deref(), *want, "{method} {path}");
        }

        for r in SETUP_ROUTES {
            for suffix in ["", "/policy", "/meta", "?x=1"] {
                assert!(is_setup_route(&format!("/act/{r}{suffix}")), "{r}{suffix} must be a setup route");
            }
        }
        assert!(is_setup_route("/act/conf/%7Bid%7D:item"));
        for r in ["conf:keep", "conf:c10", "conf:runner", "conf:born"] {
            assert!(!is_setup_route(&format!("/act/{r}")), "{r} is not deployed by setup");
            assert!(!is_setup_route(&format!("/act/{r}/policy")), "{r}/policy is not deployed by setup");
        }
    }

    #[test]
    fn join_base_resolve_ref_and_location_id() {
        for (base, path, want) in [
            ("http://h/restact", "/act/a", "http://h/restact/act/a"),
            ("http://h", "/act/a", "http://h/act/a"),
            ("http://h/restact", "/.well-known/restact", "http://h/restact/.well-known/restact"),
            ("http://h/restact/", "/act/a", "http://h/restact/act/a"),
            ("http://h/", "/act/a", "http://h/act/a"),
        ] {
            assert_eq!(join_base(base, path), want, "join_base({base:?}, {path:?})");
        }

        for (req, reference, want) in [
            ("http://h/restact/act/a:act", "/restact/operations/1", "http://h/restact/operations/1"),
            ("http://h/act/a:act", "/operations/1", "http://h/operations/1"),
            ("http://h/restact/act/a", "http://other/x/y", "http://other/x/y"),
            ("http://h/restact/act/a:act", "op/1", "http://h/restact/act/op/1"),
            ("http://h/restact/act/a:act?x=1", "../operations/1", "http://h/restact/operations/1"),
            ("http://h/restact/act/a:act?x=1", "./g", "http://h/restact/act/g"),
            ("http://h/restact/act/a:act?x=1", "?y", "http://h/restact/act/a:act?y"),
            ("http://h/restact/act/a:act?x=1", "", "http://h/restact/act/a:act?x=1"),
            ("http://h/restact/act/a:act?x=1", "/restact/./g", "http://h/restact/g"),
            ("http://h/restact/act/a:act?x=1", "g/../h", "http://h/restact/act/h"),
        ] {
            assert_eq!(resolve_ref(req, reference), want, "resolve_ref({req:?}, {reference:?})");
        }

        // RFC 3986 section 5.4, against both a root and a prefixed request URL.
        let table: &[(&str, &str)] = &[
            ("g:h", "g:h"),
            ("g", "/b/c/g"),
            ("./g", "/b/c/g"),
            ("g/", "/b/c/g/"),
            ("/g", "/g"),
            ("//g", "//g"),
            ("?y", "/b/c/d;p?y"),
            ("g?y", "/b/c/g?y"),
            ("#s", "/b/c/d;p?q#s"),
            ("g#s", "/b/c/g#s"),
            ("g?y#s", "/b/c/g?y#s"),
            (";x", "/b/c/;x"),
            ("g;x", "/b/c/g;x"),
            ("g;x?y#s", "/b/c/g;x?y#s"),
            ("", "/b/c/d;p?q"),
            (".", "/b/c/"),
            ("./", "/b/c/"),
            ("..", "/b/"),
            ("../", "/b/"),
            ("../g", "/b/g"),
            ("../..", "/"),
            ("../../", "/"),
            ("../../g", "/g"),
            ("../../../g", "/g"),
            ("../../../../g", "/g"),
            ("/./g", "/g"),
            ("/../g", "/g"),
            ("g.", "/b/c/g."),
            (".g", "/b/c/.g"),
            ("g..", "/b/c/g.."),
            ("..g", "/b/c/..g"),
            ("./../g", "/b/g"),
            ("./g/.", "/b/c/g/"),
            ("g/./h", "/b/c/g/h"),
            ("g/../h", "/b/c/h"),
            ("g;x=1/./y", "/b/c/g;x=1/y"),
            ("g;x=1/../y", "/b/c/y"),
            ("g?y/./x", "/b/c/g?y/./x"),
            ("g?y/../x", "/b/c/g?y/../x"),
            ("g#s/./x", "/b/c/g#s/./x"),
            ("g#s/../x", "/b/c/g#s/../x"),
        ];
        for prefix in ["", "/restact"] {
            let req = format!("http://a{prefix}/b/c/d;p?q");
            for (r, want) in table {
                let got = resolve_ref(&req, r);
                let want = if r.starts_with("g:") {
                    (*want).to_string()
                } else if want.starts_with("//") {
                    format!("http:{want}/")
                } else if r.starts_with('/') {
                    format!("http://a{want}")
                } else {
                    if r.matches("../").count() >= 3 {
                        continue;
                    }
                    format!("http://a{prefix}{want}")
                };
                assert_eq!(got, want, "{r:?} against {req}");
            }
        }

        let req = "http://h/restact/act/conf:run";
        for (reference, want) in [
            ("/restact/operations/7/", Some("7")),
            ("/restact/operations/7?x=1#f", Some("7")),
            ("http://h/restact/operations/7", Some("7")),
            ("../operations/7", Some("7")),
            ("http://h/", None),
            ("//", None),
        ] {
            assert_eq!(location_id(req, reference).as_deref(), want, "location_id({reference:?})");
        }
    }

    /// A one-connection-per-request stub that records each request target and answers 202 with
    /// `Location` for a POST and 200 otherwise.
    fn stub(location: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut s) = conn else { return };
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let mut line = head.lines().next().unwrap_or("").split_whitespace();
                let method = line.next().unwrap_or("").to_string();
                let target = line.next().unwrap_or("").to_string();
                sink.lock().expect("lock").push(target);
                let reply = if method == "POST" {
                    format!("HTTP/1.1 202 A\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
                };
                let _ = s.write_all(reply.as_bytes());
            }
        });
        (addr, seen)
    }

    #[test]
    fn prefixed_base_trailing_slash_and_async_location_follow() {
        let (addr, seen) = stub("/restact/operations/1");
        let c = Client::new(format!("http://{addr}/restact/"), None);
        let r = c.send("GET", "/act/a", &[], None).expect("send");
        assert_eq!(r.status, 200);
        assert_eq!(*seen.lock().expect("lock"), vec!["/restact/act/a".to_string()]);

        let (addr, seen) = stub("/restact/operations/1");
        let c = Client::new(format!("http://{addr}/restact"), None);
        let r = c.send("POST", "/act/a:act", &[], Some(b"{}")).expect("send");
        assert_eq!(r.status, 202);
        let loc = r.location.expect("the stub sent a Location");
        let r2 = c.send_ref("GET", &loc, "/act/a:act", &[], None).expect("follow");
        assert_eq!(r2.status, 200);
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["/restact/act/a:act".to_string(), "/restact/operations/1".to_string()]
        );
    }

    /// A server that answers every request on every connection, recording each request head.
    fn recording_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let heads = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = heads.clone();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                let sink = sink.clone();
                std::thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    let n = s.read(&mut buf).unwrap_or(0);
                    sink.lock().expect("lock").push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                });
            }
        });
        (format!("http://{addr}"), heads)
    }

    #[test]
    fn reference_credential_scoping_across_origin_and_prefix() {
        // Off-origin reference carries no authorization header.
        let (other_origin, other_heads) = recording_server();
        let off = Client::new("http://127.0.0.1:1/restact".into(), Some("secret-token".into()));
        let r = off
            .send_ref(
                "GET",
                &format!("{other_origin}/x"),
                "/act/a",
                &[("Authorization", "Bearer alice"), ("x-keep", "1")],
                None,
            )
            .expect("send");
        assert_eq!(r.status, 200);
        let head = &other_heads.lock().expect("lock")[0];
        assert!(head.starts_with("get /x "), "{head}");
        assert!(!head.contains("authorization") && !head.contains("secret-token") && !head.contains("alice"), "{head}");
        assert!(head.contains("x-keep: 1"), "{head}");

        // Same-origin under base prefix keeps credentials.
        let (origin, heads) = recording_server();
        let c = Client::new(format!("{origin}/restact"), Some("secret-token".into()));
        for reference in ["/restact", "/restact/operations/7", "../operations/7"] {
            let r = c.send_ref("GET", reference, "/act/a:act", &[], None).expect("send");
            assert_eq!(r.status, 200);
        }
        {
            let seen = heads.lock().expect("lock");
            assert_eq!(seen.len(), 3);
            for h in seen.iter() {
                assert!(h.contains("authorization: bearer secret-token"), "{h}");
            }
        }

        // Same-origin outside base prefix strips credentials while preserving other headers.
        let outside_cases = [
            "/other-app/collect",
            "/restactx/operations/7",
            "/restact/../other-app/collect",
            "/restact/%2e%2e/other-app/collect",
            "/",
            "/restact/..%2Fother-app/collect",
            "/restact/..%2fother-app/collect",
            "/restact/%2e%2e%2fother-app/collect",
            "/restact%2F..%2Fother-app/collect",
            "/restact/..%5Cother-app/collect",
        ];
        for reference in outside_cases {
            let before = heads.lock().expect("lock").len();
            let r = c
                .send_ref("GET", reference, "/act/a:act", &[("Authorization", "Bearer alice"), ("x-keep", "1")], None)
                .expect("send");
            assert_eq!(r.status, 200);
            let seen = heads.lock().expect("lock");
            assert_eq!(seen.len(), before + 1, "{reference:?} was requested, so the test is not vacuous");
            let head = &seen[before];
            assert!(
                !head.contains("authorization") && !head.contains("secret-token") && !head.contains("alice"),
                "{reference:?} is outside /restact but carried a credential: {head}"
            );
            assert!(head.contains("x-keep: 1"), "{head}");
        }

        // With no base prefix, same-origin reference keeps credentials.
        let before = heads.lock().expect("lock").len();
        let root = Client::new(origin, Some("secret-token".into()));
        root.send_ref("GET", "/anything/at/all", "/act/a:act", &[], None).expect("send");
        let seen = heads.lock().expect("lock");
        assert_eq!(seen.len(), before + 1);
        assert!(seen[before].contains("authorization: bearer secret-token"), "{}", seen[before]);
    }

    fn early_responder(status_line: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = listener.accept() {
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut buf) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let _ = s.write_all(status_line.as_bytes());
                });
            }
        });
        format!("http://{addr}")
    }

    const BIG_BODY: usize = 32 * 1024 * 1024;
    const REFUSED: &str = "HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\ncontent-type: application/problem+json\r\ncontent-length: 28\r\n\r\n{\"restact_code\":\"too-large\"}";
    const REFUSED_BY_CLOSE: &str =
        "HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\ncontent-type: application/problem+json\r\n\r\n{\"restact_code\":\"too-large\"}";

    #[test]
    fn early_final_responses_and_body_write_failure() {
        let body = vec![b'x'; BIG_BODY];

        // Content-length early 413 read cleanly across rounds.
        let base_len = early_responder(REFUSED);
        for round in 0..5 {
            let c = Client::new(base_len.clone(), None);
            let r = c
                .send("POST", "/act/modules", &[("content-type", "application/octet-stream")], Some(&body))
                .unwrap_or_else(|e| panic!("content-length round {round}: the 413 on the wire went unread: {e}"));
            assert_eq!(r.status, 413, "round {round}");
            assert!(r.body.contains("too-large") && r.body.ends_with('}'), "round {round}: {}", r.body);
        }

        // Close-delimited early 413 read whole.
        let base_close = early_responder(REFUSED_BY_CLOSE);
        for round in 0..5 {
            let c = Client::new(base_close.clone(), None);
            let r =
                c.send("POST", "/act/modules", &[], Some(&body)).unwrap_or_else(|e| panic!("close round {round}: {e}"));
            assert_eq!(r.status, 413, "round {round}");
            assert_eq!(r.body, "{\"restact_code\":\"too-large\"}", "round {round}");
        }

        // Write failure with no response is a prompt transport error, not a hang.
        let base_empty = early_responder("");
        let start = std::time::Instant::now();
        let c = Client::new(base_empty, None);
        let e = match c.send("POST", "/act/modules", &[], Some(&body)) {
            Ok(r) => panic!("no response was sent, got {}", r.status),
            Err(e) => e,
        };
        assert!(e.starts_with("transport"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(20), "{e}");
    }

    #[test]
    fn an_answer_cut_off_in_its_body_is_a_transport_error() {
        for sent in ["", "caught:"] {
            let raw = format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 16\r\n\r\n{sent}");
            let c = Client::new(early_responder(raw.leak()), None);
            let e = match c.send("GET", "/act/a", &[], None) {
                Ok(r) => panic!("{sent:?}: a cut-off body was read as {:?}", r.body),
                Err(e) => e,
            };
            assert!(e.starts_with("transport: ") && e.contains("200"), "{sent:?}: {e}");
        }

        let raw = "HTTP/1.1 503 X\r\nconnection: close\r\ncontent-length: 16\r\n\r\nbusy";
        let c = Client::new(early_responder(raw), None);
        let e = c.sse_frames("/act/a", &[], Duration::from_secs(20), || {}, |_| true).expect_err("a 503 is an error");
        assert!(e.starts_with("event stream answered 503; its body could not be read: "), "{e}");
    }
}
