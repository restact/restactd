---
status: proposed
amends: [173]
summary: >-
  On a pairwise host, set-subject and set-subject-at are refused 403 forbidden unless the frame is on a chain
  rooted in its verb's owner, or the credential carries the scope identity:disclose and the frame has no
  delegation actor. identity-real mode is exempt. No opt-out, no feature token, no wit/ change.
---
# ADR-0181 — Consent before `set-subject` stores a caller's subject

**Status.** Proposed 2026-11-18. A maintainer has ruled the scope name, the on-by-default rule and shipping before
release, with sealed subjects to follow · **Date:** 2026-11-18 ·
**Amends:** ADR-0173 (narrows D7; D11 is restated in the Context below, and ADR-0173 itself is not edited) · **Feature token:** none · **Driven by:** restactd#1654 · **Relates to:** ADR-0027,
ADR-0109, ADR-0116, restactd#1495. No `wit/`, x-restact schema or registry change. **Depends on** stackumi/restact#175
(open, a draft) and contradicts the merged Objects draft as it stands; see D9.

## Context
ADR-0173 made `caller.subject()` pairwise so a verb's author cannot tell who a caller is. D7 added `set-subject` and
`set-subject-at`, which store the caller's real subject in a property, and D11 lists `set-subject` followed by `get` as
a channel through which an action verb granted `object` still learns it. As written, any authenticated caller who
invokes such a verb discloses their real name to the verb's owner without having agreed to it. The pairwise default is
then only as strong as the caller's trust in every verb they call. ADR-0173 D11 says the hook channel adds no
exposure because its precondition is D7's. With consent on D7, that argument no longer holds: hook input and event
payloads name the writer by real subject whether or not any `set-subject` ran (Residual risk). This ADR gates the
stored-value channel only; the others D11 lists stay open.

## Decisions
- **D1. The rule.** `set-subject` and `set-subject-at` (Wasm, JavaScript `obj.setSubject`/`setSubjectAt`, Python
  `obj.set_subject`/`set_subject_at`) are refused unless the principal consents, when all three hold: the host gives
  verbs pairwise subjects (`RESTACT_IDENTITY_DISCLOSE_REAL` unset), the principal is authenticated, and the frame is not on an
  owner-rooted chain (D4).
- **D2. Consent is a scope.** The caller's credential carries `identity:disclose` in its scopes, and the frame has no
  delegation actor. The scope name is decided.
- **D3. A delegated credential never consents.** Its scopes are a snapshot of what the grantor held when granting, not
  a choice to disclose to that client. This conservative reading is decided; #175 as drafted does not share it
  (D9).
- **D4. Exemptions.** A frame stores a subject its owner already has when it is on an owner-rooted chain, one host-computed
  bit per frame:
  - a root frame (a request, a hook firing, a schedule or subscription firing, an async continuation, the
    facet) is on it when the principal is the verb's owner;
  - a `runs_as=owner` frame always is;
  - a composed child is on it when its parent is and the principal is the verb's owner.

  So a caller invoking a verb they own, a hook (its owner is its registrant), a schedule or subscription firing its
  registrant's own verb, and the owner's own verbs composed below those are exempt. A frame below another owner's
  verb is not, even when it runs the caller's own verb: a third party's verb that composes the caller's set-subject
  verb with a path of its choosing cannot use the caller's ownership. A schedule or subscription aimed at someone
  else's verb is not exempt either: a synthesized principal holds no scopes. The bit is frame data the host
  computes, never a value a verb can set, and the isolation worker computes the same bit from the same inputs, so
  host and worker agree. There is no delegation-actor condition on this path: a delegated principal carries its
  grantor's subject, so when that equals the verb's owner the grantor owns the verb and learns nothing, and a
  `runs_as=owner` frame under a delegation stores the owner's subject. In `identity-real` mode `subject()` already
  discloses, so nothing is added. A native verb is covered by the same host functions.
- **D5. Anonymous callers are unchanged.** The call is a check-only write of the empty string and refuses as
  ADR-0173 D7 says.
- **D6. The refusal.** Code `forbidden` (`403`), with one fixed message that names no principal:
  `set-subject needs the caller's consent to store their identity: the caller's credential must carry the
  identity:disclose scope (a delegated credential cannot give it); a verb deployed with runs_as=owner stores its
  owner's subject instead`. It comes after the object-grant (`forbidden`) and function-purity
  (`forbidden-side-effect`) refusals and before any store read, ACL, size or path check, so it tells a caller nothing
  about the target. Nothing is stored or buffered, atomic invocation included.
