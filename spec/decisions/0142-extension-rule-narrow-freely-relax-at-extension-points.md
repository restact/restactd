---
status: proposed
amends: [115]
summary: >-
  An extension may narrow the core freely and relax it only at the eight extension points (E1, E2, E4 to
  E7, E9, E10) the core lists, and only while its token is advertised. Its requirements bind servers
  that advertise its tokens and every server that offers a feature or mechanism it defines. Two named
  rules also bind a server that implements a feature without advertising it. No feature token.
---
# ADR-0142 — The extension rule: narrow freely, relax only at the core's extension points (amends ADR-0115 Decision 4)

**Status.** Proposed 2026-11-03. **Origin.** stackumi/restact#40, decision D1 of the spec split. The spec
text is the core draft's "Extension specifications" section on the split branch (stackumi/restact#64).
**Feature token:** none.

**What this ADR amends**

- [ADR-0115](0115-restact-naming-restactd-spec-split-extensions.md) Decision 4 (extension model): an
  extension no longer "must not change core behavior". It may add requirements and refusals while its
  token is advertised, and it may relax a core requirement only at a listed extension point. Gating
  now also reaches every server that offers what an extension defines, not only advertisers. The rest of
  Decision 4 stands: registration under Specification Required, no redefining of core tokens, fields or
  media types, advertisement in discovery, and a client MUST NOT assume an unadvertised extension.
- [ADR-0114](0114-presentation-verbs-normative.md) is unchanged. Presentation's client rendering rules
  still apply to every UI document, advertised or not; that was Decision 4's carve-out and it stays.

## Context

ADR-0115 made an extension "a separate specification that adds optional behavior" and forbade it to
change core behavior. That was enough for presentation verbs, the only extension then. The split of the
draft into a core and four more extensions (Objects, Events, Identity and Delegation, Connectors) needs
more. The sections that move already do things the literal rule forbids:

- Operator ownership recovery (`admin-reown`) reassigns an owner, which the core says is fixed.
- The secrets mount refuses requests the core's data plane accepts.
- A lifecycle hook runs on a data-plane write, an invocation with no request caller.
- Delegated and path-scoped tokens bound a credential below its principal's authority, so a refusal
  there comes before the answer the core gives a caller who may not read.

Leaving each of these in the core would make the core describe features it does not define. Moving them
under the old rule would make the extensions non-conforming.

## Decisions

1. **An extension may narrow the core freely.** While a server advertises an extension's token, the
   extension MAY add requirements for that server, including refusals of requests the core defines.
2. **It relaxes the core only at an extension point.** The core lists eight: E1 an operator act that
   reassigns an owner; E2 invocations the server starts with no request caller, under the registrant's
   subject alone; E4 withdrawing a runs-as-owner opt-in by an E1 act; E5 a meaning for a `null` member
   of a `PUT`; E6 the policy for an object with no `$policy` of its own; E7 serving a data-plane
   method other than by reading or writing stored data; E9 an `identity` value other than the
   runs-as-caller principal; E10 a path deeper than a verb property. E3 (credential bounds) and E8
   (coupling the verb and data planes) are retired and not reused, so the numbers keep their gaps:
   tightening a credential is narrowing, which Decision 1 already allows, and the core lets any server
   couple the planes. The list is closed. A new point is a change to the core, which needs a
   maintainer's approval like any change to the standard. An extension relaxes at a point only while
   its token is advertised.
3. **Whom an extension binds.** Its requirements on a mechanism one of its tokens covers bind a server
   that advertises that token. A server that offers anything the extension defines (an endpoint, a verb, a
   capability function, a parameter, a member, a header, an error code or a behavior) MUST advertise the
   token that covers it, so a server offering the feature is bound by the extension. A requirement on a
   mechanism none of its tokens covers binds every server that offers the mechanism.
4. **Two named rules bind a server that does not advertise.** A server that implements the feature but
   leaves out the token is still bound by:
   - the rules the Delegation draft sets for a server that implements delegated tokens without
     advertising `delegated-tokens`;
   - the rule that a server implementing targeted invalidation without advertising
     `targeted-invalidation` emits neither `Restact-Read-Set` nor `Restact-Read-Set-Coarse`.

   The clause names these two and no more. The core makes a third, related rule itself: a server that
   does not advertise `delegated-tokens` MUST refuse with `401` every bearer credential whose `aud`
   holds `restact-delegated`, a name the core reserves.
5. **Reserved names.** The core reserves names that extensions define (the `tokens/sub`, `tokens/grants`
   and `tokens/exchange` paths, `history` and `rollback`, the lifecycle-hook and event names). A server
   MUST NOT give a reserved name another meaning whether or not it advertises the extension. Whether a
   client may use the name is set where the name is defined.

## Alternatives considered

- **Keep ADR-0115's literal rule and leave every interaction in the core.** The core would then describe
  ownership recovery, the secrets-mount refusals, hooks on writes and delegation bounds without defining
  them, and it would stay far above the size goal of the split. Rejected.
- **Let an extension relax anything while its token is advertised.** A later extension could then relax
  a security MUST quietly. The closed list of points puts every relaxation in front of a core reviewer.
  Rejected.
- **A wide switched-off clause: every extension's rules bind a server that implements the feature but
  does not advertise it.** No black-box check can tell such a server from one without the feature, so
  the clause would bind in name only. Rejected for the two named rules. Clients stay protected by the
  core rule that a client MUST NOT assume an unadvertised feature.

## Consequences

- Each extension point is new core text, and each extension use of one is a place a reviewer checks.
- A server that offers an extension's feature but omits its token is non-conforming on the advertisement
  rule, not only on the extension's own requirements.
- Whether a server that implements delegated tokens or targeted invalidation leaves out the token cannot be seen from
  outside by asking discovery. A black-box suite can still probe each rule's effect: send a bearer credential with the
  reserved `aud`, and look for the two read-set header fields. Review of the text checks each use of an extension point.
- restactd falls short of three of these rules today, tracked in stackumi/restactd#963: its OIDC path accepts a
  bearer whose `aud` holds `restact-delegated` on a host that does not advertise `delegated-tokens`, and the
  read-set headers and the hook names do not yet meet the reservations. The rest of what the extensions require is
  behavior it already has.

## Channel reach

Per stackumi ADR-0052: no change to the wire, so none for the HTTP API, the host `/mcp` facet, the
`restact mcp` bridge or the `plugins/` skills. The ADR changes how the specification documents relate.

## Residual risk

- **A later extension relaxes a security MUST.** The closed list of extension points and a review of each
  use are the guards. A reviewer who misses a use is the remaining gap.
- **A server implements an extension and leaves out the token.** Outside the two named rules, nothing but
  the advertisement rule of decision 3 binds it, and that rule is itself checked only by reading what the
  server serves.
- **ADR-0115 reads as the current rule.** This ADR amends it in place of rewriting it; a reader of
  ADR-0115 Decision 4 alone gets the older rule.

## References

stackumi/restact#40, stackumi/restact#64; ADR-0114, ADR-0115, ADR-0111 (E1, E4), ADR-0083
(`targeted-invalidation`), ADR-0087 (secrets mount). The core draft's "Extension specifications" section.
