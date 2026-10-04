//! The forge: `deploy_verb`/`delete_verb` argument parsing and the host-call logic
//! behind them — M2's "write code, deploy it, immediately call it" loop (see
//! CLAUDE.md). Split out from `bridge.rs` the same way `resources.rs` is: everything
//! here is unit-testable against a mock `HostClient` without needing an `rmcp`
//! `RequestContext`/`Peer` — the `tools/list_changed` notify itself is the one thing
//! that stays in `bridge.rs`'s trait method (see its doc comment for why).
//!
//! No client-side language pre-check anywhere in this module: the host is the sole
//! authority on which source languages it accepts (an unregistered one 415s) — see
//! `HostClient::put_code`/`post_module`.

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::discovery::VerbKind;
use crate::host::{HostCall, Invocation};
use crate::tools;

fn default_language() -> String {
    "text/javascript".to_string()
}

/// `deploy_verb`'s arguments (see the MCP-surface section of the M2-A brief for the
/// exact shape this mirrors). `kind`/`language` reuse `discovery::VerbKind`'s own
/// lowercase `Deserialize` impl rather than redefining the function/action enum.
#[derive(Debug, Deserialize)]
pub struct DeployArgs {
    pub object: String,
    pub verb: String,
    pub kind: VerbKind,
    #[serde(default = "default_language")]
    pub language: String,
    pub source: String,
    #[serde(default)]
    pub calls: Option<Vec<String>>,
    pub produces: Option<String>,
}

/// `delete_verb`'s arguments — just the two route components.
#[derive(Debug, Deserialize)]
pub struct DeleteArgs {
    pub object: String,
    pub verb: String,
}

/// Deserialize a `tools/call` argument object into `T`, naming `tool_name` in the
/// error so a malformed `deploy_verb`/`delete_verb` call becomes a clean
/// `invalid_params` `McpError` — never a panic — pointing at which tool it was for.
/// `pub(crate)`: `tools.rs`'s M7 data-plane built-ins (`list_objects`/`get_object`/
/// `put_object`/`delete_object`) reuse this exact deserialize-or-`invalid_params` shape
/// rather than duplicating it.
pub(crate) fn deserialize_args<T: serde::de::DeserializeOwned>(
    arguments: Option<JsonObject>,
    tool_name: &str,
) -> Result<T, McpError> {
    let value = Value::Object(arguments.unwrap_or_default());
    serde_json::from_value(value).map_err(|err| {
        McpError::invalid_params(format!("invalid {tool_name} arguments: {err}"), None)
    })
}

/// Parse a `deploy_verb` `tools/call` argument object. Missing/mistyped fields (a
/// serde deserialization failure) and empty `object`/`verb` both become a clean
/// `invalid_params` `McpError` — never a panic — so a malformed call is a normal MCP
/// protocol error, not a crashed bridge.
pub fn parse_deploy_args(arguments: Option<JsonObject>) -> Result<DeployArgs, McpError> {
    let args: DeployArgs = deserialize_args(arguments, "deploy_verb")?;
    require_non_empty("object", &args.object)?;
    require_non_empty("verb", &args.verb)?;
    Ok(args)
}

/// Parse a `delete_verb` `tools/call` argument object — see `parse_deploy_args`.
pub fn parse_delete_args(arguments: Option<JsonObject>) -> Result<DeleteArgs, McpError> {
    let args: DeleteArgs = deserialize_args(arguments, "delete_verb")?;
    require_non_empty("object", &args.object)?;
    require_non_empty("verb", &args.verb)?;
    Ok(args)
}

/// `pub(crate)`: shared with `tools.rs`'s M7 data-plane built-ins for their own
/// `path`/`object`/`verb`-shaped required-string-field checks.
pub(crate) fn require_non_empty(field: &str, value: &str) -> Result<(), McpError> {
    if value.trim().is_empty() {
        return Err(McpError::invalid_params(
            format!("'{field}' must not be empty"),
            None,
        ));
    }
    Ok(())
}

/// `calls: string[]` -> the CSV the host's `calls=` query param expects; omitted
/// entirely (not sent as `calls=`) when absent or empty, per the brief's "empty/absent
/// => param omitted".
fn calls_csv(calls: &Option<Vec<String>>) -> Option<String> {
    calls
        .as_ref()
        .filter(|list| !list.is_empty())
        .map(|list| list.join(","))
}

