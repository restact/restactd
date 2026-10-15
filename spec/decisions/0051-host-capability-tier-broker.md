---
status: rejected
summary: >-
  Rejected: a generic brokered capability interface with a provider namespace, its own grant bands and a second authorization kernel. The outbound problem is solved by ADR-0087 (secrets backend), ADR-0094 (mediated outbound call) and ADR-0095 (typed connectors). Seven salvaged design inputs are recorded here.
---
# ADR-0051 — Host capability tier: a brokered, gated provider model (the `capability` interface)

## Why it was declined

Nothing here was implemented (there is no `wit/capability.wit`, no broker, no `host-capabilities` token). No later ADR replaces this design; the outbound problem it addressed is solved by [ADR-0087](0087-secrets-backend-and-mediated-mount.md) (secrets backend), [ADR-0094](0094-mediated-outbound-call.md) (mediated outbound call) and [ADR-0095](0095-typed-connectors-llm.md) (typed connectors).

On the merits, the design imports three structures the rest of the protocol does not have: a **provider namespace outside the object-and-verb tree** (draft §Protocol Overview: one organizing structure); a **second authorization kernel**, with grant bands, a deployer-gated grant evaluator and a `POST …:verb/grants` approval route alongside canonical `$policy` (draft §Authorization: one canonical policy model); and a **refusal of the layered-WIT door** that concepts.md §6 and draft §wit-contract already provide for exactly this purpose, a new individually gated interface per ability bound to its own feature token. Its scope-glob grant strings (`http: ["https://*/*"]`, `secrets: ["stripe/*"]`) were a policy language parallel to the canonical matchers rather than an expression of them. See [ADR-0079](0079-fresh-key-deploy-authorization.md) for the posture taken since: expose existing authority, never mint a second kernel.

The problem itself is not rejected: a verb still cannot reach outside the system except through the gated interfaces above.

## The rejected design, in one paragraph

One generic gated WIT import (`cap.invoke(provider, op, json)`) routing to operator-installed providers through a host-side `CapabilityBroker` acting as the single policy enforcement point, with a deploy-time grant manifest, grant bands and an approval route. Everything in that paragraph is rejected.

## Salvage: the parts a future design should reuse

Each is independently sound and was reused or remains available as a design input for any per-ability gated interface.

1. **The SSRF / egress-allowlist verification list.** Deny-by-default reach; an in-list URL admitted and an out-of-list one refused with a distinct code; link-local and cloud-metadata addresses blocked. Any egress ability needs exactly this list on day one. Consumed by ADR-0094.
2. **Safe/effectful purity classification.** Every outbound operation is classed `safe` (side-effect-free, cacheable) or `effectful`; a `function` frame may call only `safe` ops, an `effectful` call from a function is `403 forbidden-side-effect`, and deploy rejects a function whose declared set includes an effectful op. This is the existing C2 rule (draft §Verb invocation) extended to a new surface. Consumed by ADR-0095 D4.
3. **The Tier-0/1/2 metering ladder.** Tier 0 = what the host can always observe with zero provider cooperation (call count, wall time, bytes, concurrency); Tier 1 = an operator cost weight over the Tier-0 primitives, which makes an uncooperative back end fully metered by proxy; Tier 2 = a cooperating provider's self-reported usage, overriding the estimate. **Safety bounds** (rate, wall-time, concurrency caps) need no cooperation and never degrade; only **accounting accuracy** benefits from it. Reserve-then-reconcile debits a conservative estimate before the call and trues up after. Consumed by ADR-0094 (Tier 0) and ADR-0095 D5.
4. **Destination-affinity secret injection.** A secret is never handed to the guest: the verb emits a reference (`${secret:stripe/key}`), the host resolves it, and it is injected **only** for a destination within the verb's own egress allowlist, ideally with per-secret affinity so `stripe/key` can only ever travel to `api.stripe.com`. Injection-only (no raw read) plus scoped egress makes exfiltration structurally impossible rather than merely disallowed. Consumed by ADR-0087 and ADR-0094 D4.
5. **Stable error taxonomy, recoverable denials.** Denials are recoverable results, never traps, with stable codes chosen so each maps to a distinct caller fallback: not-granted (permanent), pending (maybe after approval), provider-unavailable (permanent on this host), scope-denied (a bug, don't blind-retry), quota or budget exhausted (transient, back off), and upstream operational errors (retry per provider). Uncaught, they surface as RFC 9457. A required capability that cannot be granted fails the deploy fast. ADR-0094 follows this discipline.
6. **Process isolation: the worker calls back to the parent.** Under process isolation (ADR-0019) the worker must not get raw egress or secret access. It asks the parent over the existing IPC to perform the call, so the parent stays the sole enforcement point and the sandbox boundary holds. Metering for worker-side calls debits the parent's counters.
7. **Blocking I/O.** An external call holds a blocking-pool slot for its round-trip. It is bounded short-term by a hard per-call wall-time that counts against `RESTACT_MAX_WASM_INFLIGHT`, and long-term by the WASI 0.3 async upgrade the WIT anticipates. An external call is also an effect `atomic-invocation` (ADR-0046) cannot roll back.
