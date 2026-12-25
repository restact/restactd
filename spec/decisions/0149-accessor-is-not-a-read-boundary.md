---
status: accepted
amends: [31, 37]
summary: >-
  An accessor's execute policy governs only the data-plane method it serves; every other read and
  write path stays under the object's $policy and property ACLs. A get or list deploy, or a narrowing
  of its execute, warns via Restact-Warning when execute is narrower than the read it fronts, and a
  deploy under any accessor name says the name serves a method (D6). Advisory only. No token or WIT change.
---
# ADR-0149 — An accessor is not a read boundary; the deploy warns (restactd#1137)

Accepted 2026-11-07 by Chris Byrd. Amends ADR-0031 §3 and ADR-0037 (what an accessor's policy governs). No feature
token. **No `wit/` change.**

## Context

ADR-0031 §3 lets an accessor's `execute` policy replace the `$policy` gate for the method it
serves. Every other read path (`get-at`, `get-bytes-at`, `query`, `GET /act` listing, SSE subscribe,
`?meta=`, a sub-token `GET`, `readers:`) never consults the accessor. Since ADR-0108 D1 a deployed
verb is born `execute=[owner]`, while an object with no `$policy` reads `[public]`, so on an
authenticated host the common accessor deploy gates the bare `GET` and leaves every other path
public. Finding F5 of the #975 review.

## Decisions

- **D1 — The boundary.** An accessor's `execute` policy governs only the method it serves. The
  object's effective `$policy` and property ACLs govern every other path, for reads and writes. A
  private object needs a `$policy` or a governing anchor (ADR-0062); an accessor shapes a response
  and does not guard the data.
- **D2 — The advisory.** `POST /act/modules` (`201`) and `PUT …/policy` (`204`) for a verb named
  `get` or `list`, with accessor dispatch on, carry
  `Restact-Warning: accessor-read-boundary;verb=<get|list>;target=<object|instance>` (an RFC 9651
  List of Tokens) when the stored `execute` is narrower than the read it fronts. `PUT …/code` and
  rollback keep the policy and send nothing. A client ignores unknown members.
- **D3 — Which read.** A concrete route: the effective read of the object it is deployed on, only
  when the object exists and the caller manages it. A pattern route whose only `{…}` is the last
  segment: the read a new instance gets without its own `$policy` (the default, or the nearest
  marked anchor at or above the route's literal prefix, which the caller must manage along with the
  prefix object). Anything else, a refused gate, or a store fault: no header.
- **D4 — Narrower.** Both sides normalize to atoms (`Everyone`, `Anon`, `Sub`, `Role`, `Group`,
  `Scope`, `Claim`); `owner` and `prop:` resolve against their record; `readers:Q` expands one level
  when the caller manages `Q`, at most 8 expansions, each a read of that object plus its ancestors. On an authenticated
  host the header is sent when some read atom is in neither `execute` nor covered by `public`; on an open host, only when the read admits
  the anonymous caller and `execute` does not.
- **D5 — No token, no switch.** The header is reference-host advisory output; its absence asserts
  nothing. `RESTACT_ACCESSOR_DISPATCH=off` removes it with the accessors.
- **D6 — The name notice (2026-12-15, #2203).** A `POST /act/modules` (`201`, create or replace) of a verb
  named `get`, `list`, `create`, `update`, `set` or `delete`, with accessor dispatch on, carries the
  `Restact-Warning` member `accessor-name;verb=<name>` and one entry in the body's `warnings` saying the
  name now serves a data-plane method on its object and is not a read or write boundary. It is absent on
  `PUT …/code` and `PUT …/policy`, and whenever dispatch is off. It is comma-joined after
  `accessor-read-boundary` when both apply. Every member is a fixed string, so nothing request-derived
  reaches the header. A client that does not know the member ignores it; the CLI keeps only members it
  knows and prints the body entry.
  The body entry is allowed here despite the first alternative below: the deploy answer is the author's own
  response. `restact deploy` and the `restact mcp` deploy tool print the header members they know and drop
  the rest, and they know only `accessor-read-boundary`, so a header-only `accessor-name` would reach neither;
  the body entry reaches both (the issue asked for both). `PUT …/policy` stays header-only.

## Alternatives considered

- A `warnings` body member: `PUT …/policy` is a `204` that conformance pins; one channel for both
  sites wins.
- The `Warning` header: obsoleted by RFC 9111.
- Refusing the deploy: narrow accessors over private objects are legitimate, and the check cannot see
  every instance.
- A discovery feature token: two standard changes for advisory output.
- Checking on every `$policy` write: a resolve per object write, and it would show verb policy to a
  writer who may not read the verb. Left to a follow-up.

## Consequences

- Authors of the common accessor deploy on an authenticated host see a warning in the CLI and the
  `restact mcp` bridge.
- The check reads the store a few times per accessor deploy or policy write, on both executors and
  every store through the same `Executor` method.
- Silence is not a privacy guarantee; the docs say what the check covers.

## Channel reach

The HTTP API gains the header on two responses; the `restact` CLI prints the `accessor-read-boundary` member
and the `restact mcp` bridge returns it in `deploy_verb` and `set_verb_policy` results. Neither knows
`accessor-name`, so a deploy's name notice reaches them through the body `warnings` entry that both print; the
`plugins/` cheat-sheets state the boundary. The host `/mcp` facet cannot deploy and is unchanged.

## Residual risk

- A `$policy` widened after the deploy, an instance with its own wider `$policy`, and descendants
  served through the ancestry walk are not checked.
- Write accessors against `$policy.write`/`delete` get docs only.
- Silence where the default would warn hints that a governing anchor the caller cannot manage exists
  above an object the caller does manage; that is already observable by reading a child as another
  principal.
- Rare over-warnings: claim aliasing, objects whose every property ACL is narrower, `readers:` at an
  object the caller does not manage.

## References

restactd#1137, restactd#975 (F5); ADR-0031, ADR-0037, ADR-0062, ADR-0108, ADR-0142; RFC 9651,
RFC 9111. Draft, "Active properties" (accessor dispatch).
