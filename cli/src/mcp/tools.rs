//! Builds the MCP tool catalog from one or more hosts' discovery documents: name
//! encoding (route → MCP tool name), collision handling, and the permissive input
//! schema every REST:ACT verb gets (verbs carry no schema of their own).

use std::collections::HashMap;
use std::sync::Arc;

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp::bridge::SPEC_URI_BASE;
use crate::mcp::forge::{deserialize_args, require_non_empty};
use crate::mcp::guide;
use crate::mcp::openapi::SchemaIndex;
use crate::mcp::problem::ProblemExt;

use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::host::{HostCall, Invocation};
use restact::route::{is_param_segment, route_matches_template, route_segments, CatalogEntry};

/// MCP tool names are constrained to a much smaller alphabet than REST:ACT routes
/// (which contain `:` and `/`), so this encoding is one-way: `by_name` in `Catalog`
/// carries the reverse mapping back to `(host, route, kind)` — the bridge never tries
/// to decode a tool name back into a route algorithmically.
///
/// Rule: `:` → `__`, `/` → `_`, anything else outside `[a-zA-Z0-9_-]` → `-`.
fn encode_route(route: &str) -> String {
    let mut encoded = String::with_capacity(route.len());
    for ch in route.chars() {
        match ch {
            ':' => encoded.push_str("__"),
            '/' => encoded.push('_'),
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => encoded.push(c),
            _ => encoded.push('-'),
        }
    }
    encoded
}

/// The single-host tool name for `route` when nothing contests it: `encode_route`, truncated
/// with a hash suffix past `MAX_NAME_LEN`. Multi-host names go through `build_tool_name`.
#[cfg(test)]
pub fn tool_name_for_route(route: &str) -> String {
    build_tool_name(route, None)
}

/// The uncontested MCP tool name for `route`, host-prefixed (`<host>--<encoded-route>`) when
/// `host_name` is `Some` (multi-host mode). `build_catalog` decides whether a name is
/// contested and, if so, swaps it for `contested_name`.
///
/// The prefix counts against the length budget before truncating, so the final name never
/// exceeds `MAX_NAME_LEN`.
pub fn build_tool_name(route: &str, host_name: Option<&str>) -> String {
    let prefix = host_name.map(|h| format!("{h}--")).unwrap_or_default();
    let encoded = encode_route(route);
    if prefix.chars().count() + encoded.chars().count() <= MAX_NAME_LEN {
        return format!("{prefix}{encoded}");
    }
    let suffix = format!("_{}", route_hash(route, host_name));
    let body_budget = MAX_NAME_LEN.saturating_sub(prefix.chars().count()).saturating_sub(suffix.chars().count());
    let body: String = encoded.chars().take(body_budget).collect();
    format!("{prefix}{body}{suffix}")
}

const MAX_NAME_LEN: usize = 128;

/// The first 16 hex characters of SHA-256 over the route, preceded by the host name and a
/// newline in multi-host mode (neither can contain one). A fixed-width cryptographic digest:
/// an attacker cannot search for a colliding route quickly, and the value is the same on
/// every Rust release.
fn route_hash(route: &str, host_name: Option<&str>) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    if let Some(host) = host_name {
        ctx.update(host.as_bytes());
        ctx.update(b"\n");
    }
    ctx.update(route.as_bytes());
    let digest = ctx.finish();
    digest.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A contested name: `base` plus `_<hash>`, trimming the base (never the hash) to stay
/// within `MAX_NAME_LEN`. A function of the route alone, so it cannot move when other routes
/// come and go. A truncated name already has this shape and comes back unchanged.
fn contested_name(base: &str, hash: &str) -> String {
    let suffix = format!("_{hash}");
    let max_base = MAX_NAME_LEN.saturating_sub(suffix.chars().count());
    let trimmed: String = base.chars().take(max_base).collect();
    format!("{trimmed}{suffix}")
}

/// Whether a name already looks like a contested one: `_` then 16 lowercase hex characters.
/// A route whose plain encoding looks like that is always suffixed itself, so it can never
/// hold another route's contested name.
fn ends_in_hash_suffix(name: &str) -> bool {
    name.rsplit_once('_')
        .is_some_and(|(_, tail)| tail.len() == 16 && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// One route to name: its host, route, and whether it gets a tool at all (a verify-gated
/// verb does not).
struct NameEntry<'a> {
    pub host_name: &'a str,
    pub route: &'a str,
    pub listed: bool,
}

/// The reserved built-in names a discovered route may never take bare.
pub(crate) fn reserved_names() -> std::collections::HashSet<String> {
    RESERVED_NAMES.iter().chain(crate::mcp::admin_tools::ALL.iter()).map(|s| s.to_string()).collect()
}

/// The one naming rule, shared by `tools/list` and the deploy/delete announcements: each entry's
/// final tool name, or `None` for an unlisted entry or one that ties with another route's name.
///
/// A route keeps its plain name only when no other route and no built-in encodes to it and it
/// does not look like a contested name; otherwise it is `<plain>_<hash>`. The result never
/// depends on entry order. If two routes still end up with one name, neither is listed.
fn assign_names(
    entries: &[NameEntry<'_>],
    multi_host: bool,
    hash: &dyn Fn(&str, Option<&str>) -> String,
) -> Vec<Option<String>> {
    let reserved = reserved_names();
    fn host_of<'a>(e: &NameEntry<'a>, multi_host: bool) -> Option<&'a str> {
        multi_host.then_some(e.host_name)
    }
    let plain: Vec<String> = entries.iter().map(|e| build_tool_name(e.route, host_of(e, multi_host))).collect();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (e, name) in entries.iter().zip(&plain) {
        if e.listed {
            *counts.entry(name.as_str()).or_default() += 1;
        }
    }
    let mut names: Vec<Option<String>> = entries
        .iter()
        .zip(&plain)
        .map(|(e, plain)| {
            if !e.listed {
                return None;
            }
            let contested = reserved.contains(plain)
                || counts.get(plain.as_str()).copied().unwrap_or(0) > 1
                || ends_in_hash_suffix(plain);
            if !contested {
                return Some(plain.clone());
            }
            let name = contested_name(plain, &hash(e.route, host_of(e, multi_host)));
            if name != *plain {
                eprintln!(
                    "restact mcp: tool name collision for route '{}': '{}' cannot be listed as is, listing it as '{}'",
                    restact::output::sanitize_line(e.route),
                    restact::output::sanitize_line(plain),
                    restact::output::sanitize_line(&name)
                );
            }
            Some(name)
        })
        .collect();
    let mut holders: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, name) in names.iter().enumerate() {
        if let Some(name) = name {
            holders.entry(name.clone()).or_default().push(i);
        }
    }
    for (name, idx) in holders.into_iter().filter(|(_, idx)| idx.len() > 1) {
        let routes: Vec<String> = idx.iter().map(|&i| restact::output::sanitize_line(entries[i].route)).collect();
        eprintln!(
            "restact mcp: tool name '{}' is claimed by routes {}; none of them is listed",
            restact::output::sanitize_line(&name),
            routes.join(", ")
        );
        for i in idx {
            names[i] = None;
        }
    }
    names
}

/// The name `tools/list` gives `route` on `host_name`, given that host's other routes: the
/// deployed or deleted route is counted even when `doc` does not list it. `None` when the
/// route would get no tool.
pub fn listed_tool_name(doc: &DiscoveryDoc, host_name: &str, route: &str, multi_host: bool) -> Option<String> {
    let mut entries: Vec<NameEntry<'_>> = doc
        .verbs
        .iter()
        .filter(|v| v.route != route)
        .map(|v| NameEntry { host_name, route: v.route.as_str(), listed: !v.verb.is_verify_gated() })
        .collect();
    entries.push(NameEntry { host_name, route, listed: true });
    let names = assign_names(&entries, multi_host, &route_hash);
    names.into_iter().next_back().flatten()
}

/// The bridge's two built-in tool names — the forge (`deploy_verb`/`delete_verb`,
/// M2). `pub(crate)` so `forge.rs`/`bridge.rs` dispatch on these exact literals instead
/// of re-deriving them, and `RESERVED_NAMES` below reserves them so no discovered
/// verb's encoded route can ever collide with a built-in.
pub(crate) const DEPLOY_VERB_TOOL_NAME: &str = "deploy_verb";
pub(crate) const DELETE_VERB_TOOL_NAME: &str = "delete_verb";

/// The bridge's four data-plane built-in tool names (M7) — bridging the object data
/// plane's `GET`/`PUT`/`DELETE /act/<path>` and its `GET /act` collection listing. Reads
/// (`list_objects`/`get_object`) are always in the catalog; the two writes
/// (`put_object`/`delete_object`) are gated by `RESTACT_MCP_ALLOW_DATA_WRITES`, mirroring
/// `DEPLOY_VERB_TOOL_NAME`/`DELETE_VERB_TOOL_NAME`'s own `RESTACT_MCP_ALLOW_DEPLOY` gate —
/// see `build_catalog`'s doc comment.
pub(crate) const LIST_OBJECTS_TOOL_NAME: &str = "list_objects";
pub(crate) const GET_OBJECT_TOOL_NAME: &str = "get_object";
pub(crate) const PUT_OBJECT_TOOL_NAME: &str = "put_object";
pub(crate) const DELETE_OBJECT_TOOL_NAME: &str = "delete_object";

/// The static generic invokers (M8) — call ANY verb by its raw REST:ACT route
/// (`call_function` → GET, `call_action` → POST), independent of whether the route currently has
/// a dynamic tool in the caller's `tools/list`. They exist because the bridge cannot control
/// CLIENT-side tool-list caching: an MCP client that snapshots `tools/list` at connect
/// time never surfaces a dynamic tool registered after `deploy_verb`, no matter how
/// promptly the bridge refreshes its catalog and emits
/// `notifications/tools/list_changed` — see DESIGN.md's M8 section.
/// Two tools, not one, so each can carry honest annotations.
pub(crate) const CALL_FUNCTION_TOOL_NAME: &str = "call_function";
pub(crate) const CALL_ACTION_TOOL_NAME: &str = "call_action";

const RESERVED_NAMES: [&str; 8] = [
    DEPLOY_VERB_TOOL_NAME,
    DELETE_VERB_TOOL_NAME,
    LIST_OBJECTS_TOOL_NAME,
    GET_OBJECT_TOOL_NAME,
    PUT_OBJECT_TOOL_NAME,
    DELETE_OBJECT_TOOL_NAME,
    CALL_FUNCTION_TOOL_NAME,
    CALL_ACTION_TOOL_NAME,
];

/// The `if_match` property, offered ONLY where the host enforces If-Match (`put_object`,
/// `delete_object`, `deploy_verb`'s redeploy; M9 fix round 1, DESIGN.md D22).
fn if_match_property(what: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "An ETag, sent as If-Match, taken from `get_object`'s result (`_meta.etag`): {what} is refused with 412 unless the resource still \
             has this ETag. Where an accessor verb serves the object (`:update`, `:set`, \
             `:create`, `:delete`), the host cannot evaluate it and refuses the call with 400 \
             invalid-input, and nothing is written. Needs the host's `conditional-requests` \
             feature; a host without it gets a tool error, never a silently unconditional write."
        )
    })
}

/// How to use an `Idempotency-Key`, shared by every tool that takes one.
const KEY_ADVICE: &str = "The arguments are not compared: the same key with other arguments \
    replays the first result and does nothing new, so use a new key for each new write. A 409 request-in-flight means the first call is still \
    running: wait at least a second, then repeat it with the same key. Do not simply \
    repeat a 409 conflict for a key: find out what happened first.";

/// The `idempotency_key` property of an object write; `accessor` is the one such a write runs.
fn write_idempotency_property(accessor: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "Sent as Idempotency-Key. The host honours it only when the write runs an accessor \
             action (`{accessor}`) and the caller is authenticated: a repeated call then replays \
             the first result instead of running the verb again. A plain object write ignores it. \
             {KEY_ADVICE}"
        )
    })
}

/// The `if_match` property of a verb-management write, offered ONLY when a host advertises
/// `verb-conditional-requests` (ADR-0108 D12). `facet` says which validator the write is
/// compared against (D8/D9), so a model sends the right one.
pub(crate) fn verb_if_match_property(what: &str, facet: &str, key: &str) -> Value {
    json!({
        "type": "string",
        "description": format!(
            "An ETag, sent as If-Match: {what} is refused with 412 and nothing is changed unless \
             {facet} still has this ETag. Pass the matching value from get_verb's `etags` \
             (`etags.{key}`). Needs the host's `verb-conditional-requests` feature; a host \
             without it gets a tool error, never a silently unconditional write."
        )
    })
}

/// The reserved argument name a wildcard-templated route's own dynamic tool uses to
/// carry the concrete object path a call binds to (restact#78). A single full-path
/// string, not one property per `{param}` segment: a template can repeat a param name
/// across segments (`ws/{id}/tables/{id}`), which per-name properties can't represent
/// unambiguously, and it mirrors `call_function`'s own `route`/`input` split — the caller
/// supplies the concrete address and the verb's own JSON body separately. Bridge-only:
/// stripped from `arguments` in `bridge::BridgeServer::call_dynamic_verb_impl`
/// before the remainder is forwarded to the host, so the verb itself never sees it.
pub(crate) const PATH_PARAM_ARG_NAME: &str = "__path";

/// The reserved argument carrying an HTTP verb's declared query parameters (ADR-0161, feature
/// `verb-http-query`); a reserved key, so it cannot collide with the verb's own input fields.
pub(crate) const QUERY_ARG_NAME: &str = "__query";

/// The `__query` property for a verb that declares names; `*` adds nothing since the verb cannot read
/// what it did not name. `None` when no name is declared.
fn query_argument_schema(declared: &[String]) -> Option<Value> {
    let names: Vec<&String> = declared.iter().filter(|n| n.as_str() != "*").collect();
    if names.is_empty() {
        return None;
    }
    let one_or_many =
        serde_json::json!({"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]});
    let props: serde_json::Map<String, Value> = names.into_iter().map(|n| (n.clone(), one_or_many.clone())).collect();
    Some(serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "description": "Query parameters the verb reads, sent in the URL (a repeated parameter as a list).",
        "properties": props
    }))
}

/// Check a caller's query object against the verb's declaration and flatten it to repeated URL
/// parameters. Nothing is sent when a name is refused: the credential and protocol names are never a
/// verb's parameter, and an undeclared name is the host's `400` caught early (a `*` verb takes any other).
pub(crate) fn query_pairs(
    verb: Option<&restact::discovery::VerbDescriptor>,
    raw: &Value,
) -> Result<Vec<(String, String)>, McpError> {
    let declared: &[String] =
        verb.and_then(|v| v.http_verb.as_ref()).map(|h| h.request_query.as_slice()).unwrap_or(&[]);
    flatten_query(Some(declared), raw)
}

/// The same, for a route the caller's discovery does not list: the bridge cannot know what that verb
/// declares, so only the checks the request alone decides apply and the host answers for the rest.
pub(crate) fn query_pairs_unlisted(raw: &Value) -> Result<Vec<(String, String)>, McpError> {
    flatten_query(None, raw)
}

/// `declared` is `None` when the verb's declaration is unknown.
fn flatten_query(declared: Option<&[String]>, raw: &Value) -> Result<Vec<(String, String)>, McpError> {
    let Some(obj) = raw.as_object() else {
        return Err(McpError::invalid_params(
            "the query argument must be an object of name to string or list of strings",
            None,
        ));
    };
    let star = declared.is_none_or(|d| d.iter().any(|x| x == "*"));
    let declared = declared.unwrap_or(&[]);
    let mut out = Vec::new();
    for (name, value) in obj {
        let shown = restact::output::sanitize_line(name);
        if name == "access_token" {
            return Err(McpError::invalid_params(
                format!("the query parameter '{shown}' is the credential's name and is reserved by the protocol; the bearer is configured on the bridge, never sent as a parameter. Nothing was sent."),
                None,
            ));
        }
        if name.starts_with('_') {
            return Err(McpError::invalid_params(
                format!("the query parameter '{shown}' is reserved by the protocol: names that start with '_' are never a verb's parameter. Nothing was sent."),
                None,
            ));
        }
        if name == "input" {
            return Err(McpError::invalid_params(
                "the query parameter 'input' is reserved by the protocol; the verb's input goes in the input argument. Nothing was sent.",
                None,
            ));
        }
        if !star && !declared.iter().any(|d| d == name) {
            let list = if declared.is_empty() {
                "none".to_string()
            } else {
                restact::output::sanitize_line(&declared.join(", "))
            };
            return Err(McpError::invalid_params(
                format!(
                    "the verb does not declare the query parameter '{shown}' (declared: {list}). Nothing was sent."
                ),
                None,
            ));
        }
        let values: Vec<&Value> = match value {
            Value::Array(a) => a.iter().collect(),
            v => vec![v],
        };
        for v in values {
            let Some(s) = v.as_str() else {
                return Err(McpError::invalid_params(
                    format!("the query parameter '{shown}' takes a string or a list of strings. Nothing was sent."),
                    None,
                ));
            };
            out.push((name.clone(), s.to_string()));
        }
    }
    Ok(out)
}

/// The host feature that provides the secrets mount and its `seal` action.
const SECRETS_FEATURE: &str = "secrets-management";

/// The mount's own `seal`: server code, unlike an uploaded verb that happens to share the name.
fn is_mount_seal(verb: &restact::discovery::VerbDescriptor) -> bool {
    verb.name == "seal" && verb.source_media_type.as_deref() == Some("application/x-native")
}

/// The object of a route whose verb name is exactly `seal`.
pub(crate) fn seal_object(route: &str) -> Option<&str> {
    let (object, verb) = route.rsplit_once(':')?;
    (verb.split('/').next().map(str::trim) == Some("seal")).then_some(object)
}

/// The answer to a refused seal. Fixed text: nothing of the call is repeated.
const SEAL_REFUSAL: &str = "This bridge does not call the secrets mount's seal action, because a secret value must \
     not pass through a model. Nothing was sent. A person sets a secret outside the model's context, with \
     \"restact call <path>:seal -\" (the input on stdin) or over HTTP.";

/// What `reachable` says of a verify-gated verb (ADR-0161 D22).
pub(crate) const SIGNED_DELIVERIES_ONLY: &str = "signed deliveries only";

#[derive(Debug, Default)]
pub struct Catalog {
    pub tools: Vec<Tool>,
    pub by_name: HashMap<String, CatalogEntry>,
    /// Every listed verb's discovery entry, `(host, route text)`: what a call needs to decide
    /// whose error an answer is and what its redirect means.
    verbs: Vec<(usize, String, restact::discovery::VerbDescriptor)>,
    /// Whose each listed route is, for the foreign-action gate (ADR-0190).
    pub foreign: crate::mcp::foreign::ForeignIndex,
    /// The hosts that advertise the secrets mount.
    secrets_hosts: Vec<usize>,
}

impl Catalog {
    /// Whether `name` is the plain encoding of a route this catalog lists under a hashed name:
    /// a name a caller may have learned while the route held it alone, which no longer works.
    pub fn is_plain_name_of_a_contested_route(&self, name: &str, host_names: &[String], multi_host: bool) -> bool {
        self.by_name.iter().any(|(listed, entry)| {
            listed != name
                && host_names
                    .get(entry.host)
                    .is_some_and(|host| build_tool_name(&entry.route, multi_host.then_some(host.as_str())) == name)
        })
    }

    /// The discovery entry of the HTTP verb that serves `route` on `host` (an exact route, else
    /// its best wildcard template); `None` for a plain verb or a route discovery does not list.
    /// The match runs over every listed verb first, so a plain verb is never taken for the HTTP
    /// template beside it.
    pub fn http_verb(&self, host: usize, route: &str) -> Option<&restact::discovery::VerbDescriptor> {
        restact::http_verb::find_in(
            self.verbs.iter().filter(|(h, _, _)| *h == host).map(|(_, r, v)| (r.as_str(), v)),
            route,
        )
        .filter(|v| v.http_verb.is_some())
    }

    /// The one rule every verb call passes before anything is sent: the refusal when `route` may
    /// be the mount's `seal` on `host`. An unlisted route counts, since a caller's discovery can
    /// omit the mount's entry. A courtesy to the user, not a boundary: any bearer can POST.
    pub fn seal_refusal(&self, host: usize, route: &str) -> Option<CallToolResult> {
        let object = seal_object(route)?;
        if !self.secrets_hosts.contains(&host) {
            return None;
        }
        let route = format!("{}:seal", restact::route::drop_empty_segments(object));
        let listed = || self.verbs.iter().filter(|(h, _, _)| *h == host).map(|(_, r, v)| (r.as_str(), v));
        // Any matching mount entry wins: an upload that outranks it in the listing does not change
        // which verb the host runs on a mount path.
        let on_mount = restact::http_verb::find_in(listed().filter(|(_, v)| is_mount_seal(v)), &route).is_some();
        if !on_mount && restact::http_verb::find_in(listed(), &route).is_some() {
            return None;
        }
        let mut result = CallToolResult::structured_error(
            serde_json::json!({"title": "seal is not a tool", "detail": SEAL_REFUSAL}),
        );
        result.content = vec![rmcp::model::ContentBlock::text(SEAL_REFUSAL)];
        Some(result)
    }

    /// Resolve a route to its verb kind on the given host, the generic invokers' kind lookup (M8). The
    /// rules (exact match first, then the wildcard template the host's leftmost-literal
    /// precedence picks) live in [`restact::route::resolve_route_kind`], which tells "no such
    /// route" from "entries that disagree on kind" (restact#630).
    pub fn resolve_route_kind(&self, host: usize, route: &str) -> restact::route::RouteKind {
        restact::route::resolve_route_kind(self.by_name.values(), host, route)
    }

    /// Layer one of the foreign-action gate: under `refuse`, or `read-only` on a host without
    /// `invocation-write-scope`, a foreign stateful action leaves the list; under `read-only` on
    /// a host with it the description opens with a bridge note. `by_name` is untouched so a
    /// stale client's call reaches the call-time check. `bearer_on(host)` is whether a call to
    /// that host carries a bearer; an anonymous caller borrows no authority and sees no change.
    pub fn apply_foreign_listing(
        &mut self,
        mode: crate::mcp::foreign::ForeignActions,
        bearer_on: impl Fn(usize) -> bool,
    ) {
        use crate::mcp::foreign::{ForeignActions, Verdict, LISTING_NOTE};
        if mode == ForeignActions::Allow {
            return;
        }
        let mut hide: Vec<String> = Vec::new();
        let mut mark: Vec<String> = Vec::new();
        for (name, entry) in &self.by_name {
            if entry.kind != VerbKind::Action || !bearer_on(entry.host) {
                continue;
            }
            if !matches!(self.foreign.verdict(entry.host, &entry.route, None), Verdict::Foreign { .. }) {
                continue;
            }
            if mode == ForeignActions::ReadOnly && self.foreign.has_scope(entry.host) {
                mark.push(name.clone());
            } else {
                hide.push(name.clone());
            }
        }
        self.tools.retain(|t| !hide.iter().any(|n| t.name == n.as_str()));
        for tool in self.tools.iter_mut().filter(|t| mark.iter().any(|n| t.name == n.as_str())) {
            let rest = tool.description.as_deref().unwrap_or("");
            tool.description = Some(format!("{LISTING_NOTE}\n\n{rest}").into());
        }
    }
}

/// Whether `route` is a wildcard template — i.e. discovery's own spelling, carrying at
/// least one `{param}` object segment (see [`is_param_segment`]) — as opposed to an
/// exact, already-concrete route. Used both to decide whether a dynamic tool's schema
/// needs [`PATH_PARAM_ARG_NAME`] (`build_catalog`, below) and whether its dispatch needs
/// to substitute one (`bridge::BridgeServer::call_dynamic_verb_impl`).
pub(crate) fn route_is_templated(route: &str) -> bool {
    let (segments, _) = route_segments(route);
    segments.iter().any(|s| is_param_segment(s))
}

/// The dynamic-tool half of restact#78 (the generic-invoker half — `Catalog::
/// resolve_route_kind` becoming template-aware — landed in the sibling fix, PR #79):
/// substitute a caller-supplied [`PATH_PARAM_ARG_NAME`] into `template_route`'s
/// wildcard object segments to produce the concrete route to forward to the host.
///
/// `arguments` is consumed and returned with `__path` removed, so every other key
/// forwards unchanged as the verb's own JSON input body — exactly what a non-templated
/// route's dynamic tool already sends. Refuses (never guesses) in two cases, each
/// naming the template so a caller can see what's expected:
///
/// - `__path` is absent, or present but not a non-empty string.
/// - `__path` is present but doesn't segment-match `template_route`'s object part —
///   same semantics as [`route_matches_template`]: the same number of `/`-separated
///   segments, with each `{param}` segment matching exactly one concrete segment and
///   every literal segment matching verbatim.
///
/// `template_route`'s own `:verb` tail is appended back on unconditionally (a
/// templated route always carries one — see `route_is_templated`'s doc comment: a
/// `{param}` can only ever appear in the object part).
pub(crate) fn resolve_templated_route(
    template_route: &str,
    mut arguments: Option<JsonObject>,
) -> Result<(String, Option<JsonObject>), McpError> {
    let path_value = arguments.as_mut().and_then(|args| args.remove(PATH_PARAM_ARG_NAME));

    let path = match path_value {
        Some(Value::String(s)) if !s.is_empty() => s,
        Some(other) => {
            return Err(McpError::invalid_params(
                format!(
                    "'{PATH_PARAM_ARG_NAME}' must be a non-empty string naming the concrete \
                     object path for template '{template_route}' (e.g. \"ws/acme\" for \
                     \"ws/{{id}}\"), got: {other}"
                ),
                None,
            ));
        }
        None => {
            return Err(McpError::invalid_params(
                format!(
                    "this tool's route is wildcard-templated ('{template_route}') — call it \
                     with a required '{PATH_PARAM_ARG_NAME}' argument naming the concrete \
                     object path to bind to, e.g. \"ws/acme\" for \"ws/{{id}}\", or \
                     \"ws/acme/tables/t2\" for \"ws/{{id}}/tables/{{id}}\""
                ),
                None,
            ));
        }
    };

    let (_, verb) = route_segments(template_route);
    let concrete_route = if verb.is_empty() { path.clone() } else { format!("{path}:{verb}") };

    if !route_matches_template(&concrete_route, template_route) {
        return Err(McpError::invalid_params(
            format!(
                "'{PATH_PARAM_ARG_NAME}' value '{path}' does not match template \
                 '{template_route}' — expected the same number of '/'-separated segments as \
                 the template's object part, with each '{{param}}' segment replaced by \
                 exactly one concrete segment"
            ),
            None,
        ));
    }

    Ok((concrete_route, arguments))
}

