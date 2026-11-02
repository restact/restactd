# verb-schemas (restactd#808): design

Status: proposed, 2026-11-02. ADR draft: `spec/decisions/0137-verb-schemas.md`. Spec side:
stackumi/restact#38. Refs #239 (per-verb OpenAPI request schemas), #628 (parent), #819 (TS
derivation, out of scope; it fills the same two members later).

## Summary

A deployment may declare an optional `inputSchema` and `outputSchema`, both JSON Schema
(draft 2020-12). The changes:

- `POST /v1/modules` takes them as two more query parameters, `input_schema` and
  `output_schema`. Each value is the schema's JSON text, decoded strictly as `description` is.
- The host checks each one at deploy time. It refuses with `400 invalid-input`, and deploys
  nothing, when the value is not valid UTF-8, is over 8192 bytes, is not JSON, or fails the
  self-contained 2020-12 profile (D2).
- The schemas are stored with the verb and emitted unredacted, unchanged, in every descriptor:
  discovery, `:meta`, `/openapi.json`'s `x-restact-verb` and the facet's `list_verbs`. When none
  is declared the key is absent.
- They follow the description's lifecycle exactly (ADR-0102 D3).
- They are advisory: the host never checks an invocation against them.
- `/openapi.json` uses `inputSchema` for the request body and for a function's `?input=` query
  parameter, and `outputSchema` for the 200 response. References are relocated so they still
  resolve inside the bigger document.
- `restact mcp` uses a verb's declared schemas ahead of any OpenAPI-derived schema.
  - An object-rooted input schema becomes the tool schema as it is.
  - Any other input schema is wrapped as `{input: <schema>}` and unwrapped when the tool is called.
  - An output schema becomes the MCP `outputSchema` only when it is object-rooted.
- The `verb-schemas` token is advertised unconditionally, beside `typed-values`.

New dependencies: none. WIT changes: none. Store migrations: none.

## Threat model (untrusted, possibly malicious uploads)

**The attacker deploys a verb and controls both schemas.**
- What they gain is a channel. Up to 2 × 8 KiB of JSON goes into the unauthenticated discovery
  document, `/openapi.json`, the facet's `list_verbs`, and the tool palette of every agent behind
  `restact mcp`. That covers every discovered verb, so it reaches other principals' agents too.
- This widens ADR-0102's 1 KiB description channel. The schema's `title`, `description`, `enum`
  and `default` texts reach a model as tool-schema text.
- What they do not gain is authority. A schema has no effect on invocation, authorization,
  capabilities, limits or policy, and the host never evaluates it at invocation time. So there is
  no unmetered host-CPU path either, because no regex or `uniqueItems` work runs on requests.
- **What the host-side checks prevent:**
  - Deploy-time validation is O(size) over at most 8 KiB, and parse depth is bounded.
  - A schema can carry no remote `$ref` and no `$id`, so no consumer (bridge, OpenAPI tooling, MCP
    client) is led to fetch a URL the deployer chose.
  - Depth is capped at 64, so a store's own JSON wrapping and serde's 128-level limit are never hit.
  - U+0000 is refused, so a schema that PostgreSQL `jsonb` would reject is refused on every store
    alike.
- **What it does not prevent:** a schema that some model API refuses (D9 residual 1). Through the
  bridge, one deployer can then break another principal's agent session. The shape check and the
  non-object wrap narrow this; they do not close it.

**The attacker controls an invocation request.** Nothing changes, because schemas are not
enforced. A verb still treats its input as untrusted, as it must today.

**The attacker controls an object value.** Not involved.

**The attacker reads discovery anonymously.** They learn schemas, which are public by
construction, and the draft text says so.

**The bridge receives the attacker's tool arguments.** The wrapped dispatch forwards only `input`
(after `__path`) and refuses any other key. It never builds a URL from schema text.

The capability never exceeds the caller's authority. The bridge forwards the caller's bearer
exactly as today, and the host decides every call exactly as today.

**The CLAUDE.md invariants stay intact:** C1, C2, metering, run-as-caller, worker stdout, and M3
(deploying stays authenticated where auth is configured).

## Decisions

### D1. Transport: two query parameters on `POST /v1/modules`

`input_schema=<JSON text>` and `output_schema=<JSON text>`, percent-encoded.

**How they are decoded.**
- Strictly, from the raw query: `strict_decode_description` generalized to take the key. Invalid
  UTF-8 is refused, never replaced with U+FFFD.
- An empty value means absent.
- If a parameter repeats, the first one wins.

**Why this transport**
- It is the profile ADR-0102 set for `description`. Every client already builds this query as a
  list of pairs: `restact deploy` in `cli/src/commands.rs` and the bridge's `module_params` in
  `cli/src/mcp/forge.rs`. Two more pairs is the whole client change.
- The module stays the raw body, so `MAX_MODULE_BYTES`, the `lang` handling and source validation
  are untouched.
- The descriptor stays the one place a deploy declares things, which is what the draft's
  §deployment asks for.

