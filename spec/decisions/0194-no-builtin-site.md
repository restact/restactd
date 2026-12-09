---
status: proposed
amends: [22, 52, 54]
summary: >-
  The reference host serves no website. The 20 built-in site routes, the repo_doc fallback,
  HostBuilder::with_builtin_site(), RESTACT_BUILTIN_SITE and RESTACT_SITE_DIR are removed; every unmatched path gets the
  one 404 shape and an embedder owns /. The playground becomes a static bundle in examples/playground/ that calls a host
  over CORS.
---
# ADR-0194 — The reference host serves no website; the playground is a static example (restactd#2001)

**Status.** Proposed 2026-12-08; scope ruled by Chris on 2026-12-08 (full extraction now, the marketing and use-case pages deleted, the playground moved, `docs.html` and `reference.html` dropped, the loopback CORS preset, `frame-ancestors 'self'` kept, no `Allow` via CORS). **Date:** 2026-12-08 · **Supersedes:** ADR-0106 (on acceptance, when 0106 becomes a stub) · **Amends:** ADR-0022 D7 (the `repo_doc`
allowlist goes), ADR-0052 (the `with_builtin_site` builder method goes), ADR-0054 (the `repo_doc` contrast goes) ·
**Feature token:** none · **Driven by:** restactd#2001, restactd#2002, restactd#1996.

## Context
- The built-in site (ADR-0106) is 20 fixed GET routes plus `repo_doc`, which serves six directories of the working directory.
  It is off by default.
- From a checkout `repo_doc` serves `examples/*/target/` build metadata (restactd#2002); `reference.js`'s `esc()` misses quotes
  (restactd#1996, CodeQL alert 2).
- Its script runs on the API origin. Release images ship no site, and no black-box, conformance or MCP suite uses a site route.
- The draft names no path the site serves; a host without it is exactly as conformant.

## Decisions
### D1 — Removed
`site.rs`'s routes and `repo_doc`, `HostBuilder::with_builtin_site()`, `RESTACT_BUILTIN_SITE` and `RESTACT_SITE_DIR`. A leftover
variable is ignored, which fails closed. `healthz` and `not_found*` move to `http_util.rs`.

### D2 — One 404
Every unmatched path answers ADR-0106 D4's body, serialised with its members sorted:
`{"detail":"no resource at /x","restact_code":"not-found","restact_verb":"","status":404,"title":"Not Found","type":"about:blank"}`
(ADR-0106 D4 spells the same members in a different order; the bytes on the wire are the sorted ones and do not change). `restact_verb` is `""` for a path with no colon and the text from the last colon onward for one that has it, so `/a:b` answers `":b"`. An embedder may register `GET /` and any path outside the protocol's prefixes.

### D3 — Content
The content pages, `docs.html` and `reference.html` are deleted. Discovery and the self-check move into the playground; the WIT
viewer is dropped.

### D4 — The playground
`examples/playground/` is a static bundle with no build step: base `http://127.0.0.1:8080`, overridable with `?host=` (http or
https only), holding no credential and the only copy of the six example scripts the seed bundle (ADR-0193) deploys.
`make playground` serves it on 127.0.0.1:9160.

### D5 — `make run`
`make run` and `make docker-run` preset `RESTACT_CORS_ALLOW_ORIGIN=http://127.0.0.1:9160,http://localhost:9160`.

### D6 — CSP
`STRICT_CSP` keeps `frame-ancestors 'self'`: an embedder serving its UI from the host's origin may frame a verb's HTML in a
sandboxed iframe, and every other origin is refused.

### D7 — CORS
CORS does not expose `Allow`.

### D8 — Image
The image stops copying `site/`, `openapi/`, `wit/` and `conformance/` and copies the playground's example scripts for the seed
bundle.

## Threat model
Removal only. The host loses a working-directory file server and 20 routes. The playground moves off the API origin and holds no
credential. A crafted `?host=` link points it at a hostile server whose answers it renders escaped. The `make run` preset admits
whatever serves on port 9160 locally, which could already reach an open loopback host.

## Alternatives considered
- **(b) Serve the site as REST:ACT content.** Rejected: `STRICT_CSP` forbids script in verb output; relaxing it weakens the
  stored-XSS defence.
- **(c) Compose with a pinned proxy.** Deferred, optional.
- **(d) Keep the pages, drop `repo_doc` only.** Rejected: first-party script stays on the API origin with the builder method and
  stale pages.
- **Move the playground to restact-site.** Rejected: it is a tool for this host's verbs, tested with them.

## Consequences
- Breaking for embedders calling `with_builtin_site()`, before the first release.
- A first run is two processes; `make run` and `scripts/demo.sh` bring it back to one command.
- Rendered docs stay reachable by URL; there is no framed reader.
- Closes restactd#2002 and restactd#1996.

## Channel reach (consumer ADR-0052)
HTTP API: the stock binary loses opt-in routes; a default host is unchanged. `restact mcp`: none. `plugins/`: the embed-host
skill drops the builder method; the publish-verbs templates change their vendored path.

## Residual risk
- Developers need a CORS origin to use the playground against any host other than `make run`'s.
- The use-case write-ups are lost unless restact-site takes them.

## References
ADR-0022, ADR-0023, ADR-0052, ADR-0054, ADR-0106, ADR-0117, ADR-0193; restactd#2001, restactd#2002, restactd#1996.