/// The logic behind `deploy_verb`: fetch discovery fresh (host-is-authoritative, same
/// no-cache posture as `list_tools`/`list_resources_impl`) to decide PUT-redeploy vs.
/// POST-create, make that one host call, and shape the result. Returns the
/// `CallToolResult` to hand back to the MCP caller, plus whether the host call
/// actually changed the route set — `bridge::call_tool`'s thin trait method uses that
/// to decide whether to refresh its catalog and emit `tools/list_changed`.
///
/// `host_name`/`multi_host` name the RESOLVED host this call actually landed on (see
/// `bridge::call_builtin_tool_impl`'s `resolve_host`) — the success text/structured
/// content must name the tool exactly as `tools::build_catalog` would name it in
/// `tools/list`, so in multi-host mode that's the `<host>--<encoded-route>` form, not
/// the single-host encoding `tools::tool_name_for_route` alone produces. Getting this
/// wrong means the announced name doesn't match anything `call_tool` will accept.
pub async fn deploy_impl(
    host: &HostCall<'_>,
    args: DeployArgs,
    host_name: &str,
    multi_host: bool,
) -> Result<(CallToolResult, bool), McpError> {
    let route = format!("{}:{}", args.object, args.verb);

    let doc = match host.discover().await {
        Ok(doc) => doc,
        Err(err) if err.downcast_ref::<crate::host::RequestTimedOut>().is_some() => {
            return tools::host_failure(err).map(|result| (result, false));
        }
        Err(err) => {
            return Err(McpError::internal_error(
                format!("discovery failed before deploy: {err}"),
                None,
            ));
        }
    };
    let route_exists = doc.verbs.iter().any(|entry| entry.route == route);
    // `POST /v1/modules` (a new route) ignores If-Match; only `PUT :code` enforces it.
    // Never send an option the host will not honour (DESIGN.md D22).
    if !route_exists && host.if_match_set() {
        return Ok((
            crate::admin_tools::if_match_unenforced("deploy_verb creating a NEW route"),
            false,
        ));
    }

    let invocation = if route_exists {
        host.put_code(&route, &args.language, &args.source).await
    } else {
        let kind = match args.kind {
            VerbKind::Function => "function",
            VerbKind::Action => "action",
        };
        let calls = calls_csv(&args.calls);
        host.post_module(
            &route,
            kind,
            &args.language,
            &args.source,
            calls.as_deref(),
            args.produces.as_deref(),
        )
        .await
    };
    let invocation = match invocation {
        Ok(invocation) => invocation,
        Err(err) => return tools::host_failure(err).map(|result| (result, false)),
    };

    let tool_name = tools::build_tool_name(&route, multi_host.then_some(host_name));

    match invocation {
        Invocation::Ok { body, .. } => Ok((deploy_success_result(&route, &tool_name, body), true)),
        // A REST/ACT problem is the deploy attempt having run and failed at the host
        // (unregistered language, invalid source, ...) — a tool-level error the caller
        // should see, same posture as a regular verb call's `Invocation::Problem` in
        // `bridge::call_tool`. No catalog change happened, so `false`.
        Invocation::Problem(problem) => {
            // D8: a syntax-error deploy (422 `invalid-source`, or any 422 lacking that
            // code — some hosts may not populate `restact_code` on every 422) is
            // exactly the moment a cold-start agent most needs the authoring guide: it
            // just wrote source the host wouldn't accept. Point at it directly rather
            // than making the agent guess. Structured content stays the raw Problem
            // Details JSON, untouched — the hint is an EXTRA text content block, not a
            // rewrite of the error itself.
            let is_invalid_source = problem.restact_code.as_deref() == Some("invalid-source")
                || problem.status == Some(422);
            let mut result = problem.into_tool_error();
            if is_invalid_source {
                append_guide_hint(&mut result);
            }
            Ok((result, false))
        }
    }
}

/// Append a hint line naming the authoring guide to a tool error's text content — see
/// `deploy_impl`'s 422/`invalid-source` branch above. `crate::guide::GUIDE_URI` is the
/// pinned literal the black-box suite greps for verbatim.
fn append_guide_hint(result: &mut CallToolResult) {
    result.content.push(ContentBlock::text(format!(
        "Hint: read the MCP resource {} for the verb-authoring contract (input/output \
         shapes, name grammar, worked examples) before retrying.",
        crate::guide::GUIDE_URI
    )));
}

