//! RFC 9457 Problem Details, with the REST:ACT extension members (draft §Errors:
//! `restact_code`, `restact_verb`). Served by the host as `application/problem+json`;
//! this module also synthesizes an equivalent `Problem` for error responses that
//! aren't — some non-conformant intermediary, or the host itself misbehaving — so a
//! caller always has *something* structured to show.

use serde_json::{json, Value};

use crate::output::{sanitize_line, sanitize_text};

/// What of a `restact_failure` is shown as text. The host keeps 4096 bytes of a message, so its
/// own fit whole; a route is at most 1024 bytes.
const FAILURE_MESSAGE_LIMIT: usize = 4096;
const FAILURE_NAME_LIMIT: usize = 1024;

/// Truncate non-JSON error bodies before embedding them in a synthesized problem, so a
/// misbehaving upstream returning megabytes of HTML doesn't get relayed whole to the
/// caller. `host::discover`'s failure message and the command line's own-verb error
/// reuse this exact limit for the same reason (a failing fetch or a verb's error
/// body shouldn't get embedded whole into an error either).
pub const SYNTHESIZED_DETAIL_LIMIT: usize = 1024;

/// `location` resolved against the URL that answered, without userinfo, query or fragment, on one
/// line of at most `SYNTHESIZED_DETAIL_LIMIT` characters. `None` unless it is an http(s) URL.
/// Public only for the command line, which names a refused redirect the same way.
#[doc(hidden)]
pub fn loggable_location(answered: &reqwest::Url, location: &str) -> Option<String> {
    let mut url = answered.join(location).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.set_username("").ok()?;
    url.set_password(None).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(crate::output::sanitize_line(url.as_str()).chars().take(SYNTHESIZED_DETAIL_LIMIT).collect())
}

/// The `Location` field as sent, with invalid UTF-8 replaced by U+FFFD. Servers send raw UTF-8 in it, which
/// `HeaderValue::to_str` refuses, and a value read as missing would report a redirect with no target.
/// It may hold control and bidi characters, so text built from it is sanitized.
#[doc(hidden)]
pub fn sent_location(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers.get(reqwest::header::LOCATION).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
}

// hyper's bodyless 414/431: each line is true of any hop, since a proxy answers them too (ADR-0166).
const BARE_414_URL: &str = "the URL is longer than the server or a proxy in front of it accepts \
(restactd: 64 KiB); send large input in the request body";
const BARE_414_DEPLOY: &str = "the deploy's query string (schemas, description, `calls`) is longer \
than the server or a proxy in front of it accepts (restactd's limit is 64 KiB)";
const BARE_431: &str = "the request line and headers are larger than the server or a proxy in \
front of it accepts (restactd: 128 KiB in all, at most 100 header fields)";

#[derive(Debug, Clone)]
pub struct Problem {
    pub r#type: Option<String>,
    pub title: Option<String>,
    pub status: Option<u16>,
    pub detail: Option<String>,
    pub restact_code: Option<String>,
    pub restact_verb: Option<String>,
    /// `Location` of a 3xx answer (never followed), as sent: it may carry credentials, so it is not
    /// for messages or logs.
    pub location: Option<String>,
    /// `Content-Type` of the error or redirect answer, when it had one.
    pub content_type: Option<String>,
    /// The error answer's body bytes as received (capped by the caller), set by `from_http`. A
    /// verb's own error is not a problem document, so its body rides here for the bridge.
    pub body: Vec<u8>,
    /// `body` was cut at the caller's cap.
    pub body_truncated: bool,
    /// The full Problem Details JSON object — either what the host sent, or (for a
    /// non-problem+json error) the synthesized equivalent. Kept around so a caller can
    /// hand it back verbatim (a front end can return it as structured content).
    pub raw: Value,
}

impl Problem {
    /// Build a `Problem` from an HTTP error response. `content_type` is checked
    /// (ignoring any `; charset=...` parameter) against `application/problem+json`; a
    /// match parses `body` as RFC 9457 JSON, anything else synthesizes one.
    pub fn from_http(status: u16, content_type: Option<&str>, body: &[u8]) -> Problem {
        let mut p = Problem::classify_http(status, content_type, body);
        p.content_type = content_type.map(str::to_string);
        p.body = body.to_vec();
        p
    }

    fn classify_http(status: u16, content_type: Option<&str>, body: &[u8]) -> Problem {
        let is_problem_json = content_type.map(media_type).is_some_and(|mt| mt == "application/problem+json");

        if is_problem_json {
            if let Some(value) = serde_json::from_slice::<Value>(body).ok().filter(Value::is_object) {
                return Problem::from_value(status, value);
            }
            // Advertised as problem+json but not a JSON object — fall through to synthesis
            // rather than failing outright; the client should stay useful even when the
            // host sends a malformed error body.
        }
        Problem::synthesize(status, body)
    }

