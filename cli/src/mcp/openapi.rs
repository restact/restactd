//! OpenAPI-derived input/output schemas for discovered verbs (M5 cold-start
//! affordance): REST:ACT's discovery document (`discovery.rs`) carries no per-verb
//! JSON Schema — by design, per the draft, verbs are typed at the host, not advertised
//! to callers — so every tool got the same maximally permissive schema (`tools::
//! permissive_schema`). An operator who also publishes an OpenAPI document describing
//! the same service (`openapi/examples/docs.openapi.yaml` is the shape) can
//! point the bridge at it (`RESTACT_MCP_OPENAPI[_<NAME>]`, see config.rs) so cold-start
//! agents see real per-verb `inputSchema`/`outputSchema` instead of `{"type":"object",
//! "additionalProperties":true}` for everything.
//!
//! M3 (this milestone, ADR-0054): the bridge no longer needs an operator-supplied
//! document at all — `resolve` implements a per-host resolution CHAIN, tried in order,
//! each step falling through to the next on failure:
//!
//! 1. `RESTACT_MCP_OPENAPI[_<NAME>]` env override (`load`, unchanged) — a bad FILE path
//!    is a startup error, a bad URL warns to stderr and degrades to no document, and
//!    EITHER WAY the chain stops here (no fallthrough to steps 2-3 — env is an explicit
//!    operator choice, not a hint).
//! 2. discovery-advertised `service.openapi` (`resolve_advertised`) — the reference is
//!    resolved against the discovery document's OWN url (ADR-0054), so a relative
//!    `/openapi.json` survives reverse proxies; a fetch failure warns and falls
//!    through.
//! 3. conventional probe of `<base>/openapi.json` then `<base>/openapi.yaml`
//!    (`resolve_probed`) — speculative, so a miss is silent.
//! 4. nothing found — the bridge falls back to today's fully-permissive schemas.
//!
//! `resolve` runs the whole chain once at startup (`main.rs`). Steps 2-3
//! (`resolve_from_discovery`) are re-run by `bridge.rs`'s `refresh_catalog` on every
//! `tools/list` for as long as a host's document stays unresolved and it has no env
//! override configured (lazy re-resolution: a host that was down, or hadn't published
//! its document yet, at startup gets discovered the moment it comes up) — reusing the
//! discovery document `refresh_catalog` already fetched for the catalog itself, rather
//! than fetching discovery twice. Once a document resolves it is cached for the
//! `BridgeServer`'s lifetime and never re-fetched (see `bridge.rs`'s `docs` field).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rmcp::model::JsonObject;
use serde_json::{Map, Value};

use restact::discovery::{DiscoveryDoc, VerbKind};
use restact::host::{DiscoveryHttpFailure, DiscoveryTooLarge, HostClient};
use restact::output::sanitize_line;

/// The two schemas (if any) an OpenAPI document contributes for one REST:ACT route.
/// Either half may be `None` on its own — e.g. a function with a documented output but
/// no `requestBody` still gets `output: Some(..)`, `input: None`.
#[derive(Debug, Clone, Default)]
pub struct RouteSchemas {
    pub input: Option<Arc<JsonObject>>,
    pub output: Option<Arc<JsonObject>>,
}

/// The parsed result of one OpenAPI document: a route+kind -> schemas lookup table.
/// Built once by `load`/`SchemaIndex::build`, then consulted read-only by `tools::
/// build_catalog` on every `tools/list` (see `tools::HostDiscovery`). `Clone` because
/// `transport.rs`'s per-session `BridgeServer` factory clones the whole
/// bridge-startup state (hosts, names, schemas) per MCP session.
#[derive(Debug, Clone, Default)]
pub struct SchemaIndex {
    routes: HashMap<(String, VerbKind), RouteSchemas>,
}

/// The sniffed wire format of an operator-supplied `RESTACT_MCP_OPENAPI[_<NAME>]`
/// document — carried alongside the raw text in `LoadedDoc` so `bridge.rs`'s
/// `restact-mcp:spec/openapi[/name]` resource (M5-R2) can report the right `mimeType`
/// without re-sniffing text it already parsed once at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DocFormat {
    Yaml,
    Json,
}

impl DocFormat {
    /// The MCP resource `mimeType` for this format — pinned literal strings (M5-R2's
    /// surface contract): `application/yaml` or `application/json`, matching the
    /// sniffed format of the loaded doc exactly.
    pub(crate) fn mime_type(self) -> &'static str {
        match self {
            DocFormat::Yaml => "application/yaml",
            DocFormat::Json => "application/json",
        }
    }
}

/// Everything `load` produces for one configured host's `RESTACT_MCP_OPENAPI[_<NAME>]`
/// document (M5-R2): the derived `SchemaIndex` `tools::build_catalog` already
/// consults for `tools/list` enrichment (M5), plus the RAW document text and its
/// sniffed format, retained so `bridge.rs` can serve the operator's own doc back
/// verbatim as the `restact-mcp:spec/openapi[/name]` resource — the field-run gap this
/// milestone closes (SPEC-GAPS (c)'s interim, extended): an agent no longer has to
/// brute-force the object landscape while the doc the operator already gave the
/// bridge sits unexposed in config. Only ever constructed by `load` on a SUCCESSFUL
/// parse (file or URL) — the URL warn-degrade path (`load`'s `Err` branch) yields
/// `None` overall, so nothing is retained there, same as `SchemaIndex` itself.
#[derive(Debug, Clone)]
pub struct LoadedDoc {
    pub(crate) schemas: SchemaIndex,
    pub(crate) raw: String,
    pub(crate) format: DocFormat,
}

impl SchemaIndex {
    /// Look up the schemas for `route`/`kind` — the discovery document's own `kind` for
    /// that route (discovery is authoritative on kind; see the module doc), not
    /// anything re-derived from the OpenAPI document itself.
    pub fn lookup(&self, route: &str, kind: VerbKind) -> Option<&RouteSchemas> {
        self.routes.get(&(route.to_string(), kind))
    }

    #[cfg(test)]
    fn route_count(&self) -> usize {
        self.routes.len()
    }

    /// Walk `doc.paths`, indexing every `get`/`post` operation that carries an
    /// `x-restact-verb` key (D3: presence-only — the key's own content is never
    /// validated against discovery, since discovery is authoritative on the verb's
    /// real name/binding/capabilities; the schema index only cares about route+kind+
    /// requestBody/responses). A path with neither method, or with an operation
    /// lacking the marker entirely (the object data-plane's own `GET/PUT/DELETE
    /// /act/<obj>`, say), contributes nothing — see the `m5.openapi.yaml` fixture's
    /// "doc-only route".
    // `pub(crate)`, not `pub` or private: `load` is the only production entry point
    // (a document always arrives via a file/URL), but `tools.rs`'s unit tests build a
    // `SchemaIndex` directly from a hand-written `serde_json::Value` doc (no temp
    // files, no async) to test schema enrichment/annotations in isolation from
    // `load`'s file/URL plumbing — this module's own tests do the same.
    pub(crate) fn build(doc: &Value) -> SchemaIndex {
        let mut routes = HashMap::new();
        let Some(paths) = doc.get("paths").and_then(Value::as_object) else {
            return SchemaIndex { routes };
        };

        for (path, path_item) in paths {
            let Some(path_obj) = path_item.as_object() else {
                continue;
            };
            for (method, method_kind) in [("get", VerbKind::Function), ("post", VerbKind::Action)] {
                let Some(op) = path_obj.get(method) else {
                    continue;
                };
                let Some(verb_marker) = op.get("x-restact-verb") else {
                    continue;
                };

                // Method<->kind agreement check: if the marker itself declares a
                // `kind` that disagrees with the HTTP method it's nested under (GET
                // must be a function, POST must be an action — draft §Addressing),
                // that's an internally-inconsistent OpenAPI document, not just a
                // schema this bridge can't extract — skip the WHOLE operation and
                // warn naming the path, rather than silently trusting one side of the
                // contradiction.
                if let Some(declared) = verb_marker.get("kind").and_then(Value::as_str) {
                    let declared_kind = match declared {
                        "function" => Some(VerbKind::Function),
                        "action" => Some(VerbKind::Action),
                        _ => None,
                    };
                    if declared_kind.is_some_and(|k| k != method_kind) {
                        eprintln!(
                            "restact mcp: openapi path '{}' x-restact-verb declares \
                             kind '{}' but is nested under '{method}' — skipping \
                             derived schemas for this operation",
                            sanitize_line(path),
                            sanitize_line(declared)
                        );
                        continue;
                    }
                }

                let route = route_key(path);
                let input = extract_input(doc, op, path);
                let output = extract_output(doc, op, path);
                routes.insert((route, method_kind), RouteSchemas { input, output });
            }
        }

        SchemaIndex { routes }
    }
}

