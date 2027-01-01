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

use crate::mcp::problem::ProblemExt;
use crate::mcp::tools;

use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::host::{HostCall, Invocation};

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
    /// Absent means "the verb's own media type" on a redeploy and `text/javascript` on a
    /// create (`DeployArgs::language_or_default`): a schema default would make an
    /// explicit choice undetectable.
    pub language: Option<String>,
    pub source: String,
    #[serde(default)]
    pub calls: Option<Vec<String>>,
    /// Feature tokens the verb needs; `Some([])` clears the list, `None` keeps it.
    #[serde(default)]
    pub requires: Option<Vec<String>>,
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
    pub webhook: Option<String>,
    /// ADR-0137 declared schemas (any JSON Schema value; the host validates the dialect).
    /// `Some(null)` means "declare none"; absent (`None`) keeps what the verb has.
    #[serde(default, deserialize_with = "some_value")]
    pub input_schema: Option<Value>,
    #[serde(default, deserialize_with = "some_value")]
    pub output_schema: Option<Value>,
    /// ADR-0161 HTTP-shaped verb declaration. `Some(false)` is the only way to drop one on a
    /// redeploy; `None` keeps what the verb has.
    pub http: Option<bool>,
    pub request_headers: Option<Vec<String>>,
    /// ADR-0161, feature `verb-http-query`: the query parameters the verb reads; `*` accepts and drops the rest.
    pub request_query: Option<Vec<String>>,
    pub http_produces: Option<Vec<String>>,
    pub redirects: Option<String>,
    /// ADR-0161 D22: the signature scheme and the name of the secret gating the verb; `none` clears it.
    pub verify: Option<String>,
    pub verify_secret: Option<String>,
}

/// Keep an explicit JSON `null` as `Some(Value::Null)` (serde maps it to `None` by default).
fn some_value<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

impl DeployArgs {
    /// The language for a create, or for a redeploy of a verb with no recorded media type.
    pub fn language_or_default(&self) -> String {
        self.language.clone().unwrap_or_else(default_language)
    }
}