**Cost: URL length.**
- The reference host's hyper caps the request URI at 65,534 bytes and answers `414` above that
  (`MAX_URI_LEN`, hyper 1.12 `proto/h1/role.rs`).
- The 8 KiB per-schema bound is chosen so that, even with every byte percent-encoded (3×), both
  schemas plus a 1 KiB description fit under that cap: 2 × 24 KiB + 3 KiB < 64 KiB.
- **Behind a reverse proxy with nginx's default `large_client_header_buffers 4 8k`**, the whole
  request line must fit in 8 KiB. Compact JSON makes roughly a 2–3 KiB schema practical there.
- Clients serialize compactly to save bytes.
- A proxy `414` never reaches the host, so the deployer sees the proxy's error, not a REST:ACT
  problem.

**Alternatives that lost**
- **multipart/form-data upload.** It changes the deploy body for every client. The host needs a
  multipart parser (`multer` is not in `Cargo.lock`), and the "body is the module" contract breaks
  for every server.
- **A new verb property such as `PUT …:verb/schemas`.**
  - It needs a registered verb-property name (a registry change) and a policy action. It also needs
    per-property ETags under `verb-conditional-requests`, `OPTIONS` `Allow` sets and history
    interplay.
  - Deploying a verb with its schema becomes two requests, so for a moment the verb is live without
    one.
  - It conflicts with "re-declared per POST", because a POST that omits it would have to clear a
    separate facet.