/// The logic behind `delete_verb`: one `DELETE .../code` call, then shape the result.
/// See `deploy_impl`'s doc comment for the `(CallToolResult, catalog_changed)` return
/// shape, why this stays notify-free, and why `host_name`/`multi_host` are needed to
/// name the tool exactly as the catalog would.
pub async fn delete_impl(
    host: &HostCall<'_>,
    args: DeleteArgs,
    host_name: &str,
    multi_host: bool,
) -> Result<(CallToolResult, bool), McpError> {
    let route = format!("{}:{}", args.object, args.verb);

    let invocation = match host.delete_code(&route).await {
        Ok(invocation) => invocation,
        Err(err) => return tools::host_failure(err).map(|result| (result, false)),
    };

    let tool_name = tools::build_tool_name(&route, multi_host.then_some(host_name));

    match invocation {
        Invocation::Ok { .. } => Ok((delete_success_result(&route, &tool_name), true)),
        Invocation::Problem(problem) => Ok((problem.into_tool_error(), false)),
    }
}

/// D9: `None` for a host response body that carries no real information — an empty
/// object (`PUT .../code`'s 204, or a bare `{}` some hosts return on success), an
/// empty string, or the `$raw` wrap of an empty 204 body (`HostClient::execute`'s
/// non-JSON fallback around zero bytes — see host.rs). Anything else is "meaningful"
/// and passed through verbatim. Shared by `deploy_success_result` only (`delete_verb`
/// never had a `host` key to begin with — a `DELETE .../code` response body carries
/// nothing deploy_verb callers would want either).
fn meaningful_host_body(body: &Value) -> Option<Value> {
    match body {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::Object(map) if map.is_empty() => None,
        Value::Object(map)
            if map.len() == 1 && map.get("$raw") == Some(&Value::String(String::new())) =>
        {
            None
        }
        other => Some(other.clone()),
    }
}

fn deploy_success_result(route: &str, tool_name: &str, host_body: Value) -> CallToolResult {
    // M8: the success text hands the agent BOTH call paths — the dynamic tool name
    // (for clients that honor tools/list_changed and re-list) and an immediate
    // invoke_verb recipe (for clients whose tool list was cached at connect time and
    // will never show the new tool; the tabularasa M4 field failure — see DESIGN.md's
    // M8 section). The invoke_verb pointer is what turns "deployed but uncallable"
    // into a one-call self-verification for a caching client.
    let text = format!(
        "Deployed '{route}' to the REST/ACT host. It is now callable as MCP tool \
         '{tool_name}' once tools/list_changed has been picked up — or immediately \
         via the invoke_verb tool with route '{route}' (no tools/list round-trip \
         needed; use that if '{tool_name}' does not appear in your tool list)."
    );
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    // D9: `route`/`tool` are ALWAYS present; `host` only when the host's response body
    // is actually meaningful (see `meaningful_host_body`) — an empty-204 PUT redeploy
    // (or a bare `{}` POST-create response) shouldn't clutter every deploy's
    // structured content with a key that never carries anything.
    let mut structured = json!({"route": route, "tool": tool_name});
    if let Some(host) = meaningful_host_body(&host_body) {
        structured["host"] = host;
    }
    result.structured_content = Some(structured);
    result
}

