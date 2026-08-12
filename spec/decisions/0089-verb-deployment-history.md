# ADR-0089 — Verb deployment history and rollback (feature `verb-history`)

- Status: accepted 2026-08-11 — implemented on branch `verb-history-impl`,
  [PR #71](https://github.com/cognitivegears/restact/pull/71) (T19.11): the four additive
  `DeploymentRecord` fields + `apply_history`'s push rule (D1/D2), `GET :verb/history` and
  `POST :verb/rollback` on the verb-property plane (D3/D4), the full ADR-0060 D1+D2 write-ACL /
  runs-as-owner / invoker-grant mirror on rollback (D5), the unconditional `verb-history` discovery
  token (D6), and the draft §Verb declaration (deployment profile) normative text +
  `spec/registries/verb-property-names.md` `history`/`rollback` rows, landing with this
  implementing change per the ADR's own sequencing note. 22 new host-crate tests (9 unit, on
  `DeploymentRecord::apply_history`; 16 HTTP-level, including a manually-verified-red membership
  guard on `is_verb_mutation`; 1 cross-node peer-notification convergence test). **Merge is
  pending** — opened during a repo CI outage (an account billing failure refuses jobs at start), so
  local `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` (550
  host-crate / 295 mcp / 1 doctest, all passing) stand in as the evidence; the PR body carries the
  full local-verification transcript.
- Date: 2026-08-11
- Feature token: `verb-history` (new; Specification Required registry addition)

## Context

This is an incoming ask from the downstream consumer (`cognitivegears/tabularasa`, its M19
verb-lifecycle milestone), whose owner approved this text on 2026-08-11. File:line cites below
are at rev `e823d18`.

Deployment is amnesiac: one `DeploymentRecord` per (path-pattern, verb) key
(`host/src/store.rs:40-108`), overwritten in place on every redeploy (`put_deployment` is
map.insert / PG upsert) — no prior state is retained anywhere. Three consequences:

1. **A bad redeploy is unrecoverable in place.** The blob store is content-addressed and
   write-once on all three backends (FsStore `blobs/<sha>.wasm` early-returns on exists,
   `host/src/store.rs:1258-1264`; MemStore `or_insert_with`; PG `ON CONFLICT DO NOTHING`), and
   old blobs survive redeploy — no deletion path, no GC. The bytes of every prior version are
   still on disk; **nothing remembers which they were.** Rollback is therefore metadata-only —
   but only if the metadata starts existing.
2. **Deployer identity is captured nowhere.** Under [ADR-0060] D2 a non-owner redeploy
   preserves the original owner and records the actual deployer in no field, no log, no event.
   The [ADR-0087] D8 audit line is a log line, not a queryable resource — insufficient for
   UI-legible attribution.
3. **`created_at_unix` is a trap**: it is reset to now() on EVERY record rewrite including
   policy/props edits (`host/src/wasm_exec/deploy.rs:181,366`;
   `host/src/wasm_exec/manage.rs:56/85/114` all route back through `deploy()`), so it means
   "last rewrite," not creation.

Code binding is by hash and comes in two shapes: a wasm verb binds `sha256` = the component
blob (`source_sha256` = None); a source-language verb binds `sha256` = the SHARED runner
component, `source_sha256` = the user-source hash, `source_media_type` selecting the runner —
so "a prior version" is a **hash triple**, never a single hash
(`host/src/wasm_exec/manage.rs:120-126` already guards against rebinding only `sha256` on a
source verb).

## Decision

**D1 — additive history on `DeploymentRecord`, no new store-trait surface.** Four new fields,
all `#[serde(default)]` (the record's established additive idiom; absent on old records, never
a migration):

- `deployed_by: Option<String>` — the authenticated subject that performed the **current**
  deployment (the actual redeployer under [ADR-0060] D2, which may differ from the preserved
  `owner`). `None` when the deploy was anonymous.
- `first_deployed_at_unix: Option<u64>` — set once at fresh-key creation, carried forward
  **verbatim** on every subsequent rewrite. `created_at_unix` is left untouched (it means
  "last rewrite"; this ADR documents that rather than repurposing it).
- `code_deployed_at_unix: Option<u64>` — refreshed **only** when the effective hash triple
  changes; a policy/props/meta rewrite carries it forward.
- `history: Vec<DeploymentHistoryEntry>` — newest-first bounded ring, default empty.
  **`HISTORY_LIMIT = 10`.** Entry shape (all-fields-serialized, options honest-absent):

  ```
  { sha256, source_sha256?, source_media_type?, kind,
    deployed_by?, code_deployed_at_unix?, superseded_at_unix }
  ```

  i.e. the superseded version's full hash triple, its kind, who deployed it, when its code
  landed (absent for records predating this ADR — the `created_at_unix` trap, stated, not
  papered over), and when it was superseded.

**D2 — capture point and push rule.** The entry is captured at the existing prior-record read
in `deploy()`/`deploy_source()` (the `prior_props` hook,
`host/src/wasm_exec/deploy.rs:158-166` / `345-352` — the one cross-deploy state carry that
already exists). An entry is pushed **iff the effective hash triple changed**; policy/props/meta
edits that route through `deploy()` never push (otherwise every metadata touch would spam the
ring). A rollback (D4) pushes like any other code change — the rolled-back-from state enters
history, so roll-forward is just another rollback.

**D3 — history read: `GET /v1/{path}:verb/history`.** A new registered property in
`property_op`'s (prop, method) dispatch. Response: the current triple + `owner` +
`deployed_by` + `first_deployed_at_unix` + `code_deployed_at_unix` + the entries array. Never
blob bytes. **Gated on the registration's `write` policy** (401/403 split mirroring the
property plane): history exposes principal subjects and code-evolution metadata — deployment-
plane facts; anyone entitled to replace the code may see its lineage, execute-only principals
may not. (Alternative gates recorded under Alternatives.)

