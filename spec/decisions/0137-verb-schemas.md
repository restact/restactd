---
status: accepted
amends: [54, 102]
summary: >-
  POST /v1/modules takes optional input_schema and output_schema: JSON Schema 2020-12, at most 8 KiB
  each, self-contained (no $id or anchors, only in-document pointer $refs). Descriptors carry them
  unredacted as inputSchema and outputSchema with the description's lifecycle. They are advisory,
  and type /openapi.json bodies and restact mcp tools. Feature verb-schemas.
---
# ADR-0137 — Verb input and output schemas (restactd#808)

Amended by [ADR-0161](0161-http-shaped-verbs-in-the-reference-host.md): an HTTP verb's bridge tool result is always the envelope `{status, location?, body?}`, which is also the tool's `outputSchema`.

**Status.** Accepted 2026-11-02 (the maintainer approved the design the same day). Implemented on restactd#808. D8 was amended on 2026-11-10 by
Chris Byrd for HTTP verbs (ADR-0161 Channel reach).

**Origin.** Driven by restactd#808. The spec side is restact/restact#38. It closes the request-schema
half of #239. Deriving schemas from a TypeScript signature is #819, which fills the same two members
later.

**Feature token:** `verb-schemas`, advertised unconditionally.

**What this ADR amends**

- [ADR-0102](0102-verb-description-on-deploy-and-in-discovery.md) D6, which listed "`inputSchema` in
  the discovery descriptor" as not provided.
- [ADR-0054](0054-discovery-advertised-openapi.md)'s permissive per-verb body schemas, for verbs that
  declare schemas.

**Standard changes, each needing a maintainer's approval:**

- the x-restact schema diff in D6;
- the draft paragraph and normative references in D6;
- the feature-token registry row in D6.

`wit/` is unchanged.

## Context

- **A tool that takes a string.** An agent-written verb today becomes an MCP tool whose input is
  `{"type":"object","additionalProperties":true}`. The bridge can type a tool only from an OpenAPI
  document, and the reference host's own `/openapi.json` is permissive (ADR-0054).
- **The OpenAPI path misses new verbs.** The bridge caches a resolved OpenAPI document for its
  lifetime, so a verb deployed after the bridge started is never typed from it.
- **ADR-0102 D6 declined `inputSchema` for three reasons:**
  - it is a schema change;
  - the OpenAPI chain "already meets the need";
  - discovery would inflate.

  The second reason does not hold for the forge loop. The other two are costs this ADR accepts and
  bounds.
- **What already exists.**
  - The deploy profile (`POST /v1/modules`) already carries declarations as query parameters, and
    `description` is decoded strictly from the raw query (`strict_decode_description`).
  - The descriptor builder (`discovery.rs`, `verb_descriptor_json_inner`) feeds discovery,
    `:meta`, `/openapi.json` and the facet's `list_verbs` from one place.
- **The threat model is untrusted, possibly malicious uploads.** A schema is deployer-authored text
  that reaches every discovery reader, and every model behind the bridge.

## Decisions

### D1 — Transport: two query parameters on `POST /v1/modules`

**The parameters.** `input_schema` and `output_schema`. Each value is the schema's JSON text,
percent-encoded.

**Decoding.**
- The value is decoded strictly from the raw query. `strict_decode_description` is generalized to
  take the key.
- Invalid UTF-8 is refused, never replaced with U+FFFD.
- An empty value means absent.
- A repeated parameter is refused (amended 2026-12-09, below).

**The bound.** 8192 bytes per schema after decoding (`MAX_VERB_SCHEMA_BYTES`, a constant). Even with
every byte percent-encoded, both schemas plus a description stay under hyper's 65,534-byte request
URI limit, so the host's own `414` is never what binds.

**Clients send compact JSON.**

### D2 — Validation: a self-contained draft 2020-12 profile

Each refusal is `400 invalid-input`, nothing is deployed, and the detail names the parameter and the
JSON Pointer of the node. The checks run in this order:

1. not valid UTF-8;
2. over the bound;
3. not JSON;
4. the profile:
   - **(a) Shape.** The document is a JSON object or a boolean.
   - **(b) `$schema`.** It appears only at the root, and only as
     `https://json-schema.org/draft/2020-12/schema`.
   - **(c) Banned keywords.** No `$id`, `$anchor`, `$dynamicAnchor`, `$dynamicRef` or `$vocabulary`
     in a schema position.
   - **(d) `$ref`.** Every schema-position `$ref` is `#` or `#/…`, a JSON Pointer fragment
     (RFC 6901, read as a percent-encoded URI fragment). The pointer is resolved token by token from
     the root, and each step must be a schema keyword, a schema-map keyword and a member, or a
     schema-array keyword and an index without a leading zero. So it resolves within the document
     to a subschema, never to a value under an unknown or data keyword. A malformed `~` or `%`
     escape is refused. Legacy `definitions` is not a schema position here; authors use `$defs`.
   - **(e) Depth.** At most 64 levels (`canonical_json::MAX_VALUE_DEPTH`, ADR-0136 D6).
   - **(f) No U+0000** in any string or member name. PostgreSQL `jsonb` refuses it, so the stores
     stay in step.

(a)–(d) are draft MUSTs. (e) and (f) are this host's bounds, which the draft permits ("MAY bound").

**The keyword-shape check.** The host also checks the shape of every keyword of the 2020-12 core,
applicator, unevaluated, validation, meta-data, format-annotation and content vocabularies, against
the type the meta-schema gives it. Examples:
- `type` is a simple-type name or a non-empty array of unique ones;
- `required` is an array of unique strings;
- `allOf`, `anyOf`, `oneOf` and `prefixItems` are non-empty arrays of schemas;
- the length and count keywords are non-negative integers;
- `multipleOf` is greater than zero.

This is the draft's SHOULD.

**What the check leaves alone.**
- Unknown keywords pass. They are not walked as schemas, but the identifier rule scans their values (see the 2026-12-09 amendment, D2). `format` is not asserted, and `pattern` is not compiled.
- `const`, `default`, `enum` and `examples` are data. They are not walked as schemas.

**Why this profile.**
- Every consumer re-embeds the schema in another document (D7, D8). With `$id` and anchors banned
  and only pointer refs allowed, references relocate mechanically.
- No consumer is led to fetch a URL the deployer chose.
- A dangling ref fails at deploy instead of in a client.

**Why the shape check.** Model APIs reject a whole tool list over one meta-schema-invalid schema.
The bridge exposes every deployer's verbs to every agent, so that is a cross-deployer break.

**"Unchanged" means the same JSON value, as I-JSON (RFC 7493) reads numbers.**
- Member order is not preserved: `serde_json` has no `preserve_order` in this workspace.
- Number spelling may change.

The reference host refuses a cycle made only of `$ref` edges, whatever sibling keywords the
schemas carry (root `{"$ref":"#"}`, `$defs` A to B to A), with "`$ref` cycle never reaches a
schema". The draft allows this (maintainer Nathan approved 2026-11-02, added to restact#49): "A
server MAY also refuse a schema containing a cycle of `$ref` references that never applies another
keyword to a different instance location (JSON Schema Core §9.4.1), which a consumer cannot
evaluate." Cycles through applicators stay accepted (`{"properties":{"next":{"$ref":"#"}}}`,
`{"allOf":[{"$ref":"#"}]}`). Conformance does not assert the refusal.

### D3 — Advisory, never enforced

The host does not validate invocation input against `inputSchema`, or output against `outputSchema`.
There is no new invocation-time `400`.

**Why.**
- The draft's input is opaque bytes.
- Enforcement would evaluate a deployer-chosen schema against caller-chosen input on host CPU,
  outside fuel and epoch metering. Backtracking `pattern`, `uniqueItems` and nested `anyOf` would
  each be an unmetered amplifier.
- A verb must validate its untrusted input anyway.

**`?input=`.** The query value is the input's JSON text, so a string input is sent quoted. A verb
whose input is not JSON declares no input schema.

**Enforcement later.** It can be added behind its own token without changing this shape.

**Typed values (ADR-0136) are unaffected.** They govern stored property values; these schemas govern
invocation input and output.

