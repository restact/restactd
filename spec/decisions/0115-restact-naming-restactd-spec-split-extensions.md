---
status: accepted
amends: [114]
summary: >-
  The protocol is REST:ACT, the reference server restactd; protocol identifiers keep their names. The specification documents live in the private repo stackumi/restact-specs (wit/ and the x-restact schema stay here). A REST:ACT extension is a separate, token-gated specification that cannot change core; presentation verbs are the first.
---
# ADR-0115 — REST:ACT naming, restactd, the spec repo split, and the extension-specification model

Decided by Chris on 2026-10-15 and 2026-10-16.

## Context

The protocol, its reference server and its specification documents shared one repository and a
loose set of names (`REST/ACT`, `restact-host`, `stackumi/restact`). The specification needs its own
review cadence and its own home, and the server needs a name that says it is one implementation of
the protocol rather than the protocol itself.

## Decision

1. **Names.** The protocol is `REST:ACT`. The reference server is `restactd`: the package, the
   library, the binary, the repo `stackumi/restactd` and the image `ghcr.io/stackumi/restactd`.
2. **Protocol identifiers do not change.** `RESTACT_*` environment variables,
   `/.well-known/restact`, `x-restact`, `vnd.restact.*` media types, the WIT package
   `rest-act:plugin@0.1.0`, feature tokens, `restact-sdk`, `restact-conformance`, the guest error
   tag `restact-host-error`, plugin, skill and marketplace names, and the core draft's filename
   (`draft-byrd-restact-protocol-00`) are protocol- or product-level names that implementations
   and clients depend on.
3. **Spec repo split.** The specification documents (the core draft, the concepts document, the
   presentation verbs draft, the registries and the render script) live in the private repo
   `stackumi/restact-specs`. The presentation verbs document is the Internet-Draft
   `draft-byrd-restact-presentation-00.md` ("REST:ACT Presentation Verbs"), with a one-line
   `presentation-verbs.md` stub so existing links resolve. `wit/` and
   `openapi/x-restact-extension.schema.json` stay canonical in this repo because the build consumes
   them. All ADRs stay in `spec/decisions/` for now; sorting them into protocol and host decisions
   is #343.
4. **Extension model.** A REST:ACT extension is a separate specification that adds optional
   behavior, registers its feature tokens (and any other registry entries) under the registries'
   Specification Required policy, must not change core behavior or redefine core tokens, fields or
   media types, and is advertised in discovery. A client MUST NOT assume an extension that is not
   advertised. Gating covers only the extension's server requirements. Its client rendering rules
   apply to every UI document, advertised or not: gating them would let a client drop escaping or
   inert-unknown handling, and the `produces` fallback of [ADR-0056](0056-presentation-verbs.md)
   relies on them (Chris, 2026-10-16).
   Presentation verbs are the first extension ("REST:ACT Presentation Verbs",
   `draft-byrd-restact-presentation-00`, gated on the `presentation-verbs` token) and have no
   separate name. The extension's own IANA section requests its registrations: the media type
   `application/vnd.restact.ui+json`, the "REST:ACT UI Catalog Node Types" registry
   (Specification Required, additive-only) and the `presentation-verbs` feature token. The core
   no longer registers them; the core's cross-reference for the Feature Tokens registry is its
   IANA section. This amends [ADR-0114](0114-presentation-verbs-normative.md) Decision 4. The
   section "Extension specifications" (`#extensions`) of the core draft in `stackumi/restact-specs`
   defines the model.
5. **Visibility.** Both repos stay private for now; going public is #357.
6. **Guard.** The retired names are checked by `make check-old-name` (`scripts/rebrand/`). This ADR
   names them on purpose and is on that check's exclude list.

The `amends: [114]` frontmatter records that ADR-0114's references to `spec/presentation-verbs.md`
now resolve through the stub to the extension draft, and its Decision 4 IANA placement is replaced
as above.

**Amendment, 2026-11-03.** [ADR-0142](0142-extension-rule-narrow-freely-relax-at-extension-points.md) replaces
Decision 4's rule that an extension "must not change core behavior": an extension may narrow the core
freely and relaxes it only at the extension points the core lists.

## Alternatives considered

- **Rename the protocol identifiers with the server.** Rejected: it would break every deployed
  client, conformance suite and registry entry for no gain.
- **Keep the specification beside the server.** Rejected: specification review and server releases
  have different cadences.
- **Give presentation verbs their own protocol name.** Rejected: they are one extension of REST:ACT,
  not a second protocol.

## Consequences

- Documents here link to the spec repo for the draft, concepts and registries; wit/ and the schema
  are edited here.
- A new extension needs its own specification, token registrations and a discovery advertisement,
  and cannot alter core.

## References

- [ADR-0114](0114-presentation-verbs-normative.md), [ADR-0056](0056-presentation-verbs.md)
- #343 (ADR scope split), #357 (going public)
