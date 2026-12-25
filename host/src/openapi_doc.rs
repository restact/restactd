//! The generated OpenAPI 3.1 document (`GET /openapi.json`), ADR-0054.
//!
//! A machine-readable description of the server's LIVE surface: one path entry
//! per deployed verb, built from the SAME descriptor source the
//! discovery document uses ([`crate::discovery::service_config_json`]
//! and [`crate::discovery::verb_descriptor_json`]). Sharing those single
//! sources guarantees the OpenAPI document cannot drift from discovery and never
//! reveals more than the same caller's discovery document does.
//!
//! Per-verb request/response body schemas are PERMISSIVE unless the verb declared
//! `inputSchema`/`outputSchema` (ADR-0137 D7): each is emitted ONCE under
//! `components.schemas` (short digest name, `$ref`s relocated under it) and the request body, 200
//! response and a function's `?input=` content schema are bare refs to it ([`apply_schemas`]),
//! so the document size is independent of route length times ref count.
//!
//! ## Operator-supplied base document (ADR-0055)
//!
//! `RESTACT_OPENAPI_SPEC=<path>` names an operator-authored OpenAPI 3.1 document
//! (loaded once at startup by [`load_openapi_base`]) that the host MERGES with the
//! live generated parts above on every `/openapi.json` request
//! ([`merge_openapi_base`]): the base is the ONLY source of data-plane documentation
//! (the host never infers one), while `info."x-restact"` and each generated verb's
//! `x-restact-verb` stay live, so the document can never go stale or claim more
//! than the running server actually grants. A path/method the base already
//! documents keeps the operator's operation object (schemas and all) untouched
//! apart from a refreshed `x-restact-verb`; everything else in the base — including
//! routes for verbs that are not (or not yet) deployed — passes through unchanged.

use super::*;
use anyhow::Context;
use axum::http::{
    header::{ETAG, IF_NONE_MATCH},
    HeaderMap, HeaderValue, StatusCode,
};

/// The default request/response body schema (ADR-0054) for a verb that declared
/// none: imposes no shape. A declared schema replaces it ([`apply_schemas`]).
fn permissive_schema() -> serde_json::Value {
    serde_json::json!({ "type": "object", "additionalProperties": true })
}

/// The lower-case OpenAPI method a verb kind is invoked with: a `function` is a
/// safe/cacheable `get`, an `action` a side-effecting `post` (draft §Method
/// taxonomy). Distinct from [`VerbKind::method`], which yields the upper-case
/// HTTP token used in error text.
fn method_for_kind(kind: VerbKind) -> &'static str {
    match kind {
        VerbKind::Function => "get",
        VerbKind::Action => "post",
    }
}

/// A stable, per-verb-unique operationId derived from the route. Non-alphanumeric
/// separators (`:` / `/` / `{` / `}`) collapse to `_` so the id is a plain token;
/// prefixed by the method so a route can appear once per method.
fn operation_id(method: &str, route: &str) -> String {
    let sanitized: String = route.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("{method}_{sanitized}")
}

