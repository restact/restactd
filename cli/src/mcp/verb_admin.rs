//! M9 task 3 (DESIGN.md D24): the bodies of the verb admin tools (`get_verb`,
//! `verb_history`, `rollback_verb`, `set_verb_policy`, `set_verb_props`) and `get_policy`.
//!
//! Every verb tool here goes through `route::verb_route` (validate, drop empty segments) and,
//! but for `get_verb_access` (which asks the host what a path resolves to), then
//! `resolve_route` (the route discovery names, matched by `forge::canonical_route`), so
//! an alias spelling of an existing route is that route and an unlisted route is refused with
//! only the discovery fetch sent. The URL itself is built, and re-checked, by `host.rs`.
//!
//! Gates and `if_match` are decided by the caller (`bridge::call_admin_tool_impl`) before
//! anything here runs: a read tool never takes `if_match` (the host ignores it), and the three
//! writes (`rollback_verb`, `set_verb_policy`, `set_verb_props`) take one only on a host
//! advertising `verb-conditional-requests` (ADR-0108 D12), checked there against the chosen
//! host. The accepted options ride on the write's request here, never on a read.

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp::bridge::BridgeServer;
use crate::mcp::forge::{canonical_route, deserialize_args, own_deployment_tag};
use crate::mcp::problem::ProblemExt;
use crate::mcp::tools::{self, json_success_result};

use restact::discovery::DiscoveryDoc;
use restact::host::{CodeReply, HostClient, Invocation, RequestOptions};
use restact::problem::Problem;

/// The default `RESTACT_MCP_MAX_SOURCE_BYTES`: the largest source `get_verb` returns.
pub(crate) const DEFAULT_MAX_SOURCE_BYTES: usize = 256 * 1024;

/// The feature token `get_policy` needs.
const OBJECT_POLICY_READ: &str = "object-policy-read";

#[derive(Debug, Deserialize)]
struct VerbArgs {
    object: String,
    verb: String,
    #[serde(default)]
    source: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RollbackArgs {
    object: String,
    verb: String,
    sha256: String,
    #[serde(default, rename = "sourceSha256")]
    source_sha256: Option<String>,
    #[serde(default, rename = "sourceMediaType")]
    source_media_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PolicyArgs {
    object: String,
    verb: String,
    policy: Value,
}

#[derive(Debug, Deserialize)]
struct PropsArgs {
    object: String,
    verb: String,
    #[serde(rename = "dataProperties")]
    data_properties: Value,
}

#[derive(Debug, Deserialize)]
struct PathArgs {
    path: String,
}

#[derive(Debug, Deserialize)]
struct GetPolicyArgs {
    path: String,
    #[serde(default)]
    raw: Option<bool>,
}

fn tool_error(title: &str, detail: &str) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({"title": title, "detail": detail}));
    result.content = vec![ContentBlock::text(detail.to_string())];
    result
}

fn success(text: String, structured: Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(structured);
    result
}

/// `success`, with each host warning as its own text block and its code in `warnings`, which is absent without any.
fn success_with_warnings(
    text: String,
    mut structured: Value,
    warnings: &[restact::warning::Warning],
) -> CallToolResult {
    if !warnings.is_empty() {
        structured["warnings"] = json!(warnings.iter().map(restact::warning::Warning::code).collect::<Vec<_>>());
    }
    let mut result = success(text, structured);
    result.content.extend(warnings.iter().map(|w| ContentBlock::text(format!("Warning: {}", w.text()))));
    result
}

/// Validate `object` + `verb` and resolve them to the route discovery names. An alias
/// spelling resolves to the discovery route; a route that is neither listed nor deployed is
/// `invalid_params` (discovery, then an unauthenticated `OPTIONS`, are the only requests made).
async fn resolve_route(
    host: &HostClient,
    bearer: Option<&str>,
    object: &str,
    verb: &str,
) -> Result<Result<String, CallToolResult>, McpError> {
    let route = crate::mcp::route::verb_route(object, verb)?;
    let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
        Ok(doc) => doc,
        Err(timed_out) => return Ok(Err(timed_out)),
    };
    resolve_in(host, bearer, &doc, &route).await
}

