# Board charge: ADR-0118, ancestor claims and verb shadowing (2026-10-17)

**Target:** `spec/decisions/0118-ancestor-claims-and-verb-shadowing.md` (status proposed; branch
`sec/binding-adr`; worktree `/home/chris/code/restact/.claude/worktrees/sec-binding-adr`). It
answers restact#292 (strict binding does not protect an ancestor nobody has created yet: bob
claims `ws` above alice's `ws/1`, then accessor dispatch runs bob's code with alice's authority on
her own writes) and restact#213 (does shadowing an inherited verb need the ancestor's authority?).

**Materials** (all paths are relative to the worktree unless absolute):
- The architect's board input, which holds nine open questions, a test plan and two side findings:
  `/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad/issues/adr-292-board-input.md`
- The triage of #292 and #213: the `## #292` and `## #213` sections of
  `/tmp/claude-1000/-home-chris-code-restact/996e25d7-ed0c-4562-8a1d-469065097941/scratchpad/issues/triage-B.md`
- The issues: `gh issue view 292 --comments`, `gh issue view 213`, and the two filed side findings
  `gh issue view 370` (specificity tie) and `gh issue view 371` (auto-create ownerless hole,
  unverified).
- `CLAUDE.md` and `host/CLAUDE.md`, read by heading.
- The ADRs the target amends or leans on: 0029 (most-specific match), 0030 (binding modes), 0031
  and 0037 (accessors), 0062 (prefix-inherited policy), 0079 (fresh-key deploy authorization), 0110
  (subscription read gate, the companion-token precedent), 0111 (ownership is fixed), 0113
  (authenticated host defaults to strict).
- The draft: `/home/chris/code/restact-specs/draft-byrd-restact-protocol-00.md`, read by heading,
  for binding, accessor dispatch, inheritance and features. The registries are under
  `/home/chris/code/restact-specs/registries/`.
- Code: `host/src/registry.rs` (`specificity`, `most_specific`), `host/src/lib.rs` (accessor
  dispatch ~3651, `accessor_for_method` ~3918), `host/src/management.rs` (the binding gate),
  `host/src/wasm_exec/data.rs` (creation gates), and the store implementations (`store.rs`, the
  pg store).

## Motions

- **M1, the guard rule (D1).** When the guard applies, a write by principal P that would CREATE
  object X is refused if any stored object under `X/` is owned by a principal other than P.
  Ownerless descendants count as foreign. This makes the set of owners above an object fixed at the
  object's creation.
- **M2, scope (D2).** The guard applies exactly when the resolved binding mode is coupled
  (`auto-create` or `strict`) OR `object-policy-inheritance` is on. It does not apply to property
  inheritance under `implicit` alone.
- **M3, the probe (D3).** Add one `Store` method: a descendant-ownership probe that is a byte-range
  scan on PostgreSQL (never `LIKE`), stops at the first foreign owner, and excludes `@` internal keys.
  It costs one extra probe per creating write.
- **M4, the refusal (D4).** The refusal is `409` with a new `restact_code` `ancestor-claim`, accepting
  the one-bit "something foreign exists under X/" signal.
- **M5, discovery and off-switch (D5, D7).** Add a REQUIRED companion feature token
  `ancestor-creation-guard`, advertised exactly when `object-binding` or `object-policy-inheritance`
  is. There is no dedicated kill switch: the guard is off only when its parent features are off.
- **M6, operator exemption (in D1).** The operator is exempt from the guard on DIRECT requests only.
  Writes made by verbs or hooks invoked by the operator, and sub-scoped or delegated operator
  tokens, get no exemption.
- **M7, no dispatch-time consent (D6).** Accessor, inherited-verb and hook dispatch from an ancestor
  needs no consent check at dispatch: creating an object under an existing ancestor is the consent.
- **M8, same-level precedence (D8, amends ADR-0029).** Among same-level candidates, compare route
  patterns segment by segment from the left (the deeper literal prefix wins). This replaces
  literal counting plus registry-order tie-breaking, which is non-deterministic across backends and
  restarts (restact#370).
- **M9, the shadowing rule (D9, answers #213).** An object's owner may shadow an inherited verb on
  their own object without the ancestor's authority.
- **M10, sealing deferred (D10).** Opt-in sealing (`verb-sealing`, a class owner can seal a
  definition against shadowing) is phase 2, specified in this ADR but not shipped with phase 1.
- **M11, migration (D11).** Forward-only: nothing existing is refused, removed or re-owned. A
  read-only boot audit (`RESTACT_AUDIT_ANCESTRY=1`) reports existing claims and the resolutions
  that D8 would change.
- **M12, out of scope: the parent-authority creation rule.** A rule preventing a squat on an
  absent root, or bob creating a child inside alice's subtree before she does (which needs a new
  `create` policy action), is a separate follow-up and not part of this ADR.
- **M-final.** Adopt ADR-0118 as amended by the motions and amendments that pass.

## Questions Chris asked
Chris asked that this design be drafted by the architect and then pressure-tested by the board
before any restact-specs change. He approves the draft and registry text afterwards.

## Out of scope
- WHETHER #292 must be fixed. It is accepted as a High-severity hole on the default authenticated
  posture. The board decides HOW.
- Implementation scheduling and PR bundling.
- Re-litigating accepted ADRs other than the specific amendments the target proposes. A member who
  thinks another accepted ADR must change says so as a finding; Chris rules on it.
