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
    /// D23 options. `runs_as`/`invoker`/`exec` are admin-gated (`check_deploy_args`).
    /// Values are closed at parse time (`parse_deploy_args`): a value the host would
    /// treat as "unset" must not be accepted and silently dropped.
    pub runs_as: Option<String>,
    pub invoker: Option<bool>,
    pub exec: Option<String>,
    pub fuel: Option<u64>,
    pub mem_mb: Option<u64>,
    pub wall_ms: Option<u64>,
    pub description: Option<String>,
    pub compose: Option<String>,
    /// The tool argument for the host's `object=deny` grant. The host's query parameter
    /// is `object`, but that is already this tool's route-object argument.
    pub object_data: Option<String>,
    pub event: Option<String>,
    pub llm: Option<String>,
}

impl Default for DeployArgs {
    fn default() -> DeployArgs {
        DeployArgs {
            object: String::new(),
            verb: String::new(),
            kind: VerbKind::Function,
            language: default_language(),
            source: String::new(),
            calls: None,
            produces: None,
            runs_as: None,
            invoker: None,
            exec: None,
            fuel: None,
            mem_mb: None,
            wall_ms: None,
            description: None,
            compose: None,
            object_data: None,
            event: None,
            llm: None,
        }
    }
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
    require_closed("runs_as", args.runs_as.as_deref(), &["owner"])?;
    require_closed("exec", args.exec.as_deref(), &["public", "owner"])?;
    for (name, value) in [
        ("compose", &args.compose),
        ("object_data", &args.object_data),
        ("event", &args.event),
        ("llm", &args.llm),
    ] {
        require_closed(name, value.as_deref(), &["deny"])?;
    }
    Ok(args)
}

