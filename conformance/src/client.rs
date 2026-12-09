//! Minimal blocking HTTP client over `ureq` for the conformance runner. 4xx/5xx
//! responses are returned as a normal `Resp`, not an error (the suite asserts on
//! error statuses).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

/// Marks a check error as "this server cannot run the check", not "the server failed it".
pub const UNAVAILABLE: &str = "unavailable: ";

/// Routes the fixture setup deploys. With setup skipped (a fixture was unavailable) they do not
/// exist, so a request to one cannot say anything about the server.
pub const SETUP_ROUTES: &[&str] = &[
    "conf:run", "conf:other", "conf:loop", "conf:wc", "conf:tmp", "conf:htmlfn", "conf:greet",
    "conf:slow", "conf:fan", "conf:c0", "conf:c1", "conf:c2", "conf:c3", "conf:c4", "conf:c5",
    "conf:c6", "conf:c7", "conf:c8", "dp-default:carry", ":rootping",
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

/// The object a deploy request anchors to, from `POST /v1/modules?verb=<route>` or `PUT /v1/<route>/code`; `None` for any
/// other request, an unbound route, or one that starts with a wildcard (a coupled server refuses that one outright).
fn deploy_anchor(method: &str, path: &str) -> Option<String> {
    let route = if method.eq_ignore_ascii_case("POST") {
        let query = path.strip_prefix("/v1/modules?")?;
        unbrace(query.split('&').find_map(|kv| kv.strip_prefix("verb="))?)
    } else if method.eq_ignore_ascii_case("PUT") {
        unbrace(path.strip_prefix("/v1/")?.strip_suffix("/code")?)
    } else {
        return None;
    };
    anchor_path(&route)
}

/// The deepest concrete ancestor of a verb route: its literal segments before the first `{...}` one, with the `:verb`
/// name dropped (the host's `registry::concrete_ancestor`).
pub fn anchor_path(route: &str) -> Option<String> {
    let (obj, _verb) = route.rsplit_once(':')?;
    let segs: Vec<&str> = obj.split('/').filter(|s| !s.is_empty()).take_while(|s| !(s.starts_with('{') && s.ends_with('}'))).collect();
    (!segs.is_empty()).then(|| segs.join("/"))
}

pub fn is_setup_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/") else { return false };
    if rest.starts_with("conf/") {
        return true;
    }
    SETUP_ROUTES.iter().any(|r| {
        rest.strip_prefix(r).is_some_and(|t| t.is_empty() || !t.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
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

    fn connect(&self, _: &ConnectionDetails, chained: Option<Box<dyn Transport>>) -> Result<Option<Self::Out>, ureq::Error> {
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
        self.write_error.as_ref().map(|why| ureq::Error::Io(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, why.clone())))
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
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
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

impl Client {
    pub fn new(base: String, token: Option<String>) -> Self {
        // 4xx/5xx are returned as a normal response, not an error. ureq 3 reads proxy
        // variables by default; ureq 2 never did.
        let config = ureq::Agent::config_builder()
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

    /// Send a request. `path` is either a path (`/v1/x`) or an absolute URL; follow a reference
    /// the server returned with `send_ref`, not this.
    pub fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Resp, String> {
        // `GET` content is only a MAY for a server, so a check that relies on it must say so.
        if method.eq_ignore_ascii_case("GET") && body.is_some_and(|b| !b.is_empty()) {
            return Err(format!("{method} {path}: a GET with content; send a function's input in ?input= or use send_get_content"));
        }
        self.send_any(method, path, headers, body)
    }

    /// Like `send`, for the checks that put content on a `GET` on purpose (an optional feature's
    /// probe, or the refusal of a request carrying both `?input=` and content).
    pub fn send_get_content(&self, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Resp, String> {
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
                let auth: Vec<(&str, &str)> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("authorization")).copied().collect();
                let path = format!("/v1/{obj}");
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
        // `None` runs as `()` (no framing); `Some`, even empty, keeps its content-length.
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
        let headers: Vec<(String, String)> =
            resp.headers().iter().map(|(n, v)| (n.as_str().to_string(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
        let body_bytes = resp.body_mut().read_to_vec().unwrap_or_default();
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        Ok(Resp { status, etag, allow, location, ctype, nosniff, csp, cache_control, vary, read_set, body, headers, body_bytes })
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
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(deadline))
            .build()
            .into();
        let mut all = vec![("accept", "text/event-stream")];
        all.extend_from_slice(headers);
        let req = self.request("GET", path, &all).body(()).map_err(|e| format!("transport: {e}"))?;
        let mut resp = agent.run(req).map_err(|e| format!("transport: {e}"))?;
        if resp.status().as_u16() != 200 {
            let status = resp.status().as_u16();
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("event stream answered {status}; body={body}"));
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
    fn parser_reads_id_event_and_multiline_data() {
        let f = parse("id: 7\nevent: ping\ndata: {\"a\":1}\n\n: keepalive\n\ndata: x\ndata: y\n\n");
        assert_eq!(f.len(), 2);
        assert_eq!(f[0], SseFrame { id: Some("7".into()), event: "ping".into(), data: "{\"a\":1}".into() });
        assert_eq!(f[1], SseFrame { id: None, event: "message".into(), data: "x\ny".into() });
    }

    #[test]
    fn parser_drops_a_block_without_data() {
        assert!(parse("event: ping\n\n").is_empty());
    }

    #[test]
    fn parser_handles_crlf_bare_cr_and_a_bom() {
        let want = SseFrame { id: None, event: "a".into(), data: "b".into() };
        assert_eq!(parse("event: a\r\ndata: b\r\n\r\n"), vec![want.clone()]);
        assert_eq!(parse("event: a\rdata: b\r\rid"), vec![want.clone()]);
        assert_eq!(parse("\u{feff}event: a\ndata: b\n\n"), vec![want]);
    }

    #[test]
    fn parser_joins_a_crlf_split_across_feeds() {
        let mut p = SseParser::default();
        assert!(p.feed(b"event: a\r").unwrap().is_empty());
        assert!(p.feed(b"\ndata: b\r").unwrap().is_empty());
        assert_eq!(p.feed(b"\n\r\n").unwrap().len(), 1);
    }

    #[test]
    fn parser_empty_event_is_message_and_a_field_without_colon_is_empty() {
        assert_eq!(parse("event:\ndata: x\n\n")[0].event, "message");
        assert_eq!(parse("data\n\n"), vec![SseFrame { id: None, event: "message".into(), data: String::new() }]);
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

    #[test]
    fn a_deploy_sends_an_anchor_request_only_while_anchoring_is_on_and_puts_only_after_a_404() {
        let _g = FLAGS.lock().unwrap_or_else(|e| e.into_inner());
        let deploy = "/v1/modules?verb=conf/%7Bid%7D:item&kind=function";
        // Implicit or absent objectBinding leaves the flag off: the deploy is the only request.
        ANCHOR_DEPLOYS.store(false, Ordering::Relaxed);
        let (addr, seen) = recorder(404);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(*seen.lock().expect("lock"), vec![format!("POST {deploy}")]);
        // On: an absent anchor (404) is read, then created create-only, then the deploy goes.
        ANCHOR_DEPLOYS.store(true, Ordering::Relaxed);
        let (addr, seen) = recorder(404);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(*seen.lock().expect("lock"), vec!["GET /v1/conf".to_string(), "PUT /v1/conf".to_string(), format!("POST {deploy}")]);
        // An anchor that exists is left alone.
        let (addr, seen) = recorder(200);
        Client::new(format!("http://{addr}"), None).send("POST", deploy, &[], Some(b"x")).expect("send");
        assert_eq!(*seen.lock().expect("lock"), vec!["GET /v1/conf".to_string(), format!("POST {deploy}")]);
        ANCHOR_DEPLOYS.store(false, Ordering::Relaxed);
    }

    #[test]
    fn deploy_anchor_is_the_concrete_ancestor_of_the_route() {
        let a = |m, p| deploy_anchor(m, p);
        assert_eq!(a("POST", "/v1/modules?verb=conf:run&calls=conf:other").as_deref(), Some("conf"));
        assert_eq!(a("POST", "/v1/modules?kind=action&verb=conf/%7Bid%7D:item").as_deref(), Some("conf"));
        assert_eq!(a("POST", "/v1/modules?verb=conf/1/%7Bid%7D:crossa").as_deref(), Some("conf/1"));
        assert_eq!(a("POST", "/v1/modules?verb=conf/%7Bid%7D/p:crossa").as_deref(), Some("conf"));
        assert_eq!(a("PUT", "/v1/confdesc:v/code").as_deref(), Some("confdesc"));
        assert_eq!(a("PUT", "/v1/confhk/%7Bid%7D:onChange/code").as_deref(), Some("confhk"));
        // Unbound, leading-wildcard and non-deploy requests have no anchor.
        assert_eq!(a("POST", "/v1/modules?verb=:rootping"), None);
        assert_eq!(a("POST", "/v1/modules?verb=%7Bid%7D:objlead"), None);
        assert_eq!(a("PUT", "/v1/:confrootr/code"), None);
        assert_eq!(a("GET", "/v1/modules?verb=conf:run"), None);
        assert_eq!(a("PUT", "/v1/conf/policy"), None);
        assert_eq!(a("POST", "/v1/conf:run"), None);
    }

    #[test]
    fn parser_rejects_invalid_utf8() {
        assert!(SseParser::default().feed(b"data: \xff\n\n").is_err());
    }

    #[test]
    fn every_setup_route_is_blocked_and_look_alikes_are_not() {
        for r in SETUP_ROUTES {
            for suffix in ["", "/policy", "/meta", "?x=1"] {
                assert!(is_setup_route(&format!("/v1/{r}{suffix}")), "{r}{suffix} must be a setup route");
            }
        }
        assert!(is_setup_route("/v1/conf/%7Bid%7D:item"));
        for r in ["conf:keep", "conf:c10", "conf:runner", "conf:born"] {
            assert!(!is_setup_route(&format!("/v1/{r}")), "{r} is not deployed by setup");
            assert!(!is_setup_route(&format!("/v1/{r}/policy")), "{r}/policy is not deployed by setup");
        }
    }

    // A base URL may carry a path prefix. Paths the runner writes are joined to it as text;
    // a URI reference the server returned (`Location`, `service.openapi`) resolves against the
    // URL of the request that returned it. Resolving a path as a reference drops the prefix.

    #[test]
    fn join_base_appends_the_path_to_a_prefixed_base_as_text() {
        assert_eq!(join_base("http://h/restact", "/v1/a"), "http://h/restact/v1/a");
        assert_eq!(join_base("http://h", "/v1/a"), "http://h/v1/a");
        assert_eq!(join_base("http://h/restact", "/.well-known/restact"), "http://h/restact/.well-known/restact");
    }

    #[test]
    fn join_base_trims_a_trailing_slash_from_the_base() {
        assert_eq!(join_base("http://h/restact/", "/v1/a"), "http://h/restact/v1/a");
        assert_eq!(join_base("http://h/", "/v1/a"), "http://h/v1/a");
    }

    #[test]
    fn resolve_ref_does_not_double_the_prefix_of_an_absolute_path_reference() {
        assert_eq!(
            resolve_ref("http://h/restact/v1/a:act", "/restact/operations/1"),
            "http://h/restact/operations/1"
        );
        assert_eq!(resolve_ref("http://h/v1/a:act", "/operations/1"), "http://h/operations/1");
    }

    #[test]
    fn resolve_ref_passes_an_absolute_url_through_and_resolves_a_relative_one() {
        assert_eq!(resolve_ref("http://h/restact/v1/a", "http://other/x/y"), "http://other/x/y");
        assert_eq!(resolve_ref("http://h/restact/v1/a:act", "op/1"), "http://h/restact/v1/op/1");
    }

    /// A one-connection-per-request stub that records each request target and answers 202 with
    /// `Location` for a POST and 200 otherwise. Returns its address and the recorded targets.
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
    fn a_base_with_a_path_and_a_trailing_slash_is_requested_without_a_doubled_slash() {
        let (addr, seen) = stub("/restact/operations/1");
        let c = Client::new(format!("http://{addr}/restact/"), None);
        let r = c.send("GET", "/v1/a", &[], None).expect("send");
        assert_eq!(r.status, 200);
        assert_eq!(*seen.lock().expect("lock"), vec!["/restact/v1/a".to_string()]);
    }

    #[test]
    fn an_async_location_from_a_prefixed_server_is_requested_under_the_prefix_once() {
        let (addr, seen) = stub("/restact/operations/1");
        let c = Client::new(format!("http://{addr}/restact"), None);
        let r = c.send("POST", "/v1/a:act", &[], Some(b"{}")).expect("send");
        assert_eq!(r.status, 202);
        let loc = r.location.expect("the stub sent a Location");
        let r2 = c.send_ref("GET", &loc, "/v1/a:act", &[], None).expect("follow");
        assert_eq!(r2.status, 200);
        // The intercept fired (two requests) and the second one carries the prefix exactly once.
        assert_eq!(
            *seen.lock().expect("lock"),
            vec!["/restact/v1/a:act".to_string(), "/restact/operations/1".to_string()]
        );
    }

    #[test]
    fn resolve_ref_follows_the_rfc_3986_examples() {
        // RFC 3986 section 5.4, against both a root and a prefixed request URL.
        let table: &[(&str, &str)] = &[
            ("g:h", "g:h"), ("g", "/b/c/g"), ("./g", "/b/c/g"), ("g/", "/b/c/g/"), ("/g", "/g"),
            ("//g", "//g"), ("?y", "/b/c/d;p?y"), ("g?y", "/b/c/g?y"), ("#s", "/b/c/d;p?q#s"),
            ("g#s", "/b/c/g#s"), ("g?y#s", "/b/c/g?y#s"), (";x", "/b/c/;x"), ("g;x", "/b/c/g;x"),
            ("g;x?y#s", "/b/c/g;x?y#s"), ("", "/b/c/d;p?q"), (".", "/b/c/"), ("./", "/b/c/"),
            ("..", "/b/"), ("../", "/b/"), ("../g", "/b/g"), ("../..", "/"), ("../../", "/"),
            ("../../g", "/g"), ("../../../g", "/g"), ("../../../../g", "/g"), ("/./g", "/g"),
            ("/../g", "/g"), ("g.", "/b/c/g."), (".g", "/b/c/.g"), ("g..", "/b/c/g.."),
            ("..g", "/b/c/..g"), ("./../g", "/b/g"), ("./g/.", "/b/c/g/"), ("g/./h", "/b/c/g/h"),
            ("g/../h", "/b/c/h"), ("g;x=1/./y", "/b/c/g;x=1/y"), ("g;x=1/../y", "/b/c/y"),
            ("g?y/./x", "/b/c/g?y/./x"), ("g?y/../x", "/b/c/g?y/../x"), ("g#s/./x", "/b/c/g#s/./x"),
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
                    // Three climbs leave the prefix; fewer stay under it.
                    if r.matches("../").count() >= 3 { continue }
                    format!("http://a{prefix}{want}")
                };
                assert_eq!(got, want, "{r:?} against {req}");
            }
        }
    }

    #[test]
    fn resolve_ref_keeps_the_prefix_for_dot_segments_and_query_only_references() {
        let req = "http://h/restact/v1/a:act?x=1";
        assert_eq!(resolve_ref(req, "../operations/1"), "http://h/restact/operations/1");
        assert_eq!(resolve_ref(req, "./g"), "http://h/restact/v1/g");
        assert_eq!(resolve_ref(req, "?y"), "http://h/restact/v1/a:act?y");
        assert_eq!(resolve_ref(req, ""), "http://h/restact/v1/a:act?x=1");
        assert_eq!(resolve_ref(req, "/restact/./g"), "http://h/restact/g");
        assert_eq!(resolve_ref(req, "g/../h"), "http://h/restact/v1/h");
    }

    #[test]
    fn location_id_is_the_last_non_empty_path_segment() {
        let req = "http://h/restact/v1/conf:run";
        assert_eq!(location_id(req, "/restact/operations/7/").as_deref(), Some("7"));
        assert_eq!(location_id(req, "/restact/operations/7?x=1#f").as_deref(), Some("7"));
        assert_eq!(location_id(req, "http://h/restact/operations/7").as_deref(), Some("7"));
        assert_eq!(location_id(req, "../operations/7").as_deref(), Some("7"));
        assert_eq!(location_id(req, "http://h/").as_deref(), None);
        assert_eq!(location_id(req, "//").as_deref(), None);
    }

    #[test]
    fn an_off_origin_reference_carries_no_authorization_header() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let head = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = head.clone();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).unwrap_or(0);
                *sink.lock().expect("lock") = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            }
        });
        let c = Client::new("http://127.0.0.1:1/restact".into(), Some("secret-token".into()));
        let r = c
            .send_ref("GET", &format!("http://{addr}/x"), "/v1/a", &[("Authorization", "Bearer alice"), ("x-keep", "1")], None)
            .expect("send");
        assert_eq!(r.status, 200);
        let head = head.lock().expect("lock");
        assert!(head.starts_with("get /x "), "{head}");
        assert!(!head.contains("authorization") && !head.contains("secret-token") && !head.contains("alice"), "{head}");
        assert!(head.contains("x-keep: 1"), "{head}");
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
    fn a_reference_under_the_base_prefix_carries_the_credentials() {
        let (origin, heads) = recording_server();
        let c = Client::new(format!("{origin}/restact"), Some("secret-token".into()));
        for reference in ["/restact", "/restact/operations/7", "../operations/7"] {
            let r = c.send_ref("GET", reference, "/v1/a:act", &[], None).expect("send");
            assert_eq!(r.status, 200);
        }
        let heads = heads.lock().expect("lock");
        assert_eq!(heads.len(), 3);
        for h in heads.iter() {
            assert!(h.contains("authorization: bearer secret-token"), "{h}");
        }
    }

    #[test]
    fn a_same_origin_reference_outside_the_base_prefix_carries_no_credentials() {
        let (origin, heads) = recording_server();
        let c = Client::new(format!("{origin}/restact"), Some("secret-token".into()));
        let cases = [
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
        for reference in cases {
            let before = heads.lock().expect("lock").len();
            let r = c
                .send_ref("GET", reference, "/v1/a:act", &[("Authorization", "Bearer alice"), ("x-keep", "1")], None)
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
    }

    #[test]
    fn with_no_base_prefix_a_same_origin_reference_keeps_the_credentials() {
        let (origin, heads) = recording_server();
        let c = Client::new(origin, Some("secret-token".into()));
        c.send_ref("GET", "/anything/at/all", "/v1/a:act", &[], None).expect("send");
        let heads = heads.lock().expect("lock");
        assert_eq!(heads.len(), 1);
        assert!(heads[0].contains("authorization: bearer secret-token"), "{}", heads[0]);
    }

    /// A server that reads only the request head, answers `status` with `Connection: close` and closes
    /// while the client is still writing a body it never reads (RFC 9112 allows this early final response).
    /// Closing with unread data makes the kernel reset the connection, the hardest interleaving for a
    /// client that must still read the answer.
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
                    // Dropping the stream closes it with the body still unread.
                });
            }
        });
        format!("http://{addr}")
    }

    const BIG_BODY: usize = 32 * 1024 * 1024;
    const REFUSED: &str = "HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\ncontent-type: application/problem+json\r\ncontent-length: 28\r\n\r\n{\"restact_code\":\"too-large\"}";

    #[test]
    fn an_early_final_response_is_read_when_the_body_write_fails() {
        let base = early_responder(REFUSED);
        let body = vec![b'x'; BIG_BODY];
        for round in 0..5 {
            let c = Client::new(base.clone(), None);
            let r = c.send("POST", "/v1/modules", &[("content-type", "application/octet-stream")], Some(&body));
            let r = r.unwrap_or_else(|e| panic!("round {round}: the 413 on the wire went unread: {e}"));
            assert_eq!(r.status, 413, "round {round}");
            assert!(r.body.contains("too-large") && r.body.ends_with('}'), "round {round}: {}", r.body);
        }
    }

    /// An early response whose body has no length and no chunking ends at connection close.
    const REFUSED_BY_CLOSE: &str =
        "HTTP/1.1 413 Payload Too Large\r\nconnection: close\r\ncontent-type: application/problem+json\r\n\r\n{\"restact_code\":\"too-large\"}";

    #[test]
    fn an_early_response_ended_by_close_is_read_whole() {
        let base = early_responder(REFUSED_BY_CLOSE);
        let body = vec![b'x'; BIG_BODY];
        for round in 0..5 {
            let c = Client::new(base.clone(), None);
            let r = c.send("POST", "/v1/modules", &[], Some(&body)).unwrap_or_else(|e| panic!("round {round}: {e}"));
            assert_eq!(r.status, 413, "round {round}");
            assert_eq!(r.body, "{\"restact_code\":\"too-large\"}", "round {round}");
        }
    }

    #[test]
    fn a_body_write_failure_with_no_response_is_a_transport_error_not_a_hang() {
        let base = early_responder("");
        let body = vec![b'x'; BIG_BODY];
        let start = std::time::Instant::now();
        let c = Client::new(base, None);
        let e = match c.send("POST", "/v1/modules", &[], Some(&body)) {
            Ok(r) => panic!("no response was sent, got {}", r.status),
            Err(e) => e,
        };
        assert!(e.starts_with("transport"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(20), "{e}");
    }
}
