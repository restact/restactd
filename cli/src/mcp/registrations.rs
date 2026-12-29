//! M9 task 5 (DESIGN.md D27): the registration and operation tools — `create_schedule`,
//! `create_subscription`, `list_registrations`, `delete_registration`, `get_operation`.
//!
//! Every path here is built from a fixed prefix plus validated pieces (a route checked by
//! `route::invoke_route`, a topic checked by `route::data_path`, an id that is one safe
//! segment), and a refusal sends nothing but, at most, the discovery fetch. The write gate
//! (`RESTACT_MCP_ALLOW_REGISTRATIONS`) is decided by the caller; the host FEATURE gate is
//! decided here at call time, because `tools/list` may be stale.

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::mcp::bridge::BridgeServer;
use crate::mcp::forge::deserialize_args;
use crate::mcp::problem::ProblemExt;
use crate::mcp::tools;

use restact::discovery::DiscoveryDoc;
use restact::host::{HostClient, Invocation};

/// The host's schedule-registration token.
pub(crate) const SCHEDULES: &str = "schedules";
/// The host's subscription-REGISTRATION token. `event-subscriptions` is the SSE stream
/// token and is deliberately not accepted here.
pub(crate) const VERB_SUBSCRIPTIONS: &str = "verb-subscriptions";
/// The feature `get_operation` needs.
pub(crate) const ASYNC_OPERATIONS: &str = "async-operations";

#[derive(Debug, Deserialize)]
struct CreateScheduleArgs {
    target: String,
    #[serde(rename = "intervalSeconds")]
    interval_seconds: Value,
}

#[derive(Debug, Deserialize)]
struct CreateSubscriptionArgs {
    topic: String,
    target: String,
    #[serde(default)]
    event: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct DeleteArgs {
    id: String,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OperationArgs {
    name: String,
}

/// The id in an operation name, exactly `operations/<id>`; the id passes `check_id`, so no
/// name can reach another path.
fn operation_id(name: &str) -> Result<&str, McpError> {
    name.strip_prefix("operations/").filter(|id| check_id("name", id).is_ok()).ok_or_else(|| {
        invalid(format!(
            "'name' ({name:?}) is not an operation name: it is exactly `operations/<id>`, the \
             `name` of a 202 response, with no leading '/'; nothing was sent"
        ))
    })
}

fn refusal(title: &str, detail: String) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({"title": title, "detail": detail}));
    result.content = vec![ContentBlock::text(detail)];
    result
}

fn missing_feature(tool: &str, needs: &str) -> CallToolResult {
    refusal(
        &format!("{tool} unavailable"),
        format!("{tool} needs the host's {needs}, which this host does not advertise; nothing was sent"),
    )
}

fn invalid(message: impl Into<String>) -> McpError {
    McpError::invalid_params(message.into(), None)
}

/// An id is ONE path segment: ASCII letters, digits and `-_.~`, never `.` or `..`. Anything
/// else could address a different resource than the one named.
fn check_id(field: &str, id: &str) -> Result<(), McpError> {
    let ok = !id.is_empty()
        && id != "."
        && id != ".."
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "'{field}' ({id:?}) is not a plain id: it must be one path segment of letters, \
             digits and '-', '_', '.', '~' (never '.' or '..'); nothing was sent"
        )))
    }
}

/// A schedule/subscription target: a plain action route (`<object>:<verb>`), no facet.
fn check_target(target: &str) -> Result<String, McpError> {
    crate::mcp::forge::require_non_empty("target", target)?;
    if !target.contains(':') {
        return Err(invalid(format!(
            "'target' ({target:?}) must be an action route like \"npc:tick\" (<object>:<verb>)"
        )));
    }
    crate::mcp::route::invoke_route(target)
}

async fn discover(host: &HostClient, bearer: Option<&str>) -> Result<Result<DiscoveryDoc, CallToolResult>, McpError> {
    BridgeServer::discover_for_tool(host, bearer).await
}

/// A host reply as the tool result: `ok` builds the success from the body.
fn finish(
    (method, path, empty_ok): (&str, &str, bool),
    outcome: anyhow::Result<Invocation>,
    ok: impl FnOnce(Value) -> CallToolResult,
) -> Result<CallToolResult, McpError> {
    if let Some(result) = tools::not_json_error(method, path, empty_ok, &outcome) {
        return Ok(result);
    }
    match outcome {
        Ok(Invocation::Ok { body, .. }) => Ok(ok(body)),
        Ok(Invocation::Problem(problem)) => Ok(problem.into_tool_error()),
        Err(err) => tools::host_failure(err),
    }
}

fn created(what: &str, body: Value) -> CallToolResult {
    let id = body.get("id").and_then(Value::as_str).unwrap_or("?");
    let mut result = CallToolResult::success(vec![ContentBlock::text(format!("Created {what} {id}."))]);
    result.structured_content = Some(if body.is_object() { body } else { json!({ "result": body }) });
    result
}