- **A JSON manifest body** (the draft's "MAY offer an equivalent manifest form"). Source has to be
  escaped and wasm base64-encoded, and every client needs a new code path. It is the right answer
  if schemas outgrow URLs; it is not needed now.
- **Request headers.** They hit the same proxy limits as the URL (often 8 KiB per header) and have
  no strict-UTF-8 story.

### D2. What "validated as a JSON Schema document" means

The **dialect** is JSON Schema draft 2020-12, the default dialect of both MCP and OpenAPI 3.1 (the
OAS base dialect is a 2020-12 superset).

**Refusal order** (each refusal is `400 invalid-input`, with a detail naming the parameter and the
JSON Pointer of the offending node):

1. Not valid UTF-8.
2. Over 8192 bytes after decoding (`MAX_VERB_SCHEMA_BYTES`, a constant, not a knob).
3. Not JSON (`serde_json` error).
4. Fails the profile below.

**The profile.** These are MUSTs in the draft.

- **(a) Shape.** The document is a JSON object or a boolean (Core §4.3.1).
- **(b) `$schema`.** It appears only at the root. If present, it is exactly
  `https://json-schema.org/draft/2020-12/schema`.
- **(c) Banned keywords.** None of `$id`, `$anchor`, `$dynamicAnchor`, `$dynamicRef` or
  `$vocabulary` appears in a schema position.
- **(d) `$ref`.** Every `$ref` in a schema position is `#` or `#/…`, a JSON Pointer fragment
  (RFC 6901, percent-decoded as a URI fragment). The pointer is resolved token by token from the
  root; each step must be a schema keyword, a schema-map keyword and a member, or a schema-array
  keyword and an index without a leading zero. It resolves within the same document to a
  subschema, never to a value under an unknown or data keyword. A malformed `~` or `%` escape is
  refused. Legacy `definitions` is refused; authors use `$defs`.
- **(e) Depth.** Nesting is at most 64 levels: `canonical_json::MAX_VALUE_DEPTH`, the same constant
  and the same reasoning as ADR-0136 D6.
- **(f) No U+0000** in any string or member name.

**A keyword-shape check (SHOULD in the draft; the reference host does it).** Every keyword of the
2020-12 core, applicator, unevaluated, validation, meta-data, format-annotation and content
vocabularies that appears in a schema position has the type the meta-schema gives it:

| Shape | Keywords |
|---|---|
| schema (object or bool) | `items`, `contains`, `additionalProperties`, `propertyNames`, `if`, `then`, `else`, `not`, `unevaluatedItems`, `unevaluatedProperties`, `contentSchema` |
| object of schemas | `$defs`, `properties`, `patternProperties`, `dependentSchemas` |
| non-empty array of schemas | `prefixItems`, `allOf`, `anyOf`, `oneOf` |
| `type` | one of `array boolean integer null number object string`, or a non-empty array of unique such names |
| non-negative integer (a number with no fraction, ≥ 0) | `maxLength`, `minLength`, `maxItems`, `minItems`, `maxContains`, `minContains`, `maxProperties`, `minProperties` |
| number | `maximum`, `exclusiveMaximum`, `minimum`, `exclusiveMinimum` |
| number > 0 | `multipleOf` |
| string | `$comment`, `pattern`, `format`, `title`, `description`, `contentEncoding`, `contentMediaType`, `$ref` (with rule d) |
| boolean | `uniqueItems`, `deprecated`, `readOnly`, `writeOnly` |
| array | `enum`, `examples` |
| array of unique strings | `required` |
| object of arrays of unique strings | `dependentRequired` |
| any value (data; not walked as a schema) | `const`, `default` |

**What the check does not do**
- **Unknown keywords pass, and are not walked.** 2020-12 allows them, and OpenAPI adds `example`,
  `discriminator`, `xml` and `x-*`.
- **`format` is not asserted.** It is annotation-only in 2020-12.
- **`pattern` is not compiled.** That would need a regex engine; none is in the tree.
- **`$ref` targets are checked to be schema positions** (rule (d)), so relocation only ever
  rewrites refs that reach walked schema positions.

**Why this profile**
- **Re-embedding.** Every consumer re-embeds the schema somewhere else: the OpenAPI document (D7),
  or an MCP wrapper (D8). With `$id` and anchors banned and only pointer refs allowed, a consumer
  relocates references mechanically by prefixing each pointer.
- **No remote `$ref`.** No consumer is led to fetch a URL.
- **Refs must resolve.** A dangling ref is refused at deploy instead of failing in a client.
- **Why the shape check.** A meta-schema-invalid tool schema, such as `"type": "strnig"` or
  `"required": "a"`, is what model APIs reject. Rejecting one rejects the whole tool list, not one
  tool, and the bridge exposes every deployer's verbs to every agent.

**Alternatives that lost**
- **(V1) Shape only (object or bool, plus depth and refs).** The smallest option, but it lets
  meta-schema-invalid schemas reach model APIs, which then reject a whole session's tools. That is
  a cross-deployer break.
- **(V2) The `jsonschema` crate for full meta-schema validation.** It would add about 12 crates to
  the host, including `regex`, `fancy-regex`, `ahash`, `fraction`, `referencing`, `fluent-uri`,
  `email_address` and `bytecount`. None of these is in `Cargo.lock` today, and the default features
  pull an HTTP resolver. That is a backtracking regex engine in the host's untrusted-input TCB, for
  a check the table above covers. It would be worth it only if schemas were ever enforced (D3),
  which is a separate token and decision.
- **Accepting other dialects (draft-07) by `$schema`.** The shape table is dialect-specific (for
  example, `items` as an array is draft-07 only). Accepting several dialects multiplies the table.
  Modern generators emit 2020-12: zod 4's `z.toJSONSchema()`, and Pydantic, which emits no
  `$schema` at all and is read as 2020-12. A refused draft-07 `$schema` is a clear, fixable `400`.

**What "returned unchanged" means.**
- The same JSON value, as I-JSON (RFC 7493) reads numbers.
- Member order is not kept: the workspace `serde_json` has no `preserve_order`, as checked in
  `Cargo.lock` (its dependency list has no `indexmap`). Members come back sorted.
- Number spelling may change (`1e2` → `100.0`). An integer outside the u64/i64 range rounds to the
  nearest double.
- Conformance compares JSON values, not bytes.

### D3. Advisory, not enforced

The host does not validate invocation input against `inputSchema`, or output against
`outputSchema`. There is no new `400` on invocation.

**Why**
- **The input is opaque.** The draft says the request body is the verb's input, as bytes. A verb
  that takes raw text, such as the demo `wc` with `?input=count a b c`, declares no input schema.
- **Metering.** Enforcement evaluates a deployer-chosen schema against caller-chosen input on host
  CPU, outside fuel and epoch metering. Backtracking `pattern`, O(n²) `uniqueItems` and nested
  `anyOf` explosion would let a deployer burn host CPU per request outside the verb's budget. That
  breaks the "metered" invariant. It also needs V2's dependency.
- **The verb validates anyway.** It has to, because its input is untrusted.
- **The off-switch story stays simple.** Nothing changes for any invocation, so both executor
  backends need no change at all.

**Interplay with typed values (ADR-0136).** None at the protocol level. Typed values govern stored
property values, and schemas describe invocation input and output. A verb that copies typed input
into typed properties can now document both.

**Interplay with the `?input=` form.** The query value is the input's JSON text. For a string schema
that means `?input="hello"`, quoted. `/openapi.json` models this as a `content`-style query
parameter (D7).

**Cost.** A schema can lie, or drift from the code. Clients that trust it may send input the verb
rejects, or trust output that does not conform. When the bridge advertises an MCP `outputSchema`, a
client that validates `structuredContent` sees a failed call when the verb's output does not
conform. That failure belongs to the verb's author, and the host is not involved.

**Future.** Enforcement can be added later behind its own additive token (for example
`verb-schema-enforcement`), with a metered validator. It needs no change to this shape.

### D4. Redaction: none; both members are public

Both members are emitted in the full and the redacted descriptor alike, never gated on `redact`.
The reason is ADR-0102 D2's: a schema is the deployer's documentation of a route that discovery
already discloses.

The redacted form hides data-property `default`/`acl` because a runtime default can hold a
secret. A schema's `default`, `examples`, `const` or `enum` is documentation the deployer chose to
publish.

A born-private verb (owner-only `execute`) still appears in discovery, with its schemas, as it
does today with its description. The draft text says schemas are disclosed wherever discovery is.

`/openapi.json` still never reveals more than unauthenticated discovery, because it embeds the same
redacted descriptor plus copies of the same schemas.

### D5. Lifecycle: the description's, exactly (ADR-0102 D3)

- **Every `POST /v1/modules` re-declares both.** A replacement that omits one leaves the verb
  without it.
- **A write-grantee may declare or change them** (ADR-0060 D2). A schema lends no authority, so
  there is no owner-only check.
- **Code-only paths preserve the registered schemas.** These are `PUT …:verb/code`, rollback (the
  current schemas are kept, not the ones registered when the restored code was deployed, as for
  `produces`/`description`; ADR-0089 D5) and `$policy`/props rewrites. The history ring does not
  record them.
- **`:meta` stays read-only.** A schema changes only by redeploying.
- **Persistence needs no migration.** `DeploymentRecord` gains `input_schema` and
  `output_schema: Option<serde_json::Value>` with `#[serde(default, skip_serializing_if =
  "Option::is_none")]`.
  - **Mem** holds the struct.
  - **Fs** writes the serde form to `deployments.json`.
  - **PostgreSQL** keeps the serde form in `jsonb`.
  - A record written before this change reloads as "no schemas".
  - The U+0000 refusal (D2f) keeps `jsonb` from refusing a schema the other stores accept.
- **Native verbs carry none.** No builder API is added.
- **Both executor backends.** Deploy, descriptors, discovery, `:meta` and `/openapi.json` are
  served by the parent from the shared registry under both `RESTACT_ISOLATION` modes. The worker
  only deserializes records, and the new fields default to none. Behavior is therefore identical
  by construction, and `scripts/conformance-test.sh` (both backends) pins it.

**Cost.** After a rollback, the current schema may not describe the restored code. The deployer
redeploys to fix it, which is the same exposure the description has.

### D6. Standard changes (each needs a maintainer's approval)

#### D6.1 x-restact schema (`openapi/x-restact-extension.schema.json`)

Three edits. `$defs.verb` stays `additionalProperties: false`.

1. In `$defs.verb.properties`, insert after `"description"`:

```json
"inputSchema": {
  "description": "JSON Schema (draft 2020-12) describing the verb's invocation input when that input is a JSON document: the request body, or a function's decoded `?input=` value (feature `verb-schemas`, ADR-0137). Documentation only: a server does not validate invocations against it. Self-contained: no `$id`, `$anchor`, `$dynamicAnchor`, `$dynamicRef` or `$vocabulary`, `$schema` only at the root and only the 2020-12 URI, and every `$ref` is `#` or an in-document JSON Pointer fragment. Absent = none declared.",
  "allOf": [{ "$ref": "#/$defs/verbSchema" }]
},
"outputSchema": {
  "description": "JSON Schema (draft 2020-12) describing the verb's invocation response when that response is a JSON document (feature `verb-schemas`, ADR-0137). Documentation only: a server does not validate responses against it. The same self-containment rules as `inputSchema`. Absent = none declared.",
  "allOf": [{ "$ref": "#/$defs/verbSchema" }]
}
```

2. Add to `$defs`, after `verb`:

```json
"verbSchema": {
  "description": "A JSON Schema document (draft 2020-12): an object or a boolean (JSON Schema Core §4.3.1). This extension schema checks only that shape; the declaring server enforces the self-contained profile (ADR-0137 D2).",
  "type": ["object", "boolean"]
}
```

3. Append `"verb-schemas"` to `$defs.featureToken.enum`.

The `allOf` wrapper matches this file's existing `consistency` member. Then run
`python3 openapi/scripts/validate.py`, `make plugins-sync` (both vendored copies) and the
`sources.lock` re-bless after review.

#### D6.2 Draft (`restact-specs/draft-byrd-restact-protocol-00.md`)

**(a) Normative references.** Add to the `normative:` block:

```yaml
  JSON-SCHEMA:
    title: "JSON Schema: A Media Type for Describing JSON Documents (draft 2020-12)"
    target: https://json-schema.org/draft/2020-12/json-schema-core
  JSON-SCHEMA-VALIDATION:
    title: "JSON Schema Validation: A Vocabulary for Structural Validation of JSON (draft 2020-12)"
    target: https://json-schema.org/draft/2020-12/json-schema-validation
