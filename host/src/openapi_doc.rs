//! The generated OpenAPI 3.1 document (`GET /openapi.json`), ADR-0054.
//!
//! A machine-readable description of the server's LIVE surface: one path entry
//! per deployed verb, built from the SAME descriptor source and redaction the
//! unauthenticated discovery document uses ([`crate::discovery::service_config_json`]
//! and [`crate::discovery::verb_descriptor_redacted`]). Sharing those single
//! sources guarantees the OpenAPI document cannot drift from discovery and never
//! reveals more than unauthenticated discovery does.
//!
//! Per-verb request/response body schemas are intentionally PERMISSIVE: the ACT
//! payload is opaque bytes at the protocol level, so the generated schema does
//! not constrain it. Tightening per-verb input schemas is a known, separately
//! tracked spec gap (ADR-0054), not resolved here.
//!
//! The dev-mode `repo_doc` static fallback ([`crate::site`]) is NOT the canonical
//! OpenAPI surface — this generated document is.

use super::*;
use axum::http::{
    header::{ETAG, IF_NONE_MATCH},
    HeaderMap, HeaderValue, StatusCode,
};

/// A permissive request/response body schema (ADR-0054): the ACT payload is
/// opaque at the protocol level, so the generated schema imposes no shape.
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
    let sanitized: String = route
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{method}_{sanitized}")
}

/// Build one OpenAPI operation object for a verb: its `operationId`, a summary,
/// the redacted `x-restact-verb` descriptor, and permissive request/response
/// body schemas. `descriptor` MUST be the redacted descriptor (never the full
/// one) so the document never exceeds unauthenticated discovery. `route` here
/// is always the CANONICAL route string (verbatim from the registry, possibly
/// with a duplicate `{id}` for a multi-wildcard binding) — it only feeds the
/// operationId/summary text, so it stays untouched by the path-key
/// disambiguation `openapi_paths` does. `param_names` is the (already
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
    if !param_names.is_empty() {
        let parameters: Vec<serde_json::Value> = param_names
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
        op["parameters"] = serde_json::Value::Array(parameters);
    }
    op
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

/// The OpenAPI `paths` object: one `/v1/<route>` entry per deployed verb, keyed
/// on the verb's route (unique across the registry — disambiguated further
/// here for any `{id}` duplicates within one route, see
/// `disambiguate_path_params`), with a single method chosen by the verb's
/// kind. Iterates the SAME descriptor source as the discovery handler and
/// applies the same redaction.
fn openapi_paths(state: &AppState) -> serde_json::Value {
    let mut paths = serde_json::Map::new();
    for vi in state.exec.descriptors() {
        let method = method_for_kind(vi.kind);
        let descriptor = crate::discovery::verb_descriptor_redacted(state, &vi);
        let (object_path, verb) = crate::wasm_exec::split_route(&vi.route);
        let (disambiguated_path, param_names) = disambiguate_path_params(object_path);
        let op = verb_operation(method, &vi.route, vi.kind, descriptor, &param_names);
        let path_key = format!("/v1/{disambiguated_path}:{verb}");
        paths.insert(path_key, serde_json::json!({ method: op }));
    }
    serde_json::Value::Object(paths)
}

/// The complete generated OpenAPI 3.1 document for the server's live surface.
pub(crate) fn openapi_document(state: &AppState) -> serde_json::Value {
    serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "REST/ACT service",
            "version": EXT_VERSION,
            // The service-wide serviceConfig — the SAME value the discovery
            // document publishes under `service` (ADR-0054), so the two cannot
            // drift and the document never advertises more than discovery.
            "x-restact": crate::discovery::service_config_json(state),
        },
        "paths": openapi_paths(state),
    })
}

/// A strong ETag over the serialized document body: `"<sha256-hex>"`. Mirrors the
/// data plane's content-hash ETag (`data_plane.rs`), driving `If-None-Match` 304
/// revalidation. Deterministic for a given body.
fn body_etag(body: &[u8]) -> String {
    format!("\"{}\"", store::sha256_hex(body))
}