impl Default for DeployArgs {
    fn default() -> DeployArgs {
        DeployArgs {
            object: String::new(),
            verb: String::new(),
            kind: VerbKind::Function,
            language: None,
            source: String::new(),
            calls: None,
            requires: None,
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
            webhook: None,
            input_schema: None,
            output_schema: None,
            http: None,
            request_headers: None,
            request_query: None,
            http_produces: None,
            redirects: None,
            verify: None,
            verify_secret: None,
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
    serde_json::from_value(value)
        .map_err(|err| McpError::invalid_params(format!("invalid {tool_name} arguments: {err}"), None))
}

/// Parse a `deploy_verb` `tools/call` argument object. Missing/mistyped fields (a
/// serde deserialization failure) and empty `object`/`verb` both become a clean
/// `invalid_params` `McpError` — never a panic — so a malformed call is a normal MCP
/// protocol error, not a crashed bridge.
pub fn parse_deploy_args(arguments: Option<JsonObject>) -> Result<DeployArgs, McpError> {
    let args: DeployArgs = deserialize_args(arguments, "deploy_verb")?;
    require_non_empty("object", &args.object)?;
    require_non_empty("verb", &args.verb)?;
    require_closed("runs_as", args.runs_as.as_deref(), &["owner", "caller"])?;
    if args.http == Some(false) {
        for (name, given) in [
            ("request_headers", args.request_headers.is_some()),
            ("request_query", args.request_query.is_some()),
            ("http_produces", args.http_produces.is_some()),
            ("redirects", args.redirects.is_some()),
        ] {
            if given {
                return Err(McpError::invalid_params(
                    format!("'http': false drops the HTTP declaration, so it cannot be given with '{name}'"),
                    None,
                ));
            }
        }
    }
    require_closed("redirects", args.redirects.as_deref(), &["none", "same-origin", "listed-origins"])?;
    require_closed("exec", args.exec.as_deref(), &["public", "owner"])?;
    for (name, value) in [("compose", &args.compose), ("object_data", &args.object_data)] {
        require_closed(name, value.as_deref(), &["deny"])?;
    }
    // The host grants these only when the deployment names them, so the tool can say `allow`.
    for (name, value) in [("event", &args.event), ("llm", &args.llm), ("webhook", &args.webhook)] {
        require_closed(name, value.as_deref(), &["allow", "deny"])?;
    }
    Ok(args)
}

/// An option whose value set is closed: anything outside `allowed` is `invalid_params`,
/// never passed on (the host reads an unknown value as "unset").
fn require_closed(field: &str, value: Option<&str>, allowed: &[&str]) -> Result<(), McpError> {
    match value {
        Some(v) if !allowed.contains(&v) => {
            Err(McpError::invalid_params(format!("'{field}' must be one of {allowed:?}, got {v:?}"), None))
        }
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
        return Err(McpError::invalid_params(format!("'{field}' must not be empty"), None));
    }
    Ok(())
}

/// `calls: string[]` -> the per-entry-encoded list the host's `calls=` query param expects; omitted
/// entirely (not sent as `calls=`) when absent or empty: an empty list and no list mean
/// the same thing.
fn calls_csv(calls: &Option<Vec<String>>) -> Option<String> {
    calls.as_ref().filter(|list| !list.is_empty()).map(restact::host::encode_calls)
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
/// `tools/list` (`tools::listed_tool_name`): host-prefixed in multi-host mode, and hashed
/// when another route shares the encoding. Getting this wrong means the announced name
/// doesn't match anything `call_tool` will accept.
pub async fn deploy_impl(
    host: &HostCall<'_>,
    args: DeployArgs,
    host_name: &str,
    multi_host: bool,
) -> Result<(CallToolResult, bool), McpError> {
    // The one safe route builder (D24): refuses a route no URL can address faithfully, for a
    // create (whose route rides in the POST query) as much as a redeploy, before anything is
    // sent, and drops empty object segments.
    let route = crate::mcp::route::verb_route(&args.object, &args.verb)?;

    let doc = match tools::discovery_for_tool(host.discover().await)? {
        Ok(doc) => doc,
        Err(result) => return Ok((result, false)),
    };
    // ADR-0137: a schema is never sent to a host that does not advertise `verb-schemas` (D22).
    if [&args.input_schema, &args.output_schema].iter().any(|s| s.as_ref().is_some_and(|v| !v.is_null()))
        && !doc.service.has_feature(restact::host::VERB_SCHEMAS)
    {
        return Ok((
            refusal(format!(
                "'input_schema'/'output_schema' need a host that advertises the `{}` feature, \
                 which this host does not. Nothing was sent.",
                restact::host::VERB_SCHEMAS
            )),
            false,
        ));
    }
    if (args.verify.is_some() || args.verify_secret.is_some()) && !doc.service.has_feature(WEBHOOK_VERIFICATION) {
        return Ok((
            refusal(format!(
                "'verify' and 'verify_secret' need a host that advertises the \
                 `{WEBHOOK_VERIFICATION}` feature, which this host does not. Nothing was sent."
            )),
            false,
        ));
    }
    let names_http = args.http.is_some()
        || args.request_headers.is_some()
        || args.request_query.is_some()
        || args.http_produces.is_some()
        || args.redirects.is_some();
    if names_http && !doc.service.has_feature(HTTP_VERB_HANDLER) {
        return Ok((
            refusal(format!(
                "'http', 'request_headers', 'http_produces' and 'redirects' need a host that \
                 advertises the `{HTTP_VERB_HANDLER}` feature, which this host does not. \
                 Nothing was sent."
            )),
            false,
        ));
    }
    if args.request_query.is_some() && !doc.service.has_feature(HTTP_VERB_QUERY) {
        return Ok((
            refusal(format!(
                "'request_query' needs a host that advertises the `{HTTP_VERB_QUERY}` feature, which this host \
                 does not. Nothing was sent."
            )),
            false,
        ));
    }
    // The host keys verbs by a normalized route, so compare canonical forms, and from here on
    // address the verb by the route discovery names (never the caller's spelling): an alias
    // of an existing route must not reach the create path, whose POST replaces the verb.
    let wanted = canonical_route(&route);
    let existing = doc.verbs.iter().find(|entry| canonical_route(&entry.route) == wanted);
    let route = existing.map_or(route, |entry| entry.route.clone());
    if args.request_query.is_some()
        && args.http != Some(true)
        && !existing.is_some_and(|entry| entry.verb.http_verb.is_some())
    {
        return Ok((
            refusal(
                "'request_query' declares an HTTP verb's parameters: give 'http': true with it. Nothing was sent."
                    .to_string(),
            ),
            false,
        ));
    }
    let create_only = host.if_none_match_set();
    // Whether the route is an existing verb is decided exactly, never by what `OPTIONS` says
    // alone: `OPTIONS` reports whether a route RESOLVES (an ancestor or a wildcard definition
    // answers for a child route), not whether it is registered. So: (1) listed exactly is
    // existing; (2) otherwise a definition in the caller's own listing that covers the route
    // (a template, or an ancestor, as the host's resolution walks) makes it a create, as it
    // was before verbs were listed per caller; (3) otherwise an unauthenticated `OPTIONS`
    // 200 is a verb the caller cannot see (ADR-0139). An ancestor the caller cannot see still
    // sends a child deploy to `PUT :code`; the host decides (DESIGN.md D19).
    let route_exists = if existing.is_some() {
        true
    } else if create_only || covered_by_listing(&doc, &route) {
        false
    } else {
        match host.route_probe(&route).await {
            Ok(restact::host::RouteProbe::Deployed { .. }) => true,
            Ok(_) => false,
            Err(err) => return tools::host_failure(err).map(|result| (result, false)),
        }
    };
    let born_private = doc.service.has_feature(restact::host::VERB_PRIVATE_DEFAULT);
    let verb_conditional = doc.service.has_feature(restact::host::VERB_CONDITIONAL_REQUESTS);
    let conditional_deployment = doc.service.has_feature(restact::host::VERB_CONDITIONAL_DEPLOYMENT);
    let advertised_reference = doc.service.has_feature(restact::host::VERB_REFERENCE_DEPLOYMENT);
    let options_redeploy = route_exists && !create_only && has_option_arguments(&args);
    // `If-None-Match: *` is create-only and `If-Match` is a conditional replacement: they
    // contradict each other, so naming both is a refusal rather than a guess.
    if create_only && host.if_match_set() {
        return Ok((
            refusal(
                "'if_none_match' (create-only) and 'if_match' (conditional replacement) cannot \
                 be combined: create-only creates the verb or changes nothing, and a conditional \
                 replacement is a redeploy with if_match. Nothing was sent."
                    .to_string(),
            ),
            false,
        ));
    }
    // Never send an option the host will not honour (D22): a create takes no If-Match here,
    // and the two redeploys are honoured under different tokens.
    if host.if_match_set() {
        if !route_exists {
            return Ok((crate::mcp::admin_tools::if_match_unenforced("deploy_verb creating a NEW route"), false));
        }
        if options_redeploy {
            let token = restact::host::VERB_CONDITIONAL_DEPLOYMENT;
            if !conditional_deployment {
                return Ok((
                    refusal(format!(
                        "'if_match' on a redeploy that names an option needs the host's `{token}` \
                         feature, which this host does not advertise. Nothing was sent."
                    )),
                    false,
                ));
            }
            // The deployment tag does not cover the policy that `exec` sets (ADR-0108 D15).
            if args.exec.is_some() {
                return Ok((
                    refusal(
                        "'if_match' cannot be combined with 'exec': redeploy without 'exec', then \
                         set 'exec' in a second call. Nothing was sent."
                            .to_string(),
                    ),
                    false,
                ));
            }
        } else if !verb_conditional && !doc.service.has_feature(restact::host::CONDITIONAL_REQUESTS) {
            return Ok((
                tools::option_refusal(
                    "'if_match' on a redeploy of only the source needs the host's `conditional-requests` \
                     or `verb-conditional-requests` feature, which this host does not advertise; the \
                     write was not sent",
                ),
                false,
            ));
        }
    }

    // The name `tools/list` will show, which is not the plain encoding when another route shares it.
    let tool_name = tools::listed_tool_name(&doc, host_name, &route, multi_host);
    let kind = match args.kind {
        VerbKind::Function => "function",
        VerbKind::Action => "action",
    };
    let mut result_kind = args.kind;

    // A create asks the host for create-only whenever it can (D10); `sent_create_only` is
    // whether the `POST` carries `If-None-Match: *`.
    let sent_create_only = (!route_exists || create_only) && (create_only || verb_conditional);
    // Whether the request is `POST /act/modules`, whose 404/405/501 means the host does not
    // offer the reference deployment profile (ADR-0108 D13).
    let mut via_post = true;
    let mut host_gated = existing.is_some_and(|e| e.verb.is_verify_gated());
    let mut defined_over_inherited = false;
    let mut not_taken_over = Vec::new();
    let (invocation, created, runs_as_owner, llm_granted) = if !route_exists || create_only {
        // A create. Under create-only an existing route still goes here, never to a bare
        // `PUT :code` (which would replace it): the host's 412 is the authority, and it also
        // covers a route this caller cannot see.
        let params = module_params(&route, kind, &args.language_or_default(), &args, None);
        if let Err(e) = host.check_module_target(&params) {
            return Ok((tools::target_too_long(&e, "deploy request too long"), false));
        }
        let owner = args.runs_as.as_deref() == Some("owner");
        // The route was absent from discovery, so this deploy must create and never replace
        // a verb another caller made in between (or one this caller cannot see): with the
        // token the host makes that atomic (D10), so the bridge always asks for it.
        let invocation = if sent_create_only {
            host.post_module_params_create_only(&params, &args.language_or_default(), &args.source).await
        } else {
            host.post_module_params(&params, &args.language_or_default(), &args.source).await
        };
        let names_scheme = args.verify.as_deref().is_some_and(|v| v != "none");
        // A new verb holds `llm` only when the deployment allows it (ADR-0205), and the host never
        // grants a function `llm` (the D12 criterion is structural, not a source scan).
        let llm = kind == "action" && args.llm.as_deref() == Some("allow") && !names_scheme;
        (invocation, true, owner, llm)
    } else if options_redeploy {
        if !born_private {
            // `POST /act/modules` on an existing route replaces the verb and, on a host
            // without `verb-private-default`, resets its policy to public until the bridge
            // could put it back: not atomic, so not offered (DESIGN D23). Nothing is sent.
            return Ok((options_redeploy_refused(&args), false));
        }
        // The born-private host keeps an owner's policy on a replacement and lets `exec`
        // override `execute` alone (ADR-0108 D2/D3), so this is ONE request with no window and
        // nothing to read or put back. Every other declaration is re-declared from the upload,
        // so rebuild them from the verb's own descriptor and override only what was given.
        let (mut descriptor, read_tag, inherited) = match read_descriptor(host, &route).await {
            Ok(read) => read,
            Err(refused) => return Ok((refused, false)),
        };
        if inherited {
            not_taken_over = drop_inherited_authority(&mut descriptor, &args);
        }
        let language = args.language.clone().unwrap_or_else(|| {
            existing.and_then(|e| e.verb.source_media_type.clone()).unwrap_or_else(default_language)
        });
        let mut params = module_params(&route, kind, &language, &args, Some(&descriptor));
        // A host without the token would refuse a carried-forward declaration.
        if !doc.service.has_feature(HTTP_VERB_QUERY) {
            params.retain(|(k, _)| k != "request_query");
        }
        if let Err(e) = host.check_module_target(&params) {
            return Ok((tools::target_too_long(&e, "deploy request too long"), false));
        }
        let owner = params.iter().any(|(k, v)| k == "runs_as" && v == "owner");
        // Send the tag of what was just read, so a deploy that landed in between is never undone.
        // The caller's own `if_match` wins, and `exec` takes none.
        let automatic = read_tag.filter(|_| conditional_deployment && !host.if_match_set() && args.exec.is_none());
        defined_over_inherited = inherited;
        let invocation = match &automatic {
            Some(tag) => host.post_module_params_if_match(&params, &language, &args.source, tag).await,
            // The deploy defines the route's own verb, so one defined in between must not be replaced.
            None if inherited && verb_conditional && !host.if_match_set() => {
                host.post_module_params_create_only(&params, &language, &args.source).await
            }
            None => host.post_module_params(&params, &language, &args.source).await,
        };
        // The host keeps the stored grant when the flag is omitted, so read it off the descriptor. A new
        // definition has none: the grant of the inherited verb is not its own.
        let stated = params.iter().find(|(k, _)| k == "llm").map(|(_, v)| v.as_str());
        let held = descriptor
            .get("capabilities")
            .and_then(|c| c.get("interfaces"))
            .and_then(Value::as_array)
            .is_none_or(|i| i.iter().any(|v| v.as_str() == Some("rest-act:plugin/llm")));
        let llm = kind == "action" && (stated == Some("allow") || (stated.is_none() && held && !inherited));
        (invocation, inherited, owner, llm)
    } else {
        via_post = false;
        // A plain code redeploy keeps the verb's own media type unless the caller named one.
        let owner = existing.and_then(|e| e.verb.runs_as.as_deref()) == Some("owner");
        let language = args.language.clone().unwrap_or_else(|| {
            existing.and_then(|e| e.verb.source_media_type.clone()).unwrap_or_else(default_language)
        });
        let invocation = host.put_code(&route, &language, &args.source).await;
        // Source-only: the verb keeps its grants, so read `llm` off its own descriptor (an
        // unreadable capability list is treated as granted: over-warning beats a silent miss).
        let llm = existing.is_none_or(|e| {
            e.verb
                .capabilities
                .as_ref()
                .and_then(|c| c.get("interfaces"))
                .and_then(Value::as_array)
                .is_none_or(|i| i.iter().any(|v| v.as_str() == Some("rest-act:plugin/llm")))
        });
        (invocation, false, owner, llm)
    };
    let invocation = match invocation {
        Ok(Invocation::Problem(p)) if via_post => Invocation::Problem(p.for_deploy()),
        Ok(invocation) => invocation,
        Err(err) => return tools::host_failure(err).map(|result| (result, false)),
    };

    let (method, path) =
        if via_post { ("POST", "/act/modules".to_string()) } else { ("PUT", format!("/act/{route}/code")) };
    // The host took the write, so the catalog is still reported as changed.
    if let Some(why) = tools::not_json_reason(method, &path, true, &invocation) {
        return Ok((tools::unreadable_answer(why), true));
    }

    match invocation {
        Invocation::Ok { status, body, warnings: host_warnings, .. } => {
            let (mut created, mut runs_as_owner, mut llm_granted) = (created, runs_as_owner, llm_granted);
            // A code write answers 201 when it defined the caller's own verb over an inherited one,
            // which keeps the inherited kind, runs as its caller, holds no `llm` and verifies no
            // webhook (ADR-0215).
            if !via_post && status == 201 {
                (created, runs_as_owner, llm_granted, host_gated) = (true, false, false, false);
                result_kind = match body.get("kind").and_then(Value::as_str) {
                    Some("function") => VerbKind::Function,
                    Some("action") => VerbKind::Action,
                    _ => args.kind,
                };
            }
            let mut warnings = Vec::new();
            if runs_as_owner && llm_granted {
                warnings.push(D12_WARNING.to_string());
            }
            if !not_taken_over.is_empty() {
                warnings.push(format!(
                    "Not taken over from the inherited verb: {}. The new verb has only the authority this deploy names.",
                    not_taken_over.join(", ")
                ));
            }
            // The host's own `warnings` array (a deploy answer's, ADR-0161): strings only, one
            // line each and bounded, since they reach the model as text.
            if let Some(list) = body.get("warnings").and_then(Value::as_array) {
                warnings.extend(
                    list.iter().filter_map(Value::as_str).map(|w| {
                        restact::output::sanitize_line(w).chars().take(HOST_WARNING_LIMIT).collect::<String>()
                    }),
                );
            }
            // The host's recorded declaration decides; a body that carries none falls back to what
            // was asked (a named scheme, `none`, else the gate the verb already had).
            let gated = match body.get("http").and_then(Value::as_object) {
                Some(h) => h.get("verify").is_some_and(|v| !v.is_null()),
                None => match args.verify.as_deref() {
                    Some("none") => false,
                    Some(_) => true,
                    None => host_gated,
                },
            };
            let result = deploy_success_result(
                (&route, result_kind),
                tool_name.as_deref(),
                body,
                created,
                &warnings,
                &host_warnings,
                gated,
            );
            Ok((result, true))
        }
        // A REST:ACT problem is the deploy attempt having run and failed at the host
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
            // restact#491: a 503 `unavailable` (validation timed out) is not a verdict on
            // the source, so it never points at the guide; it says to retry instead.
            let is_unavailable = problem.status == Some(503) || problem.restact_code.as_deref() == Some("unavailable");
            let is_invalid_source = !is_unavailable
                && (problem.restact_code.as_deref() == Some("invalid-source") || problem.status == Some(422));
            let problem_status = problem.status;
            let unsupported = (via_post && matches!(problem.status, Some(404 | 405 | 501)))
                .then(|| unsupported_create_note(problem.status, advertised_reference));
            let mut result = problem.into_tool_error();
            if is_invalid_source {
                append_guide_hint(&mut result);
            }
            if is_unavailable {
                result.content.push(ContentBlock::text(
                    "The host answered 503: it is busy or temporarily unavailable, which is not a \
                     verdict on the source. Nothing was stored. Retry the same deploy after the \
                     Retry-After interval."
                        .to_string(),
                ));
            }
            if let Some(note) = unsupported {
                result.content.push(ContentBlock::text(note));
            }
            if options_redeploy && problem_status == Some(412) {
                let why = if defined_over_inherited && !host.if_match_set() {
                    "Somebody else defined a verb at this route since it was read, so nothing was replaced."
                } else {
                    "The verb changed since it was read, so nothing was replaced."
                };
                result
                    .content
                    .push(ContentBlock::text(format!("{why} Read it again with `get_verb` and repeat the deploy.")));
            }
            if sent_create_only && problem_status == Some(412) {
                result.content.push(ContentBlock::text(
                    "The host refused the create because a verb already exists at this route \
                     (create-only: nothing was replaced). To replace its code, redeploy with \
                     `source` only; otherwise pick another name."
                        .to_string(),
                ));
            }
            Ok((result, false))
        }
    }
}

/// The host's registry key for a route, so two spellings the host treats as one verb compare
/// equal. Mirrors `host/src/registry.rs` and `host/src/wasm_exec/types.rs` (a copy: `cli/src/mcp/`
/// does not depend on `restactd`): split on the LAST `:` (`split_route`), drop empty
/// object-path segments (`split_segments`), and read every `{...}` segment as the one
/// wildcard, rendered `{id}` (`parse_pattern`/`render_path`, which is how discovery
/// prints it). A route with no `:` is a verb on the empty object path.
pub(crate) fn canonical_route(route: &str) -> String {
    let (path, verb) = match route.rsplit_once(':') {
        Some((path, verb)) => (path, verb),
        None => ("", route),
    };
    let segments: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| if s.starts_with('{') && s.ends_with('}') { "{id}" } else { s })
        .collect();
    format!("{}:{verb}", segments.join("/"))
}

/// Whether a definition in the caller's own listing covers `route`: same verb name, and its
/// object path is the route's path or one of its ancestors, each segment equal or a wildcard.
/// This mirrors the host's resolution walk (`registry::resolve`), so a route that would
/// inherit a listed verb is a create beside it, not the verb itself.
pub(crate) fn covered_by_listing(doc: &DiscoveryDoc, route: &str) -> bool {
    fn split(route: &str) -> (Vec<String>, String) {
        let canonical = canonical_route(route);
        let (path, verb) = canonical.rsplit_once(':').map_or(("", canonical.as_str()), |(p, v)| (p, v));
        (path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect(), verb.to_string())
    }
    let (segs, verb) = split(route);
    doc.verbs.iter().any(|entry| {
        let (pattern, entry_verb) = split(&entry.route);
        entry_verb == verb
            && pattern.len() <= segs.len()
            && pattern.iter().zip(&segs).all(|(p, c)| p == "{id}" || p == c)
    })
}

/// D12 (upstream ADR-0095 B4), echoed to the model when a verb runs as its owner AND is
/// granted `llm` (structural, from the deploy's own declarations or the verb's descriptor,
/// never from scanning its source).
const D12_WARNING: &str = "Warning: this verb runs as its owner and is granted the `llm` \
    capability. An elevated verb that can use llm makes its execute policy the spend policy of \
    every connector it names, so keep its execute list narrower than the \
    connector's read grant and never let an agent subject execute it. Pass llm: \"deny\" if it \
    does not need an AI connector.";

/// Whether the caller named any declaration: such a redeploy must go through
/// `POST /act/modules` (a bare `PUT :code` carries none of them). `calls` and `produces`
/// count — a declaration given for an existing route must never be silently ignored.
fn has_option_arguments(args: &DeployArgs) -> bool {
    args.calls.is_some()
        || args.requires.is_some()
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
        || args.webhook.is_some()
        || args.input_schema.is_some()
        || args.output_schema.is_some()
        || args.http.is_some()
        || args.request_headers.is_some()
        || args.request_query.is_some()
        || args.http_produces.is_some()
        || args.redirects.is_some()
        || args.verify.is_some()
        || args.verify_secret.is_some()
}

/// The longest host warning, in characters, relayed to the model.
const HOST_WARNING_LIMIT: usize = 512;

const HTTP_VERB_HANDLER: &str = "verb-http-handler";
const HTTP_VERB_QUERY: &str = "verb-http-query";
const WEBHOOK_VERIFICATION: &str = "webhook-verification";

const INTERFACE_PREFIX: &str = "rest-act:plugin/";

/// The `POST /act/modules` query for a deploy. `base` is `None` for a new route (only the
/// given arguments are sent, nothing defaulted in) and the verb's descriptor for an options
/// redeploy (every declaration is carried over, then the given arguments override).
/// `exec` is sent only when given: the host sets `execute` from it and nothing else, and
/// keeps the rest of the owner's policy (ADR-0108 D3).
///
/// A withhold is carried only where the descriptor shows one the owner could have set. A
/// grant a verb does not hold stays withheld (a redeploy never widens), but a FUNCTION is
/// never granted `llm` by the host, so its missing `llm` is the host's own default, not a
/// choice: carrying it would turn a function->action change into an implicit `llm=deny`
/// that removes a capability the new kind has.
fn module_params(
    route: &str,
    kind: &str,
    language: &str,
    args: &DeployArgs,
    base: Option<&Value>,
) -> Vec<(String, String)> {
    let mut p: std::collections::BTreeMap<&str, String> = std::collections::BTreeMap::new();
    if let Some(d) = base {
        let caps = d.get("capabilities");
        // The host clears the list on any POST that omits it, so re-send what it shows.
        if let Some(r) = d.get("requiresFeatures").and_then(Value::as_array) {
            let toks: Vec<&str> = r.iter().filter_map(Value::as_str).collect();
            if !toks.is_empty() {
                p.insert("requires", toks.join(","));
            }
        }
        if let Some(graph) = d.get("callGraph").and_then(Value::as_array) {
            let verbs: Vec<&str> = graph.iter().filter_map(|e| e.get("verb").and_then(Value::as_str)).collect();
            if !verbs.is_empty() {
                p.insert("calls", restact::host::encode_calls(&verbs));
            }
        }
        if let Some(fuel) = caps.and_then(|c| c.get("maxComputeUnits")).and_then(Value::as_u64) {
            p.insert("fuel", fuel.to_string());
        }
        if let Some(bytes) = caps.and_then(|c| c.get("maxMemoryBytes")).and_then(Value::as_u64) {
            p.insert("mem_mb", bytes.div_ceil(1024 * 1024).to_string());
        }
        if let Some(secs) = caps.and_then(|c| c.get("maxDurationSeconds")).and_then(Value::as_f64) {
            p.insert("wall_ms", format!("{}", (secs * 1000.0).round() as u64));
        }
        if let Some(interfaces) = caps.and_then(|c| c.get("interfaces")).and_then(Value::as_array) {
            let was_function = d.get("kind").and_then(Value::as_str) == Some("function");
            for (param, name) in [("compose", "compose"), ("object", "object"), ("event", "event"), ("llm", "llm")] {
                if name == "llm" && was_function {
                    continue;
                }
                let want = format!("{INTERFACE_PREFIX}{name}");
                if !interfaces.iter().any(|i| i.as_str() == Some(&want)) {
                    p.insert(param, "deny".to_string());
                }
            }
        }
        for (param, key) in [("input_schema", "inputSchema"), ("output_schema", "outputSchema")] {
            if let Some(v) = d.get(key) {
                p.insert(param, v.to_string());
            }
        }
        // Sent back, a script's default would be stored as declared and outlive the script.
        let default_produces = restact::http_verb::is_script_default_produces(d, language);
        if let Some(v) = d.get("produces").and_then(Value::as_str).filter(|_| !default_produces) {
            p.insert("produces", v.to_string());
        }
        if let Some(v) = d.get("description").and_then(Value::as_str) {
            p.insert("description", v.to_string());
        }
        // Clearing a gate must not restate the owner for the caller: the host refuses `verify=none`
        // on an owner-run verb unless the deployment states `runs_as` (ADR-0161 D22).
        let clearing_gate = args.verify.as_deref() == Some("none")
            && args.runs_as.is_none()
            && d.get("httpVerb").and_then(|h| h.get("verify")).is_some();
        if d.get("runsAs").and_then(Value::as_str) == Some("owner") && !clearing_gate {
            p.insert("runs_as", "owner".to_string());
        }
        if d.get("invoker").and_then(Value::as_bool) == Some(true) {
            p.insert("invoker", "1".to_string());
        }
        // The host re-declares an HTTP verb from the upload, so the stored declaration rides along.
        if let Some(h) = d.get("httpVerb") {
            p.insert("http", "true".to_string());
            // Discovery lists the verb's `produces` type first, then its `http_produces`; only the
            // latter is sent back, or the list grows by one on every redeploy and keeps a type the
            // deployer replaced. A default is not sent as `produces`, so then only that exact value is
            // left out: the same type with parameters was declared, and nothing else carries it.
            let own = d.get("produces").and_then(Value::as_str).unwrap_or_default();
            let is_own = |n: &str| {
                let base = restact::http_verb::media_base;
                if default_produces {
                    n == own
                } else {
                    base(n) == base(own)
                }
            };
            for (param, key) in [
                ("request_headers", "requestHeaders"),
                ("request_query", "requestQuery"),
                ("http_produces", "produces"),
            ] {
                let names: Vec<&str> = h
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let names: Vec<&str> = names.into_iter().filter(|n| param != "http_produces" || !is_own(n)).collect();
                if !names.is_empty() {
                    p.insert(param, names.join(","));
                }
            }
            if let Some(r) = h.get("redirects").and_then(Value::as_str) {
                p.insert("redirects", r.to_string());
            }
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
    if let Some(r) = &args.requires {
        p.insert("requires", r.join(","));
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
        ("webhook", args.webhook.clone()),
        // Never carried: discovery shows the scheme only, and the host keeps a gate that is omitted.
        ("verify", args.verify.clone()),
        ("verify_secret", args.verify_secret.clone()),
    ] {
        if let Some(v) = value {
            p.insert(key, v);
        }
    }
    // The host requires a new signed receiver to be public and llm-free (ADR-0161 D22), so a create
    // naming a scheme sends both; a redeploy never does (D33). An explicit `exec` or `llm` wins.
    if base.is_none() && args.verify.as_deref().is_some_and(|v| v != "none") {
        p.entry("exec").or_insert_with(|| "public".to_string());
        p.entry("llm").or_insert_with(|| "deny".to_string());
    }
    // A schema is JSON: `null` clears the half (no parameter, nothing carried over).
    for (key, schema) in [("input_schema", &args.input_schema), ("output_schema", &args.output_schema)] {
        match schema {
            Some(Value::Null) => {
                p.remove(key);
            }
            Some(v) => {
                p.insert(key, v.to_string());
            }
            None => {}
        }
    }
    // `http=false` drops the declaration, so it sends no HTTP parameter at all; a list given
    // empty clears what was carried over.
    if args.http == Some(false) {
        for key in ["http", "request_headers", "request_query", "http_produces", "redirects"] {
            p.remove(key);
        }
    } else {
        if args.http == Some(true) {
            p.insert("http", "true".to_string());
        }
        for (key, list) in [
            ("request_headers", &args.request_headers),
            ("request_query", &args.request_query),
            ("http_produces", &args.http_produces),
        ] {
            match list {
                Some(l) if l.is_empty() => {
                    p.remove(key);
                }
                Some(l) => {
                    p.insert(key, l.join(","));
                }
                None => {}
            }
        }
        if let Some(r) = &args.redirects {
            p.insert("redirects", r.clone());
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
        ("lang".to_string(), language.to_string()),
    ];
    out.extend(p.into_iter().map(|(k, v)| (k.to_string(), v)));
    out
}

fn refusal(message: String) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({
        "title": "deploy refused",
        "detail": message,
    }));
    result.content = vec![ContentBlock::text(message)];
    result
}

/// The `deploymentTag` of a `meta` body when the verb is defined at `route` itself. `meta` also answers for an
/// inherited verb, whose tag the host never matches on this route.
pub(crate) fn own_deployment_tag<'a>(meta: &'a JsonObject, route: &str) -> Option<&'a str> {
    if defined_here(meta, route)? {
        meta.get("deploymentTag")?.as_str()
    } else {
        None
    }
}

/// Take out of an inherited verb's descriptor what carries authority, so a new definition has only what its own
/// deploy names. `calls` counts: saving an edge vouches for the owner of the verb it reaches, whose code then runs
/// under this verb's lent authority (ADR-0197). Returns what the inherited verb has and `args` leaves out. `event`
/// and `llm` are never carried as granted, and the host warns about those itself.
fn drop_inherited_authority(descriptor: &mut Value, args: &DeployArgs) -> Vec<&'static str> {
    let mut left = Vec::new();
    let Some(d) = descriptor.as_object_mut() else { return left };
    if d.remove("runsAs").is_some_and(|v| v == "owner") && args.runs_as.is_none() {
        left.push("runs_as=owner");
    }
    if d.remove("invoker").is_some_and(|v| v == true) && args.invoker.is_none() {
        left.push("invoker");
    }
    let edges = d.remove("callGraph");
    if edges.and_then(|v| v.as_array().map(|a| !a.is_empty())) == Some(true) && args.calls.is_none() {
        left.push("calls");
    }
    // `module_params` never carries the gate.
    if d.get("httpVerb").and_then(|h| h.get("verify")).is_some_and(|v| !v.is_null()) && args.verify.is_none() {
        left.push("verify (without it the verb takes unsigned requests)");
    }
    left
}

