---
status: accepted
amends: [109, 111, 139]
summary: >-
  GET …:verb/meta answers route and verb exactly as discovery's entry gives them, plus owner, grants (gated
  capabilities held), limits and sourceMediaType for a source verb. boundVia and paused move to the top level;
  a data property's default and acl leave meta for …/props. Every verb property that serves GET lists HEAD.
---
# ADR-0206 — The `meta` body is the discovery entry plus named members; `HEAD` on verb properties (restactd#2229)

**Status.** Accepted 2026-12-19 (Nathan Byrd: the ruling approved moving a data property's `default` and `acl` out of `meta`, leaving them only at `…/props`, with `restact mcp`'s `get_verb` adding the `props` body, and amending ADR-0139 and the M16 test accordingly). The standard text was ruled by a maintainer on restact/restact#301
(2026-12-17) and merged as restact/restact#326 (2026-12-18). · **Date:** 2026-12-19 · **Amends:** ADR-0109
(D6 c: where `boundVia` sits), ADR-0111 (D4: where `paused` sits), ADR-0139 (`meta` no longer serves a fuller
descriptor than discovery) · **Feature token:** none; this brings an existing surface to a MUST of the core ·
**Driven by:** restactd#2229, restact/restact#301, restact/restact#326 · **Relates to:** ADR-0191 (the ownership
marker stays out of `meta`), ADR-0205 (what a verb holds). No `wit/`, x-restact schema, draft or registry change.

## Context

The core called `meta` the per-verb authoritative record and gave its body no shape, so restactd and
restact-js answered differently. The merged text fixes a minimum: `meta` is a JSON object whose `route` and
`verb` equal those of the verb's discovery entry, as discovery gives them to a caller who may read the verb's
declarations; `ownedByCaller` stays out. Four optional members have a fixed meaning when sent (`owner`,
`sourceMediaType`, absent for an executable, `limits`, the limit members of a `capabilities` object, and
`grants`, the gated capabilities granted, required on a server that gates any). Every reader sees one body.
Every verb property that serves `GET` serves `HEAD` under the same authorization, and `Allow` names it.

restactd answered `{route, verb}` where `verb` was the unredacted descriptor (each data property's `default`
and `acl` included) plus `boundVia` (ADR-0109 D6 c) and `paused` (ADR-0111 D4), while discovery's entry
carries a descriptor without those for every caller. `Allow` on every verb property omitted `HEAD`, though the
host already answered `HEAD` by running the `GET` path.

