---
status: accepted
summary: >-
  A server has a base URL (scheme, authority, path prefix). A client joins a path to it as text, finds
  discovery at <base>/.well-known/restact, resolves URI references (Location, service.openapi, $links,
  $verbs) against the request URL, and never derives the base. Object paths and routes carry no prefix.
  restactd's prefix is empty, so the server does not change.
---
# ADR-0163 — Base URL with a path prefix

Accepted 2026-11-11, recording Nathan Byrd's decision for the specification. It states what the Core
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
  authority and the prefix, with no trailing slash. Resolving a path as an RFC 3986 reference against a base
  such as `https://h.example/restact` drops the prefix (`/v1/x` replaces `/restact`), so a client never
  resolves a path it writes itself; it appends. A trailing `/` on a configured base is trimmed before the
  join.
- **D2 — Discovery is at `<base>/.well-known/restact`.** A client is given the base URL. It does not derive
  the base from some other URL and does not ask the origin's root, since a prefixed server answers nothing
  there.
- **D3 — Object paths and routes carry no prefix.** The discovery `route`, a `$name`, an event topic, a
  `readers:<path>` grant, an MCP tool argument and a compose path name an object or verb inside the
  server. They are the same on a server with any prefix, so a stored value or a deployed verb does not
  depend on where the server is mounted.
- **D4 — URI references carry the prefix, and the reader resolves them.** `Location`, `service.openapi`,
  `$links` and `$verbs` are references a client follows. A prefixed server
  writes them with the prefix, and the client resolves each against the URL of the request that returned it
  (RFC 3986 section 5), so an absolute-path reference such as `/restact/operations/1` is not joined to the
  base a second time.
- **D5 — A prefixed server's OpenAPI description has a `servers` entry.** It names the base URL, and its
  paths are written without the prefix, as D3 writes routes, so the description reads the same under any
  mount.
- **D6 — A prefixed server MUST send the verb-output Content-Security-Policy.** A server that owns its
  origin SHOULD send it. A prefixed server shares its origin with whatever else the proxy serves, so a
  verb's output could otherwise run script with that origin's authority.

## What restactd does

The prefix is empty, so the host does not change and has no prefix option. The places a prefix option
would touch are the references it writes and its route table:

- `Location` and `statusUrl` on the accepted async invocation (`invoke.rs`, where the status URL is built),
  the management-write `Location` (`management.rs`) and the registration `Location` (`registrations.rs`),
  which write `/operations/{id}` and `/v1/...` from the root.
- The route table assembled in `build_router_with` and `build_router_rooted` (`lib.rs`), which mounts every
  fixed route at the root.
- The OpenAPI document (`openapi_doc.rs`), which passes an operator's `servers` through (ADR-0055) and
  needs nothing at the empty prefix.
- The built-in site (`site/`), which is served at the root and uses root paths.

Adding the option later is additive and is not part of this decision.

## How the clients resolve

- **Conformance runner.** `join_base` appends a path the runner writes to `RESTACT_BASE_URL` as text.
  `resolve_ref` resolves a server-supplied reference against the URL of the request that returned it,
  and `location_id` takes an operation id from the last non-empty segment of a `Location`. A reference
  that resolves to another origin carries no `authorization` header.
- **`restact` and the MCP bridge.** Both join as text; the bridge resolves `service.openapi` against
  `<base>/.well-known/restact`. Checking the CLI's handling of `Location` and `statusUrl` and the bridge's
  own hint is separate work.
- **Skills.** Each says the URL it is given is a base URL, appends paths to it as text, follows `Location`
  by resolving it against the request URL, and never tries the origin's root.

## Alternatives considered

- **Resolve every path as a reference.** Rejected: it drops the prefix (D1).
- **Derive the base from the discovery URL, or probe the origin's root.** Rejected: a client then guesses,
  and a root probe may reach a different application on a shared origin (D2).
- **Put the prefix in object paths and routes.** Rejected: a stored `$name`, a topic or a grant would then
  be wrong after a remount, and the same verb would have a different route on two servers (D3).
- **Write every reference as an absolute URL.** Rejected: a server behind a proxy does not know its public
  authority, and a path reference is what a proxy can rewrite.
- **A `RESTACT_BASE_PATH` option on restactd now.** Not decided here; the empty prefix is complete for the
  reference host.

## Consequences

- A client that follows D1 to D4 works against restactd and against a prefixed server alike.
- The conformance runner no longer doubles the prefix on a `Location` (D4).
- The skills teach a base URL, so an agent given a prefixed server does not request the root.

## Channel reach

The data plane, discovery, async and the OpenAPI description are covered by D1 to D5. The `restact mcp`
bridge already joins as text, and an MCP tool argument is an object path (D3). The skills and the
client-facing docs describe the base URL.

## Residual risk

- The conformance checks that need a prefixed server (discovery at the base, references under the base, no
  prefix in a `route`, the CSP) wait for a prefixed server to run against.
- The bridge's own `Location` hint still names the root path.
- A server behind a proxy that strips the prefix must still write it into references (D4); the host cannot
  detect a mount it does not know.

## References

ADR-0054, ADR-0055; the Core draft's section on the base URL; RFC 3986 sections 5 and 6;
`conformance/src/client.rs`.