/// An OpenAPI path key -> the discovery-document route it corresponds to: strip a
/// leading `/act/` (the normal case — every bound verb lives under `/act/...`), else
/// strip a leading `/` (covers an unbound verb like `/:bulkImport`, which has no `/act`
/// segment at all). Discovery routes and OpenAPI paths share the `{id}` template
/// syntax verbatim (verified against a real host's discovery document, e.g.
/// `counters/{id}:increment` in `cli/tests/fixtures/discovery-real.json`), so this is an
/// exact string match, never a template-aware comparison.
fn route_key(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/act/") {
        rest.to_string()
    } else if let Some(rest) = path.strip_prefix('/') {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// D4 input extraction: `requestBody.content`, preferring `application/json`, then
/// `application/restact+json`, then the first entry present (arbitrary but
/// deterministic — `serde_json::Map`'s default backing is a `BTreeMap`, so "first" is
/// alphabetical-by-media-type, not document order; any schema will do, so document
/// order does not matter). Absent `requestBody` => `None`, no
/// warning (that's just a verb with no input, not a malformed document). A resolved
/// schema whose `type` isn't `"object"` becomes `None` + a warning (MCP tool arguments
/// are an object by construction — an array/scalar input schema can't be represented
/// as one).
fn extract_input(doc: &Value, op: &Value, path: &str) -> Option<Arc<JsonObject>> {
    let content = op.get("requestBody")?.get("content")?.as_object()?;
    let schema = pick_content(content, &["application/json", "application/restact+json"], true)?;
    let resolved = resolve_refs(doc, schema).or_else(|| {
        eprintln!(
            "restact mcp: openapi path '{}': requestBody schema has an unresolvable \
             $ref — skipping derived input schema for this operation",
            sanitize_line(path)
        );
        None
    })?;
    if !resolved_schema_is_object(&resolved) {
        eprintln!(
            "restact mcp: openapi path '{}': requestBody schema is not a JSON object \
             schema — MCP tool arguments must be an object, skipping derived input \
             schema for this operation",
            sanitize_line(path)
        );
        return None;
    }
    object_rooted(definition_at_root(resolved))
}

/// Replace a root `$ref` with the members of the definition it leads to. The bridge adds its own
/// arguments (`__path`, `__query`) at the root, and a definition with `additionalProperties: false`
/// behind a reference would forbid them. The reference stays where a copy would change the meaning:
/// a constraint beside it, an identifier in the definition, which a copy could declare twice or lose, a
/// definition that admits no object, a cycle, or a `$ref` to the root, which would take the bridge's
/// arguments below the root too. `$schema` is never copied: the root keeps the dialect that MCP assumes.
fn definition_at_root(resolved: Value) -> Value {
    // `type` constrains, but the definition is an object and so is every tool input.
    const ALLOWED_BESIDE: [&str; 14] = [
        "$ref",
        "$schema",
        "$defs",
        "$comment",
        "type",
        "title",
        "description",
        "deprecated",
        "default",
        "example",
        "examples",
        "readOnly",
        "writeOnly",
        "externalDocs",
    ];
    let mut root = Map::new();
    let mut components = Vec::new();
    let mut followed = HashSet::new();
    let mut target = &resolved;
    if refers_to_root(&resolved) {
        return resolved;
    }
    while let Some(reference) = target.get("$ref").and_then(Value::as_str) {
        let (Some(members), Some((pointer, component))) = (target.as_object(), definition_named_by(reference)) else {
            return resolved;
        };
        let Some(definition) = resolved.pointer(&pointer) else { return resolved };
        if !followed.insert(reference)
            || !admits_object(definition)
            || members.keys().any(|key| !ALLOWED_BESIDE.contains(&key.as_str()) && !key.starts_with("x-"))
            || resolved.get("$defs").and_then(|defs| defs.get(&component)).is_some_and(holds_identifier)
        {
            return resolved;
        }
        for (key, value) in members.iter().filter(|(key, _)| !matches!(key.as_str(), "$ref" | "$defs" | "$schema")) {
            root.entry(key.clone()).or_insert_with(|| value.clone());
        }
        components.push(component);
        target = definition;
    }
    if components.is_empty() {
        return resolved;
    }
    for (key, value) in
        target.as_object().into_iter().flatten().filter(|(key, _)| !matches!(key.as_str(), "$defs" | "$schema"))
    {
        root.entry(key.clone()).or_insert_with(|| value.clone());
    }
    let mut defs = resolved.get("$defs").and_then(Value::as_object).cloned().unwrap_or_default();
    for component in components {
        let Some(definition) = defs.remove(&component) else { continue };
        if root.values().chain(defs.values()).any(|node| refers_to(node, &component)) {
            defs.insert(component, definition);
        }
    }
    if !defs.is_empty() {
        root.insert("$defs".to_string(), Value::Object(defs));
    }
    Value::Object(root)
}

/// A verb's declared schema with the definition behind its root `$ref` at the root, or `None` when
/// `definition_at_root` leaves the reference in place.
pub(super) fn declared_definition_at_root(declared: &JsonObject) -> Option<JsonObject> {
    match definition_at_root(Value::Object(declared.clone())) {
        Value::Object(root) if !root.contains_key("$ref") => Some(root),
        _ => None,
    }
}

/// Whether `schema` is an object schema whose `type`, if it has one, allows an object.
fn admits_object(schema: &Value) -> bool {
    schema.as_object().is_some_and(|members| match members.get("type") {
        None => true,
        Some(Value::Array(types)) => types.iter().any(|t| t == "object"),
        Some(t) => t == "object",
    })
}

/// The JSON Pointer of a `$ref` into `$defs`, and the name of the member it points at or into. The
/// fragment is percent-decoded once, for both: read raw, `a%20b` could find another definition than the host does.
fn definition_named_by(reference: &str) -> Option<(String, String)> {
    let pointer = restact::cmdargs::percent_decode(reference.strip_prefix('#')?)?;
    let token = pointer.strip_prefix("/$defs/")?.split('/').next()?;
    let name = token.replace("~1", "/").replace("~0", "~");
    Some((pointer, name))
}

/// Whether a `$ref` anywhere in `node` points at the root itself.
fn refers_to_root(node: &Value) -> bool {
    match node {
        Value::Object(map) => map.get("$ref").is_some_and(|r| r == "#") || map.values().any(refers_to_root),
        Value::Array(items) => items.iter().any(refers_to_root),
        _ => false,
    }
}

/// Whether `node` names itself, or refers by such a name, at any depth. The value has to be a string, so
/// a property called `$id` does not count.
fn holds_identifier(node: &Value) -> bool {
    match node {
        Value::Object(map) => {
            ["$id", "$anchor", "$dynamicAnchor", "$dynamicRef"]
                .iter()
                .any(|key| map.get(*key).is_some_and(Value::is_string))
                || map.values().any(holds_identifier)
        }
        Value::Array(items) => items.iter().any(holds_identifier),
        _ => false,
    }
}

/// Whether a `$ref` anywhere in `node` points at the bundled `component` or inside it.
fn refers_to(node: &Value, component: &str) -> bool {
    match node {
        Value::Object(map) => {
            map.get("$ref")
                .and_then(Value::as_str)
                .and_then(definition_named_by)
                .is_some_and(|(_, name)| name == component)
                || map.values().any(|value| refers_to(value, component))
        }
        Value::Array(items) => items.iter().any(|item| refers_to(item, component)),
        _ => false,
    }
}

/// Whether a `resolve_refs`-resolved schema describes a JSON object at the top level —
/// ref-aware, because a requestBody that's nothing but a bare top-level `$ref`
/// (`{"$ref": "#/components/schemas/Foo"}`, a common and legitimate OpenAPI pattern)
/// resolves to `{"$ref": "#/$defs/Foo", "$defs": {"Foo": {"type": "object", ...}}}` —
/// the "type" lives on the DEREFERENCED node, not the wrapper, so a naive
/// `resolved.get("type") == Some("object")` check discards every such schema even when
/// `Foo` genuinely is an object. A definition may itself be a bare `$ref`, so the chain is
/// followed, each reference at most once (a cycle is not an object). After `resolve_refs`
/// every `$ref` left in the tree is local `#/$defs/...` (a non-local or dangling ref
/// already made the whole schema `None` upstream, in `collect_refs`) — but the dangling
/// case is still guarded here defensively rather than assumed impossible.
fn resolved_schema_is_object(resolved: &Value) -> bool {
    let mut target = resolved;
    let mut followed: HashSet<&str> = HashSet::new();
    while let Some(ref_str) = target.get("$ref").and_then(Value::as_str) {
        let Some(def) = ref_str.strip_prefix('#').and_then(|pointer| resolved.pointer(pointer)) else {
            return false;
        };
        if !followed.insert(ref_str) {
            return false;
        }
        target = def;
    }
    target.get("type").and_then(Value::as_str) == Some("object")
}

/// D4 output extraction: `responses."200".content`, preferring
/// `application/restact+json` then `application/json` — note the REVERSED preference
/// vs. input (`extract_input` prefers plain `application/json` first): a verb's
/// *response* is where the REST:ACT-native media type is most likely to appear
/// (`docs/http-api.md`), whereas request bodies in practice are almost
/// always plain `application/json`. No "first entry" fallback for output (brief: "else
/// None") — an unrecognized-media-type response is common (any `produces` value) and
/// not worth guessing at.
///
/// A client may check a result against this schema, so a response that is not an object, and the
/// host's own placeholder for a verb that declares no output, give none.
fn extract_output(doc: &Value, op: &Value, path: &str) -> Option<Arc<JsonObject>> {
    let content = op.get("responses")?.get("200")?.get("content")?.as_object()?;
    let schema = pick_content(content, &["application/restact+json", "application/json"], false)?;
    let resolved = resolve_refs(doc, schema).or_else(|| {
        eprintln!(
            "restact mcp: openapi path '{}': 200 response schema has an unresolvable \
             $ref — skipping derived output schema for this operation",
            sanitize_line(path)
        );
        None
    })?;
    if is_undeclared_placeholder(&resolved) {
        return None;
    }
    if !resolved_schema_is_object(&resolved) {
        eprintln!(
            "restact mcp: openapi path '{}': 200 response schema has no \"type\": \"object\" at its root — \
             skipping derived output schema for this operation",
            sanitize_line(path)
        );
        return None;
    }
    object_rooted(resolved)
}

/// State `"type": "object"` at the root of a schema that `resolved_schema_is_object` accepted: MCP
/// requires it there, and a bare `$ref` has it only on the definition it points to.
fn object_rooted(resolved: Value) -> Option<Arc<JsonObject>> {
    let Value::Object(mut root) = resolved else { return None };
    root.insert("type".to_string(), Value::String("object".to_string()));
    Some(Arc::new(root))
}

/// The schema a host's generated document gives every verb that declares none (ADR-0054). The verb
/// may return any value, so it is not a promise of an object.
fn is_undeclared_placeholder(schema: &Value) -> bool {
    *schema == serde_json::json!({"type": "object", "additionalProperties": true})
}

/// Pick a `{content}` map's schema by media-type preference, falling back to the first
/// entry present when `fallback_to_first` is set (input only — see `extract_input`).
fn pick_content<'a>(content: &'a Map<String, Value>, prefer: &[&str], fallback_to_first: bool) -> Option<&'a Value> {
    for media_type in prefer {
        if let Some(schema) = content.get(*media_type).and_then(|entry| entry.get("schema")) {
            return Some(schema);
        }
    }
    if fallback_to_first {
        content.values().next().and_then(|entry| entry.get("schema"))
    } else {
        None
    }
}