    fn synthesize(status: u16, body: &[u8]) -> Problem {
        let text = String::from_utf8_lossy(body);
        let body_detail: String = text.chars().take(SYNTHESIZED_DETAIL_LIMIT).collect();
        let detail = match status {
            414 | 431 => {
                let line = if status == 414 { BARE_414_URL } else { BARE_431 };
                if body_detail.trim().is_empty() {
                    line.to_string()
                } else {
                    format!("{line}: {body_detail}")
                }
            }
            _ => body_detail,
        };
        let raw = json!({
            "status": status,
            "title": format!("HTTP {status}"),
            "detail": detail,
        });
        Problem::from_value(status, raw)
    }

    /// A problem rebuilt from the raw object an earlier `Problem` carried.
    pub fn from_raw(status: u16, raw: Value) -> Problem {
        Problem::from_value(status, raw)
    }

    fn from_value(status: u16, raw: Value) -> Problem {
        let str_field = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        let status = raw.get("status").and_then(Value::as_u64).and_then(|n| u16::try_from(n).ok()).unwrap_or(status);
        Problem {
            r#type: str_field("type"),
            title: str_field("title"),
            status: Some(status),
            detail: str_field("detail"),
            restact_code: str_field("restact_code"),
            restact_verb: str_field("restact_verb"),
            location: None,
            content_type: None,
            body: Vec::new(),
            body_truncated: false,
            raw,
        }
    }

    /// This problem as the answer to a deploy: a synthesized `414` names the deploy's query string
    /// rather than the URL. A host-sent problem keeps its own detail.
    pub fn for_deploy(mut self) -> Problem {
        let rest = (self.status == Some(414))
            .then(|| self.detail.as_deref().and_then(|d| d.strip_prefix(BARE_414_URL)))
            .flatten();
        if let Some(rest) = rest {
            let detail = format!("{BARE_414_DEPLOY}{rest}");
            if let Some(obj) = self.raw.as_object_mut() {
                obj.insert("detail".into(), Value::String(detail.clone()));
            }
            self.detail = Some(detail);
        }
        self
    }

    /// A 3xx answer that was not followed, kept as a problem so every caller that only knows
    /// problems reports it. The detail names the target without its credential-carrying parts,
    /// resolved against `answered`; `location` rides along as sent for the two callers that render
    /// 302/303 as success.
    pub fn redirect(
        status: u16,
        answered: &reqwest::Url,
        location: Option<&str>,
        content_type: Option<&str>,
    ) -> Problem {
        let detail = match location.map(|l| loggable_location(answered, l)) {
            Some(Some(shown)) => format!("the host redirected to Location: {shown}; the redirect was not followed"),
            Some(None) => "the host redirected to a Location that is not an http(s) URL; it was not followed".into(),
            None => "the host sent a redirect without a Location; it was not followed".into(),
        };
        let mut p =
            Problem::from_value(status, json!({"status": status, "title": format!("HTTP {status}"), "detail": detail}));
        p.location = location.map(str::to_string);
        p.content_type = content_type.map(str::to_string);
        p
    }

    /// The `restact_failure` member (ADR-0214) as `name:line:column: message`, or `None` without a
    /// usable message. The verb's author writes it, so it is bounded, and cleaned so that no line
    /// but the first starts at column 0.
    pub fn failure_text(&self) -> Option<String> {
        let member = self.raw.get("restact_failure")?;
        let message = member.get("message")?.as_str()?.trim_end();
        if message.is_empty() {
            return None;
        }
        let mut text = String::new();
        if let Some(name) = member.pointer("/source/name").and_then(Value::as_str) {
            text = sanitize_line(&cut(name, FAILURE_NAME_LIMIT));
            if let Some(line) = member.get("line").and_then(Value::as_u64) {
                text.push_str(&format!(":{line}"));
                if let Some(column) = member.get("column").and_then(Value::as_u64) {
                    text.push_str(&format!(":{column}"));
                }
            }
            text.push_str(": ");
        }
        text.push_str(&sanitize_text(&cut(message, FAILURE_MESSAGE_LIMIT)));
        Some(text)
    }

    /// The `{code_or_title} (HTTP {status}): {detail}` core of a human-readable problem
    /// summary — no `Some(...)` Debug artifacts, since every field here is unwrapped
    /// with a sensible fallback. Every caller that renders a problem as one line shares
    /// this, so the format lives in exactly one place.
    pub fn summary(&self) -> String {
        let code_or_title = self.restact_code.as_deref().or(self.title.as_deref()).unwrap_or("unknown");
        let status = self.status.unwrap_or(0);
        let detail = self.detail.as_deref().unwrap_or("");
        format!("{code_or_title} (HTTP {status}): {detail}")
    }
}

