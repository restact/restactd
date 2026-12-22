---
status: superseded
superseded-by: [31]
summary: >-
  Superseded by ADR-0031. Introduced the declared-`default` read fallback; ADR-0031 owns the current rule: a default is read only as the base case of an `inherit` instance member, and a non-`inherit` or `shared` member with no stored value reads absent on every path (amended 2026-11-08, #1106).
---
# ADR-0040 — Property-value inheritance (declared `default` is read down the ancestry)

Introduced the rule that a declared property with no stored value reads as its declaration's `default`. That rule was folded into [ADR-0031](0031-object-policy-inheritance-accessors.md)'s opt-in `inherit` property-value inheritance (feature `property-inheritance`), of which the bare-default fallback is the special case. The narrower `property-defaults` token stays reserved and is not advertised.

## Amendment (2026-11-08, Nathan's ruling, #1106)

A declared `default` is read back only for an `inherit` instance-scoped member that has no stored value. A non-`inherit` member, or a `shared` one, with no stored value reads as absent on every path, the verb tier's bound `get` and a foreign verb's shared state included, matching the data plane and ADR-0031 §2 (`default` is the base case of `inherit`).