/// Merge a required [`PATH_PARAM_ARG_NAME`] property into a templated route's dynamic
/// tool schema (restact#78) — called from `build_catalog` AFTER OpenAPI enrichment (or
/// the permissive default) has already produced `schema`, so an enriched schema's own
/// properties survive untouched (and a permissive schema's `additionalProperties: true`
/// still allows the verb's own fields through); only `properties.__path` and `required`
/// are added or extended. `schema` is always a `{"type": "object", ...}` document here —
/// every schema `build_catalog` passes in is either `permissive_schema()` or an OpenAPI
/// `RouteSchemas::input` (`openapi.rs`'s `extract_input` itself refuses non-object
/// schemas), both object schemas by construction.
fn merge_path_param_into_schema(schema: &Arc<JsonObject>, template_route: &str) -> Arc<JsonObject> {
    let mut merged = (**schema).clone();

    let properties = merged.entry("properties".to_string()).or_insert_with(|| Value::Object(serde_json::Map::new()));
    if let Value::Object(props) = properties {
        props.insert(
            PATH_PARAM_ARG_NAME.to_string(),
            json!({
                "type": "string",
                "description": format!(
                    "The concrete object path this call binds to, replacing every \
                     '{{param}}' segment in this verb's route template '{template_route}' — \
                     e.g. \"ws/acme\" for \"ws/{{id}}\", or \"ws/acme/tables/t2\" for \
                     \"ws/{{id}}/tables/{{id}}\". Not part of the verb's own input: stripped \
                     before the call is forwarded to the host."
                )
            }),
        );
    }

    let required = merged.entry("required".to_string()).or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(req) = required {
        if !req.iter().any(|v| v.as_str() == Some(PATH_PARAM_ARG_NAME)) {
            req.push(Value::String(PATH_PARAM_ARG_NAME.to_string()));
        }
    }

    Arc::new(merged)
}

/// Warn to stderr when a templated route's OpenAPI-enriched input schema already
/// declares its own `__path` property — a genuine, if unlikely, naming collision
/// between the verb's own JSON body and the bridge's reserved routing argument (see
/// `PATH_PARAM_ARG_NAME`'s doc comment for why a full-path string rather than
/// per-segment properties was chosen specifically to make this rare). The bridge's own
/// property always wins in the merged schema (`merge_path_param_into_schema` inserts
/// unconditionally) and any value the caller sends under that name is consumed as the
/// routing argument and stripped before the verb ever sees `arguments` — never both.
/// Matches the catalog's contested-name stderr-warn-on-collision posture elsewhere in this
/// file rather than failing catalog construction outright.
fn warn_if_path_param_collision(schema: &Arc<JsonObject>, route: &str) {
    let collides = schema
        .get("properties")
        .and_then(Value::as_object)
        .is_some_and(|props| props.contains_key(PATH_PARAM_ARG_NAME));
    if collides {
        eprintln!("{}", path_param_collision_message(route));
    }
}

/// The stderr line for [`warn_if_path_param_collision`].
fn path_param_collision_message(route: &str) -> String {
    // The route comes from discovery: clean it before it reaches the terminal.
    let route = restact::output::sanitize_line(route);
    format!(
        "restact mcp: route '{route}''s OpenAPI-derived input schema already declares a \
         '{PATH_PARAM_ARG_NAME}' property — this tool's own routing argument of the same \
         name shadows it; any value a caller sends under '{PATH_PARAM_ARG_NAME}' is \
         consumed for routing and stripped, never reaching the verb as input"
    )
}

/// The stderr line for a declared root `$ref` that the bridge leaves in place while it adds its own arguments.
fn root_ref_kept_message(route: &str) -> String {
    let route = restact::output::sanitize_line(route);
    format!(
        "restact mcp: route '{route}''s declared input schema has a root $ref that the bridge does not replace \
         by its definition, because that could change what the schema accepts; if that definition allows no other properties, no \
         arguments satisfy the tool's schema, because the bridge adds its own at the root"
    )
}

/// One configured host's current discovery, plus (M5) its OpenAPI-derived schema
/// index if one is configured — everything `build_catalog` needs per host, replacing
/// the M0–M4 `(usize, &str, &DiscoveryDoc)` tuple now that there's a third,
/// independently-optional per-host input. A named struct rather than a 4-tuple:
/// `schemas` is `Option` on top of the whole struct already being per-host-optional in
/// spirit (most hosts have none), so a positional tuple would be easy to
/// mis-order at a call site with no compiler help.
pub struct HostDiscovery<'a> {
    pub host: usize,
    pub name: &'a str,
    pub doc: &'a DiscoveryDoc,
    pub schemas: Option<&'a SchemaIndex>,
}

/// Build the full tool catalog from every host's current discovery document (plus,
/// M5, its OpenAPI-derived schemas — see `HostDiscovery`).
///
/// `docs` has one entry per configured host in `RESTACT_MCP_HOSTS` declaration order (or
/// the single "default" entry outside multi-host mode) — the host name feeds into tool
/// descriptions and (in multi-host mode) name prefixes and the built-ins' `host`
/// argument default. `allow_deploy` gates whether `deploy_verb`/`delete_verb` (M2's
/// forge tools) are included at all — layer one of the two-layer gate; layer two is
/// `bridge::call_tool` refusing them even if a client cached an older `tools/list`
/// from before deploy was disabled. `allow_data_writes` (M7) is the analogous layer-one
/// gate for `put_object`/`delete_object` — `list_objects`/`get_object` are unconditional,
/// since they're reads (see the data-plane built-ins section below).
#[cfg(test)]
pub fn build_catalog(docs: &[HostDiscovery], multi_host: bool, allow_deploy: bool, allow_data_writes: bool) -> Catalog {
    build_catalog_with_gates(docs, multi_host, &Gates { allow_deploy, allow_data_writes, ..Gates::default() })
}

/// `build_catalog` under the full M9 flag matrix (DESIGN.md D22): layer one of every
/// gate. `gates.allow_deploy`/`allow_data_writes` keep their M2/M7 meaning; the rest
/// are the opt-in flags.
pub fn build_catalog_with_gates(docs: &[HostDiscovery], multi_host: bool, gates: &Gates) -> Catalog {
    // One flattened, sortable entry per discovered route across every host — a named
    // struct rather than a positional tuple (clippy::type_complexity's floor for "too
    // many fields to keep straight positionally" is lower than this, and a 6-tuple
    // would trip it).
    struct Entry<'a> {
        host: usize,
        host_name: &'a str,
        route: &'a str,
        kind: VerbKind,
        verb: &'a restact::discovery::VerbDescriptor,
        schemas: Option<&'a SchemaIndex>,
    }

    // Flatten every host's routes into one list, then sort by route so the tool
    // list is ordered the same whatever the discovery document's verb ordering.
    let mut entries: Vec<Entry> = Vec::new();
    for hd in docs {
        for route_entry in &hd.doc.verbs {
            entries.push(Entry {
                host: hd.host,
                host_name: hd.name,
                route: route_entry.route.as_str(),
                kind: route_entry.verb.kind,
                verb: &route_entry.verb,
                schemas: hd.schemas,
            });
        }
    }
    entries.sort_by(|a, b| a.route.cmp(b.route));
    let ceilings: HashMap<usize, Option<Vec<String>>> =
        docs.iter().map(|hd| (hd.host, hd.doc.service.http_verb_header_ceiling())).collect();

    let query_hosts: std::collections::HashSet<usize> =
        docs.iter().filter(|hd| hd.doc.service.has_feature(restact::host::VERB_HTTP_QUERY)).map(|hd| hd.host).collect();
    let secrets_hosts: Vec<usize> =
        docs.iter().filter(|hd| hd.doc.service.has_feature(SECRETS_FEATURE)).map(|hd| hd.host).collect();
    let name_entries: Vec<NameEntry<'_>> = entries
        .iter()
        .map(|e| {
            let hidden = e.verb.is_verify_gated() || (secrets_hosts.contains(&e.host) && is_mount_seal(e.verb));
            NameEntry { host_name: e.host_name, route: e.route, listed: !hidden }
        })
        .collect();
    let final_names = assign_names(&name_entries, multi_host, &route_hash);
    let mut tools = Vec::with_capacity(entries.len());
    let mut by_name = HashMap::with_capacity(entries.len());
    let verbs: Vec<_> = entries.iter().map(|e| (e.host, e.route.to_string(), e.verb.clone())).collect();

    for (entry, final_name) in entries.into_iter().zip(final_names) {
        let Entry { host, host_name, route, kind, verb, schemas } = entry;
        // A verify-gated verb takes no unsigned call, and a tied name is listed for no route
        // (ADR-0161 D22).
        let Some(name) = final_name else { continue };

        let mut description = describe(verb, kind, route, host_name, multi_host);
        let route_schemas = schemas.and_then(|index| index.lookup(route, kind));
        // ADR-0137 D8: per half, the verb's declared schema beats the OpenAPI chain, and a
        // declared half is never backed by the chain even when it yields no MCP schema.
        let mut wrapped_input = false;
        let mut input_schema = match &verb.input_schema {
            Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("object") => Arc::new(o.clone()),
            Some(declared) => {
                wrapped_input = true;
                Arc::new(wrap_input_schema(declared))
            }
            None => route_schemas.and_then(|s| s.input.clone()).unwrap_or_else(permissive_schema),
        };
        let query_schema = verb
            .http_verb
            .as_ref()
            .filter(|_| query_hosts.contains(&host))
            .and_then(|http| query_argument_schema(&http.request_query));
        // The bridge's own arguments go at the root, where a closed definition behind a declared root `$ref`
        // would refuse them. The verb's schema is otherwise used as it is.
        if verb.input_schema.is_some()
            && input_schema.contains_key("$ref")
            && (route_is_templated(route) || query_schema.is_some())
        {
            match super::openapi::declared_definition_at_root(&input_schema) {
                Some(root) => input_schema = Arc::new(root),
                None => eprintln!("{}", root_ref_kept_message(route)),
            }
        }
        // restact#78: a wildcard-templated route's own dynamic tool has no other way to
        // receive the concrete object path a call binds to — merge in a required
        // `__path` property (see `resolve_templated_route`'s doc comment for the
        // dispatch-side substitution this schema addition exists to feed).
        if route_is_templated(route) {
            if !wrapped_input {
                warn_if_path_param_collision(&input_schema, route);
            }
            input_schema = merge_path_param_into_schema(&input_schema, route);
        }
        let behind_ref = input_schema
            .contains_key("$ref")
            .then(|| super::openapi::declared_definition_at_root(&input_schema))
            .flatten();
        let declares_query = !wrapped_input
            && behind_ref
                .as_ref()
                .unwrap_or(&input_schema)
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key(QUERY_ARG_NAME));
        let mut offers_query = false;
        if let Some(http) = &verb.http_verb {
            description.push_str(HTTP_RESULT_NOTE);
            if let Some(schema) = query_schema {
                offers_query = true;
                if declares_query {
                    eprintln!(
                        "restact mcp: route '{}''s input schema already declares a '{QUERY_ARG_NAME}' property; \
                             the bridge's query argument shadows it and a value sent there never reaches the verb",
                        restact::output::sanitize_line(route)
                    );
                }
                let mut m = (*input_schema).clone();
                if let Some(props) = m.entry("properties").or_insert_with(|| serde_json::json!({})).as_object_mut() {
                    props.insert(QUERY_ARG_NAME.to_string(), schema);
                }
                input_schema = Arc::new(m);
                description.push_str(
                    "\n\nThe query parameters this verb reads go in the `__query` argument (a name to a \
                         string or a list of strings); they are sent in the URL, never in the body.",
                );
            }
            let ceiling = ceilings.get(&host).and_then(Option::as_ref);
            if let Some(over) = ceiling.and_then(|c| names_outside_ceiling(&http.request_headers, c)) {
                description.push_str(&format!(
                    "\n\nThis verb declares the request header(s) {over}, which this host's \
                     ceiling does not allow: always 501 on this host."
                ));
            }
        }
        let mut tool = Tool::new(name.clone(), description, input_schema);
        let mut declared_output = false;
        tool.output_schema = match &verb.output_schema {
            Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("object") => {
                declared_output = true;
                Some(Arc::new(o.clone()))
            }
            Some(_) => None,
            None => route_schemas.and_then(|s| s.output.clone()),
        };
        // Pinned annotation map (M5-A brief): functions are read-only + idempotent
        // (host-enforced side-effect-free — see `describe`'s "Pure function" line);
        // actions get NO annotations at all, since a REST:ACT action may or may not
        // be either, and the discovery document doesn't say which.
        if matches!(kind, VerbKind::Function) {
            tool = tool.annotate(ToolAnnotations::new().read_only(true).idempotent(true));
        }
        if verb.http_verb.is_some() {
            // ADR-0161 Channel reach: an HTTP verb's result is always the envelope, so the
            // declared output (any root type) is the schema of `body`, never the tool's own.
            tool.output_schema = Some(Arc::new(http_envelope_schema(verb.output_schema.as_ref())));
        }
        let declared_output_schema = declared_output;
        // A tool that offers `__query` always takes the checked path; only a tool without it passes the verb's own `__query` input through.
        let own_query = declares_query && !offers_query;
        if own_query {
            eprintln!(
                "restact mcp: route '{}''s input schema declares a '{QUERY_ARG_NAME}' property and the bridge offers \
                 no query argument on it, so the value goes to the verb in the body",
                restact::output::sanitize_line(route)
            );
        }
        tools.push(tool);
        by_name.insert(
            name,
            CatalogEntry { host, route: route.to_string(), kind, wrapped_input, own_query, declared_output_schema },
        );
    }

    // `host_names` is every configured host, in declaration order (`docs` always has one
    // entry per configured host, even a host with zero verbs — see
    // `bridge::BridgeServer::refresh_catalog`) — every built-in's `host` schema
    // property (multi-host only) defaults to `host_names[0]`. Shared by the forge tools
    // below AND the M7 data-plane tools, so it's computed once regardless of which gates
    // are open.
    let host_names: Vec<&str> = docs.iter().map(|hd| hd.name).collect();

    // Not inserted into `by_name`: `bridge::call_tool` dispatches every built-in by name before it
    // consults the catalog (see `RESERVED_NAMES`).
    let has_feature = |token: &str| docs.iter().any(|hd| hd.doc.service.has_feature(token));
    tools.extend(built_in_tools(gates, &has_feature, multi_host, &host_names));

    let foreign = crate::mcp::foreign::ForeignIndex::from_docs(docs);
    Catalog { tools, by_name, verbs, foreign, secrets_hosts }
}

/// The bridge's own tools that `gates` open, with what `has_feature` adds to them. The call-time
/// argument check reads the same schemas with everything on.
pub(crate) fn built_in_tools(
    gates: &Gates,
    has_feature: &dyn Fn(&str) -> bool,
    multi_host: bool,
    host_names: &[&str],
) -> Vec<Tool> {
    let mut tools = Vec::new();
    if gates.allow_deploy {
        // ADR-0108 D12: the conditional-management parameters are listed when any host
        // advertises the token; the per-call check against the CHOSEN host is the bridge's.
        let verb_conditional = has_feature(restact::host::VERB_CONDITIONAL_REQUESTS);
        tools.push(deploy_verb_tool(
            multi_host,
            host_names,
            gates.allow_verb_admin,
            verb_conditional,
            has_feature(restact::host::VERB_HTTP_QUERY),
        ));
        tools.push(delete_verb_tool(multi_host, host_names, verb_conditional, gates.allow_verb_admin));
    }

    // M8: the static generic invoker — ALWAYS present, gated by NEITHER `allow_deploy`
    // NOR `allow_data_writes`. It grants nothing the dynamic verb tools don't already
    // grant (invocation with the caller's own forwarded authority; the host's own
    // execute policy still decides every call), and its whole reason to exist is
    // clients the bridge cannot fix from this side: an MCP client that caches
    // `tools/list` at connect time never sees a post-connect dynamic tool, however
    // promptly the bridge emits `notifications/tools/list_changed` (advisory only).
    let any_query = has_feature(restact::host::VERB_HTTP_QUERY);
    tools.push(call_verb_tool(VerbKind::Function, multi_host, host_names, any_query));
    tools.push(call_verb_tool(VerbKind::Action, multi_host, host_names, any_query));

    // M7 data-plane built-ins: `list_objects`/`get_object` are reads, always present;
    // `put_object`/`delete_object` are gated by `allow_data_writes` (layer one;
    // `bridge::call_builtin_data_tool_impl` is layer two), independent of `allow_deploy`: an
    // operator may want deploy disabled but data writes on, or vice versa.
    tools.push(list_objects_tool(multi_host, host_names));
    tools.push(get_object_tool(multi_host, host_names));
    if gates.allow_data_writes {
        let create_only = has_feature(restact::host::CONDITIONAL_REQUESTS);
        tools.push(put_object_tool(multi_host, host_names, create_only));
        tools.push(delete_object_tool(multi_host, host_names, gates.allow_deploy, gates.allow_verb_admin));
    }

    // M9: the read tools and whichever opt-in tools their flags open.
    tools.extend(crate::mcp::admin_tools::tools_for(gates, has_feature, multi_host, host_names));
    tools
}

/// Every layer-one gate the catalog honors (DESIGN.md D22). `file_root` is
/// "`RESTACT_MCP_FILE_ROOT` is set"; the path itself never reaches the catalog.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gates {
    pub allow_deploy: bool,
    pub allow_data_writes: bool,
    pub allow_verb_admin: bool,
    pub allow_registrations: bool,
    pub file_root: bool,
}

/// `Err(message naming the feature)` when `filter`/`read_mask` is given but the host
/// does not advertise `object-query` — refused, never silently dropped.
pub fn check_list_options(filter: Option<&str>, read_mask: Option<&str>, features: &[String]) -> Result<(), String> {
    if (filter.is_some() || read_mask.is_some()) && !features.iter().any(|f| f == "object-query") {
        return Err("'filter' and 'read_mask' need the host's `object-query` feature, which this \
             host does not advertise; the listing was not sent"
            .to_string());
    }
    Ok(())
}

/// The tool error for a request option the host does not advertise the feature for.
pub(crate) fn option_refusal(message: &str) -> CallToolResult {
    option_refusal_titled("feature not advertised", message)
}

pub(crate) fn option_refusal_titled(title: &str, message: &str) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({
        "title": title,
        "detail": message,
    }));
    result.content = vec![ContentBlock::text(message.to_string())];
    result
}

/// The text for a host-call error. A deadline overrun names `RESTACT_MCP_REQUEST_TIMEOUT_SECS`,
/// the variable that sets the deadline; an over-cap body is the neutral fixed-cap text (the
/// inline data paths word it with `inline_err_text`); anything else is the error's own message.
pub(crate) fn host_err_text(err: &anyhow::Error) -> String {
    if let Some(over) = err.downcast_ref::<restact::host::BodyTooLarge>() {
        return format!("the host's response body is larger than {} bytes; it was not returned", over.cap);
    }
    match err.downcast_ref::<restact::host::RequestTimedOut>() {
        Some(timeout) => format!(
            "the host request timed out after {}s (RESTACT_MCP_REQUEST_TIMEOUT_SECS); the \
             host may still be working on it",
            timeout.after.as_secs()
        ),
        None => {
            // The wrapped causes (a refused redirect, a TLS failure) are what tell the user
            // what to change; the top-level reqwest message alone does not.
            let mut text = err.to_string();
            for cause in err.chain().skip(1) {
                let c = cause.to_string();
                if !text.contains(&c) {
                    text.push_str(": ");
                    text.push_str(&c);
                }
            }
            text
        }
    }
}

/// Why an inline data path refused an over-cap success body: it names the knob that sets the
/// cap. `get_blob` is offered only for an object read, since it addresses data paths (not verb
/// routes) and needs `RESTACT_MCP_FILE_ROOT`.
fn body_too_large_text(cap: usize, object: bool) -> String {
    let mut text = format!(
        "the response body is larger than {cap} bytes, so it was not returned inline; raise \
         RESTACT_MCP_MAX_BLOB_BYTES to read it"
    );
    if object {
        text.push_str(
            "; once it is raised, get_blob (needs RESTACT_MCP_FILE_ROOT) writes a large binary object \
             to a file instead of returning it inline",
        );
    }
    text
}

/// `host_err_text` for the inline data paths, where an over-cap body names its knob.
pub(crate) fn inline_err_text(err: &anyhow::Error, object: bool) -> String {
    match err.downcast_ref::<restact::host::BodyTooLarge>() {
        Some(over) => body_too_large_text(over.cap, object),
        None => host_err_text(err),
    }
}

/// `host_failure` for the inline data paths: an over-cap body is a tool error naming the knob.
pub(crate) fn inline_failure(err: anyhow::Error, object: bool) -> Result<CallToolResult, McpError> {
    match err.downcast_ref::<restact::host::BodyTooLarge>() {
        Some(over) => {
            let detail = body_too_large_text(over.cap, object);
            let mut result = CallToolResult::structured_error(json!({
                "title": "body too large",
                "detail": detail,
            }));
            result.content = vec![ContentBlock::text(detail)];
            Ok(result)
        }
        None => host_failure(err),
    }
}

/// The tool error for a deadline overrun (`err` is a `RequestTimedOut`).
fn timeout_tool_error(err: &anyhow::Error) -> CallToolResult {
    let detail = host_err_text(err);
    let mut result = CallToolResult::structured_error(json!({
        "title": "request timed out",
        "detail": detail,
    }));
    result.content = vec![ContentBlock::text(format!("Host request timed out: {detail}"))];
    result
}

/// The tool error for a request whose URL is over the limit, naming the field to shorten instead of showing
/// an opaque transport failure.
pub(crate) fn target_too_long(e: &restact::cmdargs::TargetTooLong, title: &str) -> CallToolResult {
    let detail = e.to_string();
    let mut result = CallToolResult::structured_error(json!({
        "title": title,
        "detail": detail,
        "field": e.field.as_ref().map(|(name, _)| name),
    }));
    result.content = vec![ContentBlock::text(detail)];
    result
}

/// A host call that failed before an HTTP answer. A deadline overrun
/// (`RESTACT_MCP_REQUEST_TIMEOUT_SECS`) is a TOOL error that says it timed out, so an
/// agent can tell "the host is slow" from "the bridge broke". So are a request whose URL is over the limit and
/// a refused route, which are the caller's to change; anything else stays the
/// protocol-level `host call failed`. An over-cap body (`BodyTooLarge`) falls to that too,
/// worded neutrally; the inline data paths use `inline_failure` instead.
pub(crate) fn host_failure(err: anyhow::Error) -> Result<CallToolResult, McpError> {
    if err.downcast_ref::<restact::host::RequestTimedOut>().is_some() {
        return Ok(timeout_tool_error(&err));
    }
    if let Some(over) = err.downcast_ref::<restact::cmdargs::TargetTooLong>() {
        return Ok(target_too_long(over, "request too long"));
    }
    // A route the safe builder refused is the caller's input, not a server fault: a tool
    // error the model can read.
    if let Some(refusal) = err.downcast_ref::<crate::mcp::route::UnsafeRoute>() {
        let detail = refusal.to_string();
        let mut result = CallToolResult::structured_error(json!({
            "title": "route not addressable",
            "detail": detail,
        }));
        result.content = vec![ContentBlock::text(detail)];
        return Ok(result);
    }
    Err(McpError::internal_error(format!("host call failed: {}", host_err_text(&err)), None))
}

/// The protocol-error text for a discovery failure that stays a protocol error (`tools/list`,
/// resources: a listing is not a tool call), built from the typed error's fields so
/// "discovery failed" is said once. `host_idx` names the host in a multi-host catalog build.
pub(crate) fn discovery_failed_text(err: &anyhow::Error, host_idx: Option<usize>) -> String {
    let detail = match err.downcast_ref::<restact::host::DiscoveryHttpFailure>() {
        Some(failure) => format!("HTTP {} body={}", failure.status, failure.body_text()),
        None => host_err_text(err),
    };
    match host_idx {
        Some(idx) => format!("discovery failed for host {idx}: {detail}"),
        None => format!("discovery failed: {detail}"),
    }
}

/// A discovery failure inside a TOOL call that has an answer for the caller: a deadline overrun,
/// or any HTTP answer from the host (a problem body as a problem tool error, anything else as
/// the usual `HTTP <status>` problem line). `Err` hands back a failure with no HTTP answer
/// (refused, DNS, TLS), which stays a protocol error. Decided by type, never by message text.
pub(crate) fn discovery_tool_error(err: anyhow::Error) -> Result<CallToolResult, anyhow::Error> {
    if err.downcast_ref::<restact::host::RequestTimedOut>().is_some() {
        return Ok(timeout_tool_error(&err));
    }
    match err.downcast_ref::<restact::host::DiscoveryHttpFailure>() {
        Some(failure) => Ok(restact::problem::Problem::from_http(
            failure.status.as_u16(),
            failure.content_type.as_deref(),
            &failure.body,
        )
        .into_tool_error()),
        None => Err(err),
    }
}

/// A discovery fetch made by a tool call: the document, or the tool error to return.
pub(crate) fn discovery_for_tool(
    outcome: anyhow::Result<DiscoveryDoc>,
) -> Result<Result<DiscoveryDoc, CallToolResult>, McpError> {
    match outcome {
        Ok(doc) => Ok(Ok(doc)),
        Err(err) => match discovery_tool_error(err) {
            Ok(result) => Ok(Err(result)),
            Err(err) => Err(McpError::internal_error(discovery_failed_text(&err, None), None)),
        },
    }
}

/// Assemble a bridge-owned tool's exact-shape input schema: `properties` plus
/// `required`, with `additionalProperties: false` — shared by `deploy_verb_tool`/
/// `delete_verb_tool` below, unlike a discovered verb's maximally permissive
/// `permissive_schema`, since we know these two tools' shapes precisely.
pub(crate) fn exact_schema(properties: serde_json::Map<String, Value>, required: &[&str]) -> Arc<JsonObject> {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    schema.insert("required".to_string(), serde_json::json!(required));
    schema.insert("additionalProperties".to_string(), Value::Bool(false));
    Arc::new(schema)
}

/// Insert the multi-host-only `host` property (see `deploy_verb_tool`/
/// `delete_verb_tool`): an optional string, `enum`-constrained to the configured host
/// names, defaulting to the first one in `RESTACT_MCP_HOSTS` declaration order. Never
/// added in single-host mode — that keeps the M2 schema shape byte-identical there
/// (no client that only ever ran against one host should see a new property appear).
pub(crate) fn insert_host_property(properties: &mut serde_json::Map<String, Value>, host_names: &[&str]) {
    let default_host = host_names.first().copied().unwrap_or_default();
    properties.insert(
        "host".to_string(),
        serde_json::json!({
            "type": "string",
            "enum": host_names,
            "description": format!(
                "Which configured host to act on. Defaults to '{default_host}' (the \
                 first configured host) if omitted."
            )
        }),
    );
}

/// The pinned annotation set shared by both forge tools (M5-A brief): destructive,
/// idempotent (redeploying/redeleting the same verb again has the same end state), and
/// not open-world (they act on this bridge's configured host(s) only) — shared by
/// `deploy_verb_tool` and `delete_verb_tool` since both carry it verbatim.
fn forge_tool_annotations() -> ToolAnnotations {
    ToolAnnotations::new().destructive(true).idempotent(true).open_world(false)
}

