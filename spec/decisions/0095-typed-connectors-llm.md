# ADR-0095 — Typed connectors: `rest-act:plugin/egress` re-dispositioned as a framework, `rest-act:plugin/llm` as its first interface, and the budget spend plane (feature `llm-connector`)

- Status: proposed
- Date: 2026-08-22
- Builds on: [ADR-0094](0094-mediated-outbound-call.md) (the connector record, the SSRF/affinity/bounds
  rules, and the host-side credential splice are defined there and reused here unchanged)
- Env flags: none new. The `llm` interface needs a mediated credential, so it is in service only
  on a host where `RESTACT_EGRESS_ALLOW` and the [ADR-0087] mount are both configured — but it is
  advertised on its own terms (D8), never as a consequence of another token.
- Feature token: `llm-connector` (new; Specification Required registry addition)
- Capability-interfaces registry: `rest-act:plugin/egress` row re-dispositioned (D1);
  `rest-act:plugin/llm` added (reserved → provisional with the implementing change)
- New registry: `spec/registries/llm-providers.md` (Specification Required; D2/D3) — the versioned
  `provider` values, `anthropic-messages/v1` first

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
plaintext held by any process outside the host in v1 — every credentialed path is host-side).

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
3. names a **connector object** ([ADR-0094] D1) on every call, and the host evaluates `read` in that
   connector's **own explicit `$policy`** under the runs-as-caller principal as the use-grant
   ([ADR-0094] D1's born-explicit rules and D3 — an inherited anchor tier never satisfies it) —
   authority in `$policy` terms, never a grant band, never a provider namespace;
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

[ADR-0094] D1's members (`destination`, `secretRefs`, `pathPrefixes`, `limits`) and its three birth
rules (own explicit `$policy`; the use-grant is that policy's `read` list; `write`/`delete` are
owner-only, so a write grant can never move the credential's slots or paths) are reused verbatim. A
typed connector **MUST NOT carry `splice`**: the typed interface's registry row names the
credential's slot (D3), so there is no owner-written template and nothing a caller could collide
with — [ADR-0094] D1 scopes its `splice` requirement to untyped connectors and refuses `splice` on a
typed one (`egress-connector-invalid`). A connector used through a typed interface additionally
carries (string values; JSON-encoded where structured):

| Member | Required | Meaning |
|---|---|---|
| `kind` | yes | The typed interface this connector serves: `"llm"` in v1. A call through the `llm` interface naming a connector of another kind is refused (`connector-kind-mismatch`). |
| `provider` | yes for `llm` | A **registered, versioned** wire-protocol identifier from the LLM Providers registry (`spec/registries/llm-providers.md`, D3): `"anthropic-messages/v1"` in v1. The value is a registry reference, never an ADR-local enum; an unregistered or unversioned value ⇒ `egress-connector-invalid`. |
| `purity` | no | `"safe"` or `"effectful"`; **absent ⇒ `"effectful"`**. An author declaration the host *narrows*, never widens: an operation the host knows to be effectful (D4) is effectful whatever the member says. |
| `meterTier` | no | `"0"`, `"1"`, or `"2"` (D5); absent ⇒ `"0"`. |
| `budget` | yes for `llm` | The object path of a **budget root** (D6) whose governing anchor ([ADR-0062]) is the same as the connector's own. A connector with no `budget` cannot be used for `llm` (`budget-unconfigured`). |
| `models` | no | JSON-encoded `{"default": "<id>", "allowed": ["<id>", …]}`. A request naming a model not in `allowed` (when present) is refused; a request naming none uses `default`; no `default` and no request model ⇒ refused. |
| `pricing` | no | JSON-encoded per-million-token USD micros `{"inputPerMTok", "outputPerMTok", "cacheReadPerMTok"}` — the owner's statement of the counterparty's price list, used for Tier-2 reconciliation (D5). The host never knows true billing; every usd figure it records is a **vendor estimate** and is labeled so. |
| `estimateUsdMicrosPerCall` | yes when `meterTier` ≥ `"1"` | The conservative per-call reservation (D5/D6). |

The `llm` credential is **`secretRefs[0]`**, and there MUST be exactly one entry for an `llm`
connector: the host splices it into the authentication slot the provider's registry row names
(`x-api-key` for `anthropic-messages/v1`). The verb never names a header and never sees a
placeholder — the [ADR-0094] D7 invariant holds with nothing on the guest's side to scrub. Every
[ADR-0094] D3/D4 rule still applies: the runs-as-caller principal must hold `read` in the
connector's own policy **and** on `secretRefs[0]`, the reference must be mount-resident, and the
binding is **two-sided** — the reference's own `connectors` member must name this connector.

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

**Providers are a registry, not an enum.** Vendor wire formats change under a fixed marketing name
(a dated API-version header on one, a chat-vs-responses split on another), and the feature-token
registry's permanence rule must not bind an unversioned commercial shape into the standard. This
ADR therefore creates the **LLM Providers registry** (`spec/registries/llm-providers.md`,
Specification Required — the `source-languages.md` precedent), whose rows are
`<provider-family>/v<n>` identifiers each pinning: the request and response wire shape (with the
vendor's own API-version marker fixed in the row), the request path under the connector's
destination, the authentication slot the credential splices into, the usage-block field mapping for
Tier 2, and the `stop-reason` normalization. A host implements a row as a fixed adapter: request
serialization from `completion-request`, response parsing into `completion`, usage extraction, and
the counterparty's own error body mapped to `llm-upstream-error` with its status and a **bounded,
scrubbed** excerpt. **Registration rule**: a new row, or a new `/v<n>` of an existing family, is a
registry pull request carrying the pinned wire-shape citation and the four mappings — never an ADR
and never an edit to an existing row (a changed wire shape is a new version; the old identifier
stays registered and a host MAY retire its adapter, refusing connectors that name it with
`llm-provider-unsupported`). v1 registers exactly **`anthropic-messages/v1`**; the OpenAI
chat-completions shape is the expected second registration and is deliberately not pre-registered
here.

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
| `periodStart`, `periodSeconds` | RFC 3339 start + length. On a reserve at or past `periodStart + periodSeconds`, the host rolls over under the same CAS: `lastPeriodSpentUsdMicros := spentUsdMicros`, `spentUsdMicros := "0"`, `calls := "0"`, every `bySubject[*].spent` and `bySubject[*].calls` `:= "0"`, `periodStart := now` (`reservedUsdMicros` and every `bySubject[*].reserved` are carried, since an in-flight reservation still reconciles into the new period). |
| `spentUsdMicros`, `reservedUsdMicros`, `calls` | The **root** running totals. |
| `subCeilings` | JSON-encoded `{"<subject>": "<usdMicros>", …}` — per-principal sub-ceilings within the root's ceiling; a subject absent from the map is bounded by the root ceiling only. |
| `bySubject` | JSON-encoded `{"<subject>": {"spent": "<usdMicros>", "reserved": "<usdMicros>", "calls": "<n>"}, …}` — the **per-subject running totals**, maintained in the same CAS'd write as the root totals and reset with them at rollover. This is what makes a sub-ceiling enforceable: the subject's own totals are compared against its sub-ceiling, the root totals against the root ceiling — two independent comparisons, never one. |
| `nextLedgerSeq` | The sequence the next ledger row takes: the **pre-increment** value (the row written by this reserve is `<b>/ledger/<nextLedgerSeq as read>`, and the same CAS bumps it). |

`<b>/ledger/<seq>` — rows, host-written for verb-tier calls; **mutable by the host exactly until
`reconciledAt` is set, immutable after** (so "append-only" below means no row is ever rewritten
once reconciled, and no row is ever deleted by the host):

```
{ kind: "verb-llm", principal: "<subject>", connector: "<path>", verb: "<concrete route>",
  calls: "1", usdMicros: "<reconciled or estimate>", meterTier: "0"|"1"|"2",
  estimate: "true"|"false",            // "true" until reconciled; stays "true" at tier 1
  cacheState: "warm"|"cold"|"unknown", // from cache-read tokens > 0 at tier 2
  inputTokens, outputTokens, cacheReadTokens,   // tier 2 only
  reservedAt: "<rfc3339>", reconciledAt: "<rfc3339>" | absent }
```

Rows are born with `$owner` = `<b>/state`'s `$owner` and an explicit `$policy` of `{read: <state's
effective read matchers at birth>, write: ["owner"], delete: ["owner"]}` stamped into the creating
write (the [ADR-0087] R4/D6 birth idiom, so [ADR-0085]'s gate admits them by self-anchoring under
any anchor). Whoever may read the aggregate may read its rows; nobody but the owner edits history. One
known property of the birth idiom, stated: a row keeps the read list it was born with, so widening
or narrowing `state`'s `$policy` later does not retroactively re-govern existing rows — an owner who
needs that re-governs rows through the ordinary manage act.

**Write authority — the anchor owner's, host-enforced by the object's own `$policy`, with no
bypass.** `<b>/state` MUST carry its own `$policy` with `write: ["owner"]` and `delete: ["owner"]`;
the host refuses to use a budget whose state is writable by anyone else (`budget-ungoverned`) —
otherwise a caller with `write` could raise `ceilingUsdMicros` and the ceiling would not be one. The
host's own reserve/reconcile writes pass through **the same policy gate as any data-plane write**,
evaluated **as `state`'s `$owner`** — the [ADR-0044] setuid idiom applied to exactly this write: an
authority switch the host performs for a named, host-implemented operation, not a host-asserted
system actor that skips `policy.rs`. Two consequences are normative: (a) the host's budget writes
are confined **by enumeration** to `spentUsdMicros`, `reservedUsdMicros`, `calls`, `bySubject`,
`periodStart`, `lastPeriodSpentUsdMicros`, `nextLedgerSeq`, and the creation/reconcile of
`<b>/ledger/<seq>` rows — the host never writes `ceilingUsdMicros`, `ceilingCalls`, `subCeilings`,
`periodSeconds`, or any `$`-member, and a host that did would be non-conformant; (b) `ceiling*`,
`subCeilings`, and `periodSeconds` change only through the ordinary data plane under the owner's
own `$policy`. The calling principal needs no write authority on the budget at all — its authority
is `read` on the connector; the budget is the owner's instrument, not the caller's.

**Host-enforced (verb-tier calls through any typed interface):**

1. **Reserve**, under the object write lock on `<b>/state` (the same lock the data plane's
   `If-Match` check takes, [ADR-0061]): roll the period if due; then two **independent**
   comparisons, either of which refuses `budget-exhausted` (429) with the binding one named —
   **root**: `calls + 1 > ceilingCalls`, or at tier ≥ 1 `spent + reserved + estimate >
   ceilingUsdMicros`; **subject** (only when `subCeilings[principal]` exists): at tier ≥ 1
   `bySubject[principal].spent + bySubject[principal].reserved + estimate > subCeilings[principal]`.
   Else `reserved += estimate`, `calls += 1`, the same two fields on `bySubject[principal]` (created
   at zero if absent), `nextLedgerSeq += 1`, and write the ledger row at the pre-increment sequence
   with `reconciledAt` absent. One CAS, one row, before any I/O.
2. **Perform** the call ([ADR-0094] D5/D6/D7 machinery; D3 adapter).
3. **Reconcile**, under the lock again: `reserved -= estimate`, `spent += actual` (tier 2) or
   `spent += estimate` (tier 1), the same on `bySubject[principal]`, and update the row (`usdMicros`,
   `estimate`, tokens, `reconciledAt` — after which the row is immutable). An upstream failure after
   the send (timeout with no usage block) reconciles at the estimate — conservative, never zero.
4. **Expired reservations**: on any reserve, a row whose `reconciledAt` is absent and whose
   `reservedAt` is older than `RESTACT_EGRESS_MAX_WALL_MS` × 2 is folded as spent-at-estimate (a
   crash between 1 and 3), on both the root and the subject totals. Conservative by construction;
   the embedder's UI may show it as such.
5. The **billed principal is the real caller** — under `runs_as=owner` ([ADR-0044] rule 4) the
   connector `read` is evaluated for the switched frame, but `principal` on the row and the
   sub-ceiling consulted are the real caller's, exactly as quota already works.

**Embedder-enforced (everything else on the same plane):** the embedder's own spend kinds — its agent
turns (`model`), its credential-free connector calls, its MCP tool calls — ledger into the **same**
`<b>/state` and `<b>/ledger/<seq>` through the ordinary data plane **as the budget's owner** (the
only principal `state`'s `$policy` admits — the embedder's own agent-plane writes run under whatever
principal it holds the owner credential for): a conditional `PUT` with `If-Match`
(`atomic-conditional`) or a verb-tier `set-at-if` (`object-cas`) on `state` that updates the root
totals, the subject's `bySubject` entry, and `nextLedgerSeq` in the same write, and a `PUT` of a row
at the **pre-increment** `nextLedgerSeq`. The host's reserve/reconcile takes the object write lock, so
a concurrent embedder `If-Match` writer sees `412` and retries — the two writers are serialized by
the founding mechanism, not by a new one. The host places no meaning on `kind` values it did not
write. **That is the whole of "one spend plane"**: one
object shape, one ceiling, one period, one ledger, two writers, no host knowledge of the embedder's
kinds and no embedder knowledge of the host's internals.

What the host does **not** do: create `state`; prune the ledger (owner-only deletes, embedder's
job); reconcile embedder rows; convert currencies; know real prices; enforce a ceiling across
multiple budget roots (a cross-root ceiling has no governed home in v1 — the consumer flagged and
declined it; it is recorded here as out of scope, not solved).

### D7 — Execution locus: the server process, and only the server process

A credentialed call has **one execution locus** — the server process — and that is [ADR-0094]
D2.2's rule restated from the verb tier's side: **an isolation worker never resolves a secret
value.** Under the default in-process executor the verb's frame already runs in the server process,
and the host performs the typed call there. Under `RESTACT_ISOLATION=process` ([ADR-0019]) the frame
runs in a worker, and in v1 the host **refuses** `llm.complete` in that worker with a named,
structured error — `typed-call-unavailable-under-isolation` (503-class; `invocation-error`, never a
trap) — before any policy read, budget reserve, or I/O. The worker never opens a secrets backend,
never reads the allowlist, and never holds a spliced value; [ADR-0087] D3's fatal boot interlocks
stay exactly where they are (in `serve()`, server process only) and are neither duplicated nor
downgraded in the worker.

Why refuse rather than marshal: the worker↔parent channel at this rev is one-shot — a `WireRequest`
on stdin (closed before the worker runs), a `WireResponse` on stdout at exit
(`host/src/process_exec.rs:26-60`, `:199-227`). There is no path by which a running worker can ask
the parent to perform a call and wait for the answer. The **stronger** design — the parent performs
the call and returns the bounded, scrubbed response over a bidirectional worker channel (ADR-0051's
"worker calls back to the parent broker") — is the recorded increment, and it is the **same
prerequisite** [ADR-0094] D2.2 names for `NativeCtx` access. **Trigger row**: a `DEFERRED.md` entry
whose trigger is "a consumer needs typed-connector calls or native-verb mediated calls under
`RESTACT_ISOLATION=process`", whose deliverable is the bidirectional channel with the parent as the
sole locus, and which lifts this refusal in both ADRs at once. Until then, process isolation
advertises `llm-connector` like any other host (the interface links; the capability exists) and a
call under isolation is a refusal the verb can see and the audit records — never a weaker locus.

### D8 — Discovery, descriptor, and the error taxonomy

**Token `llm-connector`**, advertised on its **own** condition: the host implements the `llm`
interface **and** can splice a mediated credential (`RESTACT_EGRESS_ALLOW` configured and the
[ADR-0087] mount in service — the same two facts [ADR-0094] D8 keys on, stated here independently).
`mediated-egress` is a *necessary* condition for the credential, never a *sufficient* one for this
token: a host that offers the embedder surface but links no `llm` interface advertises
`mediated-egress` alone, and a host that links `llm` but registers no embedder route still
advertises `llm-connector` — one token names one independently observable behavior, and absence is
meaningful for each. A component importing `llm` on a host without the token is refused at upload
(`disallowed-import`, the registry's standing rule).

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `llm-connector` | A verb whose world imports the gated `rest-act:plugin/llm` interface may perform one bounded, synchronous, text-only completion per call (`complete`) through a **connector object** of `kind:"llm"` that carries its own explicit `$policy`, naming it by path: `read` in the connector's own policy and on its single secret reference under the runs-as-caller principal is the use-grant (the secret must list the connector back); the host speaks the connector's registered, versioned `provider` wire protocol (the LLM Providers registry; `anthropic-messages/v1` first), splices the credential host-side (ADR-0094) so the verb never names or sees it, and enforces every ADR-0094 egress bound. `complete` is **effectful** (`forbidden-side-effect` from a `function`; deploy refuses a `function` importing `llm`); calls per invocation tree, messages, request bytes, and output tokens are host-capped; under `RESTACT_ISOLATION=process` the call is refused (`typed-call-unavailable-under-isolation`) rather than performed in a worker. Every call **reserves against and reconciles to** the connector's budget root (`<b>/state` CAS'd aggregate — root totals AND per-subject totals in one write — plus `<b>/ledger/<seq>` rows immutable once reconciled), writing as the budget's owner through the ordinary policy gate and confined by enumeration to the running totals, refusing `budget-exhausted` before dispatch when the period's root usd or call ceiling, or the caller's own per-subject total against its sub-ceiling, would be exceeded; usd figures are vendor estimates, labeled. Advertised iff the host links `llm` and can splice a mediated credential — independently of `mediated-egress`. | provisional | [ADR-0095](../decisions/0095-typed-connectors-llm.md) |

**Descriptor.** A verb granted any typed-connector interface reports `networkAccess: "outbound"` in
its descriptor, and the schema's enum description for that value is amended from "allow-listed
outbound HTTP only" to "mediated, typed, allow-listed outbound through connector objects only" — the
value's name stays (the registry's permanence rule), its meaning narrows to what now exists.

**Codes** (beyond [ADR-0094] D9's, which all apply): `connector-kind-mismatch` (422),
`budget-unconfigured` (422), `budget-ungoverned` (403 — `state` writable by a non-owner),
`budget-exhausted` (429 — transient, back off; never retried by the host; names whether the root or
the subject ceiling bound), `llm-model-not-allowed` (403), `llm-provider-unsupported` (422),
`llm-request-too-large` (413), `llm-calls-exceeded` (429 — the per-tree cap),
`typed-call-unavailable-under-isolation` (503), `llm-upstream-error` (502, bounded scrubbed
excerpt), `forbidden-side-effect` (403, the existing code). Every refusal is a structured
`invocation-error`, never a trap.

**Audit.** Each call emits the [ADR-0094] D9 record plus: connector kind, provider, model, meter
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
- **No MCP connectors at the verb tier, and no stdio-MCP anywhere in v1.** An embedder's agent
  plane may reach remote MCP servers through its own executor; a credentialed remote-MCP call is a
  mediated outbound call ([ADR-0094]) on that plane's side. **stdio-MCP connectors are deferred** —
  they would require a credential to exist in a process outside the host, and in v1 no process
  outside the host holds plaintext, by design. Their shape (a host-side stdio proxy, or a
  connector-dedicated audience-bound credential) is a later decision, not a v1 exception.
- **No cross-root budget ceiling**, no currency conversion, no true billing (D6).
- **No typed calls under process isolation, and no parent callback yet** (D7 — refused by name;
  the bidirectional channel is the trigger).
- **No host writes to a budget's ceilings, sub-ceilings, or period length** (D6 — by enumeration).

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
- **Worker-side execution under process isolation** (the draft's first shape). Rejected after
  review: it contradicted [ADR-0094] D2.2 by name and would have moved `resolve()` into the
  re-exec'd worker; v1 refuses under isolation instead, and the parent-callback channel is the
  recorded increment — deferred, not rejected.
- **A host-asserted system actor for budget writes.** Rejected (D6): a write path that skips the
  policy engine is the second kernel both ADRs refuse; the host writes as the budget's owner through
  the ordinary gate, confined by enumeration.
- **An ADR-local vendor enum for `provider`.** Rejected (D3): unversioned commercial wire shapes
  under a permanent token name cannot express a vendor's own API versioning; a registry row family
  can.
- **A `use` policy action for connectors.** Rejected per [ADR-0094] D3.

## Consequences if accepted

- **Implementation surface**: `wit/llm.wit` (the interface + three worlds) and the host-side
  `llm::Host` impl over the [ADR-0094] egress module (server process only; the D7 refusal in the
  worker); the `anthropic-messages/v1` adapter; `granted_llm` on the deployed-verb record and
  descriptor, the deploy-time purity refusal; the per-tree call counter on the shared budget; the D6
  reserve/reconcile as the budget's owner through the policy gate; the quota and audit additions;
  the `llm.complete` js-runner binding (a **real `js_runner.wasm` rebuild + downstream vendored resync**,
  the [ADR-0071]/[ADR-0080] precedent; py-runner may lag per precedent); the `plugin-*-llm` worlds in
  the schema's world enum; the capability-interfaces registry rows (D1's re-disposition + the new
  `llm` row); the `networkAccess` description amendment. Token row + `featureToken` enum (main + two
  vendored copies) + the LLM Providers registry + README index rows land with this proposal; draft
  §-text with the implementing change.
- **Test surface, delivered with the implementation**: an `anthropic-messages/v1`-shaped **stub**
  counterparty on loopback under the [ADR-0094] D5.5 acknowledgement (deterministic,
  credential-free — the consumer's own stub harness is the model); the D4 purity matrix (function
  → `forbidden-side-effect`; deploy refusal); the D6 matrix (reserve refusal at the root usd
  ceiling, the root call ceiling, and — with the root far from exhausted — a subject's own
  sub-ceiling, plus the converse: a subject under its sub-ceiling admitted while the root is
  closer to its own; rollover resetting both tiers of totals; reconcile at tiers 1 and 2;
  expired-reservation fold on both; a concurrent owner `If-Match` writer → 412 and retry; a
  `state` with non-owner `write` refused `budget-ungoverned`; a host write attempting any
  enumerated-out member impossible by construction; a row's birth `$policy` and its immutability
  after `reconciledAt`); the per-tree cap across a compose tree; the [ADR-0094] D7 fixture re-run
  through `complete` (the stub echoes the auth header into its error body; zero occurrences
  anywhere); under `RESTACT_ISOLATION=process` the D7 refusal by name with no worker-side backend
  open (asserted at the process level); byte-identity with the feature absent (zero edits to
  pre-existing tests).
- **Consumer end**: its engine verbs gain a `llm.complete` path for bounded in-frame inference; its
  connector objects carry D2's members; its agent plane creates `<b>/state` at the anchor it chose
  (anchor-scoped, per-agent sub-ceilings) and ledgers its own kinds beside the host's rows; its
  budget panel reads one aggregate and one ledger for every spend kind.
- **Residuals, honest**: (i) usd figures are vendor estimates everywhere — the host can never assert
  a bill; (ii) typed calls are unavailable under process isolation until the bidirectional worker
  channel lands (D7) — a refusal, not a silent gap; (iii) a tier-0 connector bounds calls and bytes but records no money — an owner who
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

1. **Second provider registration** — `anthropic-messages/v1` is the only v1 row; an OpenAI
   chat-completions row is the expected second registration (it covers more gateways) and can land
   as a registry PR beside the implementing change if the project wants both adapters at once.
2. **Per-tree call cap** — a host constant (working figure 4) vs. an env ceiling; this draft prefers
   the constant so the "not a loop" property is not operator-tunable upward.
3. **The bidirectional worker channel** (D7) — whether it is worth scheduling now, given it lifts
   the isolation refusal in both ADRs and unlocks `NativeCtx` access in one change.
4. **`purity` as a member on a connector whose only v1 operation is always effectful** — keep it (the
   framework member, consumed by the embedder's agent plane today and by the next typed interface),
   or omit until a safe-capable interface exists? This draft keeps it: the rule "absent ⇒ effectful"
   is the one worth pinning now.
5. **Rollover semantics** — roll-on-reserve (this draft) vs. a scheduled roll; the former needs no
   timer and is idempotent, the latter gives a panel a predictable edge.
6. **Token placement** — filed in the Registered table as `provisional` at proposal time, matching
   the ADR-0087/0092/0093 precedent rather than the registry's literal "in service" definition; the
   maintainer may prefer the Reserved table until implementation (the same question as ADR-0094's).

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
[ADR-0093]: 0093-remote-mcp-facet.md
[ADR-0094]: 0094-mediated-outbound-call.md

## Amendment (2026-09-02) — budget root ownership, embedder shape adoption, rollover, elevated verbs, completion taint, open questions

The downstream consumer's owner ruled on 2026-09-02 — in the same ruling that accepted [ADR-0087]
and adopted [ADR-0094]'s companion amendment — that this ADR is adopted **with the items below**,
plus dispositions for three of its open questions. They are one corrected rule, four clarifications
that state consumer-side obligations the host does not enforce, and the open-question answers:
**no D-section is rewritten and no decision changes direction**. This ADR's own `Status` stays
`proposed` until the implementing change lands (the [ADR-0093] sequencing).

### 1 — D2: a budget root is bound to the connector by **owner**, not by governing anchor

D2's `budget` row reads:

> The object path of a **budget root** (D6) whose governing anchor ([ADR-0062]) is the same as the
> connector's own. A connector with no `budget` cannot be used for `llm` (`budget-unconfigured`).

**Replaced by:** the object path of a budget root (D6) whose `<b>/state` has the same **effective
`$owner`** as the connector object itself — where the effective `$owner` of a record that carries
its own `$policy` is its own `$owner` ([ADR-0062] resolution step 1), which both of these records
do by D1 rule 1 and D6's `budget-ungoverned` rule, so the check is a **string equality on the two
stored `$owner` values**. (An object with no own `$policy` resolves `owner` matchers against the
nearest marked anchor's `$owner`, [ADR-0062] step 2; no connector and no budget `state` may be in
that state.) A connector with no `budget`, or one whose budget `state` resolves to a different
owner, cannot be used for `llm` (`budget-unconfigured`, unchanged).

Why: the anchor rule refuses layouts it was never aimed at. A budget root that is **itself** a
marked (`inherit:true`) anchor — the shape the downstream consumer already deploys, and the shape
D6's own birth idiom encourages — has no governing anchor above it in the sense a literal
same-anchor comparison tests, so a connector under a workspace anchor plus a budget at a marked
root beneath it fails the comparison even though **one principal owns both**. Ownership equality is
the property the rule was protecting (nobody bills a stranger's ceiling; no cross-owner budget), it
is decidable on the two records the host already reads, and it admits both layouts. Nothing else in
D2 or D6 changes: `state` must still carry its own `$policy` with `write`/`delete` owner-only
(`budget-ungoverned`), and the host still never creates it.

### 2 — Context and D6: the embedder **adopts** this object shape; it does not co-exist with another

Context promises "every token spent landing on the **same spend plane** as the embedder's own agent
turns", and D6's "Embedder-enforced" paragraph has the embedder's own spend kinds "ledger into the
**same** `<b>/state` and `<b>/ledger/<seq>` through the ordinary data plane". Read as describing a
*merge* of two pre-existing ledgers, that is wrong. Stated plainly:

> There is **one** `state` shape and **one** row shape — D6's, exactly as written: usd micros as
> decimal-integer strings, `bySubject`, `subCeilings`, `nextLedgerSeq`, and rows at the
> pre-increment sequence. An embedder that already keeps a ledger of another shape (other member
> names, other units, another row-key discipline) **migrates to this shape** as the act of adopting
> the feature. "One spend plane" is a post-migration property, not an automatic consequence of
> turning the token on.

The only latitude D6 grants over the object's **shape** is this: **the host places no meaning on
`kind` values it did not write**. Member names, units, the period discipline, and the sequence
discipline are host-read and are not embedder-variable. (Concretely, at the time of this ruling the downstream
consumer's own ledger spells money as JSON *numbers* in dollars under different member names, and
keys rows by its own counter — so for that consumer the migration is real work, scheduled with the
feature rather than assumed away by it.)

### 3 — D6: rollover is a property of the object, so **every** writer applies it

D6 specifies rollover from the host's side only — the `periodStart`/`periodSeconds` row ("On a
reserve at or past `periodStart + periodSeconds`, the host rolls over under the same CAS: …") and
reserve step 1 ("roll the period if due"). With two writers on one object, that leaves a hole:
during any period in which **no** verb-tier typed call happens, the embedder's own CAS'd writes
accumulate into a period that has already expired, and the ceiling then silently governs more than
one period's spend.

> **Any writer** — the host on a reserve, or the embedder on any of its own CAS'd writes to
> `<b>/state` — that observes `now ≥ periodStart + periodSeconds` MUST apply the **identical**
> rollover formula D6 states, in the same CAS write, **before** applying its own deltas.

The formula is unchanged and is not restated here; D6's row is its single home. Confinement by
enumeration is likewise unchanged: `periodStart` and `lastPeriodSpentUsdMicros` are already inside
the host's enumerated write set, and `periodSeconds`, `ceiling*` and `subCeilings` stay owner-only
data-plane members for both writers. **Open question 5 is untouched**: rollover stays *lazy*
(applied by a writer that finds the period expired) rather than scheduled on a timer, exactly as
the draft prefers; what this item changes is not *when* the lazy trigger fires but *who* honors
it — every writer on the object, not the host alone.

### 4 — D6.5: an elevated (`runs_as=owner`) verb importing `llm` makes its `execute` policy the spend policy

D6.5 settles billing under an authority switch:

> The **billed principal is the real caller** — under `runs_as=owner` ([ADR-0044] rule 4) the
> connector `read` is evaluated for the switched frame, but `principal` on the row and the
> sub-ceiling consulted are the real caller's, exactly as quota already works.

The consumer-side consequence, stated because it is not visible at the call site: since the
connector `read` use-grant is evaluated for the **switched** frame, an elevated verb that imports
`llm` spends the *owner's* connector on behalf of **every principal its own `execute` list
admits** — that list, not the connector's `read` list, is the effective spend policy for calls
through it. Embedders therefore deploy such verbs with an `execute` narrowed to exactly the
principals they mean to hand the credential to, and never add an `llm` import to an **existing**
elevated verb without re-reading its `execute` list first.

Host behavior is unchanged — this is the [ADR-0044] idiom working as designed, and the row still
names the real caller. It is recorded here because an embedder that already runs elevated verbs for
unrelated reasons (a ledger appender, an outbox enqueuer) can widen a credential's reach by adding
one import to one of them.

### 5 — D3: the embedder owns provenance and taint of completion text on its side of the boundary

D3 fixes the host's obligation:

> The completion `text` is **opaque untrusted data** to the verb and to everything downstream — the
> host never interprets, parses, or executes it, and a verb that renders it does so under the same
> presentation-catalog rules as any other string.

What that sentence does **not** create is any provenance marking. There is no verb-tier equivalent
of an agent-plane read-taint latch, and this ADR does not add one: a verb that reads a completion
and writes it into an object is writing model-authored content, and the host stamps nothing on that
write, publishes nothing distinguishing about it, and cannot tell a later reader where the bytes
came from. **Provenance and taint on the embedder's side of the boundary are the embedder's**, and
an embedder that runs such a latch on its agent plane owes its own trust-boundary record a decision
about what a verb-tier completion means there. Recorded so the absence is a stated non-guarantee
rather than an assumed one.

### 6 — Open-question dispositions (2, 3, 4)

- **Open question 2 — the per-tree call cap** (a host constant vs. an env ceiling): **the
  constant**, as the draft prefers. "A tree is not an agent loop" stays a host fact rather than an
  operator-tunable one; an operator who could raise it could turn a bounded tree into a loop
  without any record changing.
- **Open question 4 — keep `purity` on the connector**: **kept**, as the draft prefers. The rule
  worth pinning now is "absent ⇒ effectful", and the member is already consumed by the embedder's
  agent-plane executor; that it cannot widen `llm.complete` (D4.1) is the point, not an argument
  against carrying it.
- **Open question 3 — the bidirectional worker channel**: **remains deferred**, and is named here
  as the single increment that lifts *both* refusals in one change — typed calls under
  `RESTACT_ISOLATION=process` (D7) and `NativeCtx` mediated calls ([ADR-0094] D2.2 and its own open
  question 4). Its `DEFERRED.md` trigger row stands exactly as D7 describes it. Until it lands, the
  isolation answer stays a named refusal, never a weaker locus.

Open questions 1, 5 and 6 are untouched and remain the maintainer's.

### 7 — The consumer's spend-plane home, recorded as an embedder convention

The downstream consumer's owner ruled (its north-star agent-harness plan, ruling 5) that its budget
home is **one anchor-scoped root per workspace — `ws/<wsid>/budget` — with per-agent
`subCeilings`**, rather than a budget root per agent. Recorded here because D6's `subCeilings` and
`bySubject` were designed for exactly that layout, and this ADR's "Consequences if accepted"
already anticipates it ("its agent plane creates `<b>/state` at the anchor it chose
(anchor-scoped, per-agent sub-ceilings)").

This is an **embedder convention, not a host rule**. The host neither knows nor enforces a budget's
position: item 1's owner-equality rule admits a per-workspace root and a per-agent root alike, and
a different embedder may choose either. It is stated so that "one spend plane" has a concrete
address in the consumer's tree and so that the migration in item 2 has a destination.

### 8 — D4.1's deploy-time refusal is a wasm-component-only mechanism (T24b.73 fix round 1, 2026-09-02)

D4 decision 1's two halves — "a `function` frame calling it receives `forbidden-side-effect`" (403,
runtime) and "deploy rejects (`400`) a `function` whose world imports `llm`" (400, deploy-time) —
read as though both apply uniformly to every verb. They do not, and the gap is structural, not an
oversight to close later:

- The **400 deploy-time half** applies only to a **wasm-component module**, whose own declared
  import set is a per-verb fact `validate_function_llm_purity` can check at deploy.
- A **source-language (script) verb** (T24b.73's js-runner, and any future interpreted runtime)
  compiles against a **shared runner world** — one binary's import set serves every verb of that
  language. That set is not a per-verb fact, so there is nothing to check at deploy: applying the
  same declared-import test there would refuse every function-kind verb of that language outright,
  whether or not it ever calls `llm.complete`. A source verb **cannot** declare the import
  individually, by construction — there is no per-verb deploy-time signal for this rule to gate on.
- The **403 runtime half** is therefore the sole D4.1 producer for a source-language `function`/
  `view` verb, using the same D8 code (`forbidden-side-effect`) the wasm-component path would also
  produce if its deploy-time refusal were somehow bypassed. Nothing about the refusal a caller
  observes differs by verb origin — only whether it can additionally be caught at deploy.

No host rule changes: this records, for the avoidance of doubt at the next language integration,
that "deploy rejects a function whose world imports llm" was always implicitly scoped to a language
whose runtime world is decided per-verb, and a shared-runner language settles for the runtime half
alone.
