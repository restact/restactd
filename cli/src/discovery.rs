//! Serde model of `GET /.well-known/restact`, the REST:ACT discovery document.
//!
//! Authoritative source: `openapi/x-restact-extension.schema.json`
//! (`$defs.serviceConfig` for `service`, `$defs.verb` for each `verbs[].verb`). The
//! discovery document itself is the `service` + `verbs` projection of that OpenAPI
//! extension, documented in `docs/http-api.md`.
//!
//! Every field is `Option` (serde's automatic behavior for missing keys) or carries
//! `#[serde(default)]` (for `Vec`s, which serde does NOT default automatically) — the
//! host is the authority on this shape and may add fields this client doesn't know about
//! yet, so we deliberately do NOT add `#[serde(deny_unknown_fields)]` anywhere here.
//! Unknown fields are silently ignored, matching the conformance suite's "small core +
//! advertised optional features" model: a client must not choke on advertisement of a
//! feature it doesn't understand.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryDoc {
    // Models the whole discovery document, not just the slice a given caller reads.
    // Callers gate optional features through `service.has_feature`.
    #[serde(default)]
    pub service: ServiceInfo,
    #[serde(default)]
    pub verbs: Vec<RouteEntry>,
}

// `features` is read by `has_feature`; the other fields (consistency, object binding,
// accessor dispatch, accepted source languages, ...) aren't read by anything yet. They
// are modeled fully against the OpenAPI schema anyway (see module doc) so a caller that
// needs them doesn't have to touch the parser again.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub consistency: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub object_binding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accessor_dispatch: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lifecycle_hooks: Option<bool>,
    // ADR-0054: a server MAY advertise the location of its live, generated OpenAPI
    // document here — a URI reference resolved against the discovery document's OWN
    // URL (so it survives reverse proxies), e.g. `/openapi.json`. Read by
    // A caller resolving the document uses it as the "discovery-advertised" step; absent
    // when the host doesn't publish one, in which case it falls through to conventional
    // probing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub openapi: Option<String>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub accepted_source_languages: Vec<String>,
    // The OpenAPI schema is authoritative for this field's name (`defaultCapabilities`);
    // the draft's prose calls the equivalent concept `limits` — a spec-gap tracked in
    // SPEC-GAPS.md (b). Callers only summarize this and never interpret it, so it
    // stays opaque JSON rather than a typed struct.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_capabilities: Option<Value>,
    // Everything else the host put in `service`, kept so a caller that echoes
    // the service config returns the host's own object, not just the slice this
    // parser happens to model. Flattened, so an unknown key round-trips under its own name.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl ServiceInfo {
    /// Whether the service advertises the given optional feature token (draft
    /// §Conformance). Callers must treat an unadvertised feature as absent — never
    /// assume it works just because the host happens to support it in practice.
    pub fn has_feature(&self, tok: &str) -> bool {
        self.features.iter().any(|f| f == tok)
    }

    /// The request-header names the host lets an HTTP verb declare (`service.httpVerbs.requestHeaders`,
    /// the ceiling); `None` when the host advertises none, so nothing is known about it.
    pub fn http_verb_header_ceiling(&self) -> Option<Vec<String>> {
        let list = self.extra.get("httpVerbs")?.get("requestHeaders")?.as_array()?;
        Some(list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteEntry {
    /// The verb's address, e.g. `docs:summarize` or `moo/room:look` (draft §Addressing).
    pub route: String,
    pub verb: VerbDescriptor,
    /// Entry members this model does not name, such as the per-route ownership marker a
    /// caller reads by name.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

// `name`, `binding`, `role`, `capabilities`, `call_graph`, and `source_media_type`
// aren't read by every caller (`kind`, `description`, `produces`, and
// `data_properties`/`runs_as` are the common ones); they are modeled fully here per the
// OpenAPI schema so a new caller doesn't need to extend the parser.
// `capabilities`/`callGraph` stay opaque `Value` on purpose: callers only summarize them,
// never enforce or interpret them (that's the host's job), and keeping them raw means an
// upstream shape change can't break discovery parsing here.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerbDescriptor {
    pub name: String,
    pub kind: VerbKind,
    pub binding: Option<String>,
    pub role: Option<String>,
    pub capabilities: Option<Value>,
    pub call_graph: Option<Value>,
    pub source_media_type: Option<String>,
    pub produces: Option<String>,
    pub runs_as: Option<String>,
    pub description: Option<String>,
    pub data_properties: Option<Value>,
    /// Verb-declared schemas (ADR-0137, feature `verb-schemas`); advisory.
    pub input_schema: Option<Value>,
    pub output_schema: Option<Value>,
    /// The HTTP shape of a verb declared with `http=true` (ADR-0161 D24); absent otherwise.
    pub http_verb: Option<HttpVerbDescriptor>,
}

/// `httpVerb` in a verb's discovery entry: the request headers it declares, the media types it
/// answers in and its redirect policy.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpVerbDescriptor {
    #[serde(default)]
    pub request_headers: Vec<String>,
    #[serde(default)]
    pub produces: Vec<String>,
    /// The query parameters the verb reads (ADR-0161, feature `verb-http-query`); `*` lets it accept and
    /// drop undeclared ones. Absent on a host without the token.
    #[serde(default)]
    pub request_query: Vec<String>,
    pub redirects: Option<String>,
    /// The signature scheme gating the verb (ADR-0161 D22). Present means only a signed delivery
    /// reaches it; the name of the secret is never in discovery.
    pub verify: Option<VerifyDescriptor>,
}

/// `httpVerb.verify` in discovery: the scheme and nothing else of the gate.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VerifyDescriptor {
    pub scheme: Option<String>,
}