/// `deploy_verb`'s input schema (required fields, per-property descriptions) — see
/// `exact_schema`'s doc comment for why this isn't the permissive schema every
/// discovered verb gets. `multi_host`/`host_names` control the optional `host`
/// property (see `insert_host_property`); `host_names` is otherwise unused.
fn deploy_verb_tool(
    multi_host: bool,
    host_names: &[&str],
    allow_verb_admin: bool,
    verb_conditional: bool,
    verb_http_query: bool,
) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "object".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object part of the route to deploy, e.g. \"demo\" in \"demo:shout\"."
        }),
    );
    properties.insert(
        "verb".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The verb name to deploy, e.g. \"shout\" in \"demo:shout\". Must \
                start with a lowercase letter, then contain only letters and digits \
                (camelCase; draft §Addressing) — no underscores, hyphens, or other \
                punctuation. get/list/create/update/set/delete and any \"on*\"-prefixed \
                name are reserved; the host rejects a violation of either rule with 400."
        }),
    );
    properties.insert(
        "kind".to_string(),
        serde_json::json!({
            "type": "string",
            "enum": ["function", "action"],
            "description": "Whether the deployed verb is a side-effect-free function (GET) or an action (POST)."
        }),
    );
    properties.insert(
        "language".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "Source media type, e.g. \"text/javascript\". On a new verb it defaults to \"text/javascript\"; on a redeploy it defaults to the verb's own media type.",
        }),
    );
    properties.insert(
        "source".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The verb's source code, in the language named by `language`."
        }),
    );
    properties.insert(
        "calls".to_string(),
        serde_json::json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "Other routes this verb is allowed to call, e.g. [\"demo:greet\"]. Omit if none."
        }),
    );
    properties.insert(
        "requires".to_string(),
        serde_json::json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "Feature tokens the host must advertise for this verb to run, e.g. [\"object-data-access\"]; an unadvertised token is refused 501. [] clears the list; omitted on a redeploy keeps it."
        }),
    );
    properties.insert(
        "produces".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The media type this verb's output is produced as, e.g. \"text/plain\". Omit for the default: `application/json` for a JavaScript or Python verb (so a verb that returns text sets `text/plain`), `application/octet-stream` for a wasm verb. On a redeploy that names other options, exactly `application/json` on a JavaScript or Python verb counts as that default and is not carried over: the script's answers stay the same, but a component that later runs under the verb's declarations (it replaces the script, or is saved as an override at a child path) then answers its own default, and an HTTP one must declare JSON to set it. Name it again to keep it declared."
        }),
    );
    properties.insert(
        "description".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "A one-line description recorded on the verb. Options (this and everything below, plus calls/produces) apply to a NEW verb. On an EXISTING verb they are accepted only when the host advertises `verb-private-default` (a replacement then keeps the verb's policy); elsewhere naming one is refused and nothing is changed. Such a redeploy re-declares the verb in one request: every declaration you did not name (calls, produces, limits, description, runs_as, invoker) and every withhold the verb already has is carried over, so only what you name changes (a script's `application/json` counts as the default, see `produces`; `calls: []` clears the calls; `exec` sets who may execute and nothing else). A redeploy with only `source` keeps the verb's declarations and policy on any host."
        }),
    );
    for (key, what) in [
        ("fuel", "Compute-unit (fuel) limit for one run."),
        ("mem_mb", "Memory limit for one run, in MiB."),
        ("wall_ms", "Wall-clock limit for one run, in milliseconds."),
    ] {
        properties.insert(key.to_string(), serde_json::json!({"type": "integer", "minimum": 1, "description": what}));
    }
    for (key, what) in [
        ("compose", "compose (calling other verbs)"),
        (
            "object_data",
            "object data (reading and writing objects); the host's own `object=deny` parameter, renamed here because `object` is the route's object",
        ),
    ] {
        properties.insert(
            key.to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["deny"],
                "description": format!("Set to \"deny\" to withhold {what} from the verb. Omit to grant what the source declares. A redeploy of an existing verb keeps its existing withholds, so this can only add one.")
            }),
        );
    }
    // The host grants these only when the deployment names them.
    for (key, what) in [
        ("event", "event publishing"),
        ("llm", "the llm connector capability, which spends the connector owner's budget"),
        ("webhook", "webhook delivery"),
    ] {
        properties.insert(
            key.to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["allow", "deny"],
                "description": format!("\"allow\" grants {what} to the verb; \"deny\" withholds it. Omitted on a new verb, it is withheld, and the result's warnings name each capability the source declares that was withheld this way. Omitted on a redeploy, the verb keeps what it has. The host refuses \"allow\" (400) for a capability it does not implement.")
            }),
        );
    }
    for (key, what, note) in [
        (
            "input_schema",
            "input",
            "A non-object-rooted input schema is exposed to agents as a single `input` argument. ",
        ),
        (
            "output_schema",
            "output",
            "A tool with an object-rooted output schema returns a tool error for a non-object body. ",
        ),
    ] {
        properties.insert(
            key.to_string(),
            serde_json::json!({
                "type": ["object", "null"],
                "description": format!("Pass null to declare none (an options redeploy otherwise carries the verb's existing one over). A JSON Schema (2020-12, no $id/anchors, same-document pointer $refs only; pass {{}} for `true` and {{\"not\":{{}}}} for `false`) declaring the verb's {what}. Advisory: the host does not enforce it; `tools/list` shows it. Needs the host's `verb-schemas` feature (refused, nothing sent, without it). {note}Counts as an option on an existing verb.")
            }),
        );
    }
    properties.insert(
        "http".to_string(),
        serde_json::json!({
            "type": "boolean",
            "description": "true declares an HTTP-shaped verb: the host hands it the request (method, headers, query, body) and takes its status, headers and body back, so its tool result is {status, location?, body?}. false drops the declaration from an existing verb and is the only way to; an options redeploy otherwise carries `http`, `request_headers`, `http_produces` and `redirects` over from the verb. Needs the host's `verb-http-handler` feature (refused, nothing sent, without it). Counts as an option on an existing verb."
        }),
    );
    properties.insert(
        "request_headers".to_string(),
        serde_json::json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "The request header names an HTTP verb reads, e.g. [\"accept\"]; the host allows only names inside its own ceiling. [] declares none. Needs `http`."
        }),
    );
    if verb_http_query {
        properties.insert(
            "request_query".to_string(),
            serde_json::json!({
                "type": "array",
                "items": {"type": "string"},
                "description": "The query parameter names an HTTP verb reads, e.g. [\"limit\"]; \"*\" also accepts and drops any other (the verb cannot read those). Undeclared names are refused 400 by default. [] declares none. Needs `http` and the host's `verb-http-query` feature; not allowed with `verify`."
            }),
        );
    }
    properties.insert(
        "http_produces".to_string(),
        serde_json::json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "Media types the HTTP verb may answer in besides its `produces` type, e.g. [\"application/json\"]. An error answer is the verb's own only in `produces` or one of these types. Needs `http`."
        }),
    );
    properties.insert(
        "redirects".to_string(),
        serde_json::json!({
            "type": "string",
            "enum": ["none", "same-origin", "listed-origins"],
            "description": "Which redirects an HTTP verb may answer: a 302 from a function or a 303 from an action, reported to the caller and never followed. Default none. Needs `http`."
        }),
    );
    properties.insert(
        "verify".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The signature scheme that gates an HTTP verb, e.g. \"github\": only a signed delivery reaches it, so it is no tool and has no call_function or call_action recipe. \"none\" clears the gate (needs verb admin). Naming a scheme on a create also sets exec=public and llm=deny, which the host requires of a signed receiver (it is the one place a call without verb admin sets execute; the sender calls anonymously and the signature is its authentication). An options redeploy keeps the gate unless you name this. Needs the host's `webhook-verification` feature (refused, nothing sent, without it). Counts as an option on an existing verb."
        }),
    );
    properties.insert(
        "verify_secret".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The secret reference the signature is checked against, e.g. \"ws/1/secrets/hook-key\" (the host reads the secret; it is never shown). Sent with `verify`. Needs `webhook-verification`."
        }),
    );
    properties.insert(
        "if_match".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "An ETag, sent as If-Match on a plain code redeploy (PUT :code) of an existing route only: the redeploy is refused with 412 unless the verb's code still has this ETag. A new route and a redeploy that names any option go through POST /act/modules, which refuses If-Match, so the call is refused there and nothing is written (a conditional write that ran unconditionally would be worse than none). Pass the verb's current code ETag: `etags.code` from get_verb. Needs the host's `conditional-requests` or `verb-conditional-requests` feature."
        }),
    );
    if verb_conditional {
        properties.insert(
            "if_none_match".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["*"],
                "description": "Set to \"*\" to make this a create-only deploy (If-None-Match: * on POST /act/modules): the host creates the verb or refuses with 412 and changes nothing if the route already exists, however the existing verb is spelled or whoever owns it. Without it a deploy to an existing route replaces it. Cannot be combined with if_match. Needs the host's `verb-conditional-requests` feature; a host without it gets a tool error, never a silently unconditional create."
            }),
        );
    }
    // D22: the arguments that change who a verb runs as or who may run it exist ONLY
    // under RESTACT_MCP_ALLOW_VERB_ADMIN, absent from the schema otherwise (and refused at
    // call time, `admin_tools::check_deploy_args`).
    if allow_verb_admin {
        properties.insert(
            "runs_as".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["owner", "caller"],
                "description": "Who the verb runs as: its owner, or the caller (the default). Hazard of owner: an owner-run verb that is granted llm (an action deployed with llm: \"allow\") makes its execute policy the spend policy of every connector it names; the result warns whenever the verb runs as its owner and is granted llm, whatever its source says."
            }),
        );
        properties.insert(
            "invoker".to_string(),
            serde_json::json!({
                "type": "boolean",
                "description": "Let the verb see the invoking principal."
            }),
        );
        properties.insert(
            "exec".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["public", "owner"],
                "description": "Who may execute the verb."
            }),
        );
    }
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DEPLOY_VERB_TOOL_NAME,
        format!(
            "Writes source code to the REST:ACT host as the caller (PUT to redeploy an \
             existing route, POST /act/modules to create a new one), creating or \
             replacing a verb. On success the newly deployed verb becomes callable as \
             its own MCP tool once a notifications/tools/list_changed notification \
             arrives — call tools/list again to pick it up.\n\n\
             Input contract: an action's input arrives as the POST body; a function's \
             input arrives as a GET body or (on hosts that support it) `?input=`; \
             either way the verb receives it decoded as a UTF-8 string. Its return \
             value becomes the response body: a string passes through verbatim, an \
             object/array is JSON-stringified, and null/undefined is an empty body.\n\n\
             HTTP section: with `http: true` (plus `request_headers`, `request_query`, `http_produces` and \
             `redirects`) the verb is an HTTP handler, not a JSON function. Its tool result is \
             {{status, location?, body?}}: read what the verb returned at structuredContent.body, \
             and a status of 400 or more the verb set is a tool error with the same shape. \
             `runs_as` takes owner or caller (with verb admin enabled). An options redeploy keeps the declaration unless you name it; \
             `http: false` drops it, except on a verb with a `verify` gate, which keeps it until `verify: \"none\"`.\n\n\
             Webhook section: `verify` (a scheme) and `verify_secret` (the secret reference) make \
             the verb reachable only by a signed delivery, so it is no tool and the deploy gives \
             no call_function or call_action recipe. `verify: \"none\"` needs verb admin, and clearing verify on a verb \
             that runs as its owner also needs runs_as (the bridge does not restate the owner); the host refuses \
             it otherwise, and its detail comes back as the tool error.\n\n\
             Read the MCP resource {} before writing source — it covers the full IO \
             contract, the verb-name grammar, and worked examples.",
            guide::GUIDE_URI
        ),
        exact_schema(properties, &["object", "verb", "kind", "source"]),
    )
    .annotate(forge_tool_annotations())
}

/// What opening a closed data property lets others read.
const OPENED_READERS: &str = "everyone who may read an object can then read a value it holds under that name";

/// Where opening is not the next step; the host's refusal says which is.
const OVERLAP_EXCEPTION: &str =
    "where that write is refused because another verb's rule overlaps, the host's detail says what to do instead";

/// `delete_verb`'s input schema — see `exact_schema`'s doc comment for why this is a
/// real (not permissive) schema, and `deploy_verb_tool`'s doc comment for
/// `multi_host`/`host_names`.
fn delete_verb_tool(multi_host: bool, host_names: &[&str], verb_conditional: bool, verb_admin: bool) -> Tool {
    let open = if verb_admin {
        "declare that property open with `set_verb_props` first, with `if_match` set to the tag of the current list, \
         keeping every other declaration because that write replaces the whole list (that tool needs \
         RESTACT_MCP_ALLOW_VERB_ADMIN)"
    } else {
        "that property has to be opened first (declared with scope instance and read [\"public\"], by a props write \
         that sends the tag of the current list as `if_match` and keeps every other declaration because it replaces \
         the whole list; this bridge lists no tool for that unless RESTACT_MCP_ALLOW_VERB_ADMIN is set)"
    };
    let mut properties = serde_json::Map::new();
    properties.insert(
        "object".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object part of the route to delete, e.g. \"demo\" in \"demo:shout\"."
        }),
    );
    properties.insert(
        "verb".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The verb name to delete, e.g. \"shout\" in \"demo:shout\"."
        }),
    );
    if verb_conditional {
        properties.insert(
            "if_match".to_string(),
            verb_if_match_property("the delete (DELETE :code)", "the verb's code", "code"),
        );
    }
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DELETE_VERB_TOOL_NAME,
        format!(
            "Deletes a verb's code from the REST:ACT host as the caller (DELETE the \
             route's code endpoint). Refused while the verb declares a data property that is shared or not \
             readable by public and objects it may cover are stored: {open}; {OPENED_READERS}; {OVERLAP_EXCEPTION}. On success the \
             corresponding MCP tool disappears once a notifications/tools/list_changed notification arrives — call \
             tools/list again to see the updated catalog."
        ),
        exact_schema(properties, &["object", "verb"]),
    )
    .annotate(forge_tool_annotations())
}

/// The `call_function` / `call_action` definitions (M8): a real (not permissive) schema, see
/// `exact_schema`; `multi_host`/`host_names` as in `deploy_verb_tool`. Only an action takes an
/// `idempotency_key`, and only the function tool may claim to be read-only.
fn call_verb_tool(kind: VerbKind, multi_host: bool, host_names: &[&str], verb_http_query: bool) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "route".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The verb's route exactly as the host's discovery document \
                advertises it, e.g. \"tasks:addTask\" or \"task/3:detailView\" — \
                <object>:<verb>, where <object> may itself contain '/' (or be empty for \
                an unbound verb, e.g. \":bulkImport\")."
        }),
    );
    properties.insert(
        "input".to_string(),
        serde_json::json!({
            "type": "object",
            "additionalProperties": true,
            "description": "The verb's JSON input object — sent as the request body, \
                exactly what calling the verb's own tool with these arguments would \
                send. Omit for no input."
        }),
    );
    let (name, what, method, other) = match kind {
        VerbKind::Function => (CALL_FUNCTION_TOOL_NAME, "function (side-effect-free)", "GET", CALL_ACTION_TOOL_NAME),
        VerbKind::Action => (CALL_ACTION_TOOL_NAME, "action (may change data)", "POST", CALL_FUNCTION_TOOL_NAME),
    };
    if kind == VerbKind::Action {
        properties.insert(
            "idempotency_key".to_string(),
            serde_json::json!({
                "type": "string",
                "description": format!(
                    "Sent as Idempotency-Key, so a retried call is applied once on a host that \
                     honors it. {KEY_ADVICE}"
                )
            }),
        );
    }
    if verb_http_query {
        properties.insert(
            "query".to_string(),
            serde_json::json!({
                "type": "object",
                "additionalProperties": {"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]},
                "description": "Query parameters for an HTTP verb that declares them (its discovery `requestQuery`), a name to a string or a list of strings. Sent in the URL, never in the body; an undeclared or reserved name is refused before anything is sent."
            }),
        );
    }
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    let tool = Tool::new(
        name,
        format!(
            "Calls a REST:ACT {what} by its route ({method}); a route of the other kind is \
             refused, naming {other}. The kind is read from the host's current discovery \
             document, so a verb deployed moments ago with {DEPLOY_VERB_TOOL_NAME} is \
             callable IMMEDIATELY, with no tools/list round-trip. Reach for this whenever a \
             verb has no tool in your tool list (tool lists are often cached at connect time \
             and never refreshed) — results and errors are identical to calling the verb's \
             own tool."
        ),
        exact_schema(properties, &["route"]),
    );
    match kind {
        VerbKind::Function => tool.annotate(ToolAnnotations::new().read_only(true)),
        // No annotations: an action may be destructive, and the bridge cannot know.
        VerbKind::Action => tool,
    }
}

// --- M7: data-plane built-in tools (list_objects/get_object/put_object/delete_object) --
//
// Bridging the object data plane (draft §Addressing "the noun"; `docs/http-api.md` "Data
// plane"/"Object collection") the same way the forge tools above bridge the management
// plane: a real (not permissive) input schema per tool, the shared `host` property in
// multi-host mode, and a description that names the `restact-mcp:spec/openapi[/name]`
// resource (`SPEC_URI_BASE`) so a cold-start agent reads the object landscape's field
// schemas BEFORE guessing at a path — the field-feedback motivating this whole milestone
// (demo feedback: agents were curling the data plane and never reading the spec). Their
// host-call logic (`*_impl` below) is intentionally kept here rather than in a new
// module, alongside the schema/name/annotation definitions, matching this file's existing
// deploy/delete-verb-adjacent shape; `forge.rs` stays scoped to the verb-code management
// plane it's named for.

/// `list_objects`'s input schema: every refinement param is optional (an empty call lists
/// the first page of everything the caller may read). See `exact_schema`'s doc comment
/// for why this is real, not permissive, and `deploy_verb_tool`'s for `multi_host`/
/// `host_names`.
fn list_objects_tool(multi_host: bool, host_names: &[&str]) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "prefix".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "Only return objects whose path starts with this prefix, e.g. \
                \"library/book/\". On hosts advertising object-listing-prefix the host \
                narrows server-side through the prefix's last \"/\", so end the prefix \
                with \"/\" for full pages. On other hosts the bridge filters the page the \
                host returns, so a small pageSize may need several pageToken-driven calls. \
                The rows are the same either way."
        }),
    );
    properties.insert(
        "pageSize".to_string(),
        serde_json::json!({
            "type": "integer",
            "description": "Maximum number of objects to return in this page. Omit to use the host's own default."
        }),
    );
    properties.insert(
        "pageToken".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "An opaque continuation token from a previous call's nextPageToken, to fetch the next page. Repeat the same prefix on every page. A host that advertises object-listing-prefix refuses the token if the prefix up to its last `/` changed; a page can be short or empty and still carry a nextPageToken, so keep paging."
        }),
    );
    properties.insert(
        "filter".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "A server-side filter expression over object fields, e.g. \
                \"kind=book\". Needs the host's `object-query` feature; refused with a tool \
                error where it is not advertised."
        }),
    );
    properties.insert(
        "read_mask".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "A comma-separated list of fields to project into each listed \
                object. Needs the host's `object-query` feature."
        }),
    );
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        LIST_OBJECTS_TOOL_NAME,
        format!(
            "Lists the REST:ACT objects the caller may read or may list (GET /act: ACL-filtered, \
             ordered by path, paginated); an entry with a path alone is one the caller may not \
             open. The object data plane's collection view. Each \
             object's own field structure is documented in the server's OpenAPI document, \
             when the operator has supplied one — read the MCP resource {SPEC_URI_BASE} \
             first to learn what data collections exist and their schemas, rather than \
             guessing at paths."
        ),
        exact_schema(properties, &[]),
    )
    .annotate(ToolAnnotations::new().read_only(true).idempotent(true))
}

/// `get_object`'s input schema — see `list_objects_tool`'s doc comment for the shared
/// rationale (spec-first description, `multi_host`/`host_names`).
fn get_object_tool(multi_host: bool, host_names: &[&str]) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /act prefix)."
        }),
    );
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        GET_OBJECT_TOOL_NAME,
        format!(
            "Reads one REST:ACT object's stored data (GET /act/<path>) — the properties \
             the caller may read. The object's field schema, when documented, is in the \
             server's OpenAPI document — read the MCP resource {SPEC_URI_BASE} first if \
             you don't already know this object's shape. 404 if the object has no stored \
             data. The result's `_meta.etag` carries the object's ETag (some clients hide \
             `_meta`); pass it as `if_match` to `put_object` or `delete_object` to write only \
             if the object is unchanged."
        ),
        exact_schema(properties, &["path"]),
    )
    .annotate(ToolAnnotations::new().read_only(true).idempotent(true))
}

/// `put_object`'s input schema — see `list_objects_tool`'s doc comment for the shared
/// rationale.
fn put_object_tool(multi_host: bool, host_names: &[&str], create_only: bool) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /act prefix). Creates the object if it doesn't exist yet."
        }),
    );
    properties.insert(
        "value".to_string(),
        serde_json::json!({
            "type": "object",
            "description": "Properties to write: a string sets the property, and a JSON null removes it (on a host advertising put-null-removes; hosts without it refuse a null member)."
        }),
    );
    properties.insert("if_match".to_string(), if_match_property("the write"));
    if create_only {
        properties.insert(
            "if_none_match".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["*"],
                "description": "Set to \"*\" to create the object only if it is absent (If-None-Match: *): the write is refused with 412 and changes nothing if the object exists. Cannot be combined with if_match. Where an accessor verb serves the write, the host refuses it with 400 invalid-input. Needs the host's `conditional-requests` feature; a host without it gets a tool error, never a silently unconditional write."
            }),
        );
    }
    properties.insert("idempotency_key".to_string(), write_idempotency_property(":update"));
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        PUT_OBJECT_TOOL_NAME,
        format!(
            "Writes an object's data to the REST:ACT host (PUT /act/<path>). This is an \
             upsert-MERGE, not a replace: `value`'s string-valued fields are merged into \
             the object's existing stored properties, honoring each property's write ACL \
             and any `final` declaration — properties already stored but absent from \
             `value` are left untouched. A field whose value is JSON null REMOVES that \
             property (a null for an absent property changes nothing). Creates the object (and its ownership) if it \
             doesn't exist yet. A secret value on the secrets mount is not written by this or any tool: a \
             person sets it with \"restact call <path>:seal -\" or over HTTP. The object's expected fields, when documented, are in the \
             server's OpenAPI document — read the MCP resource {SPEC_URI_BASE} first if \
             you don't already know this object's shape."
        ),
        exact_schema(properties, &["path", "value"]),
    )
    .annotate(ToolAnnotations::new().idempotent(true).open_world(false))
}

/// `delete_object`'s input schema — see `list_objects_tool`'s doc comment for the shared
/// rationale.
fn delete_object_tool(multi_host: bool, host_names: &[&str], allow_deploy: bool, verb_admin: bool) -> Tool {
    let open = if verb_admin {
        "First declare each such property with scope instance and read [\"public\"] with `set_verb_props`, with \
         `if_match` set to the tag of the current list, keeping every other declaration because that write replaces \
         the whole list (that tool needs RESTACT_MCP_ALLOW_VERB_ADMIN)"
    } else {
        "Each such property has to be opened first (declared with scope instance and read [\"public\"], by a props \
         write that sends the tag of the current list as `if_match` and keeps every other declaration because it \
         replaces the whole list; this bridge lists no tool for that unless RESTACT_MCP_ALLOW_VERB_ADMIN is set)"
    };
    // With deploys off the bridge asks the host to remove no verb, and never points the model at a tool
    // it does not list.
    let verbs = if allow_deploy {
        format!(
            "On a host with strict object binding this also deletes every verb stored on the object, with its \
             shared state. It is refused while the object has a verb that runs as its owner or has the invoker \
             grant, or, with objects stored below it, a verb with a data property that is shared or not readable \
             by public; `restact_blocking_verbs` lists them. {open}; {OPENED_READERS}; {OVERLAP_EXCEPTION}. Then remove each verb that \
             runs as its owner or has the invoker grant with `delete_verb`."
        )
    } else {
        "On a host with strict object binding it is refused while any verb is stored on the object, and \
         refused altogether where the host cannot be asked to keep verbs; nothing is deleted then. \
         `restact_blocking_verbs` lists the verbs in the way. This bridge has no tool that deletes a verb \
         directly: a person must remove those first."
            .to_string()
    };
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /act prefix)."
        }),
    );
    properties.insert("if_match".to_string(), if_match_property("the write"));
    properties.insert("idempotency_key".to_string(), write_idempotency_property(":delete"));
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DELETE_OBJECT_TOOL_NAME,
        format!(
            "Permanently deletes an object's stored data from the REST:ACT host (DELETE \
             /act/<path>). {verbs} This cannot be undone. Read the MCP resource {SPEC_URI_BASE} \
             first if you're unsure whether this object's data is meant to be deleted."
        ),
        exact_schema(properties, &["path"]),
    )
    .annotate(ToolAnnotations::new().destructive(true).idempotent(true).open_world(false))
}

/// `list_objects`'s arguments — every field optional (see `list_objects_tool`). `host`
/// (multi-host only) is read directly off the raw arguments by
/// `bridge::call_builtin_data_tool_impl`, the same way the forge tools' `host` argument
/// is, so it isn't a field here.
#[derive(Debug, Default, Deserialize)]
pub struct ListObjectsArgs {
    pub prefix: Option<String>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<u32>,
    #[serde(rename = "pageToken")]
    pub page_token: Option<String>,
    // M9: the host's `filter=` / `readMask=` (`object-query` feature).
    pub filter: Option<String>,
    pub read_mask: Option<String>,
}

/// `get_object`'s/`delete_object`'s shared shape — just the object path.
#[derive(Debug, Deserialize)]
pub struct ObjectPathArgs {
    pub path: String,
}

/// `put_object`'s arguments.
#[derive(Debug, Deserialize)]
pub struct PutObjectArgs {
    pub path: String,
    pub value: Value,
}

/// `call_function`'s and `call_action`'s arguments (M8). `input` is a `JsonObject` (not a bare `Value`) so
/// the schema's `"type": "object"` promise and what the code accepts can't drift —
/// the invocation body is then exactly what the route's own dynamic tool would send
/// for the same object. `host` (multi-host only) is read directly off the raw
/// arguments by `bridge::call_verb_tool_impl`, same as every other built-in, as is
/// `idempotency_key`.
#[derive(Debug, Deserialize)]
pub struct CallVerbArgs {
    pub route: String,
    #[serde(default)]
    pub input: Option<JsonObject>,
    /// An HTTP verb's declared query parameters (checked against discovery by the bridge).
    #[serde(default)]
    pub query: Option<Value>,
}

/// Parse a `list_objects` `tools/call` argument object — see `forge::deserialize_args`.
/// Every field is optional, so a missing/empty `arguments` object is valid (lists the
/// first page of everything).
pub fn parse_list_objects_args(arguments: Option<JsonObject>) -> Result<ListObjectsArgs, McpError> {
    let args: ListObjectsArgs = deserialize_args(arguments, LIST_OBJECTS_TOOL_NAME)?;
    if let Some(prefix) = args.prefix.as_deref() {
        crate::mcp::route::data_path("prefix", prefix)?;
    }
    Ok(args)
}

