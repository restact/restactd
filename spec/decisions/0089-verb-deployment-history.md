# ADR-0089 — Verb deployment history and rollback (feature `verb-history`)

- Status: accepted 2026-08-11 — implemented on branch `verb-history-impl`,
  [PR #71](https://github.com/cognitivegears/restact/pull/71) (T19.11, **merged**): the four
  additive `DeploymentRecord` fields + `apply_history`'s push rule (D1/D2), `GET :verb/history`
  and `POST :verb/rollback` on the verb-property plane (D3/D4), the full ADR-0060 D1+D2
  write-ACL / runs-as-owner / invoker-grant mirror on rollback (D5), the unconditional
  `verb-history` discovery token (D6), and the draft §Verb declaration (deployment profile)
  normative text + `spec/registries/verb-property-names.md` `history`/`rollback` rows, landing
  with this implementing change per the ADR's own sequencing note. **22 new host-crate tests: 8
  unit (on `DeploymentRecord::apply_history`), 13 HTTP-level (including a manually-verified-red
  membership guard on `is_verb_mutation`), 1 cross-node peer-notification convergence test —
  `process_exec`'s existing delegation test was EXTENDED, not counted as a new test** (this
  breakdown corrects the PR #71 body's own sum, which stated 9+16+1=26 against a claimed total
  of 22 — the total was right, the sub-counts weren't; PR #71 security review item 10).
  **Security review follow-up**: a post-merge security review of PR #71 approved with
  should-fix items (no blockers) — the ACL mirror held under mutation testing. Landed on branch
  `verb-history-review-fixes`,
  [PR #72](https://github.com/cognitivegears/restact/pull/72): the source-triple runner-upgrade
  fix (D2 amendment), the missing-blob 409 fix (D7 amendment), the wildcard-instance-path
  history-read fix (D3 amendment), the wasm-target stale-media-type fix (D4 bullet amendment),
  the live-state ring-dedup fix (a new Consequences bullet), the current-declaration rollback
  caveat (a new Consequences bullet), a `scripts/auth-test.sh` black-box section (a new
  Consequences bullet), a key-allowlist shape pin replacing a vacuous blob-bytes substring sniff,
  and a `verb-history` discovery-token test. 7 new host-crate tests (2 unit, 3 HTTP-level, 2
  executor-level) + the auth-test.sh section (10 assertions, all passing against a real running
  host). **Merge of PR #72 is pending** — opened during the same repo CI outage (an account
  billing failure refuses jobs at start), so local `cargo clippy --workspace --all-targets --
  -D warnings` + `cargo test --workspace` (557 host-crate / 295 mcp / 1 doctest, all passing) +
  `scripts/auth-test.sh` (63/63 passing) stand in as the evidence; the PR body carries the full
  local-verification transcript.
- Date: 2026-08-11
- Feature token: `verb-history` (new; Specification Required registry addition)
- Amended: 2026-08-12 — `POST :verb/rollback` is exempt from the coupled-mode object-binding
  gate's ancestor-ownership requirement (downstream finding, `cognitivegears/tabularasa` M19
  T19.40); every other D4/D5 rule, and the object-binding gate for a REAL deploy, is unchanged.
  See the amendment at the end of this file.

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

**D2 amendment (2026-08-11, PR #71 security review item 2 — the runner-upgrade phantom code
change).** "The effective hash triple changed" is **not** `(sha256, source_sha256,
source_media_type)` compared verbatim. For a source-language verb, `sha256` names the SHARED
RUNNER (host-integrity infrastructure, re-registered at startup, independent of any single
verb's own deploy) — comparing it as part of the triple would make the very next
`PUT :verb/policy` on every source verb, after ANY runner rebuild (e.g. the downstream's normal
rev-bump cadence), look like a code change: a phantom history push, `deployed_by` overwritten
with the policy editor, `code_deployed_at_unix` reset — all three outcomes this section already
forbids for a policy-only rewrite. The corrected rule: when EITHER side is source-backed
(`source_sha256.is_some()`), the comparison is `(source_sha256, source_media_type)` only —
`sha256` (the runner) is excluded; when neither side is source-backed (an ordinary wasm verb),
the comparison is `sha256` alone, as originally stated. A representation change (wasm↔source on
the same route) is still detected, since `source_sha256` itself flips between `None`/`Some`.

**D3 — history read: `GET /v1/{path}:verb/history`.** A new registered property in
`property_op`'s (prop, method) dispatch. Response: the current triple + `owner` +
`deployed_by` + `first_deployed_at_unix` + `code_deployed_at_unix` + the entries array. Never
blob bytes. **Gated on the registration's `write` policy** (401/403 split mirroring the
property plane): history exposes principal subjects and code-evolution metadata — deployment-
plane facts; anyone entitled to replace the code may see its lineage, execute-only principals
may not. (Alternative gates recorded under Alternatives.)

