//! Minimal blocking HTTP client over `ureq` for the conformance runner. 4xx/5xx
//! responses are returned as a normal `Resp`, not an error (the suite asserts on
//! error statuses).

use std::time::Duration;

pub struct Client {
    agent: ureq::Agent,
    base: String,
    token: Option<String>,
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
        Self { agent, base, token }
    }

    /// A clone of this client with NO bearer token — for asserting the anonymous
    /// case. The default conformance client may be authenticated (M3: a host with
    /// auth configured refuses anonymous mutations, so the fixture-deploying client
    /// authenticates), in which case it would otherwise carry its token on every
    /// request and mask the anonymous denial.
    pub fn anonymous(&self) -> Client {
        Client::new(self.base.clone(), None)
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
        // No body runs as `()`: a `&[]` body would add `content-length: 0` to a GET.
        let sent = match body.filter(|b| !b.is_empty()) {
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