/// An option whose value set is closed: anything outside `allowed` is `invalid_params`,
/// never passed on (the host reads an unknown value as "unset").
fn require_closed(field: &str, value: Option<&str>, allowed: &[&str]) -> Result<(), McpError> {
    match value {
        Some(v) if !allowed.contains(&v) => Err(McpError::invalid_params(
            format!("'{field}' must be one of {allowed:?}, got {v:?}"),
            None,
        )),
        _ => Ok(()),
    }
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
    let existing = doc.verbs.iter().find(|entry| entry.route == route);
    let route_exists = existing.is_some();
    let options_redeploy = route_exists && has_option_arguments(&args);
    // `POST /v1/modules` (a new route, or an options redeploy) ignores If-Match; only
    // `PUT :code` enforces it. Never send an option the host will not honour (D22).
    if host.if_match_set() {
        if !route_exists {
            return Ok((
                crate::admin_tools::if_match_unenforced("deploy_verb creating a NEW route"),
                false,
            ));
        }
        if options_redeploy {
            return Ok((
                crate::admin_tools::if_match_unenforced(
                    "deploy_verb redeploying an existing route with options (it goes through \
                     POST /v1/modules)",
                ),
                false,
            ));
        }
    }

    let tool_name = tools::build_tool_name(&route, multi_host.then_some(host_name));
    let kind = match args.kind {
        VerbKind::Function => "function",
        VerbKind::Action => "action",
    };

    let mut policy_restored = false;
    let mut restore_failure: Option<String> = None;
    let (invocation, created, runs_as_owner) = if !route_exists {
        let params = module_params(&route, kind, &args, None);
        let owner = args.runs_as.as_deref() == Some("owner");
        let invocation = host
            .post_module_params(&params, &args.language, &args.source)
            .await;
        (invocation, true, owner)
    } else if !options_redeploy {
        let owner = existing.and_then(|e| e.verb.runs_as.as_deref()) == Some("owner");
        let invocation = host.put_code(&route, &args.language, &args.source).await;
        (invocation, false, owner)
    } else {
        // The "V2" redeploy: `POST /v1/modules` replaces every declaration, so rebuild
        // them from the verb's own descriptor and override only what was given.
        let descriptor = match read_descriptor(host, &route).await {
            Ok(d) => d,
            Err(refusal) => return Ok((refusal, false)),
        };
        let params = module_params(&route, kind, &args, Some(&descriptor));
        let owner = params.iter().any(|(k, v)| k == "runs_as" && v == "owner");
        // Policy: an owner replacement may reset it (ADR-0108 D3) or keep it; read it
        // before and after, and put the old one back unless the caller set `exec`.
        let before = if args.exec.is_none() {
            match read_policy(host, &route).await {
                Ok(p) => Some(p),
                Err(refusal) => return Ok((refusal, false)),
            }
        } else {
            None
        };
        let invocation = host
            .post_module_params(&params, &args.language, &args.source)
            .await;
        if let (Some(before), Ok(Invocation::Ok { .. })) = (&before, &invocation) {
            match restore_policy(host, &route, before).await {
                Ok(restored) => policy_restored = restored,
                Err(why) => restore_failure = Some(why),
            }
        }
        (invocation, false, owner)
    };
    let invocation = match invocation {
        Ok(invocation) => invocation,
        Err(err) => return tools::host_failure(err).map(|result| (result, false)),
    };

    match invocation {
        Invocation::Ok { body, .. } => {
            let mut warnings = Vec::new();
            if runs_as_owner && uses_llm_global(&args.source) {
                warnings.push(D12_WARNING.to_string());
            }
            let mut result = deploy_success_result(&route, &tool_name, body, created, &warnings);
            if policy_restored {
                if let Some(s) = result.structured_content.as_mut() {
                    s["policyRestored"] = json!(true);
                }
                result.content.push(ContentBlock::text(
                    "The host reset the verb's policy on replacement; the previous policy was \
                     put back."
                        .to_string(),
                ));
            }
            if let Some(why) = restore_failure {
                // The verb IS deployed (so the catalog changed) but its policy is not what
                // it was: never a clean success.
                if let Some(s) = result.structured_content.as_mut() {
                    s["policyRestored"] = json!(false);
                    s["policyRestoreError"] = json!(why);
                }
                result.content.push(ContentBlock::text(format!(
                    "Warning: the verb was redeployed but its policy changed and could not be \
                     put back ({why}). Check its policy with get_verb and set it with \
                     set_verb_policy."
                )));
                result.is_error = Some(true);
            }
            Ok((result, true))
        }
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

/// D12 (upstream ADR-0095 B4), echoed to the model when an owner-run verb uses `llm`.
const D12_WARNING: &str = "Warning: this verb runs as its owner and its source uses the `llm` \
    global. An elevated verb that uses llm makes its execute policy the spend policy of every \
    connector it names (upstream ADR-0095 B4), so keep its execute list narrower than the \
    connector's read grant and never let an agent subject execute it.";

/// Whether `source` references the `llm` global: the identifier `llm` with no identifier
/// character on either side. Textual on purpose (strings and comments over-warn);
/// obfuscated access (`globalThis["l"+"lm"]`) is a documented residual.
fn uses_llm_global(source: &str) -> bool {
    let bytes = source.as_bytes();
    let ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    bytes.windows(3).enumerate().any(|(i, w)| {
        w == b"llm"
            && (i == 0 || !ident(bytes[i - 1]))
            && bytes.get(i + 3).is_none_or(|b| !ident(*b))
    })
}

/// Whether the caller named any declaration: such a redeploy must go through
/// `POST /v1/modules` (a bare `PUT :code` carries none of them). `calls` and `produces`
/// count — a declaration given for an existing route must never be silently ignored.
fn has_option_arguments(args: &DeployArgs) -> bool {
    args.calls.is_some()
        || args.produces.is_some()
        || args.runs_as.is_some()
        || args.invoker.is_some()
        || args.exec.is_some()
        || args.fuel.is_some()
        || args.mem_mb.is_some()
        || args.wall_ms.is_some()
        || args.description.is_some()
        || args.compose.is_some()
        || args.object_data.is_some()
        || args.event.is_some()
        || args.llm.is_some()
}

const INTERFACE_PREFIX: &str = "rest-act:plugin/";

/// The `POST /v1/modules` query for a deploy. `base` is `None` for a new route (only the
/// given arguments are sent) and the verb's descriptor for a redeploy (every declaration
/// is carried over, then the given arguments override). `exec` is sent only when given.
fn module_params(
    route: &str,
    kind: &str,
    args: &DeployArgs,
    base: Option<&Value>,
) -> Vec<(String, String)> {
    let mut p: std::collections::BTreeMap<&str, String> = std::collections::BTreeMap::new();
    if let Some(d) = base {
        let caps = d.get("capabilities");
        if let Some(graph) = d.get("callGraph").and_then(Value::as_array) {
            let verbs: Vec<&str> = graph
                .iter()
                .filter_map(|e| e.get("verb").and_then(Value::as_str))
                .collect();
            if !verbs.is_empty() {
                p.insert("calls", verbs.join(","));
            }
        }
        if let Some(fuel) = caps
            .and_then(|c| c.get("maxComputeUnits"))
            .and_then(Value::as_u64)
        {
            p.insert("fuel", fuel.to_string());
        }
        if let Some(bytes) = caps
            .and_then(|c| c.get("maxMemoryBytes"))
            .and_then(Value::as_u64)
        {
            p.insert("mem_mb", bytes.div_ceil(1024 * 1024).to_string());
        }
        if let Some(secs) = caps
            .and_then(|c| c.get("maxDurationSeconds"))
            .and_then(Value::as_f64)
        {
            p.insert("wall_ms", format!("{}", (secs * 1000.0).round() as u64));
        }
        // A grant the verb does not hold stays withheld: a redeploy never widens.
        if let Some(interfaces) = caps
            .and_then(|c| c.get("interfaces"))
            .and_then(Value::as_array)
        {
            for (param, name) in [
                ("compose", "compose"),
                ("object", "object"),
                ("event", "event"),
                ("llm", "llm"),
            ] {
                let want = format!("{INTERFACE_PREFIX}{name}");
                if !interfaces.iter().any(|i| i.as_str() == Some(&want)) {
                    p.insert(param, "deny".to_string());
                }
            }
        }
        if let Some(v) = d.get("produces").and_then(Value::as_str) {
            p.insert("produces", v.to_string());
        }
        if let Some(v) = d.get("description").and_then(Value::as_str) {
            p.insert("description", v.to_string());
        }
        if d.get("runsAs").and_then(Value::as_str) == Some("owner") {
            p.insert("runs_as", "owner".to_string());
        }
        if d.get("invoker").and_then(Value::as_bool) == Some(true) {
            p.insert("invoker", "1".to_string());
        }
    }
    // Given arguments override. `calls`: an explicit empty list clears the edges on a
    // redeploy and is simply omitted on a create.
    if let Some(calls) = &args.calls {
        match calls_csv(&Some(calls.clone())) {
            Some(csv) => p.insert("calls", csv),
            None => p.remove("calls"),
        };
    }
    for (key, value) in [
        ("produces", args.produces.clone()),
        ("description", args.description.clone()),
        ("runs_as", args.runs_as.clone()),
        ("exec", args.exec.clone()),
        ("fuel", args.fuel.map(|v| v.to_string())),
        ("mem_mb", args.mem_mb.map(|v| v.to_string())),
        ("wall_ms", args.wall_ms.map(|v| v.to_string())),
        ("compose", args.compose.clone()),
        ("object", args.object_data.clone()),
        ("event", args.event.clone()),
        ("llm", args.llm.clone()),
    ] {
        if let Some(v) = value {
            p.insert(key, v);
        }
    }
    match args.invoker {
        // The host accepts only `invoker=1`; `false` is the absence of the grant.
        Some(true) => {
            p.insert("invoker", "1".to_string());
        }
        Some(false) => {
            p.remove("invoker");
        }
        None => {}
    }
    let mut out = vec![
        ("verb".to_string(), route.to_string()),
        ("kind".to_string(), kind.to_string()),
        ("lang".to_string(), args.language.clone()),
    ];
    out.extend(p.into_iter().map(|(k, v)| (k.to_string(), v)));
    out
}

fn refusal(message: String) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({
        "title": "options redeploy refused",
        "detail": message,
    }));
    result.content = vec![ContentBlock::text(message)];
    result
}

