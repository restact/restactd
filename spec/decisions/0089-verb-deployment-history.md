---
status: accepted
amends: [30]
summary: >-
  A DeploymentRecord keeps a bounded newest-first ring (10) of superseded hash triples plus deployed-by and timestamps, readable at GET :verb/history and restorable by POST :verb/rollback with an expected-echo of the target triple. Rollback mirrors the ADR-0060 write ACL and, uniquely, skips the object-binding gate's ancestor-ownership check. Advertised as verb-history.
---
# ADR-0089 — Verb deployment history and rollback (feature `verb-history`)

- Feature token: `verb-history` (Specification Required registry addition)
- Extended by ADR-0108 D9 (`If-Match` on rollback) and ADR-0109 D6 c / D9 (rollback of
  lifecycle-hook code is owner-only; `deployedVia`).

## Context

A downstream consumer needs a verb-lifecycle UI: who deployed what, and a way back from a bad
redeploy. Deployment is amnesiac: one `DeploymentRecord` per (path-pattern, verb) key, overwritten
in place on every redeploy (`put_deployment` is map.insert / PG upsert) — no prior state is
retained. Three consequences:

1. **A bad redeploy is unrecoverable in place.** The blob store is content-addressed and
   write-once on all three backends, and old blobs survive redeploy (no deletion path, no GC).
   The bytes of every prior version are still on disk; **nothing remembers which they were.**
   Rollback is therefore metadata-only — but only if the metadata starts existing.
2. **Deployer identity is captured nowhere.** Under [ADR-0060] D2 a non-owner redeploy preserves
   the original owner and records the actual deployer in no field, no log, no event. The
   [ADR-0087] D8 audit line is a log line, not a queryable resource.
3. **`created_at_unix` is a trap**: it is reset to now() on EVERY record rewrite including
   policy/props edits (all manage operations route back through `deploy()`), so it means "last
   rewrite," not creation.

Code binding is by hash and comes in two shapes: a wasm verb binds `sha256` = the component blob
(`source_sha256` = None); a source-language verb binds `sha256` = the SHARED runner component,
`source_sha256` = the user-source hash, `source_media_type` selecting the runner — so "a prior
version" is a **hash triple**, never a single hash.

## Decision

**D1 — additive history on `DeploymentRecord`, no new store-trait surface.** Four new fields, all
`#[serde(default)]` (absent on old records, never a migration):

- `deployed_by: Option<String>` — the authenticated subject that performed the **current**
  deployment (the actual redeployer under [ADR-0060] D2, which may differ from the preserved
  `owner`). `None` when the deploy was anonymous.
- `first_deployed_at_unix: Option<u64>` — set once at fresh-key creation, carried forward
  **verbatim** on every rewrite. `created_at_unix` is left untouched (it means "last rewrite").
- `code_deployed_at_unix: Option<u64>` — refreshed **only** when the effective code identity
  changes; a policy/props/meta rewrite carries it forward.
- `history: Vec<DeploymentHistoryEntry>` — newest-first bounded ring, default empty.
  **`HISTORY_LIMIT = 10`.** Each entry holds the superseded version's full hash triple
  (`sha256`, `source_sha256?`, `source_media_type?`), its `kind`, who deployed it, when its code
  landed (absent for records predating this ADR), and when it was superseded.

On the wire these are camelCase: `deployedBy`, `firstDeployedAtUnix`, `codeDeployedAtUnix`,
`sourceSha256`, `sourceMediaType`.

**D2 — capture point and push rule.** The entry is captured at the existing prior-record read in
`deploy()`/`deploy_source()` (the `prior_props` hook — the one cross-deploy state carry that
already exists). An entry is pushed **iff the effective code identity changed**; policy/props/meta
edits that route through `deploy()` never push. A rollback (D4) pushes like any other code change
— the rolled-back-from state enters history, so roll-forward is just another rollback.

