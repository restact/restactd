---
status: accepted
summary: >-
  Typed connectors: rest-act:plugin/egress is a framework, not an interface; each outside thing gets its own gated, host-executed interface. `llm` (feature `llm-connector`) is the first: one bounded text completion through a `kind:"llm"` connector, metered by reserve-then-reconcile against a shared budget object. Draft and schema text for `llm` has not landed.
---
# ADR-0095 — Typed connectors: `rest-act:plugin/egress` re-dispositioned as a framework, `rest-act:plugin/llm` as its first interface, and the budget spend plane (feature `llm-connector`)

Amended by [ADR-0180](0180-workers-hold-no-compile-cache-key.md) (2026-11-18): D7's worker channel is a framed exchange with no query kind for a call, not one request and one reply.

- Builds on: [ADR-0094](0094-mediated-outbound-call.md) (the connector record, the SSRF/affinity/bounds rules, and the host-side credential splice are defined there and reused here unchanged)
- Env flags: none new. The `llm` interface needs a mediated credential, so it is in service only on a host where `RESTACT_EGRESS_ALLOW` and the [ADR-0087] mount are both configured, but it is advertised on its own terms (D8), never as a consequence of another token.
- Feature token: `llm-connector` (Specification Required registry addition)
- Capability-interfaces registry: `rest-act:plugin/egress` row re-dispositioned (D1); `rest-act:plugin/llm` added
- Registry: `spec/registries/llm-providers.md` (Specification Required; D3), the versioned `provider` values, `anthropic-messages/v1` first
- Wire contract: `wit/llm.wit` (the interface and three `-llm` worlds)

**Specification status.** The reference host (`host/src/llm.rs`, `host/src/budget.rs`) and the
registries implement this ADR. The Internet-Draft has no `llm` or typed-connector text yet, and the
x-restact schema's `networkAccess` description and world enum have not been amended (D1, D8). The
host reports a verb granted `llm` under its base world name (for example `plugin`) with
`networkAccess: "outbound"`; it never reports an `-llm` world. Those spec changes are separate
approved work, not something this record performs.

## Context

**The standing gap.** A verb cannot reach outside the system. `world.wit` says so on purpose
("intentionally NO wasi:filesystem and NO wasi:sockets in either world"), the upload allowlist
enforces it (`ALLOWED_IMPORT_PREFIXES` in `host/src/wasm_exec/types.rs`), discovery's `networkAccess`
was always `none`, and the capability-interfaces registry has carried `rest-act:plugin/egress`
("Allow-listed outbound HTTP") as **reserved** since v1. [ADR-0051] tried to fill the gap with a
generic broker and was **rejected** for importing a provider namespace outside the object tree, a
second authorization kernel, and a refusal of the layered-WIT door that `concepts.md` §6 provides
for exactly this. It left four salvage items for "any future per-ability gated interface": the SSRF
list, safe/effectful purity classes, the Tier-0/1/2 metering ladder, and destination-affinity secret
injection. [ADR-0094] consumed the first and fourth. This ADR consumes the second and third, and
answers the framing question ADR-0051's rejection left open: *what shape does "individually gated
interfaces under the existing door, with authority in `$policy` terms" actually take?*

**Why the first interface is `llm`, not `http`.** Verbs need **bounded, synchronous model
completions** inside an action (summarize these rows, classify this text, draft a reply) without an
agent loop, without the model credential existing anywhere a verb or a client can read it, and with
every token spent landing on the **same spend plane** as the embedder's own agent turns. A raw
`http` interface satisfies none of that by itself: it hands the verb a free-form request surface
whose safety depends entirely on surrounding policy, puts protocol parsing (and therefore cost
accounting) in the guest, and makes "is this call safe or effectful" an author claim the host cannot
check. A *typed* interface inverts every one of those: the host owns the wire protocol, knows the
operation's purity by construction, extracts provider-reported usage itself (Tier 2), and splices
the credential ([ADR-0094] D4) without the verb ever naming a header. `llm` has the clearest cost
model; it is also the one whose wrong shape would be most expensive, which is why it is specified
minimally.

**Requirements this design honors:** no agent loop in a verb; typed-connectors-only egress (no raw
HTTP from verbs, now or later under this framework); no model credential in host configuration (the
credential is a governed [ADR-0087] secret, spliced host-side); one spend plane (verb-tier inference
ledgers where agent-tier inference ledgers); stdio-MCP connectors deferred (no plaintext held by any
process outside the host in v1; every credentialed path is host-side).

## Decision

### D1 — `rest-act:plugin/egress` is a framework, not an interface

The reserved registry row is **re-dispositioned**: no WIT interface named `egress` will ship, and
"allow-listed outbound HTTP" as a verb-callable primitive is **withdrawn** as a planned authority.
The row names the **typed-connector framework**: a family of individually gated WIT interfaces, one
per *kind of outside thing* (`llm` first; `mail`, `webhook`, `search`, each its own ADR), every one
of which:

1. is a separate interface in the frozen `rest-act:plugin@0.1.0` package (the `object`/`event`/
   `identity` additive idiom: `world.wit` byte-unchanged, new `plugin-*-llm` worlds include it);