**D4 — rollback: `POST /v1/{path}:verb/rollback`.** Body is an **expected-echo of the target
entry's full hash triple** — `{sha256, source_sha256?, source_media_type?}` — the TOCTOU rail:
the echo must match an entry currently in the ring, or the request refuses (409-class) — a
concurrent redeploy that shifted history invalidates a stale click. Semantics by shape:

- **wasm verb** (`source_sha256` absent): rebind `code` to the prior blob. `get_blob`
  re-verifies the content address on read (FsStore + PG), so a corrupted or missing blob fails
  loud — never a silent no-op.
- **source-language verb**: re-run the source-deploy path with the stored prior source against
  the **CURRENT** runner registered for its `source_media_type` — never resurrect the prior
  runner blob. Rationale: runners are host-integrity artifacts, re-registered at startup and
  pinned via `RESTACT_*_RUNNER_SHA`; the semantic unit of a source verb is its source. A prior
  `sha256` naming a retired runner is exactly the case this rule exists for. If the stored
  source cannot be retrieved, the rollback fails loud.

The rebind **routes through `deploy()`/`deploy_source()`** — never a direct record write — so
it hits `registry.insert` and `coordinator.notify_registry_change(route)` (a direct write
would leave PG peer nodes serving old code), is **quota-metered like any deploy**
(`host/src/management.rs:298, 691-692`), and is **registered in `property_op`'s
`is_verb_mutation` list** (`host/src/management.rs:555-561`) so the [ADR-0030]/[ADR-0079]
object-binding gate applies — an unregistered verb-mutating (prop, method) pair silently skips
that gate, which is the known footgun and gets its own test.

**D5 — ACL: the full [ADR-0060] D1+D2 mirror.** Rollback requires the registration's `write`
policy with the 401/403 split; refuses a non-owner caller when `reg.runs_as_owner`
(`host/src/management.rs:358-375`'s rule) **and** when `reg.invoker_grant`; never changes
`owner`, never changes policy, and accepts **no** policy-shaping parameters — the route rebinds
code and nothing else. Same-or-stricter than D2 by construction.

**D6 — the `verb-history` feature token.** Minted in the feature-token registry (provisional),
mirrored in `openapi/x-restact-extension.schema.json`'s enum, emitted **unconditionally** from
discovery (the `identity-invoker` static-list pattern — the capability always ships with a
host at this version; nothing is env-gated).

**D7 — durability caveat, stated normatively.** History is deployment metadata, not an
archival guarantee: `POST /admin/reset` and checkpoint-restore destroy/replace blob stores,
after which an entry may name a blob that no longer exists — rollback then fails loud (D4's
re-verification), never fabricates. No GC/refcount change: blobs remain immortal-by-omission,
exactly as today.

## Consequences

- FsStore's manifest is a whole-file rewrite serializing every route's record on each
  deployment — the reason the ring is **bounded**: ≤ 10 metadata entries (~0.3 KB each) adds
  ≤ ~3 KB per route to every unrelated deploy's rewrite, a bounded constant instead of an
  unbounded inflation. Ten covers realistic operational rollback depth for a single-host
  product; deeper archaeology is what backups are for.
- Zero migration on any backend; records predating this ADR read back with empty history and
  absent stamps, rendered honestly absent downstream — a route shows lineage only from its
  first post-upgrade code change.
- Anonymous hosts record `deployed_by` absent; attribution is a property of authenticated
  deploys, never fabricated.
- Rollback is O(metadata) — no blob copy, no client round-trip of code bytes.
- Sequencing (the [ADR-0084] filing shape): the draft's normative text for the two routes, and
  the `history`/`rollback` rows in
  [`../registries/verb-property-names.md`](../registries/verb-property-names.md), land with the
  implementing change, not with this proposal. The feature-token registry row and the schema
  enum entry land with this ADR (the [ADR-0087] filing shape).

## Alternatives considered

- **A new store-trait history method + PG migration 0005** — cleaner separation of concerns;
  rejected: three-backend surgery plus a migration to hold a small bounded list the record's
  `#[serde(default)]` idiom already carries for free, and every read/write site would need a
  second store call where the record is already in hand.
- **Unbounded history** — rejected on the FsStore rewrite amplification above.
- **Commit nouns / a deployment log resource** — rejected at the consumer's roadmap level
  (YAGNI at single-host scale); the additive fields are the forward-compatible primitive if
  commit nouns are ever wanted.
- **Attribution via audit log line** (the [ADR-0087] D8 shape) — rejected: not queryable, not
  ACL-filtered, not UI-legible; a log line cannot back a history panel.
- **Rollback by client re-upload** (client keeps old bytes, re-PUTs `:verb/code`) — rejected:
  nobody kept the bytes (that absence is this ADR's premise), it ships blob bytes both ways,
  and it loses the echo rail — a re-upload cannot atomically assert "this was version N-1."
- **History read gated `manage`/owner-only** — rejected (but flagged for review): it would
  hide lineage from exactly the delegated maintainers D2 admits to redeploy; `write` is the
  same authority that can already change the code, so it leaks nothing the caller could not
  cause. Gating it looser (execute/read) is rejected — subjects and code-evolution metadata
  are deployment-plane facts, not content.

[ADR-0030]: 0030-object-binding-modes.md
[ADR-0060]: 0060-verb-redeploy-write-acl.md
[ADR-0079]: 0079-fresh-key-deploy-authorization.md
[ADR-0084]: 0084-identity-invoker.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