/// What the host offers that shapes `get_verb`'s answer.
#[derive(Clone, Copy)]
struct Offered {
    /// `verb-conditional-requests`: the facet ETags are returned.
    etags: bool,
    props: bool,
    /// `verb-conditional-deployment`: the deployment tag is returned.
    deployment_tag: bool,
}

/// `resolve_route`, also saying what the same discovery fetch offers `get_verb`.
async fn resolve_route_offered(
    host: &HostClient,
    bearer: Option<&str>,
    object: &str,
    verb: &str,
) -> Result<Result<(String, Offered), CallToolResult>, McpError> {
    let route = crate::mcp::route::verb_route(object, verb)?;
    let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
        Ok(doc) => doc,
        Err(timed_out) => return Ok(Err(timed_out)),
    };
    let offered = Offered {
        etags: doc.service.has_feature(restact::host::VERB_CONDITIONAL_REQUESTS),
        props: doc.service.has_feature(DATA_PROPERTIES),
        deployment_tag: doc.service.has_feature(restact::host::VERB_CONDITIONAL_DEPLOYMENT),
    };
    resolve_in(host, bearer, &doc, &route).await.map(|found| found.map(|r| (r, offered)))
}

/// The route discovery names for `route`, else the builder's own route when an
/// unauthenticated `OPTIONS` confirms a verb is deployed there: discovery lists a verb only
/// to a caller who may read or invoke it (ADR-0139), and the admin routes carry their own
/// authorization, so a caller who cannot see a verb still reaches the host's 401/403 or its
/// answer. Only a route that is neither listed nor deployed is refused.
async fn resolve_in(
    host: &HostClient,
    bearer: Option<&str>,
    doc: &DiscoveryDoc,
    route: &str,
) -> Result<Result<String, CallToolResult>, McpError> {
    let wanted = canonical_route(route);
    let Some(entry) = doc.verbs.iter().find(|entry| canonical_route(&entry.route) == wanted) else {
        // A concrete route a listed definition covers (a visible template or ancestor) keeps the
        // refusal that says to address it by its template, with no probe: `OPTIONS` answers for
        // any route that resolves, so it cannot tell a child from the verb itself.
        if !crate::mcp::forge::covered_by_listing(doc, route) {
            match host.with_bearer(bearer).route_probe(route).await {
                Ok(restact::host::RouteProbe::Deployed { .. }) => return Ok(Ok(route.to_string())),
                // Never sent, so it must not read as "not deployed".
                Err(err) if err.is::<restact::cmdargs::TargetTooLong>() => return tools::host_failure(err).map(Err),
                _ => {}
            }
        }
        return Err(McpError::invalid_params(
            format!(
                "unknown route '{route}': not listed for this caller and not deployed there as \
                 far as the host says (/.well-known/restact, OPTIONS), so nothing was sent. \
                 Check the spelling (\"<object>:<verb>\", matching discovery's segment shape; \
                 a wildcard route is addressed by its template, e.g. \"ws/{{id}}:rowCreate\")"
            ),
            None,
        ));
    };
    // Defence in depth: discovery text is the host's, but the builder never trusts a string
    // it has not checked.
    crate::mcp::route::check_route(&entry.route).map_err(|why| McpError::invalid_params(why, None))?;
    Ok(Ok(entry.route.clone()))
}

/// A host problem or transport failure as the tool result.
fn problem_result(problem: Problem) -> CallToolResult {
    problem.into_tool_error()
}

