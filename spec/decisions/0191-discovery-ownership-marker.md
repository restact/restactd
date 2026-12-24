---
status: accepted
amends: [139]
summary: >-
  Each discovery verb entry gains ownedByCaller (feature verb-owned-by-caller, always advertised): true when the
  caller owns the definition at that route and its owner also wrote the code, declarations and props (D7); else
  false, always for anonymous. Not in the verb descriptor. One builder serves discovery and list_verbs. Names no principal.
---
# ADR-0191 — The discovery ownership marker (restact#222)

Amended by [ADR-0196](0196-lent-authority-runs-only-owner-written-code.md): each code write also records whether its credential had full authority.

Amended by [ADR-0215](0215-saving-code-over-an-inherited-verb.md): a code write that creates a definition over an inherited verb sets its code, declaration and property writers to the caller (D7).

**Status.** Accepted 2026-12-01, approved by Christopher Byrd (maintainer), including the Standard text (a paragraph in the
core draft's "Discovery" section, a Security Considerations bullet, a feature-token registry row and the x-restact
schema's token list and new `$defs`). **Amends:** ADR-0139 (the listing gains one member per entry; D2 below states
as a MUST what 0139's filter already guarantees, reverses 0139's "two entries" for a shadowed native default and its upload, and changes D5's caching of the anonymous document).
**Feature token:** `verb-owned-by-caller` (new). **Driven by:** restact/restact#222; the spec text is merged as
restact/restact#241 (commit 35ea7dc). **Relates to:** ADR-0118 D9 (shadowing), ADR-0173 (pairwise
identity), ADR-0188 (the facet's `list_verbs`, delegated tokens), ADR-0190 (the consumer, restactd#1844, on branch
`feat/1844-foreign-actions`), ADR-0052 (channel reach).

## Context

A client that holds the caller's authority and is about to run an action needs to know whether the code is the caller's
own or another principal's. Today discovery lists the verbs a caller may read or invoke (ADR-0139) but not whose each is, so
a client cannot tell its own verb from a stranger's `exec=public` verb at the same shape of route. The consumer is the
foreign-action handling of restactd#1844 (ADR-0190): own code runs unscoped, another principal's code runs under a
server-enforced write scope.

Discovery entries are `{route, verb}`. The `verb` object is the verb descriptor, which is also the body of
`:verb/meta`, the `x-restact-verb` of `/openapi.json` and what `$verbs` shows. It describes a verb the same way to every
caller, so a per-caller bit does not belong in it.

## Decisions

### D1 — The member, its place and its meaning

- **Member and token.** `ownedByCaller`, a boolean on each entry of the discovery `verbs` array, beside `route` and
  `verb`. Feature token `verb-owned-by-caller`, in the `verb-*` family with `verb-schemas`. The registry row is
  `reserved` until a host ships it.
- **Placement.** On the entry, never inside `verb`. `meta`, `/openapi.json`'s `x-restact-verb` and `$verbs` therefore do not
  carry it, and nothing in the descriptor code changes.
- **Value.** `true` when the caller owns the definition deployed at the entry's route, decided as the `owner` matcher
  decides it, against current state. For a delegated token (ADR-0109) the caller is the grant's subject, never the actor.
  A read-only grant does not change the bit. A path-scoped sub-token gets no entries at all, as before.
- **Anonymous is always `false`**, even on an open server where the `owner` matcher would say `true` for a verb the anonymous
  principal deployed. That principal is shared by every unauthenticated caller, so its verbs are no one caller's own code.
  The test is explicit (`!principal.is_anonymous() && subject == owner`) although `anonymous` is a reserved subject no
  credential can carry.
- **Present on every entry** while the token is advertised, so absence means "no token" or a broken server, never "not yours".
  A client fails closed on absence.
- **No environment switch.** The token is advertised unconditionally, like `openapi-document`. A switch would only let a
  host withhold one bit about the caller from the caller.
- **Pairwise identity is untouched (ADR-0173).** The bit compares the caller with the stored owner record. No subject, real
  or pairwise, is written to the entry.

### D2 — The listing MUST, and how restactd meets it

The Standard text says a server advertising the token MUST list every definition it would run for the caller, a
credential that an extension lists no verbs to (a path-scoped sub-token) excepted. Without it a per-route marker is
unusable for a concrete request: a client applies resolution to the listed routes, and a definition the server would run
but did not list could be selected silently over the caller's own.

restactd already meets it. `visible_descriptors` (`discovery.rs`) lists every deployed verb whose policy admits the caller
for read or execute, or whose owner the caller is (ADR-0139), and a verb the caller may not execute is refused at the
call. A shadow the caller may execute (ADR-0118 D9) is therefore its own listed entry, and resolution over the listed
routes (deeper level first, then leftmost literal) selects it. The only listed-nothing case is the sub-token. This is
tested, not assumed: the shadow case in D6.