/// Whether the verb a `meta` body describes is defined at `route` itself. `None` when the body does not say.
fn defined_here(meta: &JsonObject, route: &str) -> Option<bool> {
    let at = meta.get("route").and_then(Value::as_str)?;
    Some(canonical_route(at) == canonical_route(route))
}

/// `GET <route>/meta` -> the verb descriptor, its own deployment tag, if any, and whether `route` only inherits
/// the verb. Unreadable is a refusal, never a lossy redeploy: a replacement that could not carry the verb's
/// declarations would drop them.
async fn read_descriptor(host: &HostCall<'_>, route: &str) -> Result<(Value, Option<String>, bool), CallToolResult> {
    let reply = host.verb_get(route, "meta").await;
    let path = format!("/act/{route}/meta");
    let unreadable = reply.as_ref().ok().and_then(|i| tools::not_json_reason("GET", &path, false, i));
    let why = match reply {
        Ok(Invocation::Ok { body, .. }) => match unreadable {
            Some(why) => why,
            None => {
                let meta = body.as_object();
                let tag = meta.and_then(|m| own_deployment_tag(m, route)).map(str::to_string);
                let inherited = meta.and_then(|m| defined_here(m, route)) == Some(false);
                return Ok((body.get("verb").cloned().unwrap_or(body), tag, inherited));
            }
        },
        Ok(Invocation::Problem(p)) => p.detail.unwrap_or_else(|| "no detail".to_string()),
        Err(err) => tools::host_err_text(&err),
    };
    Err(refusal(format!(
        "an options redeploy needs read on the verb: GET {route}/meta failed ({why}). \
         Nothing was changed."
    )))
}

/// The plain statement for a 404/405/501 on `POST /act/modules` (ADR-0108 D13): the
/// host does not offer the reference deployment profile. Said as a refusal, never as a
/// transient failure, because retrying cannot help.
fn unsupported_create_note(status: Option<u16>, advertised: bool) -> String {
    let status = status.map_or_else(|| "an error".to_string(), |s| format!("HTTP {s}"));
    let token = restact::host::VERB_REFERENCE_DEPLOYMENT;
    let said = if advertised {
        format!("although it advertises `{token}`")
    } else {
        format!("and it does not advertise `{token}`")
    };
    format!(
        "This host refused POST /act/modules ({status}), {said}: it does not accept verb \
         creation through the reference deployment profile. This is a refusal, not a \
         transient failure: do not retry. Verbs on this host are managed another way (its \
         own deployment interface), or not at all."
    )
}

/// The tool error for an options redeploy of an existing route, naming what was asked for.
fn options_redeploy_refused(args: &DeployArgs) -> CallToolResult {
    let named: Vec<&str> = [
        ("calls", args.calls.is_some()),
        ("requires", args.requires.is_some()),
        ("produces", args.produces.is_some()),
        ("runs_as", args.runs_as.is_some()),
        ("invoker", args.invoker.is_some()),
        ("exec", args.exec.is_some()),
        ("fuel", args.fuel.is_some()),
        ("mem_mb", args.mem_mb.is_some()),
        ("wall_ms", args.wall_ms.is_some()),
        ("description", args.description.is_some()),
        ("compose", args.compose.is_some()),
        ("object_data", args.object_data.is_some()),
        ("event", args.event.is_some()),
        ("llm", args.llm.is_some()),
        ("webhook", args.webhook.is_some()),
        ("input_schema", args.input_schema.is_some()),
        ("output_schema", args.output_schema.is_some()),
        ("http", args.http.is_some()),
        ("request_headers", args.request_headers.is_some()),
        ("request_query", args.request_query.is_some()),
        ("http_produces", args.http_produces.is_some()),
        ("redirects", args.redirects.is_some()),
        ("verify", args.verify.is_some()),
        ("verify_secret", args.verify_secret.is_some()),
    ]
    .into_iter()
    .filter_map(|(k, given)| given.then_some(k))
    .collect();
    let message = format!(
        "deploy_verb cannot change {} on an existing verb yet: that replaces the verb through \
         POST /act/modules, and a host that creates verbs public would expose it until its \
         policy is put back. It needs a host that advertises `verb-private-default` (a verb is \
         born owner-only and an owner replacement keeps its policy), which this host does not. \
         Nothing was changed. A redeploy with only `source` (and optionally `language`) still works \
         and keeps the verb's declarations and policy.",
        named.join(", ")
    );
    let mut result = CallToolResult::structured_error(json!({
        "title": "options redeploy not supported",
        "detail": message,
        "options": named,
    }));
    result.content = vec![ContentBlock::text(message)];
    result
}

/// Append a hint line naming the authoring guide to a tool error's text content — see
/// `deploy_impl`'s 422/`invalid-source` branch above. `crate::mcp::guide::GUIDE_URI` is the
/// pinned literal the black-box suite greps for verbatim.
fn append_guide_hint(result: &mut CallToolResult) {
    result.content.push(ContentBlock::text(format!(
        "Hint: read the MCP resource {} for the verb-authoring contract (input/output \
         shapes, name grammar, worked examples) before retrying.",
        crate::mcp::guide::GUIDE_URI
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
    // Same builder as deploy: a route it refuses is never sent (D24).
    let route = crate::mcp::route::verb_route(&args.object, &args.verb)?;

    let invocation = match host.delete_code(&route).await {
        Ok(invocation) => invocation,
        Err(err) => return tools::host_failure(err).map(|result| (result, false)),
    };
    if let Some(why) = tools::not_json_reason("DELETE", &format!("/act/{route}/code"), true, &invocation) {
        return Ok((tools::unreadable_answer(why), true));
    }

    match invocation {
        Invocation::Ok { .. } => {
            // A failed discovery fetch leaves the tool out rather than guessing a name.
            let tool_name =
                host.discover().await.ok().and_then(|doc| tools::listed_tool_name(&doc, host_name, &route, multi_host));
            Ok((delete_success_result(&route, tool_name.as_deref()), true))
        }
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
        Value::Object(map) if map.len() == 1 && map.get("$raw") == Some(&Value::String(String::new())) => None,
        other => Some(other.clone()),
    }
}

fn deploy_success_result(
    (route, kind): (&str, VerbKind),
    tool_name: Option<&str>,
    mut host_body: Value,
    created: bool,
    warnings: &[String],
    host_warnings: &[restact::warning::Warning],
    gated: bool,
) -> CallToolResult {
    // M8: the success text hands the agent BOTH call paths — the dynamic tool name
    // (for clients that honor tools/list_changed and re-list) and an immediate
    // call_function / call_action recipe (for clients whose tool list was cached at connect
    // time and will never show the new tool; see DESIGN.md's M8 section). The pointer is
    // what turns "deployed but uncallable" into a one-call self-verification.
    // A verify-gated verb is no tool and takes no unsigned call, so there is no recipe to give.
    let call_tool = match kind {
        VerbKind::Function => tools::CALL_FUNCTION_TOOL_NAME,
        VerbKind::Action => tools::CALL_ACTION_TOOL_NAME,
    };
    let text = if let (false, None) = (gated, tool_name) {
        // The name tied with another route's, so no tool is listed for this one.
        format!(
            "Deployed '{route}' to the REST:ACT host. No MCP tool is listed for it (its name \
             is claimed by another route); call it with the {call_tool} tool and route '{route}'."
        )
    } else if gated {
        format!(
            "Deployed '{route}' to the REST:ACT host. It is reachable by {}: a call \
             without a valid signature is refused at the host, so it is not an MCP tool.",
            tools::SIGNED_DELIVERIES_ONLY
        )
    } else {
        let tool_name = tool_name.unwrap_or_default();
        format!(
            "Deployed '{route}' to the REST:ACT host. It is now callable as MCP tool \
             '{tool_name}' once tools/list_changed has been picked up — or immediately \
             via the {call_tool} tool with route '{route}' (no tools/list round-trip \
             needed; use that if '{tool_name}' does not appear in your tool list)."
        )
    };
    let mut content = vec![ContentBlock::text(text)];
    content.extend(warnings.iter().map(|w| ContentBlock::text(w.clone())));
    content.extend(host_warnings.iter().map(|w| ContentBlock::text(format!("Warning: {}", w.text()))));
    let mut result = CallToolResult::success(content);
    // D9: `route`/`tool` are present (`tool` not for a verify-gated verb, D33); `host` only when the host's response body
    // is actually meaningful (see `meaningful_host_body`) — an empty-204 PUT redeploy
    // (or a bare `{}` POST-create response) shouldn't clutter every deploy's
    // structured content with a key that never carries anything.
    // The bridge shows a gate's scheme only; the reference and the account behind it stay with the owner.
    if let Some(v) = host_body.pointer_mut("/http/verify").and_then(Value::as_object_mut) {
        v.retain(|k, _| k == "scheme");
    }
    let mut structured = json!({"route": route, "created": created});
    if let (false, Some(tool_name), Some(o)) = (gated, tool_name, structured.as_object_mut()) {
        o.insert("tool".to_string(), json!(tool_name));
    }
    if gated {
        // A verb no tool serves names no tool (the exception to D9).
        if let Some(o) = structured.as_object_mut() {
            o.remove("tool");
        }
        structured["reachable"] = json!(tools::SIGNED_DELIVERIES_ONLY);
    }
    if !warnings.is_empty() || !host_warnings.is_empty() {
        let codes = host_warnings.iter().map(|w| w.code());
        structured["warnings"] = json!(warnings.iter().map(String::as_str).chain(codes).collect::<Vec<_>>());
    }
    if let Some(host) = meaningful_host_body(&host_body) {
        structured["host"] = host;
    }
    result.structured_content = Some(structured);
    result
}

fn delete_success_result(route: &str, tool_name: Option<&str>) -> CallToolResult {
    let text = match tool_name {
        Some(tool_name) => format!(
            "Deleted '{route}' from the REST:ACT host. MCP tool '{tool_name}' will stop \
             being listed once tools/list_changed has been picked up."
        ),
        None => format!("Deleted '{route}' from the REST:ACT host."),
    };
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    let mut structured = json!({"route": route});
    if let (Some(tool_name), Some(o)) = (tool_name, structured.as_object_mut()) {
        o.insert("tool".to_string(), json!(tool_name));
    }
    result.structured_content = Some(structured);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use restact::host::HostClient;
    use restact::testing::mock_sequence;
    use rmcp::model::ErrorCode;

    fn args_map(json: Value) -> Option<JsonObject> {
        match json {
            Value::Object(map) => Some(map),
            _ => panic!("expected a JSON object"),
        }
    }

    const DISCOVERY_WITH_DEMO_SHOUT: &str = r#"{
        "service": {},
        "verbs": [{"route": "demo:shout", "verb": {"name": "shout", "kind": "function"}}]
    }"#;
    const DISCOVERY_EMPTY: &str = r#"{"service": {}, "verbs": []}"#;
    const OPTIONS_404: &[u8] = br#"{"status":404}"#;

    fn text_blocks(result: &CallToolResult) -> Vec<String> {
        result.content.iter().filter_map(|c| c.as_text().map(|t| t.text.clone())).collect()
    }

    fn hint_text(result: &CallToolResult) -> String {
        text_blocks(result).join("\n")
    }

    fn base_deploy_args() -> DeployArgs {
        DeployArgs {
            object: "demo".into(),
            verb: "shout".into(),
            kind: VerbKind::Function,
            language: Some("text/javascript".into()),
            source: "return 1;".into(),
            ..Default::default()
        }
    }

    async fn deploy_creating(warning_header: &str) -> CallToolResult {
        let (url, _h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
            (201, format!("content-type: application/json\r\n{warning_header}"), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let mut args = base_deploy_args();
        args.verb = "get".into();
        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false).await.unwrap();
        assert!(changed);
        result
    }

    async fn host_listing(routes: &'static [&'static str]) -> restact::testing::MockHost {
        restact::testing::mock_router(|req| {
            let path = req.path.split('?').next().unwrap_or("");
            if req.method == "GET" && path == "/.well-known/restact" {
                return restact::testing::json_reply(200, &json!({
                    "service": {},
                    "verbs": routes.iter().map(|r| json!({"route": r, "verb": {"name": "run", "kind": "function"}})).collect::<Vec<_>>()
                }));
            }
            match req.method.as_str() {
                "OPTIONS" => (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404.to_vec()),
                "DELETE" => (204, String::new(), Vec::new()),
                _ => restact::testing::json_reply(200, &json!({})),
            }
        }).await
    }

    #[test]
    fn arg_deserialization_calls_csv_and_meaningful_host_body() {
        let args = parse_deploy_args(args_map(
            json!({"object": "demo", "verb": "shout", "kind": "function", "source": "return 1;"}),
        ))
        .unwrap();
        assert_eq!(args.language_or_default(), "text/javascript");

        assert_eq!(
            parse_deploy_args(args_map(json!({"object": "demo", "kind": "function", "source": "return 1;"})))
                .unwrap_err()
                .code,
            ErrorCode::INVALID_PARAMS
        );
        let empty_obj = parse_deploy_args(args_map(
            json!({"object": "", "verb": "shout", "kind": "function", "source": "return 1;"}),
        ))
        .unwrap_err();
        assert_eq!(empty_obj.code, ErrorCode::INVALID_PARAMS);
        assert!(empty_obj.message.contains("object"));
        assert_eq!(parse_deploy_args(None).unwrap_err().code, ErrorCode::INVALID_PARAMS);
        let misspelt = parse_deploy_args(args_map(
            json!({"object": "demo", "verb": "shout", "kind": "functoin", "source": "return 1;"}),
        ))
        .unwrap_err();
        assert_eq!(misspelt.code, ErrorCode::INVALID_PARAMS);
        assert!(misspelt.message.contains("functoin"), "{}", misspelt.message);

        let empty_verb = parse_delete_args(args_map(json!({"object": "demo", "verb": "  "}))).unwrap_err();
        assert_eq!(empty_verb.code, ErrorCode::INVALID_PARAMS);
        assert!(empty_verb.message.contains("verb"));

        assert_eq!(
            calls_csv(&Some(vec!["demo:greet".into(), "demo:wave".into()])).as_deref(),
            Some("demo%3Agreet,demo%3Awave")
        );
        assert_eq!(calls_csv(&Some(Vec::new())), None);
        assert_eq!(calls_csv(&None), None);

        assert_eq!(meaningful_host_body(&json!({})), None);
        assert_eq!(meaningful_host_body(&json!("")), None);
        assert_eq!(meaningful_host_body(&json!({"$raw": ""})), None);
        assert_eq!(meaningful_host_body(&json!({"id": "abc"})), Some(json!({"id": "abc"})));
    }

    #[tokio::test]
    async fn deploy_put_vs_post_calls_encoding_and_bare_414() {
        // Existing route -> PUT /act/demo:shout/code.
        let (url, h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_WITH_DEMO_SHOUT.as_bytes()),
            (200, "content-type: application/json\r\n".into(), b"{}"),
        ])
        .await;
        let (_, changed) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), base_deploy_args(), "default", false)
                .await
                .unwrap();
        assert!(changed);
        let cap = h.await.unwrap();
        assert_eq!(
            (cap[1].method.as_str(), cap[1].path.as_str(), cap[1].header("content-type")),
            ("PUT", "/act/demo:shout/code", Some("text/javascript"))
        );

        // Missing route -> POST /act/modules? with query params & calls/produces.
        let (url, h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
            (200, "content-type: application/json\r\n".into(), b"{}"),
        ])
        .await;
        let mut args = base_deploy_args();
        args.kind = VerbKind::Action;
        args.calls = Some(vec!["demo:greet".into(), "demo:wave".into()]);
        args.produces = Some("text/plain".into());
        let (_, changed) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), args, "default", false).await.unwrap();
        assert!(changed);
        let p = &h.await.unwrap()[2];
        assert!(
            p.method == "POST"
                && p.path.starts_with("/act/modules?")
                && p.path.contains("verb=demo%3Ashout")
                && p.path.contains("kind=action")
                && p.path.contains("lang=text%2Fjavascript")
                && p.path.contains("calls=demo%3Agreet,demo%3Awave")
                && p.path.contains("produces=text%2Fplain"),
            "{}",
            p.path
        );

        // Comma inside a calls entry is percent-encoded (%2C); separator stays raw comma.
        let (url, h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
            (201, "content-type: application/json\r\n".into(), b"{}"),
        ])
        .await;
        let mut args = base_deploy_args();
        args.kind = VerbKind::Action;
        args.calls = Some(vec!["w,z:fn".into(), "demo:wave".into()]);
        deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), args, "default", false).await.unwrap();
        assert!(h.await.unwrap()[2].path.contains("calls=w%2Cz%3Afn,demo%3Awave"));

        // Bare 414 names query string and proxy.
        let (url, _h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
            (414, String::new(), b""),
        ])
        .await;
        let mut args = base_deploy_args();
        args.kind = VerbKind::Action;
        let (res, _) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), args, "default", false).await.unwrap();
        let text = hint_text(&res);
        assert!(text.contains("query string") && text.contains("server or a proxy in front of it"), "{text}");
    }

    #[tokio::test]
    async fn deploy_restact_warning_header_parsing_and_filtering() {
        let plain = deploy_creating("").await;
        assert!(plain.structured_content.as_ref().unwrap().get("warnings").is_none());
        assert_eq!(text_blocks(&plain).len(), 1);

        let warned = deploy_creating("restact-warning: accessor-read-boundary;verb=get;target=instance\r\n").await;
        assert_ne!(warned.is_error, Some(true));
        assert!(warned.structured_content.as_ref().unwrap()["warnings"]
            .as_array()
            .is_some_and(|w| w.iter().any(|x| x == "accessor-read-boundary")));
        let blocks = text_blocks(&warned);
        assert!(blocks.len() > 1 && blocks.iter().any(|b| b.contains("accessor") && b.contains("read")), "{blocks:?}");

        for value in
            ["pwned-unknown;verb=get", "\"pwned-quoted\"", "accessor-read-boundary;verb=pwned-verb;target=object"]
        {
            let res = deploy_creating(&format!("restact-warning: {value}\r\n")).await;
            let all = format!("{} {:?}", text_blocks(&res).join(" "), res.structured_content);
            assert!(
                !all.contains("pwned") && res.structured_content.unwrap().get("warnings").is_none(),
                "{value}: {all}"
            );
        }
        let long = deploy_creating(&format!(
            "restact-warning: accessor-read-boundary;verb=get;target={}\r\n",
            "A".repeat(2048)
        ))
        .await;
        assert!(!format!("{} {:?}", text_blocks(&long).join(" "), long.structured_content).contains("AAAAAAAA"));
    }

    #[tokio::test]
    async fn unlisted_and_covered_route_probe_rules() {
        // Unlisted but deployed route redeploys via PUT after unauthenticated OPTIONS (both per-call and env bearer).
        for (env_b, call_b, want_put_auth) in
            [(None, Some("bob"), Some("Bearer bob")), (Some("env"), None, Some("Bearer env"))]
        {
            let (url, h) = mock_sequence(vec![
                (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
                (200, "allow: GET, HEAD, OPTIONS\r\n".into(), b""),
                (200, "content-type: application/json\r\n".into(), b"{}"),
            ])
            .await;
            let host = HostClient::new(&url, env_b.map(str::to_string)).unwrap();
            let (_, changed) =
                deploy_impl(&host.with_bearer(call_b), base_deploy_args(), "default", false).await.unwrap();
            assert!(changed);
            let cap = h.await.unwrap();
            assert_eq!((cap[1].method.as_str(), cap[1].header("authorization")), ("OPTIONS", None));
            assert_eq!(
                (cap[2].method.as_str(), cap[2].path.as_str(), cap[2].header("authorization")),
                ("PUT", "/act/demo:shout/code", want_put_auth)
            );
        }

        // Unlisted deployed route with options needs read on /meta.
        let (url, h) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".into(),
                br#"{"service": {"features": ["verb-private-default"]}, "verbs": []}"#,
            ),
            (200, "allow: POST, OPTIONS\r\n".into(), b""),
            (403, "content-type: application/problem+json\r\n".into(), br#"{"status":403,"detail":"read denied"}"#),
        ])
        .await;
        let mut args = base_deploy_args();
        args.kind = VerbKind::Action;
        args.produces = Some("text/plain".into());
        let (res, changed) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(Some("bob")), args, "default", false)
                .await
                .unwrap();
        assert!(!changed && res.is_error == Some(true));
        let cap = h.await.unwrap();
        assert_eq!((cap.len(), cap[2].path.as_str()), (3, "/act/demo:shout/meta"));

        // Route covered by listed ancestor or wildcard template is a create without OPTIONS probe.
        for (listed, deploy_object, deploy_verb) in
            [("demo:shout", "demo/sub", "shout"), ("ws/{id}:rowCreate", "ws/m1", "rowCreate")]
        {
            let route = listed.to_string();
            let host = restact::testing::mock_router(move |req| {
                if req.method == "GET" && req.path == "/.well-known/restact" {
                    return restact::testing::json_reply(
                        200,
                        &json!({"service": {}, "verbs": [{"route": route, "verb": {"name": "x", "kind": "function"}}]}),
                    );
                }
                if req.method == "OPTIONS" {
                    return (200, "allow: GET, HEAD, OPTIONS\r\n".into(), Vec::new());
                }
                (200, "content-type: application/json\r\n".into(), b"{}".to_vec())
            })
            .await;
            let mut args = base_deploy_args();
            args.object = deploy_object.into();
            args.verb = deploy_verb.into();
            let (_, changed) =
                deploy_impl(&HostClient::new(&host.url, None).unwrap().with_bearer(None), args, "default", false)
                    .await
                    .unwrap();
            assert!(changed, "{listed}");
            let seen = host.requests();
            assert!(
                seen.last().unwrap().method == "POST"
                    && seen.last().unwrap().path.starts_with("/act/modules?")
                    && seen.iter().all(|r| r.method != "OPTIONS"),
                "{listed}"
            );
        }

        // Failed probe at transport level is surfaced, never turned into a create.
        let host = restact::testing::mock_router(|req| match req.method.as_str() {
            "GET" => restact::testing::json_reply(200, &json!({"service": {}, "verbs": []})),
            "OPTIONS" => (200, "not a header line\r\n".into(), Vec::new()),
            _ => (201, "content-type: application/json\r\n".into(), b"{}".to_vec()),
        })
        .await;
        if let Ok((res, changed)) = deploy_impl(
            &HostClient::new(&host.url, None).unwrap().with_bearer(None),
            base_deploy_args(),
            "default",
            false,
        )
        .await
        {
            assert!(!changed && res.is_error == Some(true));
        }
        let seen = host.requests();
        assert!(
            seen.iter().any(|r| r.method == "OPTIONS") && seen.iter().all(|r| r.method != "POST" && r.method != "PUT")
        );
    }

    #[tokio::test]
    async fn deploy_and_delete_success_contested_names_and_host_body() {
        // Deploy success names route, encoded tool, call_function, and meaningful host body.
        let (url, _h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
            (200, "content-type: application/json\r\n".into(), br#"{"id": "mod-123"}"#),
        ])
        .await;
        let (res, changed) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), base_deploy_args(), "default", false)
                .await
                .unwrap();
        assert!(changed && res.is_error != Some(true));
        let txt = hint_text(&res);
        assert!(txt.contains("demo:shout") && txt.contains("demo__shout") && txt.contains("call_function"), "{txt}");
        assert!(!txt.contains("invoke_verb") && !txt.contains("call_action"), "{txt}");
        let sc = res.structured_content.unwrap();
        assert_eq!(
            (&sc["route"], &sc["tool"], &sc["host"]),
            (&json!("demo:shout"), &json!("demo__shout"), &json!({"id": "mod-123"}))
        );

        // PUT 204 redeploy omits host key.
        let (url, _h) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".into(), DISCOVERY_WITH_DEMO_SHOUT.as_bytes()),
            (204, String::new(), b""),
        ])
        .await;
        let (res, changed) =
            deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), base_deploy_args(), "default", false)
                .await
                .unwrap();
        assert!(changed);
        let sc = res.structured_content.unwrap();
        assert_eq!((&sc["route"], &sc["tool"], sc.get("host")), (&json!("demo:shout"), &json!("demo__shout"), None));

        // Contested deploy & delete announce hashed tool name.
        let h1 = host_listing(&["team.x/y:run"]).await;
        let mut args = base_deploy_args();
        args.object = "team-x/y".into();
        args.verb = "run".into();
        let (res, changed) =
            deploy_impl(&HostClient::new(&h1.url, None).unwrap().with_bearer(None), args, "default", false)
                .await
                .unwrap();
        assert!(changed && res.is_error != Some(true));
        assert_eq!(res.structured_content.unwrap()["tool"], "team-x_y__run_9a6b6cc39d78b367");

        let h2 = host_listing(&["team.x/y:run", "team-x/y:run"]).await;
        let (res, changed) = delete_impl(
            &HostClient::new(&h2.url, None).unwrap().with_bearer(None),
            DeleteArgs { object: "team-x/y".into(), verb: "run".into() },
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(changed && res.structured_content.unwrap()["tool"] == "team-x_y__run_9a6b6cc39d78b367");

        // Delete success, delete without discovery, delete 404.
        let (url, h) = mock_sequence(vec![
            (204, String::new(), b""),
            (200, "content-type: application/json\r\n".into(), br#"{"service": {}, "verbs": []}"#),
        ])
        .await;
        let (res, changed) = delete_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            DeleteArgs { object: "demo".into(), verb: "shout".into() },
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(
            changed
                && res.is_error != Some(true)
                && hint_text(&res).contains("demo:shout")
                && hint_text(&res).contains("demo__shout")
        );
        assert_eq!((h.await.unwrap()[0].method.as_str(), "/act/demo:shout/code"), ("DELETE", "/act/demo:shout/code"));

        let (url, _h) =
            mock_sequence(vec![(204, String::new(), b""), (500, "content-type: application/json\r\n".into(), b"{}")])
                .await;
        let (res, changed) = delete_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            DeleteArgs { object: "demo".into(), verb: "shout".into() },
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(
            changed && res.is_error != Some(true) && res.structured_content.as_ref().unwrap().get("tool").is_none()
        );
        let dump = format!("{:?}", res.content);
        assert!(!dump.contains("MCP tool") && !dump.contains("demo__shout"));

        let (url, _h) = mock_sequence(vec![(
            404,
            "content-type: application/problem+json\r\n".into(),
            br#"{"status":404,"detail":"no such route"}"#,
        )])
        .await;
        let (res, changed) = delete_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            DeleteArgs { object: "demo".into(), verb: "missing".into() },
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(!changed && res.is_error == Some(true));
    }

    #[tokio::test]
    async fn deploy_error_hints_422_403_and_503() {
        #[allow(clippy::type_complexity)]
        let cases: &[(&str, u16, &str, &[u8], bool, Option<&str>, Option<&str>)] = &[
            (
                "422 invalid-source",
                422,
                "content-type: application/problem+json\r\n",
                br#"{"status":422,"restact_code":"invalid-source","detail":"syntax error"}"#,
                true,
                Some("invalid-source"),
                None,
            ),
            (
                "422 no restact_code",
                422,
                "content-type: application/problem+json\r\n",
                br#"{"status":422,"detail":"unprocessable"}"#,
                true,
                None,
                None,
            ),
            (
                "403 forbidden",
                403,
                "content-type: application/problem+json\r\n",
                br#"{"status":403,"detail":"forbidden"}"#,
                false,
                None,
                None,
            ),
            (
                "503 unavailable",
                503,
                "content-type: application/problem+json\r\nretry-after: 2\r\n",
                br#"{"status":503,"restact_code":"unavailable","detail":"source validation timed out"}"#,
                false,
                Some("unavailable"),
                Some("retry"),
            ),
        ];
        for (label, status, headers, body, want_guide, want_code, want_word) in cases {
            let (url, _h) = mock_sequence(vec![
                (200, "content-type: application/json\r\n".into(), DISCOVERY_EMPTY.as_bytes()),
                (404, "content-type: application/problem+json\r\n".into(), OPTIONS_404),
                (*status, (*headers).into(), *body),
            ])
            .await;
            let mut args = base_deploy_args();
            args.source = "not valid js".into();
            let (res, changed) =
                deploy_impl(&HostClient::new(&url, None).unwrap().with_bearer(None), args, "default", false)
                    .await
                    .unwrap();
            assert!(!changed && res.is_error == Some(true), "{label}");
            let txt = hint_text(&res);
            assert_eq!(txt.contains(crate::mcp::guide::GUIDE_URI), *want_guide, "{label}: {txt}");
            if let Some(code) = want_code {
                assert_eq!(res.structured_content.as_ref().unwrap()["restact_code"], *code, "{label}");
            }
            if let Some(w) = want_word {
                assert!(txt.to_lowercase().contains(w), "{label}: {txt}");
            }
        }
    }
}

