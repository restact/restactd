---
status: accepted
amends: [23]
summary: >-
  The WIT package rest-act:plugin@0.1.0 is frozen as a contract: no interface, world, type or function in wit/world.wit changes, and new capabilities are additive. Comment-only edits to world.wit are allowed until outside adopters exist; the byte-unchanged promise starts with outside adoption.
---
# ADR-0116 — Scope of the WIT freeze: contract now, bytes at adoption

Decided by Chris on 2026-10-17 (restactd #351).

## Context

[ADR-0023](0023-object-data-capability.md) froze `world.wit` byte-for-byte and made additive
same-package growth the rule. The byte promise protects compiled components that already exist in
the wild. There are no outside adopters yet, and the file's comments carry the protocol's name,
which moved to `REST:ACT` ([ADR-0115](0115-restact-naming-restactd-spec-split-extensions.md)).

## Decision

1. **The contract is frozen now.** No existing interface, world, type or function in the
   package is added, removed or changed. New capabilities stay additive in sibling files of the same package
   (`wit/object.wit`, `identity.wit`, `event.wit`, `llm.wit`), each behind its own feature token.
2. **Comment-only edits to `wit/world.wit` are allowed** while no outside party builds against it.
   A comment edit must leave every declaration identical (doc comments are part of the parsed
   package and flow into the bindings). The vendored copy under `sdk/rust/wit/` moves with it
   (`make check-sdk-wit`), and the committed example bindings are regenerated (`make check-bindings`).
3. **The byte-unchanged promise starts with outside adoption.** From then on `world.wit` is not
   edited at all, comments included. Chris declares that point.

This amends ADR-0023 Sub-decision 1 ("`0.1.0` is byte-frozen") to the scope above. Other ADRs that
say "`world.wit` byte-unchanged" describe the additions they made and stay as written.

## Alternatives considered

- **Keep byte-frozen from now.** Rejected: it blocks a naming fix in comments that changes nothing a
  component can observe, with no adopter to protect.
- **Unfreeze entirely until adoption.** Rejected: the host, SDK, runners and examples already depend
  on the contract, and additivity is cheap to keep.

## Consequences

- Name and wording fixes in `world.wit` comments are allowed today, with the SDK copy kept in sync.
- The stricter rule needs a recorded date when outside adoption begins.

## Channel reach

None. WIT comments do not reach the wire, discovery or any compiled component.

## Residual risk

Low. No gate checks the contract itself today: the drift checks only compare copies. Reviewers
compare the WIT with comments stripped.

## References

- [ADR-0023](0023-object-data-capability.md), [ADR-0115](0115-restact-naming-restactd-spec-split-extensions.md)
- restactd #351
