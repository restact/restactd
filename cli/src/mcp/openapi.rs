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
use restact::host::HostClient;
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
    /// /v1/<obj>`, say), contributes nothing — see the `m5.openapi.yaml` fixture's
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
/// leading `/v1/` (the normal case — every bound verb lives under `/v1/...`), else
/// strip a leading `/` (covers an unbound verb like `/:bulkImport`, which has no `/v1`
/// segment at all). Discovery routes and OpenAPI paths share the `{id}` template
/// syntax verbatim (verified against a real host's discovery document, e.g.
/// `counters/{id}:increment` in `cli/tests/fixtures/discovery-real.json`), so this is an
/// exact string match, never a template-aware comparison.
fn route_key(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/v1/") {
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
    let schema = pick_content(
        content,
        &["application/json", "application/restact+json"],
        true,
    )?;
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
    let obj = resolved.as_object()?;
    Some(Arc::new(obj.clone()))
}

/// Whether a `resolve_refs`-resolved schema describes a JSON object at the top level —
/// ref-aware, because a requestBody that's nothing but a bare top-level `$ref`
/// (`{"$ref": "#/components/schemas/Foo"}`, a common and legitimate OpenAPI pattern)
/// resolves to `{"$ref": "#/$defs/Foo", "$defs": {"Foo": {"type": "object", ...}}}` —
/// the "type" lives on the DEREFERENCED node, not the wrapper, so a naive
/// `resolved.get("type") == Some("object")` check discards every such schema even when
/// `Foo` genuinely is an object. One hop into `$defs` is enough: after `resolve_refs`
/// every `$ref` left in the tree is local `#/$defs/...` (a non-local or dangling ref
/// already made the whole schema `None` upstream, in `collect_refs`) — but the dangling
/// case is still guarded here defensively rather than assumed impossible.
fn resolved_schema_is_object(resolved: &Value) -> bool {
    let target = match resolved.get("$ref").and_then(Value::as_str) {
        Some(ref_str) => {
            let Some(name) = ref_str.strip_prefix("#/$defs/") else {
                return false;
            };
            match resolved.get("$defs").and_then(|defs| defs.get(name)) {
                Some(def) => def,
                None => return false,
            }
        }
        None => resolved,
    };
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
fn extract_output(doc: &Value, op: &Value, path: &str) -> Option<Arc<JsonObject>> {
    let content = op
        .get("responses")?
        .get("200")?
        .get("content")?
        .as_object()?;
    let schema = pick_content(
        content,
        &["application/restact+json", "application/json"],
        false,
    )?;
    let resolved = resolve_refs(doc, schema).or_else(|| {
        eprintln!(
            "restact mcp: openapi path '{}': 200 response schema has an unresolvable \
             $ref — skipping derived output schema for this operation",
            sanitize_line(path)
        );
        None
    })?;
    resolved.as_object().map(|obj| Arc::new(obj.clone()))
}

/// Pick a `{content}` map's schema by media-type preference, falling back to the first
/// entry present when `fallback_to_first` is set (input only — see `extract_input`).
fn pick_content<'a>(
    content: &'a Map<String, Value>,
    prefer: &[&str],
    fallback_to_first: bool,
) -> Option<&'a Value> {
    for media_type in prefer {
        if let Some(schema) = content
            .get(*media_type)
            .and_then(|entry| entry.get("schema"))
        {
            return Some(schema);
        }
    }
    if fallback_to_first {
        content
            .values()
            .next()
            .and_then(|entry| entry.get("schema"))
    } else {
        None
    }
}