**D3 amendment (2026-08-11, PR #71 security review item 7).** History is a READ, so it resolves
the SAME way `GET :verb/code` already does: up the ancestor walk to the effective (possibly
wildcard-inherited) definition, via `resolve_defining_route` — the identical helper `code`'s
MIN-10 `Content-Location` header uses. The original implementation instead did an exact string
match against the store, so `GET :verb/history` on a concrete instance of a wildcard verb
(`widgets/7:poke`, defined only at `widgets/{id}:poke`) `404`'d while `code` `200`'d on the same
path. `rollback` is unaffected by this class of bug and deliberately NOT changed the same way:
it is write-like (D5 mirrors the shadow-on-write semantics `PUT :verb/code` already has), so a
route with no EXACT registration of its own genuinely has no history ring of its own to roll
back — refusing there is correct, not a bug.

**D4 — rollback: `POST /v1/{path}:verb/rollback`.** Body is an **expected-echo of the target
entry's full hash triple** — `{sha256, source_sha256?, source_media_type?}` — the TOCTOU rail:
the echo must match an entry currently in the ring, or the request refuses (409-class) — a
concurrent redeploy that shifted history invalidates a stale click. Semantics by shape:

- **wasm verb** (`source_sha256` absent): rebind `code` to the prior blob. `get_blob`
  re-verifies the content address on read (FsStore + PG), so a corrupted or missing blob fails
  loud — never a silent no-op. The rebuilt record's `source_media_type` is explicitly
  `"application/wasm"`, never copied forward from the CURRENT live registration (2026-08-11, PR
  #71 security review item 9): rolling a currently source-backed verb back to an older wasm
  entry would otherwise pair the correctly-cleared `source_sha256: None` with a stale leftover
  media type (e.g. `"text/javascript"`) — an internally inconsistent record.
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

**D7 amendment (2026-08-11, PR #71 security review item 5).** "Fails loud" is `409 conflict`,
not `500 store-error` — a purged blob post-reset is an EXPECTED state this section already
names, not a server malfunction; 500 would wrongly read as operator-fixable. Reuses the same
status/`restact_code` the D4 stale-echo refusal uses (both are "the requested rollback target
cannot be satisfied against the server's current state"); the `detail` string is what
distinguishes "stale echo" from "that version's bytes are gone" for a client or operator.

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
- **The ring never duplicates the live state (2026-08-11, PR #71 security review item 6).**
  `apply_history` dedupes: after every mutation, any entry whose code identity equals the
  record's OWN (now-live) identity is removed from the ring. Without this, a multi-hop rollback
  (rolling back PAST the most recently superseded version to an older one) could leave that
  older entry's sibling — now coincidentally equal to the just-established live state — still
  sitting in the ring, so re-echoing the live triple would silently `204`/no-op through the
  residual instead of refusing `409` like every other "echo names the live state, not a ring
  entry" attempt. The invariant holds unconditionally: echoing the CURRENT live triple always
  `409`s, never a silent no-op, regardless of rollback depth or history.
- **Rollback restores prior CODE under the CURRENT declaration, not a prior one (PR #71 security
  review item 8).** Kind/limits/`allowed_calls`/capability grants/policy are the LIVE
  registration's (D5: "the route rebinds code and nothing else"), not the entry's own — a
  rolled-back program can therefore fail at runtime against a compose target the current
  `allowed_calls` no longer permits (the target verb may since have been removed or
  redeployed incompatibly), even though the import re-scan at deploy time still catches an
  import-allow-list violation. This mirrors `replace_code`/`replace_source`'s existing behavior
  exactly (D4 rollback is "the same operation through another interface") and is not a new
  hazard rollback introduces.
- **Black-box auth coverage (PR #71 security review item 12).** `scripts/auth-test.sh` gained a
  "Verb deployment history and rollback (ADR-0089)" section (mirroring [ADR-0060]'s own
  precedent) exercising the two-principal write-ACL split on both new routes against a REAL
  running host — not just in-crate tests — closing the gap the draft's MUST-level text would
  otherwise leave uncovered at the conformance/black-box tier.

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

## Amendment (2026-08-12) — rollback is exempt from the object-binding gate's
ancestor-ownership requirement, in every coupled mode

**Downstream finding** (`cognitivegears/tabularasa`, M19 T19.40, ruled by its owner
2026-08-12): under `RESTACT_OBJECT_BINDING=strict`, `POST :verb/rollback` refused **any**
non-owner caller regardless of a registration `write` grant, because D4's own text routes
rollback through `deploy()`/`deploy_source()` and registers it in `is_verb_mutation`
(`host/src/management.rs`), which — before this amendment — cleared the identical
[ADR-0030] object-binding gate a real deploy clears, ancestor-ownership branch included. Live-
confirmed three independent ways at pin `3b2f222`. This broke the granted-maintainer story D5's
write-gating implies (a write-granted human could read history via `GET :verb/history` but not
act on it via rollback) and left no human remediation path for an agent-deployed verb on an
object the human doesn't own — exactly the shape a coupled binding mode with delegated write
access is supposed to support.

**The rule.** `POST :verb/rollback` is exempt from the object-binding gate's
ancestor-ownership requirement in every binding mode (`auto-create` and `strict` — `implicit`
was never coupled, so it was never in scope). Everything else in D4/D5 stands unchanged: the
registration's `write` policy with the 401/403 split still gates rollback; the `runs_as_owner`
and `invoker_grant` non-owner refusals (D5) still refuse a write-grantee exactly as before;
rollback still never touches `owner`/`policy`; it is still quota-metered like any deploy; the
expected-echo 409 (D4's TOCTOU rail) is untouched. `rollback` also **stays** in
`property_op`'s `is_verb_mutation` list — it still clears the gate's other branches
unconditionally: the unbound/root exemption, the wildcard-rooted (SEC-1) outright refusal, and
the missing-ancestor existence check under `strict`/`auto-create`. Only the single branch where
the ancestor object EXISTS and the caller does not own it is exempted for this one (prop,
method) pair.

**Security rationale.** [ADR-0030]'s object-binding gate exists to stop a caller from
introducing NEW code onto a path it doesn't own — the gate's entire authority is "you may not
put a program I've never seen onto my object." Rollback structurally cannot do that: its target
is named by an **expected echo of a hash triple already recorded in that route's own history
ring**, matched exactly (D4's stale-echo 409 rail) — the caller cannot name arbitrary bytes, only
a version some write-authorized deploy (by the object's owner or a prior grantee) already put
there. The worst a write-granted non-owner can do with rollback is **re-activate a prior version
of the same verb** — a version already visible in `GET :verb/history`, attributed via
`deployed_by`, and itself reversible by another rollback. That is a strictly SMALLER capability
than deployment (`PUT :verb/code`, `POST /v1/modules`), which remains fully
ancestor-ownership-gated by this amendment — a write-granted non-owner who can now roll a verb
back still cannot install code the object's owner has never authorized.

**Host change.** `host/src/management.rs`'s `object_binding_gate` gains a fifth parameter,
`enforce_ancestor_ownership: bool`; every caller except `property_op`'s `("rollback", POST)` arm
passes `true` (unchanged behavior — `upload_module`, and `PUT`/`DELETE :verb/code`, `PUT
:verb/policy`, `PUT :verb/props`, all still ancestor-ownership-gated exactly as before). The
gate's ancestor-exists-but-not-owned branch becomes `Some(_) if !enforce_ancestor_ownership =>
GateDecision::Proceed`, evaluated strictly before the existing `Some(_) => Reject` arm; every
other branch (the unbound-root exemption, the SEC-1 wildcard-rooted refusal, and the
missing-ancestor `Strict`/`auto-create` existence check) is unconditional on the new parameter,
so the exemption cannot widen by accident.

**Test coverage.** The pre-amendment membership guard,
`rollback_is_gated_by_object_binding_independent_of_verb_policy`, asserted a write-granted
non-owner's rollback was `FORBIDDEN` on `auto-create` — the exact premise this amendment
overturns. It is RENAMED to `rollback_object_binding_ownership_exempt_for_write_grantee` and its
assertion flipped to pin the new behavior, rather than silently deleted. Three tests are new:
`object_binding_gate_ancestor_ownership_exemption_is_scoped_to_rollback` exercises the gate
function directly (not through HTTP, since a verb cannot end up wildcard-rooted or object-less
under a coupled mode via the HTTP surface — the deploy-time gate already refuses that
registration) to pin that the exemption is scoped to exactly the ownership branch: a missing
ancestor and a wildcard-rooted route are both still refused even when exempt, and a non-exempt
caller (a real deploy) is refused exactly as before.
`strict_binding_exempts_rollback_but_not_code_deploy_for_write_grantee` reproduces the live
finding directly — `strict` binding, an ordinary (non-public) registration `write` grant, a
non-owner rollback that now succeeds — and, in the same test, asserts the SAME caller is still
refused a real `PUT :verb/code` on the same verb, pinning that the exemption does not leak from
rollback to deployment. `scripts/auth-test.sh`'s ADR-0089 section gains the two black-box rows
(granted-non-owner-rollback-succeeds, granted-non-owner-deploy-still-refuses) under a
`strict`-binding host restart. The existing `runs_as_owner`/`invoker_grant`/anonymous refusal
tests are unchanged and stay green — none of them exercise the ancestor-ownership branch this
amendment touches.

**Draft normative text.** {{verb-history}}'s rollback paragraph gains one MUST-level sentence
stating the exemption; no other normative text in {{object-binding}} changes — the gate's
ancestor-ownership requirement for deployment (`PUT …:verb/code`, fresh-key deploy) is untouched.

[ADR-0030]: 0030-object-binding-modes.md
[ADR-0060]: 0060-verb-redeploy-write-acl.md
[ADR-0079]: 0079-fresh-key-deploy-authorization.md
[ADR-0084]: 0084-identity-invoker.md
[ADR-0087]: 0087-secrets-backend-and-mediated-mount.md