/// Bundle every LOCAL `#/components/schemas/<name>` `$ref` transitively reachable from
/// `schema` into a `$defs` object on a cloned copy of `schema`, rewriting every such
/// `$ref` to `#/$defs/<name>` (so the extracted schema is self-contained — a client
/// never has to fetch the original OpenAPI document to resolve it). Returns `None` if
/// ANY `$ref` anywhere in the (transitive) schema tree is non-local (doesn't start
/// with `#/components/schemas/`) or points at something the document doesn't define —
/// the whole schema is untrustworthy at that point, not just the one bad pointer, so
/// callers (`extract_input`/`extract_output`) discard it entirely rather than return a
/// schema with a dangling reference.
fn resolve_refs(doc: &Value, schema: &Value) -> Option<Value> {
    let mut node = schema.clone();
    let mut defs = Map::new();
    let mut visited: HashSet<String> = HashSet::new();
    if !collect_refs(doc, &mut node, &mut defs, &mut visited) {
        return None;
    }
    if !defs.is_empty() {
        if let Value::Object(map) = &mut node {
            map.insert("$defs".to_string(), Value::Object(defs));
        }
    }
    Some(node)
}

/// The recursive worker behind `resolve_refs`. `visited` guards cycles: a schema name
/// is inserted into it BEFORE recursing into that schema's own body, so a self- or
/// mutually-referencing schema (`TreeNode` containing `TreeNode` children, say) rewrites
/// the inner `$ref` and stops — it does not re-walk a schema already in flight. Returns
/// `false` (abort) the instant any `$ref` is non-local or unresolvable, at any depth.
fn collect_refs(doc: &Value, node: &mut Value, defs: &mut Map<String, Value>, visited: &mut HashSet<String>) -> bool {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(ref_str)) = map.get("$ref").cloned() {
                let Some(name) = ref_str.strip_prefix("#/components/schemas/") else {
                    return false;
                };
                // The reference may point inside a component, whose whole definition is then bundled. A
                // client decodes `%`, and an escaped component name is not the `$defs` key written here.
                let component = name.split('/').next().unwrap_or(name);
                if name.contains('%')
                    || component.contains('~')
                    || doc.pointer(&format!("/components/schemas/{name}")).is_none()
                {
                    return false;
                }
                map.insert("$ref".to_string(), Value::String(format!("#/$defs/{name}")));
                if visited.insert(component.to_string()) {
                    let Some(referenced) = doc.pointer(&format!("/components/schemas/{component}")) else {
                        return false;
                    };
                    let mut referenced = referenced.clone();
                    if !collect_refs(doc, &mut referenced, defs, visited) {
                        return false;
                    }
                    defs.insert(component.to_string(), referenced);
                }
            }
            // The members beside a `$ref` apply too (JSON Schema 2020-12), so they are walked as well.
            for value in map.values_mut() {
                if !collect_refs(doc, value, defs, visited) {
                    return false;
                }
            }
            true
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                if !collect_refs(doc, item, defs, visited) {
                    return false;
                }
            }
            true
        }
        _ => true,
    }
}

/// Sniff the first non-whitespace byte: `{` => JSON, anything else => YAML (see
/// Cargo.toml's `serde-saphyr` WHY comment).
fn sniff_format(text: &str) -> DocFormat {
    match text.chars().find(|c| !c.is_whitespace()) {
        Some('{') => DocFormat::Json,
        _ => DocFormat::Yaml,
    }
}

/// Parse `text` per `sniff_format`. Both parse into the same `serde_json::Value` —
/// `serde_saphyr::from_str` works against any `Deserialize` target, not just its own
/// `Value` type, so this needs no intermediate conversion.
fn parse_document(text: &str) -> anyhow::Result<Value> {
    match sniff_format(text) {
        DocFormat::Json => Ok(serde_json::from_str(text)?),
        DocFormat::Yaml => {
            // Only `true`/`false` are booleans: yes/no/on/off stay strings (serde-saphyr defaults to YAML 1.1 booleans).
            let mut o = serde_saphyr::Options::default();
            o.strict_booleans = true;
            Ok(serde_saphyr::from_str_with_options(text, o)?)
        }
    }
}

/// A local `RESTACT_MCP_OPENAPI` file that cannot be read or parsed: a configuration error, so
/// `mcp::run` exits 2 for it. A URL that fails to fetch is not this (the server failed).
#[derive(Debug)]
pub struct LocalFileError(String);

impl std::fmt::Display for LocalFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LocalFileError {}

/// `url` for a log line: `scheme://host[:port]/path` with userinfo, query and fragment removed,
/// since any of them may carry a credential. A value that does not parse as a URL is not shown.
fn redact_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) if u.host_str().is_some() => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            format!("'{u}'")
        }
        _ => "not a valid URL".to_string(),
    }
}

/// Load and index an OpenAPI document named by `value` (a `HostConfig.openapi` value —
/// see config.rs): an `http://`/`https://` URL is fetched once (no bearer — see below)
/// and any failure (network, non-2xx, unparseable) is a WARN-AND-CONTINUE (`Ok(None)`):
/// the document is a nice-to-have runtime fetch, and a transient failure to reach it
/// shouldn't take the whole bridge down. Anything else is treated as a file path;
/// read/parse failure there is an `Err` — a broken `RESTACT_MCP_OPENAPI` file path is an
/// operator configuration mistake, caught at startup, same posture as this crate's
/// other config errors (config.rs).
///
/// No bearer token on the URL fetch: an OpenAPI document is a public API description,
/// not a runs-as-caller REST:ACT call — sending the operator's bearer to whatever URL
/// happens to be configured here would leak it to a third party this module has no
/// runs-as-caller relationship with.
pub async fn load(value: &str, env_var: &str) -> anyhow::Result<Option<LoadedDoc>> {
    if is_http_url(value) {
        match fetch_and_parse(value.trim()).await {
            Ok((doc, raw, format)) => Ok(Some(LoadedDoc { schemas: SchemaIndex::build(&doc), raw, format })),
            Err(err) => {
                eprintln!(
                    "restact mcp: fetching/parsing OpenAPI document {} (from {env_var}) \
                     failed: {} — continuing without derived schemas for this host",
                    redact_url(value.trim()),
                    sanitize_line(&err.to_string())
                );
                Ok(None)
            }
        }
    } else {
        let label = file_label(value, env_var);
        let text = std::fs::read_to_string(value).map_err(|err| LocalFileError(format!("reading {label}: {err}")))?;
        let doc = parse_document(&text).map_err(|err| LocalFileError(format!("parsing {label}: {err}")))?;
        let format = sniff_format(&text);
        Ok(Some(LoadedDoc { schemas: SchemaIndex::build(&doc), raw: text, format }))
    }
}

