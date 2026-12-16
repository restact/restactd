//! REST:ACT object data plane ↔ MCP resource model: URI building/parsing (the
//! resource URI IS the object's real URL — draft §Addressing composed onto
//! `HostClient::base_url`), and the pure `GET /v1` / `GET /v1/<path>` response-body →
//! MCP mapping. Kept separate from `bridge.rs` so this data-shaping logic — none of it
//! does I/O — is unit-testable without a mock host.

use rmcp::model::{ReadResourceResult, Resource, ResourceContents};
use serde::Deserialize;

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

/// Refuse a resource uri's `path_and_query` (what follows `/v1/`) whose path would address another object once the URL
/// layer and the host have decoded it: a dot segment, a backslash, a control character or tab (the hazards
/// `route::check_data_path` refuses for a tool). The query is checked for control characters only.
pub fn check_resource_path(path_and_query: &str) -> Result<(), String> {
    let (before_fragment, _) = path_and_query.split_once('#').unwrap_or((path_and_query, ""));
    let (path, query) = before_fragment.split_once('?').unwrap_or((before_fragment, ""));
    let hazard = |why: &str| Err(format!("resource uri refused: its path {why}; nothing was sent"));
    let Some(decoded) = restact::cmdargs::percent_decode(path) else {
        return hazard("is not valid percent-encoded UTF-8");
    };
    for text in [path, decoded.as_str()] {
        if text.contains('\\') || text.chars().any(char::is_control) {
            return hazard("holds a backslash or a control character");
        }
    }
    if decoded.split('/').any(|s| s == "." || s == "..") {
        return hazard("holds a '.' or '..' segment, which would address a different object");
    }
    if query.chars().any(char::is_control) {
        return Err("resource uri refused: its query holds a control character; nothing was sent".to_string());
    }
    Ok(())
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
        .with_description(format!("REST:ACT object ({} caller-readable properties)", entry.properties))
}

