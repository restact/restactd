//! Builds the MCP tool catalog from one or more hosts' discovery documents: name
//! encoding (route → MCP tool name), collision handling, and the permissive input
//! schema every REST/ACT verb gets (verbs carry no schema of their own).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::Value;

use crate::discovery::{DiscoveryDoc, VerbKind};
use crate::guide;
use crate::openapi::SchemaIndex;

/// MCP tool names are constrained to a much smaller alphabet than REST/ACT routes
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

/// The single-host tool name for `route`: `encode_route` plus the M0 length-cap
/// path — unchanged since M0 (see `truncate_if_needed`). Multi-host names go through
/// `build_tool_name` instead, which host-prefixes and applies its own,
/// prefix-aware length budget.
pub fn tool_name_for_route(route: &str) -> String {
    let encoded = encode_route(route);
    truncate_if_needed(encoded, route)
}

/// The MCP tool name for `route`, host-prefixed (`<host>--<encoded-route>`) when
/// `host_name` is `Some` (multi-host mode; see `build_catalog`) — `None` is exactly
/// `tool_name_for_route`, unchanged.
///
/// The prefix's length is subtracted from the truncation budget BEFORE truncating, so
/// the FINAL name (prefix + body + hash suffix, when truncation kicks in) never
/// exceeds `MAX_NAME_LEN` — reusing `tool_name_for_route`'s own fixed
/// `TRUNCATED_PREFIX_LEN` budget here would let a host prefix push an
/// already-at-the-cap name over 128 (a real residual: `tool_name_for_route` alone
/// never knows a prefix is coming).
pub fn build_tool_name(route: &str, host_name: Option<&str>) -> String {
    let Some(host_name) = host_name else {
        return tool_name_for_route(route);
    };

    let prefix = format!("{host_name}--");
    let encoded = encode_route(route);
    if prefix.chars().count() + encoded.chars().count() <= MAX_NAME_LEN {
        return format!("{prefix}{encoded}");
    }

    let suffix = hash_suffix(route);
    let body_budget = MAX_NAME_LEN
        .saturating_sub(prefix.chars().count())
        .saturating_sub(suffix.chars().count());
    let body: String = encoded.chars().take(body_budget).collect();
    format!("{prefix}{body}{suffix}")
}

const MAX_NAME_LEN: usize = 128;
const TRUNCATED_PREFIX_LEN: usize = 118;

/// An 8-hex-char hash of `route` (NOT the encoded name), prefixed with `_` — 9 chars
/// total. Shared by `truncate_if_needed` (single-host) and `build_tool_name`
/// (multi-host) so two long routes sharing an encoded prefix never collide silently
/// under either path.
fn hash_suffix(route: &str) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    route.hash(&mut hasher);
    let hash = hasher.finish() as u32;
    format!("_{hash:08x}")
}

/// MCP tool names have no hard length limit in the spec, but 128 chars is a
/// conservative bound several clients enforce in practice. Truncate to a stable
/// prefix plus an 8-hex-char hash of the *original route* (not the encoded name) so
/// two long routes sharing a 118-char encoded prefix don't collide silently.
fn truncate_if_needed(encoded: String, route: &str) -> String {
    if encoded.chars().count() <= MAX_NAME_LEN {
        return encoded;
    }
    let prefix: String = encoded.chars().take(TRUNCATED_PREFIX_LEN).collect();
    format!("{prefix}{}", hash_suffix(route))
}

/// The bridge's two built-in tool names — the forge (`deploy_verb`/`delete_verb`,
/// M2). `pub(crate)` so `forge.rs`/`bridge.rs` dispatch on these exact literals instead
/// of re-deriving them, and `RESERVED_NAMES` below reserves them so no discovered
/// verb's encoded route can ever collide with a built-in.
pub(crate) const DEPLOY_VERB_TOOL_NAME: &str = "deploy_verb";
pub(crate) const DELETE_VERB_TOOL_NAME: &str = "delete_verb";

const RESERVED_NAMES: [&str; 2] = [DEPLOY_VERB_TOOL_NAME, DELETE_VERB_TOOL_NAME];

