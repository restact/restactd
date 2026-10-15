---
status: superseded
superseded-by: [31]
summary: >-
  Decided that a declared property with no stored value reads as its declaration's default on every read path. Folded into ADR-0031's opt-in inherit property-value inheritance, of which the bare-default fallback is the special case.
---
# ADR-0040 — Property-value inheritance (declared `default` is read down the ancestry)

Decided that a declared property with no stored value reads as its declaration's `default` on every read path. This is folded into [ADR-0031](0031-object-policy-inheritance-accessors.md)'s opt-in `inherit` property-value inheritance (feature `property-inheritance`), of which the bare-default fallback is the special case. The narrower `property-defaults` token stays reserved and is not advertised.
