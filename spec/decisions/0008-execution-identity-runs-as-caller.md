---
status: accepted
summary: >-
  A verb runs with the caller's principal, so its authority is the caller's permissions intersected
  with its declared capabilities and the target's policy. The one gated, advertised departure is
  the owner-opt-in runs_as=owner of ADR-0044.
---
# ADR-0008 — Execution identity: runs-as-caller

## Context

When Bob invokes a verb owned by Alice, whose authority does the code run with? LambdaMOO runs
verbs set-uid as the owner — powerful but the classic confused-deputy footgun. The alternative is
to run with the invoker's authority.

## Decision

A verb **runs with the caller's principal** (runs-as-caller). The governing invariant:

> A verb's effective authority = **caller's permissions ∩ the verb's declared capabilities ∩ the
> target's policy.** A verb can never do anything the caller couldn't do directly, nor anything
> it didn't declare.

Cost is charged to the caller. The one gated, advertised departure is `runs_as=owner`
([ADR-0044](0044-runs-as-owner.md), feature `runs-as-owner`): the owner opts in at deploy, the
verb's execute policy is still checked against the real caller, the synthesized owner principal is
subject-only, billing stays the caller's, and the descriptor advertises the switch.

## Rationale

- Safe by construction and easy to explain: an uploaded verb is bounded by the invoker's own
  rights, so a malicious verb can't escalate.
- Fits the most common (business) cases perfectly: a user uploads a function to operate on their
  own data and invokes it themselves — caller == owner.
- Avoids shipping the confused-deputy hazard by default.

## Consequences

- The flagship social-media case ("owner code runs on visitor interaction") is a **server-initiated
  trigger** ([ADR-0014](0014-events-triggers-scheduling.md)): the owner registered it, so it runs
  with the **owner's attenuated authority** (never the visitor's), charged to the owner, observing
  only what policy exposes about the visitor. There are exactly two regimes — client-initiated =
  runs-as-caller; server-initiated = runs-as-registrant — with no third "interaction principal."
- Composition attenuation is consistent: a callee runs with a subset of the caller's authority
  (draft §Composition).
