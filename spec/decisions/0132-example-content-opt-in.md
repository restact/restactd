---
status: superseded
superseded-by: [193]
summary: >-
  Superseded by ADR-0193. Made the example content startup seeds opt-in behind one switch, RESTACT_EXAMPLES, and
  had the audit follow it; ADR-0193 replaces the switch with RESTACT_SEED_DIRS (operator manifests, nothing seeded
  by default) and owns the audit's seed source.
---
# ADR-0132 — Example content is opt-in: `RESTACT_EXAMPLES` (restact#677)

This ADR (accepted 2026-10-27, restact#677) turned the demo verbs, the JavaScript and Python example verbs, their
backing objects, the `docs/<page>` objects and the renderers from default startup content into content seeded only
when `RESTACT_EXAMPLES` was on, and made the audit follow that switch.
[ADR-0193](0193-startup-seeding.md) replaced the hard-coded content and the switch with `RESTACT_SEED_DIRS`: the host
seeds only what an operator's manifests list, through the HTTP plane's validators. Read ADR-0193 for the current
variable, the manifest, the failure policy, the reset behaviour and the audit's seeds.
