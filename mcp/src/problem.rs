//! RFC 9457 Problem Details, with the REST:ACT extension members (draft §Errors:
//! `restact_code`, `restact_verb`). Served by the host as `application/problem+json`;
//! this module also synthesizes an equivalent `Problem` for error responses that
//! aren't — some non-conformant intermediary, or the host itself misbehaving — so the
//! bridge always has *something* structured to hand back to the MCP caller.

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{json, Value};

/// Truncate non-JSON error bodies before embedding them in a synthesized problem, so a
/// misbehaving upstream returning megabytes of HTML doesn't get relayed whole into the
/// MCP tool-call response. `pub(crate)` — `host::discover`'s own failure message
/// reuses this exact limit for the same reason (a discovery fetch that fails with a
/// huge non-JSON body shouldn't get embedded whole into an `anyhow::Error` either).
pub(crate) const SYNTHESIZED_DETAIL_LIMIT: usize = 1024;

/// The `restact_code` of a 403 from a bound delegation grant (ADR-0109 D5).
const DELEGATION_BOUND: &str = "delegation-bound";

// `type` and `restact_verb` are parsed for API completeness (they're normative RFC
// 9457 / REST:ACT problem members) but `into_tool_error`'s summary line doesn't use
// them yet — kept for a future, richer error rendering rather than dropped.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Problem {
    pub r#type: Option<String>,
    pub title: Option<String>,
    pub status: Option<u16>,
    pub detail: Option<String>,
    pub restact_code: Option<String>,
    pub restact_verb: Option<String>,
    /// The full Problem Details JSON object — either what the host sent, or (for a
    /// non-problem+json error) the synthesized equivalent. Kept around so
    /// `into_tool_error` can hand it back as `structured_content` verbatim.
    pub raw: Value,
}

impl Problem {
    /// Build a `Problem` from an HTTP error response. `content_type` is checked
    /// (ignoring any `; charset=...` parameter) against `application/problem+json`; a
    /// match parses `body` as RFC 9457 JSON, anything else synthesizes one.
    pub fn from_http(status: u16, content_type: Option<&str>, body: &[u8]) -> Problem {
        let is_problem_json = content_type
            .map(media_type)
            .is_some_and(|mt| mt == "application/problem+json");

        if is_problem_json {
            if let Ok(value) = serde_json::from_slice::<Value>(body) {
                return Problem::from_value(status, value);
            }
            // Advertised as problem+json but didn't parse — fall through to synthesis
            // rather than failing outright; the bridge should stay useful even when the
            // host sends a malformed error body.
        }
        Problem::synthesize(status, body)
    }

    fn synthesize(status: u16, body: &[u8]) -> Problem {
        let text = String::from_utf8_lossy(body);
        let detail: String = text.chars().take(SYNTHESIZED_DETAIL_LIMIT).collect();
        let raw = json!({
            "status": status,
            "title": format!("HTTP {status}"),
            "detail": detail,
        });
        Problem::from_value(status, raw)
    }

    fn from_value(status: u16, raw: Value) -> Problem {
        let str_field = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_string);
        let status = raw
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(status);
        Problem {
            r#type: str_field("type"),
            title: str_field("title"),
            status: Some(status),
            detail: str_field("detail"),
            restact_code: str_field("restact_code"),
            restact_verb: str_field("restact_verb"),
            raw,
        }
    }

    /// The `{code_or_title} (HTTP {status}): {detail}` core of a human-readable problem
    /// summary — no `Some(...)` Debug artifacts, since every field here is unwrapped
    /// with a sensible fallback. Shared by `into_tool_error`'s text line and by any
    /// other call site (e.g. `bridge.rs`'s `list_resources`/`read_resource` error
    /// paths, which have no tool-error channel to hand a `Problem` to and so fold this
    /// into an `McpError` message instead) so the format lives in exactly one place.
    pub fn summary(&self) -> String {
        let code_or_title = self
            .restact_code
            .as_deref()
            .or(self.title.as_deref())
            .unwrap_or("unknown");
        let status = self.status.unwrap_or(0);
        let detail = self.detail.as_deref().unwrap_or("");
        format!("{code_or_title} (HTTP {status}): {detail}")
    }

    /// Turn this problem into a tool-level MCP error: `CallToolResult` with
    /// `is_error = true`, `structured_content` set to the raw Problem Details JSON, and
    /// a human-readable text line first in `content` — this is a tool-call failure the
    /// caller should see, not a JSON-RPC protocol error (see `ServerHandler::call_tool`
    /// doc comment on the two MCP failure modes).
    pub fn into_tool_error(self) -> CallToolResult {
        let bound = self.status == Some(403)
            && self.restact_code.as_deref() == Some(DELEGATION_BOUND);
        let line = if bound {
            // ADR-0109: the session's delegated permission, not the user's, refused this.
            let detail = self.detail.as_deref().unwrap_or("");
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(" Host detail: {detail}")
            };
            format!(
                "REST:ACT problem: delegation-bound (HTTP 403): the permission this session \
                 acts under does not allow this; ask the user.{suffix}"
            )
        } else {
            format!("REST:ACT problem: {}", self.summary())
        };

        let mut result = CallToolResult::structured_error(self.raw);
        result.content.insert(0, ContentBlock::text(line));
        result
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
        let problem =
            Problem::from_http(404, Some("application/problem+json; charset=utf-8"), body);
        assert_eq!(problem.title.as_deref(), Some("not found"));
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
        assert_eq!(
            problem.detail.as_deref().unwrap().len(),
            SYNTHESIZED_DETAIL_LIMIT
        );
    }

    #[test]
    fn into_tool_error_is_error_with_structured_raw_and_text_line() {
        let body = br#"{"status": 429, "restact_code": "cpu-budget", "detail": "over budget"}"#;
        let problem = Problem::from_http(429, Some("application/problem+json"), body);
        let raw = problem.raw.clone();
        let result = problem.into_tool_error();

        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.structured_content, Some(raw));
        let has_code_line = result.content.iter().any(|block| match block {
            ContentBlock::Text(text) => {
                text.text.contains("cpu-budget") && text.text.contains("429")
            }
            _ => false,
        });
        assert!(
            has_code_line,
            "expected a content line naming the code and status, got {:?}",
            result.content
        );
    }

    fn bound_problem(status: u16, detail: Option<&str>) -> CallToolResult {
        let mut body = json!({"status": status, "restact_code": "delegation-bound"});
        if let Some(d) = detail {
            body["detail"] = json!(d);
        }
        Problem::from_http(
            status,
            Some("application/problem+json"),
            body.to_string().as_bytes(),
        )
        .into_tool_error()
    }

    fn first_text(result: &CallToolResult) -> String {
        result
            .content
            .first()
            .and_then(|b| b.as_text())
            .map(|t| t.text.clone())
            .unwrap_or_default()
    }

    #[test]
    fn delegation_wording_needs_the_403_status() {
        let line = first_text(&bound_problem(409, Some("x")));
        assert!(!line.contains("ask the user"), "{line}");
        let line = first_text(&bound_problem(403, Some("x")));
        assert!(line.contains("ask the user"), "{line}");
    }

    #[test]
    fn delegation_wording_appends_the_host_detail_and_omits_an_empty_one() {
        let line = first_text(&bound_problem(403, Some("grant is read-only")));
        assert!(line.ends_with("Host detail: grant is read-only"), "{line}");
        for none in [None, Some("")] {
            let line = first_text(&bound_problem(403, none));
            assert!(line.contains("ask the user"), "{line}");
            assert!(!line.contains("Host detail"), "{line}");
        }
    }
}