**One entry per route.** The MUST also bounds the listing from above: a route lists at most once, as the definition that
runs. An upload that shadows a native default at one key is that definition (ADR-0052: resolution ranks the upload over
the default whatever the policies say), so `Registry::descriptors` leaves the shadowed default out. When the upload is
owner-only and the default public, a caller other than the owner is refused the upload whatever it sends, so the route is
not listed to that caller at all: the native default is not listed in its place, because it does not run there. The owner
sees one entry, the upload, with `ownedByCaller: true`.

### D3 — One entry builder

`discovery.rs` gains one `pub(crate)` builder from a verb and the principal to `{route, ownedByCaller, verb}`. `discovery()`
and the `/mcp` facet's `list_verbs` (`mcp_facet.rs`) both call it, so the two lists cannot drift (the MCP draft defines
`list_verbs` as the `verbs` array of the caller's discovery document, and ADR-0188 D4 keeps the two views equal). The
builder carries a comment naming this ADR. Discovery runs in the parent on the executor's descriptors under both backends,
and the owner is the persisted deployment-record policy on Mem, Fs and PostgreSQL alike, so no worker path, store schema or
worker-environment allowlist entry changes.

### D4 — The schema

In `openapi/x-restact-extension.schema.json`: the token joins the `featureToken` enum; a new `$defs/discoveryVerbEntry`
(`route` and `verb` required, `ownedByCaller` an optional boolean, `additionalProperties: false`); and an optional
`$defs/discoveryDocument` (`service`, `verbs[]`) so the document's shape is machine-checkable. The vendored copies in the
plugins follow by `make plugins-sync`.

### D5 — The marker is advice, never authority

The server consults the marker for no decision, and no capability, invariant (C1, run-as-caller) or write scope changes.
A client that must limit another principal's code uses a bound the server enforces when it serves the request, which is
the write scope (ADR-0187).

### D6 — Tests and conformance

Rust cases beside ADR-0139's two-principal tests in `host/src/discovery/visibility_tests.rs`: alice true and bob false on
one `exec=public` verb; anonymous false on an authenticated host and on an open host for an anonymous-deployed verb; a
delegated principal reports its subject's ownership; a sub-token gets no entries; an operator's own deployment of a root-scope verb is true
only for that operator; a shadow (bob's literal route over alice's template) gives two entries with opposite bits per
caller; every entry carries a boolean; the token is in `service.features`; `meta` and
`x-restact-verb` never carry the member; the facet's `verbs` equals discovery's for the same caller. The bit follows a reown, and a new executor on a reopened durable store
reports the same bits (a restart). A black-box leg in `scripts/auth-test.sh` on both backends. A shadowed native default
and an owner-only upload: a caller the upload refuses sees no entry and a `403` on the call, never the native's answer. Conformance cell `OPT/VERB-OWNED-*`, gated on the token.

D7's writer records are tested in the same file and in `host/src/bootstrap.rs`: a grantee's code, declarations and props
writes (an unchanged write included), the owner's own writes restoring the bit, rollback, policy and reown, a script verb,
a delegated write, every store and a restart, a record with the fields stripped, a failed record read, and a boot install
whose record names a writer. Conformance cell `OPT/VERB-OWNED-04` and the `ownw` leg of `scripts/auth-test.sh` cover it
black-box.

### D7 — Only the owner's own code and declarations read true (approved by Christopher Byrd, 2026-12-02)

**Residual it closes.** Under D1 alone the bit said "the caller owns this definition", yet a write-grantee (a principal the
owner gave `write`) can replace the code, or the declarations that govern an invocation, of a verb the owner owns. The
owner's client would then run another principal's work unscoped. The bit is true only when the owner also put the work in
place, per the spec's "Ownership marker" (restact/restact#242).

**What is recorded.** `DeploymentRecord` gains three principals, each stored as the principal and never as a yes/no flag,
on Mem, Fs and PostgreSQL (the record is one `jsonb` value there, so no column or migration is needed):

- `code_written_by`: refreshed by every code write, whether or not the bytes change: a deployment, `PUT :verb/code`, a
  rollback (the principal that requests it, whoever deployed the version it restores). `deployed_by` cannot serve, since
  it changes only when the effective hash triple does; it keeps its history role.
- `declarations_written_by`: refreshed by every deployment through `POST /v1/modules`, description and schemas included.
  A code-only write, a policy write, a props write and a reown leave it.