- **D7. No opt-out.** There is no variable that turns the rule off, and the rule is on by default.
  It ships before release; sealed subjects (stackumi/restact#175) follow.
- **D8. No signal and no `wit/` change.** There is no discovery token and no change to `wit/` (ADR-0116). The
  conformance suite's tokens carry the scope, and a server that does not require consent ignores it. The refusal
  cells live in restactd's own tests.
- **D9. The draft.** The merged Objects draft (`draft-byrd-restact-objects-00.md`, the `object-set-subject` text, about
  lines 554-567) says each call is "authorized, refused and committed exactly as a `set` or a `set-at` of the same
  property with a string would be, whoever the principal is", and that only a call that would otherwise succeed
  depends on the subject. The consent refusal is an extra refusal, and it comes first (D6), so a call that `set-at`
  would answer `400 invalid-input` (an over-long path) answers `403` here. The merged text forbids both. The only
  text that permits the refusal is the "MAY also require the caller's consent" clause of stackumi/restact#175, which
  is open. Until its consent clause merges, the merged draft forbids the extra refusal and this rule is a conformance divergence. As drafted in #175 the clause differs from D1-D4 in
  four ways: it admits a delegated snapshot that carries the scope (D3 never does); it exempts a frame that "runs as
  the verb's owner or as a registrant", where D4 exempts a frame on an owner-rooted chain, so a caller's own verb
  composed below a third party's verb is gated here and not exempt; it is silent on the order of the refusals (D6
  puts consent first); and, as the fourth, #175 puts no delegation-actor condition on its exemption. The first
  version of this ADR refused an owner frame under a delegation actor, which diverged there; D4 now has no actor
  condition on the owner path, so that divergence is gone and the owner path matches #175. Only the scope path keeps
  the actor condition (D3). The ADR does not edit the draft.

## Alternatives considered
- **A per-verb deploy flag.** The verb's owner is the party being checked; letting them declare consent is no consent.
- **An opt-out variable.** It would let an operator disclose callers to every verb owner without the callers
  knowing, which `RESTACT_IDENTITY_DISCLOSE_REAL` already does openly and visibly in discovery.
- **Counting a delegated principal's scopes.** They are the grantor's snapshot, so a client could be handed the
  consent the grantor never gave it.
- **A new error code.** `forbidden` already carries every "authenticated but not allowed" refusal, and a new code
  would need a registry change.

## Consequences
- A caller of a verb that uses `set-subject` on a pairwise host must hold a token minted with `--scope
  identity:disclose`. The tutorial, the authentication guide and the cheat-sheets say so.
- Values stored before this change are values the caller was never asked about; no migration is attempted. Values
  stored after it are consented values.
- The rule is enforced inside the two host functions, so every tier and any native that delegates to them is covered.

## Channel reach
- HTTP: a new `403` cause under `forbidden`.
- `restactd token mint`: `--scope identity:disclose` already works.
- `restact` and the `restact mcp` bridge: the bridge's authoring guide notes the scope.
- `plugins/`: the publish-verbs, auth-tokens and Rust SDK cheat-sheets.

## Residual risk
- The gate keeps the subject out of stored values only. A write's real subject still reaches an owner's lifecycle
  hook as input, a subscription's delivery and SSE event payloads, because the merged Events draft requires event
  payloads to name the writer by real subject. A verb owner who registers a hook on an object a caller writes learns
  the caller's subject without any `set-subject` call. stackumi/restact#175's `sealed-subjects` closes the part
  delivered to verbs; SSE payloads to clients stay open.
- A caller who holds the scope can still be revealed to any verb that can read what it stored (D11 of ADR-0173).
- A verb that never needed `set-subject` is unaffected, but its owner cannot tell from discovery whether a caller will
  consent.
- Until #175 merges, a host that enforces this is not conformant with the merged Objects draft (D9).
- A credential minted with the scope for one verb consents for every verb the holder calls until it expires.

## References
`host/src/wasm_exec.rs` (`HostState::subject_consent`, `set_subject`, `set_subject_at`), `host/src/edge_auth.rs`
(`delegated_principal`), `scripts/pairwise-identity-test.sh`, `docs/guides/authentication.md`, ADR-0173 D7 and D11.
