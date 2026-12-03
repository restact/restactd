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
use crate::mcp::problem::ProblemExt;
use crate::mcp::openapi::SchemaIndex;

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
    let body_budget = MAX_NAME_LEN
        .saturating_sub(prefix.chars().count())
        .saturating_sub(suffix.chars().count());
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
    name.rsplit_once('_').is_some_and(|(_, tail)| {
        tail.len() == 16 && tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// One route to name: its host, route, and whether it gets a tool at all (a verify-gated
/// verb does not).
struct NameEntry<'a> {
    pub host_name: &'a str,
    pub route: &'a str,
    pub listed: bool,
}

/// The reserved built-in names a discovered route may never take bare.
fn reserved_names() -> std::collections::HashSet<String> {
    RESERVED_NAMES
        .iter()
        .chain(crate::mcp::admin_tools::ALL.iter())
        .map(|s| s.to_string())
        .collect()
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
        let routes: Vec<String> =
            idx.iter().map(|&i| restact::output::sanitize_line(entries[i].route)).collect();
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
pub fn listed_tool_name(
    doc: &DiscoveryDoc,
    host_name: &str,
    route: &str,
    multi_host: bool,
) -> Option<String> {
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
/// plane's `GET`/`PUT`/`DELETE /v1/<path>` and its `GET /v1` collection listing. Reads
/// (`list_objects`/`get_object`) are always in the catalog; the two writes
/// (`put_object`/`delete_object`) are gated by `RESTACT_MCP_ALLOW_DATA_WRITES`, mirroring
/// `DEPLOY_VERB_TOOL_NAME`/`DELETE_VERB_TOOL_NAME`'s own `RESTACT_MCP_ALLOW_DEPLOY` gate —
/// see `build_catalog`'s doc comment.
pub(crate) const LIST_OBJECTS_TOOL_NAME: &str = "list_objects";
pub(crate) const GET_OBJECT_TOOL_NAME: &str = "get_object";
pub(crate) const PUT_OBJECT_TOOL_NAME: &str = "put_object";
pub(crate) const DELETE_OBJECT_TOOL_NAME: &str = "delete_object";

/// The static generic invoker (M8) — invoke ANY verb by its raw REST:ACT route
/// (function → GET, action → POST), independent of whether the route currently has a
/// dynamic tool in the caller's `tools/list`. Exists because the bridge cannot control
/// CLIENT-side tool-list caching: an MCP client that snapshots `tools/list` at connect
/// time never surfaces a dynamic tool registered after `deploy_verb`, no matter how
/// promptly the bridge refreshes its catalog and emits
/// `notifications/tools/list_changed` — see DESIGN.md's M8 section.
pub(crate) const INVOKE_VERB_TOOL_NAME: &str = "invoke_verb";

const RESERVED_NAMES: [&str; 7] = [
    DEPLOY_VERB_TOOL_NAME,
    DELETE_VERB_TOOL_NAME,
    LIST_OBJECTS_TOOL_NAME,
    GET_OBJECT_TOOL_NAME,
    PUT_OBJECT_TOOL_NAME,
    DELETE_OBJECT_TOOL_NAME,
    INVOKE_VERB_TOOL_NAME,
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
/// unambiguously, and it mirrors `invoke_verb`'s own `route`/`input` split — the caller
/// supplies the concrete address and the verb's own JSON body separately. Bridge-only:
/// stripped from `arguments` in `bridge::BridgeServer::call_dynamic_verb_impl`
/// before the remainder is forwarded to the host, so the verb itself never sees it.
pub(crate) const PATH_PARAM_ARG_NAME: &str = "__path";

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
}

impl Catalog {
    /// Whether `name` is the plain encoding of a route this catalog lists under a hashed name:
    /// a name a caller may have learned while the route held it alone, which no longer works.
    pub fn is_plain_name_of_a_contested_route(
        &self,
        name: &str,
        host_names: &[String],
        multi_host: bool,
    ) -> bool {
        self.by_name.iter().any(|(listed, entry)| {
            listed != name
                && host_names.get(entry.host).is_some_and(|host| {
                    build_tool_name(&entry.route, multi_host.then_some(host.as_str())) == name
                })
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

    /// Resolve a route to its verb kind on the given host, `invoke_verb`'s kind lookup (M8). The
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

/// The dynamic-tool half of restact#78 (the `invoke_verb` half — `Catalog::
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
    let path_value = arguments
        .as_mut()
        .and_then(|args| args.remove(PATH_PARAM_ARG_NAME));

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
    let concrete_route = if verb.is_empty() {
        path.clone()
    } else {
        format!("{path}:{verb}")
    };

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

    let properties = merged
        .entry("properties".to_string())
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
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

    let required = merged
        .entry("required".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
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
pub fn build_catalog(
    docs: &[HostDiscovery],
    multi_host: bool,
    allow_deploy: bool,
    allow_data_writes: bool,
) -> Catalog {
    build_catalog_with_gates(
        docs,
        multi_host,
        &Gates {
            allow_deploy,
            allow_data_writes,
            ..Gates::default()
        },
    )
}

/// `build_catalog` under the full M9 flag matrix (DESIGN.md D22): layer one of every
/// gate. `gates.allow_deploy`/`allow_data_writes` keep their M2/M7 meaning; the rest
/// are the opt-in flags.
pub fn build_catalog_with_gates(
    docs: &[HostDiscovery],
    multi_host: bool,
    gates: &Gates,
) -> Catalog {
    let (allow_deploy, allow_data_writes) = (gates.allow_deploy, gates.allow_data_writes);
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

    let name_entries: Vec<NameEntry<'_>> = entries
        .iter()
        .map(|e| NameEntry { host_name: e.host_name, route: e.route, listed: !e.verb.is_verify_gated() })
        .collect();
    let final_names = assign_names(&name_entries, multi_host, &route_hash);
    let mut tools = Vec::with_capacity(entries.len());
    let mut by_name = HashMap::with_capacity(entries.len());
    let verbs: Vec<_> = entries.iter().map(|e| (e.host, e.route.to_string(), e.verb.clone())).collect();

    for (entry, final_name) in entries.into_iter().zip(final_names) {
        let Entry {
            host,
            host_name,
            route,
            kind,
            verb,
            schemas,
        } = entry;
        // A verify-gated verb takes no unsigned call, and a tied name is listed for no route
        // (ADR-0161 D22).
        let Some(name) = final_name else { continue };

        let mut description = describe(verb, kind, route, host_name, multi_host);
        let route_schemas = schemas.and_then(|index| index.lookup(route, kind));
        // ADR-0137 D8: per half, the verb's declared schema beats the OpenAPI chain, and a
        // declared half is never backed by the chain even when it yields no MCP schema.
        let mut wrapped_input = false;
        let mut input_schema = match &verb.input_schema {
            Some(Value::Object(o)) if o.get("type").and_then(Value::as_str) == Some("object") => {
                Arc::new(o.clone())
            }
            Some(declared) => {
                wrapped_input = true;
                Arc::new(wrap_input_schema(declared))
            }
            None => route_schemas
                .and_then(|s| s.input.clone())
                .unwrap_or_else(permissive_schema),
        };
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
        if let Some(http) = &verb.http_verb {
            description.push_str(HTTP_RESULT_NOTE);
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
        tools.push(tool);
        by_name.insert(
            name,
            CatalogEntry {
                host,
                route: route.to_string(),
                kind,
                wrapped_input,
                declared_output_schema,
            },
        );
    }

    // `host_names` is every configured host, in declaration order (`docs` always has one
    // entry per configured host, even a host with zero verbs — see
    // `bridge::BridgeServer::refresh_catalog`) — every built-in's `host` schema
    // property (multi-host only) defaults to `host_names[0]`. Shared by the forge tools
    // below AND the M7 data-plane tools, so it's computed once regardless of which gates
    // are open.
    let host_names: Vec<&str> = docs.iter().map(|hd| hd.name).collect();

    // Not inserted into `by_name`, for every built-in pushed below: `bridge::call_tool`
    // dispatches all seven by literal name BEFORE ever consulting the catalog (see
    // `RESERVED_NAMES`'s doc comment) — a `by_name` entry would be dead weight, since a
    // discovered-verb-shaped `CatalogEntry` (host/route/kind) doesn't apply to a built-in
    // that decides its own host call per-request.
    if allow_deploy {
        // ADR-0108 D12: the conditional-management parameters are listed when any host
        // advertises the token; the per-call check against the CHOSEN host is the bridge's.
        let verb_conditional = docs.iter().any(|hd| {
            hd.doc
                .service
                .has_feature(restact::host::VERB_CONDITIONAL_REQUESTS)
        });
        tools.push(deploy_verb_tool(
            multi_host,
            &host_names,
            gates.allow_verb_admin,
            verb_conditional,
        ));
        tools.push(delete_verb_tool(multi_host, &host_names, verb_conditional));
    }

    // M8: the static generic invoker — ALWAYS present, gated by NEITHER `allow_deploy`
    // NOR `allow_data_writes`. It grants nothing the dynamic verb tools don't already
    // grant (invocation with the caller's own forwarded authority; the host's own
    // execute policy still decides every call), and its whole reason to exist is
    // clients the bridge cannot fix from this side: an MCP client that caches
    // `tools/list` at connect time never sees a post-connect dynamic tool, however
    // promptly the bridge emits `notifications/tools/list_changed` (advisory only).
    tools.push(invoke_verb_tool(multi_host, &host_names));

    // M7 data-plane built-ins: `list_objects`/`get_object` are reads, always present;
    // `put_object`/`delete_object` are gated by `allow_data_writes` (layer one — see
    // `build_catalog`'s own doc comment and `bridge::call_builtin_data_tool_impl`'s call-
    // time layer two), independent of `allow_deploy` — an operator may want a read/invoke-
    // only bridge with deploy disabled but data writes on, or vice versa.
    tools.push(list_objects_tool(multi_host, &host_names));
    tools.push(get_object_tool(multi_host, &host_names));
    if allow_data_writes {
        tools.push(put_object_tool(multi_host, &host_names));
        tools.push(delete_object_tool(multi_host, &host_names));
    }

    // M9: the read tools and whichever opt-in tools their flags open.
    let doc_refs: Vec<&DiscoveryDoc> = docs.iter().map(|hd| hd.doc).collect();
    tools.extend(crate::mcp::admin_tools::tools_for(
        gates,
        &doc_refs,
        multi_host,
        &host_names,
    ));

    let foreign = crate::mcp::foreign::ForeignIndex::from_docs(docs);
    Catalog { tools, by_name, verbs, foreign }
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
pub fn check_list_options(
    filter: Option<&str>,
    read_mask: Option<&str>,
    features: &[String],
) -> Result<(), String> {
    if (filter.is_some() || read_mask.is_some()) && !features.iter().any(|f| f == "object-query") {
        return Err(
            "'filter' and 'read_mask' need the host's `object-query` feature, which this \
             host does not advertise; the listing was not sent"
                .to_string(),
        );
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
        return format!(
            "the host's response body is larger than {} bytes; it was not returned",
            over.cap
        );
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

/// A host call that failed before an HTTP answer. A deadline overrun
/// (`RESTACT_MCP_REQUEST_TIMEOUT_SECS`) is a TOOL error that says it timed out, so an
/// agent can tell "the host is slow" from "the bridge broke"; anything else stays the
/// protocol-level `host call failed`. An over-cap body (`BodyTooLarge`) falls to that too,
/// worded neutrally; the inline data paths use `inline_failure` instead.
pub(crate) fn host_failure(err: anyhow::Error) -> Result<CallToolResult, McpError> {
    if err.downcast_ref::<restact::host::RequestTimedOut>().is_some() {
        return Ok(timeout_tool_error(&err));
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
    Err(McpError::internal_error(
        format!("host call failed: {}", host_err_text(&err)),
        None,
    ))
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
pub(crate) fn exact_schema(
    properties: serde_json::Map<String, Value>,
    required: &[&str],
) -> Arc<JsonObject> {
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
pub(crate) fn insert_host_property(
    properties: &mut serde_json::Map<String, Value>,
    host_names: &[&str],
) {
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
    ToolAnnotations::new()
        .destructive(true)
        .idempotent(true)
        .open_world(false)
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
            "description": "The media type this verb's output is produced as, e.g. \"text/plain\". Omit to use the host's default."
        }),
    );
    properties.insert(
        "description".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "A one-line description recorded on the verb. Options (this and everything below, plus calls/produces) apply to a NEW verb. On an EXISTING verb they are accepted only when the host advertises `verb-private-default` (a replacement then keeps the verb's policy); elsewhere naming one is refused and nothing is changed. Such a redeploy re-declares the verb in one request: every declaration you did not name (calls, produces, limits, description, runs_as, invoker) and every withhold the verb already has is carried over, so only what you name changes (`calls: []` clears the calls; `exec` sets who may execute and nothing else). A redeploy with only `source` keeps the verb's declarations and policy on any host."
        }),
    );
    for (key, what) in [
        ("fuel", "Compute-unit (fuel) limit for one run."),
        ("mem_mb", "Memory limit for one run, in MiB."),
        ("wall_ms", "Wall-clock limit for one run, in milliseconds."),
    ] {
        properties.insert(
            key.to_string(),
            serde_json::json!({"type": "integer", "minimum": 0, "description": what}),
        );
    }
    for (key, what) in [
        ("compose", "compose (calling other verbs)"),
        (
            "object_data",
            "object data (reading and writing objects); the host's own `object=deny` parameter, renamed here because `object` is the route's object",
        ),
        ("event", "event publishing"),
        ("llm", "the llm connector capability"),
    ] {
        let extra = if key == "llm" {
            " A verb deployed before the server offered llm-connector has no llm, and this tool cannot grant it; redeploy it with POST /v1/modules."
        } else {
            ""
        };
        properties.insert(
            key.to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["deny"],
                "description": format!("Set to \"deny\" to withhold {what} from the verb. Omit to grant what the source declares; a grant is never offered here. A redeploy of an existing verb keeps its existing withholds, so this can only add one.{extra}")
            }),
        );
    }
    for (key, what, note) in [
        ("input_schema", "input", "A non-object-rooted input schema is exposed to agents as a single `input` argument. "),
        ("output_schema", "output", "A tool with an object-rooted output schema returns a tool error for a non-object body. "),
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
            "description": "The signature scheme that gates an HTTP verb, e.g. \"github\": only a signed delivery reaches it, so it is no tool and has no invoke_verb recipe. \"none\" clears the gate (needs verb admin). Naming a scheme on a create also sets exec=public and llm=deny, which the host requires of a signed receiver (it is the one place a call without verb admin sets execute; the sender calls anonymously and the signature is its authentication). An options redeploy keeps the gate unless you name this. Needs the host's `webhook-verification` feature (refused, nothing sent, without it). Counts as an option on an existing verb."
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
            "description": "An ETag, sent as If-Match on a plain code redeploy (PUT :code) of an existing route only: the redeploy is refused with 412 unless the verb's code still has this ETag. A new route and a redeploy that names any option go through POST /v1/modules, which refuses If-Match, so the call is refused there and nothing is written (a conditional write that ran unconditionally would be worse than none). Pass the verb's current code ETag: `etags.code` from get_verb. Needs the host's `conditional-requests` or `verb-conditional-requests` feature."
        }),
    );
    if verb_conditional {
        properties.insert(
            "if_none_match".to_string(),
            serde_json::json!({
                "type": "string",
                "enum": ["*"],
                "description": "Set to \"*\" to make this a create-only deploy (If-None-Match: * on POST /v1/modules): the host creates the verb or refuses with 412 and changes nothing if the route already exists, however the existing verb is spelled or whoever owns it. Without it a deploy to an existing route replaces it. Cannot be combined with if_match. Needs the host's `verb-conditional-requests` feature; a host without it gets a tool error, never a silently unconditional create."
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
                "description": "Who the verb runs as: its owner, or the caller (the default). Hazard of owner: an owner-run verb that is granted llm (every action is, unless you pass llm: \"deny\") makes its execute policy the spend policy of every connector it names; the result warns whenever the verb runs as its owner and is granted llm, whatever its source says."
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
             existing route, POST /v1/modules to create a new one), creating or \
             replacing a verb. On success the newly deployed verb becomes callable as \
             its own MCP tool once a notifications/tools/list_changed notification \
             arrives — call tools/list again to pick it up.\n\n\
             Input contract: an action's input arrives as the POST body; a function's \
             input arrives as a GET body or (on hosts that support it) `?input=`; \
             either way the verb receives it decoded as a UTF-8 string. Its return \
             value becomes the response body: a string passes through verbatim, an \
             object/array is JSON-stringified, and null/undefined is an empty body.\n\n\
             HTTP section: with `http: true` (plus `request_headers`, `http_produces` and \
             `redirects`) the verb is an HTTP handler, not a JSON function. Its tool result is \
             {{status, location?, body?}}: read what the verb returned at structuredContent.body, \
             and a status of 400 or more the verb set is a tool error with the same shape. \
             `runs_as` takes owner or caller (with verb admin enabled); the llm option stays \
             \"deny\" only. An options redeploy keeps the declaration unless you name it; \
             `http: false` drops it.\n\n\
             Webhook section: `verify` (a scheme) and `verify_secret` (the secret reference) make \
             the verb reachable only by a signed delivery, so it is no tool and the deploy gives \
             no invoke_verb recipe. `verify: \"none\"` needs verb admin, and clearing verify on a verb \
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

/// `delete_verb`'s input schema — see `exact_schema`'s doc comment for why this is a
/// real (not permissive) schema, and `deploy_verb_tool`'s doc comment for
/// `multi_host`/`host_names`.
fn delete_verb_tool(multi_host: bool, host_names: &[&str], verb_conditional: bool) -> Tool {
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
        "Deletes a verb's code from the REST:ACT host as the caller (DELETE the \
         route's code endpoint). On success the corresponding MCP tool disappears once \
         a notifications/tools/list_changed notification arrives — call tools/list \
         again to see the updated catalog.",
        exact_schema(properties, &["object", "verb"]),
    )
    .annotate(forge_tool_annotations())
}

/// `invoke_verb`'s input schema and description (M8) — see `exact_schema`'s doc
/// comment for why this is a real (not permissive) schema, and `deploy_verb_tool`'s
/// for `multi_host`/`host_names`.
///
/// No `.annotations` at all, deliberately — the discovered-ACTION posture (M5 D5): the
/// bridge can't know until call time whether the named route resolves to a function or
/// an action, and a tool spanning both may only honestly advertise its most dangerous
/// branch's hints — an action's, which is none (this is also M7 D13's argument, read
/// in the other direction: there the per-kind annotation loss was a reason to SPLIT
/// tools; here the split already exists as the dynamic per-verb tools, and this one
/// tool is the deliberate catch-all for clients whose cached list can't see them).
fn invoke_verb_tool(multi_host: bool, host_names: &[&str]) -> Tool {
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
    properties.insert(
        "idempotency_key".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "Sent as Idempotency-Key on an action (POST) invocation, so a \
                retried call is applied once on a host that honors it. Ignored for a function."
        }),
    );
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        INVOKE_VERB_TOOL_NAME,
        format!(
            "Invokes any REST:ACT verb on the host by its route, with the correct \
             method for its kind (function \u{2192} GET, action \u{2192} POST), resolved from the \
             host's current discovery document — re-discovering first when the route \
             isn't in the bridge's catalog yet, so a verb deployed moments ago with \
             {DEPLOY_VERB_TOOL_NAME} is callable IMMEDIATELY, with no tools/list \
             round-trip. Reach for this whenever a verb has no tool in your tool list \
             (tool lists are often cached at connect time and never refreshed) — \
             results and errors are identical to calling the verb's own tool."
        ),
        exact_schema(properties, &["route"]),
    )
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
            "Lists the REST:ACT objects the caller may read (GET /v1: ACL-filtered, \
             ordered by path, paginated) — the object data plane's collection view. Each \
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
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /v1 prefix)."
        }),
    );
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        GET_OBJECT_TOOL_NAME,
        format!(
            "Reads one REST:ACT object's stored data (GET /v1/<path>) — the properties \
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
fn put_object_tool(multi_host: bool, host_names: &[&str]) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /v1 prefix). Creates the object if it doesn't exist yet."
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
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        PUT_OBJECT_TOOL_NAME,
        format!(
            "Writes an object's data to the REST:ACT host (PUT /v1/<path>). This is an \
             upsert-MERGE, not a replace: `value`'s string-valued fields are merged into \
             the object's existing stored properties, honoring each property's write ACL \
             and any `final` declaration — properties already stored but absent from \
             `value` are left untouched. A field whose value is JSON null REMOVES that \
             property (a null for an absent property changes nothing). Creates the object (and its ownership) if it \
             doesn't exist yet. The object's expected fields, when documented, are in the \
             server's OpenAPI document — read the MCP resource {SPEC_URI_BASE} first if \
             you don't already know this object's shape."
        ),
        exact_schema(properties, &["path", "value"]),
    )
    .annotate(ToolAnnotations::new().idempotent(true).open_world(false))
}

/// `delete_object`'s input schema — see `list_objects_tool`'s doc comment for the shared
/// rationale.
fn delete_object_tool(multi_host: bool, host_names: &[&str]) -> Tool {
    let mut properties = serde_json::Map::new();
    properties.insert(
        "path".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The object's path, e.g. \"library/book/1\" (no leading slash, no /v1 prefix)."
        }),
    );
    properties.insert("if_match".to_string(), if_match_property("the write"));
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DELETE_OBJECT_TOOL_NAME,
        format!(
            "Permanently deletes an object's stored data from the REST:ACT host (DELETE \
             /v1/<path>) — on a host running a coupled object-binding mode this can also \
             cascade to the object's bound verbs and shared state (host-side decision). \
             This cannot be undone. Read the MCP resource {SPEC_URI_BASE} \
             first if you're unsure whether this object's data is meant to be deleted."
        ),
        exact_schema(properties, &["path"]),
    )
    .annotate(
        ToolAnnotations::new()
            .destructive(true)
            .idempotent(true)
            .open_world(false),
    )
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
    // M9: the host's `filter=` / `read_mask=` (`object-query` feature).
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

