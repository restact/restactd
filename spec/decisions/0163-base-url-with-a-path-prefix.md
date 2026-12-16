---
status: accepted
summary: >-
  A server has a base URL (scheme, authority, path prefix). A client joins a path to it as text, finds
  discovery at <base>/.well-known/restact, resolves URI references (Location, service.openapi, $links,
  $verbs) against the request URL, and never derives the base. Object paths and routes carry no prefix.
  restactd's prefix is empty, so the server does not change.
---
# ADR-0163 — Base URL with a path prefix

Accepted 2026-11-11, recording Nathan Byrd's decision for the specification. It states what the core
draft's base URL text requires, what the reference host does about it, and how the clients in this repo
resolve what a server returns. **No `wit/`, x-restact schema shape or discovery-shape change.** The schema
changed in its descriptions only.

## Context

The drafts wrote every path from the root of the origin: `/v1/...`, `/operations/...`,
`/.well-known/restact`. A server mounted under a path, such as an implementation behind a reverse proxy at
`https://h.example/restact/`, would have to break that, and a client written against the root would
request the wrong URL against it. restactd owns its origin and mounts at the root, so for it the prefix is
empty. The rule matters for clients, the conformance runner, the OpenAPI description and the skills, which
all have to work against a server that has a prefix.

## Decisions

- **D1 — A request URL is the base URL followed by the path, joined as text.** The base is the scheme, the
  authority and the prefix. The prefix is empty or one or more `/`-led segments (`segment-nz` of RFC 3986
  section 3.3, never `.` or `..`), so it never ends in `/`. Resolving a path as an RFC 3986 reference against a base
  such as `https://h.example/restact` drops the prefix (`/v1/x` replaces `/restact`), so a client never
  resolves a path it writes itself; it appends. A trailing `/` on a configured base is trimmed before the
  join.
- **D2 — Discovery is at `<base>/.well-known/restact`.** A client is given the base URL. It does not derive
  the base from some other URL, whether by dropping segments or by asking the origin's root, because
  nothing in a URL marks where the prefix ends. The root may answer, as another application on the origin.
- **D3 — Object paths and routes carry no prefix.** The discovery `route`, a `$name`, an event topic, a
  `readers:<path>` matcher, a path a verb passes to a capability interface (`get-at`, `set-at`, `query`) or
  composes, and an MCP tool argument name an object or verb inside the
  server. They are the same on a server with any prefix, so a stored value or a deployed verb does not
  depend on where the server is mounted.
- **D4 — URI references carry the prefix, and the reader resolves them.** `Location`, the `Link` header,
  `service.openapi` and the values of `$links` and `$verbs` are references a client follows. A server
  writes each so that it resolves to a URL under its base URL, so on a prefixed server a reference that
  begins with `/` carries the prefix. The client resolves it against the URL of the request that returned
  it (RFC 3986 section 5), so `/restact/operations/1` is not joined to the base a second time. A `$links` or
  `$verbs` value is an absolute URI or begins with `/`, because a representation also reaches a reader with
  no URL of its own to resolve against, such as a tool result from the `restact mcp` bridge.
- **D5 — A prefixed server's OpenAPI description has a `servers` entry.** It names the base URL, and its
  paths are written without the prefix, as D3 writes routes, so the description reads the same under any
  mount.
- **D6 — A server that shares its origin MUST send the verb-output Content-Security-Policy.** A server
  shares its origin when its base URL has a prefix, and also when the prefix is empty and the origin serves
  other content, as behind a proxy that routes some paths elsewhere. A server that owns its origin SHOULD.
  The same rules apply to every other response whose body a client supplied, such as a verb's source or
  stored bytes served under their written media type. Without it a verb's output could run script with the
  authority of the application beside it. The draft's "Security Considerations" section has the rule.
  For restactd that is `X-Content-Type-Options: nosniff` and the strict Content-Security-Policy on every
  verb output (`harden_verb_output_headers`), every stored blob and the verb-source response
  (`GET :verb/code`), whatever the prefix.

## What restactd does

The prefix is empty, so the host does not change and has no prefix option. The places a prefix option
would touch are the references it writes and its route table:

- `Location` on the accepted async invocation (`invoke.rs`), the management-write `Location`
  (`management.rs`) and the registration `Location` (`registrations.rs`), which write `/operations/{id}`
  and `/v1/...` from the root.
