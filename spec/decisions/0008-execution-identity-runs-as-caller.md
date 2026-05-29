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

- The flagship social-media case ("owner code runs on visitor interaction") is protected *not* by
  an owner-authority ceiling but by: (a) the platform invoking interaction-triggered verbs as a
  **constrained interaction-principal** (never the visitor's full token), (b) capability
  attenuation, (c) the caller-permission ceiling. `concepts.md` §7 reflects this.
- Composition attenuation ([ADR/§8]) is consistent: a callee runs with a subset of the caller's
  authority.
- Revisit `runs-as-owner` post-v1 with explicit gating and audit.
