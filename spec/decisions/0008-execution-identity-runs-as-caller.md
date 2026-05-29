# ADR-0008 — Execution identity: runs-as-caller (v1)

- Status: accepted
- Date: 2026-05-29

## Context

When Bob invokes a verb owned by Alice, whose authority does the code run with? LambdaMOO runs
verbs set-uid as the owner — powerful but the classic confused-deputy footgun. The alternative is
to run with the invoker's authority.

## Decision

In v1 a verb **runs with the caller's principal** (runs-as-caller). The governing invariant:

> A verb's effective authority = **caller's permissions ∩ the verb's declared capabilities ∩ the
> target's policy.** A verb can never do anything the caller couldn't do directly, nor anything
> it didn't declare.

Cost is charged to the caller. **`runs-as-owner` (set-uid) is deferred** — a future, explicitly-
gated feature with its own security review, NOT v1.

## Rationale

- Safe by construction and easy to explain: an uploaded verb is bounded by the invoker's own
  rights, so a malicious verb can't escalate.
- Fits the most common (business) cases perfectly: a user uploads a function to operate on their
  own data and invokes it themselves — caller == owner.
- Avoids shipping the confused-deputy hazard before it has been carefully designed.

## Consequences

- The flagship social-media case ("owner code runs on visitor interaction") is a **server-initiated
  trigger** ([ADR-0014]): the owner registered it, so it runs with the **owner's attenuated
  authority** (never the visitor's), charged to the owner, observing only what policy exposes about
  the visitor. There are exactly two regimes — client-initiated = runs-as-caller; server-initiated
  = runs-as-registrant — with no third "interaction principal." (Earlier drafts referenced a vague
  "constrained interaction-principal"; that is replaced by the trigger/registrant model.)
- Composition attenuation ([ADR/§8]) is consistent: a callee runs with a subset of the caller's
  authority.
- Revisit `runs-as-owner` post-v1 with explicit gating and audit.