/// `GET <route>/meta` -> the verb descriptor. Unreadable is a refusal, never a lossy
/// redeploy.
async fn read_descriptor(host: &HostCall<'_>, route: &str) -> Result<Value, CallToolResult> {
    match host.read_object(&format!("{route}/meta")).await {
        Ok(Invocation::Ok { body, .. }) => Ok(body.get("verb").cloned().unwrap_or(body)),
        Ok(Invocation::Problem(p)) => Err(refusal(format!(
            "an options redeploy needs read on the verb: GET {route}/meta failed ({}). \
             Nothing was changed.",
            p.detail.as_deref().unwrap_or("no detail")
        ))),
        Err(err) => Err(refusal(format!(
            "an options redeploy needs read on the verb: GET {route}/meta failed ({err}). \
             Nothing was changed."
        ))),
    }
}

/// The three policy keys a replacement can reset; `owner` is never written back.
const POLICY_KEYS: [&str; 3] = ["read", "execute", "write"];

async fn read_policy(host: &HostCall<'_>, route: &str) -> Result<Value, CallToolResult> {
    match host.read_object(&format!("{route}/policy")).await {
        Ok(Invocation::Ok { body, .. }) => Ok(body),
        Ok(Invocation::Problem(p)) => Err(refusal(format!(
            "an options redeploy needs read on the verb's policy: GET {route}/policy failed \
             ({}). Nothing was changed.",
            p.detail.as_deref().unwrap_or("no detail")
        ))),
        Err(err) => Err(refusal(format!(
            "an options redeploy needs read on the verb's policy: GET {route}/policy failed \
             ({err}). Nothing was changed."
        ))),
    }
}

