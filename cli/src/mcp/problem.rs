//! The MCP half of RFC 9457 problem handling: turning a `restact::problem::Problem` (parsed
//! by the client core) into a tool-level MCP error.

use rmcp::model::{CallToolResult, ContentBlock};

use restact::problem::Problem;

/// The `restact_code` of a 403 from a bound delegation grant (ADR-0109 D5).
const DELEGATION_BOUND: &str = "delegation-bound";

/// Ahead of a failed verb's own text, so it cannot read as the host's words.
const FAILURE_LABEL: &str = "restact_failure, the verb's runtime text";

pub(crate) trait ProblemExt {
    /// `line`, followed by the failed verb's runtime text when the host sent it.
    fn with_failure(&self, line: String) -> String;

    /// Turn this problem into a tool-level MCP error: `CallToolResult` with
    /// `is_error = true`, `structured_content` set to the raw Problem Details JSON, and
    /// a human-readable text line first in `content` — this is a tool-call failure the
    /// caller should see, not a JSON-RPC protocol error (see `ServerHandler::call_tool`
    /// doc comment on the two MCP failure modes).
    fn into_tool_error(self) -> CallToolResult;
}

impl ProblemExt for Problem {
    fn with_failure(&self, line: String) -> String {
        match self.failure_text() {
            Some(failure) => format!("{line}\n  {FAILURE_LABEL}: {failure}"),
            None => line,
        }
    }

    fn into_tool_error(self) -> CallToolResult {
        let bound = self.status == Some(403) && self.restact_code.as_deref() == Some(DELEGATION_BOUND);
        let line = if bound {
            // ADR-0109: a delegation refused this; the host's detail says which one (#270).
            let detail = self.detail.as_deref().unwrap_or("");
            let head = "REST:ACT problem: delegation-bound (HTTP 403): a delegation refused this call";
            if detail.is_empty() {
                format!("{head} (the host gave no detail).")
            } else {
                format!("{head}; the host's detail says which one. Host detail: {detail}")
            }
        } else {
            format!("REST:ACT problem: {}", self.summary())
        };

        let line = self.with_failure(line);

        let mut result = CallToolResult::structured_error(self.raw);
        result.content.insert(0, ContentBlock::text(line));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn into_tool_error_is_error_with_structured_raw_and_text_line() {
        let body = br#"{"status": 429, "restact_code": "cpu-budget", "detail": "over budget"}"#;
        let problem = Problem::from_http(429, Some("application/problem+json"), body);
        let raw = problem.raw.clone();
        let result = problem.into_tool_error();

        assert_eq!(result.is_error, Some(true));
        assert_eq!(result.structured_content, Some(raw));
        let has_code_line = result.content.iter().any(|block| match block {
            ContentBlock::Text(text) => text.text.contains("cpu-budget") && text.text.contains("429"),
            _ => false,
        });
        assert!(has_code_line, "expected a content line naming the code and status, got {:?}", result.content);
    }

    fn bound_problem(status: u16, detail: Option<&str>) -> CallToolResult {
        let mut body = json!({"status": status, "restact_code": "delegation-bound"});
        if let Some(d) = detail {
            body["detail"] = json!(d);
        }
        Problem::from_http(status, Some("application/problem+json"), body.to_string().as_bytes()).into_tool_error()
    }

    fn first_text(result: &CallToolResult) -> String {
        result.content.first().and_then(|b| b.as_text()).map(|t| t.text.clone()).unwrap_or_default()
    }

    const BOUND_PREFIX: &str = "REST:ACT problem: delegation-bound (HTTP 403): \
         a delegation refused this call";

    #[test]
    fn delegation_wording_needs_the_403_status() {
        let line = first_text(&bound_problem(409, Some("x")));
        assert!(!line.contains("a delegation refused this call"), "{line}");
        let line = first_text(&bound_problem(403, Some("x")));
        assert!(line.contains("a delegation refused this call"), "{line}");
    }

    #[test]
    fn delegation_wording_is_neutral_and_never_says_ask_the_user() {
        for detail in [Some("grant is read-only"), None, Some("")] {
            let line = first_text(&bound_problem(403, detail));
            assert!(!line.to_lowercase().contains("ask the user"), "{line}");
            assert!(!line.contains("the permission this session"), "{line}");
        }
    }

    #[test]
    fn delegation_wording_appends_the_host_detail_and_omits_an_empty_one() {
        let line = first_text(&bound_problem(403, Some("grant is read-only")));
        assert_eq!(
            line,
            format!(
                "{BOUND_PREFIX}; the host's detail says which one. \
                 Host detail: grant is read-only"
            )
        );
        for none in [None, Some("")] {
            let line = first_text(&bound_problem(403, none));
            assert_eq!(line, format!("{BOUND_PREFIX} (the host gave no detail)."));
        }
    }
}