#[cfg(test)]
mod m9_deploy_tests {
    use super::*;
    use restact::host::HostClient;
    use restact::testing::{bounded, json_reply, mock_router, problem_reply, MockHost};
    use rmcp::model::ErrorCode;
    use std::collections::BTreeMap;

    const ROUTE: &str = "demo:shout";
    const LLM_SOURCE: &str = "function invoke(i) { return llm.complete({prompt: String(i)}); }";
    const HTTP_KEYS: [&str; 5] = ["http", "request_headers", "http_produces", "redirects", "request_query"];
    const SIGNED_ONLY: &str = "signed deliveries only";
    const SECRET_REF: &str = "ws/1/secrets/hook-key";

    fn default_policy() -> Value {
        json!({"owner": "sub:wiz", "read": "public", "execute": "public", "write": "owner"})
    }

    fn full_descriptor() -> Value {
        json!({
            "name": "shout", "kind": "function", "binding": "none",
            "capabilities": {
                "world": "plugin-object-compose-event",
                "interfaces": ["rest-act:plugin/host", "rest-act:plugin/compose", "rest-act:plugin/object", "rest-act:plugin/event", "rest-act:plugin/llm", "rest-act:plugin/identity"],
                "networkAccess": "outbound", "maxDurationSeconds": 2.0, "maxComputeUnits": 5_000_000u64, "maxMemoryBytes": 67_108_864u64
            },
            "callGraph": [{"verb": "*:accept", "kind": "function"}, {"verb": "demo:greet", "kind": "function"}],
            "sourceMediaType": "text/javascript", "description": "Shouts.", "produces": "text/plain",
            "runsAs": "owner", "invoker": true
        })
    }

    fn plain_descriptor() -> Value {
        json!({
            "name": "shout", "kind": "function", "binding": "none",
            "capabilities": {
                "world": "plugin-object-compose-event",
                "interfaces": ["rest-act:plugin/host", "rest-act:plugin/compose", "rest-act:plugin/object", "rest-act:plugin/event", "rest-act:plugin/llm", "rest-act:plugin/identity"],
                "networkAccess": "outbound", "maxDurationSeconds": 2.0, "maxComputeUnits": 5_000_000u64, "maxMemoryBytes": 67_108_864u64
            },
            "callGraph": [], "sourceMediaType": "text/javascript"
        })
    }

    fn http_descriptor() -> Value {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        d["produces"] = json!("text/plain");
        d["httpVerb"] = json!({"requestHeaders": ["x-a", "x-b"], "produces": ["text/plain", "application/json"], "redirects": "same-origin"});
        d
    }

    fn gated_descriptor() -> Value {
        let mut d = http_descriptor();
        d["httpVerb"]["verify"] = json!({"scheme": "github"});
        d
    }

    fn owner_gated_descriptor() -> Value {
        let mut d = gated_descriptor();
        d["runsAs"] = json!("owner");
        d
    }