#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub host: usize,
    pub route: String,
    pub kind: VerbKind,
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub tools: Vec<Tool>,
    pub by_name: HashMap<String, CatalogEntry>,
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
/// `docs` has one entry per configured host in `VERBSMITH_HOSTS` declaration order (or
/// the single "default" entry outside multi-host mode) — the host name feeds into tool
/// descriptions and (in multi-host mode) name prefixes and the built-ins' `host`
/// argument default. `allow_deploy` gates whether `deploy_verb`/`delete_verb` (M2's
/// forge tools) are included at all — layer one of the two-layer gate; layer two is
/// `bridge::call_tool` refusing them even if a client cached an older `tools/list`
/// from before deploy was disabled.
pub fn build_catalog(docs: &[HostDiscovery], multi_host: bool, allow_deploy: bool) -> Catalog {
    // One flattened, sortable entry per discovered route across every host — a named
    // struct rather than a positional tuple (clippy::type_complexity's floor for "too
    // many fields to keep straight positionally" is lower than this, and a 6-tuple
    // would trip it).
    struct Entry<'a> {
        host: usize,
        host_name: &'a str,
        route: &'a str,
        kind: VerbKind,
        verb: &'a crate::discovery::VerbDescriptor,
        schemas: Option<&'a SchemaIndex>,
    }

    // Flatten every host's routes into one list, then process in lexicographic route
    // order so collision suffixes (`_2`, `_3`, ...) are deterministic across runs
    // regardless of the discovery document's original verb ordering.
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

    let mut used_names: std::collections::HashSet<String> =
        RESERVED_NAMES.iter().map(|s| s.to_string()).collect();
    let mut tools = Vec::with_capacity(entries.len());
    let mut by_name = HashMap::with_capacity(entries.len());

    for entry in entries {
        let Entry {
            host,
            host_name,
            route,
            kind,
            verb,
            schemas,
        } = entry;
        let base_name = if multi_host {
            build_tool_name(route, Some(host_name))
        } else {
            tool_name_for_route(route)
        };
        let name = dedupe_name(base_name, route, &mut used_names);

        let description = describe(verb, kind, route, host_name, multi_host);
        let route_schemas = schemas.and_then(|index| index.lookup(route, kind));
        let input_schema = route_schemas
            .and_then(|s| s.input.clone())
            .unwrap_or_else(permissive_schema);
        let mut tool = Tool::new(name.clone(), description, input_schema);
        tool.output_schema = route_schemas.and_then(|s| s.output.clone());
        // Pinned annotation map (M5-A brief): functions are read-only + idempotent
        // (host-enforced side-effect-free — see `describe`'s "Pure function" line);
        // actions get NO annotations at all, since a REST/ACT action may or may not
        // be either, and the discovery document doesn't say which.
        if matches!(kind, VerbKind::Function) {
            tool = tool.annotate(ToolAnnotations::new().read_only(true).idempotent(true));
        }
        tools.push(tool);
        by_name.insert(
            name,
            CatalogEntry {
                host,
                route: route.to_string(),
                kind,
            },
        );
    }

    if allow_deploy {
        // Not inserted into `by_name`: `bridge::call_tool` dispatches these two by
        // literal name BEFORE ever consulting the catalog (see `RESERVED_NAMES`'s doc
        // comment) — a `by_name` entry would be dead weight, since a
        // discovered-verb-shaped `CatalogEntry` (host/route/kind) doesn't apply to a
        // built-in that decides its own host call per-request.
        //
        // `host_names` is every configured host, in declaration order (`docs` always
        // has one entry per configured host, even a host with zero verbs — see
        // `bridge::VerbsmithServer::refresh_catalog`) — the built-ins' `host` schema
        // property (multi-host only) defaults to `host_names[0]`.
        let host_names: Vec<&str> = docs.iter().map(|hd| hd.name).collect();
        tools.push(deploy_verb_tool(multi_host, &host_names));
        tools.push(delete_verb_tool(multi_host, &host_names));
    }

    Catalog { tools, by_name }
}

/// Assemble a bridge-owned tool's exact-shape input schema: `properties` plus
/// `required`, with `additionalProperties: false` — shared by `deploy_verb_tool`/
/// `delete_verb_tool` below, unlike a discovered verb's maximally permissive
/// `permissive_schema`, since we know these two tools' shapes precisely.
fn exact_schema(properties: serde_json::Map<String, Value>, required: &[&str]) -> Arc<JsonObject> {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("properties".to_string(), Value::Object(properties));
    schema.insert("required".to_string(), serde_json::json!(required));
    schema.insert("additionalProperties".to_string(), Value::Bool(false));
    Arc::new(schema)
}

