# ADR-0102 — Verb description: declared at deploy, carried in discovery

- Status: accepted 2026-09-22 — implemented on branch `adr-0102-verb-description`,
  [PR #132](https://github.com/cognitivegears/restact/pull/132), with a same-day fix-forward on
  branch `adr-0102-fix-forward`,
  [PR #133](https://github.com/cognitivegears/restact/pull/133): the `?description=` upload param (bounded,
  and — since the fix-forward — decoded STRICTLY off the raw query string rather than through
  `Query<UploadParams>`'s lossy `serde_urlencoded` path, so invalid UTF-8 is refused rather than
  silently replaced with U+FFFD, matching this ADR's own text), the
  `DeployOptions`/`DeployedVerb`/`VerbInfo`/`DeploymentRecord` footprint, the carry-forward across
  `replace_code`/`replace_source`/`set_policy`/`rollback` (covered on BOTH the wasm and the
  source/JS deploy path as of the fix-forward — PR #132's suite exercised only wasm), the
  durable-reload path (covered for BOTH verb classes as of the fix-forward, via a REAL `FsStore`
  restart rather than a shared in-memory store that cannot actually prove durability), and the
  unredacted discovery/`:meta`/`/openapi.json`/`/mcp` facet emission — the ADR's own T1–T8 test
  matrix, run for real in hosted CI as of the fix-forward (PR #132's own T1–T5 silently skipped
  there — no `examples/` artifact ever gets built ahead of that job — and two of its assertions
  read the wrong JSON path, `:meta`'s response nests the descriptor under `"verb"`; the
  fix-forward made T1–T5 artifact-free, fixed both assertion paths, and added a mutation-proven
  JS/source-path lifecycle test and two durable-restart tests), no schema change, no feature
  token.
- Date: 2026-09-22

## Context

- **The schema already has the member.**
  - The x-restact extension schema declares an optional `description` on `$defs.verb`: `"description": { "type": "string" }` at `openapi/x-restact-extension.schema.json:319`.
  - The definition it sits in is `additionalProperties: false` (`:238`). It calls itself "the source of truth for `meta` … and for the /.well-known/restact discovery document" (`:236`).
- **The reference host never populates it.**
  - `verb_descriptor_json_inner` (`host/src/discovery.rs:400-545`) builds `name`/`kind`/`binding`/`capabilities`/`callGraph`/`sourceMediaType` (`:481-488`). It adds `runsAs`, `invoker`, `role`, `produces` and `dataProperties` conditionally, and nothing else.
  - The deploy parameters (`UploadParams`, `host/src/management.rs:14-56`) have no description.
  - Neither `DeployedVerb` (`host/src/registry.rs:27`) nor `VerbInfo` (`:102`) has a field for one.
- **Consumers already read it.**
  - The host's own `/mcp` facet (ADR-0093) answers `list_verbs` with the redacted descriptor, passed through verbatim (`host/src/mcp_facet.rs:488-501`).
  - The verbsmith bridge deserializes `VerbDescriptor.description` (`mcp/src/discovery.rs:104`).
  - The bridge's `describe()` puts the description **first** in every generated tool description (`mcp/src/tools.rs:1195-1208`), ahead of "REST/ACT {kind} verb at {route}" and "Produces: …" (`:1223`).
  - Because no host emits it, every tool description today is the synthesized route line. A model learns what a verb does from its route name alone.
- **The gap is already recorded.** `mcp/SPEC-GAPS.md` (a) (`:22-46`): `UploadParams` "has no `description`/`inputSchema` fields at all".
- **Consumer motivation.** The registering consumer (`cognitivegears/tabularasa`) reaches this host through two model-facing surfaces: its in-app agent through the bridge, and remote MCP clients through the facet. The two share no content about what a verb does. That prose lives in a hand-authored system-prompt section and a hand-authored OpenAPI document, and neither reaches the facet. A description on the descriptor is one datum both surfaces already render.
- **The draft's shape.**
  - §"Verb declaration (deployment profile)" (`spec/draft-byrd-restact-protocol-00.md:635-650`) lists the declarations a server MUST let a deployer set and MUST reflect in discovery.
  - §Discovery (`:1590-1606`) fixes a minimum descriptor and says "A server MAY add further fields; clients MUST ignore unknown ones".

## Decision

### D1 — `POST /v1/modules` accepts an optional `description`

**The parameter.** A new optional query parameter, `description`.
- Its value is the percent-decoded string, which is UTF-8. Query decoding already refuses non-UTF-8 input for every string parameter.
- It is bounded at **1024 bytes after decoding**. The bound is a constant, not a configuration knob.

**What the host accepts and refuses**
- An empty value means **absent**: `description=` declares none.
- A value over the bound is refused with `400` and the existing `invalid-input` problem shape, the one `runs_as` and `invoker` use (`host/src/management.rs:294-320`). The detail reads `description exceeds 1024 bytes (got N)`. Nothing is deployed. The host refuses and never truncates, because a truncated description is text the deployer never wrote.
- **The host does no other validation or transformation:** no charset restriction beyond UTF-8, no markup stripping, no newline rejection, no trimming. The host does not interpret the text.

### D2 — The descriptor carries it, unredacted, wherever the descriptor goes

**Where it appears.** When declared, `verb_descriptor_json_inner` emits `"description": <text>` in both forms:
- the full descriptor (`verb_descriptor_json`, `discovery.rs:387`: `GET …:verb/meta`);
- the redacted descriptor (`verb_descriptor_redacted`, `:396`: `/.well-known/restact`, `/openapi.json`'s per-operation `x-restact-verb` in `host/src/openapi_doc.rs:77-100`, and the facet's `list_verbs`).

When not declared, the key is **absent**, never `""` and never `null`.

**Why it is not redacted.** The redacted form exists to hide data-property `default`/`acl` (`discovery.rs:396`). A description is the deployer's public documentation of a route that discovery already discloses.

### D3 — Lifecycle

**Replacement through `POST /v1/modules` re-declares it.** That profile restates every declaration on each upload, as it does for `produces`. A replacement that omits `description` leaves the verb with none.

**A write-grantee may declare or change it.** A write-grantee's replacement ([ADR-0060](0060-verb-redeploy-write-acl.md) D2) may set it. Unlike `exec`, `runs_as` and `invoker` (the owner-only checks at `management.rs:403-455`), a description lends no authority. It documents code the grantee is already authorized to replace.

**Code-only paths preserve the registered description.** These are:
- `PUT …:verb/code`, which takes no query parameters;
- rollback (`host/src/wasm_exec/manage.rs:212-262`, which "Preserves the CURRENTLY REGISTERED kind/limits/call-graph/policy/grants" — ADR-0089 D5);
- `$policy`/props rewrites.

After a rollback the description is the current one, not the one that was current when the restored code was deployed. `produces` behaves the same way today. The history ring (`DeploymentHistoryEntry`, `host/src/store.rs:168`) does not record descriptions.

**`:meta` stays read-only.** `GET` is served (`management.rs:880-890`) and other methods get `405` (`:1046`). A description changes only by redeploying.

**Persistence needs no migration.**
- `DeploymentRecord` (`store.rs:40`) gains `description: Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`. A record written before this ADR reloads as "no description", as a pre-grant record reloads as not granted (`host/src/wasm_exec/deploy.rs:780`).
- The Postgres store keeps the serde form in `jsonb` (`host/src/pg/store.rs:4`), so it needs no migration either.

**Native verbs carry none in this ADR.** These are verbs an embedder registers in-process (`host/src/wasm_exec/native.rs:257/276/304`).

### D4 — No feature token, no schema change

The schema already declares the member. A client that does not know it ignores it (§Discovery), and a descriptor that has it describes itself.

The schema gets **no `maxLength`**. The 1024-byte bound is this host's deploy-time policy, not a wire invariant, so another server may accept longer text and still validate.

### D5 — Draft text

One new paragraph goes in `spec/draft-byrd-restact-protocol-00.md` §"Verb declaration (deployment profile)" {#deployment}. It is inserted **after** the paragraph that ends "…so a verb's deployment is portable rather than reference-only." (`:650`) and **before** the paragraph that begins "**Replacement.**" (`:652`). The profile paragraph's own list and its MUSTs are unchanged: the description is outside "every declaration above".

> **Description (OPTIONAL).** A deployment MAY also declare a **description**: prose, for people and for models, stating what the verb does and what input it expects. It is documentation, not a declaration of behavior: it has no effect on invocation, authorization, or any other property, and a server does not interpret it. A server that accepts one MUST reflect it verbatim in the verb's discovery entry and `meta` ({{discovery}}, {{verb-properties}}), MAY bound its length, and MUST refuse a description over that bound rather than truncate it. A replacement of the verb's code alone (`PUT …:verb/code`, or a rollback, {{verb-history}}) preserves the description; a deployment through a profile that declares the verb's properties re-declares it. The reference profile carries it as the `description` query parameter of `POST /v1/modules`. A description is disclosed wherever discovery is, including to unauthenticated callers, and it is authored by whoever deployed the verb: a client that presents it to a model SHOULD attribute it to the verb's deployer and treat it as untrusted input, like any other deployer-authored data.

### D6 — Not proposed here

**U2: `inputSchema` in the discovery descriptor.** Three reasons:
- **It is a real schema change.** `$defs.verb` is `additionalProperties: false` (`:238`) and declares no input schema. A host that emitted one would fail every validator of the vendored schema — the plugins' `verify-discovery.sh` validates each whole descriptor against `$defs/verb` (`check_discovery.py:35-40`) — until the schema, both plugin copies and `sources.lock` moved together.
- **The need is already met.** The bridge resolves per-route input schemas from an OpenAPI document. Its chain is `VERBSMITH_OPENAPI`, then the discovery-advertised `service.openapi` the host serves itself, then a probe (`mcp/src/openapi.rs:12-27`, step 2 at `:528`). A host already merges an operator-supplied base document ([ADR-0055](0055-operator-supplied-openapi-base.md)).
- **It would inflate the unauthenticated document.** A schema per verb multiplies discovery by every verb's schema bytes.

**Also not proposed:**
- **Populating the OpenAPI operation's own `summary`/`description` from the verb description.** `x-restact-verb.description` already carries it, and a second channel would interact with the operator base document's merge (ADR-0055).
- **A `description` argument on the bridge's `deploy_verb` tool.** Its input schema forbids extra arguments (`mcp/src/tools.rs:1605-1636`). This is a bridge follow-up sequenced after this ADR.
- **A builder API for native-verb descriptions.**
- **A `:meta` write channel.**

## Security considerations

- **A widening, not a new channel.** Deployer-authored text already reaches every discovery reader and every model behind the bridge:
  - the route, whose grammar is constrained;
  - `produces`, validated only as an HTTP header value (`management.rs:279-290`), which `describe()` prints as "Produces: …" (`mcp/src/tools.rs:1223`).

  A description widens that channel from header-grade ASCII to 1 KiB of UTF-8 prose, and puts it in the first position of the tool description, the most persuasive one.
- **Cross-deployer reach.** Discovery lists every verb on the host, and the bridge turns every discovered verb into a tool with no route filter. So a principal who can deploy any verb can put 1 KiB of prose into the tool palette of another principal's agent. D5's SHOULD places the defense on the client, which is ADR-0093's posture: prompt-injection defense is the client's obligation. A bridge-side route scope, exposing only routes under configured prefixes, is the named follow-up that would close the cross-deployer half.
- **Public by construction.** The description is disclosed wherever discovery is, and the draft says so, so a deployer has no expectation of privacy.
- **Bounded cost.** Each verb adds at most 1 KiB to discovery, `/openapi.json` and `list_verbs`.

## Consequences

**Host footprint.** It follows the path `invoker_grant` took (ADR-0084), the last deploy-time declaration added end to end:
- `UploadParams` and its parsing and bound in `upload_module` (`management.rs:14-56`, `:200`);
- `DeployOptions` (`wasm_exec/types.rs:273`);
- `DeployedVerb`/`VerbInfo` and their constructors (`registry.rs:27/72/102/125/393/425/560`);
- `DeploymentRecord` (`store.rs:40/122`);
- `wasm_exec/deploy.rs` (`:205/300/339/413/519/548`);
- the carry-forward in `wasm_exec/manage.rs` (`:25/81/114/158/185/261`);
- `lifecycle.rs:383`;
- `native.rs` (`None`);
- the emission in `discovery.rs`.

`mcp_facet.rs` and `openapi_doc.rs` need no change, because they embed the descriptor.

**Docs.**
- `plugins/restact-client/skills/restact-publish-verbs/references/publish-options.md` gains a `description` row. It is hand-authored, and neither `plugins/tools/sources.lock` nor `vendored.manifest` tracks it.
- `mcp/SPEC-GAPS.md` (a) is amended: the description half is closed by this ADR, and `inputSchema` stays open.
- The plugins' `verify-discovery.sh` and `check_discovery.py` need **no change**. They validate each descriptor against the schema and enumerate no keys, and the schema already admits the member.

**Behavior.**
- Zero client change on either model-facing surface: the bridge and the facet already pass the member through.
- A consumer that deploys without the parameter sees byte-identical discovery.

**Tests.**
- **T1–T7, in `host/src/http_tests.rs`.** Precedents: `discovery_lists_deployed_verb_descriptor` (`:582`), `upload_invalid_produces_is_rejected` (`:1027`) and `invoker_grant_is_descriptor_visible` (`:9354`).
  - **T1.** A declared description appears verbatim in `/.well-known/restact`, `…:verb/meta` and `/openapi.json`'s `x-restact-verb`.
  - **T2.** When undeclared, the key is absent from all three: not `null`, not `""`.
  - **T3.** A 1024-byte value built from multi-byte characters (512 × `é`) deploys. 1025 bytes gets `400 invalid-input`, and the route is absent from discovery afterwards.
  - **T4.** `description=` means absent.
  - **T5 (lifecycle).**
    - A POST replacement without the parameter clears it.
    - `PUT …/code` preserves it.
    - Rollback keeps the current one.
    - A write-grantee's POST replacement may set it (2xx and visible).
  - **T6 (persistence).** A reload keeps it. A legacy `DeploymentRecord` JSON without the field reloads as none; this one sits beside `deploy.rs:780`.
  - **T7.** The facet's `list_verbs` entry carries it (the `mcp_facet.rs:929-933` precedent).
- **T8, in `discovery.rs`'s test module, beside `every_discovery_field_is_declared_in_the_x_restact_schema` (`:579-620`).**
  - That test checks `serviceConfig` keys only.
  - T8 is a new sibling. It deploys one verb with every conditional member set (`runs_as=owner`, `invoker=1`, `produces`, `description`, data properties) and asserts that its descriptor's keys are a subset of `$defs.verb.properties`.

## Provenance

The registering consumer's plan for its builder agent (2026-09-22) found that its two model-facing surfaces share no content. The consumer approved proposing this host change on 2026-09-22, and kept `inputSchema` in discovery as a written proposal only. The gap was already recorded in `mcp/SPEC-GAPS.md` (a).

## Amendment (2026-09-22) — correction: D1's UTF-8 claim was not, and still is not, true of every string parameter

**Observation only — no normative change to this ADR's decision.** D1's second bullet claims "Query
decoding already refuses non-UTF-8 input for every string parameter." That was false when written
and remains false: `UploadParams`'s other string fields (`verb`, `produces`, `lang`, and the rest)
are deserialized through axum's `Query<UploadParams>` extractor, which goes through
`serde_urlencoded` → `form_urlencoded`'s LOSSY UTF-8 fallback (invalid bytes silently become
U+FFFD, never refused). `description` is the ONE field this host actually decodes strictly — as
implemented in the [ADR-0102 fix-forward](https://github.com/cognitivegears/restact/pull/133), it
is read directly off the raw query string (`RawQuery`) and decoded with `percent-encoding`'s
non-lossy `decode_utf8()`, specifically BECAUSE the other fields' shared lossy path was
inadequate for a field this ADR requires to refuse invalid UTF-8 (D1's own refusal text, always
normative). Recorded so a future reader does not cite D1's claim as true of the upload endpoint in
general — it was true of `description`'s own decode path from the fix-forward onward, and of
nothing else on that struct, before or since.
