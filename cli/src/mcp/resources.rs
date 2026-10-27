//! REST:ACT object data plane ↔ MCP resource model: URI building/parsing (the
//! resource URI IS the object's real URL — draft §Addressing composed onto
//! `HostClient::base_url`), and the pure `GET /v1` / `GET /v1/<path>` response-body →
//! MCP mapping. Kept separate from `bridge.rs` so this data-shaping logic — none of it
//! does I/O — is unit-testable without a mock host.

use rmcp::model::{ReadResourceResult, Resource, ResourceContents};
use serde::Deserialize;
use serde_json::Value;

use restact::host::HostClient;

/// Build the MCP resource URI for the object at `path` on the host whose base URL is
/// `host_base`: `{host_base}/v1/{path}`. Self-describing and multi-host-safe (the URI
/// alone tells a client which host and which object it names), and exactly what
/// `parse_uri` below parses back.
pub fn build_uri(host_base: &str, path: &str) -> String {
    format!("{host_base}/v1/{path}")
}

/// Parse a `resources/read` URI against the bridge's configured `hosts`. Returns the
/// owning host's index plus the path-and-query exactly as it appeared after `/v1/`
/// (still URL-encoded, query string intact) — the string to hand `HostClient::
/// read_object` verbatim, since the URI *is* the object's real URL and everything
/// after `/v1/` is host business, not the bridge's to interpret.
///
/// Returns `None` for anything that isn't `{host_base}/v1/{nonempty-path}` for one of
/// `hosts`: a different origin, a non-`/v1/` path (e.g. `/v2/...`), or an empty object
/// path (nothing, or only a query string, after `/v1/`).
pub fn parse_uri(hosts: &[HostClient], uri: &str) -> Option<(usize, String)> {
    for (idx, host) in hosts.iter().enumerate() {
        let prefix = format!("{}/v1/", host.base_url());
        if let Some(rest) = uri.strip_prefix(prefix.as_str()) {
            let path_part = rest.split('?').next().unwrap_or("");
            if !path_part.is_empty() {
                return Some((idx, rest.to_string()));
            }
        }
    }
    None
}

/// `GET /v1` response body (draft §Addressing; `docs/http-api.md` "Object
/// collection (GET /v1)"): one summary per caller-visible object, plus an opaque
/// continuation token absent on the last page. No `#[serde(deny_unknown_fields)]`
/// (repo convention, see discovery.rs) — the host may add fields this bridge doesn't
/// know about yet.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectListResponse {
    #[serde(default)]
    pub objects: Vec<ObjectSummary>,
    pub next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ObjectSummary {
    pub path: String,
    pub properties: u64,
}

/// Map one `GET /v1` object summary to its MCP `Resource` entry. `uri` is the object's
/// real URL (`build_uri`); `name` is the bare object path — human-readable, unlike an
/// MCP tool name, since resource names don't share the tool-name alphabet constraint.
/// `description` surfaces the caller-readable property count, the only per-object
/// detail the collection endpoint gives without a full read.
pub fn object_to_resource(host_base: &str, entry: &ObjectSummary) -> Resource {
    let uri = build_uri(host_base, &entry.path);
    Resource::new(uri, entry.path.clone())
        .with_mime_type("application/json")
        .with_description(format!(
            "REST:ACT object ({} caller-readable properties)",
            entry.properties
        ))
}