/// Parse a `get_object`/`delete_object` `tools/call` argument object — both share the
/// `{path}` shape (`ObjectPathArgs`); `tool_name` names which one in a parse error.
pub fn parse_object_path_args(arguments: Option<JsonObject>, tool_name: &str) -> Result<ObjectPathArgs, McpError> {
    let args: ObjectPathArgs = deserialize_args(arguments, tool_name)?;
    require_non_empty("path", &args.path)?;
    crate::mcp::route::data_path("path", &args.path)?;
    Ok(args)
}

/// Parse a `put_object` `tools/call` argument object.
pub fn parse_put_object_args(arguments: Option<JsonObject>) -> Result<PutObjectArgs, McpError> {
    let args: PutObjectArgs = deserialize_args(arguments, PUT_OBJECT_TOOL_NAME)?;
    require_non_empty("path", &args.path)?;
    crate::mcp::route::data_path("path", &args.path)?;
    Ok(args)
}

/// Parse a `call_function` / `call_action` `tools/call` argument object (M8). Only `route` is
/// validated bridge-side (non-empty) — whether the route actually EXISTS is decided
/// against the host's discovery document in `bridge::call_verb_tool_impl`, the
/// authoritative source, not by any bridge-side route-grammar shadow check.
pub fn parse_call_verb_args(arguments: Option<JsonObject>, tool_name: &str) -> Result<CallVerbArgs, McpError> {
    // An action-only member on the function tool is refused rather than silently dropped.
    if tool_name == CALL_FUNCTION_TOOL_NAME
        && arguments.as_ref().is_some_and(|args| args.contains_key("idempotency_key"))
    {
        return Err(McpError::invalid_params(
            format!(
                "invalid {tool_name} arguments: unexpected argument 'idempotency_key' \
                 ({CALL_FUNCTION_TOOL_NAME} does not take it; {CALL_ACTION_TOOL_NAME} does); nothing was sent"
            ),
            None,
        ));
    }
    // The route is judged first, and a wrong `input` is answered here: serde's message would quote
    // it, and it may be a secret sent to a misspelled `seal` route.
    let member = |name: &str| arguments.as_ref().and_then(|args| args.get(name));
    let route = match member("route").and_then(Value::as_str) {
        Some(route) => {
            require_non_empty("route", route)?;
            // The one safe route builder (D24): a facet suffix is refused naming the dedicated
            // tools, an unaddressable route is refused, and empty object segments are dropped.
            Some(crate::mcp::route::invoke_route(route)?)
        }
        None => None,
    };
    if member("input").is_some_and(|input| !input.is_object() && !input.is_null()) {
        return Err(McpError::invalid_params(
            format!("invalid {tool_name} arguments: 'input' must be a JSON object; nothing was sent"),
            None,
        ));
    }
    let mut args: CallVerbArgs = deserialize_args(arguments, tool_name)?;
    args.route = route.unwrap_or(args.route);
    Ok(args)
}

/// A JSON value as a tool result: ONE text block holding its minified form, plus `structuredContent`
/// (D22; `json_result` says which revisions admit it). For the bridge's own values and the host's JSON
/// management endpoints; a verb or object body goes through `body_result`, which keeps the body text as received.
pub(crate) fn json_success_result(body: Value) -> CallToolResult {
    // M9 (D22): exactly ONE text block holding the minified body, plus
    // `structuredContent` — MCP's backwards-compatibility SHOULD for a tool with
    // structured output, and no pretty-printed or summary copy of the same bytes (an
    // agent paid for every duplicate).
    json_result(&body.to_string(), body)
}

/// How a successful host body is presented, by media type (ADR-0153 over HTTP). Over HTTP an
/// undeclared verb body arrives as `application/octet-stream`, indistinguishable from a declared
/// one, so both are treated alike: neither is JSON (SPEC-GAPS (l)).
pub(crate) enum Body<'a> {
    /// Parsed JSON; `text` is the body exactly as received, `mime` the Content-Type verbatim.
    Json { text: &'a str, value: Value, mime: &'a str },
    /// UTF-8 text; `mime` is the response's Content-Type verbatim, `None` when undeclared.
    Text { text: &'a str, mime: Option<&'a str> },
    /// Everything else: `essence` is the lowercased media type (`None` when undeclared), `mime`
    /// the Content-Type verbatim (`application/octet-stream` when undeclared).
    Binary { essence: Option<String>, mime: &'a str },
}

pub(crate) fn classify_body<'a>(bytes: &'a [u8], content_type: Option<&'a str>) -> Body<'a> {
    let declared = content_type.map(str::trim).filter(|c| !c.is_empty());
    let essence = declared
        .map(|c| c.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e != "application/octet-stream");
    let is_json =
        essence.as_deref().is_some_and(|e| matches!(e, "application/json" | "text/json") || e.ends_with("+json"));
    let textual = essence.as_deref().is_none_or(|e| {
        e.starts_with("text/")
            || is_json
            || e == "application/xml"
            || e.ends_with("+xml")
            || e.ends_with("+yaml")
            || matches!(
                e,
                "application/javascript"
                    | "application/ecmascript"
                    | "application/x-www-form-urlencoded"
                    | "application/yaml"
                    | "application/x-yaml"
                    | "application/toml"
                    | "application/sql"
                    | "application/graphql"
                    | "application/x-ndjson"
                    | "application/ndjson"
                    | "application/jsonl"
            )
    });
    let mime = declared.filter(|_| essence.is_some());
    if textual {
        if let Ok(text) = std::str::from_utf8(bytes) {
            if let Some(mime) = mime.filter(|_| is_json) {
                if let Ok(value) = crate::mcp::strict_json::from_slice(bytes) {
                    return Body::Json { text, value, mime };
                }
            }
            return Body::Text { text, mime };
        }
    }
    Body::Binary { essence, mime: mime.unwrap_or("application/octet-stream") }
}

/// Any JSON value is `structuredContent` here, which MCP admits from 2026-07-28 on. An older revision
/// admits an object only, and rmcp drops another value before it answers such a peer (SEP-2106).
fn json_result(text: &str, value: Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(value);
    result
}

/// A successful host body as a tool result: JSON and text as one text block holding the body as
/// received (plus `structuredContent` for JSON), anything else base64 of the exact bytes.
pub(crate) fn body_result(bytes: &[u8], content_type: Option<&str>, uri: &str) -> CallToolResult {
    let (essence, mime) = match classify_body(bytes, content_type) {
        Body::Json { text, value, .. } => return json_result(text, value),
        Body::Text { text, .. } => return CallToolResult::success(vec![ContentBlock::text(text)]),
        Body::Binary { essence, mime } => (essence, mime),
    };
    let data = restact::cmdargs::base64_encode(bytes);
    let block = match essence.as_deref() {
        Some(e) if e.starts_with("image/") => ContentBlock::image(data, e),
        Some(e) if e.starts_with("audio/") => ContentBlock::audio(data, e),
        _ => ContentBlock::resource(rmcp::model::ResourceContents::blob(data, uri).with_mime_type(mime)),
    };
    CallToolResult::success(vec![block])
}

/// A verb's 302 or 303 is its answer, not a failure: a success carrying the status and `Location`
/// (`structuredContent` is their one placement), with a `get_object` hint for a same-origin
/// `/act/` target. Any other problem, including the other 3xx, is `None`.
pub(crate) fn redirect_success(
    problem: &restact::problem::Problem,
    base_url: &str,
    route: &str,
) -> Option<CallToolResult> {
    let status = problem.status.filter(|s| matches!(s, 302 | 303))?;
    let location = problem.location.as_deref()?;
    let mut structured = serde_json::Map::new();
    structured.insert("status".into(), Value::from(status));
    structured.insert("location".into(), Value::from(location));
    structured.insert("contentType".into(), problem.content_type.as_deref().map_or(Value::Null, Value::from));
    let mut blocks = vec![ContentBlock::text(format!("HTTP {status}"))];
    if let Some(path) = same_origin_object_path(location, base_url, &crate::mcp::resources::build_uri(base_url, route))
    {
        let path = restact::output::sanitize_line(&path);
        blocks.push(ContentBlock::text(format!("read it with get_object, path \"{path}\"")));
    }
    let mut result = CallToolResult::success(blocks);
    result.structured_content = Some(Value::Object(structured));
    Some(result)
}

/// The `_meta` key carrying an HTTP verb's response facts for apps; never the only carrier.
pub(crate) const HTTP_RESPONSE_META: &str = "restact/http-response";

/// What the host answered to an HTTP verb's call.
struct HttpAnswer<'a> {
    status: u16,
    location: Option<&'a str>,
    content_type: Option<&'a str>,
    body: &'a [u8],
    /// The body was cut at the error-body cap.
    truncated: bool,
}

/// The ADR-0137 D8 sentence for a declared object output answered with a non-object.
fn non_object_sentence(route: &str) -> String {
    format!(
        "verb '{}' returned non-object output; its declared outputSchema expects a JSON object",
        restact::output::sanitize_line(route)
    )
}

/// An HTTP verb's tool result (ADR-0161 Channel reach, ADR-0137 D8). Whether the
/// verb's own answer is a success or an error is applied here, using the rule in `restact::http_verb`: a 2xx and a
/// redirect the verb is granted are successes, an error answer in a type the verb produces is a
/// tool error with the same envelope, and anything else keeps the host's problem shape (it may
/// have come from the server or a proxy in front of it).
pub(crate) fn http_verb_result(
    verb: &restact::discovery::VerbDescriptor,
    route: &str,
    base_url: &str,
    invocation: Invocation,
) -> CallToolResult {
    let uri = crate::mcp::resources::build_uri(base_url, route);
    match invocation {
        Invocation::Ok { status, bytes, content_type, location, .. } => http_envelope_result(
            verb,
            route,
            base_url,
            &uri,
            &HttpAnswer {
                status,
                location: location.as_deref(),
                content_type: content_type.as_deref(),
                body: &bytes,
                truncated: false,
            },
            false,
        ),
        Invocation::Problem(problem) => {
            let status = problem.status.unwrap_or(0);
            if let (true, Some(location)) =
                (restact::http_verb::redirect_admitted(verb, status), problem.location.as_deref())
            {
                let answer = HttpAnswer {
                    status,
                    location: Some(location),
                    content_type: problem.content_type.as_deref(),
                    body: &[],
                    truncated: false,
                };
                return http_envelope_result(verb, route, base_url, &uri, &answer, false);
            }
            if restact::http_verb::is_verbs_own_error(Some(verb), status, problem.content_type.as_deref()) {
                let answer = HttpAnswer {
                    status,
                    location: None,
                    content_type: problem.content_type.as_deref(),
                    // Untrusted text handed to a model, so it keeps the smaller cap.
                    body: &problem.body[..problem.body.len().min(restact::host::PROBLEM_BODY_CAP)],
                    truncated: problem.body_truncated || problem.body.len() > restact::host::PROBLEM_BODY_CAP,
                };
                return http_envelope_result(verb, route, base_url, &uri, &answer, true);
            }
            problem.into_tool_error()
        }
    }
}

fn http_envelope_result(
    verb: &restact::discovery::VerbDescriptor,
    route: &str,
    base_url: &str,
    uri: &str,
    a: &HttpAnswer<'_>,
    is_error: bool,
) -> CallToolResult {
    let mut envelope = serde_json::Map::new();
    envelope.insert("status".into(), Value::from(a.status));
    let mut lead = format!("the verb answered {}", a.status);
    let mut hint = None;
    if let Some(location) = a.location {
        envelope.insert("location".into(), Value::from(location));
        lead.push_str(&format!("; Location: {}", restact::output::sanitize_line(location)));
        if is_cross_origin(location, uri) {
            lead.push_str(" (cross-origin; not followed)");
        } else if let Some(path) = same_origin_object_path(location, base_url, uri) {
            hint = Some(format!("read it with get_object, path \"{}\"", restact::output::sanitize_line(&path)));
        }
    }
    let mut blocks = vec![ContentBlock::text(lead)];
    let mut non_object = false;
    if !a.body.is_empty() {
        // The success shape's own classification, so the body member and the content block agree.
        match classify_body(a.body, a.content_type) {
            Body::Json { value, .. } => {
                envelope.insert("body".into(), value);
            }
            Body::Text { text, .. } => {
                envelope.insert("body".into(), Value::from(text));
            }
            Body::Binary { .. } => {}
        }
        // ADR-0137 D8 holds for `body`: a declared object output makes any other body an error.
        let declared_object = matches!(&verb.output_schema,
            Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("object"));
        if !is_error && declared_object && !envelope.get("body").is_some_and(Value::is_object) {
            // The verb answered, so the status and `Location` stay: the call may have written
            // something the agent must not repeat. Only `body` is withheld, so the envelope
            // still validates against the declared schema.
            envelope.remove("body");
            blocks.push(ContentBlock::text(non_object_sentence(route)));
            non_object = true;
        }
        blocks.extend(body_result(a.body, a.content_type, uri).content);
    }
    let is_error = is_error || non_object;
    if a.truncated {
        blocks.push(ContentBlock::text(format!("(truncated at {} KiB)", restact::host::PROBLEM_BODY_CAP / 1024)));
    }
    blocks.extend(hint.map(ContentBlock::text));
    let mut result = if is_error { CallToolResult::error(blocks) } else { CallToolResult::success(blocks) };
    result.structured_content = Some(Value::Object(envelope));
    let mut meta = serde_json::Map::new();
    meta.insert("status".into(), Value::from(a.status));
    if let Some(l) = a.location {
        meta.insert("location".into(), Value::from(l));
    }
    if let Some(c) = a.content_type {
        meta.insert("contentType".into(), Value::from(c));
    }
    if a.truncated {
        meta.insert("truncated".into(), Value::Bool(true));
    }
    let mut outer = serde_json::Map::new();
    outer.insert(HTTP_RESPONSE_META.into(), Value::Object(meta));
    result.meta = Some(rmcp::model::MetaObject::from(outer));
    result
}

/// Whether `location` names another origin than the host's, resolved against the request's URL
/// (RFC 9110 10.2.2). An unparseable one is not claimed to be anything.
fn is_cross_origin(location: &str, request_url: &str) -> bool {
    let Some(base) = reqwest::Url::parse(request_url).ok() else { return false };
    let Some(target) = base.join(location).ok() else { return false };
    target.scheme() != base.scheme()
        || target.host_str() != base.host_str()
        || target.port_or_known_default() != base.port_or_known_default()
}

/// The object path a `Location` names, when it is on the host's own origin under `{base path}/act/`
/// and `get_object` would accept it; else `None`, so no hint is better than a refused one.
fn same_origin_object_path(location: &str, base_url: &str, request_url: &str) -> Option<String> {
    let base = reqwest::Url::parse(base_url).ok()?;
    let target = reqwest::Url::parse(request_url).ok()?.join(location).ok()?;
    if target.scheme() != base.scheme()
        || target.host_str() != base.host_str()
        || target.port_or_known_default() != base.port_or_known_default()
        || !target.username().is_empty()
        || target.password().is_some()
        || target.query().is_some()
        || target.fragment().is_some()
    {
        return None;
    }
    let prefix = format!("{}/act/", base.path().trim_end_matches('/'));
    let rest = target.path().strip_prefix(&prefix).filter(|r| !r.is_empty())?;
    restact::route::check_data_path("path", rest, "").ok()?;
    Some(rest.to_string())
}

/// The result for a tool that advertises the verb's declared MCP `outputSchema` (ADR-0137 D8): that schema has
/// an object root, so on every MCP revision strict clients reject any other `structuredContent`, and a body that
/// is not a JSON object under `classify_body` (a repeated member name included) is a tool error. The body text
/// is kept for debugging. An object body passes through unvalidated.
pub(crate) fn object_output_result(bytes: &[u8], content_type: Option<&str>, route: &str) -> CallToolResult {
    // The same classification as `body_result`, so a body with a repeated member name is not an object.
    if let Body::Json { text, value, .. } = classify_body(bytes, content_type) {
        if value.is_object() {
            return json_result(text, value);
        }
    }
    // The debug text is the body when it is UTF-8, else its size and type, never a lossy rendering.
    let debug = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => format!(
            "{} bytes of {}",
            bytes.len(),
            restact::output::sanitize_line(content_type.unwrap_or("application/octet-stream"))
        ),
    };
    CallToolResult::error(vec![ContentBlock::text(non_object_sentence(route)), ContentBlock::text(debug)])
}

/// Split a `list_objects` prefix at its last `/` into the head (through the slash, what a
/// host advertising `object-listing-prefix` can take as `prefix`) and the tail (the
/// remainder, matched bridge-side). No `/` means an empty head (ADR-0028 L10).
pub(crate) fn split_prefix(prefix: &str) -> (&str, &str) {
    match prefix.rfind('/') {
        Some(i) => prefix.split_at(i + 1),
        None => ("", prefix),
    }
}

/// `list_objects`'s host-call logic: `GET /act` (pageSize/pageToken forwarded). With
/// `server_prefix` (the host advertises `object-listing-prefix`) the head of `prefix`
/// goes to the host as `prefix` and only a remaining tail is matched bridge-side; without
/// it the whole prefix is matched bridge-side over the returned page. The rows are the
/// same either way. A REST:ACT problem becomes a tool error (`into_tool_error`), matching
/// every other built-in's error posture — no client-side ACL logic anywhere in this path,
/// only forwarding the caller's own bearer and reshaping what the host already decided.
pub async fn list_objects_impl(
    host: &HostCall<'_>,
    args: ListObjectsArgs,
    server_prefix: bool,
) -> Result<CallToolResult, McpError> {
    let whole = args.prefix.as_deref().unwrap_or("");
    let (head, tail) = split_prefix(whole);
    let sent = (server_prefix && !head.is_empty()).then_some(head);
    let reply = host
        .list_objects_query(
            args.page_size,
            args.page_token.as_deref(),
            args.filter.as_deref(),
            args.read_mask.as_deref(),
            sent,
        )
        .await;
    if let Some(result) = not_json_error("GET", "/act", false, &reply) {
        return Ok(result);
    }
    let invocation = match reply {
        Ok(invocation) => invocation,
        Err(err) => return host_failure(err),
    };
    match invocation {
        Invocation::Ok { mut body, .. } => {
            let remaining = if sent.is_some() { tail } else { whole };
            if !remaining.is_empty() {
                filter_objects_by_prefix(&mut body, whole);
            }
            Ok(json_success_result(body))
        }
        Invocation::Problem(problem) => Ok(problem.into_tool_error()),
    }
}

/// Narrow a `GET /act` response body's `objects` array to entries whose `path` starts
/// with `prefix`, in place. Used for the whole prefix on a host without
/// `object-listing-prefix`, and for the tail check (against the whole prefix, which the
/// head already satisfies) on one with it. This NARROWS, never widens, what the host
/// already decided the caller may read (no ACL logic). `nextPageToken`, if present, is
/// left untouched: it resumes the host's own page sequence, so a narrowed page may be
/// short or empty while more matches remain.
fn filter_objects_by_prefix(body: &mut Value, prefix: &str) {
    let Some(objects) = body.get_mut("objects").and_then(Value::as_array_mut) else {
        return;
    };
    objects.retain(|entry| entry.get("path").and_then(Value::as_str).is_some_and(|path| path.starts_with(prefix)));
}

/// The `type/subtype` of a `Content-Type` value, when both halves are RFC 9110 tokens and it is short. Parameters
/// are dropped: they are the server's free text, which must not read as part of the bridge's own message.
fn media_type(value: &str) -> Option<&str> {
    const MAX_LEN: usize = 100;
    let token =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
    let essence = value.split(';').next()?.trim_matches([' ', '\t']);
    let (kind, subtype) = essence.split_once('/')?;
    (essence.len() <= MAX_LEN && token(kind) && token(subtype)).then_some(essence)
}

/// What a 2xx whose body is not JSON was labelled, fit to print; `None` for a JSON body, and for an empty
/// one under `empty_ok`.
fn non_json_label(empty_ok: bool, invocation: &Invocation) -> Option<String> {
    let Invocation::Ok { is_json: false, bytes, content_type, content_type_unreadable, .. } = invocation else {
        return None;
    };
    if empty_ok && bytes.is_empty() {
        return None;
    }
    const UNREADABLE: &str = "an unreadable content type";
    Some(match content_type.as_deref() {
        Some(value) => media_type(value).map_or_else(|| UNREADABLE.to_string(), |t| format!("content type {t}")),
        None if *content_type_unreadable => UNREADABLE.to_string(),
        None => "no content type".to_string(),
    })
}

/// Why a management endpoint's 2xx cannot be used: its body is not JSON. `empty_ok` marks a write whose
/// answer the caller does not need. Verb and object bodies are whatever they are and never come here.
pub(crate) fn not_json_reason(method: &str, path: &str, empty_ok: bool, invocation: &Invocation) -> Option<String> {
    let content_type = non_json_label(empty_ok, invocation)?;
    let path = restact::output::sanitize_line(path);
    let mut why = format!("{method} {path} answered 2xx with a body that is not JSON ({content_type})");
    if method != "GET" {
        why.push_str("; the change may have been applied, so check before sending it again");
    }
    Some(why)
}

/// [`not_json_reason`] as the tool error.
pub(crate) fn not_json_error(
    method: &str,
    path: &str,
    empty_ok: bool,
    reply: &anyhow::Result<Invocation>,
) -> Option<CallToolResult> {
    not_json_reason(method, path, empty_ok, reply.as_ref().ok()?).map(unreadable_answer)
}

pub(crate) fn unreadable_answer(why: String) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({"title": "unreadable host answer", "detail": why}));
    result.content = vec![ContentBlock::text(why)];
    result
}

/// `get_object`'s host-call logic: one `GET /act/<path>` call, shaped the same way as
/// `list_objects_impl` — see its doc comment for the error posture.
pub async fn get_object_impl(host: &HostCall<'_>, args: ObjectPathArgs) -> Result<CallToolResult, McpError> {
    let invocation = match host.read_object(&args.path).await {
        Ok(invocation) => invocation,
        Err(err) => return inline_failure(err, true),
    };
    match invocation {
        Invocation::Ok { bytes, content_type, etag, .. } => {
            let uri = crate::mcp::resources::build_uri(host.base_url(), &args.path);
            let mut result = body_result(&bytes, content_type.as_deref(), &uri);
            // The host's ETag rides in `_meta.etag` so the body stays exactly the object;
            // `put_object`/`delete_object` take it back as `if_match` (restact#201).
            if let Some(etag) = etag {
                let mut meta = serde_json::Map::new();
                meta.insert("etag".to_string(), Value::String(etag));
                result.meta = Some(rmcp::model::MetaObject(meta));
            }
            Ok(result)
        }
        Invocation::Problem(problem) => Ok(problem.into_tool_error()),
    }
}

/// A further text block for a successful data write whose answer is not JSON. No retry advice: an accessor
/// verb answers as it likes, so the write may well have been made.
pub(crate) fn non_json_write_note(invocation: &Invocation) -> Option<ContentBlock> {
    let content_type = non_json_label(true, invocation)?;
    Some(ContentBlock::text(format!(
        "Note: the answer to this write is not JSON ({content_type}). An accessor verb of the object may have \
         served the write, or something in between, such as a proxy, may have answered it."
    )))
}

/// `put_object`'s host-call logic: one `PUT /act/<path>` call with `value` as the JSON
/// body. The host's own answer is an empty 2xx, and an accessor verb serving the write answers as it likes, so any 2xx is a
/// success that names the path, with [`non_json_write_note`] when the answer is not JSON.
pub async fn put_object_impl(host: &HostCall<'_>, args: PutObjectArgs) -> Result<CallToolResult, McpError> {
    let invocation = match host.put_object(&args.path, &args.value).await {
        Ok(invocation) => invocation,
        Err(err) => return host_failure(err),
    };
    let note = non_json_write_note(&invocation);
    match invocation {
        Invocation::Ok { .. } => {
            let mut result = put_object_success_result(&args.path);
            result.content.extend(note);
            Ok(result)
        }
        Invocation::Problem(problem) => Ok(problem.into_tool_error()),
    }
}

fn put_object_success_result(path: &str) -> CallToolResult {
    let text = format!("Wrote object data to '{path}' (merged into any existing stored properties).");
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(json!({"path": path}));
    result
}

/// `delete_object`'s host-call logic: one `DELETE /act/<path>` call — see
/// `put_object_impl`'s doc comment for why success just names the path.
pub async fn delete_object_impl(host: &HostCall<'_>, args: ObjectPathArgs) -> Result<CallToolResult, McpError> {
    let invocation = match host.delete_object(&args.path).await {
        Ok(invocation) => invocation,
        Err(err) => return host_failure(err),
    };
    let note = non_json_write_note(&invocation);
    match invocation {
        Invocation::Ok { .. } => {
            let mut result = delete_object_success_result(&args.path);
            result.content.extend(note);
            Ok(result)
        }
        Invocation::Problem(problem) => Ok(problem.into_tool_error()),
    }
}

fn delete_object_success_result(path: &str) -> CallToolResult {
    let text = format!("Deleted object data at '{path}'.");
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(json!({"path": path}));
    result
}

/// Appended to an HTTP verb's tool description: where its answer is read.
const HTTP_RESULT_NOTE: &str = "\n\nThis verb answers as an HTTP handler: the result's structuredContent is \
{status, location?, body?}. Read the verb's own output at structuredContent.body; status is the HTTP \
status the verb answered, and a redirect it answered (302 or 303) is reported, never followed.";

/// The declared names the ceiling does not list (case-insensitively), joined, or `None` when
/// every one is inside it.
fn names_outside_ceiling(declared: &[String], ceiling: &[String]) -> Option<String> {
    let out: Vec<&str> =
        declared.iter().filter(|d| !ceiling.iter().any(|c| c.eq_ignore_ascii_case(d))).map(String::as_str).collect();
    (!out.is_empty()).then(|| out.iter().map(|n| restact::output::sanitize_line(n)).collect::<Vec<_>>().join(", "))
}

/// The `outputSchema` of an HTTP verb's tool: `{status, location?, body?}` with `status` required
/// and `declared` (the verb's own output schema, of any root type) as the schema of `body`.
pub(crate) fn http_envelope_schema(declared: Option<&Value>) -> JsonObject {
    let body = match declared {
        Some(Value::Object(_)) => {
            let mut inner = relocate_refs(declared.unwrap_or(&Value::Null), "/properties/body");
            if let Value::Object(o) = &mut inner {
                o.remove("$schema");
            }
            inner
        }
        Some(Value::Bool(false)) => json!({"not": {}}),
        _ => json!({}),
    };
    let mut props = serde_json::Map::new();
    props.insert("status".into(), json!({"type": "integer", "description": "the HTTP status the verb answered"}));
    props.insert(
        "location".into(),
        json!({"type": "string", "description": "the Location header of the answer, when it had one"}),
    );
    props.insert("body".into(), body);
    let mut w = serde_json::Map::new();
    w.insert("type".into(), json!("object"));
    w.insert("properties".into(), Value::Object(props));
    w.insert("required".into(), json!(["status"]));
    w
}