/// The first `limit` characters of `s`, marked when something was left out.
fn cut(s: &str, limit: usize) -> String {
    match s.char_indices().nth(limit) {
        Some((end, _)) => format!("{}...", &s[..end]),
        None => s.to_string(),
    }
}

/// The media type, stripped of any `; charset=...`-style parameters.
fn media_type(content_type: &str) -> &str {
    content_type.split(';').next().unwrap_or("").trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_problem_json_with_restact_extensions() {
        let body = br#"{
            "type": "https://restact.dev/problems/cpu-budget",
            "title": "CPU budget exhausted",
            "status": 429,
            "detail": "verb exceeded its compute budget",
            "restact_code": "cpu-budget",
            "restact_verb": ":summarize"
        }"#;
        let problem = Problem::from_http(429, Some("application/problem+json"), body);
        assert_eq!(problem.status, Some(429));
        assert_eq!(problem.restact_code.as_deref(), Some("cpu-budget"));
        assert_eq!(problem.restact_verb.as_deref(), Some(":summarize"));
        assert_eq!(problem.title.as_deref(), Some("CPU budget exhausted"));
    }

    #[test]
    fn parses_problem_json_with_charset_parameter() {
        let body = br#"{"status": 404, "title": "not found"}"#;
        let problem = Problem::from_http(404, Some("application/problem+json; charset=utf-8"), body);
        assert_eq!(problem.title.as_deref(), Some("not found"));
    }

    #[test]
    fn a_problem_json_body_that_is_not_an_object_is_made_from_the_status() {
        for body in ["[1]", "\"no\"", "7", "true", "null"] {
            let p = Problem::from_http(503, Some("application/problem+json"), body.as_bytes());
            assert_eq!((p.status, p.title.as_deref()), (Some(503), Some("HTTP 503")), "{body}");
            assert_eq!(p.detail.as_deref(), Some(body));
            assert!(p.raw.is_object(), "{body}: {}", p.raw);
        }
    }

    #[test]
    fn synthesizes_from_non_json_500() {
        let body = b"internal server error, stack trace follows...";
        let problem = Problem::from_http(500, Some("text/plain"), body);
        assert_eq!(problem.status, Some(500));
        assert_eq!(problem.title.as_deref(), Some("HTTP 500"));
        assert!(problem.detail.as_deref().unwrap().contains("stack trace"));
        assert_eq!(problem.restact_code, None);
    }

    #[test]
    fn synthesizes_from_missing_content_type() {
        let problem = Problem::from_http(503, None, b"unavailable");
        assert_eq!(problem.status, Some(503));
        assert_eq!(problem.title.as_deref(), Some("HTTP 503"));
    }

    #[test]
    fn synthesized_detail_is_truncated() {
        let body = "x".repeat(SYNTHESIZED_DETAIL_LIMIT * 2);
        let problem = Problem::from_http(500, Some("text/plain"), body.as_bytes());
        assert_eq!(problem.detail.as_deref().unwrap().len(), SYNTHESIZED_DETAIL_LIMIT);
    }

    #[test]
    fn a_bare_414_and_431_explain_themselves_naming_a_proxy() {
        let p = Problem::from_http(414, None, b"");
        let d = p.detail.unwrap();
        assert!(d.contains("server or a proxy in front of it") && d.contains("64 KiB"), "{d}");
        let p = Problem::from_http(431, None, b"");
        let d = p.detail.unwrap();
        assert!(d.contains("server or a proxy in front of it") && d.contains("100 header fields"), "{d}");
    }

    #[test]
    fn a_deploy_431_keeps_the_header_line() {
        let d = Problem::from_http(431, None, b"").for_deploy().detail.unwrap();
        assert!(d.contains("100 header fields") && d.contains("server or a proxy in front of it"), "{d}");
    }

    #[test]
    fn for_deploy_rewrites_only_a_414() {
        let raw = json!({"status": 500, "detail": BARE_414_URL});
        assert_eq!(Problem::from_raw(500, raw).for_deploy().detail.as_deref(), Some(BARE_414_URL));
    }

    #[test]
    fn a_deploy_414_names_the_query_string() {
        let d = Problem::from_http(414, None, b"").for_deploy().detail.unwrap();
        assert!(d.contains("query string") && d.contains("server or a proxy in front of it"), "{d}");
    }

    #[test]
    fn a_problem_json_414_keeps_the_hosts_own_detail() {
        let body = br#"{"status": 414, "detail": "host words"}"#;
        let p = Problem::from_http(414, Some("application/problem+json"), body).for_deploy();
        assert_eq!(p.detail.as_deref(), Some("host words"));
    }
}