### D4 — Public, unredacted

Both members are emitted in the full and the redacted descriptor alike. A schema is the deployer's
documentation of a route discovery already discloses, as ADR-0102 D2 says of a description.

A schema's `default`, `examples` and `enum` are published documentation. A data-property runtime
`default` is not, and that is still redacted.

`/openapi.json` still never reveals more than unauthenticated discovery.

### D5 — Lifecycle: the description's (ADR-0102 D3)

- **Every `POST /v1/modules` re-declares both.** Omitting one clears it.
- **A write-grantee may set them.** They lend no authority.
- **Code-only paths preserve the registered schemas.** These are `PUT …:verb/code`, rollback (the
  current schemas, not historical ones; the history ring does not record them) and `$policy`/props
  rewrites.
- **`:meta` stays read-only.**
- **Persistence needs no migration.** `DeploymentRecord` gains `input_schema` and
  `output_schema: Option<serde_json::Value>`, with `#[serde(default, skip_serializing_if =
  "Option::is_none")]`.
  - Mem keeps the struct, Fs writes `deployments.json`, and PostgreSQL keeps the serde form in
    `jsonb`.
  - Older records reload as having none.
- **Native verbs carry none.**
- **Both executor backends behave identically.** The parent serves deploy and every descriptor from
  one registry, and the worker only deserializes records.

### D6 — Standard text

**x-restact schema.**
- Add `inputSchema` and `outputSchema` to `$defs.verb.properties`, each
  `{"description": …, "allOf":[{"$ref":"#/$defs/verbSchema"}]}`.
- Add `$defs.verbSchema` = `{"description": …, "type": ["object","boolean"]}`.
- Append `verb-schemas` to `$defs.featureToken.enum`.

The exact text is in the design D6.1.

**Draft.**
- Add the normative references `JSON-SCHEMA` and `JSON-SCHEMA-VALIDATION` (draft 2020-12).
- Add one paragraph, "**Input and output schemas (OPTIONAL, feature `verb-schemas`).**", in
  §"Verb declaration (deployment profile)", after the Description paragraph. It states D1's
  parameters, D2 (a)–(d) as MUSTs, the meta-schema check as a SHOULD, D3, D4's disclosure and its
  attribution SHOULD, D5, and the client rule: a client MUST NOT send the parameters to a server
  without the token expecting them to be honored.

The exact text is in the design D6.2.

**Registry.** Add a `verb-schemas` row, `provisional` (design D6.3).

### D7 — `/openapi.json`

For a verb with no schemas, the output is byte-identical to today's. Otherwise:

**Components.** Each declared schema is emitted ONCE under `components.schemas`, named
`<16 hex of sha256("<method> <path key>")>.input` or `.output` (matching `^[A-Za-z0-9._-]{1,64}$`;
unique per operation and half). Its schema-position `$ref`s `#P` become `#/components/schemas/<name>P`
(D2 limits every `$ref` to a walked schema position, so this is mechanical). The schemas are read
from the redacted descriptor, so the document never exceeds discovery.

**The sites.** The request body schema, the `200` response schema and a function's `?input=` content
schema are each exactly `{"$ref": "#/components/schemas/<name>"}`. An action gets no `input`
parameter; a function with an `inputSchema` gains the query parameter `input`
(`required: false`, `content: {"application/json": ...}`).