```

**(b) New paragraph in §"Verb declaration (deployment profile)" {#deployment}.** It goes
immediately after the paragraph that begins "**Description (OPTIONAL).**" and before
"**Born policy.**":

> **Input and output schemas (OPTIONAL, feature `verb-schemas`).** A deployment MAY also declare an
> **input schema** and an **output schema**: JSON Schema documents ({{JSON-SCHEMA}},
> {{JSON-SCHEMA-VALIDATION}}, draft 2020-12) describing, respectively, the verb's input when that
> input is a JSON document (the request body, or a function's `?input=` value, {{taxonomy}}) and
> its invocation response when that response is a JSON document. Like a description, a schema is
> documentation, not a declaration of behavior: a server does not validate invocations or responses
> against it, it has no effect on invocation, authorization, or any other property, and a verb MUST
> still treat its input as untrusted. A server that advertises the `verb-schemas` feature token
> MUST accept both through the reference profile, as the `input_schema` and `output_schema` query
> parameters of `POST /v1/modules`, each carrying the schema's JSON text {{RFC8259}}; an empty value
> declares none. It MUST refuse the deployment (`400`, `invalid-input`), deploying nothing, when a
> value is not JSON; is neither a JSON object nor a boolean; carries `$schema` other than at its
> root, or with a value other than `https://json-schema.org/draft/2020-12/schema`; contains `$id`,
> `$anchor`, `$dynamicAnchor`, `$dynamicRef` or `$vocabulary`; or contains a `$ref` that is not `#`
> or a JSON Pointer fragment ({{RFC6901}}) resolving, within the same document, to a subschema (a value in a
> schema position of a keyword in {{JSON-SCHEMA}}), not to a value under an unknown keyword or a data
> keyword. These rules keep a schema self-contained, so a consumer can embed it in another document
> (an OpenAPI operation, a tool definition) by rewriting its references mechanically, and so no
> consumer is led to fetch a URL the deployer chose. A server SHOULD also refuse a schema that is
> invalid against the draft 2020-12 meta-schema, and MAY bound a schema's size and nesting depth,
> refusing one over a bound rather than altering it. A server reflects each declared schema in the
> verb's discovery entry and `meta` ({{discovery}}, {{verb-properties}}) as the member `inputSchema`
> or `outputSchema`, with the same JSON value it accepted as I-JSON {{RFC7493}} reads it (member
> order and number spelling aside), and omits a member that was not declared. The description's
> lifecycle applies to both: a replacement of the verb's code alone (`PUT …:verb/code`, or a
> rollback, {{verb-history}}) preserves them, and a deployment through a profile that declares the
> verb's properties re-declares them. A server that does not advertise the token may ignore these
> parameters, so a client MUST NOT send them to such a server expecting them to be honored. Schemas
> are disclosed wherever discovery is, including to unauthenticated callers, and are authored by
> the verb's deployer: a client that presents one to a model SHOULD attribute it to that deployer
> and treat it, including every `title` and `description` inside it, as untrusted input.

