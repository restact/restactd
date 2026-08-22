# ADR-0095 — Typed connectors: `rest-act:plugin/egress` re-dispositioned as a framework, `rest-act:plugin/llm` as its first interface, and the budget spend plane (feature `llm-connector`)

- Status: proposed
- Date: 2026-08-22
- Builds on: [ADR-0094](0094-mediated-outbound-call.md) (the connector record, the SSRF/affinity/bounds
  rules, and the host-side credential splice are defined there and reused here unchanged)
- Env flags: none new. The feature exists iff `mediated-egress` exists (ADR-0094 D8) — the `llm`
  interface links only on a host that can splice a model credential.
- Feature token: `llm-connector` (new; Specification Required registry addition)
- Capability-interfaces registry: `rest-act:plugin/egress` row re-dispositioned (D1);
  `rest-act:plugin/llm` added (reserved → provisional with the implementing change)

## Context

This is the second half of an incoming ask from the downstream consumer (the embedder behind
[ADR-0087], [ADR-0093], and [ADR-0094]); its owner ruled on 2026-08-22 that the typed-connector ADR be
pulled forward into its roadmap rather than left post-roadmap, and pre-approved its filing. File:line
cites below are at rev `8a1560d`.

**The standing gap.** A verb cannot reach outside the system. `world.wit` says so on purpose
("intentionally NO wasi:filesystem and NO wasi:sockets in either world"), the upload allowlist
enforces it (`ALLOWED_IMPORT_PREFIXES`, `host/src/wasm_exec.rs`), discovery's `networkAccess` is
always `none`, and the capability-interfaces registry has carried `rest-act:plugin/egress` —
"Allow-listed outbound HTTP" — as **reserved** since v1 (`spec/registries/capability-interfaces.md:37`).
[ADR-0051] tried to fill the gap with a generic broker and was **rejected** (2026-08-08) for importing
a provider namespace outside the object tree, a second authorization kernel, and a refusal of the
layered-WIT door that `concepts.md` §6 provides for exactly this — while leaving four salvage items
for "any future per-ability gated interface": the SSRF list, safe/effectful purity classes, the
Tier-0/1/2 metering ladder, and destination-affinity secret injection. [ADR-0094] consumed the first
and fourth. This ADR consumes the second and third, and answers the framing question ADR-0051's
rejection left open: *what shape does "individually gated interfaces under the existing door, with
authority in `$policy` terms" actually take?*