/// `invoke_verb`'s arguments (M8). `input` is a `JsonObject` (not a bare `Value`) so
/// the schema's `"type": "object"` promise and what the code accepts can't drift —
/// the invocation body is then exactly what the route's own dynamic tool would send
/// for the same object. `host` (multi-host only) is read directly off the raw
/// arguments by `bridge::call_invoke_verb_impl`, same as every other built-in.
#[derive(Debug, Deserialize)]
pub struct InvokeVerbArgs {
    pub route: String,
    #[serde(default)]
    pub input: Option<JsonObject>,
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
pub fn parse_object_path_args(
    arguments: Option<JsonObject>,
    tool_name: &str,
) -> Result<ObjectPathArgs, McpError> {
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

/// Parse an `invoke_verb` `tools/call` argument object (M8). Only `route` is
/// validated bridge-side (non-empty) — whether the route actually EXISTS is decided
/// against the host's discovery document in `bridge::call_invoke_verb_impl`, the
/// authoritative source, not by any bridge-side route-grammar shadow check.
pub fn parse_invoke_verb_args(arguments: Option<JsonObject>) -> Result<InvokeVerbArgs, McpError> {
    let mut args: InvokeVerbArgs = deserialize_args(arguments, INVOKE_VERB_TOOL_NAME)?;
    require_non_empty("route", &args.route)?;
    // The one safe route builder (D24): a facet suffix is refused naming the dedicated
    // tools, an unaddressable route is refused, and empty object segments are dropped.
    args.route = crate::mcp::route::invoke_route(&args.route)?;
    Ok(args)
}

/// A JSON value as a tool result: ONE text block holding its minified form, plus `structuredContent`
/// when it is an object (D22). For the bridge's own values and the host's JSON management endpoints;
/// a verb or object body goes through `body_result`, which keeps the body text as received.
pub(crate) fn json_success_result(body: Value) -> CallToolResult {
    // M9 (D22): exactly ONE text block holding the minified body, plus
    // `structuredContent` — MCP's backwards-compatibility SHOULD for a tool with
    // structured output, and no pretty-printed or summary copy of the same bytes (an
    // agent paid for every duplicate).
    let mut result = CallToolResult::success(vec![ContentBlock::text(body.to_string())]);
    // MCP types `structuredContent` as an object: a string/array/number body is text only.
    result.structured_content = body.is_object().then_some(body);
    result
}

/// How a successful host body is presented, by media type (ADR-0153 over HTTP). Over HTTP an
/// undeclared verb body arrives as `application/octet-stream`, indistinguishable from a declared
/// one, so both are classified by content (SPEC-GAPS (l)).
pub(crate) enum Body<'a> {
    /// Parsed JSON; `text` is the body exactly as received, `mime` the Content-Type verbatim (`None` when undeclared).
    Json { text: &'a str, value: Value, mime: Option<&'a str> },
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
    let is_json = essence.as_deref().is_none_or(|e| e == "application/json" || e.ends_with("+json"));
    let textual = essence.as_deref().is_none_or(|e| {
        e.starts_with("text/")
            || is_json
            || e == "application/xml"
            || e.ends_with("+xml")
            || matches!(e, "application/javascript" | "application/ecmascript" | "application/x-www-form-urlencoded")
    });
    let mime = declared.filter(|_| essence.is_some());
    if textual {
        if let Ok(text) = std::str::from_utf8(bytes) {
            if is_json {
                if let Ok(value) = crate::mcp::strict_json::from_slice(bytes) {
                    return Body::Json { text, value, mime };
                }
            }
            return Body::Text { text, mime };
        }
    }
    Body::Binary { essence, mime: mime.unwrap_or("application/octet-stream") }
}

fn json_result(text: &str, value: Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    // MCP types `structuredContent` as an object: a string/array/number body is text only.
    result.structured_content = value.is_object().then_some(value);
    result
}

/// A successful host body as a tool result: JSON and text as one text block holding the body as
/// received (`structuredContent` for a JSON object), anything else base64 of the exact bytes.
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
/// `/v1/` target. Any other problem, including the other 3xx, is `None`.
pub(crate) fn redirect_success(
    problem: &restact::problem::Problem,
    base_url: &str,
) -> Option<CallToolResult> {
    let status = problem.status.filter(|s| matches!(s, 302 | 303))?;
    let location = problem.location.as_deref()?;
    let mut structured = serde_json::Map::new();
    structured.insert("status".into(), Value::from(status));
    structured.insert("location".into(), Value::from(location));
    structured.insert(
        "contentType".into(),
        problem.content_type.as_deref().map_or(Value::Null, Value::from),
    );
    let mut blocks = vec![ContentBlock::text(format!("HTTP {status}"))];
    if let Some(path) = same_origin_object_path(location, base_url) {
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

/// An HTTP verb's tool result (ADR-0161 Channel reach, the ADR-0137 D8 amendment). Whether the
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
            &HttpAnswer { status, location: location.as_deref(), content_type: content_type.as_deref(), body: &bytes, truncated: false },
            false,
        ),
        Invocation::Problem(problem) => {
            let status = problem.status.unwrap_or(0);
            if let (true, Some(location)) =
                (restact::http_verb::redirect_admitted(verb, status), problem.location.as_deref())
            {
                let answer = HttpAnswer { status, location: Some(location), content_type: problem.content_type.as_deref(), body: &[], truncated: false };
                return http_envelope_result(verb, route, base_url, &uri, &answer, false);
            }
            if restact::http_verb::is_verbs_own_error(Some(verb), status, problem.content_type.as_deref()) {
                let answer = HttpAnswer {
                    status,
                    location: None,
                    content_type: problem.content_type.as_deref(),
                    body: &problem.body,
                    truncated: problem.body_truncated,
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
        if is_cross_origin(location, base_url) {
            lead.push_str(" (cross-origin; not followed)");
        } else if let Some(path) = same_origin_object_path(location, base_url) {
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

/// Whether `location` names another origin than the host's, resolved against the host's URL. An
/// unparseable one is not claimed to be anything.
fn is_cross_origin(location: &str, base_url: &str) -> bool {
    let Some(base) = reqwest::Url::parse(base_url).ok() else { return false };
    let Some(target) = base.join(location).ok() else { return false };
    target.scheme() != base.scheme()
        || target.host_str() != base.host_str()
        || target.port_or_known_default() != base.port_or_known_default()
}

/// The object path a `Location` names, when it is on the host's own origin under `{base path}/v1/`
/// and `get_object` would accept it; else `None`, so no hint is better than a refused one.
fn same_origin_object_path(location: &str, base_url: &str) -> Option<String> {
    let base = reqwest::Url::parse(base_url).ok()?;
    let target = base.join(location).ok()?;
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
    let prefix = format!("{}/v1/", base.path().trim_end_matches('/'));
    let rest = target.path().strip_prefix(&prefix).filter(|r| !r.is_empty())?;
    restact::route::check_data_path("path", rest, "").ok()?;
    Some(rest.to_string())
}

/// The result for a tool that advertises the verb's declared MCP `outputSchema` (ADR-0137 D8): strict clients
/// reject a result without an object `structuredContent`, so a body that is not a JSON object under
/// `classify_body` (a repeated member name included) is a tool error. The body text is
/// kept for debugging. An object body passes through unvalidated.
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
    CallToolResult::error(vec![
        ContentBlock::text(non_object_sentence(route)),
        ContentBlock::text(debug),
    ])
}

/// Split a `list_objects` prefix at its last `/` into the head (through the slash, what a
/// host advertising `object-listing-prefix` can take as `prefix`) and the tail (the
/// remainder, matched bridge-side). No `/` means an empty head (ADR-0028 amendment L10).
pub(crate) fn split_prefix(prefix: &str) -> (&str, &str) {
    match prefix.rfind('/') {
        Some(i) => prefix.split_at(i + 1),
        None => ("", prefix),
    }
}

/// `list_objects`'s host-call logic: `GET /v1` (pageSize/pageToken forwarded). With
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
    let invocation = match host
        .list_objects_query(
            args.page_size,
            args.page_token.as_deref(),
            args.filter.as_deref(),
            args.read_mask.as_deref(),
            sent,
        )
        .await
    {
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

/// Narrow a `GET /v1` response body's `objects` array to entries whose `path` starts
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
    objects.retain(|entry| {
        entry
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| path.starts_with(prefix))
    });
}

/// `get_object`'s host-call logic: one `GET /v1/<path>` call, shaped the same way as
/// `list_objects_impl` — see its doc comment for the error posture.
pub async fn get_object_impl(
    host: &HostCall<'_>,
    args: ObjectPathArgs,
) -> Result<CallToolResult, McpError> {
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

/// `put_object`'s host-call logic: one `PUT /v1/<path>` call with `value` as the JSON
/// body. The host's success response is always an empty 2xx (201 on create, 204 on replace; no representation to shape
/// back — see `HostClient::put_object`'s doc comment), so success names the path instead.
pub async fn put_object_impl(
    host: &HostCall<'_>,
    args: PutObjectArgs,
) -> Result<CallToolResult, McpError> {
    let invocation = match host.put_object(&args.path, &args.value).await {
        Ok(invocation) => invocation,
        Err(err) => return host_failure(err),
    };
    match invocation {
        Invocation::Ok { .. } => Ok(put_object_success_result(&args.path)),
        Invocation::Problem(problem) => Ok(problem.into_tool_error()),
    }
}

fn put_object_success_result(path: &str) -> CallToolResult {
    let text =
        format!("Wrote object data to '{path}' (merged into any existing stored properties).");
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(json!({"path": path}));
    result
}

/// `delete_object`'s host-call logic: one `DELETE /v1/<path>` call — see
/// `put_object_impl`'s doc comment for why success just names the path.
pub async fn delete_object_impl(
    host: &HostCall<'_>,
    args: ObjectPathArgs,
) -> Result<CallToolResult, McpError> {
    let invocation = match host.delete_object(&args.path).await {
        Ok(invocation) => invocation,
        Err(err) => return host_failure(err),
    };
    match invocation {
        Invocation::Ok { .. } => Ok(delete_object_success_result(&args.path)),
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
    let out: Vec<&str> = declared
        .iter()
        .filter(|d| !ceiling.iter().any(|c| c.eq_ignore_ascii_case(d)))
        .map(String::as_str)
        .collect();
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
    props.insert("location".into(), json!({"type": "string", "description": "the Location header of the answer, when it had one"}));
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
        parts.push(format!(
            "REST:ACT {kind_str} verb at {route} on host {host_name}"
        ));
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
                        Some(f) if f.is_empty() || f.starts_with('/') => {
                            Value::String(format!("#{prefix}{f}"))
                        }
                        _ => x.clone(),
                    },
                    (
                        "items" | "contains" | "additionalProperties" | "propertyNames" | "if" | "then"
                        | "else" | "not" | "unevaluatedItems" | "unevaluatedProperties" | "contentSchema",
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
    use restact::route::RouteKind;

    /// A route comes from discovery, so its text must not reach the terminal raw (ESC, a newline
    /// that starts a forged `restact mcp:` line).
    #[test]
    fn the_path_param_collision_warning_cleans_a_hostile_route() {
        let msg = path_param_collision_message("x:y\u{1b}[31m\nrestact mcp: FORGED ROUTE");
        assert!(!msg.contains('\u{1b}'), "{msg:?}");
        assert!(!msg.contains('\n'), "{msg:?}");
    }

    /// A deadline overrun names the variable that sets it; any other error is its own text.
    #[test]
    fn host_err_text_names_the_timeout_variable_only_for_a_timeout() {
        let timed_out = anyhow::Error::new(restact::host::RequestTimedOut {
            after: std::time::Duration::from_secs(7),
        });
        let text = host_err_text(&timed_out);
        assert!(text.contains("RESTACT_MCP_REQUEST_TIMEOUT_SECS"), "{text}");
        assert!(text.contains("7s"), "{text}");
        assert_eq!(host_err_text(&anyhow::anyhow!("connection refused")), "connection refused");
    }

    /// Build a `HostDiscovery` with no OpenAPI schemas — the M0–M4-compat shape most
    /// tests in this module want (schema-enrichment tests below construct their own
    /// `SchemaIndex` and pass `Some(&index)` explicitly instead of using this helper).
    fn hd<'a>(host: usize, name: &'a str, doc: &'a DiscoveryDoc) -> HostDiscovery<'a> {
        HostDiscovery {
            host,
            name,
            doc,
            schemas: None,
        }
    }

    /// ADR-0028 L10: a prefix splits at its LAST `/`; no head for "" and an all-head "/".
    #[test]
    fn split_prefix_edge_cases() {
        assert_eq!(split_prefix(""), ("", ""));
        assert_eq!(split_prefix("/"), ("/", ""));
        assert_eq!(split_prefix("a/b"), ("a/", "b"));
        assert_eq!(split_prefix("a/b/"), ("a/b/", ""));
        assert_eq!(split_prefix("ab"), ("", "ab"));
    }

    #[test]
    fn encoding_table() {
        assert_eq!(tool_name_for_route("docs:summarize"), "docs__summarize");
        assert_eq!(tool_name_for_route("moo/room:look"), "moo_room__look");
        assert_eq!(tool_name_for_route(":bulkImport"), "__bulkImport");
        assert_eq!(tool_name_for_route("a b"), "a-b");
        assert_eq!(tool_name_for_route("weird$chars!"), "weird-chars-");
    }

    /// The last `_` plus 16 lowercase hex characters, or `None`.
    fn hex16_suffix(name: &str) -> Option<&str> {
        let (_, tail) = name.rsplit_once('_')?;
        (tail.len() == 16 && tail.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))).then_some(tail)
    }

    #[test]
    fn truncation_over_128_chars_is_stable_and_hash_suffixed() {
        let long_route = format!("docs:{}", "x".repeat(200));
        let name = tool_name_for_route(&long_route);
        assert!(name.chars().count() <= MAX_NAME_LEN, "name: {name}");
        // The first 16 hex characters of SHA-256 over the route string; a change of hash
        // function changes every long name, so the value is pinned.
        assert_eq!(hex16_suffix(&name), Some("bc4e8bd4bfd2e898"), "name: {name}");
        assert_eq!(name, tool_name_for_route(&long_route));
    }

    #[test]
    fn two_long_routes_sharing_their_first_111_encoded_chars_get_distinct_names() {
        let a = format!("docs:{}", "x".repeat(200));
        let b = format!("docs:{}", "y".repeat(200));
        let (na, nb) = (tool_name_for_route(&a), tool_name_for_route(&b));
        assert_ne!(na, nb);
        assert_eq!(hex16_suffix(&na), Some("bc4e8bd4bfd2e898"), "name: {na}");
        assert_eq!(hex16_suffix(&nb), Some("df680c7ec40bbf1f"), "name: {nb}");
        assert!(na.chars().count() <= MAX_NAME_LEN && nb.chars().count() <= MAX_NAME_LEN);
    }

    fn doc_with_routes(routes: &[(&str, VerbKind)]) -> DiscoveryDoc {
        let verbs = routes
            .iter()
            .map(|(route, kind)| {
                let kind_str = match kind {
                    VerbKind::Function => "function",
                    VerbKind::Action => "action",
                };
                serde_json::json!({
                    "route": route,
                    "verb": {"name": "x", "kind": kind_str}
                })
            })
            .collect::<Vec<_>>();
        let json = serde_json::json!({"service": {}, "verbs": verbs});
        serde_json::from_value(json).unwrap()
    }

    // --- resolve_route_kind: template-aware resolution -------------------

    #[test]
    fn resolve_route_kind_exact_match_still_resolves() {
        let doc = doc_with_routes(&[("demo:shout", VerbKind::Function)]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert_eq!(
            catalog.resolve_route_kind(0, "demo:shout"),
            RouteKind::Kind(VerbKind::Function)
        );
    }

    /// The exact bug this fix closes: `ws/{id}:rowCreate` is discovery's only spelling
    /// of the route, but every real caller has a CONCRETE route in hand
    /// (`ws/m11fixture:rowCreate`) — that must resolve without the caller ever spelling
    /// out the literal template.
    #[test]
    fn resolve_route_kind_matches_a_concrete_route_against_a_wildcard_template() {
        let doc = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert_eq!(
            catalog.resolve_route_kind(0, "ws/m11fixture:rowCreate"),
            RouteKind::Kind(VerbKind::Action)
        );
    }

    #[test]
    fn resolve_route_kind_no_match_is_none_on_verb_tail_or_segment_count_mismatch() {
        let doc = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        // Different verb tail.
        assert_eq!(catalog.resolve_route_kind(0, "ws/m11fixture:rowDelete"), RouteKind::NoMatch);
        // Different segment count.
        assert_eq!(
            catalog.resolve_route_kind(0, "ws/m11fixture/extra:rowCreate"),
            RouteKind::NoMatch
        );
    }

    /// An unbound route (`:verb`) must never match a bound template — zero segments is
    /// not a valid instantiation of a one-`{param}`-segment template.
    #[test]
    fn resolve_route_kind_does_not_match_an_unbound_route_against_a_bound_template() {
        let doc = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert_eq!(catalog.resolve_route_kind(0, ":rowCreate"), RouteKind::NoMatch);
    }

    /// A concrete entry discovery ALSO happens to advertise directly wins over any
    /// wildcard template that would structurally also match it — deliberately given the
    /// "wrong" kind here so the assertion proves which one actually won, not just that
    /// something resolved.
    #[test]
    fn resolve_route_kind_prefers_an_exact_entry_over_a_template_match_on_a_tie() {
        let doc = doc_with_routes(&[
            ("ws/{id}:rowCreate", VerbKind::Action),
            ("ws/m11fixture:rowCreate", VerbKind::Function),
        ]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert_eq!(
            catalog.resolve_route_kind(0, "ws/m11fixture:rowCreate"),
            RouteKind::Kind(VerbKind::Function)
        );
    }

    /// Two different templates can structurally match the same concrete route
    /// (`{a}/y:go` and `x/{b}:go` both match `x/y:go`). When they agree on `kind` the
    /// route resolves anyway — only the HTTP method matters here, and the concrete
    /// route (not either template's spelling) is what actually gets forwarded.
    #[test]
    fn resolve_route_kind_resolves_when_multiple_matching_templates_agree_on_kind() {
        let doc = doc_with_routes(&[
            ("{a}/y:go", VerbKind::Action),
            ("x/{b}:go", VerbKind::Action),
        ]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert_eq!(catalog.resolve_route_kind(0, "x/y:go"), RouteKind::Kind(VerbKind::Action));
    }

    /// Two templates that both match one concrete route and disagree on kind are not
    /// ambiguous: the host resolves them by comparing segment by segment from the left, and at
    /// the first segment where one has a literal and the other a placeholder the literal wins.
    /// `x/{b}:go` wins over `{a}/y:go` for `x/y:go`, whichever order discovery lists them in.
    #[test]
    fn resolve_route_kind_follows_the_leftmost_literal_when_templates_disagree_on_kind() {
        for flip in [false, true] {
            let mut routes = [
                ("{a}/y:go", VerbKind::Function),
                ("x/{b}:go", VerbKind::Action),
            ];
            if flip {
                routes.reverse();
            }
            let doc = doc_with_routes(&routes);
            let docs = vec![hd(0, "default", &doc)];
            let catalog = build_catalog(&docs, false, true, true);
            assert_eq!(
                catalog.resolve_route_kind(0, "x/y:go"),
                RouteKind::Kind(VerbKind::Action),
                "the template with the earlier literal decides (listed flipped: {flip})"
            );
        }
    }

    /// A literal further right never outranks an earlier one, however many literals the
    /// other template has: `a/b/{p}/{q}:go` beats `a/{p}/c/d:go` for `a/b/c/d:go`.
    #[test]
    fn resolve_route_kind_an_earlier_literal_beats_more_literals_further_right() {
        for flip in [false, true] {
            let mut routes = [
                ("a/b/{p}/{q}:go", VerbKind::Function),
                ("a/{p}/c/d:go", VerbKind::Action),
            ];
            if flip {
                routes.reverse();
            }
            let doc = doc_with_routes(&routes);
            let docs = vec![hd(0, "default", &doc)];
            let catalog = build_catalog(&docs, false, true, true);
            assert_eq!(
                catalog.resolve_route_kind(0, "a/b/c/d:go"),
                RouteKind::Kind(VerbKind::Function),
                "listed flipped: {flip}"
            );
        }
    }

    #[test]
    fn resolve_route_kind_is_scoped_to_the_given_host() {
        let doc_a = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let doc_b = doc_with_routes(&[("ws/{id}:rowCreate", VerbKind::Action)]);
        let docs = vec![hd(0, "alpha", &doc_a), hd(1, "beta", &doc_b)];
        let catalog = build_catalog(&docs, true, true, true);
        assert_eq!(
            catalog.resolve_route_kind(0, "ws/m11fixture:rowCreate"),
            RouteKind::Kind(VerbKind::Action)
        );
        assert_eq!(catalog.resolve_route_kind(7, "ws/m11fixture:rowCreate"), RouteKind::NoMatch);
    }

    #[test]
    fn route_matches_template_directly() {
        assert!(route_matches_template(
            "ws/m11fixture:rowCreate",
            "ws/{id}:rowCreate"
        ));
        assert!(!route_matches_template(
            "ws/m11fixture:rowDelete",
            "ws/{id}:rowCreate"
        ));
        assert!(!route_matches_template(
            "ws/m11fixture/extra:rowCreate",
            "ws/{id}:rowCreate"
        ));
        // Degrades to plain equality when the candidate has no placeholder.
        assert!(route_matches_template("demo:shout", "demo:shout"));
        assert!(!route_matches_template("demo:shout", "demo:save"));
        // A bare `{}` is not a placeholder — must match literally.
        assert!(!route_matches_template("demo/x:go", "demo/{}:go"));
        assert!(route_matches_template("demo/{}:go", "demo/{}:go"));
    }

    #[test]
    fn every_generated_name_matches_the_mcp_name_alphabet() {
        let routes: Vec<(&str, VerbKind)> = vec![
            ("docs:summarize", VerbKind::Function),
            ("moo/room:look", VerbKind::Function),
            (":bulkImport", VerbKind::Action),
            ("weird$chars!:go", VerbKind::Action),
        ];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        let name_re = |s: &str| {
            !s.is_empty()
                && s.len() <= 128
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        for tool in &catalog.tools {
            assert!(
                name_re(&tool.name),
                "name '{}' fails alphabet check",
                tool.name
            );
        }
    }

    /// Every discovered-route tool name mapped to its route (built-ins are not in `by_name`).
    fn name_to_route(catalog: &Catalog) -> std::collections::BTreeMap<String, String> {
        catalog.by_name.iter().map(|(n, e)| (n.clone(), e.route.clone())).collect()
    }

    fn catalog_of(routes: &[&str]) -> Catalog {
        let routes: Vec<(&str, VerbKind)> = routes.iter().map(|r| (*r, VerbKind::Function)).collect();
        let doc = doc_with_routes(&routes);
        build_catalog(&[hd(0, "default", &doc)], false, true, true)
    }

    // Both encode to `team-x_y__run`; `-` sorts before `.`, so the second sorts first.
    const VICTIM: &str = "team.x/y:run";
    const SQUATTER: &str = "team-x/y:run";
    const SHARED_BASE: &str = "team-x_y__run";

    #[test]
    fn a_colliding_route_never_takes_over_a_name_another_route_held() {
        let before = name_to_route(&catalog_of(&[VICTIM]));
        assert_eq!(before.get(SHARED_BASE).map(String::as_str), Some(VICTIM), "setup: alone it holds the bare name");

        let after = name_to_route(&catalog_of(&[VICTIM, SQUATTER]));
        assert_ne!(after.get(SHARED_BASE).map(String::as_str), Some(SQUATTER));
        for (name, route) in &after {
            if let Some(held) = before.get(name) {
                assert_eq!(held, route, "name {name} moved to a different route");
            }
        }
        // Both routes stay reachable, each under its own name.
        let routes: Vec<&str> = after.values().map(String::as_str).collect();
        assert!(routes.contains(&VICTIM) && routes.contains(&SQUATTER), "{after:?}");
    }

    const VICTIM_CONTESTED: &str = "team-x_y__run_99d9192ccf366d42";

    /// No name in `after` may map to a route other than the one it mapped to in `before`.
    fn assert_no_name_moves(before: &std::collections::BTreeMap<String, String>, after: &std::collections::BTreeMap<String, String>) {
        for (name, route) in after {
            if let Some(held) = before.get(name) {
                assert_eq!(held, route, "name {name} moved to a different route");
            }
        }
    }

    #[test]
    fn a_route_whose_plain_name_equals_a_contested_name_cannot_take_it_over() {
        let before = name_to_route(&catalog_of(&[VICTIM, SQUATTER]));
        assert_eq!(before.get(VICTIM_CONTESTED).map(String::as_str), Some(VICTIM), "setup");

        // Its plain encoding is exactly the victim's contested name.
        let third = "team-x/y:run_99d9192ccf366d42";
        assert_eq!(tool_name_for_route(third), VICTIM_CONTESTED, "setup: the plain encodings tie");
        let after = name_to_route(&catalog_of(&[VICTIM, SQUATTER, third]));
        assert_no_name_moves(&before, &after);
        assert_eq!(after.get(VICTIM_CONTESTED).map(String::as_str), Some(VICTIM), "{after:?}");
        // Order of the set does not matter either.
        let reordered = name_to_route(&catalog_of(&[third, SQUATTER, VICTIM]));
        assert_eq!(after, reordered);
    }

    #[test]
    fn a_long_path_route_cannot_reach_a_contested_name_through_the_trim() {
        // The victim's contested name is its 111-character trimmed base plus the hash; a route
        // whose plain name is that exact string reaches it on the reference host's long paths.
        let path = "p".repeat(103);
        let victim = format!("team.x/{path}:run");
        let squatter = format!("team-x/{path}:run");
        let victim_name = format!("team-x_{path}__f3d35c2490179f04");
        let third = format!("team-x/{path}:f3d35c2490179f04");
        assert_eq!(tool_name_for_route(&third), victim_name, "setup: the plain encodings tie");

        let before = name_to_route(&catalog_of(&[&victim, &squatter]));
        assert_eq!(before.get(&victim_name), Some(&victim), "setup: {before:?}");
        let after = name_to_route(&catalog_of(&[&victim, &squatter, &third]));
        assert_no_name_moves(&before, &after);
        assert_eq!(after.get(&victim_name), Some(&victim), "{after:?}");
    }

    #[test]
    fn a_plain_name_ending_in_underscore_and_16_hex_is_always_suffixed() {
        for (route, plain, hash) in [
            ("x:0123456789abcdef", "x__0123456789abcdef", "f8295051ef9870d5"),
            ("x/0123456789abcdef", "x_0123456789abcdef", "ed301c0bf14626d7"),
        ] {
            assert_eq!(tool_name_for_route(route), plain, "setup");
            let names = name_to_route(&catalog_of(&[route]));
            assert!(!names.contains_key(plain), "{plain} is listed bare: {names:?}");
            assert_eq!(names.get(&format!("{plain}_{hash}")).map(String::as_str), Some(route), "{names:?}");
        }
    }

    #[test]
    fn contested_routes_get_base_plus_a_16_hex_sha256_prefix_of_the_route() {
        let names = name_to_route(&catalog_of(&[VICTIM, SQUATTER]));
        assert!(!names.contains_key(SHARED_BASE), "no route keeps a contested bare name: {names:?}");
        // First 16 hex characters of SHA-256 over each route string (computed with sha256sum).
        assert_eq!(names.get("team-x_y__run_99d9192ccf366d42").map(String::as_str), Some(VICTIM), "{names:?}");
        assert_eq!(names.get("team-x_y__run_9a6b6cc39d78b367").map(String::as_str), Some(SQUATTER), "{names:?}");
        // Stable across builds, whatever else is in the catalog.
        let again = name_to_route(&catalog_of(&["docs:q", SQUATTER, VICTIM]));
        assert_eq!(again.get("team-x_y__run_99d9192ccf366d42").map(String::as_str), Some(VICTIM));
    }

    #[test]
    fn two_routes_that_still_tie_on_a_final_name_are_both_unlisted() {
        // A constant hash forces two contested routes onto one final name; the real hash cannot
        // be made to collide, so the seam takes it as a parameter.
        let entries = [
            NameEntry { host_name: "default", route: VICTIM, listed: true },
            NameEntry { host_name: "default", route: SQUATTER, listed: true },
            NameEntry { host_name: "default", route: "docs:a", listed: true },
        ];
        let constant = |_: &str, _: Option<&str>| "0123456789abcdef".to_string();
        let names = assign_names(&entries, false, &constant);
        assert_eq!(names, vec![None, None, Some("docs__a".to_string())]);
        // The same entries in another order give the same answer.
        let reversed = [&entries[2], &entries[1], &entries[0]].map(|e| NameEntry {
            host_name: e.host_name,
            route: e.route,
            listed: e.listed,
        });
        assert_eq!(assign_names(&reversed, false, &constant), vec![Some("docs__a".to_string()), None, None]);
    }

    #[test]
    fn the_multi_host_suffix_hashes_the_host_name_a_newline_and_the_route() {
        // `printf 'h\nroute' | sha256sum | cut -c1-16`
        assert_eq!(route_hash("route", Some("h")), "e173987e7a8a690f");
        assert_ne!(route_hash("route", Some("h")), route_hash("route", None));
        // Two hosts serving the same route stay apart.
        assert_ne!(route_hash("route", Some("h")), route_hash("route", Some("g")));
    }

    #[test]
    fn a_contested_multi_host_name_is_host_prefixed_base_plus_the_host_route_hash() {
        // The same route on two hosts has two host-prefixed names, so it is not contested.
        let doc = doc_with_routes(&[("docs:a", VerbKind::Function)]);
        let docs = vec![hd(0, "alpha", &doc), hd(1, "beta", &doc)];
        let names = name_to_route(&build_catalog(&docs, true, true, true));
        assert!(names.contains_key("alpha--docs__a") && names.contains_key("beta--docs__a"), "{names:?}");

        // Two routes on one host that share an encoded name are both suffixed.
        let doc = doc_with_routes(&[("docs:a!b", VerbKind::Function), ("docs:a$b", VerbKind::Function)]);
        let names = name_to_route(&build_catalog(&[hd(0, "beta", &doc)], true, true, true));
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(!names.contains_key("beta--docs__a-b"), "{names:?}");
        assert!(names.keys().all(|n| n.starts_with("beta--docs__a-b_") && hex16_suffix(n).is_some()), "{names:?}");
    }

    #[test]
    fn a_route_colliding_with_a_reserved_name_is_suffixed_not_dropped_or_bare() {
        // `deploy/verb` encodes to the reserved built-in `deploy_verb`.
        let catalog = catalog_of(&["deploy/verb"]);
        let names = name_to_route(&catalog);
        assert!(!names.contains_key("deploy_verb"), "{names:?}");
        assert_eq!(names.get("deploy_verb_94015d5863be030b").map(String::as_str), Some("deploy/verb"), "{names:?}");
    }

    #[test]
    fn a_contested_name_stays_within_the_cap_by_trimming_the_base() {
        // A shared 120-character name: 137 with the suffix, 128 after the base is trimmed.
        let long = "a".repeat(119);
        let (r1, r2) = (format!("{long}!"), format!("{long}$"));
        assert_eq!(tool_name_for_route(&r1).chars().count(), 120, "setup");
        let names = name_to_route(&catalog_of(&[&r1, &r2]));
        assert_eq!(names.len(), 2, "{names:?}");
        for (name, route) in &names {
            assert_eq!(name.chars().count(), MAX_NAME_LEN, "name: {name}");
            // The hash is never the part that is trimmed.
            let hash = if *route == r1 { "12eadc8bc3a26108" } else { "25aa3c48a67278bf" };
            assert!(name.ends_with(&format!("_{hash}")), "name: {name}");
        }
    }

    #[test]
    fn schema_is_permissive_object() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];
        assert_eq!(
            tool.input_schema.get("type"),
            Some(&Value::String("object".to_string()))
        );
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn description_contains_kind_route_and_purity_line_for_functions() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(description.contains("function"));
        assert!(description.contains("docs:summarize"));
        assert!(description.contains("Pure function"));
    }

    #[test]
    fn description_omits_purity_line_for_actions() {
        let routes: Vec<(&str, VerbKind)> = vec![(":bulkImport", VerbKind::Action)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(!description.contains("Pure function"));
    }

    #[test]
    fn description_omits_host_clause_when_single_host() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(!description.contains("on host"));
    }

    #[test]
    fn description_includes_host_clause_when_multi_host() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "alpha", &doc)];
        let catalog = build_catalog(&docs, true, true, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(description.contains("on host alpha"));
    }

    /// Gating layer one (see `build_catalog`'s doc comment): `allow_deploy: false`
    /// keeps `deploy_verb`/`delete_verb` out of the built catalog entirely, so a client
    /// calling `tools/list` never sees them advertised.
    #[test]
    fn allow_deploy_false_excludes_built_ins_from_catalog() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, false, true);
        assert!(!catalog.by_name.contains_key(DEPLOY_VERB_TOOL_NAME));
        assert!(!catalog.by_name.contains_key(DELETE_VERB_TOOL_NAME));
        assert!(catalog
            .tools
            .iter()
            .all(|t| t.name != DEPLOY_VERB_TOOL_NAME && t.name != DELETE_VERB_TOOL_NAME));
    }

    /// `allow_deploy: true` includes both built-ins in `tools/list`'s output — but
    /// never in `by_name` (see `build_catalog`'s inline comment on why): `call_tool`
    /// dispatches these by literal name before ever consulting the catalog.
    #[test]
    fn allow_deploy_true_includes_built_ins_in_tools_list_but_not_by_name() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        assert!(catalog
            .tools
            .iter()
            .any(|t| t.name == DEPLOY_VERB_TOOL_NAME));
        assert!(catalog
            .tools
            .iter()
            .any(|t| t.name == DELETE_VERB_TOOL_NAME));
        assert!(!catalog.by_name.contains_key(DEPLOY_VERB_TOOL_NAME));
        assert!(!catalog.by_name.contains_key(DELETE_VERB_TOOL_NAME));
    }

    /// `deploy_verb`'s input schema is a real JSON Schema, not the permissive
    /// `{type: object, additionalProperties: true}` every discovered verb gets — this
    /// asserts the actual schema JSON, not just "some schema exists".
    #[test]
    fn deploy_verb_schema_has_required_fields_and_forbids_extras() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == DEPLOY_VERB_TOOL_NAME)
            .unwrap();

