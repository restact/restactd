---
status: accepted
summary: >-
  `POST /v1/modules` takes an optional `description` (strict UTF-8, at most 1024 bytes, refused not truncated). It is carried unredacted in the verb descriptor (discovery, `:meta`, `/openapi.json`, the `/mcp` facet), re-declared on each POST, preserved by code-only paths, with no feature token and no schema change.
---
# ADR-0102 — Verb description: declared at deploy, carried in discovery

## Context

- **The schema already has the member.** The x-restact extension schema declares an optional `description` on `$defs.verb`, whose definition is `additionalProperties: false` and calls itself "the source of truth for `meta` … and for the /.well-known/restact discovery document".
- **Consumers already read it.**
  - The host's own `/mcp` facet (ADR-0093) answers `list_verbs` with the redacted descriptor, passed through verbatim.
  - The restact-mcp bridge deserializes `VerbDescriptor.description` and puts it **first** in every generated tool description, ahead of "REST:ACT {kind} verb at {route}" and "Produces: …".
  - Without a populated description, a model learns what a verb does from its route name alone.
- **Two model-facing surfaces, one datum.** The bridge and the `/mcp` facet share no verb prose; a descriptor field is the one datum both render.
- **The draft's shape.** §"Verb declaration (deployment profile)" lists the declarations a server MUST let a deployer set and reflect in discovery. §Discovery fixes a minimum descriptor and says "A server MAY add further fields; clients MUST ignore unknown ones".

## Decision

### D1 — `POST /v1/modules` accepts an optional `description`

**The parameter.** A new optional query parameter, `description`.
- Its value is the percent-decoded string, which is UTF-8. The host decodes it strictly from the raw query string and refuses invalid UTF-8 with `400 invalid-input`; it never passes through the lossy query extractor. This holds for `description` only: the other string fields of `UploadParams` (`verb`, `produces`, `lang`, …) go through the extractor's lossy fallback, which replaces invalid bytes with U+FFFD. So `description` is deliberately not an `UploadParams` field (`strict_decode_description` in `management.rs`).
- It is bounded at **1024 bytes after decoding**. The bound is a constant, not a configuration knob.

**What the host accepts and refuses**
- An empty value means **absent**: `description=` declares none.
- A value over the bound is refused with `400` and the existing `invalid-input` problem shape, the one `runs_as` and `invoker` use. The detail reads `description exceeds 1024 bytes (got N)`. Nothing is deployed. The host refuses and never truncates, because a truncated description is text the deployer never wrote.
- **The host does no other validation or transformation:** no charset restriction beyond UTF-8, no markup stripping, no newline rejection, no trimming. The host does not interpret the text.

### D2 — The descriptor carries it, unredacted, wherever the descriptor goes

**Where it appears.** When declared, `verb_descriptor_json_inner` emits `"description": <text>` in both forms:
- the full descriptor (`verb_descriptor_json`: `GET …:verb/meta`);
- the redacted descriptor (`verb_descriptor_redacted`: `/.well-known/restact`, `/openapi.json`'s per-operation `x-restact-verb`, and the facet's `list_verbs`).

When not declared, the key is **absent**, never `""` and never `null`.

**Why it is not redacted.** The redacted form exists to hide data-property `default`/`acl`. A description is the deployer's public documentation of a route that discovery already discloses.

### D3 — Lifecycle

**Replacement through `POST /v1/modules` re-declares it.** That profile restates every declaration on each upload, as it does for `produces`. A replacement that omits `description` leaves the verb with none.

**A write-grantee may declare or change it.** A write-grantee's replacement ([ADR-0060](0060-verb-redeploy-write-acl.md) D2) may set it. Unlike `exec`, `runs_as` and `invoker` (owner-only checks), a description lends no authority. It documents code the grantee is already authorized to replace.

**Code-only paths preserve the registered description.** These are:
- `PUT …:verb/code`, which takes no query parameters;
- rollback, which preserves the CURRENTLY REGISTERED kind/limits/call-graph/policy/grants (ADR-0089 D5);
- `$policy`/props rewrites.

After a rollback the description is the current one, not the one that was current when the restored code was deployed. `produces` behaves the same way. The history ring does not record descriptions.

**`:meta` stays read-only.** `GET` is served and other methods get `405`. A description changes only by redeploying.

**Persistence needs no migration.** `DeploymentRecord` carries `description: Option<String>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`, so a record written without it reloads as "no description", as a pre-grant record reloads as not granted. The Postgres store keeps the serde form in `jsonb`, so it needs no migration either.

**Native verbs carry none.** These are verbs an embedder registers in-process.

### D4 — No feature token, no schema change

The schema already declares the member. A client that does not know it ignores it (§Discovery), and a descriptor that has it describes itself.

The schema gets **no `maxLength`**. The 1024-byte bound is this host's deploy-time policy, not a wire invariant, so another server may accept longer text and still validate.

### D5 — Draft text