/// `GET /openapi.json` — the discovery-advertised OpenAPI document (ADR-0054).
/// Unauthenticated, like discovery. Serialized once; a strong content-hash ETag
/// supports `If-None-Match` conditional GETs (304 Not Modified).
pub(crate) async fn openapi_json(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let doc = openapi_document(&state);
    let body = serde_json::to_vec(&doc).unwrap_or_default();
    let etag = body_etag(&body);
    // Conditional GET: a matching `If-None-Match` is a cache revalidation → 304.
    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        if inm == etag {
            let mut r = empty_response(StatusCode::NOT_MODIFIED);
            if let Ok(hv) = HeaderValue::from_str(&etag) {
                r.headers_mut().insert(ETAG, hv);
            }
            return r;
        }
    }
    etag_response(StatusCode::OK, &etag, "application/json", body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_tests::fresh_state;

    #[test]
    fn method_maps_function_to_get_and_action_to_post() {
        assert_eq!(method_for_kind(VerbKind::Function), "get");
        assert_eq!(method_for_kind(VerbKind::Action), "post");
    }

    #[test]
    fn document_has_openapi_shape_and_shared_service_config() {
        let state = fresh_state();
        let doc = openapi_document(&state);
        assert_eq!(doc["openapi"], "3.1.0");
        assert!(doc["info"]["title"].is_string());
        assert!(doc["info"]["version"].is_string());
        // info.x-restact carries the shared serviceConfig, so it advertises the
        // OpenAPI location + feature token exactly as discovery does.
        assert_eq!(doc["info"]["x-restact"]["openapi"], "/openapi.json");
        assert!(doc["paths"].is_object());
    }

    #[test]
    fn operation_carries_operation_id_and_x_restact_verb() {
        // A synthetic redacted descriptor stands in for `verb_descriptor_redacted`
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
    }

    #[test]
    fn operation_declares_a_parameters_entry_per_path_param_name() {
        let op = verb_operation(
            "get",
            "docs/{id}:summarize",
            VerbKind::Function,
            serde_json::json!({}),
            &["id".to_string()],
        );
        let params = op["parameters"].as_array().expect("parameters array");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0]["name"], "id");
        assert_eq!(params[0]["in"], "path");
        assert_eq!(params[0]["required"], true);
        assert_eq!(params[0]["schema"]["type"], "string");
    }

    #[test]
    fn disambiguate_single_wildcard_path_is_unchanged() {
        let (path, names) = disambiguate_path_params("docs/{id}");
        assert_eq!(path, "docs/{id}");
        assert_eq!(names, vec!["id".to_string()]);
    }

    #[test]
    fn disambiguate_multi_wildcard_path_renames_duplicates_uniquely() {
        let (path, names) = disambiguate_path_params("a/{id}/b/{id}");
        assert_eq!(path, "a/{id}/b/{id2}");
        assert_eq!(names, vec!["id".to_string(), "id2".to_string()]);
    }

    #[test]
    fn disambiguate_three_wildcards_numbers_sequentially() {
        let (path, names) = disambiguate_path_params("a/{id}/b/{id}/c/{id}");
        assert_eq!(path, "a/{id}/b/{id2}/c/{id3}");
        assert_eq!(names, vec!["id".to_string(), "id2".to_string(), "id3".to_string()]);
    }

    #[test]
    fn disambiguate_no_wildcards_yields_no_params() {
        let (path, names) = disambiguate_path_params("docs");
        assert_eq!(path, "docs");
        assert!(names.is_empty());
    }

    #[test]
    fn disambiguate_unbound_root_verb_empty_path() {
        let (path, names) = disambiguate_path_params("");
        assert_eq!(path, "");
        assert!(names.is_empty());
    }

    #[test]
    fn etag_is_deterministic_and_quoted() {
        let a = body_etag(b"{\"openapi\":\"3.1.0\"}");
        let b = body_etag(b"{\"openapi\":\"3.1.0\"}");
        assert_eq!(a, b, "same body must yield the same ETag");
        assert!(a.starts_with('"') && a.ends_with('"'), "strong ETag is quoted");
        assert_ne!(a, body_etag(b"different"));
    }
}