- `props_written_by`: refreshed by every `PUT :verb/props`, whether or not it changes anything.
- The creating deployment sets all three to its principal; a code or policy write that finds no record sets none. A
  write whose read of the existing record fails is refused `503` `unavailable` and records nothing, so a store fault
  never reads as a creating write. An empty value is another principal's: a record from before the fields, a bootstrap
  install, a native verb, an anonymous write.

**The rule.** The marker is true only when the caller is the current owner (D1) and all three writers equal that owner.
After a reown the new owner reads false until it has written the code, the declarations and the props itself. A policy
write counts for none. A delegated write records its subject.

**Where.** The registry derives one bit per verb from the record (`owner_authored`, at deployment and at every reindex,
so peers and a restart agree) and the shared entry builder ANDs it with the owner test, so discovery and `list_verbs` agree
under both executor backends. Writes happen in the parent (an isolation worker never writes a record), so the one store
path serves both.

## Alternatives considered

- **`owned` / `verb-owned`.** Shorter, but reads as a property of the verb, and every verb has an owner, so `false` is
  untrue; a forwarded document loses whose bit it was. **`callerIsOwner`.** Sentence-shaped, unlike every other member, and its
  token falls in the `caller-*` family of the `identity` interface.
- **Inside the `verb` descriptor.** It would leak into `meta`, `/openapi.json` and operator-authored `x-restact-verbs`, which
  are the same for every caller.
- **A bit per concrete object, or on the object's `$verbs`.** A route-pattern document cannot hold one bit per object, and
  `$verbs` would duplicate discovery on a data read with that read's caching and authorization. Ruled per route.
- **A field on the `OPTIONS` response for a concrete path.** The server would do the resolution, but it costs a request
  per call, needs a new registered field and is just as racy. A possible later addition.
- **The owner's subject in the entry.** It names a principal, breaks ADR-0173 and tells an execute-only caller what
  ADR-0108 withholds from it.
- **Absent meaning `false`.** Absence could not tell "not yours" from "server without the token".
- **Anonymous follows the `owner` matcher.** See D1: the principal is shared.
- **No listing MUST.** "Available to the caller" is loose, so a server could list less than it runs.
- **An environment switch.** See D1.
- **Folding this into ADR-0190.** One ADR is the standard plus the host, the other is the client.

## Consequences

- Discovery responses grow by one boolean per entry. The document is already per caller (`Cache-Control: private, no-cache`, `Vary` on
  the identity headers). The anonymous document's markers are all `false`; it carries `Cache-Control: no-cache` too
  (the draft's SHOULD has no exception), so a shared cache revalidates it.
- The bridge's `RouteEntry` has no `deny_unknown_fields`, so today's bridge is unaffected; reading the member is restactd#1844.
- restact-js must emit the member and the token for the issue to close (it builds entries in `packages/core/src/verbs.ts`).
- ADR-0139 says it adds no feature token; discovery now has one, and this ADR is the amendment.

## Channel reach (consumer ADR-0052)

- **HTTP API:** the discovery document gains the member and the token. `/openapi.json`, `meta`, `$verbs` and object
  representations do not change.
- **`/mcp` facet:** `list_verbs` gains it through the shared builder.
- **`restact mcp` bridge:** the consumer (ADR-0190); this ADR alone changes nothing there.
- **`plugins/`:** the discovery cheat-sheet and the vendored schema and validators.
- **Verb tier, WIT, SDK:** unchanged.

## Residual risk

- **The read-to-call race.** A shadow deployed between a caller's discovery read and its call makes a client that skipped the
  scope run a stranger's code with the caller's authority. The marker cannot close it, being advice. It closes when the
  client scopes every action, or with restactd#390's definition pin, which is post-release.
- **A delegated actor learns** which listed verbs its subject owns: a bit about the subject, given to a party the subject
  chose to delegate to. It is the one disclosure new in kind, and the Security Considerations bullet names it.
- **A client whose resolution differs from the server's** can select the caller's template where the server runs a
  stranger's literal shadow; the bridge tests of ADR-0190 cover the deeper-level and leftmost-literal cases.
- **A third-party server** that advertises the token but lists less than it runs breaks the client's resolution. The MUST
  makes it non-conformant; a black-box cell cannot detect it.

## References

- restact/restact#222 and #241; restactd#1844, restactd#390.
- ADR-0052, ADR-0108, ADR-0109, ADR-0118 (D9), ADR-0139, ADR-0173, ADR-0187, ADR-0188 (D4), ADR-0190.
- `draft-byrd-restact-protocol-00`: "Discovery", "Ownership marker", "Security Considerations".
  `registries/feature-tokens.md`.
- Code: `host/src/discovery.rs`, `host/src/mcp_facet.rs`, `openapi/x-restact-extension.schema.json`.