/// Build one OpenAPI operation object for a verb: its `operationId`, a summary,
/// the redacted `x-restact-verb` descriptor, and permissive request/response
/// body schemas. `descriptor` MUST be the redacted descriptor (never the full
/// one) so the document never exceeds unauthenticated discovery. `route` here
/// is always the CANONICAL route string (verbatim from the registry, possibly
/// with a duplicate `{id}` for a multi-wildcard binding) — it feeds the
/// operationId/summary text and names the accessor an HTTP verb's statuses
/// depend on, so it stays untouched by the path-key disambiguation `openapi_paths` does. `param_names` is the (already
/// disambiguated, in path order) list of path-parameter names for the PATH KEY
/// this operation is nested under; OpenAPI 3.1 requires a `parameters` entry
/// for every `{...}` template variable in the path, so an entity-bound (`{id}`)
/// route with none would be invalid — see the module-level ADR-0054 fix note.
fn verb_operation(
    method: &str,
    route: &str,
    kind: VerbKind,
    descriptor: serde_json::Value,
    param_names: &[String],
) -> serde_json::Value {
    let mut op = serde_json::json!({
        "operationId": operation_id(method, route),
        "summary": format!("Invoke the {} verb {route}", kind.as_str()),
        "x-restact-verb": descriptor,
        "requestBody": {
            "required": false,
            "content": { "application/json": { "schema": permissive_schema() } }
        },
        "responses": {
            "200": {
                "description": "Invocation result",
                "content": { "application/json": { "schema": permissive_schema() } }
            }
        }
    });
    // An HTTP verb (ADR-0161 D24) lists the statuses its kind and grant admit and its declared
    // request headers; the statuses the draft refuses never appear.
    let mut parameters: Vec<serde_json::Value> = Vec::new();
    if let Some(h) = descriptor.get("httpVerb") {
        let action = kind == VerbKind::Action;
        // The accessor name narrows 201 and 204 as `response::check_status` does; an accessor never redirects.
        let leaf = crate::wasm_exec::split_route(route).1;
        let accessor = crate::wasm_exec::accessor_required_kind(leaf).is_some();
        let mut codes: Vec<&str> = vec!["200", "400", "403", "404", "409", "410", "415", "422"];
        if !accessor || matches!(leaf, "create" | "update" | "set" | "delete") {
            codes.push("204");
        }
        if action {
            codes.push("202");
            if !accessor || leaf == "create" {
                codes.push("201");
            }
        }
        if !accessor && h["redirects"].as_str().is_some_and(|r| r != "none") {
            codes.push(if action { "303" } else { "302" });
        }
        codes.sort_unstable();
        let responses = op["responses"].as_object_mut();
        if let Some(responses) = responses {
            for c in codes {
                responses.entry(c).or_insert_with(|| {
                    let mut r = serde_json::json!({ "description": http_status_text(c) });
                    if c == "302" || c == "303" {
                        r["headers"] = serde_json::json!({ "Location": { "description": "The redirect target", "schema": { "type": "string" } } });
                    }
                    r
                });
            }
        }
        // A declared query parameter may repeat. `*` has no OpenAPI form, so the x-restact descriptor carries it alone.
        for name in h["requestQuery"].as_array().into_iter().flatten().filter_map(|n| n.as_str()).filter(|n| *n != "*")
        {
            parameters.push(serde_json::json!({
                "name": name,
                "in": "query",
                "required": false,
                "schema": { "type": "string" },
                "description": "may repeat; the verb reads every value"
            }));
        }
        for name in h["requestHeaders"].as_array().into_iter().flatten().filter_map(|n| n.as_str()) {
            // OpenAPI 3.1 ignores a header parameter named Accept, Content-Type or Authorization.
            if ["accept", "content-type", "authorization"].iter().any(|r| name.eq_ignore_ascii_case(r)) {
                continue;
            }
            parameters.push(
                serde_json::json!({ "name": name, "in": "header", "required": false, "schema": { "type": "string" } }),
            );
        }
    }
    if !param_names.is_empty() {
        let path_parameters: Vec<serde_json::Value> = param_names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "name": name,
                    "in": "path",
                    "required": true,
                    "schema": { "type": "string" }
                })
            })
            .collect();
        parameters.splice(0..0, path_parameters);
    }
    if !parameters.is_empty() {
        op["parameters"] = serde_json::Value::Array(parameters);
    }
    op
}

fn http_status_text(code: &str) -> &'static str {
    match code {
        "201" => "Created",
        "202" => "Accepted",
        "204" => "No content",
        "302" | "303" => "Redirect",
        "400" => "Bad request",
        "403" => "Forbidden",
        "404" => "Not found",
        "409" => "Conflict",
        "410" => "Gone",
        "415" => "Unsupported media type",
        "422" => "Invalid input",
        _ => "Invocation result",
    }
}

/// One generated `components.schemas` entry and the operation site that must still reference it
/// (the ADR-0055 merge may keep an operator's operation instead, which orphans the component).
struct Component {
    name: String,
    schema: serde_json::Value,
    path_key: String,
    method: &'static str,
    /// JSON Pointer of the referencing site, relative to the operation.
    site: &'static str,
}

const BODY_SITE: &str = "/requestBody/content/application~1json/schema";
const OUT_SITE: &str = "/responses/200/content/application~1json/schema";

/// A short deterministic component name, unique per operation + half (ADR-0137 D7).
fn component_name(method: &str, path_key: &str, half: &str) -> String {
    format!("{}.{half}", &store::sha256_hex(format!("{method} {path_key}").as_bytes())[..16])
}

/// Move the verb's declared schemas (read from the REDACTED `descriptor`, so the document never
/// exceeds discovery) into components, each ONCE, leaving a bare `$ref` at the operation site
/// (ADR-0137 D7). A function with an input schema also gets the `?input=` parameter.
fn apply_schemas(
    op: &mut serde_json::Value,
    path_key: &str,
    method: &'static str,
    kind: VerbKind,
    descriptor: &serde_json::Value,
) -> Vec<Component> {
    let mut out = Vec::new();
    let mut take = |half: &str, key: &str, site: &'static str, op: &mut serde_json::Value| {
        let s = descriptor.get(key)?;
        let name = component_name(method, path_key, half);
        let prefix = format!("/components/schemas/{name}");
        let r = serde_json::json!({ "$ref": format!("#{prefix}") });
        *op.pointer_mut(site)? = r.clone();
        out.push(Component {
            schema: crate::verb_schema::relocate_refs(s, &prefix),
            name,
            path_key: path_key.to_string(),
            method,
            site,
        });
        Some(r)
    };
    if let Some(r) = take("input", "inputSchema", BODY_SITE, op) {
        if kind == VerbKind::Function {
            // `query-input` is unconditional on this host, so the parameter is not feature-gated.
            let param = serde_json::json!({
                "name": "input", "in": "query", "required": false,
                "description": "The function's input as JSON text (feature query-input); a request \
                                carrying both this parameter and a body is refused (400).",
                "content": {"application/json": {"schema": r}}
            });
            match op.get_mut("parameters").and_then(|p| p.as_array_mut()) {
                Some(a) => a.push(param),
                None => op["parameters"] = serde_json::json!([param]),
            }
        }
    }
    take("output", "outputSchema", OUT_SITE, op);
    out
}