/// Whether `value` names a URL to fetch: after trimming, its scheme is `http` or `https`, in any
/// case, as the URL parser reads it (`HTTPS://x`, ` http://x` and `https:/x` all are). Anything else,
/// including a Windows path such as `C:\x`, is a file path.
fn is_http_url(value: &str) -> bool {
    let value = value.trim();
    let Some((scheme, _)) = value.split_once(':') else {
        return false;
    };
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

/// How a configured local file is named in a message. A value that could carry a credential is
/// not shown at all, only the variable that holds it: one with an `@` before its first `/`, a
/// scheme-relative `//` value, or a `scheme://` value with an `@` in its authority. One that parses
/// as an absolute URL with a host is shown through [`redact_url`]. A real path is shown as it is.
fn file_label(value: &str, env_var: &str) -> String {
    let value = value.trim();
    let before_slash = value.split('/').next().unwrap_or("");
    let authority_userinfo =
        value.split_once("://").is_some_and(|(_, rest)| rest.split('/').next().unwrap_or("").contains('@'));
    if value.starts_with("//") || before_slash.contains('@') || authority_userinfo {
        return format!("the OpenAPI file named by {env_var}");
    }
    match reqwest::Url::parse(value) {
        Ok(u) if u.host_str().is_some() => {
            format!("OpenAPI file {}", redact_url(value))
        }
        _ => format!("OpenAPI file '{value}'"),
    }
}

/// Cap on a fetched OpenAPI document's body size (10 MiB — comfortably above any
/// legitimate REST:ACT service's discovery-derived OpenAPI doc, which is generated, not
/// hand-authored). Enforced by actually counting received bytes as they stream in (see
/// `read_capped_body`), not by trusting a declared `Content-Length` — a hostile host
/// controls that header too.
const MAX_OPENAPI_DOC_BYTES: usize = 10 * 1024 * 1024;

/// Fetch and parse an OpenAPI document from `url` — this is the one HTTP call in the
/// whole M6 resolution chain (module doc), reachable with an attacker-influenceable URL
/// (`resolve_advertised`'s discovery-advertised `service.openapi` passes a compromised
/// host's own claim through verbatim) at startup AND, while unresolved, on every
/// `tools/list`. Hardened accordingly: `restact::host::http_client_for` bounds connect/total
/// time and redirect count and skips an ambient proxy for an http URL (shared with
/// `HostClient` so this can't regress by hand-rolling a bare client), and `read_capped_body` bounds the body actually buffered in
/// memory before it's handed to the YAML/JSON parser.
async fn fetch_and_parse(url: &str) -> anyhow::Result<(Value, String, DocFormat)> {
    fetch_and_parse_as(url, None, restact::host::REQUEST_TIMEOUT).await
}

/// `fetch_and_parse`, optionally with a bearer. Only the caller-specific fetch of the host's own
/// document under the host's base URL passes one (`fetch_for_caller`); every other fetch is bearer-free.
async fn fetch_and_parse_as(
    url: &str,
    bearer: Option<&str>,
    timeout: std::time::Duration,
) -> anyhow::Result<(Value, String, DocFormat)> {
    // A request carrying the bearer follows no redirect.
    let client = if bearer.is_some() {
        restact::host::http_client_no_redirect(Some(url), timeout)?
    } else {
        restact::host::http_client_for(Some(url), timeout)?
    };
    let mut request = client.get(url);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    // A reqwest error prints the request URL, query and all; the URL may carry a credential.
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status}");
    }
    let bytes = read_capped_body(response, MAX_OPENAPI_DOC_BYTES).await?;
    let text = String::from_utf8(bytes).map_err(|err| anyhow::anyhow!("response body is not valid UTF-8: {err}"))?;
    let doc = parse_document(&text)?;
    let format = sniff_format(&text);
    Ok((doc, text, format))
}

/// Read `response`'s body via its byte stream, aborting the moment the running total
/// would exceed `max_bytes` — rather than `.bytes()`/`.text()`, which buffer the WHOLE
/// body unconditionally regardless of size. This matters specifically because the body
/// can come from a hostile/compromised host (see `fetch_and_parse`'s doc comment): a
/// declared `Content-Length` can't be trusted either, since the same host controls it,
/// so this counts bytes as they actually arrive instead of trusting any header.
async fn read_capped_body(response: reqwest::Response, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    use futures_util::StreamExt;

    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(reqwest::Error::without_url)?;
        buf.extend_from_slice(&chunk);
        if buf.len() > max_bytes {
            anyhow::bail!("response body exceeded the {max_bytes}-byte cap");
        }
    }
    Ok(buf)
}

/// `fetch_and_parse`, wrapped into a `LoadedDoc` — the shape both `resolve_advertised`
/// and `resolve_probed` need (each of which already has a candidate URL in hand, not a
/// raw `HostConfig.openapi` value the way `load` does).
async fn fetch_doc(url: &str) -> anyhow::Result<LoadedDoc> {
    let (doc, raw, format) = fetch_and_parse(url).await?;
    Ok(LoadedDoc { schemas: SchemaIndex::build(&doc), raw, format })
}

/// Join a discovery-advertised `service.openapi` URI reference against the discovery
/// document's OWN url (`{base}/.well-known/restact` — ADR-0054: "resolved relative to
/// the discovery document's own URL, so it survives reverse proxies"), per normal URI
/// reference-resolution rules: an absolute-path reference (`/openapi.json`) replaces
/// the whole path, a path-relative one (`openapi.json`) resolves against the
/// discovery URL's own directory, and an already-absolute URL passes through
/// unchanged. `None` if `reference` isn't parseable as a URI reference at all (a
/// malformed advertisement) — the caller treats that the same as a fetch failure.
fn join_against_discovery_url(host_base_url: &str, reference: &str) -> Option<String> {
    let discovery_url = format!("{host_base_url}/.well-known/restact");
    let base = reqwest::Url::parse(&discovery_url).ok()?;
    base.join(reference).ok().map(|url| url.to_string())
}

/// Resolution chain step 2: if `discovery_doc` advertises `service.openapi`, resolve it
/// against the discovery URL and fetch it. Returns `None` — with NO warning — when the
/// document simply doesn't advertise one (not every host does; that's not a failure).
/// Returns `None` WITH a stderr warning when it advertises one but resolving the
/// reference or fetching it fails, so the caller (`resolve_from_discovery`) knows to
/// fall through to conventional probing (step 3) either way.
async fn resolve_advertised(host_base_url: &str, discovery_doc: &DiscoveryDoc) -> Option<LoadedDoc> {
    let reference = discovery_doc.service.openapi.as_deref()?;
    let Some(url) = join_against_discovery_url(host_base_url, reference) else {
        eprintln!(
            "restact mcp: discovery-advertised OpenAPI reference could not be \
             resolved against the discovery URL — falling back to conventional probing"
        );
        return None;
    };
    match fetch_doc(&url).await {
        Ok(doc) => Some(doc),
        Err(err) => {
            eprintln!(
                "restact mcp: fetching discovery-advertised OpenAPI document {} failed: \
                 {} — falling back to conventional probing",
                redact_url(&url),
                sanitize_line(&err.to_string())
            );
            None
        }
    }
}

/// The caller's own view of the host's document. Since the host lists a verb only to a caller
/// who may read or invoke it, its advertised `/openapi.json` differs per caller, and the shared
/// anonymous copy lacks every verb the caller alone can see. When `bearer` is set and the
/// advertised URL resolves under the host's base URL (its origin and path prefix), fetch it WITH
/// that bearer, for this request only: the result is returned to the caller and never stored. A
/// cross-origin or out-of-prefix advertisement, an unadvertised document and an operator override
/// (which the caller of this function never asks about) get no bearer: `None`, and the shared
/// document applies. A failed fetch is `None` too, so it never fails the call; it logs one line
/// per host (`logged` is that host's flag), not one per call. `timeout` is the bridge's
/// configured request timeout.
pub async fn fetch_for_caller(
    host_name: &str,
    host_base_url: &str,
    discovery_doc: &DiscoveryDoc,
    bearer: &str,
    timeout: std::time::Duration,
    logged: &std::sync::atomic::AtomicBool,
) -> Option<SchemaIndex> {
    let reference = discovery_doc.service.openapi.as_deref()?;
    let url = join_against_discovery_url(host_base_url, reference)?;
    let under_base = match (reqwest::Url::parse(&url), reqwest::Url::parse(host_base_url)) {
        (Ok(u), Ok(b)) => restact::host::is_under_base(&u, &b),
        _ => false,
    };
    if !under_base {
        return None;
    }
    match fetch_and_parse_as(&url, Some(bearer), timeout).await {
        Ok((doc, _raw, _format)) => Some(SchemaIndex::build(&doc)),
        Err(err) => {
            if !logged.swap(true, std::sync::atomic::Ordering::Relaxed) {
                eprintln!(
                    "restact mcp: host '{host_name}': fetching the caller's OpenAPI document {} \
                     failed: {} - using the shared document (logged once per host)",
                    redact_url(&url),
                    sanitize_line(&err.to_string())
                );
            }
            None
        }
    }
}