2. is **gated** like `compose`/`object`/`event`: linked only for a world that imports it, granted at
   deploy (`granted_llm` beside `granted_compose`/`granted_data`/`granted_event`), attenuated down a
   composition tree (a callee never holds a typed interface its caller's frame lacks);
3. names a **connector object** ([ADR-0094] D1) on every call, and the host evaluates `read` in that
   connector's **own explicit `$policy`** under the runs-as-caller principal as the use-grant
   ([ADR-0094] D1's born-explicit rules and D3; an inherited anchor tier never satisfies it):
   authority in `$policy` terms, never a grant band, never a provider namespace;
4. is executed **by the host**: the host owns the wire protocol, performs the call through the
   [ADR-0094] machinery (allowlist, DNS verification, pin, TLS, no-redirect, bounds, scrub, audit),
   and returns a typed result. The guest never sees a socket, a raw request, or a raw response;
5. carries a declared **purity** per operation (D4) and a **metering tier** (D5), both host-known;
6. takes its **own feature token**, because a component importing it cannot link on a host that
   lacks it (the registry's `object-cas`/`verb-object-query` rule).

A raw `http` interface is **not** a future member. A request whose method, path, headers and body
are all guest-chosen has no type for the host to reason about, the exact surface ADR-0051 could only
gate with a parallel policy language. An outside thing that needs free-form HTTP gets a typed
interface that names the *operation* (for example a `webhook.post` with a fixed content type and no
caller-chosen headers), or it stays outside the verb tier. This is a contract, not a deferral.

The registry row for `rest-act:plugin/egress` carries this disposition. The schema's `networkAccess`
enum description for `outbound` still reads "allow-listed outbound HTTP only"; amending it to
"mediated, typed, allow-listed outbound through connector objects only" (the value's name stays, per
the registry's permanence rule) is part of the pending schema change.

**Amendment (Chris, 2026-11-10): D1 is the chosen shape.** Typed interfaces per kind of outside thing,
`webhook.post` first, are the way a verb reaches an outside service. The general `outbound` interface
that the open ADR-0104 proposal describes is not the chosen shape. The rule that verbs have no raw HTTP
holds at release; the `webhook` interface is implemented after the release, behind its own feature token.

### D2 — The connector record, extended

[ADR-0094] D1's members (`destination`, `secretRefs`, `pathPrefixes`, `limits`; the reference host
honors only `pathPrefixes[0]` as a fixed prefix and does not read `limits`, per the limits note in D3; a `pathPrefixes` that is not a non-empty JSON array of strings is `egress-connector-invalid`, restactd#832) and its three birth
rules (own explicit `$policy`; the use-grant is that policy's `read` list; `write`/`delete` are
owner-only, so a write grant can never move the credential's slots or paths) are reused verbatim. A
typed connector **MUST NOT carry `splice`**: the typed interface's registry row names the
credential's slot (D3), so there is no owner-written template and nothing a caller could collide
with; [ADR-0094] D1 refuses `splice` on a typed connector (`egress-connector-invalid`). A connector
used through a typed interface additionally carries (string values; JSON-encoded where structured):

| Member | Required | Meaning |
|---|---|---|
| `kind` | yes | The typed interface this connector serves: `"llm"` in v1. A call through `llm` naming a connector of another kind is refused (`connector-kind-mismatch`). |
| `provider` | yes for `llm` | A **registered, versioned** wire-protocol identifier from the LLM Providers registry (D3): `"anthropic-messages/v1"` in v1. The value is a registry reference, never an ADR-local enum; an unregistered or unversioned value is `egress-connector-invalid`. |
| `purity` | no | `"safe"` or `"effectful"`; **absent is `"effectful"`**. An author declaration the host *narrows*, never widens: an operation the host knows to be effectful (D4) is effectful whatever the member says. |
| `meterTier` | no | `"0"`, `"1"` or `"2"` (D5); absent is `"0"`. |
| `budget` | yes for `llm` | The object path of a **budget root** (D6) whose `<b>/state` has the same effective `$owner` as the connector object itself. |
| `models` | no | JSON-encoded `{"default": "<id>", "allowed": ["<id>", …]}`. A request naming a model not in `allowed` (when present) is refused; a request naming none uses `default`; no `default` and no request model is refused. A `models` that is not a JSON object, a non-string `default`, an `allowed` that is not an array, or a non-string `allowed` entry is `egress-connector-invalid` (restactd#832). |
| `pricing` | no | JSON-encoded per-million-token USD micros `{"inputPerMTok", "outputPerMTok", "cacheReadPerMTok"}`: the owner's statement of the counterparty's price list, used for Tier-2 reconciliation (D5). The host never knows true billing; every usd figure it records is a **vendor estimate** and is labeled so. |
| `estimateUsdMicrosPerCall` | yes when `meterTier` ≥ `"1"` | The conservative per-call reservation (D5/D6). |

Absent means that the member has no value: the record does not store it, and no inherited value or declared default applies to it. A call is refused before anything is reserved, `egress-connector-invalid` for a connector and `budget-unconfigured` for a budget, when a member the host needs has a value the host may not read, whether the record stores it, an ancestor holds it or it is the declared default. The host never passes over such a value for a farther one or for the default. The answer does not name the member.

**Budget binding is by owner equality** (amendment item 1). Both records carry their own `$policy` (D1 rule 1
and D6's `budget-ungoverned` rule), so the effective `$owner` of each is its own stored `$owner`
([ADR-0062] resolution step 1), and the check is a **string equality on the two stored `$owner`
values**. A connector with no `budget`, or whose budget `state` resolves to a different owner,
cannot be used for `llm` (`budget-unconfigured`). The rule is not a same-governing-anchor
comparison: a budget root that is itself a marked anchor has no anchor above it in that sense, so
an anchor comparison would refuse a connector under a workspace anchor plus a budget at a marked
root beneath it even though one principal owns both. Ownership equality is the property the rule
protects (nobody bills a stranger's ceiling), it is decidable on the two records the host already
reads, and it admits both layouts. `state` must still carry its own `$policy` with `write`/`delete`
owner-only (`budget-ungoverned`), and the host never creates it.

The `llm` credential is **`secretRefs[0]`**, and there MUST be exactly one entry for an `llm`
connector: the host splices it into the authentication slot the provider's registry row names
(`x-api-key` for `anthropic-messages/v1`). The verb never names a header and never sees a
placeholder; the [ADR-0094] D7 invariant holds with nothing on the guest's side to scrub. Every
[ADR-0094] D3/D4 rule still applies: the runs-as-caller principal must hold `read` in the
connector's own policy **and** on `secretRefs[0]`, the reference must be mount-resident, and the
binding is **two-sided** (the reference's own `connectors` member must name this connector).

### D3 — The `llm` interface, minimally

One operation: a single, bounded, non-streaming completion, `complete(completion-request) ->
result<completion, invocation-error>`, defined in `wit/llm.wit`. The request names the connector by
path and carries `system`, `messages` (role `user` or `assistant`, string `content`), an optional
`model` (must be in the connector's `models.allowed` if present), `max-output-tokens` (clamped to the
host ceiling, never raised past it) and `temperature`. The result carries the assistant `text`, `dropped-content` (true when the host left a
non-text block of the provider's response out of `text`; not a refusal), a protocol-normalized `stop-reason` (`end` | `max-tokens` | `stop-sequence` | `other`), the `model` the
counterparty reports having used, and `usage` (token counts, an optional vendor-estimated
`estimated-usd-micros`, and the `meter-tier` that produced it). Every refusal is a structured
`invocation-error` with a stable code (D8), never a trap, so a verb can degrade.

Normative limits, each a host ceiling. [ADR-0094]'s connector `limits` may only lower them, but the
reference host does not yet read a typed connector's `limits`, so every call runs at the host ceiling
(conservative, never permissive; a known gap). Its constants are in `host/src/llm.rs`:

- `messages` length ≤ 64; total serialized request bytes ≤ 64 KiB (the `llm` cap, its own constant,
  distinct from [ADR-0094]'s `RESTACT_EGRESS_MAX_REQUEST_BYTES`). A verb cannot ship a table through
  a prompt; it windows, as [ADR-0071] taught it to.
- `max-output-tokens` clamped to 4096; absent uses the connector's or host's default.
- **Calls per invocation tree** ≤ 4, counted across the whole composition tree under the one shared
  per-request budget (draft §Composition). A tree is not an agent loop, and the cap is what makes
  that a host fact rather than an author promise. It is a host constant, not an environment or
  connector knob, so an operator cannot turn a bounded tree into a loop.
- Wall time per call ≤ `RESTACT_EGRESS_MAX_WALL_MS`; the call holds an egress inflight slot.
- **Text only.** No images, documents, tool definitions, tool results, structured-output schemas,
  streaming, or multi-turn continuation handles. Each of those is a later additive method or a new
  interface, never an overload of `complete`.

**Providers are a registry, not an enum.** Vendor wire formats change under a fixed marketing name,
and the feature-token registry's permanence rule must not bind an unversioned commercial shape into
the standard. The **LLM Providers registry** (`spec/registries/llm-providers.md`, Specification
Required, the `source-languages.md` precedent) holds `<provider-family>/v<n>` rows, each pinning:
the request and response wire shape (with the vendor's own API-version marker fixed in the row), the
request path under the connector's destination, the authentication slot the credential splices into,
the usage-block field mapping for Tier 2, and the `stop-reason` normalization. A host implements a
row as a fixed adapter: request serialization, response parsing, usage extraction, and the
counterparty's own error body mapped to `llm-upstream-error` with its status and a **bounded,
scrubbed** excerpt. A new row, or a new `/v<n>` of an existing family, is a registry pull request
carrying the pinned wire-shape citation and the four mappings, never an ADR and never an edit to an
existing row (a changed wire shape is a new version; the old identifier stays registered and a host
MAY retire its adapter, refusing connectors that name it with `llm-provider-unsupported`). v1
registers exactly **`anthropic-messages/v1`**; the OpenAI chat-completions shape is the expected
second registration.

**The js-runner binding** is `llm.complete({connector, system, messages, model, maxOutputTokens,
temperature})` returning `{text, droppedContent, stopReason, model, usage}`; a refusal throws with `.message`
carrying the stable code prefix, exactly as `obj.setAtIf`'s `precondition-failed` does. The py-runner binds the same call as `llm.complete(request)` over a dict with the snake_case members, returning a frozen result with `.text`, `.dropped_content`, `.stop_reason`, `.model` and `.usage`. The
completion `text` is **opaque untrusted data** to the verb and to everything downstream: the host
never interprets, parses or executes it, and a verb that renders it does so under the same
presentation-catalog rules as any other string. The host stamps no provenance on a write that
carries completion text, publishes nothing distinguishing about it, and cannot tell a later reader
where the bytes came from (amendment item 5). Provenance and taint on the embedder's side of the boundary are
the embedder's.

### D4 — Purity: the C2 rule extended to a new surface (ADR-0051 salvage 2)

The draft's C2 rule (a `function` attempts no side effect; `403 forbidden-side-effect`; deploy
rejects a `function` whose declared set includes one) applies to typed connectors exactly as it
applies to `object.set` and `event.publish`:

1. **`llm.complete` is effectful by construction**: it spends money, is non-deterministic, and
   leaves the prompt with a counterparty. A `function` frame calling it receives
   `forbidden-side-effect` (403, runtime); deploy rejects (`400`) a `function` whose world imports
   `llm`. The connector's `purity` member cannot make it safe.
2. **The `purity` member exists for future typed interfaces** whose operations *can* be safe (a typed
   read-only lookup), and for an embedder's agent-plane executor ("absent is effectful,
   approval-held by default"). The host's rule is the narrowing one: `effective = host_known_purity
   ∧ declared_purity`, and only a `safe` effective operation is callable from a `function`.
3. An effectful typed call is an **external effect outside the atomic write set** ([ADR-0046]): like
   a foreign `set-at` that has already committed, a completion that has been sent cannot be un-sent
   by a later trap or refusal in the same invocation. The verb's object writes roll back; the spend
   does not, and the ledger row (D6) records it regardless.

**The deploy-time refusal is a wasm-component-only mechanism** (amendment item 9). The 400 half applies only
to a **wasm-component module**, whose declared import set is a per-verb fact the deploy check
(`validate_function_llm_purity`) can read. A **source-language (script) verb** compiles against a
shared runner world: one binary's import set serves every verb of that language, so there is no
per-verb signal to gate on, and applying the declared-import test would refuse every function-kind
verb of that language whether or not it ever calls `llm.complete`. For a script `function`/`view`
verb the **403 runtime half is the sole producer**, with the same code the wasm path would also
produce. What a caller observes does not differ by verb origin; only whether it can additionally be
caught at deploy. The upload-time `disallowed-import` gate (D8) is the other deploy-time check and
likewise covers wasm components only.

### D5 — The metering ladder (ADR-0051 salvage 3), normatively

| Tier | Source | What it bounds |
|---|---|---|
| **0** | Host-observed, always: calls, request/response bytes, wall time (the [ADR-0094] D6 quota dimensions) | **Safety**: call-count and byte ceilings in the budget (D6) and the principal's windowed quota; never degrades, needs no counterparty cooperation |
| **1** | Operator/owner cost weight: `estimateUsdMicrosPerCall` on the connector | **Spending cap before dispatch**: the reservation (D6), the draft §Security Considerations' "spending caps applied before dispatch to any metered back end" |
| **2** | Counterparty-reported usage (the protocol response's usage block) × the connector's `pricing` | **Accounting accuracy**: the reconciled figure overrides the Tier-1 estimate; still a vendor estimate, labeled so |

The load-bearing split: **bounds never depend on cooperation; only accuracy does.** A connector at
tier 0 is fully bounded (calls, bytes, time) and never records a usd figure; at tier 1 it reserves a
conservative estimate and reconciles to the same number; at tier 2 it reconciles to the
counterparty's count. **Reserve-then-reconcile** is mandatory at tiers 1 and 2: the estimate is
debited *before* the request is sent and the true figure replaces it *after*, so the next call is
gated on what was actually spent, and a crash between the two leaves a conservative reservation,
never an unrecorded spend.

### D6 — The budget spend plane: one shape, two writers

A connector's `budget` names a root path `<b>`. The host reads and writes exactly two things under
it, both ordinary governed objects under the founding grammar: `<b>/state` (the CAS'd aggregate) and
`<b>/ledger/<seq>` (rows). The reference implementation is `host/src/budget.rs`; code comments cite
the rules below as "amendment item N" (items 1-9, marked where they appear) and "amendment §8"
(the envelope and settlement rules; "§8 step N" and "§8 item N" both name the settlement steps).

**One shape, adopted by the embedder.** There is **one** `state` shape and **one** row shape, the
ones below: usd micros as decimal-integer strings, the `totals` envelope, `subCeilings`, and rows at
the pre-increment sequence (amendment item 2). An embedder that already keeps a ledger of another shape
(other member names, other units, another row-key discipline) **migrates to this shape** as the act
of adopting the feature. "One spend plane" is a post-migration property, not an automatic
consequence of turning the token on. The only latitude over the shape is that **the host places no
meaning on `kind` values it did not write**; member names, units, the period discipline and the
sequence discipline are host-read and not embedder-variable. One root with per-principal
`subCeilings` is the anticipated layout, but the host neither knows nor enforces a budget's position
in the tree (amendment item 7).

#### `<b>/state` and the `totals` envelope (§8)

`<b>/state` is pre-created by the embedder (the host never creates it; absent is
`budget-unconfigured`). It has two kinds of member, and the placement rule is the whole design: a
member that changes when **money is spent** lives inside `totals`; a member that changes when the
**owner decides** stays top-level under the owner's own `write:["owner"]`. The accrual members live
in one JSON-encoded property because the embedder's only atomic primitive is a per-property
compare-and-swap (`set-at-if`, feature `object-cas`): separate `set-at-if` writes of spend, calls
and per-subject totals are not atomic for a verb-tier writer, and a lost CAS mid-sequence re-enters
the retry loop with an earlier write already committed and double-counts a charge. The host loses
nothing by writing one property instead of several, and "one shape, two writers" means the shape
must be atomically writable by the *weaker* writer.

Top-level members (owner-written through the ordinary data plane; **never** written by the host):

| Member | Meaning |
|---|---|
| `ceilingUsdMicros` | The period's hard usd ceiling for the whole root (vendor-estimate units). |
| `ceilingCalls` | The period's hard call ceiling (Tier 0; bounds a tier-0 connector). |
| `periodSeconds` | The period length, seconds. |
| `subCeilings` | JSON-encoded `{"<principal>": {"ceilingUsdMicros": "<n>"}, …}`. Each entry is an object so a per-principal member can be added later without re-shaping the map. A principal absent from the map is bounded by the root ceiling only. |
| `totals` | JSON-encoded, the **accrual envelope**, the one member the host writes. |

Absent means that the member has no value: the record does not store it, and no inherited value or declared default applies to it. A call is refused before anything is reserved, `egress-connector-invalid` for a connector and `budget-unconfigured` for a budget, when a member the host needs has a value the host may not read, whether the record stores it, an ancestor holds it or it is the declared default. The host never passes over such a value for a farther one or for the default. The answer does not name the member.

An absent `ceilingUsdMicros`, `ceilingCalls`, `periodSeconds` or `subCeilings` means no such bound. A
present one that is not a decimal-integer string (for `subCeilings`: not a string holding a JSON object,
or the caller's entry not an object or its `ceilingUsdMicros` not a decimal-integer string) refuses the
call at any tier with `budget-unconfigured` before anything is reserved; it never reads as "no ceiling"
(restactd#882).

A top-level member this list does not name is neither read nor written by the host. A `state`
carrying any of `periodStart`, `spentUsdMicros`, `calls` or `bySubject` **at the top level** (the
pre-envelope spelling) is refused `budget-unconfigured` with the member named, never read past. A
stale top-level `nextLedgerSeq` is ignored by every writer.

Inside `totals` (a JSON object; each value a decimal-integer string unless noted):

| Sub-member | Written by | Meaning |
|---|---|---|
| `periodStart` | any writer, at rollover only | **Epoch milliseconds**, decimal-integer string. Every member on this plane is integer arithmetic in a verb with no date parser. |
| `spentUsdMicros`, `calls` | host (reconcile / fold), embedder (its own kinds) | The root running totals. |
| `reservedUsdMicros` | host only | The root's open reservations. The embedder never reserves on this plane; its own kinds charge on settle. Every writer's own admission formula MUST compare against `spentUsdMicros + reservedUsdMicros` (plus this call's estimate), never `spentUsdMicros` alone, since a live host reservation is real, uncommitted headroom. |
| `lastPeriodSpentUsdMicros` | any writer, at rollover only | The previous period's spend. |
| `bySubject` | host and embedder | An object (not a nested JSON string): `{"<principal>": {"spentUsdMicros", "reservedUsdMicros", "calls"}}`. Entries are created at zero when first touched; `reservedUsdMicros` is host-written only. |
| `nextLedgerSeq` | any writer that appends a row | The pre-increment sequence, **inside the envelope**, so the row key and the totals bump are one CAS for both writers. |
| `openReservations` | host only | `{"<seq>": {"principal", "usdMicros", "reservedAt"}}`: the host's own in-flight reservations, keyed by their row's sequence. It makes the expiry fold implementable without a ledger scan (O(rows) at the moment a runaway caller produces them fastest) and survives the crash the fold exists for. |
| `foldedReservations` | host only | `{"<seq>": {"estimate", "banked", "foldedAt"}}`: a reservation the fold has moved out of `openReservations`. `estimate` is the originally held figure (audit only); `banked` is what the fold actually moved into `spentUsdMicros` (the row's own settled figure when the row was already terminal, else the estimate). Reconcile and release correct against `banked`, never `estimate`, since the fold already resolved `reservedUsdMicros`. Entries are pruned once older than the fold horizon past `foldedAt`, inside the next totals write of any kind. |

An absent accrual sub-member reads as zero (or empty). A present one of the wrong shape (a decimal
member that is not a decimal-integer string, a `bySubject`/`openReservations`/`foldedReservations` that
is not an object, any entry in them that is not an object or whose decimal members are malformed, an
`openReservations` entry whose `principal` is missing or not a string, or a reservation key that is not a canonical
decimal-integer string), or a missing or unusable `periodStart` or `nextLedgerSeq`, makes the whole envelope
`budget-unconfigured` for reserve, fold, reconcile and release alike; the host then
writes nothing, so it never overwrites the embedder's figures with a value it could not read
(restactd#886).

**Every writer carries through what it does not own.** A writer that rewrites `totals` reads the
envelope, changes only the sub-members it is entitled to, and writes back **every other sub-member,
and every other key inside a `bySubject` entry, verbatim.** A writer that rebuilds the envelope from
a fixed key list erases the other writer's members (a host reservation erased by an embedder charge
is an over-admit; an embedder-private sub-member erased by the host is silent data loss), so this is
a MUST for both. Compact JSON, any key order; the property's stored string is what `set-at-if`
compares, so no canonicalisation is required.

**Confinement by enumeration.** The host's budget writes are the `totals` member of `<b>/state` and
`<b>/ledger/<seq>` rows, nothing else. Inside `totals` the host writes only `periodStart`,
`spentUsdMicros`, `reservedUsdMicros`, `calls`, `lastPeriodSpentUsdMicros`,
`bySubject[*].{spentUsdMicros, reservedUsdMicros, calls}`, `nextLedgerSeq`, `openReservations` and
`foldedReservations`, and carries everything else through. The host never writes `ceilingUsdMicros`,
`ceilingCalls`, `subCeilings`, `periodSeconds`, any other top-level member, or any `$`-member; a
host that did would be non-conformant. Those change only through the ordinary data plane under the
owner's own `$policy`. The calling principal needs no write authority on the budget at all: its
authority is `read` on the connector; the budget is the owner's instrument, not the caller's.

#### Rows

`<b>/ledger/<seq>` rows are host-written for verb-tier calls. Every row on this plane, host- or
embedder-written, carries `kind`, `principal` (the billed subject), `usdMicros`, `calls`, `estimate`,
`reservedAt`, and optionally `connector`; `cacheState` is `warm|cold|unknown` wherever present. A
host row (`kind: "verb-llm"`) also carries `verb`, `meterTier` and, at tier 2, the token counts.
`reservedAt`, `foldedAt`, `reconciledAt` and `releasedAt` are **epoch-ms decimal-integer strings**.
Kind-specific members are otherwise free on both sides. The row key is the bare pre-increment
sequence, read from `totals.nextLedgerSeq` in the same CAS that bumps it.

Rows are born with `$owner` = `<b>/state`'s `$owner` and an explicit `$policy` of `{read: <state's
effective read matchers at birth>, write: ["owner"], delete: ["owner"]}` stamped into the creating
write (the [ADR-0087] R4/D6 birth idiom, so [ADR-0085]'s gate admits them by self-anchoring under any
anchor). Whoever may read the aggregate may read its rows; nobody but the owner edits history. A row
keeps the read list it was born with, so a later change to `state`'s `$policy` does not
retroactively re-govern existing rows.

A row's lifecycle: born (open); open becomes **folded**, **reconciled** or **released**; folded
becomes reconciled or released, or is pruned from the envelope. A row is **terminal** once it
carries `reconciledAt` (the one real reconcile) or `released`/`releasedAt` (the pre-send
compensating write, never billed), never both, and is **never rewritten again** by reconcile, fold
or release. `folded`/`foldedAt` alone do not make a row terminal and may coexist with either
terminal stamp (the fold stamp is carried through as a UI hint). A folded row whose reconcile never
arrives stays folded forever, by design: that is the ordinary case for a runaway or abandoned call.

#### Write authority: the owner's, with no bypass

`<b>/state` MUST carry its own `$policy` with `write: ["owner"]` and `delete: ["owner"]`; the host
refuses to use a budget whose state is writable by anyone else (`budget-ungoverned`), because
otherwise a caller with `write` could raise `ceilingUsdMicros` and the ceiling would not be one. The
host's own reserve/reconcile writes pass through **the same policy gate as any data-plane write**,
evaluated **as `state`'s `$owner`**: the [ADR-0044] setuid idiom applied to exactly this write, an
authority switch for a named, host-implemented operation, not a host-asserted system actor that
skips `policy.rs`.

#### Host-enforced settlement (verb-tier calls through any typed interface)

Reserve, reconcile, fold and release are each **one conditional merge of the single property
`totals`** into `<b>/state` (`object_put` with `If-Match` bound to the validator of the
representation the host just read, as `state`'s `$owner`, under the object write lock, [ADR-0061]),
plus the creation or update of one `<b>/ledger/<seq>` row. A `412` re-reads and retries from the top.

1. **Reserve** (§8 item 1; the fold horizon's rationale is written once, at step 4). Read `state` as the owner; refuse `budget-unconfigured` if `totals` is
   absent, not a JSON object, or lacks a usable `periodStart` or `nextLedgerSeq` (never defaulted: a
   defaulted `periodStart` invents a period and a defaulted sequence renumbers a ledger), or if a
   ceiling member is present but malformed (above), at every tier, or if the rollover arithmetic on
   `periodSeconds` and `periodStart` overflows. Prune
   `foldedReservations`, **fold** expired reservations (below), and **roll** the period if due. Then
   two **independent** comparisons, either of which refuses `budget-exhausted` (429) naming the
   binding one. *Root*: `calls + 1 > ceilingCalls`, or at tier ≥ 1 `spent + reserved + estimate >
   ceilingUsdMicros`. *Subject* (only when `subCeilings[principal]` exists): at tier ≥ 1
   `bySubject[principal].spent + .reserved + estimate > subCeilings[principal].ceilingUsdMicros`.
   Else `reservedUsdMicros += estimate`, `calls += 1`, the same two fields on `bySubject[principal]`,
   `seq := nextLedgerSeq`, `nextLedgerSeq += 1`, `openReservations[seq] := {principal, estimate,
   now}`; write `totals`; then write the row at `<b>/ledger/<seq>` with `reconciledAt` absent. One
   CAS, one row, before any I/O. A row write the policy gate refuses (the embedder governed the
   ledger so the owner cannot create rows there) is `budget-ungoverned`, and the host **releases the
   reservation with a compensating conditional write before refusing**, so a misgoverned ledger
   cannot leak headroom. A reserve that cannot win its CAS within the call's wall budget is
   `unavailable` ([ADR-0094] D9, [ADR-0150](0150-host-error-codes-registered-or-mapped.md)): under the object write lock the two writers serialize, so this is
   starvation, not a new failure class.
2. **Perform** (§8 item 2) the call ([ADR-0094] D5/D6/D7 machinery; the D3 adapter).
3. **Reconcile** (§8 item 3). Before touching totals, read the row; if it is already terminal, return
   with no CAS at all (this makes a released call's spend never re-examined, and closes two crash
   interleavings that would otherwise over-bill). Otherwise one CAS on `totals`, idempotent by the
   state that CAS itself commits, never by the row (which may be absent or whose write may fail),
   pruning `foldedReservations` first and deciding one of three arms from the same read:
   (1) `openReservations[seq]` present, the normal path: `reservedUsdMicros -= estimate` (saturating
   at zero), `spentUsdMicros += actual` (tier 2: usage × `pricing`, rounded **up** to the micro;
   tier 1 or a tier-2 response with no usage block: the estimate; tier 0: zero), the same on
   `bySubject[principal]`, remove the entry; (2) absent but `foldedReservations[seq]` present: a fold
   already banked `banked` as a placeholder, so apply only the `actual − banked` correction
   (saturating, root and subject) and remove the entry; (3) neither (already reconciled, already
   released, or the folded entry aged past its prune horizon): a no-op on totals. In arm 3 the row's
   own audit completion still lands in full; the totals keep the fold's placeholder, so ledger and
   totals then disagree by `banked − actual`, estimate-bounded, never money invented or destroyed.
   Then, whichever arm ran, write the row once (`usdMicros`; `estimate` `"false"` only for a tier-2
   response with a usage block, `"true"` for every other outcome including a failed call; tokens;
   `cacheState`; `reconciledAt := now`). An upstream failure after the send with no usage block
   reconciles at the estimate: conservative, never zero. A folded row is not final: exactly one
   later reconcile overwrites its banked estimate with the real usage.
4. **Fold** (§8 item 4; inside any reserve, before its own deltas). A reservation whose
   `reservedAt + 3 × RESTACT_EGRESS_MAX_WALL_MS ≤ now` is expired (a crash between steps 1 and 3).
   The 3× fold horizon is the send wall, plus reconcile's own CAS wall, plus one full wall of margin;
   a shorter horizon lets a concurrent fold and a landing reconcile double-bill the same call. For
   each expired entry, consult its row: if already terminal, bank the row's own real figure as spent
   (so a self-healed released row settled at `0` is not double-billed against the estimate it once
   held), else bank the held estimate. Either way `reservedUsdMicros -=` the originally held
   estimate, `spentUsdMicros += <banked>`, the same on `bySubject[principal]`, remove the entry from
   `openReservations`, and record `foldedReservations[seq] := {estimate, banked, foldedAt}`. A
   non-terminal row is stamped `folded:"true"`, `foldedAt := now`, `estimate:"true"` (the fold never
   sets `reconciledAt`); a terminal row is not rewritten; a missing row leaves a ledger hole readers
   already tolerate. Fold never touches `calls`. Conservative by construction; the embedder's UI may
   show a folded row as such.
5. **Release** (§8 item 5): the compensating path for a failure strictly *after* reserve opens a
   reservation but strictly *before* the first byte of the request leaves the socket (for example
   secret resolution failing). The call never happened as far as the counterparty is concerned, so
   it is released, not billed. The row is written terminal **first** (`usdMicros:"0"`, `calls:"0"`,
   `estimate:"true"`, `released:"true"`, `releasedAt := now`); row-first is deliberate, because the
   other order can strand a row non-terminal forever if the row write then fails after the totals
   write already removed the entry the fold would revisit. Then the same three arms as reconcile:
   (1) `openReservations[seq]` present: the exact inverse of reserve's deltas (`reservedUsdMicros -=
   estimate`, `calls -= 1`, the same on `bySubject[principal]`, remove the entry); (2) absent but
   `foldedReservations[seq]` present: `spentUsdMicros -= banked` and `calls -= 1` on root and
   subject, `reservedUsdMicros` untouched (the fold resolved it), remove the entry; (3) neither: a
   no-op. `spentUsdMicros` is never touched by arm 1.
6. **`calls` semantics.** Reserve increments `calls` (root and subject); fold and reconcile never
   touch it; release always decrements it and stamps the row `calls:"0"`. Within one accrual
   period `calls` is therefore exactly the count of calls not released. Across a rollover this
   skews: rollover zeroes `calls`, so a release of a call reserved in a previous period decrements
   the current period's counter. This is a bounded, saturating skew (no call invented or
   destroyed); the fold horizon does not bound it.
7. **Cross-period skew of corrections.** A reconcile or release arm-2 correction applies to
   `spentUsdMicros` as read when that CAS runs. If a rollover landed in between, the correction
   lands against the current period (saturating), not the period the placeholder was banked into.
   It is bounded by construction: the fold horizon caps how late a correction can arrive, so the
   drift is at most one rollover's worth between two adjacent periods' reported figures.
8. The **billed principal is the real caller** (D6.5): under `runs_as=owner` ([ADR-0044] rule 4) the
   connector `read` is evaluated for the switched frame, but `principal` on the row and the
   sub-ceiling consulted are the real caller's, exactly as quota already works. Because the
   use-grant is evaluated for the switched frame, an elevated verb that imports `llm` spends the
   *owner's* connector on behalf of **every principal its own `execute` list admits**: that list,
   not the connector's `read` list, is the effective spend policy for calls through it (amendment item 4). An
   embedder deploys such verbs with an `execute` narrowed to exactly the principals it means to hand
   the credential to, and re-reads the list before adding an `llm` import to an existing elevated
   verb. Host behavior is the [ADR-0044] idiom working as designed.

   *Amended by ADR-0174: the per-caller keys in the budget object are the subject the budget's owner reads, not the real caller's label.*

#### Rollover (amendment item 3)

Rollover is a property of the object, so **every writer applies it**: the host on a reserve, and the
embedder on any of its own CAS'd writes to `<b>/state`. Any writer that observes `now ≥ periodStart +
periodSeconds × 1000` MUST, in the same CAS and before its own deltas, apply: `lastPeriodSpentUsdMicros :=
spentUsdMicros`; `spentUsdMicros := "0"`; `calls := "0"`; every `bySubject[*].spentUsdMicros` and
`.calls := "0"`; and

`periodStart := periodStart + ⌊(now − periodStart) / (periodSeconds × 1000)⌋ × periodSeconds × 1000`

that is, the start of the period **containing** `now`, on the grid the owner set, **not** `now`
itself: a window that restarts at the first write after expiry lengthens every quiet period by the
gap, so a daily ceiling would stop being daily. `reservedUsdMicros`, every
`bySubject[*].reservedUsdMicros`, `nextLedgerSeq` and `openReservations` are **carried** (an
in-flight reservation still reconciles into the new period; a sequence never restarts).
`periodSeconds` stays top-level and owner-written for both writers, so an accrual CAS can never move
the window. Rollover is lazy (applied by a writer that finds the period expired), not scheduled: it
needs no timer and is idempotent. Spend merged into a root late in a period is forgiven at the next
boundary.

#### Embedder-enforced, and what the host does not do

The embedder's own spend kinds (its agent turns, its credential-free connector calls, its MCP tool
calls) ledger into the **same** `<b>/state` and `<b>/ledger/<seq>` through the ordinary data plane
**as the budget's owner** (the only principal `state`'s `$policy` admits): a conditional `PUT` with
`If-Match` (`atomic-conditional`) or a verb-tier `set-at-if` (`object-cas`) on `state` that updates
the root totals, the subject's `bySubject` entry and `nextLedgerSeq` in one write, and a `PUT` of a
row at the **pre-increment** `nextLedgerSeq`. The host's reserve/reconcile takes the object write
lock, so a concurrent embedder `If-Match` writer sees `412` and retries: the two writers are
serialized by the founding mechanism. That is the whole of "one spend plane": one object shape, one
ceiling, one period, one ledger, two writers, no host knowledge of the embedder's kinds and no
embedder knowledge of the host's internals.

The host does **not**: create `state`; prune the ledger (owner-only deletes, the embedder's job);
reconcile embedder rows; convert currencies; know real prices; or enforce a ceiling across multiple
budget roots (a cross-root ceiling has no governed home in v1, so it is out of scope).

### D7 — Execution locus: the server process, and only the server process

A credentialed call has **one execution locus**, the server process, which is [ADR-0094] D2.2's rule
restated from the verb tier's side: **an isolation worker never resolves a secret value.** Under the
default in-process executor the verb's frame already runs in the server process, and the host
performs the typed call there. Under `RESTACT_ISOLATION=process` ([ADR-0019]) the frame runs in a
worker, and the host **refuses** `llm.complete` in that worker with a named, structured error,
`typed-call-unavailable-under-isolation` (503-class; `invocation-error`, never a trap), before any
policy read, budget reserve or I/O. The worker never opens a secrets backend, never reads the
allowlist, and never holds a spliced value; [ADR-0087] D3's fatal boot interlocks stay in
`serve()`, server process only.

Why refuse rather than marshal: the worker-to-parent channel has no query kind for a call (a request frame on stdin, which stays open only for the artifact queries of [ADR-0180](0180-workers-hold-no-compile-cache-key.md), and a reply frame on stdout, in `process_exec.rs` and `frames.rs`), so a
running worker cannot ask the parent to perform a call and wait. The **stronger** design, in which
the parent performs the call and returns the bounded, scrubbed response over a bidirectional worker
channel, is the same prerequisite [ADR-0094] D2.2 names for `NativeCtx` access, and one such channel
would lift the refusal in both ADRs at once (tracked as restact#196). Until then, process isolation
advertises `llm-connector` like any other host (the interface links) and a call under isolation is a
refusal the verb can see and the audit records, never a weaker locus.

### D8 — Discovery, descriptor, and the error taxonomy

**Token `llm-connector`** is advertised on its **own** condition: the host implements the `llm`
interface **and** can splice a mediated credential (`RESTACT_EGRESS_ALLOW` configured and the
[ADR-0087] mount in service, the same two facts [ADR-0094] D8 keys on, stated here independently).
`mediated-egress` is a *necessary* condition for the credential, never a *sufficient* one for this
token: a host that offers the embedder surface but links no `llm` interface advertises
`mediated-egress` alone, and a host that links `llm` but registers no embedder route still
advertises `llm-connector`. One token names one independently observable behavior. A component
importing `llm` on a host without the token is refused at upload (`disallowed-import`, the
registry's standing rule; wasm components only, D4). The token's registry row is in
`spec/registries/feature-tokens.md` (status `provisional`).

**Descriptor.** A verb granted any typed-connector interface reports `networkAccess: "outbound"` in
its descriptor (see D1 for the pending schema description change).

**Codes** (beyond [ADR-0094] D9's, which all apply): `connector-kind-mismatch` (422),
`budget-unconfigured` (422), `budget-ungoverned` (403, `state` writable by a non-owner),
`budget-exhausted` (429; transient, back off; never retried by the host; names whether the root or
the subject ceiling bound), `llm-model-not-allowed` (403), `llm-provider-unsupported` (422),
`llm-request-too-large` (413), `llm-calls-exceeded` (429, the per-tree cap),
`typed-call-unavailable-under-isolation` (503), `llm-upstream-error` (502, bounded scrubbed
excerpt), `forbidden-side-effect` (403, the existing code). Every refusal is a structured
`invocation-error`, never a trap.

**Audit.** Each call emits the [ADR-0094] D9 record plus: connector kind, provider, model, meter
tier, token counts, the reconciled usd figure and its estimate flag. Never the prompt, never the
completion: the audit plane records that a call happened and what it cost, not what was said; the
ledger row is the durable accounting record and likewise carries no content.

**Amendment (Chris, 2026-11-03): script verbs on a host without `llm-connector`.**
A source-language verb deployed by `POST /v1/modules` while the host does not offer `llm-connector` is
not granted `llm`. This is the script counterpart of the upload gate, since the shared runner gives no
per-verb import signal. Its descriptor therefore lists no `llm` and reports `networkAccess: "none"`, and
its `llm.complete` is refused `forbidden` (not granted) rather than `unsupported-feature`. A
connector configured later grants `llm` only to a verb deployed again with `POST /v1/modules` (without
`llm=deny`), never silently; code and policy writes keep the stored grant. A wasm verb deployed with `llm`
keeps reporting it after a restart without the connector, and so does a script verb deployed while the
connector was present; both are refused at call time.

**Amendment (2026-11-09, [ADR-0150](0150-host-error-codes-registered-or-mapped.md)): the budget plane's faults.**
A budget-plane fault answers `internal` (500), or `unavailable` (503) when the store failed or the ledger is
contended, in place of `budget-internal-error`. An `llm.complete` that runs after egress was switched off answers
`501 unsupported-feature`, in place of `mediated-egress-unavailable`. `typed-call-unavailable-under-isolation`
answers `501`.

**Amendment (2026-12-04): a record holds the declared grants.**
A deployment record stores what the deployment declared, and the effective grant is that AND the code's imports (and, for `llm`, a kind other than `function`), so a code-only write or a rollback can raise an effective grant up to the declaration, including a wasm verb's `llm`, and a verify-gated verb whose new code adds an `llm` import is refused `400`.

**Amendment (2026-12-20): `completion` reports dropped content.**
The `completion` record gains `dropped-content: bool` after `text` (restact/restact#298, Connectors
draft §Model Completion). The host sets it when it left content of the provider's response out of
`text`: a non-text block, a text block whose text is not a string, or a `content` member that is not a
list. It is not a refusal; `stop-reason` normalization and metering are unchanged and no feature token
is added. A breaking WIT edit before the freeze: compiled verbs that import `llm` are rebuilt. D3's
runner bindings carry `droppedContent` (JavaScript) and `dropped_content` (Python).

## What is NOT asked

- **No raw HTTP from verbs**, not now and not as a future member of this framework (D1). A verb that
  needs a shape no typed interface offers has found the next typed interface to propose.
- **No agent loop in a verb.** One completion per call, a small per-tree cap, no tool definitions, no
  continuation handles. Agents live in the embedder's agent plane with its admission gate, rails and
  durable record.
- **No model credential in host configuration.** There is no `RESTACT_LLM_API_KEY`. The credential
  is a governed secret reference; a host with no secrets mount has no `llm`.
- **No streaming, images, documents, tools, embeddings, or structured output** (each an additive
  method or a sibling interface under its own token).
- **No `http`-typed interface.** D1 says what a future one must look like; nothing here specifies one.
- **No MCP connectors at the verb tier, and no stdio-MCP anywhere in v1.** An embedder's agent plane
  may reach remote MCP servers through its own executor; a credentialed remote-MCP call is a
  mediated outbound call ([ADR-0094]) on that plane's side. stdio-MCP connectors would require a
  credential to exist in a process outside the host, and in v1 no process outside the host holds
  plaintext, by design.
- **No cross-root budget ceiling**, no currency conversion, no true billing (D6).
- **No typed calls under process isolation** until the bidirectional worker channel exists (D7).
- **No host writes to a budget's ceilings, sub-ceilings or period length** (D6, by enumeration).

## Alternatives considered

- **Implement `rest-act:plugin/egress` as reserved: a verb-callable allow-listed `fetch`.** Rejected
  (D1): a free-form request is untyped authority the host can only gate with a policy language
  parallel to `$policy` (ADR-0051's rejection in miniature); purity becomes an author claim; cost
  accounting moves into the guest.
- **ADR-0051's broker with `llm` as a provider.** Rejected; this ADR is the "individually gated
  interfaces under the existing door" its rejection asked for.
- **An embedder-side `llm` native verb instead of a WIT interface** (a verb composes `:llm`).
  Rejected: composition cannot gate on purity per operation, cannot attenuate a *typed* authority,
  and the native verb would need its own input grammar, a second interface definition without WIT's
  validation.
- **A single generic `connector.invoke(kind, op, payload)` interface** (ADR-0051's waist,
  re-skinned). Rejected: it re-creates the untyped surface; every kind would carry its contract in
  prose and its validation in the host's JSON parser.
- **Ledger-sum-at-admit instead of a CAS'd aggregate.** Rejected: it makes the admission decision
  O(rows) and I/O-bound; the aggregate is one read under one lock.
- **Budget as a new host resource (`/v1/budgets`).** Rejected: a route family beside the object tree
  for something the object tree already expresses; governance, listing, events, CAS and a second
  writer all arrive free because `state` and the rows are objects.
- **Host-created budget state.** Rejected: the host would have to choose an owner and a `$policy` for
  an object that governs money.
- **Worker-side execution under process isolation.** Rejected: it contradicts [ADR-0094] D2.2 by name
  and would move `resolve()` into the re-exec'd worker; v1 refuses under isolation instead.
- **A host-asserted system actor for budget writes.** Rejected (D6): a write path that skips the
  policy engine is the second kernel both ADRs refuse.
- **An ADR-local vendor enum for `provider`.** Rejected (D3): unversioned commercial wire shapes
  under a permanent token name cannot express a vendor's own API versioning.
- **A `use` policy action for connectors.** Rejected per [ADR-0094] D3.
- **Budget binding by same governing anchor** (D2). Rejected for owner equality: it refuses
  legitimate layouts (a budget root that is itself a marked anchor).
- **The host writes literal flat members while the embedder keeps an envelope.** Two half-planes on
  one object; a reader would sum two disjoint sets and neither ceiling would be one. A
  multi-property `set-at-if` upstream is a protocol feature, a spec change and a runner rebuild, and
  does not obsolete the envelope if it lands later. Mirroring literal members alongside the envelope
  keeps two copies of one number, and the copy nobody CASes drifts.
- **`nextLedgerSeq` as a top-level property.** A crash between the separate sequence CAS and the
  totals CAS loses a charge; inside the envelope there is no write between the two.
- **No `openReservations`; fold by ledger scan or in-memory set.** The scan is O(rows) on the hot
  path and needs a listing primitive the verb tier caps; an in-memory set does not survive the crash
  it exists for, so a reservation would leak headroom across every later period.

## Consequences

- **Residuals, honest:** (i) usd figures are vendor estimates everywhere; the host can never assert
  a bill; (ii) typed calls are unavailable under process isolation (D7), a refusal and not a silent
  gap; (iii) a tier-0 connector bounds calls and bytes but records no money, so an owner who wants a
  usd ceiling sets a tier; (iv) `stop-reason` normalization loses counterparty nuance by design;
  (v) the per-tree call cap is a host constant, so "not an agent loop" is a host fact.
- **Costs of the envelope.** It is opaque to property-level ACL and to a property-level ETag: a
  reader parses JSON, nobody can grant read on one accrual member without the others, and a
  concurrent owner PUT of a ceiling makes the host's `If-Match` retry once (a verb's `set-at-if` on
  `totals` does not notice it and admits against the ceiling it read, bounded to one call). The
  envelope grows with the number of principals and in-flight host reservations, under the host's
  ordinary per-object size caps; at the cap a reserve's write fails and the call is refused, never
  silently admitted. The carry-through rule is a discipline every future writer must keep,
  enforceable only by tests on each writer. Timestamps in epoch milliseconds cost a `date -d @` at
  the operator's shell.
- A stricter fail-closed rule on an embedder's own writer (refusing a principal with no
  `subCeilings` entry) is a policy difference, not a shape difference; the host keeps the
  root-bounded rule for verb-tier calls and the two coexist on one object.

[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0044]: 0044-runs-as-owner.md
[ADR-0046]: 0046-atomic-invocation-consistency.md
[ADR-0051]: 0051-host-capability-tier-broker.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
[ADR-0062]: 0062-prefix-inherited-object-policy.md
[ADR-0071]: 0071-verb-object-query.md
[ADR-0080]: 0080-verb-self-path.md
[ADR-0085]: 0085-governed-creation-gate.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
[ADR-0094]: 0094-mediated-outbound-call.md