/// Dispatch one verb-admin tool. The caller has already refused a closed gate and an
/// `if_match` the host does not honour; `options` are the request options the write sends.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call(
    server: &BridgeServer,
    name: &str,
    arguments: Option<JsonObject>,
    host: &HostClient,
    bearer: Option<&str>,
    options: RequestOptions,
    report: &restact::host::EchoReport,
    changed: &mut bool,
) -> Result<CallToolResult, McpError> {
    let call = crate::mcp::write_scope::apply_class(host.with_bearer(bearer).with_options(options), name)
        .with_echo_report(report);
    match name {
        crate::mcp::admin_tools::GET_VERB => {
            let args: VerbArgs = deserialize_args(arguments, name)?;
            let (route, offered) = match resolve_route_offered(host, bearer, &args.object, &args.verb).await? {
                Ok(found) => found,
                Err(result) => return Ok(result),
            };
            get_verb(&call, &route, offered, args.source == Some(true), server.max_source_bytes()).await
        }
        crate::mcp::admin_tools::VERB_HISTORY => {
            let args: VerbArgs = deserialize_args(arguments, name)?;
            let route = match resolve_route(host, bearer, &args.object, &args.verb).await? {
                Ok(route) => route,
                Err(result) => return Ok(result),
            };
            let reply = call.verb_get(&route, "history").await;
            if let Some(result) = tools::not_json_error("GET", &format!("/act/{route}/history"), false, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { body, .. }) => Ok(json_success_result(body)),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::ROLLBACK_VERB => {
            let args: RollbackArgs = deserialize_args(arguments, name)?;
            crate::mcp::forge::require_non_empty("sha256", &args.sha256)?;
            let route = match resolve_route(host, bearer, &args.object, &args.verb).await? {
                Ok(route) => route,
                Err(result) => return Ok(result),
            };
            // Only what the caller named is sent; an absent optional is omitted.
            let mut body = serde_json::Map::new();
            body.insert("sha256".to_string(), json!(args.sha256));
            if let Some(v) = &args.source_sha256 {
                body.insert("sourceSha256".to_string(), json!(v));
            }
            if let Some(v) = &args.source_media_type {
                body.insert("sourceMediaType".to_string(), json!(v));
            }
            let reply = call.verb_post(&route, "rollback", &Value::Object(body)).await;
            *changed = matches!(reply, Ok(Invocation::Ok { .. }));
            if let Some(result) = tools::not_json_error("POST", &format!("/act/{route}/rollback"), true, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { .. }) => Ok(success(
                    format!("Rolled '{route}' back to {}.", args.sha256),
                    json!({"route": route, "sha256": args.sha256}),
                )),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::SET_VERB_POLICY => {
            let args: PolicyArgs = deserialize_args(arguments, name)?;
            let Value::Object(policy) = &args.policy else {
                return Err(McpError::invalid_params(
                    "'policy' must be an object like {\"execute\": [\"owner\"]}".to_string(),
                    None,
                ));
            };
            // The key set is the host's, less `owner`, so a typo is answered here with a hint. An empty policy
            // would report success and change nothing.
            if policy.is_empty() {
                return Err(McpError::invalid_params(
                    "'policy' is empty: name at least one of 'read', 'execute', 'write' or 'invokerVia'".to_string(),
                    None,
                ));
            }
            for key in policy.keys() {
                if matches!(key.as_str(), "read" | "execute" | "write" | "invokerVia") {
                    continue;
                }
                let hint = match key.trim().to_ascii_lowercase().as_str() {
                    "owner" => "set_verb_policy does not set 'owner': a verb's owner is fixed \
                         (ownership never changes hands, so there is no ownership \
                         transfer), so it stays whoever deployed it"
                        .to_string(),
                    "exec" | "execute" | "executes" | "run" | "invoke" => {
                        format!("'{key}' is not a policy key; did you mean 'execute'?")
                    }
                    "invokervia" | "invoker_via" | "invoker" | "via" => {
                        format!("'{key}' is not a policy key; did you mean 'invokerVia'?")
                    }
                    _ => format!("'{key}' is not a policy key"),
                };
                return Err(McpError::invalid_params(
                    format!(
                        "{hint}. The keys are 'read', 'execute', 'write' and 'invokerVia', spelled \
                         exactly so; nothing was sent"
                    ),
                    None,
                ));
            }
            let route = match resolve_route(host, bearer, &args.object, &args.verb).await? {
                Ok(route) => route,
                Err(result) => return Ok(result),
            };
            let reply = call.verb_put(&route, "policy", &args.policy).await;
            if let Some(result) = tools::not_json_error("PUT", &format!("/act/{route}/policy"), true, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { warnings, .. }) => {
                    let mut set: Vec<&str> = policy.keys().map(String::as_str).collect();
                    set.sort_unstable();
                    let text = format!(
                        "Updated the policy of '{route}' (set: {}; any key not named \
                         keeps its current value).",
                        set.join(", ")
                    );
                    Ok(success_with_warnings(text, json!({"route": route, "set": set}), &warnings))
                }
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::SET_VERB_PROPS => {
            let args: PropsArgs = deserialize_args(arguments, name)?;
            if !args.data_properties.is_array() {
                return Err(McpError::invalid_params(
                    "'dataProperties' must be an array of declarations like \
                     [{\"name\": \"note\", \"scope\": \"shared\"}]"
                        .to_string(),
                    None,
                ));
            }
            let route = match resolve_route(host, bearer, &args.object, &args.verb).await? {
                Ok(route) => route,
                Err(result) => return Ok(result),
            };
            // The host takes only the object form `{"dataProperties": [...]}`.
            let body = json!({"dataProperties": args.data_properties});
            let reply = call.verb_put(&route, "props", &body).await;
            if let Some(result) = tools::not_json_error("PUT", &format!("/act/{route}/props"), true, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { warnings, .. }) => Ok(success_with_warnings(
                    format!("Replaced the data properties of '{route}'."),
                    json!({"route": route}),
                    &warnings,
                )),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::GET_POLICY => {
            let args: GetPolicyArgs = deserialize_args(arguments, name)?;
            crate::mcp::forge::require_non_empty("path", &args.path)?;
            crate::mcp::route::data_path("path", &args.path)?;
            let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(OBJECT_POLICY_READ) {
                return Ok(tool_error(
                    "get_policy unavailable",
                    &format!(
                        "get_policy needs the host's `{OBJECT_POLICY_READ}` feature, which \
                         this host does not advertise; nothing was sent"
                    ),
                ));
            }
            let query = if args.raw == Some(true) { "meta=policy&raw=1" } else { "meta=policy" };
            let reply = call.read_object(&format!("{}?{query}", args.path)).await;
            if let Some(result) = tools::not_json_error("GET", &format!("/act/{}?{query}", args.path), false, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { body, .. }) => Ok(json_success_result(body)),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::GET_PROVENANCE => {
            let args: PathArgs = deserialize_args(arguments, name)?;
            crate::mcp::forge::require_non_empty("path", &args.path)?;
            crate::mcp::route::data_path("path", &args.path)?;
            let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(restact::host::OBJECT_PROVENANCE) {
                return Ok(tool_error(
                    "get_provenance unavailable",
                    &format!(
                        "get_provenance needs the host's `{}` feature, which this host \
                         does not advertise; nothing was sent",
                        restact::host::OBJECT_PROVENANCE
                    ),
                ));
            }
            let reply = call.read_object(&format!("{}?meta=provenance", args.path)).await;
            let path = format!("/act/{}?meta=provenance", args.path);
            if let Some(result) = tools::not_json_error("GET", &path, false, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { body, .. }) => Ok(json_success_result(body)),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::GET_ACCESS => {
            let args: PathArgs = deserialize_args(arguments, name)?;
            crate::mcp::forge::require_non_empty("path", &args.path)?;
            crate::mcp::route::data_path("path", &args.path)?;
            let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(restact::host::OBJECT_ACCESS_READ) {
                return Ok(tool_error(
                    "get_access unavailable",
                    &format!(
                        "get_access needs the host's `{}` feature, which this host \
                         does not advertise; nothing was sent",
                        restact::host::OBJECT_ACCESS_READ
                    ),
                ));
            }
            let reply = call.read_object(&format!("{}?meta=access", args.path)).await;
            let path = format!("/act/{}?meta=access", args.path);
            if let Some(result) = tools::not_json_error("GET", &path, false, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { body, .. }) => Ok(json_success_result(body)),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        crate::mcp::admin_tools::GET_VERB_ACCESS => {
            let args: VerbArgs = deserialize_args(arguments, name)?;
            // Not `resolve_route`: a concrete path under a listed template must reach the host.
            let route = crate::mcp::route::verb_route(&args.object, &args.verb)?;
            let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
                Ok(doc) => doc,
                Err(timed_out) => return Ok(timed_out),
            };
            if !doc.service.has_feature(restact::host::VERB_ACCESS_READ) {
                return Ok(tool_error(
                    "get_verb_access unavailable",
                    &format!(
                        "get_verb_access needs the host's `{}` feature, which this host \
                         does not advertise; nothing was sent",
                        restact::host::VERB_ACCESS_READ
                    ),
                ));
            }
            let reply = call.verb_get(&route, "access").await;
            if let Some(result) = tools::not_json_error("GET", &format!("/act/{route}/access"), false, &reply) {
                return Ok(result);
            }
            match reply {
                Ok(Invocation::Ok { body, .. }) => Ok(json_success_result(body)),
                Ok(Invocation::Problem(problem)) => Ok(problem_result(problem)),
                Err(err) => tools::host_failure(err),
            }
        }
        _ => Ok(crate::mcp::admin_tools::not_implemented(name)),
    }
}

const DATA_PROPERTIES: &str = "data-properties";

fn status_text(status: Option<u16>) -> String {
    status.map_or_else(|| "no status".to_string(), |s| format!("HTTP {s}"))
}

/// A `meta` member the host sent under this name wins; the facet read lands under `<name>Facet`.
fn insert_facet(out: &mut serde_json::Map<String, Value>, name: &str, body: Value) {
    let key = if out.contains_key(name) { format!("{name}Facet") } else { name.to_string() };
    out.insert(key, body);
}

/// `get_verb`: the entry (`GET :meta`), the verb's policy (`GET :policy`) and data properties
/// (`GET :props`), neither of which `:meta` carries, and, only on request, the source (`GET :code`) as TEXT within the byte
/// bound. A policy the caller may not read (401/403) leaves the rest of the answer intact
/// and says so; any other policy failure is a tool error.
async fn get_verb(
    call: &restact::host::HostCall<'_>,
    route: &str,
    offered: Offered,
    want_source: bool,
    max_source_bytes: usize,
) -> Result<CallToolResult, McpError> {
    let reply = call.verb_get(route, "meta").await;
    if let Some(result) = tools::not_json_error("GET", &format!("/act/{route}/meta"), false, &reply) {
        return Ok(result);
    }
    let meta = match reply {
        Ok(Invocation::Ok { body, .. }) => body,
        Ok(Invocation::Problem(problem)) => return Ok(problem_result(problem)),
        Err(err) => return tools::host_failure(err),
    };
    let mut out = match meta {
        Value::Object(map) => map,
        other => {
            let mut map = serde_json::Map::new();
            map.insert("verb".to_string(), other);
            map
        }
    };
    out.entry("route").or_insert_with(|| json!(route));
    // Discovery shows a signature gate as `httpVerb.verify`; say what it means for a caller (ADR-0161 D22).
    let descriptor = out.get("verb").unwrap_or(&Value::Null);
    let gated = descriptor
        .get("httpVerb")
        .or_else(|| out.get("httpVerb"))
        .is_some_and(|h| h.get("verify").is_some_and(|v| !v.is_null()));
    if gated {
        out.insert("reachable".to_string(), json!(tools::SIGNED_DELIVERIES_ONLY));
    }

    // The facet validators `if_match` needs (ADR-0108 D8/D12), only when the host honours
    // them; a facet whose read returned no ETag is simply absent.
    let mut etags = serde_json::Map::new();
    // Not a facet ETag, but it goes back as `if_match` too (ADR-0108 D15).
    let deployment = own_deployment_tag(&out, route).filter(|_| offered.deployment_tag);
    if let Some(tag) = deployment {
        etags.insert("deployment".to_string(), json!(tag));
    }
    let mut put_etag = |facet: &str, etag: Option<String>| {
        if let Some(e) = etag {
            etags.insert(facet.to_string(), Value::String(e));
        }
    };

    let reply = call.verb_get(route, "policy").await;
    if let Some(result) = tools::not_json_error("GET", &format!("/act/{route}/policy"), false, &reply) {
        return Ok(result);
    }
    match reply {
        Ok(Invocation::Ok { body, etag, .. }) => {
            insert_facet(&mut out, "policy", body);
            if offered.etags {
                put_etag("policy", etag);
            }
        }
        Ok(Invocation::Problem(problem)) if matches!(problem.status, Some(401 | 403)) => {
            out.insert(
                "policyUnreadable".to_string(),
                json!(format!("the verb's policy was not readable by this caller ({})", status_text(problem.status))),
            );
        }
        Ok(Invocation::Problem(problem)) => return Ok(problem_result(problem)),
        Err(err) => return tools::host_failure(err),
    }

    // `meta` carries no data-property default/acl and no other tool reads them, so the body
    // is returned here; the same GET supplies the `if_match` validator.
    // Read only where the host offers data properties; else the feature is absent.
    if offered.props {
        let reply = call.verb_get(route, "props").await;
        if let Some(result) = tools::not_json_error("GET", &format!("/act/{route}/props"), false, &reply) {
            return Ok(result);
        }
        match reply {
            Ok(Invocation::Ok { body, etag, .. }) => {
                insert_facet(&mut out, "props", body);
                if offered.etags {
                    put_etag("props", etag);
                }
            }
            Ok(Invocation::Problem(problem)) => {
                out.insert(
                    "propsUnreadable".to_string(),
                    json!(format!("the verb's data properties were not readable ({})", status_text(problem.status))),
                );
            }
            Err(err) => return tools::host_failure(err),
        }
    }

    if offered.etags && !want_source {
        // The code ETag rides on the source read, which is bounded and discarded here.
        if let Ok(CodeReply::Text { etag, .. } | CodeReply::TooLarge { etag }) =
            call.verb_get_code(route, max_source_bytes).await
        {
            put_etag("code", etag);
        }
    }

    if want_source {
        match call.verb_get_code(route, max_source_bytes).await {
            Ok(CodeReply::Text { text, etag }) => {
                if offered.etags {
                    put_etag("code", etag);
                }
                out.insert("source".to_string(), Value::String(text));
            }
            Ok(CodeReply::TooLarge { .. }) => {
                return Ok(tool_error(
                    "source too large",
                    &format!(
                        "the source of '{route}' is larger than {max_source_bytes} bytes \
                         (RESTACT_MCP_MAX_SOURCE_BYTES), so it was not returned; raise \
                         RESTACT_MCP_MAX_SOURCE_BYTES to read it"
                    ),
                ));
            }
            Ok(CodeReply::NotText) => {
                return Ok(tool_error(
                    "source is not text",
                    &format!("the code of '{route}' is not UTF-8 text (a compiled component?)"),
                ));
            }
            Ok(CodeReply::Problem(problem)) => return Ok(problem_result(problem)),
            Err(err) => return tools::host_failure(err),
        }
    }
    if !etags.is_empty() {
        out.insert("etags".to_string(), Value::Object(etags));
    }
    Ok(json_success_result(Value::Object(out)))
}