#### D6.3 Registry (`restact-specs/registries/feature-tokens.md`)

Add one row:

> | `verb-schemas` | A deployment may declare an input and an output JSON Schema (draft 2020-12) as the `input_schema` and `output_schema` query parameters of `POST /v1/modules`. The server refuses one that is not a self-contained schema (no `$id`, anchors, `$dynamicRef` or `$vocabulary`; `$schema` only at the root and only 2020-12; every `$ref` an in-document JSON Pointer that resolves to a subschema), and reflects each declared one unchanged as `inputSchema`/`outputSchema` in discovery and `meta`, absent when not declared. Documentation only: invocations are not validated against them. A server without the token may ignore the parameters. | provisional | draft §Verb declaration; [ADR-0137](https://github.com/stackumi/restactd/blob/main/spec/decisions/0137-verb-schemas.md) |

`wit/` is unchanged and no other registry is touched: there is no new verb-property name.

### D7. `/openapi.json` (closes #239)

`openapi_doc.rs` keeps every byte of today's output for a verb with no schemas.

**For a verb that declares schemas**

- **`requestBody.content."application/json".schema`** is `inputSchema`, relocated: every
  schema-position `$ref` `#P` becomes `#L P`. Here `L` is the JSON Pointer of the embedding site,
  `/paths/<escaped path key>/<method>/requestBody/content/application~1json/schema`. It is RFC 6901
  escaped and then percent-encoded with the URI-fragment set, so `{id}` becomes `%7Bid%7D`.
  `requestBody.required` stays `false`.
- **The `?input=` form.** For a `function` with an `inputSchema`, `parameters` gains this entry:

  ```json
  {"name": "input", "in": "query", "required": false,
   "description": "The function's input as JSON text (feature query-input); a request body wins when both are present.",
   "content": {"application/json": {"schema": {"$ref": "#<L>"}}}}
  ```

  That is, a reference to the request-body schema, so the schema appears only once in the
  operation. `query-input` is unconditional on this host. An action never gets the parameter.
- **`responses."200".content."application/json".schema`** is `outputSchema`, relocated the same
  way, when declared. This is a one-line counterpart; it was not asked for by #239, and is
  included because the bridge's OpenAPI path reads it.
- **`x-restact-verb`** stays the redacted descriptor verbatim, which carries the original
  unrelocated schemas. This keeps ADR-0054's one-source rule.
- **Operator-base collisions are unchanged (ADR-0055).** The operator's operation object is kept
  and only `x-restact-verb` refreshes, so an operator-documented route keeps the operator's
  schemas.

**Why relocation, not `$id`.** Giving each embedded schema an `$id` would also make `#/…` resolve
inside it. But OpenAPI tooling support for embedded `$id` is uneven, and a plain JSON Pointer into
the document is what every resolver supports. Rule D2c bans `$id`, and rule D2d makes every ref reach a walked schema position, so relocation is always sound.

**Why not `components/schemas`.** It would need ADR-0055's merge to start merging `components` as
well. That means more code, and name collisions with the operator's schemas.

**Cost.** Each schema appears twice per operation: in `x-restact-verb`, and in the request body or
response. A linter that resolves `$ref`s inside `x-` extension members sees unresolvable `#/$defs/…`
there (residual 9).

### D8. `restact mcp` mapping

**Precedence, per half:**
1. The verb's declared schema (descriptor).
2. Else today's OpenAPI chain: env, then advertised, then probe.
3. Else permissive.

When the descriptor declares a half, the OpenAPI-derived half is not consulted, even when that
declared half produces no MCP schema.

**Why descriptor first.** Discovery is re-fetched on every `tools/list`, but a resolved OpenAPI
document is cached for the bridge's lifetime. Only the descriptor carries the schema of a verb
deployed after the bridge started, which is the forge loop and the point of #808. It is also the
verb's own declaration, from the same host.

**Alternative.** `RESTACT_MCP_OPENAPI` beats the descriptor. It lost because a static file cannot
know a verb deployed later, and it would silently shadow a fresh declaration with a stale one.

**Input, by the descriptor's `inputSchema`**

| Descriptor `inputSchema` | MCP tool `inputSchema` | `tools/call` forwarding |
|---|---|---|
| absent | unchanged: OpenAPI-derived, else permissive `{"type":"object","additionalProperties":true}` | unchanged: the arguments (minus `__path`) are the JSON body |
| a JSON object whose `type` is the string `"object"` | that schema verbatim, plus the `__path` merge when the route is templated | unchanged |
| anything else (`true`/`false`, another `type`, a `type` array, no `type`) | `{"type":"object","properties":{"input": S'},"required":["input"],"additionalProperties":false}`, where `S'` is `S` with every `#`-pointer ref prefixed by `/properties/input`; plus the `__path` merge when templated | the body is `arguments.input`. A missing `input` is `invalid_params`, and so is any key other than `input`/`__path`. |

MCP tool arguments are always a JSON object, and MCP requires a tool `inputSchema` to be
`type: "object"`. Wrapping is the only way to type a string or array input. One deterministic rule
(the root `type` is exactly `"object"`) keeps the dispatch flag a single boolean on `CatalogEntry`.

The bridge's ref relocation is a whole-tree rewrite of `$ref` strings. That is a shortcut: it would
also rewrite `$ref`-shaped strings inside `const`/`enum` data. It applies only to wrapped schemas,
and is marked with a `shortcut:` comment.

**Output, by the descriptor's `outputSchema`**

| Descriptor `outputSchema` | MCP `outputSchema` |
|---|---|
| absent | unchanged (OpenAPI-derived) |
| object-rooted (as above) | that schema; `structuredContent` stays the body (`json_success_result`, unchanged) |
| anything else | none. MCP requires an object `outputSchema`, and wrapping output would change the result shape every client already reads. |

**Why output is not wrapped when input is.** A typed input is what makes a tool callable. An
output schema is optional in MCP, and the text block still carries the body.

**`deploy_verb` gains `input_schema` and `output_schema` arguments.** Each is declared
`{"type":"object"}` in the tool schema. A type array would trip clients with a JSON Schema subset;
`true` equals `{}`. The bridge passes the value through, serialized compactly.

- They count in `has_option_arguments`, so a redeploy that sets one goes through the
  options-redeploy path.
- `module_params` carries the descriptor's `inputSchema`/`outputSchema` over on an options
  redeploy. Without this, changing the description through the bridge would drop the schemas.
- Given to a host that does not advertise `verb-schemas`, the call is refused and nothing is sent
  (D22: never send an option the host will not honor).

**Not changed**
- **The two generic `invoke_verb` tools** (the bridge's and the facet's) keep `input:
  {"type":"object"}`. Loosening the always-present tools to "any JSON" risks clients whose schema
  subset needs a `type`.
- **The cost:** a verb with a non-object input is fully callable through its own wrapped tool, and
  through `invoke_verb` only by clients that do not enforce `input`'s type. The host facet already
  sends any JSON `input` value, and its `list_verbs` carries both members with no code change
  (ADR-0102 T7's pattern).

### D9. Discovery gating, the off-switch, and an absent host

- **The token.** `verb-schemas` is advertised unconditionally in `service_config_json`, like
  `typed-values`, `object-remove` and `verb-history`.
- **No off-switch.** No env knob is added. With no schemas declared, discovery and `/openapi.json`
  are byte-identical to today, so there is nothing to turn off.
- **An absent host.** A server without the token ignores unknown query parameters
  (`Query<UploadParams>` has no `deny_unknown_fields`), so the schemas would be dropped silently.
  The protection is client-side, as the draft requires: `restact deploy` exits 3 and the bridge
  refuses, both before sending, when the token is absent.
- **No `501`.** A deploy parameter has no capability to answer `501` for, and older servers cannot
  be changed.
- **Conformance.** The checks are gated on the token (`Optional("verb-schemas")`).

### D10. Conformance and black-box suites

**Conformance** (`conformance/src/main.rs`; runs on both backends via
`scripts/conformance-test.sh`):

- **`OPT/VERB-SCHEMAS-01` (§Verb declaration), gated on `verb-schemas`.**
  1. Deploy the `RESTACT_FIX_WC` wasm fixture at `confschema:v`. The input schema is an object
     schema with `$defs`, a `#/$defs/…` `$ref`, multibyte UTF-8 in a `description`, and a literal
     `+` and `&`. The output schema is `{"type":"string"}`.
  2. Discovery and `GET /v1/confschema:v/meta` carry both, JSON-equal to what was sent.
  3. A `PUT :code` preserves both.
  4. A `POST` redeploy without them leaves both keys absent (never `null` or `{}`).
- **`OPT/VERB-SCHEMAS-02`, the MUST refusals.** Each case is `400` with `invalid-input`, and the
  route stays absent from discovery:
  - `input_schema=5`
  - `input_schema=null`
  - `input_schema={`
  - `{"$ref":"https://example.com/s.json"}`
  - `{"$id":"urn:x"}`
  - `{"$ref":"#/$defs/missing"}`
  - `{"$schema":"http://json-schema.org/draft-07/schema#"}`

  The SHOULD (meta-schema) cases and the host's 8 KiB/depth bounds are host unit tests, not
  conformance.
- **Not in conformance:** `/openapi.json` request bodies. That is a reference-host behavior, not
  draft-normative, and it is tested in the host and in spike-smoke.

**Black-box suites**

- **`scripts/spike-smoke.sh`.** Four assertions:
  - a deploy with `input_schema` gets `201`, and discovery carries `inputSchema`;
  - `/openapi.json` has the operation's request-body schema;
  - a non-JSON `input_schema` is `400`;
  - the `verb-schemas` token is advertised.
- **`cli/scripts/mcp/m5-affordances.sh`** (cold-start schemas):
  - an object-schema verb lists a typed tool;
  - a string-schema verb lists the `{input}` wrapper, and calling it with `{"input":"hello"}`
    reaches the verb as `"hello"`;
  - `deploy_verb` with `input_schema` produces a typed tool on the next `tools/list`.
- **Unchanged:** `scripts/plugins-e2e.sh`. Its outputSchema-presence assertion (lines 226–235) still
  holds for schema-less verbs.
- **PostgreSQL:** `make postgres-test` when Docker is available. A record with schemas round-trips
  through `jsonb`.

## Channel reach (ADR-0052)

- **HTTP API**
  - `POST /v1/modules` gains two parameters.
  - Descriptors gain two members: discovery, `:meta`, `/openapi.json`'s `x-restact-verb`.
  - `/openapi.json` request and response schemas, plus the `?input=` parameter.
  - The `verb-schemas` token.
- **`restact mcp` bridge**
  - Typed tool schemas from descriptors.
  - The `{input}` wrapper and its dispatch.
  - `deploy_verb`'s `input_schema`/`output_schema`.
  - The authoring guide tells agents to declare them.
- **`restact` CLI:** `restact deploy --input-schema FILE --output-schema FILE`.
- **Host `/mcp` facet:** `list_verbs` carries both members automatically. No code change, one
  pinning test.
- **`plugins/`**
  - The `publish-options.md` and `http-cheatsheet.md` rows.
  - Both vendored x-restact schema copies (`make plugins-sync`).
  - The `sources.lock` re-bless.

## Residual risks

1. **Model-API schema dialect mismatch.** A valid 2020-12 schema can still be refused by a model
   API that supports only a subset (for example `$ref`, `additionalProperties` or type arrays).
   Through the bridge, one deployer's verb can then break every agent session using that bridge on
   that host. The shape check and the wrap narrow this; a bridge-side opt-out or route scope would
   close it. Follow-up issue A.
2. **Prompt injection, widened.** Up to 16 KiB per verb of deployer text reaches tool palettes.
   Defense is the client's obligation, as for ADR-0093 and ADR-0102, and the draft's attribution
   SHOULD covers it.
3. **Discovery and `/openapi.json` growth.** Up to about 17 KiB more per verb in an unpaginated,
   unauthenticated document. CPU per request stays linear in response size. Deploy is authenticated
   (M3) and quota-metered.
4. **Proxy URL limits.** A `414` from a proxy before the host sees the request. The mitigation is
   compact JSON and a docs note. A manifest form waits until real schemas outgrow URLs.
5. **Rollback** keeps the current schemas, which may not describe the restored code.
6. **Schemas can lie**, because they are not enforced (D3).
7. **Non-schema positions are not inspected for `$ref`-shaped strings.** That covers `const`,
   `enum`, `default`, `examples` and unknown keywords. A consumer that resolves references there
   follows the deployer's text.
8. **The shape check is not the full meta-schema.** `format` is not asserted and `pattern` is not
   compiled, so a strict client may still reject a schema with an invalid ECMA-262 regex.
9. **The `x-restact-verb` copy in `/openapi.json`** has unrelocated `#/…` refs inside an extension
   member.
10. **Member order is not preserved.** Clients that render forms by property order see sorted keys.
11. **Suspected, pre-existing, out of scope.** U+0000 in a `description` (and possibly in typed
    string values) likely fails PostgreSQL `jsonb` with `22P05` while Fs and Mem accept it. Verify,
    then file it (follow-up C). This design refuses U+0000 in schemas, so the new fields cannot
    diverge.

**Follow-up issues to file once this is approved** (none filed yet; they depend on the rulings):

- **A.** Bridge: an operator opt-out of verb-declared schemas, or a route scope, against residual 1
  (`enhancement`, `area:agent`, security-relevant).
- **B.** A native-verb schema declaration on `HostBuilder`. File only if stackumi asks for it.
- **C.** Verify the suspected U+0000 `jsonb` divergence for `description` and typed values (`bug`,
  `area:host`).

## Questions for the maintainer (yes/no)

Each one needs a ruling. Q1 to Q3 are required by CLAUDE.md, because they change the standard or
contradict an accepted ADR. Q4 to Q7 are decided here as recommended, but are cheap to flip now and
expensive after the first release.

1. **x-restact schema.** Approve the change in D6.1 exactly as written: `inputSchema`/`outputSchema`
   on `$defs.verb`, the new `$defs.verbSchema`, and `verb-schemas` in `featureToken`.
   (Recommended: yes.)
2. **Draft and registry.** Approve the draft paragraph and the two normative references (D6.2), and
   the registry row (D6.3), as one stackumi/restact PR closing restact#38. (Recommended: yes.)
3. **Amend ADR-0102 D6.** Amend accepted ADR-0102 D6, which listed "`inputSchema` in the discovery
   descriptor" as not provided, so that schemas go into the unauthenticated discovery document,
   accepting D9's growth (residual 3). (Recommended: yes. The bridge needs them in discovery,
   because born-private verbs' `:meta` is owner-only.)
4. **No new dependency.** Validate with the in-tree keyword-shape check (D2) rather than adding the
   `jsonschema` crate for full meta-schema validation. (Recommended: yes.)
5. **Advisory only.** The host never validates an invocation against `inputSchema` (D3), and
   enforcement, if ever wanted, is a separate token. (Recommended: yes.)
6. **Transport and bound.** Use query parameters with an 8 KiB-per-schema bound (D1), knowing a
   default-configured nginx in front may answer `414` to schemas above roughly 2–3 KiB.
   (Recommended: yes.)
7. **The profile is a MUST.** Make the self-contained profile normative: refuse `$id`, `$anchor`,
   `$dynamicAnchor`, `$dynamicRef` and `$vocabulary`; allow only in-document pointer `$ref`s that
   resolve; allow `$schema` only at the root and only as 2020-12. A server that accepts more would
   produce schemas that consumers cannot re-embed. (Recommended: yes.)

## Task list (`tasks/`)

| # | Brief | Owner after test-engineer | Depends on |
|---|---|---|---|
| 01 | `01-host-schema-validator.md`: `host/src/verb_schema.rs`, a pure profile validator plus ref relocation | host-engineer | Q4 and Q7 rulings (may start earlier at the risk of rework) |
| 02 | `02-host-deploy-descriptor-token.md`: management params, carriers, store record, descriptor, token, x-restact schema plus `plugins-sync`, facet pin test | host-engineer | 01; Q1 and Q3 approval |
| 03 | `03-host-openapi-doc.md`: request body, `?input=` parameter, response | host-engineer | 01, 02 |
| 04 | `04-cli-deploy-flags.md`: `restact deploy --input-schema/--output-schema` | mcp-engineer (owns the `cli` crate) | Q1 (names only) |
| 05 | `05-bridge-schemas.md`: client-core descriptor fields, catalog mapping and wrapper, dispatch, `deploy_verb` arguments, m5 suite | mcp-engineer | 02 for the black-box suite; unit tests independent |
| 06 | `06-conformance-black-box.md`: `OPT/VERB-SCHEMAS-01/02` and spike-smoke | test-engineer (tests only) | 02 and 03 for green |
| 07 | `07-docs-cheatsheets.md`: docs, CHANGELOG, bridge docs, plugin cheat-sheets, subsystem notes, ADR cross-references | docs-keeper | 02–05 |
| 08 | `08-spec-pr.md`: the stackumi/restact PR (draft and registry) | docs-keeper (or the orchestrator) | Q2 approval |

Every implementation task ends with a code-reviewer pass. Run order: 01 → 02 → (03 ∥ 05 ∥ 06), with
04 and 08 in parallel at any point, then 07.
