# Spec gaps — what the MCP bridge wants from REST:ACT

Gaps in the REST:ACT standard surfaced while building restact mcp: things the bridge needs that
the draft doesn't specify, ambiguities, or places where MCP semantics and REST:ACT semantics
don't line up. Each entry states what was needed, the recommended spec/host change and why, and
the interim workaround the bridge uses; entries are updated in place when the spec or host resolves
them (cite the ADR/commit).

Entry template:

```markdown
## (letter) Short title — OPEN | SHIPPED (restact ADR-NNNN)

**Wanted:** what the bridge needs and the MCP surface that needs it.

**Recommended:** the spec/host change and why (prefer optional, discovery-advertised features
over additions to the mandatory core — see the [spec README](https://github.com/restact/restact/blob/main/README.md)).

**Interim:** how restact-mcp works around it today, and where in the code.
```

## (a) Verb input schemas for tool descriptors — SHIPPED (restact ADR-0137)

**Shipped:** a verb declares `inputSchema`/`outputSchema` at deploy (feature `verb-schemas`); discovery and `:meta` carry them, and `restact mcp` prefers them over the OpenAPI chain, per half (DESIGN.md D29). `deploy_verb` takes `input_schema`/`output_schema`. The history below is kept as the record of the gap.

**Wanted:** MCP `tools/list` requires a JSON Schema `inputSchema` per tool; REST:ACT verb
descriptors (`x-restact-verb`) declare kind/capabilities/callGraph but nothing about the input
payload shape, so the bridge can only advertise a permissive object schema and agents lose
parameter guidance/validation.

