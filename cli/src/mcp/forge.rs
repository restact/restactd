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
    pub http_produces: Option<Vec<String>>,
    pub redirects: Option<String>,
    /// ADR-0161 D22: the signature scheme and the secret reference gating the verb; `none` clears it.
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
            input_schema: None,
            output_schema: None,
            http: None,
            request_headers: None,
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
    require_closed("runs_as", args.runs_as.as_deref(), &["owner", "caller"])?;
    if args.http == Some(false) {
        for (name, given) in [
            ("request_headers", args.request_headers.is_some()),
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

/// `calls: string[]` -> the per-entry-encoded list the host's `calls=` query param expects; omitted
/// entirely (not sent as `calls=`) when absent or empty: an empty list and no list mean
/// the same thing.
fn calls_csv(calls: &Option<Vec<String>>) -> Option<String> {
    calls
        .as_ref()
        .filter(|list| !list.is_empty())
        .map(restact::host::encode_calls)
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
    // The host keys verbs by a normalized route, so compare canonical forms, and from here on
    // address the verb by the route discovery names (never the caller's spelling): an alias
    // of an existing route must not reach the create path, whose POST replaces the verb.
    let wanted = canonical_route(&route);
    let existing = doc
        .verbs
        .iter()
        .find(|entry| canonical_route(&entry.route) == wanted);
    let route = existing.map_or(route, |entry| entry.route.clone());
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
    let verb_conditional = doc
        .service
        .has_feature(restact::host::VERB_CONDITIONAL_REQUESTS);
    let advertised_reference = doc
        .service
        .has_feature(restact::host::VERB_REFERENCE_DEPLOYMENT);
    let options_redeploy = route_exists && !create_only && has_option_arguments(&args);
    // `If-None-Match: *` is create-only and `If-Match` is a conditional replacement, which
    // `POST /v1/modules` refuses (ADR-0108 D10): they contradict each other, so naming both
    // is a refusal rather than a guess at which was meant.
    if create_only && host.if_match_set() {
        return Ok((
            refusal(
                "'if_none_match' (create-only) and 'if_match' (conditional replacement) cannot \
                 be combined: create-only creates the verb or changes nothing, and a conditional \
                 replacement is a plain source redeploy with if_match. Nothing was sent."
                    .to_string(),
            ),
            false,
        ));
    }
    // `POST /v1/modules` (a new route, or an options redeploy) refuses If-Match (400 under
    // `verb-conditional-requests`, ignored without it); only `PUT :code` enforces it. Never
    // send an option the host will not honour (D22).
    if host.if_match_set() {
        if !route_exists {
            return Ok((
                crate::mcp::admin_tools::if_match_unenforced("deploy_verb creating a NEW route"),
                false,
            ));
        }
        if options_redeploy {
            return Ok((
                crate::mcp::admin_tools::if_match_unenforced(
                    "deploy_verb redeploying an existing route with options (it goes through \
                     POST /v1/modules)",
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

    // A create asks the host for create-only whenever it can (D10); `sent_create_only` is
    // whether the `POST` carries `If-None-Match: *`.
    let sent_create_only = (!route_exists || create_only) && (create_only || verb_conditional);
    // Whether the request is `POST /v1/modules`, whose 404/405/501 means the host does not
    // offer the reference deployment profile (ADR-0108 D13).
    let mut via_post = true;
    let host_gated = existing.is_some_and(|e| e.verb.is_verify_gated());
    let (invocation, created, runs_as_owner, llm_granted) = if !route_exists || create_only {
        // A create. Under create-only an existing route still goes here, never to a bare
        // `PUT :code` (which would replace it): the host's 412 is the authority, and it also
        // covers a route this caller cannot see.
        let params = module_params(&route, kind, &args.language_or_default(), &args, None);
        if let Err(e) = host.check_module_target(&params) {
            return Ok((target_too_long(&e), false));
        }
        let owner = args.runs_as.as_deref() == Some("owner");
        // The route was absent from discovery, so this deploy must create and never replace
        // a verb another caller made in between (or one this caller cannot see): with the
        // token the host makes that atomic (D10), so the bridge always asks for it.
        let invocation = if sent_create_only {
            host.post_module_params_create_only(&params, &args.language_or_default(), &args.source)
                .await
        } else {
            host.post_module_params(&params, &args.language_or_default(), &args.source)
                .await
        };
        // A new verb is granted `llm` unless it withholds it; the host never grants a function
        // `llm` (the D12 criterion is structural, not a source scan).
        let names_scheme = args.verify.as_deref().is_some_and(|v| v != "none");
        let llm = kind == "action" && args.llm.as_deref() != Some("deny") && !names_scheme;
        (invocation, true, owner, llm)
    } else if options_redeploy {
        if !born_private {
            // `POST /v1/modules` on an existing route replaces the verb and, on a host
            // without `verb-private-default`, resets its policy to public until the bridge
            // could put it back: not atomic, so not offered (DESIGN D23). Nothing is sent.
            return Ok((options_redeploy_refused(&args), false));
        }
        // The born-private host keeps an owner's policy on a replacement and lets `exec`
        // override `execute` alone (ADR-0108 D2/D3), so this is ONE request with no window and
        // nothing to read or put back. Every other declaration is re-declared from the upload,
        // so rebuild them from the verb's own descriptor and override only what was given.
        let descriptor = match read_descriptor(host, &route).await {
            Ok(d) => d,
            Err(refused) => return Ok((refused, false)),
        };
        let language = args.language.clone().unwrap_or_else(|| {
            existing
                .and_then(|e| e.verb.source_media_type.clone())
                .unwrap_or_else(default_language)
        });
        let params = module_params(&route, kind, &language, &args, Some(&descriptor));
        if let Err(e) = host.check_module_target(&params) {
            return Ok((target_too_long(&e), false));
        }
        let owner = params.iter().any(|(k, v)| k == "runs_as" && v == "owner");
        let invocation = host
            .post_module_params(&params, &language, &args.source)
            .await;
        let llm = kind == "action" && !params.iter().any(|(k, v)| k == "llm" && v == "deny");
        (invocation, false, owner, llm)
    } else {
        via_post = false;
        // A plain code redeploy keeps the verb's own media type unless the caller named one.
        let owner = existing.and_then(|e| e.verb.runs_as.as_deref()) == Some("owner");
        let language = args.language.clone().unwrap_or_else(|| {
            existing
                .and_then(|e| e.verb.source_media_type.clone())
                .unwrap_or_else(default_language)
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

    match invocation {
        Invocation::Ok { body, warnings: host_warnings, .. } => {
            let mut warnings = Vec::new();
            if runs_as_owner && llm_granted {
                warnings.push(D12_WARNING.to_string());
            }
            // The host's own `warnings` array (a deploy answer's, ADR-0161): strings only, one
            // line each and bounded, since they reach the model as text.
            if let Some(list) = body.get("warnings").and_then(Value::as_array) {
                warnings.extend(
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(|w| restact::output::sanitize_line(w).chars().take(HOST_WARNING_LIMIT).collect::<String>()),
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
                &route,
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
            let is_unavailable = problem.status == Some(503)
                || problem.restact_code.as_deref() == Some("unavailable");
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
        .map(|s| {
            if s.starts_with('{') && s.ends_with('}') {
                "{id}"
            } else {
                s
            }
        })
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
        let (path, verb) = canonical
            .rsplit_once(':')
            .map_or(("", canonical.as_str()), |(p, v)| (p, v));
        (
            path.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect(),
            verb.to_string(),
        )
    }
    let (segs, verb) = split(route);
    doc.verbs.iter().any(|entry| {
        let (pattern, entry_verb) = split(&entry.route);
        entry_verb == verb
            && pattern.len() <= segs.len()
            && pattern
                .iter()
                .zip(&segs)
                .all(|(p, c)| p == "{id}" || p == c)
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
/// `POST /v1/modules` (a bare `PUT :code` carries none of them). `calls` and `produces`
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
        || args.input_schema.is_some()
        || args.output_schema.is_some()
        || args.http.is_some()
        || args.request_headers.is_some()
        || args.http_produces.is_some()
        || args.redirects.is_some()
        || args.verify.is_some()
        || args.verify_secret.is_some()
}

/// The longest host warning, in characters, relayed to the model.
const HOST_WARNING_LIMIT: usize = 512;

const HTTP_VERB_HANDLER: &str = "verb-http-handler";
const WEBHOOK_VERIFICATION: &str = "webhook-verification";

const INTERFACE_PREFIX: &str = "rest-act:plugin/";

/// The `POST /v1/modules` query for a deploy. `base` is `None` for a new route (only the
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
            let verbs: Vec<&str> = graph
                .iter()
                .filter_map(|e| e.get("verb").and_then(Value::as_str))
                .collect();
            if !verbs.is_empty() {
                p.insert("calls", restact::host::encode_calls(&verbs));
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
        if let Some(interfaces) = caps
            .and_then(|c| c.get("interfaces"))
            .and_then(Value::as_array)
        {
            let was_function = d.get("kind").and_then(Value::as_str) == Some("function");
            for (param, name) in [
                ("compose", "compose"),
                ("object", "object"),
                ("event", "event"),
                ("llm", "llm"),
            ] {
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
        if let Some(v) = d.get("produces").and_then(Value::as_str) {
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
            // deployer replaced.
            let own = d.get("produces").and_then(Value::as_str).map(restact::http_verb::media_base);
            for (param, key) in [("request_headers", "requestHeaders"), ("http_produces", "produces")] {
                let names: Vec<&str> = h
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let names: Vec<&str> = names
                    .into_iter()
                    .filter(|n| param != "http_produces" || own.as_deref() != Some(restact::http_verb::media_base(n).as_str()))
                    .collect();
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
        for key in ["http", "request_headers", "http_produces", "redirects"] {
            p.remove(key);
        }
    } else {
        if args.http == Some(true) {
            p.insert("http", "true".to_string());
        }
        for (key, list) in [("request_headers", &args.request_headers), ("http_produces", &args.http_produces)] {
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

/// `GET <route>/meta` -> the verb descriptor. Unreadable is a refusal, never a lossy
/// redeploy: a replacement that could not carry the verb's declarations would drop them.
async fn read_descriptor(host: &HostCall<'_>, route: &str) -> Result<Value, CallToolResult> {
    let why = match host.verb_get(route, "meta").await {
        Ok(Invocation::Ok { body, .. }) => return Ok(body.get("verb").cloned().unwrap_or(body)),
        Ok(Invocation::Problem(p)) => p.detail.unwrap_or_else(|| "no detail".to_string()),
        Err(err) => tools::host_err_text(&err),
    };
    Err(refusal(format!(
        "an options redeploy needs read on the verb: GET {route}/meta failed ({why}). \
         Nothing was changed."
    )))
}

/// The plain statement for a 404/405/501 on `POST /v1/modules` (ADR-0108 D13): the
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
        "This host refused POST /v1/modules ({status}), {said}: it does not accept verb \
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
        ("input_schema", args.input_schema.is_some()),
        ("output_schema", args.output_schema.is_some()),
        ("http", args.http.is_some()),
        ("request_headers", args.request_headers.is_some()),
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
         POST /v1/modules, and a host that creates verbs public would expose it until its \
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

/// The tool error for a deploy whose request target is over the limit, so the agent can shorten
/// the named field instead of seeing an opaque transport failure.
fn target_too_long(e: &restact::cmdargs::TargetTooLong) -> CallToolResult {
    let detail = e.to_string();
    let mut result = CallToolResult::structured_error(json!({
        "title": "deploy request too long",
        "detail": detail,
        "field": e.field.as_ref().map(|(name, _)| name),
    }));
    result.content = vec![ContentBlock::text(detail)];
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

    match invocation {
        Invocation::Ok { .. } => {
            // A failed discovery fetch leaves the tool out rather than guessing a name.
            let tool_name = host
                .discover()
                .await
                .ok()
                .and_then(|doc| tools::listed_tool_name(&doc, host_name, &route, multi_host));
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
    tool_name: Option<&str>,
    mut host_body: Value,
    created: bool,
    warnings: &[String],
    host_warnings: &[restact::warning::AccessorReadBoundary],
    gated: bool,
) -> CallToolResult {
    // M8: the success text hands the agent BOTH call paths — the dynamic tool name
    // (for clients that honor tools/list_changed and re-list) and an immediate
    // invoke_verb recipe (for clients whose tool list was cached at connect time and
    // will never show the new tool; a downstream M4 field failure — see DESIGN.md's
    // M8 section). The invoke_verb pointer is what turns "deployed but uncallable"
    // into a one-call self-verification for a caching client.
    // A verify-gated verb is no tool and takes no unsigned call, so there is no recipe to give.
    let text = if let (false, None) = (gated, tool_name) {
        // The name tied with another route's, so no tool is listed for this one.
        format!(
            "Deployed '{route}' to the REST:ACT host. No MCP tool is listed for it (its name \
             is claimed by another route); call it with the invoke_verb tool and route '{route}'."
        )
    } else if gated {
        format!(
            "Deployed '{route}' to the REST:ACT host. It is reachable by {} only: a call \
             without a valid signature is refused at the host, so it is not an MCP tool.",
            tools::SIGNED_DELIVERIES_ONLY
        )
    } else {
        let tool_name = tool_name.unwrap_or_default();
        format!(
            "Deployed '{route}' to the REST:ACT host. It is now callable as MCP tool \
             '{tool_name}' once tools/list_changed has been picked up — or immediately \
             via the invoke_verb tool with route '{route}' (no tools/list round-trip \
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
        let codes = host_warnings.iter().map(|_| restact::warning::AccessorReadBoundary::CODE);
        structured["warnings"] = json!(warnings
            .iter()
            .map(String::as_str)
            .chain(codes)
            .collect::<Vec<_>>());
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
    use rmcp::model::ErrorCode;

    use restact::testing::mock_sequence;
    use restact::host::HostClient;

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
        assert_eq!(args.language_or_default(), "text/javascript");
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
        assert_eq!(calls_csv(&calls).as_deref(), Some("demo%3Agreet,demo%3Awave"));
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
    const OPTIONS_404: &[u8] = br#"{"status":404}"#;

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
            language: Some("text/javascript".to_string()),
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
            (
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Action,
            language: Some("text/javascript".to_string()),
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
        assert_eq!(captured[2].method, "POST");
        assert!(captured[2].path.starts_with("/v1/modules?"));
        assert!(captured[2].path.contains("verb=demo%3Ashout"));
        assert!(captured[2].path.contains("kind=action"));
        assert!(captured[2].path.contains("lang=text%2Fjavascript"));
        assert!(
            captured[2].path.contains("calls=demo%3Agreet,demo%3Awave"),
            "{}",
            captured[2].path
        );
        assert!(captured[2].path.contains("produces=text%2Fplain"));
    }

    #[tokio::test]
    async fn a_calls_entry_holding_a_comma_is_sent_as_a_percent_encoded_comma() {
        let (url, handle) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".to_string(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".to_string(), OPTIONS_404),
            (201, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Action,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            calls: Some(vec!["w,z:fn".to_string(), "demo:wave".to_string()]),
            ..Default::default()
        };
        deploy_impl(&host.with_bearer(None), args, "default", false).await.unwrap();
        let captured = handle.await.unwrap();
        // The inner comma is `%2C`; only the separator between entries is raw.
        assert!(captured[2].path.contains("calls=w%2Cz%3Afn,demo%3Awave"), "{}", captured[2].path);
    }

    #[tokio::test]
    async fn a_bare_414_on_a_create_deploy_names_the_query_string_and_a_proxy() {
        let (url, _handle) = mock_sequence(vec![
            (200, "content-type: application/json\r\n".to_string(), DISCOVERY_EMPTY.as_bytes()),
            (404, "content-type: application/problem+json\r\n".to_string(), OPTIONS_404),
            (414, String::new(), b""),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Action,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            ..Default::default()
        };
        let (result, _) = deploy_impl(&host.with_bearer(None), args, "default", false).await.unwrap();
        let text = text_blocks(&result).join("\n");
        assert!(text.contains("query string"), "{text}");
        assert!(text.contains("server or a proxy in front of it"), "{text}");
    }

    // --- Restact-Warning on a deploy ----------------------------------------------------

    fn text_blocks(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .filter_map(|c| c.as_text().map(|t| t.text.clone()))
            .collect()
    }

    async fn deploy_creating(warning_header: &str) -> CallToolResult {
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
            ),
            (
                201,
                format!("content-type: application/json\r\n{warning_header}"),
                b"{}",
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "get".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            ..Default::default()
        };
        let (result, changed) = deploy_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        result
    }

    #[tokio::test]
    async fn a_restact_warning_header_reaches_the_deploy_result() {
        let plain = deploy_creating("").await;
        let warned = deploy_creating(
            "restact-warning: accessor-read-boundary;verb=get;target=instance\r\n",
        )
        .await;
        assert_ne!(warned.is_error, Some(true));
        let structured = warned.structured_content.clone().unwrap();
        assert!(
            structured["warnings"]
                .as_array()
                .is_some_and(|w| w.iter().any(|x| x == "accessor-read-boundary")),
            "structured was {structured:?}"
        );
        let blocks = text_blocks(&warned);
        assert!(
            blocks.len() > text_blocks(&plain).len()
                && blocks.iter().any(|b| b.contains("accessor") && b.contains("read")),
            "a content block carries the warning: {blocks:?}"
        );
    }

    #[tokio::test]
    async fn a_deploy_without_the_header_is_unchanged() {
        let plain = deploy_creating("").await;
        let structured = plain.structured_content.clone().unwrap();
        assert!(structured.get("warnings").is_none(), "structured was {structured:?}");
        assert_eq!(text_blocks(&plain).len(), 1);
    }

    #[tokio::test]
    async fn an_unknown_or_malformed_warning_is_dropped_not_echoed() {
        for value in [
            "pwned-unknown;verb=get",
            "\"pwned-quoted\"",
            "accessor-read-boundary;verb=pwned-verb;target=object",
        ] {
            let result = deploy_creating(&format!("restact-warning: {value}\r\n")).await;
            let all = format!(
                "{} {:?}",
                text_blocks(&result).join(" "),
                result.structured_content
            );
            assert!(!all.contains("pwned"), "{value}: echoed in {all}");
            assert!(
                result.structured_content.unwrap().get("warnings").is_none(),
                "{value}: nothing known, so no warning"
            );
        }
        let long = deploy_creating(&format!(
            "restact-warning: accessor-read-boundary;verb=get;target={}\r\n",
            "A".repeat(2048)
        ))
        .await;
        let all = format!("{} {:?}", text_blocks(&long).join(" "), long.structured_content);
        assert!(!all.contains("AAAAAAAA"), "a 2 KiB value is not echoed");
    }

    // --- A verb the caller cannot see (ADR-0139) --------------------------------------

    /// Discovery lists a verb only to a caller who may read or invoke it, so a write grantee
    /// who cannot see one is not told it is absent: an unauthenticated `OPTIONS` confirms the
    /// route, and a plain redeploy goes to `PUT :code` as it did when every verb was listed.
    #[tokio::test]
    async fn an_unlisted_but_deployed_route_redeploys_via_put() {
        let (url, handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (200, "allow: GET, OPTIONS\r\n".to_string(), b""),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            ..Default::default()
        };

        let (_result, changed) = deploy_impl(&host.with_bearer(Some("bob")), args, "default", false)
            .await
            .unwrap();
        assert!(changed);

        let captured = handle.await.unwrap();
        assert_eq!(captured[1].method, "OPTIONS");
        assert_eq!(captured[1].header("authorization"), None);
        assert_eq!(captured[2].method, "PUT");
        assert_eq!(captured[2].path, "/v1/demo:shout/code");
    }

    /// An options redeploy of an unlisted, deployed route goes through `read_descriptor`,
    /// which refuses a caller who cannot read the verb: nothing is replaced.
    #[tokio::test]
    async fn an_unlisted_but_deployed_route_with_options_needs_read() {
        let (url, handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {"features": ["verb-private-default"]}, "verbs": []}"#,
            ),
            (200, "allow: POST, OPTIONS\r\n".to_string(), b""),
            (
                403,
                "content-type: application/problem+json\r\n".to_string(),
                br#"{"status":403,"detail":"read denied"}"#,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Action,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            produces: Some("text/plain".to_string()),
            ..Default::default()
        };

        let (result, changed) = deploy_impl(&host.with_bearer(Some("bob")), args, "default", false)
            .await
            .unwrap();
        assert!(!changed);
        assert_eq!(result.is_error, Some(true));
        let captured = handle.await.unwrap();
        assert_eq!(captured.len(), 3, "no write was sent");
        assert_eq!(captured[2].path, "/v1/demo:shout/meta");
    }

    /// `OPTIONS` answers for any route that RESOLVES, so it cannot tell a child from the verb
    /// itself. A route a listed definition covers (an ancestor, or a wildcard template) is a
    /// create beside it, and the probe is not even sent.
    #[tokio::test]
    async fn a_route_covered_by_a_listed_definition_is_a_create_not_a_redeploy() {
        for (listed, deploy_object, deploy_verb) in [
            ("demo:shout", "demo/sub", "shout"),
            ("ws/{id}:rowCreate", "ws/m1", "rowCreate"),
        ] {
            let route = listed.to_string();
            let host = restact::testing::mock_router(move |req| {
                if req.method == "GET" && req.path == "/.well-known/restact" {
                    return restact::testing::json_reply(
                        200,
                        &json!({"service": {}, "verbs": [
                            {"route": route, "verb": {"name": "x", "kind": "function"}}]}),
                    );
                }
                if req.method == "OPTIONS" {
                    return (200, "allow: GET, OPTIONS\r\n".to_string(), Vec::new());
                }
                (200, "content-type: application/json\r\n".to_string(), b"{}".to_vec())
            })
            .await;
            let client = HostClient::new(&host.url, None).unwrap();
            let args = DeployArgs {
                object: deploy_object.to_string(),
                verb: deploy_verb.to_string(),
                kind: VerbKind::Function,
                language: Some("text/javascript".to_string()),
                source: "return 1;".to_string(),
                ..Default::default()
            };
            let (_r, changed) = deploy_impl(&client.with_bearer(None), args, "default", false)
                .await
                .unwrap();
            assert!(changed, "{listed}");
            let seen = host.requests();
            let last = seen.last().unwrap();
            assert_eq!(last.method, "POST", "{listed}: {seen:?}");
            assert!(last.path.starts_with("/v1/modules?"), "{listed}: {}", last.path);
            assert!(seen.iter().all(|r| r.method != "OPTIONS"), "{listed}: no probe is sent");
        }
    }

    /// A probe that fails at transport level is a failure to report, never a create. The host
    /// would accept a POST here, so a create would succeed: only the mapping keeps it unsent.
    #[tokio::test]
    async fn a_failed_probe_is_surfaced_not_turned_into_a_create() {
        let host = restact::testing::mock_router(|req| match req.method.as_str() {
            "GET" => restact::testing::json_reply(200, &json!({"service": {}, "verbs": []})),
            // A header line with no colon: the response cannot be parsed.
            "OPTIONS" => (200, "not a header line\r\n".to_string(), Vec::new()),
            _ => (201, "content-type: application/json\r\n".to_string(), b"{}".to_vec()),
        })
        .await;
        let client = HostClient::new(&host.url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            ..Default::default()
        };
        // Either a tool error or a protocol error is a surfaced failure; a create is neither.
        if let Ok((result, changed)) = deploy_impl(&client.with_bearer(None), args, "default", false).await {
            assert!(!changed);
            assert_eq!(result.is_error, Some(true));
        }
        let seen = host.requests();
        assert!(seen.iter().any(|r| r.method == "OPTIONS"), "{seen:?}");
        assert!(seen.iter().all(|r| r.method != "POST" && r.method != "PUT"), "{seen:?}");
    }

    /// The probe never carries a credential, not even the env-configured bearer.
    #[tokio::test]
    async fn the_probe_carries_no_authorization_even_with_an_env_bearer() {
        let (url, handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (200, "allow: GET, OPTIONS\r\n".to_string(), b""),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, Some("env".to_string())).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            ..Default::default()
        };
        deploy_impl(&host.with_bearer(None), args, "default", false).await.unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured[1].method, "OPTIONS");
        assert_eq!(captured[1].header("authorization"), None);
        assert_eq!(captured[2].header("authorization"), Some("Bearer env"));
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
            (
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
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

    /// Discovery listing the given routes; every other request answers as a host would for a
    /// new route (404 on OPTIONS, 200 elsewhere, 204 on DELETE).
    async fn host_listing(routes: &'static [&'static str]) -> restact::testing::MockHost {
        restact::testing::mock_router(|req| {
            let path = req.path.split('?').next().unwrap_or("");
            if req.method == "GET" && path == "/.well-known/restact" {
                return restact::testing::json_reply(
                    200,
                    &json!({"service": {}, "verbs": routes.iter()
                        .map(|r| json!({"route": r, "verb": {"name": "run", "kind": "function"}}))
                        .collect::<Vec<_>>()}),
                );
            }
            match req.method.as_str() {
                "OPTIONS" => (404, "content-type: application/problem+json\r\n".to_string(), OPTIONS_404.to_vec()),
                "DELETE" => (204, String::new(), Vec::new()),
                _ => restact::testing::json_reply(200, &json!({})),
            }
        })
        .await
    }

    /// The tool name a deploy announces is the one tools/list will show: a route sharing its
    /// encoding with another is listed hashed, never bare.
    #[tokio::test]
    async fn deploy_announces_the_listed_name_of_a_route_that_shares_an_encoding() {
        let host = host_listing(&["team.x/y:run"]).await;
        let client = HostClient::new(&host.url, None).unwrap();
        let args = DeployArgs {
            object: "team-x/y".to_string(),
            verb: "run".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
            source: "return 1;".to_string(),
            calls: None,
            produces: None,
            ..Default::default()
        };
        let (result, changed) = deploy_impl(&client.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        assert_ne!(result.is_error, Some(true), "{:?}", result.content);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["route"], "team-x/y:run");
        assert_eq!(structured["tool"], "team-x_y__run_9a6b6cc39d78b367");
    }

    #[tokio::test]
    async fn delete_announces_the_listed_name_of_a_route_that_shares_an_encoding() {
        // Both routes are listed (the squatter contested) when the squatter is deleted.
        let host = host_listing(&["team.x/y:run", "team-x/y:run"]).await;
        let client = HostClient::new(&host.url, None).unwrap();
        let args = DeleteArgs {
            object: "team-x/y".to_string(),
            verb: "run".to_string(),
        };
        let (result, changed) = delete_impl(&client.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["route"], "team-x/y:run");
        assert_eq!(structured["tool"], "team-x_y__run_9a6b6cc39d78b367");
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
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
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
            language: Some("text/javascript".to_string()),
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
        // The delete, then the discovery fetch that names the tool as `tools/list` shows it.
        let (url, handle) = mock_sequence(vec![
            (204, String::new(), b""),
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {}, "verbs": []}"#,
            ),
        ])
        .await;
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
    async fn delete_without_discovery_names_no_tool() {
        let (url, _handle) = mock_sequence(vec![
            (204, String::new(), b""),
            (500, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeleteArgs { object: "demo".to_string(), verb: "shout".to_string() };
        let (result, changed) = delete_impl(&host.with_bearer(None), args, "default", false)
            .await
            .unwrap();
        assert!(changed);
        assert_ne!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["route"], "demo:shout");
        assert!(structured.get("tool").is_none(), "{structured}");
        let text = format!("{:?}", result.content);
        assert!(!text.contains("MCP tool") && !text.contains("demo__shout"), "{text}");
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
            language: Some("text/javascript".to_string()),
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
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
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
        assert!(hint_text(&result).contains(crate::mcp::guide::GUIDE_URI));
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
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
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
        assert!(hint_text(&result).contains(crate::mcp::guide::GUIDE_URI));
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
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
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
        assert!(!hint_text(&result).contains(crate::mcp::guide::GUIDE_URI));
    }

    #[tokio::test]
    async fn deploy_503_unavailable_gets_no_guide_hint_and_says_retry() {
        // restact#491: a validation TIMEOUT is 503 `unavailable` -- not a verdict on the
        // source, so the "rewrite your code" authoring-guide hint must not fire; the
        // agent should be told to retry.
        let problem_body: &'static [u8] =
            br#"{"status":503,"restact_code":"unavailable","detail":"source validation timed out"}"#;
        let (url, _handle) = mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                DISCOVERY_EMPTY.as_bytes(),
            ),
            (
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
            ),
            (
                503,
                "content-type: application/problem+json\r\nretry-after: 2\r\n".to_string(),
                problem_body,
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();

        let (result, changed) = deploy_impl(
            &host.with_bearer(None),
            deploy_args_for_hint_tests(),
            "default",
            false,
        )
        .await
        .unwrap();
        assert!(!changed, "a 503 stores nothing");
        let text = hint_text(&result);
        assert!(!text.contains(crate::mcp::guide::GUIDE_URI), "503 must not point at the authoring guide: {text}");
        assert!(text.to_lowercase().contains("retry"), "503 text must tell the caller to retry: {text}");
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
            language: Some("text/javascript".to_string()),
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
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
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
            language: Some("text/javascript".to_string()),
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
    /// dynamic tool (a failure seen in a field run; see DESIGN.md's M8 section), so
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
            (
                404,
                "content-type: application/problem+json\r\n".to_string(),
                OPTIONS_404,
            ),
            (200, "content-type: application/json\r\n".to_string(), b"{}"),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let args = DeployArgs {
            object: "demo".to_string(),
            verb: "shout".to_string(),
            kind: VerbKind::Function,
            language: Some("text/javascript".to_string()),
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

/// M9 task 2 (DESIGN.md D23): `deploy_verb` options on new verbs, the refused options
/// redeploy, the `created` flag and the D12 echo. Written BEFORE the implementation; every test
/// goes through `parse_deploy_args(json)`, never a `DeployArgs` literal, so the tests do
/// not depend on how the implementer shapes the struct.
///
/// The host here is a ROUTE-aware mock (`mock_router`), not an ordered script, so the
/// tests pin WHAT is sent, not how many discoveries precede it, and every await is
/// bounded: a regressed bridge fails an assertion instead of hanging the suite.
#[cfg(test)]
mod m9_deploy_tests {
    use super::*;
    use rmcp::model::ErrorCode;
    use std::collections::BTreeMap;

    use restact::testing::{bounded, json_reply, mock_router, problem_reply, MockHost};
    use restact::host::HostClient;

    const ROUTE: &str = "demo:shout";

    fn default_policy() -> Value {
        // The real host renders a single matcher as a bare string, several as an array.
        json!({"owner": "sub:wiz", "read": "public", "execute": "public", "write": "owner"})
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
    /// an owner replacement; `false` models one that preserves it (ADR-0108 D3): restact-mcp
    /// must be correct against both.
    struct World {
        descriptor: Option<Value>,
        policy: Value,
        post_resets_policy: bool,
        meta_status: u16,
        put_policy_status: u16,
        post_reply: Option<(u16, String)>,
        /// The body of a successful `POST /v1/modules` (default `{}`).
        post_ok: Option<Value>,
        features: Vec<&'static str>,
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
                features: vec!["conditional-requests"],
            }
        }
        /// A host that advertises ADR-0108's born-private token (an options redeploy is
        /// offered) and its conditional-management token.
        fn born_private(mut self) -> World {
            self.features = vec![
                "conditional-requests",
                "verb-private-default",
                "verb-conditional-requests",
            ];
            self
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
                        &json!({"service": {"features": world.features}, "verbs": verbs}),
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
                    json_reply(201, &world.post_ok.clone().unwrap_or(json!({})))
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

    fn query(req: &restact::testing::CapturedRequest) -> BTreeMap<String, String> {
        reqwest::Url::parse(&format!("http://h{}", req.path))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn module_posts(host: &MockHost) -> Vec<restact::testing::CapturedRequest> {
        host.requests()
            .into_iter()
            .filter(|r| r.method == "POST" && r.path.starts_with("/v1/modules"))
            .collect()
    }

    fn one_post(host: &MockHost) -> restact::testing::CapturedRequest {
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

    // --- options redeploy of an existing route is refused ---

    /// Every option, each alone, on an existing route: a tool error naming it, and nothing
    /// but discovery reaches the host. (Includes `calls`/`produces`, which ride the same
    /// replacing path and must never be silently dropped.)
    #[tokio::test]
    async fn every_option_on_an_existing_route_is_refused_and_nothing_is_sent() {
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
            let (result, changed) = deploy(&host, extra.clone()).await;
            assert_eq!(result.is_error, Some(true), "{extra}");
            assert!(!changed, "{extra}");
            let key = extra
                .as_object()
                .and_then(|m| m.keys().next().cloned())
                .unwrap_or_default();
            assert!(
                all_text(&result).contains(&key),
                "{extra}: {}",
                all_text(&result)
            );
            assert!(
                all_text(&result).contains("source"),
                "must say a source-only redeploy still works: {}",
                all_text(&result)
            );
            let sent: Vec<String> = host
                .requests()
                .iter()
                .filter(|r| !r.path.starts_with("/.well-known"))
                .map(|r| format!("{} {}", r.method, r.path))
                .collect();
            assert!(
                sent.is_empty(),
                "{extra}: nothing may be sent, got {sent:?}"
            );
        }
    }

    /// A source-only redeploy still works, never touches the policy, and keeps the verb's
    /// own source media type unless the caller names one (review spec gap).
    #[tokio::test]
    async fn source_only_redeploy_keeps_the_descriptors_media_type_unless_language_is_given() {
        let mut descriptor = full_descriptor();
        descriptor["sourceMediaType"] = json!("text/x-custom");
        let host = host_for(World::with(descriptor.clone())).await;
        let (result, _) = deploy(&host, json!({})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let put = host
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .expect("a PUT :code");
        assert_eq!(put.header("content-type"), Some("text/x-custom"));
        assert!(host
            .requests()
            .iter()
            .all(|r| !r.path.contains("policy") && r.method != "POST"));

        let host = host_for(World::with(descriptor)).await;
        let (_, _) = deploy(&host, json!({"language": "text/javascript"})).await;
        let put = host
            .requests()
            .into_iter()
            .find(|r| r.method == "PUT")
            .unwrap();
        assert_eq!(put.header("content-type"), Some("text/javascript"));
    }

    /// A create with no `language` is `text/javascript`.
    #[tokio::test]
    async fn create_without_language_uses_text_javascript() {
        let host = host_for(World::absent()).await;
        let (_, _) = deploy(&host, json!({})).await;
        assert_eq!(
            query(&one_post(&host)).get("lang").map(String::as_str),
            Some("text/javascript")
        );
    }

    // --- alias spellings of an existing route (review R1) ----------------------------------

    /// The host normalizes object paths (empty segments dropped, every `{...}` is one
    /// wildcard), so `demo/`, `/demo` and `demo//` ARE `demo:shout`. An options call must be
    /// refused (never a replacing POST) and a source-only call must PUT the canonical route.
    #[test]
    fn canonical_route_mirrors_the_hosts_normalization() {
        // split on the LAST colon
        assert_eq!(canonical_route("a:b:c"), "a:b:c");
        assert_eq!(canonical_route(":bulk"), ":bulk");
        assert_eq!(canonical_route("noColon"), ":noColon");
        // empty segments are dropped
        assert_eq!(canonical_route("//a//b/:v"), "a/b:v");
        assert_eq!(canonical_route("demo/:shout"), "demo:shout");
        // every {...} segment is the one wildcard, spelled {id}
        assert_eq!(canonical_route("t/{wsid}/x/{y}:v"), "t/{id}/x/{id}:v");
        // a brace that is not a whole segment is a literal
        assert_eq!(canonical_route("t/a{b}:v"), "t/a{b}:v");
        // distinct verbs / literals stay distinct
        assert_ne!(canonical_route("a:v"), canonical_route("a:w"));
        assert_ne!(canonical_route("a/b:v"), canonical_route("a/c:v"));
    }

    /// The pins that kill the four mutations the first table let
    /// survive (first-`:` split, leading-`{`-only wildcard, trimmed verb, lowercased segments).
    #[test]
    fn canonical_route_pins_the_rules_the_first_table_left_open() {
        // the LAST colon splits the verb; an empty segment inside the object part is dropped
        assert_eq!(canonical_route("a:x//y:v"), "a:x/y:v");
        assert_eq!(canonical_route("/c:d//e/:v"), "c:d/e:v");
        // a first-colon split would make these two differ from their spelling above
        assert_eq!(canonical_route("c:d//e:v"), canonical_route("c:d/e:v"));
        assert_ne!(canonical_route("c:d/e:v"), canonical_route("c/d/e:v"));
        // a wildcard needs BOTH braces (host `parse_pattern`): one brace is a literal
        assert_eq!(canonical_route("t/{b:v"), "t/{b:v");
        assert_eq!(canonical_route("t/b}:v"), "t/b}:v");
        assert_ne!(canonical_route("t/{b:v"), canonical_route("t/{id}:v"));
        // the verb is kept exactly: no trimming, no case folding
        assert_eq!(canonical_route("a:v "), "a:v ");
        assert_ne!(canonical_route("a:v "), canonical_route("a:v"));
        assert_eq!(canonical_route("a:Shout"), "a:Shout");
        assert_ne!(canonical_route("a:Shout"), canonical_route("a:shout"));
        // segments are kept exactly: no case folding, no trimming
        assert_eq!(canonical_route("A/b:v"), "A/b:v");
        assert_ne!(canonical_route("A/b:v"), canonical_route("a/b:v"));
        assert_ne!(canonical_route("a /b:v"), canonical_route("a/b:v"));
        // dot segments are literals to the host's registry, never collapsed
        assert_eq!(canonical_route("demo/../demo:v"), "demo/../demo:v");
        assert_eq!(canonical_route("demo/./demo:v"), "demo/./demo:v");
    }

    #[tokio::test]
    async fn alias_spellings_of_an_existing_route_are_the_existing_route() {
        for alias in ["demo/", "/demo", "demo//", "//demo//"] {
            let host = host_for(World::with(full_descriptor())).await;
            let (result, changed) = deploy(&host, json!({"object": alias, "wall_ms": 3000})).await;
            assert_eq!(result.is_error, Some(true), "{alias}");
            assert!(!changed, "{alias}");
            assert!(module_posts(&host).is_empty(), "{alias}: no replacing POST");

            let host = host_for(World::with(full_descriptor())).await;
            let (result, changed) = deploy(&host, json!({"object": alias})).await;
            assert_ne!(
                result.is_error,
                Some(true),
                "{alias}: {}",
                all_text(&result)
            );
            assert!(changed, "{alias}");
            assert!(
                module_posts(&host).is_empty(),
                "{alias}: source-only must not POST"
            );
            assert!(
                host.requests()
                    .iter()
                    .any(|r| r.method == "PUT" && r.path == format!("/v1/{ROUTE}/code")),
                "{alias}: the PUT targets the discovery route, got {:?}",
                host.requests()
                    .iter()
                    .map(|r| format!("{} {}", r.method, r.path))
                    .collect::<Vec<_>>()
            );
            assert_eq!(structured(&result)["created"], json!(false), "{alias}");
        }
    }

    /// `things/{wsid}` is the registry key `things/{id}`; discovery renders `{id}`.
    #[tokio::test]
    async fn template_spellings_match_the_discovery_wildcard() {
        for alias in [
            "things/{wsid}",
            "things/{id}/",
            "/things/{id}",
            "things//{x}",
        ] {
            let host = mock_router(move |req| {
                let path = req.path.split('?').next().unwrap_or("").to_string();
                match (req.method.as_str(), path.as_str()) {
                    ("GET", "/.well-known/restact") => json_reply(
                        200,
                        &json!({"service": {}, "verbs": [{"route": "things/{id}:inc",
                            "verb": {"name": "inc", "kind": "function", "runsAs": "owner",
                                     "sourceMediaType": "text/javascript"}}]}),
                    ),
                    ("PUT", p) if p.ends_with("/code") => (204, String::new(), Vec::new()),
                    ("POST", _) => json_reply(201, &json!({})),
                    _ => problem_reply(404, "mock"),
                }
            })
            .await;
            let client = HostClient::new(&host.url, None).unwrap();
            let args = |extra: Value| {
                let mut m = json!({"object": alias, "verb": "inc", "kind": "function", "source": "return 1;"});
                if let (Some(b), Some(e)) = (m.as_object_mut(), extra.as_object()) {
                    b.extend(e.clone());
                }
                parse_deploy_args(m.as_object().cloned()).unwrap()
            };
            let (r, _) = bounded(deploy_impl(
                &client.with_bearer(None),
                args(json!({"wall_ms": 9})),
                "default",
                false,
            ))
            .await
            .unwrap();
            assert_eq!(r.is_error, Some(true), "{alias}");
            let (r, _) = bounded(deploy_impl(
                &client.with_bearer(None),
                args(json!({})),
                "default",
                false,
            ))
            .await
            .unwrap();
            assert_ne!(r.is_error, Some(true), "{alias}");
            assert!(module_posts(&host).is_empty(), "{alias}: never POST");
            assert!(
                host.requests().iter().any(|q| q.method == "PUT"
                    && q.path.replace("%7B", "{").replace("%7D", "}")
                        == "/v1/things/{id}:inc/code"),
                "{alias}: PUT goes to the discovery route"
            );
        }
    }

    /// A non-default `language` on a create is the one sent.
    #[tokio::test]
    async fn create_with_a_non_default_language_sends_it() {
        let host = host_for(World::absent()).await;
        let (_, _) = deploy(&host, json!({"language": "text/x-custom"})).await;
        let post = one_post(&host);
        assert_eq!(
            query(&post).get("lang").map(String::as_str),
            Some("text/x-custom")
        );
        assert_eq!(post.header("content-type"), Some("text/x-custom"));
    }

    // --- refusals ---------------------------------------------------------------------------

    /// `POST /v1/modules` ignores If-Match, so an options redeploy cannot honour it either
    /// (SPEC-GAPS (k)): refused, never sent, never silently
    /// unconditional.
    #[tokio::test]
    async fn options_redeploy_with_if_match_is_refused_and_nothing_is_written() {
        let host = host_for(World::with(full_descriptor())).await;
        let client = HostClient::new(&host.url, None).unwrap();
        let options = restact::host::RequestOptions {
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

    /// The D12 criterion is structural (the verb runs as its owner AND is granted
    /// `llm`), not a scan of the source. A new owner ACTION is granted `llm` unless it
    /// withholds it, so it warns even when its source never mentions `llm`.
    #[tokio::test]
    async fn d12_warns_when_a_new_owner_action_is_granted_llm_whatever_its_source_says() {
        for source in [LLM_SOURCE, "function invoke(i){ return 1; }"] {
            let host = host_for(World::absent()).await;
            let (result, changed) = deploy(
                &host,
                json!({"kind": "action", "runs_as": "owner", "source": source}),
            )
            .await;
            assert!(changed, "the warning never blocks the deploy");
            assert_eq!(module_posts(&host).len(), 1);
            assert_d12_warning(&result);
        }
    }

    #[tokio::test]
    async fn d12_is_silent_when_the_owner_verb_withholds_llm() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(
            &host,
            json!({"kind": "action", "runs_as": "owner", "llm": "deny", "source": LLM_SOURCE}),
        )
        .await;
        assert_no_warning(&result);
    }

    /// The host never grants a function `llm`, so a source that mentions it is not a spend risk.
    #[tokio::test]
    async fn d12_is_silent_for_an_owner_function_even_if_its_source_mentions_llm() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(&host, json!({"runs_as": "owner", "source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    #[tokio::test]
    async fn d12_is_silent_for_llm_without_runs_as() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    /// A source-only redeploy of an owner verb: granted `llm` comes from its descriptor's
    /// interfaces, so a source that never mentions `llm` still warns, and a verb without the
    /// grant stays silent even if the new source mentions it.
    #[tokio::test]
    async fn d12_on_a_source_only_redeploy_follows_the_descriptors_llm_grant() {
        let host = host_for(World::with(full_descriptor())).await;
        let (result, _) = deploy(&host, json!({"source": "function invoke(i){ return 1; }"})).await;
        assert!(module_posts(&host).is_empty(), "still a bare PUT");
        assert_d12_warning(&result);

        let mut no_llm = full_descriptor();
        if let Some(i) = no_llm["capabilities"]["interfaces"].as_array_mut() {
            i.retain(|v| v.as_str() != Some("rest-act:plugin/llm"));
        }
        let host = host_for(World::with(no_llm)).await;
        let (result, _) = deploy(&host, json!({"source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    #[tokio::test]
    async fn d12_is_silent_on_a_source_only_redeploy_of_a_caller_run_verb() {
        let host = host_for(World::with(plain_descriptor())).await;
        let (result, _) = deploy(&host, json!({"source": LLM_SOURCE})).await;
        assert_no_warning(&result);
    }

    /// An options redeploy re-declares the verb: an owner verb that was an action with `llm`
    /// withheld (absent from its interfaces) carries the withhold, so it stays silent; a
    /// function turned into an action is newly granted `llm` and warns.
    #[tokio::test]
    async fn d12_on_an_options_redeploy_follows_the_resulting_grant() {
        let mut action = full_descriptor();
        action["kind"] = json!("action");
        if let Some(i) = action["capabilities"]["interfaces"].as_array_mut() {
            i.retain(|v| v.as_str() != Some("rest-act:plugin/llm"));
        }
        let host = host_for(World::with(action).born_private()).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "wall_ms": 1500})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert_no_warning(&result);

        let host = host_for(World::with(full_descriptor()).born_private()).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "wall_ms": 1500})).await;
        assert_d12_warning(&result);
    }

    // --- ADR-0108: options redeploy on a born-private host --------------------------

    fn requests_except_discovery(host: &MockHost) -> Vec<String> {
        host.requests()
            .iter()
            .filter(|r| !r.path.starts_with("/.well-known"))
            .map(|r| format!("{} {}", r.method, r.path.split('?').next().unwrap_or("")))
            .collect()
    }

    /// The whole point of D3: an owner replacement keeps the policy, so the bridge sends ONE
    /// `POST /v1/modules` (after reading the descriptor) and never reads, writes or restores a
    /// policy. A reset-then-restore would reopen the exposure window D3 closed.
    #[tokio::test]
    async fn born_private_options_redeploy_is_one_post_and_never_touches_the_policy() {
        let host = host_for(World::with(full_descriptor()).born_private()).await;
        let (result, changed) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        assert_eq!(
            requests_except_discovery(&host),
            vec![
                format!("GET /v1/{ROUTE}/meta"),
                "POST /v1/modules".to_string()
            ],
            "read the descriptor, then exactly one replacing POST: no policy read/write, no PUT :code"
        );
        assert_eq!(structured(&result)["created"], json!(false));
        assert_ne!(structured(&result)["policyRestored"], json!(true));
    }

    /// Every declaration the caller did not name is carried from the descriptor, because
    /// `POST /v1/modules` re-declares everything from the upload (D3).
    #[tokio::test]
    async fn born_private_options_redeploy_carries_every_unnamed_declaration() {
        let host = host_for(World::with(full_descriptor()).born_private()).await;
        let (_, _) = deploy(&host, json!({"description": "Louder."})).await;
        let q = query(&one_post(&host));
        assert_eq!(
            q,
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
            ]),
            "named description overrides; everything else rides over; no withhold (every grant held)"
        );
    }

    /// A grant the verb does not hold stays withheld (a redeploy never widens). compose and
    /// object are always declared by the runner, so their absence is an explicit withhold.
    #[tokio::test]
    async fn born_private_options_redeploy_keeps_an_explicit_withhold() {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        d["capabilities"]["interfaces"] = json!([
            "rest-act:plugin/host",
            "rest-act:plugin/event",
            "rest-act:plugin/llm",
            "rest-act:plugin/identity"
        ]);
        let host = host_for(World::with(d).born_private()).await;
        let (_, _) = deploy(&host, json!({"kind": "action", "wall_ms": 3000})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("compose").map(String::as_str), Some("deny"), "{q:?}");
        assert_eq!(q.get("object").map(String::as_str), Some("deny"), "{q:?}");
        assert!(!q.contains_key("event") && !q.contains_key("llm"), "{q:?}");
    }

    /// An ACTION that lacks `llm` was denied it (explicitly or by its own runner), and the
    /// withhold is carried.
    #[tokio::test]
    async fn born_private_options_redeploy_carries_llm_deny_from_an_action() {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        d["capabilities"]["interfaces"] = json!([
            "rest-act:plugin/host",
            "rest-act:plugin/compose",
            "rest-act:plugin/object",
            "rest-act:plugin/event",
            "rest-act:plugin/identity"
        ]);
        let host = host_for(World::with(d).born_private()).await;
        let (_, _) = deploy(&host, json!({"kind": "action", "wall_ms": 3000})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("llm").map(String::as_str), Some("deny"), "{q:?}");
    }

    /// A FUNCTION is never granted `llm`: its missing grant is the host's implicit default,
    /// not something the owner set. Changing the kind to action must NOT turn it into an
    /// explicit `llm=deny` (the bridge would silently remove a capability the new kind has).
    #[tokio::test]
    async fn born_private_function_to_action_change_does_not_invent_an_llm_deny() {
        let mut d = plain_descriptor();
        d["capabilities"]["interfaces"] = json!([
            "rest-act:plugin/host",
            "rest-act:plugin/compose",
            "rest-act:plugin/object",
            "rest-act:plugin/event",
            "rest-act:plugin/identity"
        ]);
        let host = host_for(World::with(d).born_private()).await;
        let (_, _) = deploy(
            &host,
            json!({"kind": "action", "description": "now an action"}),
        )
        .await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("kind").map(String::as_str), Some("action"), "{q:?}");
        assert!(
            !q.contains_key("llm"),
            "an implicit function default must not become an explicit deny: {q:?}"
        );
    }

    #[tokio::test]
    async fn born_private_options_redeploy_with_exec_sends_it_and_still_writes_no_policy() {
        let host = host_for(World::with(full_descriptor()).born_private()).await;
        let (result, _) = deploy(&host, json!({"exec": "public"})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("exec").map(String::as_str), Some("public"), "{q:?}");
        assert!(
            requests_except_discovery(&host)
                .iter()
                .all(|r| !r.ends_with("/policy")),
            "D2/D3: exec overrides execute inside the one POST"
        );
    }

    /// The redeploy keeps the verb's own media type unless the caller names one.
    #[tokio::test]
    async fn born_private_options_redeploy_keeps_the_verbs_media_type() {
        let mut d = full_descriptor();
        d["sourceMediaType"] = json!("text/x-custom");
        let host = host_for(World::with(d).born_private()).await;
        let (_, _) = deploy(&host, json!({"wall_ms": 20000})).await;
        let post = one_post(&host);
        assert_eq!(post.header("content-type"), Some("text/x-custom"));
        assert_eq!(
            query(&post).get("lang").map(String::as_str),
            Some("text/x-custom")
        );
    }

    #[tokio::test]
    async fn born_private_unreadable_meta_refuses_the_options_redeploy_and_sends_no_post() {
        let mut world = World::with(full_descriptor()).born_private();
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
        assert!(module_posts(&host).is_empty());
    }

    /// A non-owner replacement that carries `exec` is the host's 400 (ADR-0060 D2): it is
    /// surfaced, not retried or reworded into success.
    #[tokio::test]
    async fn born_private_a_hosts_refusal_of_the_replacement_is_a_tool_error() {
        let mut world = World::with(full_descriptor()).born_private();
        world.post_reply = Some((
            400,
            r#"{"type":"about:blank","title":"invalid","status":400,"detail":"exec is owner-only"}"#
                .to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"exec": "public"})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        // The request WAS sent (one POST carrying exec=public) and the host's own words come
        // back: a bridge-side refusal that sent nothing would not satisfy this.
        let posts = module_posts(&host);
        assert_eq!(posts.len(), 1, "exactly one POST /v1/modules");
        assert_eq!(
            query(&posts[0]).get("exec").map(String::as_str),
            Some("public")
        );
        assert!(
            all_text(&result).contains("exec is owner-only"),
            "{}",
            all_text(&result)
        );
    }

    /// The refusal of PR A stays for a host that does not advertise the born-private token:
    /// a replacement there would be public until its policy could be put back.
    #[tokio::test]
    async fn without_the_born_private_token_the_options_redeploy_is_still_refused() {
        let mut world = World::with(full_descriptor());
        world.features = vec!["conditional-requests", "verb-conditional-requests"];
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"wall_ms": 20000})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(
            all_text(&result).contains("verb-private-default"),
            "names the token it needs: {}",
            all_text(&result)
        );
        assert!(requests_except_discovery(&host).is_empty());
    }

    // --- create-only (If-None-Match: *) ---------------------------------------------------

    fn create_only() -> restact::host::RequestOptions {
        restact::host::RequestOptions {
            if_none_match: Some("*".to_string()),
            ..Default::default()
        }
    }

    async fn deploy_with(
        host: &MockHost,
        options: restact::host::RequestOptions,
        extra: Value,
    ) -> (CallToolResult, bool) {
        let client = HostClient::new(&host.url, None).unwrap();
        bounded(deploy_impl(
            &client.with_bearer(None).with_options(options),
            dargs(extra),
            "default",
            false,
        ))
        .await
        .expect("deploy_impl returns a result, not a protocol error")
    }

    #[tokio::test]
    async fn create_only_on_a_new_route_posts_with_if_none_match_star() {
        let host = host_for(World::absent().born_private()).await;
        let (result, changed) = deploy_with(&host, create_only(), json!({})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let post = one_post(&host);
        assert_eq!(post.header("if-none-match"), Some("*"));
        assert_eq!(structured(&result)["created"], json!(true));
    }

    /// Create-only must go through `POST /v1/modules` even when discovery lists the route:
    /// a bare `PUT :code` would replace it, and the host's `412` is the authority (it also
    /// covers a route this caller cannot see).
    #[tokio::test]
    async fn create_only_on_an_existing_route_still_posts_so_the_host_answers_412() {
        let mut world = World::with(plain_descriptor()).born_private();
        world.post_reply = Some((
            412,
            r#"{"type":"about:blank","title":"precondition failed","status":412,"restact_code":"precondition-failed"}"#
                .to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy_with(&host, create_only(), json!({})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed, "the route was not replaced");
        let post = one_post(&host);
        assert_eq!(post.header("if-none-match"), Some("*"));
        assert!(
            host.requests()
                .iter()
                .all(|r| !(r.method == "PUT" && r.path.ends_with("/code"))),
            "never a bare PUT: that would replace the verb"
        );
    }

    #[tokio::test]
    async fn create_only_with_if_match_is_refused_and_nothing_is_sent() {
        let host = host_for(World::absent().born_private()).await;
        let options = restact::host::RequestOptions {
            if_match: Some("\"e1\"".to_string()),
            if_none_match: Some("*".to_string()),
            ..Default::default()
        };
        let (result, changed) = deploy_with(&host, options, json!({})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(requests_except_discovery(&host).is_empty());
        assert!(
            all_text(&result).contains("if_match") && all_text(&result).contains("if_none_match"),
            "{}",
            all_text(&result)
        );
    }

    // --- an unsupported create is said plainly (ADR-0108 D13) -------------------

    #[tokio::test]
    async fn an_unsupported_create_is_a_plain_refusal_naming_the_token_not_a_transient_failure() {
        for status in [404u16, 405, 501] {
            let mut world = World::absent();
            world.post_reply = Some((
                status,
                format!(r#"{{"type":"about:blank","title":"no","status":{status}}}"#),
            ));
            let host = host_for(world).await;
            let (result, changed) = deploy(&host, json!({})).await;
            assert_eq!(result.is_error, Some(true), "{status}");
            assert!(!changed, "{status}");
            let text = all_text(&result);
            assert!(
                text.contains("verb-reference-deployment"),
                "{status}: {text}"
            );
            assert!(
                text.to_lowercase().contains("not retry"),
                "{status}: {text}"
            );
        }
    }

    #[tokio::test]
    async fn another_create_failure_is_not_reworded_as_unsupported() {
        let mut world = World::absent();
        world.post_reply = Some((
            403,
            r#"{"type":"about:blank","title":"forbidden","status":403}"#.to_string(),
        ));
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!all_text(&result).contains("verb-reference-deployment"));
    }

    // --- a create is create-only whenever the host can make it so (D10) ---------------------

    /// SPEC-GAPS (k): the bridge's "absent from discovery" check and its POST are not atomic;
    /// under the token the host closes the race, so every create asks for it.
    #[tokio::test]
    async fn a_create_of_an_absent_route_is_create_only_when_the_host_advertises_the_token() {
        let host = host_for(World::absent().born_private()).await;
        let (result, _) = deploy(&host, json!({})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert_eq!(one_post(&host).header("if-none-match"), Some("*"));
    }

    #[tokio::test]
    async fn a_create_sends_no_if_none_match_to_a_host_that_does_not_advertise_the_token() {
        let host = host_for(World::absent()).await;
        let (_, _) = deploy(&host, json!({})).await;
        assert_eq!(
            one_post(&host).header("if-none-match"),
            None,
            "the host would ignore it, and the bridge must not pretend it is atomic"
        );
    }

    /// The race this closes: another caller made the verb after discovery. The host's 412 is
    /// reported as a refusal that says nothing was replaced.
    #[tokio::test]
    async fn a_lost_create_race_is_a_412_that_says_nothing_was_replaced() {
        let mut world = World::absent().born_private();
        world.post_reply = Some((
            412,
            r#"{"type":"about:blank","title":"precondition failed","status":412}"#.to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(
            all_text(&result).contains("nothing was replaced"),
            "{}",
            all_text(&result)
        );
    }

    // --- verb-declared schemas (ADR-0137 D8, restactd#808) ---------------------------------

    fn schema_world(mut world: World) -> World {
        world.features.push("verb-schemas");
        world
    }

    fn in_schema() -> Value {
        json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]})
    }

    fn out_schema() -> Value {
        json!({"type": "object", "properties": {"n": {"type": "integer"}}})
    }

    /// A create on a host with the token sends each schema as a compact JSON query parameter.
    #[tokio::test]
    async fn create_sends_compact_input_and_output_schema_parameters() {
        let host = host_for(schema_world(World::absent())).await;
        let (result, _) = deploy(
            &host,
            json!({"input_schema": in_schema(), "output_schema": out_schema()}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("input_schema"), Some(&serde_json::to_string(&in_schema()).unwrap()));
        assert_eq!(q.get("output_schema"), Some(&serde_json::to_string(&out_schema()).unwrap()));
        assert!(!q["input_schema"].contains(' ') && !q["input_schema"].contains('\n'), "compact");
    }

    /// A non-object schema (`true`, `{"type":"string"}`) is a legal declaration and passes through.
    #[tokio::test]
    async fn create_passes_a_non_object_rooted_schema_through() {
        let host = host_for(schema_world(World::absent())).await;
        let (result, _) = deploy(&host, json!({"input_schema": {"type": "string"}})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert_eq!(query(&one_post(&host)).get("input_schema").map(String::as_str), Some(r#"{"type":"string"}"#));
    }

    /// Negative: a host that does not advertise `verb-schemas` is never sent the parameter;
    /// the refusal names the token and nothing at all goes out (new route and existing route).
    #[tokio::test]
    async fn a_host_without_the_token_refuses_and_nothing_is_sent() {
        for extra in [
            json!({"input_schema": in_schema()}),
            json!({"output_schema": out_schema()}),
            json!({"input_schema": in_schema(), "output_schema": out_schema()}),
        ] {
            for world in [World::absent(), World::with(plain_descriptor()).born_private()] {
                let host = host_for(world).await;
                let (result, changed) = deploy(&host, extra.clone()).await;
                assert_eq!(result.is_error, Some(true), "{extra}");
                assert!(!changed, "{extra}");
                assert!(all_text(&result).contains("verb-schemas"), "{extra}: {}", all_text(&result));
                assert!(
                    requests_except_discovery(&host).is_empty(),
                    "{extra}: nothing may be sent, got {:?}",
                    requests_except_discovery(&host)
                );
                assert!(host.requests().iter().all(|r| r.method != "POST" && r.method != "PUT"));
            }
        }
    }

    /// `null` ("declare none") sends nothing, so a host without the token is not refused.
    #[tokio::test]
    async fn a_null_schema_needs_no_token() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(&host, json!({"input_schema": null})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(!query(&one_post(&host)).contains_key("input_schema"));
    }

    /// Without any schema argument a host lacking the token is deployed to as before.
    #[tokio::test]
    async fn no_schema_argument_needs_no_token() {
        let host = host_for(World::absent()).await;
        let (result, _) = deploy(&host, json!({})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert!(!q.contains_key("input_schema") && !q.contains_key("output_schema"), "{q:?}");
    }

    /// An options redeploy carries the descriptor's declared schemas over, compactly, even
    /// when the caller names only a description.
    #[tokio::test]
    async fn options_redeploy_carries_the_descriptors_schemas() {
        let mut d = full_descriptor();
        d["inputSchema"] = in_schema();
        d["outputSchema"] = out_schema();
        let host = host_for(schema_world(World::with(d).born_private())).await;
        let (result, _) = deploy(&host, json!({"description": "Louder."})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("input_schema"), Some(&serde_json::to_string(&in_schema()).unwrap()));
        assert_eq!(q.get("output_schema"), Some(&serde_json::to_string(&out_schema()).unwrap()));
    }

    /// `null` clears one half: no parameter for it, and the other half is still carried.
    #[tokio::test]
    async fn null_clears_a_schema_half_and_the_other_is_still_carried() {
        let mut d = full_descriptor();
        d["inputSchema"] = in_schema();
        d["outputSchema"] = out_schema();
        let host = host_for(schema_world(World::with(d).born_private())).await;
        let (result, _) = deploy(&host, json!({"input_schema": null})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert!(!q.contains_key("input_schema"), "{q:?}");
        assert_eq!(q.get("output_schema"), Some(&serde_json::to_string(&out_schema()).unwrap()));
    }

    /// A given schema overrides the descriptor's; the other half is still carried.
    #[tokio::test]
    async fn a_given_schema_overrides_the_descriptors_and_the_other_half_rides_over() {
        let mut d = full_descriptor();
        d["inputSchema"] = in_schema();
        d["outputSchema"] = out_schema();
        let host = host_for(schema_world(World::with(d).born_private())).await;
        let new_in = json!({"type": "string"});
        let (_, _) = deploy(&host, json!({"input_schema": new_in})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("input_schema").map(String::as_str), Some(r#"{"type":"string"}"#));
        assert_eq!(q.get("output_schema"), Some(&serde_json::to_string(&out_schema()).unwrap()));
    }

    /// A descriptor with no schemas does not gain any on an options redeploy.
    #[tokio::test]
    async fn options_redeploy_of_an_undeclared_verb_sends_no_schema_parameters() {
        let host = host_for(schema_world(World::with(full_descriptor()).born_private())).await;
        let (_, _) = deploy(&host, json!({"description": "Louder."})).await;
        let q = query(&one_post(&host));
        assert!(!q.contains_key("input_schema") && !q.contains_key("output_schema"), "{q:?}");
    }

    /// `input_schema` alone on an existing route is an option redeploy (one replacing POST),
    /// not a source-only `PUT :code` that would silently ignore it.
    #[tokio::test]
    async fn input_schema_alone_on_an_existing_route_is_an_options_redeploy() {
        let host = host_for(schema_world(World::with(full_descriptor()).born_private())).await;
        let (result, changed) = deploy(&host, json!({"input_schema": in_schema()})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        assert_eq!(
            requests_except_discovery(&host),
            vec![format!("GET /v1/{ROUTE}/meta"), "POST /v1/modules".to_string()],
            "no PUT :code"
        );
    }

    /// On a host that cannot do an options redeploy, `input_schema` is refused like any other
    /// option, never degraded into a source-only `PUT :code`.
    #[tokio::test]
    async fn input_schema_on_an_existing_route_without_born_private_is_refused_not_put() {
        let host = host_for(schema_world(World::with(full_descriptor()))).await;
        let (result, changed) = deploy(&host, json!({"input_schema": in_schema()})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!changed);
        assert!(all_text(&result).contains("input_schema"), "{}", all_text(&result));
        assert!(requests_except_discovery(&host).is_empty());
    }

    /// A source-only redeploy stays a bare `PUT :code` even when the verb has schemas.
    #[tokio::test]
    async fn source_only_redeploy_of_a_declared_verb_is_still_a_bare_put() {
        let mut d = full_descriptor();
        d["inputSchema"] = in_schema();
        let host = host_for(schema_world(World::with(d).born_private())).await;
        let (_, _) = deploy(&host, json!({})).await;
        assert!(module_posts(&host).is_empty());
        assert!(host.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code")));
    }
    // --- `requires` (feature tokens the verb needs) ---------------------------------------

    fn requires_args(json: Value) -> Option<JsonObject> {
        json.as_object().cloned()
    }

    fn query_of(args: Value, base: Option<&Value>) -> Vec<(String, String)> {
        let mut a = json!({"object": "demo", "verb": "v", "kind": "function", "source": "x"});
        a.as_object_mut().unwrap().extend(args.as_object().unwrap().clone());
        let parsed = parse_deploy_args(requires_args(a)).unwrap();
        module_params("demo:v", "function", "text/javascript", &parsed, base)
    }

    fn requires_values(q: &[(String, String)]) -> Vec<&str> {
        q.iter().filter(|(k, _)| k == "requires").map(|(_, v)| v.as_str()).collect()
    }

    #[test]
    fn requires_array_is_forwarded_as_a_comma_list() {
        let q = query_of(json!({"requires": ["a-one", "b-two"]}), None);
        assert_eq!(requires_values(&q), vec!["a-one,b-two"], "{q:?}");
    }

    #[test]
    fn empty_requires_array_forwards_an_empty_parameter() {
        let q = query_of(json!({"requires": []}), None);
        assert_eq!(requires_values(&q), vec![""], "{q:?}");
    }

    #[test]
    fn absent_requires_sends_no_parameter_on_a_create() {
        let q = query_of(json!({}), None);
        assert!(requires_values(&q).is_empty(), "{q:?}");
    }

    #[test]
    fn an_options_redeploy_carries_the_verbs_requires_over_and_an_empty_array_clears_it() {
        // A POST re-declare that omits `requires` clears it on the host, so the bridge
        // re-sends what the descriptor shows, like every other declaration.
        let base = json!({"requiresFeatures": ["object-data-access"], "kind": "function"});
        let kept = query_of(json!({"wall_ms": 1500}), Some(&base));
        assert_eq!(requires_values(&kept), vec!["object-data-access"], "{kept:?}");
        let cleared = query_of(json!({"requires": []}), Some(&base));
        assert_eq!(requires_values(&cleared), vec![""], "{cleared:?}");
    }

    #[test]
    fn requires_alone_makes_a_redeploy_an_options_redeploy() {
        let parsed = parse_deploy_args(requires_args(json!({
            "object": "demo", "verb": "v", "kind": "function", "source": "x",
            "requires": ["verb-schemas"]
        })))
        .unwrap();
        assert!(has_option_arguments(&parsed), "a declaration must not be dropped by a bare PUT :code");
    }

    #[test]
    fn requires_that_is_not_an_array_of_strings_is_invalid_params() {
        let err = parse_deploy_args(requires_args(json!({
            "object": "demo", "verb": "v", "kind": "function", "source": "x",
            "requires": "verb-schemas"
        })))
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
    }
    // --- request-target limit on a deploy ---------------------------------------------------

    /// A schema whose string value costs exactly `cost` bytes once percent-encoded (`{` is three).
    fn schema_costing(cost: usize) -> Value {
        json!({"p": format!("{}{}", "{".repeat(cost / 3), "x".repeat(cost % 3))})
    }

    /// Deploys a schema making the encoded target `target_len(origin_len)` bytes; a probe deploy on
    /// the same mock first fixes the fixed part of the target.
    async fn deploy_target_at(target_len: impl Fn(usize) -> usize) -> (CallToolResult, MockHost) {
        let host = host_for(schema_world(World::absent())).await;
        let (probe, _) = deploy(&host, json!({"input_schema": schema_costing(0)})).await;
        assert_ne!(probe.is_error, Some(true), "{}", all_text(&probe));
        let base = one_post(&host).path.len();
        let cost = target_len(host.url.len()) - base;
        let (result, _) = deploy(&host, json!({"input_schema": schema_costing(cost)})).await;
        (result, host)
    }

    fn assert_refused_naming_field(result: &CallToolResult, host: &MockHost) {
        assert_eq!(result.is_error, Some(true), "{}", all_text(result));
        let text = all_text(result);
        assert!(text.contains("65534") || text.contains("65,534"), "names the limit: {text}");
        assert!(text.contains("input_schema"), "names the field: {text}");
        assert_eq!(module_posts(host).len(), 1, "only the probe was sent: {:?}", host.requests());
    }

    #[tokio::test]
    async fn a_deploy_whose_encoded_target_is_over_65534_bytes_is_refused_naming_the_field() {
        let (result, host) = deploy_target_at(|_| 65_535).await;
        assert_refused_naming_field(&result, &host);
    }

    /// The HTTP stack counts the origin in the same 65,534 bytes, so a target the server would
    /// accept can still be unsendable: it is refused the same way, not as an opaque failure.
    #[tokio::test]
    async fn a_target_the_http_stack_cannot_send_is_refused_naming_the_field() {
        let (result, host) = deploy_target_at(|origin| 65_534 - origin + 1).await;
        assert_refused_naming_field(&result, &host);
    }

    /// `~` is three bytes on the wire and a space one (`+`), whatever a different
    /// encoder would say: the check measures the bytes that are sent.
    #[tokio::test]
    async fn a_tilde_heavy_schema_is_refused_by_what_goes_on_the_wire() {
        let host = host_for(schema_world(World::absent())).await;
        let schema = json!({"p": "~".repeat(22_000)});
        let (result, _) = deploy(&host, json!({"input_schema": schema})).await;
        assert_eq!(result.is_error, Some(true), "{}", all_text(&result));
        let text = all_text(&result);
        assert!(text.contains("65534") && text.contains("input_schema"), "{text}");
        assert!(module_posts(&host).is_empty(), "{:?}", host.requests());
    }

    #[tokio::test]
    async fn a_space_heavy_schema_that_fits_on_the_wire_is_sent() {
        let host = host_for(schema_world(World::absent())).await;
        let schema = json!({"p": " ".repeat(25_000)});
        let (result, _) = deploy(&host, json!({"input_schema": schema})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let posts = module_posts(&host);
        assert_eq!(posts.len(), 1, "{:?}", host.requests());
        assert!(posts[0].path.len() + host.url.len() <= 65_534);
    }

    #[tokio::test]
    async fn the_largest_sendable_target_goes_out_and_counts_the_encoded_length() {
        let (result, host) = deploy_target_at(|origin| 65_534 - origin).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let posts = module_posts(&host);
        assert_eq!(posts.len(), 2, "{:?}", host.requests());
        assert_eq!(posts[1].path.len(), 65_534 - host.url.len(), "`{{` is three bytes, not one");
    }

    // --- HTTP-shaped verbs (ADR-0161 Channel reach): the deploy parameters -------------------

    fn parse(extra: Value) -> Result<DeployArgs, McpError> {
        let mut base = json!({"object": "demo", "verb": "shout", "kind": "action", "source": "x"});
        if let (Some(b), Some(e)) = (base.as_object_mut(), extra.as_object()) {
            b.extend(e.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        parse_deploy_args(base.as_object().cloned())
    }

    /// `runs_as` takes `owner` or `caller` and nothing else; `http` is a boolean, the two lists are
    /// arrays of strings and `redirects` is one of the host's three words.
    #[test]
    fn the_http_parameters_parse_and_their_values_are_closed() {
        for ok in [
            json!({"runs_as": "caller"}),
            json!({"runs_as": "owner"}),
            json!({"http": true}),
            json!({"http": false}),
            json!({"http": true, "request_headers": ["x-a", "accept"], "http_produces": ["text/plain"], "redirects": "same-origin"}),
            json!({"redirects": "none"}),
            json!({"redirects": "listed-origins"}),
            json!({"request_headers": []}),
        ] {
            parse(ok.clone()).unwrap_or_else(|e| panic!("{ok} must parse: {e:?}"));
        }
        for bad in [
            json!({"runs_as": "root"}),
            json!({"http": "yes"}),
            json!({"redirects": "any-origin"}),
            json!({"redirects": true}),
            json!({"request_headers": "x-a"}),
            json!({"request_headers": [1]}),
            json!({"http_produces": "text/plain"}),
        ] {
            let err = parse(bad.clone()).map(|_| ()).expect_err(&format!("{bad} must be refused"));
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{bad}");
        }
    }

    fn http_world(descriptor: Value) -> World {
        let mut w = World::with(descriptor).born_private();
        w.features.push("verb-http-handler");
        w
    }

    /// A deployed HTTP verb: the descriptor carries `httpVerb`, the produces type first.
    fn http_descriptor() -> Value {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        d["produces"] = json!("text/plain");
        d["httpVerb"] = json!({
            "requestHeaders": ["x-a", "x-b"],
            "produces": ["text/plain", "application/json"],
            "redirects": "same-origin"
        });
        d
    }

    const HTTP_KEYS: [&str; 4] = ["http", "request_headers", "http_produces", "redirects"];

    fn http_query(q: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        q.iter().filter(|(k, _)| HTTP_KEYS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    #[tokio::test]
    async fn a_create_sends_the_http_declaration_as_the_hosts_query_parameters() {
        let mut w = World::absent();
        w.features.push("verb-http-handler");
        let host = host_for(w).await;
        let (result, changed) = deploy(
            &host,
            json!({"kind": "action", "http": true, "request_headers": ["x-a", "accept"],
                   "http_produces": ["text/plain", "application/json"], "redirects": "same-origin",
                   "runs_as": "caller"}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let q = query(&one_post(&host));
        assert_eq!(
            http_query(&q),
            pairs(&[("http", "true"), ("request_headers", "x-a,accept"),
                    ("http_produces", "text/plain,application/json"), ("redirects", "same-origin")]),
            "{q:?}"
        );
        assert_eq!(q.get("runs_as").map(String::as_str), Some("caller"), "{q:?}");
    }

    #[tokio::test]
    async fn a_create_that_names_no_http_argument_sends_none() {
        let mut w = World::absent();
        w.features.push("verb-http-handler");
        let host = host_for(w).await;
        let (_, _) = deploy(&host, json!({"kind": "action", "wall_ms": 3000})).await;
        let q = query(&one_post(&host));
        assert!(http_query(&q).is_empty(), "{q:?}");
    }

    /// An options redeploy re-declares everything from the upload, so the stored declaration rides
    /// along unless the caller names it.
    #[tokio::test]
    async fn an_options_redeploy_carries_the_http_declaration_over() {
        let host = host_for(http_world(http_descriptor())).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "description": "Louder."})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(
            http_query(&q),
            pairs(&[("http", "true"), ("request_headers", "x-a,x-b"),
                    ("http_produces", "application/json"), ("redirects", "same-origin")]),
            "{q:?}"
        );
        assert_eq!(q.get("description").map(String::as_str), Some("Louder."), "{q:?}");
    }

    #[tokio::test]
    async fn an_explicit_http_argument_overrides_the_carried_one_and_the_rest_ride_over() {
        for (extra, want) in [
            (json!({"request_headers": ["x-c"]}), pairs(&[("http", "true"), ("request_headers", "x-c"), ("http_produces", "application/json"), ("redirects", "same-origin")])),
            (json!({"redirects": "none"}), pairs(&[("http", "true"), ("request_headers", "x-a,x-b"), ("http_produces", "application/json"), ("redirects", "none")])),
            (json!({"http_produces": ["application/json"]}), pairs(&[("http", "true"), ("request_headers", "x-a,x-b"), ("http_produces", "application/json"), ("redirects", "same-origin")])),
            (json!({"request_headers": []}), pairs(&[("http", "true"), ("http_produces", "application/json"), ("redirects", "same-origin")])),
        ] {
            let host = host_for(http_world(http_descriptor())).await;
            let mut args = extra.as_object().cloned().unwrap_or_default();
            args.insert("kind".into(), json!("action"));
            let (result, _) = deploy(&host, Value::Object(args)).await;
            assert_ne!(result.is_error, Some(true), "{extra}: {}", all_text(&result));
            assert_eq!(http_query(&query(&one_post(&host))), want, "{extra}");
        }
    }

    /// `http=false` is the only way to drop the declaration, and it is a POST of its own (a bare
    /// `PUT :code` would carry none of the declaration and silently keep or lose it).
    #[tokio::test]
    async fn http_false_is_the_only_way_to_drop_the_declaration() {
        let host = host_for(http_world(http_descriptor())).await;
        let (result, changed) = deploy(&host, json!({"kind": "action", "http": false})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let q = query(&one_post(&host));
        assert!(http_query(&q).is_empty(), "no http parameter of any kind: {q:?}");
        assert!(!host.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code")), "not a PUT :code");
    }

    #[tokio::test]
    async fn an_options_redeploy_of_a_plain_verb_sends_no_http_parameter() {
        let mut d = plain_descriptor();
        d["kind"] = json!("action");
        let host = host_for(http_world(d)).await;
        let (_, _) = deploy(&host, json!({"kind": "action", "wall_ms": 3000})).await;
        assert!(http_query(&query(&one_post(&host))).is_empty());
    }

    /// The host's own warnings join the bridge's, as text and in `structuredContent.warnings`.
    #[tokio::test]
    async fn host_warnings_merge_with_the_bridges_own_in_text_and_structured_content() {
        let host = restact::testing::mock_router(|req| {
            let path = req.path.split('?').next().unwrap_or("");
            match (req.method.as_str(), path) {
                ("GET", "/.well-known/restact") => json_reply(200, &json!({"service": {"features": ["verb-http-handler"]}, "verbs": []})),
                ("POST", "/v1/modules") => (
                    201,
                    "content-type: application/json\r\nrestact-warning: accessor-read-boundary;verb=get;target=instance\r\n".to_string(),
                    b"{}".to_vec(),
                ),
                _ => problem_reply(404, "no such route in the mock"),
            }
        })
        .await;
        let (result, _) = deploy(&host, json!({"kind": "action", "http": true, "runs_as": "owner", "source": LLM_SOURCE})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert_eq!(query(&one_post(&host)).get("http").map(String::as_str), Some("true"), "the deploy was an HTTP one");
        let warnings = structured(&result)["warnings"].as_array().cloned().unwrap_or_default();
        assert!(warnings.iter().any(|w| w == "accessor-read-boundary"), "the host's warning: {warnings:?}");
        assert!(
            warnings.iter().any(|w| w.as_str().is_some_and(|s| s.to_lowercase().contains("owner"))),
            "the bridge's own warning is still there: {warnings:?}"
        );
        let text = all_text(&result);
        assert!(text.contains("accessor") && text.to_lowercase().contains("owner"), "both reach the text: {text}");
    }

    /// Discovery renders `httpVerb.produces` as the top-level type then `http_produces`, so a
    /// redeploy sends only the part after it: 16 stay 16, and a replaced `produces` is not kept.
    #[tokio::test]
    async fn the_carry_over_leaves_the_produces_type_out_of_http_produces() {
        let mut d = http_descriptor();
        let many: Vec<String> = (0..16).map(|i| format!("application/x-t{i}")).collect();
        let mut merged = vec!["text/plain".to_string()];
        merged.extend(many.iter().cloned());
        d["httpVerb"]["produces"] = json!(merged);
        let host = host_for(http_world(d)).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "description": "Louder."})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("http_produces").map(String::as_str), Some(many.join(",").as_str()), "16, not 17: {q:?}");
        assert_eq!(q.get("produces").map(String::as_str), Some("text/plain"), "{q:?}");
    }

    #[tokio::test]
    async fn a_replaced_produces_type_is_not_carried_into_http_produces() {
        let host = host_for(http_world(http_descriptor())).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "produces": "text/html"})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert_eq!(q.get("produces").map(String::as_str), Some("text/html"), "{q:?}");
        assert_eq!(q.get("http_produces").map(String::as_str), Some("application/json"), "the old text/plain is gone: {q:?}");
    }

    /// `http: false` drops the declaration, so naming another HTTP argument with it contradicts.
    #[test]
    fn http_false_with_another_http_argument_is_refused() {
        for other in [
            json!({"request_headers": ["x-a"]}),
            json!({"http_produces": ["text/plain"]}),
            json!({"redirects": "none"}),
        ] {
            let mut args = other.as_object().cloned().unwrap_or_default();
            args.insert("http".into(), json!(false));
            let err = parse(Value::Object(args)).map(|_| ()).expect_err("must be refused");
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
            assert!(err.message.contains("http") && err.message.contains(other.as_object().and_then(|o| o.keys().next()).map_or("", String::as_str)), "{}", err.message);
        }
        parse(json!({"http": false})).expect("http=false alone is fine");
    }

    /// The host's own `warnings` array in the deploy answer reaches the text and
    /// `structuredContent.warnings`.
    #[tokio::test]
    async fn the_hosts_warnings_array_reaches_the_text_and_structured_content() {
        let host = restact::testing::mock_router(|req| {
            let path = req.path.split('?').next().unwrap_or("");
            match (req.method.as_str(), path) {
                ("GET", "/.well-known/restact") => json_reply(200, &json!({"service": {"features": ["verb-http-handler"]}, "verbs": []})),
                ("POST", "/v1/modules") => json_reply(201, &json!({"warnings": ["this deployment removes the http declaration the verb had", 7, "line one\nline two", "x".repeat(600)]})),
                _ => problem_reply(404, "no such route in the mock"),
            }
        })
        .await;
        let (result, _) = deploy(&host, json!({"kind": "action", "llm": "deny"})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let w = structured(&result)["warnings"].as_array().cloned().unwrap_or_default();
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.contains("removes the http declaration"))), "{w:?}");
        assert!(all_text(&result).contains("removes the http declaration"), "{}", all_text(&result));
        assert!(w.iter().all(Value::is_string), "strings only: {w:?}");
        assert!(w.iter().all(|x| !x.as_str().unwrap().contains('\n')), "one line each: {w:?}");
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.starts_with("line one") && s.contains("line two"))), "{w:?}");
        assert!(w.iter().all(|x| x.as_str().unwrap().chars().count() <= 512), "bounded: {w:?}");
        assert!(w.iter().any(|x| x.as_str().is_some_and(|s| s.starts_with("xxx"))), "{w:?}");
    }

    /// A list that holds only the verb's own `produces` type ends empty, so no key is sent.
    #[tokio::test]
    async fn a_carried_list_that_ends_empty_sends_no_http_produces() {
        let mut d = http_descriptor();
        d["httpVerb"]["produces"] = json!(["text/plain"]);
        let host = host_for(http_world(d)).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "description": "Louder."})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert!(!q.contains_key("http_produces"), "{q:?}");
        assert_eq!(q.get("produces").map(String::as_str), Some("text/plain"), "{q:?}");
    }

    // --- verify-gated verbs (ADR-0161 D22, Channel reach): the deploy parameters -------------

    const SIGNED_ONLY: &str = "signed deliveries only";
    const SECRET_REF: &str = "ws/1/secrets/hook-key";

    fn webhook_features(mut w: World) -> World {
        w.features.push("verb-http-handler");
        w.features.push("webhook-verification");
        w
    }

    fn gated_descriptor() -> Value {
        let mut d = http_descriptor();
        d["httpVerb"]["verify"] = json!({"scheme": "github"});
        d
    }

    fn verify_query(q: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        q.iter().filter(|(k, _)| k.starts_with("verify")).map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// A create names the scheme and the secret reference to the host; the deploy answers that the
    /// verb is reachable only by a signed delivery and hands out no `invoke_verb` recipe (a call
    /// without a signature is a 403 at the host).
    #[tokio::test]
    async fn a_verify_gated_deploy_sends_the_gate_and_reports_signed_deliveries_only() {
        let host = host_for(webhook_features(World::absent())).await;
        let (result, changed) = deploy(
            &host,
            json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF}),
        )
        .await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(changed);
        let q = query(&one_post(&host));
        assert_eq!(verify_query(&q), pairs(&[("verify", "github"), ("verify_secret", SECRET_REF)]), "{q:?}");
        assert_eq!(structured(&result)["reachable"], json!(SIGNED_ONLY), "{}", structured(&result));
        assert!(!all_text(&result).contains("invoke_verb"), "no recipe for a verb no tool call can reach: {}", all_text(&result));
        assert!(structured(&result).get("tool").is_none(), "no tool name for a verb that is no tool: {}", structured(&result));
    }

    /// Control: a deploy with no gate keeps the recipe and reports no `reachable`.
    #[tokio::test]
    async fn an_ungated_deploy_keeps_its_recipe_and_has_no_reachable() {
        let host = host_for(webhook_features(World::absent())).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "http": true})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(structured(&result).get("reachable").is_none(), "{}", structured(&result));
        assert!(all_text(&result).contains("invoke_verb"), "{}", all_text(&result));
    }

    /// A source-only redeploy of a verify-gated verb is still a gated verb: the answer says so.
    #[tokio::test]
    async fn a_code_redeploy_of_a_gated_verb_still_reports_signed_deliveries_only() {
        let host = host_for(webhook_features(World::with(gated_descriptor()).born_private())).await;
        let (result, _) = deploy(&host, json!({"kind": "action"})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(host.requests().iter().any(|r| r.method == "PUT" && r.path.ends_with("/code")), "{:?}", host.requests());
        assert_eq!(structured(&result)["reachable"], json!(SIGNED_ONLY), "{}", structured(&result));
        assert!(!all_text(&result).contains("invoke_verb"), "{}", all_text(&result));
    }

    /// The host keeps the gate when `verify` and `verify_secret` are omitted, so an options
    /// redeploy sends neither (sending the scheme without the reference would be refused, and the
    /// reference is never in discovery); the HTTP declaration still rides over.
    #[tokio::test]
    async fn an_options_redeploy_of_a_gated_verb_sends_no_verify_and_no_secret() {
        let host = host_for(webhook_features(World::with(gated_descriptor()).born_private())).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "description": "Louder."})).await;
        assert_ne!(result.is_error, Some(true), "{}", all_text(&result));
        let q = query(&one_post(&host));
        assert!(verify_query(&q).is_empty(), "{q:?}");
        assert_eq!(q.get("http").map(String::as_str), Some("true"), "the HTTP declaration still rides over: {q:?}");
        assert_eq!(structured(&result)["reachable"], json!(SIGNED_ONLY), "{}", structured(&result));
    }

    /// `verify` and `verify_secret` need `webhook-verification`, as the HTTP parameters need
    /// `verb-http-handler`: refused naming the token, with nothing sent.
    #[tokio::test]
    async fn verify_parameters_are_refused_naming_the_feature_when_the_host_lacks_it() {
        for extra in [
            json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF}),
            json!({"kind": "action", "http": true, "verify": "none"}),
            json!({"kind": "action", "http": true, "verify_secret": SECRET_REF}),
        ] {
            let mut w = World::absent();
            w.features.push("verb-http-handler");
            let host = host_for(w).await;
            let (result, changed) = deploy(&host, extra.clone()).await;
            assert_eq!(result.is_error, Some(true), "{extra}: {}", all_text(&result));
            assert!(!changed);
            assert!(all_text(&result).contains("webhook-verification"), "{extra}: {}", all_text(&result));
            assert!(module_posts(&host).is_empty(), "{extra}: nothing was sent: {:?}", host.requests());
        }
    }

    /// A refusal the host makes of the gate (D22: here the rule on clearing `verify` of an
    /// owner-run verb) is relayed as the host said it, like any other 400.
    #[tokio::test]
    async fn a_host_refusal_of_the_gate_is_passed_through_as_a_400() {
        let detail = "verify=none removes the signature check from a verb that runs as its owner, so anyone could run it as the owner; add runs_as=owner to confirm that, or runs_as=caller to run it as each caller";
        let mut world = webhook_features(World::with(gated_descriptor()).born_private());
        world.post_reply = Some((
            400,
            json!({"type": "about:blank", "title": "invalid", "status": 400, "detail": detail, "restact_code": "invalid-input"}).to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"kind": "action", "verify": "none"})).await;
        assert_eq!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(!changed);
        assert_eq!(query(&one_post(&host)).get("verify").map(String::as_str), Some("none"), "the request WAS sent");
        assert!(all_text(&result).contains(detail), "the host's words come back: {}", all_text(&result));
        assert!(structured(&result).get("reachable").is_none(), "{}", structured(&result));
    }

    #[test]
    fn the_verify_parameters_parse_as_strings() {
        parse(json!({"verify": "github", "verify_secret": SECRET_REF})).expect("strings parse");
        for bad in [json!({"verify": 1}), json!({"verify_secret": ["a"]})] {
            let err = parse(bad.clone()).map(|_| ()).expect_err(&format!("{bad} must be refused"));
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "{bad}");
        }
    }

    fn owner_gated_descriptor() -> Value {
        let mut d = gated_descriptor();
        d["runsAs"] = json!("owner");
        d
    }

    /// Clearing the gate of an owner-run verb must reach the host without a `runs_as` the caller
    /// never stated, so the host's D22 refusal can fire; the refusal comes back as the host said it.
    #[tokio::test]
    async fn clearing_verify_does_not_carry_the_owner_runs_as_over() {
        let detail = "verify=none removes the signature check from a verb that runs as its owner; add runs_as";
        let mut world = webhook_features(World::with(owner_gated_descriptor()).born_private());
        world.post_reply = Some((
            400,
            json!({"type": "about:blank", "title": "invalid", "status": 400, "detail": detail, "restact_code": "invalid-input"}).to_string(),
        ));
        let host = host_for(world).await;
        let (result, changed) = deploy(&host, json!({"kind": "action", "verify": "none"})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("verify").map(String::as_str), Some("none"), "{q:?}");
        assert!(!q.contains_key("runs_as"), "the carried runs_as would defeat the host's rule: {q:?}");
        assert_eq!(result.is_error, Some(true), "{}", all_text(&result));
        assert!(!changed);
        assert!(all_text(&result).contains(detail), "{}", all_text(&result));
    }

    /// Controls: a stated `runs_as` is sent, and a scheme (not `none`) still carries the owner over.
    #[tokio::test]
    async fn a_stated_runs_as_is_sent_and_a_scheme_keeps_the_carried_one() {
        let host = host_for(webhook_features(World::with(owner_gated_descriptor()).born_private())).await;
        deploy(&host, json!({"kind": "action", "verify": "none", "runs_as": "owner"})).await;
        assert_eq!(query(&one_post(&host)).get("runs_as").map(String::as_str), Some("owner"));
        let host = host_for(webhook_features(World::with(owner_gated_descriptor()).born_private())).await;
        deploy(&host, json!({"kind": "action", "verify": "github", "verify_secret": SECRET_REF})).await;
        assert_eq!(query(&one_post(&host)).get("runs_as").map(String::as_str), Some("owner"));
    }

    /// Naming a scheme on a create sets the two things the host requires of a signed receiver.
    #[tokio::test]
    async fn a_scheme_on_a_create_sends_exec_public_and_llm_deny() {
        let host = host_for(webhook_features(World::absent())).await;
        deploy(&host, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("exec").map(String::as_str), Some("public"), "{q:?}");
        assert_eq!(q.get("llm").map(String::as_str), Some("deny"), "{q:?}");
    }

    /// No scheme, no default: `none` and an absent `verify` send neither.
    #[tokio::test]
    async fn no_scheme_means_no_implicit_exec_or_llm() {
        for extra in [
            json!({"kind": "action", "http": true, "verify": "none"}),
            json!({"kind": "action", "http": true}),
        ] {
            let host = host_for(webhook_features(World::absent())).await;
            deploy(&host, extra.clone()).await;
            let q = query(&one_post(&host));
            assert!(!q.contains_key("exec") && !q.contains_key("llm"), "{extra}: {q:?}");
        }
    }

    /// An explicit `exec` or `llm` is the caller's and is kept.
    #[tokio::test]
    async fn an_explicit_exec_or_llm_beats_the_default() {
        let host = host_for(webhook_features(World::absent())).await;
        deploy(&host, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF, "exec": "owner"})).await;
        let q = query(&one_post(&host));
        assert_eq!(q.get("exec").map(String::as_str), Some("owner"), "{q:?}");
        assert_eq!(q.get("llm").map(String::as_str), Some("deny"), "{q:?}");
    }

    /// An existing verb is never widened by a default: an options redeploy sends no implicit
    /// `exec` or `llm`, whether it names a scheme or not.
    #[tokio::test]
    async fn an_options_redeploy_sends_no_implicit_exec_or_llm() {
        for (desc, extra) in [
            (http_descriptor(), json!({"kind": "action", "verify": "github", "verify_secret": SECRET_REF})),
            (owner_gated_descriptor(), json!({"kind": "action", "description": "x"})),
        ] {
            let host = host_for(webhook_features(World::with(desc).born_private())).await;
            deploy(&host, extra.clone()).await;
            let q = query(&one_post(&host));
            assert!(!q.contains_key("exec") && !q.contains_key("llm"), "{extra}: {q:?}");
        }
    }

    /// The bridge shows a gate's scheme and never the reference or the account behind it.
    #[tokio::test]
    async fn the_deploy_answer_shows_the_scheme_only() {
        let mut world = webhook_features(World::absent());
        world.post_ok = Some(json!({"http": {"verify": {"scheme": "github", "secret": SECRET_REF, "accepted_by": "alice"}}}));
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        assert_eq!(structured(&result)["host"]["http"]["verify"], json!({"scheme": "github"}), "{}", structured(&result));
        assert!(!structured(&result).to_string().contains(SECRET_REF), "{}", structured(&result));
    }

    /// `reachable` follows the host's answer: a `201` that records no gate is not signed-only,
    /// whatever the arguments named; one that records it is, and a body with no `http` falls back to the arguments.
    #[tokio::test]
    async fn reachable_follows_the_hosts_answer() {
        let mut world = webhook_features(World::absent());
        world.post_ok = Some(json!({"http": {"requestHeaders": []}}));
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "http": true, "verify": "github", "verify_secret": SECRET_REF})).await;
        assert!(structured(&result).get("reachable").is_none(), "the host recorded no gate: {}", structured(&result));
        let mut world = webhook_features(World::absent());
        world.post_ok = Some(json!({"http": {"verify": {"scheme": "github"}}}));
        let host = host_for(world).await;
        let (result, _) = deploy(&host, json!({"kind": "action", "http": true, "verify": "none"})).await;
        assert_eq!(structured(&result)["reachable"], json!(SIGNED_ONLY), "{}", structured(&result));
    }
}