/// After the POST: re-read the policy and, if it differs from `before`, put `before`
/// back. `Ok(true)` = restored, `Ok(false)` = nothing to restore.
async fn restore_policy(host: &HostCall<'_>, route: &str, before: &Value) -> Result<bool, String> {
    let after = match host.read_object(&format!("{route}/policy")).await {
        Ok(Invocation::Ok { body, .. }) => body,
        Ok(Invocation::Problem(p)) => {
            return Err(format!(
                "re-reading the policy failed: {}",
                p.detail.as_deref().unwrap_or("no detail")
            ))
        }
        Err(err) => return Err(format!("re-reading the policy failed: {err}")),
    };
    let pick = |v: &Value| -> serde_json::Map<String, Value> {
        POLICY_KEYS
            .iter()
            .filter_map(|k| v.get(*k).map(|x| (k.to_string(), x.clone())))
            .collect()
    };
    let wanted = pick(before);
    if wanted == pick(&after) {
        return Ok(false);
    }
    match host
        .put_object(&format!("{route}/policy"), &Value::Object(wanted))
        .await
    {
        Ok(Invocation::Ok { .. }) => Ok(true),
        Ok(Invocation::Problem(p)) => Err(format!(
            "putting the previous policy back failed: {}",
            p.detail.as_deref().unwrap_or("no detail")
        )),
        Err(err) => Err(format!("putting the previous policy back failed: {err}")),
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

fn deploy_success_result(
    route: &str,
    tool_name: &str,
    host_body: Value,
    created: bool,
    warnings: &[String],
) -> CallToolResult {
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
    let mut content = vec![ContentBlock::text(text)];
    content.extend(warnings.iter().map(|w| ContentBlock::text(w.clone())));
    let mut result = CallToolResult::success(content);
    // D9: `route`/`tool` are ALWAYS present; `host` only when the host's response body
    // is actually meaningful (see `meaningful_host_body`) — an empty-204 PUT redeploy
    // (or a bare `{}` POST-create response) shouldn't clutter every deploy's
    // structured content with a key that never carries anything.
    let mut structured = json!({"route": route, "tool": tool_name, "created": created});
    if !warnings.is_empty() {
        structured["warnings"] = json!(warnings);
    }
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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

/// M9 task 2 (DESIGN.md D23): `deploy_verb` options, declaration-preserving redeploys,
/// the `created` flag and the D12 echo. Written BEFORE the implementation; every test
/// goes through `parse_deploy_args(json)`, never a `DeployArgs` literal, so the tests do
/// not depend on how the implementer shapes the struct.
///
/// The host here is a ROUTE-aware mock (`mock_router`), not an ordered script, so the
/// tests pin WHAT is sent, not how many discoveries precede it, and every await is
/// bounded: a regressed bridge fails an assertion instead of hanging the suite.
#[cfg(test)]
mod m9_deploy_tests {
    use super::*;
    use crate::host::mock::{bounded, json_reply, mock_router, problem_reply, MockHost};
    use crate::host::HostClient;
    use rmcp::model::ErrorCode;
    use std::collections::BTreeMap;

    const ROUTE: &str = "demo:shout";

    fn default_policy() -> Value {
        // The real host renders a single matcher as a bare string, several as an array.
        json!({"owner": "sub:wiz", "read": "public", "execute": "public", "write": "owner"})
    }

    fn widened_policy() -> Value {
        json!({
            "owner": "sub:wiz",
            "read": ["public"],
            "execute": ["sub:wiz", "sub:bob"],
            "write": ["owner", "sub:bob"]
        })
    }

    /// A deployed owner-run verb with every declaration the redeploy must preserve: a
    /// wildcard `calls` edge, limits, a description, `produces`, `runsAs`, `invoker`, and
    /// every grant.
    fn full_descriptor() -> Value {
        json!({
            "name": "shout",
            "kind": "function",
            "binding": "none",
            "capabilities": {
                "world": "plugin-object-compose-event",
                "interfaces": [
                    "rest-act:plugin/host",
                    "rest-act:plugin/compose",
                    "rest-act:plugin/object",
                    "rest-act:plugin/event",
                    "rest-act:plugin/llm",
                    "rest-act:plugin/identity"
                ],
                "networkAccess": "outbound",
                "maxDurationSeconds": 2.0,
                "maxComputeUnits": 5_000_000u64,
                "maxMemoryBytes": 67_108_864u64
            },
            "callGraph": [
                {"verb": "*:accept", "kind": "function"},
                {"verb": "demo:greet", "kind": "function"}
            ],
            "sourceMediaType": "text/javascript",
            "description": "Shouts.",
            "produces": "text/plain",
            "runsAs": "owner",
            "invoker": true
        })
    }

    /// Interfaces of a verb whose compose/event/llm grants were withheld at deploy time.
    fn withheld_descriptor() -> Value {
        let mut d = full_descriptor();
        d["capabilities"]["interfaces"] = json!([
            "rest-act:plugin/host",
            "rest-act:plugin/object",
            "rest-act:plugin/identity"
        ]);
        d["capabilities"]["networkAccess"] = json!("none");
        d
    }

    /// A deliberately plain verb: caller-runs, no extras.
    fn plain_descriptor() -> Value {
        json!({
            "name": "shout",
            "kind": "function",
            "binding": "none",
            "capabilities": {
                "world": "plugin-object-compose-event",
                "interfaces": [
                    "rest-act:plugin/host",
                    "rest-act:plugin/compose",
                    "rest-act:plugin/object",
                    "rest-act:plugin/event",
                    "rest-act:plugin/llm",
                    "rest-act:plugin/identity"
                ],
                "networkAccess": "outbound",
                "maxDurationSeconds": 2.0,
                "maxComputeUnits": 5_000_000u64,
                "maxMemoryBytes": 67_108_864u64
            },
            "callGraph": [],
            "sourceMediaType": "text/javascript"
        })
    }

    /// The fake host's state. `post_resets_policy` models a host that resets the policy on
    /// an owner replacement; `false` models one that preserves it (ADR-0108 D3): verbsmith
    /// must be correct against both.
    struct World {
        descriptor: Option<Value>,
        policy: Value,
        post_resets_policy: bool,
        meta_status: u16,
        put_policy_status: u16,
        post_reply: Option<(u16, String)>,
    }

    impl World {
        fn absent() -> World {
            World {
                descriptor: None,
                policy: default_policy(),
                post_resets_policy: false,
                meta_status: 200,
                put_policy_status: 204,
                post_reply: None,
            }
        }
        fn with(descriptor: Value) -> World {
            World {
                descriptor: Some(descriptor),
                ..World::absent()
            }
        }
    }

    async fn host_for(mut world: World) -> MockHost {
        mock_router(move |req| {
            let path = req.path.split('?').next().unwrap_or("").to_string();
            let meta = format!("/v1/{ROUTE}/meta");
            let policy = format!("/v1/{ROUTE}/policy");
            let code = format!("/v1/{ROUTE}/code");
            match (req.method.as_str(), path.as_str()) {
                ("GET", "/.well-known/restact") => {
                    let verbs: Vec<Value> = world
                        .descriptor
                        .iter()
                        .map(|d| json!({"route": ROUTE, "verb": d}))
                        .collect();
                    json_reply(
                        200,
                        &json!({"service": {"features": ["conditional-requests"]}, "verbs": verbs}),
                    )
                }
                ("GET", p) if p == meta => match (&world.descriptor, world.meta_status) {
                    (Some(d), 200) => json_reply(200, &json!({"route": ROUTE, "verb": d})),
                    (_, status) => problem_reply(if status == 200 { 404 } else { status }, "meta"),
                },
                ("GET", p) if p == policy => json_reply(200, &world.policy),
                ("PUT", p) if p == policy => {
                    if world.put_policy_status == 204 {
                        if let Ok(body) = serde_json::from_slice::<Value>(&req.body) {
                            for key in ["read", "execute", "write"] {
                                if let Some(v) = body.get(key) {
                                    world.policy[key] = v.clone();
                                }
                            }
                        }
                        (204, String::new(), Vec::new())
                    } else {
                        problem_reply(world.put_policy_status, "policy")
                    }
                }
                ("PUT", p) if p == code => (204, String::new(), Vec::new()),
                ("POST", "/v1/modules") => {
                    if let Some((status, body)) = &world.post_reply {
                        return (
                            *status,
                            "content-type: application/problem+json\r\n".to_string(),
                            body.clone().into_bytes(),
                        );
                    }
                    if world.post_resets_policy {
                        world.policy = default_policy();
                    }
                    json_reply(201, &json!({}))
                }
                _ => problem_reply(404, "no such route in the mock"),
            }
        })
        .await
    }

    fn dargs(extra: Value) -> DeployArgs {
        let mut base = json!({
            "object": "demo",
            "verb": "shout",
            "kind": "function",
            "source": "return 1;"
        });
        if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                base.insert(k.clone(), v.clone());
            }
        }
        let map = match base {
            Value::Object(m) => Some(m),
            _ => None,
        };
        parse_deploy_args(map).expect("these arguments are valid")
    }

    async fn deploy(host: &MockHost, extra: Value) -> (CallToolResult, bool) {
        let client = HostClient::new(&host.url, None).unwrap();
        bounded(deploy_impl(
            &client.with_bearer(None),
            dargs(extra),
            "default",
            false,
        ))
        .await
        .expect("deploy_impl returns a result, not a protocol error")
    }

    fn query(req: &crate::host::mock::CapturedRequest) -> BTreeMap<String, String> {
        reqwest::Url::parse(&format!("http://h{}", req.path))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn module_posts(host: &MockHost) -> Vec<crate::host::mock::CapturedRequest> {
        host.requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.starts_with("/v1/modules"))
            .collect()
    }

    fn one_post(host: &MockHost) -> crate::host::mock::CapturedRequest {
        let mut posts = module_posts(host);
        assert_eq!(
            posts.len(),
            1,
            "exactly one POST /v1/modules, got: {:?}",
            host.requests()
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect::<Vec<_>>()
        );
        posts.remove(0)
    }

    fn policy_puts(host: &MockHost) -> Vec<crate::host::mock::CapturedRequest> {
        host.requests()
            .into_iter()
            .filter(|r| r.method == "PUT" && r.path.ends_with("/policy"))
            .collect()
    }

    fn all_text(result: &CallToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|b| b.as_text().map(|t| t.text.clone()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn structured(result: &CallToolResult) -> Value {
        result.structured_content.clone().unwrap_or(Value::Null)
    }

    fn pairs(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// The query a redeploy of `full_descriptor()` must send when nothing is overridden.
    fn full_descriptor_query() -> Vec<(&'static str, &'static str)> {
        vec![
            ("verb", ROUTE),
            ("kind", "function"),
            ("lang", "text/javascript"),
            ("calls", "*:accept,demo:greet"),
            ("fuel", "5000000"),
            ("mem_mb", "64"),
            ("wall_ms", "2000"),
            ("produces", "text/plain"),
            ("description", "Shouts."),
            ("runs_as", "owner"),
            ("invoker", "1"),
        ]
    }

    // --- create: new route --------------------------------------------------------------

    #[tokio::test]
    async fn create_with_runs_as_owner_and_invoker_posts_both_and_reports_created() {
        let host = host_for(World::absent()).await;
        let (result, changed) = deploy(&host, json!({"runs_as": "owner", "invoker": true})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let post = one_post(&host);
        let q = query(&post);
        assert_eq!(q.get("runs_as").map(String::as_str), Some("owner"), "{q:?}");
        assert_eq!(
            q.get("invoker").map(String::as_str),
            Some("1"),
            "the host accepts only invoker=1 (never true), {q:?}"
        );
        assert_eq!(structured(&result)["created"], json!(true));
    }

    #[tokio::test]
    async fn create_sends_every_given_option_and_nothing_it_was_not_given() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(
            &host,
            json!({
                "fuel": 123456, "mem_mb": 32, "wall_ms": 9000,
                "description": "Says it loud.",
                "compose": "deny", "object_data": "deny", "event": "deny", "llm": "deny",
                "exec": "owner", "runs_as": "owner", "invoker": true
            }),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        let want = pairs(&[
            ("verb", ROUTE),
            ("kind", "function"),
            ("lang", "text/javascript"),
            ("fuel", "123456"),
            ("mem_mb", "32"),
            ("wall_ms", "9000"),
            ("description", "Says it loud."),
            ("compose", "deny"),
            ("object", "deny"),
            ("event", "deny"),
            ("llm", "deny"),
            ("exec", "owner"),
            ("runs_as", "owner"),
            ("invoker", "1"),
        ]);
        assert_eq!(q, want);
    }

    #[tokio::test]
    async fn create_without_options_sends_no_option_parameters() {
        let host = host_for(World::absent()).await;
        let (_, _) = deploy(&host, json!({"invoker": false})).await;
        let q = query(&one_post(&host));
        assert_eq!(
            q,
            pairs(&[
                ("verb", ROUTE),
                ("kind", "function"),
                ("lang", "text/javascript")
            ]),
            "invoker:false must be omitted (the host rejects any value but 1), and nothing \
             else may be defaulted in"
        );
    }

    #[tokio::test]
    async fn create_reads_neither_meta_nor_policy_and_never_puts_a_policy() {
        let host = host_for(World::absent()).await;
        let (_, _) = deploy(&host, json!({"wall_ms": 5000})).await;
        for r in host.requests() {
            assert!(
                !r.path.ends_with("/meta") && !r.path.ends_with("/policy"),
                "a create has nothing to preserve: {} {}",
                r.method,
                r.path
            );
        }
    }

    // --- source-only redeploy -------------------------------------------------------------

    #[tokio::test]
    async fn source_only_redeploy_is_a_bare_put_and_created_is_false() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, changed) = deploy(&host, json!({})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let non_discovery: Vec<String> = host
            .requests()
            .iter()
            .filter(|r| !r.path.starts_with("/.well-known"))
            .map(|r| format!("{} {}", r.method, r.path))
            .collect();
        assert_eq!(
            non_discovery,
            vec![format!("PUT /v1/{ROUTE}/code")],
            "a source-only redeploy touches nothing but the code"
        );
        assert_eq!(structured(&result)["created"], json!(false));
    }

    // --- options redeploy (V2): declaration-preserving -------------------------------------

    #[tokio::test]
    async fn options_redeploy_changing_only_wall_ms_changes_only_the_duration() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, changed) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let post = one_post(&host);
        let mut want = pairs(&full_descriptor_query());
        want.insert("wall_ms".into(), "20000".into());
        assert_eq!(
            query(&post),
            want,
            "everything but wall_ms must round-trip from the descriptor: calls (including the \
             `*:accept` wildcard), the other limits, description, produces, runs_as, invoker; \
             no `exec` (the caller gave none) and no grant is withheld (all were granted)"
        );
        assert_eq!(post.body, b"return 1;");
        assert_eq!(structured(&result)["created"], json!(false));
    }

    #[tokio::test]
    async fn options_redeploy_changing_only_description_keeps_the_limits_exactly() {
        let host = host_for(World::with(full_descriptor())).await;
        let (_, _) = deploy(&host, json!({"description": "Louder."})).await;
        let mut want = pairs(&full_descriptor_query());
        want.insert("description".into(), "Louder.".into());
        // maxDurationSeconds 2.0 must come back as wall_ms=2000 (seconds to milliseconds), not
        // 2, 2.0 or dropped; maxMemoryBytes 67108864 as mem_mb=64.
        assert_eq!(query(&one_post(&host)), want);
    }

    #[tokio::test]
    async fn options_redeploy_round_trips_withheld_grants() {
        let host = host_for(World::with(withheld_descriptor())).await;
        let (_, _) = deploy(&host, json!({"wall_ms": 3000})).await;
        let q = query(&one_post(&host));
        for cap in ["compose", "event", "llm"] {
            assert_eq!(
                q.get(cap).map(String::as_str),
                Some("deny"),
                "a grant the verb never had must not be silently widened by a redeploy: {q:?}"
            );
        }
        assert!(
            !q.contains_key("object"),
            "object WAS granted, so nothing is sent: {q:?}"
        );
    }

    #[tokio::test]
    async fn options_redeploy_invoker_false_drops_the_grant_and_runs_as_stays() {
        let host = host_for(World::with(full_descriptor())).await;
        let (_, _) = deploy(&host, json!({"invoker": false})).await;
        let q = query(&one_post(&host));
        assert!(!q.contains_key("invoker"), "{q:?}");
        assert_eq!(q.get("runs_as").map(String::as_str), Some("owner"), "{q:?}");
    }

    #[tokio::test]
    async fn options_redeploy_can_add_runs_as_to_a_plain_verb() {
        let host = host_for(World::with(plain_descriptor())).await;
        let (_, _) = deploy(&host, json!({"runs_as": "owner"})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("runs_as").map(String::as_str), Some("owner"), "{q:?}");
        assert!(!q.contains_key("invoker"), "{q:?}");
        assert!(!q.contains_key("description"), "{q:?}");
    }

    /// Orchestrator ruling 3: `calls`/`produces` named for an EXISTING route are
    /// declarations, never silently dropped by a bare `PUT :code`. They take the options
    /// path (the host's `POST /v1/modules` accepts both) and override the descriptor's.
    #[tokio::test]
    async fn calls_and_produces_on_an_existing_route_are_carried_not_ignored() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, _) = deploy(
            &host,
            json!({"calls": ["demo:wave"], "produces": "text/html"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(
            q.get("calls").map(String::as_str),
            Some("demo:wave"),
            "{q:?}"
        );
        assert_eq!(
            q.get("produces").map(String::as_str),
            Some("text/html"),
            "{q:?}"
        );
        assert_eq!(q.get("wall_ms").map(String::as_str), Some("2000"), "{q:?}");
        assert!(
            host.requests()
                .iter()
                .all(|r| !(r.method == "PUT" && r.path.ends_with("/code"))),
            "not a bare PUT"
        );
    }

    // --- policy: read before and after, restore unless exec was given ----------------------

    #[tokio::test]
    async fn options_redeploy_restores_a_policy_the_host_reset() {
        let mut world = World::with(full_descriptor());
        world.policy = widened_policy();
        world.post_resets_policy = true;
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));

        let puts = policy_puts(&host);
        assert_eq!(puts.len(), 1, "the prior policy is put back exactly once");
        let body: Value = serde_json::from_slice(&puts[0].body).unwrap();
        for key in ["read", "execute", "write"] {
            assert_eq!(body[key], widened_policy()[key], "{key}: {body}");
        }
        assert_eq!(structured(&result)["policyRestored"], json!(true));

        // Order: the policy is read before the POST and again after it.
        let order: Vec<String> = host
            .requests()
            .iter()
            .filter(|r| r.path.ends_with("/policy") || r.path.starts_with("/v1/modules"))
            .map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap_or("")))
            .collect();
        assert_eq!(
            order,
            vec![
                format!("GET /v1/{ROUTE}/policy"),
                "POST /v1/modules".to_string(),
                format!("GET /v1/{ROUTE}/policy"),
                format!("PUT /v1/{ROUTE}/policy"),
            ]
        );
    }

    #[tokio::test]
    async fn options_redeploy_leaves_a_policy_the_host_preserved_alone() {
        let mut world = World::with(full_descriptor());
        world.policy = widened_policy();
        world.post_resets_policy = false;
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(
            policy_puts(&host).is_empty(),
            "nothing changed, so nothing is put back"
        );
        assert_ne!(structured(&result)["policyRestored"], json!(true));
    }

    #[tokio::test]
    async fn options_redeploy_with_exec_sends_it_and_does_not_restore_over_it() {
        let mut world = World::with(full_descriptor());
        world.policy = widened_policy();
        world.post_resets_policy = true;
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"exec": "owner"})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("exec").map(String::as_str), Some("owner"), "{q:?}");
        assert!(
            policy_puts(&host).is_empty(),
            "the caller asked to change the policy; restoring the old one would undo that"
        );
        assert_ne!(structured(&result)["policyRestored"], json!(true));
    }

    #[tokio::test]
    async fn a_failed_policy_restore_is_never_reported_as_a_clean_success() {
        let mut world = World::with(full_descriptor());
        world.policy = widened_policy();
        world.post_resets_policy = true;
        world.put_policy_status = 403;
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_ne!(structured(&result)["policyRestored"], json!(true));
        let text = all_text(&result).to_lowercase();
        assert!(
            result.is_error == Some(true) || text.contains("policy"),
            "the deploy succeeded but the policy was reset and could not be put back; the \
             caller must be told, got: {text}"
        );
        assert!(
            text.contains("policy"),
            "the result must name the policy: {text}"
        );
    }

    // --- refusals ---------------------------------------------------------------------------

    #[tokio::test]
    async fn unreadable_meta_refuses_the_options_redeploy_and_sends_no_post() {
        let mut world = World::with(full_descriptor());
        world.meta_status = 403;
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(
            all_text(&result).contains("an options redeploy needs read on the verb"),
            "{}",
            all_text(&result)
        );
        assert!(
            module_posts(&host).is_empty() && host.requests().iter().all(|r| r.method == "GET"),
            "a lossy redeploy must never be attempted: {:?}",
            host.requests()
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn a_non_owner_exec_on_a_replacement_surfaces_the_hosts_400() {
        let mut world = World::with(full_descriptor());
        world.post_reply = Some((
            400,
            r#"{"status":400,"restact_code":"invalid-input","detail":"exec is a policy shorthand; a non-owner redeploy may not change policy this way"}"#
                .to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"exec": "public"})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert_eq!(structured(&result)["status"], json!(400));
        assert!(
            all_text(&result).contains("policy shorthand"),
            "the host's reason must reach the caller: {}",
            all_text(&result)
        );
        assert!(
            policy_puts(&host).is_empty(),
            "a refused deploy must not trigger a policy restore"
        );
    }

    /// `POST /v1/modules` ignores If-Match, so an options redeploy cannot honour it either
    /// (SPEC-GAPS (k), the 2026-10-03 ruling): refused, never sent, never silently
    /// unconditional.
    #[tokio::test]
    async fn options_redeploy_with_if_match_is_refused_and_nothing_is_written() {
        let host = host_for(World::with(full_descriptor())).await;
        let client = HostClient::new(&host.url, None).unwrap();
        let options = crate::host::RequestOptions {
            if_match: Some("\"e1\"".to_string()),
            ..Default::default()
        };
        let (result, changed) = bounded(deploy_impl(
            &client.with_bearer(None).with_options(options),
            dargs(json!({"wall_ms": 20000})),
            "default",
            false,
        ))
        .await
        .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(
            all_text(&result).contains("does not enforce"),
            "{}",
            all_text(&result)
        );
        assert!(
            host.requests().iter().all(|r| r.method == "GET"),
            "nothing may be written"
        );
    }

    #[test]
    fn invalid_option_values_are_invalid_params_at_parse_time() {
        for bad in [
            json!({"runs_as": "root"}),
            json!({"runs_as": "caller"}),
            json!({"exec": "everyone"}),
            json!({"invoker": "yes"}),
            // Only "deny" exists: a "grant"/"allow" would be silently swallowed while a
            // redeploy keeps the withheld grant, the confidently-false case.
            json!({"compose": "allow"}),
            json!({"object_data": "grant"}),
            json!({"event": ""}),
            json!({"llm": true}),
            json!({"fuel": -1}),
            json!({"mem_mb": "big"}),
            json!({"wall_ms": 1.5}),
            json!({"description": 7}),
        ] {
            let mut base = json!({"object":"demo","verb":"shout","kind":"function","source":"x"});
            if let (Some(b), Some(e)) = (base.as_object_mut(), bad.as_object()) {
                for (k, v) in e {
                    b.insert(k.clone(), v.clone());
                }
            }
            let map = base.as_object().cloned();
            let err = parse_deploy_args(map)
                .map(|_| ())
                .expect_err(&format!("{bad} must be refused"));
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{bad}");
        }
    }

    // --- D12: an elevated verb that uses llm ------------------------------------------------

    const LLM_SOURCE: &str = "function invoke(i) { return llm.complete({prompt: String(i)}); }";

    fn d12_warnings(result: &CallToolResult) -> Vec<String> {
        structured(result)
            .get("warnings")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The one sentence the model must read: it names `llm`, the spend consequence, the
    /// `execute` policy and the connector.
    fn assert_d12_warning(result: &CallToolResult) {
        let warnings = d12_warnings(result);
        assert_eq!(warnings.len(), 1, "exactly one D12 warning: {warnings:?}");
        let w = warnings[0].to_lowercase();
        for needle in ["llm", "execute", "spend", "connector"] {
            assert!(w.contains(needle), "warning must mention {needle:?}: {w}");
        }
        assert!(
            all_text(result).to_lowercase().contains("spend"),
            "the warning must be in the model-visible text too, not only structuredContent: {}",
            all_text(result)
        );
        assert_ne!(
            result.is_error,
            Some(true),
            "the warning is non-blocking: {}",
            all_text(result)
        );
    }

    fn assert_no_warning(result: &CallToolResult) {
        assert!(
            d12_warnings(result).is_empty(),
            "{:?}",
            d12_warnings(result)
        );
        assert!(
            !all_text(result).to_lowercase().contains("spend policy"),
            "{}",
            all_text(result)
        );
    }

    #[tokio::test]
    async fn d12_warns_when_a_new_owner_verb_uses_llm() {
        let host = host_for(World::absent()).await;
        let (result, changed) =
            deploy(&host, json!({"runs_as": "owner", "source": LLM_SOURCE})).await;
        assert!(changed, "the warning never blocks the deploy");
        assert_eq!(module_posts(&host).len(), 1);
        assert_d12_warning(&result);
    }

    #[tokio::test]
    async fn d12_is_silent_for_runs_as_without_llm() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(
            &host,
            json!({"runs_as": "owner", "source": "function invoke(i){ return 1; }"}),
        )
        .await;
        assert_no_warning(&result);
    }

    #[tokio::test]
    async fn d12_is_silent_for_llm_without_runs_as() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(&host, json!({"source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    #[tokio::test]
    async fn d12_matches_the_llm_global_not_a_substring_of_another_word() {
        for source in [
            "function invoke(i){ return 'hellmouth' + allmighty(); }",
            "function invoke(i){ var llmx = 1; return llmx; }",
        ] {
            let host = host_for(World::absent()).await;
            let (result, _) = deploy(&host, json!({"runs_as": "owner", "source": source})).await;
            assert_no_warning(&result);
        }
        for source in [
            "function invoke(i){ const l = llm; return l.complete({}); }",
            "function invoke(i){ return globalThis.llm.complete({}); }",
        ] {
            let host = host_for(World::absent()).await;
            let (result, _) = deploy(&host, json!({"runs_as": "owner", "source": source})).await;
            assert_d12_warning(&result);
        }
    }

    /// The verb is ALREADY owner-run: a source-only redeploy (a bare PUT, no options) that
    /// adds `llm` is the exact path a bridge that only looked at the arguments would miss.
    /// The runs-as is known from discovery's descriptor.
    #[tokio::test]
    async fn d12_warns_on_a_source_only_redeploy_of_an_existing_owner_verb() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, _) = deploy(&host, json!({"source": LLM_SOURCE})).await;
        assert!(module_posts(&host).is_empty(), "still a bare PUT");
        assert_d12_warning(&result);
    }

    #[tokio::test]
    async fn d12_is_silent_on_a_source_only_redeploy_of_a_caller_run_verb() {
        let host = host_for(World::with(plain_descriptor())).await;
        let (result, _) = deploy(&host, json!({"source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    #[tokio::test]
    async fn d12_warns_on_an_options_redeploy_of_an_existing_owner_verb() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, _) = deploy(&host, json!({"wall_ms": 20000, "source": LLM_SOURCE})).await;
        assert_d12_warning(&result);
    }

    #[tokio::test]
    async fn d12_warns_when_an_options_redeploy_makes_a_plain_verb_owner_run() {
        let host = host_for(World::with(plain_descriptor())).await;
        let (result, _) = deploy(&host, json!({"runs_as": "owner", "source": LLM_SOURCE})).await;
        assert_d12_warning(&result);
    }
}