fn describe(
    verb: &restact::discovery::VerbDescriptor,
    kind: VerbKind,
    route: &str,
    host_name: &str,
    multi_host: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();

    if let Some(description) = verb.description.as_deref() {
        if !description.is_empty() {
            parts.push(description.to_string());
        }
    }

    let kind_str = match kind {
        VerbKind::Function => "function",
        VerbKind::Action => "action",
    };
    if multi_host {
        parts.push(format!("REST:ACT {kind_str} verb at {route} on host {host_name}"));
    } else {
        parts.push(format!("REST:ACT {kind_str} verb at {route}"));
    }

    if let Some(produces) = verb.produces.as_deref() {
        parts.push(format!("Produces: {produces}"));
    }

    if matches!(kind, VerbKind::Function) {
        parts.push("Pure function — host-enforced side-effect-free.".to_string());
    }

    parts.join("\n\n")
}

/// `{"input": S'}` for a declared input schema whose root is not an object (ADR-0137 D8).
fn wrap_input_schema(declared: &Value) -> JsonObject {
    let mut inner = relocate_refs(declared, "/properties/input");
    // 2020-12 section 8.1.1: `$schema` is legal only at a resource root, which is now the wrapper.
    if let Value::Object(o) = &mut inner {
        o.remove("$schema");
    }
    let mut props = serde_json::Map::new();
    props.insert("input".to_string(), inner);
    let mut w = serde_json::Map::new();
    w.insert("type".to_string(), json!("object"));
    w.insert("properties".to_string(), Value::Object(props));
    w.insert("required".to_string(), json!(["input"]));
    w.insert("additionalProperties".to_string(), json!(false));
    w
}

/// Rewrite every schema-position `$ref` `#P` to `#<prefix>P`: the host's profile (no `$id`, no
/// anchors, pointer refs resolving to subschemas) makes this mechanical. Mirrors the host's
/// `verb_schema::relocate_refs`; data positions (`const`, `enum`, `default`, ...) are left alone.
// Keep the keyword table in step with `kind()` in host/src/verb_schema.rs.
fn relocate_refs(v: &Value, prefix: &str) -> Value {
    let Value::Object(o) = v else { return v.clone() };
    let each = |x: &Value| relocate_refs(x, prefix);
    Value::Object(
        o.iter()
            .map(|(k, x)| {
                let nx = match (k.as_str(), x) {
                    ("$ref", Value::String(r)) => match r.strip_prefix('#') {
                        Some(f) if f.is_empty() || f.starts_with('/') => Value::String(format!("#{prefix}{f}")),
                        _ => x.clone(),
                    },
                    (
                        "items"
                        | "contains"
                        | "additionalProperties"
                        | "propertyNames"
                        | "if"
                        | "then"
                        | "else"
                        | "not"
                        | "unevaluatedItems"
                        | "unevaluatedProperties"
                        | "contentSchema",
                        _,
                    ) => each(x),
                    ("$defs" | "properties" | "patternProperties" | "dependentSchemas", Value::Object(m)) => {
                        Value::Object(m.iter().map(|(mk, mv)| (mk.clone(), each(mv))).collect())
                    }
                    ("prefixItems" | "allOf" | "anyOf" | "oneOf", Value::Array(a)) => {
                        Value::Array(a.iter().map(each).collect())
                    }
                    _ => x.clone(),
                };
                (k.clone(), nx)
            })
            .collect(),
    )
}