/// Rename each `{id}` template segment of an object-path in path order so the
/// result has no duplicates: the first stays `{id}`, the second becomes
/// `{id2}`, the third `{id3}`, etc. OpenAPI 3.1 forbids two path-template
/// variables of the same name in one path — a plain multi-wildcard binding
/// (e.g. `a/{id}/b/{id}`, both segments literally `Seg::Wild` rendered as
/// `{id}` by `registry::render_path`) would otherwise emit the same name
/// twice, which validators reject outright. Returns the disambiguated path
/// string plus the ordered parameter names actually used, so the caller can
/// build a `parameters` array that matches the renamed segments exactly.
/// A path with at most one `{id}` is returned unchanged (still needs its one
/// `parameters` entry, just no renaming).
fn disambiguate_path_params(object_path: &str) -> (String, Vec<String>) {
    if object_path.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut names = Vec::new();
    let mut count = 0usize;
    let segs: Vec<String> = object_path
        .split('/')
        .map(|seg| {
            if seg == "{id}" {
                count += 1;
                let name = if count == 1 { "id".to_string() } else { format!("id{count}") };
                names.push(name.clone());
                format!("{{{name}}}")
            } else {
                seg.to_string()
            }
        })
        .collect();
    (segs.join("/"), names)
}

/// The OpenAPI `paths` object: one `/act/<route>` entry per deployed verb, keyed
/// on the verb's route (unique across the registry — disambiguated further
/// here for any `{id}` duplicates within one route, see
/// `disambiguate_path_params`), with a single method chosen by the verb's
/// kind. Iterates the SAME descriptor source as the discovery handler and
/// applies the same redaction.
fn openapi_paths(
    state: &AppState,
    principal: &Principal,
    delegated: bool,
) -> (serde_json::Map<String, serde_json::Value>, Vec<Component>) {
    let mut paths = serde_json::Map::new();
    let mut comps = Vec::new();
    for vi in crate::discovery::listed_descriptors(state, principal, delegated) {
        let method = method_for_kind(vi.kind);
        let descriptor = crate::discovery::verb_descriptor_json(&vi);
        let (object_path, verb) = crate::wasm_exec::split_route(&vi.route);
        let (disambiguated_path, param_names) = disambiguate_path_params(object_path);
        let path_key = format!("/act/{disambiguated_path}:{verb}");
        let mut op = verb_operation(method, &vi.route, vi.kind, descriptor.clone(), &param_names);
        comps.extend(apply_schemas(&mut op, &path_key, method, vi.kind, &descriptor));
        paths.insert(path_key, serde_json::json!({ method: op }));
    }
    (paths, comps)
}

/// The complete OpenAPI 3.1 document for the server's live surface: the
/// generated document (today's behavior) when no operator base is configured, or
/// the MERGE of that base with the live generated parts (ADR-0055,
/// [`merge_openapi_base`]) when `RESTACT_OPENAPI_SPEC` loaded one onto
/// [`AppState::openapi_base`].
pub(crate) fn openapi_document(state: &AppState, principal: &Principal, delegated: bool) -> serde_json::Value {
    let live_x_restact = crate::discovery::service_config_json(state);
    let (generated_paths, comps) = openapi_paths(state, principal, delegated);
    let mut doc = match &state.openapi_base {
        Some(base) => merge_openapi_base(base, live_x_restact, &generated_paths),
        None => serde_json::json!({
            "openapi": "3.1.0",
            "info": {
                "title": "REST:ACT service",
                "version": EXT_VERSION,
                // The service-wide serviceConfig — the SAME value the discovery
                // document publishes under `service` (ADR-0054), so the two cannot
                // drift and the document never advertises more than discovery.
                "x-restact": live_x_restact,
            },
            "paths": generated_paths,
        }),
    };
    // After the merge, so a component is emitted only if its operation was actually generated
    // (a collision keeps the operator's operation: no orphan). Names are digest-derived and
    // `<hex>.input|output`, so they never overwrite an operator's `components.schemas` entry in
    // practice; `or_insert` makes that a guarantee.
    for c in comps {
        let want = format!("#/components/schemas/{}", c.name);
        let site = doc["paths"][&c.path_key][c.method].pointer(c.site);
        let used = site.and_then(|v| v["$ref"].as_str()) == Some(&want);
        if !used {
            continue;
        }
        let schemas = doc
            .as_object_mut()
            .and_then(|d| d.entry("components").or_insert_with(|| serde_json::json!({})).as_object_mut())
            .and_then(|c| c.entry("schemas").or_insert_with(|| serde_json::json!({})).as_object_mut());
        if let Some(m) = schemas {
            m.entry(c.name).or_insert(c.schema);
        }
    }
    doc
}