        assert_eq!(
            tool.input_schema.get("type"),
            Some(&Value::String("object".to_string()))
        );
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        let required: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
        assert_eq!(required, vec!["object", "verb", "kind", "source"]);
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        for key in [
            "object", "verb", "kind", "language", "source", "calls", "produces",
        ] {
            assert!(
                properties.contains_key(key),
                "missing property '{key}' in deploy_verb schema"
            );
            assert!(
                properties[key].get("description").is_some(),
                "property '{key}' has no description"
            );
        }
    }

    /// Same shape check for `delete_verb` — smaller schema, only `object`/`verb`.
    #[test]
    fn delete_verb_schema_has_required_fields_and_forbids_extras() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == DELETE_VERB_TOOL_NAME)
            .unwrap();

        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        let required: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
        assert_eq!(required, vec!["object", "verb"]);
    }

    // --- M4: multi-host tool name prefixing ------------------------------------------

    #[test]
    fn multi_host_catalog_prefixes_discovered_tool_names_with_host() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let alpha_doc = doc_with_routes(&routes);
        let beta_doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "alpha", &alpha_doc), hd(1, "beta", &beta_doc)];
        let catalog = build_catalog(&docs, true, true, true);

        let names: Vec<&str> = catalog.tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(
            names.contains(&"alpha--docs__summarize"),
            "names: {names:?}"
        );
        assert!(names.contains(&"beta--docs__summarize"), "names: {names:?}");
    }

    #[test]
    fn multi_host_catalog_keeps_builtins_unprefixed_and_present_once() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "alpha", &doc), hd(1, "beta", &doc)];
        let catalog = build_catalog(&docs, true, true, true);

        assert_eq!(
            catalog
                .tools
                .iter()
                .filter(|t| t.name == DEPLOY_VERB_TOOL_NAME)
                .count(),
            1
        );
        assert_eq!(
            catalog
                .tools
                .iter()
                .filter(|t| t.name == DELETE_VERB_TOOL_NAME)
                .count(),
            1
        );
    }

    #[test]
    fn single_host_catalog_tool_names_stay_unprefixed() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        assert!(catalog.tools.iter().any(|t| t.name == "docs__summarize"));
    }

    #[test]
    fn multi_host_long_route_name_stays_within_cap_and_unique() {
        let long_route = format!("docs:{}", "x".repeat(200));
        let name = build_tool_name(&long_route, Some("alpha"));
        assert!(name.chars().count() <= MAX_NAME_LEN, "name: {name}");
        assert!(name.starts_with("alpha--"));
        assert!(name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

        // Same route -> same name, every time (stable hash suffix).
        assert_eq!(name, build_tool_name(&long_route, Some("alpha")));

        // A different long route sharing the same encoded prefix does NOT collide.
        let other_route = format!("docs:{}", "y".repeat(200));
        let other_name = build_tool_name(&other_route, Some("alpha"));
        assert_ne!(name, other_name);
    }

    // --- M4: built-ins' `host` schema property ---------------------------------------

    #[test]
    fn single_host_deploy_and_delete_verb_schemas_have_no_host_property() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for tool_name in [DEPLOY_VERB_TOOL_NAME, DELETE_VERB_TOOL_NAME] {
            let tool = catalog.tools.iter().find(|t| t.name == tool_name).unwrap();
            let properties = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap();
            assert!(
                !properties.contains_key("host"),
                "{tool_name} schema unexpectedly has a 'host' property"
            );
        }
    }

    #[test]
    fn multi_host_deploy_and_delete_verb_schemas_gain_a_host_property_defaulting_to_the_first_host()
    {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "alpha", &doc), hd(1, "beta", &doc)];
        let catalog = build_catalog(&docs, true, true, true);

        for tool_name in [DEPLOY_VERB_TOOL_NAME, DELETE_VERB_TOOL_NAME] {
            let tool = catalog.tools.iter().find(|t| t.name == tool_name).unwrap();
            let properties = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap();
            let host_property = properties
                .get("host")
                .unwrap_or_else(|| panic!("{tool_name} schema missing 'host' property"));
            assert_eq!(
                host_property.get("enum"),
                Some(&serde_json::json!(["alpha", "beta"]))
            );
            assert!(host_property
                .get("description")
                .and_then(Value::as_str)
                .unwrap()
                .contains("alpha"));
            // `host` is optional (defaults to the first host) — never in `required`.
            let required = tool
                .input_schema
                .get("required")
                .and_then(Value::as_array)
                .unwrap();
            assert!(!required.iter().any(|v| v == "host"));
        }
    }

    // --- M5: OpenAPI-derived schemas + tool annotations ------------------------------

    /// A minimal `SchemaIndex` with one function route (`docs:summarize`) carrying
    /// both an input and an output schema — built directly from a hand-written
    /// OpenAPI-shaped `Value` via `SchemaIndex::build` (`pub(crate)` for exactly this;
    /// see its doc comment), so this test doesn't need `openapi.rs`'s file/URL loading
    /// plumbing at all.
    fn schema_index_with_docs_summarize() -> SchemaIndex {
        let doc = serde_json::json!({
            "paths": {
                "/v1/docs:summarize": {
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

    #[test]
    fn discovered_function_gets_the_enriched_input_and_output_schema_when_lookup_hits() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let index = schema_index_with_docs_summarize();
        let docs = vec![HostDiscovery {
            host: 0,
            name: "default",
            doc: &doc,
            schemas: Some(&index),
        }];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert_eq!(
            tool.input_schema
                .get("properties")
                .and_then(|p| p.get("maxSentences")),
            Some(&serde_json::json!({"type": "integer"}))
        );
        let output = tool
            .output_schema
            .as_ref()
            .expect("output_schema must be Some");
        assert_eq!(
            output.get("properties").and_then(|p| p.get("summary")),
            Some(&serde_json::json!({"type": "string"}))
        );
    }

    #[test]
    fn discovered_route_falls_back_to_permissive_schema_when_lookup_misses() {
        // The index has schemas for "docs:summarize" only — a DIFFERENT route with a
        // schema index configured (but no entry of its own) must still fall back to
        // the permissive schema, not panic or produce a missing/null schema.
        let routes: Vec<(&str, VerbKind)> = vec![("docs:other", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let index = schema_index_with_docs_summarize();
        let docs = vec![HostDiscovery {
            host: 0,
            name: "default",
            doc: &doc,
            schemas: Some(&index),
        }];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(true))
        );
        assert!(tool.output_schema.is_none());
    }

    #[test]
    fn function_tool_gets_read_only_and_idempotent_annotations() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        let annotations = tool
            .annotations
            .as_ref()
            .expect("function must have annotations");
        assert_eq!(annotations.read_only_hint, Some(true));
        assert_eq!(annotations.idempotent_hint, Some(true));
        assert_eq!(annotations.destructive_hint, None);
        assert_eq!(annotations.open_world_hint, None);
    }

    #[test]
    fn action_tool_has_no_annotations_at_all() {
        let routes: Vec<(&str, VerbKind)> = vec![(":bulkImport", VerbKind::Action)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert!(tool.annotations.is_none());
    }

    #[test]
    fn deploy_and_delete_verb_tools_get_the_pinned_destructive_annotations() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for tool_name in [DEPLOY_VERB_TOOL_NAME, DELETE_VERB_TOOL_NAME] {
            let tool = catalog.tools.iter().find(|t| t.name == tool_name).unwrap();
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{tool_name} must have annotations"));
            assert_eq!(annotations.destructive_hint, Some(true));
            assert_eq!(annotations.idempotent_hint, Some(true));
            assert_eq!(annotations.open_world_hint, Some(false));
        }
    }

    #[test]
    fn deploy_verb_description_contains_the_input_contract_and_the_guide_uri() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == DEPLOY_VERB_TOOL_NAME)
            .unwrap();
        let description = tool.description.as_deref().unwrap();

        assert!(description.contains(guide::GUIDE_URI));
        assert!(description.contains("UTF-8 string"));
        assert!(description.contains("JSON-stringified"));
    }

    #[test]
    fn deploy_verb_verb_property_description_contains_the_name_grammar() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == DEPLOY_VERB_TOOL_NAME)
            .unwrap();
        let verb_property = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap()
            .get("verb")
            .unwrap();
        let description = verb_property
            .get("description")
            .and_then(Value::as_str)
            .unwrap();

        assert!(description.contains("camelCase"));
        assert!(description.contains("lowercase"));
        assert!(description.contains("get"));
        assert!(description.contains("on*") || description.to_lowercase().contains("on\""));
    }

    /// Single-host M2 compat: with `schemas: None` on every host (the M0–M4 shape,
    /// unchanged in M5 unless an operator opts into `RESTACT_MCP_OPENAPI`), a discovered
    /// tool's `input_schema`/`output_schema` are byte-identical to pre-M5 behavior
    /// (permissive schema, no `output_schema`) — the ONLY M5 additions visible here
    /// are the new annotations (functions) and the extended `deploy_verb` description,
    /// both covered by the tests above.
    #[test]
    fn single_host_m2_compat_schemas_none_keeps_permissive_schema_and_no_output_schema() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert_eq!(
            tool.input_schema.get("type"),
            Some(&Value::String("object".to_string()))
        );
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(true))
        );
        assert!(tool.output_schema.is_none());
    }

    // --- M7: data-plane built-in tools ------------------------------------------------

    fn find_tool<'a>(catalog: &'a Catalog, name: &str) -> &'a Tool {
        catalog
            .tools
            .iter()
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("tool '{name}' missing from catalog"))
    }

    #[test]
    fn allow_data_writes_true_includes_all_four_data_tools_but_not_in_by_name() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for name in [
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
        ] {
            assert!(
                catalog.tools.iter().any(|t| t.name == name),
                "{name} missing from tools/list"
            );
            assert!(
                !catalog.by_name.contains_key(name),
                "{name} unexpectedly in by_name"
            );
        }
    }

    /// `RESTACT_MCP_ALLOW_DATA_WRITES=false` (layer one — see `build_catalog`'s doc
    /// comment): `put_object`/`delete_object` are omitted from the catalog entirely, but
    /// the two reads stay present — independent of `allow_deploy`.
    #[test]
    fn allow_data_writes_false_excludes_only_the_two_write_tools() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, false);

        assert!(catalog
            .tools
            .iter()
            .any(|t| t.name == LIST_OBJECTS_TOOL_NAME));
        assert!(catalog.tools.iter().any(|t| t.name == GET_OBJECT_TOOL_NAME));
        assert!(!catalog.tools.iter().any(|t| t.name == PUT_OBJECT_TOOL_NAME));
        assert!(!catalog
            .tools
            .iter()
            .any(|t| t.name == DELETE_OBJECT_TOOL_NAME));
    }

    /// `allow_deploy: false` must not affect the data-plane tools at all — the two gates
    /// are independent (see `build_catalog`'s doc comment).
    #[test]
    fn allow_deploy_false_still_includes_the_data_tools() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, false, true);

        for name in [
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
        ] {
            assert!(
                catalog.tools.iter().any(|t| t.name == name),
                "{name} missing"
            );
        }
    }

    #[test]
    fn list_objects_schema_has_no_required_fields_and_forbids_extras() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, LIST_OBJECTS_TOOL_NAME);

        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert!(required.is_empty());
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        for key in ["prefix", "pageSize", "pageToken"] {
            assert!(properties.contains_key(key), "missing property '{key}'");
            assert!(properties[key].get("description").is_some());
        }
    }

    #[test]
    fn get_object_schema_requires_path() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, GET_OBJECT_TOOL_NAME);

        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(required, &vec![Value::String("path".to_string())]);
    }

    #[test]
    fn put_object_schema_requires_path_and_value() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, PUT_OBJECT_TOOL_NAME);

        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        let required: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
        assert_eq!(required, vec!["path", "value"]);
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(
            properties["value"].get("type"),
            Some(&Value::String("object".to_string()))
        );
    }

    #[test]
    fn delete_object_schema_requires_path() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, DELETE_OBJECT_TOOL_NAME);

        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(required, &vec![Value::String("path".to_string())]);
    }

    #[test]
    fn list_objects_and_get_object_are_read_only_and_idempotent() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for name in [LIST_OBJECTS_TOOL_NAME, GET_OBJECT_TOOL_NAME] {
            let tool = find_tool(&catalog, name);
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} must have annotations"));
            assert_eq!(annotations.read_only_hint, Some(true), "{name}");
            assert_eq!(annotations.idempotent_hint, Some(true), "{name}");
        }
    }

    #[test]
    fn put_object_is_not_read_only() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, PUT_OBJECT_TOOL_NAME);
        let annotations = tool.annotations.as_ref().unwrap();
        assert_ne!(annotations.read_only_hint, Some(true));
    }

    #[test]
    fn delete_object_is_destructive() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, DELETE_OBJECT_TOOL_NAME);
        let annotations = tool.annotations.as_ref().unwrap();
        assert_eq!(annotations.destructive_hint, Some(true));
    }

    #[test]
    fn all_four_data_tool_descriptions_name_the_spec_resource() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for name in [
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
        ] {
            let tool = find_tool(&catalog, name);
            let description = tool.description.as_deref().unwrap();
            assert!(
                description.contains(SPEC_URI_BASE),
                "{name} description should name {SPEC_URI_BASE}: {description}"
            );
        }
    }

    #[test]
    fn put_object_description_explains_upsert_merge_semantics() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = find_tool(&catalog, PUT_OBJECT_TOOL_NAME);
        let description = tool.description.as_deref().unwrap();
        assert!(description.to_lowercase().contains("merge"));
    }

    #[test]
    fn multi_host_data_tools_gain_a_host_property() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "alpha", &doc), hd(1, "beta", &doc)];
        let catalog = build_catalog(&docs, true, true, true);

        for name in [
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
        ] {
            let tool = find_tool(&catalog, name);
            let properties = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap();
            let host_property = properties
                .get("host")
                .unwrap_or_else(|| panic!("{name} schema missing 'host' property"));
            assert_eq!(
                host_property.get("enum"),
                Some(&serde_json::json!(["alpha", "beta"]))
            );
        }
    }

    #[test]
    fn single_host_data_tools_have_no_host_property() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);

        for name in [
            LIST_OBJECTS_TOOL_NAME,
            GET_OBJECT_TOOL_NAME,
            PUT_OBJECT_TOOL_NAME,
            DELETE_OBJECT_TOOL_NAME,
        ] {
            let tool = find_tool(&catalog, name);
            let properties = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .unwrap();
            assert!(!properties.contains_key("host"));
        }
    }

    // --- M7: argument parsing -----------------------------------------------------------

    fn args_map(json: Value) -> Option<JsonObject> {
        match json {
            Value::Object(map) => Some(map),
            _ => panic!("expected a JSON object"),
        }
    }

    #[test]
    fn list_objects_args_all_absent_is_valid() {
        let args = parse_list_objects_args(None).unwrap();
        assert_eq!(args.prefix, None);
        assert_eq!(args.page_size, None);
        assert_eq!(args.page_token, None);
    }

    #[test]
    fn list_objects_args_parses_all_fields() {
        let args = parse_list_objects_args(args_map(json!({
            "prefix": "library/book",
            "pageSize": 5,
            "pageToken": "tok"
        })))
        .unwrap();
        assert_eq!(args.prefix.as_deref(), Some("library/book"));
        assert_eq!(args.page_size, Some(5));
        assert_eq!(args.page_token.as_deref(), Some("tok"));
    }

    #[test]
    fn get_object_args_missing_path_is_a_clean_invalid_params_error() {
        let err = parse_object_path_args(args_map(json!({})), GET_OBJECT_TOOL_NAME).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn get_object_args_empty_path_is_a_clean_invalid_params_error() {
        let err = parse_object_path_args(args_map(json!({"path": "  "})), GET_OBJECT_TOOL_NAME)
            .unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn get_object_args_parses_path() {
        let args = parse_object_path_args(
            args_map(json!({"path": "library/book/1"})),
            GET_OBJECT_TOOL_NAME,
        )
        .unwrap();
        assert_eq!(args.path, "library/book/1");
    }

    #[test]
    fn put_object_args_missing_value_is_a_clean_invalid_params_error() {
        let err = parse_put_object_args(args_map(json!({"path": "library/book/1"}))).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn put_object_args_parses_path_and_value() {
        let args = parse_put_object_args(args_map(json!({
            "path": "library/book/1",
            "value": {"title": "Dune"}
        })))
        .unwrap();
        assert_eq!(args.path, "library/book/1");
        assert_eq!(args.value, json!({"title": "Dune"}));
    }

    // --- M7: host-call impl (against a mock host) --------------------------------------

    use restact::testing::mock_once;
    use restact::host::HostClient;

    #[tokio::test]
    async fn list_objects_impl_forwards_page_size_and_token() {
        let body: &'static [u8] = br#"{"objects":[{"path":"library/book/1","properties":1}]}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = list_objects_impl(
            &host.with_bearer(None),
            ListObjectsArgs {
                prefix: None,
                page_size: Some(5),
                page_token: Some("tok".to_string()),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert!(captured.path.contains("pageSize=5"));
        assert!(captured.path.contains("pageToken=tok"));
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(json!({"objects":[{"path":"library/book/1","properties":1}]}))
        );
    }

    #[tokio::test]
    async fn list_objects_impl_filters_by_prefix_bridge_side() {
        let body: &'static [u8] = br#"{"objects":[
            {"path":"library/book/1","properties":1},
            {"path":"library/author/1","properties":1}
        ]}"#;
        let (url, _handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = list_objects_impl(
            &host.with_bearer(None),
            ListObjectsArgs {
                prefix: Some("library/book".to_string()),
                page_size: None,
                page_token: None,
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let structured = result.structured_content.unwrap();
        let objects = structured.get("objects").and_then(Value::as_array).unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0]["path"], "library/book/1");
    }

    #[tokio::test]
    async fn list_objects_impl_sends_the_head_and_filters_the_tail() {
        let body: &'static [u8] = br#"{"objects":[
            {"path":"library/author/1","properties":1},
            {"path":"library/book/1","properties":1}
        ]}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = list_objects_impl(
            &host.with_bearer(None),
            ListObjectsArgs {
                prefix: Some("library/b".to_string()),
                ..Default::default()
            },
            true,
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert!(
            captured.path.contains("prefix=library%2F"),
            "path was {}",
            captured.path
        );
        let structured = result.structured_content.unwrap();
        let objects = structured.get("objects").and_then(Value::as_array).unwrap();
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0]["path"], "library/book/1");
    }

    #[tokio::test]
    async fn list_objects_impl_problem_becomes_tool_error() {
        let body: &'static [u8] = br#"{"status": 403, "detail": "nope"}"#;
        let (url, _handle) =
            mock_once(403, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = list_objects_impl(&host.with_bearer(None), ListObjectsArgs::default(), false)
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn get_object_impl_reads_the_path() {
        let body: &'static [u8] = br#"{"title": "Dune"}"#;
        let (url, handle) = mock_once(200, "content-type: application/json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = get_object_impl(
            &host.with_bearer(None),
            ObjectPathArgs {
                path: "library/book/1".to_string(),
            },
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "GET");
        assert_eq!(captured.path, "/v1/library/book/1");
        assert_eq!(result.structured_content, Some(json!({"title": "Dune"})));
    }

    #[tokio::test]
    async fn get_object_impl_404_becomes_tool_error() {
        let body: &'static [u8] = br#"{"status": 404, "detail": "no object data"}"#;
        let (url, _handle) =
            mock_once(404, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = get_object_impl(
            &host.with_bearer(None),
            ObjectPathArgs {
                path: "library/book/missing".to_string(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn put_object_impl_sends_the_value_and_names_the_path_on_success() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let result = put_object_impl(
            &host.with_bearer(None),
            PutObjectArgs {
                path: "library/book/1".to_string(),
                value: json!({"title": "Dune"}),
            },
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "PUT");
        assert_eq!(captured.path, "/v1/library/book/1");
        let sent: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(sent, json!({"title": "Dune"}));
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(json!({"path": "library/book/1"}))
        );
    }

    /// restact#1017: the host answers `201 Created` to a PUT that creates the object, with an
    /// empty body; the bridge treats it as the same success as the `204` of a replace.
    #[tokio::test]
    async fn put_object_impl_treats_a_201_create_as_success() {
        let (url, handle) = mock_once(201, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let result = put_object_impl(
            &host.with_bearer(None),
            PutObjectArgs {
                path: "library/book/2".to_string(),
                value: json!({"title": "Emma"}),
            },
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "PUT");
        assert_ne!(result.is_error, Some(true), "a 201 create is a success");
        assert_eq!(result.structured_content, Some(json!({"path": "library/book/2"})));
    }

    #[tokio::test]
    async fn put_object_impl_problem_becomes_tool_error() {
        let body: &'static [u8] = br#"{"status": 403, "detail": "not the owner"}"#;
        let (url, _handle) =
            mock_once(403, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = put_object_impl(
            &host.with_bearer(None),
            PutObjectArgs {
                path: "library/book/1".to_string(),
                value: json!({"title": "Dune"}),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    #[tokio::test]
    async fn delete_object_impl_names_the_path_on_success() {
        let (url, handle) = mock_once(204, "", b"").await;
        let host = HostClient::new(&url, None).unwrap();
        let result = delete_object_impl(
            &host.with_bearer(None),
            ObjectPathArgs {
                path: "library/book/1".to_string(),
            },
        )
        .await
        .unwrap();
        let captured = handle.await.unwrap();
        assert_eq!(captured.method, "DELETE");
        assert_eq!(captured.path, "/v1/library/book/1");
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content,
            Some(json!({"path": "library/book/1"}))
        );
    }

    #[tokio::test]
    async fn delete_object_impl_problem_becomes_tool_error() {
        let body: &'static [u8] = br#"{"status": 404, "detail": "no object data"}"#;
        let (url, _handle) =
            mock_once(404, "content-type: application/problem+json\r\n", body).await;
        let host = HostClient::new(&url, None).unwrap();
        let result = delete_object_impl(
            &host.with_bearer(None),
            ObjectPathArgs {
                path: "library/book/missing".to_string(),
            },
        )
        .await
        .unwrap();
        assert_eq!(result.is_error, Some(true));
    }

    // --- M8: invoke_verb (static generic invocation built-in) --------------------------

    /// `invoke_verb` is ALWAYS in the catalog — independent of BOTH the deploy gate and
    /// the data-write gate. It grants nothing the dynamic verb tools don't already
    /// grant (invocation with the caller's own authority), and its whole reason to
    /// exist is MCP clients that cache `tools/list` at connect time and never surface
    /// post-connect dynamic tools (see DESIGN.md's M8 section).
    #[test]
    fn invoke_verb_present_even_when_deploy_and_data_writes_disabled() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, false, false);
        assert!(catalog
            .tools
            .iter()
            .any(|t| t.name == INVOKE_VERB_TOOL_NAME));
        // Like every built-in: dispatched by literal name, never via `by_name`.
        assert!(!catalog.by_name.contains_key(INVOKE_VERB_TOOL_NAME));
    }

    #[test]
    fn invoke_verb_schema_requires_route_only_and_forbids_extras() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == INVOKE_VERB_TOOL_NAME)
            .unwrap();
        assert_eq!(
            tool.input_schema.get("type"),
            Some(&Value::String("object".to_string()))
        );
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            tool.input_schema.get("required"),
            Some(&serde_json::json!(["route"]))
        );
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        assert!(properties.contains_key("route"));
        assert!(properties.contains_key("input"));
        assert!(
            !properties.contains_key("host"),
            "single-host mode must not offer a host property"
        );
    }

    #[test]
    fn multi_host_invoke_verb_schema_gains_a_host_property_like_the_other_builtins() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "alpha", &doc), hd(1, "beta", &doc)];
        let catalog = build_catalog(&docs, true, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == INVOKE_VERB_TOOL_NAME)
            .unwrap();
        let properties = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .unwrap();
        assert_eq!(
            properties.get("host").unwrap().get("enum"),
            Some(&serde_json::json!(["alpha", "beta"]))
        );
        // `host` stays optional (defaults to the first host) — never in `required`.
        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap();
        assert!(!required.iter().any(|v| v == "host"));
    }

    /// No annotations at all — mirrors the discovered-ACTION posture (M5 D5): the
    /// bridge can't know until call time whether the named route is a function or an
    /// action, and a tool spanning both may only honestly advertise its most dangerous
    /// branch's hints — an action's, which is none.
    #[test]
    fn invoke_verb_tool_has_no_annotations() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == INVOKE_VERB_TOOL_NAME)
            .unwrap();
        assert!(tool.annotations.is_none());
    }

    /// The description must teach the one workflow the tool exists for: calling a verb
    /// (especially a just-deployed one) that a client's cached tool list doesn't show.
    #[test]
    fn invoke_verb_description_names_the_just_deployed_and_cached_list_cases() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == INVOKE_VERB_TOOL_NAME)
            .unwrap();
        let description = tool.description.as_deref().unwrap();
        assert!(description.contains(DEPLOY_VERB_TOOL_NAME));
        assert!(description.contains("GET"));
        assert!(description.contains("POST"));
        assert!(description.contains("tool list"));
    }

    #[test]
    fn resolve_route_kind_resolves_per_host_and_misses_cleanly() {
        let routes_a: Vec<(&str, VerbKind)> = vec![("demo:shout", VerbKind::Function)];
        let routes_b: Vec<(&str, VerbKind)> = vec![("demo:shout", VerbKind::Action)];
        let doc_a = doc_with_routes(&routes_a);
        let doc_b = doc_with_routes(&routes_b);
        let docs = vec![hd(0, "alpha", &doc_a), hd(1, "beta", &doc_b)];
        let catalog = build_catalog(&docs, true, true, true);
        assert_eq!(
            catalog.resolve_route_kind(0, "demo:shout"),
            RouteKind::Kind(VerbKind::Function)
        );
        assert_eq!(
            catalog.resolve_route_kind(1, "demo:shout"),
            RouteKind::Kind(VerbKind::Action)
        );
        assert_eq!(catalog.resolve_route_kind(0, "demo:missing"), RouteKind::NoMatch);
    }

    #[test]
    fn parse_invoke_verb_args_missing_route_is_invalid_params() {
        let err = parse_invoke_verb_args(Some(serde_json::Map::new())).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn parse_invoke_verb_args_empty_route_is_invalid_params() {
        let mut map = serde_json::Map::new();
        map.insert("route".to_string(), json!("  "));
        let err = parse_invoke_verb_args(Some(map)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("route"));
    }

    #[test]
    fn parse_invoke_verb_args_input_is_optional() {
        let mut map = serde_json::Map::new();
        map.insert("route".to_string(), json!("demo:shout"));
        let args = parse_invoke_verb_args(Some(map)).unwrap();
        assert_eq!(args.route, "demo:shout");
        assert!(args.input.is_none());
    }

    // --- restact#78: dynamic tools for wildcard-templated routes ----------------------

    #[test]
    fn route_is_templated_detects_a_param_segment() {
        assert!(route_is_templated("ws/{id}:rowCreate"));
        assert!(route_is_templated("ws/{id}/tables/{id}:cellSet"));
        assert!(!route_is_templated("ws/m11fixture:rowCreate"));
        assert!(!route_is_templated("demo:shout"));
        assert!(!route_is_templated(":bulkImport"));
        // A bare `{}` is not a param placeholder (see `is_param_segment`).
        assert!(!route_is_templated("demo/{}:go"));
    }

    /// A templated route's own dynamic tool gains a REQUIRED `__path` property on top
    /// of the permissive default every discovered verb otherwise gets — the schema half
    /// of restact#78.
    #[test]
    fn templated_route_gets_a_required_path_property_on_the_permissive_schema() {
        let routes: Vec<(&str, VerbKind)> = vec![("ws/{id}:rowCreate", VerbKind::Action)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert_eq!(
            tool.input_schema
                .get("properties")
                .and_then(|p| p.get(PATH_PARAM_ARG_NAME))
                .and_then(|p| p.get("type")),
            Some(&json!("string"))
        );
        let required = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .expect("templated route's schema must have a required array");
        assert!(required.iter().any(|v| v == PATH_PARAM_ARG_NAME));
        // The verb's own fields are still unconstrained — only `__path` is pinned.
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(true))
        );
    }

    /// A non-templated (exact) route's schema is byte-unchanged: no `__path` property,
    /// no `required` array added where there wasn't one before.
    #[test]
    fn exact_route_schema_is_unaffected_by_the_path_param_merge() {
        let routes: Vec<(&str, VerbKind)> = vec![("demo:shout", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        assert!(tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .is_none_or(|p| !p.contains_key(PATH_PARAM_ARG_NAME)));
        assert!(tool.input_schema.get("required").is_none());
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&Value::Bool(true))
        );
    }

    /// A templated route's OpenAPI-ENRICHED schema still gains the required `__path`
    /// property merged in ON TOP of the enrichment — the "OpenAPI enrichment
    /// interaction" the issue calls out: enrichment is what makes a model pick these
    /// tools, so `__path` must survive it, not be dropped by it.
    #[test]
    fn templated_route_openapi_enrichment_merges_in_required_path_alongside_the_verbs_own_fields() {
        let routes: Vec<(&str, VerbKind)> = vec![("ws/{id}:rowCreate", VerbKind::Action)];
        let doc = doc_with_routes(&routes);
        let openapi_doc = serde_json::json!({
            "paths": {
                "/v1/ws/{id}:rowCreate": {
                    "post": {
                        "x-restact-verb": {"kind": "action"},
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object",
                            "properties": {"table": {"type": "string"}},
                            "required": ["table"]
                        }}}}
                    }
                }
            }
        });
        let index = SchemaIndex::build(&openapi_doc);
        let docs = vec![HostDiscovery {
            host: 0,
            name: "default",
            doc: &doc,
            schemas: Some(&index),
        }];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];

        // The verb's own enriched property survives.
        assert_eq!(
            tool.input_schema
                .get("properties")
                .and_then(|p| p.get("table"))
                .and_then(|p| p.get("type")),
            Some(&json!("string"))
        );
        // `__path` is merged in alongside it.
        assert_eq!(
            tool.input_schema
                .get("properties")
                .and_then(|p| p.get(PATH_PARAM_ARG_NAME))
                .and_then(|p| p.get("type")),
            Some(&json!("string"))
        );
        // Both the verb's own required field AND `__path` are required.
        let required: Vec<&str> = tool
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .expect("required array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(required.contains(&"table"));
        assert!(required.contains(&PATH_PARAM_ARG_NAME));
    }

    // --- resolve_templated_route: dispatch-side substitution ---------------------------

    #[test]
    fn resolve_templated_route_substitutes_a_single_param_and_strips_path_from_arguments() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.to_string(), json!("ws/acme"));
        args.insert("table".to_string(), json!("t1"));

        let (route, remaining) = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap();
        assert_eq!(route, "ws/acme:rowCreate");
        let remaining = remaining.unwrap();
        assert!(!remaining.contains_key(PATH_PARAM_ARG_NAME));
        assert_eq!(remaining.get("table"), Some(&json!("t1")));
    }

    /// A template with a REPEATED param name (`ws/{id}/tables/{id}`) is exactly why
    /// `__path` is a single full-path string rather than one property per `{param}`
    /// name — this proves the multi-segment substitution works end to end.
    #[test]
    fn resolve_templated_route_substitutes_multiple_segments_with_a_repeated_param_name() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.to_string(), json!("ws/acme/tables/t2"));

        let (route, _remaining) =
            resolve_templated_route("ws/{id}/tables/{id}:cellSet", Some(args)).unwrap();
        assert_eq!(route, "ws/acme/tables/t2:cellSet");
    }

    #[test]
    fn resolve_templated_route_no_arguments_at_all_is_invalid_params_naming_the_template() {
        let err = resolve_templated_route("ws/{id}:rowCreate", None).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("ws/{id}:rowCreate"));
        assert!(err.message.contains(PATH_PARAM_ARG_NAME));
    }

    #[test]
    fn resolve_templated_route_missing_path_key_is_invalid_params_naming_the_template() {
        let mut args = serde_json::Map::new();
        args.insert("table".to_string(), json!("t1"));
        let err = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("ws/{id}:rowCreate"));
    }

    #[test]
    fn resolve_templated_route_non_string_path_is_invalid_params() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.to_string(), json!(42));
        let err = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn resolve_templated_route_empty_string_path_is_invalid_params() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.to_string(), json!(""));
        let err = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    /// A `__path` that doesn't segment-match the template (wrong segment count) refuses
    /// naming both the bad value and the template — never silently forwarded.
    #[test]
    fn resolve_templated_route_mismatched_path_refuses_naming_both() {
        let mut args = serde_json::Map::new();
        args.insert(PATH_PARAM_ARG_NAME.to_string(), json!("ws/acme/extra"));
        let err = resolve_templated_route("ws/{id}:rowCreate", Some(args)).unwrap_err();
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(err.message.contains("ws/acme/extra"));
        assert!(err.message.contains("ws/{id}:rowCreate"));
    }

    #[test]
    fn merge_path_param_into_schema_is_idempotent_on_an_already_required_array() {
        let schema = exact_schema(
            {
                let mut props = serde_json::Map::new();
                props.insert("table".to_string(), json!({"type": "string"}));
                props
            },
            &["table"],
        );
        let merged = merge_path_param_into_schema(&schema, "ws/{id}:rowCreate");
        let required: Vec<&str> = merged
            .get("required")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(required, vec!["table", PATH_PARAM_ARG_NAME]);
    }

    // --- M9: flag matrix (DESIGN.md D22), compact output ----------------------------

    fn doc_with_features(features: &[&str]) -> DiscoveryDoc {
        serde_json::from_value(serde_json::json!({
            "service": {"features": features},
            "verbs": []
        }))
        .unwrap()
    }

    /// Everything the host advertises that an M9 tool could depend on, so the gate
    /// under test is the FLAG, never a missing feature.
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

    fn names(catalog: &Catalog) -> Vec<String> {
        catalog.tools.iter().map(|t| t.name.to_string()).collect()
    }

    const READ_TOOLS: [&str; 6] = [
        "get_verb",
        "verb_history",
        "get_policy",
        "host_features",
        "list_registrations",
        "get_operation",
    ];
    const ADMIN_TOOLS: [&str; 2] = ["set_verb_policy", "set_verb_props"];
    const REGISTRATION_TOOLS: [&str; 3] = [
        "create_schedule",
        "create_subscription",
        "delete_registration",
    ];
    const GATED_ARGS: [&str; 3] = ["runs_as", "invoker", "exec"];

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
    fn read_tools_are_present_with_every_gate_closed() {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_closed());
        let have = names(&catalog);
        for t in READ_TOOLS {
            assert!(
                have.iter().any(|n| n == t),
                "{t} is a read and must always be listed"
            );
        }
    }

    #[test]
    fn every_gated_tool_is_absent_with_every_gate_closed() {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_closed());
        let have = names(&catalog);
        for t in ADMIN_TOOLS
            .iter()
            .chain(REGISTRATION_TOOLS.iter())
            .chain(["put_blob", "get_blob", "rollback_verb"].iter())
        {
            assert!(
                !have.iter().any(|n| n == t),
                "{t} must be absent when its gate is closed"
            );
        }
    }

    #[test]
    fn verb_admin_flag_adds_exactly_the_admin_tools() {
        let doc = rich_doc();
        let gates = Gates {
            allow_verb_admin: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &gates,
        ));
        for t in ADMIN_TOOLS {
            assert!(
                have.iter().any(|n| n == t),
                "{t} missing with ALLOW_VERB_ADMIN"
            );
        }
        for t in REGISTRATION_TOOLS
            .iter()
            .chain(["put_blob", "get_blob"].iter())
        {
            assert!(
                !have.iter().any(|n| n == t),
                "{t} leaked through ALLOW_VERB_ADMIN"
            );
        }
    }

    fn get_blob_overwrite_state(allow_data_writes: bool) -> (bool, String) {
        let doc = rich_doc();
        let gates = Gates {
            allow_data_writes,
            file_root: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let tool = find_tool(&catalog, "get_blob");
        let listed = tool
            .input_schema
            .get("properties")
            .and_then(|p| p.as_object())
            .is_some_and(|p| p.contains_key("overwrite"));
        (listed, tool.description.clone().unwrap_or_default().to_string())
    }

    /// #1012: with data writes off get_blob is listed but offers no `overwrite`, and its
    /// description does not promise it; with them on, both are unchanged.
    #[test]
    fn get_blob_hides_overwrite_when_data_writes_are_off() {
        let (listed, description) = get_blob_overwrite_state(false);
        assert!(!listed, "overwrite must not be in get_blob's inputSchema");
        assert!(
            !description.contains("overwrite"),
            "description must not promise overwrite: {description}"
        );
    }

    #[test]
    fn get_blob_offers_overwrite_when_data_writes_are_on() {
        let (listed, description) = get_blob_overwrite_state(true);
        assert!(listed, "overwrite must be in get_blob's inputSchema");
        assert!(description.contains("overwrite"), "{description}");
    }

    #[test]
    fn registrations_flag_adds_exactly_the_registration_tools() {
        let doc = rich_doc();
        let gates = Gates {
            allow_registrations: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &gates,
        ));
        for t in REGISTRATION_TOOLS {
            assert!(
                have.iter().any(|n| n == t),
                "{t} missing with ALLOW_REGISTRATIONS"
            );
        }
        for t in ADMIN_TOOLS.iter().chain(["put_blob", "get_blob"].iter()) {
            assert!(
                !have.iter().any(|n| n == t),
                "{t} leaked through ALLOW_REGISTRATIONS"
            );
        }
    }

    #[test]
    fn registration_tools_are_absent_when_the_host_does_not_advertise_the_feature() {
        let doc = doc_with_features(&["data-plane"]);
        let gates = Gates {
            allow_registrations: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &gates,
        ));
        for t in ["create_schedule", "create_subscription"] {
            assert!(
                !have.iter().any(|n| n == t),
                "{t} needs the host's own feature as well as the flag"
            );
        }
    }

    // --- M9 task 5: registration/operation tools are discovery-gated (D27) ----------

    fn names_for(features: &[&str], gates: &Gates) -> Vec<String> {
        let doc = doc_with_features(features);
        names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            gates,
        ))
    }

    fn registrations_open() -> Gates {
        Gates {
            allow_registrations: true,
            ..all_closed()
        }
    }

    #[test]
    fn each_registration_tool_is_listed_exactly_when_its_feature_and_flag_pass() {
        // control: everything advertised + flag open lists all five
        let all = names_for(
            &["schedules", "verb-subscriptions", "async-operations"],
            &registrations_open(),
        );
        for t in [
            "create_schedule",
            "create_subscription",
            "delete_registration",
            "list_registrations",
            "get_operation",
        ] {
            assert!(all.iter().any(|n| n == t), "{t} missing: {all:?}");
        }
        // schedules alone: no subscription tool; delete and list still serve schedules
        let sched = names_for(&["schedules"], &registrations_open());
        assert!(sched.iter().any(|n| n == "create_schedule"));
        assert!(
            !sched.iter().any(|n| n == "create_subscription"),
            "{sched:?}"
        );
        assert!(sched.iter().any(|n| n == "delete_registration"));
        assert!(sched.iter().any(|n| n == "list_registrations"));
        // verb-subscriptions alone: no schedule tool
        let subs = names_for(&["verb-subscriptions"], &registrations_open());
        assert!(subs.iter().any(|n| n == "create_subscription"));
        assert!(!subs.iter().any(|n| n == "create_schedule"), "{subs:?}");
        // the SSE token is not the registration token
        let sse = names_for(&["event-subscriptions"], &registrations_open());
        assert!(
            !sse.iter().any(|n| n == "create_subscription"),
            "event-subscriptions (SSE) must not list create_subscription: {sse:?}"
        );
    }

    #[test]
    fn read_registration_tools_follow_the_host_feature_not_the_flag() {
        // flag closed, features present: the reads are listed
        let have = names_for(&["schedules", "async-operations"], &all_closed());
        assert!(have.iter().any(|n| n == "list_registrations"), "{have:?}");
        assert!(have.iter().any(|n| n == "get_operation"), "{have:?}");
        // features absent: the reads are absent, flag open or not
        for gates in [all_closed(), registrations_open()] {
            let bare = names_for(&["data-plane"], &gates);
            assert!(!bare.iter().any(|n| n == "list_registrations"), "{bare:?}");
            assert!(!bare.iter().any(|n| n == "get_operation"), "{bare:?}");
            assert!(!bare.iter().any(|n| n == "delete_registration"), "{bare:?}");
        }
        // get_operation needs async-operations specifically
        let sched = names_for(&["schedules"], &all_closed());
        assert!(!sched.iter().any(|n| n == "get_operation"), "{sched:?}");
    }

    #[test]
    fn registration_tools_declare_their_real_input_schemas() {
        let doc = rich_doc();
        let catalog =
            build_catalog_with_gates(&[hd(0, "default", &doc)], false, &registrations_open());
        let schema = |name: &str| {
            let tool = catalog
                .tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("{name} not listed"));
            let props: Vec<String> = tool
                .input_schema
                .get("properties")
                .and_then(|p| p.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let required: Vec<String> = tool
                .input_schema
                .get("required")
                .and_then(|r| r.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            (props, required)
        };
        let has = |v: &[String], k: &str| v.iter().any(|x| x == k);
        let (props, required) = schema("create_schedule");
        assert!(
            has(&props, "target") && has(&props, "intervalSeconds"),
            "{props:?}"
        );
        assert!(
            has(&required, "target") && has(&required, "intervalSeconds"),
            "{required:?}"
        );
        let (props, required) = schema("create_subscription");
        for k in ["topic", "target", "event"] {
            assert!(has(&props, k), "{k} in {props:?}");
        }
        assert!(
            has(&required, "topic") && has(&required, "target"),
            "{required:?}"
        );
        assert!(!has(&required, "event"), "event is optional");
        let (props, required) = schema("delete_registration");
        assert!(has(&props, "id") && has(&props, "kind"), "{props:?}");
        assert_eq!(required, vec!["id".to_string(), "kind".to_string()]);
        let (_, required) = schema("get_operation");
        assert_eq!(required, vec!["id".to_string()]);
    }

    #[test]
    fn get_operation_describes_the_202_body_as_the_operation_resource() {
        let doc = rich_doc();
        let catalog =
            build_catalog_with_gates(&[hd(0, "default", &doc)], false, &registrations_open());
        let tool = catalog
            .tools
            .iter()
            .find(|t| t.name == "get_operation")
            .expect("get_operation listed");
        let d = tool.description.as_deref().unwrap_or_default();
        assert!(
            !d.contains("callId") && !d.contains("statusUrl"),
            "the 202 body has neither member: {d}"
        );
        assert!(d.contains("name"), "points at the body's `name` member: {d}");
    }

    #[test]
    fn blob_tools_need_the_binary_values_feature_as_well_as_the_flags() {
        let both = Gates {
            file_root: true,
            allow_data_writes: true,
            ..all_closed()
        };
        // control: with the feature advertised both tools are listed
        let rich = rich_doc();
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &rich)],
            false,
            &both,
        ));
        assert!(have.iter().any(|n| n == "put_blob"));
        assert!(have.iter().any(|n| n == "get_blob"));
        // the same flags against a host that does not advertise binary-values
        let bare = doc_with_features(&["data-plane", "code-management", "object-query"]);
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &bare)],
            false,
            &both,
        ));
        for t in ["put_blob", "get_blob"] {
            assert!(
                !have.iter().any(|n| n == t),
                "{t} must be absent when binary-values is not advertised"
            );
        }
    }

    #[test]
    fn blob_tools_in_a_multi_host_catalog_follow_each_hosts_features() {
        let both = Gates {
            file_root: true,
            allow_data_writes: true,
            ..all_closed()
        };
        let rich = rich_doc();
        let bare = doc_with_features(&["data-plane"]);
        // one host advertising the feature is enough to list the tool (like the
        // registration tools), and neither advertising it is not
        let one = names(&build_catalog_with_gates(
            &[hd(0, "alpha", &bare), hd(1, "beta", &rich)],
            true,
            &both,
        ));
        assert!(one.iter().any(|n| n == "put_blob"));
        let none = names(&build_catalog_with_gates(
            &[hd(0, "alpha", &bare), hd(1, "beta", &bare)],
            true,
            &both,
        ));
        assert!(!none.iter().any(|n| n == "put_blob" || n == "get_blob"));
    }

    #[test]
    fn blob_tool_schemas_declare_the_documented_arguments() {
        let both = Gates {
            file_root: true,
            allow_data_writes: true,
            ..all_closed()
        };
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &both);
        let props_of = |name: &str| -> (Vec<String>, Vec<String>) {
            let tool = catalog.tools.iter().find(|t| t.name == name).unwrap();
            let props = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let required = tool
                .input_schema
                .get("required")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            (props, required)
        };
        let (props, required) = props_of("put_blob");
        for k in ["path", "file", "content_type"] {
            assert!(props.iter().any(|p| p == k), "put_blob lacks {k}");
            assert!(required.iter().any(|p| p == k), "put_blob must require {k}");
        }
        let (props, required) = props_of("get_blob");
        for k in ["path", "file", "overwrite", "inline"] {
            assert!(props.iter().any(|p| p == k), "get_blob lacks {k}");
        }
        for k in ["path", "file"] {
            assert!(required.iter().any(|p| p == k), "get_blob must require {k}");
        }
        assert!(!required.iter().any(|p| p == "inline" || p == "overwrite"));
    }

    #[test]
    fn blob_tools_follow_file_root_and_data_writes() {
        let doc = rich_doc();
        let root_only = Gates {
            file_root: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &root_only,
        ));
        assert!(
            have.iter().any(|n| n == "get_blob"),
            "get_blob needs FILE_ROOT only"
        );
        assert!(
            !have.iter().any(|n| n == "put_blob"),
            "put_blob also needs ALLOW_DATA_WRITES"
        );

        let both = Gates {
            file_root: true,
            allow_data_writes: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &both,
        ));
        assert!(have.iter().any(|n| n == "put_blob"));
        assert!(have.iter().any(|n| n == "get_blob"));

        let writes_only = Gates {
            allow_data_writes: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &writes_only,
        ));
        assert!(
            !have.iter().any(|n| n == "put_blob"),
            "no FILE_ROOT, no put_blob"
        );
        assert!(
            !have.iter().any(|n| n == "get_blob"),
            "no FILE_ROOT, no get_blob"
        );
    }

    #[test]
    fn rollback_verb_follows_allow_deploy() {
        let doc = rich_doc();
        let open = Gates {
            allow_deploy: true,
            ..all_closed()
        };
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &open,
        ));
        assert!(have.iter().any(|n| n == "rollback_verb"));
        let have = names(&build_catalog_with_gates(
            &[hd(0, "default", &doc)],
            false,
            &all_closed(),
        ));
        assert!(!have.iter().any(|n| n == "rollback_verb"));
    }

    fn deploy_properties(catalog: &Catalog) -> serde_json::Map<String, Value> {
        find_tool(catalog, DEPLOY_VERB_TOOL_NAME)
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap()
    }

    #[test]
    fn deploy_verb_schema_omits_gated_arguments_without_verb_admin() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = deploy_properties(&catalog);
        for key in GATED_ARGS {
            assert!(
                !props.contains_key(key),
                "'{key}' must not be in the schema without ALLOW_VERB_ADMIN"
            );
        }
        // Base args and the M9 deploy_verb additions that ride ALLOW_DEPLOY stay.
        for key in [
            "object",
            "verb",
            "kind",
            "source",
            "description",
            "if_match",
        ] {
            assert!(
                props.contains_key(key),
                "'{key}' belongs to ALLOW_DEPLOY and must stay"
            );
        }
    }

    #[test]
    fn deploy_verb_schema_gains_gated_arguments_with_verb_admin() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            allow_verb_admin: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = deploy_properties(&catalog);
        for key in GATED_ARGS {
            assert!(
                props.contains_key(key),
                "'{key}' missing with ALLOW_VERB_ADMIN"
            );
        }
        assert_eq!(
            find_tool(&catalog, DEPLOY_VERB_TOOL_NAME)
                .input_schema
                .get("additionalProperties"),
            Some(&Value::Bool(false)),
            "schema must stay closed"
        );
    }

    #[test]
    fn list_options_are_refused_naming_object_query_when_unadvertised() {
        let err = check_list_options(Some("kind=book"), None, &[]).unwrap_err();
        assert!(err.contains("object-query"), "{err}");
        let err = check_list_options(None, Some("title"), &[]).unwrap_err();
        assert!(err.contains("object-query"), "{err}");
        assert!(check_list_options(
            Some("kind=book"),
            Some("title"),
            &["object-query".to_string()]
        )
        .is_ok());
        assert!(check_list_options(None, None, &[]).is_ok());
    }

    #[test]
    fn the_object_path_hint_needs_a_same_origin_path_get_object_accepts() {
        let cases = [
            ("http://h", "/v1/a/b", Some("a/b")),
            ("http://h/api", "/api/v1/x", Some("x")),
            ("http://h/api", "/v1/x", None),
            ("http://h/api/", "/api/v1/x", Some("x")),
            ("http://h/api", "/api/operations/1", None),
            ("http://h/api", "http://h/api/v1/x", Some("x")),
            ("http://h", "/v1/../admin", None),
            ("http://h", "/v1/reports:latest", None),
            ("http://h", "/v1/a%2Fb?x=1", None),
            ("http://h", "https://h/v1/x", None),
            ("http://h", "http://other/v1/x", None),
            ("http://h", "http://u:p@h/v1/x", None),
            ("http://h", "http://h:81/v1/x", None),
            ("http://h", "http://h/v1/", None),
            ("http://h", "http://h/v1/x", Some("x")),
        ];
        for (base, location, want) in cases {
            assert_eq!(
                same_origin_object_path(location, base).as_deref(),
                want,
                "{base} {location}"
            );
        }
    }

    #[test]
    fn json_success_result_is_one_minified_text_block_plus_structured_content() {
        let body = serde_json::json!({"a": 1, "nested": {"b": [1, 2, 3]}});
        let result = json_success_result(body.clone());
        assert_eq!(
            result.content.len(),
            1,
            "exactly one content block, no summary copy"
        );
        let text = result.content[0]
            .as_text()
            .map(|t| t.text.clone())
            .unwrap_or_default();
        assert_eq!(
            text,
            body.to_string(),
            "text must be the minified body, byte for byte"
        );
        assert!(!text.contains('\n'));
        assert_eq!(result.structured_content, Some(body));
    }

    const URI: &str = "http://127.0.0.1:8080/v1/art/x";
    // PNG signature then bytes that are not valid UTF-8.
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\xfe";

    fn b64(bytes: &[u8]) -> String {
        restact::cmdargs::base64_encode(bytes)
    }

    fn only_text(r: &CallToolResult) -> &str {
        assert_eq!(r.content.len(), 1, "{r:?}");
        &r.content[0].as_text().expect("a text block").text
    }

    /// The blob shape: one embedded resource whose contents are a blob of `bytes` with `mime`.
    fn assert_blob(r: &CallToolResult, bytes: &[u8], mime: &str) {
        assert_eq!(r.content.len(), 1, "{r:?}");
        assert_eq!(r.structured_content, None);
        let res = r.content[0].as_resource().expect("a resource block");
        match &res.resource {
            rmcp::model::ResourceContents::BlobResourceContents { uri, mime_type, blob, .. } => {
                assert_eq!(uri, URI);
                assert_eq!(mime_type.as_deref(), Some(mime));
                assert_eq!(blob, &b64(bytes));
            }
            other => panic!("expected blob contents, got {other:?}"),
        }
    }

    #[test]
    fn body_result_image_is_an_image_block_with_the_exact_bytes() {
        let r = body_result(PNG, Some("image/png"), URI);
        assert_eq!(r.content.len(), 1);
        assert_eq!(r.structured_content, None);
        let img = r.content[0].as_image().expect("an image block");
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(img.data, b64(PNG));
        assert_ne!(r.is_error, Some(true));
    }

    #[test]
    fn body_result_audio_is_an_audio_block() {
        let r = body_result(b"RIFF\xff\xfe", Some("audio/wav"), URI);
        let a = r.content[0].as_audio().expect("an audio block");
        assert_eq!(a.mime_type, "audio/wav");
        assert_eq!(a.data, b64(b"RIFF\xff\xfe"));
    }

    #[test]
    fn body_result_other_binary_is_a_blob_with_the_content_type_verbatim() {
        let pdf = b"%PDF-1.7\xff\xfe";
        assert_blob(&body_result(pdf, Some("application/pdf; v=1"), URI), pdf, "application/pdf; v=1");
    }

    #[test]
    fn body_result_text_is_one_unchanged_text_block_without_structured_content() {
        let r = body_result(b"42", Some("text/plain"), URI);
        assert_eq!(only_text(&r), "42");
        assert_eq!(r.structured_content, None);
        let r = body_result(b"  {\"a\": 1}\n", Some("text/plain; charset=utf-8"), URI);
        assert_eq!(only_text(&r), "  {\"a\": 1}\n", "text is never re-serialised");
        assert_eq!(r.structured_content, None);
    }

    #[test]
    fn body_result_invalid_utf8_declared_text_is_a_blob() {
        let bad = b"caf\xe9";
        assert_blob(
            &body_result(bad, Some("text/plain; charset=utf-8"), URI),
            bad,
            "text/plain; charset=utf-8",
        );
    }

    #[test]
    fn body_result_json_object_is_structured_plus_one_exact_text_block() {
        for ct in ["application/json", "application/problem+json; charset=utf-8"] {
            let r = body_result(b"{ \"a\" : 1 }", Some(ct), URI);
            assert_eq!(only_text(&r), "{ \"a\" : 1 }", "the body text is exactly as received: {ct}");
            assert_eq!(r.structured_content, Some(json!({"a": 1})), "{ct}");
        }
    }

    #[test]
    fn body_result_unparseable_json_falls_back_to_text_then_blob() {
        let r = body_result(b"{not json", Some("application/json"), URI);
        assert_eq!(only_text(&r), "{not json");
        assert_eq!(r.structured_content, None);
        assert_blob(&body_result(b"\xff\xfe", Some("application/json"), URI), b"\xff\xfe", "application/json");
    }

    #[test]
    fn body_result_undeclared_is_classified_by_content() {
        for ct in [None, Some("application/octet-stream"), Some("Application/Octet-Stream; x=1"), Some("")] {
            let r = body_result(br#"{"a":1}"#, ct, URI);
            assert_eq!(r.structured_content, Some(json!({"a": 1})), "{ct:?}");
            assert_eq!(only_text(&r), r#"{"a":1}"#);

            let r = body_result(b"hello", ct, URI);
            assert_eq!(only_text(&r), "hello", "{ct:?}");
            assert_eq!(r.structured_content, None);

            assert_blob(&body_result(PNG, ct, URI), PNG, "application/octet-stream");
        }
    }

    #[test]
    fn body_result_never_wraps_in_dollar_raw() {
        for (bytes, ct) in [(&b"plain"[..], None), (PNG, Some("image/png")), (&b"x"[..], Some("text/plain"))] {
            let dump = format!("{:?}", body_result(bytes, ct, URI));
            assert!(!dump.contains("$raw"), "{dump}");
        }
    }

    #[test]
    fn a_tool_with_an_output_schema_errors_on_a_non_object_body() {
        for text in ["\"hi\"", "[1]", "null", r#"{"a":1,"a":2}"#, r#"{"x":{"a":1,"a":2}}"#] {
            let r = object_output_result(text.as_bytes(), Some("application/json"), "demo:x");
            assert_eq!(r.is_error, Some(true), "{text}");
            assert_eq!(r.structured_content, None);
            assert!(r.content[0].as_text().unwrap().text.contains("outputSchema"));
            assert_eq!(r.content[1].as_text().unwrap().text, text);
        }
        // Non-JSON text: the debug text is the body itself.
        let r = object_output_result(b"plain", Some("text/plain"), "demo:x");
        assert_eq!(r.is_error, Some(true));
        assert_eq!(r.content[1].as_text().unwrap().text, "plain");
        // Binary: the byte count and Content-Type, not a lossy rendering.
        let r = object_output_result(PNG, Some("image/png"), "demo:x");
        assert_eq!(r.content[1].as_text().unwrap().text, format!("{} bytes of image/png", PNG.len()));
        // A verb whose real JSON is `{"$raw": ...}` is an object, not a non-JSON fallback.
        let r = object_output_result(br#"{"$raw": "x"}"#, None, "demo:x");
        assert_ne!(r.is_error, Some(true));
        assert_eq!(r.structured_content, Some(json!({"$raw": "x"})));
        let r = object_output_result(b"{ \"a\": 1 }", Some("application/json"), "demo:x");
        assert_ne!(r.is_error, Some(true));
        assert_eq!(r.structured_content, Some(json!({"a": 1})));
        assert_eq!(only_text(&r), "{ \"a\": 1 }");
    }

    #[test]
    fn body_result_a_repeated_member_name_is_text_not_structured() {
        for ct in [Some("application/json"), None] {
            for text in [r#"{"a":1,"a":2}"#, r#"{"x":{"a":1,"a":2}}"#, r#"[{"a":1,"a":2}]"#] {
                let r = body_result(text.as_bytes(), ct, URI);
                assert_eq!(only_text(&r), text, "{ct:?}");
                assert_eq!(r.structured_content, None, "{text}");
            }
        }
    }

    #[test]
    fn body_result_a_non_object_json_body_is_one_exact_text_block() {
        let r = body_result(b"[1]", Some("application/json"), URI);
        assert_eq!(only_text(&r), "[1]");
        assert_eq!(r.structured_content, None);
    }

    #[test]
    fn body_result_media_type_is_case_insensitive_and_parameters_are_dropped_for_media_blocks() {
        let r = body_result(PNG, Some("Image/PNG; x=1"), URI);
        let img = r.content[0].as_image().expect("an image block");
        assert_eq!(img.mime_type, "image/png");
        assert_eq!(img.data, b64(PNG));
    }

    /// Only a DECLARED outputSchema marks the entry; an OpenAPI-derived one must not turn a
    /// text/HTML-returning verb into a tool error.
    #[test]
    fn only_a_declared_output_schema_enables_the_call_time_check() {
        let declared = doc_with_declared("demo:d", None, Some(json!({"type": "object"})));
        let c = build_catalog(&[hd(0, "default", &declared)], false, true, true);
        assert!(c.by_name["demo__d"].declared_output_schema);
        let plain = doc_with_declared("demo:p", None, None);
        let c = build_catalog(&[hd(0, "default", &plain)], false, true, true);
        assert!(!c.by_name["demo__p"].declared_output_schema);
        // An OpenAPI-derived outputSchema (present on the tool) is not a declared one.
        let index = schema_index_with_docs_summarize();
        let oa = doc_with_declared("docs:summarize", None, None);
        let docs = vec![HostDiscovery { host: 0, name: "default", doc: &oa, schemas: Some(&index) }];
        let c = build_catalog(&docs, false, true, true);
        assert!(c.tools[0].output_schema.is_some());
        assert!(!c.by_name["docs__summarize"].declared_output_schema);
        let non_object = doc_with_declared("demo:s", None, Some(json!({"type": "string"})));
        let c = build_catalog(&[hd(0, "default", &non_object)], false, true, true);
        assert!(!c.by_name["demo__s"].declared_output_schema);
    }

    #[test]
    fn a_wrapped_input_schema_drops_its_root_dollar_schema() {
        let w = wrap_input_schema(&json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "string"}));
        assert_eq!(w["properties"]["input"], json!({"type": "string"}));
    }

    #[test]
    fn only_an_object_body_is_structured_content() {
        for body in [json!("hi"), json!([1]), json!(3), json!(null), json!(true)] {
            let r = json_success_result(body.clone());
            assert_eq!(r.structured_content, None, "{body}");
            assert_eq!(r.content[0].as_text().unwrap().text, body.to_string());
        }
        assert_eq!(json_success_result(json!({"a": 1})).structured_content, Some(json!({"a": 1})));
    }

    #[test]
    fn relocate_refs_covers_every_schema_keyword_and_leaves_data_and_anchors() {
        let r = || json!({"$ref": "#/x"});
        let want = || json!({"$ref": "#/p/x"});
        for k in ["items", "contains", "additionalProperties", "propertyNames", "if", "then", "else",
                  "not", "unevaluatedItems", "unevaluatedProperties", "contentSchema"] {
            assert_eq!(relocate_refs(&json!({ k: r() }), "/p"), json!({ k: want() }), "{k}");
        }
        for k in ["$defs", "properties", "patternProperties", "dependentSchemas"] {
            assert_eq!(relocate_refs(&json!({ k: {"a": r()} }), "/p"), json!({ k: {"a": want()} }), "{k}");
        }
        for k in ["prefixItems", "allOf", "anyOf", "oneOf"] {
            assert_eq!(relocate_refs(&json!({ k: [r()] }), "/p"), json!({ k: [want()] }), "{k}");
        }
        assert_eq!(relocate_refs(&json!({"$ref": "#"}), "/p"), json!({"$ref": "#/p"}));
        let data = json!({"const": r(), "enum": [r()], "default": r(), "examples": [r()], "x-a": r(),
                          "$ref": "#anchor", "properties": {"$ref": "http://e/x"}});
        assert_eq!(relocate_refs(&data, "/p"), data);
    }

    #[test]
    fn if_match_is_offered_only_where_the_host_enforces_it() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            allow_data_writes: true,
            allow_verb_admin: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let has = |name: &str| {
            find_tool(&catalog, name)
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key("if_match"))
        };
        for name in ["put_object", "delete_object", "deploy_verb"] {
            assert!(has(name), "{name} is host-enforced: if_match belongs");
        }
        for name in [
            "delete_verb",
            "rollback_verb",
            "set_verb_policy",
            "set_verb_props",
            "get_object",
            "list_objects",
            "invoke_verb",
        ] {
            assert!(
                !has(name),
                "{name}: the host ignores If-Match, the schema must not offer it"
            );
        }
    }

    // --- M9 task 2: deploy_verb schema (DESIGN.md D23) ---------------------------------

    #[test]
    fn deploy_verb_schema_always_offers_the_ungated_options() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = deploy_properties(&catalog);
        for key in ["fuel", "mem_mb", "wall_ms"] {
            assert_eq!(
                props.get(key).and_then(|p| p.get("type")),
                Some(&Value::from("integer")),
                "{key} is an integer option"
            );
            assert!(
                props[key].get("minimum").is_some(),
                "{key} must not allow negatives"
            );
        }
        for key in ["compose", "object_data", "event", "llm"] {
            assert_eq!(
                props.get(key).and_then(|p| p.get("enum")),
                Some(&serde_json::json!(["deny"])),
                "{key} can only withhold: a grant is never offered"
            );
        }
        assert!(props.contains_key("description"));
        assert_eq!(
            find_tool(&catalog, DEPLOY_VERB_TOOL_NAME)
                .input_schema
                .get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        for key in GATED_ARGS {
            assert!(
                !props.contains_key(key),
                "'{key}' leaked with the gate closed"
            );
        }
    }

    #[test]
    fn deploy_verb_schema_declares_requires_as_a_string_array_without_any_gate() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = deploy_properties(&catalog);
        let requires = props.get("requires").expect("deploy_verb must declare `requires`");
        assert_eq!(requires["type"], "array", "{requires}");
        assert_eq!(requires["items"]["type"], "string", "{requires}");
    }

    #[test]
    fn deploy_verb_gated_arguments_have_the_right_shapes_and_the_d12_hazard_in_runs_as() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            allow_verb_admin: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = deploy_properties(&catalog);
        assert_eq!(props["runs_as"]["enum"], serde_json::json!(["owner", "caller"]));
        assert_eq!(props["invoker"]["type"], "boolean");
        assert_eq!(
            props["exec"]["enum"],
            serde_json::json!(["public", "owner"])
        );
        let runs_as = props["runs_as"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase();
        assert!(
            runs_as.contains("llm") && runs_as.contains("spend"),
            "the model must be warned BEFORE it calls: an owner verb that uses llm makes its \
             execute policy the spend policy of every connector it names: {runs_as}"
        );
    }

    /// M9 review N1: the `if_match` description was a garbled fragment ("sent as If-Match:
    /// the redeploy (PUT :code) of an EXISTING route. A new route is created ...").
    #[test]
    fn deploy_verb_if_match_description_is_a_readable_redeploy_only_sentence() {
        let doc = rich_doc();
        let gates = Gates {
            allow_deploy: true,
            ..all_closed()
        };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let text = deploy_properties(&catalog)["if_match"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let lower = text.to_lowercase();
        assert!(
            lower.contains("redeploy") && lower.contains("only"),
            "must say it is for a redeploy only: {text}"
        );
        assert!(
            lower.contains("new route") || lower.contains("new verb"),
            "must say what happens on a new route: {text}"
        );
        assert!(
            !text.contains("If-Match: the redeploy") && !lower.contains("if-match: the "),
            "the fragment join is back: {text}"
        );
        assert!(
            text.trim_start().starts_with(|c: char| c.is_uppercase()),
            "starts a sentence: {text}"
        );
    }

    // --- M9 task 3: verb admin tool schemas (DESIGN.md D24) -------------------------

    fn all_open() -> Gates {
        Gates {
            allow_deploy: true,
            allow_data_writes: true,
            allow_verb_admin: true,
            allow_registrations: false,
            file_root: false,
        }
    }

    fn schema_of(tool: &str) -> (Vec<String>, Vec<String>, serde_json::Map<String, Value>) {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        let t = find_tool(&catalog, tool);
        assert_eq!(
            t.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false)),
            "{tool}: an exact schema"
        );
        let props = t
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut keys: Vec<String> = props.keys().cloned().collect();
        keys.sort();
        let mut required: Vec<String> = t
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        required.sort();
        (keys, required, props)
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn get_verb_and_verb_history_schemas() {
        let (keys, required, props) = schema_of("get_verb");
        assert_eq!(keys, strings(&["object", "source", "verb"]));
        assert_eq!(required, strings(&["object", "verb"]));
        assert_eq!(props["source"]["type"], "boolean");
        let (keys, required, _) = schema_of("verb_history");
        assert_eq!(keys, strings(&["object", "verb"]));
        assert_eq!(required, strings(&["object", "verb"]));
    }

    #[test]
    fn rollback_verb_schema_takes_the_hash_triple_and_no_if_match() {
        let (keys, required, props) = schema_of("rollback_verb");
        assert_eq!(
            keys,
            strings(&[
                "object",
                "sha256",
                "sourceMediaType",
                "sourceSha256",
                "verb"
            ]),
            "exactly the host's rollback body plus the route"
        );
        assert_eq!(required, strings(&["object", "sha256", "verb"]));
        for k in ["sha256", "sourceSha256", "sourceMediaType"] {
            assert_eq!(props[k]["type"], "string", "{k}");
        }
    }

    #[test]
    fn set_verb_policy_schema_states_the_per_action_merge() {
        let (keys, required, props) = schema_of("set_verb_policy");
        assert_eq!(
            keys,
            strings(&["object", "policy", "verb"]),
            "no if_match until PR B"
        );
        assert_eq!(required, strings(&["object", "policy", "verb"]));
        assert_eq!(props["policy"]["type"], "object");
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        let description = find_tool(&catalog, "set_verb_policy")
            .description
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        assert!(
            description.contains("keeps its current value"),
            "the merge rule must be in the description the model reads: {description}"
        );
        let policy_props = props["policy"]
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for action in ["read", "execute", "write"] {
            assert!(
                policy_props.contains_key(action),
                "the policy schema must name '{action}' so the model knows it is settable"
            );
        }
    }

    /// The tool's `dataProperties` argument is the ARRAY of declarations (the bridge wraps it into
    /// the host's `{"dataProperties": [...]}` body); a schema that says `object` makes the tool unusable.
    #[test]
    fn set_verb_props_schema_declares_an_array() {
        let (keys, required, props) = schema_of("set_verb_props");
        assert_eq!(keys, strings(&["dataProperties", "object", "verb"]));
        assert_eq!(required, strings(&["dataProperties", "object", "verb"]));
        assert_eq!(props["dataProperties"]["type"], "array");
        assert!(
            props["dataProperties"].get("items").is_some(),
            "describe the declaration shape: {}",
            props["dataProperties"]
        );
        // The host refuses unknown members (#1206), so the schema lists exactly its set.
        let item = &props["dataProperties"]["items"];
        assert_eq!(item["additionalProperties"], false);
        let mut members: Vec<&str> = item["properties"].as_object().unwrap().keys().map(String::as_str).collect();
        members.sort_unstable();
        assert_eq!(members, ["acl", "default", "final", "inherit", "name", "scope", "type"]);
        assert_eq!(item["properties"]["acl"]["additionalProperties"], false);
        assert!(item["properties"]["default"].get("type").is_none(), "default takes any non-null JSON");
    }

    #[test]
    fn get_policy_schema() {
        let (keys, required, props) = schema_of("get_policy");
        assert_eq!(keys, strings(&["path", "raw"]));
        assert_eq!(required, strings(&["path"]));
        assert_eq!(props["raw"]["type"], "boolean");
    }

    /// The read tools never offer `if_match`: the host ignores it on them.
    #[test]
    fn no_verb_read_tool_offers_if_match() {
        for tool in ["get_verb", "verb_history", "get_policy"] {
            let (keys, _, _) = schema_of(tool);
            assert!(!keys.iter().any(|k| k == "if_match"), "{tool}");
        }
    }

    // --- ADR-0108 D9-D12: conditional verb management, offered only under the token ---------

    const VERB_COND: &str = "verb-conditional-requests";

    fn conditional_doc() -> DiscoveryDoc {
        doc_with_features(&[
            "data-plane",
            "code-management",
            "conditional-requests",
            VERB_COND,
            "object-query",
        ])
    }

    fn props_of(doc: &DiscoveryDoc, tool: &str) -> serde_json::Map<String, Value> {
        let catalog = build_catalog_with_gates(&[hd(0, "default", doc)], false, &all_open());
        find_tool(&catalog, tool)
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    #[test]
    fn the_four_management_writes_offer_if_match_only_when_the_token_is_advertised() {
        let with = conditional_doc();
        let without = rich_doc();
        for tool in [
            "delete_verb",
            "rollback_verb",
            "set_verb_policy",
            "set_verb_props",
        ] {
            let p = props_of(&with, tool);
            let d = p
                .get("if_match")
                .and_then(|v| v["description"].as_str())
                .unwrap_or_else(|| panic!("{tool}: if_match must be offered under the token"));
            assert!(d.contains(VERB_COND), "{tool}: names its token: {d}");
            assert!(
                !props_of(&without, tool).contains_key("if_match"),
                "{tool}: absent without the token"
            );
        }
    }

    #[test]
    fn rollback_if_match_is_described_against_the_current_head() {
        let p = props_of(&conditional_doc(), "rollback_verb");
        let d = p["if_match"]["description"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase();
        assert!(d.contains("head") || d.contains("current"), "{d}");
    }

    #[test]
    fn deploy_verb_offers_if_none_match_create_only_only_under_the_token() {
        let p = props_of(&conditional_doc(), "deploy_verb");
        let prop = p.get("if_none_match").expect("offered under the token");
        assert_eq!(prop["enum"], serde_json::json!(["*"]));
        let d = prop["description"].as_str().unwrap_or_default();
        assert!(
            d.contains(VERB_COND) && d.to_lowercase().contains("create"),
            "{d}"
        );
        assert!(!props_of(&rich_doc(), "deploy_verb").contains_key("if_none_match"));
    }

    #[test]
    fn the_deploy_if_match_description_no_longer_says_a_redeploy_with_options_is_refused_forever() {
        let p = props_of(&conditional_doc(), "deploy_verb");
        let d = p["if_match"]["description"].as_str().unwrap_or_default();
        assert!(d.contains("PUT"), "{d}");
        assert!(d.contains(VERB_COND), "names the verb-plane token: {d}");
        assert!(d.contains("refuses If-Match"), "says POST refuses it: {d}");
        assert!(!d.contains("ignores"), "no pre-8b wording: {d}");
        assert!(d.contains("get_verb") && d.contains("etags.code"), "{d}");
    }

    #[test]
    fn get_verb_description_says_it_returns_etags_under_the_token() {
        let catalog =
            build_catalog_with_gates(&[hd(0, "default", &conditional_doc())], false, &all_open());
        let d = find_tool(&catalog, "get_verb")
            .description
            .as_deref()
            .unwrap_or_default()
            .to_string();
        assert!(
            d.contains("etags") && d.contains(VERB_COND) && d.contains("if_match"),
            "{d}"
        );
    }

    /// B1: the value an agent must send is reachable, and the descriptions say where.
    #[test]
    fn every_verb_if_match_description_points_at_get_verb_etags() {
        let with = conditional_doc();
        for (tool, facet) in [
            ("delete_verb", "code"),
            ("rollback_verb", "code"),
            ("set_verb_policy", "policy"),
            ("set_verb_props", "props"),
        ] {
            let d = props_of(&with, tool)["if_match"]["description"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert!(
                d.contains("get_verb") && d.contains(&format!("etags.{facet}")),
                "{tool}: must say to pass get_verb's etags.{facet}: {d}"
            );
        }
    }

    /// Multi-host: one host advertising the token is enough to list the parameter; the
    /// per-call check against the CHOSEN host is the bridge's.
    #[test]
    fn if_match_on_management_writes_is_listed_when_any_host_advertises_the_token() {
        let a = rich_doc();
        let b = conditional_doc();
        let catalog =
            build_catalog_with_gates(&[hd(0, "a", &a), hd(1, "b", &b)], true, &all_open());
        for tool in [
            "delete_verb",
            "rollback_verb",
            "set_verb_policy",
            "set_verb_props",
        ] {
            let has = find_tool(&catalog, tool)
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| p.contains_key("if_match"));
            assert!(has, "{tool}");
        }
    }

    // --- ADR-0109 D10: get_provenance, listed on `object-provenance` only -------------------

    /// `get_provenance` is a READ tool: it follows the host's `object-provenance` token and no
    /// flag, and never the `delegated-tokens` token (the facet is usable without delegation).
    #[test]
    fn get_provenance_is_listed_exactly_when_object_provenance_is_advertised() {
        for gates in [all_closed(), all_open()] {
            let with = names_for(&["data-plane", "object-provenance"], &gates);
            assert!(
                with.iter().any(|n| n == "get_provenance"),
                "get_provenance must be listed on object-provenance, flags or not: {with:?}"
            );
            for absent in [
                vec!["data-plane"],
                vec!["data-plane", "delegated-tokens"],
                vec![],
            ] {
                let have = names_for(&absent, &gates);
                assert!(
                    !have.iter().any(|n| n == "get_provenance"),
                    "{absent:?}: get_provenance must be absent without object-provenance: {have:?}"
                );
            }
        }
    }

    fn prov_catalog(multi: bool) -> Catalog {
        let doc = doc_with_features(&["data-plane", "object-provenance"]);
        if multi {
            let docs = [hd(0, "alpha", &doc), hd(1, "beta", &doc)];
            build_catalog_with_gates(&docs, true, &all_closed())
        } else {
            build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_closed())
        }
    }

    #[test]
    fn get_provenance_schema_requires_path_only_and_forbids_extras() {
        let catalog = prov_catalog(false);
        let t = find_tool(&catalog, "get_provenance");
        assert_eq!(
            t.input_schema.get("additionalProperties"),
            Some(&Value::Bool(false))
        );
        let props = t
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, vec!["path"], "no flag, no if_match, no host (single host)");
        assert_eq!(props["path"]["type"], "string");
        let required: Vec<&str> = t
            .input_schema
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert_eq!(required, vec!["path"]);
    }

    #[test]
    fn get_provenance_is_read_only_and_idempotent_and_multi_host_gains_host() {
        let catalog = prov_catalog(false);
        let a = find_tool(&catalog, "get_provenance").annotations.clone();
        assert_eq!(a.as_ref().and_then(|a| a.read_only_hint), Some(true));
        assert_eq!(a.as_ref().and_then(|a| a.idempotent_hint), Some(true));
        let multi = prov_catalog(true);
        let has_host = find_tool(&multi, "get_provenance")
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|p| p.contains_key("host"));
        assert!(has_host, "a multi-host catalog gives every built-in a host property");
    }

    #[test]
    fn get_provenance_description_names_the_facet_and_what_it_answers() {
        let catalog = prov_catalog(false);
        let d = find_tool(&catalog, "get_provenance")
            .description
            .clone()
            .unwrap_or_default();
        assert!(d.contains("meta=provenance"), "{d}");
        assert!(d.contains("created") && d.contains("updated"), "{d}");
        assert!(d.contains("actor"), "names the actor field: {d}");
    }

    /// The tool descriptions name the stamp fields an agent should look for.
    #[test]
    fn get_verb_and_verb_history_descriptions_name_the_delegation_stamps() {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        let desc = |n: &str| find_tool(&catalog, n).description.clone().unwrap_or_default();
        let gv = desc("get_verb");
        assert!(gv.contains("boundVia"), "get_verb must name boundVia: {gv}");
        let vh = desc("verb_history");
        assert!(
            vh.contains("deployedVia"),
            "verb_history must name deployedVia: {vh}"
        );
    }

    /// The stamp fields are the ACTOR id, never a grant id and never "the subject".
    #[test]
    fn stamp_descriptions_say_actor_id_never_grant_id() {
        let doc = rich_doc();
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &all_open());
        for (tool, field) in [("get_verb", "boundVia"), ("verb_history", "deployedVia")] {
            let d = find_tool(&catalog, tool).description.clone().unwrap_or_default();
            assert!(
                d.contains("the actor id (the delegated session that acted; never a grant id)"),
                "{tool} must describe {field} as the actor id: {d}"
            );
            assert!(!d.contains("acting session's subject"), "{tool}: {d}");
        }
    }

    /// Both stamps can carry `actor`, not only `updated`.
    #[test]
    fn get_provenance_description_says_both_stamps_can_carry_actor() {
        let d = find_tool(&prov_catalog(false), "get_provenance")
            .description
            .clone()
            .unwrap_or_default();
        assert!(d.contains("either may carry `actor`"), "{d}");
    }

    // --- verb-declared schemas (ADR-0137 D8, restactd#808) ---------------------------------

    /// One-verb discovery doc whose descriptor carries the given `inputSchema`/`outputSchema`.
    fn doc_with_declared(
        route: &str,
        input: Option<serde_json::Value>,
        output: Option<serde_json::Value>,
    ) -> DiscoveryDoc {
        let mut verb = serde_json::json!({"name": "x", "kind": "function"});
        if let Some(i) = input {
            verb["inputSchema"] = i;
        }
        if let Some(o) = output {
            verb["outputSchema"] = o;
        }
        serde_json::from_value(
            serde_json::json!({"service": {}, "verbs": [{"route": route, "verb": verb}]}),
        )
        .unwrap()
    }

    fn tool_input(tool: &rmcp::model::Tool) -> serde_json::Value {
        serde_json::Value::Object((*tool.input_schema).clone())
    }

    /// An object-rooted declared input schema is the tool's input schema verbatim.
    #[test]
    fn declared_object_input_schema_is_the_tool_input_schema_verbatim() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"q": {"type": "string"}},
            "required": ["q"]
        });
        let doc = doc_with_declared("demo:find", Some(schema.clone()), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name == "demo__find").unwrap();
        assert_eq!(tool_input(tool), schema);
        assert!(!catalog.by_name["demo__find"].wrapped_input);
    }

    /// A non-object root is wrapped as `{input}`; the dispatch flag is set.
    #[test]
    fn declared_string_input_schema_is_wrapped_under_input() {
        let doc = doc_with_declared("demo:echo", Some(serde_json::json!({"type": "string"})), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name == "demo__echo").unwrap();
        assert_eq!(
            tool_input(tool),
            serde_json::json!({
                "type": "object",
                "properties": {"input": {"type": "string"}},
                "required": ["input"],
                "additionalProperties": false
            })
        );
        assert!(catalog.by_name["demo__echo"].wrapped_input);
    }

    /// `true`, a type array and a root with no `type` are not object-rooted either: wrapped.
    #[test]
    fn declared_non_object_roots_of_every_shape_are_wrapped() {
        for (i, schema) in [
            serde_json::json!(true),
            serde_json::json!({"type": ["object", "null"]}),
            serde_json::json!({"properties": {"a": {"type": "string"}}}),
        ]
        .into_iter()
        .enumerate()
        {
            let route = format!("demo:w{i}");
            let doc = doc_with_declared(&route, Some(schema.clone()), None);
            let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
            let tool = catalog
                .tools
                .iter()
                .find(|t| t.name == format!("demo__w{i}"))
                .unwrap();
            assert_eq!(tool_input(tool)["properties"]["input"], schema, "{schema}");
            assert_eq!(tool_input(tool)["required"], serde_json::json!(["input"]));
            assert!(catalog.by_name[&format!("demo__w{i}")].wrapped_input, "{schema}");
        }
    }

    /// `#`-pointer refs are relocated under `/properties/input`, so they still resolve once the
    /// schema is embedded; a non-pointer `$ref`-free subtree is untouched.
    #[test]
    fn wrapping_relocates_pointer_refs_under_properties_input() {
        let schema = serde_json::json!({
            "type": "array",
            "items": {"$ref": "#/$defs/I"},
            "$defs": {"I": {"type": "object", "properties": {"n": {"$ref": "#/$defs/N"}}},
                      "N": {"type": "integer"}}
        });
        let doc = doc_with_declared("demo:many", Some(schema), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name == "demo__many").unwrap();
        let input = &tool_input(tool)["properties"]["input"];
        assert_eq!(input["items"]["$ref"], "#/properties/input/$defs/I");
        assert_eq!(
            input["$defs"]["I"]["properties"]["n"]["$ref"],
            "#/properties/input/$defs/N"
        );
        assert_eq!(input["$defs"]["N"], serde_json::json!({"type": "integer"}));
    }

    /// A root `#` ref (recursion) relocates to the input position itself.
    #[test]
    fn wrapping_relocates_a_root_self_reference() {
        let schema = serde_json::json!({
            "type": ["array", "null"], "items": {"$ref": "#"}
        });
        let doc = doc_with_declared("demo:rec", Some(schema), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name == "demo__rec").unwrap();
        assert_eq!(
            tool_input(tool)["properties"]["input"]["items"]["$ref"],
            "#/properties/input"
        );
    }

    /// An object-rooted schema is NOT relocated: its refs already resolve at the root.
    #[test]
    fn object_rooted_schema_keeps_its_refs_unchanged() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/A"}},
            "$defs": {"A": {"type": "string"}}
        });
        let doc = doc_with_declared("demo:keep", Some(schema.clone()), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name == "demo__keep").unwrap();
        assert_eq!(tool_input(tool), schema);
    }

    /// A templated route with a wrapped schema carries both `input` and `__path`, both required.
    #[test]
    fn templated_route_with_a_wrapped_schema_has_input_and_path() {
        let doc = doc_with_declared("ws/{id}:echo", Some(serde_json::json!({"type": "string"})), None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = catalog.tools.iter().find(|t| t.name.ends_with("echo")).unwrap();
        let schema = tool_input(tool);
        assert!(schema["properties"].get("input").is_some(), "{schema}");
        assert!(schema["properties"].get("__path").is_some(), "{schema}");
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"input") && required.contains(&"__path"), "{schema}");
    }

    /// The descriptor's declaration beats the OpenAPI-derived schema, for input and output.
    #[test]
    fn declared_schemas_beat_the_openapi_index_for_input_and_output() {
        let declared_in = serde_json::json!({
            "type": "object", "properties": {"topic": {"type": "string"}}
        });
        let declared_out = serde_json::json!({
            "type": "object", "properties": {"words": {"type": "integer"}}
        });
        let doc = doc_with_declared(
            "docs:summarize",
            Some(declared_in.clone()),
            Some(declared_out.clone()),
        );
        let index = schema_index_with_docs_summarize();
        let docs = vec![HostDiscovery { host: 0, name: "default", doc: &doc, schemas: Some(&index) }];
        let catalog = build_catalog(&docs, false, true, true);
        let tool = &catalog.tools[0];
        assert_eq!(tool_input(tool), declared_in);
        assert_eq!(
            serde_json::Value::Object((**tool.output_schema.as_ref().unwrap()).clone()),
            declared_out
        );
    }

    /// Precedence is per half: a declared input leaves the output to the OpenAPI chain.
    #[test]
    fn precedence_is_per_half() {
        let declared_in = serde_json::json!({"type": "object", "properties": {"topic": {"type": "string"}}});
        let doc = doc_with_declared("docs:summarize", Some(declared_in.clone()), None);
        let index = schema_index_with_docs_summarize();
        let docs = vec![HostDiscovery { host: 0, name: "default", doc: &doc, schemas: Some(&index) }];
        let tool = &build_catalog(&docs, false, true, true).tools[0];
        assert_eq!(tool_input(tool), declared_in);
        let out = tool.output_schema.as_ref().expect("OpenAPI output still applies");
        assert!(out["properties"].get("summary").is_some());
    }

    /// An object-rooted declared output becomes the MCP outputSchema.
    #[test]
    fn declared_object_output_schema_becomes_the_tool_output_schema() {
        let out = serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}});
        let doc = doc_with_declared("demo:count", None, Some(out.clone()));
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = &catalog.tools[0];
        assert_eq!(
            serde_json::Value::Object((**tool.output_schema.as_ref().unwrap()).clone()),
            out
        );
    }

    /// A non-object declared output gives NO outputSchema, and does not fall back to OpenAPI.
    #[test]
    fn non_object_declared_output_gives_none_even_when_openapi_has_one() {
        let doc = doc_with_declared(
            "docs:summarize",
            None,
            Some(serde_json::json!({"type": "array", "items": {"type": "string"}})),
        );
        let index = schema_index_with_docs_summarize();
        let docs = vec![HostDiscovery { host: 0, name: "default", doc: &doc, schemas: Some(&index) }];
        let tool = &build_catalog(&docs, false, true, true).tools[0];
        assert!(tool.output_schema.is_none(), "{:?}", tool.output_schema);
    }

    /// With no declaration the catalog is the permissive shape, unwrapped.
    #[test]
    fn undeclared_schemas_leave_the_catalog_unchanged() {
        let doc = doc_with_declared("demo:plain", None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let tool = &catalog.tools[0];
        assert_eq!(
            tool_input(tool),
            serde_json::json!({"type": "object", "additionalProperties": true})
        );
        assert!(tool.output_schema.is_none());
        assert!(!catalog.by_name["demo__plain"].wrapped_input);
    }

    /// The generic `invoke_verb` tools keep their `input` as plain `{"type":"object"}`.
    #[test]
    fn invoke_verb_tool_input_stays_a_plain_object() {
        let doc = doc_with_declared("demo:plain", None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let t = catalog.tools.iter().find(|t| t.name == "invoke_verb").unwrap();
        assert_eq!(tool_input(t)["properties"]["input"]["type"], "object");
    }

    /// `deploy_verb` advertises `input_schema`/`output_schema` as object-or-null arguments (null declares none).
    #[test]
    fn deploy_verb_declares_input_and_output_schema_arguments() {
        let doc = doc_with_declared("demo:plain", None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let t = catalog.tools.iter().find(|t| t.name == "deploy_verb").unwrap();
        let props = &tool_input(t)["properties"];
        for k in ["input_schema", "output_schema"] {
            assert_eq!(props[k]["type"], json!(["object", "null"]), "{k}: {props}");
            assert!(props[k]["description"].is_string(), "{k}");
        }
    }

    // --- HTTP-shaped verbs (ADR-0161 Channel reach) -----------------------------------------

    /// A discovery doc with an HTTP verb `demo:go` declaring `headers`, and a plain `demo:plain`.
    /// `ceiling` is the host's advertised `service.httpVerbs.requestHeaders` (`None`: not advertised).
    fn http_doc(headers: &[&str], ceiling: Option<&[&str]>, output: Option<serde_json::Value>) -> DiscoveryDoc {
        let mut go = serde_json::json!({
            "name": "go", "kind": "action",
            "httpVerb": {"requestHeaders": headers, "produces": ["application/json"], "redirects": "none"}
        });
        if let Some(o) = output {
            go["outputSchema"] = o;
        }
        let mut service = serde_json::json!({"features": ["verb-http-handler", "verb-schemas"]});
        if let Some(c) = ceiling {
            service["httpVerbs"] = serde_json::json!({"requestHeaders": c});
        }
        serde_json::from_value(serde_json::json!({
            "service": service,
            "verbs": [
                {"route": "demo:go", "verb": go},
                {"route": "demo:plain", "verb": {"name": "plain", "kind": "action"}},
            ]
        }))
        .unwrap()
    }

    fn tool_named<'a>(catalog: &'a Catalog, name: &str) -> &'a rmcp::model::Tool {
        catalog.tools.iter().find(|t| t.name == name).unwrap_or_else(|| panic!("no tool {name}"))
    }

    fn out_schema(t: &rmcp::model::Tool) -> serde_json::Value {
        serde_json::Value::Object((**t.output_schema.as_ref().expect("an outputSchema")).clone())
    }

    /// The envelope is declared whether or not the verb declares an output: `status` required,
    /// `location` a string, `body` any value.
    #[test]
    fn an_http_verbs_tool_declares_the_envelope_with_an_unconstrained_body() {
        let doc = http_doc(&[], None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let s = out_schema(tool_named(&catalog, "demo__go"));
        assert_eq!(s["type"], "object", "{s}");
        assert_eq!(s["required"], serde_json::json!(["status"]), "{s}");
        assert_eq!(s["properties"]["status"]["type"], "integer", "{s}");
        assert_eq!(s["properties"]["location"]["type"], "string", "{s}");
        let body = &s["properties"]["body"];
        assert!(
            body == &serde_json::json!(true) || body.as_object().is_some_and(|o| !o.contains_key("type")),
            "body is any value: {body}"
        );
    }

    /// A declared output schema, of any root type, is the schema of `body` and no longer the tool's.
    #[test]
    fn a_declared_output_becomes_the_schema_of_the_body_member() {
        for declared in [
            serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            serde_json::json!({"type": "array", "items": {"type": "string"}}),
        ] {
            let doc = http_doc(&[], None, Some(declared.clone()));
            let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
            let s = out_schema(tool_named(&catalog, "demo__go"));
            assert_eq!(s["properties"]["body"], declared, "{s}");
            assert_eq!(s["required"], serde_json::json!(["status"]), "{s}");
            assert_eq!(s["type"], "object", "the root is the envelope, not the declared schema: {s}");
        }
    }

    /// A declared schema's own `$ref`s are relocated under `body`, and its `$schema` is dropped
    /// (2020-12 allows it only at a resource root).
    #[test]
    fn a_declared_output_with_refs_is_relocated_under_body() {
        let declared = serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"x": {"$ref": "#/$defs/x"}},
            "$defs": {"x": {"type": "string"}}
        });
        let doc = http_doc(&[], None, Some(declared));
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let s = out_schema(tool_named(&catalog, "demo__go"));
        assert_eq!(s["properties"]["body"]["properties"]["x"]["$ref"], "#/properties/body/$defs/x", "{s}");
        assert!(s["properties"]["body"].get("$schema").is_none(), "{s}");
    }

    #[test]
    fn a_plain_verbs_tool_keeps_its_own_output_schema_or_none() {
        let doc = http_doc(&[], None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        assert!(tool_named(&catalog, "demo__plain").output_schema.is_none());
    }

    #[test]
    fn an_http_verbs_description_says_where_the_result_is_read() {
        let doc = http_doc(&[], None, None);
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let d = tool_named(&catalog, "demo__go").description.clone().unwrap_or_default();
        assert!(d.contains("structuredContent.body"), "{d}");
    }

    /// A verb whose declared header names leave the host's ceiling answers 501 on every call; its
    /// tool is annotated, and a verb inside the ceiling (or a host that advertises none) is not.
    #[test]
    fn a_tool_whose_header_names_leave_the_ceiling_is_annotated_always_501() {
        let note = "always 501 on this host";
        let outside = http_doc(&["accept", "x-tenant"], Some(&["accept"]), None);
        let catalog = build_catalog(&[hd(0, "default", &outside)], false, true, true);
        let d = tool_named(&catalog, "demo__go").description.clone().unwrap_or_default();
        assert!(d.contains(note), "{d}");

        for (headers, ceiling) in [
            (&["accept"][..], Some(&["accept"][..])),
            (&["Accept"][..], Some(&["accept"][..])),
            (&["x-tenant"][..], None),
            (&[][..], Some(&[][..])),
        ] {
            let doc = http_doc(headers, ceiling, None);
            let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
            let d = tool_named(&catalog, "demo__go").description.clone().unwrap_or_default();
            assert!(!d.contains(note), "{headers:?} within {ceiling:?}: {d}");
        }
    }

    /// `deploy_verb` offers the HTTP parameters, takes `runs_as` caller as well as owner, and its
    /// description has an HTTP section.
    #[test]
    fn deploy_verb_declares_the_http_parameters_and_a_description_section() {
        let doc = http_doc(&[], None, None);
        let gates = Gates { allow_deploy: true, allow_data_writes: true, allow_verb_admin: true, ..Gates::default() };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let t = tool_named(&catalog, "deploy_verb");
        let props = &tool_input(t)["properties"];
        assert_eq!(props["http"]["type"], "boolean", "{props}");
        for k in ["request_headers", "http_produces"] {
            assert_eq!(props[k]["type"], "array", "{k}: {props}");
            assert_eq!(props[k]["items"]["type"], "string", "{k}");
        }
        assert_eq!(props["redirects"]["enum"], serde_json::json!(["none", "same-origin", "listed-origins"]), "{props}");
        assert_eq!(props["runs_as"]["enum"], serde_json::json!(["owner", "caller"]), "{props}");
        let d = t.description.clone().unwrap_or_default();
        for want in ["HTTP", "http", "redirects", "structuredContent.body"] {
            assert!(d.contains(want), "the description names {want}: {d}");
        }
        assert!(d.contains("llm") && d.contains("deny"), "llm stays deny only: {d}");
    }

    /// `runs_as` stays behind `allow_verb_admin`: without it the parameter is not offered.
    #[test]
    fn runs_as_is_offered_only_with_verb_admin() {
        let doc = http_doc(&[], None, None);
        let gates = Gates { allow_deploy: true, allow_data_writes: true, allow_verb_admin: false, ..Gates::default() };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let props = &tool_input(tool_named(&catalog, "deploy_verb"))["properties"];
        assert!(props.get("runs_as").is_none(), "{props}");
        assert!(props.get("http").is_some(), "control: the HTTP parameters need no admin gate: {props}");
    }

    // --- verify-gated verbs (ADR-0161 D22, Channel reach) -----------------------------------

    /// A discovery doc with a verify-gated receiver `demo:hook`, a plain HTTP verb `demo:go` and a
    /// plain verb `demo:plain`.
    fn webhook_doc() -> DiscoveryDoc {
        serde_json::from_value(serde_json::json!({
            "service": {"features": ["verb-http-handler", "webhook-verification"]},
            "verbs": [
                {"route": "demo:hook", "verb": {"name": "hook", "kind": "action", "httpVerb": {
                    "requestHeaders": ["x-github-event"], "produces": ["application/json"], "redirects": "none",
                    "verify": {"scheme": "github"}}}},
                {"route": "demo:go", "verb": {"name": "go", "kind": "action", "httpVerb": {
                    "requestHeaders": [], "produces": ["application/json"], "redirects": "none"}}},
                {"route": "demo:plain", "verb": {"name": "plain", "kind": "action"}},
            ]
        }))
        .unwrap()
    }

    /// A call without a signature is a 403 at the host, so a tool for the verb would only ever fail.
    #[test]
    fn a_verify_gated_verb_is_not_a_tool_and_its_neighbours_stay_tools() {
        let doc = webhook_doc();
        let catalog = build_catalog(&[hd(0, "default", &doc)], false, true, true);
        let names: Vec<&str> = catalog.tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(!names.iter().any(|n| n.contains("hook")), "no tool for the signed receiver: {names:?}");
        assert!(catalog.by_name.values().all(|e| e.route != "demo:hook"), "nor a dispatch entry");
        assert!(names.contains(&"demo__go"), "control: a plain HTTP verb stays a tool: {names:?}");
        assert!(names.contains(&"demo__plain"), "control: a plain verb stays a tool: {names:?}");
    }

    /// `deploy_verb` offers `verify` and `verify_secret`, and its description carries the D22 rule
    /// on clearing `verify` verbatim.
    #[test]
    fn deploy_verb_declares_verify_and_names_the_clearing_rule() {
        let doc = webhook_doc();
        let gates = Gates { allow_deploy: true, allow_data_writes: true, allow_verb_admin: false, ..Gates::default() };
        let catalog = build_catalog_with_gates(&[hd(0, "default", &doc)], false, &gates);
        let t = tool_named(&catalog, "deploy_verb");
        let props = &tool_input(t)["properties"];
        for k in ["verify", "verify_secret"] {
            assert_eq!(props[k]["type"], "string", "{k}: {props}");
            assert!(props[k]["description"].is_string(), "{k}");
        }
        let d = t.description.clone().unwrap_or_default();
        assert!(d.contains("clearing verify on a verb that runs as its owner also needs runs_as"), "{d}");
        assert!(d.contains("verify_secret"), "{d}");
    }
}
