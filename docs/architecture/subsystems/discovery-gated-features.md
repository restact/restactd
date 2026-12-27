---
slug: discovery-gated-features
name: 'Discovery-gated optional features: small core + advertised extensions'
sources:
  - path: host/src/discovery.rs
  - path: host/src/openapi_doc.rs
  - path: host/src/mcp_facet.rs
  - path: host/src/verb_schema.rs
  - path: conformance/src/main.rs
  - path: conformance/src/checkdocs.rs
  - path: conformance/src/client.rs
  - path: cli/src/discovery.rs
  - path: openapi/x-restact-extension.schema.json
  - path: openapi/scripts/validate.py
  - path: spec/decisions/0054-discovery-advertised-openapi.md
  - path: spec/decisions/0173-pairwise-caller-identity.md
  - path: spec/decisions/0227-an-operator-decides-whose-code-runs-with-a-callers-authority.md
---

# Discovery-gated optional features

REST:ACT has a mandatory core. Each optional feature has a token in the discovery document's
`service.features` list (`GET /.well-known/restact`). In `host/src/discovery.rs`,
`service_config_json` builds the `service` block from the live configuration. The host omits
disabled features, such as events or schedules switched off by the operator, egress when
disabled and CAS under `atomic-invocation`. A verb that requires an unsupported feature gets
a `501`.

**Keep each new capability optional, advertise it and never assume it is available.** The core protocol draft
([source](https://github.com/restact/restact/blob/main/draft-byrd-restact-protocol-00.md))
defines core features. For an extension feature, the feature-tokens registry identifies
the draft that defines it. The discovery schema in `openapi/x-restact-extension.schema.json`
is strict (`additionalProperties: false`). Add new `$defs` and check them with
`openapi/scripts/validate.py`.

`conformance/src/main.rs` is the executable definition of "compliant": each check is gated on the
advertised features (an unadvertised optional feature is skipped, not failed;
`RESTACT_CONFORMANCE_REQUIRE_FEATURES` names tokens whose skip becomes a failure). `host/src/openapi_doc.rs`
serves `GET /openapi.json` (ADR-0054) from the one verb descriptor renderer in `discovery.rs` (it never emits a data property's `default` or `acl`), so it
never reveals more than discovery shows the same caller. `verb_meta_json`, beside `verb_entry_json`, builds a verb's `meta` body from the same `VerbInfo` (ADR-0206). Both list only the verbs the caller may read, invoke or manage, and answer `401` to a bad credential. Downstream, the `restact` client core (`cli/src/discovery.rs`) and the bridge on top of
it treat unadvertised features as absent too.

With `RESTACT_TRUSTED_AUTHORS` set, the lists also leave out a verb the call would refuse to this caller, except for its owner and for a verb that checks a webhook signature (ADR-0227 D6). `listed_to` and `Registry::visible_resolvable_verbs` ask `trusted_author_lists`, which shares its rule with the call, so discovery, `/openapi.json`, `list_verbs` and an object's shape agree with it.

Each entry of the discovery `verbs` array is built by one function, `verb_entry_json`, which both discovery and the `/mcp`
facet's `list_verbs` call. It adds `ownedByCaller` (feature `verb-owned-by-caller`, ADR-0191) beside `route` and
`verb`: the caller compared with the stored owner, false for anonymous, never inside the descriptor that `meta` and
`/openapi.json` reuse. The entry is true only when `DeployedVerb.owner_authored` also holds: the record's `code_written_by`, `declarations_written_by` and `props_written_by` all name its owner (ADR-0191 D7), refreshed by each write of their kind and set by `apply_writers` beside `apply_history`, with an empty one meaning another principal's. `Registry::descriptors` yields one entry per route (at a native's key, the native; a record stored there is dormant).

Every check id maps to the specification document and section that define it
(`conformance/src/checkdocs.rs`), and the report label comes from that table. `--profile core`
runs only the core document's checks and requires the core tokens, which is how a second
implementation shows it passes the core.

Identity tokens (ADR-0173): `identity-subject-kind` is advertised with `caller-identity`; `identity-real` only when the
operator discloses real identities (a verb requiring it is `501` otherwise); `object-set-subject` always.