**Recommended:** an OPTIONAL `inputSchema` (JSON Schema, media-type-scoped to the JSON input
case) field on the verb descriptor, carried in `:meta` and discovery, registered in
the [registries](https://github.com/restact/restact/tree/main/registries/) (verb property or descriptor field) — optional and
discovery-advertised, per the small-core model ([spec README](https://github.com/restact/restact/blob/main/README.md)).

**Interim:** restact-mcp advertises `{"type":"object","additionalProperties":true}` and packs the
verb description/kind/route/produces into the tool description (`src/tools.rs`). M5 extends the
workaround (see (c) below) with an operator-supplied OpenAPI document, which is enrichment, not a
fix — it's still per-deployment operator config, not something the host or discovery document
itself knows. **M5 extension:** the *deploy* side of this gap is just as real as the *discovery*
side — `POST /act/modules`'s `UploadParams` (`host/src/management.rs`) has no
`description`/`inputSchema` fields at all, so even an agent that authors a verb with perfect
knowledge of its own input shape has no channel to hand that shape to the host at deploy time for
a later `tools/list` to pick up. restact-mcp's `deploy_verb` can't paper over this itself: the bridge
is stateless (no per-verb storage of its own, CLAUDE.md's "pure HTTP client" posture), so it has
nowhere to remember an author-supplied schema between one agent's `deploy_verb` call and a later
`tools/list` — recorded here, not worked around, because there is no interim short of the host
gaining the field.

**`description` half — SHIPPED (ADR-0102).** `POST /act/modules` now accepts an optional
`description` query parameter (UTF-8, ≤ 1024 bytes; refused, never truncated, over the bound),
carried unredacted in `:meta`, discovery, `/openapi.json`'s `x-restact-verb`, and this facet's
`list_verbs` — no schema change (`$defs.verb.description` was already declared) and no feature
token. `describe()` (`src/tools.rs`) already put a descriptor's `description` first in the
generated tool description; it now has something to read. **`inputSchema` stays OPEN** — ADR-0102
deliberately did not propose it (D6): it is a real schema change (`$defs.verb` is
`additionalProperties: false`), the bridge's OpenAPI-document chain already meets the need, and a
per-verb schema would inflate the discovery document. The `deploy_verb` tool still
has no way to declare either field itself (its input schema forbids extra arguments) — a bridge
follow-up, sequenced after ADR-0102.

## (b) `defaultCapabilities` vs. `limits` naming mismatch — OPEN

**Wanted:** a single authoritative name for the discovery document's per-service capability/limit
summary, so the bridge's parser and the draft's own prose agree on what to call the thing they're
both describing.

**Recommended:** reconcile the two names in the spec sources themselves — either update the
draft's prose to say `defaultCapabilities` (matching the OpenAPI schema, which is generated and
harder to informally drift) or update the OpenAPI schema to `limits` (matching the draft's
narrative section) — whichever the REST:ACT maintainers consider the "real" name going forward,
recorded via an ADR the way other naming decisions are (`spec/decisions/`).

**Interim:** `openapi/x-restact-extension.schema.json` (`$defs.serviceConfig`) is
authoritative for the wire shape, so `cli/src/discovery.rs`'s `ServiceInfo` models the field as
`default_capabilities` (camelCase `defaultCapabilities` on the wire); the draft's prose calls the
equivalent concept `limits`. The bridge only ever summarizes this value in a tool description,
never interprets it, so it stays opaque `serde_json::Value` rather than a typed struct — see
`cli/src/discovery.rs`'s `ServiceInfo::default_capabilities` doc comment.

## (c) Discovery should advertise the service's own OpenAPI document location — SHIPPED (restact ADR-0054)

**Wanted:** runtime-discoverable per-verb schemas for `tools/list`, without an operator having to
hand the bridge a document out of band. Complements (a): (a) is about the verb descriptor itself
carrying no input shape; this was about there being no *pointer* from the one document a host does
serve (`/.well-known/restact`) to a fuller OpenAPI description, even when a host maintainer has
already written one (as the reference host's own `openapi/examples/` shows is common
practice).

**Recommended → shipped:** ADR-0054 adds an optional `service.openapi` field (a URI reference,
resolved against the discovery document's own URL) plus the `openapi-document` feature token, in
the same `x-restact-extension.schema.json` `serviceConfig` shape this gap asked for — discovery-
advertised and optional, per the small-core model. The reference host additionally serves a
generated, registry-derived document at `GET /openapi.json` (`host/src/openapi_doc.rs`) so a host
with no hand-written doc still advertises one, with a placeholder schema for each verb that declares none.

**Resolved (M6):** the bridge no longer needs `RESTACT_MCP_OPENAPI` to use what a
host's own document describes — `openapi::resolve` (`src/openapi.rs`) runs a per-host resolution chain on top of
M5's original operator-config workaround, each step falling through to the next:

1. `RESTACT_MCP_OPENAPI[_<NAME>]` env override, if configured — unchanged M5 semantics (a bad file
   is a startup error, a bad URL warns and degrades to no document), and EITHER way this is the
   whole chain: no fallthrough to steps 2-3 when an operator has made an explicit choice.
2. discovery-advertised `service.openapi` — resolved against the discovery URL (so a relative
   `/openapi.json` survives reverse proxies) and fetched; a failure here warns and falls through.
3. conventional probe of `<base>/openapi.json` then `<base>/openapi.yaml` — speculative, so a
   miss is silent (probing an arbitrary server that just doesn't publish either is the ordinary
   case, not a misconfiguration).
4. nothing found — the pre-M3 fully-permissive fallback schema, unchanged.

Steps 2-3 are retried lazily (`bridge.rs`'s `refresh_catalog`, on every `tools/list`) for as long
as a host has no env override and its document hasn't resolved yet — so a bridge started before
its configured host comes up, or pointed at a host that publishes its document later, becomes
enriched the moment a client calls `tools/list` again, with no bridge restart. `RESTACT_MCP_OPENAPI`
remains supported as the explicit override (still useful to point at a document a host doesn't
serve itself, or to pin a specific version); it is no longer the ONLY way to get enrichment.

## (d) No standardized runtime authoring/binding documentation — OPEN

**Wanted:** a REST:ACT-standard, host-agnostic reference for *how* to author a verb against the
`rest-act:plugin@0.1.0` WIT contract — the `invoke(input)` entry point, the verb-name
grammar, the accepted source languages, the `obj`/`caller`/`compose`/`event` interfaces a
component may import — so an agent (or a human) doesn't have to reverse-engineer it from a
particular host's error messages, one 400/422 at a time (exactly the gap M5's own guide resource
exists to paper over — see DESIGN.md's M5 section, D6).

**Recommended:** a normative "authoring guide" section (or a separate, versioned companion
document) in the `spec/` tree itself, covering the entry-point contract and verb-name
grammar formally rather than only being derivable from `draft-byrd-restact-protocol-00.md`'s
addressing rules plus trial and error against a live host.

**Interim:** an embedded static markdown resource, `restact-mcp:guide/authoring`
(`src/guide.rs`/`src/guide/*.md`), covering the JS reference tier specifically. This is
necessarily bridge-authored and JS-tier-specific rather than a REST:ACT-standard, host-agnostic
reference — a Python-tier host, or a future third source language, would need its own section
added by hand, not derived from anything the spec itself declares.

## (e) No host-side deploy-time entry-point validation — OPEN

**Wanted:** a script missing the required `invoke(input)` entry point to fail at **deploy** time
(`POST /act/modules` / `PUT .../code`), the same way syntactically broken source already does
(`422 invalid-source`) — so an agent finds out its verb is unusable before it's live in the
catalog, not on the first real call against it.

**Verified** (curl against the reference host, M5): a JS module with no `invoke` function at all
deploys successfully (`201`), and only fails on the first invocation, with `422`,
`restact_code: invalid-input`, `detail: "script must define a function \`invoke(input)\`"` — a
distinct failure shape and a later point in the lifecycle than the broken-source case.

**Recommended:** extend the host's existing compile-time parse-and-reject step (the one that
already catches syntactically invalid source at deploy time) to also confirm the required entry
point is exported, for the source languages where that's statically checkable — closing the gap
between "deploy succeeded" and "this verb is actually callable."

**Interim:** none possible bridge-side — restact-mcp deliberately does not pre-validate verb source
(an explicit non-goal recorded in the M5 plan: the host is authoritative on what it accepts, and a
bridge-side shadow-check of entry points risks drifting from the host's own rules). The M5 guide
resource's what-fails-when table (DESIGN.md D6) at least tells an agent to expect this specific
failure to surface at call time, not deploy time.

## (f) No ephemeral one-shot eval endpoint — OPEN

**Wanted:** a way to execute a snippet of verb source exactly once — evaluate, return the result,
discard — without the deploy/call/delete round trip `deploy_verb` → `tools/call` → `delete_verb`
currently requires for a single "just try this" invocation. Useful for an agent iterating on a
verb body before committing to a real route.

**Recommended:** a host-level ephemeral evaluation endpoint (e.g. `POST /act/eval` taking source +
kind + input, running once under the same capability/metering envelope a deployed verb would get,
with no route ever created) — a host-side feature request, since only the host can run code at all.

**Interim:** none — restact-mcp deliberately ships no deploy+call+delete composite tool standing in
for this. A bridge-side composite would still pay the full deploy/delete cost against the host
(creating and then removing a real route) while *pretending* to be ephemeral, which is worse than
just being honest that the round trip is real; and folding three host calls into one MCP tool
call would also break the M2 "problems become tool errors" posture for whichever of the three
steps failed. An agent that wants this today does the three calls itself.

**Field evidence:** the second clean-room field run's own retrospective (eleven
round-trips total, ~seven wasted) attributed three of those eleven directly to probe-verb
deploy/delete overhead — a verb forged, called once, and deleted again purely to answer a one-off
question, exactly the overhead a one-shot eval endpoint would collapse to a single call.

## (g) Reserved verb names (`get`/`list`/...) are reserved but unimplemented — OPEN

**Wanted:** the draft's verb-name grammar reserves `get`, `list`, `create`, `update`, `set`,
`delete`, and any `on*` name (§Addressing) for built-in/lifecycle semantics — but the reference
host only ENFORCES the reservation (rejecting a user deploy under one of those names); it never
actually implements a generic `:get`/`:list` (etc.) built-in that answers for an arbitrary object.
An agent that wants "give me everything at this object, uniformly" has no verb to call for it —
it either brute-forces the data plane (`GET /act/<path>` one object at a time) or forges its own
introspection verb, which is exactly the overhead reserving the names was supposed to make
unnecessary.

**Recommended:** ship the reserved built-ins host-side, so any object answers `:list`/`:get`
(etc.) uniformly without a user ever having to author them — optional-but-uniform, the same
posture the draft already gives the reservation itself.

**Interim:** restact-mcp does nothing here itself (a pure HTTP client has no way to conjure a verb
the host doesn't serve) — an agent using the bridge today forges a one-off introspection verb per
object shape it needs, or falls back to the data plane (`resources/list`/`resources/read`,
`obj.shapeAt`). Evidence: the second clean-room field run hit this directly —
part of its eleven round-trips were spent probing object shapes by hand because no `:list` existed
to ask for them uniformly.

## (h) A generic host-side query/aggregation verb — OPEN

**Wanted:** a way to fold a spec (e.g. `{path, op, property}` — sum/count/average some property
across an object's children) over the data plane WITHOUT an agent having to author and deploy a
bespoke verb per aggregation. The draft's capability model implies the concept of a native query
verb, but the reference host ships none.

**Recommended:** a host-provided, generically-invokable aggregation verb (or a small family of
them) covering the common fold-over-children shapes, so an agent's very first aggregate need
("what's the total `pages` across `library/book`") doesn't require a forge round-trip at all.

**Interim:** restact-mcp has no bridge-side way to fabricate this either (same "pure HTTP client, no
authority beyond the caller's own" posture as (g)) — an agent forges a custom verb per aggregation
today, exactly the `library:totalPages` shape `cli/scripts/mcp/m0-core.sh`'s forge-loop demo and the
authoring guide's own worked example (`src/guide/authoring-js.md`) both use. Evidence: the same
second clean-room field run.

## (i) Normative clarification needed: are `shape`/`shape-at` children bare segments or full
object paths? — OPEN

**Wanted:** the draft doesn't say, in so many words, whether an entry in `shape`/`shape-at`'s
`children` array is a bare final path segment (`"1"`, relative to the queried object) or the full
object path (`"library/book/1"`). This is exactly the reading restact-mcp's OWN authoring guide got
wrong (M5-R2 field-run problem 1): `src/guide/authoring-js.md`'s aggregate example concatenated
the parent path onto each child (``${parent}/${child}``) as though children were bare segments,
when the host actually returns full paths — confirmed by reading `host/src/
wasm_exec/data.rs`'s `object_shape` (~line 830): `children` is built by filtering
`self.object_paths()` (every FULL path already in the store) by `strip_prefix(&prefix)`, then
collecting the surviving `p` — the untruncated original path — not the stripped suffix. The
working demo verb (`cli/scripts/mcp/m0-core.sh`'s `TOTAL_PAGES_JS`) already used children directly,
correctly; the guide's OWN worked example disagreed with the guide's OWN working demo, and cost
the field agent a deploy-call-redeploy round trip.

**Recommended:** the draft (or [`concepts.md`](https://github.com/restact/restact/blob/main/concepts.md)) states explicitly that `shape`/
`shape-at` children are full object paths, one segment below the queried path — not bare
segments — closing an ambiguity a reference implementation's source is currently the only way to
resolve. Separately (related, not identical): typed/advisory data properties (so a `pages`
property could advertise "this is numeric" rather than every value being an opaque string) would
remove the string-coercion trap `src/guide/authoring-core.md`'s "Finding your data" section now has
to spell out by hand.

**Interim:** restact-mcp's guide (`src/guide/authoring-js.md`) now states the full-path reading
explicitly and cites the host source read that confirms it; `src/guide/authoring-core.md` states
the string-coercion trap explicitly too. Both are documentation fixes on restact-mcp's own side of
the fence — nothing here changes the bridge's code, since the bridge itself never reads
shape/shapeAt results (only forged verb source, running host-side, ever does).

## (j) `GET /act` has no server-side path-prefix filter — SHIPPED (restact ADR-0028)

Without a server-side prefix, `list_objects` narrows bridge-side and a small `pageSize` can return empty pages while
matches remain. The host takes `prefix` (feature `object-listing-prefix`; ADR-0028 L10): on a
host advertising it the bridge sends the prefix through its last `/` and matches only the remainder bridge-side; on
any other host, or a prefix with no `/`, it keeps the fully bridge-side filter.

## (k) Verb-management routes ignore `If-Match`, and no token says so — SHIPPED (restact ADR-0108)

**Wanted:** M9's `if_match` option (DESIGN.md D22) on the management writes an agent makes: `DELETE
:verb/code`, `POST /act/modules`, `PUT :verb/policy`, `PUT :verb/props`, `POST :verb/rollback`. A lost-update guard on a
verb delete or policy change is the same need as on a data-plane write.

**Found:** the reference host honoured `If-Match` only on the data plane and on `PUT :verb/code`; the other routes
read no `If-Match`, and `conditional-requests` is scoped to the data plane, so discovery gave a client no way to
learn which management routes were conditional.

**Shipped:** ADR-0108 D8-D12 gives each verb facet its own validator, honours `If-Match` on `DELETE :code`,
`POST :rollback` (against the current head), `PUT :policy` and `PUT :props`, makes `If-None-Match: *` on
`POST /act/modules` create-only, and advertises all of it as `verb-conditional-requests`. A host that does not
advertise the token ignores those headers.

**Bridge:** `delete_verb`, `rollback_verb`, `set_verb_policy` and `set_verb_props` offer `if_match`, and
`deploy_verb` offers `if_none_match: "*"` (create-only), each in the tool schema only when a host advertises
`verb-conditional-requests` and refused at call time, naming the token, against a host that does not (never sent,
never silently unconditional). `if_match` on a `deploy_verb` that creates a route stays refused.
`put_object`/`delete_object` keep needing `conditional-requests`.

**Closed with it: an options redeploy is conditional.** Under `verb-conditional-deployment` (ADR-0108 D15)
`POST /act/modules` compares `If-Match` with the verb's deployment tag. The bridge sends the caller's `if_match`,
or else the tag of the `meta` it rebuilt the declarations from, except beside `exec`. Over an inherited verb it sends
`If-None-Match: *` instead, under `verb-conditional-requests`.

**Closed with it: a replacement was born public.** An options redeploy of an existing route is offered when the host
advertises `verb-private-default` (an owner replacement keeps the verb's policy and `exec` sets `execute` alone, D2/D3,
so the bridge sends one request and reads or restores no policy); without the token the bridge still refuses it
(DESIGN.md D23). A new verb is born owner-only on such a host.

**Closed with it: create was not create-only.** With `verb-conditional-requests` the bridge sends
`If-None-Match: *` on every create, so a verb another caller made after the discovery check is never replaced (the host
answers 412). Without the token the race remains, and the bridge does not claim otherwise.

**The values to send:** `get_verb` returns `etags: {code, policy, props, deployment}` (the first three under
`verb-conditional-requests`, `deployment` under `verb-conditional-deployment`; a facet whose read carried no ETag
is omitted), and every `if_match` description points at it.

## (l) A declared `application/octet-stream` is indistinguishable from an undeclared body — OPEN

**Needed:** the bridge returns a verb body by media type (DESIGN.md D31). Over HTTP the host
serves a wasm verb body with no `produces` as `application/octet-stream` (a JavaScript or Python verb defaults to `application/json`), and nothing on the wire tells that apart from a
verb that declares `application/octet-stream`.

**Recommended change:** an undeclared body carries a marker (a response header, or no `Content-Type`), so a client can
tell "the verb did not say" from "the verb said opaque bytes".

**Interim workaround:** the bridge treats both alike: neither is JSON, a UTF-8 body is text, and anything else is a base64
blob typed `application/octet-stream`. It is lossless either way. What is left of the gap: UTF-8 text from a verb that declares
`application/octet-stream` is text here and a blob at the host's `/mcp`.

## (m) No way for a caller to learn which verbs are its own — PENDING (the restactd host side, restact/restact#222; the draft merged in restact/restact#241)

**Needed.** `RESTACT_MCP_FOREIGN_ACTIONS` must tell the caller's own stateful actions from another principal's. Discovery lists both alike, and probing `:verb/meta` or the policy answers `200` to anyone granted read.

**Recommended.** A per-route boolean on the discovery entry, `ownedByCaller`, with the feature token `verb-owned-by-caller`, listing every definition the caller may execute, anonymous false.

**Interim.** The bridge reads that member and token (constants in `cli/src/mcp/foreign.rs`) and fails closed without them: every stateful action is foreign, so a host that sends no marker needs `RESTACT_MCP_FOREIGN_ACTIONS=allow`. The shadow race and an inherited verb's false positive wait for the host's pin (#390).

## (n) A script's default `produces` is indistinguishable from a declared one — OPEN

**Needed:** an options redeploy re-declares a verb from its descriptor (DESIGN.md D23), and `restact deploy` warns about
the options a redeploy clears. For a JavaScript or Python verb with no declared type the descriptor shows
`produces: application/json`, the same as for a verb that declares it.

**Recommended change:** none asked for. A member that says the type is a default would be exact, at the cost of a new
public member in every descriptor.

**Interim workaround:** the client takes exactly `application/json` on a script verb for the default. When the new code is a
script too, the bridge does not send it back (nor in `http_produces`) and `restact deploy` does not warn. A declared
`application/json` is lost on such a redeploy. The script's answers stay the same. A component that later replaces the
script, or is saved as an override at a child path, answers its own default type, and an HTTP one gets
`500 invalid-verb-response` when it sets `application/json` without declaring it.