/// Merge an operator-supplied base OpenAPI document with the live generated parts
/// (ADR-0055): pure over `serde_json::Value`, no state/HTTP involved, so it is
/// unit-testable directly.
///
/// * `info."x-restact"` is ALWAYS overwritten with `live_x_restact` — never a
///   stale operator claim. The base's `info.title`/`version`/other keys and its
///   top-level `openapi` field are otherwise preserved; only when the base omits
///   `info`/`openapi` entirely are the generator's own defaults filled in (the
///   same ones the no-base document uses).
/// * `generated_paths` is the `path -> {method -> operation}` map
///   [`openapi_paths`] builds from the live registry. For each path+method:
///   - path present, method present (collision): the OPERATOR's operation object
///     is kept as-is, except its `x-restact-verb` is overwritten with the
///     generated (live, redacted) descriptor.
///   - path present, method absent: the generated operation is inserted beside
///     the operator's other methods on that path.
///   - path absent: the whole generated path item is inserted.
/// * Everything else in the base — other paths (including ones documenting a
///   verb that isn't currently deployed), `servers`, `components`, prose — passes
///   through untouched.
///
/// A non-object `base` (a malformed document that somehow made it past
/// [`load_openapi_base`]) is treated as empty rather than panicking.
pub(crate) fn merge_openapi_base(
    base: &serde_json::Value,
    live_x_restact: serde_json::Value,
    generated_paths: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let mut root = base.as_object().cloned().unwrap_or_default();

    root.entry("openapi".to_string()).or_insert_with(|| serde_json::json!("3.1.0"));

    let mut info = root.get("info").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    info.entry("title".to_string()).or_insert_with(|| serde_json::json!("REST:ACT service"));
    info.entry("version".to_string()).or_insert_with(|| serde_json::json!(EXT_VERSION));
    // Always overwritten (ADR-0055): the live service config, never a stale
    // operator claim.
    info.insert("x-restact".to_string(), live_x_restact);
    root.insert("info".to_string(), serde_json::Value::Object(info));

    let mut paths = root.get("paths").and_then(|v| v.as_object()).cloned().unwrap_or_default();
    for (path_key, generated_item) in generated_paths {
        let Some(generated_methods) = generated_item.as_object() else {
            continue;
        };
        match paths.get_mut(path_key).and_then(|v| v.as_object_mut()) {
            Some(existing_methods) => {
                for (method, generated_op) in generated_methods {
                    match existing_methods.get_mut(method) {
                        // Collision: keep the operator's operation object; only
                        // refresh the live x-restact-verb descriptor.
                        Some(existing_op) => {
                            if let Some(descriptor) = generated_op.get("x-restact-verb") {
                                if let Some(op_map) = existing_op.as_object_mut() {
                                    op_map.insert("x-restact-verb".to_string(), descriptor.clone());
                                }
                            }
                        }
                        // Path exists, method doesn't: insert beside it.
                        None => {
                            existing_methods.insert(method.clone(), generated_op.clone());
                        }
                    }
                }
            }
            // Path absent: insert the whole generated path item.
            None => {
                paths.insert(path_key.clone(), generated_item.clone());
            }
        }
    }
    root.insert("paths".to_string(), serde_json::Value::Object(paths));

    serde_json::Value::Object(root)
}

/// Load the operator-supplied OpenAPI base document named by
/// `RESTACT_OPENAPI_SPEC` (ADR-0055): `.yaml`/`.yml` parses as YAML (via
/// `serde-saphyr`), anything else as JSON. Returns `Err` on a missing file or a
/// syntax error — the caller (`serve`) treats that as fatal at startup, mirroring
/// the `RESTACT_DATABASE_URL` convention; this function itself just reports it.
pub(crate) fn load_openapi_base(path: &str) -> anyhow::Result<serde_json::Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read RESTACT_OPENAPI_SPEC file '{path}'"))?;
    let is_yaml = path.ends_with(".yaml") || path.ends_with(".yml");
    if is_yaml {
        // Only `true`/`false` are booleans: serde-saphyr defaults to YAML 1.1 forms, which would
        // turn an unquoted `yes`, `on` or `Y` (a title, a tag) into a boolean. `Options` is
        // non-exhaustive, so it is built from the default and assigned.
        let mut options = serde_saphyr::Options::default();
        options.strict_booleans = true;
        serde_saphyr::from_str_with_options(&text, options)
            .with_context(|| format!("cannot parse RESTACT_OPENAPI_SPEC file '{path}' as YAML"))
    } else {
        serde_json::from_str(&text).with_context(|| format!("cannot parse RESTACT_OPENAPI_SPEC file '{path}' as JSON"))
    }
}