/// Insert the multi-host-only `host` property (see `deploy_verb_tool`/
/// `delete_verb_tool`): an optional string, `enum`-constrained to the configured host
/// names, defaulting to the first one in `VERBSMITH_HOSTS` declaration order. Never
/// added in single-host mode — that keeps the M2 schema shape byte-identical there
/// (no client that only ever ran against one host should see a new property appear).
fn insert_host_property(properties: &mut serde_json::Map<String, Value>, host_names: &[&str]) {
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
fn deploy_verb_tool(multi_host: bool, host_names: &[&str]) -> Tool {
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
            "description": "Source media type, e.g. \"text/javascript\". Defaults to \"text/javascript\" if omitted.",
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
        "produces".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The media type this verb's output is produced as, e.g. \"text/plain\". Omit to use the host's default."
        }),
    );
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DEPLOY_VERB_TOOL_NAME,
        format!(
            "Writes source code to the REST/ACT host as the caller (PUT to redeploy an \
             existing route, POST /v1/modules to create a new one), creating or \
             replacing a verb. On success the newly deployed verb becomes callable as \
             its own MCP tool once a notifications/tools/list_changed notification \
             arrives — call tools/list again to pick it up.\n\n\
             Input contract: an action's input arrives as the POST body; a function's \
             input arrives as a GET body or (on hosts that support it) `?input=`; \
             either way the verb receives it decoded as a UTF-8 string. Its return \
             value becomes the response body: a string passes through verbatim, an \
             object/array is JSON-stringified, and null/undefined is an empty body.\n\n\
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
fn delete_verb_tool(multi_host: bool, host_names: &[&str]) -> Tool {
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
    if multi_host {
        insert_host_property(&mut properties, host_names);
    }

    Tool::new(
        DELETE_VERB_TOOL_NAME,
        "Deletes a verb's code from the REST/ACT host as the caller (DELETE the \
         route's code endpoint). On success the corresponding MCP tool disappears once \
         a notifications/tools/list_changed notification arrives — call tools/list \
         again to see the updated catalog.",
        exact_schema(properties, &["object", "verb"]),
    )
    .annotate(forge_tool_annotations())
}

/// Resolve `base_name` against the in-progress `used_names` set, appending `_2`,
/// `_3`, ... until free. Warns to stderr on every collision (including against the
/// reserved built-in tool names) so a route rename surfacing a new collision is
/// noticeable in the bridge's logs, not just silently renumbered.
fn dedupe_name(
    base_name: String,
    route: &str,
    used_names: &mut std::collections::HashSet<String>,
) -> String {
    if used_names.insert(base_name.clone()) {
        return base_name;
    }
    let mut suffix = 2u32;
    loop {
        // `base_name` may already be at (or very near) `MAX_NAME_LEN` — either from
        // `tool_name_for_route`'s own truncate-and-hash-suffix path, or from
        // `build_tool_name`'s host-prefix-aware budget — so gluing `_2`/`_3`/... on
        // top without checking could push the TOTAL over the cap (a residual present
        // since M0, since collision suffixing was never budget-aware before).
        // `append_within_cap` reserves room for the suffix by trimming `base_name`'s
        // tail first when needed, so this stays true regardless of which path built
        // `base_name`.
        let candidate = append_within_cap(&base_name, &format!("_{suffix}"));
        if used_names.insert(candidate.clone()) {
            eprintln!(
                "verbsmith: tool name collision for route '{route}': '{base_name}' taken, using '{candidate}'"
            );
            return candidate;
        }
        suffix += 1;
    }
}

/// Append `suffix` to `base`, trimming `base`'s trailing characters first if the
/// combination would exceed `MAX_NAME_LEN` — see `dedupe_name`'s doc comment.
fn append_within_cap(base: &str, suffix: &str) -> String {
    let max_base_len = MAX_NAME_LEN.saturating_sub(suffix.chars().count());
    if base.chars().count() <= max_base_len {
        format!("{base}{suffix}")
    } else {
        let trimmed: String = base.chars().take(max_base_len).collect();
        format!("{trimmed}{suffix}")
    }
}

fn describe(
    verb: &crate::discovery::VerbDescriptor,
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
            "REST/ACT {kind_str} verb at {route} on host {host_name}"
        ));
    } else {
        parts.push(format!("REST/ACT {kind_str} verb at {route}"));
    }

    if let Some(produces) = verb.produces.as_deref() {
        parts.push(format!("Produces: {produces}"));
    }

    if matches!(kind, VerbKind::Function) {
        parts.push("Pure function — host-enforced side-effect-free.".to_string());
    }

    parts.join("\n\n")
}