"Effective code identity" is **not** the triple compared verbatim. For a source-language verb,
`sha256` names the SHARED RUNNER (host-integrity infrastructure, re-registered at startup,
independent of any verb's deploy); comparing it would make the next `PUT :verb/policy` after any
runner rebuild look like a code change (a phantom push, `deployed_by` overwritten, the code
timestamp reset). So: when EITHER side is source-backed (`source_sha256.is_some()`), the
comparison is `(source_sha256, source_media_type)` only; otherwise it is `sha256` alone. A
representation change (wasm↔source) is still detected, since `source_sha256` flips between
`None`/`Some`.

**D3 — history read: `GET /act/{path}:verb/history`.** A registered property in `property_op`'s
(prop, method) dispatch. Response: the current triple + `owner` + `deployedBy` +
`firstDeployedAtUnix` + `codeDeployedAtUnix` + the entries array. Never blob bytes. **Gated on the
registration's `write` policy** (401/403 split mirroring the property plane): history exposes
principal subjects and code-evolution metadata — deployment-plane facts; anyone entitled to
replace the code may see its lineage, execute-only principals may not.

History is a READ, so it resolves the same way `GET :verb/code` does: up the ancestor walk to the
effective (possibly wildcard-inherited) definition via `resolve_defining_route`. `rollback` is
write-like (D5 mirrors the shadow-on-write semantics of `PUT :verb/code`), so a route with no
EXACT registration of its own has no ring to roll back, and refusing there is correct.

**D4 — rollback: `POST /act/{path}:verb/rollback`.** The body is an **expected-echo of the target
entry's full hash triple** — `{sha256, sourceSha256?, sourceMediaType?}` — the TOCTOU rail: the
echo must match an entry currently in the ring, or the request refuses `409` — a concurrent
redeploy that shifted history invalidates a stale click. Semantics by shape:

- **wasm verb** (`source_sha256` absent): rebind `code` to the prior blob. `get_blob` re-verifies
  the content address on read (FsStore + PG), so a corrupted or missing blob fails loud. The
  rebuilt record's `source_media_type` is explicitly `"application/wasm"`, never copied from the
  current live registration (otherwise rolling a source-backed verb back to an older wasm entry
  would pair `source_sha256: None` with a stale `"text/javascript"`).
- **source-language verb**: re-run the source-deploy path with the stored prior source against
  the **CURRENT** runner registered for its `source_media_type` — never resurrect the prior
  runner blob. Runners are host-integrity artifacts pinned via `RESTACT_*_RUNNER_SHA`; the
  semantic unit of a source verb is its source. If the stored source cannot be retrieved, the
  rollback fails loud.

The rebind **routes through `deploy()`/`deploy_source()`** — never a direct record write — so it
hits `registry.insert` and `coordinator.notify_registry_change(route)` (a direct write would leave
PG peer nodes serving old code), is **quota-metered like any deploy**, and is registered in
`property_op`'s `is_verb_mutation` list so the [ADR-0030]/[ADR-0079] object-binding gate applies
— an unregistered verb-mutating (prop, method) pair silently skips that gate.

**Rollback exemption.** Rollback is exempt from the object-binding gate's ancestor-ownership requirement, under
`strict` (`implicit` is not coupled). Without the exemption a
write-granted non-owner could read history yet never act on it, leaving no human remediation path
for a verb deployed onto an object the human does not own. The gate exists to stop a caller
introducing NEW code onto a path it does not own; rollback structurally cannot, because its target
is an expected echo of a triple already in that route's own ring, matched exactly. The worst a
write-granted non-owner can do is re-activate a prior, already-visible, attributed and reversible
version of the same verb — a strictly smaller capability than deployment (`PUT :verb/code`,
`POST /act/modules`), which stays ancestor-ownership-gated. Only that single branch (the ancestor
exists, but the caller does not own it or may not write it) is exempted: rollback still clears the unbound/root exemption, the
wildcard-rooted outright refusal, and the missing-ancestor existence check. Implemented as an `enforce_ancestor_ownership` flag on
`object_binding_gate`, passed `false` only by `property_op`'s `("rollback", POST)` arm.

**D5 — ACL: the full [ADR-0060] D1+D2 mirror.** Rollback requires the registration's `write`
policy with the 401/403 split; refuses a non-owner caller when `reg.runs_as_owner` **and** when
`reg.invoker_grant`; never changes `owner`, never changes policy, and accepts **no**
policy-shaping parameters — the route rebinds code and nothing else. The same refusals apply to
lifecycle-hook code (owner-only — ADR-0109 D6 c). Under a coupled object-binding mode, a caller who
may not read the object gets `409` `object-binding`, the answer for an absent object, for each of
these refusals ([ADR-0030](0030-object-binding-modes.md)).

**D6 — the `verb-history` feature token.** Minted in the feature-token registry (provisional),
mirrored in `openapi/x-restact-extension.schema.json`'s enum, emitted **unconditionally** from
discovery (the `identity-invoker` static-list pattern). The normative text for the two routes is
the Objects draft §verb-history and `spec/registries/verb-property-names.md` (`history`/`rollback`).

**D7 — durability caveat.** History is deployment metadata, not an archival guarantee:
`POST /admin/reset` and checkpoint-restore destroy/replace blob stores, after which an entry may
name a blob that no longer exists. Rollback then fails loud with **`409 conflict`** (not `500`: a
purged blob is an EXPECTED state, not a server malfunction), reusing the stale-echo refusal's
status/`restact_code`; the `detail` string distinguishes "stale echo" from "that version's bytes
are gone". No GC/refcount change: blobs remain immortal-by-omission.

## Alternatives considered

- **A new store-trait history method + PG migration** — cleaner separation; rejected: three-backend
  surgery plus a migration to hold a small bounded list the record's `#[serde(default)]` idiom
  already carries, and every read/write site would need a second store call.
- **Unbounded history** — rejected on the FsStore rewrite amplification (Consequences).
- **Commit nouns / a deployment log resource** — YAGNI at single-host scale; the additive fields
  are the forward-compatible primitive.
- **Attribution via audit log line** (the [ADR-0087] D8 shape) — not queryable, not ACL-filtered,
  not UI-legible.
- **Rollback by client re-upload** — nobody kept the bytes, it ships blob bytes both ways, and it
  loses the echo rail: a re-upload cannot atomically assert "this was version N-1."
- **History read gated `manage`/owner-only** — would hide lineage from exactly the delegated
  maintainers D2 admits to redeploy; `write` is the authority that can already change the code.
  Gating looser (execute/read) is rejected: subjects and code-evolution metadata are
  deployment-plane facts, not content.

## Consequences

- FsStore's manifest is a whole-file rewrite serializing every route's record on each deployment —
  the reason the ring is **bounded**: ≤ 10 entries (~0.3 KB each) adds ≤ ~3 KB per route to every
  deploy's rewrite. Deeper archaeology is what backups are for.
- Zero migration on any backend; records predating this ADR read back with empty history and absent
  stamps — a route shows lineage only from its first post-upgrade code change.
- Anonymous hosts record `deployed_by` absent; attribution is never fabricated.
- Rollback is O(metadata) — no blob copy, no client round-trip of code bytes.
- **The ring never duplicates the live state.** `apply_history` removes, after every mutation, any
  entry whose code identity equals the record's own live identity, so echoing the CURRENT live
  triple always `409`s, never a silent no-op, regardless of rollback depth.
- **Rollback restores prior CODE under the CURRENT declaration.** Kind, limits, `allowed_calls`,
  grants and policy are the LIVE registration's (D5), so a rolled-back program can fail at runtime
  against a compose target the current `allowed_calls` no longer permits. This mirrors
  `replace_code`/`replace_source` exactly and is not a new hazard.

[ADR-0030]: 0030-object-binding-modes.md
[ADR-0060]: 0060-verb-redeploy-write-acl.md
[ADR-0079]: 0079-fresh-key-deploy-authorization.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