**Why the first interface is `llm`, not `http`.** The consumer's agent-integration program needs
verbs to make **bounded, synchronous model completions** inside an action — summarize these rows,
classify this text, draft a reply — without an agent loop, without the model credential existing
anywhere a verb or a client can read it, and with every token spent landing on the **same spend
plane** as the embedder's own agent turns. A raw `http` interface would satisfy none of that by
itself: it would hand the verb a free-form request surface whose safety depends entirely on the
surrounding policy, would put protocol parsing (and therefore the response's cost accounting) in the
guest, and would make "is this call safe or effectful" an author claim the host cannot check. A
*typed* interface inverts every one of those: the host owns the wire protocol, knows the operation's
purity by construction, extracts provider-reported usage itself (Tier 2 of the ladder), and splices
the credential ([ADR-0094] D4) without the verb ever naming a header. `llm` is the interface with the
clearest cost model and the most urgent consumer; it is also the one whose wrong shape would be most
expensive, which is why it is specified minimally.

**The consumer's refusals, honored here as constraints:** no agent loop in a verb; typed-connectors-
only egress (no raw HTTP from verbs, now or later under this framework); no model credential in host
configuration (the credential is a governed [ADR-0087] secret, spliced host-side); one spend plane
(verb-tier inference ledgers where agent-tier inference ledgers); stdio-MCP connectors deferred (no
residual sidecar-held plaintext in v1 — every credentialed path is host-side).

## Decision

### D1 — `rest-act:plugin/egress` is a framework, not an interface

The reserved registry row is **re-dispositioned**: no WIT interface named `egress` will ship, and
"allow-listed outbound HTTP" as a verb-callable primitive is **withdrawn** as a planned authority.
In its place, the row names the **typed-connector framework**: a family of individually gated WIT
interfaces, one per *kind of outside thing* (`llm` first; `mail`, `webhook`, `search`, … each its own
ADR), every one of which:

1. is a separate interface in the frozen `rest-act:plugin@0.1.0` package (the `object`/`event`/
   `identity` additive idiom — `world.wit` byte-unchanged, new `plugin-*` worlds include it);
2. is **gated** like `compose`/`object`/`event`: linked only for a world that imports it, granted at
   deploy (`granted_llm` beside `granted_compose`/`granted_data`/`granted_event`), attenuated down a
   composition tree (a callee never holds a typed interface its caller's frame lacks);
3. names a **connector object** ([ADR-0094] D1) on every call, and the host evaluates `read` on that
   connector under the runs-as-caller principal as the use-grant — authority in `$policy` terms,
   never a grant band, never a provider namespace;
4. is executed **by the host**, behind an embedder policy point: the host owns the wire protocol,
   performs the call through the [ADR-0094] machinery (allowlist, DNS verification, pin, TLS,
   no-redirect, bounds, scrub, audit), and returns a typed result. The guest never sees a socket, a
   raw request, or a raw response. (The wasmtime `WasiHttpHooks`-style shape: the host implements the
   interface natively and every outbound decision passes its own policy before any I/O.)
5. carries a declared **purity** per operation (D4) and a **metering tier** (D5), both host-known;
6. takes its **own feature token**, because a component importing it cannot link on a host that
   lacks it (the registry's `object-cas`/`verb-object-query` rule).

What this framework is *not*: a raw `http` interface is **not** a future member. A request whose
method, path, headers, and body are all guest-chosen has no type for the host to reason about — the
exact surface ADR-0051 could only gate with a parallel policy language. An outside thing that needs
free-form HTTP gets a typed interface that names the *operation* (e.g. a `webhook.post` with a fixed
content type and no caller-chosen headers), or it stays outside the verb tier. This is a contract,
not a deferral.

### D2 — The connector record, extended

[ADR-0094] D1's members (`destination`, `secretRefs`, `pathPrefixes`, `limits`) are reused verbatim.
A connector used through a typed interface additionally carries (string values; JSON-encoded where
structured):

| Member | Required | Meaning |
|---|---|---|
| `kind` | yes | The typed interface this connector serves: `"llm"` in v1. A call through the `llm` interface naming a connector of another kind is refused (`connector-kind-mismatch`). |
| `protocol` | yes for `llm` | The wire protocol the host speaks to `destination`: `"anthropic-messages"` or `"openai-chat"` in v1 (D3). Unknown ⇒ `egress-connector-invalid`. |
| `purity` | no | `"safe"` or `"effectful"`; **absent ⇒ `"effectful"`**. An author declaration the host *narrows*, never widens: an operation the host knows to be effectful (D4) is effectful whatever the member says. |
| `meterTier` | no | `"0"`, `"1"`, or `"2"` (D5); absent ⇒ `"0"`. |
| `budget` | yes for `llm` | The object path of a **budget root** (D6) whose governing anchor ([ADR-0062]) is the same as the connector's own. A connector with no `budget` cannot be used for `llm` (`budget-unconfigured`). |
| `models` | no | JSON-encoded `{"default": "<id>", "allowed": ["<id>", …]}`. A request naming a model not in `allowed` (when present) is refused; a request naming none uses `default`; no `default` and no request model ⇒ refused. |
| `pricing` | no | JSON-encoded per-million-token USD micros `{"inputPerMTok", "outputPerMTok", "cacheReadPerMTok"}` — the owner's statement of the counterparty's price list, used for Tier-2 reconciliation (D5). The host never knows true billing; every usd figure it records is a **vendor estimate** and is labeled so. |
| `estimateUsdMicrosPerCall` | yes when `meterTier` ≥ `"1"` | The conservative per-call reservation (D5/D6). |

The `llm` credential is **`secretRefs[0]`**, and there MUST be exactly one entry for an `llm`
connector: the host splices it into the protocol's own authentication header (`x-api-key` for
`anthropic-messages`, `Authorization: Bearer` for `openai-chat`). The verb never names a header and
never sees a placeholder — the [ADR-0094] D7 invariant holds with nothing on the guest's side to
scrub. Every [ADR-0094] D3/D4 rule still applies: the runs-as-caller principal must hold `read` on the
connector **and** on `secretRefs[0]`, and the reference must be mount-resident.

### D3 — The `llm` interface, minimally

One operation: a single, bounded, non-streaming completion. Illustrative WIT — the implementing
change owns the exact text and the `wasm-tools` validation:

```wit
package rest-act:plugin@0.1.0;

/// Typed connector: one bounded model completion. GATED like `compose`/`object`/`event`;
/// EFFECTFUL (cost, non-determinism, counterparty-side retention) — a `function` frame
/// may not call it, and deploy refuses a `function` whose world imports it (draft §C2).
interface llm {
    use types.{invocation-error};

    record message { role: string, content: string }   // role: "user" | "assistant"

    record completion-request {
        /// Object path of the connector (kind "llm"); `read` under the caller is the use-grant.
        connector: string,
        system: option<string>,
        messages: list<message>,
        model: option<string>,            // must be in the connector's `models.allowed` if present
        max-output-tokens: option<u32>,   // clamped to the host ceiling, never raised past it
        temperature: option<f32>,
    }

    record usage {
        input-tokens: u64,
        output-tokens: u64,
        cache-read-tokens: u64,
        /// Vendor estimate from the connector's `pricing`; none at tier 0/1 or without `pricing`.
        estimated-usd-micros: option<u64>,
        /// Which ladder rung produced the usd figure: 0, 1, or 2.
        meter-tier: u8,
    }

    record completion {
        text: string,           // the assistant turn, text content only
        stop-reason: string,    // protocol-normalized: "end" | "max-tokens" | "stop-sequence" | "other"
        model: string,          // the model the counterparty reports having used
        usage: usage,
    }

    /// Perform one completion. Every refusal is a structured error with a stable code
    /// (D8) — never a trap — so a verb can degrade.
    complete: func(req: completion-request) -> result<completion, invocation-error>;
}

world plugin-llm            { include plugin;        import llm; }
world plugin-object-llm     { include plugin-object; import llm; }
/// The reference host binds the superset, as today (Wasmtime links only declared imports).
world plugin-object-compose-event-llm { include plugin-object-compose-event; import llm; }
```

Normative limits, each a host ceiling the connector's `limits` may only lower:

- `messages` length ≤ a host constant (working figure 64); total request bytes after serialization ≤
  `maxRequestBytes` ([ADR-0094] D6, working ceiling 64 KiB) — a verb cannot ship a table through a
  prompt; it windows, as [ADR-0071] taught it to.
- `max-output-tokens` clamped (working ceiling 4096); absent ⇒ the connector's or host's default.
- **Calls per invocation tree** ≤ a host constant (working figure 4), counted across the whole
  composition tree under the one shared per-request budget (draft §Composition) — a tree is not an
  agent loop, and the cap is what makes that a host fact rather than an author promise.
- Wall time per call ≤ `RESTACT_EGRESS_MAX_WALL_MS`; the call holds an egress inflight slot.
- **Text only.** No images, documents, tool definitions, tool results, structured-output schemas,
  streaming, or multi-turn continuation handles. `content` is a string; `text` is a string. Each of
  those is a later additive method or a new interface, never an overload of `complete`.

The two v1 protocols are fixed adapters in the host: request serialization from `completion-request`,
response parsing into `completion`, usage extraction (`input_tokens`/`output_tokens`/
`cache_read_input_tokens` and their OpenAI-shape equivalents), and the counterparty's own error body
mapped to `llm-upstream-error` with its status and a **bounded, scrubbed** excerpt. A third protocol is
an adapter plus a registry note, not an ADR.

**The js-runner binding** (illustrative, the `obj.*`/`caller.*` idiom): `llm.complete({connector,
system, messages, model, maxOutputTokens, temperature})` → `{text, stopReason, model, usage}`; a
refusal throws with `.message` carrying the stable code prefix exactly as `obj.setAtIf`'s
`precondition-failed` does (the rquickjs `.code`-less convention the consumer already depends on).
The completion `text` is **opaque untrusted data** to the verb and to everything downstream — the
host never interprets, parses, or executes it, and a verb that renders it does so under the same
presentation-catalog rules as any other string.

### D4 — Purity: the C2 rule extended to a new surface (ADR-0051 salvage 2)

The draft's C2 rule (a `function` attempts no side effect; `403 forbidden-side-effect`; deploy
rejects a `function` whose declared set includes one) applies to typed connectors exactly as it
applies to `object.set` and `event.publish`:

1. **`llm.complete` is effectful by construction** — it spends money, is non-deterministic, and
   leaves the prompt with a counterparty. A `function` frame calling it receives
   `forbidden-side-effect`; deploy rejects (`400`) a `function` whose world imports `llm`. The
   connector's `purity` member cannot make it safe.
2. **The `purity` member exists for future typed interfaces** whose operations *can* be safe (a
   typed read-only lookup), and for the embedder's own agent-plane executor, which the consumer
   designed to treat "absent ⇒ effectful, approval-held by default". The host's rule is the
   narrowing one: `effective = host_known_purity ∧ declared_purity`, and only a `safe` effective
   operation is callable from a `function`.
3. An effectful typed call is an **external effect outside the atomic write set** ([ADR-0046]): like
   a foreign `set-at` that has already committed, a completion that has been sent cannot be un-sent
   by a later trap or refusal in the same invocation. The verb's object writes roll back; the spend
   does not, and the ledger row (D6) records it regardless.

### D5 — The metering ladder (ADR-0051 salvage 3), normatively

| Tier | Source | What it bounds |
|---|---|---|
| **0** | Host-observed, always: calls, request/response bytes, wall time (the [ADR-0094] D6 quota dimensions) | **Safety**: call-count and byte ceilings in the budget (D6) and the principal's windowed quota; never degrades, needs no counterparty cooperation |
| **1** | Operator/owner cost weight: `estimateUsdMicrosPerCall` on the connector | **Spending cap before dispatch**: the reservation (D6) — the draft §Security Considerations' "spending caps applied before dispatch to any metered back end" |
| **2** | Counterparty-reported usage (the protocol response's usage block) × the connector's `pricing` | **Accounting accuracy**: the reconciled figure overrides the Tier-1 estimate; still a vendor estimate, labeled so |

The load-bearing split, restated because it is the decision: **bounds never depend on cooperation;
only accuracy does.** A connector at tier 0 is fully bounded (calls, bytes, time) and never records a
usd figure; at tier 1 it reserves a conservative estimate and reconciles to the same number; at tier 2
it reconciles to the counterparty's count. **Reserve-then-reconcile** is mandatory at tiers 1 and 2:
the estimate is debited *before* the request is sent, and the true figure replaces it *after* —
so the next call is gated on what was actually spent, and a crash between the two leaves a
conservative reservation, never an unrecorded spend.

### D6 — The budget spend plane: one shape, two writers

**The objects.** A connector's `budget` names a root path `<b>`. The host reads and writes exactly two
things under it, both ordinary governed objects under the founding grammar:

`<b>/state` — the **CAS'd aggregate**, pre-created by the embedder (the host never creates it;
absent ⇒ `budget-unconfigured`). Members (decimal-integer strings unless noted):

| Member | Meaning |
|---|---|
| `ceilingUsdMicros` | The period's hard usd ceiling (vendor-estimate units). |
| `ceilingCalls` | The period's hard call ceiling (Tier 0; bounds a tier-0 connector). |
| `periodStart`, `periodSeconds` | RFC 3339 start + length. On a reserve at or past `periodStart + periodSeconds`, the host rolls over under the same CAS: `lastPeriodSpentUsdMicros := spentUsdMicros`, `spentUsdMicros := "0"`, `calls := "0"`, `periodStart := now`. |
| `spentUsdMicros`, `reservedUsdMicros`, `calls` | The running totals. |
| `subCeilings` | JSON-encoded `{"<subject>": "<usdMicros>", …}` — per-principal sub-ceilings within the root's ceiling; a subject absent from the map is bounded by the root ceiling only. |
| `nextLedgerSeq` | The sequence the next ledger row takes. |

`<b>/ledger/<seq>` — **append-only rows**, host-written for verb-tier calls:

```
{ kind: "verb-llm", principal: "<subject>", connector: "<path>", verb: "<concrete route>",
  calls: "1", usdMicros: "<reconciled or estimate>", meterTier: "0"|"1"|"2",
  estimate: "true"|"false",            // "true" until reconciled; stays "true" at tier 1
  cacheState: "warm"|"cold"|"unknown", // from cache-read tokens > 0 at tier 2
  inputTokens, outputTokens, cacheReadTokens,   // tier 2 only
  reservedAt: "<rfc3339>", reconciledAt: "<rfc3339>" | absent }
```

Rows are born with `$owner` = `<b>/state`'s `$owner` and an explicit `$policy` of `{read: <state's
effective read matchers>, write: ["owner"], delete: ["owner"]}` stamped into the creating write (the
[ADR-0087] R4/D6 birth idiom, so [ADR-0085]'s gate admits them by self-anchoring under any anchor).
Whoever may read the aggregate may read its rows; nobody but the owner edits history.

**Host-enforced (verb-tier calls through any typed interface):**

1. **Reserve**, under the object write lock on `<b>/state` (the same lock the data plane's
   `If-Match` check takes, [ADR-0061]): roll the period if due; refuse `budget-exhausted` (429) if
   `calls + 1 > ceilingCalls`, or — at tier ≥ 1 — if `spent + reserved + estimate > ceilingUsdMicros`
   or `> subCeilings[principal]`; else `reserved += estimate`, `calls += 1`, `nextLedgerSeq += 1`,
   and write the ledger row with `reconciledAt` absent. One CAS, one row, before any I/O.
2. **Perform** the call ([ADR-0094] D5/D6/D7 machinery; D3 adapter).
3. **Reconcile**, under the lock again: `reserved -= estimate`, `spent += actual` (tier 2) or
   `spent += estimate` (tier 1), update the row (`usdMicros`, `estimate`, tokens, `reconciledAt`). An
   upstream failure after the send (timeout with no usage block) reconciles at the estimate —
   conservative, never zero.
4. **Expired reservations**: on any reserve, a row whose `reconciledAt` is absent and whose
   `reservedAt` is older than `RESTACT_EGRESS_MAX_WALL_MS` × 2 is folded as spent-at-estimate (a
   crash between 1 and 3). Conservative by construction; the embedder's UI may show it as such.
5. The **billed principal is the real caller** — under `runs_as=owner` ([ADR-0044] rule 4) the
   connector `read` is evaluated for the switched frame, but `principal` on the row and the
   sub-ceiling consulted are the real caller's, exactly as quota already works.

**Embedder-enforced (everything else on the same plane):** the embedder's own spend kinds — its agent
turns (`model`), its credential-free connector calls, its MCP tool calls — ledger into the **same**
`<b>/state` and `<b>/ledger/<seq>` through the ordinary data plane: a conditional `PUT` with
`If-Match` (`atomic-conditional`) or a verb-tier `set-at-if` (`object-cas`) on `state`, and a `PUT`
of a row at `nextLedgerSeq`, under the embedder's own principal and `$policy`. The host's
reserve/reconcile takes the object write lock, so a concurrent embedder `If-Match` writer sees `412`
and retries — the two writers are serialized by the founding mechanism, not by a new one. The host
places no meaning on `kind` values it did not write. **That is the whole of "one spend plane"**: one
object shape, one ceiling, one period, one ledger, two writers, no host knowledge of the embedder's
kinds and no embedder knowledge of the host's internals.

What the host does **not** do: create `state`; prune the ledger (owner-only deletes, embedder's
job); reconcile embedder rows; convert currencies; know real prices; enforce a ceiling across
multiple budget roots (a cross-root or cross-workspace ceiling has no governed home in v1 — the
consumer flagged and declined it; it is recorded here as out of scope, not solved).

### D7 — Execution locus and process isolation

The host performs a typed call **in the process that hosts the verb's frame**. In the default
in-process executor that is the server process. Under `RESTACT_ISOLATION=process` ([ADR-0019]) it is
the **worker**, which:

- evaluates the connector `read` through the same engine it already evaluates `get-at` with;
- reads the operator allowlist from the inherited env (the `governed_creation`/mount-pattern
  precedent, [ADR-0085] D1 / [ADR-0087] D3 — no separate mirroring code);
- opens its backend handle **lazily on first resolve**, from the same env; [ADR-0087] D3's interlocks
  apply at that moment as a call refusal (`secret-unresolvable`, 503) rather than a boot failure
  (a worker never boots a listener);
- holds the spliced value only inside its own address space, which the guest's linear memory cannot
  read, and releases it before the response is serialized to stdout — the [ADR-0094] D7 scrub applies
  to what crosses stdout too.

This is the **weaker** of two designs and is stated as such: the stronger one (the worker asks the
parent to perform the call over the existing IPC, so plaintext only ever exists in the parent —
ADR-0051's "worker calls back to the parent broker") is the recorded increment and the prerequisite
for [ADR-0094] D2.2's `NativeCtx` access. v1 takes the weaker design because the consumer runs
in-process by default and process isolation is its CI parity leg; a host that considers worker-side
plaintext unacceptable MAY refuse typed calls under process isolation (`egress-unavailable`) and
still conform. Budget reserve/reconcile (D6) in the worker goes through the cross-process
coordinator ([ADR-0072]) like every other object write there.

### D8 — Discovery, descriptor, and the error taxonomy

**Token `llm-connector`**, advertised iff `mediated-egress` is advertised (D8 of [ADR-0094]) — the
interface cannot do anything on a host that cannot splice the credential, so the two tokens have one
condition. A component importing `llm` on a host without the token is refused at upload
(`disallowed-import`, the registry's standing rule).

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `llm-connector` | A verb whose world imports the gated `rest-act:plugin/llm` interface may perform one bounded, synchronous, text-only completion per call (`complete`) through a governed **connector object** of `kind:"llm"`, naming it by path: `read` on the connector and on its single secret reference under the runs-as-caller principal is the use-grant; the host speaks the connector's declared wire protocol (`anthropic-messages`/`openai-chat`), splices the credential host-side ([ADR-0094]) so the verb never names or sees it, and enforces every ADR-0094 egress bound. `complete` is **effectful** (`forbidden-side-effect` from a `function`; deploy refuses a `function` importing `llm`); calls per invocation tree, messages, request bytes, and output tokens are host-capped. Every call **reserves against and reconciles to** the connector's budget root (`<b>/state` CAS'd aggregate + append-only `<b>/ledger/<seq>` rows), refusing `budget-exhausted` before dispatch when the period's usd or call ceiling — or the caller's sub-ceiling — would be exceeded; usd figures are vendor estimates, labeled. | reserved | [ADR-0095](../decisions/0095-typed-connectors-llm.md) |

**Descriptor.** A verb granted any typed-connector interface reports `networkAccess: "outbound"` in
its descriptor, and the schema's enum description for that value is amended from "allow-listed
outbound HTTP only" to "mediated, typed, allow-listed outbound through connector objects only" — the
value's name stays (the registry's permanence rule), its meaning narrows to what now exists.

**Codes** (beyond [ADR-0094] D9's, which all apply): `connector-kind-mismatch` (422),
`budget-unconfigured` (422), `budget-exhausted` (429 — transient, back off; never retried by the
host), `llm-model-not-allowed` (403), `llm-request-too-large` (413), `llm-calls-exceeded` (429 —
the per-tree cap), `llm-upstream-error` (502, bounded scrubbed excerpt), `forbidden-side-effect`
(403, the existing code). Every refusal is a structured `invocation-error`, never a trap.

**Audit.** Each call emits the [ADR-0094] D9 record plus: connector kind, protocol, model, meter
tier, token counts, the reconciled usd figure and its estimate flag. Never the prompt, never the
completion — the audit plane records that a call happened and what it cost, not what was said; the
ledger row is the durable accounting record and likewise carries no content.

## What is NOT asked

- **No raw HTTP from verbs** — not now, and not as a future member of this framework (D1). A verb
  that needs a shape no typed interface offers has found the next typed interface to propose.
- **No agent loop in a verb.** One completion per call, a small per-tree cap, no tool definitions, no
  continuation handles. A verb that wants to *reason in a loop* is an agent, and agents live in the
  embedder's agent plane with its admission gate, rails, and durable record.
- **No model credential in host configuration.** There is no `RESTACT_LLM_API_KEY`. The credential is
  a governed secret reference; a host with no secrets mount has no `llm`.
- **No streaming, images, documents, tools, embeddings, or structured output** (each an additive
  method or a sibling interface under its own token).
- **No `http`-typed interface in this ADR.** D1 says what a future one must look like; nothing here
  specifies one.
- **No MCP connectors at the verb tier, and no stdio-MCP anywhere in v1.** The embedder's agent plane
  may reach remote MCP servers through its own executor; a credentialed remote-MCP call is a
  mediated outbound call ([ADR-0094]) on the agent plane's side. **stdio-MCP connectors are
  deferred** — they would require a credential to exist in the agent plane's process, and v1 has no
  residual sidecar-held plaintext by design. Their shape (a host-side stdio proxy, or a
  connector-dedicated audience-bound credential) is a later decision, not a v1 exception.
- **No cross-root budget ceiling**, no currency conversion, no true billing (D6).
- **No parent-callback under process isolation** (D7's stronger design is the increment).

## Alternatives considered

- **Implement `rest-act:plugin/egress` as reserved: a verb-callable allow-listed `fetch`.** Rejected
  (D1): a free-form request is untyped authority the host can only gate with a policy language
  parallel to `$policy` — ADR-0051's rejection in miniature; purity becomes an author claim; cost
  accounting moves into the guest; and the consumer's refusal list forbids it.
- **ADR-0051's broker with `llm` as a provider.** Rejected 2026-08-08 and not reopened; this ADR is
  the "individually gated interfaces under the existing door" its rejection asked for.
- **An embedder-side `llm` native verb instead of a WIT interface** (a verb composes `:llm`). Rejected:
  composition cannot gate on purity per operation, cannot attenuate a *typed* authority, and the
  native verb would need its own input grammar — a second interface definition without WIT's
  validation. The WIT door exists for exactly this.
- **A single generic `connector.invoke(kind, op, payload)` interface** (ADR-0051's waist, re-skinned).
  Rejected: it re-creates the untyped surface; every kind would carry its contract in prose and its
  validation in the host's JSON parser. Per-interface WIT costs a file per kind and buys a checked
  contract per kind.
- **Ledger-sum-at-admit instead of a CAS'd aggregate.** Rejected (the consumer's board, 6/6): it
  makes the admission decision O(rows) and I/O-bound; the aggregate is one read under one lock.
- **Budget as a new host resource (`/v1/budgets`).** Rejected: a route family beside the object tree
  for something the object tree already expresses — governance, listing, events, CAS, and a second
  writer all arrive free because `state` and the rows are objects.
- **Host-created budget state.** Rejected: the host would have to choose an owner and a `$policy` for
  an object that governs money; the embedder creates it with the authority and the posture it wants.
- **Worker-side parent callback in v1** (D7). Deferred, not rejected — it is the better design; v1
  ships the weaker one with the refusal escape hatch stated.
- **A `use` policy action for connectors.** Rejected per [ADR-0094] D3.

## Consequences if accepted

- **Implementation surface**: `wit/llm.wit` (the interface + three worlds) and the host-side
  `llm::Host` impl over the [ADR-0094] egress module; the two protocol adapters; `granted_llm` on the
  deployed-verb record and descriptor, the deploy-time purity refusal; the per-tree call counter on
  the shared budget; the D6 reserve/reconcile over the coordinator; the quota and audit additions;
  the `llm.complete` js-runner binding (a **real `js_runner.wasm` rebuild + downstream vendored resync**,
  the [ADR-0071]/[ADR-0080] precedent; py-runner may lag per precedent); the `plugin-*-llm` worlds in
  the schema's world enum; the capability-interfaces registry rows (D1's re-disposition + the new
  `llm` row); the `networkAccess` description amendment. Token row (reserved) + `featureToken` enum
  (main + two vendored copies) + README index row land with this proposal; draft §-text with the
  implementing change.
- **Test surface, delivered with the implementation**: an Anthropic-format and an OpenAI-format
  **stub** counterparty on loopback under the [ADR-0094] D5.5 acknowledgement (deterministic,
  credential-free — the consumer's own stub harness is the model); the D4 purity matrix (function
  → `forbidden-side-effect`; deploy refusal); the D6 matrix (reserve refusal at each of the three
  ceilings, rollover, reconcile at tiers 1 and 2, expired-reservation fold, concurrent embedder
  `If-Match` writer → 412 and retry, a row's birth `$policy`); the per-tree cap across a compose
  tree; the [ADR-0094] D7 fixture re-run through `complete` (the stub echoes the auth header into
  its error body; zero occurrences anywhere); both executor backends; byte-identity with the feature
  absent (zero edits to pre-existing tests).
- **Consumer end**: its engine verbs gain a `llm.complete` path for bounded in-frame inference; its
  connector objects carry D2's members; its agent plane creates `<b>/state` at the anchor it chose
  (anchor-scoped, per-agent sub-ceilings) and ledgers its own kinds beside the host's rows; its
  budget panel reads one aggregate and one ledger for every spend kind.
- **Residuals, honest**: (i) usd figures are vendor estimates everywhere — the host can never assert
  a bill; (ii) the worker-side locus (D7) is weaker than the parent callback and is the next host
  increment; (iii) a tier-0 connector bounds calls and bytes but records no money — an owner who
  wants a usd ceiling sets a tier; (iv) `stop-reason` normalization loses counterparty nuance by
  design; (v) the per-tree call cap is a host constant, not a connector knob — deliberately, so "not
  an agent loop" is a host fact.

## Consequences if declined

`rest-act:plugin/egress` stays a reservation with no design behind it; verbs keep zero outside reach;
the consumer's verb-tier inference either waits or is built as an agent-plane round-trip (a verb
writes a request object, an agent turn answers it — correct, async, and an order of magnitude heavier
for "classify this string"). The budget plane would still be built on the embedder's side alone, and
[ADR-0094]'s `mediated-egress` would stand without its first typed consumer.

## Open questions for the upstream maintainer

1. **Protocol set** — two adapters (`anthropic-messages`, `openai-chat`) is this draft's position; if
   the project prefers exactly one for v1, the OpenAI-compatible shape covers more gateways, the
   Anthropic shape matches the consumer's stub harness. Either is fine; both is small.
2. **Per-tree call cap** — a host constant (working figure 4) vs. an env ceiling; this draft prefers
   the constant so the "not a loop" property is not operator-tunable upward.
3. **Process-isolation posture** (D7) — ship the worker-side locus, or refuse typed calls under
   process isolation until the parent callback lands? This draft ships it with the refusal permitted.
4. **`purity` as a member on a connector whose only v1 operation is always effectful** — keep it (the
   framework member, consumed by the embedder's agent plane today and by the next typed interface),
   or omit until a safe-capable interface exists? This draft keeps it: the rule "absent ⇒ effectful"
   is the one worth pinning now.
5. **Rollover semantics** — roll-on-reserve (this draft) vs. a scheduled roll; the former needs no
   timer and is idempotent, the latter gives a panel a predictable edge.

[ADR-0019]: 0019-process-isolation-backend.md
[ADR-0044]: 0044-runs-as-owner.md
[ADR-0046]: 0046-atomic-invocation-consistency.md
[ADR-0051]: 0051-host-capability-tier-broker.md
[ADR-0061]: 0061-atomic-conditional-writes-and-cas.md
[ADR-0062]: 0062-prefix-inherited-object-policy.md
[ADR-0071]: 0071-verb-object-query.md
[ADR-0072]: 0072-cross-process-write-coordination.md
[ADR-0080]: 0080-verb-self-path.md
[ADR-0085]: 0085-governed-creation-gate.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
[ADR-0093]: 0093-remote-mcp-facet.md
[ADR-0094]: 0094-mediated-outbound-call.md