/// Resolution chain step 3: try `<base>/openapi.json` then `<base>/openapi.yaml`.
/// Speculative — probing an arbitrary REST:ACT host that simply doesn't publish either
/// conventional path is the ordinary case, not a misconfiguration, so a miss (network
/// error, non-2xx, unparseable body) at either is SILENT, matching `SchemaIndex`'s own
/// "degrade, don't warn" posture for anything downstream of a missing document.
async fn resolve_probed(host_base_url: &str) -> Option<LoadedDoc> {
    for suffix in ["/openapi.json", "/openapi.yaml"] {
        let url = format!("{host_base_url}{suffix}");
        if let Ok(doc) = fetch_doc(&url).await {
            return Some(doc);
        }
    }
    None
}

/// Resolution chain steps 2-3 combined: discovery-advertised, else conventional probe.
/// `host_name` is only for the stderr "chosen source" log line on success — callers
/// control whether/how to log a `None` result themselves (see `resolve`'s one-time
/// startup log vs. `bridge.rs::refresh_catalog`'s silent lazy retry, which would
/// otherwise spam stderr on every `tools/list` against a host with no document at all).
pub async fn resolve_from_discovery(
    host_name: &str,
    host_base_url: &str,
    discovery_doc: &DiscoveryDoc,
) -> Option<LoadedDoc> {
    if let Some(doc) = resolve_advertised(host_base_url, discovery_doc).await {
        eprintln!("restact mcp: host '{host_name}' OpenAPI document source: discovery-advertised");
        return Some(doc);
    }
    if let Some(doc) = resolve_probed(host_base_url).await {
        eprintln!("restact mcp: host '{host_name}' OpenAPI document source: conventional probe");
        return Some(doc);
    }
    None
}

/// Why discovery failed, for the log: no body text, and no error text that could quote one.
fn discovery_failure_reason(err: &anyhow::Error) -> String {
    if let Some(failure) = err.downcast_ref::<DiscoveryHttpFailure>() {
        let status = failure.status.as_u16();
        return match &failure.location {
            Some(to) => format!("discovery answered HTTP {status}, a redirect to {to}"),
            None => format!("discovery answered HTTP {status}"),
        };
    }
    if err.is::<serde_json::Error>() {
        return "the discovery document is not valid".to_string();
    }
    if err.is::<DiscoveryTooLarge>() {
        return "the discovery document is too large".to_string();
    }
    // A redirect the client's own policy refused: its cause is that policy's text, which names an origin.
    let refused = err.downcast_ref::<reqwest::Error>().filter(|e| e.is_redirect());
    match refused.and_then(std::error::Error::source) {
        Some(why) => sanitize_line(&why.to_string()),
        None => "host unreachable".to_string(),
    }
}