/// Every REST/ACT verb accepts an unconstrained JSON object as input — the discovery
/// document carries no per-verb input schema (see draft; verbs are typed at the host,
/// not advertised to callers) — so every tool gets the same maximally permissive
/// schema.
fn permissive_schema() -> Arc<JsonObject> {
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    schema.insert("additionalProperties".to_string(), Value::Bool(true));
    Arc::new(schema)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn encoding_table() {
        assert_eq!(tool_name_for_route("docs:summarize"), "docs__summarize");
        assert_eq!(tool_name_for_route("moo/room:look"), "moo_room__look");
        assert_eq!(tool_name_for_route(":bulkImport"), "__bulkImport");
        assert_eq!(tool_name_for_route("a b"), "a-b");
        assert_eq!(tool_name_for_route("weird$chars!"), "weird-chars-");
    }

    #[test]
    fn truncation_over_128_chars_is_stable_and_hash_suffixed() {
        let long_route = format!("docs:{}", "x".repeat(200));
        let name = tool_name_for_route(&long_route);
        assert_eq!(name.chars().count(), TRUNCATED_PREFIX_LEN + 1 + 8);
        // Same route → same hash suffix, every time.
        let name_again = tool_name_for_route(&long_route);
        assert_eq!(name, name_again);

        // A different long route sharing the same 118-char encoded prefix gets a
        // different suffix (no silent collision).
        let other_long_route = format!("docs:{}", "y".repeat(200));
        let other_name = tool_name_for_route(&other_long_route);
        assert_ne!(name, other_name);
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
        let catalog = build_catalog(&docs, false, true);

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

    #[test]
    fn collision_suffix_is_deterministic() {
        // "docs:a-b" and "docs:a_b" both encode to "docs__a-b"/"docs__a_b"... use two
        // routes that truly collide: differing only in a character that both map to
        // '-' under the encoding.
        let routes: Vec<(&str, VerbKind)> = vec![
            ("docs:a!b", VerbKind::Function),
            ("docs:a$b", VerbKind::Function),
            ("docs:a%b", VerbKind::Function),
        ];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);

        // Filtered to the discovered-route names: `catalog.tools` also carries
        // `deploy_verb`/`delete_verb` now (`allow_deploy: true`), which this test isn't
        // about — see the built-in-catalog tests below for those.
        let mut names: Vec<&str> = catalog
            .tools
            .iter()
            .map(|t| t.name.as_ref())
            .filter(|name| name.starts_with("docs"))
            .collect();
        names.sort();
        assert_eq!(names, vec!["docs__a-b", "docs__a-b_2", "docs__a-b_3"]);

        // Lexicographic route order determines who keeps the bare name: "docs:a!b" <
        // "docs:a$b" < "docs:a%b" (ASCII: '!'=0x21 < '$'=0x24 < '%'=0x25).
        let entry = catalog.by_name.get("docs__a-b").unwrap();
        assert_eq!(entry.route, "docs:a!b");
    }

    #[test]
    fn collision_against_reserved_name_gets_suffixed() {
        // No encoding of a real-looking route produces literally "deploy_verb", so
        // simulate the collision path directly via dedupe_name.
        let mut used: std::collections::HashSet<String> =
            RESERVED_NAMES.iter().map(|s| s.to_string()).collect();
        let name = dedupe_name("deploy_verb".to_string(), "svc:deployVerb", &mut used);
        assert_eq!(name, "deploy_verb_2");
    }

    #[test]
    fn schema_is_permissive_object() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(!description.contains("Pure function"));
    }

    #[test]
    fn description_omits_host_clause_when_single_host() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);
        let description = catalog.tools[0].description.as_deref().unwrap();
        assert!(!description.contains("on host"));
    }

    #[test]
    fn description_includes_host_clause_when_multi_host() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "alpha", &doc)];
        let catalog = build_catalog(&docs, true, true);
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
        let catalog = build_catalog(&docs, false, false);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, true, true);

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
        let catalog = build_catalog(&docs, true, true);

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
        let catalog = build_catalog(&docs, false, true);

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

    #[test]
    fn dedupe_name_trims_an_already_at_cap_name_to_make_room_for_the_collision_suffix() {
        let at_cap_name = "a".repeat(MAX_NAME_LEN);
        let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
        used.insert(at_cap_name.clone());

        let name = dedupe_name(at_cap_name, "some:route", &mut used);
        assert!(name.chars().count() <= MAX_NAME_LEN, "name: {name}");
        assert!(name.ends_with("_2"));
    }

    // --- M4: built-ins' `host` schema property ---------------------------------------

    #[test]
    fn single_host_deploy_and_delete_verb_schemas_have_no_host_property() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);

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
        let catalog = build_catalog(&docs, true, true);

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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
        let tool = &catalog.tools[0];

        assert!(tool.annotations.is_none());
    }

    #[test]
    fn deploy_and_delete_verb_tools_get_the_pinned_destructive_annotations() {
        let doc = doc_with_routes(&[]);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);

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
        let catalog = build_catalog(&docs, false, true);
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
        let catalog = build_catalog(&docs, false, true);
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
    /// unchanged in M5 unless an operator opts into `VERBSMITH_OPENAPI`), a discovered
    /// tool's `input_schema`/`output_schema` are byte-identical to pre-M5 behavior
    /// (permissive schema, no `output_schema`) — the ONLY M5 additions visible here
    /// are the new annotations (functions) and the extended `deploy_verb` description,
    /// both covered by the tests above.
    #[test]
    fn single_host_m2_compat_schemas_none_keeps_permissive_schema_and_no_output_schema() {
        let routes: Vec<(&str, VerbKind)> = vec![("docs:summarize", VerbKind::Function)];
        let doc = doc_with_routes(&routes);
        let docs = vec![hd(0, "default", &doc)];
        let catalog = build_catalog(&docs, false, true);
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
}
