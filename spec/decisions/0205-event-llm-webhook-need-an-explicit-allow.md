---
status: accepted
amends: [23, 24, 25, 39, 95]
summary: >-
  An omitted grant flag grants object and compose and withholds event, llm and webhook, for a component and a script
  alike. A replacement that omits a flag keeps the stored grant. deny is accepted for all five flags; allow for a
  capability the host does not implement is 400. The deploy answer lists what the verb holds and names each
  capability withheld for want of a flag.
---
# ADR-0205 — `event`, `llm` and `webhook` need an explicit `allow` (restactd#2252)

**Status.** Accepted 2026-12-18; the rule was ruled by a maintainer on restact/restact#295, 2026-12-17 ·
**Date:** 2026-12-18 · **Amends:** ADR-0023, ADR-0024, ADR-0025, ADR-0039, ADR-0095 (what an omitted grant flag
means) · **Feature token:** none; this changes existing behavior · **Driven by:** restactd#2252, restact/restact#295 ·
**Relates to:** ADR-0161 (the verify-gated `llm` rule becomes the general one), ADR-0193 (seed manifests already
state every grant). No `wit/` or x-restact schema change; the draft change is restact/restact#324.

## Context

`POST /act/modules` takes one grant flag per gated capability, each `allow` or `deny`. An omitted flag granted
`compose`, `object`, `event` and `llm` (a script got `llm` only where the host offered `llm-connector`). A
script declares no imports of its own: it runs in a shared runner that imports every interface. So a script
deployed with no flag held the widest grant with the least said, and every capability added later would have
reached every verb whose deployer never mentioned it.

The capabilities are not alike. `object` and `compose` stay inside the server, bounded by policy and by the
declared call graph. `llm` and `webhook` spend money and send data to a third party, and `event` reaches
subscribers and can start other verbs. An import is the author asking for a capability; the flag is the deployer
agreeing to it, and the deployer is often not the author.

## Decision

**D1. The omitted-flag rule depends on the capability and is the same for every verb.** `compose` and `object`
are granted when the flag is omitted or `allow`. `event`, `llm` and `webhook` are granted only with `allow`;
an omitted flag withholds them, as `deny` does. A capability added later follows the second rule.
(`write_rules::Grants::resolve`.)

**D2. A flag never adds an import.** `allow` for a capability the code does not declare is accepted and grants
nothing. The effective grant stays the recorded one AND the code's imports.

**D3. A replacement that omits a flag keeps the stored grant.** A deploy to a route that holds a verb resolves
each omitted flag against the record, granted or withheld, inside the verb's critical section; only a stated flag
changes it. D1 applies where the record holds no decision for the capability: at the deploy that creates the verb,
and at a replacement whose code declares a capability no earlier deploy of the verb declared. So the record lists
the capabilities it holds a decision for: `DeploymentRecord.grants_held` names, by flag, each capability some
deploy's code declared, and every code write adds what the new code declares.

`PUT :verb/code`, a rollback and a policy write change no grant, as before: they carry the recorded grants forward
unchanged, so a deployment's `allow` or `deny` for a capability the code did not yet import still decides when a
later code write adds the import.

**D4. Stored verbs keep the grant they were deployed with.** A record written before `grants_held` existed holds a
decision for each capability its current code imports, so a script or component stored with `event` or `llm`
granted still holds it at load, and a replacement that omits the flag keeps it. Its recorded grant for a capability
its code never imported is the old default and not a decision: the first code or policy write replaces it with D1's
answer, so a later code write that adds an `llm` import to such a verb is not granted `llm` by a default nobody
chose. Nothing running changes; a fresh deploy without the flag does.

**D5. `deny` is always accepted; `allow` for an unimplemented capability is refused.** `deny` is accepted for
all five flags. This host has no `webhook` capability, so `webhook=allow` is `400 invalid-input` naming the
parameter; `llm=allow` is the same on a host that does not offer `llm-connector`. Nothing is deployed, so the
deployer learns the verb cannot work here. One request that sends `deny` for everything a verb does not need
works on every server.

**D6. The deploy answer says what happened.** The `201` body's `imports` lists the interfaces the verb holds:
its declared imports less each gated interface withheld, for a component as for a script. `warnings` gets one
string per declared capability withheld because its flag was omitted. Two cases are left out because nothing
could have been granted: `event` and `llm` on a function (C2 and ADR-0095 D4 refuse both), and `llm` on a host
without `llm-connector`. Discovery and `meta` list the same interfaces. A component's `world` there still
names the world it targets, from its declared imports, so a verb that keeps declared call edges with `compose`
withheld stays valid against the x-restact schema.

**D7. A refusal names the flag.** A call through a capability the frame does not hold is `403 forbidden` with a
detail that names the grant flag. A frame's set is its own grants narrowed by every verb above it in the call
tree, so the detail says which of the two withheld it: the verb's own deployment, or a verb that composes it. It
names no other verb.

**D8. Clients.** `restact deploy` takes `--allow CAP` beside `--deny CAP`, and both accept `webhook`. The
bridge's `deploy_verb` takes `"allow"` or `"deny"` for `event`, `llm` and `webhook`. Both print the host's
warnings. The bridge's owner-and-`llm` warning fires only when the deploy grants `llm`.

## Consequences

- This is a breaking change with no feature token. A deploy that relied on the old default for `event` or `llm`
  now stores a verb whose publish or completion is refused `403`, and its deploy answer says so. The tests,
  scripts, examples and guides in this repository that relied on it now send the flag.
- Every script action deployed without an `event` flag carries the `event is withheld` warning, since a script
  declares everything its runner imports. That is the point: the deployer is told.
- `restact deploy` no longer warns that a redeploy would reset a withheld capability, because it does not.
- A seed manifest already states every grant (an absent member is `deny`), so seeding is unchanged.
- A downstream embedder that deploys verbs which publish events adds `event=allow` when it takes this version.

## Alternatives considered

- **Omitted grants everything** (the old rule). Rejected for the reasons in Context.
- **Omitted denies everything.** Nearly every verb uses `object`, so the flag would be on almost every deploy with
  no matching gain.
- **A different rule for a component**, whose import already names the capability. Rejected: the import is the
  author's request and the flag is the deployer's consent, and one rule for every language is easier to hold.
- **Keep the stored grant by reading only the previous code's imports.** Rejected: a code-only replacement that
  drops an import and a later deploy that restores it would lose a grant the deployer gave, so the record keeps
  the list of capabilities it holds a decision for.