fn delete_success_result(route: &str, tool_name: &str) -> CallToolResult {
    let text = format!(
        "Deleted '{route}' from the REST/ACT host. MCP tool '{tool_name}' will stop \
         being listed once tools/list_changed has been picked up."
    );
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(json!({
        "route": route,
        "tool": tool_name,
    }));
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::mock::mock_sequence;
    use crate::host::HostClient;
    use rmcp::model::ErrorCode;

    fn args_map(json: Value) -> Option<JsonObject> {
        match json {
            Value::Object(map) => Some(map),
            _ => panic!("expected a JSON object"),
        }
    }

    // --- Arg deserialization -------------------------------------------------------

    #[test]
    fn deploy_args_language_defaults_to_text_javascript() {
        let args = parse_deploy_args(args_map(json!({
            "object": "demo",
            "verb": "shout",
            "kind": "function",
            "source": "return 1;"
        })))
        .unwrap();
        assert_eq!(args.language, "text/javascript");
    }

    #[test]
    fn deploy_args_missing_required_field_is_a_clean_invalid_params_error_not_a_panic() {
        let err = parse_deploy_args(args_map(json!({
            "object": "demo",
            "kind": "function",
            "source": "return 1;"
        })))
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn deploy_args_empty_object_is_invalid_params() {
        let err = parse_deploy_args(args_map(json!({
            "object": "",
            "verb": "shout",
            "kind": "function",
            "source": "return 1;"
        })))
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("object"));
    }

    #[test]
    fn deploy_args_missing_arguments_object_entirely_is_invalid_params_not_a_panic() {
        let err = parse_deploy_args(None).unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn delete_args_empty_verb_is_invalid_params() {
        let err = parse_delete_args(args_map(json!({"object": "demo", "verb": "  "}))).unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("verb"));
    }

    #[test]
    fn calls_array_joins_two_entries_with_comma() {
        let calls = Some(vec!["demo:greet".to_string(), "demo:wave".to_string()]);
        assert_eq!(calls_csv(&calls).as_deref(), Some("demo:greet,demo:wave"));
    }

    #[test]
    fn calls_empty_or_absent_is_omitted() {
        assert_eq!(calls_csv(&Some(Vec::new())), None);
        assert_eq!(calls_csv(&None), None);
    }

    // --- PUT-vs-POST decision --------------------------------------------------------

    const DISCOVERY_WITH_DEMO_SHOUT: &str = r#"{
        "service": {},
        "verbs": [{"route": "demo:shout", "verb": {"name": "shout", "kind": "function"}}]
    }"#;
    const DISCOVERY_EMPTY: &str = r#"{"service": {}, "verbs": []}"#;

    #[tokio::test]
    async fn existing_route_redeploys_via_put() {
        let (url, handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_WITH_DEMO_SHOUT.as_bytes(),
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
        };

        let (_result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);

        let captured = handle.await.unwrap();
        assert_eq!(captured[1].method, "PUT");
        assert_eq!(captured[1].path, "/v1/demo:shout/code");
        assert_eq!(captured[1].header("content-type"), Some("text/javascript"));
    }

    #[tokio::test]
    async fn missing_route_creates_via_post_modules_with_query_params() {
        let (url, handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Action,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: Some(vec!["demo:greet".to_string(), "demo:wave".to_string()]),
            produces: Some("text/plain".to_string()),
        };

        let (_result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);

        let captured = handle.await.unwrap();
        assert_eq!(captured[1].method, "POST");
        assert!(captured[1].path.starts_with("/v1/modules?"));
        assert!(captured[1].path.contains("verb=demo%3Ashout"));
        assert!(captured[1].path.contains("kind=action"));
        assert!(captured[1].path.contains("lang=text%2Fjavascript"));
        assert!(captured[1]
            .path
            .contains("calls=demo%3Agreet%2Cdemo%3Awave"));
        assert!(captured[1].path.contains("produces=text%2Fplain"));
    }

    // --- Success content --------------------------------------------------------------

    #[tokio::test]
    async fn deploy_success_names_route_and_encoded_tool_name_in_text_and_structured() {
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
        };

        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        assert_ne!(result.is_error, Some(true));

        let text_has_both = result.content.iter().any(|block| match block {
            ContentBlock::Text(text) => {
                text.text.contains("demo:shout") && text.text.contains("demo__shout")
            }
            _ => false,
        });
        assert!(text_has_both, "content was {:?}", result.content);

        let structured = result.structured_content.unwrap();
        assert_eq!(structured["route"], "demo:shout");
        assert_eq!(structured["tool"], "demo__shout");
    }

    // --- Host problem responses --------------------------------------------------------

    #[tokio::test]
    async fn deploy_422_problem_becomes_tool_error_with_restact_code() {
        let problem_body: &'static [u8] =
            br#"{"status":422,"restact_code":"invalid-source","detail":"syntax error"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                422,
                "content-type: application/problem+json\r\n".to_string(),
                problem_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "not valid js".to_string(),
            calls: None,
            produces: None,
        };

        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(!changed);
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.as_ref().unwrap()["restact_code"],
            "invalid-source"
        );
    }

    #[tokio::test]
    async fn delete_verb_success_names_the_route_and_tool() {
        let (url, handle) = mock_sequence(vec![(204, String::new(), b"")]).await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeleteArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
        };

        let (result, changed) = delete_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        assert_ne!(result.is_error, Some(true));
        let text_has_both = result.content.iter().any(|block| match block {
            ContentBlock::Text(text) => {
                text.text.contains("demo:shout") && text.text.contains("demo__shout")
            }
            _ => false,
        });
        assert!(text_has_both, "content was {:?}", result.content);

        let captured = handle.await.unwrap();
        assert_eq!(captured[0].method, "DELETE");
        assert_eq!(captured[0].path, "/v1/demo:shout/code");
    }

    #[tokio::test]
    async fn delete_verb_404_problem_becomes_tool_error() {
        let problem_body: &'static [u8] = br#"{"status":404,"detail":"no such route"}"#;
        let (url, _handle) = mock_sequence(vec![(
            404,
            "content-type: application/problem+json\r\n".to_string(),
            problem_body,
        )])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeleteArgs {
            object: "demo".to_string(),
            verb: "missing".to_string(),
        };

        let (result, changed) = delete_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(!changed);
        assert_eq!(result.is_error, Some(true));
    }

    // --- M5 D8: 422/invalid-source guide hint ------------------------------------------

    fn deploy_args_for_hint_tests() -> DeployArgs {
        DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "not valid js".to_string(),
            calls: None,
            produces: None,
        }
    }

    fn hint_text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn deploy_422_invalid_source_appends_a_guide_hint_naming_the_uri() {
        let problem_body: &'static [u8] =
            br#"{"status":422,"restact_code":"invalid-source","detail":"syntax error"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                422,
                "content-type: application/problem+json\r\n".to_string(),
                problem_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();

        let (result, _changed) = deploy_impl(
            &host.with_bearer(None),
            deploy_args_for_hint_tests(),
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(hint_text(&result).contains(crate::guide::GUIDE_URI));
    }

    #[tokio::test]
    async fn deploy_422_without_restact_code_still_appends_the_hint_on_status_alone() {
        // Some hosts may not populate `restact_code` on every 422 — the hint still
        // must fire on the bare status.
        let problem_body: &'static [u8] = br#"{"status":422,"detail":"unprocessable"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                422,
                "content-type: application/problem+json\r\n".to_string(),
                problem_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();

        let (result, _changed) = deploy_impl(
            &host.with_bearer(None),
            deploy_args_for_hint_tests(),
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(hint_text(&result).contains(crate::guide::GUIDE_URI));
    }

    #[tokio::test]
    async fn deploy_403_problem_does_not_append_the_hint() {
        let problem_body: &'static [u8] = br#"{"status":403,"detail":"forbidden"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                403,
                "content-type: application/problem+json\r\n".to_string(),
                problem_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();

        let (result, _changed) = deploy_impl(
            &host.with_bearer(None),
            deploy_args_for_hint_tests(),
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(!hint_text(&result).contains(crate::guide::GUIDE_URI));
    }

    // --- M5 D9: structured_content host key only when meaningful -----------------------

    #[test]
    fn meaningful_host_body_is_none_for_empty_object_empty_string_and_empty_raw_wrap() {
        assert_eq!(meaningful_host_body(&json!({})), None);
        assert_eq!(meaningful_host_body(&json!("")), None);
        assert_eq!(meaningful_host_body(&json!({"$raw": ""})), None);
    }

    #[test]
    fn meaningful_host_body_passes_through_a_real_body() {
        assert_eq!(
            meaningful_host_body(&json!({"id": "abc"})),
            Some(json!({"id": "abc"}))
        );
    }

    #[tokio::test]
    async fn deploy_put_204_redeploy_structured_content_has_no_host_key() {
        // PUT .../code on an EXISTING route returns 204 with an empty body —
        // HostClient::execute's non-JSON fallback wraps that as {"$raw": ""}, which
        // meaningful_host_body treats as not meaningful.
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_WITH_DEMO_SHOUT.as_bytes(),
            ),
            (204, String::new(), b""),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
        };

        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["route"], "demo:shout");
        assert_eq!(structured["tool"], "demo__shout");
        assert!(
            structured.get("host").is_none(),
            "structured was {structured:?}"
        );
    }

    #[tokio::test]
    async fn deploy_post_create_with_a_meaningful_body_keeps_the_host_key() {
        let host_body: &'static [u8] = br#"{"id": "mod-123"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                200,
                "content-type: application/json\r\n".to_string(),
                host_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
        };

        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["host"], json!({"id": "mod-123"}));
    }

    // --- M8: deploy success points at invoke_verb ---------------------------------------

    /// The success text must name `invoke_verb` as the immediate-call path: a client
    /// that caches `tools/list` at connect time never surfaces the just-deployed
    /// dynamic tool (the tabularasa M4 field failure — see DESIGN.md's M8 section), so
    /// the deploy result itself has to hand the agent a way to call the verb that
    /// doesn't depend on a re-list.
    #[tokio::test]
    async fn deploy_success_text_points_at_invoke_verb_for_clients_with_a_cached_tool_list() {
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: "text/javascript".to_string(),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
        };

        let (result, _changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        let text = hint_text(&result);
        assert!(
            text.contains("invoke_verb"),
            "success text should point at invoke_verb: {text}"
        );
        assert!(
            text.contains("demo:shout"),
            "success text should still name the route: {text}"
        );
    }
}
