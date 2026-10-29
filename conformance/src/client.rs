//! Minimal blocking HTTP client over `ureq` for the conformance runner. 4xx/5xx
//! responses are returned as a normal `Resp`, not an error (the suite asserts on
//! error statuses).

use std::time::Duration;

/// Marks a check error as "this server cannot run the check", not "the server failed it".
pub const UNAVAILABLE: &str = "unavailable: ";

/// Routes the fixture setup deploys. With setup skipped (a fixture was unavailable) they do not
/// exist, so a request to one cannot say anything about the server.
pub const SETUP_ROUTES: &[&str] = &[
    "conf:run", "conf:other", "conf:loop", "conf:wc", "conf:tmp", "conf:htmlfn", "conf:greet",
    "conf:slow", "conf:fan", "conf:c0", "conf:c1", "conf:c2", "conf:c3", "conf:c4", "conf:c5",
    "conf:c6", "conf:c7", "conf:c8", "dp-default:carry", ":rootping",
];

pub fn is_setup_route(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/v1/") else { return false };
    if rest.starts_with("conf/") {
        return true;
    }
    SETUP_ROUTES.iter().any(|r| {
        rest.strip_prefix(r).is_some_and(|t| t.is_empty() || !t.starts_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
    })
}

pub struct Client {
    agent: ureq::Agent,
    base: String,
    token: Option<String>,
    setup_skipped: Option<String>,
}

/// One Server-Sent Events frame: the fields of one blank-line-terminated block.
#[derive(Debug, Clone, PartialEq)]
pub struct SseFrame {
    pub id: Option<String>,
    pub event: String,
    pub data: String,
}

/// Line-at-a-time `text/event-stream` parser. Feed it each line without its terminator; a blank
/// line dispatches the frame being built (a block with no `data` line dispatches nothing).
#[derive(Default)]
pub struct SseParser {
    id: Option<String>,
    event: Option<String>,
    data: Vec<String>,
}

impl SseParser {
    pub fn feed_line(&mut self, line: &str) -> Option<SseFrame> {
        if line.is_empty() {
            let (id, event, data) = (self.id.take(), self.event.take(), std::mem::take(&mut self.data));
            if data.is_empty() {
                return None;
            }
            return Some(SseFrame { id, event: event.unwrap_or_else(|| "message".to_string()), data: data.join("\n") });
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
    pub body: String,
}

impl Client {
    pub fn new(base: String, token: Option<String>) -> Self {
        // 4xx/5xx are returned as a normal response, not an error. ureq 3 reads proxy
        // variables by default; ureq 2 never did.
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // Follow up to 5 redirects, then hand back the last response rather than erroring.
            .max_redirects(5)
            .max_redirects_will_error(false)
            .proxy(None)
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .into();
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

    /// Send a request. `path` is either a path (`/v1/x`) or an absolute URL (for
    /// a `Location` header returned by the server).
    pub fn send(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<Resp, String> {
        if let Some(why) = self.setup_skipped.as_deref().filter(|_| is_setup_route(path)) {
            return Err(format!("{UNAVAILABLE}{why}"));
        }
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{}", self.base, path)
        };
        let mut req = ureq::http::Request::builder().method(method).uri(url.as_str());
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            // `set` semantics: a repeated name replaces the earlier value.
            if let Some(h) = req.headers_mut() {
                h.remove(*k);
            }
            req = req.header(*k, *v);
        }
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
        let body = resp.body_mut().read_to_string().unwrap_or_default();
        Ok(Resp { status, etag, allow, location, ctype, nosniff, csp, cache_control, body })
    }
}

impl Client {
    /// Open `path` as an event stream and return the frames read, in order. Reading ends when
    /// `stop` (called with every frame so far, after each new one) returns true, when the server
    /// closes the stream, or when `deadline` passes; running out of time is not an error, so the
    /// caller asserts on what arrived. A non-200 answer is an error.
    pub fn sse_frames(
        &self,
        path: &str,
        headers: &[(&str, &str)],
        deadline: Duration,
        stop: impl Fn(&[SseFrame]) -> bool,
    ) -> Result<Vec<SseFrame>, String> {
        use std::io::{BufRead, BufReader};
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .timeout_global(Some(deadline))
            .build()
            .into();
        let url = if path.starts_with("http") { path.to_string() } else { format!("{}{}", self.base, path) };
        let mut req = ureq::http::Request::builder().method("GET").uri(url.as_str()).header("accept", "text/event-stream");
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        for (k, v) in headers {
            if let Some(h) = req.headers_mut() {
                h.remove(*k);
            }
            req = req.header(*k, *v);
        }
        let req = req.body(()).map_err(|e| format!("transport: {e}"))?;
        let mut resp = agent.run(req).map_err(|e| format!("transport: {e}"))?;
        if resp.status().as_u16() != 200 {
            let status = resp.status().as_u16();
            let body = resp.body_mut().read_to_string().unwrap_or_default();
            return Err(format!("event stream answered {status}; body={body}"));
        }
        let mut reader = BufReader::new(resp.body_mut().as_reader());
        let mut parser = SseParser::default();
        let mut frames = Vec::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break, // closed, or the deadline cut the read
                Ok(_) => {}
            }
            let text = line.strip_suffix('\n').unwrap_or(&line);
            let text = text.strip_suffix('\r').unwrap_or(text);
            if let Some(f) = parser.feed_line(text) {
                frames.push(f);
                if stop(&frames) {
                    break;
                }
            }
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<SseFrame> {
        let mut p = SseParser::default();
        text.lines().filter_map(|l| p.feed_line(l)).collect()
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
}