**Why components, not relocation under the route.** Relocating under
`#/paths/<escaped route>/...` puts the route text in every `$ref`, so size grows as route length
times ref count (16.8 MB from one deploy, in an unauthenticated per-request document). Components
bound it by the schema size. An older bridge's `resolve_refs` treats everything after `#/components/schemas/` as one name, so a
bare component ref resolves, but in-component refs (`.../<hex>.input/$defs/A`) bundle under a key
containing `/` and percent-escaped refs fall back to the permissive schema (safe). Route
length itself is bounded separately (#862).

**What stays.**
- `x-restact-verb` stays the redacted descriptor verbatim.
- An operator-base collision keeps the operator's operation (ADR-0055); components are added after the
  merge and only for operations that were actually generated, so no orphan component appears, and an
  operator's own `components.schemas` entries are never overwritten.
- A verb with no schemas adds no `components` key.

### D8 — `restact mcp`

**Precedence, decided per half.**
1. The descriptor's schema.
2. Otherwise today's OpenAPI chain: env, then advertised, then probe.
3. Otherwise permissive.

When the descriptor declares a half, the OpenAPI half is never consulted for it.

**Input.**
- An `inputSchema` whose root `type` is the string `"object"` is the tool schema, plus the `__path`
  merge when the route is templated.
- Anything else is wrapped as
  `{"type":"object","properties":{"input":S'},"required":["input"],"additionalProperties":false}`,
  with `S`'s pointer refs prefixed by `/properties/input`. The dispatch sends `arguments.input` as
  the body, and refuses a missing `input` or any extra key with `invalid_params`.

**Output.**
- An object-rooted `outputSchema` becomes the MCP `outputSchema`. `structuredContent` stays the body.
- Any other `outputSchema` produces none.
- (Nathan, 2026-11-02) The bridge returns `isError` when a tool with the verb's declared object
  `outputSchema` gets a non-object body. OpenAPI-derived schemas are exempt.

**Output of an HTTP verb (amended 2026-11-10).** A verb declared with `http=true` answers a status,
headers and a body, so its result is not the body alone.
- The tool's `outputSchema` is always `{status: integer, location?: string, body?: S}` with `status`
  required, where `S` is the verb's declared output schema of any root type, or any value when it
  declares none. The object-root rule above does not apply: the root is the envelope.
- `structuredContent` is that envelope. `status` is the status the bridge received, never a member of
  the body. `body` is the parsed JSON or the text of a text body; a binary body stays in its content
  block and has no `body`. A `204`, or a `201` or `202` with no body, is `{status: N}`.
- The non-object rule above applies to `body`: a declared object output and a body that is not an
  object is `isError`. An error answer the verb owns (400 or more, in a type it produces) is `isError`
  with the same envelope.
- A plain verb's result is unchanged.

**`deploy_verb`.** It gains `input_schema` and `output_schema`.
- They count as option arguments.
- They are carried over from the descriptor on an options redeploy.
- (Nathan, 2026-11-02) `null` declares none: it is not carried over.
- For a host without the token, the call is refused and nothing is sent.

**The `invoke_verb` tools are unchanged.** Both keep `input: {"type":"object"}`. The host facet's
`list_verbs` carries the members without any code change.

### D9 — Gating, off-switch, absent host

- **The token.** `verb-schemas` is unconditional, like `typed-values` and `verb-history`.
- **No off-switch.** With no schemas declared, every document is byte-identical to today.
- **A host without the token refuses the parameters as unrecognized** (the draft's rule; the 2026-12-09 amendment, D1). So the clients gate before sending:
  `restact deploy` exits 3, and the bridge refuses.
- **No `501` case.** There is no capability to answer `501` for.
- **Conformance.** `OPT/VERB-SCHEMAS-01` covers the round trip, the code-only preservation and the
  re-declaration. `OPT/VERB-SCHEMAS-02` covers the MUST refusals. Both are gated on the token and
  run on both backends.

## Alternatives considered

- **Multipart deploy body.** Every client's body contract changes, and the host needs a parser that
  is not in the tree.
- **A `:verb/schemas` verb property.**
  - It needs a registry name, a policy action, ETags, `OPTIONS` handling and history interplay.
  - Deploy becomes two requests, so a verb can be live without its schema.
  - It conflicts with re-declaring every declaration per POST.
- **A JSON manifest deploy body.** The right answer if schemas outgrow URLs, but much larger. It is
  not needed now.
- **Request headers.** They hit the same proxy limits, and have no strict-UTF-8 story.
- **Shape-only validation.** It lets meta-schema-invalid schemas reach model APIs, which then reject
  whole sessions.
- **The `jsonschema` crate.** It adds about 12 crates to the host, including a backtracking regex
  engine, for a check the in-tree table covers. It is worth it only with enforcement.
- **Accepting draft-07 and other dialects.** The shape table multiplies, and modern generators emit
  2020-12.
- **Enforcing `inputSchema`.** It is unmetered host CPU, it needs a validator dependency, and it
  contradicts opaque input.
- **Embedded `$id` instead of relocation in `/openapi.json`.** OpenAPI tooling support for it is
  uneven.
- **Relocation under the operation's path.** Superseded by components: the route text multiplies
  with the ref count.
- **`RESTACT_MCP_OPENAPI` beating the descriptor.** A static file cannot know a later verb.
- **Wrapping a non-object output.** That changes the result shape clients already read.
- **Loosening `invoke_verb`'s `input` to any JSON.** It risks clients whose schema subset requires a
  `type`.

## Consequences

**Host.**
- A new pure module, `verb_schema.rs`, holds the profile validator and keyword-aware ref
  relocation.
- `management.rs` gains the generalized strict decode, the two parameters and their refusals.
- The fields are carried everywhere `description` is carried: `DeployOptions`, `DeployedVerb`,
  `VerbInfo`, `DeploymentRecord`, the deploy and carry-forward paths in
  `wasm_exec/{deploy,manage,lifecycle}.rs`, and `registry.rs`.
- `discovery.rs` emits the members and the token.
- `openapi_doc.rs` gets D7.

**Client crate.**
- `VerbDescriptor` gains the two fields.
- `restact deploy` gains `--input-schema FILE` and `--output-schema FILE`.
- The bridge gets D8.

**Docs.**
- `docs/http-api.md`, `docs/cli.md`, `docs/reference/features.md` and `CHANGELOG.md`.
- The bridge's README, DESIGN (a new decision) and SPEC-GAPS (a), which becomes SHIPPED.
- The plugin cheat-sheets and both vendored schema copies.
- The subsystem notes' `sources:`.

**Behavior.**
- A deployer who declares nothing sees byte-identical discovery and `/openapi.json`.
- Every client that ignores unknown members is unaffected.
- After a rollback, a schema may not describe the restored code. That is the same as a description.

## Channel reach

- **HTTP API.**
  - Deploy parameters.
  - Descriptor members in discovery, `:meta` and `x-restact-verb`.
  - OpenAPI bodies and the `?input=` parameter.
  - The token.
- **`restact mcp` bridge.**
  - Typed tools from descriptors.
  - The `{input}` wrapper and its dispatch.
  - `deploy_verb`'s arguments.
  - The authoring guide.
- **Host `/mcp` facet.** `list_verbs` carries the members, with no code change.
- **`plugins/`.**
  - The `publish-options.md` and `http-cheatsheet.md` rows.
  - The vendored schema copies, via `make plugins-sync`.

## Residual risk

1. **A valid 2020-12 schema can still be refused by a model API that supports only a subset.**
   Through the bridge, one deployer can then break another principal's agent session. This ADR
   narrows that risk without closing it. A bridge opt-out or route scope is a follow-up.
2. **The prompt-injection channel widens** to 16 KiB per verb. The client's obligation (ADR-0093)
   and the draft's attribution SHOULD apply.
3. **The unauthenticated, unpaginated discovery document and `/openapi.json` grow** by up to about
   17 KiB per verb in discovery, and each schema appears twice in `/openapi.json` (once in the
   descriptor, once as a component). Deploy is authenticated (M3) and quota-metered.
4. **A proxy can refuse a long URL with `414`** before the host sees it. nginx's default buffers fit
   only about 2–3 KiB of compact schema.
5. **Schemas can lie, or drift from the code** (D3, D5's rollback).
6. **Some positions are not inspected for reference-shaped strings:** `const`, `enum`, `default`,
   `examples` and unknown keywords. Unknown keywords are inspected for identifiers only (amended
   2026-12-09).
7. **The shape check is not the full meta-schema.** `format` is not asserted and `pattern` is not
   compiled.
8. **The `x-restact-verb` copy in `/openapi.json` keeps unrelocated refs** inside an extension
   member (the component holds the relocated one).
9. **Member order is not preserved.**

## References

- restactd#808, #239, #628, #819; restact/restact#38.
- [ADR-0054](0054-discovery-advertised-openapi.md),
  [ADR-0055](0055-operator-supplied-openapi-base.md),
  [ADR-0060](0060-verb-redeploy-write-acl.md),
  [ADR-0089](0089-verb-deployment-history.md),
  [ADR-0093](0093-remote-mcp-facet.md),
  [ADR-0102](0102-verb-description-on-deploy-and-in-discovery.md),
  [ADR-0136](0136-typed-property-values.md).
- JSON Schema draft 2020-12 Core and Validation; RFC 6901; RFC 7493; MCP `Tool.inputSchema`/
  `outputSchema`.

## Amendment (2026-12-09, restactd#2112, restact/restact#265): decoding, identifiers and `$ref` spelling

The draft paragraph merged in restact/restact#282 tightens what a host refuses. Approved by Chris Byrd
2026-12-09. `wit/` is unchanged.

### D1 — A repeated schema parameter, and strict decoding of every parameter

- `input_schema` or `output_schema` given more than once is `400 invalid-input` naming it. Names are
  compared after decoding, so `input%5Fschema` repeats `input_schema`, and an empty value counts as a
  repeat. This replaces "the first one wins".
- Every reference-profile deploy parameter refuses a value that is not UTF-8 with `400 invalid-input`
  naming it. The typed extractor decodes lossily, so `upload_module` checks every known parameter
  strictly from the raw query first, and an extractor refusal (a number that is not one, no `verb`)
  is answered as the same Problem Details after authentication, not as the extractor's plain text.
  Before this, `kind=%FF` deployed an action and `lang=%FF` answered `415`.
- An unrecognized deploy parameter is refused `400 invalid-input` naming it, and it is named before a
  value problem such as a number that does not parse. This is the draft's rule, and restactd has
  always advertised `verb-schemas`; a host built without the HTTP-handler or webhook switches refuses
  their parameters the same way.
- `serde_json` is built with `float_roundtrip` (restactd#2113). A schema number is parsed to the
  binary64 its text names, so reflection is value-equal; without it a 17-digit number could come back
  one ULP off. The conformance cell `OPT/VERB-SCHEMAS-03` holds the portable floor (an 8000-byte
  target, a 4096-byte encoded schema, 32 levels, large numbers).

### D2 — The identifier rule, earlier-draft keywords, and `$ref` spelling

- **Identifier rule.** In an object in a schema position, a member that is neither a schema keyword nor
  a data keyword (`const`, `default`, `enum`, `examples`) may not hold, at any depth within objects and
  arrays, an object with a member named `$id`, `$anchor` or `$dynamicAnchor`. Inside such a value names
  and keywords are not told apart, so `{"x-k":{"properties":{"$id":{}}}}` is refused too. A property
  named `$id` under `properties` stays a name, and so does a member name of `dependentRequired`
  (amended 2026-12-14, restact/restact#284; its values are still scanned and must be arrays of unique
  strings); data keywords are never read. The refusal names the pointer of the member.
- **Earlier-draft keywords.** `definitions`, `dependencies`, `additionalItems`, `id`,
  `$recursiveAnchor` and `$recursiveRef` in a schema position are refused, each message naming the
  2020-12 spelling (`$defs`; `dependentSchemas` or `dependentRequired`; `items` after `prefixItems`).
  As member names under `properties` or inside data keywords they stay data.
- **`$ref` raw characters.** Only characters the RFC 3986 `fragment` rule allows may appear raw after
  the `#`; anything else (a space, a quote, a second `#`, a non-ASCII character) is refused before
  decoding and must be percent-encoded. This keeps every consumer reading the same bytes.
- **`%2F` in a `$ref`.** `%2F`, in either case, anywhere in a `$ref` is refused. A `/` inside a member
  name is written `~1`. A consumer that splits a pointer before decoding and one that decodes first
  therefore reach the same schema.
- **Non-schema values.** A value in a schema position that is neither an object nor a boolean, a
  non-object `$defs`/`properties`/`patternProperties`/`dependentSchemas`, and a non-array or empty
  `prefixItems`/`allOf`/`anyOf`/`oneOf` stay refused, so a `$ref` cannot reach a non-schema through
  them.