One new paragraph goes in `spec/draft-byrd-restact-protocol-00.md` §"Verb declaration (deployment profile)" {#deployment}. It is inserted **after** the paragraph that ends "…so a verb's deployment is portable rather than reference-only." and **before** the paragraph that begins "**Replacement.**". The profile paragraph's own list and its MUSTs are unchanged: the description is outside "every declaration above".

> **Description (OPTIONAL).** A deployment MAY also declare a **description**: prose, for people and for models, stating what the verb does and what input it expects. It is documentation, not a declaration of behavior: it has no effect on invocation, authorization, or any other property, and a server does not interpret it. A server that accepts one MUST reflect it verbatim in the verb's discovery entry and `meta` ({{discovery}}, {{verb-properties}}), MAY bound its length, and MUST refuse a description over that bound rather than truncate it. A replacement of the verb's code alone (`PUT …:verb/code`, or a rollback, {{verb-history}}) preserves the description; a deployment through a profile that declares the verb's properties re-declares it. The reference profile carries it as the `description` query parameter of `POST /v1/modules`. A description is disclosed wherever discovery is, including to unauthenticated callers, and it is authored by whoever deployed the verb: a client that presents it to a model SHOULD attribute it to the verb's deployer and treat it as untrusted input, like any other deployer-authored data.

### D6 — Not provided

> **Amended 2026-11-02 by [ADR-0137](0137-verb-schemas.md) (restactd#808).** Item one below, `inputSchema` in the descriptor, is now provided (with `outputSchema`) under the `verb-schemas` feature, and the schema change, plugin copies and bounded size it names as costs are accepted there. The rest of D6 stands.

**`inputSchema` in the discovery descriptor.** Three reasons:
- **It is a real schema change.** `$defs.verb` is `additionalProperties: false` and declares no input schema. A host that emitted one would fail every validator of the vendored schema — the plugins' `verify-discovery.sh` validates each whole descriptor against `$defs/verb` — until the schema, both plugin copies and `sources.lock` moved together.
- **The need is already met.** The bridge resolves per-route input schemas from an OpenAPI document: `RESTACT_MCP_OPENAPI`, then the discovery-advertised `service.openapi` the host serves itself, then a probe. A host already merges an operator-supplied base document ([ADR-0055](0055-operator-supplied-openapi-base.md)).
- **It would inflate the unauthenticated document.** A schema per verb multiplies discovery by every verb's schema bytes.

**Also not provided:**
- **Populating the OpenAPI operation's own `summary`/`description` from the verb description.** `x-restact-verb.description` already carries it, and a second channel would interact with the operator base document's merge (ADR-0055).
- **A builder API for native-verb descriptions.**
- **A `:meta` write channel.**

(The bridge's `deploy_verb` tool takes a `description` argument.)

## Security considerations

- **A widening, not a new channel.** Deployer-authored text already reaches every discovery reader and every model behind the bridge:
  - the route, whose grammar is constrained;
  - `produces`, validated only as an HTTP header value, which `describe()` prints as "Produces: …".

  A description widens that channel from header-grade ASCII to 1 KiB of UTF-8 prose, and puts it in the first position of the tool description, the most persuasive one.
- **Cross-deployer reach.** Discovery lists every verb on the host, and the bridge turns every discovered verb into a tool with no route filter. So a principal who can deploy any verb can put 1 KiB of prose into the tool palette of another principal's agent. D5's SHOULD places the defense on the client, which is ADR-0093's posture: prompt-injection defense is the client's obligation. A bridge-side route scope, exposing only routes under configured prefixes, would close the cross-deployer half and is not provided.
- **Public by construction.** The description is disclosed wherever discovery is, and the draft says so, so a deployer has no expectation of privacy.
- **Bounded cost.** Each verb adds at most 1 KiB to discovery, `/openapi.json` and `list_verbs`.

## Consequences

**Host footprint.** `description` follows the path `invoker_grant` took (ADR-0084), the last deploy-time declaration added end to end: `DeployOptions`, `DeployedVerb`/`VerbInfo`, `DeploymentRecord`, the deploy and carry-forward paths in `wasm_exec/{deploy,manage}.rs`, and the emission in `discovery.rs`. It is read off the raw query in `upload_module`, not carried by `UploadParams`. `mcp_facet.rs` and `openapi_doc.rs` need no change, because they embed the descriptor.

**Docs.** `plugins/restact-client/skills/restact-publish-verbs/references/publish-options.md` has a `description` row (hand-authored, not tracked by `sources.lock`). `mcp/SPEC-GAPS.md` (a) records the description half closed and `inputSchema` open. The plugins' `verify-discovery.sh` and `check_discovery.py` enumerate no keys and need no change.

**Behavior.**
- Zero client change on either model-facing surface: the bridge and the facet already pass the member through.
- A deployer that omits the parameter sees byte-identical discovery.

**Tests.** (Test labels T6 = persistence of a record written before the field existed, T7 = the facet's `list_verbs` carrying the description.) The lifecycle, persistence, bound, absence and facet cases are in `host/src/tests/http_tests.rs`; a `discovery.rs` test asserts every conditional descriptor key is declared in `$defs.verb.properties`.

## Amendment 2026-11-02: route length (restactd#862)

A route longer than `RESTACT_MAX_ROUTE_BYTES` (default 1024) bytes, counting the longer of the decoded UTF-8 request route and its stored form (every `{name}` segment rendered `{id}`), is `400 invalid-input`, detail `route exceeds N bytes (got M)`, never truncated: every discovery surface repeats the route, so an unbounded one inflates them all. It is checked where a route can be created: `POST /v1/modules` (fresh or replacement) and `PUT :verb/code` / `PUT :verb/policy`, which shadow-create a registration at the request's concrete route when it resolves through a `{id}` wildcard or an inherited verb (ancestor walk). The variable is parsed once at boot; an empty, zero or non-integer value is a fatal refusal. Stored verbs at boot, reads, `DELETE :code`, `PUT :props`, rollback and reown are not checked, so a verb stored before the bound still loads and can be removed.

## Amendment 2026-11-03: U+0000 (restactd#863, ADR-0140)

D1's description, like every other upload parameter, may not contain U+0000 (`%00` in the query): `400 invalid-input`, on every store.