/// The fallback input schema: with no declared or OpenAPI-derived schema, a tool takes an
/// unconstrained JSON object.
fn permissive_schema() -> Arc<JsonObject> {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("additionalProperties".to_string(), Value::Bool(true));
    Arc::new(schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use restact::host::HostClient;
    use restact::route::RouteKind;
    use restact::testing::mock_once;

    fn hd<'a>(host: usize, name: &'a str, doc: &'a DiscoveryDoc) -> HostDiscovery<'a> {
        HostDiscovery { host, name, doc, schemas: None }
    }

    fn hex16_suffix(name: &str) -> Option<&str> {
        let (_, tail) = name.rsplit_once('_')?;
        (tail.len() == 16 && tail.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))).then_some(tail)
    }

    fn doc_with_routes(routes: &[(&str, VerbKind)]) -> DiscoveryDoc {
        let verbs: Vec<Value> = routes
            .iter()
            .map(|(route, kind)| {
                let kind_str = match kind {
                    VerbKind::Function => "function",
                    VerbKind::Action => "action",
                };
                json!({"route": route, "verb": {"name": "x", "kind": kind_str}})
            })
            .collect();
        serde_json::from_value(json!({"service": {}, "verbs": verbs})).unwrap()
    }

    fn name_to_route(catalog: &Catalog) -> std::collections::BTreeMap<String, String> {
        catalog.by_name.iter().map(|(n, e)| (n.clone(), e.route.clone())).collect()
    }

    fn catalog_of(routes: &[&str]) -> Catalog {
        let routes: Vec<(&str, VerbKind)> = routes.iter().map(|r| (*r, VerbKind::Function)).collect();
        let doc = doc_with_routes(&routes);
        build_catalog(&[hd(0, "default", &doc)], false, true, true)
    }

    fn assert_no_name_moves(
        before: &std::collections::BTreeMap<String, String>,
        after: &std::collections::BTreeMap<String, String>,
    ) {
        for (name, route) in after {
            if let Some(held) = before.get(name) {
                assert_eq!(held, route, "name {name} moved to a different route");
            }
        }
    }

    fn schema_index_with_docs_summarize() -> SchemaIndex {
        let doc = json!({
            "paths": {
                "/act/docs:summarize": {
                    "get": {
                        "x-restact-verb": {"kind": "function"},
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"maxSentences": {"type": "integer"}}
                        }}}},
                        "responses": {"200": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"summary": {"type": "string"}}
                        }}}}}
                    }
                }
            }
        });
        SchemaIndex::build(&doc)
    }

    fn find_tool<'a>(catalog: &'a Catalog, name: &str) -> &'a Tool {
        catalog.tools.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("tool '{name}' missing from catalog"))
    }

    fn args_map(json: Value) -> Option<JsonObject> {
        match json {
            Value::Object(map) => Some(map),
            _ => panic!("expected a JSON object"),
        }
    }

    fn doc_with_features(features: &[&str]) -> DiscoveryDoc {
        serde_json::from_value(json!({"service": {"features": features}, "verbs": []})).unwrap()
    }

    fn rich_doc() -> DiscoveryDoc {
        doc_with_features(&[
            "data-plane",
            "code-management",
            "conditional-requests",
            "object-query",
            "schedules",
            "event-subscriptions",
            "verb-subscriptions",
            "binary-values",
            "async-operations",
            "operations-listing",
        ])
    }

    const VERB_COND: &str = "verb-conditional-requests";

    /// The bridge's own keys that overwrite a `meta` member of the same name.
    const REPLACED: [&str; 5] = ["`reachable`", "`policyUnreadable`", "`propsUnreadable`", "`source`", "`etags`"];

    fn names_the_replaced_members(text: &str) -> bool {
        text.contains("replace") && text.contains("meta") && REPLACED.iter().all(|k| text.contains(k))
    }

    #[test]
    fn get_verb_is_documented_with_its_facet_keys_and_the_members_it_replaces() {
        let cat = build_catalog_with_gates(&[hd(0, "default", &conditional_doc())], false, &all_open());
        let tool = find_tool(&cat, "get_verb").description.as_deref().unwrap();
        for token in ["`policyFacet`", "`propsFacet`", "`data-properties`"] {
            assert!(tool.contains(token), "the description does not name {token}: {tool}");
        }
        assert!(tool.split(". ").any(names_the_replaced_members), "no sentence says what is replaced: {tool}");

        let readme = include_str!("../../docs/mcp/README.md");
        assert!(
            readme
                .split("\n\n")
                .any(|p| ["`policyFacet`", "`propsFacet`", "`data-properties`"].iter().all(|k| p.contains(k))),
            "the README does not say where the facet reads land"
        );
        assert!(readme.split("\n\n").any(names_the_replaced_members), "the README does not say what is replaced");
    }

    fn conditional_doc() -> DiscoveryDoc {
        doc_with_features(&["data-plane", "code-management", "conditional-requests", VERB_COND, "object-query"])
    }

    fn names(catalog: &Catalog) -> Vec<String> {
        catalog.tools.iter().map(|t| t.name.to_string()).collect()
    }

    fn names_for(features: &[&str], gates: &Gates) -> Vec<String> {
        let doc = doc_with_features(features);
        names(&build_catalog_with_gates(&[hd(0, "default", &doc)], false, gates))
    }

    fn all_closed() -> Gates {
        Gates {
            allow_deploy: false,
            allow_data_writes: false,
            allow_verb_admin: false,
            allow_registrations: false,
            file_root: false,
        }
    }

    #[test]
    fn delete_object_names_delete_verb_only_where_the_bridge_lists_it() {
        let doc = doc_with_features(&[]);
        for allow_deploy in [true, false] {
            let gates = Gates { allow_deploy, allow_data_writes: true, ..all_closed() };
            let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
            let description = find_tool(&catalog, "delete_object").description.clone().unwrap_or_default();
            assert!(description.contains("restact_blocking_verbs"), "{description}");
            assert_eq!(description.contains("delete_verb"), allow_deploy, "{description}");
            // With deploys off the delete is refused instead of taking the verbs with it.
            assert_eq!(description.contains("also deletes every verb"), allow_deploy, "{description}");
            assert_eq!(description.to_lowercase().contains("any verb"), !allow_deploy, "{description}");
            assert_eq!(description.contains("no tool that deletes a verb directly"), !allow_deploy, "{description}");
            if !allow_deploy {
                assert!(description.to_lowercase().contains("refused"), "{description}");
            }
        }
    }

    #[test]
    fn the_delete_tools_name_set_verb_props_only_where_the_bridge_lists_it() {
        let doc = doc_with_features(&[]);
        for allow_verb_admin in [true, false] {
            let gates = Gates { allow_deploy: true, allow_data_writes: true, allow_verb_admin, ..all_closed() };
            let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
            for tool in ["delete_object", "delete_verb"] {
                let description = find_tool(&catalog, tool).description.clone().unwrap_or_default();
                assert_eq!(description.contains("set_verb_props"), allow_verb_admin, "{tool}: {description}");
                assert_eq!(description.contains("has to be opened first"), !allow_verb_admin, "{tool}: {description}");
                assert!(description.contains("RESTACT_MCP_ALLOW_VERB_ADMIN"), "{tool}: {description}");
                let readers = "everyone who may read an object can then read a value it holds under that name";
                assert!(description.contains(readers), "{tool}: {description}");
                assert!(description.contains("replaces the whole list"), "{tool}: {description}");
                assert!(description.contains("tag of the current list"), "{tool}: {description}");
                assert!(description.contains("`if_match`"), "{tool}: {description}");
                let exception = "where that write is refused because another verb's rule overlaps";
                assert!(description.contains(exception), "{tool}: {description}");
            }
        }
    }

    fn all_open() -> Gates {
        Gates {
            allow_deploy: true,
            allow_data_writes: true,
            allow_verb_admin: true,
            allow_registrations: false,
            file_root: false,
        }
    }

    fn registrations_open() -> Gates {
        Gates { allow_registrations: true, ..all_closed() }
    }

    fn deploy_properties(catalog: &Catalog) -> serde_json::Map<String, Value> {
        find_tool(catalog, DEPLOY_VERB_TOOL_NAME)
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap()
    }

    fn props_of(doc: &DiscoveryDoc, tool: &str) -> serde_json::Map<String, Value> {
        let catalog = build_catalog_with_gates(&[hd(0, "default", doc)], false, &all_open());
        find_tool(&catalog, tool).input_schema.get("properties").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn schema_of(tool: &str) -> (Vec<String>, Vec<String>, serde_json::Map<String, Value>) {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        let t = find_tool(&catalog, tool);
        assert_eq!(t.input_schema.get("additionalProperties"), Some(&Value::Bool(false)), "{tool}");
        let props = t.input_schema.get("properties").and_then(Value::as_object).cloned().unwrap_or_default();
        let mut keys: Vec<String> = props.keys().cloned().collect();
        keys.sort();
        let mut required: Vec<String> = t
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        required.sort();
        (keys, required, props)
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn doc_with_declared(route: &str, input: Option<Value>, output: Option<Value>) -> DiscoveryDoc {
        let mut verb = json!({"name": "x", "kind": "function"});
        if let Some(i) = input {
            verb["inputSchema"] = i;
        }
        if let Some(o) = output {
            verb["outputSchema"] = o;
        }
        serde_json::from_value(json!({"service": {}, "verbs": [{"route": route, "verb": verb}]})).unwrap()
    }

    fn tool_input(tool: &rmcp::model::Tool) -> Value {
        Value::Object((*tool.input_schema).clone())
    }

    #[test]
    fn helpers_warning_timeout_split_prefix_list_options_and_object_path_hint() {
        let msg = path_param_collision_message("x:y\u{1b}[31m\nrestact mcp: FORGED ROUTE");
        assert!(!msg.contains('\u{1b}') && !msg.contains('\n'), "{msg:?}");

        let timed_out = anyhow::Error::new(restact::host::RequestTimedOut { after: std::time::Duration::from_secs(7) });
        let text = host_err_text(&timed_out);
        assert!(text.contains("RESTACT_MCP_REQUEST_TIMEOUT_SECS") && text.contains("7s"), "{text}");
        assert_eq!(host_err_text(&anyhow::anyhow!("connection refused")), "connection refused");

        for (raw, want) in
            [("", ("", "")), ("/", ("/", "")), ("a/b", ("a/", "b")), ("a/b/", ("a/b/", "")), ("ab", ("", "ab"))]
        {
            assert_eq!(split_prefix(raw), want, "{raw}");
        }

        assert!(check_list_options(Some("kind=book"), None, &[]).unwrap_err().contains("object-query"));
        assert!(check_list_options(None, Some("title"), &[]).unwrap_err().contains("object-query"));
        assert!(check_list_options(Some("kind=book"), Some("title"), &["object-query".into()]).is_ok());
        assert!(check_list_options(None, None, &[]).is_ok());

        for (base, location, want) in [
            ("http://h", "/act/a/b", Some("a/b")),
            ("http://h/api", "/api/act/x", Some("x")),
            ("http://h/api", "/act/x", None),
            ("http://h/api/", "/api/act/x", Some("x")),
            ("http://h/api", "/api/operations/1", None),
            ("http://h/api", "http://h/api/act/x", Some("x")),
            ("http://h", "/act/../admin", None),
            ("http://h", "/act/reports:latest", None),
            ("http://h", "/act/a%2Fb?x=1", None),
            ("http://h", "https://h/act/x", None),
            ("http://h", "http://other/act/x", None),
            ("http://h", "http://u:p@h/act/x", None),
            ("http://h", "http://h:81/act/x", None),
            ("http://h", "http://h/act/", None),
            ("http://h", "http://h/act/x", Some("x")),
        ] {
            let request = crate::mcp::resources::build_uri(base.trim_end_matches('/'), "demo:go");
            assert_eq!(same_origin_object_path(location, base, &request).as_deref(), want, "{base} {location}");
        }
    }

    #[test]
    fn tool_name_encoding_truncation_and_alphabet() {
        for (route, want) in [
            ("docs:summarize", "docs__summarize"),
            ("moo/room:look", "moo_room__look"),
            (":bulkImport", "__bulkImport"),
            ("a b", "a-b"),
            ("weird$chars!", "weird-chars-"),
        ] {
            assert_eq!(tool_name_for_route(route), want, "{route}");
        }

        let a = format!("docs:{}", "x".repeat(200));
        let b = format!("docs:{}", "y".repeat(200));
        let (na, nb) = (tool_name_for_route(&a), tool_name_for_route(&b));
        assert_ne!(na, nb);
        assert_eq!(na, tool_name_for_route(&a));
        assert!(na.chars().count() <= MAX_NAME_LEN && nb.chars().count() <= MAX_NAME_LEN);
        assert_eq!(hex16_suffix(&na), Some("bc4e8bd4bfd2e898"));
        assert_eq!(hex16_suffix(&nb), Some("df680c7ec40bbf1f"));

        let ma = build_tool_name(&a, Some("alpha"));
        let mb = build_tool_name(&b, Some("alpha"));
        assert!(ma.chars().count() <= MAX_NAME_LEN && ma.starts_with("alpha--"));
        assert!(ma.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        assert_eq!(ma, build_tool_name(&a, Some("alpha")));
        assert_ne!(ma, mb);

        let doc = doc_with_routes(&[
            ("docs:summarize", VerbKind::Function),
            ("moo/room:look", VerbKind::Function),
            (":bulkImport", VerbKind::Action),
            ("weird$chars!:go", VerbKind::Action),
        ]);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        for tool in &catalog.tools {
            assert!(
                !tool.name.is_empty()
                    && tool.name.len() <= 128
                    && tool.name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "name '{}' fails alphabet check",
                tool.name
            );
        }
    }

    #[test]
    fn catalog_resolve_route_kind_delegation_and_template_precedence() {
        let doc = doc_with_routes(&[("demo:shout", VerbKind::Function), ("ws/{id}:rowCreate", VerbKind::Action)]);
        let cat = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        assert_eq!(cat.resolve_route_kind(0, "demo:shout"), RouteKind::Kind(VerbKind::Function));
        assert_eq!(cat.resolve_route_kind(0, "ws/m11fixture:rowCreate"), RouteKind::Kind(VerbKind::Action));
        assert_eq!(cat.resolve_route_kind(0, "ws/m11fixture:rowDelete"), RouteKind::NoMatch);
        assert_eq!(cat.resolve_route_kind(0, "ws/m11fixture/extra:rowCreate"), RouteKind::NoMatch);
        assert_eq!(cat.resolve_route_kind(0, ":rowCreate"), RouteKind::NoMatch);

        // Exact entry beats template; agreeing templates resolve; leftmost literal wins in either order.
        let tie_doc = doc_with_routes(&[
            ("ws/{id}:rowCreate", VerbKind::Action),
            ("ws/m11fixture:rowCreate", VerbKind::Function),
        ]);
        assert_eq!(
            build_catalog(&[hd(0, "default", &tie_doc)], false, true, true)
                .resolve_route_kind(0, "ws/m11fixture:rowCreate"),
            RouteKind::Kind(VerbKind::Function)
        );

        for (label, mut routes, query, want) in [
            (
                "agreeing templates",
                vec![("{a}/y:go", VerbKind::Action), ("x/{b}:go", VerbKind::Action)],
                "x/y:go",
                VerbKind::Action,
            ),
            (
                "leftmost literal",
                vec![("{a}/y:go", VerbKind::Function), ("x/{b}:go", VerbKind::Action)],
                "x/y:go",
                VerbKind::Action,
            ),
            (
                "earlier literal beats more literals right",
                vec![("a/b/{p}/{q}:go", VerbKind::Function), ("a/{p}/c/d:go", VerbKind::Action)],
                "a/b/c/d:go",
                VerbKind::Function,
            ),
        ] {
            for flip in [false, true] {
                if flip {
                    routes.reverse();
                }
                let d = doc_with_routes(&routes);
                let c = build_catalog(&[hd(0, "default", &d)], false, true, true);
                assert_eq!(c.resolve_route_kind(0, query), RouteKind::Kind(want), "{label} flip={flip}");
            }
        }

        // Per-host scoping.
        let doc_a = doc_with_routes(&[("demo:shout", VerbKind::Function)]);
        let doc_b = doc_with_routes(&[("demo:shout", VerbKind::Action)]);
        let multi = build_catalog(&[hd(0, "alpha", &doc_a), hd(1, "beta", &doc_b)], true, true, true);
        assert_eq!(multi.resolve_route_kind(0, "demo:shout"), RouteKind::Kind(VerbKind::Function));
        assert_eq!(multi.resolve_route_kind(1, "demo:shout"), RouteKind::Kind(VerbKind::Action));
        assert_eq!(multi.resolve_route_kind(7, "demo:shout"), RouteKind::NoMatch);

        // Bare `{}` is a literal, not a placeholder.
        assert!(!route_matches_template("demo/x:go", "demo/{}:go"));
        assert!(route_matches_template("demo/{}:go", "demo/{}:go"));
    }

    const VICTIM: &str = "team.x/y:run";
    const SQUATTER: &str = "team-x/y:run";
    const SHARED_BASE: &str = "team-x_y__run";
    const VICTIM_CONTESTED: &str = "team-x_y__run_99d9192ccf366d42";

    #[test]
    fn name_collision_squatting_reserved_and_multi_host_suffixes() {
        // Colliding route never takes over another's held name; both get 16-hex SHA-256 suffix.
        let before = name_to_route(&catalog_of(&[VICTIM]));
        assert_eq!(before.get(SHARED_BASE).map(String::as_str), Some(VICTIM));
        let after = name_to_route(&catalog_of(&[VICTIM, SQUATTER]));
        assert!(!after.contains_key(SHARED_BASE));
        assert_no_name_moves(&before, &after);
        assert_eq!(after.get(VICTIM_CONTESTED).map(String::as_str), Some(VICTIM));
        assert_eq!(after.get("team-x_y__run_9a6b6cc39d78b367").map(String::as_str), Some(SQUATTER));
        assert_eq!(
            name_to_route(&catalog_of(&["docs:q", SQUATTER, VICTIM])).get(VICTIM_CONTESTED).map(String::as_str),
            Some(VICTIM)
        );

        // Route whose plain name equals a contested name cannot take it over (any order).
        let third = "team-x/y:run_99d9192ccf366d42";
        assert_eq!(tool_name_for_route(third), VICTIM_CONTESTED);
        let after3 = name_to_route(&catalog_of(&[VICTIM, SQUATTER, third]));
        assert_no_name_moves(&after, &after3);
        assert_eq!(after3.get(VICTIM_CONTESTED).map(String::as_str), Some(VICTIM));
        assert_eq!(after3, name_to_route(&catalog_of(&[third, SQUATTER, VICTIM])));

        // Long path trim cannot reach a contested name either.
        let path = "p".repeat(103);
        let (lv, ls, lt) =
            (format!("team.x/{path}:run"), format!("team-x/{path}:run"), format!("team-x/{path}:f3d35c2490179f04"));
        let lv_name = format!("team-x_{path}__f3d35c2490179f04");
        assert_eq!(tool_name_for_route(&lt), lv_name);
        let lb = name_to_route(&catalog_of(&[&lv, &ls]));
        assert_eq!(lb.get(&lv_name), Some(&lv));
        let la = name_to_route(&catalog_of(&[&lv, &ls, &lt]));
        assert_no_name_moves(&lb, &la);
        assert_eq!(la.get(&lv_name), Some(&lv));

        // Plain name ending in _<16hex> is always suffixed.
        for (route, plain, hash) in [
            ("x:0123456789abcdef", "x__0123456789abcdef", "f8295051ef9870d5"),
            ("x/0123456789abcdef", "x_0123456789abcdef", "ed301c0bf14626d7"),
        ] {
            assert_eq!(tool_name_for_route(route), plain);
            let m = name_to_route(&catalog_of(&[route]));
            assert!(!m.contains_key(plain) && m.get(&format!("{plain}_{hash}")).map(String::as_str) == Some(route));
        }

        // Forced hash tie unlists both routes regardless of order.
        let entries = [
            NameEntry { host_name: "default", route: VICTIM, listed: true },
            NameEntry { host_name: "default", route: SQUATTER, listed: true },
            NameEntry { host_name: "default", route: "docs:a", listed: true },
        ];
        let constant = |_: &str, _: Option<&str>| "0123456789abcdef".to_string();
        assert_eq!(assign_names(&entries, false, &constant), vec![None, None, Some("docs__a".into())]);
        let rev = [&entries[2], &entries[1], &entries[0]].map(|e| NameEntry {
            host_name: e.host_name,
            route: e.route,
            listed: e.listed,
        });
        assert_eq!(assign_names(&rev, false, &constant), vec![Some("docs__a".into()), None, None]);

        // Multi-host hash & contested multi-host names.
        assert_eq!(route_hash("route", Some("h")), "e173987e7a8a690f");
        assert_ne!(route_hash("route", Some("h")), route_hash("route", None));
        assert_ne!(route_hash("route", Some("h")), route_hash("route", Some("g")));
        let d1 = doc_with_routes(&[("docs:a", VerbKind::Function)]);
        let m1 = name_to_route(&build_catalog(&[hd(0, "alpha", &d1), hd(1, "beta", &d1)], true, true, true));
        assert!(m1.contains_key("alpha--docs__a") && m1.contains_key("beta--docs__a"));
        let d2 = doc_with_routes(&[("docs:a!b", VerbKind::Function), ("docs:a$b", VerbKind::Function)]);
        let m2 = name_to_route(&build_catalog(&[hd(0, "beta", &d2)], true, true, true));
        assert_eq!(m2.len(), 2);
        assert!(!m2.contains_key("beta--docs__a-b"));
        assert!(m2.keys().all(|n| n.starts_with("beta--docs__a-b_") && hex16_suffix(n).is_some()));

        // Reserved built-in collision is suffixed.
        let res = name_to_route(&catalog_of(&["deploy/verb"]));
        assert!(!res.contains_key("deploy_verb"));
        assert_eq!(res.get("deploy_verb_94015d5863be030b").map(String::as_str), Some("deploy/verb"));

        // Contested long name trims base, never hash.
        let long = "a".repeat(119);
        let (r1, r2) = (format!("{long}!"), format!("{long}$"));
        assert_eq!(tool_name_for_route(&r1).chars().count(), 120);
        let lc = name_to_route(&catalog_of(&[&r1, &r2]));
        assert_eq!(lc.len(), 2);
        for (name, route) in &lc {
            assert_eq!(name.chars().count(), MAX_NAME_LEN);
            let hash = if *route == r1 { "12eadc8bc3a26108" } else { "25aa3c48a67278bf" };
            assert!(name.ends_with(&format!("_{hash}")), "{name}");
        }
    }

    #[test]
    fn discovered_tool_permissive_schema_descriptions_and_annotations() {
        let fn_doc = doc_with_routes(&[("docs:summarize", VerbKind::Function)]);
        let fn_cat = build_catalog(&[hd(0, "default", &fn_doc)], false, true, true);
        let fn_tool = &fn_cat.tools[0];
        assert_eq!(fn_tool.input_schema.get("type"), Some(&Value::String("object".into())));
        assert_eq!(fn_tool.input_schema.get("additionalProperties"), Some(&Value::Bool(true)));
        assert!(fn_tool.output_schema.is_none());
        let desc = fn_tool.description.as_deref().unwrap();
        assert!(desc.contains("function") && desc.contains("docs:summarize") && desc.contains("Pure function"));
        assert!(!desc.contains("on host"));
        let ann = fn_tool.annotations.as_ref().expect("function annotations");
        assert_eq!(
            (ann.read_only_hint, ann.idempotent_hint, ann.destructive_hint, ann.open_world_hint),
            (Some(true), Some(true), None, None)
        );

        let act_doc = doc_with_routes(&[(":bulkImport", VerbKind::Action)]);
        let act_cat = build_catalog(&[hd(0, "default", &act_doc)], false, true, true);
        assert!(!act_cat.tools[0].description.as_deref().unwrap().contains("Pure function"));
        assert!(act_cat.tools[0].annotations.is_none());

        let multi_cat = build_catalog(&[hd(0, "alpha", &fn_doc)], true, true, true);
        assert!(multi_cat.tools[0].description.as_deref().unwrap().contains("on host alpha"));
    }

    #[test]
    fn multi_host_prefixing_and_builtin_host_property() {
        let doc = doc_with_routes(&[("docs:summarize", VerbKind::Function)]);
        let single = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let multi = build_catalog(&[hd(0, "alpha", &doc), hd(1, "beta", &doc)], true, true, true);

        assert!(single.tools.iter().any(|t| t.name == "docs__summarize"));
        let mnames: Vec<&str> = multi.tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(mnames.contains(&"alpha--docs__summarize") && mnames.contains(&"beta--docs__summarize"));

        let builtins = [
            DEPLOY_VERB_TOOL_NAME,
            DELETE_VERB_TOOL_NAME,
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
            CALL_FUNCTION_TOOL_NAME,
            CALL_ACTION_TOOL_NAME,
        ];
        for name in builtins {
            assert_eq!(multi.tools.iter().filter(|t| t.name == name).count(), 1, "{name} once in multi");
            let s_props = find_tool(&single, name).input_schema.get("properties").and_then(Value::as_object).unwrap();
            assert!(!s_props.contains_key("host"), "{name} single-host must omit host");
            let m_tool = find_tool(&multi, name);
            let m_props = m_tool.input_schema.get("properties").and_then(Value::as_object).unwrap();
            let hp = m_props.get("host").unwrap_or_else(|| panic!("{name} multi missing host"));
            assert_eq!(hp.get("enum"), Some(&json!(["alpha", "beta"])), "{name}");
            assert!(hp.get("description").and_then(Value::as_str).unwrap().contains("alpha"), "{name}");
            let req = m_tool.input_schema.get("required").and_then(Value::as_array).unwrap();
            assert!(!req.iter().any(|v| v == "host"), "{name} host is optional");
        }
    }

    #[test]
    fn deploy_and_delete_verb_gating_schemas_annotations_and_descriptions() {
        let empty = doc_with_routes(&[]);
        let off = build_catalog(&[hd(0, "default", &empty)], false, false, true);
        assert!(off.tools.iter().all(|t| t.name != DEPLOY_VERB_TOOL_NAME && t.name != DELETE_VERB_TOOL_NAME));
        assert!(!off.by_name.contains_key(DEPLOY_VERB_TOOL_NAME) && !off.by_name.contains_key(DELETE_VERB_TOOL_NAME));

        let on = build_catalog(&[hd(0, "default", &empty)], false, true, true);
        for name in [DEPLOY_VERB_TOOL_NAME, DELETE_VERB_TOOL_NAME] {
            assert!(!on.by_name.contains_key(name));
            let t = find_tool(&on, name);
            assert_eq!(t.input_schema.get("additionalProperties"), Some(&Value::Bool(false)), "{name}");
            let ann = t.annotations.as_ref().expect("annotations");
            assert_eq!(
                (ann.destructive_hint, ann.idempotent_hint, ann.open_world_hint),
                (Some(true), Some(true), Some(false)),
                "{name}"
            );
        }

        let dep = find_tool(&on, DEPLOY_VERB_TOOL_NAME);
        assert_eq!(dep.input_schema.get("type"), Some(&Value::String("object".into())));
        assert_eq!(dep.input_schema.get("required"), Some(&json!(["object", "verb", "kind", "source"])));
        let props = dep.input_schema.get("properties").and_then(Value::as_object).unwrap();
        for key in ["object", "verb", "kind", "language", "source", "calls", "produces"] {
            assert!(props.contains_key(key) && props[key].get("description").is_some(), "{key}");
        }
        for key in ["input_schema", "output_schema"] {
            assert_eq!(props[key]["type"], json!(["object", "null"]), "{key}");
            assert!(props[key]["description"].is_string(), "{key}");
        }
        let dep_desc = dep.description.as_deref().unwrap();
        assert!(
            dep_desc.contains(guide::GUIDE_URI)
                && dep_desc.contains("UTF-8 string")
                && dep_desc.contains("JSON-stringified")
        );
        let verb_desc = props["verb"]["description"].as_str().unwrap();
        assert!(verb_desc.contains("camelCase") && verb_desc.contains("lowercase") && verb_desc.contains("get"));
        assert!(verb_desc.contains("on*") || verb_desc.to_lowercase().contains("on\""));

        let del = find_tool(&on, DELETE_VERB_TOOL_NAME);
        assert_eq!(del.input_schema.get("required"), Some(&json!(["object", "verb"])));
    }

    #[test]
    fn openapi_schema_enrichment_hit_and_miss() {
        let index = schema_index_with_docs_summarize();
        let hit_doc = doc_with_routes(&[("docs:summarize", VerbKind::Function)]);
        let hit_cat = build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &hit_doc, schemas: Some(&index) }],
            false,
            true,
            true,
        );
        let t = &hit_cat.tools[0];
        assert_eq!(
            t.input_schema.get("properties").and_then(|p| p.get("maxSentences")),
            Some(&json!({"type": "integer"}))
        );
        assert_eq!(
            t.output_schema.as_ref().unwrap().get("properties").and_then(|p| p.get("summary")),
            Some(&json!({"type": "string"}))
        );

        let miss_doc = doc_with_routes(&[("docs:other", VerbKind::Function)]);
        let miss_cat = build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &miss_doc, schemas: Some(&index) }],
            false,
            true,
            true,
        );
        assert_eq!(miss_cat.tools[0].input_schema.get("additionalProperties"), Some(&Value::Bool(true)));
        assert!(miss_cat.tools[0].output_schema.is_none());
    }

    #[test]
    fn data_plane_tools_gating_schemas_annotations_and_descriptions() {
        let empty = doc_with_routes(&[]);
        let all = build_catalog(&[hd(0, "default", &empty)], false, true, true);
        let no_writes = build_catalog(&[hd(0, "default", &empty)], false, true, false);
        let no_deploy = build_catalog(&[hd(0, "default", &empty)], false, false, true);

        let data_tools = [LIST_OBJECTS_TOOL_NAME, GET_OBJECT_TOOL_NAME, PUT_OBJECT_TOOL_NAME, DELETE_OBJECT_TOOL_NAME];
        for name in data_tools {
            assert!(all.tools.iter().any(|t| t.name == name) && !all.by_name.contains_key(name), "{name}");
            assert!(no_deploy.tools.iter().any(|t| t.name == name), "{name} survives allow_deploy=false");
            assert!(find_tool(&all, name).description.as_deref().unwrap().contains(SPEC_URI_BASE), "{name}");
        }
        assert!(no_writes.tools.iter().any(|t| t.name == LIST_OBJECTS_TOOL_NAME));
        assert!(no_writes.tools.iter().any(|t| t.name == GET_OBJECT_TOOL_NAME));
        assert!(no_writes.tools.iter().all(|t| t.name != PUT_OBJECT_TOOL_NAME && t.name != DELETE_OBJECT_TOOL_NAME));

        // Schemas & annotations.
        let list = find_tool(&all, LIST_OBJECTS_TOOL_NAME);
        assert_eq!(list.input_schema.get("additionalProperties"), Some(&Value::Bool(false)));
        assert!(list.input_schema.get("required").and_then(Value::as_array).unwrap().is_empty());
        let lp = list.input_schema.get("properties").and_then(Value::as_object).unwrap();
        for key in ["prefix", "pageSize", "pageToken"] {
            assert!(lp.contains_key(key) && lp[key].get("description").is_some(), "{key}");
        }
        assert_eq!(find_tool(&all, GET_OBJECT_TOOL_NAME).input_schema.get("required"), Some(&json!(["path"])));
        let put = find_tool(&all, PUT_OBJECT_TOOL_NAME);
        assert_eq!(put.input_schema.get("required"), Some(&json!(["path", "value"])));
        assert_eq!(put.input_schema.get("properties").unwrap()["value"]["type"], "object");
        assert!(put.description.as_deref().unwrap().to_lowercase().contains("merge"));
        assert_ne!(put.annotations.as_ref().unwrap().read_only_hint, Some(true));
        let del = find_tool(&all, DELETE_OBJECT_TOOL_NAME);
        assert_eq!(del.input_schema.get("required"), Some(&json!(["path"])));
        assert_eq!(del.annotations.as_ref().unwrap().destructive_hint, Some(true));

        for name in [LIST_OBJECTS_TOOL_NAME, GET_OBJECT_TOOL_NAME] {
            let ann = find_tool(&all, name).annotations.as_ref().unwrap();
            assert_eq!((ann.read_only_hint, ann.idempotent_hint), (Some(true), Some(true)), "{name}");
        }
    }

    #[test]
    fn data_plane_and_call_verb_argument_parsing() {
        let empty = parse_list_objects_args(None).unwrap();
        assert_eq!((empty.prefix, empty.page_size, empty.page_token), (None, None, None));
        let full =
            parse_list_objects_args(args_map(json!({"prefix": "library/book", "pageSize": 5, "pageToken": "tok"})))
                .unwrap();
        assert_eq!(
            (full.prefix.as_deref(), full.page_size, full.page_token.as_deref()),
            (Some("library/book"), Some(5), Some("tok"))
        );

        assert_eq!(
            parse_object_path_args(args_map(json!({})), GET_OBJECT_TOOL_NAME).unwrap_err().code,
            rmcp::model::ErrorCode::INVALID_PARAMS
        );
        assert_eq!(
            parse_object_path_args(args_map(json!({"path": "  "})), GET_OBJECT_TOOL_NAME).unwrap_err().code,
            rmcp::model::ErrorCode::INVALID_PARAMS
        );
        assert_eq!(
            parse_object_path_args(args_map(json!({"path": "library/book/1"})), GET_OBJECT_TOOL_NAME).unwrap().path,
            "library/book/1"
        );

        assert_eq!(
            parse_put_object_args(args_map(json!({"path": "library/book/1"}))).unwrap_err().code,
            rmcp::model::ErrorCode::INVALID_PARAMS
        );
        let put =
            parse_put_object_args(args_map(json!({"path": "library/book/1", "value": {"title": "Dune"}}))).unwrap();
        assert_eq!((put.path.as_str(), &put.value), ("library/book/1", &json!({"title": "Dune"})));

        for tool in ["call_function", "call_action"] {
            assert_eq!(
                parse_call_verb_args(Some(serde_json::Map::new()), tool).unwrap_err().code,
                rmcp::model::ErrorCode::INVALID_PARAMS
            );
            let blank_route = parse_call_verb_args(args_map(json!({"route": "  "})), tool).unwrap_err();
            assert_eq!(blank_route.code, rmcp::model::ErrorCode::INVALID_PARAMS);
            assert!(blank_route.message.contains("route"));
            let inv = parse_call_verb_args(args_map(json!({"route": "demo:shout"})), tool).unwrap();
            assert_eq!((inv.route.as_str(), inv.input.is_none()), ("demo:shout", true));
        }
    }

    #[tokio::test]
    async fn data_plane_host_call_impls() {
        // list_objects: page/token, bridge-side prefix filter, head/tail split, 403 problem.
        let (url, h) = mock_once(
            200,
            "content-type: application/json\r\n",
            br#"{"objects":[{"path":"library/book/1","properties":1}]}"#,
        )
        .await;
        let res = list_objects_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            ListObjectsArgs { page_size: Some(5), page_token: Some("tok".into()), ..Default::default() },
            false,
        )
        .await
        .unwrap();
        let cap = h.await.unwrap();
        assert!(cap.method == "GET" && cap.path.contains("pageSize=5") && cap.path.contains("pageToken=tok"));
        assert_ne!(res.is_error, Some(true));
        assert_eq!(res.structured_content, Some(json!({"objects":[{"path":"library/book/1","properties":1}]})));

        let two_objs: &'static [u8] =
            br#"{"objects":[{"path":"library/book/1","properties":1},{"path":"library/author/1","properties":1}]}"#;
        let (url, _h) = mock_once(200, "content-type: application/json\r\n", two_objs).await;
        let res = list_objects_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            ListObjectsArgs { prefix: Some("library/book".into()), ..Default::default() },
            false,
        )
        .await
        .unwrap();
        assert_eq!(res.structured_content.unwrap()["objects"], json!([{"path":"library/book/1","properties":1}]));

        let (url, h) = mock_once(200, "content-type: application/json\r\n", two_objs).await;
        let res = list_objects_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            ListObjectsArgs { prefix: Some("library/b".into()), ..Default::default() },
            true,
        )
        .await
        .unwrap();
        assert!(h.await.unwrap().path.contains("prefix=library%2F"));
        assert_eq!(res.structured_content.unwrap()["objects"], json!([{"path":"library/book/1","properties":1}]));

        let (url, _h) =
            mock_once(403, "content-type: application/problem+json\r\n", br#"{"status": 403, "detail": "nope"}"#).await;
        assert_eq!(
            list_objects_impl(
                &HostClient::new(&url, None).unwrap().with_bearer(None),
                ListObjectsArgs::default(),
                false
            )
            .await
            .unwrap()
            .is_error,
            Some(true)
        );

        // get_object 200 & 404.
        let (url, h) = mock_once(200, "content-type: application/json\r\n", br#"{"title": "Dune"}"#).await;
        let res = get_object_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            ObjectPathArgs { path: "library/book/1".into() },
        )
        .await
        .unwrap();
        let cap = h.await.unwrap();
        assert_eq!((cap.method.as_str(), cap.path.as_str()), ("GET", "/act/library/book/1"));
        assert_eq!(res.structured_content, Some(json!({"title": "Dune"})));

        let (url, _h) = mock_once(
            404,
            "content-type: application/problem+json\r\n",
            br#"{"status": 404, "detail": "no object data"}"#,
        )
        .await;
        assert_eq!(
            get_object_impl(
                &HostClient::new(&url, None).unwrap().with_bearer(None),
                ObjectPathArgs { path: "library/book/missing".into() }
            )
            .await
            .unwrap()
            .is_error,
            Some(true)
        );

        // put_object 204, 201 create, 403 problem.
        for (status, path, title) in [(204u16, "library/book/1", "Dune"), (201, "library/book/2", "Emma")] {
            let (url, h) = mock_once(status, "", b"").await;
            let res = put_object_impl(
                &HostClient::new(&url, None).unwrap().with_bearer(None),
                PutObjectArgs { path: path.into(), value: json!({"title": title}) },
            )
            .await
            .unwrap();
            let cap = h.await.unwrap();
            assert_eq!((cap.method.as_str(), cap.path.as_str()), ("PUT", format!("/act/{path}").as_str()));
            assert_eq!(serde_json::from_slice::<Value>(&cap.body).unwrap(), json!({"title": title}));
            assert_ne!(res.is_error, Some(true));
            assert_eq!(res.structured_content, Some(json!({"path": path})));
        }
        let (url, _h) = mock_once(
            403,
            "content-type: application/problem+json\r\n",
            br#"{"status": 403, "detail": "not the owner"}"#,
        )
        .await;
        assert_eq!(
            put_object_impl(
                &HostClient::new(&url, None).unwrap().with_bearer(None),
                PutObjectArgs { path: "library/book/1".into(), value: json!({"title": "Dune"}) }
            )
            .await
            .unwrap()
            .is_error,
            Some(true)
        );

        // delete_object 204 & 404.
        let (url, h) = mock_once(204, "", b"").await;
        let res = delete_object_impl(
            &HostClient::new(&url, None).unwrap().with_bearer(None),
            ObjectPathArgs { path: "library/book/1".into() },
        )
        .await
        .unwrap();
        let cap = h.await.unwrap();
        assert_eq!((cap.method.as_str(), cap.path.as_str()), ("DELETE", "/act/library/book/1"));
        assert_ne!(res.is_error, Some(true));
        assert_eq!(res.structured_content, Some(json!({"path": "library/book/1"})));

        let (url, _h) = mock_once(
            404,
            "content-type: application/problem+json\r\n",
            br#"{"status": 404, "detail": "no object data"}"#,
        )
        .await;
        assert_eq!(
            delete_object_impl(
                &HostClient::new(&url, None).unwrap().with_bearer(None),
                ObjectPathArgs { path: "library/book/missing".into() }
            )
            .await
            .unwrap()
            .is_error,
            Some(true)
        );
    }

    #[test]
    fn the_verb_tools_are_reserved_names_and_invoke_verb_is_not() {
        let reserved = reserved_names();
        assert!(reserved.contains("call_function") && reserved.contains("call_action"), "{reserved:?}");
        assert!(!reserved.contains("invoke_verb"), "{reserved:?}");
    }

    #[test]
    fn call_verb_catalog_schema_annotations_and_description() {
        let doc = doc_with_routes(&[]);
        let closed = build_catalog(&[hd(0, "default", &doc)], false, false, false);
        let open = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        for catalog in [&closed, &open] {
            for name in ["call_function", "call_action"] {
                assert!(catalog.tools.iter().any(|t| t.name == name), "{name}");
                assert!(!catalog.by_name.contains_key(name), "{name}");
            }
            assert!(!catalog.tools.iter().any(|t| t.name == "invoke_verb"));
        }

        for (name, members, method) in [
            ("call_function", &["input", "route"][..], "GET"),
            ("call_action", &["idempotency_key", "input", "route"][..], "POST"),
        ] {
            let t = find_tool(&open, name);
            assert_eq!(t.input_schema.get("type"), Some(&Value::String("object".into())), "{name}");
            assert_eq!(t.input_schema.get("additionalProperties"), Some(&Value::Bool(false)), "{name}");
            assert_eq!(t.input_schema.get("required"), Some(&json!(["route"])), "{name}");
            let mut got: Vec<&String> = t.input_schema["properties"].as_object().unwrap().keys().collect();
            got.sort();
            assert_eq!(got, members, "{name}");
            assert_eq!(tool_input(t)["properties"]["input"]["type"], "object", "{name}");
            let d = t.description.as_deref().unwrap();
            assert!(d.contains(method) && d.contains(DEPLOY_VERB_TOOL_NAME) && d.contains("tool list"), "{name}: {d}");
        }
        let f = find_tool(&open, "call_function").annotations.as_ref().expect("call_function is annotated");
        assert_eq!(f.read_only_hint, Some(true));
        if let Some(a) = find_tool(&open, "call_action").annotations.as_ref() {
            assert_ne!(a.read_only_hint, Some(true));
            assert_eq!(a.destructive_hint, None);
        }
    }

    /// The one retry a `409` allows is the host's in-flight answer, so the guidance for a keyed retry names it.
    /// The host never compares a repeat's arguments, so it says a new write needs a new key.
    #[test]
    fn idempotency_key_guidance_names_the_retryable_409() {
        let doc = doc_with_features(&["data-plane"]);
        for tool in [CALL_ACTION_TOOL_NAME, "put_object", "delete_object"] {
            let p = props_of(&doc, tool);
            let d = p["idempotency_key"]["description"].as_str().unwrap();
            assert!(d.contains("request-in-flight") && d.contains("wait at least a second"), "{tool}: {d}");
            assert!(d.contains("conflict") && d.contains("find out what happened"), "{tool}: {d}");
            assert!(
                d.contains("arguments are not compared") && d.contains("new key for each new write"),
                "{tool}: {d}"
            );
        }
    }

    #[test]
    fn templated_route_detection_and_schema_merging() {
        for (route, want) in [
            ("ws/{id}:rowCreate", true),
            ("ws/{id}/tables/{id}:cellSet", true),
            ("ws/m11fixture:rowCreate", false),
            ("demo:shout", false),
            (":bulkImport", false),
            ("demo/{}:go", false),
        ] {
            assert_eq!(route_is_templated(route), want, "{route}");
        }

        // Permissive schema gains required __path; exact route unaffected.
        let tmpl = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let t_tool = &build_catalog(&[hd(0, "default", &tmpl)], false, true, true).tools[0];
        assert_eq!(t_tool.input_schema["properties"][PATH_PARAM_ARG_NAME]["type"], json!("string"));
        assert!(t_tool.input_schema["required"].as_array().unwrap().iter().any(|v| v == PATH_PARAM_ARG_NAME));
        assert_eq!(t_tool.input_schema.get("additionalProperties"), Some(&Value::Bool(true)));

        let exact = doc_with_routes(&[("demo:shout", VerbKind::Function)]);
        let e_tool = &build_catalog(&[hd(0, "default", &exact)], false, true, true).tools[0];
        assert!(e_tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .is_none_or(|p| !p.contains_key(PATH_PARAM_ARG_NAME)));
        assert!(e_tool.input_schema.get("required").is_none());

        // OpenAPI enrichment merges required __path alongside verb's own fields.
        let oa = SchemaIndex::build(&json!({
            "paths": {"/act/ws/{id}:rowCreate": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object", "properties": {"table": {"type": "string"}}, "required": ["table"]
                }}}}
            }}}
        }));
        let enriched = &build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &tmpl, schemas: Some(&oa) }],
            false,
            true,
            true,
        )
        .tools[0];
        assert_eq!(enriched.input_schema["properties"]["table"]["type"], json!("string"));
        assert_eq!(enriched.input_schema["properties"][PATH_PARAM_ARG_NAME]["type"], json!("string"));
        let req: Vec<&str> =
            enriched.input_schema["required"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(req.contains(&"table") && req.contains(&PATH_PARAM_ARG_NAME));

        let mut props = serde_json::Map::new();
        props.insert("table".into(), json!({"type": "string"}));
        let merged = merge_path_param_into_schema(&exact_schema(props, &["table"]), "ws/{id}:rowCreate");
        let req2: Vec<&str> = merged["required"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(req2, vec!["table", PATH_PARAM_ARG_NAME]);
    }

    #[test]
    fn a_ref_body_takes_the_bridges_arguments_like_an_inline_one() {
        let body = json!({
            "type": "object", "required": ["table"], "additionalProperties": false,
            "properties": {"table": {"type": "string"}, "__query": {"type": "string"}, "__path": {"type": "integer"}}
        });
        let catalog = |schema: Value| {
            let index = SchemaIndex::build(&json!({
                "paths": {"/act/ws/{id}:rowCreate": {"post": {
                    "x-restact-verb": {"kind": "action"},
                    "requestBody": {"content": {"application/json": {"schema": schema}}},
                    "responses": {}
                }}},
                "components": {"schemas": {"Row": body.clone(), "Alias": {"$ref": "#/components/schemas/Row"}}}
            }));
            let doc = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
            build_catalog(
                &[HostDiscovery { host: 0, name: "default", doc: &doc, schemas: Some(&index) }],
                false,
                true,
                true,
            )
        };
        let inline = catalog(body.clone());
        let want = tool_input(&inline.tools[0]);
        assert_eq!(want["required"], json!(["table", PATH_PARAM_ARG_NAME]));
        assert_eq!(want["properties"][PATH_PARAM_ARG_NAME]["type"], "string");
        for name in ["Row", "Alias"] {
            let by_ref = catalog(json!({"$ref": format!("#/components/schemas/{name}")}));
            assert_eq!(tool_input(&by_ref.tools[0]), want, "{name}");
            let own_query = |c: &Catalog| c.by_name.values().map(|e| e.own_query).collect::<Vec<_>>();
            assert_eq!(own_query(&by_ref), [true], "{name}: the verb's own __query input is seen");
            assert_eq!(own_query(&by_ref), own_query(&inline));
        }
    }

    #[test]
    fn resolve_templated_route_substitution_and_errors() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.into(), json!("ws/acme"));
        args.insert("table".into(), json!("t1"));
        let (route, rem) = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap();
        assert_eq!(route, "ws/acme:rowCreate");
        let rem = rem.unwrap();
        assert!(!rem.contains_key(PATH_PARAM_ARG_NAME) && rem.get("table") == Some(&json!("t1")));

        let mut rep = serde_json::Map::new();
        rep.insert(PATH_PARAM_ARG_NAME.into(), json!("ws/acme/tables/t2"));
        assert_eq!(
            resolve_templated_route("ws/{id}/tables/{id}:cellSet", Some(rep)).unwrap().0,
            "ws/acme/tables/t2:cellSet"
        );

        let cases: &[(&str, Option<JsonObject>, &[&str])] = &[
            ("no args", None, &["ws/{id}:rowCreate", PATH_PARAM_ARG_NAME]),
            ("missing key", args_map(json!({"table": "t1"})), &["ws/{id}:rowCreate"]),
            ("non-string", args_map(json!({"__path": 42})), &[]),
            ("empty string", args_map(json!({"__path": ""})), &[]),
            (
                "mismatched segments",
                args_map(json!({"__path": "ws/acme/extra"})),
                &["ws/acme/extra", "ws/{id}:rowCreate"],
            ),
        ];
        for (label, input, needles) in cases {
            let err = resolve_templated_route("ws/{id}:rowCreate", input.clone()).expect_err(label);
            assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS, "{label}");
            for n in *needles {
                assert!(err.message.contains(n), "{label}: expected {n:?} in {}", err.message);
            }
        }
    }

    const READ_TOOLS: [&str; 6] =
        ["get_verb", "verb_history", "get_policy", "host_features", "list_registrations", "get_operation"];
    const ADMIN_TOOLS: [&str; 2] = ["set_verb_policy", "set_verb_props"];
    const REGISTRATION_TOOLS: [&str; 3] = ["create_schedule", "create_subscription", "delete_registration"];
    const GATED_ARGS: [&str; 3] = ["runs_as", "invoker", "exec"];

    #[test]
    fn m9_flag_matrix_read_admin_rollback_and_blob_gating() {
        let rich = rich_doc();
        let closed = names(&build_catalog_with_gates(&[hd(0, "default", &rich)], false, &all_closed()));
        for t in READ_TOOLS {
            assert!(closed.iter().any(|n| n == t), "{t} always listed");
        }
        for t in
            ADMIN_TOOLS.iter().chain(REGISTRATION_TOOLS.iter()).chain(["put_blob", "get_blob", "rollback_verb"].iter())
        {
            assert!(!closed.iter().any(|n| n == t), "{t} closed");
        }

        let admin = names(&build_catalog_with_gates(
            &[hd(0, "default", &rich)],
            false,
            &Gates { allow_verb_admin: true, ..all_closed() },
        ));
        for t in ADMIN_TOOLS {
            assert!(admin.iter().any(|n| n == t), "{t}");
        }
        for t in REGISTRATION_TOOLS.iter().chain(["put_blob", "get_blob"].iter()) {
            assert!(!admin.iter().any(|n| n == t), "{t}");
        }

        let deploy_only = names(&build_catalog_with_gates(
            &[hd(0, "default", &rich)],
            false,
            &Gates { allow_deploy: true, ..all_closed() },
        ));
        assert!(deploy_only.iter().any(|n| n == "rollback_verb"));

        // get_blob overwrite follows allow_data_writes.
        for allow_data_writes in [false, true] {
            let cat = build_catalog_with_gates(
                &[hd(0, "default", &rich)],
                false,
                &Gates { allow_data_writes, file_root: true, ..all_closed() },
            );
            let t = find_tool(&cat, "get_blob");
            let listed = t.input_schema["properties"].as_object().is_some_and(|p| p.contains_key("overwrite"));
            let desc = t.description.as_deref().unwrap_or_default();
            assert_eq!(listed, allow_data_writes, "overwrite prop");
            assert_eq!(desc.contains("overwrite"), allow_data_writes, "overwrite desc");
        }

        // Blob tools follow file_root + allow_data_writes + binary-values (single and multi-host).
        let root_only = names(&build_catalog_with_gates(
            &[hd(0, "default", &rich)],
            false,
            &Gates { file_root: true, ..all_closed() },
        ));
        assert!(root_only.iter().any(|n| n == "get_blob") && !root_only.iter().any(|n| n == "put_blob"));
        let writes_only = names(&build_catalog_with_gates(
            &[hd(0, "default", &rich)],
            false,
            &Gates { allow_data_writes: true, ..all_closed() },
        ));
        assert!(!writes_only.iter().any(|n| n == "put_blob" || n == "get_blob"));

        let both = Gates { file_root: true, allow_data_writes: true, ..all_closed() };
        let bare = doc_with_features(&["data-plane", "code-management", "object-query"]);
        let with_bin = build_catalog_with_gates(&[hd(0, "default", &rich)], false, &both);
        assert!(names(&with_bin).iter().any(|n| n == "put_blob") && names(&with_bin).iter().any(|n| n == "get_blob"));
        let no_bin = names(&build_catalog_with_gates(&[hd(0, "default", &bare)], false, &both));
        assert!(!no_bin.iter().any(|n| n == "put_blob" || n == "get_blob"));

        let one_multi = names(&build_catalog_with_gates(&[hd(0, "alpha", &bare), hd(1, "beta", &rich)], true, &both));
        assert!(one_multi.iter().any(|n| n == "put_blob"));
        let none_multi = names(&build_catalog_with_gates(&[hd(0, "alpha", &bare), hd(1, "beta", &bare)], true, &both));
        assert!(!none_multi.iter().any(|n| n == "put_blob" || n == "get_blob"));

        // Blob tool schemas.
        let put_b = find_tool(&with_bin, "put_blob");
        let get_b = find_tool(&with_bin, "get_blob");
        for k in ["path", "file", "content_type"] {
            assert!(
                put_b.input_schema["properties"].get(k).is_some()
                    && put_b.input_schema["required"].as_array().unwrap().iter().any(|v| v == k),
                "put_blob {k}"
            );
        }
        for k in ["path", "file", "overwrite", "inline"] {
            assert!(get_b.input_schema["properties"].get(k).is_some(), "get_blob {k}");
        }
        let get_req: Vec<&str> =
            get_b.input_schema["required"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(
            get_req.contains(&"path")
                && get_req.contains(&"file")
                && !get_req.contains(&"inline")
                && !get_req.contains(&"overwrite")
        );
    }

    #[test]
    fn m9_registration_and_operation_tools_gating_and_schemas() {
        let rich = rich_doc();
        let reg = names(&build_catalog_with_gates(&[hd(0, "default", &rich)], false, &registrations_open()));
        for t in REGISTRATION_TOOLS {
            assert!(reg.iter().any(|n| n == t), "{t}");
        }
        for t in ADMIN_TOOLS.iter().chain(["put_blob", "get_blob"].iter()) {
            assert!(!reg.iter().any(|n| n == t), "{t}");
        }

        let no_feat = names_for(&["data-plane"], &registrations_open());
        for t in
            ["create_schedule", "create_subscription", "list_registrations", "get_operation", "delete_registration"]
        {
            assert!(!no_feat.iter().any(|n| n == t), "{t} without feature");
        }
        let bare_closed = names_for(&["data-plane"], &all_closed());
        for t in ["list_registrations", "get_operation", "delete_registration"] {
            assert!(!bare_closed.iter().any(|n| n == t), "{t}");
        }

        // Per-feature registration listing (and SSE event-subscriptions is NOT verb-subscriptions).
        let all5 = names_for(&["schedules", "verb-subscriptions", "async-operations"], &registrations_open());
        for t in
            ["create_schedule", "create_subscription", "delete_registration", "list_registrations", "get_operation"]
        {
            assert!(all5.iter().any(|n| n == t), "{t}");
        }
        let sched = names_for(&["schedules"], &registrations_open());
        assert!(
            sched.iter().any(|n| n == "create_schedule")
                && !sched.iter().any(|n| n == "create_subscription")
                && sched.iter().any(|n| n == "delete_registration")
                && sched.iter().any(|n| n == "list_registrations")
        );
        let subs = names_for(&["verb-subscriptions"], &registrations_open());
        assert!(subs.iter().any(|n| n == "create_subscription") && !subs.iter().any(|n| n == "create_schedule"));
        assert!(!names_for(&["event-subscriptions"], &registrations_open()).iter().any(|n| n == "create_subscription"));

        let reads = names_for(&["schedules", "async-operations"], &all_closed());
        assert!(reads.iter().any(|n| n == "list_registrations") && reads.iter().any(|n| n == "get_operation"));
        assert!(!names_for(&["schedules"], &all_closed()).iter().any(|n| n == "get_operation"));

        // Registration & operation schemas + get_operation description.
        let cat = build_catalog_with_gates(&[hd(0, "default", &rich)], false, &registrations_open());
        let sched_t = find_tool(&cat, "create_schedule");
        assert!(
            sched_t.input_schema["properties"].get("target").is_some()
                && sched_t.input_schema["properties"].get("intervalSeconds").is_some()
        );
        assert_eq!(sched_t.input_schema["required"], json!(["target", "intervalSeconds"]));
        let sub_t = find_tool(&cat, "create_subscription");
        for k in ["topic", "target", "event"] {
            assert!(sub_t.input_schema["properties"].get(k).is_some(), "{k}");
        }
        let sub_req: Vec<&str> =
            sub_t.input_schema["required"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(sub_req.contains(&"topic") && sub_req.contains(&"target") && !sub_req.contains(&"event"));
        let del_t = find_tool(&cat, "delete_registration");
        assert!(
            del_t.input_schema["properties"].get("id").is_some()
                && del_t.input_schema["properties"].get("kind").is_some()
        );
        assert_eq!(del_t.input_schema["required"], json!(["id", "kind"]));
        let op_t = find_tool(&cat, "get_operation");
        assert_eq!(op_t.input_schema["required"], json!(["name"]));
        assert!(op_t.input_schema["properties"].get("id").is_none());
        let op_d = op_t.description.as_deref().unwrap_or_default();
        assert!(!op_d.contains("callId") && !op_d.contains("statusUrl") && op_d.contains("name"), "{op_d}");
    }

    #[test]
    fn m9_deploy_verb_options_and_verb_admin_schemas() {
        let rich = rich_doc();
        let dep_only =
            build_catalog_with_gates(&[hd(0, "default", &rich)], false, &Gates { allow_deploy: true, ..all_closed() });
        let props = deploy_properties(&dep_only);
        for key in GATED_ARGS {
            assert!(!props.contains_key(key), "'{key}' leaked");
        }
        for key in ["object", "verb", "kind", "source", "description", "if_match"] {
            assert!(props.contains_key(key), "{key}");
        }
        for key in ["fuel", "mem_mb", "wall_ms"] {
            assert_eq!(props[key]["type"], "integer", "{key}");
            assert_eq!(props[key]["minimum"], 1, "{key}: the host refuses 0");
        }
        for key in ["compose", "object_data"] {
            assert_eq!(props[key]["enum"], json!(["deny"]), "{key}");
        }
        for key in ["event", "llm", "webhook"] {
            assert_eq!(props[key]["enum"], json!(["allow", "deny"]), "{key}");
        }
        assert_eq!(props["requires"]["type"], "array");
        assert_eq!(props["requires"]["items"]["type"], "string");
        let im_desc = props["if_match"]["description"].as_str().unwrap();
        let im_low = im_desc.to_lowercase();
        assert!(
            im_low.contains("redeploy")
                && im_low.contains("only")
                && (im_low.contains("new route") || im_low.contains("new verb"))
        );
        assert!(
            !im_desc.contains("If-Match: the redeploy")
                && !im_low.contains("if-match: the ")
                && im_desc.trim_start().starts_with(|c: char| c.is_uppercase())
        );

        let open = build_catalog_with_gates(&[hd(0, "default", &rich)], false, &all_open());
        let oprops = deploy_properties(&open);
        for key in GATED_ARGS {
            assert!(oprops.contains_key(key), "{key}");
        }
        assert_eq!(
            find_tool(&open, DEPLOY_VERB_TOOL_NAME).input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        assert_eq!(oprops["runs_as"]["enum"], json!(["owner", "caller"]));
        assert_eq!(oprops["invoker"]["type"], "boolean");
        assert_eq!(oprops["exec"]["enum"], json!(["public", "owner"]));
        let ra = oprops["runs_as"]["description"].as_str().unwrap().to_lowercase();
        assert!(ra.contains("llm") && ra.contains("spend"), "{ra}");

        // Verb admin & policy schemas.
        let (k, r, p) = schema_of("get_verb");
        assert_eq!(
            (k, r, p["source"]["type"].clone()),
            (strings(&["object", "source", "verb"]), strings(&["object", "verb"]), json!("boolean"))
        );
        let (k, r, _) = schema_of("verb_history");
        assert_eq!((k, r), (strings(&["object", "verb"]), strings(&["object", "verb"])));
        let (k, r, p) = schema_of("rollback_verb");
        assert_eq!(
            (k, r),
            (
                strings(&["object", "sha256", "sourceMediaType", "sourceSha256", "verb"]),
                strings(&["object", "sha256", "verb"])
            )
        );
        for f in ["sha256", "sourceSha256", "sourceMediaType"] {
            assert_eq!(p[f]["type"], "string", "{f}");
        }

        let (k, r, p) = schema_of("set_verb_policy");
        assert_eq!(
            (k, r, p["policy"]["type"].clone()),
            (strings(&["object", "policy", "verb"]), strings(&["object", "policy", "verb"]), json!("object"))
        );
        assert!(find_tool(&open, "set_verb_policy")
            .description
            .as_deref()
            .unwrap()
            .to_lowercase()
            .contains("keeps its current value"));
        let pp = p["policy"]["properties"].as_object().unwrap();
        for a in ["read", "execute", "write"] {
            assert!(pp.contains_key(a), "{a}");
        }

        let (k, r, p) = schema_of("set_verb_props");
        assert_eq!(
            (k, r, p["dataProperties"]["type"].clone()),
            (
                strings(&["dataProperties", "object", "verb"]),
                strings(&["dataProperties", "object", "verb"]),
                json!("array")
            )
        );
        let item = &p["dataProperties"]["items"];
        assert_eq!(item["additionalProperties"], false);
        let mut members: Vec<&str> = item["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["acl", "default", "final", "inherit", "name", "scope", "type"]);
        assert_eq!(item["properties"]["acl"]["additionalProperties"], false);
        assert!(item["properties"]["default"].get("type").is_none());

        let (k, r, p) = schema_of("get_policy");
        assert_eq!((k, r, p["raw"]["type"].clone()), (strings(&["path", "raw"]), strings(&["path"]), json!("boolean")));

        // if_match offered only where host enforces it.
        let has_im = |name: &str| {
            find_tool(&open, name).input_schema["properties"].as_object().is_some_and(|m| m.contains_key("if_match"))
        };
        for name in ["put_object", "delete_object", "deploy_verb"] {
            assert!(has_im(name), "{name}");
        }
        for name in [
            "delete_verb",
            "rollback_verb",
            "set_verb_policy",
            "set_verb_props",
            "get_object",
            "list_objects",
            "call_function",
            "call_action",
            "get_verb",
            "verb_history",
            "get_policy",
        ] {
            assert!(!has_im(name), "{name}");
        }
    }

    #[test]
    fn object_writes_offer_an_idempotency_key_and_say_when_the_host_honours_it() {
        // Not gated on a token: a host that ignores the key does not deduplicate, so a bare data plane offers it too.
        let doc = doc_with_features(&["data-plane"]);
        for tool in ["put_object", "delete_object"] {
            let p = props_of(&doc, tool);
            let key = p.get("idempotency_key").unwrap_or_else(|| panic!("{tool}: no idempotency_key"));
            assert_eq!(key["type"], "string", "{tool}");
            let d = key["description"].as_str().unwrap().to_lowercase();
            assert!(d.contains("idempotency-key") && d.contains("accessor"), "{tool}: {d}");
            assert!(d.contains("plain") && d.contains("ignore"), "{tool}: {d}");
        }
        assert!(!props_of(&doc, "get_object").contains_key("idempotency_key"));
        assert!(!props_of(&doc, "list_objects").contains_key("idempotency_key"));
        assert!(!props_of(&doc, "call_function").contains_key("idempotency_key"));
        let admin = build_catalog_with_gates(&[hd(0, "default", &conditional_doc())], false, &all_open());
        for tool in ["deploy_verb", "delete_verb", "rollback_verb", "set_verb_policy", "set_verb_props"] {
            let p = find_tool(&admin, tool).input_schema["properties"].as_object().unwrap();
            assert!(!p.contains_key("idempotency_key"), "{tool}");
        }
    }

    #[test]
    fn put_object_offers_if_none_match_only_under_conditional_requests() {
        let with = doc_with_features(&["data-plane", "conditional-requests"]);
        let p = props_of(&with, "put_object");
        let inm = p.get("if_none_match").expect("if_none_match under the token");
        assert_eq!(inm["enum"], json!(["*"]));
        let d = inm["description"].as_str().unwrap();
        assert!(d.contains("`conditional-requests`") && d.to_lowercase().contains("create"), "{d}");
        assert!(!props_of(&with, "delete_object").contains_key("if_none_match"));

        for features in [&["data-plane"][..], &["data-plane", VERB_COND][..]] {
            let without = doc_with_features(features);
            assert!(!props_of(&without, "put_object").contains_key("if_none_match"), "{features:?}");
        }

        let bare = doc_with_features(&["data-plane"]);
        let multi = build_catalog_with_gates(&[hd(0, "a", &bare), hd(1, "b", &with)], true, &all_open());
        let p = find_tool(&multi, "put_object").input_schema["properties"].as_object().unwrap();
        assert!(p.contains_key("if_none_match"), "some host honours it");
    }

    #[test]
    fn verb_conditional_requests_schema_and_descriptions() {
        let with = conditional_doc();
        let without = rich_doc();

        for (tool, facet) in [
            ("delete_verb", "code"),
            ("rollback_verb", "code"),
            ("set_verb_policy", "policy"),
            ("set_verb_props", "props"),
        ] {
            let d = props_of(&with, tool)["if_match"]["description"].as_str().unwrap().to_string();
            assert!(
                d.contains(VERB_COND) && d.contains("get_verb") && d.contains(&format!("etags.{facet}")),
                "{tool}: {d}"
            );
            assert!(!props_of(&without, tool).contains_key("if_match"), "{tool} absent without token");
        }
        let rb_d = props_of(&with, "rollback_verb")["if_match"]["description"].as_str().unwrap().to_lowercase();
        assert!(rb_d.contains("head") || rb_d.contains("current"), "{rb_d}");

        let dep_p = props_of(&with, "deploy_verb");
        let inm = dep_p.get("if_none_match").expect("if_none_match under token");
        assert_eq!(inm["enum"], json!(["*"]));
        let inm_d = inm["description"].as_str().unwrap();
        assert!(inm_d.contains(VERB_COND) && inm_d.to_lowercase().contains("create"), "{inm_d}");
        assert!(!props_of(&without, "deploy_verb").contains_key("if_none_match"));

        let dim = dep_p["if_match"]["description"].as_str().unwrap();
        assert!(
            dim.contains("PUT")
                && dim.contains(VERB_COND)
                && dim.contains("refuses If-Match")
                && !dim.contains("ignores")
                && dim.contains("get_verb")
                && dim.contains("etags.code"),
            "{dim}"
        );

        let cat = build_catalog_with_gates(&[hd(0, "default", &with)], false, &all_open());
        let gv_d = find_tool(&cat, "get_verb").description.as_deref().unwrap();
        assert!(gv_d.contains("etags") && gv_d.contains(VERB_COND) && gv_d.contains("if_match"), "{gv_d}");

        let multi = build_catalog_with_gates(&[hd(0, "a", &without), hd(1, "b", &with)], true, &all_open());
        for tool in ["delete_verb", "rollback_verb", "set_verb_policy", "set_verb_props"] {
            assert!(
                find_tool(&multi, tool).input_schema["properties"]
                    .as_object()
                    .is_some_and(|p| p.contains_key("if_match")),
                "{tool}"
            );
        }
    }

    #[test]
    fn get_access_is_listed_only_with_the_token_and_takes_one_path() {
        for gates in [all_closed(), all_open()] {
            assert!(names_for(&["data-plane", "object-access-read"], &gates).iter().any(|n| n == "get_access"));
            for absent in [vec!["data-plane"], vec!["data-plane", "object-provenance", "object-policy-read"], vec![]] {
                assert!(!names_for(&absent, &gates).iter().any(|n| n == "get_access"), "{absent:?}");
            }
        }
        let doc = doc_with_features(&["data-plane", "object-access-read"]);
        let single = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_closed());
        let t = find_tool(&single, "get_access");
        assert_eq!(t.input_schema.get("additionalProperties"), Some(&Value::Bool(false)));
        let props = t.input_schema["properties"].as_object().unwrap();
        assert_eq!(props.keys().map(String::as_str).collect::<Vec<_>>(), vec!["path"]);
        assert_eq!((&props["path"]["type"], &t.input_schema["required"]), (&json!("string"), &json!(["path"])));
        let ann = t.annotations.as_ref().unwrap();
        assert_eq!((ann.read_only_hint, ann.idempotent_hint), (Some(true), Some(true)));
        assert!(t.description.as_deref().unwrap().contains("meta=access"), "{:?}", t.description);

        let multi = build_catalog_with_gates(&[hd(0, "alpha", &doc), hd(1, "beta", &doc)], true, &all_closed());
        assert!(find_tool(&multi, "get_access").input_schema["properties"].as_object().unwrap().contains_key("host"));
    }

    #[test]
    fn get_provenance_and_delegation_stamp_descriptions() {
        for gates in [all_closed(), all_open()] {
            assert!(names_for(&["data-plane", "object-provenance"], &gates).iter().any(|n| n == "get_provenance"));
            for absent in [vec!["data-plane"], vec!["data-plane", "delegated-tokens"], vec![]] {
                assert!(!names_for(&absent, &gates).iter().any(|n| n == "get_provenance"), "{absent:?}");
            }
        }
        let doc = doc_with_features(&["data-plane", "object-provenance"]);
        let single = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_closed());
        let t = find_tool(&single, "get_provenance");
        assert_eq!(t.input_schema.get("additionalProperties"), Some(&Value::Bool(false)));
        let props = t.input_schema["properties"].as_object().unwrap();
        assert_eq!(props.keys().map(String::as_str).collect::<Vec<_>>(), vec!["path"]);
        assert_eq!((&props["path"]["type"], &t.input_schema["required"]), (&json!("string"), &json!(["path"])));
        let ann = t.annotations.as_ref().unwrap();
        assert_eq!((ann.read_only_hint, ann.idempotent_hint), (Some(true), Some(true)));
        let d = t.description.as_deref().unwrap();
        assert!(
            d.contains("meta=provenance")
                && d.contains("created")
                && d.contains("updated")
                && d.contains("actor")
                && d.contains("either may carry `actor`"),
            "{d}"
        );

        let multi = build_catalog_with_gates(&[hd(0, "alpha", &doc), hd(1, "beta", &doc)], true, &all_closed());
        assert!(find_tool(&multi, "get_provenance").input_schema["properties"]
            .as_object()
            .unwrap()
            .contains_key("host"));

        let open = build_catalog_with_gates(&[hd(0, "default", &rich_doc())], false, &all_open());
        for (tool, field) in [("get_verb", "boundVia"), ("verb_history", "deployedVia")] {
            let td = find_tool(&open, tool).description.as_deref().unwrap();
            assert!(td.contains(field), "{tool} must name {field}: {td}");
            assert!(td.contains("the actor id (the delegated session that acted; never a grant id)"), "{tool}: {td}");
            assert!(!td.contains("acting session's subject"), "{tool}: {td}");
        }
    }

    const URI: &str = "http://127.0.0.1:8080/act/art/x";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\xfe";

    fn b64(bytes: &[u8]) -> String {
        restact::cmdargs::base64_encode(bytes)
    }

    fn only_text(r: &CallToolResult) -> &str {
        assert_eq!(r.content.len(), 1, "{r:?}");
        &r.content[0].as_text().expect("a text block").text
    }

    fn assert_blob(r: &CallToolResult, bytes: &[u8], mime: &str) {
        assert_eq!(r.content.len(), 1, "{r:?}");
        assert_eq!(r.structured_content, None);
        match &r.content[0].as_resource().expect("resource").resource {
            rmcp::model::ResourceContents::BlobResourceContents { uri, mime_type, blob, .. } => {
                assert_eq!((uri.as_str(), mime_type.as_deref(), blob.as_str()), (URI, Some(mime), b64(bytes).as_str()));
            }
            other => panic!("expected blob, got {other:?}"),
        }
    }

    #[test]
    fn body_result_json_success_and_output_schema_enforcement() {
        // json_success_result: minified text plus the same value as structured content.
        let body = json!({"a": 1, "nested": {"b": [1, 2, 3]}});
        let jr = json_success_result(body.clone());
        assert_eq!(only_text(&jr), body.to_string());
        assert!(!only_text(&jr).contains('\n') && jr.structured_content == Some(body));
        for non_obj in [json!("hi"), json!([1]), json!(3), json!(null), json!(true)] {
            let r = json_success_result(non_obj.clone());
            assert_eq!((&r.structured_content, only_text(&r)), (&Some(non_obj.clone()), non_obj.to_string().as_str()));
        }

        // Image (case-insensitive & drops params), audio, binary blob.
        for ct in ["image/png", "Image/PNG; x=1"] {
            let r = body_result(PNG, Some(ct), URI);
            let img = r.content[0].as_image().expect("image");
            assert_eq!(
                (img.mime_type.as_str(), img.data.as_str(), &r.structured_content, r.is_error),
                ("image/png", b64(PNG).as_str(), &None, Some(false))
            );
        }
        let ar = body_result(b"RIFF\xff\xfe", Some("audio/wav"), URI);
        let a = ar.content[0].as_audio().expect("audio");
        assert_eq!((a.mime_type.as_str(), a.data.as_str()), ("audio/wav", b64(b"RIFF\xff\xfe").as_str()));
        assert_blob(
            &body_result(b"%PDF-1.7\xff\xfe", Some("application/pdf; v=1"), URI),
            b"%PDF-1.7\xff\xfe",
            "application/pdf; v=1",
        );

        // Text verbatim & invalid UTF-8 declared text -> blob.
        let t1 = body_result(b"42", Some("text/plain"), URI);
        assert_eq!((only_text(&t1), &t1.structured_content), ("42", &None));
        let t2 = body_result(b"  {\"a\": 1}\n", Some("text/plain; charset=utf-8"), URI);
        assert_eq!((only_text(&t2), &t2.structured_content), ("  {\"a\": 1}\n", &None));
        assert_blob(
            &body_result(b"caf\xe9", Some("text/plain; charset=utf-8"), URI),
            b"caf\xe9",
            "text/plain; charset=utf-8",
        );

        // Every textual application type is text, never JSON; not UTF-8, or off the list, is a blob.
        for ct in [
            "application/xml",
            "application/atom+xml",
            "application/javascript",
            "application/ecmascript",
            "application/x-www-form-urlencoded",
            "application/yaml",
            "Application/X-YAML; charset=utf-8",
            "application/openapi+yaml",
            "application/toml",
            "application/sql",
            "application/graphql",
            "application/x-ndjson",
            "application/ndjson",
            "application/jsonl",
        ] {
            let r = body_result(b"1", Some(ct), URI);
            assert!(r.content[0].as_text().is_some(), "{ct}: {r:?}");
            assert_eq!((only_text(&r), &r.structured_content), ("1", &None), "{ct}");
            assert_blob(&body_result(b"\xff\xfe", Some(ct), URI), b"\xff\xfe", ct);
        }
        assert_blob(&body_result(b"1", Some("application/zip"), URI), b"1", "application/zip");

        // JSON object, non-object JSON, duplicate keys, unparseable JSON.
        for ct in ["application/json", "Text/JSON; x=1", "application/problem+json; charset=utf-8"] {
            let r = body_result(b"{ \"a\" : 1 }", Some(ct), URI);
            assert_eq!((only_text(&r), &r.structured_content), ("{ \"a\" : 1 }", &Some(json!({"a": 1}))), "{ct}");
        }
        for text in ["[1]", " \"hi\"", "3", "true", "null"] {
            let r = body_result(text.as_bytes(), Some("application/json"), URI);
            assert_eq!((only_text(&r), &r.structured_content), (text, &serde_json::from_str(text).ok()), "{text}");
        }
        let bad_j = body_result(b"{not json", Some("application/json"), URI);
        assert_eq!((only_text(&bad_j), &bad_j.structured_content), ("{not json", &None));
        assert_blob(&body_result(b"\xff\xfe", Some("application/json"), URI), b"\xff\xfe", "application/json");
        for ct in [Some("application/json"), None] {
            for dup in [r#"{"a":1,"a":2}"#, r#"{"x":{"a":1,"a":2}}"#, r#"[{"a":1,"a":2}]"#] {
                let r = body_result(dup.as_bytes(), ct, URI);
                assert_eq!((only_text(&r), &r.structured_content), (dup, &None), "{ct:?} {dup}");
            }
        }

        // An undeclared type is never JSON, and nothing wraps in $raw.
        for ct in [None, Some("application/octet-stream"), Some("Application/Octet-Stream; x=1"), Some("")] {
            let rj = body_result(br#"{"a":"\u0062ad"}"#, ct, URI);
            assert_eq!((only_text(&rj), &rj.structured_content), (r#"{"a":"\u0062ad"}"#, &None), "{ct:?}");
            let rt = body_result(b"hello", ct, URI);
            assert_eq!((only_text(&rt), &rt.structured_content), ("hello", &None));
            assert_blob(&body_result(PNG, ct, URI), PNG, "application/octet-stream");
        }
        for (bytes, ct) in [(&b"plain"[..], None), (PNG, Some("image/png")), (&b"x"[..], Some("text/plain"))] {
            assert!(!format!("{:?}", body_result(bytes, ct, URI)).contains("$raw"));
        }

        // object_output_result & declared_output_schema flag.
        for text in ["\"hi\"", "[1]", "null", r#"{"a":1,"a":2}"#, r#"{"x":{"a":1,"a":2}}"#] {
            let r = object_output_result(text.as_bytes(), Some("application/json"), "demo:x");
            assert_eq!((r.is_error, r.structured_content), (Some(true), None), "{text}");
            assert!(r.content[0].as_text().unwrap().text.contains("outputSchema"));
            assert_eq!(r.content[1].as_text().unwrap().text, text);
        }
        let rp = object_output_result(b"plain", Some("text/plain"), "demo:x");
        assert_eq!((rp.is_error, rp.content[1].as_text().unwrap().text.as_str()), (Some(true), "plain"));
        let rb = object_output_result(PNG, Some("image/png"), "demo:x");
        assert_eq!(rb.content[1].as_text().unwrap().text, format!("{} bytes of image/png", PNG.len()));
        for ct in [None, Some("application/octet-stream")] {
            let r = object_output_result(br#"{"a":1}"#, ct, "demo:x");
            assert_eq!((r.is_error, &r.structured_content), (Some(true), &None), "{ct:?}");
            assert_eq!(r.content[1].as_text().unwrap().text, r#"{"a":1}"#, "{ct:?}");
        }
        let rraw = object_output_result(br#"{"$raw": "x"}"#, Some("application/json"), "demo:x");
        assert_ne!(rraw.is_error, Some(true));
        assert_eq!(rraw.structured_content, Some(json!({"$raw": "x"})));
        let rok = object_output_result(b"{ \"a\": 1 }", Some("application/json"), "demo:x");
        assert_eq!(
            (rok.is_error, &rok.structured_content, only_text(&rok)),
            (Some(false), &Some(json!({"a": 1})), "{ \"a\": 1 }")
        );

        let dec = doc_with_declared("demo:d", None, Some(json!({"type": "object"})));
        assert!(build_catalog(&[hd(0, "default", &dec)], false, true, true).by_name["demo__d"].declared_output_schema);
        let pln = doc_with_declared("demo:p", None, None);
        assert!(!build_catalog(&[hd(0, "default", &pln)], false, true, true).by_name["demo__p"].declared_output_schema);
        let idx = schema_index_with_docs_summarize();
        let oa = doc_with_declared("docs:summarize", None, None);
        let ocat = build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &oa, schemas: Some(&idx) }],
            false,
            true,
            true,
        );
        assert!(ocat.tools[0].output_schema.is_some() && !ocat.by_name["docs__summarize"].declared_output_schema);
        let non_obj = doc_with_declared("demo:s", None, Some(json!({"type": "string"})));
        assert!(
            !build_catalog(&[hd(0, "default", &non_obj)], false, true, true).by_name["demo__s"].declared_output_schema
        );
    }

    #[test]
    fn declared_schemas_wrapping_relocation_and_precedence() {
        // Object-rooted verbatim & keeps refs; undeclared stays permissive.
        let obj_s = json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]});
        let c = build_catalog(
            &[hd(0, "default", &doc_with_declared("demo:find", Some(obj_s.clone()), None))],
            false,
            true,
            true,
        );
        assert_eq!((tool_input(find_tool(&c, "demo__find")), c.by_name["demo__find"].wrapped_input), (obj_s, false));

        let ref_obj =
            json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/A"}}, "$defs": {"A": {"type": "string"}}});
        let c = build_catalog(
            &[hd(0, "default", &doc_with_declared("demo:keep", Some(ref_obj.clone()), None))],
            false,
            true,
            true,
        );
        assert_eq!(tool_input(find_tool(&c, "demo__keep")), ref_obj);

        let c = build_catalog(&[hd(0, "default", &doc_with_declared("demo:plain", None, None))], false, true, true);
        assert_eq!(tool_input(&c.tools[0]), json!({"type": "object", "additionalProperties": true}));
        assert!(c.tools[0].output_schema.is_none() && !c.by_name["demo__plain"].wrapped_input);

        // Non-object roots wrapped under {input}; $schema dropped; pointer & root # refs relocated.
        let str_c = build_catalog(
            &[hd(0, "default", &doc_with_declared("demo:echo", Some(json!({"type": "string"})), None))],
            false,
            true,
            true,
        );
        assert_eq!(
            tool_input(find_tool(&str_c, "demo__echo")),
            json!({"type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"], "additionalProperties": false})
        );
        assert!(str_c.by_name["demo__echo"].wrapped_input);

        for (i, schema) in
            [json!(true), json!({"type": ["object", "null"]}), json!({"properties": {"a": {"type": "string"}}})]
                .into_iter()
                .enumerate()
        {
            let route = format!("demo:w{i}");
            let name = format!("demo__w{i}");
            let cat = build_catalog(
                &[hd(0, "default", &doc_with_declared(&route, Some(schema.clone()), None))],
                false,
                true,
                true,
            );
            assert_eq!(tool_input(find_tool(&cat, &name))["properties"]["input"], schema, "{schema}");
            assert_eq!(tool_input(find_tool(&cat, &name))["required"], json!(["input"]));
            assert!(cat.by_name[&name].wrapped_input);
        }
        assert_eq!(
            wrap_input_schema(&json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "string"}))
                ["properties"]["input"],
            json!({"type": "string"})
        );

        let arr_ref = json!({"type": "array", "items": {"$ref": "#/$defs/I"}, "$defs": {"I": {"type": "object", "properties": {"n": {"$ref": "#/$defs/N"}}}, "N": {"type": "integer"}}});
        let mc =
            build_catalog(&[hd(0, "default", &doc_with_declared("demo:many", Some(arr_ref), None))], false, true, true);
        let mi = &tool_input(find_tool(&mc, "demo__many"))["properties"]["input"];
        assert_eq!(mi["items"]["$ref"], "#/properties/input/$defs/I");
        assert_eq!(mi["$defs"]["I"]["properties"]["n"]["$ref"], "#/properties/input/$defs/N");
        assert_eq!(mi["$defs"]["N"], json!({"type": "integer"}));

        let rec_c = build_catalog(
            &[hd(
                0,
                "default",
                &doc_with_declared("demo:rec", Some(json!({"type": ["array", "null"], "items": {"$ref": "#"}})), None),
            )],
            false,
            true,
            true,
        );
        assert_eq!(
            tool_input(find_tool(&rec_c, "demo__rec"))["properties"]["input"]["items"]["$ref"],
            "#/properties/input"
        );

        // relocate_refs keyword coverage.
        let r = || json!({"$ref": "#/x"});
        let want = || json!({"$ref": "#/p/x"});
        for k in [
            "items",
            "contains",
            "additionalProperties",
            "propertyNames",
            "if",
            "then",
            "else",
            "not",
            "unevaluatedItems",
            "unevaluatedProperties",
            "contentSchema",
        ] {
            assert_eq!(relocate_refs(&json!({ k: r() }), "/p"), json!({ k: want() }), "{k}");
        }
        for k in ["$defs", "properties", "patternProperties", "dependentSchemas"] {
            assert_eq!(relocate_refs(&json!({ k: {"a": r()} }), "/p"), json!({ k: {"a": want()} }), "{k}");
        }
        for k in ["prefixItems", "allOf", "anyOf", "oneOf"] {
            assert_eq!(relocate_refs(&json!({ k: [r()] }), "/p"), json!({ k: [want()] }), "{k}");
        }
        assert_eq!(relocate_refs(&json!({"$ref": "#"}), "/p"), json!({"$ref": "#/p"}));
        let data = json!({"const": r(), "enum": [r()], "default": r(), "examples": [r()], "x-a": r(), "$ref": "#anchor", "properties": {"$ref": "http://e/x"}});
        assert_eq!(relocate_refs(&data, "/p"), data);

        // Templated route with wrapped schema carries both input and __path.
        let tc = build_catalog(
            &[hd(0, "default", &doc_with_declared("ws/{id}:echo", Some(json!({"type": "string"})), None))],
            false,
            true,
            true,
        );
        let ts = tool_input(tc.tools.iter().find(|t| t.name.ends_with("echo")).unwrap());
        let treq: Vec<&str> = ts["required"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(
            ts["properties"].get("input").is_some()
                && ts["properties"].get("__path").is_some()
                && treq.contains(&"input")
                && treq.contains(&"__path")
        );

        // Precedence over OpenAPI (both halves, per half, object output, non-object output blocks OpenAPI fallback).
        let idx = schema_index_with_docs_summarize();
        let dec_in = json!({"type": "object", "properties": {"topic": {"type": "string"}}});
        let dec_out = json!({"type": "object", "properties": {"words": {"type": "integer"}}});
        let d_both = doc_with_declared("docs:summarize", Some(dec_in.clone()), Some(dec_out.clone()));
        let t_both = &build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &d_both, schemas: Some(&idx) }],
            false,
            true,
            true,
        )
        .tools[0];
        assert_eq!(tool_input(t_both), dec_in);
        assert_eq!(Value::Object((**t_both.output_schema.as_ref().unwrap()).clone()), dec_out);

        let d_half = doc_with_declared("docs:summarize", Some(dec_in.clone()), None);
        let t_half = &build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &d_half, schemas: Some(&idx) }],
            false,
            true,
            true,
        )
        .tools[0];
        assert_eq!(tool_input(t_half), dec_in);
        assert!(t_half.output_schema.as_ref().unwrap()["properties"].get("summary").is_some());

        let d_out = doc_with_declared("demo:count", None, Some(dec_out.clone()));
        assert_eq!(
            Value::Object(
                (**build_catalog(&[hd(0, "default", &d_out)], false, true, true).tools[0]
                    .output_schema
                    .as_ref()
                    .unwrap())
                .clone()
            ),
            dec_out
        );

        let d_arr =
            doc_with_declared("docs:summarize", None, Some(json!({"type": "array", "items": {"type": "string"}})));
        assert!(build_catalog(
            &[HostDiscovery { host: 0, name: "default", doc: &d_arr, schemas: Some(&idx) }],
            false,
            true,
            true
        )
        .tools[0]
            .output_schema
            .is_none());
    }

    fn http_doc(headers: &[&str], ceiling: Option<&[&str]>, output: Option<Value>) -> DiscoveryDoc {
        let mut go = json!({"name": "go", "kind": "action", "httpVerb": {"requestHeaders": headers, "produces": ["application/json"], "redirects": "none"}});
        if let Some(o) = output {
            go["outputSchema"] = o;
        }
        let mut service = json!({"features": ["verb-http-handler", "verb-schemas"]});
        if let Some(c) = ceiling {
            service["httpVerbs"] = json!({"requestHeaders": c});
        }
        serde_json::from_value(json!({"service": service, "verbs": [{"route": "demo:go", "verb": go}, {"route": "demo:plain", "verb": {"name": "plain", "kind": "action"}}]})).unwrap()
    }

    fn out_schema(t: &rmcp::model::Tool) -> Value {
        Value::Object((**t.output_schema.as_ref().expect("an outputSchema")).clone())
    }

    #[test]
    fn http_verbs_and_webhook_verification_catalog() {
        // HTTP envelope, plain neighbor, description.
        let doc = http_doc(&[], None, None);
        let cat = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let s = out_schema(find_tool(&cat, "demo__go"));
        assert_eq!(
            (&s["type"], &s["required"], &s["properties"]["status"]["type"], &s["properties"]["location"]["type"]),
            (&json!("object"), &json!(["status"]), &json!("integer"), &json!("string"))
        );
        let body = &s["properties"]["body"];
        assert!(body == &json!(true) || body.as_object().is_some_and(|o| !o.contains_key("type")));
        assert!(find_tool(&cat, "demo__plain").output_schema.is_none());
        assert!(find_tool(&cat, "demo__go").description.as_deref().unwrap().contains("structuredContent.body"));

        // Declared output becomes body schema; refs relocated & $schema dropped.
        for declared in [
            json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            json!({"type": "array", "items": {"type": "string"}}),
        ] {
            let c = build_catalog(&[hd(0, "default", &http_doc(&[], None, Some(declared.clone())))], false, true, true);
            let s = out_schema(find_tool(&c, "demo__go"));
            assert_eq!(
                (&s["type"], &s["required"], &s["properties"]["body"]),
                (&json!("object"), &json!(["status"]), &declared)
            );
        }
        let ref_dec = json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": {"x": {"$ref": "#/$defs/x"}}, "$defs": {"x": {"type": "string"}}});
        let rc = build_catalog(&[hd(0, "default", &http_doc(&[], None, Some(ref_dec)))], false, true, true);
        let rs = out_schema(find_tool(&rc, "demo__go"));
        assert_eq!(rs["properties"]["body"]["properties"]["x"]["$ref"], "#/properties/body/$defs/x");
        assert!(rs["properties"]["body"].get("$schema").is_none());

        // Header ceiling annotation.
        let note = "always 501 on this host";
        let out_c = build_catalog(
            &[hd(0, "default", &http_doc(&["accept", "x-tenant"], Some(&["accept"]), None))],
            false,
            true,
            true,
        );
        assert!(find_tool(&out_c, "demo__go").description.as_deref().unwrap().contains(note));
        for (headers, ceiling) in [
            (&["accept"][..], Some(&["accept"][..])),
            (&["Accept"][..], Some(&["accept"][..])),
            (&["x-tenant"][..], None),
            (&[][..], Some(&[][..])),
        ] {
            let c = build_catalog(&[hd(0, "default", &http_doc(headers, ceiling, None))], false, true, true);
            assert!(!find_tool(&c, "demo__go").description.as_deref().unwrap().contains(note), "{headers:?}");
        }

        // deploy_verb HTTP parameters & runs_as admin gating.
        let admin_cat = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        let dt = find_tool(&admin_cat, "deploy_verb");
        let dp = &tool_input(dt)["properties"];
        assert_eq!(
            (&dp["http"]["type"], &dp["redirects"]["enum"], &dp["runs_as"]["enum"]),
            (&json!("boolean"), &json!(["none", "same-origin", "listed-origins"]), &json!(["owner", "caller"]))
        );
        for k in ["request_headers", "http_produces"] {
            assert_eq!((&dp[k]["type"], &dp[k]["items"]["type"]), (&json!("array"), &json!("string")));
        }
        let dd = dt.description.as_deref().unwrap();
        for want in ["HTTP", "http", "redirects", "structuredContent.body"] {
            assert!(dd.contains(want), "{want}");
        }

        let no_admin = build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &Gates { allow_deploy: true, allow_data_writes: true, allow_verb_admin: false, ..Gates::default() },
        );
        let np = &tool_input(find_tool(&no_admin, "deploy_verb"))["properties"];
        assert!(np.get("runs_as").is_none() && np.get("http").is_some());

        // Verify-gated webhook receiver omitted from tools & by_name; deploy_verb declares verify & clearing rule.
        let wh: DiscoveryDoc = serde_json::from_value(json!({
            "service": {"features": ["verb-http-handler", "webhook-verification"]},
            "verbs": [
                {"route": "demo:hook", "verb": {"name": "hook", "kind": "action", "httpVerb": {"requestHeaders": ["x-github-event"], "produces": ["application/json"], "redirects": "none", "verify": {"scheme": "github"}}}},
                {"route": "demo:go", "verb": {"name": "go", "kind": "action", "httpVerb": {"requestHeaders": [], "produces": ["application/json"], "redirects": "none"}}},
                {"route": "demo:plain", "verb": {"name": "plain", "kind": "action"}},
            ]
        })).unwrap();
        let wcat = build_catalog(&[hd(0, "default", &wh)], false, true, true);
        let wnames: Vec<&str> = wcat.tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(!wnames.iter().any(|n| n.contains("hook")) && wcat.by_name.values().all(|e| e.route != "demo:hook"));
        assert!(wnames.contains(&"demo__go") && wnames.contains(&"demo__plain"));

        let wdep = find_tool(&wcat, "deploy_verb");
        let wp = &tool_input(wdep)["properties"];
        for k in ["verify", "verify_secret"] {
            assert_eq!(wp[k]["type"], "string");
            assert!(wp[k]["description"].is_string());
        }
        let wd = wdep.description.as_deref().unwrap();
        assert!(
            wd.contains("clearing verify on a verb that runs as its owner also needs runs_as")
                && wd.contains("verify_secret")
        );
    }
    fn query_doc(features: &[&str], declared: Option<&[&str]>) -> DiscoveryDoc {
        let mut http = json!({"requestHeaders": [], "produces": ["application/json"], "redirects": "none"});
        if let Some(d) = declared {
            http["requestQuery"] = json!(d);
        }
        serde_json::from_value(json!({"service": {"features": features}, "verbs": [
            {"route": "demo:go", "verb": {"name": "go", "kind": "action", "httpVerb": http}},
            {"route": "demo:plain", "verb": {"name": "plain", "kind": "action"}},
        ]}))
        .unwrap()
    }

    fn query_arg(doc: &DiscoveryDoc, tool: &str) -> Option<Value> {
        let cat = build_catalog(&[hd(0, "default", doc)], false, true, true);
        tool_input(find_tool(&cat, tool)).get("properties").and_then(|p| p.get("__query")).cloned()
    }

    #[test]
    fn a_ref_body_takes_the_query_argument_of_an_http_verb() {
        let doc = query_doc(&["verb-http-handler", "verb-http-query"], Some(&["a"]));
        let body = json!({"type": "object", "properties": {"n": {"type": "integer"}}, "additionalProperties": false});
        let input = |schema: Value| {
            let index = SchemaIndex::build(&json!({
                "paths": {"/act/demo:go": {"post": {
                    "x-restact-verb": {"kind": "action"},
                    "requestBody": {"content": {"application/json": {"schema": schema}}},
                    "responses": {}
                }}},
                "components": {"schemas": {"Body": body.clone()}}
            }));
            let hosts = [HostDiscovery { host: 0, name: "default", doc: &doc, schemas: Some(&index) }];
            tool_input(find_tool(&build_catalog(&hosts, false, true, true), "demo__go"))
        };
        let by_ref = input(json!({"$ref": "#/components/schemas/Body"}));
        assert!(by_ref["properties"]["n"].is_object() && by_ref["properties"]["__query"].is_object(), "{by_ref}");
        assert_eq!(by_ref, input(body.clone()));
    }

    /// The tool schema of a declared input on a route with a placeholder.
    fn declared_on_template(schema: &Value) -> Value {
        let doc = doc_with_declared("docs/{id}:rename", Some(schema.clone()), None);
        let cat = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        tool_input(cat.tools.iter().find(|t| t.name.ends_with("rename")).unwrap())
    }

    fn rename_definition() -> Value {
        json!({"type": "object", "properties": {"title": {"type": "string"}}, "required": ["title"], "additionalProperties": false})
    }

    #[test]
    fn a_declared_root_ref_takes_the_path_argument() {
        let inline = declared_on_template(&rename_definition());
        assert!(inline["properties"]["title"].is_object() && inline["properties"]["__path"].is_object(), "{inline}");
        let by_ref = json!({"type": "object", "$ref": "#/$defs/Rename", "$defs": {"Rename": rename_definition()}});
        assert_eq!(declared_on_template(&by_ref), inline);

        let mut untyped = rename_definition();
        untyped.as_object_mut().unwrap().remove("type");
        let by_ref = json!({"type": "object", "$ref": "#/$defs/Rename", "$defs": {"Rename": untyped}});
        assert_eq!(declared_on_template(&by_ref), inline, "the root's own type is enough");
    }

    #[test]
    fn a_declared_root_ref_takes_the_query_argument_and_is_verbatim_without_one() {
        let by_ref = json!({"type": "object", "$ref": "#/$defs/Rename", "$defs": {"Rename": rename_definition()}});
        let input = |query: &[&str]| {
            let mut doc = query_doc(&["verb-http-handler", "verb-http-query"], Some(query));
            doc.verbs[0].verb.input_schema = Some(by_ref.clone());
            tool_input(find_tool(&build_catalog(&[hd(0, "default", &doc)], false, true, true), "demo__go"))
        };
        let with_query = input(&["a"]);
        assert!(with_query.get("$ref").is_none(), "{with_query}");
        assert!(
            with_query["properties"]["title"].is_object() && with_query["properties"]["__query"].is_object(),
            "{with_query}"
        );
        assert_eq!(input(&[]), by_ref);
    }

    #[test]
    fn an_encoded_root_ref_leads_to_the_definition_the_host_resolves() {
        let inline = declared_on_template(&rename_definition());
        for (reference, name) in
            [("#/$defs/My%20Type", "My Type"), ("#/$defs/a~1b", "a/b"), ("#/$defs/a%7E1b", "a/b"), ("#/%24defs/T", "T")]
        {
            let mut schema = json!({"type": "object", "$ref": reference, "$defs": {name: rename_definition()}});
            let got = declared_on_template(&schema);
            assert_eq!(got["properties"], inline["properties"], "{reference}");
            assert_eq!(got["additionalProperties"], json!(false), "{reference}");
            // An open definition whose name is the undecoded text must not be taken instead.
            let raw = reference.rsplit('/').next().unwrap();
            if raw != name {
                schema["$defs"][raw] = json!({"type": "object"});
                assert_eq!(declared_on_template(&schema)["additionalProperties"], json!(false), "{reference}");
            }
        }
    }

    #[test]
    fn a_query_argument_declared_behind_a_root_ref_is_the_verbs_own() {
        let definition = json!({"type": "object", "properties": {"__query": {"type": "string"}}});
        let schema = json!({"type": "object", "$ref": "#/$defs/A", "$defs": {"A": definition}});
        for route in ["docs:find", "docs/{id}:find"] {
            let doc = doc_with_declared(route, Some(schema.clone()), None);
            let cat = build_catalog(&[hd(0, "default", &doc)], false, true, true);
            assert!(cat.by_name.values().any(|e| e.route == route && e.own_query), "{route}");
        }
        let mut doc = query_doc(&["verb-http-handler", "verb-http-query"], Some(&["a"]));
        doc.verbs[0].verb.input_schema = Some(schema);
        let cat = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        assert!(!cat.by_name["demo__go"].own_query, "the bridge's own argument wins");
    }

    #[test]
    fn a_declared_recursive_definition_stays_strict_below_the_root() {
        for nested in ["#/$defs/Node", "#/$defs/%4Eode", "#/%24defs/Node"] {
            let node =
                json!({"type": "object", "properties": {"child": {"$ref": nested}}, "additionalProperties": false});
            let got = declared_on_template(&json!({"type": "object", "$ref": "#/$defs/Node", "$defs": {"Node": node}}));
            assert!(got.get("$ref").is_none() && got["properties"]["__path"].is_object(), "{nested}: {got}");
            assert_eq!(got["properties"]["child"], json!({"$ref": nested}));
            assert_eq!(got["$defs"]["Node"], node, "{nested}: the nested definition is unchanged");
        }
    }

    #[test]
    fn a_declared_root_ref_that_cannot_be_copied_stays_a_reference() {
        let closed = rename_definition();
        let cases = [
            ("a reference to the root", json!({"$ref": "#"})),
            (
                "a cycle",
                json!({"$ref": "#/$defs/A", "$defs": {"A": {"$ref": "#/$defs/B"}, "B": {"$ref": "#/$defs/A"}}}),
            ),
            ("an external reference", json!({"$ref": "https://example.com/rename.json"})),
            ("a dangling reference", json!({"$ref": "#/$defs/Gone", "$defs": {"Rename": closed}})),
            ("a constraint beside it", json!({"$ref": "#/$defs/A", "required": ["title"], "$defs": {"A": closed}})),
            ("properties beside it", json!({"$ref": "#/$defs/A", "properties": {"x": true}, "$defs": {"A": closed}})),
            ("a definition that admits nothing", json!({"$ref": "#/$defs/A", "$defs": {"A": false}})),
            ("a definition that is not an object", json!({"$ref": "#/$defs/A", "$defs": {"A": {"type": "array"}}})),
            (
                "a node that means the root",
                json!({"$ref": "#/$defs/A", "$defs": {"A": {"properties": {"child": {"$ref": "#"}}, "additionalProperties": false}}}),
            ),
            (
                "an identifier in an escaped name",
                json!({"$ref": "#/$defs/a~1b", "$defs": {"a/b": {"$id": "https://example.com/b", "type": "object"}}}),
            ),
        ];
        for (what, mut schema) in cases {
            schema["type"] = json!("object");
            let got = declared_on_template(&schema);
            assert_eq!(got["$ref"], schema["$ref"], "{what}");
            assert_eq!(got.get("$defs"), schema.get("$defs"), "{what}");
            assert!(got["required"].as_array().unwrap().contains(&json!("__path")), "{what}");
        }
        let message = root_ref_kept_message("x:y\u{1b}[31m\nrestact mcp: FORGED");
        assert!(message.contains("x:y") && !message.contains('\u{1b}') && !message.contains('\n'), "{message:?}");
    }

    #[test]
    fn a_star_only_verb_gets_no_query_argument() {
        let on = ["verb-http-handler", "verb-http-query"];
        assert_eq!(query_arg(&query_doc(&on, Some(&["*"])), "demo__go"), None);
    }

    #[test]
    fn declared_query_names_become_a_reserved_query_argument() {
        let on = ["verb-http-handler", "verb-http-query"];
        let one_or_many = json!({"oneOf": [{"type": "string"}, {"type": "array", "items": {"type": "string"}}]});
        let q = query_arg(&query_doc(&on, Some(&["a", "b"])), "demo__go").expect("a __query argument");
        assert_eq!(q["type"], "object", "{q}");
        assert_eq!(q["additionalProperties"], json!(false), "only the declared names: {q}");
        let names: Vec<&str> = q["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(names, ["a", "b"], "{q}");
        assert_eq!(q["properties"]["a"], one_or_many, "{q}");
        assert_eq!(q["properties"]["b"], one_or_many, "{q}");
        let cat = build_catalog(&[hd(0, "default", &query_doc(&on, Some(&["a", "b"])))], false, true, true);
        let required = tool_input(find_tool(&cat, "demo__go")).get("required").cloned().unwrap_or(json!([]));
        assert!(!required.as_array().unwrap().contains(&json!("__query")), "never required: {required}");

        // A star adds no property: the verb cannot read a name it does not list.
        let q = query_arg(&query_doc(&on, Some(&["a", "*"])), "demo__go").expect("a __query argument");
        let names: Vec<&str> = q["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(names, ["a"], "{q}");

        // Absent: no declaration, a plain verb, and a host without the token (the descriptor member is ignored).
        assert!(query_arg(&query_doc(&on, None), "demo__go").is_none());
        assert!(query_arg(&query_doc(&on, Some(&[])), "demo__go").is_none());
        assert!(query_arg(&query_doc(&on, Some(&["a"])), "demo__plain").is_none());
        assert!(query_arg(&query_doc(&["verb-http-handler"], Some(&["a"])), "demo__go").is_none());
    }

    #[test]
    fn call_tools_and_deploy_verb_offer_the_query_names_when_the_host_has_the_token() {
        let on = ["verb-http-handler", "verb-http-query"];
        let doc = query_doc(&on, Some(&["a"]));
        let cat = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        for tool in ["call_function", "call_action"] {
            let ip = &tool_input(find_tool(&cat, tool))["properties"];
            assert_eq!(ip["query"]["type"], "object", "{tool} takes a query object: {ip}");
        }
        let dp = &tool_input(find_tool(&cat, "deploy_verb"))["properties"];
        assert_eq!(
            (&dp["request_query"]["type"], &dp["request_query"]["items"]["type"]),
            (&json!("array"), &json!("string")),
            "deploy_verb declares query names: {dp}"
        );

        let no_token = query_doc(&["verb-http-handler"], None);
        let cat = build_catalog_with_gates(&[hd(0, "default", &no_token)], false, &all_open());
        for tool in ["call_function", "call_action"] {
            let ip = &tool_input(find_tool(&cat, tool))["properties"];
            assert!(ip.get("query").is_none(), "{tool}: not offered without verb-http-query: {ip}");
        }
        let dp = &tool_input(find_tool(&cat, "deploy_verb"))["properties"];
        assert!(dp.get("request_query").is_none(), "not offered without verb-http-query: {dp}");
        assert!(dp.get("request_headers").is_some(), "the other HTTP options are unaffected");
    }
}