impl VerbDescriptor {
    /// True for an HTTP verb a signed delivery alone can reach.
    pub fn is_verify_gated(&self) -> bool {
        self.http_verb.as_ref().is_some_and(|h| h.verify.is_some())
    }
}

// `Hash`: a route table keyed by `(String, VerbKind)` needs it, so
// discovered-route schemas for a function and an action sharing the same route text
// (never happens in practice, but the type must allow it) don't collide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VerbKind {
    Function,
    Action,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Modeled on x-restact-extension.schema.json's serviceConfig + verb $defs: a
    // service block with features/acceptedSourceLanguages/defaultCapabilities, one
    // function verb and one action verb, plus unknown extra fields sprinkled at every
    // level (service, verb, and top-level) that must be silently ignored.
    const FULL_FIXTURE: &str = r#"
    {
        "service": {
            "version": "0.1.0",
            "consistency": "eventual",
            "objectBinding": "implicit",
            "accessorDispatch": true,
            "lifecycleHooks": true,
            "openapi": "/openapi.json",
            "features": ["data-plane", "events", "openapi-document"],
            "acceptedSourceLanguages": ["application/wasm", "text/javascript"],
            "defaultCapabilities": {"world": "plugin", "networkAccess": "none"},
            "discovery": "/.well-known/restact",
            "somethingFromTheFuture": {"nested": true}
        },
        "verbs": [
            {
                "route": "docs:summarize",
                "verb": {
                    "name": "summarize",
                    "kind": "function",
                    "binding": "entity",
                    "capabilities": {"world": "plugin", "sideEffects": []},
                    "callGraph": [],
                    "sourceMediaType": "application/wasm",
                    "produces": "text/plain",
                    "description": "Summarize a doc.",
                    "unknownVerbField": 42
                }
            },
            {
                "route": ":bulkImport",
                "verb": {
                    "name": "bulkImport",
                    "kind": "action",
                    "binding": "unbound",
                    "runsAs": "owner",
                    "role": "application",
                    "dataProperties": [{"name": "count"}]
                }
            }
        ],
        "unknownTopLevelField": "ignored"
    }
    "#;

    const MINIMAL_FIXTURE: &str = r#"{}"#;

    #[test]
    fn parses_full_fixture() {
        let doc: DiscoveryDoc = serde_json::from_str(FULL_FIXTURE).unwrap();
        assert_eq!(doc.service.version.as_deref(), Some("0.1.0"));
        assert_eq!(doc.service.consistency.as_deref(), Some("eventual"));
        assert_eq!(doc.service.object_binding.as_deref(), Some("implicit"));
        assert_eq!(doc.service.accessor_dispatch, Some(true));
        assert_eq!(doc.service.lifecycle_hooks, Some(true));
        assert_eq!(doc.service.openapi.as_deref(), Some("/openapi.json"));
        assert!(doc.service.has_feature("openapi-document"));
        assert_eq!(
            doc.service.accepted_source_languages,
            vec!["application/wasm".to_string(), "text/javascript".to_string()]
        );
        assert!(doc.service.default_capabilities.is_some());
        assert_eq!(doc.verbs.len(), 2);

        let summarize = &doc.verbs[0];
        assert_eq!(summarize.route, "docs:summarize");
        assert_eq!(summarize.verb.kind, VerbKind::Function);
        assert_eq!(summarize.verb.produces.as_deref(), Some("text/plain"));
        assert_eq!(summarize.verb.description.as_deref(), Some("Summarize a doc."));

        let bulk_import = &doc.verbs[1];
        assert_eq!(bulk_import.route, ":bulkImport");
        assert_eq!(bulk_import.verb.kind, VerbKind::Action);
        assert_eq!(bulk_import.verb.runs_as.as_deref(), Some("owner"));
        assert!(bulk_import.verb.data_properties.is_some());
    }

    #[test]
    fn parses_minimal_fixture_with_all_optionals_absent() {
        let doc: DiscoveryDoc = serde_json::from_str(MINIMAL_FIXTURE).unwrap();
        assert!(doc.verbs.is_empty());
        assert!(doc.service.version.is_none());
        assert!(doc.service.openapi.is_none());
        assert!(doc.service.features.is_empty());
        assert!(doc.service.accepted_source_languages.is_empty());
        assert!(doc.service.default_capabilities.is_none());
    }

    #[test]
    fn has_feature_true_and_false() {
        let doc: DiscoveryDoc = serde_json::from_str(FULL_FIXTURE).unwrap();
        assert!(doc.service.has_feature("data-plane"));
        assert!(doc.service.has_feature("events"));
        assert!(!doc.service.has_feature("composition"));
    }

    #[test]
    fn has_feature_false_when_no_features_advertised() {
        let doc: DiscoveryDoc = serde_json::from_str(MINIMAL_FIXTURE).unwrap();
        assert!(!doc.service.has_feature("data-plane"));
    }

    // Captured from the reference host 2026-07-05 (`GET /.well-known/restact` against
    // `restactd`, seeded with demo verbs). A regression guard that the
    // serde model above matches what the real host actually emits, not just the hand-written
    // FULL_FIXTURE above — a hand-written fixture can silently drift from reality (e.g. field
    // renamed, nesting changed) while still round-tripping through the same hand-written
    // parser.
    const REAL_FIXTURE: &str = include_str!("../tests/fixtures/discovery-real.json");

    #[test]
    fn parses_real_host_discovery_document() {
        let doc: DiscoveryDoc = serde_json::from_str(REAL_FIXTURE).expect("real discovery doc must parse");

        assert!(doc.service.has_feature("query-input"));
        assert!(doc.service.accepted_source_languages.iter().any(|lang| lang == "text/javascript"));
        assert!(!doc.verbs.is_empty());

        let greet =
            doc.verbs.iter().find(|entry| entry.route == "demo:greet").expect("demo:greet route must be present");
        assert_eq!(greet.verb.kind, VerbKind::Function);
    }

    /// Verb-declared schemas (ADR-0137) parse into the descriptor; absent stays `None`.
    #[test]
    fn parses_declared_input_and_output_schemas() {
        let doc: DiscoveryDoc = serde_json::from_value(serde_json::json!({
            "service": {"features": ["verb-schemas"]},
            "verbs": [
                {"route": "demo:a", "verb": {"name": "a", "kind": "function",
                    "inputSchema": {"type": "string"},
                    "outputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}}}},
                {"route": "demo:b", "verb": {"name": "b", "kind": "function"}}
            ]
        }))
        .unwrap();
        let a = &doc.verbs[0].verb;
        assert_eq!(a.input_schema, Some(serde_json::json!({"type": "string"})));
        assert_eq!(
            a.output_schema,
            Some(serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}}))
        );
        let b = &doc.verbs[1].verb;
        assert_eq!((&b.input_schema, &b.output_schema), (&None, &None));
        assert!(doc.service.has_feature(crate::host::VERB_SCHEMAS));
        assert_eq!(crate::host::VERB_SCHEMAS, "verb-schemas");
    }
}