- The route table assembled in `build_router_with` and `build_router_rooted` (`lib.rs`), which mounts every
  fixed route at the root.
- `service.openapi`, written as `/openapi.json` in `service_config_json` (`discovery.rs`) and again as
  `info.x-restact.openapi` in the generated document. Both are path-absolute references, so a prefix would
  have to be written into them.
- The OpenAPI document (`openapi_doc.rs`), which passes an operator's `servers` through (ADR-0055) and
  needs nothing at the empty prefix.
- The built-in site (`site/`), which is served at the root and uses root paths.

Adding the option later is additive and is not part of this decision. Such an option takes the prefix from
configuration. The draft forbids taking it from a request header unless a proxy the server is configured to
trust supplies that header, because a prefix a client can choose reaches other clients through every
reference in a cached response.

## How the clients resolve

- **Conformance runner.** `join_base` appends a path the runner writes to `RESTACT_BASE_URL` as text.
  `resolve_ref` resolves a server-supplied reference against the URL of the request that returned it,
  and `location_id` takes an operation id from the last non-empty segment of a `Location`.
- **`restact` and the MCP bridge.** Both join as text; the bridge resolves `service.openapi` against
  `<base>/.well-known/restact`. How the CLI follows `Location` and the operation resource, and the bridge's own hint,
  are checked separately.
- **Skills.** Each says the URL it is given is a base URL, appends paths to it as text, follows `Location`
  by resolving it against the request URL, and never tries the origin's root.
- **Credentials stay under the base URL.** A server that shares its origin shares it with other
  applications, so the origin is not the boundary of what the caller's token was issued for. A request to a
  reference a server returned carries the caller's bearer only when the reference resolves under the base
  URL: the same origin, and a path equal to the prefix or under it segment by segment, after dot segments
  are resolved (`/restact` does not cover `/restactx`); a path holding an encoded slash or backslash is not
  under the base, since proxies decode them. Anything else is requested without an
  `authorization` header. The conformance runner's `send_ref`, the CLI's operation follow, the bridge's
  per-caller `service.openapi` fetch and the `watch-operation.sh` skill script all apply this rule; the shell
  script sends a reference with a dot segment or a backslash without the token, rather than resolving it. With an
  empty prefix it is the same-origin rule, still without the encoded separators.

## Alternatives considered

- **Resolve every path as a reference.** Rejected: it drops the prefix (D1).
- **Derive the base from the discovery URL, or probe the origin's root.** Rejected: a client then guesses,
  and a root probe may reach a different application on a shared origin (D2).
- **Put the prefix in object paths and routes.** Rejected: a stored `$name`, a topic or a grant would then
  be wrong after a remount, and the same verb would have a different route on two servers (D3).
- **Write every reference as an absolute URL.** Rejected: a server behind a proxy does not know its public
  authority, and a path reference is what a proxy can rewrite.
- **A `RESTACT_BASE_PATH` option on restactd now.** Not decided here; the empty prefix is complete for the
  reference host. If one is added, it reads its value from configuration and never from a request header
  (see "What restactd does").

## Consequences

- A client that follows D1 to D4 works against restactd and against a prefixed server alike.
- The conformance runner no longer doubles the prefix on a `Location` (D4).
- The skills teach a base URL, so an agent given a prefixed server does not request the root.

## Channel reach

The data plane, discovery, async and the OpenAPI description are covered by D1 to D5. The `restact mcp`
bridge already joins as text, and an MCP tool argument is an object path (D3). A reference inside a tool
result is absolute or begins with `/` (D4), since the reader has no request URL to resolve it against. The
skills and the client-facing docs describe the base URL.

## Residual risk

- The conformance checks that need a prefixed server (discovery at the base, references under the base, no
  prefix in a `route`, the CSP) wait for a prefixed server to run against.
- The bridge's own `Location` hint still names the root path.
- A server behind a proxy that strips the prefix must still write it into references (D4); the host cannot
  detect a mount it does not know.
- The one absolute URL the reference host writes, a `/mcp` blob resource's uri, takes its origin from the operator's
  `RESTACT_PUBLIC_ORIGIN` and never from a request (ADR-0153 amendment 2026-12-15); it carries no prefix.

## References

ADR-0054, ADR-0055; the core draft's "Base URL" section; RFC 3986 sections 5 and 6;
`conformance/src/client.rs`.
