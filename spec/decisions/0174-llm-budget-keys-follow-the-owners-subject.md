---
status: accepted
amends: [95, 109]
summary: >-
  An llm budget's per-caller entries (totals.bySubject, openReservations principal, each ledger row's
  principal, the subCeilings lookup) key the caller by the subject a verb of the budget's owner reads from
  identity.subject(): the pairwise id, or the real subject when the host discloses; anonymous stays
  anonymous. The llm-audit line gains invoker=, the real billed principal.
---
# ADR-0174 — llm budget keys follow the subject the budget's owner reads (restactd#1549)

**Status.** Accepted 2026-11-17 (option (a), approved by Christopher Byrd). **Amends:** ADR-0095 (the envelope table's
`bySubject` and `principal` members, and the D6.5 billing rule's "the sub-ceiling consulted is the real caller's"),
ADR-0109 (the sentence "reserve and reconcile key on the real caller's label"). **Relates to:** ADR-0173.
**Normative text:** the connectors draft's budget key, proposed in stackumi/restact#174.
**Feature token:** none; the budget object shape is unchanged. **Driven by:** restactd#1549, a residual channel
found in the #1495 design review.

## Context

The `llm` capability bills a budget object the connector's owner holds. `llm::dispatch` keyed the per-caller
entries by the billed principal's label, and the billed principal is the real caller, also under `runs_as=owner`
(ADR-0095 D6.5). The keys land in objects the owner may read: `<b>/state`'s `totals.bySubject` and
`openReservations[*].principal`, and every `<b>/ledger/<seq>` row's `principal`. The owner chooses the `read` list,
and `public` is allowed.

Once ADR-0173 makes verbs read a pairwise subject, this is a way around it. Anyone who can deploy a verb that
imports `llm` against a connector whose `read` admits them, and owns a budget, reads the real subject of every
caller who spends through it, by reading its own object. The key is written at reserve, before the secret is
resolved or a byte is sent, and a pre-send failure keeps it.

## Decisions

1. **The key is the subject the budget's owner would read.** The budget owner B is the `$owner` of `<b>/state`. The
   key of a caller is what a verb owned by B reads from `identity.subject()` for that caller: the pairwise id for B
   by default, the real subject when `RESTACT_IDENTITY_DISCLOSE_REAL` is on. The anonymous caller keeps the label
   `anonymous`. One key function serves all four places, so `openReservations[*].principal` always equals the
   `bySubject` key the fold credits.
2. **B, not the verb's owner.** An id scoped to the verb's owner V would be a value B and V could match directly.
   When V is B the key equals the verb's own `caller.subject()`, so an application's records line up.
3. **A host with no identity key and no disclosure refuses the call** with a catchable `internal` error, before
   any reserve. A verb's read of `subject()` traps the frame instead.
4. **The `llm-audit:` line gains `invoker=`**, the real billed principal with the usual escaping, right after
   `principal=`. Attribution by real subject lives in the logs, which only the operator reads, not in the budget
   object.
5. The budget code (`budget.rs`) still treats the key as an opaque string.

## Alternatives considered

- **(b) Hide per-caller data from readers who are not the operator.** The data plane has no operator principal, the
  filter would sit on every read path, and an application that reads a redacted `totals` and writes it back with
  `If-Match` erases the host's reservations. Rejected.
- **(c) Keep per-caller accounting out of the owner-readable object.** The owner could then cap only callers it
  names by real subject, an application's own per-subject spend would stop counting toward a host-enforced
  sub-ceiling, and ADR-0095's one spend plane would split. Rejected on function.
- **(d) Record per-caller data only under disclosure.** Simple, but the default loses per-caller caps. Rejected.
- **(e) Document the real subject as a sanctioned channel.** It leaves real subjects in a record the owner may
  publish to everyone, for the price of a connector. Rejected: (a) costs one call site.

## Consequences

What the owner keeps:

- Per-caller caps after the first spend. `bySubject` shows the owner each caller's id, and the owner puts that id in
  `subCeilings`. A verb of the owner's reads the same id from `identity.subject()`, or from `invoker()` under the
  grant in a `runs_as=owner` verb.
- One id per caller across every budget the owner owns, on every node and across restarts, so a ceiling keeps
  binding that caller.

What it costs:

- The owner cannot cap a caller by name before that caller's first spend.
- Three things change every pairwise id, so every `subCeilings` entry keyed by one stops binding until the owner sets it again: a new
  identity key (`restactd identity-key create --replace`), a change of the disclosure setting
  (`RESTACT_IDENTITY_DISCLOSE_REAL`), and an operator's reassignment of the budget's owner (an admin reown). The
  root ceiling still binds.
- A ceiling keyed by real subject binds nobody on a host that does not disclose. A deployment that keys ceilings by
  real subject runs with disclosure on or re-keys its ceilings to the ids.
- Per-caller spend reports that used real subjects read ids now; the real subject is in `invoker=`.

Follow-ups, not part of this decision: a `restactd` command that derives an id offline for an owner and a subject,
or a `sub:` key form in `subCeilings`, either of which would let an owner cap a caller before its first spend.

## Channel reach

The HTTP API, the `restact` CLI and the `restact mcp` bridge see the keys only as strings in the budget object, so a
client that displays `bySubject` shows ids. The data plane, a verb's `get-at` and `query`, and an owner's hook on
`state` read the same ids. Discovery and the WIT are unchanged. The `llm-audit:` line is stderr, which only the
operator reads.

## Residual risk

- An id is stable for one owner, so B can follow one caller across B's own budgets. That is the same handle B's
  verbs already have through `identity.subject()`.
- A verb owner V that spends through B's connector and may read `<b>/state` sees which entry its own call
  changed, so it can pair B's key for its caller with V's own id: a match by the time of the call, as the
  Security Considerations of the connectors draft put it. B keeps `read` on `<b>/state` to itself to prevent it.
- Under disclosure the keys are real subjects again; the host logs a warning at boot for that setting.

## References

ADR-0095 (typed connectors and `llm`, D6.5), ADR-0109 (delegated tokens, the budget plane), ADR-0173 (pairwise
caller identity), ADR-0027 (the identity capability); stackumi/restact#174 (the budget key in the connectors draft).