/// A strong ETag over the serialized document body: `"<sha256-hex>"`. Same shape as
/// the data plane's quoted-hex ETag, driving `If-None-Match` 304
/// revalidation. Deterministic for a given body.
fn body_etag(body: &[u8]) -> String {
    format!("\"{}\"", store::sha256_hex(body))
}

/// `GET /openapi.json` — the discovery-advertised OpenAPI document (ADR-0054).
/// Computed for the caller (ADR-0139): only the verbs discovery lists to them. Serialized once; a strong content-hash ETag
/// supports `If-None-Match` conditional GETs (304 Not Modified).
pub(crate) async fn openapi_json(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    use crate::discovery::with_identity_headers;
    // ADR-0139 D2: authenticated like any other request; a failed credential is the helper's `401`.
    let (principal, delegation) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(v) => v,
        Err(resp) => return with_identity_headers(&state, resp, false),
    };
    let delegated = delegation.is_some();
    let authenticated = principal.subject.is_some();
    let permit = match state.acquire_read(&principal, "").await {
        Ok(p) => p,
        Err(resp) => return with_identity_headers(&state, resp, false),
    };
    let (st, pr) = (state.clone(), principal.clone());
    let doc = match crate::invoke::run_blocking_read(permit, move || openapi_document(&st, &pr, delegated)).await {
        Ok(d) => d,
        Err(j) => {
            return with_identity_headers(
                &state,
                crate::http_util::problem(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    crate::http_util::task_failed!(crate::telemetry::facade::TARGET_INVOKE, "openapi", j).to_string(),
                    "",
                ),
                false,
            )
        }
    };
    let body = serde_json::to_vec(&doc).unwrap_or_default();
    let etag = body_etag(&body);
    // Conditional GET: a matching `If-None-Match` is a cache revalidation → 304. The tag is a hash of
    // THIS caller's filtered body, so one view's tag never matches another's.
    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        if inm == etag {
            let mut r = empty_response(StatusCode::NOT_MODIFIED);
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                r.headers_mut().insert(ETAG, hv);
            }
            return with_identity_headers(&state, r, authenticated);
        }
    }
    with_identity_headers(&state, etag_response(StatusCode::OK, &etag, "application/json", body), authenticated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::http_tests::fresh_state;

    #[test]
    fn method_mapping_document_shape_and_etag() {
        assert_eq!(method_for_kind(VerbKind::Function), "get");
        assert_eq!(method_for_kind(VerbKind::Action), "post");

        let state = fresh_state();
        let doc = openapi_document(&state, &Principal::anonymous(), false);
        assert_eq!(doc["openapi"], "3.1.0");
        assert!(doc["info"]["title"].is_string());
        assert!(doc["info"]["version"].is_string());
        // info.x-restact carries the shared serviceConfig, so it advertises the
        // OpenAPI location + feature token exactly as discovery does.
        assert_eq!(doc["info"]["x-restact"]["openapi"], "/openapi.json");
        assert!(doc["paths"].is_object());

        let a = body_etag(b"{\"openapi\":\"3.1.0\"}");
        let b = body_etag(b"{\"openapi\":\"3.1.0\"}");
        assert_eq!(a, b, "same body must yield the same ETag");
        assert!(a.starts_with('"') && a.ends_with('"'), "strong ETag is quoted");
        assert_ne!(a, body_etag(b"different"));
    }

    #[test]
    fn verb_operation_metadata_and_path_params() {
        // A synthetic descriptor stands in for `verb_descriptor_json`
        // (which is exercised end-to-end in http_tests with a real component).
        let descriptor = serde_json::json!({ "name": "summarize", "kind": "function" });
        let op = verb_operation("get", "docs/1:summarize", VerbKind::Function, descriptor.clone(), &[]);
        assert_eq!(op["operationId"], "get_docs_1_summarize");
        assert_eq!(op["x-restact-verb"], descriptor);
        // Permissive request/response schemas (ADR-0054).
        assert_eq!(op["responses"]["200"]["content"]["application/json"]["schema"]["type"], "object");
        // No path params declared for this route → no `parameters` key at all.
        assert!(op.get("parameters").is_none());

        let action = verb_operation("post", ":bulkImport", VerbKind::Action, serde_json::json!({}), &[]);
        assert_eq!(action["operationId"], "post__bulkImport");

        let parameterized = verb_operation(
            "get",
            "docs/{id}:summarize",
            VerbKind::Function,
            serde_json::json!({}),
            &["id".to_string()],
        );
        let params = parameterized["parameters"].as_array().expect("parameters array");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["name"], "id");
        assert_eq!(params[0]["in"], "path");
        assert_eq!(params[0]["required"], true);
        assert_eq!(params[0]["schema"]["type"], "string");
    }

    #[test]
    fn disambiguate_path_params_cases() {
        for (label, input, want_path, want_names) in [
            ("single wildcard", "docs/{id}", "docs/{id}", &["id"][..]),
            ("two wildcards", "a/{id}/b/{id}", "a/{id}/b/{id2}", &["id", "id2"][..]),
            ("three wildcards", "a/{id}/b/{id}/c/{id}", "a/{id}/b/{id2}/c/{id3}", &["id", "id2", "id3"][..]),
            ("no wildcards", "docs", "docs", &[][..]),
            ("unbound root empty", "", "", &[][..]),
        ] {
            let (path, names) = disambiguate_path_params(input);
            assert_eq!(path, want_path, "case {label}: path");
            let want: Vec<String> = want_names.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(names, want, "case {label}: names");
        }
    }

    // ---- merge_openapi_base (ADR-0055) --------------------------------------

    #[test]
    fn merge_openapi_base_header_and_info_rules() {
        // Always overwrites x-restact even when base has one.
        let base = serde_json::json!({
            "openapi": "3.1.0",
            "info": { "title": "T", "version": "1.0.0", "x-restact": { "stale": true } },
            "paths": {}
        });
        let live = serde_json::json!({ "version": "0.1.0", "openapi": "/openapi.json" });
        let merged = merge_openapi_base(&base, live.clone(), &serde_json::Map::new());
        assert_eq!(merged["info"]["x-restact"], live, "overwrites stale x-restact");

        // Preserves base info and openapi version when present.
        let base = serde_json::json!({
            "openapi": "3.0.3",
            "info": { "title": "Operator Title", "version": "9.9.9", "summary": "keep me" },
            "paths": {}
        });
        let merged = merge_openapi_base(&base, serde_json::json!({}), &serde_json::Map::new());
        assert_eq!(merged["openapi"], "3.0.3", "base's own openapi version is preserved");
        assert_eq!(merged["info"]["title"], "Operator Title");
        assert_eq!(merged["info"]["version"], "9.9.9");
        assert_eq!(merged["info"]["summary"], "keep me", "other info keys pass through");

        // Fills defaults when base omits info and openapi.
        let base = serde_json::json!({ "paths": {} });
        let merged = merge_openapi_base(&base, serde_json::json!({}), &serde_json::Map::new());
        assert_eq!(merged["openapi"], "3.1.0");
        assert_eq!(merged["info"]["title"], "REST:ACT service");
        assert_eq!(merged["info"]["version"], EXT_VERSION);
    }

    #[test]
    fn merge_openapi_base_path_and_method_rules() {
        // Collision keeps operator operation but refreshes x-restact-verb.
        {
            let base = serde_json::json!({
                "openapi": "3.1.0",
                "info": {},
                "paths": {
                    "/act/api:wc": {
                        "get": {
                            "operationId": "operatorsWordCount",
                            "x-restact-verb": { "stale": true },
                            "responses": { "200": { "description": "operator's own" } }
                        }
                    }
                }
            });
            let mut generated = serde_json::Map::new();
            generated.insert(
                "/act/api:wc".to_string(),
                serde_json::json!({
                    "get": { "x-restact-verb": { "kind": "function" }, "operationId": "generated" }
                }),
            );
            let merged = merge_openapi_base(&base, serde_json::json!({}), &generated);
            let op = &merged["paths"]["/act/api:wc"]["get"];
            // The operator's own fields survive…
            assert_eq!(op["operationId"], "operatorsWordCount");
            assert_eq!(op["responses"]["200"]["description"], "operator's own");
            // …but the descriptor is refreshed to the live one.
            assert_eq!(op["x-restact-verb"]["kind"], "function");
        }

        // Inserts generated method beside operator method on same path.
        {
            let base = serde_json::json!({
                "openapi": "3.1.0",
                "info": {},
                "paths": {
                    "/act/library/book/{id}": {
                        "get": { "operationId": "readBook" }
                    }
                }
            });
            let mut generated = serde_json::Map::new();
            generated.insert(
                "/act/library/book/{id}".to_string(),
                serde_json::json!({ "post": { "x-restact-verb": { "kind": "action" } } }),
            );
            let merged = merge_openapi_base(&base, serde_json::json!({}), &generated);
            assert_eq!(
                merged["paths"]["/act/library/book/{id}"]["get"]["operationId"], "readBook",
                "the operator's existing method is untouched"
            );
            assert_eq!(
                merged["paths"]["/act/library/book/{id}"]["post"]["x-restact-verb"]["kind"], "action",
                "the generated method is inserted beside it"
            );
        }

        // Inserts whole path item when base lacks the path.
        {
            let base = serde_json::json!({ "openapi": "3.1.0", "info": {}, "paths": {} });
            let mut generated = serde_json::Map::new();
            generated.insert(
                "/act/api:run".to_string(),
                serde_json::json!({ "post": { "x-restact-verb": { "kind": "action" } } }),
            );
            let merged = merge_openapi_base(&base, serde_json::json!({}), &generated);
            assert_eq!(merged["paths"]["/act/api:run"]["post"]["x-restact-verb"]["kind"], "action");
        }

        // Leaves undeployed documented routes untouched.
        {
            // The base documents a route for a verb that isn't (or isn't currently)
            // deployed: no matching entry in `generated_paths` at all. It must survive
            // the merge byte-for-byte, hand-written x-restact-verb included.
            let base = serde_json::json!({
                "openapi": "3.1.0",
                "info": {},
                "paths": {
                    "/act/library/author/{id}": {
                        "get": { "operationId": "readAuthor" },
                        "delete": {
                            "operationId": "deleteAuthor",
                            "x-restact-verb": { "name": "delete", "kind": "action" }
                        }
                    }
                }
            });
            let merged = merge_openapi_base(&base, serde_json::json!({}), &serde_json::Map::new());
            assert_eq!(merged["paths"]["/act/library/author/{id}"]["get"]["operationId"], "readAuthor");
            assert_eq!(merged["paths"]["/act/library/author/{id}"]["delete"]["x-restact-verb"]["name"], "delete");
        }

        // Panic-free over a non-object base.
        {
            // A malformed base that somehow made it past load_openapi_base (defensive
            // only — the merge itself must never panic).
            let base = serde_json::json!("not an object");
            let mut generated = serde_json::Map::new();
            generated.insert("/act/api:run".to_string(), serde_json::json!({ "post": {} }));
            let merged = merge_openapi_base(&base, serde_json::json!({}), &generated);
            assert!(merged["paths"]["/act/api:run"]["post"].is_object());
        }
    }

    // ---- load_openapi_base (ADR-0055) ---------------------------------------

    #[test]
    fn load_openapi_base_formats_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        for (filename, content, want_title) in [
            ("base.json", r#"{"openapi":"3.1.0","info":{"title":"J"},"paths":{}}"#, "J"),
            ("base.yaml", "openapi: 3.1.0\ninfo:\n  title: Y\npaths: {}\n", "Y"),
            ("base.yml", "openapi: 3.1.0\ninfo:\n  title: Y2\npaths: {}\n", "Y2"),
        ] {
            let path = dir.path().join(filename);
            std::fs::write(&path, content).unwrap();
            let doc = load_openapi_base(path.to_str().unwrap()).unwrap();
            assert_eq!(doc["info"]["title"], want_title, "file {filename}");
        }

        let err = load_openapi_base("/no/such/openapi-base-file.json").unwrap_err();
        assert!(err.to_string().contains("/no/such/openapi-base-file.json"), "missing file error");

        for (filename, bad_content) in
            [("bad.json", "{ this is not valid json"), ("bad.yaml", "openapi: 3.1.0\ninfo: [unterminated\n")]
        {
            let path = dir.path().join(filename);
            // Mismatched indentation / an unterminated flow mapping — invalid YAML.
            std::fs::write(&path, bad_content).unwrap();
            let err = load_openapi_base(path.to_str().unwrap()).unwrap_err();
            assert!(err.to_string().contains(path.to_str().unwrap()), "bad syntax {filename}");
        }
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
            let got = load_openapi_base(root.join(rel).to_str().unwrap()).unwrap();
            let golden_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/yaml-golden")
                .join(format!("{name}.json"));
            let want: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&golden_path).unwrap()).unwrap();
            assert_eq!(got, want, "{rel} no longer parses to {}", golden_path.display());
        }
    }

    fn yaml_value(body: &str) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sem.yaml");
        std::fs::write(&path, body).unwrap();
        load_openapi_base(path.to_str().unwrap()).unwrap()
    }

    /// YAML 1.2 semantics: merge keys, duplicate key refusal, plain string yes/no/on/off, octal/leading-zero ints.
    ///
    /// `yaml_merge_keys_merge_and_duplicate_keys_error`: `<<` merge keys expand, and a duplicate key is a startup error rather than last-wins.
    ///
    /// `yaml_12_yes_no_on_off_stay_strings`: yes/no/on/off are plain strings, not booleans.
    ///
    /// `yaml_12_octal_and_leading_zero_integers`: YAML 1.2: `0o17` is octal 15; a leading-zero `017` is decimal 17 (not octal 15).
    #[test]
    fn yaml_12_semantics_merge_keys_scalars_and_numbers() {
        let v = yaml_value("base: &b {x: 1, y: 2}\nderived:\n  <<: *b\n  y: 3\n");
        assert_eq!(v["derived"], serde_json::json!({"x": 1, "y": 3}));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dup.yaml");
        std::fs::write(&path, "a: 1\na: 2\n").unwrap();
        assert!(load_openapi_base(path.to_str().unwrap()).is_err(), "duplicate key must error");

        let v = yaml_value("e: [yes, no, on, off, y, n]\n");
        assert_eq!(v["e"], serde_json::json!(["yes", "no", "on", "off", "y", "n"]));

        let v = yaml_value("a: 0o17\nb: 017\n");
        assert_eq!(v["a"], serde_json::json!(15));
        // the parser reads a leading-zero decimal through the YAML 1.2 float rule, so it
        // arrives as 17.0. The value is what is pinned, not the int/float type.
        assert!(v["b"].is_number());
        assert_eq!(v["b"].as_f64(), Some(17.0));
    }

    /// Only a standard `!!` tag sets a type, and an integer outside 64 bits that fits in 128 is refused, not rounded.
    #[test]
    fn yaml_tags_and_integers_outside_64_bits() {
        let v = yaml_value("a: !str 5\nb: !!str 5\nc: !int \"5\"\nd: 0X10\ne: 18446744073709551615\n");
        assert_eq!(v, serde_json::json!({"a": 5, "b": "5", "c": "5", "d": 16, "e": u64::MAX}));

        // From 2^128 a decimal is still rounded, and a hexadecimal stays text.
        let v = yaml_value(&format!("a: 340282366920938463463374607431768211456\nb: 0x1{}\n", "0".repeat(32)));
        assert!(v["a"].is_f64(), "{v}");
        assert!(v["b"].is_string(), "{v}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.yaml");
        let refused = [
            "18446744073709551616",
            "340282366920938463463374607431768211455",
            "-9223372036854775809",
            "0xFFFFFFFFFFFFFFFFFF",
        ];
        for big in refused {
            std::fs::write(&path, format!("maximum: {big}\n")).unwrap();
            let err = load_openapi_base(path.to_str().unwrap()).expect_err(big);
            assert!(format!("{err:#}").contains("out of range"), "{big}: {err:#}");
        }
    }

    // ---- serde-saphyr effective parse limits ------------------------------------
    // These pin the limits THIS crate gets from `serde_saphyr::Options::default()` (its default `Budget`), so a
    // dependency bump that loosens any default fails here instead of silently widening what an
    // operator-supplied or remote YAML document may cost. A bump that loosens a limit must also set it back
    // explicitly. Pinned values (the parser's default `Budget`): max_depth 64, max_nodes 250_000, max_total_scalar_bytes 64 MiB,
    // alias/anchor ratio 10x once there are >= 100 aliases.
    mod yaml_limits {
        use super::*;

        /// Parse through the host's operator-supplied OpenAPI base loader (a `.yaml` file).
        fn yaml_load(text: &str) -> anyhow::Result<serde_json::Value> {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("base.yaml");
            std::fs::write(&path, text).unwrap();
            load_openapi_base(path.to_str().unwrap())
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
        fn depth_and_alias_limits() {
            yaml_load(&nested_block(32)).expect("32 levels of block nesting must parse");
            assert!(yaml_load(&nested_block(65)).is_err(), "65 block levels must be refused (limit 64)");
            assert!(yaml_load(&nested_block(500)).is_err(), "500 block levels must be refused");
            assert!(yaml_load(&nested_flow(500)).is_err(), "500 flow levels must be refused");

            yaml_load("base: &b {x: 1}\nuse: *b\nother: *b\n").expect("a few aliases are fine");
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
        fn node_and_scalar_byte_budgets() {
            let big = format!("[{}]\n", vec!["1"; 300_000].join(","));
            assert!(yaml_load(&big).is_err(), "300k scalars exceed the 250k node budget");
            let ok = format!("[{}]\n", vec!["1"; 1_000].join(","));
            yaml_load(&ok).expect("1k scalars must parse");

            let huge = format!("k: \"{}\"\n", "x".repeat(70 * 1024 * 1024));
            assert!(yaml_load(&huge).is_err(), "a 70 MiB scalar exceeds the 64 MiB scalar budget");
        }
    }
}