The Delegation draft puts `boundVia` ("its `meta` ... MUST carry `boundVia`") and `paused` ("its `meta` ...
carries `paused: true`") in `meta`, not in the descriptor.

## Decisions

**D1. The body.** `meta` is built by one function beside discovery's entry builder, from the same registry
snapshot and the same descriptor renderer: `route`; `verb`, the value discovery puts in the entry; `grants`;
`limits`; `owner`; `sourceMediaType` for a verb deployed from source; `boundVia` while the verb is stamped;
`paused: true` while a hook is paused. No member reads the caller, and every top-level name is a host constant.

**D2. One renderer, one snapshot.** The descriptor has one rendering, which never carries a data property's
`default` or `acl`; the full rendering, whose only caller was `meta`, is removed. The registry builds the
`VerbInfo` that discovery and `meta` read with one function, and that snapshot carries `paused`, so `meta`
reads one consistent state.

**D3. Data-property defaults and ACLs.** They leave `meta`. `GET …:verb/props`, gated by the same `read`,
keeps serving them; names, `scope`, `final`, `type` and `inherit` stay in `verb.dataProperties`, as
discovery shows them.

**D4. `grants`.** The names `n` of `compose`, `object`, `event`, `llm`, in that order, for which
`rest-act:plugin/<n>` is in the rendered descriptor's `capabilities.interfaces`, which already lists what the
verb holds (declared less withheld, ADR-0205). Always sent, `[]` when none: this host gates capabilities.
`webhook` never appears (not implemented, ADR-0205 D5); `identity`, `host`, `request` and `response` have no
grant flag.

**D5. `limits`, `owner`, `sourceMediaType`.** `limits` copies the limit members present in the rendered
`verb.capabilities` (a native: `maxDurationSeconds` only), so a value given in both places is equal by
construction. `owner` is the policy owner, the string `GET …:verb/policy` already returns to the same readers.
`sourceMediaType` is sent only when the stored media type is neither `application/wasm` nor the native marker.

**D6. `HEAD` and `Allow`.** The table that feeds `OPTIONS` and every `405`'s `Allow` lists `HEAD` after
`GET` on `code`, `policy`, `meta`, `props` and `history`; `rollback` stays `POST, OPTIONS`. Dispatch is
unchanged: `HEAD` already runs the `GET` handler under its authorization and empties the body.

**D7. No token, no switch, no dual placement.** The change meets a MUST of the core. A token would advertise
compliance with a MUST, a switch would let an operator make the host non-conformant, and keeping `boundVia` or
`paused` inside `verb` as well would break the equality.

**D8. Conformance.** Two checks, both core and `Must`, each applicable only where `OPTIONS` shows the property
serves `GET`: `CORE/META-ENTRY` (`route` and `verb` equal the entry; no `ownedByCaller`; `grants` and
`limits` well formed; when the server is seen to withhold `object` on `deny`, `grants` is present and says
so; two readers' bodies are equal) and `CORE/VPROP-HEAD` (`Allow` that names `GET` names `HEAD`, and `HEAD`
answers the `GET`'s status with no body).

## Alternatives considered

- **Discovery gives the full descriptor to callers who may read the declarations**, which the draft's wording
  permits, so `meta.verb` stays full. Rejected: the Ownership marker section says the `verb` object describes the
  verb the same way to every caller shown it; discovery, `/openapi.json` and the facet's `list_verbs` would vary
  per reader inside the descriptor, add a `read` decision per listed verb, and put a possibly secret `default`
  into a document clients cache.
- **A full `dataProperties` at the top of `meta`.** Rejected: it duplicates `…/props` under the same gate and
  puts two data-property lists in one body.
- **`boundVia`/`paused` stay in `verb` and join discovery.** Rejected: the Delegation draft places them in
  `meta`, and discovery would show an actor id to execute-only and anonymous callers.
- **Move them to `…/history` or `…/policy`.** Rejected: `history` is `write`-gated, so readers would lose them,
  and `policy` is a writable representation with a strict body.
- **Omit the optional members.** Rejected: they cost nothing, disclose nothing new to the same readers, and
  restact-js sends them, so a client reads one shape on both hosts.
- **`grants` from the stored flags.** Rejected: a flag never adds an import; reading the rendered interfaces
  gives what the verb holds and cannot disagree with `capabilities.interfaces`.

## Consequences

- A breaking change for readers of `meta.verb.boundVia`, `meta.verb.paused` and
  `meta.verb.dataProperties[].default`/`acl`; the project is pre-1.0 and the CHANGELOG marks it.
- `restact mcp`'s `get_verb` passes the new members through and adds the `…/props` body, since no other bridge
  tool reads full declarations.
- Both executors answer from the parent's registry, and every member comes from record fields that the Mem,
  filesystem and PostgreSQL stores already keep: no store or worker change, no migration.
- `HEAD` costs nothing new: it already ran; `Allow` now says so.

## Channel reach (consumer ADR-0052)

HTTP API: the change. `restact mcp`: `get_verb`'s result changes shape (top-level `boundVia`/`paused`, new
members, `props`). Plugins: the cheat-sheets that describe `meta` change; no plugin script reads it. The `/mcp`
facet and `/openapi.json` already use the discovery descriptor and do not change. The `restact` CLI reads only
`route` and `verb` members that stay.

## Residual risk

- A client that read data-property `default`/`acl` from `meta` gets an omission, not an error.
- `limits` inherits the gaps of `capabilities`: `maxInputBytes` and `maxOutputBytes` are not advertised.
- The `meta` body has no x-restact `$defs`; adding one is a schema change that needs a maintainer's approval.

## References

restact/restact#301, restact/restact#326 (core "Verb properties (the program itself)": "The `meta` body", "Who
sees it", "`HEAD`"; Delegation draft "The `boundVia` member" and "A paused hook"); restact-js#699;
ADR-0109, ADR-0111, ADR-0139, ADR-0191, ADR-0205; design `.superpowers/sdd/2229-verb-meta/design.md`.