/// The full per-host resolution chain (module doc), run once at startup by `main.rs`
/// for each configured host. `env_value` is that host's own resolved
/// `RESTACT_MCP_OPENAPI[_<NAME>]`, if any (`HostConfig.openapi`); when set, this is the
/// WHOLE chain — steps 2-3 are never attempted, matching `load`'s pre-M3 semantics
/// exactly (a bad file is a startup error via `?`; a bad URL warns and returns `None`,
/// both untouched by this milestone). When absent, discovery is fetched once here to
/// try steps 2-3; a host unreachable at startup degrades to `None` without erroring
/// the whole bridge — `bridge.rs`'s lazy re-resolution picks it up once the host is up.
pub async fn resolve(
    host_name: &str,
    env_value: Option<&str>,
    env_var: &str,
    host: &HostClient,
) -> anyhow::Result<Option<LoadedDoc>> {
    if let Some(value) = env_value {
        let doc = load(value, env_var).await?;
        eprintln!(
            "restact mcp: host '{host_name}' OpenAPI document source: env override{}",
            if doc.is_some() { "" } else { " (degraded, no document)" }
        );
        return Ok(doc);
    }

    let discovery_doc = match host.with_bearer(None).discover().await {
        Ok(doc) => doc,
        Err(err) => {
            eprintln!(
                "restact mcp: host '{host_name}' OpenAPI document source: none yet ({} at startup — will \
                 retry on the first successful tools/list)",
                discovery_failure_reason(&err)
            );
            return Ok(None);
        }
    };

    let doc = resolve_from_discovery(host_name, host.base_url(), &discovery_doc).await;
    if doc.is_none() {
        eprintln!(
            "restact mcp: host '{host_name}' OpenAPI document source: none (no discovery \
             advertisement and no conventional probe hit)"
        );
    }
    Ok(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    const YAML_FIXTURE: &str = include_str!("../../tests/fixtures/m5.openapi.yaml");
    const JSON_FIXTURE: &str = include_str!("../../tests/fixtures/m5.openapi.json");

    fn parsed_fixture() -> &'static Value {
        static DOC: OnceLock<Value> = OnceLock::new();
        DOC.get_or_init(|| parse_document(YAML_FIXTURE).unwrap())
    }

    fn fixture_index() -> &'static SchemaIndex {
        static IDX: OnceLock<SchemaIndex> = OnceLock::new();
        IDX.get_or_init(|| SchemaIndex::build(parsed_fixture()))
    }

    fn discovery_with_openapi(reference: &str) -> DiscoveryDoc {
        serde_json::from_value(serde_json::json!({
            "service": {"openapi": reference},
            "verbs": []
        }))
        .unwrap()
    }

    fn discovery_without_openapi() -> DiscoveryDoc {
        serde_json::from_value(serde_json::json!({"service": {}, "verbs": []})).unwrap()
    }

    #[test]
    fn parse_document_sniffs_formats_yaml12_scalars_and_rejects_malformed() {
        for (label, raw) in [
            ("leading brace json", r#"{"paths": {}}"#),
            ("yaml without leading brace", "paths: {}\n"),
            ("whitespace before json brace", "  \n  {\"paths\": {}}"),
        ] {
            let value = parse_document(raw).unwrap_or_else(|e| panic!("{label}: {e}"));
            assert_eq!(value["paths"], serde_json::json!({}), "{label}");
        }
        assert_eq!(*parsed_fixture(), parse_document(JSON_FIXTURE).unwrap(), "yaml and json fixtures match");

        for (label, bad) in [("malformed yaml", "paths: [this is not: valid"), ("malformed json", "{not valid json")] {
            let err = parse_document(bad).expect_err(label);
            assert!(!err.to_string().is_empty(), "{label}");
        }

        // YAML 1.2 scalars: yes/no/on/off stay strings; 0o17 is octal 15; 017 is decimal 17.
        let v = parse_document("e: [yes, no, on, off, y, n]\n").unwrap();
        assert_eq!(v["e"], serde_json::json!(["yes", "no", "on", "off", "y", "n"]));
        let nums = parse_document("a: 0o17\nb: 017\n").unwrap();
        assert_eq!(nums["a"], serde_json::json!(15));
        assert!(nums["b"].is_number() && nums["b"].as_f64() == Some(17.0));

        // Only a standard `!!` tag sets a type, and an integer outside 64 bits that fits in 128 is refused, not rounded.
        let tagged = parse_document("a: !str 5\nb: !!str 5\nc: !int \"5\"\n").unwrap();
        assert_eq!(tagged, serde_json::json!({"a": 5, "b": "5", "c": "5"}));
        let err = parse_document("maximum: 18446744073709551616\n").expect_err("past 64 bits");
        assert!(err.to_string().contains("out of range"), "{err}");
    }

    #[test]
    fn schema_index_fixture_matching_extraction_and_local_refs() {
        let index = fixture_index();

        // Indexed routes & /act/ prefix stripped.
        assert!(index.lookup("docs/{id}:wordCount", VerbKind::Function).is_some());
        assert!(index.lookup("docs/{id}:summarize", VerbKind::Action).is_some());
        assert!(index.lookup("/act/docs/{id}:wordCount", VerbKind::Function).is_none());

        // Doc-only route and method/kind mismatch are not indexed.
        assert!(index.lookup("docs/{id}", VerbKind::Function).is_none());
        assert!(index.lookup("docs/{id}:mismatched", VerbKind::Function).is_none());
        assert!(index.lookup("docs/{id}:mismatched", VerbKind::Action).is_none());

        // Extraction preferences & fallback media types.
        let legacy = index.lookup("docs/{id}:legacyImport", VerbKind::Action).unwrap();
        assert!(legacy.input.as_ref().unwrap()["properties"].get("raw").is_some());
        let summarize = index.lookup("docs/{id}:summarize", VerbKind::Action).unwrap();
        assert!(summarize.output.as_ref().unwrap()["properties"].get("language").is_some());

        // Non-object input & bare top-level $ref (object vs non-object).
        assert!(index.lookup("docs/{id}:bulkTag", VerbKind::Action).unwrap().input.is_none());
        let ref_obj = index.lookup("docs/{id}:refObject", VerbKind::Action).unwrap().input.as_ref().unwrap();
        assert_eq!(ref_obj["type"], "object", "MCP requires the type at the root of an inputSchema");
        assert!(ref_obj["properties"]["tag"].is_object() && !ref_obj.contains_key("$ref"), "{ref_obj:?}");
        assert!(!ref_obj.contains_key("$defs"), "a definition nothing refers to is not sent twice: {ref_obj:?}");
        assert!(index.lookup("docs/{id}:refNonObject", VerbKind::Action).unwrap().input.is_none());

        // Local $ref bundled into $defs and rewritten.
        let wc = index.lookup("docs/{id}:wordCount", VerbKind::Function).unwrap().input.as_ref().unwrap();
        assert_eq!(wc["properties"]["options"]["$ref"], "#/$defs/CountOptions");
        assert!(wc["$defs"]["CountOptions"]["properties"]["caseSensitive"].is_object());
    }

    /// An `outputSchema` is a promise a client may check a result against, so only a response the
    /// document really describes as an object gives one.
    #[test]
    fn only_a_described_object_response_gives_an_output_schema() {
        let output = |schema: Value| {
            let doc = serde_json::json!({
                "paths": {"/act/x:y": {"get": {
                    "x-restact-verb": {},
                    "responses": {"200": {"content": {"application/json": {"schema": schema}}}}
                }}},
                "components": {"schemas": {
                    "Obj": {"type": "object", "properties": {"a": {"type": "string"}}},
                    "Holder": {"type": "object", "properties": {
                        "inner": {"type": "object"},
                        "list": {"type": "array"},
                        "back": {"$ref": "#/components/schemas/Holder/properties/inner"}
                    }},
                    "a/b": {"type": "object"},
                    "c%d": {"type": "object"},
                    "List": {"type": "array", "items": {"type": "string"}},
                    "Alias": {"$ref": "#/components/schemas/Obj"},
                    "ListAlias": {"$ref": "#/components/schemas/List"},
                    "Loop": {"$ref": "#/components/schemas/Loop"}
                }}
            });
            SchemaIndex::build(&doc).lookup("x:y", VerbKind::Function).and_then(|s| s.output.clone())
        };
        for none in [
            serde_json::json!({"type": "object", "additionalProperties": true}),
            serde_json::json!({"type": "array", "items": {}}),
            serde_json::json!({"type": "string"}),
            serde_json::json!({"type": ["object", "null"]}),
            serde_json::json!({}),
            serde_json::json!({"allOf": [{"$ref": "#/components/schemas/Obj"}]}),
            serde_json::json!({"$ref": "#/components/schemas/List"}),
            serde_json::json!({"$ref": "#/components/schemas/Loop"}),
            serde_json::json!({"$ref": "#/components/schemas/ListAlias"}),
            serde_json::json!({"$ref": "#/components/schemas/Missing"}),
            serde_json::json!({"$ref": "#/components/schemas/Holder/properties/missing"}),
            serde_json::json!({"$ref": "#/components/schemas/Holder/properties/list"}),
            serde_json::json!({"$ref": "#/components/schemas/a~1b"}),
            serde_json::json!({"$ref": "#/components/schemas/c%d"}),
            serde_json::json!({"$ref": "#/components/schemas/Obj", "properties": {"z": {"$ref": "#/components/schemas/Missing"}}}),
            // Below an object root only the reference itself can rule the schema out.
            serde_json::json!({"type": "object", "properties": {"z": {"$ref": "#/components/schemas/Holder/properties/missing"}}}),
            serde_json::json!({"type": "object", "properties": {"z": {"$ref": "#/components/schemas/a~1b"}}}),
        ] {
            assert_eq!(output(none.clone()), None, "{none}");
        }
        for some in [
            serde_json::json!({"type": "object"}),
            serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}, "additionalProperties": true}),
            serde_json::json!({"$ref": "#/components/schemas/Obj"}),
            serde_json::json!({"$ref": "#/components/schemas/Alias"}),
            serde_json::json!({"$ref": "#/components/schemas/Holder"}),
            serde_json::json!({"$ref": "#/components/schemas/Holder/properties/inner"}),
            serde_json::json!({"$ref": "#/components/schemas/Holder/properties/back"}),
            serde_json::json!({"type": "object", "properties": {"i": {"$ref": "#/components/schemas/Holder/properties/inner"}}}),
        ] {
            let schema = output(some.clone()).unwrap_or_else(|| panic!("no output schema for {some}"));
            // MCP revisions before 2026-07-28 require the type at the root, where a client does not follow a `$ref`.
            assert_eq!(schema.get("type"), Some(&serde_json::json!("object")), "{some}");
            assert_eq!(schema.get("$ref").is_some(), some.get("$ref").is_some(), "the reference stays: {some}");
        }
        let inside = output(serde_json::json!({"$ref": "#/components/schemas/Holder/properties/inner"})).unwrap();
        assert_eq!(inside["$ref"], "#/$defs/Holder/properties/inner");
        assert_eq!(inside.get("$defs").unwrap().pointer("/Holder/properties/inner/type").unwrap(), "object");
        let beside = output(serde_json::json!({
            "$ref": "#/components/schemas/Obj",
            "properties": {"z": {"$ref": "#/components/schemas/List"}}
        }))
        .unwrap();
        assert_eq!(beside["properties"]["z"]["$ref"], "#/$defs/List", "a reference beside the root one is bundled too");
        assert_eq!(beside["$defs"]["List"]["type"], "array");
    }

    /// The bridge adds its own arguments at the root of an input schema, so the root holds the members of
    /// the definition that a bare `$ref` body points to.
    #[test]
    fn a_ref_input_holds_the_members_of_its_definition_at_the_root() {
        let input = |schema: Value| {
            let doc = serde_json::json!({
                "paths": {"/act/x:y": {"post": {
                    "x-restact-verb": {"kind": "action"},
                    "requestBody": {"content": {"application/json": {"schema": schema}}},
                    "responses": {}
                }}},
                "components": {"schemas": {
                    "Leaf": {"type": "string"},
                    "Obj": {
                        "type": "object", "description": "the body", "required": ["a"],
                        "properties": {"a": {"$ref": "#/components/schemas/Leaf"}}, "additionalProperties": false
                    },
                    "Alias": {"$ref": "#/components/schemas/Obj", "description": "an alias"},
                    "Tree": {"type": "object", "properties": {"kids": {
                        "type": "array", "items": {"$ref": "#/components/schemas/Tree"}
                    }}},
                    "Own": {
                        "type": "object", "properties": {"n": {"$ref": "#/components/schemas/Own/$defs/N"}},
                        "$defs": {"N": {"type": "integer"}}
                    },
                    "Need": {"$ref": "#/components/schemas/Obj", "required": ["b"]},
                    "Noted": {"$ref": "#/components/schemas/Obj", "examples": [{"a": "x"}], "x-note": 1},
                    "Node": {"type": "object", "properties": {"next": {"$ref": "#/components/schemas/Link"}}},
                    "Link": {"type": "object", "properties": {"node": {"$ref": "#/components/schemas/Node"}}},
                    "Hold": {"properties": {"body": {"type": "object", "title": "inner"}}},
                    "Draft7": {"$schema": "http://json-schema.org/draft-07/schema#", "type": "object"},
                    "NamedId": {"type": "object", "properties": {"$id": {"type": "string"}}},
                    "Chain": {"type": "object", "properties": {"next": {
                        "anyOf": [{"$ref": "#/components/schemas/Chain"}, {"type": "null"}]
                    }}},
                    "Id": {"$id": "https://example.com/id", "type": "object"},
                    "InList": {"type": "object", "allOf": [{"$anchor": "part"}]},
                    "Anchor": {"type": "object", "properties": {"leaf": {"$anchor": "leaf"}}},
                    "Dynamic": {"type": "object", "$defs": {"T": {"$dynamicAnchor": "T"}}},
                    "DynamicRef": {"type": "object", "properties": {"t": {"$dynamicRef": "#T"}}}
                }}
            });
            let index = SchemaIndex::build(&doc);
            Value::Object((*index.lookup("x:y", VerbKind::Action).unwrap().input.clone().unwrap()).clone())
        };
        let to = |name: &str| serde_json::json!({"$ref": format!("#/components/schemas/{name}")});
        let obj = |description: &str| {
            serde_json::json!({
                "type": "object", "description": description, "required": ["a"],
                "properties": {"a": {"$ref": "#/$defs/Leaf"}}, "additionalProperties": false,
                "$defs": {"Leaf": {"type": "string"}}
            })
        };
        assert_eq!(input(to("Obj")), obj("the body"));
        assert_eq!(input(to("Alias")), obj("an alias"), "the text nearest the root wins");

        let tree = input(to("Tree"));
        assert_eq!(tree["properties"]["kids"]["items"]["$ref"], "#/$defs/Tree");
        assert_eq!(tree["$defs"]["Tree"]["properties"], tree["properties"], "a definition still in use stays");
        let own = input(to("Own"));
        assert_eq!(own["properties"]["n"]["$ref"], "#/$defs/Own/$defs/N");
        assert_eq!(own["$defs"]["Own"]["$defs"]["N"]["type"], "integer");

        let noted = input(to("Noted"));
        assert_eq!(
            noted["required"],
            serde_json::json!(["a"]),
            "an annotation beside the reference constrains nothing"
        );
        assert_eq!((&noted["examples"], &noted["x-note"]), (&serde_json::json!([{"a": "x"}]), &serde_json::json!(1)));
        let node = input(to("Node"));
        assert_eq!(node["properties"]["next"]["$ref"], "#/$defs/Link");
        assert!(node["$defs"]["Node"].is_object(), "another definition still refers to it: {node}");
        assert_eq!(input(to("Hold/properties/body")), serde_json::json!({"type": "object", "title": "inner"}));
        assert_eq!(input(to("Draft7")), serde_json::json!({"type": "object"}), "a copy keeps the root's dialect");
        let mut dialect = to("Draft7");
        dialect["$schema"] = serde_json::json!("https://json-schema.org/draft/2020-12/schema");
        assert_eq!(
            input(dialect),
            serde_json::json!({"type": "object"}),
            "a dialect beside the reference is no constraint"
        );
        assert!(input(to("Chain"))["$defs"]["Chain"].is_object(), "a reference in a list counts as a use");
        assert!(input(to("NamedId"))["properties"]["$id"].is_object());

        // Copying these would change what the schema means, so the reference stays.
        let mut beside = to("Obj");
        beside["required"] = serde_json::json!(["b"]);
        for kept in [beside, to("Need"), to("Id"), to("InList"), to("Anchor"), to("Dynamic"), to("DynamicRef")] {
            assert!(input(kept.clone()).get("$ref").is_some(), "{kept}");
        }
    }

    #[test]
    fn schema_index_inline_routes_media_preference_and_ref_edge_cases() {
        // Empty document.
        assert_eq!(SchemaIndex::build(&serde_json::json!({})).route_count(), 0);

        // Unbound route strips only the leading slash.
        let unbound = serde_json::json!({
            "paths": {"/:bulkImport": {"post": {
                "x-restact-verb": {"name": "bulkImport", "kind": "action"},
                "responses": {"200": {"content": {"application/json": {"schema": {"type": "object"}}}}}
            }}}
        });
        assert!(SchemaIndex::build(&unbound).lookup(":bulkImport", VerbKind::Action).is_some());

        // Input prefers application/json over application/restact+json.
        let pref = serde_json::json!({
            "paths": {"/act/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {
                    "application/restact+json": {"schema": {"type": "object", "properties": {"from": {"const": "restact"}}}},
                    "application/json": {"schema": {"type": "object", "properties": {"from": {"const": "json"}}}}
                }},
                "responses": {}
            }}}
        });
        let pref_in = SchemaIndex::build(&pref).lookup("x:y", VerbKind::Action).unwrap().input.clone().unwrap();
        assert_eq!(pref_in["properties"]["from"]["const"], serde_json::json!("json"));

        // Absent requestBody leaves input None while keeping output.
        let no_body = serde_json::json!({
            "paths": {"/act/x:y": {"get": {
                "x-restact-verb": {},
                "responses": {"200": {"content": {"application/json": {"schema": {"type": "object"}}}}}
            }}}
        });
        let nb = SchemaIndex::build(&no_body);
        let nb_s = nb.lookup("x:y", VerbKind::Function).unwrap();
        assert!(nb_s.input.is_none() && nb_s.output.is_some());

        // Transitive nested refs.
        let nested = serde_json::json!({
            "paths": {"/act/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object", "properties": {"a": {"$ref": "#/components/schemas/A"}}
                }}}},
                "responses": {}
            }}},
            "components": {"schemas": {
                "A": {"type": "object", "properties": {"b": {"$ref": "#/components/schemas/B"}}},
                "B": {"type": "object", "properties": {"value": {"type": "string"}}}
            }}
        });
        let n_in = SchemaIndex::build(&nested).lookup("x:y", VerbKind::Action).unwrap().input.clone().unwrap();
        assert_eq!(n_in["properties"]["a"]["$ref"], "#/$defs/A");
        assert_eq!(n_in["$defs"]["A"]["properties"]["b"]["$ref"], "#/$defs/B");
        assert!(n_in["$defs"]["B"]["properties"]["value"].is_object());

        // Cyclic refs bundle without looping.
        let cyclic = serde_json::json!({
            "paths": {"/act/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object", "properties": {"root": {"$ref": "#/components/schemas/TreeNode"}}
                }}}},
                "responses": {}
            }}},
            "components": {"schemas": {"TreeNode": {
                "type": "object",
                "properties": {
                    "value": {"type": "string"},
                    "children": {"type": "array", "items": {"$ref": "#/components/schemas/TreeNode"}}
                }
            }}}
        });
        let c_in = SchemaIndex::build(&cyclic).lookup("x:y", VerbKind::Action).unwrap().input.clone().unwrap();
        assert_eq!(c_in["properties"]["root"]["$ref"], "#/$defs/TreeNode");
        assert_eq!(c_in["$defs"]["TreeNode"]["properties"]["children"]["items"]["$ref"], "#/$defs/TreeNode");

        // Non-local and unresolvable local refs drop the schema to None.
        for (label, doc) in [
            (
                "non-local ref",
                serde_json::json!({
                    "paths": {"/act/x:y": {"post": {
                        "x-restact-verb": {"kind": "action"},
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object", "properties": {"a": {"$ref": "https://example.com/external.json#/Thing"}}
                        }}}},
                        "responses": {}
                    }}}
                }),
            ),
            (
                "unresolvable local ref",
                serde_json::json!({
                    "paths": {"/act/x:y": {"post": {
                        "x-restact-verb": {"kind": "action"},
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object", "properties": {"a": {"$ref": "#/components/schemas/Missing"}}
                        }}}},
                        "responses": {}
                    }}},
                    "components": {"schemas": {}}
                }),
            ),
        ] {
            let idx = SchemaIndex::build(&doc);
            assert!(idx.lookup("x:y", VerbKind::Action).unwrap().input.is_none(), "{label}");
        }
    }

    #[tokio::test]
    async fn load_from_files_valid_and_startup_error_cases() {
        let yaml_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/m5.openapi.yaml");
        let yaml_doc = load(yaml_path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(yaml_doc.format, DocFormat::Yaml);
        assert_eq!(yaml_doc.raw, YAML_FIXTURE);
        assert!(yaml_doc.raw.contains("x-restact-verb"));
        assert!(yaml_doc.schemas.lookup("docs/{id}:wordCount", VerbKind::Function).is_some());

        let json_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/m5.openapi.json");
        let json_doc = load(json_path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(json_doc.format, DocFormat::Json);
        assert_eq!(json_doc.raw, JSON_FIXTURE);
        assert!(json_doc.schemas.lookup("docs/{id}:summarize", VerbKind::Action).is_some());

        let missing = load("/no/such/file.openapi.yaml", "RESTACT_MCP_OPENAPI").await.unwrap_err();
        assert!(missing.to_string().contains("no/such/file.openapi.yaml"));

        let bad_path = std::env::temp_dir().join(format!("restact-mcp-openapi-test-{}.yaml", std::process::id()));
        std::fs::write(&bad_path, "paths: [this is not: valid").unwrap();
        let bad_err = load(bad_path.to_str().unwrap(), "RESTACT_MCP_OPENAPI").await.unwrap_err();
        let _ = std::fs::remove_file(&bad_path);
        assert!(bad_err.to_string().contains("parsing OpenAPI file"));
    }

    #[tokio::test]
    async fn load_from_urls_fetches_sniffs_and_degrades_on_failure_or_oversize() {
        // Sniffed by body even with yaml content-type header.
        let (url, _h) =
            restact::testing::mock_once(200, "content-type: application/yaml\r\n", JSON_FIXTURE.as_bytes()).await;
        let doc = load(&url, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(doc.format, DocFormat::Json);
        assert_eq!(doc.raw, JSON_FIXTURE);
        assert!(doc.schemas.lookup("docs/{id}:wordCount", VerbKind::Function).is_some());

        // 500 error, unparseable body, and oversized body all warn-and-degrade to Ok(None).
        let (url500, _h) = restact::testing::mock_once(500, "content-type: text/plain\r\n", b"boom").await;
        assert!(load(&url500, "RESTACT_MCP_OPENAPI").await.unwrap().is_none(), "500 degrades");

        let (url_bad, _h) =
            restact::testing::mock_once(200, "content-type: application/json\r\n", b"not json and not yaml: [").await;
        assert!(load(&url_bad, "RESTACT_MCP_OPENAPI").await.unwrap().is_none(), "unparseable degrades");

        let oversized: &'static [u8] = Box::leak(vec![b'a'; MAX_OPENAPI_DOC_BYTES + 1].into_boxed_slice());
        let (url_big, _h) = restact::testing::mock_once(200, "content-type: application/yaml\r\n", oversized).await;
        assert!(load(&url_big, "RESTACT_MCP_OPENAPI").await.unwrap().is_none(), "oversized degrades");
    }

    #[test]
    fn join_against_discovery_url_cases() {
        let cases = [
            ("absolute path", "http://host.example:8080", "/openapi.json", "http://host.example:8080/openapi.json"),
            (
                "path-relative",
                "http://host.example:8080",
                "openapi.json",
                "http://host.example:8080/.well-known/openapi.json",
            ),
            (
                "absolute url",
                "http://host.example:8080",
                "https://spec.example.com/spec.yaml",
                "https://spec.example.com/spec.yaml",
            ),
            (
                "prefixed base",
                "http://host.example:8080/restact",
                "/restact/openapi.json",
                "http://host.example:8080/restact/openapi.json",
            ),
        ];
        for (label, base, reference, want) in cases {
            assert_eq!(join_against_discovery_url(base, reference).unwrap(), want, "{label}");
        }
    }

    #[tokio::test]
    async fn resolve_from_discovery_precedence_and_fallback() {
        // Advertised wins without probing.
        let (url, h) =
            restact::testing::mock_once(200, "content-type: application/json\r\n", br#"{"paths": {}}"#).await;
        assert!(resolve_from_discovery("test-host", &url, &discovery_with_openapi("/spec.json")).await.is_some());
        assert_eq!(h.await.unwrap().path, "/spec.json");

        // Advertised 500 falls through to /openapi.json.
        let (url, h) = restact::testing::mock_sequence(vec![
            (500, "content-type: text/plain\r\n".to_string(), b"boom" as &[u8]),
            (200, "content-type: application/json\r\n".to_string(), br#"{"paths": {}}"# as &[u8]),
        ])
        .await;
        assert!(resolve_from_discovery("test-host", &url, &discovery_with_openapi("/spec.json")).await.is_some());
        let cap = h.await.unwrap();
        assert_eq!((cap.len(), cap[0].path.as_str(), cap[1].path.as_str()), (2, "/spec.json", "/openapi.json"));

        // Unadvertised probes /openapi.json then /openapi.yaml.
        let (url, h) = restact::testing::mock_sequence(vec![
            (404, String::new(), b"" as &[u8]),
            (200, "content-type: application/yaml\r\n".to_string(), b"paths: {}\n" as &[u8]),
        ])
        .await;
        let doc = resolve_from_discovery("test-host", &url, &discovery_without_openapi()).await.unwrap();
        assert_eq!(doc.format, DocFormat::Yaml);
        let cap = h.await.unwrap();
        assert_eq!((cap[0].path.as_str(), cap[1].path.as_str()), ("/openapi.json", "/openapi.yaml"));

        // Nothing resolves -> None.
        let (url, _h) = restact::testing::mock_sequence(vec![
            (404, String::new(), b"" as &[u8]),
            (404, String::new(), b"" as &[u8]),
        ])
        .await;
        assert!(resolve_from_discovery("test-host", &url, &discovery_without_openapi()).await.is_none());
    }

    #[tokio::test]
    async fn resolve_env_override_chain() {
        let unreachable = HostClient::new("http://127.0.0.1:1", None).unwrap();

        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/m5.openapi.yaml");
        let doc = resolve("test-host", Some(path), "RESTACT_MCP_OPENAPI", &unreachable).await.unwrap().unwrap();
        assert!(doc.schemas.lookup("docs/{id}:wordCount", VerbKind::Function).is_some());

        let err =
            resolve("test-host", Some("/no/such/file.yaml"), "RESTACT_MCP_OPENAPI", &unreachable).await.unwrap_err();
        assert!(err.to_string().contains("no/such/file.yaml"));

        let (env_url, _h) = restact::testing::mock_once(500, "content-type: text/plain\r\n", b"boom").await;
        assert!(resolve("test-host", Some(&env_url), "RESTACT_MCP_OPENAPI", &unreachable).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn resolve_no_env_chain() {
        let unreachable = HostClient::new("http://127.0.0.1:1", None).unwrap();
        assert!(
            resolve("test-host", None, "RESTACT_MCP_OPENAPI", &unreachable).await.unwrap().is_none(),
            "down host degrades"
        );

        // Uses discovery-advertised document.
        let (url, h) = restact::testing::mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {"openapi": "/spec.json"}, "verbs": []}"# as &[u8],
            ),
            (200, "content-type: application/json\r\n".to_string(), br#"{"paths": {}}"# as &[u8]),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let doc = resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap().unwrap();
        assert_eq!(doc.raw, r#"{"paths": {}}"#);
        let cap = h.await.unwrap();
        assert_eq!((cap[0].path.as_str(), cap[1].path.as_str()), ("/.well-known/restact", "/spec.json"));

        // Falls back to conventional probe when not advertised.
        let (url, h) = restact::testing::mock_sequence(vec![
            (200, "content-type: application/json\r\n".to_string(), br#"{"service": {}, "verbs": []}"# as &[u8]),
            (200, "content-type: application/json\r\n".to_string(), br#"{"paths": {}}"# as &[u8]),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        assert!(resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap().is_some());
        assert_eq!(h.await.unwrap()[1].path, "/openapi.json");

        // Nothing resolves -> None.
        let (url, _h) = restact::testing::mock_sequence(vec![
            (200, "content-type: application/json\r\n".to_string(), br#"{"service": {}, "verbs": []}"# as &[u8]),
            (404, String::new(), b"" as &[u8]),
            (404, String::new(), b"" as &[u8]),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        assert!(resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap().is_none());
    }

    const GOLDEN_CORPUS: &[(&str, &str)] = &[
        ("docs.openapi.yaml", "openapi/examples/docs.openapi.yaml"),
        ("library.openapi.yaml", "openapi/examples/library.openapi.yaml"),
        ("netizen.openapi.yaml", "openapi/examples/netizen.openapi.yaml"),
        ("m5-tests.openapi.yaml", "cli/tests/fixtures/m5.openapi.yaml"),
        ("m5-scripts.openapi.yaml", "cli/scripts/mcp/fixtures/m5.openapi.yaml"),
    ];

    #[test]
    fn yaml_corpus_parses_to_the_committed_golden_json() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        for (name, rel) in GOLDEN_CORPUS {
            let got = parse_document(&std::fs::read_to_string(root.join(rel)).unwrap()).unwrap();
            let golden_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/yaml-golden")
                .join(format!("{name}.json"));
            let want: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&golden_path).unwrap()).unwrap();
            assert_eq!(got, want, "{rel} no longer parses to {}", golden_path.display());
        }
    }

    mod yaml_limits {
        use super::*;

        fn yaml_load(text: &str) -> anyhow::Result<Value> {
            parse_document(text)
        }

        fn nested_block(depth: usize) -> String {
            let mut s = String::new();
            for i in 0..depth {
                s.push_str(&" ".repeat(i * 2));
                s.push_str("a:\n");
            }
            s.push_str(&" ".repeat(depth * 2));
            s.push_str("v: 1\n");
            s
        }

        fn nested_flow(depth: usize) -> String {
            format!("{}1{}\n", "[".repeat(depth), "]".repeat(depth))
        }

        #[test]
        fn depth_and_ordinary_anchors() {
            yaml_load(&nested_block(32)).expect("32 levels of block nesting must parse");
            yaml_load("base: &b {x: 1}\nuse: *b\nother: *b\n").expect("a few aliases are fine");
            assert!(yaml_load(&nested_block(65)).is_err(), "65 block levels must be refused (limit 64)");
            assert!(yaml_load(&nested_block(500)).is_err(), "500 block levels must be refused");
            assert!(yaml_load(&nested_flow(500)).is_err(), "500 flow levels must be refused");
        }

        #[test]
        fn node_budget_and_alias_expansion_bombs_are_refused() {
            let big = format!("[{}]\n", vec!["1"; 300_000].join(","));
            assert!(yaml_load(&big).is_err(), "300k scalars exceed the 250k node budget");
            let ok = format!("[{}]\n", vec!["1"; 1_000].join(","));
            yaml_load(&ok).expect("1k scalars must parse");

            let aliases = vec!["*a"; 2_000].join(",");
            let ratio = format!("x: &a 1\ny: [{aliases}]\n");
            assert!(yaml_load(&ratio).is_err(), "2000 aliases of one anchor must be refused");
            let mut lol = String::from("l0: &l0 [a,a,a,a,a,a,a,a,a,a]\n");
            for i in 1..9 {
                let p = i - 1;
                lol.push_str(&format!("l{i}: &l{i} [{}]\n", vec![format!("*l{p}"); 10].join(",")));
            }
            assert!(yaml_load(&lol).is_err(), "a nested alias expansion bomb must be refused");
        }

        #[test]
        fn scalar_bytes_budget_over_64_mib_is_refused() {
            let huge = format!("k: \"{}\"\n", "x".repeat(70 * 1024 * 1024));
            assert!(yaml_load(&huge).is_err(), "a 70 MiB scalar exceeds the 64 MiB scalar budget");
        }
    }
}
