---
status: accepted
summary: >-
  GET /act/<obj>?meta=access answers the caller's own read, write, delete and manage decisions for an object, each as
  the real gate decides, and a non-reader gets a GET's 404. A verb's /access answers which definition a route runs and
  the caller's own read and execute. No entity tag, no-store. Tokens object-access-read and verb-access-read.
---
# ADR-0201 — A caller's own access to an object (feature `object-access-read`, restactd#2183)

**Status.** Accepted 2026-12-15 · **Date:** 2026-12-15 ·
**Amends:** none; it adds a facet to the metadata channel of ADR-0031 · **Feature tokens:** `object-access-read`, `verb-access-read` ·
**Driven by:** restactd#2183, a consequence of restactd#1320, and restactd#2205 · **Relates to:** ADR-0031, ADR-0062, ADR-0109,
ADR-0175, ADR-0187. The specification text is in the core draft beside `object-policy-read`. No `wit/`
change; the x-restact schema gains both tokens in its `featureToken` list.



## Context

`GET /act/<obj>?meta=policy` answers only whoever may set the policy (ADR-0031, restactd#1320), so a caller who has access through
someone else's grant cannot learn that it may write without writing. A client that wants to show or hide an edit
control has to try the change and read the refusal, and a write has side effects.

The need is a read of the caller's own rights on one object (read, write, delete, manage) that says nothing about
other subjects or about the policy's contents, that is gated by discovery, that opens no oracle for a caller who may
not read the object, and that reports the rights the request itself would have under a delegated grant or a write
scope.

## Decisions

### D1 — The facet and its four members

`GET /act/<obj>?meta=access` answers `200` with `{"read": true, "write": <bool>, "delete": <bool>, "manage": <bool>}`.
It is a `GET` only, like the other `?meta=` facets. Each member is the decision the matching gate makes for the
request's principal and credential, taken from the one effective policy the read gate resolved
(`ExecCtx::object_access`, on one ancestor snapshot):

- `read` is the object read gate; it is always `true` in a `200`.
- `write` is the object grant a data member write meets (the object-level `write` decision, from the object's own
  policy, a governing anchor's or the default), and the creation gate (`check_creation_gate`) admitting the write: a
  row with neither `$owner` nor `$policy` has to pass it, so under a marked anchor the anchor's `write` policy, and never its
  `create` list ([ADR-0232](0232-create-right-below-a-folder.md)), must admit the caller, and under `RESTACT_GOVERNED_CREATION` with no anchor a write without its own `$policy` is refused. A
  declared member's `acl` is not consulted.
- `delete` is `allows_delete` and, for a governing anchor, the authority to write its `$policy` (ADR-0199).
- `manage` is whether the caller may set `$policy`: `may_set_policy`, and on a row with neither `$owner` nor `$policy` also the creation
  gate admitting a write that carries its own `$policy`, the decision a `$policy` write gets. Holding it also admits
  `?meta=policy`, which is gated on `may_set_policy` alone.

The answer names no owner, no other subject and no governing anchor's path. Under inheritance it reflects the anchor's
policy without naming it. A client ignores members it does not know.

### D2 — Deny-only bounds from the request

`write`, `delete` and `manage` are `false` when a bound on the request refuses the act whatever the policy says:
the caller is anonymous and authentication is configured (`is_anonymous_under_auth`, M3); the request carries a
read-only delegated grant (the predicate `delegation::deny_change` applies, ADR-0109); or the request carries
`Restact-Write-Scope` and the object's path is outside it (`write_scope::admits_write`, the predicate behind
`refuse_own_write`, ADR-0187, with the scope echoed on the response). The dispatcher computes one `may_change` flag
from these and `meta_op` ANDs it into the three members, so a bound can only turn a member false. A path-scoped
sub-token is refused `403`, as for every `?meta=` facet.

### D3 — A non-reader gets the 404 a GET gives

A caller who may not read the object, a missing object, and a caller who may write it but not read it all get exactly
the answer a `GET` of the path gives: the `403` of ADR-0228 for a caller who may only list it, else `404` (same status, problem type and detail). A store fault or a governing policy that
cannot be resolved is `503`, as for `?meta=policy` (ADR-0062 fails closed). The facet is therefore no existence or
authorization oracle beyond a `GET`, and a reader learns nothing it could not learn by trying: a refused probe of a
reader is an honest `403`. A write-only caller does not get its `write` bit; answering it would disclose existence
without a write.

### D4 — No entity tag, no-store

The answer depends on the credential, its grant, role claims, remote anchors and the write scope, none of which an
object's `ETag` covers. It carries no `ETag` and `Cache-Control: no-store`. It is not part of the representation,
so a `304` or a cached body never carries it. A precondition header (`If-None-Match`, `If-Match`) is ignored: a reader
gets the `200` and any other caller the `GET`'s refusal.

### D5 — Advertised always, no switch

`object-access-read` is advertised unconditionally, like `object-provenance`. The facet discloses nothing a probe would
not and costs one metadata read, so an off state would protect nothing and would cost a variable, a docs row and a test
leg. A host without the token answers the existing `400` `invalid-input` for an unknown facet; clients check
discovery first. The `?meta=` branch already runs under the blocking-read permit and its anonymous share (ADR-0175).

### D6 — Telemetry: the advisory decisions record no outcome

Only the read gate records a `restact.policy` allow or deny. `write`, `delete` and `manage` answer a question and are no
attempt, so a deny among them is no refusal in the policy metrics. The write grant is evaluated through
`object_write_grant_unrecorded`, which shares its rule with the enforcing path.

### D7 — `create` is reserved

The name `create` is reserved for a later revision. Who may create below a folder is the `create` list of a governing
anchor ([ADR-0232](0232-create-right-below-a-folder.md)), and this facet does not report it. It answers for one stored
object, and a creation is decided for a path: a nearer anchor, the operator's list of creators and the objects stored
below the path all count (restact/restact#292). A member that said `true` for the folder could be wrong for the path.

### D8: A verb answers the same question at `…:verb/access` (feature `verb-access-read`)

`GET /act/<obj>:<verb>/access` answers `200` with `{"route": "lists/{id}:tidy", "kind": "action", "runsAs":
"owner", "invoker": false, "read": false, "execute": true}`.

- **`route`, `kind`, `runsAs` and `invoker`** are those of the definition an invocation at that path runs, found
  by the same resolution. `route` is the one discovery shows. `runsAs` is `owner` or `caller`. All are always present.
- **`read`** is the verb policy's `read` decision, the one `meta` and `code` ask.
- **`execute`** is the policy's `execute` decision and the operator's trusted authors (ADR-0227), and for an action
  it is `false` under a read-only delegated grant (ADR-0109). An anonymous caller may run a public action, so the
  anonymous bound of D2 has no part here.
- **Who is answered.** A caller who may read `meta`, and a caller to whom discovery lists the verb
  (`listed_to`, ADR-0139). Anyone else gets the refusal `meta` gives, a route where nothing resolves gets the
  `404` `meta` gives, and a policy that cannot be decided is `503`. The property therefore shows nothing that
  discovery or `meta` does not show the same caller.
- **D4 to D6 hold**: no entity tag, `no-store`, preconditions ignored, always advertised, no recorded decision. A
  path-scoped sub-token is `403` and a `Restact-Write-Scope` field `400`, as on every verb property.
- **The limits of the answer.** A call can still be refused by a quota, a missing webhook signature, a required feature
  the server lacks, a grant that has ended or a change since the read. The method closes that gap for the kind: a `GET` never runs an action and
  a `POST` never runs a function. Nothing closes it for `runsAs` and `invoker`.

## Alternatives considered

- **A representation member (`$access`) or listing rows.** The object's `ETag` does not cover an anchor's policy, a
  grant's state, role claims or the write scope, so a `304` or a cached body would carry a stale answer; it needs an
  opt-in parameter, which is a facet in disguise; and an accessor-served `GET` would not carry it.
- **A response header on `GET`/`HEAD`.** Computed on every `GET` whether wanted or not, recomputed for a `304`, ambiguous
  on accessor-served reads, and shared-cacheable on an open host.
- **`OPTIONS` with a caller-scoped `Allow`.** `Allow` lists the methods a resource supports (RFC 9110) and fills the
  `405`; a CORS preflight carries no credentials, so it would answer for the anonymous principal.
- **A verb capability (`object.access`).** A `wit/` change that needs both runners and the SDK, and it serves verbs, not
  the generic client the issue is about. It can come later as its own additive token.
- **A dry-run write.** Needs the whole write path evaluated without committing (creation, hooks, quotas, CAS,
  accessor dispatch), a large surface for four booleans.
- **A listing parameter.** Useful for list views but adds paging and a per-row governance walk; it can extend the
  same token later.
- **D8 in `meta`, opened to callers who may only execute.** `meta` has one body for every reader, and it holds the
  owner, the limits and the grants.
- **`?meta=access` on the verb's address.** The query of that address is the verb's own input.
- **A precondition "run only a function".** `GET` already is one. A precondition on `runsAs` or `invoker` is a
  separate feature.

## Consequences

- A client pays one extra round trip per object; a list view cannot show per-row rights until a listing-level read
  exists.
- The three advisory members reuse the enforcing decision functions on one ancestor snapshot, so the answer cannot drift
  from the gates.
- The answer covers the object-level policy only. A request can still be refused by a declared member's `acl` or `final`,
  a precondition, a quota, the `strict`-mode delete cascade, the ancestor-creation guard, a
  connector-prefix rule, or an accessor verb serving that method.
- Both executor backends and every store run the same parent-side code; there is no worker frame or wire change.

## Channel reach (consumer ADR-0052)

- HTTP: the facet on the data plane and the property on a verb, on every host that advertises the token of each.
- `restact mcp` bridge: the read tools `get_access` and `get_verb_access`, each listed only when the host advertises
  its token, beside `get_policy` and `get_provenance`; they have no `RESTACT_MCP_*` flag.
- `/mcp` facet: no tool; its tool set is fixed by the MCP draft.
- `restact` CLI: no command; it has no facet commands. `restact get` reads the verb property by its path.
- `/openapi.json`: documents no `?meta=` facet and no verb property, so it is unchanged.

## Residual risk

An advisory answer can be stale the moment it is sent: a policy write, a grant revocation or a change to a token's roles
alters the real decision. A client treats it as a hint for what to show and still handles the real refusal. A `prop:`
matcher that names the caller flips the bit exactly as it flips the real gate, which trying would show too.

## References

restactd#2183, restactd#1320; ADR-0031 (metadata channel and policy read-back), ADR-0062 (policy inheritance, fail-closed governance),
ADR-0109 D5 (read-only delegated grants), ADR-0175 (blocking
reads), ADR-0187 (write scope); core draft "The caller's own access".
