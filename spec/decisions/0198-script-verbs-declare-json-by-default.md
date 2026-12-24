---
status: accepted
summary: >-
  A JavaScript or Python deploy with no `produces` declares `application/json`, the type its runner gives an object or
  array. A wasm component keeps the `application/octet-stream` fallback, an explicit `produces` always wins, and a
  verb that returns text declares `text/plain`.
---
# ADR-0198 — Script verbs declare application/json by default (restactd#2201)

**Status.** Accepted 2026-12-15; option 1 of restactd#2201 ruled by Chris Byrd, 2026-12-15 · **Date:** 2026-12-15 ·
**Feature token:** none · **Driven by:** restactd#2201; restact-js#691 is the client counterpart ·
**Relates to:** ADR-0024, ADR-0025, ADR-0102, ADR-0153, ADR-0161, ADR-0193. Only the description text of `produces` in
the x-restact schema changes; no `wit/`, registry or draft change.

**Amended 2026-12-24 (restactd#2409), approved by Chris Byrd:** the record stores only a declared `produces`, and a
default follows the language of the current code, so a component that replaces a script with no declared
type no longer answers JSON.

## Context

A verb deployed without `produces` answered `application/octet-stream`. The JavaScript and Python runners serialise a
returned object or array as JSON, so most script verbs sent JSON under an opaque type: a browser downloaded it, and
`fetch` and OpenAPI clients did not parse it. Every quickstart had to pass `produces=application/json`. The host never
infers a type from the bytes a verb returns, and the runners return a string as its bytes, not JSON-encoded.

## Decision

- A verb whose current code is JavaScript or Python and whose author declared no `produces` has
  `produces = application/json`; the record stores only a declared `produces`, and the default is worked out from the
  current code when the verb is read. Discovery, `meta`, `/openapi.json`, the `/mcp` facet and the response's
  `Content-Type` all show it. Startup seeding (ADR-0193) applies the same rule.
- A wasm component with no `produces` keeps today's fallback, `application/octet-stream`.
- An explicit `produces` always wins.
- A redeploy without `produces` declares the default again, as for every deploy option (ADR-0102). A code replacement
  (`PUT :verb/code`) or a rollback keeps a declared type, and a default follows the new code.
- A verb that returns text declares `produces=text/plain`, and one that returns bytes declares their type. The docs
  and examples say so; the host does not check, because it does not parse script sources.

## Consequences

- A script verb that returns an object needs no `produces`.
- A script verb that returns a string and declares nothing is labelled JSON and its body may not parse. The `/mcp`
  facet and the bridge already fall back to text for a JSON-labelled body that does not parse (ADR-0153), so the
  mistake is visible but not fatal.
- An `http=true` script verb (ADR-0161) with no `produces` leads `httpVerb.produces` with `application/json`.
- ADR-0153's observation that most verbs declare no type now holds only for wasm components.
- There are no deployments, so nothing is migrated.
