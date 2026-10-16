---
status: accepted
amends: [56]
summary: >-
  spec/presentation-verbs.md is normative (RFC 2119 key words, client conformance requirements), and the node vocabulary is the UI Catalog Node Types registry in spec/registries/ui-catalog-nodes.md: provisional, Specification Required, additive-only, with inert unknown-type degradation as the versioning mechanism. IANA entries cover the registry, the media type and the presentation-verbs token.
---
# ADR-0114 — Presentation verbs promoted to normative; UI catalog node registry

Numbered 0114 so it no longer shares a number with [ADR-0057](0057-windowed-quota.md) (windowed quota); earlier citations of "ADR-0057 (presentation verbs)" mean this record.

## Context

[ADR-0056](0056-presentation-verbs.md) introduced presentation verbs and the
`application/vnd.restact.ui+json` media type, with the node catalog described by a draft
[`spec/presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) and defined in practice by the reference
client. Two parallel renderer implementations existed and had quietly diverged: the per-node field
contracts (what a conforming client consumes, and how it degrades absent or malformed input) lived
only in code.

## Decision

1. **Promote [`spec/presentation-verbs.md`](https://github.com/stackumi/restact-specs/blob/main/presentation-verbs.md) to normative.** It carries
   RFC-2119/8174 key words and an explicit client **conformance requirements** section: text-node-only
   rendering, route validation before any fetch (including resolvability: a client MUST NOT fetch an
   unresolvable route), inert unknown-node placeholders, unknown-field tolerance, safe-scheme URL
   restriction, a `page` root, and `kind=function` for UI-producing verbs.
2. **Split the node vocabulary into a registry:**
   [`spec/registries/ui-catalog-nodes.md`](https://github.com/stackumi/restact-specs/blob/main/registries/ui-catalog-nodes.md), the **REST:ACT UI
   Catalog Node Types registry**: all entries **provisional**, registration policy **Specification
   Required**, and **additive-only** (a registered node type is never removed or redefined; inert
   unknown-type degradation is the versioning mechanism). Each entry states the fields a conforming
   client consumes and the client's obligation per field, including degradation for absent or
   malformed values. Rulings that fix behavior: `card` has no always-present empty heading; `link` and
   `action` are inert without a label; `submit.extra` does not override form fields on a key
   collision; a `null` entry in `form.fields` is skipped, never a crash.
3. **The stackumi client is the conformance reference implementation**
   (`spec/presentation-verbs.md` names it). The contract is the spec plus the registry, not any one
   implementation.
4. **IANA additions** in [`spec/draft-byrd-restact-protocol-00.md`](https://github.com/stackumi/restact-specs/blob/main/draft-byrd-restact-protocol-00.md):
   the UI Catalog Node Types registry, the `application/vnd.restact.ui+json` media type, and the
   `presentation-verbs` feature token in the feature-tokens registry request.

## Consequences

- **The registry is the single source of the vocabulary.** Per-node field contracts do not live in
  renderer code; where the spec and the registry both speak they agree, and the registry owns the
  per-node detail.
- **Future nodes register there**, under Specification Required and the additive-only rule: new
  capability enters only as new node types or new optional fields, and an older client degrades to
  inert placeholders rather than misrendering.
- This discharges ADR-0056's "normative, versioned catalog registry" deferral. A `catalogVersion`
  field in discovery is out of scope (#231).
