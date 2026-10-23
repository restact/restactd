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
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(30))
            .build();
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
        let mut req = self.agent.request(method, &url);
        if let Some(t) = &self.token {
            req = req.set("authorization", &format!("Bearer {t}"));
        }
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let result = match body {
            Some(b) => req.send_bytes(b),
            None => req.call(),
        };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(format!("transport: {e}")),
        };
        let status = resp.status();
        let etag = resp.header("etag").map(String::from);
        let allow = resp.header("allow").map(String::from);
        let location = resp.header("location").map(String::from);
        let ctype = resp.header("content-type").map(String::from);
        let nosniff = resp.header("x-content-type-options").map(String::from);
        let csp = resp.header("content-security-policy").map(String::from);
        let cache_control = resp.header("cache-control").map(String::from);
        let body = resp.into_string().unwrap_or_default();
        Ok(Resp { status, etag, allow, location, ctype, nosniff, csp, cache_control, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