/// Dispatch one registrations/operations tool. The caller has already refused a closed
/// write gate and an `if_match`.
pub(crate) async fn call(
    name: &str,
    arguments: Option<JsonObject>,
    host: &HostClient,
    bearer: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let call = crate::mcp::write_scope::apply_class(host.with_bearer(bearer), name);
    match name {
        crate::mcp::admin_tools::CREATE_SCHEDULE => {
            let args: CreateScheduleArgs = deserialize_args(arguments, name)?;
            let target = check_target(&args.target)?;
            let interval = args
                .interval_seconds
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| invalid("'intervalSeconds' must be a positive whole number of seconds"))?;
            let doc = match discover(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(SCHEDULES) {
                return Ok(missing_feature(name, "`schedules` feature"));
            }
            let body = json!({"target": target, "intervalSeconds": interval});
            let reply = call.registry_request(reqwest::Method::POST, "/act/schedules", Some(&body)).await;
            finish(("POST", "/act/schedules", false), reply, |b| created("schedule", b))
        }
        crate::mcp::admin_tools::CREATE_SUBSCRIPTION => {
            let args: CreateSubscriptionArgs = deserialize_args(arguments, name)?;
            let target = check_target(&args.target)?;
            crate::mcp::forge::require_non_empty("topic", &args.topic)?;
            crate::mcp::route::data_path("topic", &args.topic)?;
            let mut body = Map::new();
            body.insert("topic".to_string(), json!(args.topic));
            body.insert("target".to_string(), json!(target));
            match args.event {
                None => {}
                Some(Value::String(event))
                    if !event.is_empty()
                        && event.trim() == event
                        && !event.chars().any(char::is_control) =>
                {
                    body.insert("event".to_string(), json!(event));
                }
                Some(_) => {
                    return Err(invalid(
                        "'event' must be a non-empty string without surrounding whitespace when given (omit it to receive every event)",
                    ))
                }
            }
            let doc = match discover(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(VERB_SUBSCRIPTIONS) {
                return Ok(missing_feature(
                    name,
                    "`verb-subscriptions` feature (`event-subscriptions` is the SSE stream, not registration)",
                ));
            }
            let body = Value::Object(body);
            let reply = call.registry_request(reqwest::Method::POST, "/act/subscriptions", Some(&body)).await;
            finish(("POST", "/act/subscriptions", false), reply, |b| created("subscription", b))
        }
        crate::mcp::admin_tools::LIST_REGISTRATIONS => {
            let doc = match discover(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            let mut out = Map::new();
            for (token, key) in [(SCHEDULES, "schedules"), (VERB_SUBSCRIPTIONS, "subscriptions")] {
                if !doc.service.has_feature(token) {
                    continue;
                }
                let path = format!("/act/{key}");
                let reply = call.registry_request(reqwest::Method::GET, &path, None).await;
                if let Some(result) = tools::not_json_error("GET", &path, false, &reply) {
                    return Ok(result);
                }
                match reply {
                    Ok(Invocation::Ok { body, .. }) => {
                        // The host wraps the list under its own key; tolerate a bare array.
                        let list = body.get(key).cloned().unwrap_or(body);
                        out.insert(key.to_string(), list);
                    }
                    Ok(Invocation::Problem(problem)) => return Ok(problem.into_tool_error()),
                    Err(err) => return tools::host_failure(err),
                }
            }
            if out.is_empty() {
                return Ok(missing_feature(name, "`schedules` or `verb-subscriptions` feature"));
            }
            Ok(tools::json_success_result(Value::Object(out)))
        }
        crate::mcp::admin_tools::DELETE_REGISTRATION => {
            let args: DeleteArgs = deserialize_args(arguments, name)?;
            check_id("id", &args.id)?;
            // The collection is NAMED, never inferred from the id's spelling: the spec does
            // not document the id format, so a guess from it would rely on a host quirk.
            let (collection, token) = match args.kind.as_deref() {
                Some("schedule") => ("schedules", SCHEDULES),
                Some("subscription") => ("subscriptions", VERB_SUBSCRIPTIONS),
                Some(other) => {
                    return Err(invalid(format!("'kind' ({other:?}) must be \"schedule\" or \"subscription\"")))
                }
                None => {
                    return Err(invalid(
                        "'kind' is required: say \"schedule\" or \"subscription\" (list_registrations \
                         shows which collection each id is in)",
                    ))
                }
            };
            let doc = match discover(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(token) {
                return Ok(missing_feature(name, &format!("`{token}` feature")));
            }
            let id = args.id;
            let path = format!("/act/{collection}/{id}");
            let reply = call.registry_request(reqwest::Method::DELETE, &path, None).await;
            finish(("DELETE", &path, true), reply, |_| {
                let mut result =
                    CallToolResult::success(vec![ContentBlock::text(format!("Deleted {collection} {id}."))]);
                result.structured_content = Some(json!({"id": id, "deleted": true}));
                result
            })
        }
        crate::mcp::admin_tools::GET_OPERATION => {
            let args: OperationArgs = deserialize_args(arguments, name)?;
            let id = operation_id(&args.name)?;
            let doc = match discover(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(ASYNC_OPERATIONS) {
                return Ok(missing_feature(name, "`async-operations` feature"));
            }
            let path = format!("/operations/{id}");
            let reply = call.registry_request(reqwest::Method::GET, &path, None).await;
            finish(("GET", &path, false), reply, tools::json_success_result)
        }
        _ => Ok(crate::mcp::admin_tools::not_implemented(name)),
    }
}