/// Bundle every LOCAL `#/components/schemas/<name>` `$ref` transitively reachable from
/// `schema` into a `$defs` object on a cloned copy of `schema`, rewriting every such
/// `$ref` to `#/$defs/<name>` (so the extracted schema is self-contained — a client
/// never has to fetch the original OpenAPI document to resolve it). Returns `None` if
/// ANY `$ref` anywhere in the (transitive) schema tree is non-local (doesn't start
/// with `#/components/schemas/`) or points at a name the document doesn't define —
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
fn collect_refs(
    doc: &Value,
    node: &mut Value,
    defs: &mut Map<String, Value>,
    visited: &mut HashSet<String>,
) -> bool {
    match node {
        Value::Object(map) => {
            if let Some(Value::String(ref_str)) = map.get("$ref").cloned() {
                let Some(name) = ref_str.strip_prefix("#/components/schemas/") else {
                    return false;
                };
                map.insert("$ref".to_string(), Value::String(format!("#/$defs/{name}")));
                if visited.insert(name.to_string()) {
                    let Some(referenced) = doc.pointer(&format!("/components/schemas/{name}"))
                    else {
                        return false;
                    };
                    let mut referenced = referenced.clone();
                    if !collect_refs(doc, &mut referenced, defs, visited) {
                        return false;
                    }
                    defs.insert(name.to_string(), referenced);
                }
                // A `$ref` node's siblings are ignored per JSON Schema (the ref
                // replaces the whole node) — nothing else in `map` needs walking.
                return true;
            }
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
        },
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
            Ok((doc, raw, format)) => Ok(Some(LoadedDoc {
                schemas: SchemaIndex::build(&doc),
                raw,
                format,
            })),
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
        let text = std::fs::read_to_string(value)
            .map_err(|err| LocalFileError(format!("reading {label}: {err}")))?;
        let doc = parse_document(&text)
            .map_err(|err| LocalFileError(format!("parsing {label}: {err}")))?;
        let format = sniff_format(&text);
        Ok(Some(LoadedDoc {
            schemas: SchemaIndex::build(&doc),
            raw: text,
            format,
        }))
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
    let authority_userinfo = value.split_once("://").is_some_and(|(_, rest)| {
        rest.split('/').next().unwrap_or("").contains('@')
    });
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
/// same-origin document passes one (`fetch_for_caller`); every other fetch is bearer-free.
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
    let text = String::from_utf8(bytes)
        .map_err(|err| anyhow::anyhow!("response body is not valid UTF-8: {err}"))?;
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
    Ok(LoadedDoc {
        schemas: SchemaIndex::build(&doc),
        raw,
        format,
    })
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

/// Whether `url` has the same origin (scheme, host and port) as `base`.
fn same_origin(url: &str, base: &str) -> bool {
    match (reqwest::Url::parse(url), reqwest::Url::parse(base)) {
        (Ok(a), Ok(b)) => a.origin().is_tuple() && a.origin() == b.origin(),
        _ => false,
    }
}

/// The caller's own view of the host's document. Since the host lists a verb only to a caller
/// who may read or invoke it, its advertised `/openapi.json` differs per caller, and the shared
/// anonymous copy lacks every verb the caller alone can see. When `bearer` is set and the
/// advertised URL is on the host's own origin, fetch it WITH that bearer, for this request
/// only: the result is returned to the caller and never stored. A cross-origin advertisement,
/// an unadvertised document and an operator override (which the caller of this function never
/// asks about) get no bearer: `None`, and the shared document applies. A failed fetch is `None`
/// too, so it never fails the call; it logs one line per host (`logged` is that host's flag),
/// not one per call. `timeout` is the bridge's configured request timeout.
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
    if !same_origin(&url, host_base_url) {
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
        Err(_) => {
            eprintln!(
                "restact mcp: host '{host_name}' OpenAPI document source: none yet (host \
                 unreachable at startup — will retry on the first successful tools/list)"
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

    const YAML_FIXTURE: &str = include_str!("../../tests/fixtures/m5.openapi.yaml");
    const JSON_FIXTURE: &str = include_str!("../../tests/fixtures/m5.openapi.json");

    #[test]
    fn same_origin_compares_scheme_host_and_effective_port() {
        let base = "https://host.example";
        let cases: &[(&str, &str, bool)] = &[
            ("https://host.example/openapi.json", base, true),
            // The default port, spelled or not.
            ("https://host.example:443/openapi.json", base, true),
            ("https://host.example/openapi.json", "https://host.example:443", true),
            ("https://host.example:8443/openapi.json", base, false),
            ("http://host.example:80/x", "http://host.example", true),
            // Host case does not matter.
            ("https://HOST.Example/openapi.json", base, true),
            // Userinfo is not part of the origin, and is never a different host.
            ("https://user:pw@host.example/openapi.json", base, true),
            ("https://host.example@evil.example/openapi.json", base, false),
            // A trailing dot is a different host name.
            ("https://host.example./openapi.json", base, false),
            // The scheme is part of the origin.
            ("http://host.example/openapi.json", base, false),
            ("http://host.example:443/openapi.json", "https://host.example", false),
            // An IPv6 literal.
            ("http://[::1]:8080/openapi.json", "http://[::1]:8080", true),
            ("http://[::1]:9090/openapi.json", "http://[::1]:8080", false),
            ("http://[::1]:8080/openapi.json", "http://127.0.0.1:8080", false),
            // A scheme-relative reference is not an absolute URL: never the same origin.
            ("//other/x", base, false),
            ("//host.example/x", base, false),
            // An unparseable base or URL.
            ("https://host.example/x", "not a url", false),
            ("not a url", base, false),
        ];
        for (url, base, want) in cases {
            assert_eq!(same_origin(url, base), *want, "same_origin({url:?}, {base:?})");
        }
    }

    fn parsed_fixture() -> Value {
        parse_document(YAML_FIXTURE).unwrap()
    }

    // --- Sniffing / both formats ------------------------------------------------------

    #[test]
    fn sniffs_json_by_leading_brace() {
        let value = parse_document(r#"{"paths": {}}"#).unwrap();
        assert_eq!(value["paths"], serde_json::json!({}));
    }

    #[test]
    fn sniffs_yaml_when_not_leading_brace() {
        let value = parse_document("paths: {}\n").unwrap();
        assert_eq!(value["paths"], serde_json::json!({}));
    }

    #[test]
    fn leading_whitespace_before_the_brace_still_sniffs_as_json() {
        let value = parse_document("  \n  {\"paths\": {}}").unwrap();
        assert_eq!(value["paths"], serde_json::json!({}));
    }

    #[test]
    fn yaml_and_json_fixtures_parse_to_the_same_document() {
        let yaml_doc = parse_document(YAML_FIXTURE).unwrap();
        let json_doc = parse_document(JSON_FIXTURE).unwrap();
        assert_eq!(yaml_doc, json_doc);
    }

    #[test]
    fn malformed_yaml_is_an_error() {
        let err = parse_document("paths: [this is not: valid").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn malformed_json_leading_brace_is_an_error() {
        let err = parse_document("{not valid json").unwrap_err();
        assert!(!err.to_string().is_empty());
    }

    // --- Matching rules (D3) -----------------------------------------------------------

    #[test]
    fn function_and_action_routes_are_indexed() {
        let index = SchemaIndex::build(&parsed_fixture());
        assert!(index
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .is_some());
        assert!(index
            .lookup("docs/{id}:summarize", VerbKind::Action)
            .is_some());
    }

    #[test]
    fn v1_prefix_is_stripped_from_the_route_key() {
        let index = SchemaIndex::build(&parsed_fixture());
        // `/v1/docs/{id}:wordCount` in the OpenAPI doc -> `docs/{id}:wordCount`, the
        // exact discovery-document route form (see route_key's doc comment).
        assert!(index
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .is_some());
        assert!(index
            .lookup("/v1/docs/{id}:wordCount", VerbKind::Function)
            .is_none());
    }

    #[test]
    fn unbound_route_strips_only_the_leading_slash() {
        let doc = serde_json::json!({
            "paths": {
                "/:bulkImport": {
                    "post": {
                        "x-restact-verb": {"name": "bulkImport", "kind": "action"},
                        "responses": {"200": {"content": {"application/json": {"schema": {"type": "object"}}}}}
                    }
                }
            }
        });
        let index = SchemaIndex::build(&doc);
        assert!(index.lookup(":bulkImport", VerbKind::Action).is_some());
    }

    #[test]
    fn doc_only_route_with_no_x_restact_verb_contributes_nothing() {
        let index = SchemaIndex::build(&parsed_fixture());
        assert!(index.lookup("docs/{id}", VerbKind::Function).is_none());
    }

    #[test]
    fn method_kind_mismatch_is_skipped_with_a_warning() {
        let index = SchemaIndex::build(&parsed_fixture());
        // Declared `kind: action` under `get:` — neither kind matches an indexed entry.
        assert!(index
            .lookup("docs/{id}:mismatched", VerbKind::Function)
            .is_none());
        assert!(index
            .lookup("docs/{id}:mismatched", VerbKind::Action)
            .is_none());
    }

    #[test]
    fn empty_document_yields_an_empty_index() {
        let index = SchemaIndex::build(&serde_json::json!({}));
        assert_eq!(index.route_count(), 0);
    }

    // --- Extraction preferences (D4) ----------------------------------------------------

    #[test]
    fn input_prefers_application_json_over_restact_json() {
        let doc = serde_json::json!({
            "paths": {
                "/v1/x:y": {
                    "post": {
                        "x-restact-verb": {"kind": "action"},
                        "requestBody": {"content": {
                            "application/restact+json": {"schema": {"type": "object", "properties": {"from": {"const": "restact"}}}},
                            "application/json": {"schema": {"type": "object", "properties": {"from": {"const": "json"}}}}
                        }},
                        "responses": {}
                    }
                }
            }
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Action).unwrap();
        let input = schemas.input.as_ref().unwrap();
        assert_eq!(
            input["properties"]["from"]["const"],
            serde_json::json!("json")
        );
    }

    #[test]
    fn input_falls_back_to_the_first_content_entry_when_no_preferred_media_type_present() {
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index
            .lookup("docs/{id}:legacyImport", VerbKind::Action)
            .unwrap();
        let input = schemas.input.as_ref().unwrap();
        assert!(input["properties"].get("raw").is_some());
    }

    #[test]
    fn output_prefers_restact_json_over_plain_json() {
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index
            .lookup("docs/{id}:summarize", VerbKind::Action)
            .unwrap();
        let output = schemas.output.as_ref().unwrap();
        // Only the application/restact+json variant has "language".
        assert!(output["properties"].get("language").is_some());
    }

    #[test]
    fn absent_request_body_is_none_input_without_a_warning_worthy_condition() {
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index.lookup("docs/{id}:mismatched", VerbKind::Function);
        // (mismatched is skipped entirely — see method_kind_mismatch test — but this
        // documents that a route with truly no requestBody, if it HAD been indexed,
        // reads as input: None rather than panicking; covered directly below.)
        assert!(schemas.is_none());

        let doc = serde_json::json!({
            "paths": {"/v1/x:y": {"get": {
                "x-restact-verb": {},
                "responses": {"200": {"content": {"application/json": {"schema": {"type": "object"}}}}}
            }}}
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Function).unwrap();
        assert!(schemas.input.is_none());
        assert!(schemas.output.is_some());
    }

    #[test]
    fn non_object_input_becomes_none_with_a_warning() {
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index.lookup("docs/{id}:bulkTag", VerbKind::Action).unwrap();
        assert!(schemas.input.is_none());
    }

    #[test]
    fn bare_top_level_ref_to_an_object_schema_is_recognized_as_object_input() {
        // Regression: a requestBody schema that's nothing but `{"$ref": "..."}` resolves
        // (via resolve_refs) to `{"$ref": "#/$defs/RefObjectBody", "$defs": {...}}` — the
        // "type" lives on the DEREFERENCED node, not the wrapper. The object-type check
        // must follow the ref one hop, not discard a genuinely object-typed schema.
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index
            .lookup("docs/{id}:refObject", VerbKind::Action)
            .unwrap();
        let input = schemas.input.as_ref().unwrap_or_else(|| {
            panic!("expected Some(input) for a bare top-level $ref to an object component")
        });
        assert_eq!(input["$ref"], "#/$defs/RefObjectBody");
        assert!(input["$defs"]["RefObjectBody"]["properties"]["tag"].is_object());
    }

    #[test]
    fn bare_top_level_ref_to_a_non_object_schema_still_falls_back_to_none() {
        // Same bare-$ref shape as above, but the referenced component is a string enum —
        // genuinely not representable as MCP tool arguments, so this must still discard
        // to None (+ warning), not be swept up by a too-permissive ref-following fix.
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index
            .lookup("docs/{id}:refNonObject", VerbKind::Action)
            .unwrap();
        assert!(schemas.input.is_none());
    }

    // --- $defs bundling + cycle guard ---------------------------------------------------

    #[test]
    fn local_ref_is_bundled_into_defs_and_rewritten() {
        let index = SchemaIndex::build(&parsed_fixture());
        let schemas = index
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .unwrap();
        let input = schemas.input.as_ref().unwrap();
        let options_ref = &input["properties"]["options"]["$ref"];
        assert_eq!(options_ref, "#/$defs/CountOptions");
        assert!(input["$defs"]["CountOptions"]["properties"]["caseSensitive"].is_object());
    }

    #[test]
    fn nested_refs_are_bundled_transitively() {
        let doc = serde_json::json!({
            "paths": {"/v1/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object",
                    "properties": {"a": {"$ref": "#/components/schemas/A"}}
                }}}},
                "responses": {}
            }}},
            "components": {"schemas": {
                "A": {"type": "object", "properties": {"b": {"$ref": "#/components/schemas/B"}}},
                "B": {"type": "object", "properties": {"value": {"type": "string"}}}
            }}
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Action).unwrap();
        let input = schemas.input.as_ref().unwrap();
        assert_eq!(input["properties"]["a"]["$ref"], "#/$defs/A");
        assert_eq!(input["$defs"]["A"]["properties"]["b"]["$ref"], "#/$defs/B");
        assert!(input["$defs"]["B"]["properties"]["value"].is_object());
    }

    #[test]
    fn cyclic_refs_do_not_infinite_loop_and_still_bundle() {
        let doc = serde_json::json!({
            "paths": {"/v1/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object",
                    "properties": {"root": {"$ref": "#/components/schemas/TreeNode"}}
                }}}},
                "responses": {}
            }}},
            "components": {"schemas": {
                "TreeNode": {
                    "type": "object",
                    "properties": {
                        "value": {"type": "string"},
                        "children": {"type": "array", "items": {"$ref": "#/components/schemas/TreeNode"}}
                    }
                }
            }}
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Action).unwrap();
        let input = schemas.input.as_ref().unwrap();
        assert_eq!(input["properties"]["root"]["$ref"], "#/$defs/TreeNode");
        let tree_node = &input["$defs"]["TreeNode"];
        assert_eq!(
            tree_node["properties"]["children"]["items"]["$ref"],
            "#/$defs/TreeNode"
        );
    }

    #[test]
    fn non_local_ref_makes_the_whole_schema_none() {
        let doc = serde_json::json!({
            "paths": {"/v1/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object",
                    "properties": {"a": {"$ref": "https://example.com/external.json#/Thing"}}
                }}}},
                "responses": {}
            }}}
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Action).unwrap();
        assert!(schemas.input.is_none());
    }

    #[test]
    fn unresolvable_local_ref_makes_the_whole_schema_none() {
        let doc = serde_json::json!({
            "paths": {"/v1/x:y": {"post": {
                "x-restact-verb": {"kind": "action"},
                "requestBody": {"content": {"application/json": {"schema": {
                    "type": "object",
                    "properties": {"a": {"$ref": "#/components/schemas/Missing"}}
                }}}},
                "responses": {}
            }}},
            "components": {"schemas": {}}
        });
        let index = SchemaIndex::build(&doc);
        let schemas = index.lookup("x:y", VerbKind::Action).unwrap();
        assert!(schemas.input.is_none());
    }

    // --- load(): file-vs-url semantics ---------------------------------------------------

    #[tokio::test]
    async fn load_from_a_file_path_reads_and_indexes_it() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/m5.openapi.yaml"
        );
        let doc = load(path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert!(doc
            .schemas
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .is_some());
    }

    #[tokio::test]
    async fn load_from_a_json_file_path_reads_and_indexes_it() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/m5.openapi.json"
        );
        let doc = load(path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert!(doc
            .schemas
            .lookup("docs/{id}:summarize", VerbKind::Action)
            .is_some());
    }

    // --- M5-R2: LoadedDoc retains the raw text + sniffed format -------------------------

    #[tokio::test]
    async fn load_from_a_yaml_file_retains_the_raw_text_and_tags_it_yaml() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/m5.openapi.yaml"
        );
        let doc = load(path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(doc.format, DocFormat::Yaml);
        assert_eq!(doc.raw, YAML_FIXTURE);
        assert!(doc.raw.contains("x-restact-verb"));
    }

    #[tokio::test]
    async fn load_from_a_json_file_retains_the_raw_text_and_tags_it_json() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/m5.openapi.json"
        );
        let doc = load(path, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(doc.format, DocFormat::Json);
        assert_eq!(doc.raw, JSON_FIXTURE);
    }

    #[tokio::test]
    async fn load_from_a_url_serving_json_retains_the_raw_text_and_tags_it_json() {
        // JSON_FIXTURE's first non-whitespace byte is `{` regardless of the response's
        // own content-type header — sniffing is on the BODY, not the header (see
        // `sniff_format`'s doc comment).
        let (url, _handle) = restact::testing::mock_once(
            200,
            "content-type: application/yaml\r\n",
            JSON_FIXTURE.as_bytes(),
        )
        .await;
        let doc = load(&url, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert_eq!(doc.format, DocFormat::Json);
        assert_eq!(doc.raw, JSON_FIXTURE);
    }

    #[tokio::test]
    async fn load_from_a_url_fetch_failure_retains_nothing() {
        // The warn-degrade path (`load`'s `Ok(None)` branch on a fetch/parse failure) —
        // there is no successfully-loaded document to retain raw text or a format for.
        let (url, _handle) =
            restact::testing::mock_once(500, "content-type: text/plain\r\n", b"boom").await;
        assert!(load(&url, "RESTACT_MCP_OPENAPI").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn load_from_a_url_with_an_oversized_body_degrades_like_any_other_fetch_failure() {
        // `read_capped_body`'s size cap (`fetch_and_parse`): a body over
        // `MAX_OPENAPI_DOC_BYTES` must fail the fetch and hit the same warn-and-degrade
        // path as a network error or non-2xx status — never buffered whole, never
        // handed to the YAML/JSON parser. (This exercises the byte-counting cap
        // end-to-end over a real TCP mock server, not just the pure helper in
        // isolation — `mock_once` sends a genuine `Content-Length`, so this doesn't by
        // itself prove the cap survives a lying header, but `read_capped_body` counts
        // received bytes rather than trusting that header at all.)
        let oversized: &'static [u8] =
            Box::leak(vec![b'a'; MAX_OPENAPI_DOC_BYTES + 1].into_boxed_slice());
        let (url, _handle) =
            restact::testing::mock_once(200, "content-type: application/yaml\r\n", oversized)
                .await;
        assert!(load(&url, "RESTACT_MCP_OPENAPI").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn load_from_a_missing_file_path_is_a_startup_error() {
        let err = load("/no/such/file.openapi.yaml", "RESTACT_MCP_OPENAPI").await.unwrap_err();
        assert!(err.to_string().contains("no/such/file.openapi.yaml"));
    }

    #[tokio::test]
    async fn load_from_a_file_with_unparseable_content_is_a_startup_error() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!(
            "restact-mcp-openapi-test-{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, "paths: [this is not: valid").unwrap();
        let err = load(path.to_str().unwrap(), "RESTACT_MCP_OPENAPI").await.unwrap_err();
        let _ = std::fs::remove_file(&path);
        assert!(err.to_string().contains("parsing OpenAPI file"));
    }

    #[tokio::test]
    async fn load_from_a_url_fetches_and_indexes_it() {
        let (url, _handle) = restact::testing::mock_once(
            200,
            "content-type: application/yaml\r\n",
            JSON_FIXTURE.as_bytes(),
        )
        .await;
        let doc = load(&url, "RESTACT_MCP_OPENAPI").await.unwrap().unwrap();
        assert!(doc
            .schemas
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .is_some());
    }

    #[tokio::test]
    async fn load_from_a_url_that_fails_warns_and_returns_none_not_an_error() {
        let (url, _handle) =
            restact::testing::mock_once(500, "content-type: text/plain\r\n", b"boom").await;
        let result = load(&url, "RESTACT_MCP_OPENAPI").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn load_from_a_url_with_unparseable_body_warns_and_returns_none_not_an_error() {
        let (url, _handle) = restact::testing::mock_once(
            200,
            "content-type: application/json\r\n",
            b"not json and not yaml: [",
        )
        .await;
        let result = load(&url, "RESTACT_MCP_OPENAPI").await.unwrap();
        assert!(result.is_none());
    }

    // --- M3: URL-join cases (discovery-advertised `service.openapi`) --------------------

    #[test]
    fn join_absolute_path_reference_replaces_the_whole_path() {
        let resolved =
            join_against_discovery_url("http://host.example:8080", "/openapi.json").unwrap();
        assert_eq!(resolved, "http://host.example:8080/openapi.json");
    }

    #[test]
    fn join_path_relative_reference_resolves_against_the_discovery_urls_own_directory() {
        // The discovery URL is `{base}/.well-known/restact` (ADR-0054: "resolved
        // relative to the discovery document's own URL") — a path-relative reference
        // (no leading slash) replaces only the last segment ("restact"), landing
        // *inside* `.well-known/`, not at the host root the way the absolute-path case
        // above does.
        let resolved =
            join_against_discovery_url("http://host.example:8080", "openapi.json").unwrap();
        assert_eq!(
            resolved,
            "http://host.example:8080/.well-known/openapi.json"
        );
    }

    #[test]
    fn join_absolute_url_reference_passes_through_unchanged() {
        let resolved = join_against_discovery_url(
            "http://host.example:8080",
            "https://spec.example.com/spec.yaml",
        )
        .unwrap();
        assert_eq!(resolved, "https://spec.example.com/spec.yaml");
    }

    #[test]
    fn join_under_a_prefixed_base_keeps_the_prefix_the_server_wrote_once() {
        let resolved =
            join_against_discovery_url("http://host.example:8080/restact", "/restact/openapi.json").unwrap();
        assert_eq!(resolved, "http://host.example:8080/restact/openapi.json");
    }

    // --- M3: resolution chain (env > discovery-advertised > conventional probe > none) -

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

    #[tokio::test]
    async fn resolve_from_discovery_uses_the_advertised_document_and_never_probes() {
        let (url, handle) = restact::testing::mock_once(
            200,
            "content-type: application/json\r\n",
            br#"{"paths": {}}"#,
        )
        .await;
        let discovery_doc = discovery_with_openapi("/spec.json");
        let doc = resolve_from_discovery("test-host", &url, &discovery_doc).await;
        assert!(doc.is_some());
        // Only ONE response was ever served (`mock_once`) — the captured request's
        // path proves it was consumed by the ADVERTISED fetch (the joined
        // `/spec.json`), not by a conventional probe (`/openapi.json`/`.yaml`), which
        // would only ever be attempted if the advertised step were skipped or came
        // second.
        let captured = handle.await.unwrap();
        assert_eq!(captured.path, "/spec.json");
    }

    #[tokio::test]
    async fn resolve_from_discovery_falls_through_to_probe_when_the_advertised_fetch_fails() {
        let (url, handle) = restact::testing::mock_sequence(vec![
            (500, "content-type: text/plain\r\n".to_string(), b"boom" as &[u8]),
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"paths": {}}"# as &[u8],
            ),
        ])
        .await;
        let discovery_doc = discovery_with_openapi("/spec.json");
        let doc = resolve_from_discovery("test-host", &url, &discovery_doc).await;
        assert!(doc.is_some());
        let captured = handle.await.unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].path, "/spec.json");
        assert_eq!(captured[1].path, "/openapi.json");
    }

    #[tokio::test]
    async fn resolve_from_discovery_probes_json_then_yaml_when_nothing_is_advertised() {
        let (url, handle) = restact::testing::mock_sequence(vec![
            (404, String::new(), b"" as &[u8]),
            (
                200,
                "content-type: application/yaml\r\n".to_string(),
                b"paths: {}\n" as &[u8],
            ),
        ])
        .await;
        let discovery_doc = discovery_without_openapi();
        let doc = resolve_from_discovery("test-host", &url, &discovery_doc)
            .await
            .unwrap();
        assert_eq!(doc.format, DocFormat::Yaml);
        let captured = handle.await.unwrap();
        assert_eq!(captured[0].path, "/openapi.json");
        assert_eq!(captured[1].path, "/openapi.yaml");
    }

    #[tokio::test]
    async fn resolve_from_discovery_returns_none_when_nothing_resolves() {
        let (url, _handle) = restact::testing::mock_sequence(vec![
            (404, String::new(), b"" as &[u8]),
            (404, String::new(), b"" as &[u8]),
        ])
        .await;
        let discovery_doc = discovery_without_openapi();
        let doc = resolve_from_discovery("test-host", &url, &discovery_doc).await;
        assert!(doc.is_none());
    }

    #[tokio::test]
    async fn resolve_env_file_override_wins_without_ever_contacting_the_host() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/m5.openapi.yaml"
        );
        // Nothing listens on this address — if `resolve` fell through to discovery
        // when an env override is configured, this would fail to connect instead of
        // returning the env-loaded document (env decides the WHOLE chain when set;
        // see the module doc / `resolve`'s own doc comment).
        let host = HostClient::new("http://127.0.0.1:1", None).unwrap();
        let doc = resolve("test-host", Some(path), "RESTACT_MCP_OPENAPI", &host)
            .await
            .unwrap()
            .unwrap();
        assert!(doc
            .schemas
            .lookup("docs/{id}:wordCount", VerbKind::Function)
            .is_some());
    }

    #[tokio::test]
    async fn resolve_env_bad_file_is_a_startup_error() {
        let host = HostClient::new("http://127.0.0.1:1", None).unwrap();
        let err = resolve("test-host", Some("/no/such/file.yaml"), "RESTACT_MCP_OPENAPI", &host)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no/such/file.yaml"));
    }

    #[tokio::test]
    async fn resolve_env_bad_url_degrades_to_none_and_does_not_fall_through() {
        let (env_url, _handle) =
            restact::testing::mock_once(500, "content-type: text/plain\r\n", b"boom").await;
        let host = HostClient::new("http://127.0.0.1:1", None).unwrap();
        let result = resolve("test-host", Some(&env_url), "RESTACT_MCP_OPENAPI", &host).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn resolve_no_env_and_host_unreachable_degrades_to_none_at_startup() {
        // The "host down at startup" edge case: no env configured, and discovery
        // itself can't be reached — this must not be a startup error (the bridge
        // still starts; `bridge.rs`'s lazy re-resolution retries once the host is up).
        let host = HostClient::new("http://127.0.0.1:1", None).unwrap();
        let result = resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn resolve_no_env_uses_the_discovery_advertised_document() {
        let (url, handle) = restact::testing::mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {"openapi": "/spec.json"}, "verbs": []}"# as &[u8],
            ),
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"paths": {}}"# as &[u8],
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let doc = resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap().unwrap();
        assert_eq!(doc.raw, r#"{"paths": {}}"#);
        let captured = handle.await.unwrap();
        assert_eq!(captured[0].path, "/.well-known/restact");
        assert_eq!(captured[1].path, "/spec.json");
    }

    #[tokio::test]
    async fn resolve_no_env_falls_back_to_conventional_probe_when_not_advertised() {
        let (url, handle) = restact::testing::mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {}, "verbs": []}"# as &[u8],
            ),
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"paths": {}}"# as &[u8],
            ),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let doc = resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap();
        assert!(doc.is_some());
        let captured = handle.await.unwrap();
        assert_eq!(captured[1].path, "/openapi.json");
    }

    #[tokio::test]
    async fn resolve_no_env_returns_none_when_nothing_resolves() {
        let (url, _handle) = restact::testing::mock_sequence(vec![
            (
                200,
                "content-type: application/json\r\n".to_string(),
                br#"{"service": {}, "verbs": []}"# as &[u8],
            ),
            (404, String::new(), b"" as &[u8]),
            (404, String::new(), b"" as &[u8]),
        ])
        .await;
        let host = HostClient::new(&url, None).unwrap();
        let result = resolve("test-host", None, "RESTACT_MCP_OPENAPI", &host).await.unwrap();
        assert!(result.is_none());
    }

    // --- restact#273: the YAML parser swap is pinned end to end ---------------------------

    const GOLDEN_CORPUS: &[(&str, &str)] = &[
        ("docs.openapi.yaml", "openapi/examples/docs.openapi.yaml"),
        ("library.openapi.yaml", "openapi/examples/library.openapi.yaml"),
        ("netizen.openapi.yaml", "openapi/examples/netizen.openapi.yaml"),
        ("m5-tests.openapi.yaml", "cli/tests/fixtures/m5.openapi.yaml"),
        ("m5-scripts.openapi.yaml", "cli/scripts/mcp/fixtures/m5.openapi.yaml"),
    ];

    /// Every committed YAML document parses, through the real loader, to the JSON snapshot
    /// recorded with the pre-swap parser. A replacement parser must reproduce it exactly.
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

    fn yaml_value(body: &str) -> serde_json::Value {
        parse_document(body).unwrap()
    }

    /// yes/no/on/off are plain strings, not booleans.
    #[test]
    fn yaml_12_yes_no_on_off_stay_strings() {
        let v = yaml_value("e: [yes, no, on, off, y, n]\n");
        assert_eq!(v["e"], serde_json::json!(["yes", "no", "on", "off", "y", "n"]));
    }

    /// YAML 1.2: `0o17` is octal 15; a leading-zero `017` is decimal 17 (not octal 15).
    #[test]
    fn yaml_12_octal_and_leading_zero_integers() {
        let v = yaml_value("a: 0o17\nb: 017\n");
        assert_eq!(v["a"], serde_json::json!(15));
        // the parser reads a leading-zero decimal through the YAML 1.2 float rule, so it
        // arrives as 17.0. The value is what is pinned, not the int/float type.
        assert!(v["b"].is_number());
        assert_eq!(v["b"].as_f64(), Some(17.0));
    }

    // ---- serde-saphyr effective parse limits ------------------------------------
    // These pin the limits THIS crate gets from `serde_saphyr::Options::default()` (its default `Budget`), so a
    // dependency bump that loosens any default fails here instead of silently widening what an
    // operator-supplied or remote YAML document may cost. A bump that loosens a limit must also set it back
    // explicitly. Pinned values (the parser's default `Budget`): max_depth 64, max_nodes 250_000, max_total_scalar_bytes 64 MiB,
    // alias/anchor ratio 10x once there are >= 100 aliases, max_events 1_000_000.
    mod yaml_limits {
        use super::*;

        /// Parse through the bridge's document parser; the text is sniffed as YAML (first byte is not `{`).
        fn yaml_load(text: &str) -> anyhow::Result<Value> {
            parse_document(text)
        }

        /// Block mappings nested `depth` levels: `a:\n  a:\n    a: 1`.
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
        /// Flow sequences nested `depth` levels: `[[[1]]]`.
        fn nested_flow(depth: usize) -> String {
            format!("{}1{}\n", "[".repeat(depth), "]".repeat(depth))
        }

        // yaml_load(text) is the production entry this module pins; see each crate's wrapper.

        #[test]
        fn nesting_up_to_the_default_depth_is_accepted() {
            yaml_load(&nested_block(32)).expect("32 levels of block nesting must parse");
        }

        #[test]
        fn nesting_beyond_the_default_depth_of_64_is_refused() {
            assert!(yaml_load(&nested_block(65)).is_err(), "65 block levels must be refused (limit 64)");
            assert!(yaml_load(&nested_block(500)).is_err(), "500 block levels must be refused");
            assert!(yaml_load(&nested_flow(500)).is_err(), "500 flow levels must be refused");
        }

        #[test]
        fn a_document_with_more_than_250k_nodes_is_refused() {
            let big = format!("[{}]\n", vec!["1"; 300_000].join(","));
            assert!(yaml_load(&big).is_err(), "300k scalars exceed the 250k node budget");
            let ok = format!("[{}]\n", vec!["1"; 1_000].join(","));
            yaml_load(&ok).expect("1k scalars must parse");
        }

        #[test]
        fn a_document_with_more_than_64_mib_of_scalar_text_is_refused() {
            let huge = format!("k: \"{}\"\n", "x".repeat(70 * 1024 * 1024));
            assert!(yaml_load(&huge).is_err(), "a 70 MiB scalar exceeds the 64 MiB scalar budget");
        }

        #[test]
        fn alias_expansion_bombs_are_refused() {
            // One anchor, thousands of aliases of it: the alias/anchor ratio guard (10x past 100 aliases).
            let aliases = vec!["*a"; 2_000].join(",");
            let ratio = format!("x: &a 1\ny: [{aliases}]\n");
            assert!(yaml_load(&ratio).is_err(), "2000 aliases of one anchor must be refused");
            // Classic nested expansion (each level references the previous ten times).
            let mut lol = String::from("l0: &l0 [a,a,a,a,a,a,a,a,a,a]\n");
            for i in 1..9 {
                let p = i - 1;
                lol.push_str(&format!("l{i}: &l{i} [{}]\n", vec![format!("*l{p}"); 10].join(",")));
            }
            assert!(yaml_load(&lol).is_err(), "a nested alias expansion bomb must be refused");
        }

        #[test]
        fn ordinary_anchors_and_aliases_still_parse() {
            yaml_load("base: &b {x: 1}\nuse: *b\nother: *b\n").expect("a few aliases are fine");
        }
    }
}