/// Map a successful `GET /v1/<path>` read to the MCP `ReadResourceResult` by the same media-type
/// rule as a tool result (`tools::classify_body`): text contents with the body as received, or a
/// base64 blob of the exact bytes.
pub fn body_to_read_result(uri: &str, bytes: &[u8], content_type: Option<&str>) -> ReadResourceResult {
    use crate::mcp::tools::{classify_body, Body};
    let contents = match classify_body(bytes, content_type) {
        Body::Json { text, mime, .. } => {
            ResourceContents::text(text, uri).with_mime_type(mime.unwrap_or("application/json"))
        }
        Body::Text { text, mime: Some(mime) } => ResourceContents::text(text, uri).with_mime_type(mime),
        Body::Text { text, mime: None } => ResourceContents::text(text, uri),
        Body::Binary { mime, .. } => {
            ResourceContents::blob(restact::cmdargs::base64_encode(bytes), uri).with_mime_type(mime)
        }
    };
    ReadResourceResult::new(vec![contents])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(urls: &[&str]) -> Vec<HostClient> {
        urls.iter().map(|url| HostClient::new(url, None).unwrap()).collect()
    }

    #[test]
    fn a_resource_path_that_folds_to_another_route_is_refused() {
        for bad in [
            "a:b/../c:d",
            "a:b/%2e%2e/c",
            "a:b/%2E%2E/c:d",
            "a:b/..\\c:d",
            "a:b/./c",
            "a%2Fb:c/%2e%2e/d:e",
            "a/%5Cb",
            "a%09b",
            "a\tb",
            "a/%zz",
            "a?x=1%\n",
        ] {
            assert!(check_resource_path(bad).is_err(), "{bad:?}");
        }
        for good in ["a/b", "a:b/code", "a/b?meta=access", "a/b?x=../y", "a/b#../x", "a%20b", "a:b?x=:/y", "a/..b"] {
            assert!(check_resource_path(good).is_ok(), "{good:?}");
        }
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
        let entry = ObjectSummary { path: "docs/architecture".to_string(), properties: 2 };
        let resource = object_to_resource("http://127.0.0.1:8080", &entry);
        assert_eq!(resource.uri, "http://127.0.0.1:8080/v1/docs/architecture");
        assert_eq!(resource.name, "docs/architecture");
        assert_eq!(resource.mime_type.as_deref(), Some("application/json"));
        assert_eq!(resource.description.as_deref(), Some("REST:ACT object (2 caller-readable properties)"));
    }

    #[test]
    fn body_to_read_result_json_keeps_a_declared_json_type_and_names_undeclared_json() {
        let mime_of = |ct: Option<&str>| match &body_to_read_result("u", br#"{"a":1}"#, ct).contents[0] {
            ResourceContents::TextResourceContents { mime_type, .. } => mime_type.clone(),
            other => panic!("expected text contents, got {other:?}"),
        };
        assert_eq!(
            mime_of(Some("application/geo+json; charset=utf-8")).as_deref(),
            Some("application/geo+json; charset=utf-8")
        );
        assert_eq!(mime_of(Some("application/json")).as_deref(), Some("application/json"));
        assert_eq!(mime_of(None).as_deref(), Some("application/json"));
        assert_eq!(mime_of(Some("application/octet-stream")).as_deref(), Some("application/json"));
    }

    #[test]
    fn body_to_read_result_json_body_verbatim_including_dollar_field() {
        let body = serde_json::json!({"$version": 3, "name": "architecture"});
        let result = body_to_read_result(
            "http://127.0.0.1:8080/v1/docs/architecture",
            body.to_string().as_bytes(),
            Some("application/json"),
        );
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents { uri, mime_type, text, .. } => {
                assert_eq!(uri, "http://127.0.0.1:8080/v1/docs/architecture");
                assert_eq!(mime_type.as_deref(), Some("application/json"));
                let round_tripped: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(round_tripped, body);
                assert_eq!(round_tripped["$version"], 3);
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }

    #[test]
    fn body_to_read_result_text_is_unchanged_with_the_declared_mime() {
        let result = body_to_read_result("http://h/v1/d/x", b"plain text", Some("text/plain; charset=utf-8"));
        match &result.contents[0] {
            ResourceContents::TextResourceContents { mime_type, text, .. } => {
                assert_eq!(text, "plain text");
                assert_eq!(mime_type.as_deref(), Some("text/plain; charset=utf-8"));
            }
            other => panic!("expected text contents, got {other:?}"),
        }
        // Undeclared UTF-8 is text too and never claims application/json.
        let result = body_to_read_result("http://h/v1/d/x", b"plain", None);
        match &result.contents[0] {
            ResourceContents::TextResourceContents { mime_type, text, .. } => {
                assert_eq!(text, "plain");
                assert_ne!(mime_type.as_deref(), Some("application/json"));
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }

    #[test]
    fn body_to_read_result_binary_is_a_blob_with_the_exact_bytes() {
        let png: &[u8] = b"\x89PNG\r\n\x1a\n\x00\xff\xfe";
        for (ct, want) in [
            (Some("image/png"), "image/png"),
            (Some("application/pdf; v=1"), "application/pdf; v=1"),
            (None, "application/octet-stream"),
            (Some("application/octet-stream"), "application/octet-stream"),
        ] {
            let result = body_to_read_result("http://h/v1/art/x", png, ct);
            assert_eq!(result.contents.len(), 1);
            match &result.contents[0] {
                ResourceContents::BlobResourceContents { uri, mime_type, blob, .. } => {
                    assert_eq!(uri, "http://h/v1/art/x");
                    assert_eq!(mime_type.as_deref(), Some(want), "{ct:?}");
                    assert_eq!(blob, &restact::cmdargs::base64_encode(png));
                }
                other => panic!("expected blob contents, got {other:?}"),
            }
        }
        let result = body_to_read_result("http://h/v1/art/x", b"caf\xe9", Some("text/plain"));
        assert!(matches!(result.contents[0], ResourceContents::BlobResourceContents { .. }));
    }

    #[test]
    fn body_to_read_result_unparseable_json_is_text_with_the_declared_mime() {
        let result = body_to_read_result("http://h/v1/d/x", b"{not json", Some("application/json"));
        match &result.contents[0] {
            ResourceContents::TextResourceContents { text, mime_type, .. } => {
                assert_eq!(text, "{not json");
                assert_eq!(mime_type.as_deref(), Some("application/json"));
            }
            other => panic!("expected text contents, got {other:?}"),
        }
    }

    #[test]
    fn body_to_read_result_undeclared_json_is_application_json() {
        for ct in [None, Some("application/octet-stream")] {
            let result = body_to_read_result("http://h/v1/d/x", br#"{"a": 1}"#, ct);
            match &result.contents[0] {
                ResourceContents::TextResourceContents { text, mime_type, .. } => {
                    assert_eq!(text, r#"{"a": 1}"#);
                    assert_eq!(mime_type.as_deref(), Some("application/json"), "{ct:?}");
                }
                other => panic!("expected text contents, got {other:?}"),
            }
        }
        // Non-UTF-8 with a parameterised octet-stream is bare, as a tool result's blob is.
        let result = body_to_read_result("http://h/v1/d/x", b"\xff\xfe", Some("Application/Octet-Stream; x=1"));
        match &result.contents[0] {
            ResourceContents::BlobResourceContents { mime_type, .. } => {
                assert_eq!(mime_type.as_deref(), Some("application/octet-stream"));
            }
            other => panic!("expected blob contents, got {other:?}"),
        }
    }

    // A bridge pointed at a base URL with a path prefix: the resource URI is the object's real
    // URL, so it carries the prefix; the object path parsed back never does.
    #[test]
    fn a_prefixed_base_round_trips_and_the_path_never_carries_the_prefix() {
        let hosts = hosts(&["http://h:8080/restact/"]);
        let uri = build_uri(hosts[0].base_url(), "docs/a");
        assert_eq!(uri, "http://h:8080/restact/v1/docs/a");
        assert_eq!(parse_uri(&hosts, &uri), Some((0, "docs/a".to_string())));
    }

    #[test]
    fn a_prefixed_base_refuses_a_uri_outside_its_prefix() {
        let hosts = hosts(&["http://h:8080/restact"]);
        assert!(parse_uri(&hosts, "http://h:8080/v1/docs/a").is_none());
        assert!(parse_uri(&hosts, "http://h:8080/other/v1/docs/a").is_none());
    }
}