    struct World {
        descriptor: Option<Value>,
        policy: Value,
        post_resets_policy: bool,
        meta_status: u16,
        put_policy_status: u16,
        post_reply: Option<(u16, String)>,
        post_ok: Option<Value>,
        /// What `PUT …/code` answers instead of 204. With it set the route also resolves for
        /// `OPTIONS`, as a verb missing from the caller's listing does.
        put_code_reply: Option<(u16, Value)>,
        features: Vec<&'static str>,
        /// The `deploymentTag` that `meta` carries beside `verb`.
        deployment_tag: Option<&'static str>,
        /// The `route` of `meta`: another one for a verb that `ROUTE` only inherits.
        meta_route: &'static str,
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
                post_ok: None,
                put_code_reply: None,
                features: vec!["conditional-requests"],
                deployment_tag: None,
                meta_route: ROUTE,
            }
        }
        fn born_private(mut self) -> World {
            self.features = vec!["conditional-requests", "verb-private-default", "verb-conditional-requests"];
            self
        }
        fn with(descriptor: Value) -> World {
            World { descriptor: Some(descriptor), ..World::absent() }
        }
    }

    fn schema_world(mut w: World) -> World {
        w.features.push("verb-schemas");
        w
    }
    fn http_world(d: Value) -> World {
        let mut w = World::with(d).born_private();
        w.features.push("verb-http-handler");
        w
    }
    fn webhook_features(mut w: World) -> World {
        w.features.push("verb-http-handler");
        w.features.push("webhook-verification");
        w
    }
    fn in_schema() -> Value {
        json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]})
    }
    fn out_schema() -> Value {
        json!({"type": "object", "properties": {"n": {"type": "integer"}}})
    }

    async fn host_for(mut world: World) -> MockHost {
        mock_router(move |req| {
            let path = req.path.split('?').next().unwrap_or("").to_string();
            let meta = format!("/act/{ROUTE}/meta");
            let policy = format!("/act/{ROUTE}/policy");
            let code = format!("/act/{ROUTE}/code");
            match (req.method.as_str(), path.as_str()) {
                ("GET", "/.well-known/restact") => {
                    let verbs: Vec<Value> =
                        world.descriptor.iter().map(|d| json!({"route": ROUTE, "verb": d})).collect();
                    json_reply(200, &json!({"service": {"features": world.features}, "verbs": verbs}))
                }
                ("GET", p) if p == meta => match (&world.descriptor, world.meta_status) {
                    (Some(d), 200) => {
                        let mut meta = json!({"route": world.meta_route, "verb": d});
                        if let Some(tag) = world.deployment_tag {
                            meta["deploymentTag"] = json!(tag);
                        }
                        json_reply(200, &meta)
                    }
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
                ("OPTIONS", p) if world.put_code_reply.is_some() && p == format!("/act/{ROUTE}") => {
                    (204, "allow: POST, OPTIONS\r\n".into(), Vec::new())
                }
                ("PUT", p) if p == code => match &world.put_code_reply {
                    Some((status, body)) => json_reply(*status, body),
                    None => (204, String::new(), Vec::new()),
                },
                ("POST", "/act/modules") => {
                    if let Some((status, body)) = &world.post_reply {
                        return (
                            *status,
                            "content-type: application/problem+json\r\n".into(),
                            body.clone().into_bytes(),
                        );
                    }
                    if world.post_resets_policy {
                        world.policy = default_policy();
                    }
                    json_reply(201, &world.post_ok.clone().unwrap_or(json!({})))
                }
                _ => problem_reply(404, "no such route in the mock"),
            }
        })
        .await
    }

    fn dargs(extra: Value) -> DeployArgs {
        let mut base = json!({"object": "demo", "verb": "shout", "kind": "function", "source": "return 1;"});
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in e {
                b.insert(k.clone(), v.clone());
            }
        }
        parse_deploy_args(base.as_object().cloned()).expect("valid args")
    }

    fn parse(extra: Value) -> Result<DeployArgs, McpError> {
        let mut base = json!({"object": "demo", "verb": "shout", "kind": "action", "source": "x"});
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            b.extend(e.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        parse_deploy_args(base.as_object().cloned())
    }

    async fn deploy(host: &MockHost, extra: Value) -> (CallToolResult, bool) {
        deploy_with(host, restact::host::RequestOptions::default(), extra).await
    }

    async fn deploy_with(
        host: &MockHost,
        options: restact::host::RequestOptions,
        extra: Value,
    ) -> (CallToolResult, bool) {
        let client = HostClient::new(&host.url, None).unwrap();
        bounded(deploy_impl(&client.with_bearer(None).with_options(options), dargs(extra), "default", false))
            .await
            .expect("deploy_impl ok")
    }

    fn query(req: &restact::testing::CapturedRequest) -> BTreeMap<String, String> {
        reqwest::Url::parse(&format!("http://h{}", req.path))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn module_posts(host: &MockHost) -> Vec<restact::testing::CapturedRequest> {
        host.requests().into_iter().filter(|r| r.method == "POST" && r.path.starts_with("/act/modules")).collect()
    }

    fn one_post(host: &MockHost) -> restact::testing::CapturedRequest {
        let mut posts = module_posts(host);
        assert_eq!(
            posts.len(),
            1,
            "expected 1 POST /act/modules, got {:?}",
            host.requests().iter().map(|r| format!("{} {}", r.method, r.path)).collect::<Vec<_>>()
        );
        posts.remove(0)
    }

    fn requests_except_discovery(host: &MockHost) -> Vec<String> {
        host.requests()
            .iter()
            .filter(|r| !r.path.starts_with("/.well-known"))
            .map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap_or("")))
            .collect()
    }

    fn all_text(result: &CallToolResult) -> String {
        result.content.iter().filter_map(|b| b.as_text().map(|t| t.text.clone())).collect::<Vec<_>>().join("\n")
    }

    fn structured(result: &CallToolResult) -> Value {
        result.structured_content.clone().unwrap_or(Value::Null)
    }

    fn pairs(items: &[(&str, &str)]) -> BTreeMap<String, String> {
        items.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    fn http_query(q: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        q.iter().filter(|(k, _)| HTTP_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn query_world(d: Option<Value>, token: bool) -> World {
        let mut w = match d {
            Some(d) => World::with(d).born_private(),
            None => World::absent().born_private(),
        };
        w.features.push("verb-http-handler");
        if token {
            w.features.push("verb-http-query");
        }
        w
    }

    fn query_descriptor(names: &[&str]) -> Value {
        let mut d = http_descriptor();
        d["httpVerb"]["requestQuery"] = json!(names);
        d
    }

    fn request_query_of(host: &MockHost) -> Option<String> {
        query(&one_post(host)).get("request_query").cloned()
    }

    #[tokio::test]
    async fn request_query_is_declared_gated_and_carried_over_a_redeploy() {
        // A new HTTP verb declares its names, one comma list.
        let h = host_for(query_world(None, true)).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "http": true, "request_query": ["a", "*"]})).await;
        assert!(res.is_error != Some(true) && changed, "{}", all_text(&res));
        assert_eq!(request_query_of(&h).as_deref(), Some("a,*"));

        // It needs http, and a host with the token; both refuse before anything is sent.
        let h = host_for(query_world(None, true)).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "request_query": ["a"]})).await;
        assert!(
            res.is_error == Some(true) && !changed && all_text(&res).contains("request_query"),
            "{}",
            all_text(&res)
        );
        assert!(module_posts(&h).is_empty(), "nothing was sent");

        let h = host_for(query_world(None, false)).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "http": true, "request_query": ["a"]})).await;
        let t = all_text(&res);
        assert!(res.is_error == Some(true) && !changed && t.contains("verb-http-query"), "{t}");
        assert!(module_posts(&h).is_empty(), "nothing was sent");

        // An options redeploy keeps the stored names; a given list replaces them; an empty one clears them.
        let h = host_for(query_world(Some(query_descriptor(&["a", "b"])), true)).await;
        deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        assert_eq!(request_query_of(&h).as_deref(), Some("a,b"), "carried forward");

        let h = host_for(query_world(Some(query_descriptor(&["a", "b"])), true)).await;
        deploy(&h, json!({"kind": "action", "request_query": ["c"]})).await;
        assert_eq!(request_query_of(&h).as_deref(), Some("c"));

        let h = host_for(query_world(Some(query_descriptor(&["a", "b"])), true)).await;
        deploy(&h, json!({"kind": "action", "request_query": []})).await;
        assert_eq!(request_query_of(&h), None, "an empty list clears the declaration");

        let h = host_for(query_world(Some(query_descriptor(&["a", "b"])), true)).await;
        deploy(&h, json!({"kind": "action", "http": false})).await;
        assert_eq!(request_query_of(&h), None, "http=false drops the declaration with the rest");

        // A host that lacks the token never gets a carried-forward declaration it would refuse.
        let h = host_for(query_world(Some(query_descriptor(&["a", "b"])), false)).await;
        let (res, _) = deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        assert!(res.is_error != Some(true), "{}", all_text(&res));
        assert_eq!(request_query_of(&h), None);
    }

    #[test]
    fn request_query_arguments_parse_as_a_list_of_strings() {
        assert!(parse(json!({"http": true, "request_query": ["a", "*"]})).is_ok());
        for bad in [json!({"request_query": "a"}), json!({"request_query": [1]})] {
            let err = parse(bad.clone()).unwrap_err();
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{bad}");
        }
    }

    fn verify_query(q: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        q.iter().filter(|(k, _)| k.starts_with("verify")).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn d12_warnings(result: &CallToolResult) -> Vec<String> {
        structured(result)
            .get("warnings")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_string)).collect())
            .unwrap_or_default()
    }

    fn assert_d12_warning(result: &CallToolResult) {
        let warnings = d12_warnings(result);
        assert_eq!(warnings.len(), 1, "expected 1 D12 warning: {warnings:?}");
        let w = warnings[0].to_lowercase();
        for needle in ["llm", "execute", "spend", "connector"] {
            assert!(w.contains(needle), "{needle}: {w}");
        }
        assert!(all_text(result).to_lowercase().contains("spend") && result.is_error != Some(true));
    }

    fn assert_no_warning(result: &CallToolResult) {
        assert!(d12_warnings(result).is_empty(), "{:?}", d12_warnings(result));
        assert!(!all_text(result).to_lowercase().contains("spend policy"), "{}", all_text(result));
    }

    #[tokio::test]
    async fn create_options_defaults_and_language() {
        let host = host_for(World::absent()).await;
        let (res, changed) = deploy(&host, json!({"runs_as": "owner", "invoker": true})).await;
        assert!(res.is_error != Some(true) && changed && structured(&res)["created"] == json!(true));
        let q = query(&one_post(&host));
        assert_eq!(
            (q.get("runs_as").map(String::as_str), q.get("invoker").map(String::as_str)),
            (Some("owner"), Some("1"))
        );

        let host = host_for(World::absent()).await;
        let (res, _) = deploy(
            &host,
            json!({
                "fuel": 123456, "mem_mb": 32, "wall_ms": 9000, "description": "Says it loud.",
                "compose": "deny", "object_data": "deny", "event": "deny", "llm": "deny",
                "exec": "owner", "runs_as": "owner", "invoker": true
            }),
        )
        .await;
        assert_ne!(res.is_error, Some(true));
        assert_eq!(
            query(&one_post(&host)),
            pairs(&[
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
            ])
        );

        // invoker=false omitted; no meta/policy reads; default & custom language.
        let host = host_for(World::absent()).await;
        deploy(&host, json!({"invoker": false})).await;
        assert_eq!(
            query(&one_post(&host)),
            pairs(&[("verb", ROUTE), ("kind", "function"), ("lang", "text/javascript")])
        );
        assert!(host.requests().iter().all(|r| !r.path.ends_with("/meta") && !r.path.ends_with("/policy")));

        let host = host_for(World::absent()).await;
        deploy(&host, json!({"language": "text/x-custom"})).await;
        let post = one_post(&host);
        assert_eq!(
            (query(&post).get("lang").map(String::as_str), post.header("content-type")),
            (Some("text/x-custom"), Some("text/x-custom"))
        );
    }

    #[tokio::test]
    async fn source_only_redeploy_and_legacy_options_refusals() {
        let host = host_for(World::with(full_descriptor())).await;
        let (res, changed) = deploy(&host, json!({})).await;
        assert!(res.is_error != Some(true) && changed && structured(&res)["created"] == json!(false));
        assert_eq!(requests_except_discovery(&host), vec![format!("PUT /act/{ROUTE}/code")]);

        // Source-only keeps descriptor's media type unless language is given.
        let mut desc = full_descriptor();
        desc["sourceMediaType"] = json!("text/x-custom");
        let h1 = host_for(World::with(desc.clone())).await;
        deploy(&h1, json!({})).await;
        assert_eq!(
            h1.requests().into_iter().find(|r| r.method == "PUT").unwrap().header("content-type"),
            Some("text/x-custom")
        );
        let h2 = host_for(World::with(desc)).await;
        deploy(&h2, json!({"language": "text/javascript"})).await;
        assert_eq!(
            h2.requests().into_iter().find(|r| r.method == "PUT").unwrap().header("content-type"),
            Some("text/javascript")
        );

        // Every option on existing route without verb-private-default is refused, nothing sent.
        for extra in [
            json!({"runs_as": "owner"}),
            json!({"invoker": true}),
            json!({"invoker": false}),
            json!({"exec": "owner"}),
            json!({"exec": "public"}),
            json!({"fuel": 1000}),
            json!({"mem_mb": 16}),
            json!({"wall_ms": 20000}),
            json!({"description": "Louder."}),
            json!({"compose": "deny"}),
            json!({"object_data": "deny"}),
            json!({"event": "deny"}),
            json!({"llm": "deny"}),
            json!({"calls": ["demo:wave"]}),
            json!({"calls": []}),
            json!({"produces": "text/html"}),
        ] {
            let host = host_for(World::with(full_descriptor())).await;
            let (res, changed) = deploy(&host, extra.clone()).await;
            let key = extra.as_object().and_then(|m| m.keys().next().cloned()).unwrap_or_default();
            assert!(res.is_error == Some(true) && !changed, "{extra}");
            assert!(all_text(&res).contains(&key) && all_text(&res).contains("source"), "{extra}: {}", all_text(&res));
            assert!(requests_except_discovery(&host).is_empty(), "{extra}");
        }

        // Without verb-private-default (even with verb-conditional-requests) refusal names the token.
        let mut world = World::with(full_descriptor());
        world.features = vec!["conditional-requests", "verb-conditional-requests"];
        let host = host_for(world).await;
        let (res, changed) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert!(
            res.is_error == Some(true)
                && !changed
                && all_text(&res).contains("verb-private-default")
                && requests_except_discovery(&host).is_empty()
        );

        // Options redeploy with If-Match refused, nothing written.
        let host = host_for(World::with(full_descriptor())).await;
        let (res, changed) = deploy_with(
            &host,
            restact::host::RequestOptions { if_match: Some("\"e1\"".into()), ..Default::default() },
            json!({"wall_ms": 20000}),
        )
        .await;
        assert!(res.is_error == Some(true) && !changed && all_text(&res).contains(DEPLOY_TOKEN));
        assert!(host.requests().iter().all(|r| r.method == "GET"));
    }

    #[tokio::test]
    async fn canonical_route_and_alias_template_spellings() {
        for (raw, want) in [
            ("a:b:c", "a:b:c"),
            (":bulk", ":bulk"),
            ("noColon", ":noColon"),
            ("//a//b/:v", "a/b:v"),
            ("demo/:shout", "demo:shout"),
            ("t/{wsid}/x/{y}:v", "t/{id}/x/{id}:v"),
            ("t/a{b}:v", "t/a{b}:v"),
            ("a:x//y:v", "a:x/y:v"),
            ("/c:d//e/:v", "c:d/e:v"),
            ("t/{b:v", "t/{b:v"),
            ("t/b}:v", "t/b}:v"),
            ("a:v ", "a:v "),
            ("a:Shout", "a:Shout"),
            ("A/b:v", "A/b:v"),
            ("demo/../demo:v", "demo/../demo:v"),
            ("demo/./demo:v", "demo/./demo:v"),
        ] {
            assert_eq!(canonical_route(raw), want, "{raw}");
        }
        assert_ne!(canonical_route("a:v"), canonical_route("a:w"));
        assert_ne!(canonical_route("a/b:v"), canonical_route("a/c:v"));
        assert_ne!(canonical_route("c:d/e:v"), canonical_route("c/d/e:v"));
        assert_ne!(canonical_route("t/{b:v"), canonical_route("t/{id}:v"));
        assert_ne!(canonical_route("a:v "), canonical_route("a:v"));
        assert_ne!(canonical_route("a:Shout"), canonical_route("a:shout"));
        assert_ne!(canonical_route("A/b:v"), canonical_route("a/b:v"));
        assert_ne!(canonical_route("a /b:v"), canonical_route("a/b:v"));

        for alias in ["demo/", "/demo", "demo//", "//demo//"] {
            let h1 = host_for(World::with(full_descriptor())).await;
            let (r1, c1) = deploy(&h1, json!({"object": alias, "wall_ms": 3000})).await;
            assert!(r1.is_error == Some(true) && !c1 && module_posts(&h1).is_empty(), "{alias}");
            let h2 = host_for(World::with(full_descriptor())).await;
            let (r2, c2) = deploy(&h2, json!({"object": alias})).await;
            assert!(
                r2.is_error != Some(true)
                    && c2
                    && module_posts(&h2).is_empty()
                    && structured(&r2)["created"] == json!(false),
                "{alias}"
            );
            assert!(
                h2.requests().iter().any(|r| r.method == "PUT" && r.path == format!("/act/{ROUTE}/code")),
                "{alias}"
            );
        }

        for alias in ["things/{wsid}", "things/{id}/", "/things/{id}", "things//{x}"] {
            let host = mock_router(move |req| {
                let path = req.path.split('?').next().unwrap_or("");
                match (req.method.as_str(), path) {
                    ("GET", "/.well-known/restact") => json_reply(200, &json!({"service": {}, "verbs": [{"route": "things/{id}:inc", "verb": {"name": "inc", "kind": "function", "runsAs": "owner", "sourceMediaType": "text/javascript"}}]})),
                    ("PUT", p) if p.ends_with("/code") => (204, String::new(), Vec::new()),
                    ("POST", _) => json_reply(201, &json!({})),
                    _ => problem_reply(404, "mock"),
                }
            }).await;
            let client = HostClient::new(&host.url, None).unwrap();
            let mk = |extra: Value| {
                let mut m = json!({"object": alias, "verb": "inc", "kind": "function", "source": "return 1;"});
                if let (Some(b), Some(e)) = (m.as_object_mut(), extra.as_object()) {
                    b.extend(e.clone());
                }
                parse_deploy_args(m.as_object().cloned()).unwrap()
            };
            assert_eq!(
                bounded(deploy_impl(&client.with_bearer(None), mk(json!({"wall_ms": 9})), "default", false))
                    .await
                    .unwrap()
                    .0
                    .is_error,
                Some(true),
                "{alias}"
            );
            assert_ne!(
                bounded(deploy_impl(&client.with_bearer(None), mk(json!({})), "default", false))
                    .await
                    .unwrap()
                    .0
                    .is_error,
                Some(true),
                "{alias}"
            );
            assert!(
                module_posts(&host).is_empty()
                    && host.requests().iter().any(|q| q.method == "PUT"
                        && q.path.replace("%7B", "{").replace("%7D", "}") == "/act/things/{id}:inc/code"),
                "{alias}"
            );
        }
    }

    #[test]
    fn option_http_and_verify_argument_parsing() {
        for ok in [
            json!({"runs_as": "caller"}),
            json!({"runs_as": "owner"}),
            json!({"http": true}),
            json!({"http": false}),
            json!({"http": true, "request_headers": ["x-a", "accept"], "http_produces": ["text/plain"], "redirects": "same-origin"}),
            json!({"redirects": "none"}),
            json!({"redirects": "listed-origins"}),
            json!({"request_headers": []}),
            json!({"verify": "github", "verify_secret": SECRET_REF}),
        ] {
            parse(ok.clone()).unwrap_or_else(|e| panic!("{ok}: {e:?}"));
        }
        for bad in [
            json!({"runs_as": "root"}),
            json!({"exec": "everyone"}),
            json!({"invoker": "yes"}),
            json!({"compose": "allow"}),
            json!({"object_data": "grant"}),
            json!({"event": ""}),
            json!({"llm": true}),
            json!({"fuel": -1}),
            json!({"mem_mb": "big"}),
            json!({"wall_ms": 1.5}),
            json!({"description": 7}),
            json!({"http": "yes"}),
            json!({"redirects": "any-origin"}),
            json!({"redirects": true}),
            json!({"request_headers": "x-a"}),
            json!({"request_headers": [1]}),
            json!({"http_produces": "text/plain"}),
            json!({"verify": 1}),
            json!({"verify_secret": ["a"]}),
        ] {
            assert_eq!(
                parse(bad.clone()).map(|_| ()).expect_err(&format!("{bad}")).code,
                ErrorCode::INVALID_PARAMS,
                "{bad}"
            );
        }
        for other in [
            json!({"request_headers": ["x-a"]}),
            json!({"http_produces": ["text/plain"]}),
            json!({"redirects": "none"}),
        ] {
            let mut args = other.as_object().cloned().unwrap_or_default();
            args.insert("http".into(), json!(false));
            let err = parse(Value::Object(args)).map(|_| ()).expect_err("contradiction");
            let k = other.as_object().unwrap().keys().next().unwrap();
            assert!(
                err.code == ErrorCode::INVALID_PARAMS && err.message.contains("http") && err.message.contains(k),
                "{}",
                err.message
            );
        }
    }

    #[tokio::test]
    async fn d12_llm_spend_warning_matrix() {
        for source in [LLM_SOURCE, "function invoke(i){ return 1; }"] {
            let host = host_for(World::absent()).await;
            let (res, changed) =
                deploy(&host, json!({"kind": "action", "runs_as": "owner", "llm": "allow", "source": source})).await;
            assert!(changed && module_posts(&host).len() == 1);
            assert_d12_warning(&res);
        }
        for (label, extra) in [
            ("owner action omits llm", json!({"kind": "action", "runs_as": "owner", "source": LLM_SOURCE})),
            (
                "owner action denies llm",
                json!({"kind": "action", "runs_as": "owner", "llm": "deny", "source": LLM_SOURCE}),
            ),
            ("owner function", json!({"runs_as": "owner", "source": LLM_SOURCE})),
            ("caller action", json!({"kind": "action", "source": LLM_SOURCE})),
        ] {
            let host = host_for(World::absent()).await;
            let (res, _) = deploy(&host, extra).await;
            assert_no_warning(&res);
            let _ = label;
        }
        // Source-only redeploy follows descriptor's llm grant & runsAs.
        let h = host_for(World::with(full_descriptor())).await;
        let (r, _) = deploy(&h, json!({"source": "function invoke(i){ return 1; }"})).await;
        assert!(module_posts(&h).is_empty());
        assert_d12_warning(&r);

        let mut no_llm = full_descriptor();
        no_llm["capabilities"]["interfaces"]
            .as_array_mut()
            .unwrap()
            .retain(|v| v.as_str() != Some("rest-act:plugin/llm"));
        let h = host_for(World::with(no_llm.clone())).await;
        assert_no_warning(&deploy(&h, json!({"source": LLM_SOURCE})).await.0);

        let h = host_for(World::with(plain_descriptor())).await;
        assert_no_warning(&deploy(&h, json!({"source": LLM_SOURCE})).await.0);

        // Options redeploy follows resulting grant.
        no_llm["kind"] = json!("action");
        let h = host_for(World::with(no_llm).born_private()).await;
        let (r, _) = deploy(&h, json!({"kind": "action", "wall_ms": 1500})).await;
        assert_ne!(r.is_error, Some(true));
        assert_no_warning(&r);

        let h = host_for(World::with(full_descriptor()).born_private()).await;
        assert_d12_warning(&deploy(&h, json!({"kind": "action", "wall_ms": 1500})).await.0);
    }

    #[tokio::test]
    async fn born_private_options_redeploy_carry_over_and_refusals() {
        // One replacing POST, never touches policy; carries every unnamed declaration.
        let host = host_for(World::with(full_descriptor()).born_private()).await;
        let (res, changed) = deploy(&host, json!({"description": "Louder."})).await;
        assert!(
            res.is_error != Some(true)
                && changed
                && structured(&res)["created"] == json!(false)
                && structured(&res)["policyRestored"] != json!(true)
        );
        assert_eq!(
            requests_except_discovery(&host),
            vec![format!("GET /act/{ROUTE}/meta"), "POST /act/modules".into()]
        );
        assert_eq!(
            query(&one_post(&host)),
            pairs(&[
                ("verb", ROUTE),
                ("kind", "function"),
                ("lang", "text/javascript"),
                ("calls", "*:accept,demo:greet"),
                ("fuel", "5000000"),
                ("mem_mb", "64"),
                ("wall_ms", "2000"),
                ("description", "Louder."),
                ("produces", "text/plain"),
                ("runs_as", "owner"),
                ("invoker", "1"),
            ])
        );

        // Explicit withholds carried (compose/object, action llm), but fn->action does not invent llm=deny.
        let mut d1 = plain_descriptor();
        d1["kind"] = json!("action");
        d1["capabilities"]["interfaces"] =
            json!(["rest-act:plugin/host", "rest-act:plugin/event", "rest-act:plugin/llm", "rest-act:plugin/identity"]);
        let h = host_for(World::with(d1).born_private()).await;
        deploy(&h, json!({"kind": "action", "wall_ms": 3000})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("compose").map(String::as_str), q.get("object").map(String::as_str)),
            (Some("deny"), Some("deny"))
        );
        assert!(!q.contains_key("event") && !q.contains_key("llm"));

        let mut d2 = plain_descriptor();
        d2["kind"] = json!("action");
        d2["capabilities"]["interfaces"] = json!([
            "rest-act:plugin/host",
            "rest-act:plugin/compose",
            "rest-act:plugin/object",
            "rest-act:plugin/event",
            "rest-act:plugin/identity"
        ]);
        let h = host_for(World::with(d2.clone()).born_private()).await;
        deploy(&h, json!({"kind": "action", "wall_ms": 3000})).await;
        assert_eq!(query(&one_post(&h)).get("llm").map(String::as_str), Some("deny"));

        d2["kind"] = json!("function");
        let h = host_for(World::with(d2).born_private()).await;
        deploy(&h, json!({"kind": "action", "description": "now an action"})).await;
        let q = query(&one_post(&h));
        assert!(q.get("kind").map(String::as_str) == Some("action") && !q.contains_key("llm"));

        // exec overrides inside POST without policy write; media type preserved.
        let mut dm = full_descriptor();
        dm["sourceMediaType"] = json!("text/x-custom");
        let h = host_for(World::with(dm).born_private()).await;
        let (res, _) = deploy(&h, json!({"exec": "public"})).await;
        assert_ne!(res.is_error, Some(true));
        let post = one_post(&h);
        assert_eq!(
            (
                post.header("content-type"),
                query(&post).get("lang").map(String::as_str),
                query(&post).get("exec").map(String::as_str)
            ),
            (Some("text/x-custom"), Some("text/x-custom"), Some("public"))
        );
        assert!(requests_except_discovery(&h).iter().all(|r| !r.ends_with("/policy")));

        // Unreadable meta (403) refuses before POST; host 400 refusal relays verbatim.
        let mut w403 = World::with(full_descriptor()).born_private();
        w403.meta_status = 403;
        let h = host_for(w403).await;
        let (res, changed) = deploy(&h, json!({"wall_ms": 20000})).await;
        assert!(
            res.is_error == Some(true)
                && !changed
                && all_text(&res).contains("an options redeploy needs read on the verb")
                && module_posts(&h).is_empty()
        );

        let mut w400 = World::with(full_descriptor()).born_private();
        w400.post_reply = Some((
            400,
            r#"{"type":"about:blank","title":"invalid","status":400,"detail":"exec is owner-only"}"#.into(),
        ));
        let h = host_for(w400).await;
        let (res, changed) = deploy(&h, json!({"exec": "public"})).await;
        assert!(
            res.is_error == Some(true)
                && !changed
                && query(&one_post(&h)).get("exec").map(String::as_str) == Some("public")
                && all_text(&res).contains("exec is owner-only")
        );
    }

    const DEPLOY_TOKEN: &str = "verb-conditional-deployment";
    const META_TAG: &str = "\"tag-of-meta\"";
    const CALLER_TAG: &str = "\"tag-of-caller\"";

    /// A born-private host with the deployment token whose `meta` carries [`META_TAG`].
    fn tagged_world(descriptor: Value) -> World {
        let mut w = World::with(descriptor).born_private();
        w.features.push(DEPLOY_TOKEN);
        w.deployment_tag = Some(META_TAG);
        w
    }

    fn if_match(tag: &str) -> restact::host::RequestOptions {
        restact::host::RequestOptions { if_match: Some(tag.into()), ..Default::default() }
    }

    fn precondition_failed(mut w: World) -> World {
        w.post_reply = Some((
            412,
            r#"{"type":"about:blank","title":"precondition failed","status":412,"restact_code":"precondition-failed"}"#
                .into(),
        ));
        w
    }

    #[tokio::test]
    async fn an_options_redeploy_sends_the_callers_if_match_over_the_tag_of_meta() {
        let h = host_for(tagged_world(full_descriptor())).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({"wall_ms": 3000})).await;
        assert!(res.is_error != Some(true) && changed, "{}", all_text(&res));
        assert_eq!(one_post(&h).header("if-match"), Some(CALLER_TAG));
        assert!(h.requests().iter().all(|r| r.method != "PUT"), "{:?}", h.requests());
    }

    #[tokio::test]
    async fn an_options_redeploy_with_if_match_and_no_token_is_refused_naming_it() {
        // The tag in `meta` does not stand in for the token.
        let mut w = tagged_world(full_descriptor());
        w.features.retain(|f| *f != DEPLOY_TOKEN);
        let h = host_for(w).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({"wall_ms": 3000})).await;
        assert!(res.is_error == Some(true) && !changed && all_text(&res).contains(DEPLOY_TOKEN), "{}", all_text(&res));
        assert!(h.requests().iter().all(|r| r.method == "GET"), "{:?}", h.requests());
    }

    #[tokio::test]
    async fn if_match_with_exec_is_refused_and_says_to_set_exec_in_a_second_call() {
        let h = host_for(tagged_world(full_descriptor())).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({"exec": "public"})).await;
        let said = all_text(&res);
        assert!(res.is_error == Some(true) && !changed, "{said}");
        assert!(said.contains("exec") && said.contains("second call"), "{said}");
        assert!(h.requests().iter().all(|r| r.method == "GET"), "{:?}", h.requests());
    }

    #[tokio::test]
    async fn if_match_on_a_new_route_stays_refused_and_a_source_redeploy_still_puts_it() {
        let mut absent = World::absent().born_private();
        absent.features.push(DEPLOY_TOKEN);
        let h = host_for(absent).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({})).await;
        assert!(res.is_error == Some(true) && !changed, "{}", all_text(&res));
        assert!(module_posts(&h).is_empty(), "{:?}", h.requests());

        let h = host_for(tagged_world(plain_descriptor())).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({})).await;
        assert!(res.is_error != Some(true) && changed, "{}", all_text(&res));
        let sent: Vec<_> = h.requests().into_iter().filter(|r| r.method != "GET").collect();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].method == "PUT" && sent[0].path.ends_with("/code"), "{sent:?}");
        assert_eq!(sent[0].header("if-match"), Some(CALLER_TAG));
    }

    #[tokio::test]
    async fn an_options_redeploy_sends_the_tag_it_read_unless_exec_token_or_tag_is_missing() {
        let h = host_for(tagged_world(full_descriptor())).await;
        let (res, _) = deploy(&h, json!({"wall_ms": 3000})).await;
        assert_ne!(res.is_error, Some(true), "{}", all_text(&res));
        assert_eq!(one_post(&h).header("if-match"), Some(META_TAG));

        let h = host_for(tagged_world(full_descriptor())).await;
        deploy(&h, json!({"exec": "public"})).await;
        assert_eq!(one_post(&h).header("if-match"), None, "the tag does not cover the policy that exec sets");
        assert_eq!(one_post(&h).header("if-none-match"), None, "the verb is the route's own");

        let mut no_token = tagged_world(full_descriptor());
        no_token.features.retain(|f| *f != DEPLOY_TOKEN);
        let h = host_for(no_token).await;
        deploy(&h, json!({"wall_ms": 3000})).await;
        assert_eq!(one_post(&h).header("if-match"), None);

        let mut no_tag = tagged_world(full_descriptor());
        no_tag.deployment_tag = None;
        let h = host_for(no_tag).await;
        deploy(&h, json!({"wall_ms": 3000})).await;
        assert_eq!(one_post(&h).header("if-match"), None);
    }

    /// [`tagged_world`] whose `ROUTE` only inherits the verb.
    fn inheriting_world(descriptor: Value) -> World {
        World { meta_route: "other:verb", ..tagged_world(descriptor) }
    }

    #[tokio::test]
    async fn an_options_deploy_over_an_inherited_verb_is_a_create() {
        for extra in [json!({"wall_ms": 3000}), json!({"exec": "public"})] {
            let h = host_for(inheriting_world(full_descriptor())).await;
            let (res, changed) = deploy(&h, extra.clone()).await;
            assert!(res.is_error != Some(true) && changed, "{extra}: {}", all_text(&res));
            let post = one_post(&h);
            assert_eq!(post.header("if-match"), None, "{extra}: the host compares at the exact route only");
            assert_eq!(post.header("if-none-match"), Some("*"), "{extra}");
            assert_eq!(structured(&res)["created"], json!(true), "{extra}");
        }

        let h = host_for(tagged_world(full_descriptor())).await;
        let (res, _) = deploy(&h, json!({"wall_ms": 3000})).await;
        assert_eq!(one_post(&h).header("if-none-match"), None, "the verb is the route's own");
        assert_eq!(structured(&res)["created"], json!(false));
    }

    #[tokio::test]
    async fn an_options_deploy_over_an_inherited_verb_sends_create_only_only_under_its_token() {
        let mut w = inheriting_world(full_descriptor());
        w.features.retain(|f| *f != "verb-conditional-requests");
        let h = host_for(w).await;
        let (res, _) = deploy(&h, json!({"wall_ms": 3000})).await;
        assert_eq!(one_post(&h).header("if-none-match"), None);
        assert_eq!(structured(&res)["created"], json!(true));

        // The caller's own tag stays the one precondition: the host refuses the two together.
        let h = host_for(inheriting_world(full_descriptor())).await;
        deploy_with(&h, if_match(CALLER_TAG), json!({"wall_ms": 3000})).await;
        let post = one_post(&h);
        assert_eq!((post.header("if-match"), post.header("if-none-match")), (Some(CALLER_TAG), None));
    }

    #[tokio::test]
    async fn a_412_over_an_inherited_verb_says_somebody_else_defined_one() {
        let h = host_for(precondition_failed(inheriting_world(full_descriptor()))).await;
        let (res, changed) = deploy(&h, json!({"wall_ms": 3000})).await;
        let said = all_text(&res);
        assert!(res.is_error == Some(true) && !changed, "{said}");
        for part in ["Somebody else defined", "nothing was replaced", "get_verb"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(!said.contains("changed since") && !said.contains("pick another name"), "{said}");
        assert_eq!(module_posts(&h).len(), 1, "{:?}", h.requests());
    }

    #[tokio::test]
    async fn a_definition_over_an_inherited_verb_does_not_hold_its_llm_grant() {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        d["capabilities"] = json!({"interfaces": ["rest-act:plugin/llm"]});
        for (world, warned) in [(tagged_world(d.clone()), true), (inheriting_world(d.clone()), false)] {
            let h = host_for(world).await;
            let (res, _) = deploy(&h, json!({"kind": "action", "runs_as": "owner"})).await;
            assert_ne!(res.is_error, Some(true), "{}", all_text(&res));
            assert_eq!(!d12_warnings(&res).is_empty(), warned, "{}", all_text(&res));
        }
    }

    #[tokio::test]
    async fn a_definition_over_an_inherited_verb_takes_over_no_authority_it_was_not_given() {
        let sent = |h: &MockHost| {
            let q = query(&one_post(h));
            ["runs_as", "invoker", "calls"].map(|k| q.get(k).cloned().unwrap_or_default())
        };
        let (all, edges) = ("runs_as=owner, invoker, calls", "*:accept,demo:greet");
        let mut gated = full_descriptor();
        gated["kind"] = json!("action");
        gated["httpVerb"] = json!({"verify": {"scheme": "github"}});
        for (descriptor, extra, expected, named) in [
            (full_descriptor(), json!({"wall_ms": 3000}), ["", "", ""], all),
            (
                gated,
                json!({"kind": "action", "wall_ms": 3000}),
                ["", "", ""],
                "runs_as=owner, invoker, calls, verify (without it the verb takes unsigned requests)",
            ),
            (full_descriptor(), json!({"runs_as": "owner"}), ["owner", "", ""], "invoker, calls"),
            (full_descriptor(), json!({"invoker": true}), ["", "1", ""], "runs_as=owner, calls"),
            (full_descriptor(), json!({"calls": ["demo:greet"]}), ["", "", "demo:greet"], "runs_as=owner, invoker"),
            (full_descriptor(), json!({"runs_as": "caller", "invoker": false, "calls": []}), ["caller", "", ""], ""),
            (plain_descriptor(), json!({"wall_ms": 3000}), ["", "", ""], ""),
        ] {
            let h = host_for(inheriting_world(descriptor)).await;
            let (res, changed) = deploy(&h, extra.clone()).await;
            assert!(res.is_error != Some(true) && changed, "{extra}: {}", all_text(&res));
            assert_eq!(sent(&h), expected, "{extra}");
            let said: Vec<String> = d12_warnings(&res).into_iter().filter(|w| w.contains("Not taken over")).collect();
            if named.is_empty() {
                assert!(said.is_empty(), "{extra}: {said:?}");
            } else {
                let list = format!("inherited verb: {named}.");
                assert!(said.len() == 1 && said[0].contains(&list), "{extra}: {said:?}");
                assert!(all_text(&res).contains(&list), "{extra}: {}", all_text(&res));
            }
        }

        let h = host_for(tagged_world(full_descriptor())).await;
        let (res, _) = deploy(&h, json!({"wall_ms": 3000})).await;
        assert_eq!(sent(&h), ["owner", "1", edges], "the route's own verb keeps them");
        assert!(!all_text(&res).contains("Not taken over"), "{}", all_text(&res));
    }

    #[tokio::test]
    async fn a_source_redeploy_with_if_match_needs_a_token_for_the_code_tag() {
        let mut w = tagged_world(plain_descriptor());
        w.features = vec![DEPLOY_TOKEN];
        let h = host_for(w).await;
        let (res, changed) = deploy_with(&h, if_match(CALLER_TAG), json!({})).await;
        let said = all_text(&res);
        assert!(res.is_error == Some(true) && !changed, "{said}");
        for token in ["`conditional-requests`", "`verb-conditional-requests`"] {
            assert!(said.contains(token), "{token}: {said}");
        }
        assert!(h.requests().iter().all(|r| r.method == "GET"), "{:?}", h.requests());
    }

    #[tokio::test]
    async fn a_412_to_an_options_redeploy_says_the_verb_changed_and_is_not_retried() {
        for options in [restact::host::RequestOptions::default(), if_match(CALLER_TAG)] {
            let h = host_for(precondition_failed(tagged_world(full_descriptor()))).await;
            let (res, changed) = deploy_with(&h, options, json!({"wall_ms": 3000})).await;
            let said = all_text(&res).to_lowercase();
            assert!(res.is_error == Some(true) && !changed, "{said}");
            for part in ["changed since it was read", "nothing was replaced", "get_verb"] {
                assert!(said.contains(part), "{part}: {said}");
            }
            assert_eq!(module_posts(&h).len(), 1, "{:?}", h.requests());
        }

        // Any other refusal says nothing of the kind.
        let mut w400 = tagged_world(full_descriptor());
        w400.post_reply = Some((400, r#"{"type":"about:blank","title":"invalid","status":400}"#.into()));
        let h = host_for(w400).await;
        let (res, _) = deploy(&h, json!({"wall_ms": 3000})).await;
        assert!(res.is_error == Some(true) && !all_text(&res).contains("since it was read"), "{}", all_text(&res));
    }

    #[tokio::test]
    async fn create_only_if_none_match_and_unsupported_create_status() {
        let create_only = || restact::host::RequestOptions { if_none_match: Some("*".into()), ..Default::default() };

        // Explicit create-only on new route, existing route (412, never PUT), and conflict with If-Match.
        let h = host_for(World::absent().born_private()).await;
        let (res, changed) = deploy_with(&h, create_only(), json!({})).await;
        assert!(
            res.is_error != Some(true)
                && changed
                && one_post(&h).header("if-none-match") == Some("*")
                && structured(&res)["created"] == json!(true)
        );

        let mut w412 = World::with(plain_descriptor()).born_private();
        w412.post_reply = Some((
            412,
            r#"{"type":"about:blank","title":"precondition failed","status":412,"restact_code":"precondition-failed"}"#
                .into(),
        ));
        let h = host_for(w412).await;
        let (res, changed) = deploy_with(&h, create_only(), json!({})).await;
        assert!(res.is_error == Some(true) && !changed && one_post(&h).header("if-none-match") == Some("*"));
        assert!(h.requests().iter().all(|r| !(r.method == "PUT" && r.path.ends_with("/code"))));

        let h = host_for(World::absent().born_private()).await;
        let both = restact::host::RequestOptions {
            if_match: Some("\"e1\"".into()),
            if_none_match: Some("*".into()),
            ..Default::default()
        };
        let (res, changed) = deploy_with(&h, both, json!({})).await;
        assert!(
            res.is_error == Some(true)
                && !changed
                && requests_except_discovery(&h).is_empty()
                && all_text(&res).contains("if_match")
                && all_text(&res).contains("if_none_match")
        );

        // Implicit create-only follows verb-conditional-requests token; lost race 412 says nothing was replaced.
        let h = host_for(World::absent().born_private()).await;
        deploy(&h, json!({})).await;
        assert_eq!(one_post(&h).header("if-none-match"), Some("*"));
        let h = host_for(World::absent()).await;
        deploy(&h, json!({})).await;
        assert_eq!(one_post(&h).header("if-none-match"), None);

        let mut w_race = World::absent().born_private();
        w_race.post_reply = Some((412, r#"{"type":"about:blank","title":"precondition failed","status":412}"#.into()));
        let h = host_for(w_race).await;
        let (res, changed) = deploy(&h, json!({})).await;
        assert!(res.is_error == Some(true) && !changed && all_text(&res).contains("nothing was replaced"));

        // Unsupported create (404/405/501) vs 403.
        for status in [404u16, 405, 501] {
            let mut w = World::absent();
            w.post_reply = Some((status, format!(r#"{{"type":"about:blank","title":"no","status":{status}}}"#)));
            let h = host_for(w).await;
            let (res, changed) = deploy(&h, json!({})).await;
            let t = all_text(&res);
            assert!(
                res.is_error == Some(true)
                    && !changed
                    && t.contains("verb-reference-deployment")
                    && t.to_lowercase().contains("not retry"),
                "{status}: {t}"
            );
        }
        let mut w403 = World::absent();
        w403.post_reply = Some((403, r#"{"type":"about:blank","title":"forbidden","status":403}"#.into()));
        let h = host_for(w403).await;
        let (res, _) = deploy(&h, json!({})).await;
        assert!(res.is_error == Some(true) && !all_text(&res).contains("verb-reference-deployment"));
    }

    #[tokio::test]
    async fn verb_declared_schemas_create_redeploy_and_gating() {
        // Create compact & non-object schemas.
        let h = host_for(schema_world(World::absent())).await;
        let (res, _) = deploy(&h, json!({"input_schema": in_schema(), "output_schema": out_schema()})).await;
        assert_ne!(res.is_error, Some(true));
        let q = query(&one_post(&h));
        assert_eq!(q.get("input_schema"), Some(&serde_json::to_string(&in_schema()).unwrap()));
        assert_eq!(q.get("output_schema"), Some(&serde_json::to_string(&out_schema()).unwrap()));
        assert!(!q["input_schema"].contains(' ') && !q["input_schema"].contains('\n'));

        let h = host_for(schema_world(World::absent())).await;
        deploy(&h, json!({"input_schema": {"type": "string"}})).await;
        assert_eq!(query(&one_post(&h)).get("input_schema").map(String::as_str), Some(r#"{"type":"string"}"#));

        // Without verb-schemas token: refused & nothing sent; null or absent needs no token.
        for extra in [
            json!({"input_schema": in_schema()}),
            json!({"output_schema": out_schema()}),
            json!({"input_schema": in_schema(), "output_schema": out_schema()}),
        ] {
            for world in [World::absent(), World::with(plain_descriptor()).born_private()] {
                let h = host_for(world).await;
                let (res, changed) = deploy(&h, extra.clone()).await;
                assert!(
                    res.is_error == Some(true)
                        && !changed
                        && all_text(&res).contains("verb-schemas")
                        && requests_except_discovery(&h).is_empty(),
                    "{extra}"
                );
            }
        }
        for extra in [json!({"input_schema": null}), json!({})] {
            let h = host_for(World::absent()).await;
            let (res, _) = deploy(&h, extra.clone()).await;
            let q = query(&one_post(&h));
            assert!(
                res.is_error != Some(true) && !q.contains_key("input_schema") && !q.contains_key("output_schema"),
                "{extra}"
            );
        }

        // Options redeploy carries, clears with null, overrides one half, or sends none for undeclared.
        let mut d = full_descriptor();
        d["inputSchema"] = in_schema();
        d["outputSchema"] = out_schema();

        let h = host_for(schema_world(World::with(d.clone()).born_private())).await;
        deploy(&h, json!({"description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("input_schema"), q.get("output_schema")),
            (Some(&serde_json::to_string(&in_schema()).unwrap()), Some(&serde_json::to_string(&out_schema()).unwrap()))
        );

        let h = host_for(schema_world(World::with(d.clone()).born_private())).await;
        deploy(&h, json!({"input_schema": null})).await;
        let q = query(&one_post(&h));
        assert!(
            !q.contains_key("input_schema")
                && q.get("output_schema") == Some(&serde_json::to_string(&out_schema()).unwrap())
        );

        let h = host_for(schema_world(World::with(d.clone()).born_private())).await;
        deploy(&h, json!({"input_schema": {"type": "string"}})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("input_schema").map(String::as_str), q.get("output_schema")),
            (Some(r#"{"type":"string"}"#), Some(&serde_json::to_string(&out_schema()).unwrap()))
        );

        // Source-only stays bare PUT; undeclared stays empty; input_schema alone triggers options redeploy (or refusal without born-private).
        let h = host_for(schema_world(World::with(d).born_private())).await;
        deploy(&h, json!({})).await;
        assert!(
            module_posts(&h).is_empty() && h.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code"))
        );

        let h = host_for(schema_world(World::with(full_descriptor()).born_private())).await;
        deploy(&h, json!({"description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert!(!q.contains_key("input_schema") && !q.contains_key("output_schema"));

        let h = host_for(schema_world(World::with(full_descriptor()).born_private())).await;
        let (res, changed) = deploy(&h, json!({"input_schema": in_schema()})).await;
        assert!(
            res.is_error != Some(true)
                && changed
                && requests_except_discovery(&h) == vec![format!("GET /act/{ROUTE}/meta"), "POST /act/modules".into()]
        );

        let h = host_for(schema_world(World::with(full_descriptor()))).await;
        let (res, changed) = deploy(&h, json!({"input_schema": in_schema()})).await;
        assert!(
            res.is_error == Some(true)
                && !changed
                && all_text(&res).contains("input_schema")
                && requests_except_discovery(&h).is_empty()
        );
    }

    /// Discovery shows a script's default type like a declared one, so exactly that value is not sent back.
    #[test]
    fn an_options_redeploy_does_not_declare_a_scripts_default_produces() {
        let sent_as = |new: &str, language: Option<&str>, produces: &str, args: Value| {
            let mut base = plain_descriptor();
            base["produces"] = json!(produces);
            match language {
                Some(l) => base["sourceMediaType"] = json!(l),
                None => drop(base.as_object_mut().unwrap().remove("sourceMediaType")),
            }
            let mut a = json!({"object": "demo", "verb": "v", "kind": "function", "source": "x", "description": "d"});
            a.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
            let parsed = parse_deploy_args(a.as_object().cloned()).unwrap();
            let params = module_params("demo:v", "function", new, &parsed, Some(&base));
            params.into_iter().find(|(k, _)| k == "produces").map(|(_, v)| v)
        };
        let sent =
            |language: Option<&str>, produces: &str, args: Value| sent_as("text/javascript", language, produces, args);
        for new in ["application/wasm", "text/x-custom"] {
            let kept = sent_as(new, Some("text/javascript"), "application/json", json!({}));
            assert_eq!(kept.as_deref(), Some("application/json"), "{new} over a script has another default");
        }
        for language in ["text/javascript", "text/x-python"] {
            assert_eq!(sent(Some(language), "application/json", json!({})), None, "{language}");
            for declared in
                ["application/json; charset=utf-8", "Application/JSON", "application/problem+json", "text/html"]
            {
                assert_eq!(sent(Some(language), declared, json!({})).as_deref(), Some(declared), "{language}");
            }
            let named = sent(Some(language), "application/json", json!({"produces": "application/json"}));
            assert_eq!(named.as_deref(), Some("application/json"), "{language}: a type the caller names is sent");
        }
        for language in [Some("application/wasm"), None] {
            let kept = sent(language, "application/json", json!({}));
            assert_eq!(kept.as_deref(), Some("application/json"), "{language:?} has no such default");
        }
    }

    /// The default type stays out of `http_produces` as well, where the host would store it as declared.
    #[tokio::test]
    async fn an_http_verbs_default_produces_is_not_sent_back_under_either_name() {
        let mut d = http_descriptor();
        d["produces"] = json!("application/json");
        // With parameters it was declared: `http_produces` is the only place left that says so.
        for (listed, sent) in [
            (json!(["application/json", "text/csv"]), "text/csv"),
            (
                json!(["application/json", "application/json;charset=utf-8", "text/csv"]),
                "application/json;charset=utf-8,text/csv",
            ),
        ] {
            d["httpVerb"]["produces"] = listed;
            let h = host_for(http_world(d.clone())).await;
            let (res, changed) = deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
            assert!(res.is_error != Some(true) && changed);
            let q = query(&one_post(&h));
            assert_eq!(q.get("produces"), None);
            assert_eq!(q.get("http_produces").map(String::as_str), Some(sent));
        }
    }

    #[test]
    fn requires_feature_tokens_forwarding_and_parsing() {
        let query_of = |args: Value, base: Option<&Value>| {
            let mut a = json!({"object": "demo", "verb": "v", "kind": "function", "source": "x"});
            a.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
            let parsed = parse_deploy_args(a.as_object().cloned()).unwrap();
            module_params("demo:v", "function", "text/javascript", &parsed, base)
        };
        fn reqs(q: &[(String, String)]) -> Vec<&str> {
            q.iter().filter(|(k, _)| k == "requires").map(|(_, v)| v.as_str()).collect()
        }

        assert_eq!(reqs(&query_of(json!({"requires": ["a-one", "b-two"]}), None)), vec!["a-one,b-two"]);
        assert_eq!(reqs(&query_of(json!({"requires": []}), None)), vec![""]);
        assert!(reqs(&query_of(json!({}), None)).is_empty());

        let base = json!({"requiresFeatures": ["object-data-access"], "kind": "function"});
        assert_eq!(reqs(&query_of(json!({"wall_ms": 1500}), Some(&base))), vec!["object-data-access"]);
        assert_eq!(reqs(&query_of(json!({"requires": []}), Some(&base))), vec![""]);

        let parsed = parse_deploy_args(
            json!({"object": "demo", "verb": "v", "kind": "function", "source": "x", "requires": ["verb-schemas"]})
                .as_object()
                .cloned(),
        )
        .unwrap();
        assert!(has_option_arguments(&parsed));

        let err = parse_deploy_args(
            json!({"object": "demo", "verb": "v", "kind": "function", "source": "x", "requires": "verb-schemas"})
                .as_object()
                .cloned(),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn request_target_65534_byte_limit_enforcement() {
        let schema_costing = |cost: usize| json!({"p": format!("{}{}", "{".repeat(cost / 3), "x".repeat(cost % 3))});
        let deploy_target_at = |target_len: fn(usize) -> usize| async move {
            let host = host_for(schema_world(World::absent())).await;
            let (probe, _) = deploy(&host, json!({"input_schema": schema_costing(0)})).await;
            assert_ne!(probe.is_error, Some(true));
            let base = one_post(&host).path.len();
            let cost = target_len(host.url.len()) - base;
            let (result, _) = deploy(&host, json!({"input_schema": schema_costing(cost)})).await;
            (result, host)
        };

        for (label, f) in [
            ("over 65534", (|_| 65_535) as fn(usize) -> usize),
            ("origin+path over 65534", |origin| 65_534 - origin + 1),
        ] {
            let (res, host) = deploy_target_at(f).await;
            let t = all_text(&res);
            assert!(
                res.is_error == Some(true)
                    && (t.contains("65534") || t.contains("65,534"))
                    && t.contains("input_schema")
                    && module_posts(&host).len() == 1,
                "{label}: {t}"
            );
        }

        // Exact largest sendable target succeeds.
        let (res, host) = deploy_target_at(|origin| 65_534 - origin).await;
        assert_ne!(res.is_error, Some(true));
        let posts = module_posts(&host);
        assert_eq!((posts.len(), posts[1].path.len()), (2, 65_534 - host.url.len()));

        // Tilde-heavy refused (~ = 3 bytes); space-heavy sent (space = 1 byte).
        let h1 = host_for(schema_world(World::absent())).await;
        let (r1, _) = deploy(&h1, json!({"input_schema": {"p": "~".repeat(22_000)}})).await;
        assert!(
            r1.is_error == Some(true)
                && all_text(&r1).contains("65534")
                && all_text(&r1).contains("input_schema")
                && module_posts(&h1).is_empty()
        );

        let h2 = host_for(schema_world(World::absent())).await;
        let (r2, _) = deploy(&h2, json!({"input_schema": {"p": " ".repeat(25_000)}})).await;
        assert!(
            r2.is_error != Some(true)
                && module_posts(&h2).len() == 1
                && module_posts(&h2)[0].path.len() + h2.url.len() <= 65_534
        );
    }

    #[tokio::test]
    async fn http_verb_deploy_carry_over_produces_and_warnings() {
        let mut w = World::absent();
        w.features.push("verb-http-handler");
        let h = host_for(w).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "http": true, "request_headers": ["x-a", "accept"], "http_produces": ["text/plain", "application/json"], "redirects": "same-origin", "runs_as": "caller"})).await;
        assert!(res.is_error != Some(true) && changed);
        let q = query(&one_post(&h));
        assert_eq!(
            http_query(&q),
            pairs(&[
                ("http", "true"),
                ("request_headers", "x-a,accept"),
                ("http_produces", "text/plain,application/json"),
                ("redirects", "same-origin")
            ])
        );
        assert_eq!(q.get("runs_as").map(String::as_str), Some("caller"));

        let mut w = World::absent();
        w.features.push("verb-http-handler");
        let h = host_for(w).await;
        deploy(&h, json!({"kind": "action", "wall_ms": 3000})).await;
        assert!(http_query(&query(&one_post(&h))).is_empty());

        // Options redeploy carries HTTP declaration, overrides individual fields, drops with http=false, sends none for plain verb.
        let h = host_for(http_world(http_descriptor())).await;
        deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            http_query(&q),
            pairs(&[
                ("http", "true"),
                ("request_headers", "x-a,x-b"),
                ("http_produces", "application/json"),
                ("redirects", "same-origin")
            ])
        );
        assert_eq!(q.get("description").map(String::as_str), Some("Louder."));

        for (extra, want) in [
            (
                json!({"request_headers": ["x-c"]}),
                pairs(&[
                    ("http", "true"),
                    ("request_headers", "x-c"),
                    ("http_produces", "application/json"),
                    ("redirects", "same-origin"),
                ]),
            ),
            (
                json!({"redirects": "none"}),
                pairs(&[
                    ("http", "true"),
                    ("request_headers", "x-a,x-b"),
                    ("http_produces", "application/json"),
                    ("redirects", "none"),
                ]),
            ),
            (
                json!({"http_produces": ["application/json"]}),
                pairs(&[
                    ("http", "true"),
                    ("request_headers", "x-a,x-b"),
                    ("http_produces", "application/json"),
                    ("redirects", "same-origin"),
                ]),
            ),
            (
                json!({"request_headers": []}),
                pairs(&[("http", "true"), ("http_produces", "application/json"), ("redirects", "same-origin")]),
            ),
        ] {
            let h = host_for(http_world(http_descriptor())).await;
            let mut m = extra.as_object().cloned().unwrap_or_default();
            m.insert("kind".into(), json!("action"));
            let (res, _) = deploy(&h, Value::Object(m)).await;
            assert!(res.is_error != Some(true) && http_query(&query(&one_post(&h))) == want, "{extra}");
        }

        let h = host_for(http_world(http_descriptor())).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "http": false})).await;
        assert!(res.is_error != Some(true) && changed && http_query(&query(&one_post(&h))).is_empty());
        assert!(!h.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code")));

        let mut pd = plain_descriptor();
        pd["kind"] = json!("action");
        let h = host_for(http_world(pd)).await;
        deploy(&h, json!({"kind": "action", "wall_ms": 3000})).await;
        assert!(http_query(&query(&one_post(&h))).is_empty());

        // produces deduplication from http_produces (16 stay 16; replaced produces dropped; empty list omits key).
        let mut d16 = http_descriptor();
        let many: Vec<String> = (0..16).map(|i| format!("application/x-t{i}")).collect();
        let mut merged = vec!["text/plain".to_string()];
        merged.extend(many.iter().cloned());
        d16["httpVerb"]["produces"] = json!(merged);
        let h = host_for(http_world(d16)).await;
        deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("http_produces").map(String::as_str), q.get("produces").map(String::as_str)),
            (Some(many.join(",").as_str()), Some("text/plain"))
        );

        let h = host_for(http_world(http_descriptor())).await;
        deploy(&h, json!({"kind": "action", "produces": "text/html"})).await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("produces").map(String::as_str), q.get("http_produces").map(String::as_str)),
            (Some("text/html"), Some("application/json"))
        );

        let mut d_only = http_descriptor();
        d_only["httpVerb"]["produces"] = json!(["text/plain"]);
        let h = host_for(http_world(d_only)).await;
        deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert!(!q.contains_key("http_produces") && q.get("produces").map(String::as_str) == Some("text/plain"));

        // Host header warnings merge with bridge D12 warning; host JSON warnings sanitized & bounded.
        let h = mock_router(|req| match (req.method.as_str(), req.path.split('?').next().unwrap_or("")) {
            ("GET", "/.well-known/restact") => json_reply(200, &json!({"service": {"features": ["verb-http-handler"]}, "verbs": []})),
            ("POST", "/act/modules") => (201, "content-type: application/json\r\nrestact-warning: accessor-read-boundary;verb=get;target=instance\r\n".into(), b"{}".to_vec()),
            _ => problem_reply(404, "mock"),
        }).await;
        let (res, _) = deploy(
            &h,
            json!({"kind": "action", "http": true, "runs_as": "owner", "llm": "allow", "source": LLM_SOURCE}),
        )
        .await;
        let ws = structured(&res)["warnings"].as_array().cloned().unwrap_or_default();
        assert!(
            ws.iter().any(|w| w == "accessor-read-boundary")
                && ws.iter().any(|w| w.as_str().is_some_and(|s| s.to_lowercase().contains("owner")))
        );
        assert!(all_text(&res).contains("accessor") && all_text(&res).to_lowercase().contains("owner"));

        let h = mock_router(|req| match (req.method.as_str(), req.path.split('?').next().unwrap_or("")) {
            ("GET", "/.well-known/restact") => json_reply(200, &json!({"service": {"features": ["verb-http-handler"]}, "verbs": []})),
            ("POST", "/act/modules") => json_reply(201, &json!({"warnings": ["this deployment removes the http declaration the verb had", 7, "line one\nline two", "x".repeat(600)]})),
            _ => problem_reply(404, "mock"),
        }).await;
        let (res, _) = deploy(&h, json!({"kind": "action", "llm": "deny"})).await;
        let w = structured(&res)["warnings"].as_array().cloned().unwrap_or_default();
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.contains("removes the http declaration"))));
        assert!(all_text(&res).contains("removes the http declaration"));
        assert!(
            w.iter().all(Value::is_string)
                && w.iter().all(|x| !x.as_str().unwrap().contains('\n') && x.as_str().unwrap().chars().count() <= 512)
        );
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.starts_with("line one") && s.contains("line two"))));
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.starts_with("xxx"))));
    }

    #[tokio::test]
    async fn a_verify_gated_deploy_says_once_that_only_signed_deliveries_reach_it() {
        let h = host_for(webhook_features(World::absent())).await;
        let (res, _) =
            deploy(&h, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        let text = all_text(&res);
        assert!(
            text.contains(
                "It is reachable by signed deliveries only: a call without a valid signature is refused at the \
                 host, so it is not an MCP tool."
            ),
            "{text}"
        );
    }

    #[tokio::test]
    async fn webhook_verify_gate_deploy_defaults_clearing_and_reachable() {
        // Verify-gated create sets exec=public, llm=deny, reports signed deliveries only & omits tool/call_action.
        let h = host_for(webhook_features(World::absent())).await;
        let (res, changed) =
            deploy(&h, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        assert!(res.is_error != Some(true) && changed);
        let q = query(&one_post(&h));
        assert_eq!(verify_query(&q), pairs(&[("verify", "github"), ("verify_secret", SECRET_REF)]));
        assert_eq!(
            (q.get("exec").map(String::as_str), q.get("llm").map(String::as_str)),
            (Some("public"), Some("deny"))
        );
        assert_eq!(structured(&res)["reachable"], json!(SIGNED_ONLY));
        assert!(!all_text(&res).contains("call_action") && structured(&res).get("tool").is_none());

        // Ungated keeps recipe; no scheme -> no implicit exec/llm; explicit exec beats default.
        for extra in
            [json!({"kind": "action", "http": true}), json!({"kind": "action", "http": true, "verify": "none"})]
        {
            let h = host_for(webhook_features(World::absent())).await;
            let (res, _) = deploy(&h, extra.clone()).await;
            let q = query(&one_post(&h));
            assert!(!q.contains_key("exec") && !q.contains_key("llm"), "{extra}");
            assert!(structured(&res).get("reachable").is_none() && all_text(&res).contains("call_action"), "{extra}");
        }
        let h = host_for(webhook_features(World::absent())).await;
        deploy(
            &h,
            json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF, "exec": "owner"}),
        )
        .await;
        let q = query(&one_post(&h));
        assert_eq!(
            (q.get("exec").map(String::as_str), q.get("llm").map(String::as_str)),
            (Some("owner"), Some("deny"))
        );

        // Code redeploy & options redeploy of gated verb.
        let h = host_for(webhook_features(World::with(gated_descriptor()).born_private())).await;
        let (res, _) = deploy(&h, json!({"kind": "action"})).await;
        assert!(
            h.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code"))
                && structured(&res)["reachable"] == json!(SIGNED_ONLY)
                && !all_text(&res).contains("call_action")
        );

        let h = host_for(webhook_features(World::with(gated_descriptor()).born_private())).await;
        let (res, _) = deploy(&h, json!({"kind": "action", "description": "Louder."})).await;
        let q = query(&one_post(&h));
        assert!(
            verify_query(&q).is_empty()
                && q.get("http").map(String::as_str) == Some("true")
                && structured(&res)["reachable"] == json!(SIGNED_ONLY)
        );

        // Options redeploy sends no implicit exec/llm.
        for (desc, extra) in [
            (http_descriptor(), json!({"kind": "action", "verify": "github", "verify_secret": SECRET_REF})),
            (owner_gated_descriptor(), json!({"kind": "action", "description": "x"})),
        ] {
            let h = host_for(webhook_features(World::with(desc).born_private())).await;
            deploy(&h, extra.clone()).await;
            let q = query(&one_post(&h));
            assert!(!q.contains_key("exec") && !q.contains_key("llm"), "{extra}");
        }

        // Missing webhook-verification feature refuses without sending.
        for extra in [
            json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF}),
            json!({"kind": "action", "http": true, "verify": "none"}),
            json!({"kind": "action", "http": true, "verify_secret": SECRET_REF}),
        ] {
            let mut w = World::absent();
            w.features.push("verb-http-handler");
            let h = host_for(w).await;
            let (res, changed) = deploy(&h, extra.clone()).await;
            assert!(
                res.is_error == Some(true)
                    && !changed
                    && all_text(&res).contains("webhook-verification")
                    && module_posts(&h).is_empty(),
                "{extra}"
            );
        }

        // Clearing verify on owner-run verb does NOT carry runs_as=owner over; host 400 passes through; stated runs_as & scheme keep runs_as.
        let detail = "verify=none removes the signature check from a verb that runs as its owner; add runs_as";
        let mut w = webhook_features(World::with(owner_gated_descriptor()).born_private());
        w.post_reply = Some((400, json!({"type": "about:blank", "title": "invalid", "status": 400, "detail": detail, "restact_code": "invalid-input"}).to_string()));
        let h = host_for(w).await;
        let (res, changed) = deploy(&h, json!({"kind": "action", "verify": "none"})).await;
        let q = query(&one_post(&h));
        assert!(q.get("verify").map(String::as_str) == Some("none") && !q.contains_key("runs_as"));
        assert!(
            res.is_error == Some(true)
                && !changed
                && all_text(&res).contains(detail)
                && structured(&res).get("reachable").is_none()
        );

        for extra in [
            json!({"kind": "action", "verify": "none", "runs_as": "owner"}),
            json!({"kind": "action", "verify": "github", "verify_secret": SECRET_REF}),
        ] {
            let h = host_for(webhook_features(World::with(owner_gated_descriptor()).born_private())).await;
            deploy(&h, extra.clone()).await;
            assert_eq!(query(&one_post(&h)).get("runs_as").map(String::as_str), Some("owner"), "{extra}");
        }

        // Answer redacts secret & accepted_by; reachable follows host's answer.
        let mut w = webhook_features(World::absent());
        w.post_ok =
            Some(json!({"http": {"verify": {"scheme": "github", "secret": SECRET_REF, "accepted_by": "alice"}}}));
        let h = host_for(w).await;
        let (res, _) =
            deploy(&h, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        assert_eq!(structured(&res)["host"]["http"]["verify"], json!({"scheme": "github"}));
        assert!(!structured(&res).to_string().contains(SECRET_REF));

        let mut w1 = webhook_features(World::absent());
        w1.post_ok = Some(json!({"http": {"requestHeaders": []}}));
        let h1 = host_for(w1).await;
        assert!(structured(
            &deploy(&h1, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF}))
                .await
                .0
        )
        .get("reachable")
        .is_none());
        let mut w2 = webhook_features(World::absent());
        w2.post_ok = Some(json!({"http": {"verify": {"scheme": "github"}}}));
        let h2 = host_for(w2).await;
        assert_eq!(
            structured(&deploy(&h2, json!({"kind": "action", "http": true, "verify": "none"})).await.0)["reachable"],
            json!(SIGNED_ONLY)
        );
    }

    /// A redeploy of a verb the caller's listing omits, so it goes to `PUT …/code`.
    async fn code_save(
        status: u16,
        body: Value,
        caller_kind: &str,
        options: restact::host::RequestOptions,
    ) -> (CallToolResult, bool) {
        let mut world = World::absent().born_private();
        world.put_code_reply = Some((status, body));
        let host = host_for(world).await;
        let if_match = options.if_match.clone();
        let out = deploy_with(&host, options, json!({"kind": caller_kind})).await;
        let puts: Vec<_> = host.requests().into_iter().filter(|r| r.method == "PUT").collect();
        assert_eq!(puts.len(), 1, "the code save must reach the mock: {:?}", requests_except_discovery(&host));
        assert!(puts[0].path.starts_with(&format!("/act/{ROUTE}/code")), "{}", puts[0].path);
        assert_eq!(puts[0].header("if-match"), if_match.as_deref());
        assert!(module_posts(&host).is_empty());
        out
    }

    #[track_caller]
    fn assert_advises(result: &CallToolResult, kind: &str) {
        let (yes, no) = match kind {
            "function" => ("call_function", "call_action"),
            _ => ("call_action", "call_function"),
        };
        let text = all_text(result);
        assert!(text.contains(yes) && !text.contains(no), "expected {yes} advice: {text}");
    }

    #[tokio::test]
    async fn code_save_answered_201_is_created_and_advised_by_the_hosts_kind() {
        for (caller, stored) in [("function", "action"), ("action", "function")] {
            let (result, changed) =
                code_save(201, json!({"kind": stored, "sha256": "ab"}), caller, Default::default()).await;
            assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
            assert_eq!(structured(&result)["created"], json!(true), "{caller} over {stored}");
            assert_advises(&result, stored);
            assert!(changed, "tools/list_changed");
        }
    }

    #[tokio::test]
    async fn code_save_answered_201_reports_each_withheld_capability_once() {
        let withheld = ["event is withheld: not granted by saving code", "llm is withheld: not granted by saving code"];
        let body = json!({"kind": "action", "sha256": "ab", "warnings": withheld});
        let (result, _) = code_save(201, body, "action", Default::default()).await;
        let s = structured(&result);
        assert_eq!(s["warnings"], json!(withheld), "{s}");
        assert_eq!(s["host"]["warnings"], json!(withheld), "the host body is kept: {s}");
        let text = all_text(&result);
        for w in withheld {
            assert_eq!(text.matches(w).count(), 1, "{text}");
        }
    }

    #[tokio::test]
    async fn code_save_answered_204_stays_an_update_with_the_callers_kind() {
        for kind in ["function", "action"] {
            let (result, changed) = code_save(204, Value::Null, kind, Default::default()).await;
            assert_eq!(structured(&result)["created"], json!(false), "{kind}");
            assert_advises(&result, kind);
            assert!(changed);
        }
    }

    #[tokio::test]
    async fn code_save_answered_201_without_a_usable_kind_keeps_the_callers() {
        for body in [json!({}), json!({"kind": "procedure"}), json!({"kind": 7})] {
            for caller in ["function", "action"] {
                let (result, changed) = code_save(201, body.clone(), caller, Default::default()).await;
                assert_eq!(structured(&result)["created"], json!(true), "{body}");
                assert_advises(&result, caller);
                assert!(changed);
            }
        }
    }

    /// A 201 is a new definition that runs as its caller, holds no `llm` and verifies nothing,
    /// whatever the listed verb it was inherited from does (ADR-0215).
    #[tokio::test]
    async fn code_save_answered_201_judges_the_new_definition_not_the_listed_one() {
        let mut listed = owner_gated_descriptor();
        listed["capabilities"] = json!({"interfaces": ["rest-act:plugin/llm"]});
        for (status, inherited) in [(204, false), (201, true)] {
            let mut world = World::with(listed.clone()).born_private();
            world.put_code_reply = Some((status, json!({"kind": "action"})));
            let h = host_for(world).await;
            let (res, _) = deploy(&h, json!({"kind": "action"})).await;
            assert!(h.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code")));
            let warned = all_text(&res).contains(D12_WARNING);
            let signed_only = structured(&res)["reachable"] == json!(SIGNED_ONLY);
            assert_eq!((warned, signed_only), (!inherited, !inherited), "{status}: {}", all_text(&res));
        }
    }

    #[tokio::test]
    async fn code_save_with_if_match_sends_it_and_reads_201_as_created() {
        let options = restact::host::RequestOptions { if_match: Some("\"e1\"".into()), ..Default::default() };
        let (result, _) = code_save(201, json!({"kind": "action"}), "action", options).await;
        assert_eq!(structured(&result)["created"], json!(true));
    }
}