/// Map a successful `GET /v1/<path>` read to the MCP `ReadResourceResult`: one text
/// contents entry carrying the body verbatim — `$`-prefixed system fields are ordinary
/// JSON fields to the bridge and are never filtered. `mime_type` is `application/json`
/// only when `is_json` (the raw response bytes actually parsed as JSON) — when the host
/// answered 2xx with a non-JSON body, `HostClient::read_object`'s tolerant fallback
/// still hands back structured `body` (wrapped under `$raw`), but it isn't really JSON
/// content, so it keeps `ResourceContents::text`'s generic default `mime_type` instead
/// of claiming `application/json` for bytes that didn't actually parse as JSON.
pub fn body_to_read_result(uri: &str, body: &Value, is_json: bool) -> ReadResourceResult {
    let text = serde_json::to_string(body).unwrap_or_else(|_| body.to_string());
    let contents = ResourceContents::text(text, uri);
    let contents = if is_json {
        contents.with_mime_type("application/json")
    } else {
        contents
    };
    ReadResourceResult::new(vec![contents])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(urls: &[&str]) -> Vec<HostClient> {
        urls.iter()
            .map(|url| HostClient::new(url, None).unwrap())
            .collect()
    }

    #[test]
    fn uri_round_trips_through_build_and_parse() {
        let hosts = hosts(&["http://127.0.0.1:8080"]);
        let uri = build_uri(hosts[0].base_url(), "docs/architecture");
        assert_eq!(uri, "http://127.0.0.1:8080/v1/docs/architecture");

        let (idx, path) = parse_uri(&hosts, &uri).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(path, "docs/architecture");
    }

    #[test]
    fn uri_with_query_string_round_trips_verbatim() {
        let hosts = hosts(&["http://127.0.0.1:8080"]);
        let uri = "http://127.0.0.1:8080/v1/docs/architecture?meta=policy";
        let (idx, path) = parse_uri(&hosts, uri).unwrap();
        assert_eq!(idx, 0);
        assert_eq!(path, "docs/architecture?meta=policy");
    }

    #[test]
    fn foreign_origin_is_rejected() {
        let hosts = hosts(&["http://127.0.0.1:8080"]);
        let uri = "http://evil.example/v1/docs/architecture";
        assert!(parse_uri(&hosts, uri).is_none());
    }

    #[test]
    fn non_v1_path_is_rejected() {
        let hosts = hosts(&["http://127.0.0.1:8080"]);
        let uri = "http://127.0.0.1:8080/v2/docs/architecture";
        assert!(parse_uri(&hosts, uri).is_none());
    }

    #[test]
    fn empty_object_path_is_rejected() {
        let hosts = hosts(&["http://127.0.0.1:8080"]);
        assert!(parse_uri(&hosts, "http://127.0.0.1:8080/v1/").is_none());
        // Only a query string, no path segment before it, is also empty.
        assert!(parse_uri(&hosts, "http://127.0.0.1:8080/v1/?meta=policy").is_none());
    }

    #[test]
    fn parse_uri_picks_the_matching_host_among_several() {
        let hosts = hosts(&["http://127.0.0.1:8080", "http://127.0.0.1:9090"]);
        let uri = "http://127.0.0.1:9090/v1/docs/architecture";
        let (idx, path) = parse_uri(&hosts, uri).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(path, "docs/architecture");
    }

    #[test]
    fn object_list_response_parses_next_page_token() {
        let body = serde_json::json!({
            "objects": [{"path": "docs/architecture", "properties": 2}],
            "nextPageToken": "abc123"
        });
        let parsed: ObjectListResponse = serde_json::from_value(body).unwrap();
        assert_eq!(parsed.objects.len(), 1);
        assert_eq!(parsed.objects[0].path, "docs/architecture");
        assert_eq!(parsed.objects[0].properties, 2);
        assert_eq!(parsed.next_page_token.as_deref(), Some("abc123"));
    }

    #[test]
    fn object_list_response_next_page_token_absent_on_last_page() {
        let body = serde_json::json!({"objects": []});
        let parsed: ObjectListResponse = serde_json::from_value(body).unwrap();
        assert!(parsed.objects.is_empty());
        assert_eq!(parsed.next_page_token, None);
    }

    #[test]
    fn object_to_resource_maps_uri_name_mime_and_description() {
        let entry = ObjectSummary {
            path: "docs/architecture".to_string(),
            properties: 2,
        };
        let resource = object_to_resource("http://127.0.0.1:8080", &entry);
        assert_eq!(resource.uri, "http://127.0.0.1:8080/v1/docs/architecture");
        assert_eq!(resource.name, "docs/architecture");
        assert_eq!(resource.mime_type.as_deref(), Some("application/json"));
        assert_eq!(
            resource.description.as_deref(),
            Some("REST:ACT object (2 caller-readable properties)")
        );
    }

    #[test]
    fn body_to_read_result_json_body_verbatim_including_dollar_field() {
        let body = serde_json::json!({"$version": 3, "name": "architecture"});
        let result = body_to_read_result("http://127.0.0.1:8080/v1/docs/architecture", &body, true);
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                uri,
                mime_type,
                text,
                ..
            } => {
                assert_eq!(uri, "http://127.0.0.1:8080/v1/docs/architecture");
                assert_eq!(mime_type.as_deref(), Some("application/json"));
                let round_tripped: Value = serde_json::from_str(text).unwrap();
                assert_eq!(round_tripped, body);
                assert_eq!(round_tripped["$version"], 3);
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }

    #[test]
    fn body_to_read_result_non_json_body_does_not_claim_application_json() {
        let body = serde_json::json!({"$raw": "plain text"});
        let result = body_to_read_result("http://127.0.0.1:8080/v1/docs/x", &body, false);
        match &result.contents[0] {
            ResourceContents::TextResourceContents { mime_type, .. } => {
                assert_ne!(mime_type.as_deref(), Some("application/json"));
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }
}
